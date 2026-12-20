//! 无头回合运行器：把一个回合从提交跑到 `turn.finished`，不依赖任何界面。
//!
//! 界面无关的三件事在这里定死：握手时声明哪些工具、`tool.batch` 怎么定调
//! （自持工具就地执行、敏感工具问审批、提问工具等作答）、整批观察按模型顺序回填。
//! 宿主只从外部拿两个输入：审批与提问的决断（[`Interactor`]）和事件出口（事件回调）。
//!
//! 工具生命周期与执行清单（`tool.started` / `tool.finished` / `todo.update`）按协议由宿主发出，
//! 因此也在这里产生——本地 API 直接把它们翻成 SSE 事件。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use omnicrawl_controllers::turn::skill_command::{
    parse_skill_command, skill_default_prompt, skill_not_found_message,
};
use omnicrawl_core::diagnostics;
use omnicrawl_core::{AgentLoopObservation, ToolCall, ToolResult};
use omnicrawl_ipc::bridge::{
    Command, ContextPruneRequest, ContextPruneResult, HostEvent, InitializeParams,
    KernelModelConfig, KernelSessionConfig, MessagePayload, SessionModelSettings,
    SessionSettingsParams, SubagentQueryParams, TodoUpdatePayload, ToolBatch, ToolEventPayload,
    ToolStartedPayload,
};
use omnicrawl_ipc::{
    error_code, Frame, Id, ToolBatchResult, TurnCancelParams, TurnImageAttachment,
    TurnSubmitParams, PROTOCOL_VERSION,
};
use serde_json::{json, Map, Value};

use crate::approval::ApprovalMode;
use crate::host::{self, BatchContext, BatchStep, PendingBatch, TodoItem, VisionPayload, Waiting};
use crate::kernel::KernelClient;
use crate::prompt::PromptRuntime;
use crate::prompt_cache::build_prompt_cache_identity;
use crate::review::{needs_review, review_tool_call, ReviewContext, ReviewOptions, ReviewRequest};
use crate::tools::decision_choice::{chosen_option, CustodyContext, CustodyOptions};
use crate::tools::decision_prune::{evicted_call_ids_for, PruneOptions};
use crate::tools::suggestion::{insert_suggestions, suggestion_lines, SuggestOptions};
use crate::tools::{call_timeout_seconds, deadline_after_seconds, RegistryOptions, ToolRegistry};

/// 握手响应最多等这么久；内核启动即刻回帧，卡住说明进程有问题。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// 帧与批次截止时间的轮询粒度：既要及时收口超时与取消，也不要空转。
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// 一次运行的固定输入。
#[derive(Clone)]
pub struct RunnerOptions {
    pub workspace_root: PathBuf,
    /// 模型端点；`tools` 字段由运行器用工具表覆盖，调用方不必填。
    pub model: KernelModelConfig,
    /// 会话块：`None` 表示不落会话（内核按无会话行为跑）。
    pub session: Option<KernelSessionConfig>,
    pub approval: ApprovalMode,
    pub command_timeout_seconds: i64,
    pub tool_timeout_seconds: i64,
    /// 是否把图片交给内核：原生视觉或 `[vision]` 代理任一可用即为真（与 Python
    /// `route_image_result` 同义）。为假时图片不会进入请求——主模型看不懂图，
    /// 留在请求里只会被 Provider 拒掉。
    pub attach_vision_images: bool,
    /// 握手时报出的宿主名，供内核诊断。
    pub client_name: String,
    /// 审查模型（`approval.mode = review` 时用）；`None` 表示没有审查运行期，
    /// 此模式下需审查的调用会 fail-closed 拒绝。
    pub review: Option<ReviewOptions>,
    /// 提问托管（`decision_models.toml` 的 `ask_user_custody` 开关）：开启后**有选项**的提问
    /// 交给决策模型自动作答（候选项末尾带「我有自己的想法...」，选中它就退回人工提问）；
    /// `None` 或不可用时一律退回人工提问（fail-open）。
    pub custody: Option<CustodyOptions>,
    /// 工具调用淘汰（`decision_models.toml` 的 `tool_call_prune` 开关）：开启后内核会把「刚变老
    /// 的那一批」调用交回来裁决，判为无用的整组移出上下文；`None` 或不可用时一律保留原文
    /// （fail-open）。
    pub prune: Option<PruneOptions>,
    /// 提问建议（`[suggestion] skills`）：开启后由主模型识别技能词，再用本地 BM25 检索本机
    /// Skill 索引，把命中的前几名拼进 user 尾部；`None` 或没有命中时原文照发（fail-open）。
    pub skill_suggest: Option<SuggestOptions>,
    /// Skill 建议的候选池覆盖：`None`（默认）表示按技能词实时检索本机 Skill 索引。
    ///
    /// 用例需要钉住候选，否则结果会随本机已装的 Skill 漂移。
    pub skill_suggest_pinned: Option<Vec<(String, String)>>,
    /// 关键词识别器（主模型渠道）：开启建议时，先把提问交给它识别「技能词」，再用这组词检索
    /// Skill。`None` 表示不识别，退化为整句检索。
    pub suggest_keywords: Option<Arc<dyn crate::tools::KeywordClient>>,
    /// 提示词装配结果（模板 + AGENTS.md + Skill 索引 + 运行环境）。
    ///
    /// 有它时握手用装配出来的 system prompt 与 `context_messages`，并按**真实**的项目规范
    /// 与 Skill 索引算稳定前缀身份；`None` 时沿用 `model` 里的文本（嵌入与测试）。
    pub prompt: Option<Arc<PromptRuntime>>,
}

/// 需要用户决定的交互：本地 API 接审批/提问的 HTTP，TUI 接键盘。
pub trait Interactor: Send {
    /// 是否批准这次工具调用；`None` 按拒绝处理（超时、未决定、触达不到用户都走这里）。
    fn decide(&mut self, tool: &str, arguments: &Map<String, Value>) -> Option<bool>;

    /// 回答一次提问；`None` 或空串按「未作答」处理。
    fn answer(
        &mut self,
        prompt: &str,
        options: &[String],
        arguments: &Map<String, Value>,
    ) -> Option<String>;
}

/// 回合失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnError {
    /// 外部要求取消（协议里取消是建议性的，内核可能已在收尾）。
    Cancelled,
    /// 内核进程结束或连接断开。
    KernelExited,
    /// 内核返回了错误响应。
    Rejected(String),
}

impl std::fmt::Display for TurnError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(formatter, "已取消当前回合。"),
            Self::KernelExited => write!(formatter, "内核进程已退出。"),
            Self::Rejected(detail) => write!(formatter, "内核拒绝该操作：{detail}"),
        }
    }
}

impl std::error::Error for TurnError {}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TurnMode {
    User,
    Background,
    Resume,
    Retry,
}

/// 一轮的收尾信息（对应 `turn.finished`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub turn_id: String,
    pub final_text: String,
    pub reasoning: String,
    pub model_turns: usize,
    pub tool_calls: usize,
    pub paused: bool,
}

/// 跨线程的取消开关：回合跑在一条线程里，取消请求从别处进来。
#[derive(Clone, Default)]
pub struct TurnControl {
    cancelled: Arc<AtomicBool>,
    running: Arc<Mutex<Vec<(usize, String, crate::tools::command::CancelToken)>>>,
}

impl TurnControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn running_tools(&self) -> Vec<String> {
        self.running.lock().map(|jobs| jobs.iter().map(|(_, id, _)| id.clone()).collect()).unwrap_or_default()
    }

    pub fn interrupt_tool(&self, call_id: &str) -> bool {
        let Ok(mut jobs) = self.running.lock() else { return false };
        let mut matches = jobs.iter().enumerate().filter(|(_, (_, id, _))| id == call_id);
        let Some((index, _)) = matches.next() else { return false };
        if matches.next().is_some() {
            return false;
        }
        jobs.remove(index).2.cancel();
        true
    }

    fn remove_tool(&self, job_index: usize) {
        if let Ok(mut jobs) = self.running.lock() {
            jobs.retain(|(index, _, _)| *index != job_index);
        }
    }

    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[test]
fn interrupt_only_the_selected_running_tool() {
    let control = TurnControl::new();
    let parent = crate::tools::command::CancelToken::new();
    let a = parent.fork();
    let b = parent.fork();
    control.running.lock().unwrap().extend([(0, "a".into(), a.clone()), (1, "b".into(), b.clone())]);
    assert!(control.interrupt_tool("b"));
    assert!(!control.interrupt_tool("b"));
    assert_eq!(control.running_tools(), ["a"]);
    assert!(b.is_cancelled());
    assert!(!a.is_cancelled() && !control.is_cancelled());
}

#[test]
fn duplicate_tool_ids_require_an_unambiguous_target() {
    let control = TurnControl::new();
    let a = crate::tools::command::CancelToken::new();
    let b = a.fork();
    control.running.lock().unwrap().extend([(0, "x".into(), a.clone()), (1, "x".into(), b.clone())]);
    assert!(!control.interrupt_tool("x"));
    assert!(!a.is_cancelled() && !b.is_cancelled());
    control.remove_tool(1);
    assert!(control.interrupt_tool("x"));
    assert!(a.is_cancelled());
}

/// 一个调用执行完的通知。
struct JobDone {
    index: usize,
    /// 工具名：提问托管要从顾问答复里取上下文。
    tool: String,
    result: ToolResult,
    vision: Option<VisionPayload>,
}

/// 回合一跑一建：持有一个内核连接与一张工具表。
pub struct TurnRunner {
    kernel: KernelClient,
    registry: Arc<ToolRegistry>,
    registry_options: RegistryOptions,
    options: RunnerOptions,
    next_turn: u64,
    /// 审查使用的用户意图、问答和当前批次的近期记录。
    review_context: ReviewContext,
    /// 提问托管的上下文：用户本回合的请求 + 本回合已有的顾问答复（每次提交回合时刷新）。
    custody_context: CustodyContext,
}

impl TurnRunner {
    /// 按运行选项建工具表；工作区根就是工具的执行根。
    pub fn new(
        kernel: KernelClient,
        options: RunnerOptions,
        registry_options: &RegistryOptions,
    ) -> Result<Self, String> {
        let registry = ToolRegistry::new(
            options.workspace_root.clone(),
            registry_options,
            options.command_timeout_seconds,
        )
        .map_err(|error| format!("工具表构建失败：{error}"))?;
        Ok(Self {
            kernel,
            registry: Arc::new(registry),
            registry_options: registry_options.clone(),
            options,
            next_turn: 1,
            review_context: ReviewContext::default(),
            custody_context: CustodyContext::default(),
        })
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// 运行期重建工具表（MCP / 顾问 / 工具开关等宿主侧能力变化后用）。
    ///
    /// 与首次构建走同一入口：调用方传进来的选项必须已经带上新的运行期句柄；后台任务
    /// 管理器与取消令牌一律沿用旧表，重建不会丢掉正在跑的后台命令，也不改变本回合的
    /// 取消语义。重建之后调用方还要把新声明下发给内核
    /// （`session.settings.model.tools`），否则内核仍按旧工具表向模型声明能力。
    pub fn rebuild_registry(&mut self, registry_options: &RegistryOptions) -> Result<(), String> {
        let mut options = registry_options.clone();
        options.monitors = Some(self.registry.monitors().clone());
        options.cancel = Some(self.registry.cancel_token());
        let registry = ToolRegistry::new(
            self.options.workspace_root.clone(),
            &options,
            self.options.command_timeout_seconds,
        )
        .map_err(|error| format!("工具表构建失败：{}", error.message))?;
        self.registry = Arc::new(registry);
        self.registry_options = options;
        Ok(())
    }

    pub fn apply_registry(&mut self, options: &RegistryOptions) -> Result<(), String> {
        let previous = Arc::clone(&self.registry);
        let previous_options = self.registry_options.clone();
        self.rebuild_registry(options)?;
        let params = SessionSettingsParams {
            model: Some(Box::new(SessionModelSettings {
                tools: Some(self.registry.declarations()),
                ..SessionModelSettings::default()
            })),
            compaction: None,
        };
        if let Err(error) = self.apply_session_settings(params, &mut |_| {}) {
            self.registry = previous;
            self.registry_options = previous_options;
            return Err(error);
        }
        Ok(())
    }

    /// 握手：`initialize` 带上模型配置（内核自己发请求）、工具声明与可选的会话块。
    ///
    /// 有 `prompt` 装配结果时，system prompt 与 `context_messages` 以它为准（对映 TUI
    /// 的同一套装配），`options.model` 里的文本只作为无装配运行期（嵌入/测试）的输入。
    pub fn handshake(&mut self, on_event: &mut dyn FnMut(HostEvent)) -> Result<(), String> {
        let mut model = self.options.model.clone();
        model.tools = self.registry.declarations();
        if let Some(prompt) = self.options.prompt.clone() {
            let tool_count = model.tools.len();
            model.system_prompt = prompt.system_prompt();
            model.context_messages = prompt
                .context_messages(tool_count > 0)
                .map_err(|error| format!("上下文装配失败：{error}"))?;
        }
        // 稳定前缀身份必须在工具表就位后组装：`tool_schema_hash` 参与哈希，而
        // `options.model` 里从 `options_from_process` 拿到的工具表还是空的。
        model.prompt_cache_identity = self.prompt_cache_identity(&model);
        let params = InitializeParams {
            protocol_version: PROTOCOL_VERSION.to_string(),
            client: json!({
                "name": self.options.client_name,
                "version": env!("CARGO_PKG_VERSION"),
            }),
            model: Some(Box::new(model)),
            session: self.options.session.clone().map(Box::new),
            // 淘汰运行期只有在装配出配置时才声明：未声明时内核永不发 `context.prune`，
            // 也就不会为一次无效裁决阻住回合。
            tool_call_prune: self
                .options
                .prune
                .as_ref()
                .map(|prune| prune.enabled)
                .unwrap_or(false),
        };
        let id = self.kernel.next_id();
        self.kernel
            .send_frame(&Command::Initialize(params).to_frame(id.clone()))
            .map_err(|error| format!("发送握手帧失败：{error}"))?;

        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        while Instant::now() < deadline {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(POLL_INTERVAL);
            let Some(frame) = self.kernel.recv_until_closed(wait) else {
                if self.kernel.is_closed() {
                    return Err("内核进程在握手期退出。".to_string());
                }
                continue;
            };
            if frame.is_response() && frame.id() == Some(&id) {
                return match frame.error.as_ref() {
                    Some(error) => Err(format!("内核拒绝握手：{}", error.message)),
                    None => Ok(()),
                };
            }
            self.dispatch(frame, on_event);
        }
        Err("等待内核握手响应超时。".to_string())
    }

    /// 运行期切换审批模式：下一次工具批次立即生效（审批由宿主定调）。
    pub fn set_approval_mode(&mut self, mode: ApprovalMode) {
        self.options.approval = mode;
    }

    /// 运行期更新「交不交图」：换模型后原生视觉与 `[vision]` 代理的可用性都会变。
    ///
    /// 与 [`TurnRunner::set_approval_mode`] 同一条路径：这个判定只发生在宿主侧
    /// （工具批次的 `observations` 是否带图片），不必重起内核。
    pub fn set_attach_vision_images(&mut self, attach: bool) {
        self.options.attach_vision_images = attach;
    }

    /// 运行期替换审查运行期：下一次需要审查的调用即用新配置（模型 / 通道 / 脱敏旁路）。
    ///
    /// 与 [`TurnRunner::set_approval_mode`] 同一条路径：审查运行期不参与内核握手，因此
    /// 这里只换宿主侧句柄，不必重起内核，也不必下发 `session.settings`。
    pub fn set_review(&mut self, review: Option<ReviewOptions>) {
        self.options.review = review;
    }

    /// 组装稳定 prompt 前缀的身份指纹（`initialize.model.prompt_cache_identity`）。
    ///
    /// 有 `prompt` 装配结果时用**真实的**项目规范与 Skill 索引参与哈希——它们真的会进
    /// `context_messages`，身份必须跟着它们走；无装配运行期（嵌入/测试）才按空集。
    /// 哈希算法复用 [`build_prompt_cache_identity`]，与 TUI 及 Python 逐字节对齐。
    fn prompt_cache_identity(
        &self,
        model: &KernelModelConfig,
    ) -> std::collections::BTreeMap<String, String> {
        let (project_instructions, skills, active_skills) = match self.options.prompt.as_ref() {
            Some(prompt) => (
                prompt.project_instructions().unwrap_or_default(),
                prompt.skill_metas(),
                prompt.resident_skill_matches(),
            ),
            None => (String::new(), Vec::new(), Vec::new()),
        };
        build_prompt_cache_identity(
            &model.system_prompt,
            &self.options.workspace_root,
            &project_instructions,
            &skills,
            &active_skills,
            &model.tools,
        )
        .to_identity_map()
    }

    /// 下发一次 `session.settings`（模型 / 生成选项 / 推理强度 / 压缩等），返回内核回执。
    ///
    /// 与 `handshake` 同一套请求-回应配对：发送后轮询响应帧，期间到达的宿主事件照常交给
    /// 回调。内核主循环在跑回合时被占用，因此这条通道只在没有回合在途时可用（调用方负责
    /// 判断，见 `omnicrawl-api` 的 `apply_session_settings`）。
    pub fn apply_session_settings(
        &mut self,
        params: SessionSettingsParams,
        on_event: &mut dyn FnMut(HostEvent),
    ) -> Result<Value, String> {
        self.request_value(Command::SessionSettings(Box::new(params)), "设置", on_event)
    }

    /// 发一条命令并等它的响应帧；期间到达的宿主事件照常交给回调。
    ///
    /// 只有「内核主循环空闲」时可用：回合在途时内核被占用，调用方要么在回合之外调用，
    /// 要么走 `serve_request` 之外的事件循环（见 `TurnRunner::submit`）。
    pub fn request_value(
        &mut self,
        command: Command,
        label: &str,
        on_event: &mut dyn FnMut(HostEvent),
    ) -> Result<Value, String> {
        let id = self.kernel.next_id();
        self.kernel
            .send_frame(&command.to_frame(id.clone()))
            .map_err(|error| format!("发送{label}帧失败：{error}"))?;

        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        while Instant::now() < deadline {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(POLL_INTERVAL);
            let Some(frame) = self.kernel.recv_until_closed(wait) else {
                if self.kernel.is_closed() {
                    return Err(format!("内核进程在{label}期退出。"));
                }
                continue;
            };
            if frame.is_response() && frame.id() == Some(&id) {
                return match frame.error.as_ref() {
                    Some(error) => Err(format!("内核拒绝{label}：{}", error.message)),
                    None => Ok(frame.result.clone().unwrap_or(Value::Null)),
                };
            }
            self.dispatch(frame, on_event);
        }
        Err(format!("等待内核{label}响应超时。"))
    }

    /// 显式压缩当前会话；内核回 `{summary, compacted}`。
    pub fn compact_session(&mut self) -> Result<Value, String> {
        self.request_value(Command::SessionCompact, "压缩", &mut |_| {})
    }

    /// 撤销最近一轮；内核回 `{kind, message_count, side_effects_reverted, history}`。
    pub fn undo_turn(&mut self) -> Result<Value, String> {
        self.request_value(Command::TurnUndo, "撤销", &mut |_| {})
    }

    /// 换一份提示词装配并即时下发内核。
    ///
    /// 模式切换与工作区切换都改 system prompt（模板或活动模式、AGENTS.md、Skill 目录都在
    /// 装配里），因此必须与握手走同一份装配结果：调用方重建 [`PromptRuntime`] 后交给这里，
    /// 由本方法下发 `session.settings`。内核只按帧里的文本发请求。
    pub fn apply_prompt(
        &mut self,
        prompt: Arc<PromptRuntime>,
        on_event: &mut dyn FnMut(HostEvent),
    ) -> Result<(), String> {
        let has_tools = !self.registry.declarations().is_empty();
        let messages = prompt.context_messages(has_tools)?;
        let settings = SessionModelSettings {
            system_prompt: Some(prompt.system_prompt()),
            context_messages: Some(messages),
            ..SessionModelSettings::default()
        };
        self.request_value(
            Command::SessionSettings(Box::new(SessionSettingsParams {
                model: Some(Box::new(settings)),
                compaction: None,
            })),
            "提示词设置",
            on_event,
        )?;
        self.options.prompt = Some(prompt);
        Ok(())
    }

    /// 当前提示词装配（模式切换时以它为底重建）。
    pub fn prompt(&self) -> Option<Arc<PromptRuntime>> {
        self.options.prompt.clone()
    }

    /// 查询／取消内核持有的后台 SubAgent 任务；返回 `{unavailable, tasks, task, result}`。
    pub fn manage_subagents(&mut self, action: &str, task_id: &str) -> Result<Value, String> {
        let params = SubagentQueryParams {
            action: action.to_string(),
            task_id: task_id.to_string(),
        };
        self.request_value(Command::SubagentQuery(params), "后台任务查询", &mut |_| {})
    }

    /// 取出已排队的宿主通知（不阻塞）。
    ///
    /// 回合之外内核仍会推后台任务事件；宿主没有常驻泵时，这些帧会积在客户端通道里。
    /// 调用方按需排空并把它们投影到会话级事件流（见 `omnicrawl-api` 的事件泵）。
    pub fn drain_notifications(&mut self) -> Vec<HostEvent> {
        let mut collected: Vec<HostEvent> = Vec::new();
        while let Some(frame) = self.kernel.try_recv() {
            self.dispatch(frame, &mut |event| collected.push(event));
        }
        collected
    }

    /// 提交一个回合并跑到 `turn.finished`。
    ///
    /// `control` 在回合内被轮询：置位后先发 `turn.cancel` 并回收本回合资源，再按取消收尾。
    pub fn submit(
        &mut self,
        text: &str,
        control: &TurnControl,
        interactor: &mut dyn Interactor,
        on_event: &mut dyn FnMut(HostEvent),
    ) -> Result<TurnOutcome, TurnError> {
        self.submit_with_images(text, &[], control, interactor, on_event)
    }

    /// 带图提交：`images` 走 `turn.submit` 的视觉通道（TUI 早就在用这条），
    /// 只写路径的附件仍按路径让工具自己去读，两者不冲突。
    pub fn submit_with_images(
        &mut self,
        text: &str,
        images: &[TurnImageAttachment],
        control: &TurnControl,
        interactor: &mut dyn Interactor,
        on_event: &mut dyn FnMut(HostEvent),
    ) -> Result<TurnOutcome, TurnError> {
        self.submit_turn(text, images, control, interactor, on_event, TurnMode::User)
    }

    /// 后台任务完成后由宿主自动提交：`turn_id` 带 `background-` 前缀，审批面按 `auto`
    /// 收紧，工具闸只放协调面。它不解析 `/skill`、不把触发文本记成用户授权事实。
    pub fn submit_background_with_images(
        &mut self,
        text: &str,
        images: &[TurnImageAttachment],
        control: &TurnControl,
        interactor: &mut dyn Interactor,
        on_event: &mut dyn FnMut(HostEvent),
    ) -> Result<TurnOutcome, TurnError> {
        self.submit_turn(text, images, control, interactor, on_event, TurnMode::Background)
    }

    pub fn submit_turn(
        &mut self,
        text: &str,
        images: &[TurnImageAttachment],
        control: &TurnControl,
        interactor: &mut dyn Interactor,
        on_event: &mut dyn FnMut(HostEvent),
        mode: TurnMode,
    ) -> Result<TurnOutcome, TurnError> {
        let turn_id = if mode == TurnMode::Background {
            format!("background-{}", self.next_turn)
        } else {
            format!("turn-{}", self.next_turn)
        };
        self.next_turn += 1;
        if matches!(mode, TurnMode::Background | TurnMode::Resume) {
            let (text, images) = if mode == TurnMode::Resume { ("", &[][..]) } else { (text, images) };
            return self.run_turn(&turn_id, text, images, control, interactor, on_event, mode);
        }
        // `/skill:<名> [余下文本]` 在提交给内核之前处理（与 Python 的
        // `_apply_skill_command` 同位）：命中就把本轮上下文换成技能正文，未命中就换成
        // 带可用列表的说明文本。
        let mut restore_skill_context = false;
        let text = match self.skill_command_turn(text) {
            Some((task, Some(messages))) => {
                let params = SessionSettingsParams {
                    model: Some(Box::new(SessionModelSettings {
                        context_messages: Some(messages),
                        ..SessionModelSettings::default()
                    })),
                    compaction: None,
                };
                match self.apply_session_settings(params, on_event) {
                    Ok(_) => restore_skill_context = true,
                    Err(error) => {
                        diagnostics::warn(format!("[host] 下发活动 Skill 上下文失败：{error}"))
                    }
                }
                task
            }
            Some((task, None)) => task,
            None => text.to_string(),
        };
        let user_text = text.to_string();
        // 审查闸的意图摘要取本轮提交的原文（与 Python 从消息快照取的最近一条用户消息同义）。
        self.review_context.record_user_text(&user_text);
        // 提问托管的上下文按回合刷新：用户请求取本轮原文，顾问答复只算本回合的。
        self.custody_context.question.clear();
        self.custody_context.user_prompt = user_text.clone();
        self.custody_context.advisor_replies.clear();
        // 提问建议：把「本次该用哪些 Skill」拼进 user 尾部（不可用或没有建议时原文照发）。
        let user_text = self.with_suggestions(user_text);
        let result = self.run_turn(&turn_id, &user_text, images, control, interactor, on_event, mode);
        if restore_skill_context {
            self.restore_skill_context(on_event);
        }
        result
    }

    /// 处理一轮开头的 `/skill:<名> [余下文本]`。
    ///
    /// 返回 `(本轮文本, 活动技能上下文消息)`；不是该命令或宿主没有提示词装配时返回 `None`。
    /// 与 Python `_apply_skill_command` 同序：命中时余下文本当任务（没写就用默认提示），
    /// 未命中时把带可用列表的说明当本轮文本。
    fn skill_command_turn(&self, text: &str) -> Option<(String, Option<Vec<Value>>)> {
        let (name, rest) = parse_skill_command(text)?;
        let prompt = self.options.prompt.as_ref()?;
        let name = name.trim().to_string();
        let Some(_) = prompt.load_skill(&name) else {
            let available: Vec<String> = prompt
                .skill_metas()
                .iter()
                .map(|meta| meta.name.clone())
                .collect();
            return Some((skill_not_found_message(&name, &available), None));
        };
        let has_tools = !self.registry.declarations().is_empty();
        let messages = prompt
            .active_skill_messages_for(has_tools, &name)
            .ok()
            .map(Some)
            .unwrap_or(None);
        let task = rest.unwrap_or_else(|| skill_default_prompt(&name));
        Some((task, messages))
    }

    /// 回合收尾：把 `/skill:` 用过的活动技能正文换回常规上下文装配。
    fn restore_skill_context(&mut self, on_event: &mut dyn FnMut(HostEvent)) {
        let Some(prompt) = self.options.prompt.clone() else {
            return;
        };
        let has_tools = !self.registry.declarations().is_empty();
        let Ok(messages) = prompt.context_messages(has_tools) else {
            return;
        };
        let params = SessionSettingsParams {
            model: Some(Box::new(SessionModelSettings {
                context_messages: Some(messages),
                ..SessionModelSettings::default()
            })),
            compaction: None,
        };
        if let Err(error) = self.apply_session_settings(params, on_event) {
            diagnostics::warn(format!("[host] 恢复常规上下文失败：{error}"));
        }
    }

    /// 会话标识：`session` 块里的会话 id；空串表示由内核新建，此时不作为 Hook 的会话键。
    fn session_id(&self) -> Option<String> {
        self.options
            .session
            .as_ref()
            .filter(|session| !session.session_id.trim().is_empty())
            .map(|session| session.session_id.clone())
    }

    /// 在 user 尾部拼上 Skill 建议；开关没开或没有命中时原文照发。
    ///
    /// 候选来自本机 Skill 索引（按技能词检索出的前几名），检索词由主模型识别一次；识别不可用
    /// 时退化为整条提问。
    fn with_suggestions(&self, user_text: String) -> String {
        let skills = self.options.skill_suggest.clone().unwrap_or_default();
        let skill_source = match self.options.skill_suggest_pinned.clone() {
            Some(pinned) => crate::tools::SkillSource::Pinned(pinned),
            None => crate::tools::SkillSource::Live {
                workspace: self.options.workspace_root.clone(),
                environment: self.registry.config_environment().clone(),
            },
        };
        let lines = suggestion_lines(
            &skills,
            self.options.suggest_keywords.as_deref(),
            &skill_source,
            &user_text,
        );
        insert_suggestions(&user_text, &lines)
    }

    /// 一个回合的主体：提交 `turn.submit` 并跑到 `turn.finished`。
    #[allow(clippy::too_many_arguments)]
    fn run_turn(
        &mut self,
        turn_id: &str,
        text: &str,
        images: &[TurnImageAttachment],
        control: &TurnControl,
        interactor: &mut dyn Interactor,
        on_event: &mut dyn FnMut(HostEvent),
        mode: TurnMode,
    ) -> Result<TurnOutcome, TurnError> {
        self.registry.set_monitor_scope(Some(turn_id));
        // 新回合开始：清掉上一回合取消（`TurnControl::request_cancel`）留下的取消标记。
        // 运行器与工具表跨回合复用（API 服务持有同一份 `TurnRunner`），不复位会让取消后的
        // 下一个回合里所有 `bash` / `powershell` 一启动就被判定成已取消。
        self.registry.cancel_token().reset();
        let id = self.kernel.next_id();
        let frame = Command::TurnSubmit(TurnSubmitParams {
            turn_id: turn_id.to_string(),
            user_text: text.to_string(),
            images: images.to_vec(),
            retry: mode == TurnMode::Retry,
            resume: mode == TurnMode::Resume,
            // 后台回合由 `turn_id` 前缀识别：审批面与工具闸都按同一前缀收紧，
            // 避免“自动唤醒”绕过用户对写操作的授权。
            background: crate::wake::is_background_turn(turn_id),
        })
        .to_frame(id.clone());
        self.kernel
            .send_frame(&frame)
            .map_err(|_| TurnError::KernelExited)?;

        let outcome = loop {
            if control.is_cancelled() {
                self.cancel_turn(turn_id);
                return Err(TurnError::Cancelled);
            }
            let Some(frame) = self.kernel.recv_until_closed(POLL_INTERVAL) else {
                if self.kernel.is_closed() {
                    return Err(TurnError::KernelExited);
                }
                continue;
            };
            if frame.is_notification() {
                match HostEvent::from_frame(&frame) {
                    Ok(HostEvent::TurnFinished(payload)) => {
                        if payload.turn_id != turn_id {
                            continue;
                        }
                        let outcome = TurnOutcome {
                            turn_id: payload.turn_id.clone(),
                            final_text: payload.final_text.clone(),
                            reasoning: payload.reasoning.clone(),
                            model_turns: payload.model_turns,
                            tool_calls: payload.tool_calls,
                            paused: payload.paused,
                        };
                        on_event(HostEvent::TurnFinished(payload));
                        break outcome;
                    }
                    Ok(event) => on_event(event),
                    Err(error) => diagnostics::warn(format!("[host] 未识别的内核通知：{error}")),
                }
                continue;
            }
            let Some(frame_id) = frame.id().cloned() else {
                diagnostics::warn("[host] 内核发来没有 id 的帧，已忽略。");
                continue;
            };
            if frame.is_response() && frame.id() == Some(&id) {
                if let Some(error) = frame.error.as_ref() {
                    return Err(TurnError::Rejected(error.message.clone()));
                }
                continue;
            }
            self.serve_request(frame_id, frame, interactor, control, on_event);
        };
        self.registry.set_monitor_scope(None);
        Ok(outcome)
    }

    /// 请内核退出并回收后台资源。
    pub fn shutdown(&mut self) {
        self.registry.close_monitors();
        self.registry.close_mcp();
        if self.kernel.is_closed() {
            return;
        }
        let id = self.kernel.next_id();
        let _ = self.kernel.send_frame(&Command::Shutdown.to_frame(id));
    }

    /// 请内核退出后等它自己收尾（宿主退出收尾用）。
    ///
    /// `shutdown` 只负责把 `shutdown` 帧发出去；内核需要在这之后才把
    /// `session_closed` 落盘，因此要发 `session.close.after` 的宿主必须等它退出。
    /// 超时后强杀，避免留下孤儿进程。
    pub fn wait_for_exit(&mut self, timeout: std::time::Duration) {
        self.kernel.wait_or_kill(timeout);
    }

    /// 取消：请内核停止，并回收本回合的进程树与后台任务。
    fn cancel_turn(&mut self, turn_id: &str) {
        let id = self.kernel.next_id();
        let _ = self.kernel.send_frame(
            &Command::TurnCancel(TurnCancelParams {
                turn_id: turn_id.to_string(),
            })
            .to_frame(id),
        );
        self.registry.cancel_token().cancel();
        self.registry
            .stop_monitors_in_scope(turn_id, crate::tools::monitor::CANCEL_REASON);
        self.registry.set_monitor_scope(None);
    }

    /// 收其他帧：通知转给事件出口，请求就地服务（握手期用无人值守交互）。
    fn dispatch(&mut self, frame: Frame, on_event: &mut dyn FnMut(HostEvent)) {
        if frame.is_notification() {
            match HostEvent::from_frame(&frame) {
                Ok(event) => on_event(event),
                Err(error) => diagnostics::warn(format!("[host] 未识别的内核通知：{error}")),
            }
            return;
        }
        let Some(id) = frame.id().cloned() else {
            return;
        };
        if frame.is_response() {
            return;
        }
        let mut interactor = Unattended;
        // 回合外的帧服务没有宿主的取消来源（事件泵只在回合没持锁时跑），给一个永不
        // 置位的控制面即可，批次行为与取消无关。
        let control = TurnControl::new();
        self.serve_request(id, frame, &mut interactor, &control, on_event);
    }

    /// 服务一个内核请求。
    fn serve_request(
        &mut self,
        id: Id,
        frame: Frame,
        interactor: &mut dyn Interactor,
        control: &TurnControl,
        on_event: &mut dyn FnMut(HostEvent),
    ) {
        match frame.method() {
            Some(method) if method == omnicrawl_ipc::bridge::method::TOOL_BATCH => {
                match ToolBatch::from_frame(&frame) {
                    Ok(batch) => {
                        let observations = self.run_batch(batch, interactor, control, on_event);
                        let result = ToolBatchResult { observations }.to_result();
                        if let Err(error) = self.kernel.respond(&id, result) {
                            diagnostics::warn(format!("[host] 回工具批次失败：{error}"));
                        }
                    }
                    Err(error) => {
                        let _ = self.kernel.respond_error(
                            &id,
                            error_code::INVALID_PARAMS,
                            &format!("tool.batch 负载不符：{error}"),
                        );
                    }
                }
            }
            Some(method) if method == omnicrawl_ipc::bridge::method::CONTEXT_PRUNE => {
                match ContextPruneRequest::from_frame(&frame) {
                    Ok(request) => {
                        let result = self.run_context_prune(request);
                        if let Err(error) = self.kernel.respond(&id, result.to_result()) {
                            diagnostics::warn(format!("[host] 回 context.prune 失败：{error}"));
                        }
                    }
                    Err(error) => {
                        let _ = self.kernel.respond_error(
                            &id,
                            error_code::INVALID_PARAMS,
                            &format!("context.prune 负载不符：{error}"),
                        );
                    }
                }
            }
            // 内核自带 provider runtime，`model.reply` 代答路径不再需要。
            Some(method) => {
                let _ = self.kernel.respond_unsupported(&id, method);
            }
            None => {}
        }
    }

    /// `context.prune`：把内核送来的「刚变老」那批调用交决策模型裁决，回可以移除的调用 ID。
    ///
    /// 可用性判据在 [`evicted_call_ids_for`]：开关关闭、没有可用渠道、缺凭据、请求失败、
    /// 响应不可解析都返回 `None`，这里回**空列表**（等于「都留着」）——淘汰是 fail-open 的
    /// 省上下文手段，不值得让回合失败，也绝不能在裁决不可用时误删内容。
    fn run_context_prune(&mut self, request: ContextPruneRequest) -> ContextPruneResult {
        let groups = request
            .groups
            .iter()
            .map(|group| {
                omnicrawl_controllers::turn::tool_prune::PruneCandidate::bounded(
                    group.call_id.clone(),
                    group.tool.clone(),
                    group.arguments.clone(),
                    group.ok,
                    group.output.clone(),
                )
            })
            .collect::<Vec<_>>();
        // 判定背景取**用户本回合提交的原文**：内核随请求带来（每回合刷新），比宿主自己维护的
        // 意图摘要更全，也与 TUI 宿主读同一份事实（`handle_context_prune`）。
        let evicted = self
            .options
            .prune
            .as_ref()
            .and_then(|prune| evicted_call_ids_for(prune, &request.task, &groups))
            .unwrap_or_default();
        ContextPruneResult {
            evicted_call_ids: evicted,
        }
    }

    /// 跑完一整批工具：先把整批定调（自持工具就地办、敏感工具逐个问），再并发执行，最后回观察。
    fn run_batch(
        &mut self,
        batch: ToolBatch,
        interactor: &mut dyn Interactor,
        control: &TurnControl,
        on_event: &mut dyn FnMut(HostEvent),
    ) -> Vec<AgentLoopObservation> {
        let original = Arc::clone(&self.registry);
        if let Some(root) = batch
            .workspace_root
            .as_deref()
            .filter(|root| !root.trim().is_empty())
        {
            // 隔离工作区的工具表必须继续挂在同一份取消令牌上，否则 Esc / 超时无法终止
            // 子进程树；工作区隔离不改变取消语义。
            let mut options = self.registry_options.clone();
            options.cancel = Some(self.registry.cancel_token());
            match ToolRegistry::new(root, &options, self.options.command_timeout_seconds) {
                Ok(registry) => self.registry = Arc::new(registry),
                Err(error) => return batch.calls.iter().map(|call| {
                    let message = format!("隔离工具表构建失败：{}", error.message);
                    AgentLoopObservation {
                        tool_call: call.clone(),
                        result: ToolResult { ok: false, output: message.clone(), full_output: String::new(),
                            error_code: Some("execution_failed".to_string()), retryable: false },
                        message: json!({"role": "tool", "tool_call_id": call.id, "content": message}),
                        followup_messages: Vec::new(),
                    }
                }).collect(),
            }
        }
        let result = self.run_batch_in_workspace(batch, interactor, control, on_event);
        self.registry = original;
        result
    }

    fn run_batch_in_workspace(
        &mut self,
        batch: ToolBatch,
        interactor: &mut dyn Interactor,
        control: &TurnControl,
        on_event: &mut dyn FnMut(HostEvent),
    ) -> Vec<AgentLoopObservation> {
        self.review_context.recent_context = batch.recent_context;
        let mut pending = PendingBatch::new(Id::Number(0), batch.calls.clone());
        // 后台唤醒回合无人值守：只允许协调面工具，且批内一律按 `auto` 判定；
        // 需要实际改动的调用在 `advance` 的硬闸里被拒，不会落到审批面板。
        let background = crate::wake::is_background_turn(&batch.turn_id);
        // Computer Use 子回合的批次无人值守，批内一律按 `auto` 判定：停等审批就是死锁。
        let batch_approval = if background || host::is_computer_use_turn(&batch.turn_id) {
            ApprovalMode::Auto
        } else {
            self.options.approval
        };
        let mut todos: Vec<TodoItem> = Vec::new();
        let mut paused = false;
        let (sender, completions) = mpsc::channel::<JobDone>();
        // 每个调用只报一次「已开始」与一次「已完成」：定调就地办的、被拒的、已作答的
        // 与真跑过的调用都要有卡片，且不能重复。
        let mut started = vec![false; batch.calls.len()];
        let mut finished = vec![false; batch.calls.len()];
        // 审批判定要读工具说明与参数 schema：先把工具表借出来（用局部 Arc 避开 `&mut self`）。
        let registry = Arc::clone(&self.registry);
        let facts: Option<&dyn host::ToolFacts> = Some(&*registry as &dyn host::ToolFacts);
        let mut step = advance(
            &mut pending,
            batch_approval,
            &mut todos,
            &mut paused,
            facts,
            background,
        );
        flush_settled(&pending, batch.step, &mut started, &mut finished, on_event);

        loop {
            // 取消可能发生在定调、审批或执行任一步：这里先收口，避免继续推进。
            if control.is_cancelled() {
                pending.fill_cancelled();
                break;
            }
            match step {
                BatchStep::Complete => break,
                BatchStep::Awaiting => {
                    let Some((index, call)) = pending.current() else {
                        break;
                    };
                    let call = call.clone();
                    let arguments = call.arguments.clone();
                    // 需要人工决定的调用先报「已开始」，与 Python 的 `on_tool_start` 同时机。
                    if call.name != host::TODO_TOOL && !started[index] {
                        started[index] = true;
                        on_event(HostEvent::ToolStarted(ToolStartedPayload {
                            step: batch.step,
                            call: call.clone(),
                        }));
                    }
                    let Some(waiting) = pending.waiting().cloned() else {
                        break;
                    };
                    let next = match waiting {
                        Waiting::Approval(panel) => {
                            let arguments = pending
                                .calls()
                                .get(index)
                                .map(|item| item.arguments.clone())
                                .unwrap_or(arguments);
                            let approved =
                                interactor.decide(&panel.tool, &arguments).unwrap_or(false);
                            let reason = if approved {
                                String::new()
                            } else {
                                omnicrawl_controllers::approval::user_cancelled_reason(&panel.tool)
                            };
                            if !approved {
                                // 人工拒绝的 MCP 调用落审计（与 Python 同粒度）。
                                host::record_mcp_denial(
                                    &self.registry,
                                    &panel.tool,
                                    &arguments,
                                    &reason,
                                );
                            }
                            pending.decide(
                                approved,
                                &mut context(
                                    batch_approval,
                                    &mut todos,
                                    &mut paused,
                                    facts,
                                    background,
                                ),
                            )
                        }
                        Waiting::Question(panel) => {
                            // 提问托管：有选项且决策服务可用时自动作答，不再打扰用户；
                            // 其余情形（无选项、不可用、失败）一律 fail-open 退回人工提问。
                            let custodied = self.custody_answer(&panel);
                            let answer = match custodied.as_ref() {
                                Some(answer) => answer.clone(),
                                None => interactor
                                    .answer(&panel.prompt, &panel.options, &arguments)
                                    .unwrap_or_default(),
                            };
                            // 问答是审查模型判断授权边界的最新事实，先记下来再继续推进。
                            self.review_context.record_ask_user(&panel.prompt, &answer);
                            if let Some(answer) = custodied.as_ref() {
                                // 自动作答要留痕：用户看不到面板，但要知道发生了什么。
                                on_event(HostEvent::Notice(MessagePayload {
                                    message: custody_notice(&panel.prompt, answer),
                                }));
                            }
                            pending.answer(
                                answer,
                                &mut context(
                                    batch_approval,
                                    &mut todos,
                                    &mut paused,
                                    facts,
                                    background,
                                ),
                            )
                        }
                    };
                    let Some(next) = next else {
                        break;
                    };
                    flush_settled(&pending, batch.step, &mut started, &mut finished, on_event);
                    step = next;
                }
                BatchStep::Execute(mut jobs) => {
                    // 逐调用的闸只剩审查模型：判定为 Review 的调用（网络访问 / MCP 工具调用 /
                    // 写文件 / 删除文件 / 请求扩大权限）被拒就不进执行层，直接按拒绝结果回填。
                    let mut blocked: Vec<usize> = Vec::new();
                    let mut cancelled = false;
                    for (index, call) in jobs.iter_mut() {
                        if control.is_cancelled() {
                            cancelled = true;
                            break;
                        }
                        if let Err(reason) = self.review_gate(call, facts) {
                            // 审查拒绝与人工拒绝同属「未批准」：同样落 MCP 审计。
                            host::record_mcp_denial(
                                &self.registry,
                                &call.name,
                                &call.arguments,
                                &reason,
                            );
                            pending.record_result(*index, host::denied_with_reason(&reason), None);
                            blocked.push(*index);
                            continue;
                        }
                        // 普通审查本身可能耗时：审查期间收到取消就不再排入执行。
                        if control.is_cancelled() {
                            cancelled = true;
                            break;
                        }
                    }
                    if cancelled {
                        pending.fill_cancelled();
                        blocked.extend(jobs.iter().map(|(index, _)| *index));
                    }
                    if !blocked.is_empty() {
                        jobs.retain(|(index, _)| !blocked.contains(index));
                    }
                    for (index, call) in &jobs {
                        if call.name != host::TODO_TOOL && !started[*index] {
                            started[*index] = true;
                            on_event(HostEvent::ToolStarted(ToolStartedPayload {
                                step: batch.step,
                                call: call.clone(),
                            }));
                        }
                    }
                    if !jobs.is_empty() {
                        self.run_jobs(
                            jobs,
                            &completions,
                            &sender,
                            &mut pending,
                            control,
                            batch.step,
                            &mut started,
                            &mut finished,
                            on_event,
                        );
                        if let Ok(mut running) = control.running.lock() {
                            running.clear();
                        }
                    }
                    flush_settled(&pending, batch.step, &mut started, &mut finished, on_event);
                    step = advance(
                        &mut pending,
                        batch_approval,
                        &mut todos,
                        &mut paused,
                        facts,
                        background,
                    );
                    flush_settled(&pending, batch.step, &mut started, &mut finished, on_event);
                }
            }
        }

        if !todos.is_empty() {
            on_event(HostEvent::TodoUpdate(TodoUpdatePayload {
                todos: todos_to_value(&todos),
            }));
        }
        let _ = paused;
        pending.observations(self.options.attach_vision_images)
    }

    /// 本批调用一个一线程并发执行，按每个调用自己的超时独立收口。
    #[allow(clippy::too_many_arguments)]
    fn run_jobs(
        &mut self,
        jobs: Vec<(usize, ToolCall)>,
        completions: &Receiver<JobDone>,
        sender: &Sender<JobDone>,
        pending: &mut PendingBatch,
        control: &TurnControl,
        batch_step: usize,
        started: &mut [bool],
        finished: &mut [bool],
        on_event: &mut dyn FnMut(HostEvent),
    ) {
        if jobs.is_empty() {
            return;
        }
        if control.is_cancelled() {
            pending.fill_cancelled();
            return;
        }
        let default_command_timeout = self.options.command_timeout_seconds;
        let batch_timeout = self.options.tool_timeout_seconds;
        let mut running: Vec<RunningJob> = Vec::with_capacity(jobs.len());
        for (index, call) in jobs {
            let timeout_seconds = call_timeout_seconds(
                &call.name,
                &call.arguments,
                default_command_timeout,
                batch_timeout,
            );
            let deadline = deadline_after_seconds(timeout_seconds);
            let cancel = self.registry.cancel_token().fork();
            if !call.id.is_empty() {
                if let Ok(mut tracked) = control.running.lock() {
                    tracked.push((index, call.id.clone(), cancel.clone()));
                }
            }
            running.push(RunningJob {
                index,
                timeout_seconds,
                deadline,
                cancel: cancel.clone(),
                resolved: false,
            });
            run_job(
                Arc::clone(&self.registry),
                sender.clone(),
                index,
                call,
                cancel,
            );
        }
        loop {
            if control.is_cancelled() {
                for job in &mut running {
                    if !job.resolved {
                        job.cancel.cancel();
                    }
                }
                pending.fill_cancelled();
                return;
            }
            // 超时按调用分别判定：同一批里显式长时限的 shell 不被批次超时截断，
            // 短时限与其它工具各自按自己的截止时间收口。
            let now = Instant::now();
            let mut settled = false;
            for job in running.iter_mut() {
                if job.resolved {
                    continue;
                }
                if pending.has_result(job.index) {
                    job.resolved = true;
                    continue;
                }
                let call = &pending.calls()[job.index];
                if job.cancel.is_cancelled() {
                    job.resolved = true;
                    let result = crate::tools::tool_interrupted_result(&call.name);
                    pending.record_result(job.index, result, None);
                    settled = true;
                    continue;
                }
                if job.deadline.is_some_and(|deadline| now >= deadline) {
                    control.remove_tool(job.index);
                    job.resolved = true;
                    // 先取消对应调用令牌：shell 进程树会立即被回收，不等后台线程自然结束。
                    job.cancel.cancel();
                    if pending
                        .fill_timeout_for(job.index, job.timeout_seconds)
                        .is_some()
                    {
                        settled = true;
                        diagnostics::warn(format!(
                            "[host] 工具调用 #{} 执行超过 {} 秒仍未完成，已按超时回收等待。",
                            job.index, job.timeout_seconds
                        ));
                    }
                }
            }
            if settled {
                flush_settled(pending, batch_step, started, finished, on_event);
            }
            if pending.is_ready() {
                return;
            }
            match completions.recv_timeout(POLL_INTERVAL) {
                Ok(done) => {
                    // 超时/中断先回填的槽位不允许被迟到回执覆盖。
                    if pending.has_result(done.index) {
                        continue;
                    }
                    if let Some(job) = running.iter_mut().find(|job| job.index == done.index) {
                        if job.resolved {
                            continue;
                        }
                        let call = &pending.calls()[done.index];
                        control.remove_tool(job.index);
                        if job.cancel.is_cancelled() {
                            let result = crate::tools::tool_interrupted_result(&call.name);
                            pending.record_result(done.index, result, None);
                            job.resolved = true;
                            flush_settled(pending, batch_step, started, finished, on_event);
                            continue;
                        }
                        job.resolved = true;
                    }
                    // 顾问答复是提问托管判断「该选哪一项」的上下文，整批回填前先记下来。
                    if done.tool == crate::tools::advisor::ADVISOR_TOOL_NAME && done.result.ok {
                        self.custody_context
                            .advisor_replies
                            .push(done.result.output.clone());
                    }
                    pending.record_result(done.index, done.result, done.vision);
                    flush_settled(pending, batch_step, started, finished, on_event);
                    if pending.is_ready() {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// 提问托管：有选项的提问交给决策模型选一项，返回选中的答案。
    ///
    /// `None` 表示本次不托管（开关关、没有选项、不可用，或决策服务这一趟失败），
    /// 调用方要退回人工提问——托管的目的是省一次人工往返，不值当替用户瞎猜。
    fn custody_answer(&mut self, panel: &crate::host::QuestionPanel) -> Option<String> {
        if panel.options.is_empty() {
            return None;
        }
        // 待决提问的正文就是这个面板的问题：托管请求的 `state.question` 取它。
        self.custody_context.question = panel.prompt.clone();
        let custody = self.options.custody.as_ref()?;
        let index = chosen_option(custody, &self.custody_context, &panel.options)?;
        panel.options.get(index).cloned()
    }

    /// 审查闸：`review` 模式下判定为 Review 的调用交给审查模型（[`crate::review`]）。
    ///
    /// 返回 `Err(reason)` 表示拒绝，`reason` 是可直接展示的文案（审查模型不可用、请求
    /// 失败、响应无法解析都算拒绝，fail-closed）；其余情形是空操作。
    fn review_gate(
        &self,
        call: &ToolCall,
        facts: Option<&dyn host::ToolFacts>,
    ) -> Result<(), String> {
        if self.options.approval != ApprovalMode::Review {
            return Ok(());
        }
        let (description, schema) = facts
            .and_then(|facts| facts.facts(&call.name))
            .unwrap_or_default();
        let is_mcp_tool = facts.map_or_else(
            || self.registry.is_mcp_tool(&call.name),
            |facts| facts.is_mcp_tool(&call.name),
        );
        if !needs_review(
            self.options.approval,
            &call.name,
            &description,
            &schema,
            &call.arguments,
            is_mcp_tool,
        ) {
            return Ok(());
        }
        let Some(review) = self.options.review.as_ref() else {
            return Err(
                omnicrawl_controllers::approval::review_request_failed_reason(
                    "审查模型不可用：宿主未装配审查运行期。",
                ),
            );
        };
        let workspace_root = self.registry.paths().root().to_string_lossy();
        let mut context = self.review_context.clone();
        context.load_workspace(&self.registry);
        review_tool_call(
            review,
            &ReviewRequest {
                tool_name: &call.name,
                description: &description,
                arguments: &call.arguments,
                workspace_root: &workspace_root,
                context: &context,
            },
        )
    }
}

/// 把「刚定调」的调用补成工具生命周期事件：清单工具、被拒的调用与已作答的提问
/// 都在这里出现，时机与 Python 侧的 `on_tool_start` / `on_tool_result` 一致。
fn flush_settled(
    pending: &PendingBatch,
    batch_step: usize,
    started: &mut [bool],
    finished: &mut [bool],
    on_event: &mut dyn FnMut(HostEvent),
) {
    for (index, call) in pending.calls().iter().enumerate() {
        let Some(result) = pending.results().get(index).and_then(Option::as_ref) else {
            continue;
        };
        if !started.get(index).copied().unwrap_or(true) && call.name != host::TODO_TOOL {
            started[index] = true;
            on_event(HostEvent::ToolStarted(ToolStartedPayload {
                step: batch_step,
                call: call.clone(),
            }));
        }
        if finished.get(index).copied().unwrap_or(true) {
            continue;
        }
        finished[index] = true;
        // 清单工具成功时清单已由 `todo.update` 承载，不产生工具卡；失败仍要可见。
        if call.name == host::TODO_TOOL && result.ok {
            continue;
        }
        on_event(HostEvent::ToolFinished(ToolEventPayload {
            call: call.clone(),
            result: result.clone(),
        }));
    }
}

/// 定调一步：自持工具就地办、敏感工具返回等待、其余攒成执行批。
fn advance(
    pending: &mut PendingBatch,
    approval: ApprovalMode,
    todos: &mut Vec<TodoItem>,
    paused: &mut bool,
    tools: Option<&dyn host::ToolFacts>,
    background: bool,
) -> BatchStep {
    pending.advance(&mut context(approval, todos, paused, tools, background))
}

fn context<'a>(
    approval: ApprovalMode,
    todos: &'a mut Vec<TodoItem>,
    paused: &'a mut bool,
    tools: Option<&'a dyn host::ToolFacts>,
    background: bool,
) -> BatchContext<'a> {
    BatchContext {
        approval,
        todos,
        paused,
        tools,
        // 内核侧的无人值守/连接器回合没有「不再过问」的界面：豁免集合只由 TUI 持有。
        skip_approval: None,
        background,
    }
}

/// 一次并发执行中的单个调用：各自计时、各自持有取消令牌。
struct RunningJob {
    index: usize,
    timeout_seconds: i64,
    deadline: Option<Instant>,
    cancel: crate::tools::command::CancelToken,
    resolved: bool,
}

/// 一个调用一条线程：执行体的 panic 必须转成失败观察，否则整批永远凑不齐。
fn run_job(
    registry: Arc<ToolRegistry>,
    sender: Sender<JobDone>,
    index: usize,
    call: ToolCall,
    cancel: crate::tools::command::CancelToken,
) {
    thread::spawn(move || {
        let tool_name = call.name.clone();
        // 开始前已被取消（取消/超时抢先一步）：仍要回一条结果，否则批次永远等不齐
        // 这个槽位。
        if cancel.is_cancelled() {
            let _ = sender.send(JobDone {
                index,
                tool: tool_name.clone(),
                result: crate::tools::tool_interrupted_result(&tool_name),
                vision: None,
            });
            return;
        }
        let executed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            registry.execute_with_vision_cancel(&call, &cancel)
        }));
        let (result, vision) = match executed {
            Ok(Some(execution)) => {
                let vision = if execution.images.is_empty() {
                    None
                } else {
                    Some(VisionPayload {
                        prompt: execution.vision_prompt,
                        images: execution.images,
                    })
                };
                (execution.result, vision)
            }
            Ok(None) => (host::unavailable_result(&tool_name), None),
            Err(_) => (host::panicked_result(&tool_name), None),
        };
        let _ = sender.send(JobDone {
            index,
            tool: tool_name,
            result,
            vision,
        });
    });
}

/// 自动作答的可见提示：用户看不到提问面板，这条提示要交代「问了什么、选了什么」。
pub fn custody_notice(question: &str, answer: &str) -> String {
    format!(
        "提问已由决策模型自动作答：{question} → {answer}",
        question = question.trim(),
        answer = answer.trim()
    )
}

fn todos_to_value(todos: &[TodoItem]) -> Value {
    json!(todos
        .iter()
        .map(|item| json!({
            "id": item.id,
            "step": item.step,
            "completed": item.completed,
        }))
        .collect::<Vec<Value>>())
}

/// 无人值守的交互：握手期（还没进回合）用不到人工决策，一律拒绝。
struct Unattended;

impl Interactor for Unattended {
    fn decide(&mut self, _tool: &str, _arguments: &Map<String, Value>) -> Option<bool> {
        None
    }

    fn answer(
        &mut self,
        _prompt: &str,
        _options: &[String],
        _arguments: &Map<String, Value>,
    ) -> Option<String> {
        None
    }
}
