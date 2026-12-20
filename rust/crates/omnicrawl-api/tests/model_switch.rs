//! 换模型的三条硬要求（脚本化假内核 + 临时配置目录）：
//!
//! 1. 切换要真的下发内核（`session.settings`），不是只改宿主账面上的“当前模型”；
//! 2. 切换要写回配置——重启桌面端 / 切会话都按配置重新握手，不写盘就等于“切了不认”；
//! 3. 回合在途时切换不能丢：设为挂起，回合收尾补发，下一次请求用新模型。
//!
//! 最后一条是桌面端「后台换了模型、前台请求还在用旧的」的回归测试：以前这里直接回
//! `kernel_busy`，界面上只闪一条提示，模型根本没换。

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use omnicrawl_api::{AgentService, ServiceOptions};
use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_host::approval::ApprovalMode;
use omnicrawl_host::kernel::KernelClient;
use omnicrawl_host::tools::RegistryOptions;
use omnicrawl_host::turn::{RunnerOptions, TurnRunner};
use omnicrawl_ipc::bridge::KernelModelConfig;
use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(10);

/// 假内核的输出：脚本喂完就阻塞等更多输入（避免“脚本读完 = 内核退出”的假信号）。
#[derive(Clone, Default)]
struct Script {
    inner: Arc<(Mutex<ScriptInner>, Condvar)>,
}

#[derive(Default)]
struct ScriptInner {
    buffer: VecDeque<u8>,
    closed: bool,
}

impl Script {
    fn push(&self, line: &str) {
        let (lock, wake) = &*self.inner;
        let mut inner = lock.lock().expect("脚本未被毒化");
        inner.buffer.extend(line.as_bytes());
        inner.buffer.push_back(b'\n');
        wake.notify_all();
    }
}

impl Read for Script {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let (lock, wake) = &*self.inner;
        let mut inner = lock.lock().expect("脚本未被毒化");
        loop {
            if !inner.buffer.is_empty() {
                let take = out.len().min(inner.buffer.len());
                for slot in out.iter_mut().take(take) {
                    *slot = inner.buffer.pop_front().unwrap_or_default();
                }
                return Ok(take);
            }
            if inner.closed {
                return Ok(0);
            }
            inner = wake.wait(inner).expect("等待脚本");
        }
    }
}

/// 宿主写出的帧记录器。
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<u8>>>);

impl Recorder {
    fn frames(&self) -> Vec<Value> {
        let bytes = self.0.lock().expect("记录缓冲未被毒化").clone();
        String::from_utf8(bytes)
            .expect("帧是 UTF-8")
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    fn methods(&self) -> Vec<String> {
        self.frames()
            .iter()
            .filter_map(|frame| {
                frame
                    .get("method")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    /// 等某一类帧出现（假内核的响应与事件是异步喂的）。
    fn wait_for_method(&self, method: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(frame) = self
                .frames()
                .into_iter()
                .find(|frame| frame.get("method").and_then(Value::as_str) == Some(method))
            {
                return frame;
            }
            assert!(Instant::now() < deadline, "等不到 {method} 帧");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Write for Recorder {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("记录缓冲未被毒化")
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 一套「脚本化内核 + 临时配置目录 + Agent 服务」。
struct Harness {
    service: Arc<AgentService>,
    recorder: Recorder,
    script: Script,
    env: ConfigEnvironment,
}

impl Harness {
    /// 起假内核、握手、建服务。`initialize` 占帧 id 1，此后每个请求依次 +1。
    fn new(tag: &str) -> Self {
        Self::with_config(tag, legacy_config("old-model"), None)
    }

    /// 同上，但配置文件自己给（`models_toml` 为 `None` 表示不写 models.toml）。
    fn with_config(tag: &str, config: String, models_toml: Option<&str>) -> Self {
        let env = temp_env(tag);
        write_config(&env, &config, models_toml);
        let root = workspace(tag);
        let script = Script::default();
        let recorder = Recorder::default();
        let client = KernelClient::from_streams(
            Box::new(BufReader::new(script.clone())),
            Box::new(recorder.clone()),
        );
        script.push(r#"{"jsonrpc":"2.0","id":1,"result":{"protocol_version":"1.0"}}"#);
        let mut runner =
            TurnRunner::new(client, runner_options(&root), &RegistryOptions::default())
                .expect("工具表应当建成");
        runner.handshake(&mut |_| {}).expect("握手应当成功");

        let mut options = ServiceOptions::new(root, model());
        options.env = env.clone();
        options.confirmation_timeout_seconds = 5.0;
        Self {
            service: Arc::new(AgentService::with_runner(options, runner)),
            recorder,
            script,
            env,
        }
    }

    fn config_text(&self) -> String {
        let path = omnicrawl_config::core::runtime::user_config_dir(&self.env).join("config.toml");
        std::fs::read_to_string(path).expect("配置文件应当存在")
    }
}

fn temp_env(tag: &str) -> ConfigEnvironment {
    let home = std::env::temp_dir().join(format!("oc-api-model-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("建立临时 home");
    ConfigEnvironment::new(home, "windows")
}

/// 旧式单模型配置：只有 `[llm]` 的 model / base_url / api_key。
fn legacy_config(model: &str) -> String {
    format!(
        "[llm]\nmodel = \"{model}\"\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key = \"test-key\"\n"
    )
}

fn write_config(env: &ConfigEnvironment, config: &str, models_toml: Option<&str>) {
    let dir = omnicrawl_config::core::runtime::user_config_dir(env);
    std::fs::create_dir_all(&dir).expect("建立配置目录");
    std::fs::write(dir.join("config.toml"), config).expect("写配置文件");
    if let Some(text) = models_toml {
        std::fs::write(dir.join("models.toml"), text).expect("写模型清单");
    }
}

fn workspace(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("oc-api-model-ws-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("建立临时工作区");
    path
}

fn model() -> KernelModelConfig {
    KernelModelConfig {
        model: "old-model".to_string(),
        provider: String::new(),
        protocol: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        user_agent: "omnicrawl-test".to_string(),
        system_prompt: "系统提示".to_string(),
        context_messages: Vec::new(),
        tools: Vec::new(),
        options: json!({}),
        request_timeout_seconds: None,
        context_window_tokens: 0,
        prompt_cache_capable: false,
        prompt_cache_identity: Default::default(),
        native_vision: None,
        vision_capability: None,
        request_retry_count: 1,
    }
}

fn runner_options(root: &Path) -> RunnerOptions {
    RunnerOptions {
        workspace_root: root.to_path_buf(),
        model: model(),
        session: None,
        approval: ApprovalMode::Manual,
        command_timeout_seconds: 5,
        tool_timeout_seconds: 5,
        attach_vision_images: false,
        client_name: "omnicrawl-api-test".to_string(),
        review: None,
        custody: None,
        prune: None,
        skill_suggest: None,
        skill_suggest_pinned: None,
        suggest_keywords: None,
        prompt: None,
    }
}

/// 换模型：内核拿到 `session.settings`，磁盘也换成新模型（重启不退回旧值）。
#[test]
fn switching_model_reaches_kernel_and_disk() {
    let harness = Harness::new("apply");
    harness
        .script
        .push(r#"{"jsonrpc":"2.0","id":2,"result":{"applied":["model.model"]}}"#);

    let applied = harness
        .service
        .switch_model("new-model")
        .expect("切换应当成功");
    assert_eq!(applied, "new-model");
    assert_eq!(harness.service.current_model(), "new-model");

    let settings = harness.recorder.wait_for_method("session.settings");
    assert_eq!(settings["params"]["model"]["model"], "new-model");
    // 端点沿用原 Profile：切换不会替用户凭空发明凭据。
    assert_eq!(settings["params"]["model"]["api_key"], "test-key");
    assert_eq!(
        settings["params"]["model"]["base_url"],
        "http://127.0.0.1:9/v1"
    );

    // 写盘：重启桌面端 / 切会话都按配置重新握手，这里必须已经是新模型。
    assert!(harness.config_text().contains("model = \"new-model\""));
    let reloaded = omnicrawl_config::models::llm::load_llm_config(&harness.env).expect("配置可读");
    assert_eq!(reloaded.model, "new-model");
}

/// 切走再切回同一个 id 也必须真的下发：以前按磁盘值早退，切回磁盘上的旧模型
/// 会“提示已切换、内核还停在新模型上”。
#[test]
fn switching_back_to_disk_model_still_applies() {
    let harness = Harness::new("back");
    harness
        .script
        .push(r#"{"jsonrpc":"2.0","id":2,"result":{"applied":["model.model"]}}"#);
    harness
        .script
        .push(r#"{"jsonrpc":"2.0","id":3,"result":{"applied":["model.model"]}}"#);

    harness
        .service
        .switch_model("first-model")
        .expect("第一次切换");
    harness
        .service
        .switch_model("second-model")
        .expect("第二次切换");

    let deadline = Instant::now() + WAIT;
    loop {
        let seen: Vec<String> = harness
            .recorder
            .frames()
            .into_iter()
            .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("session.settings"))
            .filter_map(|frame| {
                frame["params"]["model"]["model"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        if seen == ["first-model", "second-model"] {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "两次切换都应当下发内核：{seen:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(harness.config_text().contains("model = \"second-model\""));
}

/// 多 Profile + 自定义当前模型：裸 model_id 的切换要落在**当前那个 Profile** 上，
/// 不能由落盘逻辑另猜一个（猜错就是「磁盘指向 A 渠道、运行期还在 B 渠道」）。
#[test]
fn switching_bare_model_keeps_the_current_profile_on_disk() {
    let config = concat!(
        "[llm.active_model]\n",
        "source = \"custom\"\n",
        "key = \"proxy\"\n\n",
        "[llm.profiles.proxy]\n",
        "provider = \"openai\"\n",
        "base_url = \"http://127.0.0.1:9/v1\"\n",
        "api_key = \"proxy-key\"\n\n",
        // 字母序在前：老写法「取第一个 Profile」会落到它上面。
        "[llm.profiles.alpha]\n",
        "provider = \"openai\"\n",
        "base_url = \"http://127.0.0.1:9/alpha\"\n",
        "api_key = \"alpha-key\"\n",
    );
    let models = concat!(
        "[models.proxy]\n",
        "model_id = \"auto/router\"\n",
        "profile = \"proxy\"\n",
        "protocol = \"openai_chat_completions\"\n",
    );
    let harness = Harness::with_config("profile", config.to_string(), Some(models));
    harness
        .script
        .push(r#"{"jsonrpc":"2.0","id":2,"result":{"applied":["model.model"]}}"#);

    harness
        .service
        .switch_model("plain-model")
        .expect("裸 model_id 应当可切");

    let settings = harness.recorder.wait_for_method("session.settings");
    assert_eq!(settings["params"]["model"]["model"], "plain-model");
    assert_eq!(
        settings["params"]["model"]["base_url"],
        "http://127.0.0.1:9/v1"
    );

    // 重新读盘必须与刚才下发的一致：同一个 Profile、同一个端点、同一个模型。
    let reloaded = omnicrawl_config::models::llm::load_llm_config(&harness.env).expect("配置可读");
    assert_eq!(reloaded.model, "plain-model");
    assert_eq!(reloaded.profile_id, "proxy");
    assert_eq!(reloaded.base_url, "http://127.0.0.1:9/v1");
}

/// 模型发现返回的是裸 model_id，而聚合网关的模型名本身可能带 `/`
/// （`doubao/doubao-auto`）：切换时不能被当成 `profile=doubao`，
/// 必须整串落在当前 Profile 上，也不能把首段截掉。
#[test]
fn switching_discovered_model_with_slash_keeps_the_current_profile() {
    let config = concat!(
        "[llm.active_model]\n",
        "source = \"custom\"\n",
        "key = \"proxy\"\n\n",
        "[llm.profiles.proxy]\n",
        "provider = \"openai\"\n",
        "base_url = \"http://127.0.0.1:9/v1\"\n",
        "api_key = \"proxy-key\"\n",
    );
    let models = concat!(
        "[models.proxy]\n",
        "model_id = \"auto/router\"\n",
        "profile = \"proxy\"\n",
        "protocol = \"openai_chat_completions\"\n",
    );
    let harness = Harness::with_config("slash", config.to_string(), Some(models));
    harness
        .script
        .push(r#"{"jsonrpc":"2.0","id":2,"result":{"applied":["model.model"]}}"#);

    let applied = harness
        .service
        .switch_model("doubao/doubao-auto")
        .expect("带斜杠的裸模型名应当可切");
    assert_eq!(applied, "doubao/doubao-auto");

    let settings = harness.recorder.wait_for_method("session.settings");
    assert_eq!(settings["params"]["model"]["model"], "doubao/doubao-auto");
    // 端点沿用当前 Profile：首段不是 Profile，不会另起一份凭据。
    assert_eq!(
        settings["params"]["model"]["base_url"],
        "http://127.0.0.1:9/v1"
    );

    // 重新读盘：同一个 Profile、整串模型名都保住。
    let reloaded = omnicrawl_config::models::llm::load_llm_config(&harness.env).expect("配置可读");
    assert_eq!(reloaded.model, "doubao/doubao-auto");
    assert_eq!(reloaded.profile_id, "proxy");

    // 同一个清单里的 `auto/router` 是 models.toml 的模型名：归一不能把它拆成
    // Profile，切换仍要落回那条自定义条目（落盘 source=custom / key=proxy）。
    harness
        .script
        .push(r#"{"jsonrpc":"2.0","id":3,"result":{"applied":["model.model"]}}"#);
    let applied = harness
        .service
        .switch_model("auto/router")
        .expect("自定义条目的模型名应当可切");
    assert_eq!(applied, "auto/router");
    let disk = harness.config_text();
    assert!(disk.contains("source = \"custom\""), "{disk}");
    assert!(disk.contains("key = \"proxy\""), "{disk}");
}

/// 回合在途时换模型：不报错、不丢，回合收尾补发，下一次请求就是新模型。
#[test]
fn user_images_follow_current_vision_capability_and_explicit_override() {
    let harness = Harness::new("vision-switch");
    let mut llm = omnicrawl_config::models::llm::load_llm_config(&harness.env).unwrap();
    llm.vision_capability = Some(true);
    for (id, setting, expected) in [(2, None, true), (3, Some(false), false), (4, Some(true), true)] {
        llm.native_vision = setting;
        harness.script.push(&json!({"jsonrpc":"2.0", "id":id, "result":{}}).to_string());
        harness.service.apply_model_switch(&llm).unwrap();
        assert_eq!(harness.service.native_vision_enabled(), expected);
    }
}

#[test]
fn switching_during_a_run_is_deferred_then_applied() {
    let harness = Harness::new("defer");
    // 只应答 turn.submit：回合永远“在跑”，直到脚本里放 turn.finished。
    harness
        .script
        .push(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);

    let run = harness.service.start_run("你好").expect("受理回合");
    // 等 turn.submit 真的写出去：那一刻运行器的锁已经在回合手里。
    harness.recorder.wait_for_method("turn.submit");

    let applied = harness
        .service
        .switch_model("deferred-model")
        .expect("生成中换模型不该被拒");
    assert_eq!(applied, "deferred-model");
    // 回合还在跑：设置只是挂起，还没有下发。
    assert!(
        !harness
            .recorder
            .methods()
            .iter()
            .any(|method| method == "session.settings"),
        "回合在途时不该抢锁下发"
    );
    // 但选择已经落盘：就算内核此刻挂掉，重起也是新模型。
    assert!(harness.config_text().contains("model = \"deferred-model\""));

    // 收尾：内核先放 turn.finished，回合收尾时才补发 session.settings。
    harness.script.push(
        r#"{"jsonrpc":"2.0","method":"turn.finished","params":{"turn_id":"turn-1","final_text":"好","reasoning":"","model_turns":1,"tool_calls":0,"paused":false}}"#,
    );

    let settings = harness.recorder.wait_for_method("session.settings");
    assert_eq!(settings["params"]["model"]["model"], "deferred-model");
    // 补发也是正常请求：给它 id 3 的响应（initialize=1、turn.submit=2）。
    harness
        .script
        .push(r#"{"jsonrpc":"2.0","id":3,"result":{"applied":["model.model"]}}"#);

    let deadline = Instant::now() + WAIT;
    loop {
        let status = harness.service.get_run(&run.run_id).expect("读运行").status;
        if status.is_terminal() {
            break;
        }
        assert!(Instant::now() < deadline, "回合应当收尾");
        std::thread::sleep(Duration::from_millis(10));
    }
}
