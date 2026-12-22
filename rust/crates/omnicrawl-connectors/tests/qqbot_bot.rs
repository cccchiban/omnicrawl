//! QQ 机器人连接器的编排测试：被动回复额度、正文/进度分段、命令与审批/提问桥。
//!
//! 只起进程内桩件：平台端口记录下发并把附件回放成固定字节，宿主用可编程的
//! `AgentDriver` 代替。重点是 QQ 的平台约束——不能编辑、同一条入站消息的回复条数有硬上限
//! （群聊、单聊各 5 条），因此这里钉住「正文段在工具边界封口」「工具合并成一段进度」
//! 「最终回答一定发得出去」。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omnicrawl_connectors::agent::{
    AgentDriver, AgentStatus, AskUserHandler, ConfirmHandler, ToolCall, ToolResult, TurnError,
    TurnEvent, WorkspaceSwitch,
};
use omnicrawl_connectors::qqbot::{
    load_qqbot_config, ActiveBudget, MediaUpload, QqApi, QqBot, QqPort, ReplyHandle, Target,
};
use serde_json::{json, Value};

static TEST_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

/// 一次下发：文本走 `Msg::Text`（含 Markdown 标记）、富媒体走 `Msg::Media`。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Msg {
    Text {
        content: String,
        markdown: bool,
    },
    Media {
        name: String,
        file_type: i64,
        bytes: usize,
    },
}

/// 记录下发的平台端口。
#[derive(Default)]
struct MockPort {
    sent: Mutex<Vec<(Target, Msg, String, i64)>>,
    /// 每条下发带的引用（空串表示没有引用）。
    references: Mutex<Vec<String>>,
    downloads: Mutex<Vec<String>>,
    fail_after: Mutex<Option<usize>>,
    /// 模拟平台判定被动回复不可用（`msg_id` 过期 / 次数超限）。
    reject_passive: Mutex<bool>,
}

impl MockPort {
    fn contents(&self) -> Vec<String> {
        self.sent
            .lock()
            .expect("发送锁中毒")
            .iter()
            .map(|(_target, message, _msg, _seq)| match message {
                Msg::Text { content, .. } => content.clone(),
                Msg::Media { name, .. } => format!("[media]{name}"),
            })
            .collect()
    }

    fn calls(&self) -> Vec<(Target, Msg, String, i64)> {
        self.sent.lock().expect("发送锁中毒").clone()
    }

    fn references(&self) -> Vec<String> {
        self.references.lock().expect("引用锁中毒").clone()
    }

    fn pushes(
        &self,
        target: &Target,
        message: Msg,
        msg_id: &str,
        msg_seq: i64,
        reference: &str,
    ) -> Result<String, String> {
        if !msg_id.is_empty() && *self.reject_passive.lock().expect("被动锁中毒") {
            return Err("QQ 接口错误 40034005（HTTP 400）：msg_id 已过期".to_string());
        }
        let mut sent = self.sent.lock().expect("发送锁中毒");
        if let Some(limit) = *self.fail_after.lock().expect("阈值锁中毒") {
            if sent.len() >= limit {
                return Err("模拟失败".to_string());
            }
        }
        sent.push((target.clone(), message, msg_id.to_string(), msg_seq));
        self.references
            .lock()
            .expect("引用锁中毒")
            .push(reference.to_string());
        Ok(format!("m-{}", sent.len()))
    }
}

impl QqPort for MockPort {
    fn send(
        &self,
        target: &Target,
        content: &str,
        msg_id: &str,
        msg_seq: i64,
        reference: &str,
    ) -> Result<String, String> {
        self.pushes(
            target,
            Msg::Text {
                content: content.to_string(),
                markdown: false,
            },
            msg_id,
            msg_seq,
            reference,
        )
    }

    fn send_markdown(
        &self,
        target: &Target,
        content: &str,
        msg_id: &str,
        msg_seq: i64,
        reference: &str,
    ) -> Result<String, String> {
        self.pushes(
            target,
            Msg::Text {
                content: content.to_string(),
                markdown: true,
            },
            msg_id,
            msg_seq,
            reference,
        )
    }

    fn send_media(
        &self,
        target: &Target,
        upload: &MediaUpload,
        msg_id: &str,
        msg_seq: i64,
        reference: &str,
    ) -> Result<String, String> {
        self.pushes(
            target,
            Msg::Media {
                name: upload.file_name.clone(),
                file_type: upload.file_type(),
                bytes: upload.bytes.len(),
            },
            msg_id,
            msg_seq,
            reference,
        )
    }

    fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        self.downloads
            .lock()
            .expect("下载锁中毒")
            .push(url.to_string());
        Ok(b"file-bytes".to_vec())
    }
}

/// 可编程宿主。
#[derive(Default)]
struct MockDriver {
    confirm: Mutex<Option<Arc<dyn ConfirmHandler>>>,
    ask_user: Mutex<Option<Arc<dyn AskUserHandler>>>,
    turns: Mutex<Vec<String>>,
    script: Mutex<Value>,
    cancelled: AtomicBool,
    /// 当前模式与「被激活过几次」，用来验证连接器不会再默认激活任何模式。
    mode: Mutex<String>,
    activations: Mutex<Vec<String>>,
    /// 让 `handle_command` 按命令表判定：未登记的命令回 `None`。
    strict: AtomicBool,
}

impl MockDriver {
    fn set_script(&self, script: Value) {
        *self.script.lock().expect("脚本锁中毒") = script;
    }

    fn turns(&self) -> Vec<String> {
        self.turns.lock().expect("回合锁中毒").clone()
    }

    fn activations(&self) -> Vec<String> {
        self.activations.lock().expect("激活记录锁中毒").clone()
    }

    fn set_mode(&self, mode: &str) {
        *self.mode.lock().expect("模式锁中毒") = mode.to_string();
    }
}

impl AgentDriver for MockDriver {
    fn status(&self) -> AgentStatus {
        AgentStatus {
            workspace_root: "D:/demo".to_string(),
            session_id: "s-1".to_string(),
        }
    }

    fn reset_conversation(&self) -> Result<(), String> {
        Ok(())
    }

    fn switch_workspace(&self, path: &str) -> Result<WorkspaceSwitch, String> {
        Ok(WorkspaceSwitch {
            workspace_root: path.to_string(),
            note: String::new(),
        })
    }

    fn handle_command(&self, text: &str, channel: &str) -> Result<Option<String>, String> {
        // 严格模式按命令表判定，用来验证「宿主不认识这条命令」的分支。
        if self.strict.load(Ordering::SeqCst) {
            let token = text
                .trim_start()
                .trim_start_matches('/')
                .split_whitespace()
                .next()
                .unwrap_or("")
                .split('@')
                .next()
                .unwrap_or("");
            if !self.command_menu().iter().any(|(name, _)| name == token) {
                return Ok(None);
            }
        }
        Ok(Some(format!("宿主收到（{channel}）：{text}")))
    }

    fn command_menu(&self) -> Vec<(String, String)> {
        vec![
            ("status".to_string(), String::new()),
            ("speaking-style".to_string(), String::new()),
            ("skills".to_string(), String::new()),
        ]
    }

    fn active_mode(&self) -> String {
        self.mode.lock().expect("模式锁中毒").clone()
    }

    fn activate_mode(&self, mode: &str) -> Result<String, String> {
        self.activations
            .lock()
            .expect("激活记录锁中毒")
            .push(mode.to_string());
        self.set_mode(mode);
        Ok(mode.to_string())
    }

    fn deactivate_mode(&self) -> Result<String, String> {
        let previous = std::mem::take(&mut *self.mode.lock().expect("模式锁中毒"));
        Ok(previous)
    }

    fn run_turn(&self, text: &str, events: &mut dyn FnMut(TurnEvent)) -> Result<String, TurnError> {
        // 与真实驱动一致：每个新回合开始时清掉上一回合留下的取消标志。
        self.cancelled.store(false, Ordering::SeqCst);
        self.turns
            .lock()
            .expect("回合锁中毒")
            .push(text.to_string());
        let script = self.script.lock().expect("脚本锁中毒").clone();
        if let Some(steps) = script.get("events").and_then(Value::as_array) {
            for step in steps {
                if self.cancelled.load(Ordering::SeqCst) {
                    return Err(TurnError::Cancelled);
                }
                match step["kind"].as_str().unwrap_or("") {
                    "delta" => {
                        events(TurnEvent::Delta(
                            step["text"].as_str().unwrap_or("").to_string(),
                        ));
                    }
                    "reasoning" => {
                        events(TurnEvent::ReasoningDelta(
                            step["text"].as_str().unwrap_or("").to_string(),
                        ));
                    }
                    "tool_start" => {
                        events(TurnEvent::ToolStarted {
                            step: 1,
                            call: ToolCall {
                                name: step["name"].as_str().unwrap_or("bash").to_string(),
                                arguments: json!({"command": "echo hi"}),
                                id: Some(step["id"].as_str().unwrap_or("c1").to_string()),
                            },
                        });
                    }
                    "tool_finish" => {
                        events(TurnEvent::ToolFinished {
                            call: ToolCall {
                                name: step["name"].as_str().unwrap_or("bash").to_string(),
                                arguments: json!({"command": "echo hi"}),
                                id: Some(step["id"].as_str().unwrap_or("c1").to_string()),
                            },
                            result: ToolResult {
                                ok: step["ok"].as_bool().unwrap_or(true),
                                output: step["output"].as_str().unwrap_or("done").to_string(),
                                error_code: None,
                                retryable: false,
                            },
                        });
                    }
                    "confirm" => {
                        // 审批桥必须在任务线程里同步等待用户，这里就地从回合内触发。
                        let handler = self
                            .confirm
                            .lock()
                            .expect("确认锁中毒")
                            .clone()
                            .expect("应已注册确认桥");
                        let approved = handler.confirm(
                            step["tool"].as_str().unwrap_or("bash"),
                            &json!({"command": "rm -rf build"}),
                        );
                        if self.cancelled.load(Ordering::SeqCst) {
                            return Err(TurnError::Cancelled);
                        }
                        events(TurnEvent::Delta(format!("确认结果：{approved}")));
                    }
                    "ask" => {
                        let handler = self
                            .ask_user
                            .lock()
                            .expect("提问锁中毒")
                            .clone()
                            .expect("应已注册提问桥");
                        let answer = handler.ask(&step["request"].clone());
                        if self.cancelled.load(Ordering::SeqCst) {
                            return Err(TurnError::Cancelled);
                        }
                        events(TurnEvent::Delta(format!(
                            "回答：{}",
                            answer.unwrap_or_default()
                        )));
                    }
                    "hold" => {
                        // 人为拖住这一轮，让后续消息有机会在「忙碌」窗口里进来；
                        // 期间轮询取消标志，模拟 TUI 按 ESC 立刻打断当前生成。
                        let total = std::time::Duration::from_millis(
                            step["ms"].as_u64().unwrap_or(0),
                        );
                        let deadline = std::time::Instant::now() + total;
                        while std::time::Instant::now() < deadline {
                            if self.cancelled.load(Ordering::SeqCst) {
                                // 模拟真实驱动取消后还要等待底层 settle 的窗口，
                                // 让期间新到的消息有机会覆盖抢占槽。
                                let settle = step["cancel_settle_ms"].as_u64().unwrap_or(0);
                                if settle > 0 {
                                    std::thread::sleep(std::time::Duration::from_millis(settle));
                                }
                                return Err(TurnError::Cancelled);
                            }
                            let remain = deadline.saturating_duration_since(std::time::Instant::now());
                            std::thread::sleep(remain.min(std::time::Duration::from_millis(10)));
                        }
                    }
                    "todos" => {
                        events(TurnEvent::TodoUpdate {
                            todos: step["todos"].clone(),
                        });
                    }
                    other => panic!("未知脚本步骤：{other}"),
                }
            }
        }
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(TurnError::Cancelled);
        }
        Ok(script
            .get("reply")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// 每次测试用独立临时目录：同名附件在共享目录里会被重名规则改名。
    fn temp_root(&self) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ocl-qqbot-tests-{}",
            TEST_SEQUENCE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn set_confirm_handler(&self, handler: Arc<dyn ConfirmHandler>) {
        *self.confirm.lock().expect("确认锁中毒") = Some(handler);
    }

    fn set_ask_user_handler(&self, handler: Arc<dyn AskUserHandler>) {
        *self.ask_user.lock().expect("提问锁中毒") = Some(handler);
    }
}

fn bot_with(driver: Arc<MockDriver>, port: Arc<MockPort>) -> Arc<QqBot<MockDriver>> {
    let section = json!({
        "app_id": "102012345",
        "app_secret": "secret",
        "allowed_user_ids": ["F6A8"],
        "confirmation_timeout_seconds": 5,
    });
    let config = load_qqbot_config(Some(&section)).expect("配置可解析");
    let api = Arc::new(QqApi::new(
        &config.app_id,
        &config.app_secret,
        config.base_url(),
        Arc::new(omnicrawl_connectors::http::UreqTransport::new()),
    ));
    let bot = QqBot::new(&config, api, driver)
        .expect("构造 Bot")
        .with_port(port);
    let bot = Arc::new(bot);
    bot.bind_handlers();
    bot
}

/// 群聊场景的 Bot：群白名单放行 A1B2，成员 M-9 因此能用。
fn group_bot_with(driver: Arc<MockDriver>, port: Arc<MockPort>) -> Arc<QqBot<MockDriver>> {
    let section = json!({
        "app_id": "102012345",
        "app_secret": "secret",
        "allowed_user_ids": ["F6A8"],
        "allowed_group_ids": ["A1B2", "C3D4"],
        "confirmation_timeout_seconds": 5,
    });
    let config = load_qqbot_config(Some(&section)).expect("配置可解析");
    let api = Arc::new(QqApi::new(
        &config.app_id,
        &config.app_secret,
        config.base_url(),
        Arc::new(omnicrawl_connectors::http::UreqTransport::new()),
    ));
    let bot = QqBot::new(&config, api, driver)
        .expect("构造 Bot")
        .with_port(port);
    let bot = Arc::new(bot);
    bot.bind_handlers();
    bot
}

fn c2c(openid: &str, content: &str, message_id: &str) -> Value {
    json!({
        "id": message_id,
        "content": content,
        "author": {"user_openid": openid},
    })
}

fn wait_for(deadline_seconds: f64, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs_f64(deadline_seconds);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("等待条件超时");
}

#[test]
fn task_reply_acknowledges_then_sends_the_answer() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "目录里有 a.py 与 b.py。"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "看看目录", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("a.py"))
    });

    let calls = port.calls();
    // 每条被动回复都带触发它的 msg_id，且序号递增。
    assert!(calls
        .iter()
        .all(|(_target, _content, msg, _seq)| msg == "m-1"));
    let seqs: Vec<i64> = calls.iter().map(|(_t, _c, _m, seq)| *seq).collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    assert_eq!(seqs, sorted, "msg_seq 必须递增：{seqs:?}");
    // 「已收到任务」回执已移除：入站消息不带来任何确认消息，直接给最终回答。
    assert!(
        !port
            .contents()
            .iter()
            .any(|text| text.contains("已收到任务") || text.contains("开始执行")),
        "不应再有开工回执：{calls:?}"
    );
    assert!(
        calls.len() == 1,
        "即时执行时只发最终回答，一条就够：{calls:?}"
    );
    assert_eq!(calls[0].0, Target::User("F6A8".to_string()));
}

#[test]
fn text_before_and_after_a_tool_are_separate_messages() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [
            {"kind": "delta", "text": "先看目录。"},
            {"kind": "tool_start", "name": "list", "id": "c1"},
            {"kind": "tool_finish", "name": "list", "id": "c1", "output": "a.py\nb.py"},
            {"kind": "delta", "text": "共两个文件。"},
        ],
        "reply": "先看目录。\n共两个文件。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "看看目录", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("共两个文件"))
    });

    let contents = port.contents();
    assert!(
        contents.iter().any(|text| text == "先看目录。"),
        "工具前的正文段应原样（无 ◇ 前缀）下发：{contents:?}"
    );
    assert!(
        !contents.iter().any(|text| text.contains("● list")),
        "工具调用不应再作为进度下发：{contents:?}"
    );
    assert!(
        !contents
            .iter()
            .any(|text| text.contains("先看目录。") && text.contains("共两个文件。")),
        "工具前后的正文不能黏在一起：{contents:?}"
    );
}

#[test]
fn the_last_answer_segment_is_not_sent_twice() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    // 宿主的最终回答只是最后一个模型 pass 的文本，不含工具前的正文段。
    driver.set_script(json!({
        "events": [
            {"kind": "delta", "text": "先看目录。"},
            {"kind": "tool_start", "name": "list", "id": "c1"},
            {"kind": "tool_finish", "name": "list", "id": "c1", "output": "a.py"},
            {"kind": "delta", "text": "共一个文件。"},
        ],
        "reply": "共一个文件。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "看看目录", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("共一个文件"))
    });
    wait_for(5.0, || !bot.is_busy());

    let contents = port.contents();
    assert_eq!(
        contents
            .iter()
            .filter(|text| text.contains("共一个文件"))
            .count(),
        1,
        "最后一段正文只能出现一次：{contents:?}"
    );
}

#[test]
fn tool_calls_never_reach_the_chat() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [
            {"kind": "tool_start", "name": "bash", "id": "c1"},
            {"kind": "tool_finish", "name": "bash", "id": "c1", "output": "ok1"},
            {"kind": "tool_start", "name": "bash", "id": "c2"},
            {"kind": "tool_finish", "name": "bash", "id": "c2", "output": "ok2"},
            {"kind": "tool_start", "name": "bash", "id": "c3"},
            {"kind": "tool_finish", "name": "bash", "id": "c3", "output": "ok3"},
        ],
        "reply": "三次调用都完成了。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "跑三次", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("三次调用都完成了"))
    });

    let contents = port.contents();
    // 工具调用不再下发：这段用例原本验「三次调用合并成一条进度」，现在改为验「一次都不发」。
    assert!(
        !contents.iter().any(|text| text.contains("● bash")),
        "工具调用不应出现在任何消息里：{contents:?}"
    );
    // 不能编辑，因此每次下发都是一条新消息：少了进度消息后额度更宽裕（单聊 5 条）。
    assert!(
        port.calls().len() <= 5,
        "总下发条数不能超出额度：{contents:?}"
    );
}

#[test]
fn final_answer_is_still_sent_when_the_budget_runs_short() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    // 多个 pass，每个 pass 都产生正文与工具调用：中间消息必须给最终回答让路。
    let mut events = Vec::new();
    for index in 0..6 {
        events.push(json!({"kind": "delta", "text": format!("第 {index} 段。")}));
        events.push(json!({"kind": "tool_start", "name": "bash", "id": format!("c{index}")}));
        events.push(json!({"kind": "tool_finish", "name": "bash", "id": format!("c{index}"), "output": "done"}));
    }
    driver.set_script(json!({"events": events, "reply": "全部完成，结论在最后。"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "多步任务", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("全部完成，结论在最后。"))
    });
    // 单聊额度是 5 条：回执 + 正文段 + 结论必须装得下。
    assert!(
        port.calls().len() <= 5,
        "单聊被动回复额度是 5 条：{:?}",
        port.contents()
    );
}

#[test]
fn unauthorized_sender_gets_no_reply_at_all() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("STRANGER", "看看目录", "m-1"),
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(port.calls().is_empty());
    assert!(driver.turns().is_empty());
}

#[test]
fn commands_go_through_the_host_channel_name() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "/status", "m-1"),
    );
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "/resume latest", "m-2"),
    );
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "/thinking on", "m-3"),
    );
    let contents = port.contents();
    assert!(
        contents
            .iter()
            .any(|text| text.contains("📊 OmniCrawl 状态")),
        "{contents:?}"
    );
    assert!(
        contents
            .iter()
            .any(|text| text.contains("宿主收到（qqbot）：/resume latest")),
        "{contents:?}"
    );
    assert!(contents
        .iter()
        .any(|text| text.contains("不发送思考或工具调用过程")),
        "QQ 渠道不应再开启思考内容显示：{contents:?}");
    assert!(
        driver.activations().is_empty(),
        "/thinking 不应触发模式切换"
    );
}

#[test]
fn reasoning_is_never_sent_even_after_the_thinking_command() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "/thinking on", "m-0"),
    );
    driver.set_script(json!({
        "events": [{"kind": "reasoning", "text": "内部推理不应出现"}],
        "reply": "回答。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "问题", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("回答。"))
    });
    let contents = port.contents();
    assert!(
        !contents
            .iter()
            .any(|text| text.contains("内部推理不应出现") || text.contains("🧠")),
        "思考内容是幕后信息，任何情况下都不下发：{contents:?}"
    );
}

#[test]
fn todos_and_subagent_progress_are_not_sent() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [
            {"kind": "todos", "todos": [
                {"id": "a", "step": "第一步", "completed": true},
                {"id": "b", "step": "第二步", "completed": false},
            ]},
            {"kind": "delta", "text": "结论正文。"},
        ],
        "reply": "结论正文。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "问题", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("结论正文。"))
    });
    wait_for(5.0, || !bot.is_busy());
    let contents = port.contents();
    assert_eq!(contents, vec!["结论正文。".to_string()], "{contents:?}");
}

#[test]
fn confirm_waits_for_approve_before_the_tool_runs() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [{"kind": "confirm", "tool": "bash"}],
        "reply": "",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "删掉 build 目录", "m-1"),
    );
    wait_for(5.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("需要确认执行敏感操作"))
    });
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "/approve", "m-2"),
    );
    wait_for(5.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("确认结果：true"))
    });
    // 审批来自发起任务的白名单用户本人。
    assert!(port
        .contents()
        .iter()
        .any(|text| text.contains("已批准：bash")));
}

#[test]
fn ask_user_accepts_the_next_message_as_the_answer() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [{
            "kind": "ask",
            "request": {"question": "选哪个", "options": ["A", "B"], "kind": "select"},
        }],
        "reply": "",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "帮我选", "m-1"),
    );
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("选哪个"))
    });
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "2", "m-2"),
    );
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("回答：B"))
    });
}

#[test]
fn attachments_are_downloaded_and_saved_into_agent_tmp() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "收到图片。"}));
    let inbound = json!({
        "id": "m-20",
        "content": "",
        "author": {"user_openid": "F6A8"},
        "attachments": [{"url": "https://multimedia.nt.qq.com.cn/download/photo.png"}],
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE, &inbound);
    wait_for(5.0, || driver.turns().len() == 1);

    assert_eq!(
        port.downloads.lock().expect("下载锁中毒").as_slice(),
        &["https://multimedia.nt.qq.com.cn/download/photo.png".to_string()]
    );
    let contents = port.contents();
    assert!(
        !contents.iter().any(|text| text.contains("已收到 1 个附件")),
        "附件回执应已移除：{contents:?}"
    );
    assert_eq!(contents, vec!["收到图片。".to_string()], "{contents:?}");
    // 落盘路径仍交给 Agent，但只作为内部任务文本，不发到 QQ。
    let turns = driver.turns();
    assert!(turns[0].contains("images/photo"), "{turns:?}");
    assert!(turns[0].contains("附件已保存"), "{turns:?}");
}

#[test]
fn intermediate_process_stops_after_four_c2c_replies_and_keeps_the_last_slot() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    // 单聊额度是 5 条：中间消息严格停在 4 条，最后 1 条留给结论。
    let mut events = Vec::new();
    for index in 0..8 {
        events.push(json!({"kind": "delta", "text": format!("第 {index} 段。")}));
        events.push(json!({"kind": "tool_start", "name": "bash", "id": format!("c{index}")}));
        events.push(json!({"kind": "tool_finish", "name": "bash", "id": format!("c{index}"), "output": "done"}));
    }
    events.push(json!({"kind": "todos", "todos": [
        {"id": "a", "step": "第一步", "completed": true},
        {"id": "b", "step": "第二步", "completed": false},
    ]}));
    driver.set_script(json!({"events": events, "reply": "全部完成，结论在最后。"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "多步任务", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("全部完成，结论在最后"))
    });

    let contents = port.contents();
    // 没有回执后，单聊 5 条额度全给正文段与最终回答：4 条中间 + 1 条最终。
    assert_eq!(contents.len(), 5, "总下发条数必须是 5：{contents:?}");
    assert_eq!(
        contents.last().map(String::as_str),
        Some("全部完成，结论在最后。"),
        "第 5 条必须是最终文本：{contents:?}"
    );
    let intermediate = &contents[..4];
    assert!(
        !intermediate
            .iter()
            .any(|text| text.contains("已收到任务") || text.contains("开始执行")),
        "不应再有开工回执占额度：{contents:?}"
    );
    assert_eq!(
        intermediate
            .iter()
            .filter(|text| text.starts_with("第 ") && text.ends_with("段。"))
            .count(),
        4,
        "没有回执后正文段可以占满 4 条中间额度：{contents:?}"
    );
    assert!(
        !contents.iter().any(|text| text.contains("执行计划")),
        "执行计划属于幕后工具信息，不应下发：{contents:?}"
    );
    assert!(
        !intermediate
            .iter()
            .any(|text| text.contains("第 4 段") || text.contains("第 5 段")),
        "中间额度用尽后不能再发正文：{contents:?}"
    );
}

#[test]
fn markdown_content_goes_out_as_msg_type_2() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "# 结论\n\n- 第一步完成\n- **第二步**完成"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "总结一下", "m-1"),
    );
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("结论"))
    });

    let calls = port.calls();
    let markdown = calls
        .iter()
        .find_map(|(_target, message, _msg, _seq)| match message {
            Msg::Text {
                content,
                markdown: true,
            } if content.contains("# 结论") => Some(content.clone()),
            _ => None,
        })
        .expect("应有一条 Markdown 消息");
    assert!(markdown.contains("- **第二步**完成"), "{markdown}");
    // 纯文本正文不能被当成 Markdown 发；这里顺带确认没有回执被打成 Markdown。
    assert!(
        !calls.iter().any(|(_t, message, _m, _s)| matches!(
            message,
            Msg::Text {
                content,
                markdown: true
            } if content.contains("已收到任务")
        )),
        "不应再出现开工回执"
    );
}

#[test]
fn plain_prose_is_not_sent_as_markdown() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "目录里有 a.py 与 b.py。"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "看看目录", "m-1"),
    );
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("a.py"))
    });
    assert!(port
        .calls()
        .iter()
        .all(|(_t, message, _m, _s)| !matches!(message, Msg::Text { markdown: true, .. })));
}

#[test]
fn image_markers_are_uploaded_and_sent_as_rich_media() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    let root = driver.temp_root();
    std::fs::create_dir_all(&root).expect("建目录");
    let image = root.join("shot.png");
    std::fs::write(&image, b"\x89PNG\r\n\x1a\n").expect("写图片");
    driver.set_script(json!({
        "reply": format!("截图在这里\n[FILE:{}]\n请查收。", image.display()),
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "截个图", "m-1"),
    );
    wait_for(5.0, || {
        port.calls()
            .iter()
            .any(|(_t, message, _m, _s)| matches!(message, Msg::Media { .. }))
    });

    let calls = port.calls();
    let media = calls
        .iter()
        .find_map(|(_target, message, _msg, _seq)| match message {
            Msg::Media {
                name,
                file_type,
                bytes,
            } => Some((name.clone(), *file_type, *bytes)),
            _ => None,
        })
        .expect("应有一条富媒体消息");
    assert_eq!(media.0, "shot.png");
    assert_eq!(media.1, 1, "png 应作为图片上传（file_type=1）");
    assert_eq!(media.2, 8);
    // 图片已单独发出，正文里不再重复 `[FILE:...]` 标记。
    assert!(
        port.contents()
            .iter()
            .any(|text| text.contains("截图在这里") && !text.contains("[FILE:")),
        "{:?}",
        port.contents()
    );
    assert!(calls.len() <= 5, "{:?}", port.contents());
}

#[test]
fn missing_media_file_keeps_the_path_in_text() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "产物：[FILE:missing-file.png]"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "生成图片", "m-1"),
    );
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("产物"))
    });
    assert!(
        port.contents()
            .iter()
            .any(|text| text.contains("[FILE:missing-file.png]")),
        "文件读不到时应保留路径文本：{:?}",
        port.contents()
    );
    assert!(port
        .calls()
        .iter()
        .all(|(_t, message, _m, _s)| !matches!(message, Msg::Media { .. })));
}

#[test]
fn channel_targets_never_send_markdown_or_rich_media() {
    let port = Arc::new(MockPort::default());
    let handle = ReplyHandle::new(port.clone(), Target::Channel("c-1".to_string()), "m-1");
    handle.send_final("# 标题\n\n[FILE:whatever.png]");
    let calls = port.calls();
    assert!(!calls.is_empty(), "频道消息仍应发出");
    assert!(calls.iter().all(|(_t, message, _m, _s)| matches!(
        message,
        Msg::Text {
            markdown: false,
            ..
        }
    )));
}

#[test]
fn reply_handle_hard_caps_group_intermediate_at_four_and_total_at_five() {
    let port = Arc::new(MockPort::default());
    let handle = ReplyHandle::new(port.clone(), Target::Group("A1B2".to_string()), "m-1");
    assert_eq!(handle.intermediate_left(), 4);
    assert_eq!(handle.slots_left(), 5);

    for index in 0..6 {
        handle.send_intermediate(&format!("中间第 {index} 条"));
    }
    let contents = port.contents();
    assert_eq!(contents.len(), 4, "中间过程最多 4 条：{contents:?}");
    assert!(!handle.can_send_intermediate());

    assert_eq!(handle.send_final("最终回答"), 1);
    let contents = port.contents();
    assert_eq!(contents.len(), 5, "总下发最多 5 条：{contents:?}");
    assert_eq!(contents.last().map(String::as_str), Some("最终回答"));
    assert_eq!(handle.slots_left(), 0);
    assert_eq!(handle.send_final("第六条"), 0, "第六条必须被拒");
}

#[test]
fn reply_handle_uses_the_c2c_budget_for_private_chats() {
    let port = Arc::new(MockPort::default());
    let handle = ReplyHandle::new(port.clone(), Target::User("F6A8".to_string()), "m-1");
    // 单聊与群聊同口径：5 条，其中中间 4 条，最后 1 条留给最终回答。
    assert_eq!(handle.intermediate_left(), 4);
    assert_eq!(handle.slots_left(), 5);

    for index in 0..6 {
        handle.send_intermediate(&format!("中间第 {index} 条"));
    }
    assert_eq!(port.contents().len(), 4, "单聊中间过程最多 4 条");
    assert!(!handle.can_send_intermediate());

    assert_eq!(handle.send_final("最终回答"), 1);
    assert_eq!(port.contents().len(), 5);
    assert_eq!(handle.slots_left(), 0);
    assert_eq!(handle.send_final("第六条"), 0, "单聊第六条必须被拒");
}

#[test]
fn passive_budget_exhaustion_falls_back_to_active_messages() {
    let port = Arc::new(MockPort::default());
    let handle = ReplyHandle::new(port.clone(), Target::Group("A1B2".to_string()), "m-1")
        .with_active_budget(Arc::new(ActiveBudget::per_minute()));
    for index in 0..5 {
        handle.send_intermediate(&format!("中间第 {index} 条"));
    }
    assert_eq!(handle.send_final("最终回答"), 1);
    assert_eq!(handle.slots_left(), 0);

    // 被动额度用尽后，最终回答改走主动消息（不带 msg_id）。
    assert_eq!(handle.send_final("补充结论"), 1);
    let calls = port.calls();
    assert_eq!(calls.len(), 6, "{:?}", port.contents());
    assert_eq!(calls.last().map(|call| call.2.as_str()), Some(""));
    assert_eq!(port.contents().last().map(String::as_str), Some("补充结论"));
}

#[test]
fn expired_passive_reply_is_resent_as_an_active_message() {
    let port = Arc::new(MockPort::default());
    *port.reject_passive.lock().expect("被动锁中毒") = true;
    let handle = ReplyHandle::new(port.clone(), Target::User("F6A8".to_string()), "m-1")
        .with_active_budget(Arc::new(ActiveBudget::per_minute()));

    assert_eq!(handle.send_final("最终回答"), 1);
    let calls = port.calls();
    assert_eq!(
        calls.len(),
        1,
        "被动失败后应主动补发一次：{:?}",
        port.contents()
    );
    assert_eq!(calls[0].2, "", "补发不能带 msg_id");
    assert_eq!(port.contents(), vec!["最终回答".to_string()]);
}

#[test]
fn reply_handle_splits_one_long_intermediate_message_within_budget() {
    let port = Arc::new(MockPort::default());
    let handle = ReplyHandle::new(port.clone(), Target::Group("A1B2".to_string()), "m-1");
    // 一条超长正文会切成多段，但中间额度只有 4 条。
    let long = "第一行。\n".repeat(1200);
    let sent = handle.send_intermediate(&long);
    assert_eq!(sent, 4, "{:?}", port.contents().len());
    assert!(!handle.can_send_intermediate());
    assert_eq!(handle.send_final("结论"), 1);
    assert_eq!(port.contents().len(), 5);
}

#[test]
fn a_relative_file_marker_resolves_against_the_workspace_root() {
    let port = Arc::new(MockPort::default());
    let root = std::env::temp_dir().join("omnicrawl-qqbot-ws-root");
    std::fs::create_dir_all(root.join("输出")).expect("建目录");
    std::fs::write(root.join("输出").join("chart.png"), b"\x89PNG\r\n\x1a\n").expect("写图片");
    let handle = ReplyHandle::new(port.clone(), Target::User("F6A8".to_string()), "m-1")
        .with_workspace_root(root.clone());
    // 相对工作区根的路径：连接器进程的当前目录通常不是工作区，早先会直接报文件不存在。
    handle.send_final("图表：\n[FILE:输出/chart.png]");
    let media = port.calls().into_iter().find_map(|(_t, message, _m, _s)| match message {
        Msg::Media {
            name, file_type, bytes,
        } => Some((name, file_type, bytes)),
        _ => None,
    });
    assert_eq!(
        media,
        Some(("chart.png".to_string(), 1, 8)),
        "应发成图片消息（file_type=1）"
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn tool_output_is_not_sent_to_the_user() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [
            {"kind": "tool_start", "name": "bash", "id": "c1"},
            {"kind": "tool_finish", "name": "bash", "id": "c1", "output": "OUTPUT-MARKER-12345"},
        ],
        "reply": "跑完了。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "跑一下", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("跑完了"))
    });

    let contents = port.contents();
    assert!(
        !contents.iter().any(|text| text.contains("● bash")),
        "工具调用不再下发：{contents:?}"
    );
    assert!(
        !contents
            .iter()
            .any(|text| text.contains("OUTPUT-MARKER-12345")),
        "工具输出不应下发：{contents:?}"
    );
}

#[test]
fn a_tool_only_turn_sends_nothing_but_the_answer() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [
            {"kind": "tool_start", "name": "grep", "id": "c1"},
            {"kind": "tool_finish", "name": "grep", "id": "c1", "output": "a.rs:1: hit"},
        ],
        "reply": "找完了。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "找一下", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("找完了"))
    });
    let contents = port.contents();
    // 整轮只有工具调用、没有正文：端上只应看到最终回答这一条。
    assert_eq!(contents, vec!["找完了。".to_string()], "{contents:?}");
}

#[test]
fn code_blocks_and_tables_stay_markdown_instead_of_going_plain() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "reply": "## 结果\n\n- **第一步**完成\n\n```rust\nfn main() {}\n```",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "写段代码", "m-1"),
    );
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("结果"))
    });

    let markdown = port
        .calls()
        .into_iter()
        .find_map(|(_target, message, _msg, _seq)| match message {
            Msg::Text {
                content,
                markdown: true,
            } if content.contains("第一步") => Some(content),
            _ => None,
        })
        .expect("含代码块的正文仍应按 Markdown 下发");
    assert!(!markdown.contains("```"), "围栏应已换成引用：{markdown}");
    assert!(markdown.contains("**第一步**"), "同段的粗体不能被丢掉：{markdown}");
    assert!(markdown.contains("> fn main() {}"), "{markdown}");
}

#[test]
fn block_syntax_gets_its_own_line_after_the_prefix() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [
            {"kind": "delta", "text": "# 结论"},
            {"kind": "tool_start", "name": "bash", "id": "c1"},
            {"kind": "tool_finish", "name": "bash", "id": "c1", "output": "done"},
        ],
        "reply": "# 结论\n\n做完了。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "总结", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("做完了"))
    });

    let markdown = port
        .calls()
        .into_iter()
        .find_map(|(_target, message, _msg, _seq)| match message {
            Msg::Text {
                content,
                markdown: true,
            } if content.contains("结论") => Some(content),
            _ => None,
        })
        .expect("正文段应按 Markdown 下发");
    assert_eq!(
        markdown, "# 结论",
        "正文段原样下发，不再加 ◇ 前缀：{markdown:?}"
    );
}


#[test]
fn ready_does_not_inject_prompts_or_activate_a_default_mode() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port);
    bot.handle_ready(&json!({
        "session_id": "s-1",
        "user": {"id": "BOT-ID", "username": "小囫囵"},
    }));
    assert!(
        driver.activations().is_empty(),
        "QQ 连接器不应再默认开启 speaking-style 或注入任何模式"
    );
    assert_eq!(driver.active_mode(), "");
}

#[test]
fn a_misspelled_command_is_answered_with_the_closest_one() {
    let driver = Arc::new(MockDriver::default());
    driver.strict.store(true, Ordering::SeqCst);
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "/speaking-styl", "m-1"),
    );
    let contents = port.contents();
    assert!(
        contents
            .iter()
            .any(|text| text.contains("是不是想用 /speaking-style")),
        "{contents:?}"
    );
    // 只提示、不执行：拼错的命令不会真的切模式。
    assert!(driver.activations().is_empty(), "不应替用户执行命令");
}

/// 带引用的入站消息：正文在 `content`，被引用内容在 `msg_elements[]`。
fn quoting(openid: &str, content: &str, message_id: &str) -> Value {
    json!({
        "id": message_id,
        "content": content,
        "author": {"user_openid": openid},
        "message_type": 103,
        "msg_elements": [{
            "author": {"user_openid": "F6A7", "username": "奶酪"},
            "content": "这是我新买的酒",
            "attachments": [{
                "content_type": "image/jpeg",
                "filename": "photo.jpg",
                "url": "https://multimedia.nt.qq.com.cn/download/photo.jpg",
            }],
        }],
        "message_scene": {"source": "default", "ext": ["msg_idx=REFIDX_self=="]},
    })
}

#[test]
fn the_final_answer_quotes_the_message_while_progress_does_not() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [
            {"kind": "delta", "text": "先看看目录。"},
            {"kind": "tool_start", "name": "list", "id": "c1", "arguments": {"path": "."}},
            {"kind": "tool_finish", "name": "list", "id": "c1", "output": "a.py"},
        ],
        "reply": "目录里有 a.py。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &quoting("F6A8", "你怎么这么多稀奇古怪的东西", "m-40"),
    );
    wait_for(5.0, || {
        port.contents().iter().any(|text| text.contains("目录里有 a.py"))
    });

    let contents = port.contents();
    let references = port.references();
    assert_eq!(contents.len(), references.len(), "每次下发都该有一条记录");
    let final_index = contents
        .iter()
        .position(|text| text.contains("目录里有 a.py"))
        .expect("应有最终回答");
    assert_eq!(
        references[final_index], "REFIDX_self==",
        "最终回答要挂引用：{references:?}"
    );
    assert!(
        references
            .iter()
            .enumerate()
            .all(|(index, reference)| index == final_index || reference.is_empty()),
        "过程消息不应带引用：{references:?} / {contents:?}"
    );
}

#[test]
fn a_new_message_interrupts_the_running_turn_and_runs_immediately() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    // 第一轮拖住：模拟模型正在生成；收到第二条消息时应像 TUI 按 ESC 一样立刻打断。
    driver.set_script(json!({
        "events": [
            {"kind": "delta", "text": "第一条说到一半。"},
            {"kind": "hold", "ms": 5000},
        ],
        "reply": "第一条做完了。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "第一条", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    driver.set_script(json!({"reply": "第二条立刻处理。"}));
    let started = Instant::now();
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "第二条", "m-2"),
    );
    wait_for(2.0, || driver.turns().len() == 2);
    wait_for(2.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("第二条立刻处理"))
    });
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "新消息应立刻接替，不必等旧回合跑完：{:?}",
        started.elapsed()
    );

    let turns = driver.turns();
    assert!(turns[0].contains("第一条"), "{turns:?}");
    assert!(turns[1].contains("第二条"), "{turns:?}");
    let contents = port.contents();
    assert!(
        contents.iter().any(|text| text.contains("第一条说到一半。")),
        "旧回合已说出口的正文像 ESC 一样保留：{contents:?}"
    );
    assert!(
        !contents.iter().any(|text| text.contains("第一条做完了")),
        "被中断的旧回合不应再完成并回复：{contents:?}"
    );
    assert!(
        !contents.iter().any(|text| text.contains("已加入队列")
            || text.contains("任务已取消")
            || text.contains("已请求取消")),
        "抢占应静默，不发排队/取消回执：{contents:?}"
    );
    let calls = port.calls();
    let second_reply = calls
        .iter()
        .find(|(_t, message, msg_id, _s)| {
            msg_id == "m-2"
                && matches!(message, Msg::Text { content, .. } if content.contains("第二条立刻处理"))
        })
        .expect("第二条应有自己的最终回答");
    assert_eq!(second_reply.0, Target::User("F6A8".to_string()));
}

#[test]
fn a_burst_of_messages_keeps_only_the_latest_one() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    // 第一轮被抢占后还要 200ms 才真正收尾：其间第二、第三条接连到达，
    // 抢占槽只保留最新的第三条，第二条不应补跑。
    driver.set_script(json!({
        "events": [{"kind": "hold", "ms": 5000, "cancel_settle_ms": 200}],
        "reply": "第一条完成。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "第一条", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    driver.set_script(json!({"reply": "第二条完成。"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "第二条", "m-2"),
    );
    std::thread::sleep(Duration::from_millis(30));
    driver.set_script(json!({"reply": "第三条完成。"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "第三条", "m-3"),
    );
    wait_for(2.0, || driver.turns().len() == 2);
    wait_for(2.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("第三条完成"))
    });
    std::thread::sleep(Duration::from_millis(80));

    let turns = driver.turns();
    assert_eq!(turns.len(), 2, "只保留最新一条，中间那条不补跑：{turns:?}");
    assert!(turns[0].contains("第一条"), "{turns:?}");
    assert!(turns[1].contains("第三条"), "{turns:?}");
    let contents = port.contents();
    assert!(
        !contents.iter().any(|text| text.contains("第二条完成")
            || text.contains("第一条完成")
            || text.contains("已加入队列")
            || text.contains("任务已取消")),
        "被覆盖的中间消息不应有回执或最终回答：{contents:?}"
    );
}

#[test]
fn another_member_can_interrupt_a_group_task() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = group_bot_with(driver.clone(), port.clone());
    bot.handle_ready(&json!({
        "session_id": "s-1",
        "user": {"id": "BOT-ID", "username": "小囫囵"},
    }));
    driver.set_script(json!({
        "events": [{"kind": "hold", "ms": 5000}],
        "reply": "甲的事办完了。",
    }));
    let first = json!({
        "id": "m-1",
        "content": "@小囫囵 甲的问题",
        "group_openid": "A1B2",
        "author": {"member_openid": "M-9", "username": "小明"},
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &first);
    wait_for(5.0, || driver.turns().len() == 1);
    driver.set_script(json!({"reply": "乙的事也办完了。"}));
    let second = json!({
        "id": "m-2",
        "content": "@小囫囵 乙的问题",
        "group_openid": "A1B2",
        "author": {"member_openid": "M-7", "username": "小红"},
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &second);
    wait_for(2.0, || driver.turns().len() == 2);
    wait_for(2.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("乙的事也办完了"))
    });

    let turns = driver.turns();
    assert!(turns[0].contains("甲的问题"), "{turns:?}");
    assert!(turns[1].contains("乙的问题"), "{turns:?}");
    let calls = port.calls();
    assert!(
        calls.iter().all(|(_t, _m, msg_id, _s)| msg_id == "m-2"),
        "只有最新提问者的回答会被发出：{calls:?}"
    );
    assert_eq!(calls[0].0, Target::Group("A1B2".to_string()));
}

#[test]
fn explicit_cancel_still_reports_the_cancellation() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [{"kind": "hold", "ms": 5000}],
        "reply": "第一条做完了。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "第一条", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "/cancel", "m-2"),
    );
    wait_for(2.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("已请求取消当前任务"))
    });
    wait_for(2.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("任务已取消"))
    });
    let contents = port.contents();
    assert!(
        !contents.iter().any(|text| text.contains("第一条做完了")),
        "取消后旧任务不应再回复：{contents:?}"
    );
    assert_eq!(driver.turns().len(), 1);
}

#[test]
fn interrupting_a_pending_confirmation_does_not_send_timeout_warning() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({
        "events": [{"kind": "confirm", "tool": "bash"}],
        "reply": "第一条做完了。",
    }));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "第一条", "m-1"),
    );
    wait_for(5.0, || driver.turns().len() == 1);
    // 等任务线程挂起在确认等待上，再用新消息抢占。
    std::thread::sleep(Duration::from_millis(60));
    driver.set_script(json!({"reply": "第二条立刻处理。"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "第二条", "m-2"),
    );
    wait_for(2.0, || driver.turns().len() == 2);
    wait_for(2.0, || {
        port.contents()
            .iter()
            .any(|text| text.contains("第二条立刻处理"))
    });
    let contents = port.contents();
    assert!(
        !contents.iter().any(|text| text.contains("确认超时")
            || text.contains("任务已取消")
            || text.contains("第一条做完了")),
        "抢占后不应补发超时/取消提示：{contents:?}"
    );
}

#[test]
fn a_plain_message_sends_no_reference() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "好了。"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &c2c("F6A8", "看看目录", "m-41"),
    );
    wait_for(5.0, || port.contents().iter().any(|text| text == "好了。"));
    assert!(
        port.references().iter().all(String::is_empty),
        "{:?}",
        port.references()
    );
}

#[test]
fn a_quoted_image_is_saved_and_described_to_the_agent() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "看清了。"}));
    bot.handle_event(
        omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE,
        &quoting("F6A8", "这是什么酒", "m-42"),
    );
    wait_for(5.0, || driver.turns().len() == 1);

    // 被引用消息里的图片要真的下载下来。
    assert_eq!(
        port.downloads.lock().expect("下载锁中毒").as_slice(),
        &["https://multimedia.nt.qq.com.cn/download/photo.jpg".to_string()]
    );
    let contents = port.contents();
    assert!(
        !contents
            .iter()
            .any(|text| text.contains("引用消息里的 1 个附件")),
        "引用附件回执应已移除：{contents:?}"
    );
    assert_eq!(contents, vec!["看清了。".to_string()], "{contents:?}");
    let turns = driver.turns();
    assert!(turns[0].contains("用户引用的消息"), "{turns:?}");
    assert!(turns[0].contains("这是我新买的酒"), "{turns:?}");
    assert!(turns[0].contains("images/photo"), "{turns:?}");
    assert!(turns[0].contains("这是什么酒"), "{turns:?}");
}

#[test]
fn a_quoted_text_message_needs_no_download() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "同意。"}));
    let inbound = json!({
        "id": "m-43",
        "content": "你说得对",
        "author": {"user_openid": "F6A8"},
        "message_type": 103,
        "msg_elements": [{
            "author": {"user_openid": "F6A7", "username": "奶酪"},
            "content": "明天早点下班",
        }],
        "message_scene": {"source": "default", "ext": ["msg_idx=REFIDX_x=="]},
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE, &inbound);
    wait_for(5.0, || driver.turns().len() == 1);

    assert!(port.downloads.lock().expect("下载锁中毒").is_empty());
    let turns = driver.turns();
    assert!(turns[0].contains("奶酪：明天早点下班"), "{turns:?}");
    assert!(turns[0].contains("用户消息：你说得对"), "{turns:?}");
}

#[test]
fn the_task_text_carries_the_qq_source_and_sender() {
    // 模型看到的不能只是一句原话：得知道是哪个 QQ 单聊的人发来的。
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "好。"}));
    let inbound = json!({
        "id": "m-60",
        "content": "看看目录",
        "author": {"user_openid": "F6A8", "username": "塔斯汀"},
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_C2C_MESSAGE, &inbound);
    wait_for(5.0, || driver.turns().len() == 1);

    let turns = driver.turns();
    assert!(
        turns[0].contains("来自 QQ 单聊的 塔斯汀（F6A8）"),
        "{turns:?}"
    );
    assert!(turns[0].contains("用户消息：看看目录"), "{turns:?}");
}

#[test]
fn a_group_task_names_the_group_and_the_mentions() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = group_bot_with(driver.clone(), port.clone());
    driver.set_script(json!({"reply": "查了。"}));
    let inbound = json!({
        "id": "m-61",
        "content": "@小囫囵 帮 @奶酪 看看这个目录",
        "group_openid": "A1B2",
        "author": {"member_openid": "M-9", "username": "小明"},
        "mentions": [
            {"id": "M-1", "member_openid": "M-1", "username": "奶酪"},
        ],
    });
    // 机器人昵称要先进状态，才能判出 `@小囫囵` 是自己。
    bot.handle_ready(&json!({
        "session_id": "s-1",
        "user": {"id": "BOT-ID", "username": "小囫囵"},
    }));
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &inbound);
    wait_for(5.0, || driver.turns().len() == 1);

    let turns = driver.turns();
    assert!(turns[0].contains("来自 QQ 群 A1B2 的 小明（M-9）"), "{turns:?}");
    assert!(turns[0].contains("同时 @ 了：奶酪"), "{turns:?}");
    assert!(turns[0].contains("帮 @奶酪 看看这个目录"), "{turns:?}");
    assert!(
        turns[0].contains("qqbot_history/group_messages.md"),
        "群聊任务应提供记录文件路径供模型参考：{turns:?}"
    );
    assert!(turns[0].contains("[群 A1B2]"), "{turns:?}");
}

#[test]
fn messages_that_only_mention_other_members_are_ignored() {
    // 全量群里只 @ 别人的消息不是指令：既不回消息，也不启动回合。
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = group_bot_with(driver.clone(), port.clone());
    bot.handle_ready(&json!({
        "session_id": "s-1",
        "user": {"id": "BOT-ID", "username": "小囫囵"},
    }));
    let inbound = json!({
        "id": "m-62",
        "content": "@奶酪 你看这个",
        "group_openid": "A1B2",
        "author": {"member_openid": "M-9"},
        "mentions": [{"id": "M-1", "member_openid": "M-1", "username": "奶酪"}],
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &inbound);
    std::thread::sleep(Duration::from_millis(100));
    assert!(driver.turns().is_empty());
    assert!(port.calls().is_empty());
}

#[test]
fn a_bare_mention_points_to_the_single_markdown_record_file() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = group_bot_with(driver.clone(), port.clone());
    bot.handle_ready(&json!({
        "session_id": "s-1",
        "user": {"id": "BOT-ID", "username": "小囫囵"},
    }));
    driver.set_script(json!({"reply": "知道了。"}));
    // 两条没 @ 机器人的群文字消息：静默保存进单个 md 文件，不直接拼进任务文本。
    for (index, text) in ["今天发版吗", "我看下日志"].iter().enumerate() {
        let inbound = json!({
            "id": format!("m-h{index}"),
            "content": text,
            "group_openid": "A1B2",
            "author": {"member_openid": "M-9", "username": "小明"},
        });
        bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &inbound);
    }
    assert!(port.calls().is_empty(), "群文字消息应静默保存，不回复用户");
    let record = bot.history().read_all();
    assert!(record.contains("今天发版吗"), "{record}");
    assert!(record.contains("我看下日志"), "{record}");
    assert!(!record.contains("http"), "记录里不应出现任何链接：{record}");

    // 纯 @（没有正文）：有了文字记录就提供文件路径供模型参考。
    let bare = json!({
        "id": "m-bare",
        "content": "@小囫囵",
        "group_openid": "A1B2",
        "author": {"member_openid": "M-9", "username": "小明"},
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &bare);
    wait_for(5.0, || driver.turns().len() == 1);

    let turns = driver.turns();
    assert!(
        turns[0].contains("qqbot_history/group_messages.md"),
        "任务文本应给出记录文件路径：{turns:?}"
    );
    assert!(turns[0].contains("[群 A1B2]"), "{turns:?}");
    assert!(
        !turns[0].contains("今天发版吗") && !turns[0].contains("我看下日志"),
        "群消息内容只保存在 md 文件里，不再直接注入任务文本：{turns:?}"
    );
}

#[test]
fn one_single_file_holds_all_groups_without_inlining_them() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = group_bot_with(driver.clone(), port.clone());
    bot.handle_ready(&json!({
        "session_id": "s-1",
        "user": {"id": "BOT-ID", "username": "小囫囵"},
    }));
    driver.set_script(json!({"reply": "好。"}));
    let other = json!({
        "id": "m-o1",
        "content": "另一个群的秘密内容",
        "group_openid": "A1B2",
        "author": {"member_openid": "M-9", "username": "小明"},
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &other);
    let own = json!({
        "id": "m-m0",
        "content": "本群的内容",
        "group_openid": "C3D4",
        "author": {"member_openid": "M-9", "username": "小明"},
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &own);
    let mine = json!({
        "id": "m-m1",
        "content": "@小囫囵 在吗",
        "group_openid": "C3D4",
        "author": {"member_openid": "M-9", "username": "小明"},
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &mine);
    wait_for(5.0, || driver.turns().len() == 1);
    let turns = driver.turns();
    assert!(
        !turns[0].contains("另一个群的秘密内容"),
        "任务文本只给文件路径，不内联其他群内容：{turns:?}"
    );
    assert!(turns[0].contains("只看本群 [群 C3D4] 的行"), "{turns:?}");
    let record = bot.history().read_all();
    assert!(record.contains("[群 A1B2] 小明（M-9）：另一个群的秘密内容"), "{record}");
    assert!(record.contains("[群 C3D4] 小明（M-9）：本群的内容"), "{record}");
    let files: Vec<_> = std::fs::read_dir(
        bot.history().path().parent().expect("记录目录"),
    )
    .expect("读取记录目录")
    .collect();
    assert_eq!(files.len(), 1, "所有群共用一个 md 文件：{files:?}");
}

#[test]
fn group_text_messages_are_saved_silently_and_media_is_ignored() {
    let driver = Arc::new(MockDriver::default());
    let port = Arc::new(MockPort::default());
    let bot = group_bot_with(driver.clone(), port.clone());
    let text = json!({
        "id": "m-txt",
        "content": "只存文字这一条",
        "group_openid": "A1B2",
        "author": {"member_openid": "M-9", "username": "小明"},
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &text);
    let image = json!({
        "id": "m-img",
        "content": "",
        "group_openid": "A1B2",
        "author": {"member_openid": "M-9", "username": "小明"},
        "attachments": [{"url": "https://example.invalid/a.png", "filename": "a.png"}],
    });
    bot.handle_event(omnicrawl_connectors::qqbot::EVENT_GROUP_MESSAGE, &image);
    let record = bot.history().read_all();
    let lines: Vec<&str> = record.lines().filter(|line| line.starts_with("- ")).collect();
    assert_eq!(lines.len(), 1, "{record}");
    assert!(lines[0].contains("只存文字这一条"), "{record}");
    assert!(!record.contains("[图片]"), "{record}");
    assert!(!record.contains("http"), "{record}");
    assert!(port.calls().is_empty(), "记录过程必须静默：{:?}", port.calls());
    assert!(driver.turns().is_empty(), "未 @ 的群消息不应触发回合");
}
