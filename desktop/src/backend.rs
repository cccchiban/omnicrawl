//! 宿主后端：把 `omnicrawl_api::AgentService` 放在工作线程上，界面线程只收发消息。
//!
//! 这是整个桌面端唯一需要「适配」的地方：`AgentService` 是项目里已经给 HTTP / 连接器
//! 用的那套编排（同一张工具表、同一份提示词装配、同一套审批与提问），接口是
//! `start_run` / `events_after` / `decide_confirmation` / `decide_question`，会话、运行期
//! 设置、子代理与监控也都有现成方法。界面只消费它的结果，因此不需要照搬 TUI 的状态机。

use std::collections::BTreeMap;
use std::io::BufReader;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cpui::Waker;
use omnicrawl_api::service::{options_from_process, resolve_kernel_program, KernelLaunch};
use omnicrawl_api::AgentService;
use omnicrawl_host::kernel::KernelClient;
use omnicrawl_ipc::bridge::TurnImageAttachment;
use omnicrawl_config::core::runtime::ConfigEnvironment;
use serde_json::Value;

use crate::configview::{sections_from_json, ConfigSection};
use crate::entityview::Pane as EntityPane;

/// 事件轮询间隔：与 API 服务的事件泵同量级，肉眼看不出延迟，也不空转 CPU。
const POLL: Duration = Duration::from_millis(80);

/// 主线程 → 后端。
pub enum Command {
    /// 提交一条用户消息。
    /// 文本 + 随消息走的图片（视觉通道）。
    Submit(String, Vec<TurnImageAttachment>),
    /// 取消当前回合。
    Cancel,
    /// 审批决议。
    Confirm {
        run_id: String,
        confirmation_id: String,
        approved: bool,
    },
    /// 回答提问。
    Answer {
        run_id: String,
        question_id: String,
        answer: String,
    },
    /// 回答沙盒内的网络连接审批。
    AnswerNet { id: u64, approved: bool },
    /// 登记重绘唤醒器（每帧更新一次，界面重建后仍然有效）。
    Waker(Waker),
    /// 拉会话列表。
    ListSessions,
    /// 新建会话（空 id 就是新建，与 `POST /sessions` 同一条路径）。
    NewSession,
    /// 切到指定会话。
    SwitchSession(String),
    /// 重命名当前会话。
    Rename(String),
    /// 压缩当前上下文。
    Compact,
    /// 回退上一轮。
    Undo,
    /// 归档当前会话。
    Archive,
    /// 切换审批模式（auto / manual / review）。
    SetApproval(String),
    /// 设置推理强度（low / medium / high）。
    SetEffort(String),
    /// 拉运行期设置与子代理、后台任务。
    LoadSettings,
    LoadTasks,
    /// 取消一个子代理任务。
    CancelTask(String),
    /// 删除一个会话（界面上要连按两次）。
    DeleteSession(String),
    /// 设置页的其它几栏：模型目录、MCP 状态、Skills、项目、诊断。
    LoadModels,
    LoadMcp,
    LoadSkills,
    LoadProjects,
    LoadDiagnostics,
    /// 清理记忆（返回被清理的条目说明）。
    CleanMemory,
    /// 切换到指定工作区（`switch_session` 带新根，内核会重起）。
    SwitchWorkspace(String),
    /// 切换模型。
    SwitchModel(String),
    /// 设置页「工具」栏：读开关表。
    LoadToolSwitches,
    /// 翻一个工具开关。
    SetToolSwitch { name: String, enabled: bool },
    /// 提示词附加段：读 / 写。
    LoadPromptAppend,
    SetPromptAppend(String),
    /// 进入 / 退出计划模式（`plan` / `solve` / `programming`）。
    EnterMode(String),
    ExitMode,
    /// 配置栏：读全部配置段。
    LoadConfig,
    /// 配置栏：写回一个叶子（值统一走字符串，后端按现值定类型）。
    SetConfig {
        section: String,
        key: String,
        value: String,
    },
    /// 结构化清单：读一份（模型库 / 渠道 / 向量 / 重排序 / 决策 / TTS）。
    LoadEntity(String),
    /// 结构化清单：写一条（`original` 为空就是新增）。
    SaveEntity {
        collection: String,
        original: Option<String>,
        values: Vec<(String, String)>,
    },
    /// 结构化清单：删一条。
    DeleteEntity { collection: String, key: String },
    /// 结构化清单：把某一条设成当前。
    ActivateEntity { collection: String, key: String },
    /// 沙盒状态一行字（`/sandbox` 用它说明「配置说想要什么、本机真能做到什么」）。
    LoadSandbox,
    /// `/review [范围]`：派生评审子代理，报告进对话流。
    Review(String),
    /// 自检用：只跑评审前置检查，不真起评审（真跑会调用模型并有费用）。
    ProbeReview,
    /// 启动期外部服务：决策接口、抓取接口、OneJev 自部署（幂等，已在跑就复用）。
    BootServices,
    /// 下载当前配置那一档的 OneJev 权重（分钟级，放后台线程）。
    FetchModel,
    /// 退出：收尾隔离工作区并按策略清理。
    Shutdown,
}

/// 会话列表里的一行。
pub struct SessionRow {
    pub id: String,
    pub title: String,
    pub updated: String,
    pub messages: u64,
    /// 工作区路径：列表里暂时不画，留着以后按工作区分组。
    #[allow(dead_code)]
    pub workspace: String,
    pub current: bool,
}

/// 子代理 / 后台任务的一行。
pub struct TaskRow {
    pub id: String,
    pub title: String,
    pub state: String,
    pub detail: String,
    pub cancellable: bool,
}

/// 历史消息（切换会话时回放）。
pub enum HistoryItem {
    User(String),
    Assistant(String),
    Tool {
        id: String,
        name: String,
        ok: bool,
        output: String,
    },
}

/// 后端 → 主线程。
pub enum Update {
    /// 内核握手与工具表就绪。
    Ready { model: String, workspace: String },
    /// 启动失败或运行失败（文案来自服务端，已脱敏）。
    Failed(String),
    /// 非致命的提示（命令结果等）。
    Notice(String),
    /// 回合受理。
    Started { run_id: String, session_id: String },
    /// 一条公开事件（事件名与 `docs/API.md` 的 SSE 清单一致）。
    Event { name: String, data: Value },
    /// 回合进入终态。
    Finished { run_id: String },
    /// 会话列表。
    Sessions {
        rows: Vec<SessionRow>,
        current: String,
    },
    /// 切换会话后的历史。
    History(Vec<HistoryItem>),
    /// 运行期设置。
    Settings {
        approval: String,
        effort: String,
        model: String,
        snapshot: String,
    },
    /// 子代理与后台任务。
    Tasks(Vec<TaskRow>),
    /// 当前会话换了名字。
    Renamed(String),
    /// 模型目录（设置页）。
    Models(Vec<(String, String, String)>),
    /// MCP 状态文本。
    Mcp(String),
    /// Skills 列表。
    Skills(Vec<(String, String)>),
    /// 项目（工作区）列表：(名字, 路径, 是否当前)。
    Projects(Vec<(String, String, bool)>),
    /// 会话诊断文本。
    Diagnostics(String),
    /// `[tools]` 开关表（名称, 是否启用，按名称排序）。
    ToolSwitches(Vec<(String, bool)>),
    /// 提示词附加段。
    PromptAppend(String),
    /// 计划模式当前值（空串表示没进模式）。
    Mode(String),
    /// 沙盒网络审批的待决请求：(编号, 目标, 剩余秒数)；`None` 表示没有待决。
    NetApproval(Option<(u64, String, u64)>),
    /// `config.toml` 的段快照（设置页配置栏）。
    Config(Vec<ConfigSection>),
    /// 一份结构化清单（读成功 / 写成功之后回推最新内容）。
    Entity(EntityPane),
    /// 结构化清单写失败：文案给人看，界面把表单留着好改。
    EntityFailed(String),
    /// 沙盒状态说明（配置意图 + 本机实际能力）。
    SandboxNote(String),
    /// 自检输出：评审前置检查的结论。
    ReviewProbe(String),
    /// 启动期外部服务的结果：逐条日志 + 自部署现状一行。
    Boot { lines: Vec<String>, onejev: String },
    /// OneJev 权重下载进度：比例（总量未知时为 None）+ 一行文案。
    ModelProgress { ratio: Option<f32>, text: String },
    /// 下载收场：`ok` 假时 `text` 是失败原因。
    ModelDone { ok: bool, text: String },
}

/// 后端句柄：工作线程的生命周期跟着它走。
pub struct Backend {
    commands: Sender<Command>,
    updates: Receiver<Update>,
    thread: Option<JoinHandle<()>>,
}

impl Backend {
    pub fn start() -> Backend {
        Self::start_with(SessionHome::User)
    }

    /// 自检专用：会话落在系统临时目录，不往用户的会话列表里塞空会话。
    ///
    /// `--probe` / `--kernel-selftest` 每跑一次都会建会话（内核必须真的开一个会话才算握手成功），
    /// 用用户目录意味着跑几次自检就多几条「（未命名会话）」。自检不关心会话存在哪，换到临时目录
    /// 并且每次先清空。
    pub fn start_ephemeral() -> Backend {
        Self::start_with(SessionHome::Temp)
    }

    fn start_with(home: SessionHome) -> Backend {
        let (commands, command_rx) = channel();
        let (update_tx, updates) = channel();
        let thread = thread::Builder::new()
            .name("omnicrawl-desktop-backend".into())
            .spawn(move || worker(update_tx, command_rx, home))
            .ok();
        Backend {
            commands,
            updates,
            thread,
        }
    }

    pub fn send(&self, command: Command) {
        // 线程已经退出时 send 失败：界面继续跑，只是不再有响应。
        let _ = self.commands.send(command);
    }

    /// 取走这一帧之前到达的全部更新。
    pub fn drain(&self) -> Vec<Update> {
        self.updates.try_iter().collect()
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        // 不 join：内核子进程的收尾由工作线程自己完成，界面关窗不应该被它阻塞。
        let _ = self.thread.take();
    }
}

/// 一次在途的权重下载：句柄给界面取进度，槽位接线程最后的结论。
struct ModelFetch {
    progress: omnicrawl_onejev::ProgressHandle,
    result: Arc<std::sync::Mutex<Option<Result<String, String>>>>,
    last_ratio: Option<f32>,
    last_text: String,
}

/// 会话落在哪：用户目录（正常启动）还是系统临时目录（自检）。
#[derive(Clone, Copy)]
enum SessionHome {
    User,
    Temp,
}

/// 工作线程：起服务、跑一轮命令、把事件推回界面。
fn worker(updates: Sender<Update>, commands: Receiver<Command>, home: SessionHome) {
    /// 推一条更新，并把「本轮有变化」的标记置上（标记按参数传，避免宏卫生问题）。
    macro_rules! push {
        ($flag:ident, $update:expr) => {
            if updates.send($update).is_ok() {
                $flag = true;
            }
        };
    }

    let environment = ConfigEnvironment::from_process();
    let mut options = match options_from_process(&environment) {
        Ok(options) => options,
        Err(detail) => {
            let _ = updates.send(Update::Failed(detail));
            return;
        }
    };
    let program = resolve_kernel_program(&environment, None);
    // 内核没在 PATH 里、但和桌面程序放在同一目录时就用它：免去用户改 PATH。
    let program = sibling_kernel(&program).unwrap_or(program);
    // 桌面端是嵌入方：推理增量与工具流式三段要逐条拿到，否则思考区与「参数还在流里」的
    // 卡片都没有数据来源。HTTP 服务端不开这个开关，网络侧事件契约不受影响。
    options.stream_partials = true;
    // 自检：会话换到临时目录，每次先清空，免得用户会话列表里多出一堆空会话。
    if let SessionHome::Temp = home {
        let root = std::env::temp_dir().join("omnicrawl-desktop-selftest");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        options.session_root = Some(root);
    }
    let model = options.model.model.clone();
    let workspace = options.workspace_root.display().to_string();
    // 内核默认就在本进程里跑（见 `embedded_kernel`）；`OMNICRAWL_KERNEL` 只留给排障。
    let service = match kernel_source(&environment, &program) {
        KernelSource::Embedded => {
            options.kernel_launch = Some(embedded_kernel());
            AgentService::spawn_embedded(options)
        }
        KernelSource::Process(program) => {
            options.kernel_program = Some(program.clone());
            AgentService::spawn(options, &program)
        }
    };
    let service = match service {
        Ok(service) => Arc::new(service),
        Err(detail) => {
            let _ = updates.send(Update::Failed(detail));
            return;
        }
    };
    service.start_event_pump();
    // 沙盒网络审批：桌面端接管之后，代理线程的「要不要放行」才会来问界面；
    // 没有界面接管时宿主按拒绝处理，不会把命令拖住一个超时。
    let net_station = service.net_approvals();
    if let Some(station) = net_station.as_ref() {
        station.set_interactive(true);
    }
    let _ = updates.send(Update::Ready { model, workspace });

    let mut waker: Option<Waker> = None;
    // 当前在途回合：run_id 与事件游标。
    let mut active: Option<(String, u64)> = None;
    // 本轮是否推出过更新：空闲时一帧都不画，只有真变化才唤醒界面。
    let mut dirty = false;
    // 上一轮看到的网络审批（用于去重，避免每秒都因为倒计时而重画）。
    let mut net_seen: Option<(u64, String, u64)> = None;
    // 在途的权重下载：有就每轮取一次进度，变了才推。
    let mut model_fetch: Option<ModelFetch> = None;

    loop {
        match commands.recv_timeout(POLL) {
            Ok(Command::Waker(next)) => waker = Some(next),
            Ok(Command::Submit(text, images)) => match service.start_run_with_images(&text, images) {
                Ok(record) => {
                    push!(
                        dirty,
                        Update::Started {
                            run_id: record.run_id.clone(),
                            session_id: record.session_id.clone(),
                        }
                    );
                    active = Some((record.run_id, 0));
                }
                Err(error) => push!(dirty, Update::Failed(error.message)),
            },
            Ok(Command::Cancel) => {
                if let Some((run_id, _)) = &active {
                    let _ = service.cancel_run(run_id);
                }
            }
            Ok(Command::Confirm {
                run_id,
                confirmation_id,
                approved,
            }) => {
                // 决议失败（重复、过期）不该打断界面：服务端已经广播了状态变化。
                let _ = service.decide_confirmation(&run_id, &confirmation_id, approved);
            }
            Ok(Command::Answer {
                run_id,
                question_id,
                answer,
            }) => {
                let _ = service.decide_question(&run_id, &question_id, &answer);
            }
            Ok(Command::ListSessions) => push!(dirty, sessions_update(&service)),
            Ok(Command::NewSession) => match service.switch_session("", None) {
                Ok(id) => {
                    push!(dirty, Update::Notice(format!("已新建会话 {id}")));
                    push!(dirty, Update::History(Vec::new()));
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::SwitchSession(id)) => match service.switch_session(&id, None) {
                Ok(switched) => {
                    let history = replay(&service, &switched);
                    push!(dirty, Update::Notice(format!("已切换到会话 {switched}")));
                    push!(dirty, Update::History(history));
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::Rename(title)) => match service.rename_current_session(&title) {
                Ok(entry) => push!(dirty, Update::Renamed(entry.title)),
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::Compact) => match service.compact_current_session() {
                Ok(_) => push!(dirty, Update::Notice("上下文已压缩。".to_string())),
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::Undo) => match service.undo_current_session() {
                Ok(_) => {
                    let id = service.current_session_id();
                    let history = replay(&service, &id);
                    push!(dirty, Update::Notice("已回退上一轮。".to_string()));
                    push!(dirty, Update::History(history));
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::Archive) => match service.archive_current_session() {
                Ok(entry) => {
                    push!(dirty, Update::Notice(format!("已归档 {}。", entry.title)));
                    push!(dirty, Update::History(Vec::new()));
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::SetApproval(mode)) => {
                match omnicrawl_host::approval::ApprovalMode::from_config(&mode) {
                    Some(parsed) => match service.set_runtime_approval_mode(parsed) {
                        Ok(()) => push!(dirty, Update::Notice(format!("审批模式已切到 {mode}。"))),
                        Err(error) => push!(dirty, Update::Notice(error.message)),
                    },
                    None => push!(dirty, Update::Notice(format!("未知审批模式 {mode}。"))),
                }
            }
            Ok(Command::SetEffort(level)) => match service.apply_reasoning_effort(&level) {
                Ok(()) => push!(dirty, Update::Notice(format!("推理强度已设为 {level}。"))),
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::LoadSettings) => {
                let snapshot = service.runtime_snapshot();
                push!(
                    dirty,
                    Update::Settings {
                        approval: service.approval_mode(),
                        effort: service.reasoning_effort(),
                        model: service.current_model(),
                        snapshot: serde_json::to_string_pretty(&snapshot).unwrap_or_default(),
                    }
                );
            }
            Ok(Command::LoadTasks) => {
                let mut rows: Vec<TaskRow> = Vec::new();
                if let Ok(tasks) = service.list_subagent_tasks() {
                    for task in tasks {
                        rows.push(task_row(&task, true));
                    }
                }
                if let Ok(monitors) = service.list_monitors() {
                    for monitor in monitors {
                        rows.push(task_row(&monitor, false));
                    }
                }
                push!(dirty, Update::Tasks(rows));
            }
            Ok(Command::CancelTask(id)) => {
                let _ = service.cancel_subagent_task(&id);
                push!(dirty, Update::Notice(format!("已请求取消 {id}。")));
            }
            Ok(Command::DeleteSession(id)) => match service.delete_session(&id) {
                Ok(()) => {
                    push!(dirty, Update::Notice(format!("已删除会话 {id}。")));
                    push!(dirty, sessions_update(&service));
                    push!(dirty, Update::History(Vec::new()));
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::LoadModels) => {
                push!(dirty, Update::Models(model_rows(&service)));
            }
            Ok(Command::LoadMcp) => push!(dirty, Update::Mcp(service.mcp_status())),
            Ok(Command::LoadSkills) => {
                let rows = service
                    .skills()
                    .into_iter()
                    .map(|item| {
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("未命名")
                            .to_string();
                        let detail = item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        (name, detail)
                    })
                    .collect();
                push!(dirty, Update::Skills(rows));
            }
            Ok(Command::LoadProjects) => {
                push!(dirty, Update::Projects(project_rows(&service)));
            }
            Ok(Command::LoadDiagnostics) => {
                let id = service.current_session_id();
                match service.session_diagnostics(Some(&id)) {
                    Ok(value) => push!(
                        dirty,
                        Update::Diagnostics(
                            serde_json::to_string_pretty(&value).unwrap_or_default()
                        )
                    ),
                    Err(error) => push!(dirty, Update::Notice(error.message)),
                }
            }
            Ok(Command::CleanMemory) => match service.clean_memory() {
                Ok(lines) => {
                    let detail = if lines.is_empty() {
                        "没有需要清理的记忆条目。".to_string()
                    } else {
                        format!("已清理 {} 条记忆：{}", lines.len(), lines.join("；"))
                    };
                    push!(dirty, Update::Notice(detail));
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::SwitchWorkspace(path)) => {
                // 会话不绑工作区：切根之后仍然是同一条会话，因此沿用当前 session_id。
                let id = service.current_session_id();
                match service.switch_session(&id, Some(std::path::Path::new(&path))) {
                    Ok(switched) => {
                        let history = replay(&service, &switched);
                        push!(
                            dirty,
                            Update::Notice(format!(
                                "已切换到工作区 {path}（内核已按新根重起）"
                            ))
                        );
                        push!(dirty, Update::Projects(project_rows(&service)));
                        push!(dirty, Update::History(history));
                        push!(
                            dirty,
                            Update::Ready {
                                model: service.current_model(),
                                workspace: service.workspace_root().display().to_string(),
                            }
                        );
                    }
                    Err(error) => push!(dirty, Update::Notice(error.message)),
                }
            }
            Ok(Command::SwitchModel(id)) => match service.switch_model(&id) {
                Ok(model) => {
                    push!(dirty, Update::Notice(format!("已切换模型：{model}")));
                    push!(dirty, Update::Models(model_rows(&service)));
                    push!(
                        dirty,
                        Update::Ready {
                            model,
                            workspace: service.workspace_root().display().to_string(),
                        }
                    );
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::LoadToolSwitches) => match service.tool_switches() {
                Ok(switches) => push!(
                    dirty,
                    Update::ToolSwitches(switches.into_iter().collect())
                ),
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::SetToolSwitch { name, enabled }) => {
                match service.set_tool_switch(&name, enabled) {
                    Ok(switches) => {
                        let state = if enabled { "开启" } else { "关闭" };
                        push!(
                            dirty,
                            Update::Notice(format!("已{state}工具 {name}，工具表已重建"))
                        );
                        push!(
                            dirty,
                            Update::ToolSwitches(switches.into_iter().collect())
                        );
                    }
                    Err(error) => push!(dirty, Update::Notice(error.message)),
                }
            }
            Ok(Command::LoadPromptAppend) => {
                push!(dirty, Update::PromptAppend(service.prompt_append()))
            }
            Ok(Command::SetPromptAppend(text)) => match service.set_prompt_append(&text) {
                Ok(()) => {
                    push!(dirty, Update::Notice("提示词附加段已保存。".to_string()));
                    push!(dirty, Update::PromptAppend(service.prompt_append()));
                }
                Err(detail) => push!(dirty, Update::Notice(detail)),
            },
            Ok(Command::EnterMode(mode)) => match service.activate_mode(&mode) {
                Ok(active) => {
                    push!(dirty, Update::Notice(format!("已进入 {active} 模式")));
                    push!(dirty, Update::Mode(service.active_mode()));
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::ExitMode) => match service.deactivate_mode() {
                Ok(previous) => {
                    push!(dirty, Update::Notice(format!("已退出 {previous} 模式")));
                    push!(dirty, Update::Mode(service.active_mode()));
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::AnswerNet { id, approved }) => {
                if let Some(station) = net_station.as_ref() {
                    station.answer(id, approved);
                }
            }
            Ok(Command::LoadConfig) => push!(dirty, Update::Config(config_sections(&service))),
            Ok(Command::SetConfig {
                section,
                key,
                value,
            }) => {
                // 统一按字符串送进来，类型由后端对着现值判定：这样界面不必知道
                // 「这一格是整数还是浮点」。
                if section == "sandbox" {
                    // 沙盒改动只写盘：是否真能隔离由宿主下次起命令时决定，不必现在重启内核。
                }
                match service.set_setting_leaf(&section, &key, Value::String(value)) {
                    Ok(_) => {
                        push!(dirty, Update::Notice(format!("已写入 {section}.{key}。")));
                        push!(dirty, Update::Config(config_sections(&service)));
                        if section == "tools" {
                            if let Ok(switches) = service.tool_switches() {
                                push!(
                                    dirty,
                                    Update::ToolSwitches(switches.into_iter().collect())
                                );
                            }
                        }
                    }
                    Err(error) => push!(dirty, Update::Notice(error.message)),
                }
            }
            Ok(Command::LoadSandbox) => {
                match service.sandbox_status() {
                    Ok(note) => push!(dirty, Update::SandboxNote(note)),
                    Err(error) => push!(dirty, Update::SandboxNote(error.message)),
                }
            }
            Ok(Command::LoadEntity(collection)) => match service.entity_view(&collection) {
                Ok(value) => match EntityPane::from_json(&value) {
                    Some(pane) => push!(dirty, Update::Entity(pane)),
                    None => push!(
                        dirty,
                        Update::EntityFailed(format!("清单 {collection} 的载荷读不懂。"))
                    ),
                },
                Err(error) => push!(dirty, Update::EntityFailed(error.message)),
            },
            Ok(Command::SaveEntity {
                collection,
                original,
                values,
            }) => {
                let fields: BTreeMap<String, String> = values.into_iter().collect();
                match service.save_entity(&collection, original.as_deref(), fields) {
                    Ok(value) => match EntityPane::from_json(&value) {
                        Some(pane) => push!(dirty, Update::Entity(pane)),
                        None => push!(
                            dirty,
                            Update::EntityFailed(format!("清单 {collection} 的载荷读不懂。"))
                        ),
                    },
                    Err(error) => push!(dirty, Update::EntityFailed(error.message)),
                }
            }
            Ok(Command::DeleteEntity { collection, key }) => {
                match service.delete_entity(&collection, &key) {
                    Ok(value) => match EntityPane::from_json(&value) {
                        Some(pane) => push!(dirty, Update::Entity(pane)),
                        None => push!(
                            dirty,
                            Update::EntityFailed(format!("清单 {collection} 的载荷读不懂。"))
                        ),
                    },
                    Err(error) => push!(dirty, Update::EntityFailed(error.message)),
                }
            }
            Ok(Command::ActivateEntity { collection, key }) => {
                match service.activate_entity(&collection, &key) {
                    Ok(value) => match EntityPane::from_json(&value) {
                        Some(pane) => push!(dirty, Update::Entity(pane)),
                        None => push!(
                            dirty,
                            Update::EntityFailed(format!("清单 {collection} 的载荷读不懂。"))
                        ),
                    },
                    Err(error) => push!(dirty, Update::EntityFailed(error.message)),
                }
            }
            Ok(Command::ProbeReview) => {
                let verdict = match service.review_precheck("") {
                    None => "评审前置检查：通过（工作区有未提交改动）".to_string(),
                    Some(reason) => format!("评审前置检查：{reason}"),
                };
                push!(dirty, Update::ReviewProbe(verdict));
            }
            Ok(Command::BootServices) => {
                // 三条外部服务都幂等：已在跑就复用，不会起第二份进程。
                let lines = service
                    .autostart_services()
                    .into_iter()
                    .map(|line| line.text())
                    .collect::<Vec<_>>();
                let onejev = service.onejev_status();
                push!(dirty, Update::Boot { lines, onejev });
            }
            Ok(Command::FetchModel) => {
                if model_fetch.is_some() {
                    push!(dirty, Update::Notice("已经在下载权重了，等这一轮跑完。".to_string()));
                } else {
                    // 下载放在自己的线程里：权重是分钟级，后端循环不能陪着等。
                    let progress = omnicrawl_onejev::ProgressHandle::new();
                    let slot: Arc<std::sync::Mutex<Option<Result<String, String>>>> =
                        Arc::new(std::sync::Mutex::new(None));
                    let worker_slot = Arc::clone(&slot);
                    let worker_progress = progress.clone();
                    let worker_service = Arc::clone(&service);
                    std::thread::spawn(move || {
                        let outcome = worker_service.download_onejev_model(&worker_progress);
                        if let Ok(mut guard) = worker_slot.lock() {
                            *guard = Some(outcome);
                        }
                    });
                    model_fetch = Some(ModelFetch {
                        progress,
                        result: slot,
                        last_ratio: Some(0.0),
                        last_text: String::new(),
                    });
                    push!(
                        dirty,
                        Update::ModelProgress {
                            ratio: Some(0.0),
                            text: "开始下载 OneJev 权重…".to_string(),
                        }
                    );
                }
            }
            Ok(Command::Review(scope)) => {
                // 前置检查先问一次：不满足时说人话，别起一个必然失败的后台回合。
                if let Some(reason) = service.review_precheck(&scope) {
                    push!(dirty, Update::Notice(reason));
                } else {
                    match service.start_review(&scope) {
                        Ok(record) => {
                            push!(
                                dirty,
                                Update::Started {
                                    run_id: record.run_id.clone(),
                                    session_id: record.session_id.clone(),
                                }
                            );
                            active = Some((record.run_id, 0));
                        }
                        Err(error) => push!(dirty, Update::Notice(error.message)),
                    }
                }
            }
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }

        if let Some((run_id, cursor)) = active.as_mut() {
            let mut done = false;
            if let Ok(events) = service.events_after(run_id, *cursor) {
                for event in events {
                    *cursor = event.id;
                    done |= matches!(
                        event.event.as_str(),
                        "run.completed" | "run.cancelled" | "run.failed"
                    );
                    push!(
                        dirty,
                        Update::Event {
                            name: event.event,
                            data: event.data,
                        }
                    );
                }
            }
            if done {
                push!(
                    dirty,
                    Update::Finished {
                        run_id: run_id.clone(),
                    }
                );
                active = None;
            }
        }

        // 网络审批：轮询队列第一条。变了才推（剩余秒数算在内，面板上的倒计时才会走）。
        if let Some(station) = net_station.as_ref() {
            let now = std::time::Instant::now();
            let next = station
                .pending()
                .into_iter()
                .next()
                .filter(|pending| pending.remaining_seconds(now) > 0)
                .map(|pending| {
                    (
                        pending.id,
                        pending.target(),
                        pending.remaining_seconds(now),
                    )
                });
            if next != net_seen {
                net_seen = next.clone();
                push!(dirty, Update::NetApproval(next));
            }
        }

        // 权重下载：每轮取一次快照，比例或文案变了才推（托盘进度环就靠这条）。
        let mut finished: Option<Result<String, String>> = None;
        if let Some(fetch) = model_fetch.as_mut() {
            let snapshot = fetch.progress.snapshot();
            let ratio = snapshot.ratio().map(|ratio| ratio as f32);
            let detail = snapshot.detail();
            let text = if snapshot.stage.is_empty() {
                "正在下载 OneJev 权重…".to_string()
            } else if detail.is_empty() {
                snapshot.stage.clone()
            } else {
                format!("{} · {}", snapshot.stage, detail)
            };
            if ratio != fetch.last_ratio || text != fetch.last_text {
                fetch.last_ratio = ratio;
                fetch.last_text = text.clone();
                push!(dirty, Update::ModelProgress { ratio, text });
            }
            finished = fetch
                .result
                .lock()
                .ok()
                .and_then(|guard| guard.clone());
        }
        if let Some(outcome) = finished {
            model_fetch = None;
            match outcome {
                Ok(text) => push!(dirty, Update::ModelDone { ok: true, text }),
                Err(text) => push!(dirty, Update::ModelDone { ok: false, text }),
            }
        }

        if dirty {
            if let Some(waker) = &waker {
                waker.wake();
            }
            dirty = false;
        }
    }

    // 退出前收尾：先交还网络审批的接管权（等着的请求按拒绝收场，不留在原地等超时），
    // 再走隔离工作区的 apply / 清理。
    if let Some(station) = net_station.as_ref() {
        station.set_interactive(false);
    }
    service.close();
}

/// `config.toml` 的段快照；读失败时给空表，界面显示「这一段还没有配置」。
fn config_sections(service: &AgentService) -> Vec<ConfigSection> {
    match service.settings_sections() {
        Ok(snapshot) => sections_from_json(&snapshot),
        Err(error) => {
            let _ = error;
            Vec::new()
        }
    }
}

/// 模型目录 → 设置页的行（读失败时返回空表，界面显示「没有可选模型」）。
fn model_rows(service: &AgentService) -> Vec<(String, String, String)> {
    match service.model_options() {
        Ok(options) => options
            .into_iter()
            .map(|item| (item.id, item.name, item.provider))
            .collect(),
        Err(error) => {
            let _ = error;
            Vec::new()
        }
    }
}

/// 项目列表 → 设置页的行（名字, 路径, 是否当前工作区）。
fn project_rows(service: &AgentService) -> Vec<(String, String, bool)> {
    match service.list_projects() {
        Ok(entries) => {
            let current = service.workspace_root().display().to_string();
            entries
                .into_iter()
                .map(|entry| {
                    let is_current = entry.path == current;
                    (entry.name, entry.path, is_current)
                })
                .collect()
        }
        Err(error) => {
            let _ = error;
            Vec::new()
        }
    }
}

/// 拉一次会话列表（`ListSessions` 与删除后刷新共用）。
fn sessions_update(service: &AgentService) -> Update {    match service.list_sessions(50, false) {
        Ok(entries) => {
            let current = service.current_session_id();
            let rows = entries
                .into_iter()
                .map(|entry| SessionRow {
                    current: entry.session_id == current,
                    id: entry.session_id,
                    title: if entry.title.trim().is_empty() {
                        "（未命名会话）".to_string()
                    } else {
                        entry.title
                    },
                    updated: entry.updated_at.format("%m-%d %H:%M").to_string(),
                    messages: entry.message_count,
                    workspace: entry.workspace_root,
                })
                .collect();
            Update::Sessions { rows, current }
        }
        Err(error) => Update::Notice(error.message),
    }
}

/// 内核从哪来。
enum KernelSource {
    /// 进程内：内核编在同一份二进制里（发布形态，产品自带内核）。
    Embedded,
    /// 外置内核进程：排障与兼容用。
    Process(std::path::PathBuf),
}

/// 决定内核来源：默认内嵌，`OMNICRAWL_KERNEL` 留一条外置的退路。
///
/// - 不设、或设成 `embedded` / `in-process`：进程内跑内核；
/// - 设成 `external` / `process`：按 `$OMNICRAWL_BINARY` → 同目录 `omnicrawl.exe` → PATH 找进程；
/// - 设成别的值：当成内核可执行文件的路径。
///
/// 为什么还留外置：内核与宿主是同一份源码的两个形态，出问题时「换个内核 exe 试一下」
/// 是最快的二分手段；产品默认不该用到它。
fn kernel_source(environment: &ConfigEnvironment, resolved: &std::path::Path) -> KernelSource {
    match environment.get_trimmed("OMNICRAWL_KERNEL").as_str() {
        "" | "embedded" | "in-process" => KernelSource::Embedded,
        "external" | "process" => KernelSource::Process(resolved.to_path_buf()),
        path => KernelSource::Process(std::path::PathBuf::from(path)),
    }
}

/// 进程内内核的启动器：造一对管道，内核线程跑在管道另一头。
///
/// 内核原本是「stdin/stdout 上跑协议 v1 的子进程」；把它编成 lib 之后，这里的管道就是
/// 它的 stdin/stdout——`KernelClient` 那头看到的仍是一条普通协议流，握手、回合、事件
/// 全部照旧，只是不再有第二个 exe。
///
/// 会话 ID 照旧由内核报出：进程内模式拿不到子进程 stderr，内核会把 `[kernel] ...` 那些行
/// 经 `notice` 回调交回来，这里再转给 api 的接收器（`parse_session_ready` 认的就是那一行）。
fn embedded_kernel() -> KernelLaunch {
    Arc::new(|sink: Box<dyn Fn(&str) + Send>| {
        // 内核线程与宿主线程都可能碰这个接收器，用锁把它变成可共享的。
        let sink = Arc::new(Mutex::new(sink));
        let notice: omnicrawl_kernel::Notice = {
            let sink = Arc::clone(&sink);
            Arc::new(move |line: &str| {
                // 内核日志以前落在子进程的 stderr 上，由 api 那条泵收走；嵌入之后它写的是
                // 桌面进程自己的 stderr（GUI 启动时等于丢掉），所以这里补两份去向：控制台
                // 留一份，产品日志 `logs/desktop.log` 也留一份——出问题要能对着时间线看。
                eprintln!("{line}");
                crate::log::line(line);
                if let Ok(receiver) = sink.lock() {
                    receiver(line);
                }
            })
        };
        // 两条单向管道（`pipe()` 先给读端、再给写端）：
        // 宿主 → 内核走「请求」，内核 → 宿主走「响应与事件」。
        let (kernel_in, requests) =
            std::io::pipe().map_err(|error| format!("建内核管道失败：{error}"))?;
        let (replies, kernel_out) =
            std::io::pipe().map_err(|error| format!("建内核管道失败：{error}"))?;
        thread::Builder::new()
            .name("kernel".to_string())
            .spawn(move || {
                let result = omnicrawl_kernel::run_streams(
                    Box::new(BufReader::new(kernel_in)),
                    Box::new(kernel_out),
                    notice,
                );
                if let Err(detail) = result {
                    eprintln!("[kernel] 会话异常结束：{detail}");
                }
            })
            .map_err(|error| format!("启动内核线程失败：{error}"))?;
        // 宿主侧拿着另外两头：读响应、写请求。
        Ok(KernelClient::from_streams(
            Box::new(BufReader::new(replies)),
            Box::new(requests),
        ))
    })
}

/// 解析出来的内核路径若不存在，就看桌面程序同目录下有没有 `omnicrawl`。
fn sibling_kernel(resolved: &std::path::Path) -> Option<std::path::PathBuf> {
    if resolved.exists() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let name = if cfg!(windows) {
        "omnicrawl.exe"
    } else {
        "omnicrawl"
    };
    let candidate = exe.parent()?.join(name);
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

/// 把一条会话事件流还原成对话历史。
///
/// 事件类型沿用会话存储的写法（`user_message` / `assistant_message` / `tool_call` /
/// `tool_result`），字段名按几种常见键兜底取，读不出来就跳过——回放失败不该影响切换会话。
fn replay(service: &AgentService, session_id: &str) -> Vec<HistoryItem> {
    let Ok(events) = service.session_events(session_id) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for event in events {
        let payload = Value::Object(event.payload.clone());
        let text = pick(&payload, &["content", "text", "message"]).unwrap_or_default();
        match event.event_type.as_str() {
            "user_message" => {
                if !text.is_empty() {
                    items.push(HistoryItem::User(text));
                }
            }
            "assistant_message" => {
                if !text.is_empty() {
                    items.push(HistoryItem::Assistant(text));
                }
            }
            "tool_call" => {
                let id = pick(&payload, &["tool_call_id", "call_id", "id"]).unwrap_or_default();
                let name = pick(&payload, &["name", "tool"]).unwrap_or_else(|| "tool".to_string());
                let output = pick(&payload, &["arguments"]).unwrap_or_default();
                items.push(HistoryItem::Tool {
                    id,
                    name,
                    ok: true,
                    output,
                });
            }
            "tool_result" => {
                let id = pick(&payload, &["tool_call_id", "call_id", "id"]).unwrap_or_default();
                let output = pick(&payload, &["output", "content", "result"]).unwrap_or_default();
                let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(true);
                items.push(HistoryItem::Tool {
                    id,
                    name: String::new(),
                    ok,
                    output,
                });
            }
            _ => {}
        }
    }
    items
}

fn pick(value: &Value, keys: &[&str]) -> Option<String> {
    let object = value.as_object()?;
    for key in keys {
        match object.get(*key) {
            Some(Value::String(text)) if !text.is_empty() => return Some(text.clone()),
            Some(other) if !other.is_null() => {
                let rendered = other.to_string();
                if !rendered.is_empty() && rendered != "{}" && rendered != "[]" {
                    return Some(rendered);
                }
            }
            _ => {}
        }
    }
    None
}

fn task_row(value: &Value, cancellable: bool) -> TaskRow {
    TaskRow {
        id: pick(value, &["task_id", "batch_id", "id", "monitor_id"]).unwrap_or_default(),
        title: pick(value, &["title", "objective", "summary", "name", "prompt"])
            .unwrap_or_else(|| "未命名任务".to_string()),
        state: pick(value, &["status", "state", "phase"]).unwrap_or_else(|| "运行中".to_string()),
        detail: pick(value, &["detail", "progress", "message", "last_event"]).unwrap_or_default(),
        cancellable,
    }
}
