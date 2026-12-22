//! 内核自持 `subagent` 工具的端到端验收：主回合要求调用 subagent → 内核跑子回合（子回合里真的
//! 调用了一个工具）→ 折回主回合；以及同一条消息里多次调用时各开一个独立批次。
//!
//! 判据全在协议帧与内核实际发出的模型请求体上：
//! 1. `subagent` 本身不占宿主批次（宿主收到的每一批 `tool.batch` 里都没有 `subagent` 调用）；
//! 2. 子代理内部的工具调用**走宿主**，且 `turn_id` 是子任务号；
//! 3. 子回合的模型请求带角色定义的 system 提示与 `<subagent_task>` 指令，并带回工具观察；
//! 4. 子代理的 `subagent.event` 通知按 `batch.created` → `task.started` → `task.completed` 顺序发出；
//! 5. 主回合的下一次请求里带上了子任务的 tool 观察；
//! 6. 同一批里的多个 `subagent` 调用各自成批（=各开一个窗口），互不影响。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

#[path = "subagent_e2e/modes.rs"]
mod modes;

const WAIT: Duration = Duration::from_secs(20);
const TEST_KEY: &str = "test-key";
const TOOL_OUTPUT: &str = "文件内容：42";
const CHILD_TEXT: &str = "子任务完成";
const PARENT_TEXT: &str = "主回合完成";

/// 回环服务端的一次应答：正常 SSE，或一段完整原始响应（用来造失败）。
#[derive(Clone)]
enum Reply {
    Stream(String),
    /// 原样回一段完整响应（用来造 HTTP 层失败）。
    #[allow(dead_code)]
    Raw(String),
    /// 先要求调工具、拿到结果后再收尾；脚本用尽时按请求内容兜底（并发下顺序不定）。
    ///
    /// 当前用例都走 `ToolCalls`/`AlwaysText`，这条分支留给脚本化调试；标 `allow`
    /// 是为了让 `clippy -D warnings` 的门槛不被测试里的备用分支挡住。
    #[allow(dead_code)]
    ToolThenText {
        tool: String,
        tool_arguments: String,
        text: String,
    },
    /// 任何请求都回同一段文本（并发下顺序不定时用来验证调度本身）。
    AlwaysText(String),
}

/// 本机回环测试脚本：按连接到达序号推进。
#[derive(Clone)]
enum Script {
    Sequential(Vec<Reply>),
}

impl Script {
    fn sequential(steps: Vec<Reply>) -> Self {
        Script::Sequential(steps)
    }
}

/// SSE：一段文本 + 结束原因。
fn text_stream(text: &str) -> String {
    let delta = json!({"choices": [{"delta": {"content": text}}]}).to_string();
    let finish = json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}).to_string();
    format!("data: {delta}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
}

/// SSE：模型要求调用某个工具。
fn tool_call_stream(name: &str, arguments: &str) -> String {
    let delta = json!({
        "choices": [{
            "delta": {"tool_calls": [{
                "index": 0, "id": "call-1", "type": "function",
                "function": {"name": name, "arguments": arguments}
            }]}
        }]
    })
    .to_string();
    let finish = json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}).to_string();
    format!("data: {delta}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
}

/// SSE：在结束标记前补若干条 OpenAI Chat 的流式用量快照（含缓存命中明细）。
fn with_usage_snapshots(mut body: String, snapshots: &[(i64, i64, i64)]) -> String {
    let mut chunks = String::new();
    for &(input_tokens, output_tokens, cached_input_tokens) in snapshots {
        let usage = json!({
            "id": "chatcmpl-usage",
            "choices": [],
            "usage": {
                "prompt_tokens": input_tokens,
                "completion_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens,
                "prompt_tokens_details": {"cached_tokens": cached_input_tokens}
            }
        });
        chunks.push_str(&format!("data: {usage}\n\n"));
    }
    match body.rfind("data: [DONE]") {
        Some(position) => body.insert_str(position, &chunks),
        None => body.push_str(&chunks),
    }
    body
}

/// SSE：模型在同一批里要求调用多个工具（并行子代理的调用形状）。
fn multi_tool_call_stream(calls: &[(&str, &str)]) -> String {
    let items: Vec<serde_json::Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| {
            json!({
                "index": index,
                "id": format!("call-{}", index + 1),
                "type": "function",
                "function": {"name": name, "arguments": arguments}
            })
        })
        .collect();
    let delta = json!({"choices": [{"delta": {"tool_calls": items}}]}).to_string();
    let finish = json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}).to_string();
    format!("data: {delta}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
}

/// 一段完整的 500 响应（触发子回合失败）。
///
/// 当前用例都用 `AlwaysText` 造失败；这条留给脚本化调试，标 `allow` 是为了让
/// `clippy -D warnings` 的门槛不被测试里的备用分支挡住。
#[allow(dead_code)]
fn server_error() -> Reply {
    Reply::Raw(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_string(),
    )
}

fn ok_stream(body: String) -> Reply {
    Reply::Stream(body)
}

/// 本机回环服务端：按请求来源分流应答，并记录收到的请求体。
struct StubServer {
    addr: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl StubServer {
    /// 顺序脚本：等价旧 API，按连接顺序全局派发（供既有 4 个测试沿用）。
    fn spawn(script: Vec<Reply>) -> Self {
        Self::spawn_script(Script::sequential(script))
    }

    /// 双泳道分流脚本：按请求来源派发，供并发用例使用。
    fn spawn_script(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("无法监听回环端口");
        let addr = listener.local_addr().expect("无法取本地地址");
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);

        thread::spawn(move || {
            let global_cursor = Arc::new(Mutex::new(0usize));
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let raw = read_request(&mut stream);
                if let Ok(value) = serde_json::from_str::<Value>(&raw) {
                    recorded.lock().expect("记录锁").push(value);
                }
                let reply = match &script {
                    Script::Sequential(steps) => {
                        let mut guard = global_cursor.lock().expect("全局游标锁");
                        let index = *guard;
                        *guard += 1;
                        build_reply(steps.get(index), steps, &raw)
                    }
                };
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            addr: format!("http://{addr}/v1"),
            requests,
        }
    }
}

/// 取脚本里第 `index` 条应答；用尽时按请求内容兜底。
///
/// 兜底规则沿用旧实现：先找 `AlwaysText`（并发用例常用），再按 `ToolThenText` 判断
/// 是否已经回过工具结果——回过就要文本，没回过就要求调工具。
fn build_reply(step: Option<&Reply>, steps: &[Reply], raw: &str) -> String {
    match step {
        Some(Reply::Stream(body)) => sse_response(body),
        Some(Reply::Raw(raw)) => raw.clone(),
        Some(Reply::AlwaysText(text)) => sse_response(&text_stream(text)),
        Some(Reply::ToolThenText { .. }) | None => {
            let always = steps.iter().find_map(|item| match item {
                Reply::AlwaysText(text) => Some(text),
                _ => None,
            });
            let tool_rule = steps.iter().find_map(|item| match item {
                Reply::ToolThenText {
                    tool,
                    tool_arguments,
                    text,
                } => Some((tool, tool_arguments, text)),
                _ => None,
            });
            match (always, tool_rule) {
                (Some(text), _) => sse_response(&text_stream(text)),
                (None, Some((tool, arguments, _))) if !raw.contains("\"role\":\"tool\"") => {
                    sse_response(&tool_call_stream(tool, arguments))
                }
                (None, Some((_, _, text))) => sse_response(&text_stream(text)),
                (None, None) => sse_response(&text_stream("（脚本用尽）")),
            }
        }
    }
}

fn sse_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(size) => {
                buffer.extend_from_slice(&chunk[..size]);
                if let Some(position) = find_body_start(&buffer) {
                    let head = String::from_utf8_lossy(&buffer[..position]).to_string();
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let lower = line.to_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if buffer.len() >= position + 4 + length {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    match find_body_start(&buffer) {
        Some(position) => String::from_utf8_lossy(&buffer[position + 4..]).to_string(),
        None => String::new(),
    }
}

fn find_body_start(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

/// 宿主侧驱动：写帧、按 id 配对响应、响应工具批次、收集通知。
struct Host {
    child: Child,
    stdin: std::process::ChildStdin,
    lines: Receiver<String>,
    events: Vec<Value>,
    /// 收到的工具批次：`(turn_id, 调用名, 隔离根)`。
    batches: Vec<(String, Vec<String>, Option<String>)>,
    next_id: i64,
    turn_counter: i64,
}

impl Host {
    /// `agents` / `config` 由 `prepare_root` 建在 `~/.OmniCrawl` 下，配置路径不再有
    /// 环境变量覆盖，这里只按 workspace 推出隔离 home。
    fn start(workspace: &PathBuf, _agents: &PathBuf, _config: &PathBuf) -> Self {
        Self::start_with_path(workspace, None)
    }

    fn start_with_path(workspace: &PathBuf, path: Option<&str>) -> Self {
        let home = workspace.parent().unwrap().join("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_omnicrawl"));
        if let Some(path) = path { command.env("PATH", path); }
        let mut child = command.current_dir(workspace)
            .env("OPENAI_API_KEY", TEST_KEY)
            .env("USERPROFILE", &home)
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("无法启动内核");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            events: Vec::new(),
            batches: Vec::new(),
            next_id: 1,
            turn_counter: 1,
        }
    }

    fn send(&mut self, frame: Value) {
        let line = serde_json::to_string(&frame).expect("帧可序列化");
        writeln!(self.stdin, "{line}").expect("写帧");
        self.stdin.flush().expect("刷新帧");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let line = self
                .lines
                .recv_timeout(WAIT)
                .unwrap_or_else(|error| panic!("等待 {method} 响应失败：{error}"));
            let frame: Value = serde_json::from_str(&line).expect("响应是合法 JSON");
            if frame.get("method").is_none() && frame.get("id").and_then(Value::as_i64) == Some(id) {
                return frame;
            }
            self.handle_side_frame(&frame);
        }
    }

    /// 处理非响应帧：工具批次就地执行并回观察，其余作为通知记录。
    fn handle_side_frame(&mut self, frame: &Value) {
        if frame.get("method").and_then(Value::as_str) == Some("tool.batch") {
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            let params = frame.get("params").cloned().unwrap_or(Value::Null);
            let turn_id = params
                .get("turn_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let calls = params
                .get("calls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let names: Vec<String> = calls
                .iter()
                .filter_map(|call| call.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            let root = params
                .get("workspace_root")
                .and_then(Value::as_str)
                .map(str::to_string);
            self.batches.push((turn_id, names, root));
            let observations: Vec<Value> = calls
                .iter()
                .map(|call| {
                    json!({
                        "tool_call": call,
                        "result": {
                            "ok": true,
                            "output": TOOL_OUTPUT,
                            "full_output": "",
                            "error_code": null,
                            "retryable": false,
                        },
                        "message": {"role": "tool", "tool_call_id": call["id"], "content": TOOL_OUTPUT},
                        "followup_messages": [],
                    })
                })
                .collect();
            self.send(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"observations": observations},
            }));
            return;
        }
        if frame.get("method").is_some() {
            self.events.push(frame.clone());
        }
    }

    /// 提交一回合并收集通知，直到 `turn.finished` 与响应都到齐。
    fn run_turn(&mut self, text: &str) -> Vec<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let turn_id = format!("turn-{}", self.turn_counter);
        self.turn_counter += 1;
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "turn.submit",
            "params": {"turn_id": turn_id, "user_text": text},
        }));
        let mut finished = Vec::new();
        let mut response_seen = false;
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline {
            let Ok(line) = self.lines.recv_timeout(Duration::from_millis(500)) else {
                continue;
            };
            let frame: Value = serde_json::from_str(&line).expect("帧是合法 JSON");
            if frame.get("method").is_none() && frame.get("id").and_then(Value::as_i64) == Some(id) {
                response_seen = true;
                if !finished.is_empty() {
                    break;
                }
                continue;
            }
            if frame.get("method").and_then(Value::as_str) == Some("turn.finished") {
                finished.push(frame.clone());
                self.events.push(frame);
                if response_seen {
                    break;
                }
                continue;
            }
            self.handle_side_frame(&frame);
        }
        finished
    }

    fn shutdown(&mut self) {
        let _ = self.request("shutdown", json!({}));
        let _ = self.child.wait();
    }

    /// 某类通知（`method` 与可选 `name` 都匹配）。
    fn notifications(&self, method: &str, name: Option<&str>) -> Vec<Value> {
        self.events
            .iter()
            .filter(|frame| {
                if frame.get("method").and_then(Value::as_str) != Some(method) {
                    return false;
                }
                match name {
                    None => true,
                    Some(expected) => {
                        frame
                            .get("params")
                            .and_then(|params| params.get("name"))
                            .and_then(Value::as_str)
                            == Some(expected)
                    }
                }
            })
            .cloned()
            .collect()
    }
}

fn agent_definition() -> &'static str {
    "---\nname: review\ndescription: 评审\ndisallowedTools:\n  - subagent\nmodel: inherit\npermissionMode: delegated-read-only\nisolation: shared\n---\n你是评审子代理，只读。\n"
}

/// 准备一套临时工作区：隔离 home 下的定义目录 + 子代理配置。
///
/// 定义目录与配置路径不再有环境变量覆盖，因此都放进 `~/.OmniCrawl`。
fn prepare_root(tag: &str, config_body: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let root =
        std::env::temp_dir().join(format!("omnicrawl-subagent-{tag}-{}", std::process::id()));
    let workspace = root.join("ws");
    let agents = root.join("home").join(".OmniCrawl").join("agents");
    let config = root.join("home").join(".OmniCrawl").join("subagents.toml");
    std::fs::create_dir_all(&workspace).expect("建工作区");
    std::fs::create_dir_all(&agents).expect("建定义目录");
    std::fs::write(agents.join("review.md"), agent_definition()).expect("写定义");
    std::fs::write(&config, config_body).expect("写配置");
    (root, workspace, agents, config)
}

fn model_block(server: &StubServer, tools: Value, retry: Option<i64>) -> Value {
    let mut block = json!({
        "model": "stub-model",
        "base_url": server.addr,
        "api_key": TEST_KEY,
        "system_prompt": "你是主助手。",
        "tools": tools,
    });
    if let Some(count) = retry {
        block["request_retry_count"] = json!(count);
    }
    block
}

/// 带会话的握手：父回合的调用会落进该会话的转录。
fn handshake_with_session(
    host: &mut Host,
    server: &StubServer,
    tools: Value,
    session_root: &PathBuf,
) {
    let response = host.request(
        "initialize",
        json!({
            "protocol_version": "1.0",
            "client": {"name": "subagent-e2e", "version": "0.1.0"},
            "model": model_block(server, tools, None),
            "session": {"root": session_root.to_string_lossy()},
        }),
    );
    assert!(response.get("result").is_some(), "握手失败：{response}");
}

/// 转录里工具事件的 `payload.tool`，按落盘顺序。
///
/// 用来验证「子代理内部的工具调用不落父会话」：父子共用一个会话根，落盘的应该只有父回合
/// 那一次 `subagent` 调用（Python 在子代理循环里传 `persist_session_events=False`）。
fn transcript_tools(session_root: &PathBuf) -> Vec<String> {
    let sessions = session_root.join("sessions");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&sessions)
        .expect("会话目录应当存在")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().map(|ext| ext == "jsonl").unwrap_or(false))
        .collect();
    paths.sort();
    let mut tools: Vec<String> = Vec::new();
    for path in paths {
        for line in std::fs::read_to_string(&path).unwrap_or_default().lines() {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let kind = value["type"].as_str().unwrap_or_default();
            if kind == "tool_call_requested" || kind == "tool_result" {
                tools.push(
                    value["payload"]["tool"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
        }
    }
    tools
}

fn handshake(host: &mut Host, server: &StubServer, tools: Value, retry: Option<i64>) {
    let response = host.request(
        "initialize",
        json!({
            "protocol_version": "1.0",
            "client": {"name": "subagent-e2e", "version": "0.1.0"},
            "model": model_block(server, tools, retry),
        }),
    );
    assert!(response.get("result").is_some(), "握手失败：{response}");
}

#[test]
fn read_only_shell_filters_mutations_before_dispatch() {
    let args = json!({"action":"run","tasks":[{"description":"只读检查","prompt":"查看状态","subagent_type":"review"}]});
    let server = StubServer::spawn(vec![
        ok_stream(tool_call_stream("subagent", &args.to_string())),
        ok_stream(multi_tool_call_stream(&[
            ("bash", r#"{"command":"git status --short"}"#),
            ("bash", r#"{"command":"git push origin main"}"#),
            ("bash", r#"{"command":"rg -n worklog ."}"#),
        ])),
        ok_stream(text_stream(CHILD_TEXT)),
        ok_stream(text_stream(PARENT_TEXT)),
    ]);
    let (root, workspace, agents, config) = prepare_root("shell-readonly", "[subagents]\nenabled = true\n");
    let mut host = Host::start(&workspace, &agents, &config);
    handshake(&mut host, &server, json!([
        {"type":"function","function":{"name":"bash"}},
        {"type":"function","function":{"name":"subagent"}}
    ]), None);
    host.run_turn("检查仓库");
    host.shutdown();
    assert_eq!(host.batches.len(), 1);
    assert_eq!(host.batches[0].1, ["bash", "bash"]);
    let results = host.notifications("subagent.event", Some("subagent.tool.completed"));
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["params"]["payload"]["ok"], true);
    assert_eq!(results[1]["params"]["payload"]["ok"], false);
    assert!(results[1]["params"]["payload"]["output"].as_str().unwrap().contains("Git 子命令"));
    assert_eq!(results[2]["params"]["payload"]["ok"], true);
    // 只读拦截是内核就地拒绝的（local_tool）：宿主不能再收到这条 bash 的
    // `tool.started` / `tool.finished`，否则子代理的失败调用会在主会话里挂成工具卡。
    // 主会话唯一该有的卡片是主代理自己的 `subagent_run`。
    let main_session_tools = |method: &str| -> Vec<String> {
        host.notifications(method, None)
            .into_iter()
            .filter_map(|frame| {
                frame
                    .pointer("/params/call/name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    };
    assert_eq!(
        main_session_tools("tool.started"),
        vec!["subagent".to_string()],
        "子代理的调用不该以主会话工具卡出现"
    );
    assert_eq!(
        main_session_tools("tool.finished"),
        vec!["subagent".to_string()],
        "子代理的工具结果不该以主会话工具卡出现"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn kernel_runs_subagent_with_host_tool_batch() {
    let tool_arguments = json!({
        "action": "run",
        "tasks": [{
            "description": "看代码",
            "prompt": "读一下 a.py",
            "subagent_type": "review",
        }],
    })
    .to_string();
    let server = StubServer::spawn(vec![
        ok_stream(tool_call_stream("subagent", &tool_arguments)),
        ok_stream(tool_call_stream("bash", "{\"command\":\"cat a.py\"}")),
        ok_stream(text_stream(CHILD_TEXT)),
        ok_stream(text_stream(PARENT_TEXT)),
    ]);
    let (root, workspace, agents, config) = prepare_root(
        "e2e",
        "[subagents]\nenabled = true\n",
    );

    let session_root = root.join("session");
    std::fs::create_dir_all(&session_root).expect("建会话根");
    let mut host = Host::start(&workspace, &agents, &config);
    handshake_with_session(
        &mut host,
        &server,
        json!([
            {"type": "function", "function": {"name": "bash"}},
            {"type": "function", "function": {"name": "bash"}},
            {"type": "function", "function": {"name": "subagent"}}
        ]),
        &session_root,
    );

    let finished = host.run_turn("帮我评审");
    host.shutdown();

    assert_eq!(finished.len(), 1, "应恰好收到一次 turn.finished");
    assert_eq!(
        finished[0]["params"]["final_text"].as_str().unwrap(),
        PARENT_TEXT
    );

    // 1. subagent 本身不占宿主批次：每一批 tool.batch 里都没有 subagent 调用。
    assert!(!host.batches.is_empty(), "子代理内部的工具调用应落到宿主");
    for (turn_id, names, _root) in &host.batches {
        assert!(
            !names.iter().any(|name| name == "subagent"),
            "subagent 不该出现在宿主批次里：{turn_id} {names:?}"
        );
    }

    // 2. 子代理内部的工具调用用子任务号作为 turn_id。
    assert!(
        host.batches
            .iter()
            .all(|(turn_id, _, _)| turn_id.starts_with("task-")),
        "子代理批次应以子任务号分组：{:?}",
        host.batches
    );

    // 4. 子代理事件按顺序发出，状态是完成。
    let created = host.notifications("subagent.event", Some("subagent.batch.created"));
    let started = host.notifications("subagent.event", Some("subagent.task.started"));
    let completed = host.notifications("subagent.event", Some("subagent.task.completed"));
    assert_eq!(created.len(), 1, "应有批次创建事件");
    assert_eq!(started.len(), 1, "应有任务开始事件");
    assert_eq!(completed.len(), 1, "应有任务完成事件");
    // 流里没有回报 usage 时不能估算或虚构：三项 token 用量保持 0。
    let no_usage = &completed[0]["params"]["payload"]["result"]["usage"];
    assert_eq!(no_usage["input_tokens"], 0);
    assert_eq!(no_usage["output_tokens"], 0);
    assert_eq!(no_usage["cached_input_tokens"], 0);
    // 收尾事件恰好一次：宿主的子代理窗口靠它自动关闭。
    let finished = host.notifications("subagent.event", Some("subagent.batch.finished"));
    assert_eq!(finished.len(), 1, "批次收尾事件应恰好发一次");
    assert_eq!(
        finished[0]["params"]["payload"]["batch_id"],
        created[0]["params"]["payload"]["batch_id"],
        "收尾事件要带同一个批次号"
    );

    // 4a. 子代理的正文以流式增量的形式进独立窗口（而不是等整段回复落地）。
    let child_text = host.notifications("subagent.event", Some("subagent.turn.text"));
    let streamed_child = child_text
        .iter()
        .map(|frame| {
            frame["params"]["payload"]["text"]
                .as_str()
                .unwrap_or_default()
        })
        .collect::<String>();
    assert!(
        streamed_child.contains(CHILD_TEXT),
        "子代理正文应以流式增量进窗口：{streamed_child}"
    );

    // 4b. 子回合的正文只走 `subagent.turn.text`，绝不能以 `turn.delta` 外发：宿主会把
    //     `turn.delta` 直接追加到主代理的回复里，那样子代理的话就混进主代理的消息区。
    let deltas = host.notifications("turn.delta", None);
    let streamed = deltas
        .iter()
        .map(|frame| {
            frame
                .get("params")
                .and_then(|params| params.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default()
        })
        .collect::<String>();
    assert!(
        !streamed.contains(CHILD_TEXT),
        "子代理正文不该出现在主会话的流式增量里：{streamed}"
    );
    assert!(
        streamed.contains(PARENT_TEXT),
        "主代理正文照旧要走 turn.delta：{streamed}"
    );

    // 5. `subagent` 工具批次的子回合也开过程流：宿主的子代理窗口靠它渲染，
    //    因此工具调用必须与子任务号/批次号一起报出来（不再只有 `/review` 才有）。
    let tool_started = host.notifications("subagent.event", Some("subagent.tool.started"));
    let tool_completed = host.notifications("subagent.event", Some("subagent.tool.completed"));
    assert_eq!(tool_started.len(), 1, "应有子代理工具开始事件");
    assert_eq!(tool_completed.len(), 1, "应有子代理工具完成事件");
    let payload = &tool_started[0]["params"]["payload"];
    assert_eq!(payload["tool"], "bash");
    assert!(
        payload["batch_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "工具事件要带批次号：{payload}"
    );
    assert!(
        payload["task_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("task-")),
        "工具事件要带子任务号：{payload}"
    );
    assert_eq!(
        tool_completed[0]["params"]["payload"]["ok"],
        Value::Bool(true)
    );

    // 6. 工具事件只记父回合那一次 `subagent` 调用：子代理内部的 `bash` 不落父会话
    //    （父子共用一个会话根，落盘的若出现子代理内部的 `bash` 就说明开关没生效）。
    assert_eq!(
        transcript_tools(&session_root),
        vec!["subagent".to_string(), "subagent".to_string()],
        "父会话应只有 subagent 的请求与结果事件"
    );

    // 3/5. 模型请求体：子回合带角色定义，带回工具观察；主回合带回子任务观察。
    let requests = server.requests.lock().expect("请求锁").clone();
    assert!(
        requests.len() >= 4,
        "至少四次模型请求，实际 {}",
        requests.len()
    );
    let child_system = requests[1]["messages"][0]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(
        child_system.contains("你是评审子代理"),
        "子回合 system 应是角色定义：{child_system}"
    );
    let child_payload = serde_json::to_string(&requests[1]).unwrap_or_default();
    assert!(
        child_payload.contains("subagent_task"),
        "子回合应带任务指令：{child_payload}"
    );
    let child_second = serde_json::to_string(&requests[2]).unwrap_or_default();
    assert!(
        child_second.contains(TOOL_OUTPUT),
        "子回合第二次请求应带上工具观察：{child_second}"
    );

    let parent_second = serde_json::to_string(&requests[3]).unwrap_or_default();
    assert!(
        parent_second.contains(CHILD_TEXT),
        "主回合应带回子任务观察：{parent_second}"
    );
    assert!(
        parent_second.contains("task-"),
        "主回合观察应含任务号：{parent_second}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// 宿主入口 `subagent.run`（`/review` 用它）必须按合并后 `subagent` 工具的现行入参形状派生任务。
///
/// 合并后工具要求显式 `action: "run"`，入口若继续拼旧形状会被参数校验直接拒绝，
/// `/review` 因此永远走不到子回合。
#[test]
fn host_entry_subagent_run_derives_the_task() {
    let server = StubServer::spawn(vec![ok_stream(text_stream(CHILD_TEXT))]);
    let (root, workspace, agents, config) = prepare_root("run-entry", "[subagents]\nenabled = true\n");

    let mut host = Host::start(&workspace, &agents, &config);
    handshake(
        &mut host,
        &server,
        json!([{"type": "function", "function": {"name": "bash"}}]),
        None,
    );

    let response = host.request(
        "subagent.run",
        json!({
            "agent_type": "review",
            "description": "评审当前代码变更",
            "prompt": "请评审当前工作区的代码变更。",
        }),
    );
    let child_text = host.notifications("subagent.event", Some("subagent.task.completed")).len();
    host.shutdown();

    assert!(
        response.get("error").is_none(),
        "宿主入口不该被参数校验拒绝：{response}"
    );
    assert_eq!(
        response["result"]["output"].as_str().unwrap_or_default().trim(),
        CHILD_TEXT,
        "应回子 Agent 的原始输出：{response}"
    );
    assert_eq!(child_text, 1, "子任务应正常收尾");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn repeated_child_call_ids_stay_paired_on_the_wire() {
    let server = StubServer::spawn(vec![
        ok_stream(tool_call_stream("web_search", r#"{"query":"版本公告"}"#)),
        ok_stream(tool_call_stream("web_search", r#"{"query":"更新日期"}"#)),
        ok_stream(text_stream(CHILD_TEXT)),
    ]);
    let (root, workspace, agents, config) =
        prepare_root("call-ids", "[subagents]\nenabled = true\n");
    let mut host = Host::start(&workspace, &agents, &config);
    handshake(
        &mut host,
        &server,
        json!([{"type": "function", "function": {"name": "web_search"}}]),
        None,
    );
    let response = host.request(
        "subagent.run",
        json!({"agent_type": "explore", "description": "检索", "prompt": "检索版本和更新日期。"}),
    );
    host.shutdown();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(response["result"]["output"], CHILD_TEXT, "{response}");
    assert_eq!(host.batches.len(), 2);
    let requests = server.requests.lock().unwrap();
    assert!(requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "web_search"));
    let messages = requests[2]["messages"].as_array().unwrap();
    let calls: Vec<_> = messages
        .iter()
        .filter_map(|message| message.pointer("/tool_calls/0/id").and_then(Value::as_str))
        .collect();
    let results: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| {
            assert_eq!(message["content"], TOOL_OUTPUT);
            message["tool_call_id"].as_str().unwrap()
        })
        .collect();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0], calls[1]);
    assert_eq!(calls, results);
}

#[test]
fn subagent_usage_accumulates_per_model_turn() {
    let server = StubServer::spawn(vec![
        // 仅后段补输出：保留前段输入与缓存。
        ok_stream(with_usage_snapshots(
            tool_call_stream("bash", r#"{"command":"cat a.py"}"#),
            &[(100, 1, 40), (0, 10, 0)],
        )),
        // 快照增长后重复最终快照：取最新非零值，不叠加。
        ok_stream(with_usage_snapshots(
            tool_call_stream("bash", r#"{"command":"cat b.py"}"#),
            &[(120, 10, 0), (200, 20, 5), (200, 20, 5)],
        )),
        ok_stream(with_usage_snapshots(
            text_stream(CHILD_TEXT),
            &[(150, 30, 0), (150, 60, 0), (150, 60, 0)],
        )),
    ]);
    let (root, workspace, agents, config) =
        prepare_root("usage-turns", "[subagents]\nenabled = true\n");
    let mut host = Host::start(&workspace, &agents, &config);
    handshake(
        &mut host,
        &server,
        json!([{"type": "function", "function": {"name": "bash"}}]),
        None,
    );
    let response = host.request(
        "subagent.run",
        json!({"agent_type": "review", "description": "读两处", "prompt": "读取 a.py 与 b.py。"}),
    );
    host.shutdown();
    let _ = std::fs::remove_dir_all(&root);

    assert!(response.get("error").is_none(), "子任务应成功：{response}");
    let usage = &response["result"]["task"]["usage"];
    assert_eq!(usage["input_tokens"], 450, "输入用量应逐轮合并后累加：{usage}");
    assert_eq!(usage["output_tokens"], 90, "输出用量应逐轮合并后累加：{usage}");
    assert_eq!(
        usage["cached_input_tokens"], 45,
        "缓存命中应单独合并后累加：{usage}"
    );
    assert_eq!(usage["model_turns"], 3);
    assert_eq!(usage["tool_calls"], 2);

    let completed = host.notifications("subagent.event", Some("subagent.task.completed"));
    assert_eq!(completed.len(), 1, "应恰好有一次任务完成事件");
    let event_usage = &completed[0]["params"]["payload"]["result"]["usage"];
    assert_eq!(
        event_usage, usage,
        "完成事件与宿主入口返回的任务结果必须使用同一份用量"
    );

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        assert_eq!(
            request["stream_options"]["include_usage"], true,
            "子代理请求必须显式索要流式用量：{request}"
        );
    }
}

#[test]
fn child_failure_keeps_usage_and_redacts_gateway_detail() {
    let body = r#"{"error":{"message":"invalid_tool_state Bearer synthetic-secret-123456"}}"#;
    let server = StubServer::spawn(vec![
        ok_stream(with_usage_snapshots(
            tool_call_stream("bash", r#"{"command":"cat a.txt"}"#),
            &[(120, 12, 64)],
        )),
        Reply::Raw(format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )),
    ]);
    let (root, workspace, agents, config) =
        prepare_root("failure-detail", "[subagents]\nenabled = true\n");
    let mut host = Host::start(&workspace, &agents, &config);
    handshake(
        &mut host,
        &server,
        json!([{"type": "function", "function": {"name": "bash"}}]),
        Some(1),
    );
    let response = host.request(
        "subagent.run",
        json!({"agent_type": "review", "description": "读取", "prompt": "读取文件。"}),
    );
    host.shutdown();
    let _ = std::fs::remove_dir_all(&root);
    let failed = host.notifications("subagent.event", Some("subagent.task.failed"));
    let payload = &failed[0]["params"]["payload"];
    assert_eq!(payload["result"]["usage"]["input_tokens"], 120);
    assert_eq!(payload["result"]["usage"]["output_tokens"], 12);
    assert_eq!(payload["result"]["usage"]["cached_input_tokens"], 64);
    assert_eq!(payload["result"]["usage"]["model_turns"], 2);
    assert_eq!(payload["result"]["usage"]["tool_calls"], 1);
    let errors = host.notifications(omnicrawl_ipc::bridge::method::TURN_MODEL_REQUEST_ERROR, None);
    assert_eq!(errors.len(), 1);
    for value in [&response["error"], payload, &errors[0]["params"]] {
        let text = value.to_string();
        assert!(text.contains("invalid_tool_state"), "{text}");
        assert!(!text.contains("synthetic-secret"));
    }
}

#[test]
fn custom_subagent_model_is_reloaded_between_calls() {
    let server = StubServer::spawn(vec![ok_stream(text_stream(CHILD_TEXT)); 3]);
    let other = StubServer::spawn(vec![ok_stream(text_stream(CHILD_TEXT))]);
    let (root, workspace, agents, config) =
        prepare_root("custom-model", "[subagents]\nenabled = true\n");
    let profile = format!(
        "[llm.profiles.primary]\nprovider = 'openai'\nbase_url = '{}'\napi_key = '{TEST_KEY}'\n\
         [llm.profiles.openai-main3]\nprovider = 'openai'\nbase_url = '{}'\napi_key = '{TEST_KEY}'\n",
        server.addr, other.addr
    );
    std::fs::write(config.with_file_name("config.toml"), profile).unwrap();
    std::fs::write(
        config.with_file_name("models.toml"),
        "version = 1\n[models.openai-main]\ndisplay_name = 'DeepSeek'\nprofile = 'primary'\n\
         model_id = 'auto/deepseek-v4.1-flash'\nprotocol = 'openai_chat_completions'\n\
         [models.openai-main3]\ndisplay_name = 'DeepSeek'\nprofile = 'openai-main3'\n\
         model_id = 'auto/deepseek-v4.1-flash'\nprotocol = 'openai_chat_completions'\n",
    )
    .unwrap();
    let active = root.join("active");
    let project = active.join(".omnicrawl/agents");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("proofreader.md"),
        agent_definition().replace("name: review", "name: proofreader"),
    )
    .unwrap();
    let mut host = Host::start(&workspace, &agents, &config);
    let tools = json!([{"type": "function", "function": {"name": "bash"}}]);
    let init = host.request("initialize", json!({
        "protocol_version": "1.0",
        "client": {"name": "subagent-e2e", "version": "0.1.0"},
        "model": model_block(&server, tools, None),
        "session": {"root": root.join("sessions"), "workspace_root": active},
    }));
    assert!(init.get("result").is_some(), "{init}");
    for (selection, target, expected_model) in [
        ("child-model", &server, "child-model"),
        ("openai-main", &server, "auto/deepseek-v4.1-flash"),
        ("openai-main3", &other, "auto/deepseek-v4.1-flash"),
        ("inherit", &server, "stub-model"),
    ] {
        let settings = format!(
            "[subagents]\nenabled = true\n[subagents.models.proofreader]\nmodel = \"{selection}\"\n"
        );
        std::fs::write(&config, settings).unwrap();
        let response = host.request("subagent.run", json!({
            "agent_type": "proofreader", "description": "校对", "prompt": "校对文档。"
        }));
        assert!(response.get("error").is_none(), "{response}");
        let request = target.requests.lock().unwrap().pop().expect(selection);
        assert_eq!(request["model"], expected_model, "{selection}");
        assert!(server.requests.lock().unwrap().is_empty(), "{selection}");
        assert!(other.requests.lock().unwrap().is_empty(), "{selection}");
    }
    host.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn two_subagent_calls_in_one_batch_run_concurrently() {
    // 同一个助手消息里的两次调用各自成批：两个批次号、两个窗口，互不影响。
    let first = json!({
        "action": "run",
        "tasks": [{
            "description": "第一个",
            "prompt": "读一下 a.py",
            "subagent_type": "review",
        }],
    })
    .to_string();
    let second = json!({
        "action": "run",
        "tasks": [{
            "description": "第二个",
            "prompt": "读一下 b.py",
            "subagent_type": "review",
        }],
    })
    .to_string();
    let server = StubServer::spawn(vec![
        ok_stream(multi_tool_call_stream(&[
            ("subagent", first.as_str()),
            ("subagent", second.as_str()),
        ])),
        Reply::AlwaysText(CHILD_TEXT.to_string()),
    ]);
    let (root, workspace, agents, config) =
        prepare_root("parallel", "[subagents]
enabled = true
");

    let mut host = Host::start(&workspace, &agents, &config);
    handshake(
        &mut host,
        &server,
        json!([
            {"type": "function", "function": {"name": "bash"}},
            {"type": "function", "function": {"name": "subagent"}}
        ]),
        None,
    );

    let finished = host.run_turn("并行看两个文件");
    host.shutdown();

    assert_eq!(finished.len(), 1, "应恰好收到一次 turn.finished");

    // 两次调用 = 两个独立的批次窗口，各有一份开始与完成事件。
    let started = host.notifications("subagent.event", Some("subagent.task.started"));
    let completed = host.notifications("subagent.event", Some("subagent.task.completed"));
    assert_eq!(started.len(), 2, "两个子代理都应发出开始事件");
    assert_eq!(completed.len(), 2, "两个子代理都应发出完成事件");

    let batches = host.notifications("subagent.event", Some("subagent.batch.created"));
    assert_eq!(batches.len(), 2, "每次调用各开一个批次（=一个窗口）");
    let first_batch = batches[0]["params"]["payload"]["batch_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let second_batch = batches[1]["params"]["payload"]["batch_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_ne!(first_batch, second_batch, "两次调用必须是不同批次");

    // 两个子回合的请求都真的发过，且各带自己的任务文本。
    let requests = server.requests.lock().expect("请求锁").clone();
    let child_requests: Vec<String> = requests
        .iter()
        .map(|item| serde_json::to_string(item).unwrap_or_default())
        .filter(|text| text.contains("subagent_task"))
        .collect();
    assert_eq!(child_requests.len(), 2, "两个子回合各发一次请求");
    assert!(
        child_requests.iter().any(|text| text.contains("读一下 a.py")),
        "第一个子代理的请求应该发出去"
    );
    assert!(
        child_requests.iter().any(|text| text.contains("读一下 b.py")),
        "第二个子代理的请求应该发出去"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn worktree_isolation_creates_and_reports_isolated_workspace() {
    let tool_arguments = json!({
        "action": "run",
        "tasks": [{
            "description": "写点东西",
            "prompt": "在隔离区里读一下 a.txt",
            "subagent_type": "writer",
        }],
    })
    .to_string();
    let server = StubServer::spawn(vec![
        ok_stream(tool_call_stream("subagent", &tool_arguments)),
        ok_stream(tool_call_stream("bash", "{\"command\":\"cat a.txt\"}")),
        ok_stream(text_stream(CHILD_TEXT)),
        ok_stream(text_stream(PARENT_TEXT)),
    ]);
    // 工作区本身必须是 git 仓库：worktree 隔离要基于它建。
    let root = std::env::temp_dir().join(format!("omnicrawl-subagent-wt-{}", std::process::id()));
    let workspace = root.join("ws");
    let agents = root.join("home").join(".OmniCrawl").join("agents");
    let config = root.join("home").join(".OmniCrawl").join("subagents.toml");
    std::fs::create_dir_all(&workspace).expect("建工作区");
    std::fs::create_dir_all(&agents).expect("建定义目录");
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "test"],
    ] {
        let output = std::process::Command::new("git")
            .args(&args)
            .current_dir(&workspace)
            .output()
            .expect("git 可执行");
        assert!(output.status.success(), "git {args:?} 失败");
    }
    std::fs::write(
        workspace.join("a.txt"),
        "one
",
    )
    .expect("写文件");
    let output = std::process::Command::new("git")
        .args(["add", "-A"])
        .current_dir(&workspace)
        .output()
        .expect("git add");
    assert!(output.status.success());
    let output = std::process::Command::new("git")
        .args(["commit", "-q", "-m", "init"])
        .current_dir(&workspace)
        .output()
        .expect("git commit");
    assert!(output.status.success());
    std::fs::write(
        agents.join("writer.md"),
        "---
name: writer
description: 写手
model: inherit
permissionMode: standard
isolation: worktree
tools:
  - bash
  - write_file
---
你是写手子代理。
",
    )
    .expect("写定义");
    std::fs::write(
        &config,
        "[subagents]
enabled = true
allow_worktree = true
allow_standard_agent = true
",
    )
    .expect("写配置");

    let mut host = Host::start(&workspace, &agents, &config);
    handshake(
        &mut host,
        &server,
        json!([
            {"type": "function", "function": {"name": "bash"}},
            {"type": "function", "function": {"name": "write_file"}},
            {"type": "function", "function": {"name": "subagent"}}
        ]),
        None,
    );

    let finished = host.run_turn("写点东西");
    host.shutdown();

    assert_eq!(finished.len(), 1, "应恰好收到一次 turn.finished");

    // 1. 子代理的工具批次带着隔离根，且根落在托管根下。
    let isolated: Vec<&(String, Vec<String>, Option<String>)> = host
        .batches
        .iter()
        .filter(|(_, _, root)| root.is_some())
        .collect();
    let observed = server.requests.lock().expect("请求锁").clone();
    let tool_notes: Vec<String> = observed
        .iter()
        .flat_map(|request| {
            request["messages"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|message| message["role"] == "tool")
                .filter_map(|message| message["content"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        !isolated.is_empty(),
        "worktree 子任务的批次应带隔离根；事件={:?}；批次={:?}；结局={}；工具观察={:?}",
        host.events
            .iter()
            .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("subagent.event"))
            .filter_map(|frame| serde_json::to_string(&frame["params"]).ok())
            .collect::<Vec<_>>(),
        host.batches,
        finished[0]["params"]["final_text"],
        tool_notes,
    );
    let isolated_root = isolated[0].2.clone().unwrap_or_default();
    assert!(
        isolated_root.contains("agent-worktrees") && isolated_root.contains("sw-"),
        "隔离根应在托管根下：{isolated_root}"
    );

    // 2. 隔离区在磁盘上真的建起来了，元数据按 agent_isolation 的格式落盘。
    let host_root = workspace
        .parent()
        .map(|parent| parent.join("home"))
        .unwrap_or_else(|| workspace.join("home"))
        .join(".omnicrawl")
        .join("agent-worktrees");
    let entries: Vec<String> = std::fs::read_dir(&host_root)
        .map(|items| {
            items
                .flatten()
                .map(|item| item.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        entries
            .iter()
            .any(|name| name.starts_with("sw-") && name.ends_with(".json")),
        "应有隔离元数据：{entries:?}"
    );

    // 3. 主回合的观察里带上了 worktree 产物摘要（分支名）。
    let requests = server.requests.lock().expect("请求锁").clone();
    let parent_payload = serde_json::to_string(&requests[requests.len() - 1]).unwrap_or_default();
    assert!(
        parent_payload.contains("omnicrawl/subagent/"),
        "父回合应看到隔离分支：{parent_payload}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// 一次调用派发多个任务：同一次 `subagent_run` 里的每个任务各跑一个子回合，
/// 共用同一个批次号，且批次收尾事件恰好在全部任务落定后才发一次。
///
/// 判据：
/// 1. 只开一个批次（一个窗口），`batch.created` 带 `task_count=2`；
/// 2. 两个任务各发一次 `task.started` 与 `task.completed`，任务号互不相同；
/// 3. 父回合拿到的工具观察里两个任务的摘要都在；
/// 4. `batch.finished` 恰好一次，且在两个 `task.completed` 之后。
#[test]
fn one_call_dispatches_multiple_tasks() {
    let tool_arguments = json!({
        "action": "run",
        "tasks": [
            {
                "description": "第一个",
                "prompt": "读一下 a.py",
                "subagent_type": "review",
            },
            {
                "description": "第二个",
                "prompt": "读一下 b.py",
                "subagent_type": "review",
            },
        ],
    })
    .to_string();
    let server = StubServer::spawn(vec![
        ok_stream(tool_call_stream("subagent", &tool_arguments)),
        Reply::AlwaysText(CHILD_TEXT.to_string()),
    ]);
    let (root, workspace, agents, config) = prepare_root("multi", "[subagents]
enabled = true
");

    let mut host = Host::start(&workspace, &agents, &config);
    handshake(
        &mut host,
        &server,
        json!([
            {"type": "function", "function": {"name": "bash"}},
            {"type": "function", "function": {"name": "subagent"}}
        ]),
        None,
    );

    let finished = host.run_turn("同时看两个文件");
    host.shutdown();

    assert_eq!(finished.len(), 1, "应恰好收到一次 turn.finished");

    let created = host.notifications("subagent.event", Some("subagent.batch.created"));
    assert_eq!(created.len(), 1, "一次调用只开一个批次");
    assert_eq!(
        created[0]["params"]["payload"]["task_count"], 2,
        "批次创建事件要报任务条数：{}",
        created[0]
    );

    let started = host.notifications("subagent.event", Some("subagent.task.started"));
    let completed = host.notifications("subagent.event", Some("subagent.task.completed"));
    assert_eq!(started.len(), 2, "两个任务各发一次开始事件");
    assert_eq!(completed.len(), 2, "两个任务各发一次完成事件");
    let task_ids: Vec<&str> = started
        .iter()
        .filter_map(|frame| frame["params"]["payload"]["task_id"].as_str())
        .collect();
    assert_ne!(task_ids[0], task_ids[1], "两个任务必须各有自己的任务号");

    // 收尾事件恰好一次，且排在两次完成之后（早发会让窗口在剩下的任务还在跑时关掉）。
    let events = host.notifications("subagent.event", None);
    let finished_at = events
        .iter()
        .position(|frame| {
            frame["params"]["name"].as_str() == Some("subagent.batch.finished")
        })
        .expect("应有批次收尾事件");
    let last_completed_at = events
        .iter()
        .rposition(|frame| {
            frame["params"]["name"].as_str() == Some("subagent.task.completed")
        })
        .expect("应有任务完成事件");
    assert!(
        finished_at > last_completed_at,
        "批次收尾必须在最后一个任务落定之后"
    );
    assert_eq!(
        events
            .iter()
            .filter(|frame| frame["params"]["name"].as_str() == Some("subagent.batch.finished"))
            .count(),
        1,
        "批次收尾事件只该发一次"
    );

    // 父回合的工具观察是整批摘要：两个任务的描述都在里面。
    let requests = server.requests.lock().expect("请求锁").clone();
    let parent = &requests[requests.len() - 1];
    let observation = parent["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|message| message["role"] == "tool"))
        .and_then(|message| message["content"].as_str())
        .expect("父回合应有工具观察");
    for expected in ["第一个", "第二个"] {
        assert!(
            observation.contains(expected),
            "父回合观察应含 {expected}：{observation}"
        );
    }
    assert!(
        observation.matches("\"status\": \"completed\"").count() >= 2,
        "两个任务都该在观察里报 completed：{observation}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `computer_use` 的端到端验收：主回合调用它 → 内核跑专职子代理 → 折回主回合。
///
/// 判据：
/// 1. `computer_use` 不占宿主批次（宿主收到的每批都没有它）；
/// 2. 子代理内部的桌面工具调用走宿主，`turn_id` 带 `computer-use-` 前缀（免审批据）；
/// 3. 子代理的 system 提示是专职定义那份，工具面被收窄到桌面工具；
/// 4. 子代理收尾 JSON 里的 `blocked` 被投影成 `status=blocked` 而非错误；
/// 5. 它不受 `[subagents] enabled` 管辖：这里 `subagents` 是关闭的。
#[test]
fn computer_use_runs_dedicated_subagent_without_subagents_switch() {
    // 子代理总开关关闭，但 computer_use 打开：桌面能力应当照常可用。
    let root =
        std::env::temp_dir().join(format!("omnicrawl-computer-use-e2e-{}", std::process::id()));
    let workspace = root.join("ws");
    let home = root.join("home");
    let agents = home.join(".OmniCrawl").join("agents");
    std::fs::create_dir_all(&workspace).expect("建工作区");
    std::fs::create_dir_all(&agents).expect("建定义目录");
    // 专职定义：这里自己写一份，避免依赖二进制旁是否有模板目录。
    std::fs::write(
        agents.join("computer-use.md"),
        "---\nname: computer-use\ndescription: 桌面操作\nmodel: stub-child\npermissionMode: standard\nisolation: shared\n---\n你是桌面操作子代理。\n",
    )
    .expect("写专职定义");
    std::fs::write(
        home.join(".OmniCrawl").join("subagents.toml"),
        "[subagents]\nenabled = false\n",
    )
    .expect("写子代理配置（关闭）");
    std::fs::write(
        home.join(".OmniCrawl").join("config.toml"),
        "[computer_use]\nenabled = true\ntimeout_seconds = 120\n",
    )
    .expect("写 computer_use 配置");

    let child_report = "{\"status\": \"blocked\", \"summary\": \"找不到保存按钮\", \
                        \"obstacle\": \"窗口高度不足\", \"screenshots\": [\"shot.png\"]}";
    let server = StubServer::spawn(vec![
        ok_stream(tool_call_stream(
            "computer_use",
            "{\"prompt\":\"在记事本里保存文件\",\"timeout_seconds\":60}",
        )),
        ok_stream(tool_call_stream(
            "windows_input",
            "{\"action\":\"click\",\"x\":10,\"y\":20}",
        )),
        ok_stream(text_stream(child_report)),
        ok_stream(text_stream(PARENT_TEXT)),
    ]);

    let mut host = Host::start(&workspace, &agents, &home.join(".OmniCrawl"));
    handshake(
        &mut host,
        &server,
        json!([
            {"type": "function", "function": {"name": "windows_input"}},
            {"type": "function", "function": {"name": "windows_screenshot"}},
            {"type": "function", "function": {"name": "computer_use"}}
        ]),
        None,
    );

    let finished = host.run_turn("帮我点一下保存");
    host.shutdown();

    assert_eq!(finished.len(), 1, "应恰好收到一次 turn.finished");
    assert_eq!(
        finished[0]["params"]["final_text"].as_str().unwrap(),
        PARENT_TEXT
    );

    // 1. computer_use 由内核自持，绝不进宿主批次。
    for (turn_id, names, _root) in &host.batches {
        assert!(
            !names.iter().any(|name| name == "computer_use"),
            "computer_use 不该出现在宿主批次里：{turn_id} {names:?}"
        );
    }

    // 2. 子代理的桌面调用走宿主，turn_id 带专用前缀（免审批的依据）。
    assert!(
        host.batches
            .iter()
            .any(|(turn_id, names, _)| turn_id.starts_with("computer-use-")
                && names.iter().any(|name| name == "windows_input")),
        "子代理的 windows_input 应以 computer-use- 前缀落到宿主：{:?}",
        host.batches
    );

    let requests = server.requests.lock().expect("请求锁").clone();
    // 3. 子回合的请求带专职提示词，且工具面收窄。
    let child_request = requests
        .iter()
        .find(|value| {
            serde_json::to_string(value)
                .unwrap_or_default()
                .contains("你是桌面操作子代理")
        })
        .expect("应当存在一次带专职系统提示的子回合请求")
        .clone();
    let child_text = serde_json::to_string(&child_request).unwrap_or_default();
    assert!(
        !child_text.contains("\"computer_use\""),
        "子代理工具面不该包含 computer_use 本身：{child_text}"
    );
    assert!(
        child_text.contains("windows_input"),
        "子代理工具面应包含桌面工具：{child_text}"
    );
    assert!(
        child_text.contains("stub-child"),
        "定义里的模型应当生效：{child_text}"
    );
    // 继承默认开：子回合应带上父代理本轮的用户消息，而不是只拿到一条 prompt。
    assert!(
        child_text.contains("帮我点一下保存"),
        "子代理默认应继承父代理的对话：{child_text}"
    );

    // 4. blocked 是业务结果而非错误：父回合的观察里必须看得到 summary 与截图路径。
    let parent_text = serde_json::to_string(&requests[requests.len() - 1]).unwrap_or_default();
    assert!(
        parent_text.contains("blocked"),
        "父回合应看到 blocked 状态：{parent_text}"
    );
    assert!(
        parent_text.contains("找不到保存按钮"),
        "父回合应看到 summary：{parent_text}"
    );
    assert!(
        parent_text.contains("窗口高度不足"),
        "父回合应看到阻塞点：{parent_text}"
    );
    assert!(
        parent_text.contains("shot.png"),
        "父回合应看到截图路径：{parent_text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// 子代理的模型请求带自动重试：一次 5xx 之后同一子回合要能自愈。
///
/// 判据：
/// 1. 子任务最终 `completed`（不是 `SUBAGENT_MODEL_ERROR`）；
/// 2. 子回合确实发出了两次请求（失败一次 + 重试一次）；
/// 3. 重试进度以 `subagent.retry` 事件外发，且**不**以主会话的 `turn.retry_status` 出现；
/// 4. 父回合拿到的子任务观察是子 Agent 的收尾文本。
#[test]
fn transient_subagent_model_error_is_retried() {
    let tool_arguments = json!({
        "action": "run",
        "tasks": [{
            "description": "看代码",
            "prompt": "读一下 a.py",
            "subagent_type": "review",
        }],
    })
    .to_string();
    let server = StubServer::spawn(vec![
        ok_stream(tool_call_stream("subagent", &tool_arguments)),
        Reply::Raw(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        ),
        ok_stream(text_stream(CHILD_TEXT)),
        ok_stream(text_stream(PARENT_TEXT)),
    ]);
    let (root, workspace, agents, config) = prepare_root("retry", "[subagents]\nenabled = true\n");

    let mut host = Host::start(&workspace, &agents, &config);
    handshake(
        &mut host,
        &server,
        json!([
            {"type": "function", "function": {"name": "bash"}},
            {"type": "function", "function": {"name": "subagent"}}
        ]),
        Some(3),
    );

    let finished = host.run_turn("帮我评审");
    host.shutdown();

    assert_eq!(finished.len(), 1, "应恰好收到一次 turn.finished");
    assert_eq!(
        finished[0]["params"]["final_text"].as_str().unwrap(),
        PARENT_TEXT,
        "子回合自愈后父回合应正常收尾"
    );

    // 1. 子任务完成而不是失败。
    let completed = host.notifications("subagent.event", Some("subagent.task.completed"));
    let failed = host.notifications("subagent.event", Some("subagent.task.failed"));
    assert_eq!(completed.len(), 1, "一次瞬时失败之后子任务应完成：{failed:?}");
    assert!(failed.is_empty(), "不该有失败事件：{failed:?}");

    // 2. 子回合发了两次请求（第一次 503，第二次成功）。
    let requests = server.requests.lock().expect("请求锁").clone();
    let child_requests = requests
        .iter()
        .filter(|value| {
            serde_json::to_string(value)
                .unwrap_or_default()
                .contains("subagent_task")
        })
        .count();
    assert_eq!(
        child_requests, 2,
        "子回合应重试一次（失败 1 次 + 成功 1 次），实际 {child_requests}"
    );

    // 3. 重试进度走子代理事件，不占主会话的状态行。
    let retries = host.notifications("subagent.event", Some("subagent.retry"));
    assert_eq!(retries.len(), 1, "应有一条子代理重试事件");
    assert!(
        host.notifications("turn.retry_status", None).is_empty(),
        "子代理重试不该写进主会话状态行"
    );

    // 4. 父回合看到的是子 Agent 的收尾文本。
    let parent_request = serde_json::to_string(&requests[requests.len() - 1]).unwrap_or_default();
    assert!(
        parent_request.contains(CHILD_TEXT),
        "父回合应带回子任务结果：{parent_request}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// 重试次数用尽仍在失败时，子任务以 `SUBAGENT_MODEL_ERROR` 收尾，且请求次数等于上限。
#[test]
fn subagent_model_error_stops_at_retry_limit() {
    let tool_arguments = json!({
        "action": "run",
        "tasks": [{
            "description": "看代码",
            "prompt": "读一下 a.py",
            "subagent_type": "review",
        }],
    })
    .to_string();
    let failure = || {
        Reply::Raw(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        )
    };
    let server = StubServer::spawn(vec![
        ok_stream(tool_call_stream("subagent", &tool_arguments)),
        failure(),
        failure(),
        failure(),
        ok_stream(text_stream(PARENT_TEXT)),
    ]);
    let (root, workspace, agents, config) =
        prepare_root("retry-limit", "[subagents]\nenabled = true\n");

    let mut host = Host::start(&workspace, &agents, &config);
    handshake(
        &mut host,
        &server,
        json!([
            {"type": "function", "function": {"name": "bash"}},
            {"type": "function", "function": {"name": "subagent"}}
        ]),
        Some(2),
    );

    let finished = host.run_turn("帮我评审");
    host.shutdown();

    assert_eq!(finished.len(), 1, "父回合本身仍应正常收尾");

    // 上限 2 次：子回合恰好发两次请求，然后放弃。
    let requests = server.requests.lock().expect("请求锁").clone();
    let child_requests = requests
        .iter()
        .filter(|value| {
            serde_json::to_string(value)
                .unwrap_or_default()
                .contains("subagent_task")
        })
        .count();
    assert_eq!(child_requests, 2, "请求次数应等于重试上限");

    let failed = host.notifications("subagent.event", Some("subagent.task.failed"));
    assert_eq!(failed.len(), 1, "重试用尽后子任务应失败");
    let payload = &failed[0]["params"]["payload"];
    assert_eq!(
        payload["error"]["code"], "SUBAGENT_MODEL_ERROR",
        "失败码应指出模型请求失败：{payload}"
    );
    let message = payload["error"]["message"].as_str().unwrap();
    assert!(message.contains("重试上限"), "{message}");
    assert!(message.contains("HTTP 500"), "{message}");
    assert_eq!(payload["result"]["usage"]["model_turns"], 1);
    assert_eq!(payload["result"]["usage"]["tool_calls"], 0);

    let _ = std::fs::remove_dir_all(&root);
}
