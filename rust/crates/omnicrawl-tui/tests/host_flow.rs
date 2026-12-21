//! 宿主侧流程：用脚本化的假内核驱动 `App`，钉住握手、回合提交、工具批次与审批应答。
//!
//! 假内核是一对管道：往写端喂帧，宿主回出去的每一帧都记在写端旁边。管道保持打开，
//! 因此不会出现「脚本读完 = 内核退出」的假信号。

use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use serde_json::{json, Value};

use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_config::core::settings::load_feature_enabled;
use omnicrawl_config::features::advisor::AdvisorConfig;
use omnicrawl_ipc::{Frame, Id};
use omnicrawl_tui::app::App;
use omnicrawl_tui::args::{ApprovalMode, Options};
use omnicrawl_tui::host::{Waiting, DENIED};
use omnicrawl_tui::kernel::KernelClient;
use omnicrawl_tui::state::Record;
use omnicrawl_tui::ui::settings::ROW_ORDER;

#[path = "host_flow/session_cancel.rs"]
mod session_cancel;
#[path = "host_flow/interrupt.rs"]
mod interrupt;

/// 一个最小 PNG：签名对了就够 `read_image` 认格式。
const PNG_BYTES: &[u8] = &[0x89, b'P', b'N', b'G', 13, 10, 26, 10, 0, 0, 0, 0];

/// 等待条件的上限：假内核在本地，正常都在毫秒级完成。
const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<u8>>>);

impl Recorder {
    fn frames(&self) -> Vec<Frame> {
        let bytes = self.0.lock().expect("记录缓冲未被毒化").clone();
        String::from_utf8(bytes)
            .expect("帧是 UTF-8")
            .lines()
            .map(|line| Frame::parse(line).expect("宿主写出的必须是合法帧"))
            .collect()
    }

    fn response(&self, id: i64) -> Option<Frame> {
        self.frames()
            .into_iter()
            .find(|frame| frame.is_response() && frame.id() == Some(&Id::Number(id)))
    }
}

impl Write for Recorder {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("记录缓冲未被毒化")
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 假内核的输出流：按脚本吐字节，脚本读完就阻塞等更多输入，直到显式关闭。
///
/// 用自造读取器而不是管道，是为了让「脚本读完」和「内核退出」两件事分开：
/// 前者只是暂时没数据，后者是 `close()` 之后的 EOF。
struct ScriptState {
    script: Vec<u8>,
    position: usize,
    closed: bool,
}

#[derive(Clone)]
struct ScriptHandle {
    state: Arc<(Mutex<ScriptState>, Condvar)>,
}

impl ScriptHandle {
    fn new(script: &str) -> Self {
        Self {
            state: Arc::new((
                Mutex::new(ScriptState {
                    script: script.as_bytes().to_vec(),
                    position: 0,
                    closed: false,
                }),
                Condvar::new(),
            )),
        }
    }

    /// 追加要吐出的帧。
    fn feed(&self, script: &str) {
        let (lock, condvar) = &*self.state;
        let mut state = lock.lock().expect("脚本锁未被毒化");
        state.script.extend_from_slice(script.as_bytes());
        condvar.notify_all();
    }

    /// 关掉输出：读取端从此拿到 EOF，等价于内核进程退出。
    fn close(&self) {
        let (lock, condvar) = &*self.state;
        let mut state = lock.lock().expect("脚本锁未被毒化");
        state.closed = true;
        condvar.notify_all();
    }
}

impl Read for ScriptHandle {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let (lock, condvar) = &*self.state;
        let mut state = lock.lock().expect("脚本锁未被毒化");
        loop {
            if state.position < state.script.len() {
                let available = &state.script[state.position..];
                let count = available.len().min(buffer.len());
                buffer[..count].copy_from_slice(&available[..count]);
                state.position += count;
                return Ok(count);
            }
            if state.closed {
                return Ok(0);
            }
            state = condvar.wait(state).expect("脚本锁未被毒化");
        }
    }
}

/// 用户配置文件的互斥锁：多个用例都会读写 `~/.OmniCrawl/config.toml`，并行跑会互相
/// 覆盖或删掉对方写进去的内容（无配置时 Drop 会删文件）。凡是要碰这份文件的用例都在
/// 这把锁内进行。
static USER_CONFIG_LOCK: Mutex<()> = Mutex::new(());

fn user_config_path() -> PathBuf {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    PathBuf::from(home).join(".OmniCrawl").join("config.toml")
}

/// 设置面板要求能读到 `[llm]`（`api_key`/`base_url`/`model`），否则面板打不开。
///
/// CI 的 runner 没有用户配置，本机却有；测试自己准备一份最小配置，两种环境才跑出同一件事。
/// 改动落在真实配置路径上，因此整段在 [`USER_CONFIG_LOCK`] 内串行，并在 Drop 里恢复现场。
struct LlmConfigGuard {
    path: PathBuf,
    previous: Option<String>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl LlmConfigGuard {
    fn install() -> Self {
        Self::install_with(
            "[llm]\napi_key = \"test-key\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"stub-model\"\n",
        )
    }

    /// 只给先写一份「没有 api_key」的模型配置：设置面板本身就是补 Key 的地方。
    fn install_without_api_key() -> Self {
        Self::install_with(
            "[llm]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"stub-model\"\n",
        )
    }

    fn install_with(contents: &str) -> Self {
        let lock = USER_CONFIG_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let path = user_config_path();
        let previous = std::fs::read_to_string(&path).ok();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, contents);
        Self {
            path,
            previous,
            _lock: lock,
        }
    }
}

impl Drop for LlmConfigGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(content) => {
                let _ = std::fs::write(&self.path, content);
            }
            None => {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

struct Harness {
    app: App,
    recorder: Recorder,
    script: ScriptHandle,
    /// 这一用例的工作区根：粘贴图片路径的用例要往里放图片文件。
    workspace: PathBuf,
}

impl Harness {
    fn start(script: &str, approval: ApprovalMode) -> Self {
        Self::start_with_timeout(script, approval, 120)
    }

    fn start_with_timeout(script: &str, approval: ApprovalMode, tool_timeout_seconds: i64) -> Self {
        Self::start_with_prompt(
            script,
            approval,
            tool_timeout_seconds,
            options(approval).system_prompt,
        )
    }

    /// 指定 system prompt 覆盖值的版本：`None` 表示不给 `--system-prompt`，
    /// 此时装配应当落到内置模板。
    fn start_with_prompt(
        script: &str,
        approval: ApprovalMode,
        tool_timeout_seconds: i64,
        system_prompt: Option<String>,
    ) -> Self {
        let handle = ScriptHandle::new(script);
        let recorder = Recorder::default();
        let kernel = KernelClient::from_streams(
            Box::new(BufReader::new(handle.clone())),
            Box::new(recorder.clone()),
        );
        let workspace = workspace_dir();
        std::fs::write(
            workspace.join("a.py"),
            "文件内容
第二行
",
        )
        .expect("写测试文件");
        let mut options = options(approval);
        options.tool_timeout_seconds = tool_timeout_seconds;
        options.system_prompt = system_prompt;
        let mut app = App::new(options, kernel, &workspace).expect("工具表应当构建成功");
        // 建议运行期来自本机配置（含旧决策开关的迁移结果）：用例需要确定性的提交时机，
        // 一律关掉；需要建议的用例自己按需注入。
        app.skill_suggest = None;
        app.suggest_keywords = None;
        Self {
            app,
            recorder,
            script: handle,
            workspace,
        }
    }

    /// 打开原生视觉的版本：粘贴图片路径要转成附件，前提是图片有去处。
    fn start_with_native_vision(script: &str, approval: ApprovalMode) -> Self {
        let mut harness = Self::start(script, approval);
        harness.app.options.native_vision = true;
        harness
    }

    /// 往假内核写帧（脚本或后续追加）。
    fn send(&mut self, script: &str) {
        self.script.feed(script);
    }

    /// 反复收帧直到条件成立；超时即失败并给出当时的界面状态。
    fn expect_ready(&mut self, mut ready: impl FnMut(&App) -> bool, message: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            self.app.drain_frames();
            if ready(&self.app) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{message}（当前记录：{:?}）",
                self.app.state.records
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// 等到宿主回了指定 id 的响应。
    fn expect_response(&mut self, id: i64) -> Frame {
        self.expect_response_within(id, WAIT)
    }

    /// 带自定义等待窗口的响应等待：真命令跑几秒的用例需要比默认 5 秒更宽的余量。
    fn expect_response_within(&mut self, id: i64, timeout: Duration) -> Frame {
        let deadline = Instant::now() + timeout;
        loop {
            self.app.drain_frames();
            if let Some(frame) = self.recorder.response(id) {
                return frame;
            }
            assert!(Instant::now() < deadline, "等待 id={id} 的响应超时");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// 关掉假内核：相当于内核进程退出。
    fn close_kernel(&mut self) {
        self.script.close();
    }

    fn press(&mut self, code: KeyCode) {
        self.app
            .handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn frames(&self) -> Vec<Frame> {
        self.recorder.frames()
    }
}

/// 每个用例一个干净的工作区：工具执行体真的会在这里读写文件。
///
/// 目录名带进程内的自增序号：用例是并行跑的，共用同一个目录会互相删掉
/// 对方的工作区（工具表构建因此随目录消失而失败）。
fn workspace_dir() -> PathBuf {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "omnicrawl-tui-host-flow-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("创建临时工作区");
    root
}

const TEST_KEY: &str = "test-key";

fn options(approval: ApprovalMode) -> Options {
    Options {
        kernel: Path::new("omnicrawl").to_path_buf(),
        model: "stub-model".to_string(),
        base_url: "http://127.0.0.1:1/v1".to_string(),
        api_key: TEST_KEY.to_string(),
        system_prompt: Some("你是测试助手。".to_string()),
        session_root: None,
        context_window_tokens: Some(128_000),
        approval,
        approval_from_cli: false,
        command_timeout_seconds: 360,
        tool_timeout_seconds: 120,
        native_vision: false,
        image_gen: Default::default(),
        advisor: Default::default(),
    }
}

const HANDSHAKE: &str =
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocol_version\":\"1.0\"}}\n";

fn tool_batch(id: i64, body: &str) -> String {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tool.batch\",\"params\":{body}}}\n")
}

/// 内核发来的 `context.prune` 请求：只在宿主声明了 `tool_call_prune` 能力时才会发。
fn context_prune(id: i64, task: &str, calls: &[(&str, &str)]) -> String {
    let groups: Vec<Value> = calls
        .iter()
        .map(|(call_id, tool)| {
            json!({
                "call_id": call_id,
                "tool": tool,
                "arguments": "{}",
                "ok": true,
                "output": "输出",
            })
        })
        .collect();
    let params = json!({"task": task, "groups": groups});
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"context.prune\",\"params\":{params}}}\n"
    )
}

#[test]
fn handshake_submits_turn_and_answers_tool_batch() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        7,
        "{\"turn_id\":\"t1\",\"step\":1,\"calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"echo 审批后执行\"},\"id\":\"c1\",\"function_name\":\"bash\"}]}",
    ));
    harness
        .send("{\"jsonrpc\":\"2.0\",\"method\":\"turn.delta\",\"params\":{\"text\":\"你好\"}}\n");

    // shell 命令在 manual 模式下要先弹审批，宿主还不该回响应。
    harness.expect_ready(|app| app.state.waiting().is_some(), "应停在审批面板");
    assert!(
        harness.recorder.response(7).is_none(),
        "审批未决定前不能回响应"
    );

    // 面板期间键盘归面板：先批准，整批观察按序回给内核。
    harness.press(KeyCode::Char('y'));
    let response = harness.expect_response(7);
    let observations = &response.result.expect("响应应带 result")["observations"];
    assert_eq!(observations.as_array().map(Vec::len), Some(1));
    let output = observations[0]["result"]["output"]
        .as_str()
        .unwrap_or_default();
    if output.contains("未找到可用的 Git Bash") {
        eprintln!("（本机没有 Git Bash：这一步只验证审批后确实派发了执行）");
        assert_eq!(observations[0]["result"]["ok"], false, "{observations}");
    } else {
        assert_eq!(observations[0]["result"]["ok"], true, "{observations}");
        assert!(output.contains("退出码：0"), "{output}");
    }
    assert_eq!(
        observations[0]["message"]["content"].as_str(),
        Some(output),
        "回填给模型的 tool 消息应当与结果一致"
    );
    assert!(
        harness.app.state.records.iter().any(|record| matches!(
            record,
            Record::Tool(card) if card.name == "bash"
        )),
        "应当留下 bash 工具卡：{:?}",
        harness.app.state.records
    );

    // 提交一个回合，验证 turn.submit 帧的形状。
    harness.app.state.composer.insert("问一句");
    harness.press(KeyCode::Enter);
    assert!(harness.app.state.turn.is_running(), "提交后应进入运行态");
    let submitted = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .expect("应发出 turn.submit");
    let params = submitted.params.clone().unwrap_or(Value::Null);
    assert_eq!(params["user_text"], "问一句");
    assert_eq!(params["turn_id"], "turn-1");

    // 流式增量进了消息流。
    harness.expect_ready(
        |app| {
            app.state
                .records
                .iter()
                .any(|record| matches!(record, Record::Assistant(text) if text.contains("你好")))
        },
        "正文增量应进入消息流",
    );
}

/// 子代理回合的工具批次照旧要执行并回填，但不许在主会话留下工具卡。
#[test]
fn subagent_turn_batches_stay_out_of_the_main_conversation() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        21,
        "{\"turn_id\":\"task-000000000001\",\"step\":1,\"calls\":[{\"name\":\"read\",\"arguments\":{\"path\":\"a.py\"},\"id\":\"c1\",\"function_name\":\"read\"}]}",
    ));

    let response = harness.expect_response(21);
    let observations = &response.result.expect("响应应带 result")["observations"];
    assert_eq!(observations.as_array().map(Vec::len), Some(1));
    assert_eq!(observations[0]["result"]["ok"], true, "{observations}");
    assert!(
        !harness
            .app
            .state
            .records
            .iter()
            .any(|record| matches!(record, Record::Tool(_))),
        "子代理的工具卡不该混进主会话：{:?}",
        harness.app.state.records
    );
}

/// manual 模式只对 shell 命令与 git 写操作弹确认：文件与搜索类工具直接执行。
#[test]
fn manual_mode_runs_file_and_search_tools_without_approval() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        12,
        "{\"turn_id\":\"t1\",\"step\":1,\"calls\":[{\"name\":\"read\",\"arguments\":{\"path\":\"a.py\"},\"id\":\"c1\",\"function_name\":\"read\"}]}",
    ));

    let response = harness.expect_response(12);
    let observations = &response.result.expect("响应应带 result")["observations"];
    assert_eq!(observations[0]["result"]["ok"], true, "{observations}");
    assert!(
        observations[0]["result"]["output"]
            .as_str()
            .unwrap_or_default()
            .starts_with("1: 文件内容"),
        "{observations}"
    );
    assert!(
        harness.app.state.waiting().is_none(),
        "文件类工具不该出现审批面板"
    );
}

/// 「确认执行，并且不再过问」：本批剩余的同名调用与后续批次都不再弹面板。
#[test]
fn remember_choice_skips_the_same_tool_for_the_rest_of_the_session() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        14,
        "{\"turn_id\":\"t1\",\"step\":1,\"calls\":[\
         {\"name\":\"bash\",\"arguments\":{\"command\":\"echo 第一个\"},\"id\":\"c1\",\"function_name\":\"bash\"},\
         {\"name\":\"bash\",\"arguments\":{\"command\":\"echo 第二个\"},\"id\":\"c2\",\"function_name\":\"bash\"}]}",
    ));
    harness.expect_ready(|app| app.state.waiting().is_some(), "应停在审批面板");
    // 面板默认落在「确认执行」，再按一次下键才是「并且不再过问」。
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Enter);

    let response = harness.expect_response(14);
    let observations = &response.result.expect("响应应带 result")["observations"];
    assert_eq!(
        observations.as_array().map(Vec::len),
        Some(2),
        "同名调用应一并放行：{observations}"
    );
    assert!(
        harness.app.state.skip_approval_tools().contains("bash"),
        "应当记下本会话不再过问 bash"
    );

    // 后续批次：bash 不再弹面板，直接执行。
    harness.send(&tool_batch(
        15,
        "{\"turn_id\":\"t1\",\"step\":2,\"calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"echo 第三个\"},\"id\":\"c3\",\"function_name\":\"bash\"}]}",
    ));
    harness.expect_response(15);
    assert!(
        harness.app.state.waiting().is_none(),
        "同一会话里 bash 不该再弹面板：{:?}",
        harness.app.state.waiting()
    );

    // 换一种 shell 工具照旧要问。
    harness.send(&tool_batch(
        16,
        "{\"turn_id\":\"t1\",\"step\":3,\"calls\":[{\"name\":\"powershell\",\"arguments\":{\"command\":\"Get-ChildItem\"},\"id\":\"c4\",\"function_name\":\"powershell\"}]}",
    ));
    harness.expect_ready(
        |app| matches!(app.state.waiting(), Some(Waiting::Approval(panel)) if panel.tool == "powershell"),
        "powershell 仍应要求确认",
    );
    harness.press(KeyCode::Char('n'));
    harness.expect_response(16);
}

/// 快捷键 `A` 与 `Y` 的分工：`Y` 只批准这一次，`A` 授权到本会话结束。
#[test]
fn approve_keys_differ_on_remembering_the_tool() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        17,
        "{\"turn_id\":\"t1\",\"step\":1,\"calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"echo 一次性\"},\"id\":\"c1\",\"function_name\":\"bash\"}]}",
    ));
    harness.expect_ready(|app| app.state.waiting().is_some(), "应停在审批面板");
    harness.press(KeyCode::Char('y'));
    harness.expect_response(17);
    assert!(
        harness.app.state.skip_approval_tools().is_empty(),
        "Y 不该记下任何工具：{:?}",
        harness.app.state.skip_approval_tools()
    );

    harness.send(&tool_batch(
        18,
        "{\"turn_id\":\"t1\",\"step\":2,\"calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"echo 仍然要问\"},\"id\":\"c2\",\"function_name\":\"bash\"}]}",
    ));
    harness.expect_ready(|app| app.state.waiting().is_some(), "Y 之后同类工具仍要确认");
    harness.press(KeyCode::Char('a'));
    harness.expect_response(18);
    assert!(harness.app.state.skip_approval_tools().contains("bash"));
}

#[test]
fn denial_reports_denied_and_kernel_close_keeps_the_scene_for_a_keypress() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        3,
        "{\"turn_id\":\"t1\",\"step\":1,\"calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"rm -rf /\"},\"id\":\"c9\",\"function_name\":\"bash\"}]}",
    ));
    harness.expect_ready(|app| app.state.waiting().is_some(), "应停在审批面板");

    harness.press(KeyCode::Char('n'));
    let response = harness.expect_response(3);
    let observations = &response.result.expect("响应应带 result")["observations"];
    assert_eq!(
        observations[0]["result"]["error_code"].as_str(),
        Some(DENIED)
    );

    // 关掉假内核等于内核退出：宿主收尾但停在界面保留现场，等用户按键才退。
    harness.close_kernel();
    harness.expect_ready(|app| app.kernel_lost, "内核退出后宿主应停在界面并留下报错");
    assert!(
        !harness.app.quit,
        "内核退出不该直接把界面带走（用户要先看清原因）"
    );
    assert!(!harness.app.state.turn.is_running());
    assert!(
        harness
            .app
            .state
            .status
            .as_deref()
            .is_some_and(|status| status.contains("按 Enter / Esc 退出")),
        "运行状态行应常显退出指引：{:?}",
        harness.app.state.status
    );
    assert!(
        harness.app.state.records.iter().any(|record| matches!(
            record,
            Record::Notice(text) | Record::Failure { message: text, .. }
                if text.contains("内核进程已退出")
        )),
        "应把内核退出写进消息流：{:?}",
        harness.app.state.records
    );
    assert!(
        harness
            .app
            .state
            .records
            .iter()
            .any(|record| matches!(record, Record::Notice(text) if text.contains("--resume"))),
        "应给出恢复会话的指引：{:?}",
        harness.app.state.records
    );
    // 内核已死：输入框不再收字，也不该再往死连接里发任何帧。
    let before = harness.frames().len();
    harness.press(KeyCode::Char('x'));
    harness.app.drain_frames();
    assert!(
        harness.app.state.composer.text().is_empty(),
        "输入框应被冻住"
    );
    assert_eq!(harness.frames().len(), before, "内核已退出，不该再发帧");
    // 一次按键放行退出。
    harness.press(KeyCode::Enter);
    harness.expect_ready(|app| app.quit, "按 Enter 后应退出");
}

#[test]
fn auto_mode_skips_approval_and_free_text_question_uses_composer() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        4,
        "{\"turn_id\":\"t1\",\"step\":1,\"calls\":[{\"name\":\"read\",\"arguments\":{\"path\":\"a.py\"},\"id\":\"c1\",\"function_name\":\"read\"}]}",
    ));

    // auto 模式不弹审批，直接执行并把真实内容回给内核。
    let first = harness.expect_response(4);
    let observations = &first.result.expect("响应应带 result")["observations"];
    assert_eq!(observations[0]["result"]["ok"], true, "{observations}");
    assert!(
        observations[0]["result"]["output"]
            .as_str()
            .unwrap_or_default()
            .starts_with("1: 文件内容"),
        "{observations}"
    );

    // 前一批回复之后内核才会发下一批（协议保证批次串行）。
    harness.send(&tool_batch(
        5,
        "{\"turn_id\":\"t1\",\"step\":2,\"calls\":[{\"name\":\"ask_user\",\"arguments\":{\"question\":\"补充点什么？\"},\"id\":\"c2\",\"function_name\":\"ask_user\"}]}",
    ));

    // 提问没有选项：用输入框回答。
    harness.expect_ready(
        |app| matches!(app.state.waiting(), Some(Waiting::Question(_))),
        "应停在提问面板",
    );
    harness.app.state.composer.insert("补充内容");
    harness.press(KeyCode::Enter);
    let second = harness.expect_response(5);
    let observations = &second.result.expect("响应应带 result")["observations"];
    assert_eq!(observations[0]["result"]["ok"], true);
    assert_eq!(observations[0]["result"]["output"], "补充内容");
}

#[test]
fn select_question_uses_arrow_keys_and_answers_with_option() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        6,
        "{\"turn_id\":\"t1\",\"step\":1,\"calls\":[{\"name\":\"ask_user\",\"arguments\":{\"question\":\"选哪个？\",\"kind\":\"select\",\"options\":[\"A\",\"B\"]},\"id\":\"c3\",\"function_name\":\"ask_user\"}]}",
    ));
    harness.expect_ready(
        |app| matches!(app.state.waiting(), Some(Waiting::Question(_))),
        "应停在提问面板",
    );

    let selected = |app: &App| match app.state.waiting() {
        Some(Waiting::Question(panel)) => panel.selected,
        other => panic!("应停在提问面板，实际：{other:?}"),
    };
    assert_eq!(selected(&harness.app), 0);
    harness.press(KeyCode::Down);
    assert_eq!(selected(&harness.app), 1, "下键应移动选择");

    harness.press(KeyCode::Enter);
    let response = harness.expect_response(6);
    let observations = &response.result.expect("响应应带 result")["observations"];
    assert_eq!(observations[0]["result"]["output"], "B");
}

/// 选中「我有自己的想法...」时答案取输入框（不是空选项，也不是面板上的固定文案）。
#[test]
fn custom_question_row_answers_with_the_composer_text() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        7,
        "{\"turn_id\":\"t1\",\"step\":1,\"calls\":[{\"name\":\"ask_user\",\"arguments\":{\"question\":\"给这个分支起个名字？\",\"kind\":\"select\",\"options\":[\"feature-a\",\"feature-b\"]},\"id\":\"c4\",\"function_name\":\"ask_user\"}]}",
    ));
    harness.expect_ready(
        |app| matches!(app.state.waiting(), Some(Waiting::Question(_))),
        "应停在提问面板",
    );

    // 输入框空着就选中自定义入口按回车：不该提交空答案。
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Enter);
    assert!(
        matches!(harness.app.state.waiting(), Some(Waiting::Question(_))),
        "输入框为空时不该作答"
    );

    harness.app.state.composer.insert("我自己起的名字");
    harness.press(KeyCode::Enter);
    let response = harness.expect_response(7);
    let observations = &response.result.expect("响应应带 result")["observations"];
    assert_eq!(observations[0]["result"]["ok"], true);
    assert_eq!(observations[0]["result"]["output"], "我自己起的名字");
}

/// 慢工具不能把回合挂死：超过批次截止时间后宿主必须按超时回观察。
#[test]
fn slow_tool_is_reaped_by_the_batch_deadline() {
    // 需要真的能起 bash；没有 Git Bash 的机器上换一种可观测的失败，不静默跳过。
    if omnicrawl_tui::tools::command::invocation("true", omnicrawl_tui::tools::command::Shell::Bash)
        .is_err()
    {
        eprintln!("跳过：本机没有可用的 Git Bash");
        return;
    }

    let mut harness = Harness::start_with_timeout(HANDSHAKE, ApprovalMode::Auto, 1);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        8,
        "{\"turn_id\":\"t1\",\"step\":1,\"calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"sleep 5\"},\"id\":\"c1\",\"function_name\":\"bash\"}]}",
    ));

    let response = harness.expect_response(8);
    let observations = &response.result.expect("响应应带 result")["observations"];
    let output = observations[0]["result"]["output"]
        .as_str()
        .unwrap_or_default();
    assert!(
        output.contains("工具执行超时"),
        "超时后应当回超时观察，而不是一直等：{output}"
    );
    assert!(output.contains("1"), "超时文案应带上设置的秒数：{output}");
    assert_eq!(observations[0]["result"]["ok"], false);
}

/// 同一批里按各调用的超时预算收口：没写 timeout_seconds 的调用仍受 tool_timeout_seconds
/// 约束，显式写更长预算的调用不能被批次默认超时误杀。
#[test]
fn explicit_tool_timeout_survives_the_batch_deadline() {
    if omnicrawl_tui::tools::command::invocation("true", omnicrawl_tui::tools::command::Shell::Bash)
        .is_err()
    {
        eprintln!("跳过：本机没有可用的 Git Bash");
        return;
    }

    let mut harness = Harness::start_with_timeout(HANDSHAKE, ApprovalMode::Auto, 1);
    harness.app.handshake().expect("握手应当成功");
    harness.send(&tool_batch(
        70,
        r#"{"turn_id":"t1","step":1,"calls":[{"name":"bash","arguments":{"command":"sleep 5"},"id":"c1","function_name":"bash"},{"name":"bash","arguments":{"command":"sleep 2 && echo per-call-ok","timeout_seconds":10},"id":"c2","function_name":"bash"}]}"#,
    ));

    let response = harness.expect_response_within(70, Duration::from_secs(15));
    let observations = response.result.expect("响应应带 result")["observations"]
        .as_array()
        .expect("observations 应当是数组")
        .clone();
    assert_eq!(observations.len(), 2, "{observations:?}");

    let timed_out = &observations[0]["result"];
    assert_eq!(
        timed_out["ok"], false,
        "普通调用应在默认 1 秒超时后失败：{timed_out}"
    );
    let output = timed_out["output"].as_str().unwrap_or_default();
    assert!(output.contains("超时"), "超时观察应说明原因：{output}");

    let explicit = &observations[1]["result"];
    assert_eq!(
        explicit["ok"], true,
        "显式 timeout_seconds=10 的调用应正常完成：{explicit}"
    );
    let output = explicit["output"].as_str().unwrap_or_default();
    assert!(output.contains("per-call-ok"), "应返回命令输出：{output}");
}

/// F8 只中断正在跑的工具：及时返回带用户中断含义、不可自动重试的失败观察，
/// 原回合保持运行，后续工具仍能继续执行。
#[test]
fn f8_interrupts_only_the_running_tool() {
    if omnicrawl_tui::tools::command::invocation("true", omnicrawl_tui::tools::command::Shell::Bash)
        .is_err()
    {
        eprintln!("跳过：本机没有可用的 Git Bash");
        return;
    }

    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    disable_suggestions(&mut harness);
    harness.app.state.composer.insert("跑一个长命令");
    harness.press(KeyCode::Enter);
    harness.expect_ready(|app| app.state.turn.is_running(), "提交后应进入运行态");
    harness.send(&tool_batch(
        20,
        r#"{"turn_id":"turn-1","step":1,"calls":[{"name":"bash","arguments":{"command":"sleep 30"},"id":"long","function_name":"bash"}]}"#,
    ));
    harness.expect_ready(
        |app| app.state.records.iter().any(|record| matches!(record, Record::Tool(_))),
        "应出现运行中的工具卡",
    );
    thread::sleep(Duration::from_millis(150));

    let started = Instant::now();
    harness.press(KeyCode::F(8));
    let response = harness.expect_response(20);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "F8 后应立刻收口工具观察，实际等了 {:?}",
        started.elapsed()
    );
    let observations = &response.result.expect("响应应带 result")["observations"];
    let result = &observations[0]["result"];
    assert_eq!(result["ok"], false, "中断应返回失败观察：{result}");
    assert_eq!(
        result["retryable"], false,
        "用户中断不可自动重试：{result}"
    );
    let output = result["output"].as_str().unwrap_or_default();
    assert!(
        ["中断", "取消", "中止"]
            .iter()
            .any(|word| output.contains(word)),
        "观察应带用户中断含义：{output}"
    );
    assert!(
        harness.app.state.turn.is_running(),
        "F8 只中断工具，原回合不应结束"
    );
    assert!(
        harness
            .frames()
            .iter()
            .all(|frame| frame.method() != Some("turn.cancel")),
        "F8 不应取消整个回合"
    );

    harness.send(&tool_batch(
        21,
        r#"{"turn_id":"turn-1","step":2,"calls":[{"name":"bash","arguments":{"command":"echo still-running"},"id":"after","function_name":"bash"}]}"#,
    ));
    let response = harness.expect_response(21);
    let observations = &response.result.expect("响应应带 result")["observations"];
    assert_eq!(
        observations[0]["result"]["ok"], true,
        "中断工具后原回合仍应能执行后续工具：{observations}"
    );
    let output = observations[0]["result"]["output"]
        .as_str()
        .unwrap_or_default();
    assert!(output.contains("still-running"), "{output}");
    assert!(harness.app.state.turn.is_running(), "原回合仍应继续运行");
}

/// 前台取消后、内核取消错误回来前连按 F6：只排一次「继续」，内核 ack 后只发一条
/// 新的含继续含义的 turn.submit，既不重发原消息，也不发送输入框里的草稿。
#[test]
fn f6_after_esc_queues_a_single_continue_turn() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    disable_suggestions(&mut harness);
    harness.app.state.composer.insert("原始任务内容");
    harness.press(KeyCode::Enter);
    harness.expect_ready(|app| app.state.turn.is_running(), "提交后应进入运行态");
    let submit = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .expect("应发出 turn.submit");
    let submit_id = submit.id().cloned().expect("turn.submit 应带 id");

    harness.press(KeyCode::Esc);
    assert!(
        harness
            .frames()
            .iter()
            .any(|frame| frame.method() == Some("turn.cancel")),
        "Esc 应请求内核取消前台回合"
    );
    harness.app.state.composer.set_text("草稿文字");
    for _ in 0..3 {
        harness.press(KeyCode::F(6));
    }
    harness.app.drain_frames();
    assert_eq!(
        harness
            .frames()
            .iter()
            .filter(|frame| frame.method() == Some("turn.submit"))
            .count(),
        1,
        "内核尚未收口原回合时不能发新的 turn.submit"
    );

    // 内核以取消错误收口原回合（ack）。
    harness.send(&format!(
        "{}\n",
        Frame::error_response(
            submit_id,
            omnicrawl_ipc::ErrorObject::new(
                omnicrawl_ipc::error_code::TURN_CANCELLED,
                "回合已取消。"
            )
        )
        .to_line()
    ));
    let deadline = Instant::now() + WAIT;
    loop {
        harness.app.drain_frames();
        if harness
            .frames()
            .iter()
            .filter(|frame| frame.method() == Some("turn.submit"))
            .count()
            >= 2
        {
            break;
        }
        assert!(Instant::now() < deadline, "内核 ack 后应发出继续回合");
        thread::sleep(Duration::from_millis(2));
    }
    for _ in 0..10 {
        harness.app.drain_frames();
        thread::sleep(Duration::from_millis(2));
    }

    let submissions: Vec<Frame> = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .collect();
    assert_eq!(
        submissions.len(),
        2,
        "连按 F6 只能产生一条新的 turn.submit：{submissions:?}"
    );
    let params = submissions[1].params.as_ref().expect("继续回合带参数");
    assert_eq!(params["resume"], json!(true), "新回合应是内核侧续跑：{params}");
    let text = params.get("user_text").and_then(Value::as_str).unwrap_or_default();
    assert!(text.is_empty(), "续跑不发任何合成提示词：{text}");
    assert!(!text.contains("原始任务内容"), "不能重发原消息：{text}");
    assert!(!text.contains("草稿文字"), "不能把草稿发出去：{text}");
}

#[test]
fn unsupported_model_reply_is_refused() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"model.reply\",\"params\":{\"turn_id\":\"t1\",\"messages\":[]}}\n",
    );
    let response = harness.expect_response(9);
    let error = response.error.expect("应回错误响应");
    assert_eq!(
        error.code, -32601,
        "内核自带 provider runtime 时宿主不代答模型"
    );
    assert!(error.message.contains("model.reply"), "{}", error.message);
}

/// 声明了 `tool_call_prune` 能力就必须实现 `context.prune`：漏了处理器会回 `-32601`，
/// 内核把该错误当成「宿主执行工具批次失败」直接中止整个回合（回归：TUI 曾只认
/// `tool.batch` 与 `model.hook` 两个请求，其余一律回未实现）。
#[test]
fn context_prune_is_answered_instead_of_refused() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    // 固定成「淘汰运行期不可用」：测试机上的 `[decision_models.features] tool_call_prune`
    // 是开着的，真的去问决策渠道就把用例变成看配置和网络说话了。裁决真的回答 drop 后
    // 返回对应 ID 的那段在 `omnicrawl-host` 的 `decision_prune` 用例里覆盖。
    harness.app.prune = None;
    harness.send(&context_prune(
        11,
        "整理仓库",
        &[("c1", "bash"), ("c2", "read_image")],
    ));

    let response = harness.expect_response(11);
    assert!(
        response.error.is_none(),
        "不该回错误响应（那会让内核中止回合）：{:?}",
        response.error
    );
    let evicted = &response.result.expect("响应应带 result")["evicted_call_ids"];
    // 裁决不可用时必须回**空列表**（都留着，fail-open）：既不能报错，也不能误删上下文。
    assert!(
        evicted.as_array().is_some_and(|list| list.is_empty()),
        "淘汰不可用时回空列表，实际：{evicted}"
    );
}

/// 钉死的关键词识别：让用例的检索词确定下来，不去打真实模型渠道。
struct StubKeywords {
    skills: Vec<String>,
}

impl StubKeywords {
    fn new(skills: &[&str]) -> Self {
        Self {
            skills: skills.iter().map(|item| item.to_string()).collect(),
        }
    }
}

impl omnicrawl_tui::tools::KeywordClient for StubKeywords {
    fn keywords(
        &self,
        _user_prompt: &str,
    ) -> Result<omnicrawl_tui::tools::SuggestKeywords, String> {
        Ok(omnicrawl_tui::tools::SuggestKeywords::Words(
            self.skills.clone(),
        ))
    }
}

/// Skill 建议落到提交文本的尾部，且名单按检索顺序。
#[test]
fn skill_suggestion_lands_in_the_submitted_text() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.skill_suggest = Some(omnicrawl_tui::tools::SuggestOptions { enabled: true, ..Default::default() });
    // 关键词钉死：生产路径会先问主模型，结果随模型渠道漂移。
    harness.app.suggest_keywords = Some(Arc::new(StubKeywords::new(&["pdf", "word"])));
    // Skill 候选钉死：生产路径会先扫本机 Skill 索引，结果随环境漂移。
    harness.app.suggest_skills = Some(vec![
        ("kimi-pdf".to_string(), "处理 PDF".to_string()),
        ("kimi-docx".to_string(), "处理 Word".to_string()),
    ]);

    harness.app.state.composer.set_text("把这份 pdf 转成 word");
    harness.press(KeyCode::Enter);
    harness.expect_ready(
        |app| app.state.turn.is_running(),
        "建议回来后应当进入回合运行态",
    );

    let submitted = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .and_then(|frame| frame.params)
        .and_then(|params| {
            params
                .get("user_text")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .expect("应当发过 turn.submit");
    assert_eq!(
        submitted,
        "把这份 pdf 转成 word

建议使用skills：kimi-pdf、kimi-docx。"
    );
}

/// 建议必须跑在后台线程：识别是一次模型请求、检索要读每个 SKILL.md 的正文，放在 UI
/// 线程上会冻住界面；并且结果回来前**不能**提交回合（否则建议没拼上就发出去了）。
///
/// 桩关键词在识别里睡满 1.5s：`drain_frames` 必须在毫秒级返回且此时还没有 `turn.submit`；
/// 结果回来后 `turn.submit` 到达，且 `user_text` 已带上建议行。
#[test]
fn suggestion_runs_off_the_ui_thread_and_lands_in_the_submitted_text() {
    /// 桩识别：睡满指定时长后再给出检索词，用来模拟慢渠道。
    struct SlowKeywords {
        delay: Duration,
        skills: Vec<String>,
    }

    impl omnicrawl_tui::tools::KeywordClient for SlowKeywords {
        fn keywords(
            &self,
            _user_prompt: &str,
        ) -> Result<omnicrawl_tui::tools::SuggestKeywords, String> {
            thread::sleep(self.delay);
            Ok(omnicrawl_tui::tools::SuggestKeywords::Words(
                self.skills.clone(),
            ))
        }
    }

    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    // 开关打开：建议真的会被执行（`active()` 只看开关，本地匹配不需要渠道）。
    harness.app.skill_suggest = Some(omnicrawl_tui::tools::SuggestOptions { enabled: true, ..Default::default() });
    harness.app.suggest_keywords = Some(Arc::new(SlowKeywords {
        delay: Duration::from_millis(1500),
        skills: vec!["pdf".to_string()],
    }));
    harness.app.suggest_skills = Some(vec![
        ("kimi-pdf".to_string(), "处理 PDF".to_string()),
        ("kimi-docx".to_string(), "处理 Word".to_string()),
    ]);

    // 提一条普通提问：建议在后台跑，UI 线程不该等它。
    harness.app.state.composer.set_text("把这份 pdf 读一遍");
    let started = Instant::now();
    harness.press(KeyCode::Enter);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "提交不该等网络建议，实际耗时 {elapsed:?}"
    );

    // 建议未回来前不发 turn.submit：拼好再发，避免模型收到没有建议的那一版。
    let submitted = |harness: &Harness| -> Option<String> {
        harness
            .frames()
            .into_iter()
            .find(|frame| frame.method() == Some("turn.submit"))
            .and_then(|frame| frame.params)
            .and_then(|params| {
                params
                    .get("user_text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
    };
    harness.app.drain_frames();
    assert!(submitted(&harness).is_none(), "建议未回来前不该提交回合");

    harness.expect_ready(
        |app| app.state.turn.is_running(),
        "建议回来后应当进入回合运行态",
    );
    assert_eq!(
        submitted(&harness).expect("应当发过 turn.submit"),
        "把这份 pdf 读一遍

建议使用skills：kimi-pdf、kimi-docx。"
    );
}

/// 关键词就是 Skill 的检索词：桩把收到的词原样当名单返回，提交文本能直接反映它。
#[test]
fn the_keywords_become_the_suggestion_names() {
    struct EchoSuggest;

    impl omnicrawl_tui::tools::KeywordClient for EchoSuggest {
        fn keywords(
            &self,
            user_prompt: &str,
        ) -> Result<omnicrawl_tui::tools::SuggestKeywords, String> {
            Ok(omnicrawl_tui::tools::SuggestKeywords::Raw(
                user_prompt.to_string(),
            ))
        }
    }

    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.skill_suggest = Some(omnicrawl_tui::tools::SuggestOptions { enabled: true, ..Default::default() });
    harness.app.suggest_keywords = Some(Arc::new(EchoSuggest));
    harness.app.suggest_skills = Some(vec![("kimi-docx".to_string(), "处理 Word".to_string())]);

    harness
        .app
        .state
        .composer
        .set_text("帮我把这份文档里的标题批量替换一下");
    harness.press(KeyCode::Enter);
    harness.expect_ready(
        |app| app.state.turn.is_running(),
        "建议回来后应当进入回合运行态",
    );

    let submitted = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .and_then(|frame| frame.params)
        .and_then(|params| {
            params
                .get("user_text")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .expect("应当发过 turn.submit");
    assert_eq!(
        submitted,
        "帮我把这份文档里的标题批量替换一下

建议使用skills：kimi-docx。"
    );
}

/// 淘汰裁决必须跑在后台线程：它是网络请求（超时 20s），放在 UI 线程上会冻住整个界面。
///
/// 用户反馈：每次工具批次后界面都会卡住一两秒，动画停、按键无响应。根因是内核在
/// 每批工具前发的 `context.prune` 由 `handle_context_prune` 就地同步执行。这里用一个
/// **会阻塞的桩**钉住修复：桩在裁决里睡满 1.5s，`drain_frames` 必须在毫秒级返回，
/// 且裁决结果回来后仍照常应答内核。
#[test]
fn context_prune_does_not_block_the_ui_thread() {
    /// 桩裁决：睡满指定时长后返回第 0 组，用来模拟慢网络。
    struct SlowPruneClient {
        delay: Duration,
    }

    impl omnicrawl_tui::tools::PruneClient for SlowPruneClient {
        fn evict(
            &self,
            _request: &omnicrawl_tui::tools::decision_prune::PruneRequest<'_>,
        ) -> Result<Vec<usize>, String> {
            thread::sleep(self.delay);
            Ok(vec![0])
        }
    }

    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    // 开关打开 + 有渠道：裁决真的会被执行（`active()` 要求两者都成立）。
    harness.app.prune = Some(omnicrawl_tui::tools::PruneOptions {
        enabled: true,
        channel: Some(omnicrawl_tui::tools::PruneChannel {
            mode: "jev".to_string(),
            model: "stub".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            api_key: "stub".to_string(),
            retry_count: 1,
        }),
        masking: None,
        client: Arc::new(SlowPruneClient {
            delay: Duration::from_millis(1500),
        }),
    });

    harness.send(&context_prune(
        21,
        "整理仓库",
        &[("c1", "bash"), ("c2", "read_image")],
    ));

    // 关键断言：裁决还在睡的时候，UI 线程必须已经返回（不再等网络）。
    let started = Instant::now();
    harness.app.drain_frames();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "处理 context.prune 不该阻塞 UI 线程，实际耗时 {elapsed:?}"
    );
    assert!(
        harness.recorder.response(21).is_none(),
        "裁决未完成前不该应答内核（内核按响应等结果）"
    );

    // 裁决完成后仍要应答，且带上桩判定的调用 ID。
    let response = harness.expect_response(21);
    assert!(response.error.is_none(), "不该回错误响应");
    let evicted = &response.result.expect("响应应带 result")["evicted_call_ids"];
    assert_eq!(
        evicted,
        &json!(["c1"]),
        "应回桩判定的第 0 组（c1），实际：{evicted}"
    );
}

/// 库里的运行期诊断（宿主与 TUI 自身的 `eprintln!` 调用点）进会话流，不再写 stderr 盖住画布。
///
/// 用户反馈：这些报错会打在终端光标处，面画布只在「内容变了」时才重画对应区域，
/// 于是残留在画面上、盖住会话区与输入区。这里钉住两件事：诊断变成 `Record::Notice`（会话流），
/// 且**不过滤**（信息级也进，用户选择「原样入流」）。
#[test]
fn runtime_diagnostics_land_in_the_session_stream() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    let (sender, receiver) = std::sync::mpsc::channel();
    harness.app.attach_diagnostics(receiver);

    sender
        .send((
            omnicrawl_core::diagnostics::Level::Warning,
            "[host] 工具调用淘汰不可用，保留原文：测试".to_string(),
        ))
        .expect("假宿主投递诊断");
    sender
        .send((
            omnicrawl_core::diagnostics::Level::Info,
            "[tui] 常规进度也要进会话流。".to_string(),
        ))
        .expect("假宿主投递诊断");
    harness.app.drain_frames();

    let notices: Vec<&String> = harness
        .app
        .state
        .records
        .iter()
        .filter_map(|record| match record {
            Record::Notice(text) => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        notices
            .iter()
            .any(|text| text.contains("工具调用淘汰不可用")),
        "降级诊断应当出现在会话流里：{notices:?}"
    );
    assert!(
        notices.iter().any(|text| text.contains("常规进度")),
        "信息级诊断不过滤，也要进会话流：{notices:?}"
    );
}

/// 输入框：点一下把插入点挪到点中的那一格，拖一段松手就复制（与会话区拖选同一套）。
///
/// 用真实坐标喂 `handle_event`：命中区由 `composer_text_rect` 从布局里算出来，
/// 与渲染同源，而不是测试里自己猜一个矩形。
#[test]
fn composer_click_places_the_caret_and_drag_copies_the_selection() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));
    harness.app.state.composer.set_text("abcdef 中文");
    let area = harness.app.composer_text_rect();
    assert!(
        area.width > 8 && area.height == 1,
        "单行输入的正文区：{area:?}"
    );

    // 点第 4 格：插入点落在第 4 个字符之前（`a` 占 0-3 列的左边）。
    harness.app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 3,
        area.y,
    ));
    assert_eq!(
        harness.app.state.composer.cursor_position(area.width),
        (0, 3)
    );
    harness.app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 3,
        area.y,
    ));
    assert_eq!(
        harness.app.state.composer.selection(),
        None,
        "只点了一下：定位插入点，不算选取"
    );

    // 从第 2 格拖到第 6 格：选中 `bcde`。
    harness.app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 1,
        area.y,
    ));
    harness.app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 5,
        area.y,
    ));
    assert_eq!(
        harness.app.state.composer.selected_text().as_deref(),
        Some("bcde")
    );
    harness.app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 5,
        area.y,
    ));
    let notice = harness
        .app
        .state
        .notice_line_text(Instant::now())
        .unwrap_or_default()
        .to_string();
    if harness.app.state.composer.selection().is_none() {
        assert_eq!(
            omnicrawl_tui::clipboard::read_text().as_deref(),
            Some("bcde"),
            "松手复制的就是选中的那几个字符"
        );
    } else {
        // 没有可用剪切板（无桌面会话）时保留高亮并明说失败，是既有行为，不当失败。
        assert!(
            notice.contains("复制失败"),
            "提示行应说明复制失败：{notice}"
        );
    }
}

/// 滚轮落在输入框正文上时滚输入框（用户要求多行输入可上下翻看），落点在别处照旧滚消息区。
#[test]
fn wheel_over_the_composer_scrolls_the_input_not_the_conversation() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));
    let text = (1..=9)
        .map(|index| format!("第{index}行"))
        .collect::<Vec<_>>()
        .join("\n");
    harness.app.state.composer.set_text(&text);
    let area = harness.app.composer_text_rect();
    assert_eq!(area.height, 5, "九行输入只显示五行：{area:?}");

    // 默认窗口跟着插入点（在末行）：首行是「第5行」。
    let first = harness.app.state.composer.visible_window(area.width).0;
    assert_eq!(first.first().map(String::as_str), Some("第5行"));

    // 消息区先离开底部，这样「输入框接管滚轮」才有可分辨的证据。
    harness.app.state.scroll_by(-3);
    assert_eq!(harness.app.state.scroll_from_bottom, 3);

    harness.app.handle_event(mouse(
        MouseEventKind::ScrollUp,
        area.x + 1,
        area.y + 1,
    ));
    let first = harness.app.state.composer.visible_window(area.width).0;
    assert_eq!(
        first.first().map(String::as_str),
        Some("第2行"),
        "一格滚轮三行：窗口从「第5行」上移三行"
    );
    assert_eq!(
        harness.app.state.scroll_from_bottom, 3,
        "消息区不该跟着滚：滚轮被输入框接管了"
    );

    // 落在输入框之外（会话区）照旧滚消息区。
    harness.app.state.composer.set_text("单行");
    harness.app.handle_event(mouse(MouseEventKind::ScrollUp, 1, 0));
    assert!(
        harness.app.state.scroll_from_bottom > 3,
        "滚轮没落在输入框上时仍滚会话区：{}",
        harness.app.state.scroll_from_bottom
    );
}

#[test]
fn dragging_long_history_reaches_both_ends_without_repainting_same_row() {
    use omnicrawl_tui::ui::{conversation, layout};

    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().unwrap();
    let viewport = Rect::new(0, 0, 100, 30);
    let app = &mut harness.app;
    app.set_viewport(viewport);
    app.state.clear_conversation();
    for i in 0..40_000 {
        app.state.notice(format!("row-{i:05}"));
    }
    app.settle_reading_scroll();
    let area = layout(viewport, &app.state).conversation;
    let column = conversation::scrollbar_column(area).unwrap();
    let bottom = area.bottom() - 1;
    let mid = area.y + area.height / 2;
    let total = conversation::display_line_count(&app.state, conversation::text_area(area).width);
    assert!(total > u16::MAX as usize);
    let drag = MouseEventKind::Drag(MouseButton::Left);
    app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), column, bottom));
    assert_eq!(app.state.scroll_from_bottom, 0);
    app.handle_event(mouse(drag, column, mid));
    let offset = app.state.scroll_from_bottom;
    assert!(offset > 0 && offset < total - usize::from(area.height));
    assert!(app.needs_redraw());
    app.handle_event(mouse(drag, column - 1, mid));
    assert!(!app.needs_redraw());
    app.handle_event(mouse(drag, column, area.y));
    assert!(app.needs_redraw());
    assert_eq!(app.state.scroll_from_bottom, total - usize::from(area.height));
    assert!(screen_text(&harness).iter().any(|row| row.contains("row-00000")));
    harness.app.handle_event(mouse(MouseEventKind::Up(MouseButton::Left), column, bottom));
    assert_eq!(harness.app.state.scroll_from_bottom, 0);
    assert!(screen_text(&harness).iter().any(|row| row.contains("row-39999")));
    harness.app.handle_event(mouse(drag, column, area.y));
    assert_eq!(harness.app.state.scroll_from_bottom, 0);
}

/// 一只不按修饰键的鼠标事件（鼠标用例专用）。
fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

/// 后台命令监控：`monitor` 在 manual 模式下不弹确认，批次间能拿到同一个任务并收尾。
#[test]
fn monitor_batches_start_poll_and_stop_a_background_task() {
    // 后台任务由真实解释器承载；两种 Shell 都不可用时明确跳过，不做静默通过。
    let shell = {
        let bash =
            omnicrawl_tui::tools::command::find_bash_executable(&|name| std::env::var(name).ok())
                .is_some();
        let powershell = omnicrawl_tui::tools::command::find_powershell_executable(&|name| {
            std::env::var(name).ok()
        })
        .is_some();
        match (bash, powershell) {
            (true, _) => "bash",
            (false, true) => "powershell",
            (false, false) => {
                eprintln!("跳过：本机既没有 Git Bash 也没有 PowerShell");
                return;
            }
        }
    };
    let monitor_batch = |id: i64, arguments: Value| {
        tool_batch(
            id,
            &json!({
                "turn_id": "t1",
                "step": 1,
                "calls": [{
                    "name": "monitor",
                    "arguments": arguments,
                    "id": "c1",
                    "function_name": "monitor",
                }],
            })
            .to_string(),
        )
    };
    let observation_output = |frame: &Frame| -> String {
        frame.result.as_ref().expect("响应应带 result")["observations"][0]["result"]["output"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };

    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");

    // manual 模式只为 shell 命令与写类 git 弹确认：monitor 直接执行，界面不该停在面板上。
    harness.send(&monitor_batch(
        11,
        json!({"action": "start", "command": "echo monitor-e2e", "shell": shell}),
    ));
    let started = harness.expect_response(11);
    assert!(
        harness.app.state.waiting().is_none(),
        "monitor 不该弹审批面板"
    );
    let start_output = observation_output(&started);
    assert!(
        start_output.starts_with("已启动后台任务：monitor-"),
        "{start_output}"
    );
    let monitor_id = start_output
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches("已启动后台任务：")
        .to_string();

    // 轮询直到终态事件出现：进程输出与「任务已完成」落在同一条观察里。
    let mut batch_id = 12;
    let mut poll_output;
    let deadline = Instant::now() + WAIT;
    loop {
        harness.send(&monitor_batch(
            batch_id,
            json!({"action": "poll", "monitor_id": monitor_id, "cursor": 0}),
        ));
        poll_output = observation_output(&harness.expect_response(batch_id));
        if poll_output.contains("任务已完成") || Instant::now() >= deadline {
            break;
        }
        batch_id += 1;
        thread::sleep(Duration::from_millis(20));
    }
    assert!(poll_output.contains("状态：completed"), "{poll_output}");
    assert!(poll_output.contains("stdout: monitor-e2e"), "{poll_output}");
    assert!(
        poll_output.contains("system: 已启动，shell="),
        "{poll_output}"
    );

    // 已结束的任务再收到 stop 是幂等的，仍然回当前状态。
    batch_id += 1;
    harness.send(&monitor_batch(
        batch_id,
        json!({"action": "stop", "monitor_id": monitor_id}),
    ));
    let stopped = observation_output(&harness.expect_response(batch_id));
    assert!(stopped.contains("状态：completed"), "{stopped}");

    assert!(
        harness.app.state.records.iter().any(|record| matches!(
            record,
            Record::Tool(card) if card.name == "monitor"
        )),
        "应当留下 monitor 工具卡：{:?}",
        harness.app.state.records
    );

    // 界面的增量日志（对映 Python `_refresh_monitor_events`）：适配器从游标 0 起读，
    // 把整批事件渲染成一张工具卡；游标推后后同一批事件不再重复追回。
    // 同一个任务的后续批次也归并进同一张卡（Rust 侧刻意与 Python 不同：不逐批新卡），
    // 用 `monitor:` 前缀既做归并键，也把界面卡与工具调用卡（call_id="c1"）区分开。
    let monitor_body = |harness: &Harness| -> Vec<String> {
        harness
            .app
            .state
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Tool(card) if card.call_id.starts_with("monitor:") => {
                    Some(card.body.clone())
                }
                _ => None,
            })
            .collect()
    };
    let later = Instant::now() + Duration::from_secs(1);
    harness.app.tick_monitor_events(later);
    let body = monitor_body(&harness);
    assert_eq!(body.len(), 1, "应当追回一张后台任务日志卡：{body:?}");
    assert!(
        body[0].starts_with("Monitor · ") && body[0].contains(" · completed"),
        "首行应带任务 id 与状态：{body:?}"
    );
    assert!(
        body[0].contains("[stdout] monitor-e2e"),
        "事件行应是 `[流] 文本` 形状：{body:?}"
    );

    harness
        .app
        .tick_monitor_events(later + Duration::from_secs(1));
    assert_eq!(
        monitor_body(&harness).len(),
        1,
        "已消费的事件不应重复追加：{:?}",
        monitor_body(&harness)
    );
}
// ---------- 斜杠命令接线 ----------

/// 内核对 `subagent.query`（list）的响应：一条运行中的后台任务。
const SUBAGENT_LIST_REPLY: &str = "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"unavailable\":false,\
\"action\":\"list\",\"tasks\":[{\"task_id\":\"task-1\",\"agent_type\":\"reviewer\",\"status\":\"running\",\
\"description\":\"审查改动\"}],\"task\":null,\"result\":{}}}\n";

/// 内核对 `turn.undo` 的响应。
const UNDO_REPLY: &str = "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"kind\":\"complete\",\
\"message_count\":2,\"side_effects_reverted\":true,\"unrestorable\":[]}}\n";

fn notices(harness: &Harness) -> Vec<String> {
    harness
        .app
        .state
        .records
        .iter()
        .filter_map(|record| match record {
            Record::Notice(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn type_text(harness: &mut Harness, text: &str) {
    for character in text.chars() {
        harness.press(KeyCode::Char(character));
    }
}

#[test]
fn codex_auto_review_setting_persists_without_changing_approval_mode() {
    use omnicrawl_config::features::approval::{load_codex_auto_review, save_approval_mode};

    const CHILD: &str = "OMNICRAWL_TEST_CODEX_REVIEW_HOME";
    if std::env::var_os(CHILD).is_none() {
        let home = workspace_dir();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
            .env(CHILD, &home)
            .env("USERPROFILE", &home)
            .env("HOME", &home)
            .env("APPDATA", &home)
            .status();
        std::fs::remove_dir_all(home).unwrap();
        assert!(result.unwrap().success());
        return;
    }

    let env = ConfigEnvironment::from_process();
    assert_eq!(env.home(), Path::new(&std::env::var_os(CHILD).unwrap()));
    let _config = LlmConfigGuard::install();
    save_approval_mode(&env, "manual", None).unwrap();
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().unwrap();
    for enabled in [true, false] {
        type_text(&mut harness, "/settings");
        harness.press(KeyCode::Enter);
        let settings = harness
            .app
            .settings
            .as_ref()
            .unwrap_or_else(|| panic!("{:?}", notices(&harness)));
        assert_eq!(settings.selected_key(), "model_management");
        assert_eq!(settings.codex_auto_review(), !enabled);
        harness.press(KeyCode::Enter);
        harness.press(KeyCode::Up);
        harness.press(KeyCode::Right);
        assert_eq!(load_codex_auto_review(&env, None).unwrap(), enabled);
        assert_eq!(harness.app.settings.as_ref().unwrap().codex_auto_review(), enabled);
        assert_eq!(harness.app.state.approval, ApprovalMode::Manual);
        harness.press(KeyCode::Esc);
        harness.press(KeyCode::Esc);
        assert!(harness.app.settings.is_none());
    }
}

#[test]
fn model_menu_keyboard_switches_only_on_confirmation() {
    use omnicrawl_config::models::channels::{
        default_channel, load_channel_configuration, save_channel_configuration, ChannelConfiguration,
    };

    const CHILD: &str = "OMNICRAWL_TEST_MODEL_MENU_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = workspace_dir();
        let env = ConfigEnvironment::new(&home, std::env::consts::OS);
        let channels = ["alpha", "beta", "disabled"]
            .into_iter()
            .map(|key| {
                let mut channel = default_channel("openai", Some(key)).unwrap();
                channel.api_key = TEST_KEY.into();
                channel.base_url = "http://127.0.0.1:1/v1".into();
                channel.enabled = key != "disabled";
                channel
            })
            .collect();
        let config = ChannelConfiguration {
            channels,
            default_key: "beta".into(),
        };
        save_channel_configuration(&env, &config, None, None).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
            .env(CHILD, &home)
            .env("USERPROFILE", &home)
            .env("HOME", &home)
            .env("APPDATA", &home)
            .status();
        std::fs::remove_dir_all(home).unwrap();
        assert!(result.unwrap().success());
        return;
    }

    let env = ConfigEnvironment::from_process();
    assert_eq!(env.home(), Path::new(&std::env::var_os(CHILD).unwrap()));
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().unwrap();
    let active = || load_channel_configuration(&env, None, None).unwrap().default_key;
    let submit = |h: &mut Harness, text: &str| {
        type_text(h, text);
        h.press(KeyCode::Enter);
    };
    submit(&mut harness, "/model");
    let menu = &harness.app.state.model_menu;
    assert_eq!(menu.items().len(), 2);
    assert_eq!(menu.selected().unwrap().selection, "beta");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.state.model_menu.selected().unwrap().selection, "alpha");
    harness.press(KeyCode::Esc);
    assert!(!harness.app.state.model_menu.is_open());
    assert_eq!(active(), "beta");
    assert!(!harness.frames().iter().any(|f| f.method() == Some("session.settings")));

    submit(&mut harness, "/model");
    harness.press(KeyCode::Down);
    assert_eq!(active(), "beta");
    harness.press(KeyCode::Enter);
    assert!(!harness.app.state.model_menu.is_open());
    assert_eq!(active(), "alpha", "{:?}", notices(&harness));
    assert!(harness.frames().iter().any(|f| f.method() == Some("session.settings")));
    submit(&mut harness, "/model");
    assert_eq!(harness.app.state.model_menu.selected().unwrap().selection, "alpha");
    harness.press(KeyCode::Esc);
    submit(&mut harness, "/model beta");
    assert_eq!(active(), "beta");
    assert!(!harness.frames().iter().any(|f| f.method() == Some("turn.submit")));

    submit(&mut harness, "/model");
    harness.app.handle_event(Event::Paste("草稿".into()));
    assert!(!harness.app.state.model_menu.is_open());
    assert_eq!(harness.app.state.composer.text(), "草稿");
    harness.press(KeyCode::Enter);
    assert!(harness.frames().iter().any(|f| f.method() == Some("turn.submit")));
    submit(&mut harness, "/model");
    assert!(harness.app.state.model_menu.is_open());
    harness.press(KeyCode::Esc);
    assert_eq!(harness.app.state.pending_len(), 0);
    assert_eq!(active(), "beta");
}

#[test]
fn slash_prefix_opens_menu_and_tab_completes() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    assert!(
        !harness.app.state.composer.menu().is_open(),
        "空输入时菜单不应弹出"
    );

    // 输入 `/set`：候选来自统一命令源，`/settings` 必须在其中。
    // Skill 候选随本机安装变化（`/skill:setup-*` 也以 `/s` 开头），因此按前缀断言而不是等值。
    type_text(&mut harness, "/set");
    let names: Vec<&str> = harness
        .app
        .state
        .composer
        .menu()
        .matches()
        .iter()
        .map(|option| option.command.as_str())
        .collect();
    assert!(
        names.contains(&"/settings"),
        "菜单候选应当来自注册表：{names:?}"
    );

    // Tab 只补全、不提交；补全后完整命令会带上参数提示候选。
    harness.press(KeyCode::Tab);
    assert_eq!(harness.app.state.composer.text(), "/settings");
    let names: Vec<&str> = harness
        .app
        .state
        .composer
        .menu()
        .matches()
        .iter()
        .map(|option| option.command.as_str())
        .collect();
    assert_eq!(names, vec!["/settings"], "{names:?}");

    // 输入已是完整命令：Enter 放行提交流程，命令层直接打开设置面板。
    // 与 Python 一致，`open_settings` 分支不再追加「打开设置面板」这类纯提醒。
    harness.press(KeyCode::Enter);
    assert!(
        notices(&harness).iter().all(|text| text != "打开设置面板"),
        "/settings 不应再追加提醒消息：{:?}",
        notices(&harness)
    );
    assert!(
        harness
            .frames()
            .iter()
            .all(|frame| frame.method() != Some("turn.submit")),
        "斜杠命令不应变成一轮对话"
    );
}

/// 缺 API Key 时设置面板仍须打开：用户正是在这里补写凭据。
#[test]
fn settings_panel_opens_without_api_key() {
    let config = LlmConfigGuard::install_without_api_key();
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");

    type_text(&mut harness, "/settings");
    harness.press(KeyCode::Enter);

    assert!(
        harness.app.settings.is_some(),
        "没有 API Key 时设置面板也应打开，否则用户无处补写凭据"
    );
    assert!(
        notices(&harness)
            .iter()
            .all(|text| !text.contains("设置面板打不开")),
        "不应提示面板打不开：{:?}",
        notices(&harness)
    );
    drop(config);
}

#[test]
fn quit_command_asks_the_host_to_exit() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    type_text(&mut harness, "/quit");
    harness.press(KeyCode::Enter);
    assert!(harness.app.quit, "/quit 应当请求退出");
    assert!(
        harness
            .frames()
            .iter()
            .any(|frame| frame.method() == Some("shutdown")),
        "退出前应当请内核收工"
    );
}

#[test]
fn workspace_switch_reports_invalid_target_instead_of_talking_to_the_model() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    // 目标目录不存在：给出失败原因，而不是当成提示词发出去。
    type_text(&mut harness, "/workspace D:/ocl-missing-dir-for-test");
    harness.press(KeyCode::Enter);
    let messages = notices(&harness);
    assert!(
        messages.iter().any(|text| text.contains("工作区切换失败")),
        "{messages:?}"
    );
    assert!(
        harness
            .frames()
            .iter()
            .all(|frame| frame.method() != Some("turn.submit")),
        "未支持的命令不能退化成模型对话"
    );
}

/// 用户配置快照：`/workspace` 与「恢复会话跟随工作区」都会把新根写回 `~/.OmniCrawl/config.toml`
/// （`ConfigEnvironment::from_process()`），测试跑完要恢复现场，否则开发机的
/// `[workspace] root` 会被改成临时目录。
struct ConfigFileGuard {
    path: PathBuf,
    content: Option<String>,
    /// 与 [`LlmConfigGuard`] 共用同一把锁：两者都改这份文件，必须互斥。
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl ConfigFileGuard {
    fn take() -> Self {
        let lock = USER_CONFIG_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let path = user_config_path();
        let content = std::fs::read_to_string(&path).ok();
        Self {
            path,
            content,
            _lock: lock,
        }
    }
}

impl Drop for ConfigFileGuard {
    fn drop(&mut self) {
        match &self.content {
            Some(content) => {
                let _ = std::fs::write(&self.path, content);
            }
            None => {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// 推进界面直到条件成立：收帧 + 轮询慢命令，并按方法名给前置检查的同步往返补响应。
///
/// 工作区切换前会同步下发 `subagent.query`（排空与 worktree 拦阻），假内核只会回脚本
/// 里写好的帧，因此这里按 `action` 生成最小响应；`respond` 返回 `None` 表示这条请求
/// 由脚本自己应付。
fn drive(
    harness: &mut Harness,
    answered: &mut std::collections::HashSet<i64>,
    mut respond: impl FnMut(&str, &Value, i64) -> Option<String>,
    mut ready: impl FnMut(&Harness) -> bool,
    message: &str,
) {
    let deadline = Instant::now() + WAIT;
    loop {
        harness.app.drain_frames();
        harness.app.tick_slow_command();
        let pending: Vec<(i64, String, Value)> = harness
            .frames()
            .into_iter()
            .filter(|frame| frame.is_request())
            .filter_map(|frame| {
                let id = match frame.id() {
                    Some(Id::Number(id)) => *id,
                    _ => return None,
                };
                Some((
                    id,
                    frame.method()?.to_string(),
                    frame.params.clone().unwrap_or(Value::Null),
                ))
            })
            .collect();
        for (id, method, params) in pending {
            if answered.contains(&id) {
                continue;
            }
            if let Some(body) = respond(&method, &params, id) {
                harness.send(&body);
                answered.insert(id);
            }
        }
        if ready(harness) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{message}（当前记录：{:?}）",
            harness.app.state.records
        );
        thread::sleep(Duration::from_millis(2));
    }
}

/// 帧负载（缺省按空对象处理）。
fn params_of(frame: &Frame) -> Value {
    frame.params.clone().unwrap_or(Value::Null)
}

/// `subagent.query` 的最小成功响应；`tasks` / `worktrees` 是 JSON 数组字面量。
fn subagent_reply(action: &str, tasks: &str, worktrees: &str, id: i64) -> String {
    format!(
        concat!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{",
            "\"unavailable\":false,\"action\":\"{}\",\"tasks\":{},\"task\":null,",
            "\"result\":{{}},\"worktrees\":{}}}}}\n"
        ),
        id, action, tasks, worktrees
    )
}

/// 宿主下一条请求会用的 id（`KernelClient` 的 id 从 1 起递增）。
///
/// 工作区切换的前置检查是**同步**往返：它发生在按键那一刻，测试来不及按需回包，
/// 因此响应要按预测到的 id 预先写进脚本。
fn next_id(harness: &Harness) -> i64 {
    harness
        .frames()
        .iter()
        .filter(|frame| frame.is_request())
        .filter_map(|frame| match frame.id() {
            Some(Id::Number(id)) => Some(*id),
            _ => None,
        })
        .max()
        .unwrap_or(0)
        + 1
}

/// 默认响应器：任务表为空、worktree 清单为空。
fn no_subagents(method: &str, params: &Value, id: i64) -> Option<String> {
    // 同步往返只有 `subagent.query` 会被按需补响应；其余帧（如 `session.resume`）
    // 由脚本自己应付，这里不能替它答。
    if method == "session.resume" {
        return None;
    }
    if method != "subagent.query" {
        return None;
    }
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("list");
    Some(subagent_reply(action, "[]", "[]", id))
}

/// 每个切换用例一个独立目标目录：三个用例并行跑，共用同一路径会互相删掉对方的目标。
fn switch_target() -> PathBuf {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let target = std::env::temp_dir().join(format!(
        "omnicrawl-tui-ws-switch-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&target);
    std::fs::create_dir_all(&target).expect("建切换目标目录");
    target
}

/// `/workspace <已存在目录>`：前置检查 → 工作线程装配 → 提交 → 两条内核帧。
///
/// 对映 Python 的慢命令：命令一按下就回「正在切换工作区」，候选子系统在工作线程装配，
/// 每帧轮询取回结果后才提交（假内核的 `session.settings` / `workspace.switch` 不回包，
/// 宿主也不等回包）。
#[test]
fn workspace_switch_runs_prechecks_then_commits_on_tick() {
    let guard = ConfigFileGuard::take();
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let target = switch_target();

    // 前置检查是同步往返：响应要按预测到的 id 预先写进脚本（早于按键）。
    let base = next_id(&harness);
    harness.send(&subagent_reply("list", "[]", "[]", base));
    harness.send(&subagent_reply("list_worktrees", "[]", "[]", base + 1));

    type_text(&mut harness, &format!("/workspace {}", target.display()));
    harness.press(KeyCode::Enter);
    assert!(
        notices(&harness)
            .iter()
            .any(|text| text.contains("正在切换工作区")),
        "慢命令应当先回待办文案：{:?}",
        harness.app.state.records
    );

    let mut answered = std::collections::HashSet::new();
    drive(
        &mut harness,
        &mut answered,
        no_subagents,
        |harness| {
            notices(harness)
                .iter()
                .any(|text| text.contains("已切换工作区"))
        },
        "切换应当提交并报告新根",
    );

    let frames = harness.frames();
    let switch_at = frames
        .iter()
        .position(|frame| frame.method() == Some("workspace.switch"))
        .expect("应当请内核转录 workspace_switched");
    assert_eq!(
        params_of(&frames[switch_at])["path"].as_str(),
        Some(target.to_string_lossy().as_ref()),
        "workspace.switch 应指向解析后的新根"
    );
    assert!(
        frames
            .iter()
            .any(|frame| frame.method() == Some("session.settings")),
        "应当把新工作区的工具表推给内核：{frames:?}"
    );
    // 前置检查在下发切换之前：`subagent.query` 的查询都要早于 `workspace.switch`。
    let query_at = frames
        .iter()
        .position(|frame| frame.method() == Some("subagent.query"))
        .expect("切换前应先查 worktree 与子任务");
    assert!(query_at < switch_at, "前置检查应早于切换帧：{frames:?}");
    let actions: Vec<String> = frames
        .iter()
        .filter(|frame| frame.method() == Some("subagent.query"))
        .filter_map(|frame| params_of(frame)["action"].as_str().map(str::to_string))
        .collect();
    assert!(
        actions.iter().any(|action| action == "list_worktrees"),
        "应当查 pending worktree：{actions:?}"
    );
    assert!(
        frames
            .iter()
            .all(|frame| frame.method() != Some("turn.submit")),
        "切换命令不能退化成模型对话"
    );

    drop(guard);
    let _ = std::fs::remove_dir_all(&target);
}

/// pending worktree 拦阻：任何未处理的 worktree 都要拒绝切换（对映 Python `pending_worktrees_error`）。
#[test]
fn workspace_switch_refuses_while_a_worktree_is_pending() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let target = switch_target();

    // 少了 `repo_root` 的条目按「属于当前仓库」处理（保守拦阻）。
    let base = next_id(&harness);
    harness.send(&subagent_reply("list", "[]", "[]", base));
    harness.send(&subagent_reply(
        "list_worktrees",
        "[]",
        r#"[{"task_id":"t1","branch":"feature-x"}]"#,
        base + 1,
    ));

    type_text(&mut harness, &format!("/workspace {}", target.display()));
    harness.press(KeyCode::Enter);

    let mut answered = std::collections::HashSet::new();
    drive(
        &mut harness,
        &mut answered,
        no_subagents,
        |harness| {
            notices(harness)
                .iter()
                .any(|text| text.contains("仍有未处理的 SubAgent worktree"))
        },
        "有 pending worktree 时应拒绝切换",
    );

    let message = notices(&harness)
        .into_iter()
        .find(|text| text.contains("仍有未处理的 SubAgent worktree"))
        .expect("拒绝文案");
    assert!(message.contains("feature-x"), "要点名分支：{message}");
    assert!(
        harness
            .frames()
            .iter()
            .all(|frame| frame.method() != Some("workspace.switch")),
        "被拒绝时不该下发切换：{:?}",
        harness.frames()
    );
    let _ = std::fs::remove_dir_all(&target);
}

/// 子 Agent 排空：切换前逐个取消活跃任务并等它们离开任务表（对映 Python `cancel_and_wait`）。
#[test]
fn workspace_switch_cancels_active_subagents_before_switching() {
    let guard = ConfigFileGuard::take();
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let target = switch_target();

    // 第一次 list 报一个活跃任务 → 宿主取消它 → 轮询时任务已退出 → 再查 worktree。
    let base = next_id(&harness);
    harness.send(&subagent_reply(
        "list",
        r#"[{"task_id":"t1","status":"running"}]"#,
        "[]",
        base,
    ));
    harness.send(&subagent_reply("cancel", "[]", "[]", base + 1));
    harness.send(&subagent_reply("list", "[]", "[]", base + 2));
    harness.send(&subagent_reply("list_worktrees", "[]", "[]", base + 3));

    type_text(&mut harness, &format!("/workspace {}", target.display()));
    harness.press(KeyCode::Enter);

    let mut answered = std::collections::HashSet::new();
    drive(
        &mut harness,
        &mut answered,
        no_subagents,
        |harness| {
            notices(harness)
                .iter()
                .any(|text| text.contains("已切换工作区"))
        },
        "排空后应当继续切换",
    );

    let cancel = harness
        .frames()
        .into_iter()
        .find(|frame| {
            frame.method() == Some("subagent.query") && params_of(frame)["action"] == "cancel"
        })
        .expect("应当逐个取消活跃子任务");
    assert_eq!(params_of(&cancel)["task_id"], "t1", "取消要指名任务");

    drop(guard);
    let _ = std::fs::remove_dir_all(&target);
}

/// `/mcp`：状态文本在后台线程读（`format_status` 会触发 MCP 发现与连接），主线程不阻塞。
#[test]
fn mcp_status_is_read_in_the_background() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");

    type_text(&mut harness, "/mcp");
    harness.press(KeyCode::Enter);

    let mut answered = std::collections::HashSet::new();
    drive(
        &mut harness,
        &mut answered,
        no_subagents,
        |harness| notices(harness).iter().any(|text| text.contains("MCP")),
        "/mcp 应当在后台读出状态文本",
    );
    assert!(
        harness
            .frames()
            .iter()
            .all(|frame| frame.method() != Some("turn.submit")),
        "/mcp 不能退化成模型对话"
    );
}

/// 测试用会话 id：与内核同格式（`YYYYMMDD-HHMMSS-<hex>`），否则条目校验会拒掉。
const SESSION_ID: &str = "20260101-000000-abcdef";

/// 一条会话索引条目的内核回包形状（与 `SessionIndexEntry::to_dict` 同字段）。
fn session_entry_json() -> String {
    session_entry_with_workspace("D:/w")
}

fn session_entry_value(workspace: &str) -> Value {
    json!({
        "session_id": SESSION_ID,
        "title": "旧会话",
        "workspace_root": workspace,
        "path": format!("sessions/{SESSION_ID}.jsonl"),
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-02T00:00:00Z",
        "event_count": 4,
        "message_count": 2,
        "last_event_type": "assistant_message",
        "archived_at": Value::Null,
    })
}

fn session_entry_with_workspace(workspace: &str) -> String {
    session_entry_value(workspace).to_string()
}

/// `/resume` 换会话时也跟着换到该会话所属的工作区。
///
/// 会话列表、前置检查（排空 / worktree）与 `session.resume` 都是同步往返：响应按预测的
/// id 预先写进脚本。提交后应下发 `workspace.switch`（会话所在根）与 `session.resume`，
/// 且后者在后——先换根再切会话，内核才不会把会话的工作区又指回旧根。
#[test]
fn resume_command_switches_to_the_session_workspace() {
    let guard = ConfigFileGuard::take();
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let target = switch_target();
    let target_text = target.to_string_lossy().replace('\\', "/");

    let base = next_id(&harness);
    let listing = json!({
        "session_id": SESSION_ID,
        "sessions": [session_entry_value(&target_text)],
    });
    let listed = Frame::response(Id::Number(base), listing).to_line();
    harness.send(&listed);
    harness.send(&NL);
    harness.send(&subagent_reply("list", "[]", "[]", base + 1));
    harness.send(&subagent_reply("list_worktrees", "[]", "[]", base + 2));
    let resumed = Frame::response(
        Id::Number(base + 5),
        json!({
            "session_id": SESSION_ID,
            "session": session_entry_value(&target_text),
            "history": [],
        }),
    )
    .to_line();
    harness.send(&resumed);
    harness.send(&NL);
    let events = Frame::response(
        Id::Number(base + 6),
        json!({"events": [], "session_id": SESSION_ID}),
    )
    .to_line();
    harness.send(&events);
    harness.send(&NL);

    // 会话列表、排空、worktree、`workspace.switch` 各占一个 id；恢复回执在它们之后。
    type_text(&mut harness, &format!("/resume {SESSION_ID}"));
    harness.press(KeyCode::Enter);

    let frames = harness.frames();
    let switch_at = frames
        .iter()
        .position(|frame| frame.method() == Some("workspace.switch"))
        .expect("恢复会话应当跟随它的工作区");
    assert_eq!(
        params_of(&frames[switch_at])["path"].as_str(),
        Some(target.to_string_lossy().as_ref()),
        "workspace.switch 应指向会话所在根"
    );
    let resume_at = frames
        .iter()
        .position(|frame| frame.method() == Some("session.resume"))
        .expect("应当下发 session.resume");
    assert!(
        switch_at < resume_at,
        "先换工作区再切会话：{frames:?}"
    );
    assert!(
        notices(&harness)
            .iter()
            .any(|text| text.contains(&format!("已恢复会话：{SESSION_ID}"))),
        "恢复提示仍要出现：{:?}",
        notices(&harness)
    );

    drop(guard);
    let _ = std::fs::remove_dir_all(&target);
}

/// `/new` 换到空会话后，底部遥测清零：上一会话的 ↑/↓/†/速率不属于新会话。
///
/// 用户报的场景：`/new` 之后底部遥测栏还挂着上一个会话的用量。
#[test]
fn new_session_clears_the_telemetry_hud() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 120, 30));
    harness.app.state.telemetry.context_window = Some(200_000);
    // 先把上一个会话的用量塞进遥测，并让它落到 HUD 文本上。
    harness.app.state.apply(
        &omnicrawl_ipc::HostEvent::TokenUsage(omnicrawl_ipc::bridge::TokenUsagePayload {
            input_tokens: 12_345,
            output_tokens: 678,
            cached_input_tokens: 5_000,
        }),
        std::time::Instant::now(),
    );
    harness.app.tick_hud();
    let before = harness.app.state.hud_text.plain();
    assert!(
        before.contains("↑12.3K") && before.contains("↓678"),
        "先确认旧会话的用量确实在底栏上：{before}"
    );

    harness.send(
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"session_id\":\"20260102-000000-abcdef\"}}\n",
    );
    type_text(&mut harness, "/new");
    harness.press(KeyCode::Enter);

    assert!(
        harness
            .frames()
            .iter()
            .any(|frame| frame.method() == Some("session.new")),
        "应当下发 session.new"
    );
    harness.expect_ready(|app| app.current_session_id() == "20260102-000000-abcdef", "等待新会话回执");
    let after = harness.app.state.hud_text.plain();
    assert!(
        after.contains("↑0") && after.contains("↓0") && after.contains("†0"),
        "新会话的用量应当清零：{after}"
    );
    assert!(
        !after.contains("12.3K"),
        "旧会话的用量不能留在底栏：{after}"
    );
    assert!(
        after.contains("200K") || after.contains("0/200K"),
        "窗口大小与选哪份会话无关，应当保留：{after}"
    );
}

/// 关掉工具／子代理／Skill 建议：本机配置可能启用它们，命中后提交会走后台线程，
/// 与这些用例要断言的「按 Enter 即提交」不是同一时序。
fn disable_suggestions(harness: &mut Harness) {
    harness.app.skill_suggest = None;
    harness.app.suggest_keywords = None;
}

/// `/resume` 恢复后，终端标签页的标题跟着换成被恢复会话的名字。
///
/// 标签页标题由 `App::current_session_title()` 提供：这条断言钉住「恢复会话时标题也恢复」，
/// 而不只是对话视图被重放。
#[test]
fn resuming_a_session_restores_its_title() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    assert_eq!(
        harness.app.current_session_title(),
        "",
        "新会话还没命名，标签页应当退回产品名"
    );
    // `/resume` 先读一次会话列表（拿目标会话所属工作区），再切会话：两次同步往返的响应
    // 都按预测到的 id 预先写进脚本。回执里带一条历史，宿主就不再另外等 `session.events`。
    let listed = Frame::response(
        Id::Number(2),
        json!({
            "session_id": SESSION_ID,
            "sessions": [session_entry_value("D:/w")],
        }),
    )
    .to_line();
    harness.send(&listed);
    harness.send(&NL);
    let resumed = Frame::response(
        Id::Number(3),
        json!({
            "session_id": SESSION_ID,
            "session": session_entry_value("D:/w"),
            "history": [{"role": "user", "content": "旧提问"}],
        }),
    )
    .to_line();
    harness.send(&resumed);
    harness.send(&NL);
    type_text(&mut harness, &format!("/resume {SESSION_ID}"));
    harness.press(KeyCode::Enter);

    assert_eq!(
        harness.app.current_session_title(),
        "旧会话",
        "恢复会话后标题也应当恢复"
    );
}

/// 首条提问就是会话名（内核同一规则）：标签页在整轮请求期间就已经换掉，不必等回执。
#[test]
fn the_first_message_names_the_session() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    disable_suggestions(&mut harness);

    type_text(&mut harness, "修复登录  闪烁");
    harness.press(KeyCode::Enter);

    assert_eq!(
        harness.app.current_session_title(),
        "修复登录 闪烁",
        "首条消息成为会话名（与内核同一折叠规则）"
    );
}

/// `/new` 之后回到未命名：标签页显示产品名而不是上一条会话的标题。
#[test]
fn a_new_session_drops_the_previous_title() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    disable_suggestions(&mut harness);

    type_text(&mut harness, "第一件事");
    harness.press(KeyCode::Enter);
    assert_eq!(harness.app.current_session_title(), "第一件事");

    // `/new` 要求回合空闲才会派发：先按真实路径收尾这一轮。
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"method\":\"turn.finished\",\"params\":{\"turn_id\":\"turn-1\",\
         \"final_text\":\"\",\"reasoning\":\"\",\"model_turns\":1,\"tool_calls\":0,\"paused\":false}}\n",
    );
    harness.expect_ready(|app| !app.state.turn.is_running(), "回合应当收尾");
    // 握手占 id=1、`turn.submit` 占 id=2，`/new` 于是是 id=3。
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"session_id\":\"20260101-000001-abcdef\"}}\n",
    );
    type_text(&mut harness, "/new");
    harness.press(KeyCode::Enter);
    harness.expect_ready(|app| app.current_session_id() == "20260101-000001-abcdef", "等待新会话标题更新");

    assert_eq!(
        harness.app.current_session_title(),
        "",
        "新会话没有标题，标签页应退回产品名"
    );
}

#[test]
fn session_command_failure_is_reported() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":-32600,\"message\":\"当前会话不受内核持有，无法执行该会话操作。\"}}\n",
    );

    type_text(&mut harness, "/sessions");
    harness.press(KeyCode::Enter);

    let messages = notices(&harness);
    assert!(
        messages.iter().any(|text| {
            text.contains("会话列表读取失败") && text.contains("不受内核持有")
        }),
        "{messages:?}"
    );
    assert!(
        harness
            .frames()
            .iter()
            .all(|frame| frame.method() != Some("turn.submit")),
        "失败也不能退化成模型对话"
    );
}

/// `/review`：宿主先做 git 预检，再异步下发 `subagent.run`，回执渲染成报告、随后注入上下文。
#[test]
fn review_command_runs_precheck_then_subagent_and_injects_report() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    // 工作区是空的 git 仓库（`Harness::start` 只建了目录）：预检会先失败，不会拉起子 Agent。
    type_text(&mut harness, "/review");
    harness.press(KeyCode::Enter);
    assert!(
        harness
            .frames()
            .iter()
            .all(|frame| frame.method() != Some("subagent.run")),
        "预检失败时不应派生评审子 Agent"
    );
    let messages = notices(&harness);
    assert!(
        messages
            .iter()
            .any(|text| text.contains("git") || text.contains("仓库")),
        "应当给出预检原因：{messages:?}"
    );
}

#[test]
fn tasks_command_queries_the_kernel_and_prints_the_snapshot() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    // 响应要在 Enter 之前就位：命令分派会在事件处理里同步等它。
    harness.send(SUBAGENT_LIST_REPLY);
    type_text(&mut harness, "/tasks");
    harness.press(KeyCode::Enter);

    let query = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("subagent.query"))
        .expect("应当发出 subagent.query");
    assert_eq!(
        query
            .params
            .as_ref()
            .and_then(|params| params["action"].as_str()),
        Some("list")
    );
    let messages = notices(&harness);
    assert!(
        messages
            .iter()
            .any(|text| text.contains("task-1") && text.contains("running")),
        "{messages:?}"
    );
}

#[test]
fn undo_is_dispatched_to_the_kernel_and_reported_back() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.send(UNDO_REPLY);
    type_text(&mut harness, "/undo");
    harness.press(KeyCode::Enter);

    assert!(
        harness
            .frames()
            .iter()
            .any(|frame| frame.method() == Some("turn.undo")),
        "/undo 应当异步下发给内核"
    );
    harness.expect_ready(
        |app| {
            app.state.records.iter().any(
                |record| matches!(record, Record::Notice(text) if text.contains("已撤销最近一轮")),
            )
        },
        "撤销结果应当回填到消息流",
    );
    assert_eq!(harness.app.state.status, None, "回执到达后状态行应当收起");
}

/// 记忆工具整组进出表：与配置一致。
///
/// 语义基准是 Python `entry.py` 的 `load_feature_enabled("memory", default=True)`：**缺省开启**。
/// 这条断言不假设缺省值，而是先按同一入口读出预期，再与 `App` 真实装出来的工具表对账，
/// 因此在显式写了 `[memory].enabled = false` 的机器上同样成立。
///
/// 回归的对象：`RegistryOptions::default()` 的 `memory_enabled` 是 `false`，早先 TUI 没有
/// 覆盖它，而 `/settings` 又报 `features.memory = true`——两侧自相矛盾。
#[test]
fn memory_tools_presence_tracks_the_configured_switch() {
    let expected = load_feature_enabled(
        &ConfigEnvironment::from_process(),
        "memory",
        true,
        None,
        None,
    )
    .unwrap_or(true);

    let harness = Harness::start("", ApprovalMode::Manual);
    let names: Vec<String> = harness
        .app
        .registry()
        .tool_inventory()
        .into_iter()
        .map(|(name, _)| name)
        .collect();

    // 四个工具与 `omnicrawl-host` 的 `MEMORY_RUNNERS` 同源；这里写字面量，
    // 工具集变动时这条断言会先响，提醒同步检查缺省开关。
    for tool in [
        "memory_search",
        "memory_read",
        "memory_expand_related",
        "memory_write",
    ] {
        assert_eq!(
            names.iter().any(|name| name == tool),
            expected,
            "记忆工具 {tool} 的进出表应与配置一致（配置读值 {expected}）：{names:?}"
        );
    }
}

/// `/advisor` 的命令路径要让顾问工具真的进出表。
///
/// 回归的对象：宿主能力面早先把 `apply_advisor_config` 直接桩成「暂不可用」，
/// 于是 `/advisor <model>` 会写盘却永远不重建工具表，运行期与磁盘错配。
/// 这条断言直接驱动命令层的落地入口，不经过写盘，因此不会碰真实的 `config.toml`。
#[test]
fn advisor_command_path_toggles_the_advisor_tool() {
    fn has_advisor(harness: &Harness) -> bool {
        harness
            .app
            .registry()
            .tool_inventory()
            .into_iter()
            .any(|(name, _)| name == "advisor")
    }

    let mut harness = Harness::start("", ApprovalMode::Manual);
    // `App::new` 会读本机真实 `config.toml`（测试无法注入隔离 home），
    // 因此先显式置为「关闭」再断言，避免开发机上已启用顾问时误判。
    harness
        .app
        .command_apply_advisor_config(&AdvisorConfig::default())
        .expect("先关闭顾问");
    assert!(!has_advisor(&harness), "未选模型时 advisor 不应进表");

    // `/advisor <model_key>` 落地时调用的就是这个入口。
    harness
        .app
        .command_apply_advisor_config(&AdvisorConfig {
            enabled: true,
            model_key: "advisor-test-model".to_string(),
            effort: "high".to_string(),
            disabled_for_models: Vec::new(),
        })
        .expect("同步顾问配置并重建工具表应当成功");
    assert!(has_advisor(&harness), "启用后 advisor 应当进表");

    // `/advisor off`：关掉后工具立刻剥离（与 Python 的「已从工具表剥离」同义）。
    harness
        .app
        .command_apply_advisor_config(&AdvisorConfig::default())
        .expect("关闭顾问并重建工具表应当成功");
    assert!(!has_advisor(&harness), "关闭后 advisor 应当离表");
}

/// 握手要把稳定前缀的 prompt cache 身份交给内核。
///
/// 回归的对象：宿主早先固定发 `prompt_cache_capable: false` 且身份为空映射，于是
/// 内核派生不出 cache key，GPT 系列拿不到 prompt caching。这里钉住
/// 「`initialize.model.prompt_cache_identity` 带齐七项且都不是空串」。
#[test]
fn handshake_sends_a_stable_prompt_cache_identity() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");

    let line = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("initialize"))
        .expect("宿主应当发出 initialize")
        .to_line();
    let frame: Value = serde_json::from_str(&line).expect("帧是 JSON");
    let identity = frame["params"]["model"]["prompt_cache_identity"]
        .as_object()
        .expect("initialize.model 应带 prompt_cache_identity");

    // 键集与 Python `PromptCacheIdentity` 一致；不含 `model`——它由内核的
    // `build_prompt_cache_key` 补进去。
    let mut keys: Vec<&str> = identity.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "active_skill_context_hash",
            "agent_prompt_version",
            "project_instructions_hash",
            "skill_index_hash",
            "system_prompt_hash",
            "tool_schema_hash",
            "workspace_root",
        ],
        "身份字段集应当与 Python 一致"
    );
    for (key, value) in identity {
        let text = value.as_str().unwrap_or_default();
        assert!(!text.is_empty(), "{key} 不应为空");
        if key.ends_with("_hash") {
            assert_eq!(text.len(), 64, "{key} 应当是 sha256 的十六进制");
            assert!(
                text.chars().all(|character| character.is_ascii_hexdigit()),
                "{key} 应当只含十六进制字符：{text}"
            );
        }
    }
}

/// 原生视觉的开关必须随握手交给内核：图片是直送主模型还是走 `[vision]` 代理由内核判定，
/// 缺了这个字段内核只能按「不是原生视觉」处理，带了 `--native-vision` 的会话会让图片被掉。
#[test]
fn handshake_reports_the_native_vision_switch() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");

    let line = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("initialize"))
        .expect("宿主应当发出 initialize")
        .to_line();
    let frame: Value = serde_json::from_str(&line).expect("帧是 JSON");
    // 字段必须显式出现（省略字段会让旧内核默认成假，但新内核靠它做判定）。
    // 这里的 `Options` 带了 `--base-url`（走命令行渠道），此时配置里当前模型的
    // `native_vision` 不参与判定，因此结果稳定为假，与本机 `~/.OmniCrawl` 的配置无关。
    assert_eq!(
        frame["params"]["model"]["native_vision"],
        Value::Bool(false),
        "initialize.model 应显式带 native_vision"
    );
}

/// 系统提示词与上下文消息必须真的装进 `initialize`（用户报过「模型不遵循系统提示词」）。
///
/// 这一条守的是「装配成功但没发」，以及 `context_messages` 被 `unwrap_or_default` 静默丢空。
#[test]
fn handshake_carries_system_prompt_and_context_messages() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let initialize = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("initialize"))
        .expect("应发出 initialize");
    let model = initialize.params.clone().unwrap_or(Value::Null)["model"].clone();

    // 测试宿主用 `--system-prompt` 覆盖模板（命令行优先），这里断言「装配出来的那份就是发出去的」。
    //
    // `App::new` 读本机真实 `config.toml`，配置里启用顾问时会在命令行文本之后追加顾问区块
    // （这是既定语义，上一轮「advisor 改为读配置」引入），因此这里只钉住「命令行文本是开头」。
    let prompt = model["system_prompt"].as_str().unwrap_or_default();
    assert!(
        prompt.starts_with("你是测试助手。"),
        "系统提示词要以命令行覆盖文本开头，实际：{prompt}"
    );

    // 工具能力说明 / 运行环境这类 user 提示词由 context_messages 承载，不能为空。
    let context = model["context_messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !context.is_empty(),
        "上下文消息不能为空：{}",
        model["context_messages"]
    );
    assert!(
        context
            .iter()
            .all(|message| message["role"] == json!("user")),
        "上下文消息是 system 之外的 user 消息：{context:?}"
    );
    let joined = serde_json::to_string(&context).expect("序列化");
    assert!(
        joined.contains("agent_tmp"),
        "运行环境那条 user 提示词要带上临时目录：{joined}"
    );
}

/// 没给 `--system-prompt` 时必须发**内置模板**（而不是一行占位文案）。
///
/// 曾经的 bug：`load_prompt_runtime` 无条件把 `options.system_prompt` 当显式覆盖传下去，
/// 而它有「你是 OmniCrawl 助手，回答保持简洁。」的默认值兜底，于是
/// `rust/assets/templates/system_prompt.md` 永远不生效——模型收到的 system 只有那一句话。
#[test]
fn handshake_falls_back_to_the_template_without_an_explicit_prompt() {
    let mut harness = Harness::start_with_prompt(HANDSHAKE, ApprovalMode::Manual, 120, None);
    harness.app.handshake().expect("握手应当成功");
    let initialize = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("initialize"))
        .expect("应发出 initialize");
    let model = initialize.params.clone().unwrap_or(Value::Null)["model"].clone();
    let prompt = model["system_prompt"].as_str().unwrap_or_default();

    assert!(
        prompt.contains("OmniCrawl 是一个能够长期处理本地项目任务的 Agent"),
        "没给 --system-prompt 时 system prompt 必须是内置模板，实际：{prompt}"
    );
    assert!(
        prompt.contains("工作守则"),
        "模板正文（工作守则）必须在里面：{prompt}"
    );
    assert!(
        !prompt.contains("回答保持简洁"),
        "占位文案不能顶掉模板：{prompt}"
    );
    // 稳定前缀身份要跟着模板走，否则缓存 key 与实际前缀脱节。
    let identity = &model["prompt_cache_identity"];
    assert_eq!(
        identity["agent_prompt_version"],
        json!("2026-11-26.background-activity-v1")
    );
    assert!(
        identity["system_prompt_hash"]
            .as_str()
            .is_some_and(|hash| hash.len() == 64),
        "system_prompt_hash 应是 sha256：{identity}"
    );
}

/// 粘贴多行 → 输入框里是折叠块；回车提交的是**还原后的原文**。
#[test]
fn pasted_multiline_text_is_folded_then_submitted_in_full() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let pasted = (1..=8)
        .map(|index| format!("第 {index} 行"))
        .collect::<Vec<_>>()
        .join("\n");

    harness.app.handle_event(Event::Paste(pasted.clone()));
    assert_eq!(
        harness.app.state.composer.text(),
        "[粘贴 #1 +8 行]",
        "多行粘贴在输入框里应显示为折叠块"
    );

    harness.press(KeyCode::Enter);
    let submitted = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .expect("应发出 turn.submit");
    assert_eq!(
        submitted.params.clone().unwrap_or(Value::Null)["user_text"],
        json!(pasted),
        "提交的必须是还原后的原文"
    );
}

/// 粘贴一整段图片路径 → 输入框里是图片块，提交时图片随 prompt 一起送（带 `images`）。
#[test]
fn pasted_image_path_becomes_an_image_attachment() {
    let mut harness = Harness::start_with_native_vision(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let file = harness.workspace.join("trace-3200x2922.png");
    std::fs::write(&file, PNG_BYTES).expect("写测试图片");

    harness
        .app
        .handle_event(Event::Paste(file.to_string_lossy().to_string()));
    assert_eq!(
        harness.app.state.composer.text(),
        "[ #1 Image ]",
        "整段就是一个图片路径时应转成图片块"
    );

    harness.press(KeyCode::Enter);
    let submitted = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .expect("应发出 turn.submit");
    let params = submitted.params.clone().unwrap_or(Value::Null);
    assert_eq!(params["user_text"], json!("[ #1 Image ]"));
    let images = params["images"].as_array().expect("应带 images");
    assert_eq!(images.len(), 1, "{params}");
    assert_eq!(images[0]["media_type"], json!("image/png"));
    assert!(!images[0]["data_base64"]
        .as_str()
        .unwrap_or_default()
        .is_empty());
}

/// 剪贴板位图在发送时落盘，并把相对路径写进提问正文（用户要求：方便后续读取）。
///
/// `Ctrl+V` 的图只在内存里，磁盘上原本没有副本；这里钉住「发送那一刻补一份」。
#[test]
fn clipboard_pasted_image_is_archived_when_the_turn_is_sent() {
    let mut harness = Harness::start_with_native_vision(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    // 直接走输入框入口：`Ctrl+V` 的真实位图读的是系统剪贴板，测试里不依赖它。
    harness
        .app
        .state
        .composer
        .insert_clipboard_image("image/png", PNG_BYTES.to_vec());

    harness.press(KeyCode::Enter);
    let submitted = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .expect("应发出 turn.submit");
    let params = submitted.params.clone().unwrap_or(Value::Null);
    let user_text = params["user_text"]
        .as_str()
        .expect("user_text 应当是字符串");
    assert!(user_text.starts_with("[ #1 Image ]"), "{user_text}");
    assert!(user_text.contains("粘贴的图片已保存："), "{user_text}");
    assert!(
        user_text.contains(".omnicrawl/.agent_tmp/images/pasted_"),
        "正文里要给相对工作区的路径：{user_text}"
    );

    let directory = harness
        .workspace
        .join(".omnicrawl")
        .join(".agent_tmp")
        .join("images");
    let entries: Vec<PathBuf> = std::fs::read_dir(&directory)
        .expect("归档目录应当存在")
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert_eq!(entries.len(), 1, "一张图落一份");
    assert_eq!(
        std::fs::read(&entries[0]).expect("应当读到副本"),
        PNG_BYTES,
        "落盘的必须是原字节"
    );
}

/// 粘贴文档：发给模型的正文带「粘贴的文档：」路径注脚，界面只在用户消息下方显示一次路径。
///
/// 回归：注脚曾经连同正文一起进了 `UserRecord.text`，`push_user_documents` 又在下方
/// 逐行铺同一批路径，同一条路径在屏幕上出现两遍。
#[test]
fn pasted_document_path_is_shown_once_under_the_user_message() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let file = harness.workspace.join("plan.md");
    std::fs::write(&file, "# 计划\n").expect("写测试文档");
    let path = file.to_string_lossy().to_string();

    harness.app.state.composer.insert("读一下 ");
    harness.app.handle_event(Event::Paste(path.clone()));
    assert_eq!(
        harness.app.state.composer.text(),
        "读一下 [ #1 .md ]",
        "整段文档路径应折成文档块"
    );

    harness.press(KeyCode::Enter);
    let submitted = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .expect("应发出 turn.submit");
    let params = submitted.params.clone().unwrap_or(Value::Null);
    let user_text = params["user_text"]
        .as_str()
        .expect("user_text 应当是字符串");
    assert!(
        user_text.starts_with("读一下 plan.md"),
        "占位符应展开成文件名：{user_text}"
    );
    assert_eq!(
        user_text.matches("粘贴的文档：").count(),
        1,
        "模型正文只带一段文档注脚：{user_text}"
    );
    assert!(
        user_text.contains(&path),
        "注脚里要有完整路径供模型读文件：{user_text}"
    );

    let Some(Record::User(message)) = harness
        .app
        .state
        .records
        .iter()
        .find(|record| matches!(record, Record::User(_)))
    else {
        panic!("应有用户消息记录：{:?}", harness.app.state.records);
    };
    assert_eq!(message.text, "读一下 plan.md ", "显示正文不含路径注脚");
    assert_eq!(message.documents, vec![path.clone()], "路径单独挂在文档列表上");

    let rendered: Vec<String> = omnicrawl_tui::ui::conversation::display_lines(&harness.app.state, 200)
        .iter()
        .map(|line| {
            line.line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert!(
        rendered.iter().all(|line| !line.contains("粘贴的文档：")),
        "界面不该渲染给模型看的注脚：{rendered:?}"
    );
    assert_eq!(
        rendered.iter().filter(|line| line.contains(&path)).count(),
        1,
        "路径只在用户消息下方出现一次：{rendered:?}"
    );
}

/// 混有其它内容的粘贴仍是文本：不能因为里面出现了一个图片路径就转成图片块。
#[test]
fn pasted_text_mentioning_an_image_path_stays_text() {
    let mut harness = Harness::start_with_native_vision(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let file = harness.workspace.join("a.png");
    std::fs::write(&file, PNG_BYTES).expect("写测试图片");

    let pasted = format!("看一下这张图：{}", file.to_string_lossy());
    harness.app.handle_event(Event::Paste(pasted.clone()));
    assert_eq!(
        harness.app.state.composer.text(),
        pasted,
        "夹了正文的粘贴要原样进输入框"
    );

    harness.press(KeyCode::Enter);
    let submitted = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .expect("应发出 turn.submit");
    let params = submitted.params.clone().unwrap_or(Value::Null);
    assert_eq!(params["user_text"], json!(pasted));
    assert!(
        params["images"].as_array().is_none_or(Vec::is_empty),
        "没有图片时不该带附件：{params}"
    );
}

/// 输入框的上下键回看：提交过的消息按 bash 式回看，未提交的草稿切走还能切回来。
///
/// 覆盖用户要求的四点：①上下键能取回之前发过的消息；②输入框里有文本时切走再切回
/// 内容不丢；③已发消息记入历史、斜杠命令不记；④光标停在取回文本的末尾。
#[test]
fn composer_up_down_browses_sent_messages_and_restores_the_draft() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");

    // 两次真实提交（都不是斜杠命令）→ 进历史。每条提交后先把回合收尾，否则下一条
    // 会按「生成期间 Enter」进排队队列而不是直接提交。
    for (index, text) in ["第一问", "第二问"].into_iter().enumerate() {
        harness.app.state.composer.insert(text);
        harness.press(KeyCode::Enter);
        let turn_id = format!("turn-{}", index + 1);
        harness.send(&format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"turn.finished\",\"params\":{{\"turn_id\":\"{turn_id}\",\
             \"final_text\":\"\",\"reasoning\":\"\",\"model_turns\":1,\"tool_calls\":0,\"paused\":false}}}}\n"
        ));
        harness.expect_ready(|app| !app.state.turn.is_running(), "回合应当收尾");
    }
    let submitted: Vec<String> = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .filter_map(|frame| frame.params.clone())
        .map(|params| params["user_text"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(submitted, vec!["第一问", "第二问"], "两次提交都应发给内核");

    // 草稿：还没发出去的内容。
    harness.app.state.composer.insert("半截草稿");

    // 上键：回到最新一条已发消息，光标落在末尾（全角三字按显示宽度占 6 列）。
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.state.composer.text(), "第二问");
    assert_eq!(
        harness.app.state.composer.cursor_position(80),
        (0, 6),
        "光标应在取回文本的末尾"
    );
    assert_eq!(
        harness.app.state.scroll_from_bottom, 0,
        "历史被消费时不该同时滚会话"
    );

    harness.press(KeyCode::Up);
    assert_eq!(harness.app.state.composer.text(), "第一问");

    // 下键逐条回来，再按一次恢复草稿。
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.state.composer.text(), "第二问");
    harness.press(KeyCode::Down);
    assert_eq!(
        harness.app.state.composer.text(),
        "半截草稿",
        "草稿切走再切回不能丢"
    );
}

/// 多行输入框里的上下键先在显示行间移动，触顶/触底才切换历史并恢复多行草稿。
#[test]
fn composer_up_down_moves_within_multiline_draft_and_history() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 80, 30));
    let width = harness.app.composer_text_rect().width;
    assert!(width > 10, "测试需要足够宽的输入框：{width}");

    harness
        .app
        .state
        .composer
        .history_record("历史第一行\n历史第二行");
    harness.app.state.composer.insert("草稿第一行\n草稿第二行");
    assert_eq!(harness.app.state.composer.cursor_position(width), (1, 10));

    // 多行草稿逐行上：框内移动不改写文本，也不进入历史浏览态。
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.state.composer.text(), "草稿第一行\n草稿第二行");
    assert_eq!(harness.app.state.composer.cursor_position(width), (0, 10));
    assert!(!harness.app.state.composer.is_browsing_history());

    // 触顶再上：切到最新一条多行历史，光标落在历史末尾。
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.state.composer.text(), "历史第一行\n历史第二行");
    assert!(harness.app.state.composer.is_browsing_history());
    assert_eq!(harness.app.state.composer.cursor_position(width), (1, 10));

    // 历史内部移动：上到首行、下回末行，都不切换条目。
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.state.composer.text(), "历史第一行\n历史第二行");
    assert!(harness.app.state.composer.is_browsing_history());
    assert_eq!(harness.app.state.composer.cursor_position(width), (0, 10));
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.state.composer.text(), "历史第一行\n历史第二行");
    assert!(harness.app.state.composer.is_browsing_history());
    assert_eq!(harness.app.state.composer.cursor_position(width), (1, 10));

    // 触底再下：恢复多行草稿并退出浏览态。
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.state.composer.text(), "草稿第一行\n草稿第二行");
    assert!(!harness.app.state.composer.is_browsing_history());
    assert_eq!(harness.app.state.composer.cursor_position(width), (1, 10));
}

/// 斜杠命令不进历史，且命令菜单打开时上下键仍优先服务菜单。
#[test]
fn command_menu_keeps_arrow_keys_and_commands_are_not_recorded() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");

    harness.app.state.composer.insert("问一句");
    harness.press(KeyCode::Enter);
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"method\":\"turn.finished\",\"params\":{\"turn_id\":\"turn-1\",\
         \"final_text\":\"\",\"reasoning\":\"\",\"model_turns\":1,\"tool_calls\":0,\"paused\":false}}\n",
    );
    harness.expect_ready(|app| !app.state.turn.is_running(), "回合应当收尾");
    // `/mcp` 走命令层：不产生 turn.submit，也不该进历史。
    type_text(&mut harness, "/mcp");
    harness.press(KeyCode::Enter);

    // 命令菜单开着时上下键只移动候选，不碰历史。
    harness.app.state.composer.clear();
    type_text(&mut harness, "/se");
    assert!(harness.app.state.composer.menu().is_open());
    let matches = harness.app.state.composer.menu().matches().len();
    assert!(matches >= 1, "/se 应命中候选：{matches}");
    harness.press(KeyCode::Up);
    assert_eq!(
        harness.app.state.composer.text(),
        "/se",
        "菜单打开时上下键不该改写输入框"
    );
    assert!(
        !harness.app.state.composer.is_browsing_history(),
        "按键应由命令菜单消费，不能落到历史回看"
    );
    assert_eq!(harness.app.state.scroll_from_bottom, 0, "也不该同时滚会话");

    // 收起菜单后回看：只有那条非命令消息。
    harness.app.state.composer.clear();
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.state.composer.text(), "问一句");
    harness.press(KeyCode::Up);
    assert_eq!(
        harness.app.state.composer.text(),
        "问一句",
        "斜杠命令不进历史，所以上键到此为止"
    );
}

/// 用户报的场景：模型重试之后，输入框上边框的状态显示不再自动刷新。
///
/// 三条断言把链路钉死：帧驱动下重试提示真的落到状态行（`Status` / `RetryStatus`
/// 必须置脏输入块，否则 `needs_redraw` 会让事件循环整帧跳过绘制），模型重新出内容后
/// 提示让位回运行态，回合结束状态行收起。
#[test]
fn retry_status_reaches_the_status_line_and_steps_aside() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.state.composer.insert("问一句");
    harness.press(KeyCode::Enter);
    assert!(harness.app.state.turn.is_running());

    // 重试提示到达：状态行要变，而且这一变必须被事件循环看见。
    harness.app.needs_redraw();
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"method\":\"turn.retry_status\",\
         \"params\":{\"message\":\"请求失败，正在自动重试（第1次）\"}}\n",
    );
    harness.expect_ready(
        |app| app.state.status.as_deref() == Some("请求失败，正在自动重试（第1次）"),
        "重试提示应当落到状态行",
    );
    assert!(
        harness.app.needs_redraw(),
        "状态行变了却不请求重画：事件循环会整帧跳过，界面停在旧文字上"
    );

    // 模型重新出内容：提示让位回运行态（默认文案由回合态给出）。
    harness
        .send("{\"jsonrpc\":\"2.0\",\"method\":\"turn.delta\",\"params\":{\"text\":\"答复\"}}\n");
    harness.expect_ready(
        |app| app.state.status.is_none(),
        "模型重新出内容后提示应当让位",
    );
    assert!(harness.app.needs_redraw(), "让位同样要重画");

    // 回合结束：状态行收起。
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"method\":\"turn.finished\",\"params\":{\"turn_id\":\"turn-1\",\
         \"final_text\":\"答复\",\"reasoning\":\"\",\"model_turns\":1,\"tool_calls\":0,\
         \"paused\":false}}\n",
    );
    harness.expect_ready(|app| !app.state.turn.is_running(), "回合应当收尾");
    assert_eq!(harness.app.state.status, None);
}

#[test]
fn retry_exhausted_failure_resets_the_status_line_and_offers_retry() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.state.composer.insert("问一句");
    harness.press(KeyCode::Enter);
    assert!(harness.app.state.turn.is_running(), "提交后应进入运行态");

    let submitted = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .expect("应发出 turn.submit");
    let submit_id = submitted.id().expect("turn.submit 应当带 id");

    // 重试过程中的状态行：这正是以前会留在屏幕上的那句。
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"method\":\"turn.retry_status\",\
         \"params\":{\"message\":\"请求失败，正在自动重试（第4次）\"}}\n",
    );
    harness.expect_ready(
        |app| app.state.status.as_deref() == Some("请求失败，正在自动重试（第4次）"),
        "重试提示应当落到状态行",
    );

    // 重试耗尽：内核用 turn.submit 的错误响应终结这一回合（不发 turn.finished）。
    let id = match &submit_id {
        Id::Number(value) => *value,
        other => panic!("id 应当是数字：{other:?}"),
    };
    harness.send(&format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32603,\"message\":\
         \"上游错误已达到本回合自动重试上限，已停止本次请求。connection reset\"}}}}\n"
    ));

    // 1) 状态行必须复位，不能停在「正在自动重试」。
    harness.expect_ready(
        |app| !app.state.turn.is_running(),
        "失败响应后应当退出运行态",
    );
    assert_eq!(
        harness.app.state.status, None,
        "重试耗尽后状态行必须清空，不能停在「正在自动重试」"
    );

    // 2) 消息流里要有一条带重试按钮的失败记录。
    let index = harness
        .app
        .state
        .last_failure_slot()
        .expect("失败应当落进消息流");
    assert!(
        harness.app.state.failure_is_retryable(index),
        "网络类失败应当提供重试：{:?}",
        harness.app.state.records
    );

    // 3) 走真实的鼠标点击路径（用户就是这样点的），而不是直接调内部方法。
    let area = Rect::new(0, 0, 80, 24);
    harness.app.set_viewport(area);
    let conversation = omnicrawl_tui::ui::layout(area, &harness.app.state).conversation;
    // 该失败记录在显示行里的位置：从会话区顶部往下找到按钮那一行。
    let button_row = (0..conversation.height as usize)
        .find(|row| {
            matches!(
                omnicrawl_tui::ui::conversation::hit_test(
                    &harness.app.state,
                    conversation,
                    harness.app.state.scroll_from_bottom,
                    *row,
                ),
                Some(omnicrawl_tui::ui::conversation::LineHit::RetryTurn { .. })
            )
        })
        .expect("会话区里应当画出了重试按钮");
    let before = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .count();
    let text = omnicrawl_tui::ui::conversation::text_area(conversation);
    harness.app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        text.x + 1,
        conversation.y + button_row as u16,
    ));
    let after = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .count();
    assert_eq!(after, before + 1, "点重试要重新发出 turn.submit");
    assert!(
        harness.app.state.turn.is_running(),
        "重试应当重新进入运行态"
    );
    let resent = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .next_back()
        .expect("应发出重试的 turn.submit");
    assert_eq!(
        resent.params.clone().unwrap_or(Value::Null)["user_text"],
        "问一句",
        "重试要原样重发那条用户消息"
    );
    assert_eq!(
        resent.params.clone().unwrap_or(Value::Null)["retry"],
        json!(true),
        "重试帧必须标记 retry，内核据此不再重复落一条 user_message"
    );

    // 用过的失败记录不再提供按钮，避免连点重复重发。
    assert!(!harness.app.state.failure_is_retryable(index));

    // 重试是接着失败那次跑，不是新的提问：消息流里不能出现第二条一模一样的用户消息，
    // 否则同一句话在界面上显示两遍（内核侧对应地也不再落一条 `user_message`）。
    let user_messages = harness
        .app
        .state
        .records
        .iter()
        .filter(|record| matches!(record, Record::User(user) if user.text == "问一句"))
        .count();
    assert_eq!(user_messages, 1, "重试不该再推一条用户消息");
}

#[test]
fn settings_wheel_steps_through_open_search_options_without_dismissing_them() {
    use omnicrawl_tui::ui::settings::{HitAction, SettingsState, SettingsValues, WebSearchRow};

    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    let values = SettingsValues::new(128_000, 80, vec![]).with_web_search(WebSearchRow {
        engine: "tavily".to_string(),
        ..WebSearchRow::default()
    });
    let mut settings = SettingsState::new(values);
    let row = settings.rows().iter().position(|key| *key == "web_search").unwrap();
    settings.click(HitAction::Row(row));
    settings.handle_key(KeyCode::Enter);
    let initial = settings.dropdown().unwrap().selected;
    settings.record_hit(Rect::new(25, 4, 30, 1), HitAction::Option(initial));
    harness.app.settings = Some(settings);
    for (kind, expected) in [
        (MouseEventKind::ScrollDown, initial + 1),
        (MouseEventKind::ScrollUp, initial),
    ] {
        harness.app.handle_event(mouse(kind, 30, 4));
        let settings = harness.app.settings.as_ref().unwrap();
        assert_eq!(settings.dropdown().unwrap().selected, expected);
    }
}

/// 设置面板打开时粘贴要落进当前字段的输入态，且不落到主输入框。
///
/// 回归的对象：`Event::Paste` 分支早先要求 `settings.is_none()`，bracketed paste 送来的
/// 长凭据因此被整条丢掉（面板里只能逐字符敲）。
///
/// 面板状态直接注入（不用 `/settings`）：这样渠道行是确定的，不与本机 `config.toml` 耦合。
#[test]
fn pasting_into_an_open_settings_panel_reaches_the_editing_field() {
    use omnicrawl_tui::ui::settings::{
        ChannelField, ChannelRow, SettingsState, SettingsValues, ToolSwitchRow,
    };

    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    type_text(&mut harness, "草稿");
    harness.app.settings = Some(SettingsState::new(
        SettingsValues::new(128_000, 80, Vec::<ToolSwitchRow>::new()).with_channels(
            vec![ChannelRow {
                key: "probe".to_string(),
                profile_id: "probe-profile".to_string(),
                name: "探测渠道".to_string(),
                provider: "openai".to_string(),
                protocol: "chat_completions".to_string(),
                base_url: "https://api.example.com/v1".to_string(),
                api_key: String::new(),
                model_id: "gpt-5.2".to_string(),
                user_agent: String::new(),
                enabled: true,
            }],
            "probe",
            ChannelRow::default(),
        ),
    ));

    // 模型管理 → 渠道表单 → API Key 行（字段顺序里的第 5 个）。
    harness.press(KeyCode::Enter); // 进右侧面板
    harness.press(KeyCode::Enter); // 编辑选中渠道
    for _ in 0..4 {
        harness.press(KeyCode::Down);
    }
    let settings = harness.app.settings.as_ref().expect("面板应开着");
    assert_eq!(
        settings.channel_form().map(|form| form.field),
        Some(ChannelField::ApiKey),
        "字段游标应停在 API Key 行"
    );

    harness
        .app
        .handle_event(Event::Paste("sk-pasted-from-clipboard\n".to_string()));
    harness.press(KeyCode::Enter); // 提交字段

    let settings = harness.app.settings.as_ref().expect("面板应开着");
    let form = settings.channel_form().expect("仍在渠道表单");
    assert_eq!(
        form.row.api_key, "sk-pasted-from-clipboard",
        "粘贴的凭据应落进 API Key 字段（且只取首行）"
    );
    assert_eq!(
        harness.app.state.composer.text(),
        "草稿",
        "设置面板打开时粘贴不能落到主输入框"
    );
}

/// 子代理调用卡后面的「查看会话」：灰色、悬停转淡黄，点击才开窗，再点不重复开。
///
/// 回归的对象：批次事件一到就自动开窗（用户要求改成点击查看），以及按钮画得出来
/// 却既不亮也点不动。
#[test]
fn view_session_button_opens_the_window_only_when_clicked() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));
    // 用例只验按钮与绑定：流水落临时区，且不给可执行文件（否则会真弹窗）。
    harness.app.state.subagent_stream_root =
        std::env::temp_dir().join(format!("oc-host-view-{}", std::process::id()));
    harness.app.state.subagent_window_exe = None;

    let now = Instant::now();
    harness.app.state.begin_turn(
        "turn-1".to_string(),
        "查一查".to_string(),
        Vec::new(),
        Vec::new(),
    );
    harness.app.state.apply(
        &omnicrawl_ipc::bridge::HostEvent::ToolStarted(omnicrawl_ipc::bridge::ToolStartedPayload {
            step: 1,
            call: omnicrawl_core::ToolCall {
                name: "subagent_run".to_string(),
                arguments: json!({}).as_object().cloned().unwrap_or_default(),
                id: "call_child".to_string(),
                function_name: "subagent_run".to_string(),
            },
        }),
        now,
    );
    harness.app.state.apply(
        &omnicrawl_ipc::bridge::HostEvent::SubagentEvent(
            omnicrawl_ipc::bridge::SubagentEventPayload {
                name: "subagent.batch.created".to_string(),
                payload: json!({
                    "batch_id": "batch-probe",
                    "origin_call_id": "call_child",
                }),
            },
        ),
        now,
    );

    // 批次一到不开窗，也不往消息流补受理提示：入口就是那张卡后面的按钮。
    assert!(!harness.app.state.subagent_window.is_opened("batch-probe"));
    assert!(!harness
        .app
        .state
        .records
        .iter()
        .any(|record| matches!(record, Record::SubagentWindow(_))));

    let viewport = Rect::new(0, 0, 100, 30);
    let conversation = omnicrawl_tui::ui::layout(viewport, &harness.app.state).conversation;
    let text = omnicrawl_tui::ui::conversation::text_area(conversation);
    let (row, (start, width)) = (0..conversation.height as usize)
        .find_map(|row| {
            omnicrawl_tui::ui::conversation::card_button_columns(
                &harness.app.state,
                conversation,
                harness.app.state.scroll_from_bottom,
                row,
            )
            .map(|button| (row, button))
        })
        .expect("子代理调用卡后面应当画出「查看会话」按钮");
    let column = text.x + start + width / 2;

    // 悬停：归属这张卡，渲染层据此把它染成淡黄色。
    harness.app.handle_event(mouse(
        MouseEventKind::Moved,
        column,
        conversation.y + row as u16,
    ));
    assert_eq!(
        harness.app.state.subagent_view_hover(),
        Some("call_child"),
        "鼠标移到「查看会话」上要把这张卡记成悬停"
    );

    // 点击：拿不到可执行文件时只跳过开窗，但绑定必须还在（真实环境里这里会开窗）。
    harness.app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        column,
        conversation.y + row as u16,
    ));
    assert_eq!(
        harness.app.state.subagent_view_batch("call_child"),
        Some("batch-probe"),
        "点击后绑定仍应可用于再次查看"
    );
    let _ = std::fs::remove_dir_all(&harness.app.state.subagent_stream_root);
}

/// 「立即结束」按钮：真实 `monitor` 工具卡（`call_id` 是内核 id、任务 id 在参数里）
/// 也必须能悬停点亮、点击生效。
///
/// 回归的对象：悬停与点击都要求 `call_id` 以 `monitor:` 开头，而模型调 `monitor` 工具
/// 形成的卡片拿到的是内核 id——按钮画得出来，鼠标放上去却不变色、点了也没有任何反应。
#[test]
fn stop_button_on_a_monitor_tool_call_brightens_and_interrupts_the_wait() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));

    let now = Instant::now();
    harness.app.state.begin_turn(
        "turn-1".to_string(),
        "等后台任务".to_string(),
        Vec::new(),
        Vec::new(),
    );
    harness.app.state.apply(
        &omnicrawl_ipc::bridge::HostEvent::ToolStarted(omnicrawl_ipc::bridge::ToolStartedPayload {
            step: 1,
            call: omnicrawl_core::ToolCall {
                name: "monitor".to_string(),
                arguments: json!({
                    "action": "poll",
                    "monitor_id": "monitor-probe",
                    "wait_seconds": 60
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
                id: "call_probe".to_string(),
                function_name: "monitor".to_string(),
            },
        }),
        now,
    );

    let viewport = Rect::new(0, 0, 100, 30);
    let conversation = omnicrawl_tui::ui::layout(viewport, &harness.app.state).conversation;
    let text = omnicrawl_tui::ui::conversation::text_area(conversation);
    let (row, (start, width)) = (0..conversation.height as usize)
        .find_map(|row| {
            omnicrawl_tui::ui::conversation::card_button_columns(
                &harness.app.state,
                conversation,
                harness.app.state.scroll_from_bottom,
                row,
            )
            .map(|button| (row, button))
        })
        .expect("运行中的 monitor 工具卡应当画出「立即结束」按钮");
    let column = text.x + start + width / 2;

    // 悬停：按钮归属的卡片被记下来，渲染层据此把它染成淡黄色。
    harness.app.handle_event(mouse(
        MouseEventKind::Moved,
        column,
        conversation.y + row as u16,
    ));
    assert_eq!(
        harness.app.state.stop_button_hover(),
        Some("call_probe"),
        "鼠标移到「立即结束」上要把这张卡记成悬停，否则按钮不会变淡黄"
    );

    // 点击：走到打断等待这一步（这里没有在等的任务，回一句「无事可做」也是命中了的证据）。
    harness.app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        column,
        conversation.y + row as u16,
    ));
    let notice = harness
        .app
        .state
        .notice_line_text(Instant::now())
        .unwrap_or_default()
        .to_string();
    assert!(
        notice.contains("monitor-probe"),
        "点「立即结束」应当针对参数里的任务 id 动作：{notice:?}"
    );
}

/// 重试按钮：悬停必须点亮、点击必须重发。
///
/// 回归的对象：失败提示那行用 `DisplayLine::with_button` 登记「重试」的列区间，而该字段
/// 原本只服务于工具卡标题行的「立即结束」/「查看会话」——`on_card_button` 一旦命中就
/// **跳过**重试按钮的命中判定。于是重试按钮永远不悬停（不变淡黄），点击还会先被
/// 卡片按钮分支吞掉：既不停监控、也不打开子代理窗口，什么都不发生。
#[test]
fn retry_button_brightens_on_hover_and_resends_the_turn() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));
    harness.app.state.composer.insert("再问一次");
    harness.press(KeyCode::Enter);
    let submit_id = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .and_then(|frame| frame.id().cloned())
        .expect("应发出 turn.submit");
    let Id::Number(id) = submit_id else {
        panic!("id 应当是数字");
    };
    harness.send(&format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32603,\"message\":\
         \"上游错误已达到本回合自动重试上限，已停止本次请求。connection reset\"}}}}\n"
    ));
    harness.expect_ready(
        |app| !app.state.turn.is_running() && app.state.last_failure_slot().is_some(),
        "失败响应后应当留下一条失败记录",
    );

    let conversation =
        omnicrawl_tui::ui::layout(Rect::new(0, 0, 100, 30), &harness.app.state).conversation;
    let text = omnicrawl_tui::ui::conversation::text_area(conversation);
    let row = (0..conversation.height as usize)
        .find(|row| {
            matches!(
                omnicrawl_tui::ui::conversation::hit_test(
                    &harness.app.state,
                    conversation,
                    harness.app.state.scroll_from_bottom,
                    *row,
                ),
                Some(omnicrawl_tui::ui::conversation::LineHit::RetryTurn { .. })
            )
        })
        .expect("失败提示上应当画出「重试」按钮");
    let screen_row = conversation.y + row as u16;

    harness
        .app
        .handle_event(mouse(MouseEventKind::Moved, text.x + 2, screen_row));
    assert!(
        harness.app.state.retry_button_hover().is_some(),
        "鼠标停在「重试」上必须记成悬停，否则按钮不会变淡黄"
    );

    let before = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .count();
    harness.app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        text.x + 2,
        screen_row,
    ));
    let after = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .count();
    assert_eq!(after, before + 1, "点「重试」必须重新发出一条 turn.submit");
}

/// 回合在工具批次进行中失败：鼠标不能再被「等审批」锁死。
///
/// 回归的对象：`fail_turn_with` 只复位回合状态，不卸下未决的工具批次；`state.waiting()`
/// 仍返回那条批次，`handle_mouse` 的 `interactive` 判据因此恒为假——重试按钮画得出来、
/// 看着能点，实际点上去毫无反应（拖选、点卡片也同样失效）。
#[test]
fn a_turn_failing_mid_batch_does_not_freeze_the_mouse() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));
    harness.app.state.composer.insert("跑个工具");
    harness.press(KeyCode::Enter);

    // 内核派来一批需要审批的调用：界面进入「等审批」，鼠标此刻本就该被锁住。
    harness.send(&tool_batch(
        7,
        "{\"turn_id\":\"turn-0\",\"step\":1,\"calls\":[{\"name\":\"bash\",\"arguments\":\
         {\"command\":\"echo hi\"},\"id\":\"c1\",\"function_name\":\"bash\"}]}",
    ));
    harness.expect_ready(|app| app.state.waiting().is_some(), "应当进入等审批");

    // 这一回合在审批前就因为上游失败而终止（`turn.submit` 的错误响应）。
    let id = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("turn.submit"))
        .and_then(|frame| frame.id().cloned())
        .expect("应发出 turn.submit");
    let Id::Number(id) = id else {
        panic!("id 应当是数字");
    };
    harness.send(&format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32603,\"message\":\
         \"上游错误已达到本回合自动重试上限，已停止本次请求。connection reset\"}}}}\n"
    ));
    harness.expect_ready(
        |app| !app.state.turn.is_running() && app.state.last_failure_slot().is_some(),
        "失败响应后应当留下一条失败记录",
    );

    let conversation =
        omnicrawl_tui::ui::layout(Rect::new(0, 0, 100, 30), &harness.app.state).conversation;
    let text = omnicrawl_tui::ui::conversation::text_area(conversation);
    let row = (0..conversation.height as usize)
        .find(|row| {
            matches!(
                omnicrawl_tui::ui::conversation::hit_test(
                    &harness.app.state,
                    conversation,
                    harness.app.state.scroll_from_bottom,
                    *row,
                ),
                Some(omnicrawl_tui::ui::conversation::LineHit::RetryTurn { .. })
            )
        })
        .expect("失败提示上应当有「重试」按钮");
    let screen_row = conversation.y + row as u16;

    let before = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .count();
    harness.app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        text.x + 2,
        screen_row,
    ));
    let after = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .count();
    assert_eq!(
        after,
        before + 1,
        "回合已经失败，残留的工具批次不该再把鼠标锁在「等审批」上"
    );
}

/// 输入框的撤回 / 复原键：`Ctrl+Z` 退掉这一段编辑，`Ctrl+Y` 再按回来。
#[test]
fn ctrl_z_and_ctrl_y_undo_and_redo_composer_edits() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));

    for ch in "撤回这段".chars() {
        harness.press(KeyCode::Char(ch));
    }
    assert_eq!(harness.app.state.composer.text(), "撤回这段");

    harness.app.handle_event(Event::Key(KeyEvent::new(
        KeyCode::Char('z'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(
        harness.app.state.composer.text(),
        "",
        "一段连续输入合成一组，撤回一次退掉整段"
    );

    harness.app.handle_event(Event::Key(KeyEvent::new(
        KeyCode::Char('y'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(
        harness.app.state.composer.text(),
        "撤回这段",
        "复原把刚撤回的那段再按回来"
    );
}

/// 鼠标右键点输入框就把剪贴板内容贴到插入点；落在输入框之外不动输入框。
#[test]
fn right_click_over_the_composer_pastes_the_clipboard() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Auto);
    harness.app.handshake().expect("握手应当成功");
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));

    // 写不进剪贴板（无桌面会话）时这条通路读不到文本，断言随之跳过。
    let Ok(()) = omnicrawl_tui::clipboard::copy_text("右键粘进来的内容") else {
        return;
    };
    let area = harness.app.composer_text_rect();
    harness.app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Right),
        area.x + 1,
        area.y,
    ));
    assert_eq!(
        harness.app.state.composer.text(),
        "右键粘进来的内容",
        "右键把剪贴板文本贴到插入点"
    );

    // 清干净再试一次：右键落在会话区不该动输入框。
    harness.app.state.composer.clear();
    harness
        .app
        .handle_event(mouse(MouseEventKind::Down(MouseButton::Right), 1, 0));
    assert_eq!(harness.app.state.composer.text(), "");
}

/// 设置面板进入「会话管理」页：列表读取必须是**发出即返回**的异步请求。
///
/// 索引动辄上千条会话、内核还要逐条判定空占位，同步往返会把按键到重绘整条链路卡住。
/// 这里验证两点：进页只发一条 `session.list`；列表在响应帧到达后才回填。
#[test]
fn opening_the_sessions_pane_requests_the_list_without_blocking() {
    // 面板要读配置才能打开；CI 上没有用户配置，测试自己补一份（Drop 时恢复）。
    let config = LlmConfigGuard::install();
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手应当成功");

    // 用 `/settings` 打开面板，再按 Down 走到左栏的「会话管理」，出现列表请求即停。
    // 不写死按键次数：左栏行序与「打开时默认选中的行」都取决于运行环境。
    type_text(&mut harness, "/settings");
    harness.press(KeyCode::Enter);
    let list_requests = |harness: &Harness| -> Vec<Frame> {
        harness
            .frames()
            .into_iter()
            .filter(|frame| frame.method() == Some("session.list"))
            .collect()
    };
    for _ in 0..ROW_ORDER.len() + 2 {
        if !list_requests(&harness).is_empty() {
            break;
        }
        harness.press(KeyCode::Down);
    }

    let requests = list_requests(&harness);
    assert_eq!(requests.len(), 1, "进页只应发出一条列表请求");

    // 列表还没回填时继续按键不应重复请求。
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Up);
    let again = harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("session.list"))
        .count();
    assert_eq!(again, 1, "列表未回填时不该被按键重复触发");

    // 响应到达后回填：标题与条数进入该页。
    let id = requests[0].id().cloned().expect("请求帧带 id");
    let id = serde_json::to_string(&id).expect("id 可序列化");
    harness.send(&format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"sessions\":[{}],\"current_session_id\":\"{SESSION_ID}\"}}}}
",
        session_entry_json()
    ));
    harness.expect_ready(
        |app| {
            app.settings
                .as_ref()
                .is_some_and(|settings| settings.session_rows().len() == 1)
        },
        "会话列表的响应应当回填成一行",
    );
    let settings = harness.app.settings.as_ref().expect("面板仍开着");
    assert_eq!(settings.session_rows()[0].title, "旧会话");
    // 配置在用例结束时恢复（Drop），这里显式收尾说明它的生命周期覆盖整个用例。
    drop(config);
}

#[test]
fn new_session_waits_asynchronously_and_preserves_the_old_session_on_error() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手");
    let previous = harness.app.current_session_id();
    harness.app.state.notice("旧会话仍然可见".to_string());
    type_text(&mut harness, "/new");
    let started = Instant::now();
    harness.press(KeyCode::Enter);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(harness.app.current_session_id(), previous);
    let request = harness.frames().into_iter().find(|frame| frame.method() == Some("session.new")).expect("新建请求");
    let response = Frame::error_response(request.id().unwrap().clone(), omnicrawl_ipc::ErrorObject::new(-32603, "存储不可写"));
    harness.send(&format!("{}\n", response.to_line()));
    harness.expect_ready(|app| app.state.records.iter().any(|record| matches!(record, Record::Notice(text) if text.contains("存储不可写"))), "等待拒绝回执");
    assert_eq!(harness.app.current_session_id(), previous);
    assert!(notices(&harness).iter().any(|text| text.contains("旧会话仍然可见")));
}

#[test]
fn new_session_defers_followup_input_until_its_delayed_response() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().unwrap();
    disable_suggestions(&mut harness);
    type_text(&mut harness, "/new");
    harness.press(KeyCode::Enter);
    let request = harness.frames().into_iter().find(|frame| frame.method() == Some("session.new")).unwrap();
    type_text(&mut harness, "新会话任务");
    harness.press(KeyCode::Enter);
    assert!(!harness.frames().iter().any(|frame| frame.method() == Some("turn.submit")));
    harness.send(&format!("{}\n", Frame::response(request.id().unwrap().clone(), json!({"session_id": "20260102-000000-abcdef"})).to_line()));
    harness.expect_ready(|app| app.state.turn.is_running(), "新会话回执后提交排队消息");
    assert_eq!(harness.app.current_session_id(), "20260102-000000-abcdef");
    assert_eq!(harness.frames().iter().filter(|frame| frame.method() == Some("turn.submit")).count(), 1);
}

/// 一次内核帧的结束符（脚本按行切帧）。
const NL: &str = "\n";

/// 把当前界面画进 `TestBackend`，返回整屏文本（宽字符只留一格，中文不被空格拆开）。
fn screen_text(harness: &Harness) -> Vec<String> {
    let backend = ratatui::backend::TestBackend::new(100, 30);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| omnicrawl_tui::ui::render(frame, &harness.app.state, None))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let width = buffer.area.width as usize;
    buffer
        .content
        .chunks(width)
        .map(|row| {
            let mut line = String::new();
            let mut skip = 0usize;
            for cell in row {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let symbol = cell.symbol();
                line.push_str(symbol);
                skip = unicode_width::UnicodeWidthStr::width(symbol).saturating_sub(1);
            }
            line
        })
        .collect()
}

/// `/new` 之后回到首屏：会话清空、欢迎块（Logo + 徽标）静态复位（旧乱码入场已移除），
/// 上一会话的正文彻底消失，且不再往会话流里追加任何 `/new` 提示。
///
/// 用户报的场景：输入 `/new` 回车后，会话区上方是一大片空白。
#[test]
fn a_new_session_keeps_the_welcome_page() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().unwrap();
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));
    disable_suggestions(&mut harness);
    // 与真实启动同一条路：先对齐欢迎页徽标（模型 / 审批模式 / MCP），首屏字形保持静态。
    let started = Instant::now();
    harness.app.start_startup_transition(started);
    harness
        .app
        .tick_startup_transition(started + Duration::from_secs(2));

    // 先跑一轮真实对话，让 `/new` 有东西可清。
    type_text(&mut harness, "你好");
    harness.press(KeyCode::Enter);
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"method\":\"turn.delta\",\"params\":{\"text\":\"旧会话的回复\"}}\n",
    );
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"method\":\"turn.finished\",\"params\":{\"turn_id\":\"turn-1\",\
         \"final_text\":\"\",\"reasoning\":\"\",\"model_turns\":1,\"tool_calls\":0,\"paused\":false}}\n",
    );
    harness.expect_ready(|app| !app.state.turn.is_running(), "回合收尾");
    assert!(screen_text(&harness)
        .iter()
        .any(|line| line.contains("旧会话的回复")));

    type_text(&mut harness, "/new");
    harness.press(KeyCode::Enter);
    let request = harness
        .frames()
        .into_iter()
        .find(|frame| frame.method() == Some("session.new"))
        .expect("应发出 session.new");
    harness.send(&format!(
        "{}\n",
        Frame::response(
            request.id().unwrap().clone(),
            json!({"session_id": "20260102-000000-abcdef"})
        )
        .to_line()
    ));
    harness.expect_ready(
        |app| app.current_session_id() == "20260102-000000-abcdef",
        "等待新会话回执",
    );
    harness.app.drain_frames();
    assert!(
        harness.app.state.records.is_empty(),
        "/new 后不该再追加提示记录：{:?}",
        harness.app.state.records
    );
    // `/new` 回到静态首屏，启动转场不会重播；推进到落定后再看首屏。
    harness
        .app
        .tick_startup_transition(Instant::now() + Duration::from_secs(2));

    let rows = screen_text(&harness);
    assert!(
        rows.iter().any(|line| line.contains("██████")),
        "新会话必须回到欢迎页（块字 Logo）：{rows:#?}"
    );
    assert!(
        !rows.iter().any(|line| line.contains("已新开会话")),
        "/new 成功后不再显示提示：{rows:#?}"
    );
    assert!(
        !rows.iter().any(|line| line.contains("旧会话的回复")),
        "上一会话的正文必须清干净：{rows:#?}"
    );
    // 徽标仍在欢迎块的最后一行且四段可点。
    let areas = harness.app.state.welcome_badge_areas();
    assert!(
        areas.iter().all(Option::is_some),
        "欢迎页徽标的四段都应可点：{areas:?}"
    );
    let badge_row = areas[0].expect("模型名可点").y as usize;
    assert!(
        rows[badge_row].contains("APPROVAL"),
        "徽标行认错了：{rows:#?}"
    );
}

/// 会话区上方那几行（输入框与底部 HUD 之前）——它们变了就是读者手里的画面在动。
///
/// 右缘两列是滚动条：尾部变长时滑块位置本来就该跟着动（内容离底部更远了），
/// 那不是「画面在跑」，比对时剔掉。
fn conversation_rows(rows: &[String]) -> Vec<String> {
    rows.iter()
        .take(24)
        .map(|row| row.trim_end_matches([' ', '█']).to_string())
        .collect()
}

/// 模型正在输出时往上翻历史：新到的行不能把读者正在读的那段顶走。
///
/// 用户报的场景：输出过程中往上翻，画面上正在读的内容一直往下跑，得一路补滑才能看清。
#[test]
fn streaming_holds_the_history_the_reader_scrolled_to() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().unwrap();
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));
    disable_suggestions(&mut harness);

    // 先攒一段长历史：一轮里吐出 60 条列表行，够在 24 行的会话区里往上滚。
    type_text(&mut harness, "第一问");
    harness.press(KeyCode::Enter);
    let history: String = (0..60)
        .map(|index| format!("- 历史第 {index} 行\n"))
        .collect();
    harness.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "turn.delta", "params": {"text": history}})
    ));
    harness.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "turn.finished", "params": {"turn_id": "turn-1",
            "final_text": "", "reasoning": "", "model_turns": 1, "tool_calls": 0, "paused": false}})
    ));
    harness.expect_ready(|app| !app.state.turn.is_running(), "回合收尾");

    // 本轮继续输出期间，读者往上滚到历史里。
    type_text(&mut harness, "第二问");
    harness.press(KeyCode::Enter);
    harness.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "turn.delta", "params": {"text": "- 正在输出\n"}})
    ));
    harness.app.drain_frames();
    harness.app.state.scroll_by(-10);
    harness.app.settle_reading_scroll();
    let before = conversation_rows(&screen_text(&harness));
    let offset_before = harness.app.state.scroll_from_bottom;
    assert!(offset_before > 0, "这一轮应当已经滚进历史：{offset_before}");
    assert!(
        !before.iter().any(|row| row.contains("第一问")),
        "窗口不能顶在最上面，否则「被顶走」根本看不出来：{before:#?}"
    );

    // 正文继续长 20 行。
    let more: String = (0..20)
        .map(|index| format!("- 续写第 {index} 行\n"))
        .collect();
    harness.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "turn.delta", "params": {"text": more}})
    ));
    harness.expect_ready(
        |app| {
            app.state.records.iter().any(
                |record| matches!(record, Record::Assistant(text) if text.contains("续写第 19 行")),
            )
        },
        "续写增量到达",
    );
    harness.app.settle_reading_scroll();

    assert_eq!(
        conversation_rows(&screen_text(&harness)),
        before,
        "尾部在长，读者正在读的那几行必须留在原处（否则只能一路往上补滑）"
    );
    assert!(
        harness.app.state.scroll_from_bottom > offset_before,
        "尾部新增的行要补进偏移：{} → {}",
        offset_before,
        harness.app.state.scroll_from_bottom
    );

    // 回到底部就恢复跟随：不再补偏移，最新输出照常出现在屏幕上。
    harness.app.state.scroll_to_bottom();
    for index in 0..3 {
        harness.send(&format!(
            "{}\n",
            json!({"jsonrpc": "2.0", "method": "turn.delta", "params": {"text": format!("- 收尾第 {index} 行\n")}})
        ));
        let needle = format!("收尾第 {index} 行");
        harness.expect_ready(
            |app| {
                app.state.records.iter().any(
                    |record| matches!(record, Record::Assistant(text) if text.contains(&needle)),
                )
            },
            "收尾增量到达",
        );
        harness.app.settle_reading_scroll();
    }
    assert_eq!(
        harness.app.state.scroll_from_bottom, 0,
        "贴底时不能被钉在历史里"
    );
    let rows = screen_text(&harness);
    assert!(
        rows.iter().any(|row| row.contains("收尾第 2 行")),
        "贴底时要跟着最新输出走：{rows:#?}"
    );
}

/// 没有思考内容时不留思考块。
///
/// 用户报的场景：某些渠道在思考开始/结束时送来一片空串（也有把占位写成 `"""` 的），
/// 会话区因此多出一块空暗带 + 一行「⋯ 思考」，点开也读不到任何东西。
#[test]
fn empty_reasoning_leftovers_draw_no_thinking_block() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().unwrap();
    harness.app.set_viewport(Rect::new(0, 0, 100, 30));
    disable_suggestions(&mut harness);

    type_text(&mut harness, "问一句");
    harness.press(KeyCode::Enter);
    // 空串一片：连思考记录都不该立起来（记录尾部那条正文是它之后的帧，用来确认空片已被处理）。
    harness.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "turn.reasoning_delta", "params": {"text": ""}})
    ));
    harness.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "turn.delta", "params": {"text": "答案在下面"}})
    ));
    harness.expect_ready(
        |app| {
            app.state.records.iter().any(
                |record| matches!(record, Record::Assistant(text) if text.contains("答案在下面")),
            )
        },
        "正文到达",
    );
    assert!(
        !harness
            .app
            .state
            .records
            .iter()
            .any(|record| matches!(record, Record::Reasoning(_))),
        "空增量不该产生思考记录：{:?}",
        harness.app.state.records
    );

    // 占位标点（`"""` / `…`）：记录可以留着，但屏幕上不该出现思考块。
    for text in ["\"\"\"", "…"] {
        harness.send(&format!(
            "{}\n",
            json!({"jsonrpc": "2.0", "method": "turn.reasoning_delta", "params": {"text": text}})
        ));
    }
    harness.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "turn.delta", "params": {"text": "（结束）"}})
    ));
    harness.expect_ready(
        |app| {
            app.state.records.iter().any(
                |record| matches!(record, Record::Assistant(text) if text.contains("（结束）")),
            )
        },
        "收尾正文到达",
    );
    harness.send(&format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "method": "turn.finished", "params": {"turn_id": "turn-1",
            "final_text": "", "reasoning": "", "model_turns": 1, "tool_calls": 0, "paused": false}})
    ));
    harness.expect_ready(|app| !app.state.turn.is_running(), "回合收尾");

    let rows = screen_text(&harness);
    assert!(
        !rows.iter().any(|row| row.contains("思考")),
        "没有思考内容时不该出现思考块：{rows:#?}"
    );
    // 正文紧跟在用户那一行之后：中间不该再夹一块空暗带。
    let user_row = rows
        .iter()
        .position(|row| row.contains("问一句"))
        .unwrap_or_else(|| panic!("应有用户消息：{rows:#?}"));
    let answer_row = rows
        .iter()
        .position(|row| row.contains("答案在下面"))
        .unwrap_or_else(|| panic!("应有正文：{rows:#?}"));
    assert!(
        answer_row <= user_row + 2,
        "用户消息与正文之间不该空出一块：{rows:#?}"
    );
}

/// 网络审批与跳出沙盒授权同时挂起时，Y/N/Esc 按渲染顺序先答网络审批、再答跳出沙盒；
/// 站点未接受（此处为空站）时按键仍被消费，且绝不提示「已授权」。
#[test]
fn net_and_escape_approvals_share_keys_in_render_order() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.state.net_approval = Some(omnicrawl_tui::state::NetApprovalPanel {
        id: 1,
        target: "https://example.com:443".to_string(),
        remaining_seconds: 9,
    });
    harness.app.state.escape_approval = Some(omnicrawl_tui::state::EscapeApprovalPanel {
        id: 1,
        reason: "命令涉及沙盒允许范围外的路径".to_string(),
        shell: "bash".to_string(),
        command: "whoami".to_string(),
        diagnostic_command: String::new(),
        remaining_seconds: 9,
    });

    harness.press(KeyCode::Char('a'));
    assert!(harness.app.state.escape_approval.is_some());
    harness.press(KeyCode::Char('y'));
    assert!(
        harness.app.state.net_approval.is_none(),
        "第一次 Y 应先回答网络审批"
    );
    assert!(
        harness.app.state.escape_approval.is_some(),
        "跳出沙盒授权此时应保持待决"
    );
    let first = notices(&harness).last().cloned().unwrap_or_default();
    assert!(first.contains("网络连接"), "提示应指向网络审批：{first}");
    assert!(harness.app.state.composer.is_empty(), "按键不该落进输入框");

    harness.press(KeyCode::Char('y'));
    assert!(
        harness.app.state.escape_approval.is_none(),
        "第二次按键轮到跳出沙盒授权"
    );
    let second = notices(&harness).last().cloned().unwrap_or_default();
    assert!(
        second.contains("失效"),
        "站点未接受的授权应明确提示已失效：{second}"
    );
    assert!(
        !second.contains("已授权"),
        "站点未接受的授权不能提示已授权：{second}"
    );
    assert!(harness.app.state.composer.is_empty(), "按键仍应被消费");
}
