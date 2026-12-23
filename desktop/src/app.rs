//! 接线层：把后端更新翻成界面状态，把用户动作翻成后端命令。
//!
//! 与 TUI 的差别只在这层：这里没有按键状态机、没有渲染队列，一帧就是一次
//! 「读数据 → 画界面」，用户动作在调用处立即产生副作用（发命令 / 入队 / 切视图）。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cpui::{App, Appearance, FileDialog, Key, Shortcut, Ui};
use serde_json::Value;

use crate::agentview;
use crate::attach::{self, Attachment};
use crate::backend::{
    Backend, Command, EscapeApprovalData, HistoryItem, ModelList, SessionRow, TaskRow, Update,
};
use crate::chat::Chat;
use crate::chatview;
use crate::chrome::TitleAction;
use crate::commands::{self, Action};
use crate::configview::ConfigSection;
use crate::entityview::{self, Pane as EntityPane};
use crate::lightbox;
use crate::mcpview;
use crate::tabs::{self, Tab, TabTarget};
use crate::tray::{self, IconState, Level};
use crate::ui;
use crate::views::{self, SessionsAction, SettingsAction, SettingsTab, TasksAction, View};
use omnicrawl_ipc::bridge::TurnImageAttachment;

/// 剪贴板文本超过这个字数就折成占位符（TUI 的折叠阈值是 8 行，这里按字数更稳：
/// 一行几万字的压缩后日志同样会把输入框顶爆）。
const PASTE_FOLD_CHARS: usize = 400;

/// 侧栏那颗「打开工作区文件夹」用的对话框 key：打开与取结果要对上同一个。
const OPEN_WORKSPACE_DIALOG: &str = "open-workspace";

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
    /// 正在生成的那一次调用已经吐出的估算 token：真正结算量要等 `usage.updated`，
    /// 但界面不能等——一次调用跑十几秒，两行数字一直不动看着就像卡死了。
    pub live: u64,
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

    /// 「输入 X · 输出 Y」：输出把还没结算的流式估算一起加上，生成期间数字才会走。
    pub fn token_line(&self) -> String {
        format!("输入 {} · 输出 {}", self.input, self.output + self.live)
    }
}

/// 输出速率：照 TUI 的算法（`assets/docs/TERMINAL_UI.md`）在桌面端重算一遍。
///
/// 内核的 `usage.updated` 是**一次模型调用结束**才来的，拿它算速度只能得到「上一轮用完
/// 多少」，界面上一整轮都停在「— t/s」。这里改成跟着 `assistant.delta` /
/// `assistant.reasoning` 走：
///
/// - token 用字符估（CJK 一字一 token，其余四字符一 token），与 TUI 同一个口径；
/// - 只累计「真的在出字」的时间：相邻增量间隔超过 2 秒（工具执行、模型停顿）不计时；
/// - 例外是「请求发出 → 首字」的首字响应时间：它同样要算进输出时长，
///   否则首字越慢平均速率反而越高；
/// - 速率 = 会话累计估算 token ÷ 会话累计输出秒数，回合结束后**保留不归零**，
///   这样停下来还能看到刚才跑多快；
/// - 流中断回滚（`assistant.rollback`）时把本次调用已计入的量撤掉再重算。
#[derive(Default)]
pub struct StreamMeter {
    /// 会话累计的估算输出 token。
    tokens: f32,
    /// 会话累计的有效输出秒数（不含 >2 秒的停顿）。
    active: f32,
    /// 上一次增量到达的时刻。
    last: Option<Instant>,
    /// 请求已发出、还没等到第一段增量的时刻（首字响应时间的起点）。
    request: Option<Instant>,
    /// 本次调用（自上次 `usage.updated` 以来）的估算量：结算/回滚时要扣回去。
    call: f32,
}

impl StreamMeter {
    /// 记下请求发出的时刻：到第一段增量之间是首字响应时间，不按停顿丢弃。
    fn begin_request(&mut self) {
        self.begin_request_at(Instant::now());
    }

    fn begin_request_at(&mut self, now: Instant) {
        self.request = Some(now);
    }

    /// 收到一段增量：记账、计时，并把新的速率写回 `usage.rate`。
    fn push(&mut self, delta: &str) {
        self.push_at(delta, Instant::now());
    }

    fn push_at(&mut self, delta: &str, now: Instant) {
        if delta.is_empty() {
            return;
        }
        let add = estimate_tokens(delta);
        self.tokens += add;
        self.call += add;
        if let Some(start) = self.request.take() {
            // 首字响应时间：请求等待不分长短，一律计入输出时长。
            self.active += now.saturating_duration_since(start).as_secs_f32();
        } else if let Some(last) = self.last {
            let gap = now.saturating_duration_since(last).as_secs_f32();
            // 2 秒以上的空档是工具执行 / 模型停顿，不算「输出时间」。
            if gap <= 2.0 {
                self.active += gap;
            }
        }
        self.last = Some(now);
    }

    /// 当前平均速率；样本太短（不到半秒）时不给数，免得开头蹦出一个 300 t/s。
    fn rate(&self) -> Option<f32> {
        if self.active >= 0.5 && self.tokens > 0.0 {
            Some(self.tokens / self.active)
        } else {
            None
        }
    }

    /// 一次调用结算：`usage.updated` 到了，估算量清掉（权威数字已经接上）。
    fn settle(&mut self) {
        self.call = 0.0;
    }

    /// 本次调用已经吐出的估算 token（界面把它临时加到「输出」上）。
    fn live_tokens(&self) -> f32 {
        self.call
    }

    /// 流中断：本次调用吐过的字数作废，不留在平均值里。
    ///
    /// 回滚后内核会立刻重发请求，所以这里顺带把重试的首字响应时间从此刻起算。
    fn rollback(&mut self) {
        self.tokens = (self.tokens - self.call).max(0.0);
        self.call = 0.0;
        self.last = None;
        self.request = Some(Instant::now());
    }
}

/// 字符 → token 的粗估：CJK（以及全角标点）一字一 token，其余按四字符一 token。
fn estimate_tokens(text: &str) -> f32 {
    let mut tokens = 0.0f32;
    for character in text.chars() {
        if (character as u32) >= 0x2E80 {
            tokens += 1.0;
        } else {
            tokens += 0.25;
        }
    }
    tokens
}

#[cfg(test)]
mod telemetry_tests {
    use super::*;

    /// 估算口径与 TUI 一致：中文一字一 token，英文四字符一 token。
    #[test]
    fn estimate_follows_tui_rule() {
        assert!((estimate_tokens("中文") - 2.0).abs() < f32::EPSILON);
        assert!((estimate_tokens("abcd") - 1.0).abs() < f32::EPSILON);
        assert!((estimate_tokens("中文abcd") - 3.0).abs() < f32::EPSILON);
    }

    /// 单条增量没有时间跨度：样本不到半秒不给速率（免得开头蹦出几百 t/s）。
    #[test]
    fn rate_needs_a_window() {
        let mut meter = StreamMeter::default();
        meter.push("一段输出");
        assert_eq!(meter.rate(), None);
        assert!(meter.live_tokens() > 0.0);
    }

    /// 首字响应时间要计入：请求发出后等 2 秒才出第一段，速率应是 2 token ÷ 2 秒。
    #[test]
    fn first_token_latency_counts_toward_rate() {
        let mut meter = StreamMeter::default();
        let start = Instant::now();
        meter.begin_request_at(start);
        meter.push_at("中文", start + std::time::Duration::from_secs(2));
        let rate = meter.rate().expect("首字到达后应能给出速率");
        assert!((rate - 1.0).abs() < 0.01, "实际：{rate}");
    }

    /// 「输出」把未结算的估算加在权威值上，结算后归位。
    #[test]
    fn token_line_counts_live_output() {
        let usage = Usage {
            input: 100,
            output: 40,
            live: 10,
            rate: None,
        };
        assert_eq!(usage.token_line(), "输入 100 · 输出 50");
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

/// 撤回的排队正文并回输入框：草稿留着，撤回来的接在后面。
///
/// 直接替换会把用户刚打的字冲掉——撤回是为了接着改，不是清场。
fn merge_withdrawn(composer: &mut String, text: &str) {
    if composer.trim().is_empty() {
        *composer = text.to_string();
    } else {
        composer.push_str("\n\n");
        composer.push_str(text);
    }
}

struct Queued {
    text: String,
    attachments: Vec<attach::Attachment>,
}

fn is_session_action(text: &str) -> bool {
    matches!(text.split_whitespace().next(), Some("/new" | "/compact" | "/undo" | "/archive"))
        || matches!(text.split_once(char::is_whitespace), Some(("/deepsearch", target)) if !target.trim().is_empty())
}

struct Recovery {
    run_id: String,
    retry: bool,
}

impl Recovery {
    fn from_event(name: &str, data: &Value, current: Option<&str>) -> Option<Self> {
        let id = data["run_id"].as_str()?;
        if Some(id) != current || id.is_empty() {
            return None;
        }
        let retry = match name {
            "run.cancelled" => false,
            "run.failed" if data["retryable"] == true => true,
            _ => return None,
        };
        Some(Self { run_id: id.into(), retry })
    }
}
pub struct Desktop {
    backend: Backend,
    chat: Chat,
    composer: String,
    status: String,
    /// 首次启动的装配期（界面先画欢迎页并持续排帧，收到 `Ready` 或失败后停下）。
    booting: bool,
    running: bool,
    run_id: Option<String>,
    recovery: Option<Recovery>,
    running_tools: Vec<String>,
    usage: Usage,
    meta: Meta,
    pending: Option<Pending>,
    /// 启动期错误等需要常驻提示的信息。
    banner: Option<String>,
    /// 任务清单（`todo.updated`）。
    todo: Vec<(String, bool)>,
    /// 生成期间排队的消息（带上随消息走的图片，出队时原样提交）。
    queue: Vec<Queued>,
    session_action_pending: bool,
    /// 提交历史（输入框空着时按上下键翻）与当前翻到的位置。
    history: Vec<String>,
    history_cursor: Option<usize>,
    /// 是否已从跨会话提示历史回填过输入框历史（只在首次 Ready 拉一次）。
    input_history_loaded: bool,
    view: View,
    sessions: Vec<SessionRow>,
    tasks: Vec<TaskRow>,
    approval: String,
    effort: String,
    model_label: String,
    snapshot: String,
    rename_draft: String,
    /// 设置页当前那一栏。
    settings_tab: SettingsTab,
    /// 设置页其它几栏的数据。
    models: ModelList,
    /// MCP 栏：连接状态文本（只读）。
    mcp: String,
    /// MCP 栏：配置快照（全局开关 + Server 清单，还没读到时为 `None`）。
    mcp_settings: Option<mcpview::McpSettings>,
    /// MCP 栏：配置读不出来的原因（空串表示没问题）。
    mcp_load_error: String,
    /// MCP 栏：上一次保存成功的一句话回执。
    mcp_notice: String,
    /// MCP 栏：正在编辑的 Server 表单。
    mcp_draft: Option<mcpview::Draft>,
    /// MCP 栏：上一次保存失败的原因（成功时清空）。
    mcp_error: String,
    /// MCP 栏：是否有写入在途。
    mcp_busy: bool,
    /// MCP 栏：已经点过一次「删」、等第二次确认的那台 Server。
    mcp_pending: Option<String>,
    /// CLI 设置栏：CLI 注册表（名称, 介绍）。
    clis: Vec<(String, String)>,
    /// CLI 设置栏：已经点过一次「删」、等第二次确认的那一条。
    cli_pending: Option<String>,
    skills: Vec<(String, String)>,
    projects: Vec<(String, String, bool)>,
    diagnostics: String,
    /// `[tools]` 开关表（名称, 是否启用）。
    tool_switches: Vec<(String, bool)>,
    /// `[tools]` 读不出来的原因（空串表示没问题）。工具页原样显示它：
    /// 只写「没有读到」会让人以为是配置没写，实际往往是段里有个不认识的键。
    tool_error: String,
    /// 提示词附加段的编辑草稿。
    prompt_append: String,
    /// 当前装配好的 system prompt（只读投影，提示词页照原样显示）。
    system_prompt: String,
    /// system prompt 模板的实际落点（空串＝这份构建用的是编译期内嵌模板）。
    prompt_templates: String,
    /// 「提示词管理」列表：(正文, 「07-12 15:03」)。
    prompt_history: Vec<(String, String)>,
    /// 那一栏的搜索词。
    prompt_query: String,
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
    /// 上面那条报错属于哪一份清单：只在该清单页显示，切栏不串台。
    entity_error_pane: String,
    /// 是否有一条清单写入在路上（按钮显示「保存中…」）。
    entity_busy: bool,
    /// 写入成功后是否关掉表单（失败时留着好改）。
    entity_close: bool,
    /// 已经点过一次「删」、等第二次确认的那一条（清单键）。
    entity_pending: Option<String>,
    /// 子代理栏的清单（含发现诊断与写入目录）。
    agents: Option<agentview::AgentCatalog>,
    /// 正在编辑的子代理表单（同一时刻只开一份）。
    agent_draft: Option<agentview::Draft>,
    /// 上一次写子代理的报错（成功时清空）。
    agent_error: String,
    /// 子代理写入是否在路上（按钮转圈并挡连点）。
    agent_busy: bool,
    /// 已经点过一次「删」、等第二次确认的那个子代理。
    agent_pending: Option<String>,
    /// 当前外观；`System` 时由 cpui 跟着 Windows 的深浅色走。
    appearance: Appearance,
    /// 上一帧真正交给 cpui 的外观：只有变了才重设，别每帧重置主题动画。
    appearance_applied: Appearance,
    /// 沙盒网络审批的待决请求：(编号, 目标, 剩余秒数)。
    net: Option<(u64, String, u64)>,
    /// 跳出沙盒授权的待决请求：(编号, 命令摘要, 剩余秒数)。
    escape: Option<EscapeApprovalData>,
    /// 正在等第二次点击的删除目标（会话 id）。
    pending_delete: Option<String>,
    /// 输入框的历史快照，Ctrl+Z 用。
    undo: Vec<String>,
    /// 命令候选菜单的翻页位置（滚轮改的就是它）。
    palette: chatview::PaletteState,
    /// 排队列表的展开状态（超过一屏时才有意义）。
    queue_state: chatview::QueueState,
    /// `/model` 的选择器是否开着（对话页弹层，不进设置页）。
    model_picker: bool,
    /// 点开的大图（拖动 / 缩放 / 复制）；画在整页之上。
    lightbox: Option<lightbox::Lightbox>,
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
    /// 提交时间，用来报「用时 N 秒」。
    run_started: Option<Instant>,
    /// 输出速率的估算器（流式增量 → token/s，见 [`StreamMeter`]）。
    stream: StreamMeter,
    /// 自绘标题栏：上一次在标题区按下的时刻（双击最大化）。
    title_press: Option<Instant>,
    /// 自绘标题栏：按下时的指针位置，移动超过阈值才交给系统拖动。
    title_anchor: Option<(f32, f32)>,
    /// 侧栏是否收起：收起后正文占满整宽，展开按钮落在标题栏左边。
    sidebar_collapsed: bool,
    /// 右侧 Git 变更面板：开关、缓存与最近一次报错都收在里面，免得拆成几个字段各说各话。
    git: crate::git::Panel,
    /// 顶部标签：主会话与子代理会话各占一格，一个窗口里多开。
    tabs: Vec<Tab>,
    /// 当前选中的标签（`tabs` 的下标）。
    active_tab: usize,
    /// 子代理标签的正文（只读），按任务号（没有就按批次号）存。
    subagent_chats: HashMap<String, Chat>,
    /// 被人关掉的子代理标签：事件继续来也不许自己再弹出来。
    closed_subagents: HashSet<String>,
    /// 被人关掉的会话标签：会话列表刷新时不许把它补回来。
    ///
    /// 少了这一条，关掉「内核手上那一条」的标签会在下一次列表刷新里原地复活——
    /// 关掉的动作看起来完全没生效。重新点开同一格（`claim_session_tab`）时摘掉记号。
    closed_sessions: HashSet<String>,
    /// 点了标签、正等内核换会话：(新选中的下标, 切换前那一格)。
    tab_switch: Option<(usize, usize)>,
    /// 界面发出的第几次换会话请求（从 1 起）。
    ///
    /// 换会话要重起内核，几秒后才回来；这期间人可能又点了「新建」或另一个会话。
    /// 请求号回传让它认得出「这份正文是不是我要的那一次」——迟到的旧结果一律丢掉，
    /// 绝不能铺到新会话那一格上。
    switch_seq: u64,
    /// 生成中翻看别的会话：一份从磁盘转录回放出来的只读正文，带着它是哪条会话。
    ///
    /// 回合在途时内核被独占，换会话要等它收工；这期间点别的会话标签只切到这份快照上，
    /// 内核那条正文（`chat`）原样留在后台继续收流。回合结束时若还停在预览里，
    /// `finish_preview` 再真正切过去。
    preview: Option<(String, Chat)>,
    should_quit: bool,
}

/// 会话列表回来时把标签对齐：补 id、换标题，当前会话必要时补一格或就地接管一格。
///
/// 抽成自由函数是为了能在不开窗口的情况下单独测「换工作区后不留下死标签」这条路径
/// （见文件末尾的 `tab_tests`）。
fn align_tabs(
    tabs: &mut Vec<Tab>,
    active: &mut usize,
    rows: &[SessionRow],
    current: &str,
    previous: &str,
    closed: &HashSet<String>,
) {
    // 当前会话已经有格了就不拿它去填空白格：刚重开的空会话正等内核报新 id，
    // 这一下要是把它填成「上一个会话」，就会出现两格指同一条、新 id 又开一格。
    let current_taken = tabs.iter().any(
        |tab| matches!(&tab.target, TabTarget::Session(id) if !id.is_empty() && id == current),
    );
    for tab in tabs.iter_mut() {
        let TabTarget::Session(id) = &mut tab.target else {
            continue;
        };
        // 空白标签就是刚新建的那一格：当前会话的 id 直接填给它。
        if id.is_empty() && !current.is_empty() && !current_taken && !closed.contains(current) {
            *id = current.to_string();
        }
        if let Some(row) = rows.iter().find(|row| &row.id == id) {
            if !row.title.trim().is_empty() {
                tab.title = row.title.clone();
            }
            // 列表是索引里的事实：0 条消息的会话随时会被内核回收，标成空占位。
            tab.blank = row.messages == 0;
        }
    }
    let known = tabs
        .iter()
        .any(|tab| matches!(&tab.target, TabTarget::Session(id) if id == current));
    // 刚被关掉的那一格不补回来：换会话失败时后端会刷一次列表，刷一次就把标签
    // 重新插回去的话，关掉的动作看起来等于没生效。
    if current.is_empty() || known || closed.contains(current) {
        return;
    }
    let row = rows.iter().find(|row| row.id == current);
    let title = row
        .map(|row| row.title.clone())
        .unwrap_or_else(|| "会话".to_string());
    // 「当前会话不在标签里」有两种来路，落点不一样：
    //
    // * 手上这一格是空会话（0 条消息），而它已经从索引里消失——内核收尾时把空占位
    //   连同索引记录一起丢掉，「打开工作区文件夹」每次重起内核都走这条路。这时把
    //   这一格就地改成新会话，**不再补一格**；否则原来那格会变成一条永远点不开的
    //   死标签，点一次弹一次「未找到会话」，用户看到的就是「换完工作区多出一个会话、
    //   点回原来那个直接报错」。
    // * 别的情况（启动后第一次拉列表、在别处换过会话、那一格有内容）：老老实实补一格。
    //
    // 「是不是空占位」不能只看 `blank`：内核重起得很快，新会话在索引里可能还没落盘，
    // 于是那一格从没被标成空占位。补一条判据——**上一刻还是当前会话、这一下从索引里
    // 消失了**。内核只会在退场收尾时丢掉 0 条消息的空会话，因此「刚还是当前、转眼没了」
    // 本身就是「它一句话都没说」的证据。
    let dead_blank = |tab: &Tab| {
        matches!(&tab.target, TabTarget::Session(id)
            if !id.is_empty()
                && !rows.iter().any(|row| &row.id == id)
                && (tab.blank || (!previous.is_empty() && id == previous)))
    };
    let takeover = if tabs.get(*active).is_some_and(dead_blank) {
        Some(*active)
    } else {
        tabs.iter().position(dead_blank)
    };
    if let Some(index) = takeover {
        tabs[index].target = TabTarget::Session(current.to_string());
        tabs[index].unread = false;
        // 标题与「是不是空占位」都按索引里的事实更新；索引里还没这一条就保留原标题
        // （空会话本来就叫「新会话」，改成「会话」反而像另一条）。
        if let Some(row) = row {
            if !row.title.trim().is_empty() {
                tabs[index].title = row.title.clone();
            }
            tabs[index].blank = row.messages == 0;
        }
        // 单测里这条会写进用户真实的 desktop.log，测试用的假会话 id 不该出现在那儿。
        if !cfg!(test) {
            crate::log::line(&format!("空会话已被内核回收，这一格就地改成 {current}"));
        }
        return;
    }
    tabs.push(Tab::session(current, title));
    *active = tabs.len() - 1;
    // 启动时那一格多半就是内核刚开出来的空会话：按索引里的消息数标成占位，
    // 切走再点回来才不会被「记录已经不存在」挡住。
    if let Some(row) = row {
        tabs[*active].blank = row.messages == 0;
    }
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
            status: "启动中…".to_string(),
            booting: true,
            running: false,
            run_id: None,
            recovery: None,
            running_tools: Vec::new(),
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
            session_action_pending: false,
            history: Vec::new(),
            history_cursor: None,
            input_history_loaded: false,
            view: View::Chat,
            sessions: Vec::new(),
            tasks: Vec::new(),
            approval: "auto".to_string(),
            effort: "—".to_string(),
            model_label: String::new(),
            snapshot: String::new(),
            rename_draft: String::new(),
            settings_tab: SettingsTab::Runtime,
            models: ModelList::default(),
            mcp: String::new(),
            mcp_settings: None,
            mcp_load_error: String::new(),
            mcp_notice: String::new(),
            mcp_draft: None,
            mcp_error: String::new(),
            mcp_busy: false,
            mcp_pending: None,
            clis: Vec::new(),
            cli_pending: None,
            skills: Vec::new(),
            projects: Vec::new(),
            diagnostics: String::new(),
            tool_switches: Vec::new(),
            tool_error: String::new(),
            prompt_append: String::new(),
            system_prompt: String::new(),
            prompt_templates: String::new(),
            prompt_history: Vec::new(),
            prompt_query: String::new(),
            mode: String::new(),
            config: Vec::new(),
            config_note: String::new(),
            config_edit: None,
            entities: Vec::new(),
            entity_draft: None,
            entity_error: String::new(),
            entity_error_pane: String::new(),
            entity_busy: false,
            entity_close: false,
            entity_pending: None,
            agents: None,
            agent_draft: None,
            agent_error: String::new(),
            agent_busy: false,
            agent_pending: None,
            appearance: Appearance::System,
            appearance_applied: Appearance::System,
            net: None,
            escape: None,
            pending_delete: None,
            undo: Vec::new(),
            palette: chatview::PaletteState::default(),
            queue_state: chatview::QueueState::default(),
            model_picker: false,
            lightbox: None,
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
            stream: StreamMeter::default(),
            title_press: None,
            title_anchor: None,
            sidebar_collapsed: false,
            git: crate::git::Panel::new(),
            tabs: Vec::new(),
            active_tab: 0,
            subagent_chats: HashMap::new(),
            closed_subagents: HashSet::new(),
            closed_sessions: HashSet::new(),
            tab_switch: None,
            switch_seq: 0,
            preview: None,
            should_quit: false,
        }
    }

    /// 流式增量到达：记进速率估算器，并把「输出」的实时估算同步给遥测块。
    fn stream_output(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.stream.push(delta);
        self.usage.live = self.stream.live_tokens().round() as u64;
        self.usage.rate = self.stream.rate();
    }

    /// 排空后端更新。
    fn pump(&mut self) {
        for update in self.backend.drain() {
            match update {
                Update::Stage(stage) => {
                    // 内核还在装配：界面已经显示欢迎页，这里只把侧栏状态换成当前阶段。
                    self.status = stage;
                }
                Update::Ready { model, workspace } => {
                    self.booting = false;
                    self.model_label = model.clone();
                    self.meta.model = model.clone();
                    self.meta.workspace = workspace.clone();
                    self.status = "就绪".to_string();
                    crate::log::line(&format!("内核就绪：模型 {model}，工作区 {workspace}"));
                    self.backend.send(Command::LoadSettings);
                    // 命令候选里的 `/skill:<名>` 来自工作区已装载的 Skill：启动时就拉一次，
                    // 否则菜单里只剩注册表命令（设置页的「Skills」栏读的是同一份）。
                    self.backend.send(Command::LoadSkills);
                    // 空输入框按上键回看的跨会话历史：和 TUI 一样只回填一次（旧 → 新）。
                    if !self.input_history_loaded {
                        self.input_history_loaded = true;
                        self.backend.send(Command::LoadInputHistory);
                    }
                    // 会话 ID 与列表要主动拉一次：内核把 ID 报在就绪回调里，
                    // 界面不主动问就只能在侧栏看到「内核未返回会话 ID」。
                    self.backend.send(Command::ListSessions);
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
                    self.booting = false;
                    crate::log::line(&format!("失败：{detail}"));
                    self.chat.push_error(&detail);
                    // 后端 / 内核没了：这一轮不会再有工具结果，卡片统一收口。
                    self.chat
                        .close_running_tools("工具调用在回合结束前未收到结果。");
                    if self.banner.is_none() {
                        self.banner = Some(detail.clone());
                    }
                    self.running = false;
                    self.session_action_pending = false;
                    while !self.queue.is_empty() {
                        self.withdraw_queued(0);
                    }
                    self.status = "出错".to_string();
                    if !tray::window_visible() {
                        tray::notify("出错了", &brief(&detail), Level::Error);
                        self.tray_attention = true;
                    }
                }
                Update::Notice(text) => {
                    // 换会话失败不再走这里（见 `SwitchFailed`）：那条路要退标签、还要摘死标签。
                    if text.contains("会话") {
                        self.backend.send(Command::ListSessions);
                    }
                    self.chat.push_notice(&text);
                }
                Update::Started { run_id, session_id } => {
                    self.recovery = None;
                    self.run_id = Some(run_id);
                    if !session_id.is_empty() {
                        self.meta.session = session_id.clone();
                        // 会话 id 第一次报回来：把标签栏里那格空白标签认下来。
                        self.claim_session_tab(&session_id, None);
                    }
                    self.running = true;
                    self.status = "生成中".to_string();
                    self.chat.begin_run();
                    self.run_started = Some(Instant::now());
                    // 新一轮从零开始累计「本次调用」的估算量；会话平均速率保留。
                    self.stream.settle();
                    // 请求已经发出：首字响应时间从这一刻起算，不再被当成停顿丢掉。
                    self.stream.begin_request();
                    self.usage.live = 0;
                }
                Update::Event { name, data } => self.apply_event(&name, &data),
                Update::RunningTools(ids) => self.running_tools = ids,
                Update::Thinking { show, collapsed } => {
                    self.chat.set_thinking(show, collapsed);
                    for chat in self.subagent_chats.values_mut() {
                        chat.set_thinking(show, collapsed);
                    }
                    if let Some((_, chat)) = self.preview.as_mut() {
                        chat.set_thinking(show, collapsed);
                    }
                }
                Update::SearchReady { target, error } => {
                    self.session_action_pending = false;
                    if let Some(error) = error {
                        self.chat.push_error(&error);
                        merge_withdrawn(&mut self.composer, &format!("/deepsearch {target}"));
                        while !self.queue.is_empty() {
                            self.withdraw_queued(0);
                        }
                    } else {
                        self.mark_tab_used();
                        self.send_message(Queued { text: target, attachments: Vec::new() });
                    }
                }
                Update::Finished { run_id } => {
                    if self.run_id.as_deref() == Some(run_id.as_str()) {
                        self.run_id = None;
                    }
                    self.running = false;
                    self.pending = None;
                    // 兜底：`run.completed` / `run.failed` 事件漏掉时也把卡片收口，
                    // 不能因为一条事件没到就永远转圈。
                    self.chat
                        .close_running_tools("工具调用在回合结束前未收到结果。");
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
                    self.advance_queue();
                }
                Update::SessionActionDone(ok) => {
                    if self.session_action_pending {
                        self.session_action_pending = false;
                        if ok {
                            self.advance_queue();
                        } else {
                            while !self.queue.is_empty() {
                                self.withdraw_queued(0);
                            }
                        }
                    }
                }
                Update::Sessions { rows, current } => {
                    self.sessions = rows;
                    // 先记住「这份列表之前界面以为的当前会话」：换工作区重起内核之后，
                    // 空占位会被丢掉，这一格要就地改成新会话（见 `align_tabs`）。
                    let previous = self.meta.session.clone();
                    if !current.is_empty() {
                        self.meta.session = current;
                    }
                    // 标签的表头就靠这份列表：补 id、换标题、缺格补格。
                    // 先借出去再还回来，免得 `&self.sessions` 和 `&mut self` 打架。
                    let rows = std::mem::take(&mut self.sessions);
                    let current = self.meta.session.clone();
                    self.sync_tabs(&rows, &current, &previous);
                    self.sessions = rows;
                }
                Update::History { request, items } => {
                    // 迟到的旧结果：这期间人已经点过「新建」或另一个会话，这份正文属于
                    // 上一次请求，不属于眼前这一格。铺进来就会把旧会话的记录画进新会话，
                    // 还顺手把新会话的「空占位」标记清掉——之后切回它，内核已经把这条
                    // 0 消息的会话回收了，只剩一句「会话不存在」。
                    if request == self.switch_seq {
                        if !items.is_empty() {
                            // 回放里有内容：这一格不是空占位，内核退场时不会被丢掉。
                            self.mark_tab_used();
                        }
                        self.recovery = None;
                        self.chat.clear();
                        self.todo.clear();
                        Self::fill_chat(items, &mut self.chat);
                        self.backend.send(Command::ListSessions);
                    }
                }
                // 切会话成功：标签栏里选中的那格留下来，页面回到对话。
                Update::Switched { request } => {
                    if request == self.switch_seq {
                        self.tab_switch = None;
                        self.view = View::Chat;
                        if self.status == "切换中…" {
                            self.status = "就绪".to_string();
                        }
                    }
                }
                Update::SwitchFailed {
                    request,
                    session_id,
                    message,
                    missing,
                } => {
                    // 旧请求的失败同样不认：那一次的标签早就不在眼前了，摘它只会摘错格。
                    if request == self.switch_seq {
                        self.switch_failed(&session_id, message, missing)
                    }
                }
                // 只读预览：写进预览那份正文，绝不碰 `chat`（那还是内核手上这一回合）。
                Update::Preview { session_id, items } => {
                    self.preview_ready(&session_id, items);
                }
                Update::PreviewFailed { message } => {
                    // 会话没了：预览收起来，退回内核手上那一格，并说清为什么。
                    self.preview = None;
                    self.land_on_live_tab();
                    self.chat.push_notice(&message);
                }
                Update::Settings {
                    approval,
                    effort,
                    model,
                    model_label,
                    snapshot,
                } => {
                    self.approval = approval;
                    self.effort = effort;
                    if !model.is_empty() {
                        self.meta.model = model;
                        self.model_label = model_label;
                    }
                    self.snapshot = snapshot;
                }
                Update::Tasks(rows) => self.tasks = rows,
                Update::Renamed(title) => {
                    // 标签上的名字当场换掉，别等下一次拉列表才更新。
                    if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                        if matches!(tab.target, TabTarget::Session(_)) {
                            tab.title = title.clone();
                        }
                    }
                    self.chat
                        .push_notice(&format!("会话已重命名为「{title}」。"));
                    self.backend.send(Command::ListSessions);
                }
                Update::Models(rows) => self.models = rows,
                Update::Mcp {
                    settings,
                    status,
                    error,
                } => {
                    self.mcp_settings = settings;
                    self.mcp = status;
                    self.mcp_load_error = error;
                    self.mcp_busy = false;
                }
                Update::McpSaved {
                    settings,
                    status,
                    notice,
                    error,
                    close_form,
                } => {
                    // 写成功＝配置换成刚读回来的那一份；只有「保存 Server」才收表单，
                    // 改全局开关时不能把正在填的草稿顺手关掉。
                    self.mcp_settings = settings;
                    self.mcp = status;
                    self.mcp_load_error = error;
                    self.mcp_notice = notice;
                    self.mcp_error.clear();
                    self.mcp_pending = None;
                    if close_form {
                        self.mcp_draft = None;
                    }
                    self.mcp_busy = false;
                }
                Update::McpFailed(message) => {
                    // 失败时表单与草稿留着：改一处再存即可。
                    self.mcp_error = message;
                    self.mcp_busy = false;
                }
                Update::Skills(rows) => self.skills = rows,
                Update::Clis(rows) => {
                    self.clis = rows;
                    self.cli_pending = None;
                }
                Update::Projects(rows) => self.projects = rows,
                Update::Diagnostics(text) => self.diagnostics = text,
                Update::ToolSwitches(rows) => {
                    self.tool_switches = rows;
                    self.tool_error.clear();
                }
                Update::ToolSwitchesFailed(message) => {
                    // 读失败就把旧表清掉：留着上一份（或全空）再配一句「没有读到」，
                    // 说的都不是真事。
                    self.tool_switches.clear();
                    self.tool_error = message;
                }
                Update::PromptAppend(text) => self.prompt_append = text,
                Update::SystemPrompt { text, dir } => {
                    self.system_prompt = text;
                    self.prompt_templates = dir;
                }
                Update::PromptHistory(rows) => self.prompt_history = rows,
                Update::InputHistory(rows) => {
                    // 与 TUI 的 seed_history 同口径：清空重填、跳过空串与相邻重复、
                    // 封顶 200 条（旧 → 新，上键从末尾开始翻）。
                    self.history.clear();
                    for text in rows {
                        if text.is_empty() {
                            continue;
                        }
                        if self.history.last().map(String::as_str) != Some(text.as_str()) {
                            self.history.push(text);
                        }
                    }
                    if self.history.len() > 200 {
                        let overflow = self.history.len() - 200;
                        self.history.drain(..overflow);
                    }
                    self.history_cursor = None;
                }
                Update::Agents(catalog) => {
                    self.agents = Some(catalog);
                    self.agent_busy = false;
                }
                Update::AgentSaved(catalog) => {
                    // 写成功＝表单收工：清单换成刚读回来的那一份，报错清空。
                    self.agents = Some(catalog);
                    self.agent_draft = None;
                    self.agent_error.clear();
                    self.agent_pending = None;
                    self.agent_busy = false;
                }
                Update::AgentFailed(message) => {
                    // 失败时表单留着：名字、提示词都还在，改一处再存即可。
                    self.agent_error = message;
                    self.agent_busy = false;
                }
                Update::Mode(mode) => {
                    self.meta.mode = mode.clone();
                    self.mode = mode;
                    // 模式区块就挂在 system prompt 尾巴上，提示词页的正文明细跟着变。
                    self.backend.send(Command::LoadSystemPrompt);
                }
                Update::NetApproval(pending) => self.net = pending,
                Update::EscapeApproval(pending) => self.escape = pending,
                Update::Config(sections) => self.config = sections,
                Update::ConfigSaved { section, key, text } => {
                    if matches!(self.settings_tab, SettingsTab::Config(current) if current == section)
                        && self.config_edit.as_ref() == Some(&(key, text))
                    {
                        self.config_edit = None;
                    }
                }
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
                    self.entity_error_pane.clear();
                    if self.entity_close {
                        self.entity_draft = None;
                        self.entity_close = false;
                    }
                }
                Update::EntityFailed {
                    collection,
                    message,
                } => {
                    self.entity_busy = false;
                    self.entity_close = false;
                    self.entity_error = message;
                    self.entity_error_pane = collection;
                }
                // 只有 `--probe` 会发这条；正常运行期不该有界面消费它。
                Update::ReviewProbe(line) => eprintln!("{line}"),
            }
        }
    }

    /// 公开事件 → 界面状态（事件名与 `docs/API.md` 一致）。
    fn apply_event(&mut self, name: &str, data: &Value) {
        // 子代理的过程不进主会话：按任务分格，落到它自己那页只读正文里。
        if name.starts_with("subagent.") {
            self.apply_subagent(name, data);
            return;
        }
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or("");
        match name {
            "assistant.delta" => {
                self.chat.append_delta(text("delta"));
                self.stream_output(text("delta"));
            }
            // 下面四条只在嵌入模式（`stream_partials`）出现，见 `docs/API.md` 的可选事件。
            "assistant.reasoning" => {
                // 思考段也是模型吐出来的字：TUI 的速率把两者一起算，桌面端照同一口径。
                self.chat.append_reasoning(text("delta"));
                self.stream_output(text("delta"));
            }
            // 流中断、重试：这一轮已计入的估算量作废，速率回到上一次的平均值。
            "assistant.rollback" => {
                self.chat.rollback_stream();
                self.stream.rollback();
                self.usage.live = 0;
                self.usage.rate = self.stream.rate();
            }
            "tool.call_started" => {
                let call_id = text("tool_call_id");
                if self.chat.tool_call_started(call_id, text("tool")) {
                    self.chat.mark_tool_reveal(call_id);
                }
            }
            "tool.call_arguments" => self
                .chat
                .tool_arguments(text("tool_call_id"), text("delta")),
            "tool.output" => {
                let ok = data.get("ok").and_then(Value::as_bool);
                self.chat
                    .tool_output(text("tool_call_id"), ok, text("output"));
            }
            "tool.started" => {
                let tool = text("tool");
                if !tool.is_empty() {
                    let arguments = data
                        .get("arguments")
                        .cloned()
                        .unwrap_or(Value::Object(Default::default()));
                    let call_id = text("tool_call_id");
                    if self.chat.tool_started(call_id, tool, arguments) {
                        self.chat.mark_tool_reveal(call_id);
                    }
                }
            }
            "tool.completed" => {
                let ok = data.get("ok").and_then(Value::as_bool).unwrap_or(false);
                self.chat
                    .tool_finished(text("tool_call_id"), ok, text("output"));
            }
            "todo.updated" => {
                // `update_todos` 成功不产生 `tool.completed`（清单改由这条事件承载）：
                // 流式阶段立起来的卡片在这里就地收口成成功，否则永远停在「调用中」。
                self.chat.settle_tools(Some("update_todos"), true, "");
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
                // 回合已结束：仍停在「调用中」的卡片拿不到结果了，统一收口。
                self.chat
                    .close_running_tools("工具调用在回合结束前未收到结果。");
                self.status = "就绪".to_string();
                self.todo.clear();
                // 速率**不归零**：TUI 的规矩是「回合结束后平均值保留」，停下来还能看到
                // 刚才跑多快；下一次出字时会接着算会话平均。
                self.stream.settle();
                self.usage.live = 0;
                self.usage.rate = self.stream.rate();
            }
            "run.failed" => {
                self.recovery = Recovery::from_event(name, data, self.run_id.as_deref());
                let message = match text("message") {
                    "" => "生成任务失败。",
                    other => other,
                };
                self.chat.push_error(message);
                // 失败收尾：还挂着的工具卡同样收口，别留着转圈。
                self.chat
                    .close_running_tools("工具调用在回合结束前未收到结果。");
                crate::log::line(&format!("回合失败：{message}"));
                self.status = "出错".to_string();
            }
            "run.cancelled" => {
                self.recovery = Recovery::from_event(name, data, self.run_id.as_deref());
                self.chat.push_notice("已取消本次生成。");
                self.chat
                    .close_running_tools("工具调用在回合结束前未收到结果。");
                self.status = "就绪".to_string();
            }
            "status.changed" => {
                let message = text("message");
                if !message.is_empty() {
                    self.status = message.to_string();
                }
            }
            "usage.updated" => {
                // 一次模型调用的权威结算：IN/OUT 换成内核给的数，之前那条流式估算
                // 已经算进 OUT 里了（否则会一直挂在「输出」上重复计数）。
                self.usage.input = data
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.usage.output = data
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.stream.settle();
                self.usage.live = 0;
                self.usage.rate = self.stream.rate();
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

    /// 一条子代理事件：按任务分一格标签，把它自己那段过程拼成只读正文。
    ///
    /// 分格用「任务号优先、没有才用批次号」：一个任务重试会换批次，但在标签栏里
    /// 人看的是「这一个子代理」，不该越开越多格。
    fn apply_subagent(&mut self, name: &str, data: &Value) {
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or("");
        let batch = text("batch_id").to_string();
        let task = text("task_id").to_string();
        let agent = text("agent_type");
        let key = if task.is_empty() {
            batch.clone()
        } else {
            task.clone()
        };
        if key.is_empty() {
            return;
        }
        // 收尾事件之后这一格不再转。
        let running = !matches!(
            name,
            "subagent.batch.finished"
                | "subagent.task.finished"
                | "subagent.task.completed"
                | "subagent.task.failed"
                | "subagent.task.cancelled"
                | "subagent.task.approval_cancelled"
        );

        let mut created = false;
        let mut index = self.tabs.iter().position(|tab| match &tab.target {
            TabTarget::Subagent { task: t, batch: b } => {
                (!task.is_empty() && *t == task) || (!batch.is_empty() && *b == batch)
            }
            _ => false,
        });
        if index.is_none() {
            // 这一格是被人关掉的：事件继续来也不再自己弹出来（去任务页点「查看会话」才重开）。
            if self.closed_subagents.contains(&key) {
                return;
            }
            let title = if agent.is_empty() {
                "子代理".to_string()
            } else {
                format!("子代理 · {agent}")
            };
            self.tabs
                .push(Tab::subagent(task.clone(), batch.clone(), title));
            created = true;
            index = Some(self.tabs.len() - 1);
        }
        let index = index.unwrap();
        // 任务页先开的占位标签只有任务号：批次号第一次出现时补上。
        if let TabTarget::Subagent { batch: b, .. } = &mut self.tabs[index].target {
            if b.is_empty() && !batch.is_empty() {
                *b = batch.clone();
            }
        }
        let active = index == self.active_tab;
        let tab = &mut self.tabs[index];
        tab.running = running;
        if !active {
            tab.unread = true;
        }

        // 子代理那格第一次出内容：新的一份先接住当前的版式。对话区大小本来就一样，
        // 不接的话第一次点开这一格要先空一帧、再按默认视窗高重排——切标签时看到的那一下闪。
        if !self.subagent_chats.contains_key(&key) {
            let mut chat = Chat::new();
            chat.adopt_layout(&self.chat);
            self.subagent_chats.insert(key.clone(), chat);
        }
        let chat = self.subagent_chats.get_mut(&key).expect("上面刚补上");
        match name {
            "subagent.turn.text" => chat.append_delta(text("text")),
            "subagent.turn.reasoning" => chat.append_reasoning(text("text")),
            "subagent.turn.rollback" => chat.rollback_stream(),
            "subagent.retry" => chat.push_notice(&format!("重试：{}", text("message"))),
            "subagent.tool.started" => {
                let arguments = data.get("arguments").cloned().unwrap_or(Value::Null);
                let call_id = text("call_id");
                if chat.tool_started(call_id, text("tool"), arguments) {
                    chat.mark_tool_reveal(call_id);
                }
            }
            "subagent.tool.completed" => {
                let ok = data.get("ok").and_then(Value::as_bool).unwrap_or(false);
                chat.tool_finished(text("call_id"), ok, text("output"));
            }
            "subagent.task.started" | "subagent.task.running" => {
                let who = if agent.is_empty() { "子代理" } else { agent };
                chat.push_notice(&format!("{who} 开始执行。"));
            }
            "subagent.task.completed" => {
                chat.finish("");
                chat.close_running_tools("工具调用在回合结束前未收到结果。");
                chat.push_notice("子代理完成。");
            }
            "subagent.task.failed" => {
                chat.close_running_tools("工具调用在回合结束前未收到结果。");
                chat.push_error("子代理失败。")
            }
            "subagent.task.cancelled" | "subagent.task.approval_cancelled" => {
                chat.close_running_tools("工具调用在回合结束前未收到结果。");
                chat.push_notice("子代理已取消。");
            }
            "subagent.batch.finished" | "subagent.task.finished" => {
                chat.close_running_tools("工具调用在回合结束前未收到结果。");
                chat.finish("");
            }
            _ => {}
        }

        if created {
            self.chat.push_notice("子代理已启动，标签栏里新开了一页。");
        }
    }

    /// 回车发送。**必须在一整页画完之后调**：输入框（cpui 的 textarea）会在自己那一趟里
    /// 把这一下 Enter 当换行插进 `composer`，先发后画的话换行会被落到清空后的输入框里，
    /// 变成「消息发出去、输入框里留一个空行」。
    ///
    /// 也因为聚焦的控件已经把键认领走了，`key_pressed` / `shortcut_pressed` 都拿不到 Enter，
    /// 只能读这一帧的原始按键：带 Shift 或 Ctrl 的 Enter 留给换行，输入法组字中（`preedit`
    /// 非空）的那一下 Enter 是在选字。
    fn enter_submit(&mut self, ui: &mut Ui<'_>) {
        // 这一帧的 Enter 已经在候选菜单里当过「补全」了：别再顺手发出去。
        if self.palette.ate_enter {
            self.palette.ate_enter = false;
            return;
        }
        let enter_send = {
            let input = ui.input();
            input.keys.contains(&Key::Enter)
                && !input.shift
                && !input.command
                && input.preedit.is_empty()
        };
        if enter_send && self.enter_sends() {
            self.submit();
        }
    }

    fn cancel_run(&self, source: &str) {
        if let Some(run_id) = self.run_id.as_ref() {
            crate::log::line(&format!("请求停止回合 {run_id}，来源 {source}"));
            self.backend.send(Command::Cancel(run_id.clone()));
        }
    }

    /// 键盘快捷键：Ctrl+Z 撤回输入、Esc 取消 / 返回、空输入框里上下键翻历史
    /// （Enter 发送见 `enter_submit`，它得排在画完之后）。
    fn shortcuts(&mut self, ui: &mut Ui<'_>) {
        // 大图开着：Esc 先关它，别顺手把回合也取消了。
        if self.lightbox.is_some() && ui.key_pressed(Key::Escape) {
            self.lightbox = None;
            return;
        }
        // 关窗被托盘截住了，键盘上得留一条真正退出的路。
        if ui.shortcut_pressed(Shortcut::new('q').ctrl()) {
            crate::tray::request_quit();
            self.should_quit = true;
            return;
        }
        // 选择器自己处理方向键与 Esc，生成中关闭菜单也不能中断回合。
        if self.model_picker || (self.view == View::Chat && self.palette.effort_open) {
            return;
        }
        if ui.shortcut_pressed(Shortcut::new('z').ctrl()) {
            if let Some(previous) = self.undo.pop() {
                self.composer = previous;
                self.last_composer = self.composer.clone();
            }
        }
        if ui.key_pressed(Key::Escape) {
            // 候选菜单开着时，Esc 先关菜单（Codex 的 popup 先吃键），别顺手把回合取消了。
            if !self.palette.closed
                && !crate::commands::palette(self.composer.as_str(), &self.skills).is_empty()
            {
                self.palette.closed = true;
                return;
            }
            if self.net.is_some() || self.escape.is_some() || !ui.input().preedit.is_empty() {
                return;
            }
            if let Some(pending) = self.pending.take() {
                let run_id = self.run_id.clone().unwrap_or_default();
                self.backend.send(match pending {
                    Pending::Confirm { confirmation_id, .. } => Command::Confirm {
                        run_id, confirmation_id, approved: false,
                    },
                    Pending::Question { question_id, .. } => Command::DismissQuestion { run_id, question_id },
                });
            } else if self.on_preview() {
                // 只看了一眼的那一页：Esc 退回内核手上这一格，别顺手把回合取消了。
                self.land_on_live_tab();
            } else if self.view != View::Chat {
                self.view = View::Chat;
            } else if self.running && !self.on_subagent_tab() {
                self.cancel_run("Esc");
            }
        }
        // 只有输入框空着才抢上下键：里面有字时那是光标移动。
        if self.view == View::Chat
            && !self.on_preview()
            && self.composer.trim().is_empty()
            && !self.history.is_empty()
        {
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
        if !attach::add(&mut self.attach, path) {
            return;
        }
        if let Some(item) = self.attach.last() {
            crate::log::line(&format!("附加文件：{}", item.path.display()));
        }
    }

    /// 附件里的图片 → 视觉通道载荷：视觉只吃 png/jpeg/webp，
    /// 所以 bmp/gif 之类先解码再转 PNG；单张超过 8 MB 只留路径（别把请求顶爆）。
    fn take_images(attachments: &mut Vec<attach::Attachment>) -> Vec<TurnImageAttachment> {
        let images: Vec<TurnImageAttachment> = attachments
            .drain(..)
            .filter(|item| item.kind == attach::Kind::Image)
            .filter_map(|item| vision_payload(&item.path))
            .collect();
        if !images.is_empty() {
            crate::log::line(&format!("随消息准备 {} 张图片", images.len()));
        }
        images
    }

    fn advance_queue(&mut self) {
        if self.queue.is_empty() {
            self.finish_preview();
            return;
        }
        let next = self.queue.remove(0);
        if is_session_action(&next.text) {
            self.run_command(&next.text);
        } else {
            self.send_message(next);
        }
    }

    fn send_message(&mut self, mut next: Queued) {
        self.recovery = None;
        for item in &next.attachments {
            next.text.push_str(&format!("\n#{} = {}", item.index, item.path.display()));
        }
        let images = Self::take_images(&mut next.attachments);
        self.chat.push_user(&next.text);
        self.status = "提交中".to_string();
        self.running = true;
        self.backend.send(Command::Submit(next.text, images));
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
    /// 回车能不能当「发送」：只在对话页、没有弹层挡着、`/model` 选择器也没开着。
    ///
    /// 命令菜单开着时仍然算能发——那时输入框里是 `/exit` 这种待执行的命令，回车就是执行它。
    fn enter_sends(&self) -> bool {
        self.view == View::Chat
            && !self.on_subagent_tab()
            && !self.on_preview()
            && self.net.is_none()
            && self.escape.is_none()
            && self.pending.is_none()
            && !self.model_picker
            && !self.palette.effort_open
            && self.lightbox.is_none()
    }

    fn submit(&mut self) {
        // 子代理那页与只读预览页都没画输入区，这里再兜一层，别让回车把话发进主会话。
        if self.on_subagent_tab() || self.on_preview() {
            return;
        }
        // 先展开粘贴占位符，再按老规矩处理命令与附件图例。
        if !self.pastes.is_empty() {
            let expanded = self.expand_pastes(self.composer.trim());
            self.composer = expanded;
            self.pastes.clear();
        }
        let text = self.composer.trim().to_string();
        if text.is_empty() {
            return;
        }
        // `/skill:<名> [任务]` 是运行期命令：注册表里没有它，加载技能的是内核那套
        // 「活动 Skill 上下文」（`omnicrawl-host` 的 `TurnRunner` 在提交前拦截）。
        // 所以它照常当一轮对话发出去；落到 `run_command` 只会变成一句「未知命令」。
        let skill_turn = commands::is_skill_command(&text);
        self.recovery = None;
        self.composer.clear();
        self.history_cursor = None;
        crate::log::line(&format!("提交 {} 字", text.chars().count()));
        if (text.starts_with('/') && !skill_turn) || matches!(text.as_str(), "退出" | "结束" | "再见") {
            if !self.attach.is_empty() {
                self.chat.push_notice("命令不接受附件，已保留在输入框。");
            }
            if (self.running || self.session_action_pending) && is_session_action(&text) {
                self.queue.push(Queued { text, attachments: Vec::new() });
            } else {
                self.run_command(&text);
            }
            return;
        }
        // 同一条连着发两次只记一次，和 TUI 的历史一样。
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            if self.history.len() > 200 {
                self.history.remove(0);
            }
        }
        let next = Queued { text, attachments: std::mem::take(&mut self.attach) };
        self.mark_tab_used();
        if self.running || self.session_action_pending {
            self.queue.push(next);
            return;
        }
        self.send_message(next);
    }

    /// 撤回一条排队消息：移出队列、正文回到输入框，接着改完再发。
    fn withdraw_queued(&mut self, index: usize) {
        if index >= self.queue.len() {
            return;
        }
        let item = self.queue.remove(index);
        merge_withdrawn(&mut self.composer, &item.text);
        crate::log::line(&format!("撤回排队消息 #{}", index + 1));
        for mut attachment in item.attachments {
            if !self.attach.iter().any(|old| old.path == attachment.path) {
                attachment.index = self.attach.len() + 1;
                self.attach.push(attachment);
            }
        }
        // 撤回后光标该落在末尾：换一个编辑区 id 就等于换一个光标（同补全那一套），
        // 再让输入区这一帧把焦点收回来，撤完就能直接改。
        self.palette.caret_anchor += 1;
        self.queue_state.refocus = true;
    }

    /// 新建会话：三个入口（会话页「新建」、`/新建` 命令、托盘菜单）共用这一条。
    ///
    /// 之前会话页的「新建」只发了 `Command::NewSession` 就完事——后端确实建了新会话，
    /// 但界面还停在会话列表上，看起来就是「点了没反应」。这里先把落点定下来：
    /// 切回对话页、当场清空上一段记录，再请后端换一个空会话（后端回来的
    /// `Update::History(空)` 会再清一次，是幂等的）。
    fn new_session(&mut self, source: &str) {
        self.start_session(None, source);
    }

    /// 在某个工作区下新建会话：会话页每个组头那颗按钮走这里。
    ///
    /// 不用先「打开工作区」再新建——`switch_session("", Some(root))` 本来就是「按新根重起
    /// 内核 + 建一条新会话」，一步到位；回来的 `Update::Ready` 会把侧栏工作区、模型和
    /// Skill 清单一起刷新。
    fn new_session_in(&mut self, workspace: &str, source: &str) {
        self.start_session(Some(workspace), source);
    }

    /// 新建会话的公共部分：`workspace` 为 `Some` 时换到那个工作区再建。
    fn start_session(&mut self, workspace: Option<&str>, source: &str) {
        // 新建会话要重起内核（换一条会话），回合在途时它被独占：这里先别动正文，
        // 否则清空之后才发现换不过去，正在跑的这段就从眼前消失了。
        if self.running {
            self.chat.push_notice(
                "当前回合还在跑，等它结束再新建会话（标签栏里的其他会话可以先看去）。",
            );
            return;
        }
        // 这一次请求独占一个号：之前还没回来的切换结果从此作废（见 `Update::History`）。
        self.switch_seq += 1;
        match workspace {
            Some(path) => self.backend.send(Command::NewSessionIn {
                request: self.switch_seq,
                workspace: path.to_string(),
            }),
            None => self.backend.send(Command::NewSession(self.switch_seq)),
        }
        self.view = View::Chat;
        self.recovery = None;
        self.chat.clear();
        self.todo.clear();
        self.pending = None;
        self.pending_delete = None;
        self.preview = None;
        // 手上要是还有一次没回来的切换，它的结果对新会话没意义了：丢掉这层「正等切换」。
        self.tab_switch = None;
        self.rename_draft.clear();
        self.status = "就绪".to_string();
        // 标签栏里先占一格：内核把新会话 id 报回来时（`Sessions` / `Started`）再填进去，
        // 这样多开的那几格不会因为「还没 id」而各自新起一格。
        match self
            .tabs
            .iter()
            .position(|tab| matches!(&tab.target, TabTarget::Session(id) if id.is_empty()))
        {
            Some(index) => {
                self.active_tab = index;
                self.tabs[index].unread = false;
                self.tabs[index].blank = true;
            }
            None => {
                self.tabs.push(Tab::session(String::new(), "新会话"));
                self.active_tab = self.tabs.len() - 1;
                self.tabs[self.active_tab].blank = true;
            }
        }
        match workspace {
            Some(path) => crate::log::line(&format!("新建会话（{source}，工作区 {path}）")),
            None => crate::log::line(&format!("新建会话（{source}）")),
        }
    }

    // ---------------------------------------------------------------- 标签
    //
    // 一个窗口里多开：主会话一格、子代理各一格。主会话的正文在内核里（切过去要重起
    // 内核重新回放），子代理的正文只活在内存里（`subagent.*` 事件拼出来的，关掉标签就没了）。

    /// 标签栏里为某个会话留一格并返回下标：id 相同的复用，空 id 的先把新 id 填给它。
    fn claim_session_tab(&mut self, id: &str, title: Option<&str>) -> usize {
        if !id.is_empty() {
            // 主动点开的会话：摘掉「关过」的记号，否则列表刷新时它会被当成不该回来的一格。
            self.closed_sessions.remove(id);
            if let Some(index) = self
                .tabs
                .iter()
                .position(|tab| matches!(&tab.target, TabTarget::Session(current) if current == id))
            {
                if let Some(title) = title {
                    self.tabs[index].title = title.to_string();
                }
                return index;
            }
            if let Some(index) = self.tabs.iter().position(
                |tab| matches!(&tab.target, TabTarget::Session(current) if current.is_empty()),
            ) {
                self.tabs[index].target = TabTarget::Session(id.to_string());
                if let Some(title) = title {
                    self.tabs[index].title = title.to_string();
                }
                return index;
            }
        }
        self.tabs.push(Tab::session(id, title.unwrap_or("会话")));
        self.tabs.len() - 1
    }

    /// 这一格有内容了：不再是可被内核回收的空占位。
    fn mark_tab_used(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            if matches!(tab.target, TabTarget::Session(_)) {
                tab.blank = false;
            }
        }
    }

    /// 把一份回放条目铺进某个对话区（调用方先清空）。
    fn fill_chat(items: impl IntoIterator<Item = HistoryItem>, chat: &mut Chat) {
        for item in items {
            match item {
                HistoryItem::User(text) => chat.push_user(&text),
                HistoryItem::Thinking(text) => chat.push_thinking(&text),
                HistoryItem::Assistant(text) => chat.push_assistant(&text),
                HistoryItem::Tool {
                    id,
                    name,
                    arguments,
                    ok,
                    output,
                } => {
                    chat.tool_started(&id, &name, arguments);
                    if let Some(ok) = ok {
                        chat.tool_finished(&id, ok, &output);
                    }
                }
            }
        }
    }

    /// 预览正文到货：铺进预览那一格，人当场就能翻。
    fn preview_ready(&mut self, session_id: &str, items: Vec<HistoryItem>) {
        // 到货慢了一拍、人已经点回内核那格了：这份快照没人看，丢掉。
        if !matches!(&self.preview, Some((id, _)) if id == session_id) {
            return;
        }
        let mut chat = Chat::new();
        chat.adopt_layout(&self.chat);
        Self::fill_chat(items, &mut chat);
        if let Some((_, slot)) = self.preview.as_mut() {
            // 版式（视窗高、宽度、校准系数）从占位上接过来：正文是新的一份，
            // 不该让它先按默认 600px 排一屏、下一帧再按真实高度重排——那一下就是
            // 点开别的会话时看到的抽动。
            chat.adopt_layout(slot);
            *slot = chat;
        }
    }

    /// 回合结束：还停在预览里就真正切过去（内核这会儿空闲了）。
    ///
    /// 生成中点开的那一格只有「看」，现在补上「切」——否则用户点了别的会话，
    /// 回合跑完之后还得再点一次才真回去。
    fn finish_preview(&mut self) {
        let Some((id, _)) = self.preview.take() else {
            return;
        };
        // 内核手上已经是这条了（期间别处切过）：什么也不用做。
        if id.is_empty() || id == self.meta.session {
            return;
        }
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| matches!(&tab.target, TabTarget::Session(current) if *current == id))
        else {
            return;
        };
        // 切换失败要退回「内核手上那一格」，不是退回这一格自己（那就是原地不动了）。
        let previous = self
            .tabs
            .iter()
            .position(|tab| {
                matches!(&tab.target, TabTarget::Session(current) if *current == self.meta.session)
            })
            .unwrap_or(self.active_tab);
        self.status = "切换中…".to_string();
        self.tab_switch = Some((index, previous));
        self.active_tab = index;
        self.send_switch(id);
    }

    /// 会话列表回来时把标签对齐：补 id、换标题，新会话补一格并选中。
    ///
    /// `previous` 是这份列表落地前界面以为的当前会话：内核重起把空占位丢掉之后，
    /// 靠它认出「眼前这一格已经被回收」，交给 `align_tabs` 就地改写。
    fn sync_tabs(&mut self, rows: &[SessionRow], current: &str, previous: &str) {
        // 对齐规则在 `align_tabs` 里（自由函数，好单测「换工作区不留下死标签」）。
        align_tabs(
            &mut self.tabs,
            &mut self.active_tab,
            rows,
            current,
            previous,
            &self.closed_sessions,
        );
    }

    /// 发一次换会话请求，领一个请求号。
    ///
    /// 号只在这里发：后端会把它原样带回来（`Update::History` / `Switched` /
    /// `SwitchFailed`），界面只认等于手上这个号的结果。否则「切旧会话」途中点了
    /// 「新建」，那次旧会话的正文回来时会把新会话那一格写成旧会话的样子。
    fn send_switch(&mut self, id: String) {
        self.switch_seq += 1;
        self.backend
            .send(Command::SwitchSession(id, self.switch_seq));
    }

    /// 生成中点一个会话标签，该不该只读预览而不是真切。
    ///
    /// 真切要重起内核，而回合在途时内核被独占（`switch_session` 会回 `RUN_ACTIVE`），
    /// 那一下只会把标签退回来、什么都不给。所以这时只读快照。
    fn previews_instead_of_switching(running: bool, id: &str, current: &str) -> bool {
        running && !id.is_empty() && id != current
    }

    /// 选一个标签：主会话要请内核换过去，子代理只换正文。
    ///
    /// 回合在途时内核被独占（换会话要重起内核），点别的会话标签只能**看**：切到一份
    /// 磁盘转录回放出来的只读正文上，内核那条继续在后台收流，回合结束时
    /// `finish_preview` 再真切过去。
    fn select_tab(&mut self, index: usize) {
        let previous = self.active_tab;
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        tab.unread = false;
        self.active_tab = index;
        self.view = View::Chat;
        let id = match &tab.target {
            TabTarget::Session(id) => id.clone(),
            TabTarget::Subagent { .. } => {
                // 子代理那格只是换正文：内核手上那条继续在后台跑，预览也该收起来。
                self.preview = None;
                return;
            }
        };
        // 已经是内核里那一个：不重起，省一次几秒的等待（预览也该收起来）。
        if id.is_empty() || id == self.meta.session {
            self.preview = None;
            return;
        }
        if Self::previews_instead_of_switching(self.running, &id, &self.meta.session) {
            self.open_preview(id);
            return;
        }
        // 正文不在这里清：等 `Update::History` 落地再换。切失败时对话区仍留着原来那段，
        // 否则一次失败的切换会先把正文清空、再只留一条报错。
        self.preview = None;
        self.status = "切换中…".to_string();
        self.tab_switch = Some((index, previous));
        self.send_switch(id);
    }

    /// 生成中点开别的会话：先挂一份空正文占位，再请后端从转录回放。
    fn open_preview(&mut self, id: String) {
        // 手上有同一格的快照就留着（翻回去不闪一下空白），换个会话才换一份。
        let same = matches!(&self.preview, Some((current, _)) if *current == id);
        if !same {
            // 占位也接一份版式：对话区大小没变，先按真实视窗高排着，正文到货时
            // 直接在同一个框里铺开，不用再「空一帧 → 按默认高排 → 再跳一次」。
            let mut placeholder = Chat::new();
            placeholder.adopt_layout(&self.chat);
            self.preview = Some((id.clone(), placeholder));
            self.backend.send(Command::PreviewSession(id));
        }
    }

    /// 换会话失败：收起「正等切换」的状态，必要时把这格死标签摘掉。
    ///
    /// 目标会话已经不在内核里时（空占位被丢弃、转录被删），这一格再点一次报一次；
    /// 关掉它还会因为下一次列表刷新把「当前会话」补回来，看着就像关不掉。所以直接摘掉，
    /// 再落到还活着的那一格。
    fn switch_failed(&mut self, session_id: &str, message: String, missing: bool) {
        let previous = self.tab_switch.take().map(|(_, previous)| previous);
        if missing {
            // 这一格要是「一句话都没说」的空会话，就不算丢失：内核退场会把 0 条消息的
            // 空占位连同索引记录一起丢掉（`SessionStore::discard_empty_session`），
            // 于是 /new → 切到别的会话 → 点回来时这条 id 已经不存在。用户点的是自己
            // 刚开的那一格，要的是一个空白新会话，不是「记录已经不存在，标签可以关掉」。
            // 那就把这一格还原成占位（空 id），重新要一条空会话；有内容的会话照旧报错，
            // 那种缺失是真丢了东西，得说清楚。
            if let Some(index) = self.tabs.iter().position(
                |tab| matches!(&tab.target, TabTarget::Session(current) if current == session_id),
            ) {
                if self.tabs[index].blank {
                    crate::log::line(&format!("空会话 {session_id} 已被内核回收，重开一条空会话"));
                    self.tabs[index].target = TabTarget::Session(String::new());
                    self.tabs[index].title = "新会话".to_string();
                    self.new_session("空会话已回收");
                    return;
                }
            }
            if let Some(index) = self.tabs.iter().position(
                |tab| matches!(&tab.target, TabTarget::Session(current) if current == session_id),
            ) {
                self.drop_tab(index);
            }
            self.land_on_live_tab();
            // 这条可能顺手新开了一条会话（`History` 会把对话区清一遍，提示跟着没了）：
            // 顶上留一条可关的横幅，让人知道刚才那格标签为什么自己不见了。
            if self.banner.is_none() {
                self.banner = Some(message.clone());
            }
        } else if let Some(previous) = previous {
            // 内核正忙 / 重起失败：标签还在，退回切换前那一格就行。
            self.active_tab = previous.min(self.tabs.len().saturating_sub(1));
        }
        if self.status == "切换中…" {
            self.status = "就绪".to_string();
        }
        self.chat.push_notice(&message);
    }

    /// 摘掉死标签之后落到还活着的那一格：内核手上那条优先，一格不剩就开一条新的。
    fn land_on_live_tab(&mut self) {
        let live = self.tabs.iter().position(
            |tab| matches!(&tab.target, TabTarget::Session(id) if !id.is_empty() && id == &self.meta.session),
        );
        if let Some(index) = live {
            self.select_tab(index);
        } else if self.tabs.is_empty() {
            self.new_session("会话已不存在");
        } else {
            self.active_tab = self.active_tab.min(self.tabs.len() - 1);
            self.select_tab(self.active_tab);
        }
    }

    /// 摘掉一格标签，并把选中项收进还剩下的范围。
    ///
    /// 关标签与「会话已经不存在了」共用这一段：两者的差别只在后面要不要换会话。
    fn drop_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(index);
        match tab.target {
            TabTarget::Session(id) => {
                // 记一笔「是自己关的」：列表刷新时别把这一格又补回来。
                if !id.is_empty() {
                    // 正看着这一格的快照：一起收掉，别让预览挂在一格已经没了的标签上。
                    if matches!(&self.preview, Some((current, _)) if *current == id) {
                        self.preview = None;
                    }
                    self.closed_sessions.insert(id);
                }
            }
            TabTarget::Subagent { task, batch } => {
                // 正文按「任务号，没有就用批次号」存的，两边都试一次。
                self.subagent_chats.remove(&task);
                self.subagent_chats.remove(&batch);
                // 记一笔「是自己关的」：这条任务后面还会来事件，别让它们把标签又弹回来。
                self.closed_subagents
                    .insert(if task.is_empty() { batch } else { task });
            }
        }
        if index < self.active_tab {
            self.active_tab -= 1;
        }
        self.active_tab = self.active_tab.min(self.tabs.len().saturating_sub(1));
    }

    /// 关一格标签：只关视图，不删会话；只剩一格时不给关。
    fn close_tab(&mut self, index: usize) {
        if self.tabs.len() <= 1 || index >= self.tabs.len() {
            return;
        }
        let was_active = index == self.active_tab;
        self.drop_tab(index);
        // 关的就是手上这一格：落到邻格，该换会话就换（同一格不重起）。
        if was_active && !self.tabs.is_empty() {
            self.select_tab(self.active_tab);
        }
    }

    /// 子代理会话开成一格标签（原来这里是「另起一个进程开独立窗口」）。
    fn open_subagent_tab(&mut self, task: &str, title: &str) {
        if let Some(index) = self.tabs.iter().position(
            |tab| matches!(&tab.target, TabTarget::Subagent { task: current, .. } if current == task),
        ) {
            self.select_tab(index);
            return;
        }
        self.tabs.push(Tab::subagent(task, String::new(), title));
        self.active_tab = self.tabs.len() - 1;
        self.view = View::Chat;
        // 重新点开就是「我改主意了」：摘掉「关过」的记号。
        self.closed_subagents.remove(task);
        // 这一格可能是「跑了一半才点开」：先清空，再请后端把这条任务的过程从头补一遍，
        // 否则打开就是一片空白，只能看后面新来的那几条。清空也要接着当前版式：
        // 对话区大小没变，先按真实视窗高排着，回放的正文直接铺进同一个框里。
        let mut chat = Chat::new();
        chat.adopt_layout(&self.chat);
        self.subagent_chats.insert(task.to_string(), chat);
        self.backend.send(Command::ReplaySubagent(task.to_string()));
    }

    /// 当前标签是不是子代理：那边是只读正文，不接人手发言。
    fn on_subagent_tab(&self) -> bool {
        matches!(
            self.tabs.get(self.active_tab).map(|tab| &tab.target),
            Some(TabTarget::Subagent { .. })
        )
    }

    /// 眼前这一页是不是「生成中翻看别的会话」的只读快照。
    ///
    /// 这一页不接人手发言：内核还在跑另一条会话的回合，发出去的话会落到它身上去。
    fn on_preview(&self) -> bool {
        !self.on_subagent_tab() && self.preview.is_some()
    }

    /// 执行一条斜杠命令。
    fn run_command(&mut self, text: &str) {
        if is_session_action(text) {
            self.session_action_pending = true;
        }
        match commands::parse(text) {
            Action::New => self.new_session("/新建"),
            Action::Archives => self.backend.send(Command::ListArchives),
            Action::ShowApproval => self.chat.push_notice(&format!("当前审批模式为 {}。", self.approval)),
            Action::ShowEffort => self.chat.push_notice(&format!("当前推理强度为 {}。", self.effort)),
            Action::DeepSearch(target) => self.backend.send(Command::DeepSearch(target)),
            Action::SpeakingStyle(flag) => match (flag, self.mode == "speaking-style") {
                (Some(true), false) => self.backend.send(Command::EnterMode("speaking-style".into())),
                (Some(false), true) => self.backend.send(Command::ExitMode),
                (_, true) => self.chat.push_notice("简洁回复模式已开启。"),
                (_, false) => self.chat.push_notice("简洁回复模式未开启。"),
            },
            Action::CollapseThinking(flag) => match flag {
                Some(value) => self.backend.send(Command::SetConfig {
                    section: "ui".into(), key: "thinking_collapsed".into(), value: Value::Bool(value),
                }),
                None => self.chat.push_notice(if self.chat.thinking_collapsed { "思考段默认折叠。" } else { "思考段默认展开。" }),
            },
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
            Action::Models => self.open_model_picker(),
            Action::SwitchModel(id) => self.backend.send(Command::SwitchModel(id)),
            Action::Workspace(path) => {
                if path.is_empty() {
                    self.chat.push_notice(&self.meta.workspace);
                } else {
                    let path = PathBuf::from(&self.meta.workspace).join(path.trim_matches('"'));
                    if !path.is_dir() {
                        self.chat.push_notice("工作区目录不存在。");
                    } else {
                        self.backend.send(Command::SwitchWorkspace(path.display().to_string()));
                    }
                }
            }
            Action::Settings => {
                self.reset_mcp_transient();
                self.settings_tab = SettingsTab::Runtime;
                self.load_settings_tab(SettingsTab::Runtime);
                self.view = View::Settings;
            }
            Action::OpenSettings(tab) => {
                self.reset_mcp_transient();
                self.cli_pending = None;
                self.settings_tab = tab;
                self.load_settings_tab(tab);
                self.view = View::Settings;
            }
            Action::Mode(mode) => self.backend.send(Command::EnterMode(mode)),
            Action::ExitMode => self.backend.send(Command::ExitMode),
            Action::Resume(id) => {
                // 走标签那条路径：生成中点开别的会话要变成只读预览，而不是发一条
                // 立刻被内核拒掉的换会话请求。
                let index = self.claim_session_tab(&id, None);
                self.select_tab(index);
            }
            Action::CleanMemory => self.backend.send(Command::CleanMemory),
            Action::Review(scope) => {
                if self.running {
                    self.chat
                        .push_notice("当前回合还在跑，等它结束再发起评审。");
                } else {
                    self.chat.push_notice(&format!(
                        "开始评审{}…",
                        if scope.is_empty() {
                            "未提交改动".to_string()
                        } else {
                            format!("范围 {scope}")
                        }
                    ));
                    self.backend.send(Command::Review(scope));
                }
            }
            Action::History(query) => {
                self.prompt_query = query;
                self.settings_tab = SettingsTab::Prompt;
                self.load_settings_tab(self.settings_tab);
                self.view = View::Settings;
            }
            Action::Clear => {
                self.recovery = None;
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

    /// 离开 MCP 栏（换栏 / 重新进设置）时把只对那一栏成立的临时态作废：
/// 编辑表单、报错、待确认删除与上一次回执都不该跟着跑到别处去。
    fn reset_mcp_transient(&mut self) {
        self.mcp_draft = None;
        self.mcp_error.clear();
        self.mcp_pending = None;
        self.mcp_notice.clear();
    }

    /// MCP 栏点出来的动作：表单状态在这里改，落盘统一发给后端 `SaveMcp`。
    fn on_mcp_action(&mut self, action: mcpview::Action) {
        match action {
            mcpview::Action::None => {}
            mcpview::Action::Refresh => {
                self.mcp_pending = None;
                self.backend.send(Command::LoadMcp);
            }
            mcpview::Action::SetGlobals(globals) => {
                self.mcp_pending = None;
                self.mcp_error.clear();
                self.mcp_busy = true;
                self.backend
                    .send(Command::SaveMcp(mcpview::Change::Globals(globals)));
            }
            mcpview::Action::New => {
                // 新建草稿的超时取全局默认值，省得每次从 30 改起。
                let timeout = self
                    .mcp_settings
                    .as_ref()
                    .map(|settings| settings.default_timeout_seconds)
                    .unwrap_or(30);
                self.mcp_pending = None;
                self.mcp_error.clear();
                self.mcp_draft = Some(mcpview::Draft::blank(timeout));
            }
            mcpview::Action::Edit(name) => {
                self.mcp_pending = None;
                if let Some(server) = self
                    .mcp_settings
                    .as_ref()
                    .and_then(|settings| settings.servers.iter().find(|item| item.name == name))
                {
                    self.mcp_draft = Some(mcpview::Draft::of(server));
                    self.mcp_error.clear();
                }
            }
            mcpview::Action::Save => {
                // 表单先留在原地（成功时后端推 `McpSaved` 且 `close_form` 为真才关，
                // 失败时内容不丢）：环境变量、请求头敲了一半再让人重敲一遍不可接受。
                if let Some(draft) = self.mcp_draft.clone() {
                    self.mcp_busy = true;
                    self.mcp_error.clear();
                    self.mcp_pending = None;
                    self.backend
                        .send(Command::SaveMcp(mcpview::Change::SaveServer(Box::new(draft))));
                }
            }
            mcpview::Action::Cancel => {
                self.mcp_draft = None;
                self.mcp_error.clear();
                self.mcp_pending = None;
            }
            mcpview::Action::ToggleServer { name, enabled } => {
                self.mcp_pending = None;
                self.mcp_error.clear();
                self.mcp_busy = true;
                self.backend
                    .send(Command::SaveMcp(mcpview::Change::SetServerEnabled { name, enabled }));
            }
            mcpview::Action::ArmDelete(name) => {
                // 第一次点只挂起，按钮变「确认删除」；点别处或刷新就作废。
                self.mcp_pending = Some(name);
                self.mcp_error.clear();
            }
            mcpview::Action::Delete(name) => {
                self.mcp_pending = None;
                self.mcp_error.clear();
                self.mcp_busy = true;
                self.backend
                    .send(Command::SaveMcp(mcpview::Change::DeleteServer { name }));
            }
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
            SettingsTab::Clis => Command::LoadClis,
            SettingsTab::Skills => Command::LoadSkills,
            SettingsTab::Projects => Command::LoadProjects,
            SettingsTab::Diagnostics => Command::LoadDiagnostics,
            // 子代理栏：定义清单（四层发现 + 诊断）一份读完。
            SettingsTab::Agents => Command::LoadAgents,
            // 配置栏一律先要整份快照，再按需补一段状态说明（沙盒才有）。
            SettingsTab::Config(_) => Command::LoadConfig,
            // 对象栏：一份清单一次读完（字段表随清单一起回来）。
            SettingsTab::Entities(collection) => Command::LoadEntity(collection.to_string()),
        });
        if let SettingsTab::Config("sandbox") = tab {
            self.backend.send(Command::LoadSandbox);
        }
        // 提示词页要两份：附加段草稿，加上合成后的 system prompt 全文
        // （模板 + 顾问准则 + 模式区块 + 附加段，只有后端拼得出来）。
        if let SettingsTab::Prompt = tab {
            self.backend.send(Command::LoadSystemPrompt);
            // 「提示词管理」那栏：最近用过的提问，按当前搜索词拉一遍。
            self.backend
                .send(Command::LoadPromptHistory(self.prompt_query.clone()));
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
            let _ = ui.dialog("net").title("沙盒内程序要联网").children(|ui| {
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
        // 跳出沙盒授权：工具线程正卡在等这一句回答，同样优先于工具审批。
        if let Some(pending) = self.escape.clone() {
            let EscapeApprovalData {
                id,
                reason,
                shell,
                command,
                diagnostic_command,
                remaining_seconds: remaining,
            } = pending;
            if !ui.is_dialog_open("escape") {
                ui.open_dialog("escape");
            }
            let mut decision = None;
            let _ = ui.dialog("escape").title("跳出沙盒授权").children(|ui| {
                ui.text(format!("原因：{reason}")).text_sm();
                ui.text(format!("Shell：{shell}")).text_sm();
                ui.text(format!("待执行命令：{command}")).mono().text_sm();
                if !diagnostic_command.is_empty() {
                    ui.text(format!("诊断命令：{diagnostic_command}")).mono().text_sm();
                }
                ui.text(format!("还有 {remaining} 秒，超时按不允许处理。"))
                    .text_sm()
                    .muted();
                ui.text("“总是允许”仅限当前工作区和会话，Shell、命令组合与判定原因均须相同。")
                    .text_sm()
                    .muted();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button("不允许").clicked() {
                        decision = Some(omnicrawl_host::sandbox::escape::EscapeDecision::Deny);
                    }
                    if ui.button("总是允许").clicked() {
                        decision =
                            Some(omnicrawl_host::sandbox::escape::EscapeDecision::AlwaysAllow);
                    }
                    if ui.button("允许一次").primary().clicked() {
                        decision =
                            Some(omnicrawl_host::sandbox::escape::EscapeDecision::AllowOnce);
                    }
                });
            });
            if let Some(decision) = decision {
                self.backend.send(Command::AnswerEscape { id, decision });
                self.escape = None;
                ui.close_dialog("escape");
            }
            return;
        }
        if ui.is_dialog_open("escape") {
            ui.close_dialog("escape");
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
                let mut remember = false;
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
                        if !self.meta.session.is_empty() && ui.button("本会话允许此工具").clicked() {
                            remember = true;
                        }
                        if ui.button("允许").primary().clicked() {
                            approved_clicked = Some(true);
                        }
                    });
                });
                if remember && !expired {
                    self.backend.send(Command::ApproveForSession {
                        run_id: self.run_id.clone().unwrap_or_default(),
                        confirmation_id: confirmation_id.clone(),
                    });
                    resolved = true;
                } else if let Some(approved) = approved_clicked.filter(|_| !expired) {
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
                        if ui.button("提交").primary().clicked() && !draft.trim().is_empty() {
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

    fn open_model_picker(&mut self) {
        if !self.models.loading {
            self.models = ModelList {
                loading: true,
                ..ModelList::default()
            };
        }
        self.model_picker = true;
        self.palette.closed = true;
        self.load_settings_tab(SettingsTab::Models);
    }

    /// 输入栏和 `/model` 共用模型选择窗口。
    fn model_dialog(&mut self, ui: &mut Ui<'_>) {
        // 真要卡住回合的弹层（网络审批 / 工具确认 / 追问）优先，选择器先收起来，别叠两层模态。
        if self.net.is_some() || self.escape.is_some() || self.pending.is_some() {
            self.model_picker = false;
        }
        if !self.model_picker {
            if ui.is_dialog_open("models") {
                ui.close_dialog("models");
            }
            return;
        }
        if !ui.is_dialog_open("models") {
            ui.open_dialog("models");
        }
        let mut chosen: Option<String> = None;
        let mut close = false;
        let _ = ui.dialog("models").title("切换模型").children(|ui| {
            chosen = views::model_picker(ui, &self.models);
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                if !self.models.loading
                    && (self.models.error.is_some() || self.models.rows.is_empty())
                    && ui.button("重试").clicked()
                {
                    self.load_settings_tab(SettingsTab::Models);
                }
                if ui.button("关闭").clicked() {
                    close = true;
                }
            });
        });
        // Esc 或点遮罩由 cpui 直接关，标志得跟着下来，否则下一帧又弹回来。
        if let Some(id) = chosen {
            if id != self.models.current {
                self.backend.send(Command::SwitchModel(id));
            }
            close = true;
        }
        if close || !ui.is_dialog_open("models") {
            self.model_picker = false;
            ui.close_dialog("models");
            self.queue_state.refocus = true;
            ui.request_repaint();
        }
    }

    /// 托盘菜单抛回来的动作：在界面这一帧执行（托盘线程改不了界面状态）。
    fn apply_tray_actions(&mut self) {
        for action in tray::take_actions() {
            match action {
                tray::Action::NewSession => self.new_session("托盘菜单"),
                tray::Action::CancelRun => {
                    if self.running {
                        self.cancel_run("托盘菜单");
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
    // CLI 注册表与输入框历史：本轮新增的两条设置读路径。
    backend.send(Command::LoadClis);
    backend.send(Command::LoadInputHistory);
    // 对象栏：六份清单各读一遍（字段表与行一起回来），验「清单 → 载荷 → 界面」这条链。
    for collection in [
        "models",
        "channels",
        "embeddings",
        "rerank",
        "decisions",
        "tts",
    ] {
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
    let mut clis = false;
    let mut input_history = false;
    while Instant::now() < deadline
        && (sections.is_none() || !sandbox || !review || !boot || entities < 6 || !clis || !input_history)
    {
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
                Update::Clis(rows) => {
                    println!("CLI 登记 {} 条", rows.len());
                    clis = true;
                }
                Update::InputHistory(rows) => {
                    println!("输入历史 {} 条", rows.len());
                    input_history = true;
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
                Update::EntityFailed {
                    collection,
                    message,
                } => {
                    eprintln!("读清单 {collection} 失败：{message}");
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
        backend.send(Command::NewSession(round));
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

    // 第三段：拿「刚建出来的空会话」去切工作区——这就是用户点「打开工作区文件夹」的动作。
    // 内核退出收尾会把 0 条消息的空占位连转录一起删掉；宿主若不在收尾之后复查，
    // 就会把这个已经没了的 id 递进 initialize，界面上看到的是
    // 「内核握手失败：内核拒绝握手：会话初始化失败：未找到会话：<id>」。
    let workspace = std::env::temp_dir().join(format!("omnicrawl-selftest-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&workspace);
    backend.send(Command::SwitchWorkspace(workspace.display().to_string()));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut switched = false;
    while Instant::now() < deadline && !switched {
        for update in backend.drain() {
            match update {
                Update::Notice(text) => {
                    if text.starts_with("已切换到工作区") {
                        println!("切工作区成功：{text}");
                        switched = true;
                    } else if text.contains("内核握手失败") || text.contains("未找到会话")
                    {
                        eprintln!("切工作区失败：{text}");
                        let _ = std::fs::remove_dir_all(&workspace);
                        return 5;
                    }
                }
                Update::Failed(detail) => {
                    eprintln!("切工作区失败：{detail}");
                    let _ = std::fs::remove_dir_all(&workspace);
                    return 5;
                }
                _ => {}
            }
        }
        if !switched {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    if !switched {
        eprintln!("切工作区没有等到结果");
        let _ = std::fs::remove_dir_all(&workspace);
        return 6;
    }
    let _ = std::fs::remove_dir_all(&workspace);
    0
}

impl App for Desktop {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // 帧耗时（`OMNI_DEBUG_LAYOUT` 下记账）：滚动卡顿要先知道慢在哪一帧，猜没用。
        let frame_start = std::time::Instant::now();
        // 外观只在真的换了时才写回：每帧 set 一次会把主题淡入淡出反复重启。
        if self.appearance != self.appearance_applied {
            ui.set_appearance(self.appearance);
            self.appearance_applied = self.appearance;
        }
        // 每帧登记唤醒器：后台线程推完事件就请求一帧，空闲时一帧都不画。
        self.backend.send(Command::Waker(ui.waker()));
        // 点了缩略图：`attach::preview` 只登记，这里决定开哪张。解码失败就保持原样。
        if let Some(path) = lightbox::take_request() {
            self.lightbox = lightbox::Lightbox::open(&path);
        }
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
        if self.booting {
            // 内核还在装配：欢迎页已经画出来，持续排帧让 Stage/Ready 更新及时反映到侧栏。
            ui.request_repaint();
        }
        self.apply_tray_actions();
        self.sync_tray();
        // 系统文件夹选择器关掉了：选中一个目录才换根，取消（空列表）就当没点过。
        // 换根本身是「重起内核」，所以选到的是眼下这个目录时直接跳过——
        // 用户手滑点回原处不该把内核重起一遍。
        if let Some(paths) = ui.file_dialog_result(OPEN_WORKSPACE_DIALOG) {
            if let Some(path) = paths.first().filter(|path| path.is_dir()) {
                let current = self.meta.workspace.as_str();
                let same = match (std::fs::canonicalize(path), std::fs::canonicalize(current)) {
                    // Windows 的路径不分大小写：`D:\Repo` 与 `d:\repo` 是同一个根。
                    (Ok(picked), Ok(current)) => picked
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&current.to_string_lossy()),
                    _ => path.display().to_string().eq_ignore_ascii_case(current),
                };
                if !same {
                    self.backend
                        .send(Command::SwitchWorkspace(path.display().to_string()));
                }
            }
        }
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
        // 正在等内核换会话：正文先盖一层「正在切换」，别让旧会话一直挂在那里。
        let switching = self.tab_switch.is_some();
        let mut cancel = false;
        let mut recover = false;
        let mut stop_tool = None;
        let allow_shortcuts = self.enter_sends() && !switching;
        let mut send = false;
        let mut open_models = false;
        let mut tab_action = tabs::Action::None;
        let mut picked: Option<String> = None;
        // 排队列表里点了撤回：整条要回到输入框重新编辑。
        let mut withdraw: Option<usize> = None;
        let mut sessions_action = SessionsAction::None;
        let mut settings_action = SettingsAction::None;
        let mut tasks_action = TasksAction::None;
        let mut open_workspace = false;

        {
            let Desktop {
                composer,
                status,
                running,
                recovery,
                running_tools,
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
                model_label,
                snapshot,
                rename_draft,
                settings_tab,
                models,
                mcp,
                mcp_settings,
                mcp_load_error,
                mcp_notice,
                mcp_draft,
                mcp_error,
                mcp_busy,
                mcp_pending,
                clis,
                cli_pending,
                skills,
                projects,
                diagnostics,
                tool_switches,
                tool_error,
                prompt_append,
                system_prompt,
                prompt_templates,
                prompt_history,
                prompt_query,
                config,
                config_note,
                config_edit,
                entities,
                entity_draft,
                entity_error,
                entity_error_pane,
                entity_busy,
                entity_pending,
                agents,
                agent_draft,
                agent_error,
                agent_busy,
                agent_pending,
                pending_delete,
                chat,
                attach,
                autostart,
                onejev,
                download,
                boot,
                appearance,
                title_press,
                title_anchor,
                sidebar_collapsed,
                git,
                tabs,
                active_tab: active_tab_index,
                subagent_chats,
                preview,
                palette: palette_state,
                queue_state,
                model_picker,
                ..
            } = self;

            ui.column().fill().bg(theme.background).children(|ui| {
                // 自绘标题栏：系统那条已经摘掉，三个窗口按钮就在这里。
                match ui::titlebar(ui, *sidebar_collapsed) {
                    TitleAction::Minimize => {
                        crate::log::trace("titlebar: minimize");
                        crate::chrome::minimize();
                    }
                    TitleAction::ToggleMaximize => {
                        crate::log::trace("titlebar: toggle-maximize");
                        crate::chrome::toggle_maximize();
                    }
                    TitleAction::Close => {
                        crate::log::trace("titlebar: close");
                        crate::chrome::close();
                    }
                    TitleAction::None => {}
                    TitleAction::ToggleSidebar => {
                        crate::log::trace("titlebar: expand-sidebar");
                        *sidebar_collapsed = false;
                        ui.request_repaint();
                    }
                }
                // 拖动与双击最大化：单击只记时间，真的拖起来（移动超过阈值）才把窗口
                // 交给系统，这样双击不会被「按下即拖动」吃掉。
                if let Some(anchor) = ui::titlebar_press(ui) {
                    crate::log::trace(&format!("titlebar: press at {:.0},{:.0}", anchor.0, anchor.1));
                    let now = Instant::now();
                    let double = title_press
                        .map(|last| now.duration_since(last) < Duration::from_millis(320))
                        .unwrap_or(false);
                    if double {
                        crate::chrome::toggle_maximize();
                        *title_press = None;
                        *title_anchor = None;
                    } else {
                        *title_press = Some(now);
                        *title_anchor = Some(anchor);
                    }
                }
                if let (Some(anchor), Some((x, y))) = (*title_anchor, ui.pointer()) {
                    if !ui.input().down {
                        *title_anchor = None;
                    } else if (x - anchor.0).abs() > 4.0 || (y - anchor.1).abs() > 4.0 {
                        *title_anchor = None;
                        *title_press = None;
                        crate::chrome::drag();
                    }
                }
                // 提示条先拷一份：闭包里要读文本，又要能把它关掉，直接借 banner 会打架。
                //
                // 套一层 `ui.key`：它只在出错时出现，要是按序号排进去，一出现一消失就把下面
                // 整棵树的 widget id 全挪一格，输入框里的焦点连同光标一起掉——报错之后
                // 光标点回去也打不进字。
                if let Some(text) = banner.clone() {
                    let mut dismiss = false;
                    ui.key("banner", |ui| {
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
                    });
                    if dismiss {
                        *banner = None;
                    }
                }

                // 后台 git 命令落地了：收回结果，并让 tick 重读状态。
                // 先把唤醒器交给面板：它的读命令在后台线程里跑，回来得叫醒界面，
                // 否则结果要等到下一次鼠标动作才画出来（看着像「面板打不开」）。
                git.attach_waker(ui.waker());
                git.poll(meta.workspace.as_str());
                // Git 面板开着才跑命令，且两秒一次：这里只是让缓存在绘制前是新鲜的。
                git.tick(meta.workspace.as_str());

                ui.row().fill().children(|ui| {
                    // 侧栏收起/展开走缓动：外层裁剪容器按 `open` 伸缩宽度，内层保持
                    // `SIDEBAR_WIDTH` 的固定排版并整体左移——因此过程中内容是被「推出去」，
                    // 而不是宽度变了再重新折行。完全收起后不再建这棵子树，正文直接铺满。
                    //
                    // cpui 的过渡按 0→1 计时（主题 motion 120ms）；目标放大到 2，
                    // 这条 250px 的行程就走 240ms，快慢更接近桌面端的抽屉手感。
                    let open = ui.animate(
                        "sidebar-open",
                        if *sidebar_collapsed { 0.0 } else { 2.0 },
                    ) / 2.0;
                    let width = ui::SIDEBAR_WIDTH * open;
                    if width > 0.5 {
                        ui.container(
                            cpui::Style::row()
                                .w(width)
                                .h_fill()
                                .overflow_hidden(),
                        )
                        .children(|ui| {
                            ui.container(
                                cpui::Style::column()
                                    .w(ui::SIDEBAR_WIDTH)
                                    .h_fill()
                                    .offset(-(ui::SIDEBAR_WIDTH - width), 0.0),
                            )
                            .children(|ui| {
                                match ui::sidebar(
                                    ui,
                                    meta,
                                    usage,
                                    todo,
                                    status.as_str(),
                                    approval.as_str(),
                                    *running,
                                    *view,
                                ) {
                                    Some(ui::SidebarAction::Go(target)) => {
                                        next_view = Some(target)
                                    }
                                    Some(ui::SidebarAction::Collapse) => {
                                        crate::log::trace("sidebar: collapse");
                                        *sidebar_collapsed = true;
                                        // 收起是缓动：下一帧才开始缩，空闲时不会自己出帧。
                                        ui.request_repaint();
                                    }
                                    Some(ui::SidebarAction::OpenWorkspace) => {
                                        crate::log::trace("sidebar: open workspace folder");
                                        open_workspace = true;
                                    }
                                    None => {}
                                }
                            });
                        });
                    }
                    // Git 面板的收放也走缓动，和左边侧栏同一个手感：宽度从 0 长到 300，
                    // 内层保持 300 的固定排版往右贴齐，过程中面板是被「抽出来 / 推回去」，
                    // 不是一帧之内跳出来——那一跳要把整篇正文重新折行，最像卡顿的就是它。
                    // 目标放大到 2，这条 300px 的行程走 240ms。
                    let git_open = ui.animate("git-open", if git.open { 2.0 } else { 0.0 }) / 2.0;
                    let git_width = ui::GIT_PANEL_WIDTH * git_open;
                    // 正文宽度自己算，不用 `fill()`：`fill()` 会把这一行剩下的宽度全吃掉，
                    // 后画的 300px 面板就被挤到窗口外面去了（有时要等一两帧布局才收回来，
                    // 表现就是「有时候打得开有时候打不开」）。扣掉侧栏和面板，宽度是确定的。
                    let content_w = (ui.window_size().0 - width - git_width).max(0.0);
                    ui.column().w(content_w).h_fill().children(|ui| {
                        // 标签栏横在所有页面之上：和浏览器一样，翻到设置页也不丢标签。
                        // 面板开关就地处理：这一帧后面就要画面板，等到帧末再翻状态，
                        // 面板得多等一帧（空闲时根本等不到，得靠鼠标动一下才出来）。
                        match tabs::bar(ui, tabs, *active_tab_index, git.open, content_w) {
                            tabs::Action::ToggleGit => {
                                git.toggle();
                                ui.request_repaint();
                            }
                            other => tab_action = other,
                        }
                        match *view {
                            View::Chat => {
                                // 子代理那格只有正文：那边是子代理自己的回合，不接人手发言。
                                let subagent = tabs.get(*active_tab_index).and_then(|tab| {
                                    match &tab.target {
                                        TabTarget::Subagent { task, batch } => {
                                            Some(if task.is_empty() {
                                                batch.clone()
                                            } else {
                                                task.clone()
                                            })
                                        }
                                        TabTarget::Session(_) => None,
                                    }
                                });
                                let opened = subagent
                                    .as_deref()
                                    .and_then(|key| subagent_chats.get_mut(key));
                                // 生成中翻看别的会话：这一页是磁盘快照，画成只读——
                                // 内核手上那回合还在跑，这里的话发不得。
                                let showing_preview = opened.is_none() && preview.is_some();
                                match opened {
                                    Some(chat) => {
                                        chatview::transcript(ui, chat);
                                        let running = tabs
                                            .get(*active_tab_index)
                                            .map(|tab| tab.running)
                                            .unwrap_or(false);
                                        chatview::readonly_footer(ui, running);
                                    }
                                    None if showing_preview => {
                                        let (_, shown) = preview
                                            .as_mut()
                                            .expect("showing_preview 成立时预览必然在");
                                        chatview::transcript(ui, shown);
                                        let title = tabs
                                            .get(*active_tab_index)
                                            .map(|tab| tab.title.as_str())
                                            .unwrap_or("会话");
                                        chatview::preview_footer(ui, title);
                                    }
                                    None => {
                                        stop_tool = chatview::live_transcript(ui, chat, running_tools);
                                        if allow_shortcuts && ui.key_pressed(Key::F8) && stop_tool.is_none() {
                                            stop_tool = running_tools.first().cloned();
                                        }
                                        // 切会话要重起内核，旧正文会留到 `Update::History` 到货；
                                        // 这一层等待遮罩让「已经点动了」当场可见。
                                        chatview::switch_scrim(ui, chat, switching);
                                        if let Some(action) = recovery.as_ref().filter(|_| !*running && !switching) {
                                            let label = if action.retry { "重试" } else { "继续 · F6" };
                                            recover = ui.button(label).clicked()
                                                || (allow_shortcuts && !action.retry && ui.key_pressed(Key::F6));
                                        }
                                        let palette =
                                            commands::palette(composer.as_str(), skills.as_slice());
                                        let queue_rows = queue
                                            .iter()
                                            .map(|item| chatview::QueuedLine {
                                                text: item.text.clone(),
                                                images: item.attachments.iter().filter(|a| a.kind == attach::Kind::Image).count(),
                                            })
                                            .collect::<Vec<_>>();
                                        let acted = chatview::composer(
                                            ui,
                                            composer,
                                            *running,
                                            &queue_rows,
                                            queue_state,
                                            &palette,
                                            attach,
                                            palette_state,
                                            chatview::ComposerSettings {
                                                model: model_label,
                                                effort,
                                                model_picker: *model_picker,
                                            },
                                        );
                                        open_models = acted.open_models;
                                        if let Some(level) = acted.effort {
                                            settings_action = SettingsAction::Effort(level.to_owned());
                                        }
                                        send = acted.send;
                                        cancel = cancel || acted.cancel;
                                        picked = acted.picked;
                                        withdraw = acted.withdraw;
                                        if acted.toggle_queue {
                                            queue_state.expanded = !queue_state.expanded;
                                        }
                                        if acted.send {
                                            crate::log::trace("composer: 点了发送");
                                        }
                                        if acted.cancel {
                                            crate::log::trace("composer: 点了停止");
                                        }
                                    }
                                }
                            }
                            View::Sessions => {
                                sessions_action = views::sessions(
                                    ui,
                                    sessions.as_slice(),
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
                                    clis: clis.as_slice(),
                                    cli_pending: cli_pending.as_deref(),
                                    projects,
                                    tool_switches,
                                    tool_error: tool_error.as_str(),
                                    prompt_append,
                                    system_prompt: system_prompt.as_str(),
                                    prompt_templates: prompt_templates.as_str(),
                                    prompt_history: prompt_history.as_slice(),
                                    prompt_query,
                                    config,
                                    config_note: config_note.as_str(),
                                    config_edit,
                                    entities: entities.as_slice(),
                                    entity_draft,
                                    entity_error: entity_error.as_str(),
                                    entity_error_pane: entity_error_pane.as_str(),
                                    entity_busy: *entity_busy,
                                    entity_pending,
                                    agents: agents.as_ref(),
                                    agent_draft,
                                    agent_error: agent_error.as_str(),
                                    agent_busy: *agent_busy,
                                    agent_pending,
                                    mcp_settings: mcp_settings.as_ref(),
                                    mcp_load_error: mcp_load_error.as_str(),
                                    mcp_notice: mcp_notice.as_str(),
                                    mcp_draft,
                                    mcp_error: mcp_error.as_str(),
                                    mcp_busy: *mcp_busy,
                                    mcp_pending,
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
                    });
                    // Git 面板贴在正文右侧：和左边的侧栏对称。`git.open` 关掉之后还要把
                    // 收回的动画走完，所以判据是「开着，或者宽度还没收到 0」。
                    if git.open || git_width > 0.5 {
                        ui.container(
                            cpui::Style::row()
                                .w(git_width)
                                .h_fill()
                                .overflow_hidden(),
                        )
                        .children(|ui| {
                            // 内层固定 300 宽、整体右移到底：面板是贴着窗口右沿被抽出来的，
                            // 过程中内部不重新折行。
                            ui.container(
                                cpui::Style::column()
                                    .w(ui::GIT_PANEL_WIDTH)
                                    .h_fill()
                                    .offset(-(ui::GIT_PANEL_WIDTH - git_width), 0.0),
                            )
                            .children(|ui| {
                                match ui::git_panel(ui, git) {
                                    ui::GitAction::Close => {
                                        crate::log::trace("git: close");
                                        git.close();
                                        // 收起的动画要在下一帧才开始：空闲时不会自己出帧。
                                        ui.request_repaint();
                                    }
                                    ui::GitAction::Refresh => {
                                        crate::log::trace("git: refresh");
                                        // 交给下一帧的 `tick` 去后台读，别在这里等两百毫秒。
                                        git.invalidate();
                                        ui.request_repaint();
                                    }
                                    ui::GitAction::Run(job) => {
                                        crate::log::trace("git: run job");
                                        git.start(meta.workspace.as_str(), job);
                                        // 「正在执行…」这一帧就得看见。
                                        ui.request_repaint();
                                    }
                                    ui::GitAction::None => {}
                                }
                            });
                        });
                    }
                });
            });

            if let Some(command) = picked {
                // 候选在 `chatview::composer` 里已经把命令写进输入框（键盘补全与鼠标
                // 点击走同一条路径），这里只补一个空格，接着打参数不用自己敲。
                // 这个空格不算「输入变了」：菜单的变更判断忽略末尾空白，见
                // `chatview::input_changed`——否则下一帧候选又摊开，Enter 会再被吃一次。
                if !composer.trim_end().ends_with(command.as_str()) {
                    composer.push_str(&command);
                }
                if !composer.ends_with(' ') {
                    composer.push(' ');
                }
            }
        }

        if open_models {
            self.open_model_picker();
        }
        if let Some(index) = withdraw {
            self.withdraw_queued(index);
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
        // 按钮只登记「要挑目录」：对话框在帧末开，结果下一帧从上面那段分支进来。
        if open_workspace {
            ui.show_file_dialog(
                OPEN_WORKSPACE_DIALOG,
                FileDialog::open_folder().title("选择工作区文件夹"),
            );
        }
        if cancel {
            self.cancel_run("停止按钮");
        } else if let (Some(run_id), Some(call_id)) = (&self.run_id, stop_tool) {
            self.backend.send(Command::InterruptTool { run_id: run_id.clone(), call_id });
        }
        if recover && !self.running {
            if let Some(action) = self.recovery.take() {
                self.running = true;
                self.status = "提交中".into();
                self.backend.send(Command::Recover(action.run_id));
            }
        } else if send {
            self.submit();
        }
        match tab_action {
            tabs::Action::None => {}
            tabs::Action::New => self.new_session("标签栏"),
            tabs::Action::Select(index) => self.select_tab(index),
            tabs::Action::Close(index) => self.close_tab(index),
            // 面板开关在标签栏那一行就地翻掉了（见上面的 match）：这里只兜个底。
            tabs::Action::ToggleGit => self.git.toggle(),
        }

        match sessions_action {
            SessionsAction::None => {}
            SessionsAction::Refresh => self.backend.send(Command::ListSessions),
            SessionsAction::New => self.new_session("会话页"),
            SessionsAction::NewInWorkspace(path) => self.new_session_in(&path, "会话页"),
            SessionsAction::Switch(id) => {
                // 点一行 = 多开一格标签（已经有那一格就切过去），不再挤掉手上这一格。
                self.pending_delete = None;
                let title = self
                    .sessions
                    .iter()
                    .find(|row| row.id == *id)
                    .map(|row| row.title.clone());
                let index = self.claim_session_tab(&id, title.as_deref());
                self.select_tab(index);
            }
            SessionsAction::Rename(title) => self.backend.send(Command::Rename(title)),
            SessionsAction::Delete(id) => {
                // 第一次点只挂牌，第二次才真删；点别的行会把牌子摘掉。
                if self.pending_delete.as_deref() == Some(id.as_str()) {
                    self.pending_delete = None;
                    // 顺手把那一格标签摘掉：会话都没了，留着点一次报一次。
                    if let Some(index) = self.tabs.iter().position(
                        |tab| matches!(&tab.target, TabTarget::Session(current) if *current == id),
                    ) {
                        if index != self.active_tab && self.tabs.len() > 1 {
                            self.tabs.remove(index);
                            if index < self.active_tab {
                                self.active_tab -= 1;
                            }
                        }
                    }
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
                self.cli_pending = None;
                // 清单的报错与配置草稿都只对「当时那一栏」成立，换栏必须作废：
                // 报错留着会挂到另一份清单头上，草稿留着会把 A 段的键写进 B 段
                // （`ConfigSave` 用的是当前段 + 草稿里的键）。
                self.entity_error.clear();
                self.entity_error_pane.clear();
                self.config_edit = None;
                self.config_note.clear();
                self.reset_mcp_transient();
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
            SettingsAction::SwitchModel(id) => {
                self.backend.send(Command::SwitchModel(id));
                self.load_settings_tab(SettingsTab::Models);
            }
            SettingsAction::SwitchWorkspace(path) => {
                self.backend.send(Command::SwitchWorkspace(path))
            }
            SettingsAction::ToggleTool { name, enabled } => {
                self.backend.send(Command::SetToolSwitch { name, enabled })
            }
            SettingsAction::SavePrompt => {
                let text = self.prompt_append.clone();
                self.backend.send(Command::SetPromptAppend(text));
                // 附加段是 system prompt 的尾巴：存完顺手把全文重读一遍。
                self.backend.send(Command::LoadSystemPrompt);
            }
            SettingsAction::ReloadPrompt => self.backend.send(Command::LoadSystemPrompt),
            SettingsAction::CliArmDelete(name) => self.cli_pending = Some(name),
            SettingsAction::CliDelete(name) => {
                self.cli_pending = None;
                self.backend.send(Command::DeleteCli(name));
            }
            SettingsAction::SearchPromptHistory => {
                let query = self.prompt_query.clone();
                self.backend.send(Command::LoadPromptHistory(query));
            }
            SettingsAction::UsePrompt(text) => {
                // 历史列表的用处就是「接着改」：填回输入框并跳回对话，焦点随后落在编辑区。
                self.composer = text;
                self.view = View::Chat;
            }
            SettingsAction::ConfigToggle {
                section,
                key,
                value,
            } => {
                self.backend.send(Command::SetConfig {
                    section: section.to_string(),
                    key,
                    value: Value::Bool(value),
                });
            }
            SettingsAction::ConfigValue {
                section,
                key,
                value,
            } => {
                // 下拉 / 步进器没有草稿阶段：选完或点一下就是最终值。
                self.backend.send(Command::SetConfig {
                    section: section.to_string(),
                    key,
                    value: Value::String(value),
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
                            value: Value::String(value),
                        });
                    }
                }
            }
            SettingsAction::ConfigCancel => self.config_edit = None,
            SettingsAction::EntityRefresh(collection) => {
                self.entity_pending = None;
                self.entity_error.clear();
                self.backend
                    .send(Command::LoadEntity(collection.to_string()));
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
            SettingsAction::AgentRefresh => {
                self.agent_pending = None;
                self.backend.send(Command::LoadAgents);
            }
            SettingsAction::AgentNew => {
                self.agent_pending = None;
                self.agent_error.clear();
                self.agent_draft = Some(agentview::Draft::blank());
            }
            SettingsAction::AgentEdit(name) => {
                self.agent_pending = None;
                if let Some(definition) = self
                    .agents
                    .as_ref()
                    .and_then(|catalog| catalog.definitions.iter().find(|item| item.name == name))
                {
                    self.agent_draft = Some(agentview::Draft::of(definition));
                    self.agent_error.clear();
                }
            }
            SettingsAction::AgentSave => {
                // 表单先留在原地（成功时后端推 `AgentSaved` 才关，失败时内容不丢）：
                // 提示词动辄几百行，一提交就清空、出错再让人重敲一遍是不可接受的。
                if let Some(draft) = self.agent_draft.clone() {
                    self.agent_busy = true;
                    self.agent_error.clear();
                    self.agent_pending = None;
                    self.backend.send(Command::SaveAgent(draft));
                }
            }
            SettingsAction::AgentCancel => {
                self.agent_draft = None;
                self.agent_error.clear();
                self.agent_busy = false;
                self.agent_pending = None;
            }
            SettingsAction::AgentArmDelete(name) => {
                // 第一次点只挂起，按钮变「确认删除」；点别处或刷新就作废。
                self.agent_pending = Some(name);
                self.agent_error.clear();
            }
            SettingsAction::AgentDelete(name) => {
                self.agent_pending = None;
                self.agent_error.clear();
                self.agent_busy = true;
                self.backend.send(Command::DeleteAgent(name));
            }
            SettingsAction::Mcp(action) => self.on_mcp_action(action),
            SettingsAction::ToggleAutostart => {
                // 注册表是唯一真相：写完立刻回读，界面显示的是「现在到底有没有」。
                let target = !self.autostart;
                match crate::autostart::set_enabled(target) {
                    Ok(()) => {
                        self.autostart = crate::autostart::enabled();
                        let note = if self.autostart {
                            format!("已登记开机自启：{}", crate::autostart::registered_command())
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
            TasksAction::Open { task, title } => self.open_subagent_tab(&task, &title),
        }

        // 回车发送排在整页画完之后：输入框那一趟已经把 Enter 当换行插进去了，这里再发,
        // 清空的是「带那个换行」的内容，下一帧输入框自然是空的。
        self.enter_submit(ui);

        // 弹层放在最后：它盖在整页之上，并且自己要吃键盘。
        self.dialogs(ui);
        // `/model` 的清单也画在弹层这一层（审批那种真要卡住回合的弹层优先，见函数里的判断）。
        self.model_dialog(ui);

        // 大图盖在所有东西之上（包括上面那些弹层）：这一层开着的时候，底下的按钮、输入框
        // 都只是背景，不该再收到点击。
        if let Some(light) = &mut self.lightbox {
            if !lightbox::show(ui, light) {
                self.lightbox = None;
            }
        }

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

        // 一帧超过 16ms 就记一行：滚动时连成片的慢帧是卡顿的直接证据。
        if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
            let spent = frame_start.elapsed().as_secs_f64() * 1000.0;
            if spent >= 16.0 {
                let view = match self.view {
                    View::Chat => "对话",
                    View::Sessions => "会话",
                    View::Settings => "设置",
                    View::Tasks => "任务",
                };
                crate::log::line(&format!(
                    "帧 {spent:.0}ms 视图={view} 块={} 偏移={:.0} 视窗={:.0}",
                    self.chat.blocks().len(),
                    self.chat.scroll,
                    self.chat.pane_h
                ));
            }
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
mod tab_tests {
    use super::{align_tabs, SessionRow, Tab, TabTarget};
    use std::collections::HashSet;

    fn row(id: &str, title: &str, messages: u64) -> SessionRow {
        SessionRow {
            id: id.to_string(),
            title: title.to_string(),
            updated: String::new(),
            messages,
            workspace: String::new(),
            current: false,
        }
    }

    fn blank_session(id: &str) -> Tab {
        let mut tab = Tab::session(id, "新会话");
        tab.blank = true;
        tab
    }

    /// 「打开工作区文件夹」：内核收尾把 0 条消息的旧会话连索引一起丢掉，回头报一个新 id。
    /// 手上这一格是空占位，就该被就地改写，而不是再补一格留一条点不开的死标签。
    #[test]
    fn workspace_switch_reuses_the_dead_blank_tab() {
        let mut tabs = vec![blank_session("s0")];
        let mut active = 0;
        let rows = vec![row("s1", "新会话", 0)];
        align_tabs(&mut tabs, &mut active, &rows, "s1", "s0", &HashSet::new());
        assert_eq!(tabs.len(), 1, "不该多出一格");
        assert!(
            matches!(&tabs[0].target, TabTarget::Session(id) if id == "s1"),
            "这一格应该改成新会话"
        );
        assert_eq!(active, 0);
        assert!(tabs[0].blank, "新开出来的会话仍然是空占位");
    }

    /// 那一格没被标成空占位（新会话还没落进索引、列表里查不到它的消息数），
    /// 但它是上一刻的当前会话、这一下从索引里消失了：同样是空占位，照样就地改写。
    #[test]
    fn workspace_switch_reuses_a_stale_unflagged_tab() {
        let mut tabs = vec![Tab::session("s0", "会话")];
        let mut active = 0;
        let rows = vec![];
        align_tabs(&mut tabs, &mut active, &rows, "s1", "s0", &HashSet::new());
        assert_eq!(tabs.len(), 1);
        assert!(matches!(&tabs[0].target, TabTarget::Session(id) if id == "s1"));
    }

    /// 加载旧会话期间点了「新建」：那一格刚领到的新 id 必须由列表认成空占位，
    /// 否则切回它时内核已经把这条 0 消息的会话回收了，只剩「会话不存在」。
    #[test]
    fn a_fresh_tab_is_flagged_blank_by_its_own_row() {
        let mut tabs = vec![
            Tab::session("old", "旧会话"),
            Tab::session("fresh", "新会话"),
        ];
        let mut active = 1;
        let rows = vec![row("old", "旧会话", 12), row("fresh", "新会话", 0)];
        align_tabs(
            &mut tabs,
            &mut active,
            &rows,
            "fresh",
            "old",
            &HashSet::new(),
        );
        assert_eq!(tabs.len(), 2, "两格各归各的会话");
        assert!(!tabs[0].blank, "旧会话有内容");
        assert!(tabs[1].blank, "新建那一格是空占位");
        assert_eq!(active, 1);
    }

    /// 有内容的会话不在标签里（别处换过会话）：照旧补一格，不许顶掉手上这一格。
    #[test]
    fn live_session_still_gets_its_own_tab() {
        let mut tabs = vec![Tab::session("s0", "旧会话")];
        let mut active = 0;
        let rows = vec![row("s0", "旧会话", 12), row("s1", "另一条", 3)];
        align_tabs(&mut tabs, &mut active, &rows, "s1", "s0", &HashSet::new());
        assert_eq!(tabs.len(), 2);
        assert!(matches!(&tabs[0].target, TabTarget::Session(id) if id == "s0"));
        assert!(matches!(&tabs[1].target, TabTarget::Session(id) if id == "s1"));
        assert_eq!(active, 1);
    }

    /// 刚点「新建」那一格 id 还是空的：当前会话的 id 直接填给它，不另开一格。
    #[test]
    fn empty_id_tab_takes_the_current_id() {
        let mut tabs = vec![blank_session("")];
        let mut active = 0;
        let rows = vec![row("s1", "新会话", 0)];
        align_tabs(&mut tabs, &mut active, &rows, "s1", "s0", &HashSet::new());
        assert_eq!(tabs.len(), 1);
        assert!(matches!(&tabs[0].target, TabTarget::Session(id) if id == "s1"));
    }

    /// 自己关掉的那一格不许被列表刷新补回来。
    #[test]
    fn closed_session_is_not_reopened() {
        let mut tabs = vec![Tab::session("s0", "旧会话")];
        let mut active = 0;
        let mut closed = HashSet::new();
        closed.insert("s1".to_string());
        let rows = vec![row("s0", "旧会话", 4), row("s1", "刚关掉的", 2)];
        align_tabs(&mut tabs, &mut active, &rows, "s1", "s0", &closed);
        assert_eq!(tabs.len(), 1);
    }

    /// 生成中切别的会话走只读预览：真切要重起内核，回合在途时它必然被拒。
    #[test]
    fn running_turn_reads_other_sessions_instead_of_switching() {
        use super::Desktop;
        assert!(
            Desktop::previews_instead_of_switching(true, "s1", "s0"),
            "生成中点另一条会话：只读预览"
        );
        assert!(
            !Desktop::previews_instead_of_switching(false, "s1", "s0"),
            "空闲时直接切"
        );
        assert!(
            !Desktop::previews_instead_of_switching(true, "s0", "s0"),
            "点的就是内核手上那一条：不重起、也不用预览"
        );
        assert!(
            !Desktop::previews_instead_of_switching(true, "", ""),
            "空 id 那格还没有会话：什么都不用做"
        );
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
        image::DynamicImage::ImageRgba8(rgba)
            .save(&bmp)
            .expect("写 bmp");
        let payload = super::vision_payload(&bmp).expect("bmp 转 png");
        assert_eq!(payload.media_type, "image/png", "视觉只吃 png/jpeg/webp");
        let mut attachments = vec![
            crate::attach::Attachment::new(1, png),
            crate::attach::Attachment::new(2, dir.join("note.txt")),
            crate::attach::Attachment::new(3, bmp),
        ];
        let images = super::Desktop::take_images(&mut attachments);
        assert_eq!(images.len(), 2);
        assert!(attachments.is_empty());
        assert!(super::Desktop::take_images(&mut attachments).is_empty());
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

#[cfg(test)]
mod queue_tests {
    use super::{is_session_action, merge_withdrawn, Recovery};

    #[test]
    fn session_changes_wait_but_queries_and_skill_messages_do_not_become_actions() {
        for text in ["/archive", "/new", "/undo", "/compact", "/deepsearch 目标"] {
            assert!(is_session_action(text));
        }
        for text in ["/model", "/history 记录", "/skill:docs", "普通提问"] {
            assert!(!is_session_action(text));
        }
    }

    #[test]
    fn only_current_cancelled_and_retryable_runs_offer_recovery() {
        let data = serde_json::json!({"run_id":"r"});
        assert!(!Recovery::from_event("run.cancelled", &data, Some("r")).unwrap().retry);
        assert!(Recovery::from_event("run.failed", &data, Some("r")).is_none());
        assert!(Recovery::from_event("run.cancelled", &data, Some("other")).is_none());
        let retry = serde_json::json!({"run_id":"r", "retryable":true});
        assert!(Recovery::from_event("run.failed", &retry, Some("r")).unwrap().retry);
    }

    /// 撤回的正文回填输入框：空草稿直接放进去，有草稿接在后面（不清场）。
    #[test]
    fn withdrawing_fills_the_composer_and_keeps_the_draft() {
        let mut composer = String::new();
        merge_withdrawn(&mut composer, "第一条");
        assert_eq!(composer, "第一条");

        // 已有草稿：撤回来的接在后面，草稿留着。
        composer.push_str("（草稿）");
        merge_withdrawn(&mut composer, "第二条");
        assert!(composer.starts_with("第一条（草稿）"));
        assert!(composer.ends_with("第二条"));
        assert_eq!(composer, "第一条（草稿）\n\n第二条");
    }

    /// 只有空白也算空：撤回不该在输入框顶部留两行空行。
    #[test]
    fn withdrawing_into_a_blank_draft_adds_no_separator() {
        let mut composer = "   \n ".to_string();
        merge_withdrawn(&mut composer, "只这一条");
        assert_eq!(composer, "只这一条");
    }
}
