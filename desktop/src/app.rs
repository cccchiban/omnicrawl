//! 接线层：把后端更新翻成界面状态，把用户动作翻成后端命令。
//!
//! 与 TUI 的差别只在这层：这里没有按键状态机、没有渲染队列，一帧就是一次
//! 「读数据 → 画界面」，用户动作在调用处立即产生副作用（发命令 / 入队 / 切视图）。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use cpui::{App, Appearance, Key, Shortcut, Ui};
use serde_json::Value;

use crate::attach::{self, Attachment};
use omnicrawl_ipc::bridge::TurnImageAttachment;
use crate::backend::{Backend, Command, HistoryItem, SessionRow, TaskRow, Update};
use crate::chat::Chat;
use crate::chatview;
use crate::commands::{self, Action};
use crate::configview::ConfigSection;
use crate::entityview::{self, Pane as EntityPane};
use crate::tray::{self, IconState, Level};
use crate::ui;
use crate::views::{self, SessionsAction, SettingsAction, SettingsTab, TasksAction, View};

/// 剪贴板文本超过这个字数就折成占位符（TUI 的折叠阈值是 8 行，这里按字数更稳：
/// 一行几万字的压缩后日志同样会把输入框顶爆）。
const PASTE_FOLD_CHARS: usize = 400;

/// 顶栏与侧栏要展示的固定信息。
pub struct Meta {
    pub model: String,
    pub workspace: String,
    pub session: String,
    /// 计划模式（`plan` / `solve` / `programming`，空串表示普通模式）。
    pub mode: String,
}

/// 本轮用量与吞吐。
#[derive(Default)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    /// 最近一次事件换算出的 token/s。
    pub rate: Option<f32>,
}

impl Usage {
    /// 底部与侧栏共用的那一行。
    pub fn rate_line(&self) -> String {
        match self.rate {
            Some(rate) if rate > 0.0 => format!("{rate:.0} t/s"),
            _ => "— t/s".to_string(),
        }
    }
}

/// 等待用户处理的交互：审批（带倒计时）或提问。
pub enum Pending {
    Confirm {
        confirmation_id: String,
        tool: String,
        arguments: Value,
        deadline: Option<Instant>,
        total: u64,
    },
    Question {
        question_id: String,
        kind: String,
        question: String,
        options: Vec<String>,
        draft: String,
    },
}

/// 一张图 → 视觉通道载荷：视觉只吃 png/jpeg/webp，别的（bmp/gif/tiff）先转 PNG；
/// 超过 8 MB 或解码失败就放弃——该图仍以路径形式写在正文里，工具照样能读。
fn vision_payload(path: &std::path::Path) -> Option<TurnImageAttachment> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            crate::log::line(&format!("读图失败 {}：{error}", path.display()));
            return None;
        }
    };
    if bytes.len() as u64 > LIMIT {
        crate::log::line(&format!("图片超过 8 MB，只留路径：{}", path.display()));
        return None;
    }
    let media_type = match crate::attach::extension(path).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        other => {
            // 生图/截图常见的 bmp、gif、ico、tiff：统一转成 PNG 再发。
            let decoded = match image::load_from_memory(&bytes) {
                Ok(decoded) => decoded,
                Err(error) => {
                    crate::log::line(&format!("{other} 解码失败：{error}，只留路径"));
                    return None;
                }
            };
            let mut png = Vec::new();
            if image::DynamicImage::write_to(
                &decoded,
                &mut std::io::Cursor::new(&mut png),
                image::ImageFormat::Png,
            )
            .is_err()
            {
                crate::log::line(&format!("{other} 转 PNG 失败，只留路径"));
                return None;
            }
            return Some(TurnImageAttachment {
                media_type: "image/png".to_string(),
                data_base64: base64_encode(&png),
                detail: String::new(),
            });
        }
    };
    Some(TurnImageAttachment {
        media_type: media_type.to_string(),
        data_base64: base64_encode(&bytes),
        detail: String::new(),
    })
}

/// 图片字节 → base64（协议里的 `data_base64` 不带 data URL 前缀）。
fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// 排队中的一条消息：原文 + 随它一起走的图片。
struct Queued {
    text: String,
    images: Vec<TurnImageAttachment>,
}
pub struct Desktop {
    backend: Backend,
    chat: Chat,
    composer: String,
    status: String,
    running: bool,
    run_id: Option<String>,
    usage: Usage,
    meta: Meta,
    pending: Option<Pending>,
    /// 启动期错误等需要常驻提示的信息。
    banner: Option<String>,
    /// 任务清单（`todo.updated`）。
    todo: Vec<(String, bool)>,
    /// 生成期间排队的消息（带上随消息走的图片，出队时原样提交）。
    queue: Vec<Queued>,
    /// 提交历史（输入框空着时按上下键翻）与当前翻到的位置。
    history: Vec<String>,
    history_cursor: Option<usize>,
    view: View,
    sessions: Vec<SessionRow>,
    tasks: Vec<TaskRow>,
    approval: String,
    effort: String,
    snapshot: String,
    rename_draft: String,
    /// 设置页当前那一栏。
    settings_tab: SettingsTab,
    /// 设置页其它几栏的数据。
    models: Vec<(String, String, String)>,
    mcp: String,
    skills: Vec<(String, String)>,
    projects: Vec<(String, String, bool)>,
    diagnostics: String,
    /// `[tools]` 开关表（名称, 是否启用）。
    tool_switches: Vec<(String, bool)>,
    /// 提示词附加段的编辑草稿。
    prompt_append: String,
    /// 计划模式（`plan` / `solve` / `programming`，空串表示普通模式）。
    mode: String,
    /// `config.toml` 的段快照（设置页配置栏）。
    config: Vec<ConfigSection>,
    /// 配置栏顶部的说明（沙盒会用上）。
    config_note: String,
    /// 正在编辑的配置行：(点分键, 草稿)。
    config_edit: Option<(String, String)>,
    /// 六份结构化清单里已经拉回来的那几份（按集合名存，切栏不重复拉）。
    entities: Vec<EntityPane>,
    /// 正在编辑的对象表单（同一时刻只开一份）。
    entity_draft: Option<entityview::Draft>,
    /// 上一次写清单的报错（成功时清空）。
    entity_error: String,
    /// 是否有一条清单写入在路上（按钮显示「保存中…」）。
    entity_busy: bool,
    /// 写入成功后是否关掉表单（失败时留着好改）。
    entity_close: bool,
    /// 已经点过一次「删」、等第二次确认的那一条（清单键）。
    entity_pending: Option<String>,
    /// 当前外观；`System` 时由 cpui 跟着 Windows 的深浅色走。
    appearance: Appearance,
    /// 上一帧真正交给 cpui 的外观：只有变了才重设，别每帧重置主题动画。
    appearance_applied: Appearance,
    /// 沙盒网络审批的待决请求：(编号, 目标, 剩余秒数)。
    net: Option<(u64, String, u64)>,
    /// 正在等第二次点击的删除目标（会话 id）。
    pending_delete: Option<String>,
    /// 输入框的历史快照，Ctrl+Z 用。
    undo: Vec<String>,
    /// 上一帧的输入框内容，用来判断这一帧有没有改过（改了才记快照）。
    last_composer: String,
    /// 输入区挂着的附件：拖进来的文件、识别成路径的粘贴内容。
    attach: Vec<Attachment>,
    /// 开机自启是否已登记（读注册表现状）。
    autostart: bool,
    /// 自部署决策服务现状一行（后端给）。
    onejev: String,
    /// 启动期外部服务的日志。
    boot: Vec<String>,
    /// 带 `--minimized` 启动：等托盘挂上就把窗口藏起来（最多等这么多帧）。
    hide_after_tray: u8,
    /// 窗口藏着的时候有结果落地：托盘图标转成包装成「有事等你」的琥珀环。
    tray_attention: bool,
    /// 「已缩到托盘」这句气泡只提示一次，别每次关窗都烦人。
    tray_hinted: bool,
    /// 独立窗口（`--tasks-window`）：不挂托盘、不重复准备外部服务，只当一个视图用。
    standalone: bool,
    /// 在途的权重下载：比例（总量未知时为 None）+ 一行文案，设置页与托盘共用。
    download: Option<(Option<f32>, String)>,
    /// 长文本粘贴的原文（1 起编号）：输入框里只留 `[[粘贴 #n: 1.2k 字]]` 占位，
    /// 提交时才展开——几万字的报错日志塞进输入框会把整个编辑区顶没。
    pastes: Vec<String>,
    /// 刚按过 Ctrl+V 且剪贴板是一大段文本：(原文, 还要等几帧)。
    ///
    /// 输入框里的粘贴是 cpui 自己办的，我们只能在**它落字之后**把那段换成占位符，
    /// 所以这里留几帧重试，而不是当场改。
    pending_paste: Option<(String, u8)>,
    /// 提交时间与起始输出量，用来算 token/s。
    run_started: Option<Instant>,
    output_at_start: u64,
    should_quit: bool,
}

impl Desktop {
    /// `--minimized`：等托盘挂上再藏窗口；托盘起不来就保持可见，别让人打不开。
    pub fn set_start_hidden(&mut self, hidden: bool) {
        self.hide_after_tray = if hidden { 120 } else { 0 };
    }

    pub fn new() -> Desktop {
        Desktop {
            backend: Backend::start(),
            chat: Chat::new(),
            composer: String::new(),
            status: "正在启动内核…".to_string(),
            running: false,
            run_id: None,
            usage: Usage::default(),
            meta: Meta {
                model: "读取配置中".to_string(),
                workspace: "—".to_string(),
                session: String::new(),
                mode: String::new(),
            },
            pending: None,
            banner: None,
            todo: Vec::new(),
            queue: Vec::new(),
            history: Vec::new(),
            history_cursor: None,
            view: View::Chat,
            sessions: Vec::new(),
            tasks: Vec::new(),
            approval: "auto".to_string(),
            effort: "—".to_string(),
            snapshot: String::new(),
            rename_draft: String::new(),
            settings_tab: SettingsTab::Runtime,
            models: Vec::new(),
            mcp: String::new(),
            skills: Vec::new(),
            projects: Vec::new(),
            diagnostics: String::new(),
            tool_switches: Vec::new(),
            prompt_append: String::new(),
            mode: String::new(),
            config: Vec::new(),
            config_note: String::new(),
            config_edit: None,
            entities: Vec::new(),
            entity_draft: None,
            entity_error: String::new(),
            entity_busy: false,
            entity_close: false,
            entity_pending: None,
            appearance: Appearance::System,
            appearance_applied: Appearance::System,
            net: None,
            pending_delete: None,
            undo: Vec::new(),
            last_composer: String::new(),
            attach: Vec::new(),
            autostart: crate::autostart::enabled(),
            onejev: String::new(),
            boot: Vec::new(),
            hide_after_tray: 0,
            tray_attention: false,
            tray_hinted: false,
            standalone: false,
            download: None,
            pastes: Vec::new(),
            pending_paste: None,
            run_started: None,
            output_at_start: 0,
            should_quit: false,
        }
    }

    /// 排空后端更新。
    fn pump(&mut self) {
        for update in self.backend.drain() {
            match update {
                Update::Ready { model, workspace } => {
                    self.meta.model = model.clone();
                    self.meta.workspace = workspace.clone();
                    self.status = "就绪".to_string();
                    crate::log::line(&format!("内核就绪：模型 {model}，工作区 {workspace}"));
                    self.backend.send(Command::LoadSettings);
                    // 启动期外部服务（决策接口 / 抓取接口 / OneJev 自部署）：幂等，已在跑就复用。
                    // 独立窗口只是第二个视图，不重复准备一份。
                    if !self.standalone {
                        self.backend.send(Command::BootServices);
                    }
                }
                Update::Boot { lines, onejev } => {
                    self.onejev = onejev.clone();
                    for line in &lines {
                        crate::log::line(&format!("启动服务 {line}"));
                        self.chat.push_notice(line);
                    }
                    // 自启进托盘时界面是藏着的：启动结果得冒个气泡，否则等于没做。
                    if !lines.is_empty() && !tray::window_visible() {
                        tray::notify("外部服务", &lines[0], Level::Info);
                    }
                    self.boot = lines;
                }
                Update::ModelProgress { ratio, text } => {
                    // 托盘图标本身就是进度环（32 像素画不下字，比例写在悬停提示里）。
                    self.download = Some((ratio, text.clone()));
                    match ratio {
                        Some(ratio) => {
                            tray::set_progress(ratio);
                            tray::set_tip(&format!(
                                "OneJev 权重下载 {}% · {}",
                                (ratio * 100.0).round() as i32,
                                text
                            ));
                        }
                        None => {
                            tray::set_progress(0.0);
                            tray::set_tip(&text);
                        }
                    }
                    tray::pulse(400);
                }
                Update::ModelDone { ok, text } => {
                    self.download = None;
                    tray::set_progress(0.0);
                    tray::set_state(if ok {
                        IconState::Idle
                    } else {
                        IconState::Attention
                    });
                    tray::set_tip("OmniCrawl");
                    if ok {
                        crate::log::line(&format!("权重就绪：{text}"));
                        self.chat.push_notice(&text);
                        // 权重齐了，自部署那一行要重算（可能现在就能起服务）。
                        self.backend.send(Command::LoadDiagnostics);
                        self.backend.send(Command::LoadSettings);
                    } else {
                        crate::log::line(&format!("下载失败：{text}"));
                        self.chat.push_error(&format!("下载失败：{text}"));
                        if !tray::window_visible() {
                            tray::notify("权重下载失败", &brief(&text), Level::Error);
                        }
                    }
                }
                Update::Failed(detail) => {
                    crate::log::line(&format!("失败：{detail}"));
                    self.chat.push_error(&detail);
                    if self.banner.is_none() {
                        self.banner = Some(detail.clone());
                    }
                    self.running = false;
                    self.status = "出错".to_string();
                    if !tray::window_visible() {
                        tray::notify("出错了", &brief(&detail), Level::Error);
                        self.tray_attention = true;
                    }
                }
                Update::Notice(text) => {
                    if text.contains("会话") {
                        self.backend.send(Command::ListSessions);
                    }
                    self.chat.push_notice(&text);
                }
                Update::Started { run_id, session_id } => {
                    self.run_id = Some(run_id);
                    if !session_id.is_empty() {
                        self.meta.session = session_id;
                    }
                    self.running = true;
                    self.status = "生成中".to_string();
                    self.chat.begin_run();
                    self.run_started = Some(Instant::now());
                    self.output_at_start = self.usage.output;
                }
                Update::Event { name, data } => self.apply_event(&name, &data),
                Update::Finished { run_id } => {
                    if self.run_id.as_deref() == Some(run_id.as_str()) {
                        self.run_id = None;
                    }
                    self.running = false;
                    let spent = self
                        .run_started
                        .take()
                        .map(|at| at.elapsed().as_secs_f32())
                        .unwrap_or(0.0);
                    if self.status == "生成中" {
                        self.status = "就绪".to_string();
                    }
                    // 窗口藏在托盘里：跑完得吱一声，不然人根本不知道有结果了。
                    if !tray::window_visible() {
                        tray::notify(
                            "回合结束",
                            &format!("用时 {spent:.0} 秒 · 输出 {} tokens", self.usage.output),
                            Level::Info,
                        );
                        self.tray_attention = true;
                    }
                    // 排队里还有消息就接着发，和 TUI 的排队语义一致。
                    if !self.queue.is_empty() {
                        let next = self.queue.remove(0);
                        self.chat.push_user(&next.text);
                        self.status = "提交中".to_string();
                        self.backend.send(Command::Submit(next.text, next.images));
                    }
                }
                Update::Sessions { rows, current } => {
                    self.sessions = rows;
                    if !current.is_empty() {
                        self.meta.session = current;
                    }
                }
                Update::History(items) => {
                    self.chat.clear();
                    self.todo.clear();
                    for item in items {
                        match item {
                            HistoryItem::User(text) => self.chat.push_user(&text),
                            HistoryItem::Assistant(text) => self.chat.push_assistant(&text),
                            HistoryItem::Tool {
                                id,
                                name,
                                ok,
                                output,
                            } => {
                                self.chat.tool_started(
                                    &id,
                                    if name.is_empty() { "tool" } else { &name },
                                    Value::Object(Default::default()),
                                );
                                self.chat.tool_finished(&id, ok, &output);
                            }
                        }
                    }
                    self.backend.send(Command::ListSessions);
                }
                Update::Settings {
                    approval,
                    effort,
                    model,
                    snapshot,
                } => {
                    self.approval = approval;
                    self.effort = effort;
                    if !model.is_empty() {
                        self.meta.model = model;
                    }
                    self.snapshot = snapshot;
                }
                Update::Tasks(rows) => self.tasks = rows,
                Update::Renamed(title) => {
                    self.chat
                        .push_notice(&format!("会话已重命名为「{title}」。"));
                    self.backend.send(Command::ListSessions);
                }
                Update::Models(rows) => self.models = rows,
                Update::Mcp(text) => self.mcp = text,
                Update::Skills(rows) => self.skills = rows,
                Update::Projects(rows) => self.projects = rows,
                Update::Diagnostics(text) => self.diagnostics = text,
                Update::ToolSwitches(rows) => self.tool_switches = rows,
                Update::PromptAppend(text) => self.prompt_append = text,
                Update::Mode(mode) => {
                    self.meta.mode = mode.clone();
                    self.mode = mode;
                }
                Update::NetApproval(pending) => self.net = pending,
                Update::Config(sections) => self.config = sections,
                Update::SandboxNote(note) => self.config_note = note,
                Update::Entity(pane) => {
                    // 同集合的旧快照直接换掉：清单是一整份，不做增量合并。
                    match self
                        .entities
                        .iter_mut()
                        .find(|item| item.collection == pane.collection)
                    {
                        Some(slot) => *slot = pane,
                        None => self.entities.push(pane),
                    }
                    self.entity_busy = false;
                    self.entity_error.clear();
                    if self.entity_close {
                        self.entity_draft = None;
                        self.entity_close = false;
                    }
                }
                Update::EntityFailed(message) => {
                    self.entity_busy = false;
                    self.entity_close = false;
                    self.entity_error = message;
                }
                // 只有 `--probe` 会发这条；正常运行期不该有界面消费它。
                Update::ReviewProbe(line) => eprintln!("{line}"),
            }
        }
    }

    /// 公开事件 → 界面状态（事件名与 `docs/API.md` 一致）。
    fn apply_event(&mut self, name: &str, data: &Value) {
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or("");
        match name {
            "assistant.delta" => self.chat.append_delta(text("delta")),
            // 下面四条只在嵌入模式（`stream_partials`）出现，见 `docs/API.md` 的可选事件。
            "assistant.reasoning" => self.chat.append_reasoning(text("delta")),
            "tool.call_started" => {
                self.chat
                    .tool_call_started(text("tool_call_id"), text("tool"))
            }
            "tool.call_arguments" => self.chat.tool_arguments(text("tool_call_id"), text("delta")),
            "tool.output" => {
                let ok = data.get("ok").and_then(Value::as_bool);
                self.chat.tool_output(text("tool_call_id"), ok, text("output"));
            }
            "tool.started" => {
                let tool = text("tool");
                if !tool.is_empty() {
                    let arguments = data
                        .get("arguments")
                        .cloned()
                        .unwrap_or(Value::Object(Default::default()));
                    self.chat
                        .tool_started(text("tool_call_id"), tool, arguments);
                }
            }
            "tool.completed" => {
                let ok = data.get("ok").and_then(Value::as_bool).unwrap_or(false);
                self.chat
                    .tool_finished(text("tool_call_id"), ok, text("output"));
            }
            "todo.updated" => {
                self.todo.clear();
                if let Some(items) = data.get("todos").and_then(Value::as_array) {
                    for item in items {
                        let step = item
                            .get("step")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let completed = item
                            .get("completed")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if !step.is_empty() {
                            self.todo.push((step, completed));
                        }
                    }
                }
            }
            "run.completed" => {
                self.chat.finish(text("result"));
                self.status = "就绪".to_string();
                self.todo.clear();
                self.usage.rate = None;
            }
            "run.failed" => {
                let message = match text("message") {
                    "" => "生成任务失败。",
                    other => other,
                };
                self.chat.push_error(message);
                crate::log::line(&format!("回合失败：{message}"));
                self.status = "出错".to_string();
            }
            "run.cancelled" => {
                self.chat.push_notice("已取消本次生成。");
                self.status = "就绪".to_string();
            }
            "status.changed" => {
                let message = text("message");
                if !message.is_empty() {
                    self.status = message.to_string();
                }
            }
            "usage.updated" => {
                self.usage.input = data
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.usage.output = data
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(started) = self.run_started {
                    let seconds = started.elapsed().as_secs_f32();
                    let produced = self.usage.output.saturating_sub(self.output_at_start) as f32;
                    if seconds > 0.3 {
                        self.usage.rate = Some(produced / seconds);
                    }
                }
            }
            "confirmation.required" => {
                let total = data
                    .get("timeout_seconds")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.pending = Some(Pending::Confirm {
                    confirmation_id: text("confirmation_id").to_string(),
                    tool: text("tool").to_string(),
                    arguments: data
                        .get("arguments")
                        .cloned()
                        .unwrap_or(Value::Object(Default::default())),
                    deadline: if total > 0 {
                        Some(Instant::now() + Duration::from_secs(total))
                    } else {
                        None
                    },
                    total,
                });
                // 藏着窗口时来了审批：不冒气泡就等于把这一轮卡死在那儿。
                if !tray::window_visible() {
                    tray::notify(
                        "需要你确认",
                        &format!("工具 {} 等你批准，超时按拒绝算。", text("tool")),
                        Level::Warning,
                    );
                    self.tray_attention = true;
                }
            }
            "ask_user.required" => {
                let options = data
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                self.pending = Some(Pending::Question {
                    question_id: text("question_id").to_string(),
                    kind: text("kind").to_string(),
                    question: text("question").to_string(),
                    options,
                    draft: String::new(),
                });
                if !tray::window_visible() {
                    tray::notify("需要你回答", &brief(text("question")), Level::Warning);
                    self.tray_attention = true;
                }
            }
            "subagent.batch.started" | "subagent.task.started" => {
                self.chat.push_notice("子代理已启动，可在「任务」里查看。");
            }
            "subagent.batch.finished" | "subagent.task.finished" => {
                self.chat.push_notice("子代理已收尾。");
            }
            _ => {}
        }
    }

    /// 键盘快捷键：Ctrl+Enter 发送、Ctrl+Z 撤回输入、Esc 取消 / 返回、空输入框里上下键翻历史。
    fn shortcuts(&mut self, ui: &mut Ui<'_>) {
        // 关窗被托盘截住了，键盘上得留一条真正退出的路。
        if ui.shortcut_pressed(Shortcut::new('q').ctrl()) {
            crate::tray::request_quit();
            self.should_quit = true;
            return;
        }
        if ui.shortcut_pressed(Shortcut::new(Key::Enter).ctrl()) {
            self.submit();
        }
        if ui.shortcut_pressed(Shortcut::new('z').ctrl()) {
            if let Some(previous) = self.undo.pop() {
                self.composer = previous;
                self.last_composer = self.composer.clone();
            }
        }
        if ui.key_pressed(Key::Escape) {
            if self.pending.is_some() {
                self.pending = None;
            } else if self.running {
                self.backend.send(Command::Cancel);
            } else if self.view != View::Chat {
                self.view = View::Chat;
            }
        }
        // 只有输入框空着才抢上下键：里面有字时那是光标移动。
        if self.view == View::Chat && self.composer.trim().is_empty() && !self.history.is_empty() {
            if ui.key_pressed(Key::Up) {
                self.history_cursor = Some(match self.history_cursor {
                    None => self.history.len() - 1,
                    Some(0) => 0,
                    Some(index) => index - 1,
                });
                if let Some(index) = self.history_cursor {
                    self.composer = self.history[index].clone();
                }
            }
            if ui.key_pressed(Key::Down) {
                match self.history_cursor {
                    Some(index) if index + 1 < self.history.len() => {
                        self.history_cursor = Some(index + 1);
                        self.composer = self.history[index + 1].clone();
                    }
                    Some(_) => {
                        self.history_cursor = None;
                        self.composer.clear();
                    }
                    None => {}
                }
            }
        }
    }

    /// 往输入区挂一个附件；重复路径不重复挂，编号永远连号。
    fn push_attachment(&mut self, path: PathBuf) {
        if self.attach.iter().any(|item| item.path == path) {
            return;
        }
        let index = self.attach.len() + 1;
        self.attach.push(Attachment::new(index, path));
        crate::log::line(&format!("附加文件：{}", self.attach[index - 1].path.display()));
    }

    /// 附件里的图片 → 视觉通道载荷：视觉只吃 png/jpeg/webp，
    /// 所以 bmp/gif 之类先解码再转 PNG；单张超过 8 MB 只留路径（别把请求顶爆）。
    fn pending_images(&self) -> Vec<TurnImageAttachment> {
        let images: Vec<TurnImageAttachment> = self
            .attach
            .iter()
            .filter(|item| item.kind == attach::Kind::Image)
            .filter_map(|item| vision_payload(&item.path))
            .collect();
        if !images.is_empty() {
            crate::log::line(&format!("随消息上传 {} 张图片", images.len()));
        }
        images
    }
    /// 附件图例：`#1 = C:\a\b.png`。正文保持用户原样，路径按编号补在后面，
    /// 模型与工具都按路径取文件——和 TUI 的 `[ #1 ]` 记号是同一套口径。
    fn attachment_legend(&self) -> String {
        if self.attach.is_empty() {
            return String::new();
        }
        let mut legend = String::new();
        for item in &self.attach {
            legend.push_str(&format!("\n#{} = {}", item.index, item.path.display()));
        }
        legend
    }

    /// `--tasks-window`：独立窗口只当一个视图用，不重复准备外部服务。
    pub fn set_standalone(&mut self, standalone: bool) {
        self.standalone = standalone;
    }

    /// 直接落在某一页（独立窗口用）。
    pub fn set_view(&mut self, view: View) {
        self.view = view;
        match view {
            View::Sessions => self.backend.send(Command::ListSessions),
            View::Settings => self.load_settings_tab(self.settings_tab),
            View::Tasks => self.backend.send(Command::LoadTasks),
            View::Chat => {}
        }
    }

    /// 另起一个本程序的进程，只显示任务页：cpui 一个进程一个窗口，
    /// 「独立窗口」只能这么实现（TUI 那边是 `CREATE_NEW_CONSOLE`，同一个意思）。
    fn open_tasks_window(&mut self) {
        let exe = std::env::current_exe();
        let Ok(exe) = exe else {
            self.chat.push_error("找不到本程序路径，开不了独立窗口。");
            return;
        };
        // 独立窗口不再挂托盘、不再走开机自启那套：它只是个视图。
        let spawned = std::process::Command::new(exe)
            .arg("--tasks-window")
            .arg("--no-tray")
            .spawn();
        match spawned {
            Ok(child) => {
                crate::log::line(&format!("打开任务独立窗口：pid {}", child.id()));
                self.chat.push_notice("已另开一个窗口显示任务。");
            }
            Err(error) => self
                .chat
                .push_error(&format!("开独立窗口失败：{error}")),
        }
    }
    /// 剪贴板里是文件/图片就直接挂成附件，是一大段文本就折成占位符。
    ///
    /// cpui 的输入框自己会处理 `Ctrl+V` 的文本粘贴，所以这里只「加料」不「拦截」：
    /// 附件那一支它根本粘不出来（剪贴板里没有文本），文本那一支随后由 `settle_paste()` 折起来。
    fn paste_from_clipboard(&mut self) {
        match crate::clipboard::read() {
            crate::clipboard::Payload::Files(paths) => {
                for path in paths {
                    self.push_attachment(path);
                }
            }
            crate::clipboard::Payload::Image(path) => {
                crate::log::line(&format!("剪贴板图片落盘：{}", path.display()));
                self.push_attachment(path);
            }
            crate::clipboard::Payload::Text(text) if text.chars().count() >= PASTE_FOLD_CHARS => {
                self.pending_paste = Some((text, 3));
            }
            _ => {}
        }
    }

    /// 占位符：`[[粘贴 #2: 1200 字]]`。提交时按同一串还原。
    fn paste_marker(&self, index: usize, text: &str) -> String {
        paste_marker(index, text)
    }

    /// 输入框已经把粘贴落进来了？落进来就把那一段换成占位符。
    ///
    /// 每帧试一次、最多三帧：cpui 什么时候把文本塞进去不是我们能定的。
    fn settle_paste(&mut self, ui: &mut Ui<'_>) {
        let Some((text, tries)) = self.pending_paste.take() else {
            return;
        };
        if let Some(at) = self.composer.rfind(text.as_str()) {
            let marker = self.paste_marker(self.pastes.len() + 1, &text);
            let length = text.chars().count();
            self.composer.replace_range(at..at + text.len(), &marker);
            self.pastes.push(text);
            crate::log::line(&format!("长文本折叠：{length} 字"));
            return;
        }
        if tries > 1 {
            self.pending_paste = Some((text, tries - 1));
            // 空闲时本来不画帧，等不到下一帧就永远折不上了。
            ui.request_repaint();
        }
    }

    /// 提交前把占位符展开回原文。
    fn expand_pastes(&self, text: &str) -> String {
        expand_pastes(text, &self.pastes)
    }

    /// 提交输入框内容：命令直接执行，普通消息在生成期间进队列。
    fn submit(&mut self) {
        // 先展开粘贴占位符，再按老规矩处理命令与附件图例。
        if !self.pastes.is_empty() {
            let expanded = self.expand_pastes(self.composer.trim());
            self.composer = expanded;
            self.pastes.clear();
        }
        let mut text = self.composer.trim().to_string();
        if text.is_empty() {
            return;
        }
        // 命令不吃附件图例（`/review src` 这类参数不能被路径串味）。
        if !text.starts_with('/') {
            text.push_str(&self.attachment_legend());
        }
        self.composer.clear();
        self.attach.clear();
        self.history_cursor = None;
        crate::log::line(&format!("提交 {} 字", text.chars().count()));
        if text.starts_with('/') {
            self.run_command(&text);
            return;
        }
        // 同一条连着发两次只记一次，和 TUI 的历史一样。
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            if self.history.len() > 200 {
                self.history.remove(0);
            }
        }
        let images = self.pending_images();
        if self.running {
            self.queue.push(Queued { text, images });
            return;
        }
        self.chat.push_user(&text);
        self.status = "提交中".to_string();
        self.backend.send(Command::Submit(text, images));
    }

    /// 执行一条斜杠命令。
    fn run_command(&mut self, text: &str) {
        match commands::parse(text) {
            Action::New => {
                self.backend.send(Command::NewSession);
                self.view = View::Chat;
            }
            Action::Sessions => {
                self.backend.send(Command::ListSessions);
                self.view = View::Sessions;
            }
            Action::Rename(title) => {
                self.rename_draft = title.clone();
                self.backend.send(Command::Rename(title));
            }
            Action::Compact => self.backend.send(Command::Compact),
            Action::Undo => self.backend.send(Command::Undo),
            Action::Archive => {
                self.backend.send(Command::Archive);
                self.view = View::Chat;
            }
            Action::Approval(mode) => {
                self.approval = mode.clone();
                self.backend.send(Command::SetApproval(mode));
            }
            Action::Effort(level) => {
                self.effort = level.clone();
                self.backend.send(Command::SetEffort(level));
            }
            Action::Tasks => {
                self.backend.send(Command::LoadTasks);
                self.view = View::Tasks;
            }
            Action::Settings => {
                self.settings_tab = SettingsTab::Runtime;
                self.load_settings_tab(SettingsTab::Runtime);
                self.view = View::Settings;
            }
            Action::OpenSettings(tab) => {
                self.settings_tab = tab;
                self.load_settings_tab(tab);
                self.view = View::Settings;
            }
            Action::Mode(mode) => self.backend.send(Command::EnterMode(mode)),
            Action::ExitMode => self.backend.send(Command::ExitMode),
            Action::Resume(id) => {
                self.backend.send(Command::SwitchSession(id));
                self.view = View::Chat;
            }
            Action::CleanMemory => self.backend.send(Command::CleanMemory),
            Action::Review(scope) => {
                if self.running {
                    self.chat
                        .push_notice("当前回合还在跑，等它结束再发起评审。");
                } else {
                    self.chat
                        .push_notice(&format!("开始评审{}…", if scope.is_empty() {
                            "未提交改动".to_string()
                        } else {
                            format!("范围 {scope}")
                        }));
                    self.backend.send(Command::Review(scope));
                }
            }
            Action::History => {
                if self.history.is_empty() {
                    self.chat.push_notice("还没有提交过消息。");
                } else {
                    let mut lines = String::from("最近提交：\n");
                    for (index, item) in self
                        .history
                        .iter()
                        .rev()
                        .take(10)
                        .enumerate()
                    {
                        lines.push_str(&format!("{}. {item}\n", index + 1));
                    }
                    self.chat.push_notice(lines.trim_end());
                }
            }
            Action::Clear => {
                self.chat.clear();
                self.todo.clear();
            }
            Action::Help => {
                let mut lines = String::from("可用命令：\n");
                for item in commands::LIST {
                    lines.push_str(&format!("{}  —  {}\n", item.name, item.hint));
                }
                self.chat.push_notice(lines.trim_end());
            }
            Action::Quit => self.should_quit = true,
            Action::Blocked(why) => self.chat.push_notice(&why),
            Action::Usage(usage) => self.chat.push_notice(&format!("用法：{usage}")),
        }
    }

    /// 按分栏去后端要数据（切栏、刷新、`/mcp` 这类直达命令共用一份映射）。
    fn load_settings_tab(&self, tab: SettingsTab) {
        self.backend.send(match tab {
            SettingsTab::Runtime => Command::LoadSettings,
            SettingsTab::Models => Command::LoadModels,
            SettingsTab::Tools => Command::LoadToolSwitches,
            SettingsTab::Prompt => Command::LoadPromptAppend,
            SettingsTab::Mcp => Command::LoadMcp,
            SettingsTab::Skills => Command::LoadSkills,
            SettingsTab::Projects => Command::LoadProjects,
            SettingsTab::Diagnostics => Command::LoadDiagnostics,
            // 配置栏一律先要整份快照，再按需补一段状态说明（沙盒才有）。
            SettingsTab::Config(_) => Command::LoadConfig,
            // 对象栏：一份清单一次读完（字段表随清单一起回来）。
            SettingsTab::Entities(collection) => Command::LoadEntity(collection.to_string()),
        });
        if let SettingsTab::Config("sandbox") = tab {
            self.backend.send(Command::LoadSandbox);
        }
    }

    /// 审批与提问的弹层。
    fn dialogs(&mut self, ui: &mut Ui<'_>) {
        // 网络审批优先：沙盒里的命令正卡在连接上等这一句回答，超时即失败。
        if let Some((id, target, remaining)) = self.net.clone() {
            if !ui.is_dialog_open("net") {
                ui.open_dialog("net");
            }
            let mut answer = None;
            let _ = ui
                .dialog("net")
                .title("沙盒内程序要联网")
                .children(|ui| {
                    ui.text(target.as_str()).mono().text_sm();
                    ui.text(format_args!("还有 {remaining} 秒，超时按拒绝处理。"))
                        .text_sm()
                        .muted();
                    ui.text("这条连接来自沙盒里跑的命令，放行只影响这一次请求。")
                        .text_sm()
                        .muted();
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui.button("拒绝").clicked() {
                            answer = Some(false);
                        }
                        if ui.button("放行").primary().clicked() {
                            answer = Some(true);
                        }
                    });
                });
            if let Some(approved) = answer {
                self.backend.send(Command::AnswerNet { id, approved });
                self.net = None;
                ui.close_dialog("net");
                self.chat.push_notice(&if approved {
                    format!("已放行沙盒内网络连接 {target}")
                } else {
                    format!("已拒绝沙盒内网络连接 {target}")
                });
            }
            return;
        }
        if ui.is_dialog_open("net") {
            ui.close_dialog("net");
        }
        if self.pending.is_none() {
            if ui.is_dialog_open("confirm") {
                ui.close_dialog("confirm");
            }
            if ui.is_dialog_open("question") {
                ui.close_dialog("question");
            }
            return;
        }
        // 先取出来：弹层里要发命令，留着 `&mut self.pending` 会和 `self.backend` 打架。
        let Some(mut pending) = self.pending.take() else {
            return;
        };
        let mut resolved = false;

        match &mut pending {
            Pending::Confirm {
                confirmation_id,
                tool,
                arguments,
                deadline,
                total,
            } => {
                if !ui.is_dialog_open("confirm") {
                    ui.open_dialog("confirm");
                }
                // 倒计时到点就按超时拒绝：内核那边也会拒，界面不能留一个点不动的按钮。
                let remaining = deadline
                    .map(|at| at.saturating_duration_since(Instant::now()).as_secs())
                    .unwrap_or(0);
                let expired = deadline.is_some() && remaining == 0;
                let mut approved_clicked: Option<bool> = None;
                let _ = ui.dialog("confirm").title("需要确认").children(|ui| {
                    ui.text(format_args!("工具 {tool} 请求执行")).w_fill();
                    if *total > 0 {
                        ui.text(format_args!(
                            "{}（{remaining} 秒后按超时拒绝）",
                            if expired {
                                "已超时"
                            } else {
                                "等待你的决定"
                            }
                        ))
                        .text_sm()
                        .muted();
                    }
                    crate::toolcard::approval_preview(ui, tool, arguments);
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui.button("拒绝").clicked() {
                            approved_clicked = Some(false);
                        }
                        if ui.button("允许").primary().clicked() {
                            approved_clicked = Some(true);
                        }
                    });
                });
                if let Some(approved) = approved_clicked {
                    self.backend.send(Command::Confirm {
                        run_id: self.run_id.clone().unwrap_or_default(),
                        confirmation_id: confirmation_id.clone(),
                        approved,
                    });
                    resolved = true;
                } else if expired {
                    self.backend.send(Command::Confirm {
                        run_id: self.run_id.clone().unwrap_or_default(),
                        confirmation_id: confirmation_id.clone(),
                        approved: false,
                    });
                    self.chat.push_notice("审批超时，已按拒绝处理。");
                    resolved = true;
                } else if deadline.is_some() {
                    // 倒计时每秒都在变，得让界面继续画。
                    ui.request_repaint();
                }
            }
            Pending::Question {
                question_id,
                kind,
                question,
                options,
                draft,
            } => {
                if !ui.is_dialog_open("question") {
                    ui.open_dialog("question");
                }
                let slot: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
                let has_options = !options.is_empty();
                let _ = ui.dialog("question").title("需要你的回答").children(|ui| {
                    ui.text(question.as_str()).w_fill();
                    if has_options {
                        ui.text("请选择一项").text_sm().muted();
                        // 选项是「点了就答」的动作，所以仍是按钮；统一铺满宽度，
                        // 否则长短不一的按钮会左一个右一个地缩在对话框里。
                        for option in options.iter() {
                            if ui.button(option.clone()).w_fill().clicked() {
                                *slot.borrow_mut() = Some(option.clone());
                            }
                        }
                    }
                    if *kind == "text" || !has_options {
                        let _ = ui.text_input(draft).placeholder("输入回答后提交");
                        if ui.button("提交").primary().clicked() {
                            *slot.borrow_mut() = Some(draft.clone());
                        }
                    }
                });
                if let Some(answer) = slot.into_inner() {
                    self.backend.send(Command::Answer {
                        run_id: self.run_id.clone().unwrap_or_default(),
                        question_id: question_id.clone(),
                        answer,
                    });
                    resolved = true;
                }
            }
        }

        if resolved {
            ui.close_dialog("confirm");
            ui.close_dialog("question");
        } else {
            self.pending = Some(pending);
        }
    }

    /// 托盘菜单抛回来的动作：在界面这一帧执行（托盘线程改不了界面状态）。
    fn apply_tray_actions(&mut self) {
        for action in tray::take_actions() {
            match action {
                tray::Action::NewSession => {
                    self.backend.send(Command::NewSession);
                    self.view = View::Chat;
                    self.chat.push_notice("托盘菜单：已新建会话");
                    crate::log::line("托盘菜单：新建会话");
                }
                tray::Action::CancelRun => {
                    if self.running {
                        self.backend.send(Command::Cancel);
                        crate::log::line("托盘菜单：停止当前回合");
                    }
                }
            }
        }
    }

    /// 每帧把「现在是什么状态」播给托盘：图标、悬停提示、菜单项的灰度。
    ///
    /// 全都走「先比较再发送」，同一状态重复调用不发消息，所以每帧调不心疼。
    fn sync_tray(&mut self) {
        if !tray::ready() {
            return;
        }
        tray::set_running(self.running);
        // 窗口露出来就算「看过了」，琥珀环退回常亮。
        if self.tray_attention && tray::window_visible() {
            self.tray_attention = false;
        }
        let state = if self.running {
            IconState::Busy
        } else if self.tray_attention {
            IconState::Attention
        } else {
            IconState::Idle
        };
        tray::set_state(state);
        if self.running {
            if self.queue.is_empty() {
                tray::set_tip("OmniCrawl Desktop · 生成中");
            } else {
                tray::set_tip(&format!(
                    "OmniCrawl Desktop · 生成中 · 排队 {} 条",
                    self.queue.len()
                ));
            }
        } else if self.tray_attention {
            tray::set_tip("OmniCrawl Desktop · 有新结果，点开看看");
        } else {
            tray::set_tip("OmniCrawl Desktop · 就绪");
        }
    }
}

/// 长文本占位符。同一段文本、同一个编号永远得到同一串，提交时才对得回去。
fn paste_marker(index: usize, text: &str) -> String {
    format!("[[粘贴 #{index}: {} 字]]", text.chars().count())
}

/// 把输入框里的占位符换回原文（按编号顺序展开，互不干扰）。
fn expand_pastes(text: &str, pastes: &[String]) -> String {
    let mut expanded = text.to_string();
    for (index, body) in pastes.iter().enumerate() {
        let marker = paste_marker(index + 1, body);
        if expanded.contains(&marker) {
            expanded = expanded.replace(&marker, body);
        }
    }
    expanded
}
/// 气泡里塞不下整段错误：取第一行、掐到 120 字。
fn brief(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() <= 120 {
        return line.to_string();
    }
    let mut cut: String = line.chars().take(120).collect();
    cut.push('…');
    cut
}

/// 无窗口自检：起后端、等内核握手（或失败），打印结果后让 `Backend` 自行收尾。
///
/// 退出码：0 就绪、1 启动失败、2 超时。
pub fn probe() -> i32 {
    let backend = Backend::start_ephemeral();
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut ready = false;
    while Instant::now() < deadline {
        for update in backend.drain() {
            match update {
                Update::Ready { model, workspace } => {
                    println!("内核就绪：模型 {model}，工作区 {workspace}");
                    ready = true;
                }
                Update::Failed(detail) => {
                    eprintln!("启动失败：{detail}");
                    return 1;
                }
                Update::Notice(text) => println!("{text}"),
                _ => {}
            }
        }
        if ready {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !ready {
        eprintln!("60 秒内没有等到内核握手");
        return 2;
    }
    // 内核起来之后再走一遍设置页真正依赖的两条读路径：配置段快照与沙盒状态。
    // 这两条读的是真实 `config.toml`，握手成功不代表它们能用。
    backend.send(Command::LoadConfig);
    backend.send(Command::LoadSandbox);
    backend.send(Command::ProbeReview);
    // 对象栏：六份清单各读一遍（字段表与行一起回来），验「清单 → 载荷 → 界面」这条链。
    for collection in ["models", "channels", "embeddings", "rerank", "decisions", "tts"] {
        backend.send(Command::LoadEntity(collection.to_string()));
    }
    // 启动期外部服务（决策接口 / 抓取接口 / OneJev）：没启用就静默，启用即真拉起。
    backend.send(Command::BootServices);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut sections: Option<usize> = None;
    let mut sandbox = false;
    let mut review = false;
    let mut boot = false;
    let mut entities = 0usize;
    while Instant::now() < deadline && (sections.is_none() || !sandbox || !review || !boot || entities < 6) {
        for update in backend.drain() {
            match update {
                Update::Config(rows) => {
                    let total: usize = rows.iter().map(|section| section.rows.len()).sum();
                    println!("配置段 {} 个，共 {} 行", rows.len(), total);
                    sections = Some(rows.len());
                }
                Update::SandboxNote(note) => {
                    println!("沙盒：{}", note.lines().next().unwrap_or(""));
                    sandbox = true;
                }
                Update::ReviewProbe(line) => {
                    println!("{line}");
                    review = true;
                }
                Update::Boot { lines, onejev } => {
                    for line in lines {
                        println!("启动服务 {line}");
                    }
                    println!("自部署：{onejev}");
                    boot = true;
                }
                Update::Entity(pane) => {
                    println!(
                        "清单 {}：{} 条，{} 个字段",
                        pane.collection,
                        pane.rows.len(),
                        pane.fields.len()
                    );
                    entities += 1;
                }
                Update::EntityFailed(detail) => {
                    eprintln!("读清单失败：{detail}");
                    entities += 1;
                }
                Update::Failed(detail) => {
                    eprintln!("启动失败：{detail}");
                    return 1;
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if sections.is_none() {
        eprintln!("10 秒内没有读到配置段");
        return 2;
    }
    0
}

/// 进程内内核自检：起服务 → 连建两次会话（每次都要重起一次内核）→ 收尾。
///
/// 产品化之后内核不再是旁边的 `omnicrawl.exe`，而是本进程里的一条管道 + 一个线程；
/// 「切换会话 / 换工作区 = 重起内核」这条路径最容易坏（管道要换新、就绪回调要再来一遍），
/// 而这在界面上要点好几下才触发。这条自检不开窗口，退出码 0 表示两次重起都拿到了新会话。
pub fn kernel_selftest() -> i32 {
    let backend = Backend::start_ephemeral();
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut ready = false;
    while Instant::now() < deadline {
        for update in backend.drain() {
            match update {
                Update::Ready { model, .. } => {
                    println!("内核就绪：模型 {model}");
                    ready = true;
                }
                Update::Failed(detail) => {
                    eprintln!("启动失败：{detail}");
                    return 1;
                }
                _ => {}
            }
        }
        if ready {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !ready {
        eprintln!("60 秒内没有等到内核握手");
        return 2;
    }

    let mut ids: Vec<String> = Vec::new();
    for round in 1..=2 {
        backend.send(Command::NewSession);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut created: Option<String> = None;
        while Instant::now() < deadline && created.is_none() {
            for update in backend.drain() {
                // 成功与失败都走 Notice：失败的文案不是「已新建会话 …」那个前缀。
                if let Update::Notice(text) = update {
                    match text.strip_prefix("已新建会话 ") {
                        Some(id) => created = Some(id.trim().to_string()),
                        None => eprintln!("第 {round} 次新建会话报错：{text}"),
                    }
                }
            }
            if created.is_none() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        match created {
            Some(id) => {
                println!("第 {round} 次新建会话：{id}");
                ids.push(id);
            }
            None => {
                eprintln!("第 {round} 次新建会话没有拿到会话 ID（内核没能重起）");
                return 3;
            }
        }
    }
    if ids[0] == ids[1] {
        eprintln!("两次新建拿到同一个会话 {}：会话没有真的换", ids[0]);
        return 4;
    }
    println!("内核重起正常：{} → {}", ids[0], ids[1]);
    0
}

impl App for Desktop {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // 外观只在真的换了时才写回：每帧 set 一次会把主题淡入淡出反复重启。
        if self.appearance != self.appearance_applied {
            ui.set_appearance(self.appearance);
            self.appearance_applied = self.appearance;
        }
        // 每帧登记唤醒器：后台线程推完事件就请求一帧，空闲时一帧都不画。
        self.backend.send(Command::Waker(ui.waker()));
        // 托盘线程也要一只：菜单里「新建会话 / 停止回合」得把界面叫醒才办得了。
        tray::attach_waker(ui.waker());
        // 自启的实例（`--minimized`）：cpui 没有「以隐藏状态创建窗口」的开关，只能等窗口
        // 与托盘都真的就绪再藏。托盘迟迟起不来就放弃隐藏——宁可多一个窗口，也别让人打不开。
        if self.hide_after_tray > 0 {
            if crate::tray::ready() {
                crate::tray::hide_main();
                self.hide_after_tray = 0;
            } else {
                // 空闲时本来一帧都不画，倒计时会卡住：主动要一帧。
                ui.request_repaint();
                self.hide_after_tray -= 1;
            }
        }
        self.pump();
        self.apply_tray_actions();
        self.sync_tray();
        // 生成中要让图标一直转：界面空闲时本来不画帧，这里按 80ms 排一次叫醒。
        if self.running {
            tray::pulse(80);
        }
        self.shortcuts(ui);

        // 拖进窗口的文件：cpui 每帧结束会清掉 `dropped`，这里拿到的就是这一帧新丢进来的。
        for path in ui.dropped_files().to_vec() {
            self.push_attachment(path);
        }
        // Ctrl+V：剪贴板里若是文件或位图，cpui 的输入框根本粘不出来（那里没有文本），
        // 只有我们自己读 Win32 剪贴板才知道。文本仍交给输入框，长的那段稍后折叠。
        if ui.shortcut_pressed(Shortcut::new('v').ctrl()) {
            self.paste_from_clipboard();
        }

        if self.should_quit {
            ui.quit();
            return;
        }

        let theme = ui.theme();
        let mut next_view: Option<View> = None;
        let mut cancel = false;
        let mut send = false;
        let mut picked: Option<String> = None;
        let mut sessions_action = SessionsAction::None;
        let mut settings_action = SettingsAction::None;
        let mut tasks_action = TasksAction::None;

        {
            let Desktop {
                composer,
                status,
                running,
                usage,
                meta,
                banner,
                todo,
                queue,
                view,
                sessions,
                tasks,
                approval,
                effort,
                snapshot,
                rename_draft,
                settings_tab,
                models,
                mcp,
                skills,
                projects,
                diagnostics,
                tool_switches,
                prompt_append,
                config,
                config_note,
                config_edit,
                entities,
                entity_draft,
                entity_error,
                entity_busy,
                entity_pending,
                pending_delete,
                chat,
                attach,
                autostart,
                onejev,
                download,
                boot,
                appearance,
                ..
            } = self;

            ui.column().fill().bg(theme.background).children(|ui| {
                // 提示条先拷一份：闭包里要读文本，又要能把它关掉，直接借 banner 会打架。
                if let Some(text) = banner.clone() {
                    let mut dismiss = false;
                    ui.container(cpui::Style::column().w_fill().px(16).py(8))
                        .children(|ui| {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                // 一条通栏 `alert`：红底、警示图标、可读的红字都在组件里，
                                // 这边只剩「关掉它」这个按钮。`alert` 自己 `w_fill`，
                                // 放在行里就会吃掉按钮之外的全部宽度。
                                let _ = ui.alert(text.as_str()).danger();
                                if ui.button("知道了").small().link().clicked() {
                                    dismiss = true;
                                }
                            });
                        });
                    if dismiss {
                        *banner = None;
                    }
                }

                ui.row().fill().children(|ui| {
                    if let Some(target) = ui::sidebar(ui, meta, usage, todo, *running, *view) {
                        next_view = Some(target);
                    }
                    ui.column().fill().children(|ui| {
                        if ui::header(ui, meta, status.as_str(), *running, approval) {
                            cancel = true;
                        }
                        match *view {
                            View::Chat => {
                                chatview::transcript(ui, chat, *status == "正在启动内核…");
                                let palette = commands::candidates(composer.as_str())
                                    .into_iter()
                                    .map(|item| (item.name, item.hint))
                                    .collect::<Vec<_>>();
                                let queue_rows = queue.iter().map(|item| item.text.clone()).collect::<Vec<_>>();
                                let (wants_send, picked_cmd) = chatview::composer(
                                    ui,
                                    composer,
                                    *running,
                                    &queue_rows,
                                    &palette,
                                    attach,
                                );
                                send = wants_send;
                                picked = picked_cmd;
                            }
                            View::Sessions => {
                                let rows = sessions
                                    .iter()
                                    .map(|row| {
                                        (
                                            row.id.clone(),
                                            row.title.clone(),
                                            row.updated.clone(),
                                            row.messages,
                                            row.current,
                                        )
                                    })
                                    .collect::<Vec<_>>();
                                sessions_action = views::sessions(
                                    ui,
                                    &rows,
                                    rename_draft,
                                    pending_delete.as_deref(),
                                );
                            }
                            View::Settings => {
                                let mut data = views::SettingsData {
                                    tab: *settings_tab,
                                    approval: approval.as_str(),
                                    effort: effort.as_str(),
                                    model: meta.model.as_str(),
                                    snapshot: snapshot.as_str(),
                                    mcp: mcp.as_str(),
                                    diagnostics: diagnostics.as_str(),
                                    models,
                                    skills,
                                    projects,
                                    tool_switches,
                                    prompt_append,
                                    config,
                                    config_note: config_note.as_str(),
                                    config_edit,
                                    entities: entities.as_slice(),
                                    entity_draft,
                                    entity_error: entity_error.as_str(),
                                    entity_busy: *entity_busy,
                                    entity_pending,
                                    tray: if !crate::tray::enabled() {
                                        "已关闭（--no-tray）"
                                    } else {
                                        match crate::tray::state() {
                                            crate::tray::STATE_READY => {
                                                "已挂到通知区（左键显隐 · 右键直达新会话 · 气泡提醒）"
                                            }
                                            crate::tray::STATE_STARTING => "正在挂载…",
                                            crate::tray::STATE_FAILED => "挂载失败（窗口照常可用）",
                                            _ => "已退出",
                                        }
                                    },
                                    autostart: *autostart,
                                    onejev: onejev.as_str(),
                                    download: download.clone(),
                                    boot: boot.as_slice(),
                                    appearance: *appearance,
                                };
                                settings_action = views::settings(ui, &mut data);
                            }
                            View::Tasks => {
                                let rows = tasks
                                    .iter()
                                    .map(|row| {
                                        (
                                            row.id.clone(),
                                            row.title.clone(),
                                            row.state.clone(),
                                            row.detail.clone(),
                                            row.cancellable,
                                        )
                                    })
                                    .collect::<Vec<_>>();
                                tasks_action = views::tasks(ui, &rows);
                            }
                        }
                        ui::footer(ui, meta, usage);
                    });
                });
            });

            if let Some(command) = picked {
                composer.push_str(&command);
                composer.push(' ');
            }
        }

        if let Some(target) = next_view {
            self.view = target;
            match target {
                View::Sessions => self.backend.send(Command::ListSessions),
                View::Settings => self.load_settings_tab(self.settings_tab),
                View::Tasks => self.backend.send(Command::LoadTasks),
                View::Chat => {}
            }
        }
        if cancel {
            self.backend.send(Command::Cancel);
        }
        if send {
            self.submit();
        }

        match sessions_action {
            SessionsAction::None => {}
            SessionsAction::Refresh => self.backend.send(Command::ListSessions),
            SessionsAction::New => self.backend.send(Command::NewSession),
            SessionsAction::Switch(id) => {
                self.backend.send(Command::SwitchSession(id));
                self.pending_delete = None;
                self.view = View::Chat;
            }
            SessionsAction::Rename(title) => self.backend.send(Command::Rename(title)),
            SessionsAction::Delete(id) => {
                // 第一次点只挂牌，第二次才真删；点别的行会把牌子摘掉。
                if self.pending_delete.as_deref() == Some(id.as_str()) {
                    self.pending_delete = None;
                    self.backend.send(Command::DeleteSession(id));
                } else {
                    self.pending_delete = Some(id);
                }
            }
        }

        if self.pending_delete.is_some() && self.view != View::Sessions {
            self.pending_delete = None;
        }

        match settings_action {
            SettingsAction::None => {}
            SettingsAction::Tab(tab) => {
                self.entity_pending = None;
                self.settings_tab = tab;
                self.load_settings_tab(tab);
            }
            SettingsAction::Refresh => self.load_settings_tab(self.settings_tab),
            SettingsAction::Appearance(mode) => {
                // 只改这一次运行的外观；默认仍是跟随系统（cpui 会跟着 Windows 变）。
                self.appearance = mode;
            }
            SettingsAction::Approval(mode) => {
                self.approval = mode.clone();
                self.backend.send(Command::SetApproval(mode));
            }
            SettingsAction::Effort(level) => {
                self.effort = level.clone();
                self.backend.send(Command::SetEffort(level));
            }
            SettingsAction::CleanMemory => self.backend.send(Command::CleanMemory),
            SettingsAction::SwitchModel(id) => self.backend.send(Command::SwitchModel(id)),
            SettingsAction::SwitchWorkspace(path) => {
                self.backend.send(Command::SwitchWorkspace(path))
            }
            SettingsAction::ToggleTool { name, enabled } => self
                .backend
                .send(Command::SetToolSwitch { name, enabled }),
            SettingsAction::SavePrompt => {
                let text = self.prompt_append.clone();
                self.backend.send(Command::SetPromptAppend(text));
            }
            SettingsAction::ConfigToggle {
                section,
                key,
                value,
            } => {
                // 布尔直接写：值统一走字符串，后端按现值定类型。
                self.backend.send(Command::SetConfig {
                    section: section.to_string(),
                    key,
                    value: value.to_string(),
                });
            }
            SettingsAction::ConfigEdit { key, value } => {
                self.config_edit = Some((key, value));
            }
            SettingsAction::ConfigSave => {
                if let Some((key, value)) = self.config_edit.clone() {
                    if let SettingsTab::Config(section) = self.settings_tab {
                        self.backend.send(Command::SetConfig {
                            section: section.to_string(),
                            key,
                            value,
                        });
                    }
                }
                self.config_edit = None;
            }
            SettingsAction::ConfigCancel => self.config_edit = None,
            SettingsAction::EntityRefresh(collection) => {
                self.entity_pending = None;
                self.entity_error.clear();
                self.backend.send(Command::LoadEntity(collection.to_string()));
            }
            SettingsAction::EntityNew(collection) => {
                self.entity_pending = None;
                if let Some(pane) = self
                    .entities
                    .iter()
                    .find(|item| item.collection == collection)
                {
                    self.entity_draft = Some(pane.blank_draft());
                    self.entity_error.clear();
                }
            }
            SettingsAction::EntityEdit { collection, key } => {
                self.entity_pending = None;
                if let Some(pane) = self
                    .entities
                    .iter()
                    .find(|item| item.collection == collection)
                {
                    if let Some(row) = pane.rows.iter().find(|item| item.key == key) {
                        self.entity_draft = Some(pane.draft_of(row));
                        self.entity_error.clear();
                    }
                }
            }
            SettingsAction::EntitySave => {
                // 先把表单摊成 (集合, 原键, 值)，再动别的字段——借着一份 draft 赋值会打架。
                let payload = self.entity_draft.as_ref().map(|draft| {
                    let fields = self
                        .entities
                        .iter()
                        .find(|pane| pane.collection == draft.collection)
                        .map(|pane| &pane.fields);
                    let values = draft
                        .values
                        .iter()
                        .enumerate()
                        .map(|(index, value)| {
                            (
                                fields
                                    .and_then(|fields| fields.get(index))
                                    .map(|field| field.key.clone())
                                    .unwrap_or_else(|| index.to_string()),
                                value.clone(),
                            )
                        })
                        .collect::<Vec<_>>();
                    (draft.collection.clone(), draft.original.clone(), values)
                });
                if let Some((collection, original, values)) = payload {
                    self.entity_busy = true;
                    self.entity_close = true;
                    self.entity_error.clear();
                    self.backend.send(Command::SaveEntity {
                        collection,
                        original,
                        values,
                    });
                }
            }
            SettingsAction::EntityCancel => {
                self.entity_draft = None;
                self.entity_error.clear();
                self.entity_busy = false;
                self.entity_close = false;
            }
            SettingsAction::EntityArmDelete { key } => {
                // 第一次点：只记住，按钮变成「确认删除」；换个对象或刷新清单就作废。
                self.entity_pending = Some(key.clone());
                self.entity_error.clear();
            }
            SettingsAction::EntityDelete { collection, key } => {
                self.entity_pending = None;
                self.entity_error.clear();
                self.backend.send(Command::DeleteEntity {
                    collection: collection.to_string(),
                    key,
                });
            }
            SettingsAction::EntityActivate { collection, key } => {
                self.entity_error.clear();
                self.backend.send(Command::ActivateEntity {
                    collection: collection.to_string(),
                    key,
                });
            }
            SettingsAction::ToggleAutostart => {
                // 注册表是唯一真相：写完立刻回读，界面显示的是「现在到底有没有」。
                let target = !self.autostart;
                match crate::autostart::set_enabled(target) {
                    Ok(()) => {
                        self.autostart = crate::autostart::enabled();
                        let note = if self.autostart {
                            format!(
                                "已登记开机自启：{}",
                                crate::autostart::registered_command()
                            )
                        } else {
                            "已取消开机自启".to_string()
                        };
                        crate::log::line(&note);
                        self.chat.push_notice(&note);
                    }
                    Err(error) => self.chat.push_error(&error),
                }
            }
            SettingsAction::FetchModel => {
                // 已在下载就别再排一份：后端也会挡，这里先给个即时反馈。
                if self.download.is_some() {
                    self.chat.push_notice("权重已经在下载了。");
                } else {
                    self.download = Some((Some(0.0), "开始下载 OneJev 权重…".to_string()));
                    tray::set_progress(0.0);
                    self.backend.send(Command::FetchModel);
                }
            }
            SettingsAction::RunBoot => self.backend.send(Command::BootServices),
        }

        match tasks_action {
            TasksAction::None => {}
            TasksAction::Refresh => self.backend.send(Command::LoadTasks),
            TasksAction::Cancel(id) => self.backend.send(Command::CancelTask(id)),
            TasksAction::OpenWindow => self.open_tasks_window(),
        }

        // 弹层放在最后：它盖在整页之上，并且自己要吃键盘。
        self.dialogs(ui);

        // 刚粘进来的长文本：输入框落字之后换成占位符。
        self.settle_paste(ui);

        // 粘贴/敲进来的「一整条路径」：落到真实文件上就转成附件，输入框清空。
        // cpui 读不到剪贴板（只有 `copy_text` 单向写），所以「粘贴」只能按「粘贴的文本
        // 本身就是一个路径」来认出——资源管理器里的「复制为路径」正好是这种形态。
        if self.composer != self.last_composer && !self.composer.trim().is_empty() {
            if let Some(path) = attach::parse_path(&self.composer) {
                self.push_attachment(path);
                self.composer.clear();
            }
        }

        // 这一帧输入框改过就记一份快照，Ctrl+Z 才有东西可退。
        if self.composer != self.last_composer {
            self.undo.push(self.last_composer.clone());
            if self.undo.len() > 120 {
                self.undo.remove(0);
            }
            self.last_composer = self.composer.clone();
        }
    }

    /// 关窗：有托盘就藏进托盘（`Ctrl+Q` 或托盘菜单「退出」才是真退出），
    /// 托盘没挂上就按老规矩关掉。判定在 `tray` 里，这里只转发。
    ///
    /// 第一次缩到托盘会冒一句气泡——否则窗口凭空消失，谁也不知道它去哪了。
    fn close_requested(&mut self, window: cpui::Window) -> bool {
        let allowed = tray::close_allowed(window);
        if !allowed && !self.tray_hinted {
            self.tray_hinted = true;
            tray::notify(
                "已缩到托盘",
                "左键点图标回来；右键菜单可新建会话或退出；Ctrl+Q 直接退出。",
                Level::Info,
            );
        }
        allowed
    }
}

#[cfg(test)]
mod paste_tests {
    use super::{expand_pastes, paste_marker};

    /// 一张 2×2 的图 → 视觉载荷：png 原样带过去，bmp 转成 png。
    #[test]
    fn vision_payload_converts_and_encodes() {
        let dir = std::env::temp_dir().join("omni-vision-test");
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let rgba = image::RgbaImage::from_pixel(2, 2, image::Rgba([20, 160, 200, 255]));
        let png = dir.join("a.png");
        image::DynamicImage::ImageRgba8(rgba.clone())
            .save(&png)
            .expect("写 png");
        let payload = super::vision_payload(&png).expect("png 直传");
        assert_eq!(payload.media_type, "image/png");
        assert!(!payload.data_base64.is_empty());

        let bmp = dir.join("a.bmp");
        image::DynamicImage::ImageRgba8(rgba).save(&bmp).expect("写 bmp");
        let payload = super::vision_payload(&bmp).expect("bmp 转 png");
        assert_eq!(payload.media_type, "image/png", "视觉只吃 png/jpeg/webp");
        let raw = super::base64_encode(b"abc");
        assert_eq!(raw, "YWJj");
    }

    /// 读不到的文件返回 None（正文里仍留着路径），不能把提交整条挂掉。
    #[test]
    fn vision_payload_skips_missing_files() {
        assert!(super::vision_payload(std::path::Path::new("Z:\\nope\\x.png")).is_none());
    }

    #[test]
    fn marker_carries_index_and_length() {
        assert_eq!(paste_marker(2, "abcde"), "[[粘贴 #2: 5 字]]");
        // 按字符数而不是字节数：中文一段 3 字就是 3。
        assert_eq!(paste_marker(1, "报错日志"), "[[粘贴 #1: 4 字]]");
    }

    #[test]
    fn expansion_restores_every_paste_in_order() {
        let first = "x".repeat(500);
        let second = "y".repeat(700);
        let pastes = vec![first.clone(), second.clone()];
        let composed = format!(
            "看看这两段：{} 和 {} 有什么区别",
            paste_marker(1, &first),
            paste_marker(2, &second)
        );
        let expanded = expand_pastes(&composed, &pastes);
        assert!(expanded.contains(&first));
        assert!(expanded.contains(&second));
        assert!(expanded.starts_with("看看这两段："));
    }

    #[test]
    fn deleted_marker_just_leaves_text_alone() {
        let pastes = vec!["z".repeat(500)];
        // 用户把占位符删了：展开时什么都不该发生，也不能 panic。
        assert_eq!(expand_pastes("没有占位符", &pastes), "没有占位符");
    }
}