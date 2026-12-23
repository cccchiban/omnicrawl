//! 内核侧的压缩接线：会话状态（会话目录、会话 id、运行期历史）与回合结束后的压缩触发。
//!
//! 摘要提示词模板在编译期嵌入：内核二进制自带这份文本，不依赖运行时的目录布局。

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use omnicrawl_compaction::{
    AfterTurnReport, CompactionConfig, CompactionDriver, SummaryAdapterSettings,
    SummaryModelAdapter, TurnBoundary,
};
use omnicrawl_controllers::context_compaction::{
    ArtifactReadFailure, ContextCompactionService, ModelSummaryCompactor,
    SessionEvidenceRecallService, SourceEvent, TokenUsageSample, DEFAULT_MAX_INPUT_TOKENS,
};
use omnicrawl_controllers::control::{session_closed_action, SessionCloseAction};
use omnicrawl_controllers::json::python_dumps_compact;
use omnicrawl_controllers::memory::session_memory_root;
use omnicrawl_ipc::bridge::{KernelCompactionConfig, KernelModelConfig, KernelSessionConfig};
use omnicrawl_session::{
    project_session_history, recover_run_guard_state, utc_now, MemoryStore, SessionArtifactStore,
    SessionStore,
};
use serde_json::{json, Value};

const SUMMARY_PROMPT: &str = include_str!("../../../../rust/assets/templates/summary_prompt.md");

/// 内核侧的会话状态：会话目录、会话 id、运行期历史与压缩策略。
pub struct KernelSession {
    pub store: Arc<SessionStore>,
    pub session_id: String,
    /// 运行期历史（模型上下文里除系统提示词与工具声明之外的部分）。
    pub history: Vec<Value>,
    /// 历史是否已被换出（闲置回收）：为真时 `history` 必为空，用前要从转录重放。
    pub history_released: bool,
    pub config: CompactionConfig,
    /// 会话级记忆的用户数据根；为空则不做记忆回写与自动召回。
    pub memory_root: Option<PathBuf>,
    /// 宿主工作区根：回合内用它拍工作区快照（`/undo` 的副作用回滚）。
    pub workspace: Option<String>,
}

impl KernelSession {
    /// 打开会话：给了 session_id 就续跑，否则新建一条。
    pub fn open(settings: KernelSessionConfig) -> Result<Self, String> {
        let store = Arc::new(SessionStore::open(settings.root.clone()));
        store
            .ensure()
            .map_err(|error| error.message().to_string())?;
        // 旧版本只写会话转录、不写 `history.jsonl`：首次打开时从现有会话回填一次，
        // 让新会话的输入框上键也能翻到升级前各个会话的提问。
        if let Err(error) = store.backfill_prompt_history_from_sessions() {
            eprintln!("[kernel] 回填提示历史失败：{}", error.message());
        }
        let requested = settings.session_id.trim().to_string();
        let session_id = if requested.is_empty() {
            let workspace = std::env::current_dir()
                .map(|path| path.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            store
                .start_session(&workspace, "", utc_now())
                .map_err(|error| error.message().to_string())?
                .session_id
        } else {
            requested
        };
        let mut state = Self {
            store,
            session_id,
            history: Vec::new(),
            history_released: false,
            config: compaction_config(settings.compaction.as_ref()),
            memory_root: settings
                .memory_root
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            workspace: settings
                .workspace_root
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
        };
        state.reload_history()?;
        Ok(state)
    }

    /// 按转录重建运行期历史：重启后与压缩后走同一条路径。
    pub fn reload_history(&mut self) -> Result<(), String> {
        let events = self
            .store
            .read_active_events(&self.session_id)
            .map_err(|error| error.message().to_string())?;
        self.history = project_session_history(&events)
            .into_iter()
            .map(|(_, message)| message)
            .collect();
        self.history_released = false;
        Ok(())
    }

    pub(crate) fn prepare_model_history(&mut self, model: &KernelModelConfig) -> Result<(), String> {
        self.ensure_history()?;
        let native = self.history.iter().find(|message| message.get("responses_compaction").is_some());
        let Some(native) = native else { return Ok(()); };
        if crate::native_compaction::enabled(self, model)
            && native.get("responses_compaction_model").and_then(Value::as_str) == Some(model.model.as_str())
            && native.get("responses_compaction_base_url").and_then(Value::as_str) == Some(model.base_url.as_str()) {
            return Ok(());
        }
        self.append("compact_summary", json!({
            "content": "已从完整转录恢复上下文。",
            "restore_native_history": true,
        }))?;
        self.reload_history()
    }

    /// 把运行期历史交出去，本会话只剩会话 id 与转录。
    ///
    /// 长会话的历史是内核里最大的一块常驻内存（实测几十 MB），而它完全可以由转录重建。
    /// 换出后 [`Self::ensure_history`] 会按需重放同一条路径，因此语义与「刚从磁盘打开」一致。
    pub fn release_history(&mut self) -> bool {
        if self.history_released {
            return false;
        }
        self.history = Vec::new();
        // `Vec::new` 不持有容量，但历史可能先被 `shrink_to_fit` 过；显式清空容量才算真释放。
        self.history.shrink_to_fit();
        self.history_released = true;
        true
    }

    /// 取用运行期历史，必要时先从转录重放。
    ///
    /// 返回的是借用而非克隆：回合开始时只读它拼请求，避免每回合再复制一份几十 MB 的历史。
    pub fn ensure_history(&mut self) -> Result<&[Value], String> {
        if self.history_released {
            self.reload_history()?;
        }
        Ok(&self.history)
    }

    /// 切换到已有会话：重建运行期历史。调用方负责先校验会话存在（含归档处理）。
    pub fn reopen(&mut self, session_id: &str) -> Result<(), String> {
        self.session_id = session_id.to_string();
        self.reload_history()
    }

    /// 在当前存储上新建一条会话并切换过去，返回新会话 id。
    ///
    /// 与 `open` 的新建分支同一口径（工作区缺省取进程当前目录）。
    /// 切走之后丢掉上一条会话的空占位：反复 `/new` 不该在索引里堆一串 0 条会话。
    /// 先建新的再丢旧的——建失败时当前会话必须原样留着。
    pub fn start_new(&mut self) -> Result<String, String> {
        let workspace = self.workspace.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .map(|path| path.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default()
        });
        let previous = self.session_id.clone();
        let created = self
            .store
            .start_session(&workspace, "", utc_now())
            .map_err(|error| error.message().to_string())?;
        self.session_id = created.session_id;
        let _ = self.store.discard_empty_session(&previous);
        self.history = Vec::new();
        self.history_released = false;
        Ok(self.session_id.clone())
    }

    /// 运行护栏恢复出来的待续任务文本与执行清单投影。
    ///
    /// 用户发短「继续/重试」时用它还原上一轮任务：与 `read_active_events` 同一视图
    /// （被回退的轮次不参与），读不出来就当成「没有待续任务」，不阻断本次回合。
    pub fn run_guard_state(&self) -> (String, Vec<Value>) {
        match self.store.read_active_events(&self.session_id) {
            Ok(events) => recover_run_guard_state(&events),
            Err(error) => {
                eprintln!("[kernel] 读取待续任务失败：{}", error.message());
                (String::new(), Vec::new())
            }
        }
    }

    /// 记录一条用户提交到 `history.jsonl`（跨会话输入回看与 `/history`）。
    ///
    /// 与 `user_message` 转录分开写：转录负责恢复模型上下文，提示历史只供界面复用。
    pub fn record_prompt_history(&self, display: &str) -> Result<(), String> {
        let workspace = self
            .workspace
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|path| path.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default()
            });
        self.store
            .append_prompt_history(display, &workspace, &self.session_id, None, None)
            .map(|_| ())
            .map_err(|error| error.message().to_string())
    }

    /// 落一条会话事件：回合消息与压缩事件都走这里。
    pub fn append(&self, event_type: &str, payload: Value) -> Result<(), String> {
        let payload = payload.as_object().cloned().unwrap_or_default();
        self.store
            .append_event(&self.session_id, event_type, payload, None, utc_now())
            .map(|_| ())
            .map_err(|error| error.message().to_string())
    }

    /// 正常退出时收尾当前会话：按最后一次事件类型决定补写 `session_closed` 还是
    /// 直接丢弃空占位。
    ///
    /// 对映 Python `LocalToolAgent._append_session_closed_event`：
    /// * 已是 `session_closed`——只丢空占位；
    /// * 已是 `session_interrupted`——什么都不做（中断的会话要保留）；
    /// * 其余（含正常回合收尾）——先补写 `session_closed`，再丢空占位。
    ///
    /// 判定复用 `omnicrawl-controllers` 的决策层（与 Python 同一份对照数据集），
    /// 因此「最后一次事件类型 → 动作」的映射不会在两侧分叉。本方法是幂等的：
    /// 会话已被丢弃后再调用会因读不到事件而落到「无会话」分支，不做第二次写入。
    pub fn close(&self) {
        // 索引里的 `last_event_type` 在每次写入事件后同步更新；退出收尾不必把整份
        // 转录读进内存，只为一个类型字段。
        let last_event_type = self
            .store
            .last_active_event_type(&self.session_id)
            .ok()
            .flatten();
        match session_closed_action(last_event_type.as_deref()) {
            SessionCloseAction::None => {}
            SessionCloseAction::Discard => {
                let _ = self.store.discard_empty_session(&self.session_id);
            }
            SessionCloseAction::AppendAndDiscard => {
                if let Err(detail) = self.append("session_closed", json!({})) {
                    eprintln!("[kernel] 补写 session_closed 失败：{detail}");
                }
                let _ = self.store.discard_empty_session(&self.session_id);
            }
        }
    }

    /// 运行中切换工作区：把会话的工作区指向新根，并转录 `workspace_switched`。
    ///
    /// 对映 Python `WorkspaceSwitchingMixin.switch_workspace` 的收尾一步
    /// （`_append_session_event("workspace_switched", {"from": str(old), "to": str(new)})`）。
    /// 会话已全局化、且切换保持同一会话，所以这里不新建/重建会话，只改工作区与事件。
    ///
    /// 先追加事件再改内存字段：追加失败时两者都不变，不会出现「工作区已换、转录里没有
    /// 这条切换」的半截状态。目标与当前相同时直接返回，不重复写事件（与 Python 的早退一致）。
    ///
    /// 返回 `(from, to)`；`from` 取会话记录的工作区，未记录时用空串。
    pub fn switch_workspace(&mut self, new_root: &str) -> Result<(String, String), String> {
        let from = self.workspace.clone().unwrap_or_default();
        let to = new_root.to_string();
        if from == to {
            return Ok((from, to));
        }
        self.append("workspace_switched", json!({ "from": from, "to": to }))?;
        self.workspace = Some(to.clone());
        Ok((from, to))
    }
}

/// 协议里的压缩配置 → 驱动配置；缺字段沿用内核默认值。
pub fn compaction_config(settings: Option<&KernelCompactionConfig>) -> CompactionConfig {
    let mut config = CompactionConfig::default();
    let Some(settings) = settings else {
        return config;
    };
    overlay_compaction_config(&mut config, settings);
    config
}

/// 把协议里的压缩配置覆盖到既有配置上（只动给出的字段），返回被改动的字段路径。
///
/// `session.settings` 用它做运行期更新；`compaction_config` 用它做首次装载——
/// 两条路径共用同一份字段映射，避免「初始化认的字段」与「热更新认的字段」漂移。
pub fn overlay_compaction_config(
    config: &mut CompactionConfig,
    settings: &KernelCompactionConfig,
) -> Vec<&'static str> {
    let mut applied = Vec::new();
    if let Some(value) = settings.native_gpt {
        config.native_gpt = value;
        applied.push("compaction.native_gpt");
    }
    if let Some(value) = settings.recent_turns {
        config.recent_turns = value;
        applied.push("compaction.recent_turns");
    }
    if let Some(value) = settings.target_summary_tokens {
        config.target_summary_tokens = value;
        applied.push("compaction.target_summary_tokens");
    }
    if let Some(value) = settings.next_user_reserve_tokens {
        config.next_user_reserve_tokens = value;
        applied.push("compaction.next_user_reserve_tokens");
    }
    if let Some(value) = settings.trigger_context_tokens {
        config.trigger_context_tokens = value;
        applied.push("compaction.trigger_context_tokens");
    }
    if let Some(value) = settings.context_window_tokens {
        config.context_window_tokens = value;
        applied.push("compaction.context_window_tokens");
    }
    if let Some(value) = settings.emergency_context_ratio {
        config.emergency_context_ratio = value;
        applied.push("compaction.emergency_context_ratio");
    }
    if let Some(value) = settings.reasoning_effort.as_ref() {
        config.reasoning_effort = value.clone();
        applied.push("compaction.reasoning_effort");
    }
    if let Some(value) = settings.preserve_exact_evidence {
        config.preserve_exact_evidence = value;
        applied.push("compaction.preserve_exact_evidence");
    }
    if let Some(value) = settings.archive_compacted_events {
        config.archive_compacted_events = value;
        applied.push("compaction.archive_compacted_events");
    }
    if let Some(value) = settings.auto_memory_recall {
        config.auto_memory_recall = value;
        applied.push("compaction.auto_memory_recall");
    }
    applied
}

/// 构造压缩驱动：摘要请求走与主请求同一个内核模型配置。
///
/// `on_start` 在摘要模型请求发出前触发一次：调用方据此把「上下文压缩中」发给宿主，
/// 否则阈值触发的压缩在界面上是几秒钟的静默。端口只在本函数内被调用（并发请求仍在
/// 各工作线程里跑），因此回调不必是 `Send` 之外的额外约束。
fn build_driver(
    session: &KernelSession,
    model: &KernelModelConfig,
    api_key: &str,
    last_request_messages: &[Value],
    on_start: Option<Rc<dyn Fn()>>,
) -> Result<CompactionDriver, String> {
    let runtime = match crate::session::build_model_runtime_with_key(model, api_key.to_string()) {
        Ok(runtime) => runtime,
        Err(omnicrawl_core::LoopError::ReplySource(message)) => return Err(message),
        Err(other) => return Err(format!("{other:?}")),
    };
    let mut prefix = last_request_messages.to_vec();
    omnicrawl_protocol::normalize_call_ids(&mut prefix);
    omnicrawl_protocol::repair_tool_pairing(&mut prefix);
    let tools = model.tools.iter().filter_map(omnicrawl_protocol::tool_spec_from_openai_item).collect::<Vec<_>>();
    let (_, names) = omnicrawl_protocol::conform_tool_names(&tools);
    names.restore_wire_names(&mut prefix);
    let adapter = SummaryModelAdapter::new(SummaryAdapterSettings {
        runtime,
        model: model.model.clone(),
        provider: String::new(),
        system_prompt: model.system_prompt.clone(),
        prefix,
        tools: model.tools.clone(),
        options: crate::session::parse_options(model)
            .map_err(|error| error.message().to_string())?,
        prompt_cache_identity: model.prompt_cache_identity.clone(),
        context_window_tokens: session.config.context_window_tokens,
    });
    let compactor = ModelSummaryCompactor::new(
        Box::new(adapter),
        SUMMARY_PROMPT.trim(),
        DEFAULT_MAX_INPUT_TOKENS,
    )
    .map_err(|error| error.message().to_string())?;
    let service = ContextCompactionService::new()
        .with_compactor(Box::new(compactor))
        // 兜底是配置 `context_compaction.failure_fallback` 的承诺（校验只允许 `deterministic`）：
        // 模型摘要失败或校验不通过时改用抽取式摘要，避免「摘要失败 = 本回合完全不压缩」。
        // 服务层默认关闭，对照数据集按「失败即降级上报」的旧行为断言。
        .with_deterministic_fallback(true);
    let progress = on_start.clone();
    let service = match progress {
        Some(callback) => service.with_progress(callback),
        None => service,
    };
    let mut driver =
        CompactionDriver::new(Arc::clone(&session.store), service, session.config.clone());
    if let Some(callback) = on_start {
        driver = driver.with_progress(callback);
    }
    // 工具调用压缩已改为运行中逐批决策（见 `ToolBatchHost::before_tool_batch`）：
    // 这里不再接入「回合收尾整轮全压」的端口，非工具部分仍由上下文压缩承担。
    if let Some(root) = session.memory_root.as_ref() {
        if let Ok(path) = session_memory_root(root, &session.session_id) {
            driver = driver.with_memory(MemoryStore::open(path));
        }
    }
    Ok(driver)
}

/// 回合结束后跑一次压缩：摘要请求复用主请求前缀与工具面。
///
/// `on_start` 在摘要模型请求发出前触发一次（见 [`build_driver`]）。
pub fn compact_after_turn(
    session: &KernelSession,
    model: &KernelModelConfig,
    api_key: &str,
    usage: TokenUsageSample,
    last_request_input_tokens: i64,
    last_request_messages: &[Value],
    history_messages: &[Value],
    task_hint: &str,
    on_start: Option<Rc<dyn Fn()>>,
) -> Result<AfterTurnReport, String> {
    if crate::native_compaction::enabled(session, model) {
        return crate::native_compaction::after_turn(session, model, api_key, history_messages, usage, last_request_input_tokens, on_start);
    }
    let driver = build_driver(session, model, api_key, last_request_messages, on_start)?;
    let boundary = TurnBoundary {
        session_id: &session.session_id,
        system_prompt: model.system_prompt.as_str(),
        context_messages: &[],
        history_messages,
        tool_schemas: &model.tools,
        usage,
        last_request_input_tokens,
        workspace_root: session.workspace.as_deref().unwrap_or_default(),
        task_hint: task_hint,
    };
    driver.after_turn(&boundary)
}

/// 显式压缩当前会话（`session.compact` 命令）：不做阈值判定，直接请求一次摘要。
///
/// 命令本身不带参数；摘要请求复用主请求的前缀与工具面，压缩后的历史回写运行期历史。
pub fn compact_now(
    session: &KernelSession,
    model: &KernelModelConfig,
    api_key: &str,
    last_request_messages: &[Value],
    on_start: Option<Rc<dyn Fn()>>,
) -> Result<AfterTurnReport, String> {
    if crate::native_compaction::enabled(session, model) {
        return crate::native_compaction::compact(session, model, api_key, &session.history, on_start);
    }
    let driver = build_driver(session, model, api_key, last_request_messages, on_start)?;
    driver.manual_compact(&session.session_id)
}

pub(crate) fn compact_before_request(
    session: &KernelSession,
    model: &KernelModelConfig,
    api_key: &str,
    messages: &[Value],
    usage: TokenUsageSample,
    provider_input_tokens: i64,
    on_start: Option<Rc<dyn Fn()>>,
) -> Result<AfterTurnReport, String> {
    let history = messages.strip_prefix(model.context_messages.as_slice()).unwrap_or(messages);
    let config = &session.config;
    let measurement = ContextCompactionService::new().measure_after_complete_turn(
        omnicrawl_controllers::context_compaction::MeasureInput {
            system_prompt: model.system_prompt.clone(),
            context_messages: model.context_messages.clone(),
            history_messages: history.to_vec(),
            tool_schemas: model.tools.clone(),
            recent_turns: config.recent_turns,
            target_summary_tokens: config.target_summary_tokens,
            next_user_reserve_tokens: 0,
            trigger_context_tokens: config.trigger_context_tokens,
            context_window_tokens: config.context_window_tokens,
            usage, provider_input_tokens,
            emergency_context_ratio: config.emergency_context_ratio,
            nodes: Vec::new(),
        },
    ).map_err(|error| error.message().to_string())?;
    if !measurement.snapshot.trigger_reached && !measurement.snapshot.emergency_ratio_reached {
        return Ok(AfterTurnReport::default());
    }
    session.append("context_compaction_measurement", measurement.event_payload.clone())?;
    let mut report = if crate::native_compaction::enabled(session, model) {
        crate::native_compaction::compact(session, model, api_key, history, on_start)?
    } else {
        let driver = build_driver(session, model, api_key, messages, on_start)?;
        driver.compact_incomplete_turn(&session.session_id, history, "context_threshold_compaction")?
    };
    report.measurement_payload = measurement.event_payload;
    Ok(report)
}

/// 上下文超限后的恢复：压缩当前未完成回合，返回可继续的历史投影。
pub fn recover_after_overflow(
    session: &KernelSession,
    model: &KernelModelConfig,
    api_key: &str,
    last_request_messages: &[Value],
    previous_history: &[Value],
    on_start: Option<Rc<dyn Fn()>>,
) -> Result<AfterTurnReport, String> {
    if crate::native_compaction::enabled(session, model) {
        let mut report = crate::native_compaction::compact(session, model, api_key, previous_history, on_start)?;
        if report.compacted {
            let prompt = omnicrawl_controllers::shared::CONTEXT_OVERFLOW_RECOVERY_PROMPT;
            session.append("context_overflow_recovery", json!({"mode": "openai_native"}))?;
            session.append("user_message", json!({"content": prompt}))?;
            if let Some(history) = report.history.as_mut() {
                history.push(json!({"role": "user", "content": prompt}));
            }
        }
        return Ok(report);
    }
    let driver = build_driver(session, model, api_key, last_request_messages, on_start)?;
    driver.recover_after_overflow(&session.session_id, previous_history)
}

/// 内核侧证据恢复：按当前有效摘要授权读取会话事件与 artifact。
///
/// 与 Python `_tool_recall_session_evidence` 同口径：没有活动会话、或会话暂时读不出来，
/// 都给一份失败信封；返回 (ok, 输出文本)，文本是紧凑 JSON（Python `json.dumps(..., separators=(",", ":"))`）。
pub fn recall_session_evidence(
    session: Option<&KernelSession>,
    arguments: &Value,
) -> (bool, String) {
    let Some(session) = session else {
        return failure_envelope("session_unavailable", "当前没有可读取的活动 Session。");
    };
    let events = match session.store.read_active_events(&session.session_id) {
        Ok(events) => events,
        Err(_) => {
            return failure_envelope("evidence_unavailable", "当前 Session 证据暂时不可读取。")
        }
    };
    let source_events: Vec<SourceEvent> = events
        .into_iter()
        .map(|event| SourceEvent {
            event_id: event.event_id,
            event_type: event.event_type,
            payload: Value::Object(event.payload),
        })
        .collect();
    let root = session.store.root().to_path_buf();
    let artifacts = SessionArtifactStore::new(root.clone(), root.join("artifacts"));
    let session_id = session.session_id.clone();
    let reader = move |path: &str| -> Result<String, ArtifactReadFailure> {
        artifacts
            .read_text(&session_id, path)
            .map_err(|_| ArtifactReadFailure::Unreadable)
    };
    let result = SessionEvidenceRecallService::default().recall(
        &source_events,
        arguments.get("event_ids").unwrap_or(&Value::Null),
        &reader,
    );
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    (ok, python_dumps_compact(&result))
}

/// 证据恢复的失败信封：形状与 Python 侧一致。
fn failure_envelope(code: &str, message: &str) -> (bool, String) {
    let value = json!({
        "schema_version": 1,
        "ok": false,
        "items": [],
        "diagnostics": [{"code": code, "message": message}],
        "truncated": false,
    });
    (false, python_dumps_compact(&value))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 宿主下发的压缩策略字段必须逐个落到 `CompactionConfig` 上。
    ///
    /// 这条契约曾静默失守：宿主握手时只发 `trigger_context_tokens`，`target_summary_tokens`
    /// 留空就走内核默认的 2000，于是「0 = 无摘要预算上限」变成「只能写 2000 token」，
    /// 摘要被完整性校验与预算互相卡死、每次压缩都以校验失败告终。
    #[test]
    fn host_compaction_settings_reach_the_driver_verbatim() {
        let config = compaction_config(Some(&KernelCompactionConfig {
            native_gpt: Some(false),
            recent_turns: Some(6),
            target_summary_tokens: Some(0),
            next_user_reserve_tokens: Some(4096),
            trigger_context_tokens: Some(204_800),
            context_window_tokens: Some(1_024_000),
            emergency_context_ratio: Some(0.85),
            reasoning_effort: Some("low".to_string()),
            preserve_exact_evidence: Some(true),
            archive_compacted_events: Some(true),
            auto_memory_recall: Some(true),
        }));
        assert!(!config.native_gpt);
        assert_eq!(config.recent_turns, 6);
        assert_eq!(
            config.target_summary_tokens, 0,
            "0 表示无预算上限，不能被默认值覆盖"
        );
        assert_eq!(config.next_user_reserve_tokens, 4096);
        assert_eq!(config.trigger_context_tokens, 204_800);
        assert_eq!(config.context_window_tokens, 1_024_000);
        assert_eq!(config.emergency_context_ratio, 0.85);
        assert_eq!(config.reasoning_effort, "low");
        assert!(config.preserve_exact_evidence);
        assert!(config.archive_compacted_events);
        assert!(config.auto_memory_recall);
    }

    /// 缺字段（旧宿主不给整段配置）时保留内核默认值，不因缺项把配置清零。
    #[test]
    fn missing_compaction_fields_keep_the_kernel_defaults() {
        let default = CompactionConfig::default();
        let config = compaction_config(Some(&KernelCompactionConfig {
            trigger_context_tokens: Some(50_000),
            ..KernelCompactionConfig::default()
        }));
        assert_eq!(config.trigger_context_tokens, 50_000);
        assert_eq!(config.target_summary_tokens, default.target_summary_tokens);
        assert_eq!(config.recent_turns, default.recent_turns);
    }

    /// 换出只是丢掉缓冲：`release_history` 幂等，`ensure_history` 之后历史原样回来。
    ///
    /// 用真实会话存储跑一遍，确保「重放」走的确实是转录而不是残留内存。
    #[test]
    fn released_history_is_rebuilt_from_the_transcript() {
        let root =
            std::env::temp_dir().join(format!("omnicrawl-release-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut session = KernelSession::open(KernelSessionConfig {
            root: root.to_string_lossy().replace('\\', "/"),
            session_id: String::new(),
            memory_root: None,
            workspace_root: None,
            compaction: None,
        })
        .expect("打开会话");
        session
            .append("user_message", serde_json::json!({ "content": "第一句" }))
            .expect("写事件");
        session.reload_history().expect("重建历史");
        let before = session.history.clone();
        assert!(!before.is_empty(), "转录里有一条消息");
        assert!(!session.history_released);

        assert!(session.release_history(), "第一次换出生效");
        assert!(session.history.is_empty(), "缓冲已交出去");
        assert!(session.history_released);
        assert!(!session.release_history(), "重复换出没有副作用");

        let restored = session.ensure_history().expect("按需重放").to_vec();
        assert_eq!(restored, before, "重放结果必须与换出前一致");
        assert!(!session.history_released);
        let _ = std::fs::remove_dir_all(&root);
    }
}
