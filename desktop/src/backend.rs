//! 宿主后端：把 `omnicrawl_api::AgentService` 放在工作线程上，界面线程只收发消息。
//!
//! 这是整个桌面端唯一需要「适配」的地方：`AgentService` 是项目里已经给 HTTP / 连接器
//! 用的那套编排（同一张工具表、同一份提示词装配、同一套审批与提问），接口是
//! `start_run` / `events_after` / `decide_confirmation` / `decide_question`，会话、运行期
//! 设置、子代理与监控也都有现成方法。界面只消费它的结果，因此不需要照搬 TUI 的状态机。

use std::collections::{BTreeMap, HashMap};
use std::io::BufReader;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cpui::Waker;
use omnicrawl_api::service::{options_from_process, resolve_kernel_program, KernelLaunch};
use omnicrawl_api::AgentService;
use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_config::models::llm::{load_llm_config, LlmConfig};
use omnicrawl_config::models::model_catalog::{
    detect_model_options, ensure_current_model_option, ModelOption, MODEL_LIST_TIMEOUT_SECONDS,
};
use omnicrawl_config::models::model_store::{load_model_store, ModelStore};
use omnicrawl_host::kernel::KernelClient;
use omnicrawl_ipc::bridge::TurnImageAttachment;
use serde_json::{Map, Value};

use crate::agentview::AgentCatalog;
use crate::configview::{sections_from_json, ConfigSection};
use crate::entityview::Pane as EntityPane;

/// 事件轮询间隔：与 API 服务的事件泵同量级，肉眼看不出延迟，也不空转 CPU。
const POLL: Duration = Duration::from_millis(80);

/// 主线程 → 后端。
pub enum Command {
    /// 提交一条用户消息。
    /// 文本 + 随消息走的图片（视觉通道）。
    Submit(String, Vec<TurnImageAttachment>),
    /// 停止界面发起取消时对应的回合。
    Cancel(String),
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
    AnswerNet {
        id: u64,
        approved: bool,
    },
    /// 登记重绘唤醒器（每帧更新一次，界面重建后仍然有效）。
    Waker(Waker),
    /// 拉会话列表。
    ListSessions,
    /// 新建会话（空 id 就是新建，与 `POST /sessions` 同一条路径）。
    ///
    /// 带界面的请求号：换会话要重起内核（数秒），回来时要让界面认得出这是哪一次请求
    /// （见 `Update::History`）。
    NewSession(u64),
    /// 在指定工作区里新建会话：换根 + 新会话一起做（内核按新根重起）。
    ///
    /// 与「打开工作区」的区别只在会话：那边沿用当前会话，这边要一条全新的。
    NewSessionIn {
        request: u64,
        workspace: String,
    },
    /// 切到指定会话（同样带请求号）。
    SwitchSession(String, u64),
    /// 只看一眼指定会话的正文（不换当前会话、不碰内核）。
    ///
    /// 回合在途时内核被独占，`SwitchSession` 必然被拒；这时想翻别的会话，只能从磁盘
    /// 转录里回放一份快照。它与 `SwitchSession` 的分工是「看」与「切」。
    PreviewSession(String),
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
    /// 设置推理强度（none / low / medium / high / xhigh / max），并写回 `config.toml`。
    SetEffort(String),
    /// 拉运行期设置与子代理、后台任务。
    LoadSettings,
    LoadTasks,
    /// 去一个子代理任务已经跑过的过程（打开它的标签页时补历史）。
    ReplaySubagent(String),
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
    SetToolSwitch {
        name: String,
        enabled: bool,
    },
    /// 提示词附加段：读 / 写。
    LoadPromptAppend,
    SetPromptAppend(String),
    /// 提示词页：读当前装配好的 system prompt（模板 + 顾问 + 模式 + 附加段）。
    LoadSystemPrompt,
    /// 提示词页「提示词管理」：最近用过的提问（query 为空＝全部，按时间倒序）。
    LoadPromptHistory(String),
    /// 子代理页：读当前工作区可见的全部 Agent 定义。
    LoadAgents,
    /// 子代理页：新建 / 覆盖一份项目层定义。
    SaveAgent(crate::agentview::Draft),
    /// 子代理页：删掉项目层、兼容层与用户层的同名定义。
    DeleteAgent(String),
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
    DeleteEntity {
        collection: String,
        key: String,
    },
    /// 结构化清单：把某一条设成当前。
    ActivateEntity {
        collection: String,
        key: String,
    },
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
    /// 工作区路径：会话页按它分组。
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
    /// 一段隐藏推理（转录里的 `reasoning_content`）：回放成弱化的「思考」块。
    ///
    /// 实时那一份来自推理增量，存档这一份只在转录里——不带回来，重开对话就只剩正文与
    /// 工具卡，「思考」整段消失。
    Thinking(String),
    Assistant(String),
    Tool {
        id: String,
        name: String,
        /// 公开投影过的参数（`tool_call_requested.arguments`）。
        arguments: Value,
        /// `None` 表示转录里只有请求、没有结果（回合被中断、或结果被清理过）。
        ok: Option<bool>,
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
    ///
    /// 带上发请求时的编号：换会话要重起内核（数秒），这期间界面可能已经点过「新建」
    /// 或另一个会话。迟到的这一份只属于它自己那次请求，不能铺到别人那一格上——
    /// 否则旧会话的正文会被画进刚开的空会话里，还把那一格的「空占位」标记清掉，
    /// 切回来时内核已经把这条 0 消息的会话回收了，只剩一句「会话不存在」。
    History {
        request: u64,
        items: Vec<HistoryItem>,
    },
    /// 换会话失败。
    ///
    /// `missing` 为真：目标会话在内核里已经不存在（空占位被丢弃、转录被删、记录被清理）。
    /// 界面要据此把那一格标签摘掉——留着它只会点一次报一次，关掉还可能被列表刷新补回来。
    SwitchFailed {
        request: u64,
        session_id: String,
        message: String,
        missing: bool,
    },
    /// 切换会话成功：界面收到才把视图切到对话页。
    ///
    /// 与 `History` 分开是因为「切到哪条会话」这件事可能失败——目标会话的转录
    /// 被删掉时只会来一条 `Notice` 和一份新列表，此时不该把用户扔到一个空对话页。
    Switched { request: u64 },
    /// 只读预览的正文：某个会话（不是当前那条）从磁盘转录回放出来的快照。
    ///
    /// 与 `History` 分开是因为它绝不改「当前会话」——内核还在跑这一回合，
    /// 换会话得等它收工（见 `PreviewSession`）。
    Preview {
        session_id: String,
        items: Vec<HistoryItem>,
    },
    /// 预览读不出来：目标会话已不存在、或转录坏了。
    PreviewFailed { message: String },
    /// 运行期设置。
    Settings {
        approval: String,
        effort: String,
        model: String,
        model_label: String,
        snapshot: String,
    },
    /// 子代理与后台任务。
    Tasks(Vec<TaskRow>),
    /// 当前会话换了名字。
    Renamed(String),
    /// 输入栏与设置页共用同一份模型目录。
    Models(ModelList),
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
    /// `[tools]` 整段读不出来：原样带上原因，工具页显示它而不是只说「没有读到」。
    ///
    /// 这一栏最容易出现「界面空白、配置明明写着」的错觉——段里有一个不认识的键
    /// （旧版本的 `subagent`、或者打错的键名）就会整段失败。只发一条 `Notice` 的话，
    /// 人站在设置页上根本看不到原因。
    ToolSwitchesFailed(String),
    /// 提示词附加段。
    PromptAppend(String),
    /// 当前装配好的 system prompt，以及模板实际落点（空串＝用编译期内嵌模板）。
    SystemPrompt {
        text: String,
        dir: String,
    },
    /// 最近用过的提问：(正文, 「07-12 15:03」)，按时间倒序。
    PromptHistory(Vec<(String, String)>),
    /// 子代理页：当前工作区可见的定义清单（含发现诊断与写入目录）。
    Agents(AgentCatalog),
    /// 子代理页：写成功之后的清单（界面据此关掉表单）。
    AgentSaved(AgentCatalog),
    /// 子代理页：写失败原因。表单留着，人接着改。
    AgentFailed(String),
    /// 计划模式当前值（空串表示没进模式）。
    Mode(String),
    /// 沙盒网络审批的待决请求：(编号, 目标, 剩余秒数)；`None` 表示没有待决。
    NetApproval(Option<(u64, String, u64)>),
    /// `config.toml` 的段快照（设置页配置栏）。
    Config(Vec<ConfigSection>),
    /// 一份结构化清单（读成功 / 写成功之后回推最新内容）。
    Entity(EntityPane),
    /// 结构化清单写失败：文案给人看，界面把表单留着好改。
    ///
    /// 带上是哪一份清单：报错块画在清单页里，切到别的清单后不能再挂着上一份的错。
    EntityFailed { collection: String, message: String },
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
    let mut discovery: Option<JoinHandle<ModelList>> = None;
    // 子代理事件的游标：和主回合的事件流分开算（那边是 per-run 的序号）。
    let mut subagent_cursor: u64 = 0;
    // 最近一次界面请求的换会话编号：每次真正把一份正文交给界面就更新它，
    // 之后发出去的 `History` 都带这个号，界面据此判断「这是不是我要的那一次」。
    let mut session_request: u64 = 0;
    // 空闲时不必每 80ms 都去存储里问一次「最近一次 Run」：隔几拍看一次就够。
    let mut subagent_tick: u32 = 0;

    loop {
        match commands.recv_timeout(POLL) {
            Ok(Command::Waker(next)) => waker = Some(next),
            Ok(Command::Submit(text, images)) => match service.start_run_with_images(&text, images)
            {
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
            Ok(Command::Cancel(run_id)) => {
                if active.as_ref().is_some_and(|(id, _)| id == &run_id) {
                    if let Err(error) = service.cancel_run(&run_id) {
                        push!(dirty, Update::Notice(format!("停止回合失败：{}", error.message)));
                    }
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
            Ok(Command::NewSession(request)) => {
                session_request = request;
                match service.switch_session("", None) {
                    Ok(id) => {
                        // 换会话 = 换一条子代理事件流，游标得从头算。
                        subagent_cursor = 0;
                        push!(dirty, Update::Notice(format!("已新建会话 {id}")));
                        push!(dirty, Update::History {
                            request,
                            items: Vec::new(),
                        });
                    }
                    Err(error) => push!(dirty, Update::Notice(error.message)),
                }
            }
            Ok(Command::NewSessionIn { request, workspace }) => {
                session_request = request;
                match service.switch_session("", Some(std::path::Path::new(&workspace))) {
                    Ok(id) => {
                        subagent_cursor = 0;
                        push!(
                            dirty,
                            Update::Notice(format!("已在 {workspace} 新建会话 {id}"))
                        );
                        push!(dirty, Update::History {
                            request,
                            items: Vec::new(),
                        });
                        // 换根 = 换模型运行环境、提示词与 Skill 目录：让界面把侧栏与设置页
                        // 跟着回读一遍（与「打开工作区」同一条收尾）。
                        push!(dirty, sessions_update(&service));
                        push!(dirty, Update::Projects(project_rows(&service)));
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
            Ok(Command::PreviewSession(id)) => {
                // 只读：读的是磁盘上的转录，不碰内核、不改当前会话。
                // 会话不在（被删、空占位被回收）时如实报一句，别给一片空白。
                let exists = service
                    .list_sessions(50, false)
                    .map(|entries| entries.iter().any(|entry| entry.session_id == id))
                    .unwrap_or(false);
                if exists {
                    push!(
                        dirty,
                        Update::Preview {
                            session_id: id.clone(),
                            items: replay(&service, &id),
                        }
                    );
                } else {
                    push!(
                        dirty,
                        Update::PreviewFailed {
                            message: "这条会话已经不存在了。".to_string(),
                        }
                    );
                }
            }
            Ok(Command::SwitchSession(id, request)) => {
                session_request = request;
                match service.switch_session(&id, None) {
                    Ok(switched) => {
                        subagent_cursor = 0;
                        let history = replay(&service, &switched);
                        push!(dirty, Update::Notice(format!("已切换到会话 {switched}")));
                        push!(dirty, Update::History {
                            request,
                            items: history,
                        });
                        push!(dirty, Update::Switched { request });
                    }
                    Err(error) => {
                        // 目标会话已不存在（转录被删、空占位被丢弃、记录被清理）：刷新列表把那一行
                        // 摘掉，否则它会一直留在页面上，点一次报一次。
                        let missing = error.code == "SESSION_NOT_FOUND"
                            || error.code == "NOT_FOUND"
                            || error.message.contains("未找到会话");
                        push!(
                            dirty,
                            Update::SwitchFailed {
                                request,
                                session_id: id,
                                message: error.message,
                                missing,
                            }
                        );
                        push!(dirty, sessions_update(&service));
                    }
                }
            }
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
                    push!(dirty, Update::History {
                        request: session_request,
                        items: history,
                    });
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::Archive) => match service.archive_current_session() {
                Ok(entry) => {
                    push!(dirty, Update::Notice(format!("已归档 {}。", entry.title)));
                    push!(dirty, Update::History {
                        request: session_request,
                        items: Vec::new(),
                    });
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
            Ok(Command::SetEffort(level)) => {
                // 与 TUI 的 `/reasoning` 同一条顺序：先切运行期，再写回 `config.toml`。
                // 只切运行期的话，切走再切回「运行期」栏（会重新读一次设置）就跳回磁盘上的
                // 旧档；反过来先写盘的话，回合在途被内核拒绝时会留下「磁盘改了、内核没改」。
                match service.apply_reasoning_effort(&level) {
                    Ok(()) => {
                        match omnicrawl_config::models::llm::save_reasoning_effort(
                            service.environment(),
                            &level,
                            None,
                        ) {
                            Ok(_) => push!(
                                dirty,
                                Update::Notice(format!(
                                    "推理强度已设为 {level}，并已写入 config.toml。"
                                ))
                            ),
                            Err(error) => push!(
                                dirty,
                                Update::Notice(format!(
                                    "推理强度已临时设为 {level}，但写入 config.toml 失败：{}",
                                    error.message()
                                ))
                            ),
                        }
                    }
                    Err(error) => push!(dirty, Update::Notice(error.message)),
                }
                // 不论成没成，都按磁盘/运行期的实际值回读一次那一排档位。
                push!(dirty, settings_update(&service));
            }
            Ok(Command::LoadSettings) => push!(dirty, settings_update(&service)),
            Ok(Command::ReplaySubagent(task)) => {
                // 打开一格子代理会话时补历史：从 0 号游标捞一遍这条任务的事件，
                // 只放这一条的（别的任务已经在各自的标签里了，再来一遍就是重复）。
                let session = service.current_subagent_session_id();
                for event in service.subagent_events_after(&session, 0) {
                    let belongs = |key: &str| {
                        event
                            .data
                            .get(key)
                            .and_then(|value| value.as_str())
                            .is_some_and(|value| value == task)
                    };
                    if belongs("task_id") || belongs("batch_id") {
                        push!(
                            dirty,
                            Update::Event {
                                name: event.event,
                                data: event.data,
                            }
                        );
                    }
                }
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
                    push!(dirty, Update::History {
                        request: session_request,
                        items: Vec::new(),
                    });
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::LoadModels) => {
                if discovery.is_none() {
                    let (models, worker) = load_models(service.environment());
                    discovery = worker;
                    push!(dirty, Update::Models(models));
                }
            }
            Ok(Command::LoadMcp) => push!(dirty, Update::Mcp(service.mcp_status())),
            Ok(Command::LoadSkills) => push!(dirty, Update::Skills(skill_rows(&service))),
            Ok(Command::LoadAgents) => push!(
                dirty,
                Update::Agents(AgentCatalog::from_json(&service.subagent_definitions()))
            ),
            Ok(Command::SaveAgent(draft)) => {
                // 名字即文件名，界面没做改名：编辑时用原名覆盖，本身就是「改」。
                let payload = serde_json::json!({
                    "name": draft.original.clone().unwrap_or_else(|| draft.name.clone()),
                    "description": draft.description,
                    "prompt": draft.prompt,
                    "model": draft.model,
                    "tools": draft.tools,
                    "permissionMode": draft.permission_mode,
                });
                match service.save_subagent_definition(&payload) {
                    Ok(value) => push!(
                        dirty,
                        Update::AgentSaved(AgentCatalog::from_json(&value))
                    ),
                    Err(error) => push!(dirty, Update::AgentFailed(error.message)),
                }
            }
            Ok(Command::DeleteAgent(name)) => match service.delete_subagent_definition(&name) {
                Ok(value) => {
                    push!(
                        dirty,
                        Update::AgentSaved(AgentCatalog::from_json(&value))
                    );
                    push!(dirty, Update::Notice(format!("已删除子代理 {name}")));
                }
                Err(error) => push!(dirty, Update::AgentFailed(error.message)),
            },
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
                            Update::Notice(format!("已切换到工作区 {path}（内核已按新根重起）"))
                        );
                        // 会话可能是新建的（原来的空占位在内核收尾时被丢掉）：侧栏要跟着刷新，
                        // 否则「当前」那一行还指着已经不存在的 id。
                        push!(dirty, sessions_update(&service));
                        push!(dirty, Update::Projects(project_rows(&service)));
                        push!(dirty, Update::History {
                            request: session_request,
                            items: history,
                        });
                        push!(
                            dirty,
                            Update::Ready {
                                model: service.current_model(),
                                workspace: service.workspace_root().display().to_string(),
                            }
                        );
                    }
                    Err(error) => {
                        push!(dirty, Update::Notice(error.message));
                        // 失败多半是会话记录没了：刷一次列表，把那条摘掉，别让它一直挂着。
                        push!(dirty, sessions_update(&service));
                    }
                }
            }
            Ok(Command::SwitchModel(id)) => match service.switch_model(&id) {
                Ok(model) => {
                    // 旧渠道的请求即使稍后完成，也不能覆盖新目录。设置页会主动刷新。
                    discovery = None;
                    push!(dirty, Update::Notice(format!("已切换模型：{model}")));
                    push!(dirty, settings_update(&service));
                }
                Err(error) => push!(dirty, Update::Notice(error.message)),
            },
            Ok(Command::LoadToolSwitches) => match service.tool_switches() {
                Ok(switches) => push!(dirty, Update::ToolSwitches(switches.into_iter().collect())),
                Err(error) => push!(dirty, Update::ToolSwitchesFailed(error.message)),
            },
            Ok(Command::SetToolSwitch { name, enabled }) => {
                match service.set_tool_switch(&name, enabled) {
                    Ok(switches) => {
                        let state = if enabled { "开启" } else { "关闭" };
                        push!(
                            dirty,
                            Update::Notice(format!("已{state}工具 {name}，工具表已重建"))
                        );
                        push!(dirty, Update::ToolSwitches(switches.into_iter().collect()));
                    }
                    Err(error) => push!(dirty, Update::ToolSwitchesFailed(error.message)),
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
            Ok(Command::LoadSystemPrompt) => {
                let view = service.system_prompt_view();
                push!(
                    dirty,
                    Update::SystemPrompt {
                        text: pick(&view, &["system_prompt"]).unwrap_or_default(),
                        dir: pick(&view, &["templates_dir"]).unwrap_or_default(),
                    }
                );
            }
            Ok(Command::LoadPromptHistory(query)) => {
                // 读失败不弹错：这一栏是「翻旧账」的辅助，坏一份历史索引不该挡住设置页。
                let rows = service
                    .search_prompt_history(&query, 30, false)
                    .map(|entries| {
                        entries
                            .into_iter()
                            .map(|entry| {
                                let stamp = chrono::DateTime::<chrono::Utc>::from_timestamp(
                                    entry.timestamp,
                                    0,
                                )
                                .map(|time| {
                                    time.with_timezone(&chrono::Local)
                                        .format("%m-%d %H:%M")
                                        .to_string()
                                })
                                .unwrap_or_default();
                                (entry.display, stamp)
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                push!(dirty, Update::PromptHistory(rows));
            }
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
                            match service.tool_switches() {
                                Ok(switches) => push!(
                                    dirty,
                                    Update::ToolSwitches(switches.into_iter().collect())
                                ),
                                Err(error) => {
                                    push!(dirty, Update::ToolSwitchesFailed(error.message))
                                }
                            }
                        }
                    }
                    Err(error) => push!(dirty, Update::Notice(error.message)),
                }
            }
            Ok(Command::LoadSandbox) => match service.sandbox_status() {
                Ok(note) => push!(dirty, Update::SandboxNote(note)),
                Err(error) => push!(dirty, Update::SandboxNote(error.message)),
            },
            Ok(Command::LoadEntity(collection)) => match service.entity_view(&collection) {
                Ok(value) => match EntityPane::from_json(&value) {
                    Some(pane) => push!(dirty, Update::Entity(pane)),
                    None => push!(
                        dirty,
                        Update::EntityFailed {
                            collection,
                            message: "载荷读不懂。".to_string(),
                        }
                    ),
                },
                Err(error) => push!(
                    dirty,
                    Update::EntityFailed {
                        collection,
                        message: error.message,
                    }
                ),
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
                            Update::EntityFailed {
                                collection,
                                message: "载荷读不懂。".to_string(),
                            }
                        ),
                    },
                    Err(error) => push!(
                        dirty,
                        Update::EntityFailed {
                            collection,
                            message: error.message,
                        }
                    ),
                }
            }
            Ok(Command::DeleteEntity { collection, key }) => {
                match service.delete_entity(&collection, &key) {
                    Ok(value) => match EntityPane::from_json(&value) {
                        Some(pane) => push!(dirty, Update::Entity(pane)),
                        None => push!(
                            dirty,
                            Update::EntityFailed {
                                collection,
                                message: "载荷读不懂。".to_string(),
                            }
                        ),
                    },
                    Err(error) => push!(
                        dirty,
                        Update::EntityFailed {
                            collection,
                            message: error.message,
                        }
                    ),
                }
            }
            Ok(Command::ActivateEntity { collection, key }) => {
                // 「模型 / 渠道 → 设为当前」就是在换模型：顶栏与设置页那份当前模型必须回读，
                // 否则后台已经换了，界面还显示旧模型。
                let model_switched = collection == "models" || collection == "channels";
                match service.activate_entity(&collection, &key) {
                    Ok(value) => {
                        match EntityPane::from_json(&value) {
                            Some(pane) => push!(dirty, Update::Entity(pane)),
                            None => push!(
                                dirty,
                                Update::EntityFailed {
                                    collection,
                                    message: "载荷读不懂。".to_string(),
                                }
                            ),
                        }
                        if model_switched {
                            push!(dirty, settings_update(&service));
                            push!(
                                dirty,
                                Update::Ready {
                                    model: service.current_model(),
                                    workspace: service.workspace_root().display().to_string(),
                                }
                            );
                        }
                    }
                    Err(error) => push!(
                        dirty,
                        Update::EntityFailed {
                            collection,
                            message: error.message,
                        }
                    ),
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
                    push!(
                        dirty,
                        Update::Notice("已经在下载权重了，等这一轮跑完。".to_string())
                    );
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
                // 这一轮里装的 Skill（`skill_install` 之类）下一轮就该能打出来：收尾重读清单。
                push!(dirty, Update::Skills(skill_rows(&service)));
                active = None;
            }
        }

        // 子代理的过程不进主会话事件流（那是 `subagent.*` 另一条），按会话游标单独拉。
        // 标签栏里那些只读页就是靠这几条事件拼出来的。回合在跑时每拍都看；闲着时隔几拍看一次，
        // 收尾那几条也能捞到，又不至于每 80ms 查一次库。
        subagent_tick = subagent_tick.wrapping_add(1);
        if active.is_some() || subagent_tick % 6 == 0 {
            let subagent_session = service.current_subagent_session_id();
            for event in service.subagent_events_after(&subagent_session, subagent_cursor) {
                subagent_cursor = event.id;
                push!(
                    dirty,
                    Update::Event {
                        name: event.event,
                        data: event.data,
                    }
                );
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
                .map(|pending| (pending.id, pending.target(), pending.remaining_seconds(now)));
            if next != net_seen {
                net_seen = next.clone();
                push!(dirty, Update::NetApproval(next));
            }
        }

        if discovery.as_ref().is_some_and(JoinHandle::is_finished) {
            if let Some(worker) = discovery.take() {
                let models = worker
                    .join()
                    .unwrap_or_else(|_| ModelList::failed("读取模型目录失败"));
                push!(dirty, Update::Models(models));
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
            finished = fetch.result.lock().ok().and_then(|guard| guard.clone());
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

#[derive(Clone, Default)]
pub struct ModelList {
    /// 选择串、显示名、渠道。自定义项用配置键，发现项用当前渠道限定的模型 ID。
    pub rows: Vec<(String, String, String)>,
    pub current: String,
    pub loading: bool,
    pub error: Option<String>,
}

impl ModelList {
    fn failed(message: &str) -> Self {
        Self {
            error: Some(message.to_owned()),
            ..Self::default()
        }
    }

    fn local(config: &LlmConfig, store: &ModelStore) -> Self {
        let mut list = Self {
            current: config.catalog_key.clone(),
            loading: true,
            ..Self::default()
        };
        for item in store.models.iter().filter(|item| item.enabled) {
            list.rows.push((
                item.key.clone(),
                item.display_name.clone(),
                item.profile.clone(),
            ));
        }
        if list.current.is_empty() {
            list.current = gateway_selection(config, &config.model);
        }
        list
    }

    fn finish(
        &mut self,
        config: &LlmConfig,
        store: &ModelStore,
        result: Result<Vec<ModelOption>, omnicrawl_config::ConfigError>,
    ) {
        self.loading = false;
        let options = result.unwrap_or_else(|error| {
            self.error = Some(error.to_string());
            Vec::new()
        });
        for option in ensure_current_model_option(&options, &config.model) {
            let id = gateway_selection(config, &option.id);
            if id != self.current
                && store
                    .models
                    .iter()
                    .any(|item| item.profile == config.profile_id && item.model_id == option.id)
            {
                continue;
            }
            let provider = if config.profile_id.is_empty() {
                option.provider
            } else {
                config.profile_id.clone()
            };
            self.rows.push((id, option.name, provider));
        }
    }
}

fn gateway_selection(config: &LlmConfig, id: &str) -> String {
    if config.profile_id.is_empty() {
        id.to_owned()
    } else {
        format!("{}/{id}", config.profile_id)
    }
}

/// 先交付本地配置。网络请求只持有本次渠道的快照，后台循环仍能处理取消与流式事件。
fn load_models(env: &ConfigEnvironment) -> (ModelList, Option<JoinHandle<ModelList>>) {
    let config = match load_llm_config(env) {
        Ok(config) => config,
        Err(error) => return (ModelList::failed(error.message()), None),
    };
    let store = match load_model_store(env, None) {
        Ok(store) => store,
        Err(error) => return (ModelList::failed(error.message()), None),
    };
    let local = ModelList::local(&config, &store);
    let mut complete = local.clone();
    let worker = thread::spawn(move || {
        let result = detect_model_options(
            &config,
            MODEL_LIST_TIMEOUT_SECONDS,
            &omnicrawl_api::model_discovery::fetch_model_list,
        );
        complete.finish(&config, &store, result);
        complete
    });
    (local, Some(worker))
}

/// 项目列表 → 设置页的行（名字, 路径, 是否当前工作区）。
///
/// 读之前先按会话索引同步一次：会话不写 `projects.json`，桌面端也没有导入入口，
/// 不补这一步这一栏永远是空的。同步失败不挡显示，退回只读列表。
fn project_rows(service: &AgentService) -> Vec<(String, String, bool)> {
    let entries = match service.sync_projects() {
        Ok(entries) => entries,
        Err(error) => {
            crate::log::line(&format!("项目同步失败，按只读列表显示：{}", error.message));
            service.list_projects().unwrap_or_default()
        }
    };
    let current = service.workspace_root().display().to_string();
    entries
        .into_iter()
        .map(|entry| {
            let is_current = entry.path == current;
            (entry.name, entry.path, is_current)
        })
        .collect()
}

/// 运行期设置 → 设置页的数据包（`LoadSettings` 与推理强度切换后回读共用）。
///
/// 切换后必须回读一次：推理强度是从 `config.toml` 读的，界面先乐观改了那一格，
/// 写盘失败（或回合在途被内核拒绝）时只有回读才能把它拨回去。
fn settings_update(service: &AgentService) -> Update {
    let snapshot = service.runtime_snapshot();
    let model = service.current_model();
    let env = service.environment();
    let model_label = load_llm_config(env)
        .ok()
        .filter(|llm| llm.model == model && !llm.catalog_key.is_empty())
        .and_then(|llm| {
            let store = load_model_store(env, None).ok()?;
            let record = store.by_key(&llm.catalog_key)?;
            Some(record.display_name.clone())
        })
        .unwrap_or_else(|| model.clone());
    Update::Settings {
        approval: service.approval_mode(),
        effort: service.reasoning_effort(),
        model,
        model_label,
        snapshot: serde_json::to_string_pretty(&snapshot).unwrap_or_default(),
    }
}

/// 拉一次会话列表（`ListSessions` 与删除后刷新共用）。
fn sessions_update(service: &AgentService) -> Update {
    match service.list_sessions(50, false) {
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

/// 设置页「Skills」栏与命令菜单共用的一份清单：名字 + 一行描述。
///
/// 命令菜单把它拼成 `/skill:<名>`：Skill 是运行时扫工作区扫出来的，菜单不能只认注册表。
fn skill_rows(service: &AgentService) -> Vec<(String, String)> {
    service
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
        .collect()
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
/// 事件类型沿用会话存储的写法（`user_message` / `assistant_message` / `tool_call_requested` /
/// `tool_result`），字段名按几种常见键兜底取，读不出来就跳过——回放失败不该影响切换会话。
///
/// 三段推理各自挂在事件上：`assistant_message.reasoning_content`（回合终态）与
/// `tool_call_requested.assistant_reasoning_content`（每一批发往模型前的思考）。同一批的
/// 多条调用会带同一条思考与同一段正文，这里按「和上一条相同就跳过」去重，否则一次批量
/// 搜索会刷出一排一模一样的「思考」与助手段落。
fn replay(service: &AgentService, session_id: &str) -> Vec<HistoryItem> {
    let Ok(events) = service.session_events(session_id) else {
        return Vec::new();
    };
    fold_events(
        events
            .iter()
            .map(|event| (event.event_type.as_str(), &event.payload)),
    )
}

/// 事件流 → 回放条目（纯函数，`replay` 只负责取事件）。
fn fold_events<'a>(
    events: impl IntoIterator<Item = (&'a str, &'a Map<String, Value>)>,
) -> Vec<HistoryItem> {
    let mut items = Vec::new();
    // 同一次调用的「请求」与「结果」折成一张卡：结果回来时按 id 回填，不再新起一块。
    let mut cards: HashMap<String, usize> = HashMap::new();
    // 去重用的「上一条」：新用户消息进来时清空，免得跨回合把真重复的正文吃掉。
    let mut last_reasoning = String::new();
    let mut last_assistant = String::new();
    for (event_type, payload) in events {
        let payload = Value::Object(payload.clone());
        let text = pick(&payload, &["content", "text", "message"]).unwrap_or_default();
        match event_type {
            "user_message" => {
                last_reasoning.clear();
                last_assistant.clear();
                if !text.is_empty() {
                    items.push(HistoryItem::User(text));
                }
            }
            "assistant_message" => {
                push_reasoning(&mut items, &payload, &mut last_reasoning);
                if !text.is_empty() && text != last_assistant {
                    last_assistant = text.clone();
                    items.push(HistoryItem::Assistant(text));
                }
            }
            "tool_call_requested" => {
                let id = pick(&payload, &["tool_call_id", "call_id", "id"]).unwrap_or_default();
                // 这一批发往 Provider 的 assistant 原文与思考，先于卡片出现。
                push_reasoning(&mut items, &payload, &mut last_reasoning);
                let said = pick(&payload, &["assistant_content"]).unwrap_or_default();
                if !said.is_empty() && said != last_assistant {
                    last_assistant = said.clone();
                    items.push(HistoryItem::Assistant(said));
                }
                let name = pick(&payload, &["function_name", "name", "tool"])
                    .unwrap_or_else(|| "tool".to_string());
                let arguments = payload
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Default::default()));
                cards.insert(id.clone(), items.len());
                items.push(HistoryItem::Tool {
                    id,
                    name,
                    arguments,
                    ok: None,
                    output: String::new(),
                });
            }
            "tool_result" => {
                let id = pick(&payload, &["tool_call_id", "call_id", "id"]).unwrap_or_default();
                let output = pick(&payload, &["output", "content", "result"]).unwrap_or_default();
                let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(true);
                match cards.get(&id).copied() {
                    Some(index) => {
                        if let HistoryItem::Tool {
                            ok: slot,
                            output: body,
                            ..
                        } = &mut items[index]
                        {
                            *slot = Some(ok);
                            *body = output;
                        }
                    }
                    // 请求那半条没读进来（旧转录、被裁剪）：照样把结果画成一张卡。
                    None => {
                        let name =
                            pick(&payload, &["tool", "name"]).unwrap_or_else(|| "tool".to_string());
                        items.push(HistoryItem::Tool {
                            id,
                            name,
                            arguments: Value::Object(Default::default()),
                            ok: Some(ok),
                            output,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    items
}

/// 从事件载荷里取思考，与上一条相同就不重复记。
fn push_reasoning(items: &mut Vec<HistoryItem>, payload: &Value, last: &mut String) {
    let reasoning = pick(
        payload,
        &["assistant_reasoning_content", "reasoning_content"],
    )
    .unwrap_or_default();
    if reasoning.trim().is_empty() || reasoning == *last {
        return;
    }
    *last = reasoning.clone();
    items.push(HistoryItem::Thinking(reasoning));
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn composer_models_keep_distinct_keys_and_work_offline() {
        let data = omnicrawl_config::toml::parse_document(
            r#"
            [models.first]
            profile = "a"
            model_id = "shared"
            protocol = "openai_chat_completions"
            [models.second]
            profile = "b"
            model_id = "shared"
            protocol = "openai_chat_completions"
            [models.hidden]
            profile = "b"
            model_id = "hidden"
            protocol = "openai_chat_completions"
            enabled = false
        "#,
        )
        .unwrap();
        let store = omnicrawl_config::models::model_store::parse_model_store(&data, None).unwrap();
        let mut config = LlmConfig::with_environment(&ConfigEnvironment::new("", "windows"));
        config.profile_id = "b".into();
        config.catalog_key = "second".into();
        config.model = "shared".into();
        let mut list = ModelList::local(&config, &store);
        assert_eq!(list.current, "second");
        assert!(list.loading);
        let mut offline = list.clone();
        offline.finish(
            &config,
            &store,
            Err(omnicrawl_config::ConfigError::new("离线")),
        );
        assert!(!offline.loading);
        assert_eq!(offline.error.as_deref(), Some("离线"));
        assert_eq!(offline.rows, list.rows);
        let options = ["shared", "hidden", "vendor/other"].map(|id| ModelOption {
            id: id.into(),
            name: id.into(),
            provider: "vendor".into(),
        });
        list.finish(&config, &store, Ok(options.to_vec()));
        let ids: Vec<_> = list.rows.iter().map(|row| row.0.as_str()).collect();
        assert_eq!(ids, ["first", "second", "b/vendor/other"]);
        assert_eq!(list.rows[1].2, "b");
        config.profile_id.clear();
        assert_eq!(gateway_selection(&config, "legacy"), "legacy");
    }

    /// 事件表 → `fold_events` 要的 `(类型, 载荷)` 视图；载荷先落成 `Value` 好一起借用。
    fn fold(raw: &[(&str, Value)]) -> Vec<HistoryItem> {
        let events: Vec<(&str, &Map<String, Value>)> = raw
            .iter()
            .map(|(kind, payload)| (*kind, payload.as_object().expect("事件载荷必须是对象")))
            .collect();
        fold_events(events)
    }

    fn tool_name(item: &HistoryItem) -> (&str, Option<bool>) {
        match item {
            HistoryItem::Tool { name, ok, .. } => (name.as_str(), *ok),
            _ => ("<不是工具卡>", None),
        }
    }

    /// 重开对话时「思考」不能掉：后端落盘在两处（每批请求 / 回合终态），回放都要认。
    #[test]
    fn replay_keeps_reasoning_and_tool_names() {
        let raw = vec![
            ("user_message", json!({"content": "搜索一下"})),
            // 一批两次调用：同一段正文与思考逐条重复，回放只该各留一份。
            (
                "tool_call_requested",
                json!({
                    "tool": "web_search",
                    "arguments": {"query": "a"},
                    "tool_call_id": "call-1",
                    "function_name": "web_search",
                    "assistant_content": "我来搜索。",
                    "assistant_reasoning_content": "先想清楚搜什么。",
                }),
            ),
            (
                "tool_call_requested",
                json!({
                    "tool": "web_search",
                    "arguments": {"query": "b"},
                    "tool_call_id": "call-2",
                    "function_name": "web_search",
                    "assistant_content": "我来搜索。",
                    "assistant_reasoning_content": "先想清楚搜什么。",
                }),
            ),
            (
                "tool_result",
                json!({"tool": "web_search", "tool_call_id": "call-1", "ok": true, "output": "结果一"}),
            ),
            (
                "tool_result",
                json!({"tool": "web_search", "tool_call_id": "call-2", "ok": false, "output": "结果二"}),
            ),
            (
                "assistant_message",
                json!({"content": "搜到了。", "reasoning_content": "汇总一下。"}),
            ),
        ];
        let items = fold(&raw);
        let kinds: Vec<&str> = items
            .iter()
            .map(|item| match item {
                HistoryItem::User(_) => "用户",
                HistoryItem::Thinking(_) => "思考",
                HistoryItem::Assistant(_) => "正文",
                HistoryItem::Tool { .. } => "工具",
            })
            .collect();
        // 顺序与实时流一致：思考 → 正文 → 两张卡 → 终态思考 → 终态正文。
        assert_eq!(
            kinds,
            vec!["用户", "思考", "正文", "工具", "工具", "思考", "正文"],
            "回放顺序：{kinds:?}"
        );
        assert_eq!(tool_name(&items[3]), ("web_search", Some(true)));
        assert_eq!(tool_name(&items[4]), ("web_search", Some(false)));
        match &items[3] {
            HistoryItem::Tool {
                arguments, output, ..
            } => {
                assert_eq!(arguments["query"], "a", "请求那半条的参数要带回来");
                assert_eq!(output, "结果一", "结果按 call_id 回填到同一张卡");
            }
            _ => panic!("第 4 条应当是工具卡"),
        }
    }

    /// 没有思考的旧转录照旧回放，不能凭空多出「思考」空壳。
    #[test]
    fn replay_without_reasoning_stays_plain() {
        let raw = vec![("assistant_message", json!({"content": "答"}))];
        let items = fold(&raw);
        assert_eq!(items.len(), 1);
        assert!(matches!(items[0], HistoryItem::Assistant(_)));
    }
}
