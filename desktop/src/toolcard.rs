//! 对话块的渲染：用户气泡、助手 Markdown、提示、错误、工具卡（含 diff）。
//!
//! 工具卡按 TUI 的 `ui/fullscreen/rendering/tool_diff.rs` 排：
//!
//! - 标题一行：状态色图标 + 正式工具名 + 参数上下文 + 增删统计 + 状态；
//! - 正文缩进铺开，不再进定高滚动框。`Edit_file` / `write_file` 的改动预览整段铺开
//!   （最多 80 行，与 TUI 的 `MAX_DIFF_BODY_LINES` 一致）；其余工具收起时只留
//!   「首 2 行 + 省略提示行 + 尾 2 行」，点一下展开全部；
//! - `read` / 记忆 / 工作记录这类正文没有展示价值的工具不铺正文，标题里已经带路径与行号；
//! - `fetcher` 只留 URL / 状态 / 标题，网页正文不铺。
//!
//! 为什么不再用「定高滚动框」：框自己钉在末尾，滚轮往回翻的下一帧又被拽回最新几行——
//! 用户看到的就是「改文件的内容看不了上面、一滚就跳回去」。正文铺进消息流之后，滚动
//! 只由对话区那一层负责，翻上去就停在那里。

use std::f32::consts::TAU;

use cpui::{
    Color, ColorStop, Easing, GradientShape, IconName, LineCap, Path, Rect, Sizing, StrokeStyle,
    Style, Theme, Ui,
};
use serde_json::Value;

use crate::attach;
use crate::chat::{Block, FoldAnchor, Kind, Tool};
use crate::diff::{self, Op, ToolDiff};
use crate::ink;
use crate::visual::VisualCache;

/// 审批弹层里的预览：能还原出 diff 就画 diff（改文件时更直观），否则回落成 JSON。
pub fn approval_preview(ui: &mut Ui<'_>, name: &str, arguments: &Value) {
    let theme = ui.theme();
    ui.container(
        Style::column()
            .w_fill()
            .p(10)
            .gap(2)
            .bg(theme.background)
            .rounded(theme.radius_sm),
    )
    .children(|ui| {
        if let Some(changes) = diff::for_tool(name, arguments, "") {
            ui.text(changes.path.as_str()).text_sm().mono().truncate();
            for op in changes.ops.iter().take(16) {
                let (prefix, color) = match op {
                    Op::Add(_) => ("+", ink::on(&theme, theme.background, theme.success)),
                    Op::Del(_) => ("-", ink::on(&theme, theme.background, theme.danger)),
                    Op::Same(_) => (" ", theme.muted_foreground),
                };
                let body = match op {
                    Op::Add(line) | Op::Del(line) | Op::Same(line) => line,
                };
                ui.text(format_args!("{prefix} {body}"))
                    .mono()
                    .text_sm()
                    .text_color(color);
            }
            if changes.ops.len() > 16 {
                ui.text(format_args!("… 还有 {} 行", changes.ops.len() - 16))
                    .text_sm()
                    .muted();
            }
        } else {
            let body = serde_json::to_string_pretty(arguments).unwrap_or_default();
            ui.text(body).mono().text_sm();
        }
    });
}

/// 助手消息与工具卡的最大宽度：像聊天软件那样，一条消息不横贯整块对话区，
/// 左边留出「对方说话」的位置，右边留白与用户气泡区分。
///
/// `chat.rs` 估高时按它夹正文列宽（窗口再宽，一条消息也不超过这个宽度）。
pub const BUBBLE_MAX_W: f32 = 760.0;

/// 一行步骤（图标 + 工具名 + `·` + 上下文）的高度：小字行高 16，上下各 3 的内边距，实测 22。
///
/// `chat.rs` 估块高时用同一个值，这个数必须与量出来的对齐，否则收起 / 展开切换时整列会跳。
pub const STEP_ROW_H: f32 = 22.0;

/// 正文小字等宽的一行：cpui 的单行文本框高取字体度量（12px 等宽约 14），折行时
/// 相邻两行按 `size * 1.5`（18）排。估算必须跟这个口径一致：写小了正文框按行数定高
/// 却装不下，写大了底下空一截，收起 / 展开切的那一帧整列会跳。
const MONO_LINE_H: f32 = 14.0;
/// 普通小字（提示行、思考正文）的单行高度：字体度量 16。
const TEXT_LINE_H: f32 = 16.0;
/// 折行后相邻两行的间距：`wrap::line_advance(size) = max(size * 1.5, 字体度量)`，12px 落在 18。
const LINE_ADVANCE: f32 = 18.0;
/// 正文区相对步骤行的左缩进：让行号列、输出与摘要文字对齐。
const BODY_INDENT: f32 = 28.0;
/// 正文区上下内边距（`py(2)` 的合计）。
const BODY_PAD_Y: f32 = 4.0;
/// 正文相邻两行之间再让 4px：12px 等宽字的单行盒只有 14 高，行贴行时中文会粘在一起
/// （终端里一格一行是 18 的间距），补上这 4px 才是 18 的行距。
const BODY_ROW_GAP: f32 = 4.0;
/// 收起态正文最多留几行有效行（对映 TUI 的 `MAX_EXPANDED_BODY_LINES`）。
const BODY_LIMIT: usize = 5;
/// 收起态保留的首、尾有效行数（对映 TUI 的 `HEAD_BODY_LINES` / `TAIL_BODY_LINES`）。
const HEAD_LINES: usize = 2;
const TAIL_LINES: usize = 2;
/// 改动预览最多画多少行（对映 TUI 的 `MAX_DIFF_BODY_LINES`）：再长就写一行截断提示。
const MAX_DIFF_LINES: usize = 80;
/// 单行最多留多少字符：只挡「几 MB 的压缩 JS 挤成一行」，正常代码不会被切。
const MAX_LINE_CHARS: usize = 400;
/// 普通输出最多铺多少行：展开是用户主动点的，但也不能让一条命令输出把整页拖死。
const MAX_OUTPUT_LINES: usize = 2_000;
/// 估一行能排多少个半角字符（12px 等宽约 7.2px）：只用来判断「正文会占几行」。
const MONO_CHAR_W: f32 = 7.2;
/// 展开后图片预览的上限与张数：和 `tool_row` 里画的尺寸保持一致，估高要用同一组数。
const PREVIEW_W: f32 = 420.0;
const PREVIEW_H: f32 = 260.0;
const PREVIEW_MAX: usize = 2;

/// 工具卡入场展开的基准时长系数（乘以 `theme.motion`）。
const REVEAL_FACTOR: f32 = 4.0;
/// 「调用中」流光扫过整行一次的时长（秒）。
const SHEEN_SECONDS: f32 = 1.45;
/// 「调用中」旋转指示器转一圈的时长（秒）。
const SPIN_SECONDS: f32 = 0.9;

/// 一块画完之后的回执。
#[derive(Default)]
pub struct Drawn {
    /// 点了哪一块的步骤行 / 正文 / 省略提示行，以及该把哪条边钉住。
    pub toggle: Option<(u64, FoldAnchor)>,
    pub stop: Option<String>,
}

/// 一张工具卡「画成什么样」：与宽度、主题都无关的那部分先算好。
///
/// diff 是全列里最贵的一步（改文件工具的旧文 / 新文要做一次 LCS），以前每帧重算一遍；
/// 再叠上「输出里有没有图片路径」那次到处 `is_file()` 的探测，滚动时是真的在等磁盘。
/// 现在按块的版本缓存，只有工具状态变了才重算。
pub struct Card {
    /// 标题里的正式工具名。
    title: String,
    /// 行首图标。
    icon: IconName,
    /// 标题里的参数上下文。
    detail: String,
    /// 正文按折叠规则切好的行。
    body: Body,
    /// diff 的增删行数（0 就不显示那个徽标）。
    added: usize,
    removed: usize,
    /// 参数 / 输出里提到的图片（最多两张）。
    shots: Vec<std::path::PathBuf>,
    /// 这块正文有没有可折叠的东西（与当前展开态无关）。
    foldable: bool,
}

/// 一张工具卡的缓存形态。
pub fn card(tool: &Tool) -> Card {
    let changes = if tool.pending {
        None
    } else {
        diff::for_tool(&tool.name, &tool.arguments, &tool.output)
    };
    let detail = if tool.pending {
        one_line(tool.raw_arguments.trim())
    } else {
        title_context(tool, changes.as_ref())
    };
    let body = body_layout(tool, changes.as_ref());
    let (added, removed) = changes
        .as_ref()
        .map_or((0, 0), |changes| (changes.added, changes.removed));
    Card {
        title: display_name(&tool.name),
        icon: tool_icon(&tool.name),
        detail,
        foldable: body.foldable,
        body,
        added,
        removed,
        shots: shot_paths(tool),
    }
}

/// 思考段「画成什么样」：按宽度折好的行 + 收起时的那一句摘要。
pub struct Thought {
    lines: Vec<String>,
    /// 收起态标题右侧的摘要（展开态是空的）。
    first: String,
    /// 折起来的时候从第几行开始露（前面那些被折掉了）。
    folded: usize,
    /// 收起态那行提示的额外高度（短推理没有提示行）。
    hint: f32,
    /// 这块正文有没有可折叠的东西（与当前展开态无关）。
    foldable: bool,
}

/// 思考段的缓存形态。`width` 是正文列宽，折行按它算。
pub fn thought(block: &Block, width: f32) -> Thought {
    let body = block.text.trim();
    // 空的思考段不画也不占高（`thought_height` 对空行表返回 0）。
    let lines = if body.is_empty() {
        Vec::new()
    } else {
        reasoning_lines(body, width)
    };
    let foldable = lines.len() > REASONING_TAIL;
    // 摘要只在收起时露：展开后正文自己就在眼前，标题再重复第一句就是两遍。
    let first = if block.expanded {
        String::new()
    } else {
        let line = body
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("")
            .trim();
        tail_of(line, 120)
    };
    let folded = if block.expanded {
        0
    } else {
        lines.len().saturating_sub(REASONING_TAIL)
    };
    Thought {
        lines,
        first,
        folded,
        foldable,
        hint: if foldable {
            BODY_ROW_GAP + TEXT_LINE_H
        } else {
            0.0
        },
    }
}

/// 思考段的正文高度：展开态铺全文，收起态只留最新五行 + 一行提示。
///
/// `chat.rs` 估高与画出来共用同一份缓存，两边的行数与行高是同一个来源，整列不会跳。
pub fn thought_height(thought: &Thought) -> f32 {
    if thought.lines.is_empty() {
        return 0.0;
    }
    BODY_PAD_Y + text_block_height(thought.lines.len() - thought.folded) + thought.hint
}

impl Thought {
    /// 收起态为真时，正文只画最新的几行。
    fn total(&self) -> usize {
        self.lines.len()
    }
}

/// 画一块，返回这一帧的回执（要切换哪块）。解析 / diff / 折行的结果从 `visuals` 里取。
#[cfg(test)]
pub fn draw(ui: &mut Ui<'_>, block: &Block, visuals: &mut VisualCache) -> Drawn {
    draw_with_tools(ui, block, visuals, &[])
}

pub fn draw_with_tools(ui: &mut Ui<'_>, block: &Block, visuals: &mut VisualCache, running_tools: &[String]) -> Drawn {
    let theme = ui.theme();
    match block.kind {
        Kind::User => {
            ui.row().w_fill().justify_end().children(|ui| {
                // 提问用中性灰（`secondary`），不再拿主题强调色铺底：强调色留给按钮与选中态，
                // 对话里一片蓝会把工具卡、链接、正文全压下去。字色仍走 `ink::on` 压对比度，
                // 浅色主题下灰底黑字也够读。
                ui.container(
                    Style::column()
                        .max_w(620)
                        .p(12)
                        .bg(theme.secondary)
                        .rounded(theme.radius_lg),
                )
                .children(|ui| {
                    ui.text(block.text.as_str()).text_color(ink::on(
                        &theme,
                        theme.secondary,
                        theme.secondary_foreground,
                    ));
                });
            });
            Drawn::default()
        }
        Kind::Assistant => {
            // 左对齐：助手消息贴左边，宽度收在气泡上限内，右边留白——和右对齐的
            // 用户气泡形成左右分栏，一眼能看出哪句是谁说的。
            let md = visuals.markdown(block.id, block.rev, block.text.as_str());
            ui.row().w_fill().justify_start().children(|ui| {
                ui.column()
                    .w_fill()
                    .max_w(BUBBLE_MAX_W)
                    .gap(6)
                    .children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Sparkle);
                            ui.text("OmniCrawl").text_sm().muted();
                        });
                        md.draw(ui);
                    });
            });
            Drawn::default()
        }
        Kind::Notice => {
            ui.row().w_fill().justify_start().children(|ui| {
                ui.column().w_fill().max_w(BUBBLE_MAX_W).children(|ui| {
                    ui.text(block.text.as_str())
                        .text_sm()
                        .muted()
                        .text_color(theme.muted_foreground);
                });
            });
            Drawn::default()
        }
        Kind::Error => {
            // 用 `alert`：底色、边框、感叹号图标与「红字在白底上要压多深」都由组件负责，
            // 这里只给文案。同样收在左侧气泡宽度内，别横贯整块对话区。
            ui.row().w_fill().justify_start().children(|ui| {
                ui.column().w_fill().max_w(BUBBLE_MAX_W).children(|ui| {
                    let _ = ui.alert(block.text.as_str()).danger().title("出错了");
                });
            });
            Drawn::default()
        }
        Kind::Tool => {
            let Some(tool) = block.tool.as_ref() else {
                return Drawn::default();
            };
            let card = visuals.card(block.id, block.rev, tool);
            tool_row(ui, block, card, running_tools.contains(&tool.call_id))
        }
        Kind::Thinking => {
            // 思考段按正文列宽折行：这里先按气泡上限夹一下，和 `Chat` 估高用的是同一档宽度。
            let width = ui.available_width().min(BUBBLE_MAX_W);
            let thought = visuals.thought(block.id, block.rev, block, width);
            thinking_row(ui, block, thought)
        }
    }
}

/// 正文里的一行。
///
/// `gutter` 是 diff 的旁注行号列（`   12 │ `），普通正文留空；分开存是因为 cpui 一行
/// 只有一种颜色，行号要淡、正文按增删着色，得拆成两个文本节点拼在一行里。
#[derive(Clone)]
struct Row {
    gutter: String,
    text: String,
    tone: Tone,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    /// 普通输出正文。
    Text,
    /// 结果摘要、省略提示这类弱化文字。
    Muted,
    /// 未改动的上下文行。
    Context,
    Add,
    Del,
    /// `@@ … @@` 这类 hunk 头。
    Hunk,
}

impl Row {
    fn plain(text: impl Into<String>, tone: Tone) -> Row {
        Row {
            gutter: String::new(),
            text: text.into(),
            tone,
        }
    }

    fn diff(number: usize, marker: &str, line: &str, tone: Tone) -> Row {
        Row {
            gutter: format!("{number:>4} │ "),
            text: format!("{marker}{}", clip_line(line)),
            tone,
        }
    }

    fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// 这一行按半角字符算有多宽（中文按两格）。
    fn width(&self) -> usize {
        self.gutter
            .chars()
            .chain(self.text.chars())
            .map(|ch| if is_wide(ch) { 2 } else { 1 })
            .sum()
    }
}

fn tone_color(theme: &Theme, tone: Tone) -> Color {
    match tone {
        Tone::Text => theme.foreground,
        Tone::Muted => theme.muted_foreground,
        Tone::Context => theme.muted_foreground,
        Tone::Add => ink::on(theme, theme.background, theme.success),
        Tone::Del => ink::on(theme, theme.background, theme.danger),
        Tone::Hunk => theme.accent,
    }
}

/// 一行步骤：图标 + 工具名 + `·` + 上下文 +（右侧）统计 / 状态 + 折叠箭头。
///
/// 从 TUI 的工具卡标题搬来：一步一行灰字、无底色、无徽标，点整行展开详情。
/// `chevron` 为 `Some(展开态)` 时画箭头；没有可展开的正文就不画，免得点一下没反应。
fn step_row(
    ui: &mut Ui<'_>,
    icon: IconName,
    label: &str,
    detail: &str,
    icon_color: Color,
    chevron: Option<bool>,
    running: bool,
    tail: impl FnOnce(&mut Ui<'_>),
) -> bool {
    let theme = ui.theme();
    let ((), row) = ui
        .row()
        .w_fill()
        .gap(7)
        .items_center()
        .px(6)
        .py(3)
        .rounded(theme.radius_sm)
        // 悬停只铺一层浅底：整行可点，得让人看出来能点，但不做成卡片。
        .hover(|style| style.bg(theme.secondary))
        .children_with_response(|ui| {
            // 绝对定位的背景层：不占布局、不挡指针，压在文字底下做「运行中」流光。
            if running {
                running_sheen(ui);
            }
            ui.icon(icon).size(15).text_color(icon_color);
            ui.text(label)
                .text_sm()
                .font_medium()
                .text_color(theme.foreground);
            if !detail.is_empty() {
                ui.text("·").text_sm().text_color(theme.muted_foreground);
                // 上下文吃掉剩余宽度，把状态和箭头留在行尾；太长就画省略号。
                ui.text(detail.to_string())
                    .text_sm()
                    .truncate()
                    .w_fill()
                    .text_color(theme.muted_foreground);
            } else {
                ui.spacer();
            }
            tail(ui);
            if let Some(expanded) = chevron {
                ui.icon(if expanded {
                    IconName::ChevronUp
                } else {
                    IconName::ChevronDown
                })
                .size(13)
                .text_color(theme.muted_foreground);
            }
        });
    if row.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    row.clicked()
}

/// 工具卡刚立起来时的入场进度：`(缓动后的进度 0–1, 是否还在展开)`。
///
/// 没盖时间戳（历史回放 / 示例数据）、主题关闭动效或已经过了展开时长都直接算 1。
fn reveal_progress(theme: &Theme, tool: &Tool) -> (f32, bool) {
    if theme.motion <= 0.0 {
        return (1.0, false);
    }
    let Some(born) = tool.reveal_at else {
        return (1.0, false);
    };
    let seconds = (theme.motion * REVEAL_FACTOR).clamp(0.28, 0.6);
    let t = born.elapsed().as_secs_f32() / seconds;
    if t >= 1.0 {
        return (1.0, false);
    }
    let eased = Easing::CubicBezier(0.22, 1.0, 0.36, 1.0).at(t.clamp(0.0, 1.0));
    (eased, true)
}

/// 从左到右展开一行：外层按进度收窄并裁剪，内层保持完整行宽，文字不会跟着重新折行。
fn reveal_row<R>(ui: &mut Ui<'_>, progress: f32, content: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    if progress >= 1.0 {
        return content(ui);
    }
    let full_w = ui.available_width().max(1.0);
    let mut result = None;
    ui.container(
        Style::row()
            .w(full_w * progress)
            .h(STEP_ROW_H)
            .overflow_hidden()
            // 随进度一起淡入，展开边缘不至于生硬。
            .opacity(0.35 + 0.65 * progress),
    )
    .children(|ui| {
        ui.container(Style::row().w(full_w).h(STEP_ROW_H))
            .children(|ui| {
                result = Some(content(ui));
            });
    });
    result.expect("入场行已布局")
}

/// 「调用中」的流光：一层沿行从左到右匀速扫过的浅色渐变，完全由帧时钟驱动。
fn running_sheen(ui: &mut Ui<'_>) {
    let theme = ui.theme();
    if theme.motion <= 0.0 {
        return;
    }
    let accent = theme.accent;
    let radius = theme.radius_sm;
    let elapsed = ui.elapsed().as_secs_f32();
    ui.container(Style::row().absolute().inset(0))
        .children(|ui| {
            ui.canvas(Sizing::FILL, Sizing::FILL)
                .pointer_events_none()
                .paint(move |p| {
                    let (w, h) = p.size();
                    if w <= 0.0 || h <= 0.0 {
                        return;
                    }
                    let band = (w * 0.36).clamp(48.0, 220.0);
                    let phase = (elapsed / SHEEN_SECONDS).fract();
                    let x = -band + phase * (w + band);
                    let peak = accent.a * 0.16;
                    let stops = [
                        ColorStop::new(accent.alpha(0.0), 0.0),
                        ColorStop::new(accent.alpha(peak), 0.5),
                        ColorStop::new(accent.alpha(0.0), 1.0),
                    ];
                    p.fill_gradient(
                        Rect::new(x, 0.0, band, h),
                        radius,
                        GradientShape::Linear(90.0),
                        &stops,
                    );
                });
        });
}

/// 「调用中」的旋转指示器：淡色底环 + 一段圆头弧线，按连续角度旋转（没有离散跳格）。
fn running_indicator(ui: &mut Ui<'_>, color: Color) {
    let spin = if ui.theme().motion > 0.0 {
        ui.elapsed().as_secs_f32() / SPIN_SECONDS
    } else {
        0.0
    };
    ui.canvas(12.0, 12.0)
        .pointer_events_none()
        .paint(move |p| {
            let (w, h) = p.size();
            let (cx, cy) = (w / 2.0, h / 2.0);
            let r = (w.min(h) / 2.0 - 1.35).max(1.0);
            p.circle((cx, cy), r, 1.35, color.alpha(color.a * 0.22));
            let start = (spin - 0.2) * TAU;
            let sweep = 0.68 * TAU;
            let steps = 32;
            let mut arc = Path::new();
            for i in 0..=steps {
                let t = i as f32 / steps as f32;
                let angle = start + sweep * t;
                let (sin, cos) = angle.sin_cos();
                let at = (cx + r * cos, cy + r * sin);
                if i == 0 {
                    arc.move_to(at.0, at.1);
                } else {
                    arc.line_to(at.0, at.1);
                }
            }
            p.stroke_path(&arc, StrokeStyle::new(1.55).cap(LineCap::Round), color);
        });
}

/// 思考段折叠时露最新几行（对映 TUI 的 `REASONING_TAIL`）。
const REASONING_TAIL: usize = 5;

/// 思考段：默认只露**最新**五行，像 `tail -f` 那样随流式往前走；点一下展开全部。
///
/// 与 TUI 同一个原理（`ui/conversation.rs::push_reasoning`）：不把整段推理铺开，只露最新
/// 五行，下面挂一行「已折叠，共 N 行」的提示。以前这里是定高滚动框 + `follow_end`，
/// 滚轮往回翻的下一帧又被拽回末尾——「看不了以前的推理」就是它。现在按估算宽度切出
/// 末尾几行交给 cpui 画，展开态才铺全文。
fn thinking_row(ui: &mut Ui<'_>, block: &Block, thought: &Thought) -> Drawn {
    let theme = ui.theme();
    if thought.lines.is_empty() {
        return Drawn::default();
    }
    let mut drawn = Drawn::default();
    let lines = thought.lines.as_slice();
    ui.row().w_fill().justify_start().children(|ui| {
        ui.column().w_fill().max_w(BUBBLE_MAX_W).children(|ui| {
            // 只有超过五行的推理才有「收起」这回事：短推理整段都在，不给箭头也不给提示行。
            let foldable = thought.foldable;
            if step_row(
                ui,
                IconName::Lightbulb,
                "思考",
                thought.first.as_str(),
                theme.muted_foreground,
                foldable.then_some(block.expanded),
                false,
                |_| {},
            ) {
                drawn.toggle = Some((block.id, FoldAnchor::Top));
            }
            let folded = thought.folded;
            let mut hint_clicked = false;
            let (_, body_resp) = ui
                .column()
                .w_fill()
                .pl(BODY_INDENT)
                .pr(6)
                .py(2)
                .gap(BODY_ROW_GAP)
                .children_with_response(|ui| {
                    let shown = lines[folded..].join("\n");
                    // 正文整体当一个文本节点：逐行拆开会各排各的基线网格，
                    // 中文行挤在一起、英文行却空出一截。
                    ui.text(shown)
                        .text_sm()
                        .italic()
                        .text_color(theme.muted_foreground);
                    if foldable {
                        let hint = if block.expanded {
                            format!("⋯ 思考（已展开，共 {} 行）", thought.total())
                        } else {
                            format!(
                                "⋯ 思考已折叠，仅显示最新 {REASONING_TAIL} 行（共 {} 行）",
                                thought.total()
                            )
                        };
                        if hint_row(ui, &hint) {
                            hint_clicked = true;
                        }
                    }
                });
            // 点推理正文本身也能展开 / 收起：标题行太窄，翻旧推理时不必再瞄准它。
            // 短推理没有折叠态，不给这个交互。
            if foldable {
                if body_resp.hovered() {
                    ui.set_cursor(cpui::CursorIcon::Pointer);
                }
                if body_resp.clicked() {
                    let rect = body_resp.rect();
                    drawn.toggle =
                        Some((block.id, fold_anchor(ui.input().pointer, rect.y, rect.h)));
                }
            }
            if hint_clicked {
                drawn.toggle = Some((block.id, FoldAnchor::Bottom));
            }
        });
    });
    drawn
}

/// 点正文时钉哪条边：上半截钉顶边（内容往下长），下半截钉底边（内容往上长），
/// 这样被点的那一行不会因为展开 / 收起跑出视窗。
fn fold_anchor(pointer: Option<(f32, f32)>, top: f32, height: f32) -> FoldAnchor {
    let y = pointer.map_or(top + height * 0.5, |(_, y)| y);
    if y > top + height * 0.5 {
        FoldAnchor::Bottom
    } else {
        FoldAnchor::Top
    }
}

/// 一行「点我展开 / 已折叠」的提示：整行可点，悬停铺浅底。
fn hint_row(ui: &mut Ui<'_>, text: &str) -> bool {
    let theme = ui.theme();
    let (_, row) = ui
        .row()
        .w_fill()
        .items_center()
        .rounded(theme.radius_sm)
        .hover(|style| style.bg(theme.secondary))
        .children_with_response(|ui| {
            ui.text(text.to_string())
                .text_sm()
                .italic()
                .text_color(theme.muted_foreground);
        });
    // 提示行只有 18px：不让它自己的内边距把块高顶起来，估高才对得上。
    if row.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    row.clicked()
}

/// 把正文按显示宽度折成行（只用来数行数、决定露哪几行）。
fn reasoning_lines(body: &str, width: f32) -> Vec<String> {
    // 正文列左右各让出缩进与留白，剩下的才是字数预算。
    let cols = available_cols(width);
    let mut lines = Vec::new();
    for paragraph in body.split('\n') {
        if cols == 0 {
            lines.push(paragraph.to_string());
            continue;
        }
        let mut current = String::new();
        let mut used = 0usize;
        for ch in paragraph.chars() {
            let unit = if ch.is_ascii() { 1 } else { 2 };
            if used + unit > cols && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            current.push(ch);
            used += unit;
        }
        lines.push(current);
    }
    lines
}

/// 正文宽 `width` 里能排多少个「半角格」。
///
/// 思考段要**估宽不估窄**：cpui 会按真实字形再折一次行，我们排的每一行只要宽了一点点，
/// 它就会在行尾拆出半截（看着像单词被劈开），而且实际行数比估的多一行——高度估少，
/// 整列就跟着跳。所以一个半角格按 8px 算（12px 小字实际约 6.5–7.2px），宁可早折。
fn available_cols(width: f32) -> usize {
    let usable = width - BODY_INDENT - 6.0;
    if usable <= 0.0 {
        return 0;
    }
    (usable / 8.0) as usize
}

/// 等宽正文宽 `width` 里能排多少个半角格：代码比中文正文更窄，按 7.2px 算。
fn mono_cols(width: f32) -> usize {
    let usable = width - BODY_INDENT - 10.0;
    if usable <= 0.0 {
        return 1;
    }
    ((usable / MONO_CHAR_W) as usize).max(1)
}

/// 思考段的正文高度（以前逐帧现算的那份：现在只给测试对着看，生产走 `Thought`）。
///
/// `chat.rs` 估高用同一个函数，差多少整列就跳多少。
#[cfg(test)]
pub fn thinking_height(block: &Block, width: f32) -> f32 {
    let body = block.text.trim();
    if body.is_empty() {
        return 0.0;
    }
    thought_height(&thought(block, width))
}

/// 工具步骤：一行标题 + 缩进正文，正文按 TUI 的规则折叠。
fn tool_row(ui: &mut Ui<'_>, block: &Block, card: &Card, stoppable: bool) -> Drawn {
    let theme = ui.theme();
    let Some(tool) = block.tool.as_ref() else {
        return Drawn::default();
    };
    let mut drawn = Drawn::default();
    let (status_icon, status_label, status_color) = status_of(&theme, tool);
    // 参数还在流里、或已开始执行但还没拿到结果：行内显示运行中动效。
    let running = tool.ok.is_none();
    let (reveal, revealing) = reveal_progress(&theme, tool);
    let body = &card.body;
    // 文件变更工具的正文不折叠（TUI 同样豁免）；其余工具按「藏没藏行」决定折不折。
    let expandable = card.foldable;
    let clicked = reveal_row(ui, reveal, |ui| {
        step_row(
            ui,
            card.icon,
            card.title.as_str(),
            card.detail.as_str(),
            status_color,
            expandable.then_some(tool.expanded),
            running,
            |ui| {
                // 零就不写：新建文件时挂一个「−0」只是噪声。
                if card.added > 0 {
                    ui.text(format!("+{}", card.added))
                        .text_sm()
                        .text_color(ink::on(&theme, theme.background, theme.success));
                }
                if card.removed > 0 {
                    ui.text(format!("−{}", card.removed))
                        .text_sm()
                        .text_color(ink::on(&theme, theme.background, theme.danger));
                }
                ui.text("·").text_sm().text_color(theme.muted_foreground);
                if running {
                    running_indicator(ui, status_color);
                } else {
                    ui.icon(status_icon).size(12).text_color(status_color);
                }
                ui.text(status_label).text_sm().text_color(status_color);
                if running && stoppable && ui.button("停止").small().clicked() {
                    drawn.stop = Some(tool.call_id.clone());
                }
            },
        )
    });
    if theme.motion > 0.0 && (running || revealing) {
        // 运行中的流光 / 旋转指示器与入场展开都靠逐帧重绘推进。
        ui.request_repaint();
    }
    if clicked && expandable && drawn.stop.is_none() {
        drawn.toggle = Some((block.id, FoldAnchor::Top));
    }

    let mut hint_clicked = false;
    if !body.head.is_empty() || !body.tail.is_empty() || body.hidden > 0 {
        let (_, body_resp) = ui
            .column()
            .w_fill()
            .pl(BODY_INDENT)
            .pr(6)
            .py(2)
            .gap(BODY_ROW_GAP)
            .children_with_response(|ui| {
                for row in &body.head {
                    draw_row(ui, row);
                }
                if body.hidden > 0 {
                    let hint = format!("点击展开 {} 行", body.hidden);
                    if hint_row(ui, &hint) {
                        hint_clicked = true;
                    }
                }
                for row in &body.tail {
                    draw_row(ui, row);
                }
            });
        // 整块输出都能点：收起态点一下展开，展开态点一下收起。只有真有折叠内容的卡
        // 才给这个交互——文件变更卡本来就不折，点了没变化反而像坏了。
        if expandable {
            if body_resp.hovered() {
                ui.set_cursor(cpui::CursorIcon::Pointer);
            }
            if body_resp.clicked() {
                let rect = body_resp.rect();
                drawn.toggle = Some((block.id, fold_anchor(ui.input().pointer, rect.y, rect.h)));
            }
        }
    }
    if hint_clicked {
        drawn.toggle = Some((block.id, FoldAnchor::Bottom));
    }

    // 图片类工具（读图、生图、截图）：参数或输出里出现真实存在的图片路径就画出来。
    // 与 TUI 一样，不管展开与否都画——它是这张卡的正文，不是附加信息。
    for path in &card.shots {
        attach::preview(ui, path, PREVIEW_W, PREVIEW_H, true);
    }
    drawn
}

/// 正文一行：行号列淡、正文按语义着色，拼在一行里（cpui 没有富文本 span）。
fn draw_row(ui: &mut Ui<'_>, row: &Row) {
    let theme = ui.theme();
    let color = tone_color(&theme, row.tone);
    if row.gutter.is_empty() {
        ui.text(row.text.as_str())
            .mono()
            .text_sm()
            .text_color(color);
    } else {
        ui.row().gap(0).children(|ui| {
            ui.text(row.gutter.as_str())
                .mono()
                .text_sm()
                .text_color(theme.muted_foreground);
            ui.text(row.text.as_str())
                .mono()
                .text_sm()
                .text_color(color);
        });
    }
}

/// 工具卡正文的排布结果。
struct Body {
    /// 收起态要露的首几行；展开态就是全部。
    head: Vec<Row>,
    /// 中间藏了多少行（0 表示没有折叠）。
    hidden: usize,
    /// 收起态要露的尾几行。
    tail: Vec<Row>,
    /// 这块正文有没有可折叠的东西（与当前展开态无关，决定折不折、画不画箭头）。
    foldable: bool,
}

fn body_layout(tool: &Tool, changes: Option<&ToolDiff>) -> Body {
    let rows = body_rows(tool, changes);
    let file_change = is_file_change(&tool.name);
    // 有没有可折叠的东西与「现在展开没有」无关：展开后再想收起，箭头必须还在。
    let foldable = !file_change && effective_rows(&rows) > BODY_LIMIT;
    if file_change || tool.expanded {
        return Body {
            head: rows,
            hidden: 0,
            tail: Vec::new(),
            foldable,
        };
    }
    split_body(rows)
}

/// 有效行（去掉空行）：TUI 的折叠上限数的是这些行。
fn effective_rows(rows: &[Row]) -> usize {
    rows.iter().filter(|row| !row.is_blank()).count()
}

/// 按 TUI 的规则折叠：有效行不超过上限就整段露；否则首 2 行 + 省略 N 行 + 尾 2 行。
fn split_body(rows: Vec<Row>) -> Body {
    let effective: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| !row.is_blank())
        .map(|(index, _)| index)
        .collect();
    if effective.len() <= BODY_LIMIT {
        return Body {
            head: rows,
            hidden: 0,
            tail: Vec::new(),
            foldable: false,
        };
    }
    let head: Vec<Row> = effective[..HEAD_LINES]
        .iter()
        .map(|&index| rows[index].clone())
        .collect();
    let tail: Vec<Row> = effective[effective.len() - TAIL_LINES..]
        .iter()
        .map(|&index| rows[index].clone())
        .collect();
    Body {
        head,
        hidden: effective.len() - HEAD_LINES - TAIL_LINES,
        tail,
        foldable: true,
    }
}

/// 工具卡正文的全部行（未折叠）。
fn body_rows(tool: &Tool, changes: Option<&ToolDiff>) -> Vec<Row> {
    if tool.pending {
        return Vec::new();
    }
    if let Some(changes) = changes {
        return file_change_rows(tool, changes);
    }
    let op = operation(&tool.name);
    if op == "fetcher" || op == "web_fetch" {
        return fetch_rows(&tool.output);
    }
    if hidden_body(&op, &tool.arguments) {
        return Vec::new();
    }
    output_rows(&tool.output)
}

/// 文件变更正文：`@@ … @@` 头 + 旁注行号 diff / 新内容预览 + 结果摘要（与 TUI 同构）。
fn file_change_rows(tool: &Tool, changes: &ToolDiff) -> Vec<Row> {
    let is_edit = matches!(
        operation(&tool.name).as_str(),
        "edit_file" | "edit" | "multi_edit" | "replace" | "str_replace" | "apply_patch" | "patch"
    );
    let mut rows = Vec::new();
    if is_edit {
        rows.push(Row::plain("@@ snippet @@", Tone::Hunk));
        if changes.ops.is_empty() {
            rows.push(Row::plain("   (no textual changes)", Tone::Muted));
        }
        let mut old_no = changes.start_line;
        let mut new_no = changes.start_line;
        let mut drawn = 0usize;
        for op in &changes.ops {
            if drawn >= MAX_DIFF_LINES {
                break;
            }
            match op {
                Op::Same(line) => {
                    rows.push(Row::diff(new_no, "  ", line, Tone::Context));
                    old_no += 1;
                    new_no += 1;
                }
                Op::Del(line) => {
                    rows.push(Row::diff(old_no, "- ", line, Tone::Del));
                    old_no += 1;
                }
                Op::Add(line) => {
                    rows.push(Row::diff(new_no, "+ ", line, Tone::Add));
                    new_no += 1;
                }
            }
            drawn += 1;
        }
        if changes.ops.len() > MAX_DIFF_LINES {
            rows.push(Row::plain(
                format!(" ... diff truncated（共 {} 行）", changes.ops.len()),
                Tone::Muted,
            ));
        }
    } else {
        let content = arg_text(&tool.arguments, "content");
        let mode = arg_text(&tool.arguments, "mode").to_ascii_lowercase();
        let header = if mode == "append" {
            "@@ append · showing new content only @@"
        } else {
            "@@ rewrite · showing new content only @@"
        };
        rows.push(Row::plain(header, Tone::Hunk));
        if content.is_empty() {
            rows.push(Row::diff(1, "+ ", "(empty)", Tone::Add));
        } else {
            let lines: Vec<&str> = content.lines().collect();
            for (index, line) in lines.iter().take(MAX_DIFF_LINES).enumerate() {
                rows.push(Row::diff(index + 1, "+ ", line, Tone::Add));
            }
            if lines.len() > MAX_DIFF_LINES {
                rows.push(Row::plain(
                    format!(" ... 还有 {} 行未展开", lines.len() - MAX_DIFF_LINES),
                    Tone::Muted,
                ));
            }
        }
    }

    if let Some(result) = result_row(tool, is_edit) {
        rows.push(result);
    }
    rows
}

/// 结果摘要：`Edit_file` 只留「替换 N 处」，其余工具留结果本身（与 TUI 同一口径）。
fn result_row(tool: &Tool, is_edit: bool) -> Option<Row> {
    let output = tool.output.trim();
    if output.is_empty() {
        return None;
    }
    if is_edit {
        let summary = edit_summary(output)?;
        return Some(Row::plain(format!("结果：{summary}"), Tone::Muted));
    }
    // 写文件的结果通常是「写入 12 行」这种一行话；多行结果压成一行，别把正文撑长。
    Some(Row::plain(
        format!("结果：{}", one_line(output)),
        Tone::Muted,
    ))
}

/// 从 `Edit_file` 的返回里取「替换 N 处」。
fn edit_summary(output: &str) -> Option<String> {
    let start = output.find("替换")?;
    let rest = &output[start + "替换".len()..];
    let trimmed = rest.trim_start();
    let digits: String = trimmed
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return None;
    }
    let after = trimmed[digits.len()..].trim_start();
    if !after.starts_with('处') {
        return None;
    }
    Some(format!("替换 {digits} 处"))
}

/// 普通输出正文：一行一条，超过上限留一句说明。
fn output_rows(output: &str) -> Vec<Row> {
    let trimmed = output.trim_end_matches('\n');
    if trimmed.trim().is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    let mut rows: Vec<Row> = lines
        .iter()
        .take(MAX_OUTPUT_LINES)
        .map(|line| Row::plain(clip_line(line), Tone::Text))
        .collect();
    if lines.len() > MAX_OUTPUT_LINES {
        rows.push(Row::plain(
            format!(
                "… 还有 {} 行（完整输出在 logs/desktop.log）",
                lines.len() - MAX_OUTPUT_LINES
            ),
            Tone::Muted,
        ));
    }
    rows
}

/// `fetcher` 的结果正文：保留汇总 / URL / 状态 / 标题，隐藏网页正文内容（与 TUI 同构）。
fn fetch_rows(output: &str) -> Vec<Row> {
    let mut kept: Vec<&str> = Vec::new();
    let mut skipping_content = false;
    for line in output.lines() {
        if skipping_content {
            // 内容块结束后（下一个条目、失败条目或结尾）恢复保留。
            if numbered_item(line) || line.starts_with("   失败: ") {
                skipping_content = false;
            } else {
                continue;
            }
        }
        if line.starts_with("   内容: ") {
            skipping_content = true;
            continue;
        }
        kept.push(line);
    }
    if kept.is_empty() {
        return output_rows(output);
    }
    kept.iter()
        .take(MAX_OUTPUT_LINES)
        .map(|line| Row::plain(clip_line(line), Tone::Text))
        .collect()
}

/// `1. ` / `12. ` 这样的条目行。
fn numbered_item(line: &str) -> bool {
    let digits: String = line.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    !digits.is_empty() && line[digits.len()..].starts_with(". ")
}

/// 工具卡里出现的图片：参数里带的（读图 / 生图 / 截图）先算，输出里提到的补在后，
/// 最多两张。渲染与估高共用一处，两边数出来的张数必须一样。
fn shot_paths(tool: &Tool) -> Vec<std::path::PathBuf> {
    let mut shots = attach::json_image_paths(&tool.arguments);
    for path in attach::find_image_paths(&tool.output) {
        if shots.len() >= PREVIEW_MAX {
            break;
        }
        if !shots.contains(&path) {
            shots.push(path);
        }
    }
    shots.truncate(PREVIEW_MAX);
    shots
}

/// 工具卡整块的高度（标题 + 正文 + 图片预览）。`chat.rs` 估高时调它，值必须与画出来的一致。
pub fn card_height(card: &Card, width: f32) -> f32 {
    let mut height = STEP_ROW_H;
    let body = &card.body;
    if !body.head.is_empty() || !body.tail.is_empty() || body.hidden > 0 {
        let cols = mono_cols(width);
        let mut used = BODY_PAD_Y;
        let mut lines = 0usize;
        for row in body.head.iter().chain(body.tail.iter()) {
            used += mono_block_height(visual_rows_of(row, cols));
            lines += 1;
        }
        if body.hidden > 0 {
            // 省略提示行是普通字体的一行。
            used += TEXT_LINE_H;
            lines += 1;
        }
        // 行与行之间还有 `gap`：单行盒之间才补，紧挨着块底的不补。
        if lines > 1 {
            used += BODY_ROW_GAP * (lines - 1) as f32;
        }
        height += used;
    }
    for path in &card.shots {
        height += attach::preview_height(path, PREVIEW_W, PREVIEW_H, true);
    }
    height
}

/// 工具卡高度（不经缓存的那条老路，只留给测试对着看）。
#[cfg(test)]
pub fn block_height(tool: &Tool, width: f32) -> f32 {
    card_height(&card(tool), width)
}

/// 一行按 `cols` 折下来占几行。
fn visual_rows_of(row: &Row, cols: usize) -> usize {
    let width = row.width();
    (width.max(1) + cols - 1) / cols
}

/// 一个文本框（`rows` 行）的高度：首行取字体度量，折出来的后续行按 18 排。
fn block_height_of(rows: usize, line: f32) -> f32 {
    let rows = rows.max(1);
    line + LINE_ADVANCE * (rows - 1) as f32
}

fn mono_block_height(rows: usize) -> f32 {
    block_height_of(rows, MONO_LINE_H)
}

fn text_block_height(rows: usize) -> f32 {
    block_height_of(rows, TEXT_LINE_H)
}

/// 工具名 → （正式显示名，行首图标）。图标全部取自 cpui 原生 `IconName`，不引外部图片。
///
/// 显示名与 TUI 的 `tool_labels::tool_display` 同口径：显示正式工具名（`Edit_file`、
/// `read`、`bash`…），MCP 工具保留命名空间原名。只有 `edit_file` 统一成内核的
/// `Edit_file`，免得同一个工具在两种写法之间跳。
fn display_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "工具".to_string();
    }
    if trimmed.eq_ignore_ascii_case("edit_file") || trimmed.eq_ignore_ascii_case("edit") {
        return "Edit_file".to_string();
    }
    trimmed.to_string()
}

/// 工具名 → 行首图标。顺序有讲究：`read_image` 要排在 `read` 前面，
/// `web_search` 要排在 `search` 前面，否则先命中的短词会把专用图标吃掉。
fn tool_icon(name: &str) -> IconName {
    let op = operation(name);
    if op.starts_with("worklog") {
        return IconName::History;
    }
    if op.starts_with("memory") {
        return IconName::Database;
    }
    if op.starts_with("subagent") {
        return IconName::Users;
    }
    match op.as_str() {
        "bash" | "powershell" | "shell" | "exec" | "run" | "command" | "terminal"
        | "run_command" => IconName::Terminal,
        "read_image" | "view_image" | "image_view" | "ocr" => IconName::FileImage,
        "read" | "read_file" | "open_file" | "cat" => IconName::FileText,
        "write_file" | "create_file" | "new_file" => IconName::FilePlus,
        "edit_file" | "edit" | "apply_patch" | "patch" | "replace" | "str_replace" => {
            IconName::Edit
        }
        "glob" | "list_dir" | "ls" | "walk" => IconName::Folder,
        "rg" | "search_content" | "code_search" => IconName::Regex,
        "todo" | "todo_write" | "todos" | "update_todos" | "task" | "tasks" => {
            IconName::ClipboardCheck
        }
        "web_search" | "search_web" | "search" => IconName::Globe,
        "web_fetch" | "fetch" | "fetcher" | "http" | "download" | "read_url" => IconName::Download,
        "subagent" | "subagent_run" | "agent" | "delegate" => IconName::Users,
        "skill" | "skills" | "load_skill" | "skill_search" => IconName::Sparkle,
        "monitor" => IconName::Timer,
        "windows_screenshot" | "screenshot" | "screen" => IconName::Camera,
        "ask_user" | "ask" | "question" => IconName::MessageCircle,
        "diff" | "compare" => IconName::Compare,
        _ => IconName::Wrench,
    }
}

/// 工具状态 → （图标，文案，颜色）。与 TUI 的 `✓ 成功 / ✗ 失败 / … 调用中` 同一套。
fn status_of(theme: &Theme, tool: &Tool) -> (IconName, &'static str, Color) {
    match (tool.pending, tool.ok) {
        (false, Some(true)) => (
            IconName::Success,
            "成功",
            ink::on(theme, theme.background, theme.success),
        ),
        (false, Some(false)) => (
            IconName::Error,
            "失败",
            ink::on(theme, theme.background, theme.danger),
        ),
        // 参数还在流里与「已开始执行」在 TUI 里是同一个 `调用中`。
        _ => (IconName::Loader, "调用中", theme.accent),
    }
}

/// 标题里的参数上下文：按工具挑「这一步在干什么」的信息（与 TUI 的 `tool_title_context` 同源）。
fn title_context(tool: &Tool, changes: Option<&ToolDiff>) -> String {
    let op = operation(&tool.name);
    let args = &tool.arguments;
    if let Some(changes) = changes {
        return changes.path.clone();
    }
    match op.as_str() {
        // 命令完整展示，不截断：命令本身是用户最关心的信息。
        "bash" | "powershell" => arg_text(args, "command").trim().to_string(),
        "monitor" => {
            let action = arg_text(args, "action").trim().to_string();
            let command = arg_text(args, "command").trim().to_string();
            let id = arg_text(args, "monitor_id").trim().to_string();
            let mut context = if action.is_empty() {
                "任务".to_string()
            } else {
                action
            };
            let tail = if !command.is_empty() { command } else { id };
            if !tail.is_empty() {
                context.push_str("  ");
                context.push_str(&tail);
            }
            context
        }
        "subagent" => {
            let action = arg_text(args, "action").trim().to_string();
            if action == "run" || (action.is_empty() && args.get("tasks").is_some()) {
                let tasks = args
                    .get("tasks")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                if tasks > 1 {
                    return format!("{tasks} 个任务");
                }
                let first = args
                    .get("tasks")
                    .and_then(Value::as_array)
                    .and_then(|items| items.first());
                let mut context = String::new();
                if let Some(task) = first {
                    let agent = arg_text(task, "subagent_type").trim().to_string();
                    if !agent.is_empty() {
                        context.push_str(&agent);
                    }
                    let description = arg_text(task, "description").trim().to_string();
                    if !description.is_empty() {
                        if !context.is_empty() {
                            context.push_str("  ");
                        }
                        context.push_str(&description);
                    }
                }
                return if context.is_empty() {
                    "任务".to_string()
                } else {
                    context
                };
            }
            let target = arg_text(args, "task_id").trim().to_string();
            let target = if target.is_empty() {
                let batch = arg_text(args, "batch_id").trim().to_string();
                if batch.is_empty() {
                    arg_text(args, "branch").trim().to_string()
                } else {
                    batch
                }
            } else {
                target
            };
            let mut parts: Vec<String> = Vec::new();
            if !action.is_empty() {
                parts.push(action);
            }
            if !target.is_empty() {
                parts.push(target);
            }
            return if parts.is_empty() {
                "任务".to_string()
            } else {
                parts.join(" ")
            };
        }
        "subagent_run" => {
            let tasks = args
                .get("tasks")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            if tasks > 1 {
                return format!("{tasks} 个任务");
            }
            let first = args
                .get("tasks")
                .and_then(Value::as_array)
                .and_then(|items| items.first());
            let mut context = String::new();
            if let Some(task) = first {
                let agent = arg_text(task, "subagent_type").trim().to_string();
                if !agent.is_empty() {
                    context.push_str(&agent);
                }
                let description = arg_text(task, "description").trim().to_string();
                if !description.is_empty() {
                    if !context.is_empty() {
                        context.push_str("  ");
                    }
                    context.push_str(&description);
                }
            }
            if context.is_empty() {
                "任务".to_string()
            } else {
                context
            }
        }
        "subagent_list"
        | "subagent_cancel"
        | "subagent_apply_worktree"
        | "subagent_discard_worktree" => {
            let target = arg_text(args, "task_id").trim().to_string();
            let target = if target.is_empty() {
                arg_text(args, "branch").trim().to_string()
            } else {
                target
            };
            if target.is_empty() {
                "任务".to_string()
            } else {
                target
            }
        }
        "windows_screenshot" | "screenshot" | "screen" => {
            let target = arg_text(args, "target").trim().to_string();
            if target.is_empty() {
                "截图".to_string()
            } else {
                target
            }
        }
        "list" if tool.name.contains('.') => {
            let path = path_arg(args);
            let path = if path.is_empty() { "." } else { path.as_str() };
            match list_summary(&tool.output) {
                Some(summary) => format!("{path} · {summary}"),
                None => path.to_string(),
            }
        }
        "read" => {
            let path = path_arg(args);
            let path = if path.is_empty() {
                "(未指定文件)".to_string()
            } else {
                path
            };
            match read_range(&tool.output) {
                Some((first, last)) => format!("{path} · 第 {first}-{last} 行"),
                None => path,
            }
        }
        "read_image" => {
            let path = path_arg(args);
            if path.is_empty() {
                "(未指定图片)".to_string()
            } else {
                format!("{path} · 图片")
            }
        }
        "find" | "grep" if tool.name.contains('.') => {
            let path = path_arg(args);
            let path = if path.is_empty() { "." } else { path.as_str() };
            let pattern = one_line(&arg_text(args, "pattern"));
            if pattern.is_empty() {
                path.to_string()
            } else {
                format!("{path} · 目标: {pattern}")
            }
        }
        "memory" | "memory_search"
        | "memory_read"
        | "memory_expand_related"
        | "memory_write"
        | "memory_delete" => {
            let action = arg_text(args, "action").trim().to_ascii_lowercase();
            let query = arg_text(args, "query").trim().to_string();
            let detail = if !query.is_empty() {
                query
            } else {
                let ids = args
                    .get("memory_ids")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                if ids > 0 {
                    format!("{ids} 条记忆")
                } else {
                    arg_text(args, "id").trim().to_string()
                }
            };
            let mut parts: Vec<String> = Vec::new();
            if !action.is_empty() {
                parts.push(action);
            }
            if !detail.is_empty() {
                parts.push(detail);
            }
            return parts.join(" ");
        }
        "worklog" => {
            let action = arg_text(args, "action").trim().to_ascii_lowercase();
            let detail = if action == "search" {
                arg_text(args, "query").trim().to_string()
            } else {
                let path = path_arg(args);
                if path.is_empty() {
                    arg_text(args, "query").trim().to_string()
                } else {
                    path
                }
            };
            let mut parts: Vec<String> = Vec::new();
            if !action.is_empty() {
                parts.push(action);
            }
            if !detail.is_empty() {
                parts.push(detail);
            }
            parts.join(" ")
        }
        "todo" | "todo_write" | "todos" | "update_todos" => {
            let count = args.get("todos").and_then(Value::as_array).map(Vec::len);
            if let Some(count) = count {
                return format!("{count} 项");
            }
            arg_text(args, "description").trim().to_string()
        }
        "ask_user" | "ask" | "question" => arg_text(args, "question").trim().to_string(),
        _ => {
            // 兜底：参数对象里第一个非空字符串（MCP 工具的参数名没法穷举），
            // 总比空着一行强——TUI 的未知工具这里留空，桌面端多给一点定位信息。
            if let Some(object) = args.as_object() {
                for value in object.values() {
                    if let Some(text) = value.as_str() {
                        let text = one_line(text);
                        if !text.is_empty() {
                            return text;
                        }
                    }
                }
            }
            String::new()
        }
    }
}

fn path_arg(args: &Value) -> String {
    let path = arg_text(args, "path");
    if path.trim().is_empty() {
        arg_text(args, "file_path").trim().to_string()
    } else {
        path.trim().to_string()
    }
}

/// 取参数里的一个字符串或数字（有些工具把行号、超时写成数字，布尔也要能读）。
fn arg_text(args: &Value, key: &str) -> String {
    match args.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

/// `list` 的条数摘要：与 TUI 的 `list_result_summary` 同一口径（截断时带 `+`）。
fn list_summary(output: &str) -> Option<String> {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    if lines == ["目录为空。"] {
        return Some("0 项".to_string());
    }
    let truncated = lines.iter().any(|line| line.starts_with("..."));
    let count = lines.iter().filter(|line| !line.starts_with("...")).count();
    Some(format!("{count}{} 项", if truncated { "+" } else { "" }))
}

/// `read` 结果里的首尾行号（标题用它说「第 a-b 行」）。
fn read_range(output: &str) -> Option<(usize, usize)> {
    let mut numbers = output.lines().filter_map(|line| {
        let trimmed = line.trim_start();
        let digits: String = trimmed
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        if digits.is_empty() || !trimmed[digits.len()..].starts_with(':') {
            return None;
        }
        digits.parse::<usize>().ok()
    });
    let first = numbers.next()?;
    let last = numbers.last().unwrap_or(first);
    Some((first, last))
}

/// 正文没有展示价值的工具（对映 TUI 的 `HIDDEN_BODY_TOOLS`）：标题已经把「读了哪、
/// 查了什么」说清楚了，正文再铺一遍源码 / 记忆原文只会淹掉主线。
fn hidden_body(op: &str, args: &Value) -> bool {
    if op == "worklog" {
        let action = arg_text(args, "action").trim().to_ascii_lowercase();
        return matches!(
            action.as_str(),
            "search" | "read" | "write" | "append" | "list" | "delete"
        );
    }
    matches!(
        op,
        "read"
            | "read_image"
            | "windows_screenshot"
            | "memory"
            | "memory_search"
            | "memory_read"
            | "memory_expand_related"
            | "memory_write"
            | "memory_delete"
    )
}

/// 末级操作名（兼容带命名空间的 MCP 工具名），统一小写。
fn operation(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    lower
        .rsplit('.')
        .next()
        .unwrap_or(lower.as_str())
        .to_string()
}

/// 是不是文件变更工具（正文不折叠，与 TUI 同一条豁免）。
fn is_file_change(name: &str) -> bool {
    matches!(
        operation(name).as_str(),
        "write_file"
            | "create_file"
            | "new_file"
            | "edit_file"
            | "edit"
            | "multi_edit"
            | "replace"
            | "str_replace"
            | "apply_patch"
            | "patch"
    )
}

/// 把多行文本压成一行：摘要只占一行，换行会让行高跳起来。
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 单行裁剪：制表符展开成四格，超长截断（只挡压缩过的超长行）。
fn clip_line(line: &str) -> String {
    let text = line.replace('\t', "    ");
    if text.chars().count() <= MAX_LINE_CHARS {
        return text;
    }
    let mut out: String = text.chars().take(MAX_LINE_CHARS - 1).collect();
    out.push('…');
    out
}

/// 全角字（CJK、假名、全角标点）按两个字宽算。
fn is_wide(ch: char) -> bool {
    matches!(ch as u32,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6)
}

/// 取字符串末尾的一段，按字符切（不能让多字节字符被截半）。
fn tail_of(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let mut out = String::from("…");
    out.extend(text.chars().skip(count - max_chars));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, arguments: Value) -> Tool {
        Tool {
            call_id: "c".to_string(),
            name: name.to_string(),
            arguments,
            ok: Some(true),
            output: String::new(),
            expanded: false,
            pending: false,
            raw_arguments: String::new(),
            reveal_at: None,
        }
    }

    /// 专用工具不能被短词抢先命中：`read_image` 得是「看图」，不是「读取」。
    #[test]
    fn icons_prefer_the_specific_tool() {
        assert_eq!(tool_icon("read_image"), IconName::FileImage);
        assert_eq!(tool_icon("read"), IconName::FileText);
        assert_eq!(tool_icon("web_search"), IconName::Globe);
        assert_eq!(tool_icon("Edit_file"), IconName::Edit);
        assert_eq!(tool_icon("bash"), IconName::Terminal);
        // 认不出来的 MCP 工具走通用图标，不能落空。
        assert_eq!(tool_icon("ocr.scan"), IconName::Wrench);
    }

    /// 内核真实的 `Edit_file` 参数必须能还原出完整改动——这是「编辑工具不显示内容」的根。
    #[test]
    fn edit_body_ldraws_every_line_of_the_change() {
        let mut card = tool(
            "Edit_file",
            json!({
                "path": "src/main.rs",
                "old_text": "fn main() {\n    one();\n    two();\n    three();\n}",
                "new_text": "fn main() {\n    one();\n    TWO();\n    three();\n    four();\n}"
            }),
        );
        card.output = "已修改 src/main.rs，替换 1 处。".to_string();
        let changes = diff::for_tool(&card.name, &card.arguments, &card.output).expect("diff");
        let rows = body_rows(&card, Some(&changes));
        let text: Vec<String> = rows.iter().map(|row| row.text.clone()).collect();
        assert_eq!(rows[0].text, "@@ snippet @@");
        // 首尾都在：不再是「只露最新五行」。
        assert!(text.iter().any(|line| line.contains("fn main()")));
        assert!(text.iter().any(|line| line.contains("four()")));
        assert!(text.iter().any(|line| line.contains("-     two();")));
        assert!(text.iter().any(|line| line.contains("+     TWO();")));
        assert_eq!(rows.last().unwrap().text, "结果：替换 1 处");
        // 行号从文件的真实位置起（没有上下文块时是第 1 行）。
        assert_eq!(rows[1].gutter, "   1 │ ");
    }

    /// 收起态只露首尾各两行 + 提示行；展开态把全部行交出来。
    #[test]
    fn generic_body_folds_to_head_and_tail() {
        let mut card = tool("bash", json!({ "command": "cargo test" }));
        card.output = (1..=20)
            .map(|n| format!("第 {n} 行"))
            .collect::<Vec<_>>()
            .join("\n");
        let folded = body_layout(&card, None);
        assert_eq!(folded.hidden, 16);
        assert_eq!(folded.head.len(), 2);
        assert_eq!(folded.tail.len(), 2);
        assert_eq!(folded.head[0].text, "第 1 行");
        assert_eq!(folded.tail[1].text, "第 20 行");

        card.expanded = true;
        let opened = body_layout(&card, None);
        assert_eq!(opened.hidden, 0);
        assert_eq!(opened.head.len(), 20);
    }

    /// 展开之后还得能收回去：`foldable` 不能跟着当前展开态变。
    #[test]
    fn expanded_body_can_still_be_collapsed() {
        let mut card = tool("bash", json!({ "command": "ls" }));
        card.output = (1..=12)
            .map(|n| format!("第 {n} 行"))
            .collect::<Vec<_>>()
            .join("\n");
        card.expanded = true;
        let body = body_layout(&card, None);
        assert!(body.foldable, "展开态也得留着折叠箭头");
        assert_eq!(body.hidden, 0, "展开态不再藏行");
        assert_eq!(body.head.len(), 12);
    }

    /// 文件变更工具不折叠：改文件的内容再长也要整段给出来（最多 80 行）。
    #[test]
    fn file_change_body_never_folds() {
        let old = (1..=40)
            .map(|n| format!("旧行 {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = (1..=40)
            .map(|n| format!("新行 {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let card = tool(
            "Edit_file",
            json!({ "path": "a.txt", "old_text": old, "new_text": new }),
        );
        let body = body_layout(
            &card,
            diff::for_tool(&card.name, &card.arguments, "").as_ref(),
        );
        assert_eq!(body.hidden, 0);
        assert_eq!(body.head.len(), MAX_DIFF_LINES + 1, "80 行 diff + 截断提示");
    }

    /// 标题的上下文按工具挑：命令完整、路径带行号、检索带目标。
    #[test]
    fn title_context_uses_the_telling_argument() {
        assert_eq!(
            title_context(
                &tool(
                    "bash",
                    json!({ "command": "cargo test -p omnicrawl-desktop" })
                ),
                None
            ),
            "cargo test -p omnicrawl-desktop"
        );
        let mut read = tool("read", json!({ "path": "src/chat.rs" }));
        read.output = "   10: a\n   12: b".to_string();
        assert_eq!(title_context(&read, None), "src/chat.rs · 第 10-12 行");
        assert_eq!(
            title_context(
                &tool("bash", json!({ "command": "rg -n SwitchSession src" })),
                None
            ),
            "rg -n SwitchSession src"
        );
        // 认不出的工具退到第一个非空字符串，总比空着一行强。
        assert_eq!(
            title_context(&tool("mcp_call", json!({ "whatever": "值" })), None),
            "值"
        );
        // 合并后的 memory / subagent：title_context 按 action 给上下文。
        assert_eq!(
            title_context(
                &tool("memory", json!({ "action": "search", "query": "偏好" })),
                None
            ),
            "search 偏好"
        );
        assert_eq!(
            title_context(
                &tool("memory", json!({ "action": "read", "memory_ids": ["a", "b"] })),
                None
            ),
            "read 2 条记忆"
        );
        assert_eq!(
            title_context(
                &tool(
                    "subagent",
                    json!({ "action": "run", "tasks": [{
                        "subagent_type": "code-review",
                        "description": "审查改动"
                    }] })
                ),
                None
            ),
            "code-review  审查改动"
        );
        assert_eq!(
            title_context(
                &tool("subagent", json!({ "action": "cancel", "task_id": "t-1" })),
                None
            ),
            "cancel t-1"
        );
        assert_eq!(
            title_context(&tool("subagent", json!({ "action": "list" })), None),
            "list"
        );
    }

    #[test]
    fn read_and_memory_bodies_are_hidden() {
        let mut read = tool("read", json!({ "path": "a.md" }));
        read.output = "   1: 内容".to_string();
        assert!(body_layout(&read, None).head.is_empty());
        let mut memory = tool("memory_read", json!({ "memory_ids": ["a"] }));
        memory.output = "很长的记忆".to_string();
        assert!(body_layout(&memory, None).head.is_empty());
        let mut merged = tool("memory", json!({ "action": "search", "query": "偏好" }));
        merged.output = "很长的记忆".to_string();
        assert!(body_layout(&merged, None).head.is_empty());
    }

    /// 估高与画出来的高度必须是同一个数：展开 / 收起的那一帧，对话区先按估的值排整列，
    /// 差多少整列就跳多少。
    #[test]
    fn block_height_matches_what_is_drawn() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};

        struct Probe {
            block: Block,
            drawn: f32,
            width: f32,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut visuals = VisualCache::default();
                let (_, response) = ui
                    .container(Style::column().w(self.width))
                    .children_with_response(|ui| {
                        draw(ui, &self.block, &mut visuals);
                    });
                self.drawn = response.rect().h;
            }
        }

        fn check(block: Block, width: f32) {
            let guess = match block.kind {
                Kind::Tool => block
                    .tool
                    .as_ref()
                    .map(|tool| block_height(tool, width))
                    .unwrap_or(STEP_ROW_H),
                Kind::Thinking => STEP_ROW_H + thinking_height(&block, width),
                _ => 0.0,
            };
            let mut target = Offscreen::new(width, 480.0, 1.0).unwrap();
            let mut ctx = Context::new(Theme::dark());
            let mut app = Probe {
                block,
                drawn: 0.0,
                width,
            };
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);
            assert!(
                (app.drawn - guess).abs() <= 1.0,
                "估高 {guess:.0}，实测 {:.0}",
                app.drawn
            );
        }

        let long_output = (1..=40)
            .map(|n| format!("第 {n} 行"))
            .collect::<Vec<_>>()
            .join("\n");
        let cases = [
            (
                "Edit_file",
                json!({
                    "path": "src/main.rs",
                    "old_text": "a\nb\nc",
                    "new_text": "a\nB\nc\nd"
                }),
                "已修改 src/main.rs，替换 1 处。".to_string(),
                false,
            ),
            (
                "bash",
                json!({ "command": "ls" }),
                long_output.clone(),
                false,
            ),
            ("bash", json!({ "command": "ls" }), long_output, true),
            (
                "read",
                json!({ "path": "README.md" }),
                "   1: a".to_string(),
                false,
            ),
        ];
        for (name, arguments, output, expanded) in cases {
            let mut card = tool(name, arguments);
            card.expanded = expanded;
            card.output = output;
            let block = Block {
                id: 1,
                kind: Kind::Tool,
                text: String::new(),
                tool: Some(card),
                expanded: false,
                rev: 1,
            };
            check(block, 760.0);
        }
    }

    /// 思考段：收起态高度封顶在五行 + 提示行，展开态铺全文。
    #[test]
    fn thinking_height_follows_the_fold() {
        let text = (1..=12)
            .map(|n| format!("第 {n} 行推理"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut block = Block {
            id: 1,
            kind: Kind::Thinking,
            text,
            tool: None,
            expanded: false,
            rev: 1,
        };
        let folded = thinking_height(&block, 760.0);
        block.expanded = true;
        let opened = thinking_height(&block, 760.0);
        assert!(opened > folded, "展开后该更高：{folded} → {opened}");
        assert!(
            (folded - (BODY_PAD_Y + text_block_height(5) + BODY_ROW_GAP + TEXT_LINE_H)).abs()
                < 0.01,
            "收起态只占五行 + 一行提示：{folded}"
        );
    }

    /// 估高与实测同源：思考段流式推进时差多少整列就跳多少。
    #[test]
    fn thinking_height_matches_what_is_drawn() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};

        struct Probe {
            block: Block,
            drawn: f32,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut visuals = VisualCache::default();
                let (_, response) = ui
                    .container(Style::column().w(760.0))
                    .children_with_response(|ui| {
                        draw(ui, &self.block, &mut visuals);
                    });
                self.drawn = response.rect().h;
            }
        }

        // 中英混排、行行贴着宽度走——最容易暴露折行换算误差的形态。
        let long = "我应该先调用 web_search。注意可能有多个渠道。先搜一次中文关键词。\n\
                    There's some inconsistency: 1.7 vs 2.0 for \"Meeting You in the World o'Shrooms\".\n\
                    Let me fetch the official page.\n\
                    Let me fetch:";
        for expanded in [true, false] {
            let block = Block {
                id: 1,
                kind: Kind::Thinking,
                text: long.to_string(),
                tool: None,
                expanded,
                rev: 1,
            };
            let guess = STEP_ROW_H + thinking_height(&block, 760.0);

            let mut target = Offscreen::new(760.0, 480.0, 1.0).unwrap();
            let mut ctx = Context::new(Theme::dark());
            let mut app = Probe { block, drawn: 0.0 };
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);

            assert!(
                (app.drawn - guess).abs() <= 1.0,
                "思考段（展开={expanded}）估高 {guess:.0}，实测 {:.0}",
                app.drawn
            );
        }
    }

    /// 点工具输出正文（不是标题、也不是「点击展开」提示行）就要切换展开态。
    #[test]
    fn clicking_the_tool_body_toggles_the_card() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::time::{Duration, Instant};

        struct Probe {
            block: Block,
            toggle: Option<(u64, FoldAnchor)>,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut visuals = VisualCache::default();
                let (_, _) = ui
                    .container(Style::column().w(760.0))
                    .children_with_response(|ui| {
                        let drawn = {
                            let block = &self.block;
                            draw(ui, block, &mut visuals)
                        };
                        // 一帧里可能跑多趟布局：点击只在第一趟可见，后面几趟 `clicked`
                        // 已经清掉。累加着记，别让后一趟把点击回执覆盖成 `None`。
                        self.toggle = self.toggle.or(drawn.toggle);
                    });
            }
        }

        let mut card = tool("bash", json!({ "command": "ls" }));
        card.output = (1..=40)
            .map(|n| format!("第 {n} 行输出"))
            .collect::<Vec<_>>()
            .join("\n");
        let block = Block {
            id: 7,
            kind: Kind::Tool,
            text: String::new(),
            tool: Some(card),
            expanded: false,
            rev: 1,
        };

        let mut target = Offscreen::new(760.0, 400.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let epoch = Instant::now();
        let mut app = Probe {
            block,
            toggle: None,
        };
        let mut at = 0.0f32;
        let run = |ctx: &mut Context, app: &mut Probe, target: &mut Offscreen, at: f32| {
            ctx.input.time = Some(epoch + Duration::from_secs_f32(at));
            ctx.frame(target, app);
        };
        for frame in 0..3 {
            at = frame as f32 / 60.0;
            run(&mut ctx, &mut app, &mut target, at);
        }

        // 悬停一帧让正文容器成为 hot，再按下、松开：正文第一行的位置。
        let body_point = (120.0, 34.0);
        ctx.input.pointer = Some(body_point);
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        ctx.input.released = true;
        ctx.input.down = false;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        // 点击在松开后的下一帧才可见（`ctx.clicked` 在帧末结算）。
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        assert_eq!(app.toggle.map(|(id, _)| id), Some(7), "点正文该请求展开");

        // 展开后再点同一个位置：请求收起。
        app.block.tool.as_mut().unwrap().expanded = true;
        app.block.rev += 1;
        app.toggle = None;
        for _ in 0..3 {
            at += 0.02;
            run(&mut ctx, &mut app, &mut target, at);
        }
        ctx.input.pressed = true;
        ctx.input.down = true;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        ctx.input.released = true;
        ctx.input.down = false;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        assert_eq!(app.toggle.map(|(id, _)| id), Some(7), "再点正文该请求收起");
    }

    /// 点思考正文本身也要能展开 / 收起：标题行和提示行之外再多一个落点。
    #[test]
    fn clicking_the_thinking_body_toggles_it() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::time::{Duration, Instant};

        struct Probe {
            block: Block,
            toggle: Option<(u64, FoldAnchor)>,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut visuals = VisualCache::default();
                let (_, _) = ui
                    .container(Style::column().w(760.0))
                    .children_with_response(|ui| {
                        let drawn = {
                            let block = &self.block;
                            draw(ui, block, &mut visuals)
                        };
                        // 一帧里可能跑多趟布局：点击只在第一趟可见，后面几趟 `clicked`
                        // 已经清掉。累加着记，别让后一趟把点击回执覆盖成 `None`。
                        self.toggle = self.toggle.or(drawn.toggle);
                    });
            }
        }

        let text = (1..=12)
            .map(|n| format!("第 {n} 行推理，够长才会折叠。"))
            .collect::<Vec<_>>()
            .join("\n");
        let block = Block {
            id: 9,
            kind: Kind::Thinking,
            text,
            tool: None,
            expanded: false,
            rev: 1,
        };

        let mut target = Offscreen::new(760.0, 400.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let epoch = Instant::now();
        let mut app = Probe {
            block,
            toggle: None,
        };
        let mut at = 0.0f32;
        let run = |ctx: &mut Context, app: &mut Probe, target: &mut Offscreen, at: f32| {
            ctx.input.time = Some(epoch + Duration::from_secs_f32(at));
            ctx.frame(target, app);
        };
        for frame in 0..3 {
            at = frame as f32 / 60.0;
            run(&mut ctx, &mut app, &mut target, at);
        }

        let body_point = (120.0, 34.0);
        ctx.input.pointer = Some(body_point);
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        ctx.input.released = true;
        ctx.input.down = false;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        // 点击在松开后的下一帧才可见（`ctx.clicked` 在帧末结算）。
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        assert_eq!(
            app.toggle.map(|(id, _)| id),
            Some(9),
            "点思考正文该请求展开"
        );

        app.block.expanded = true;
        app.block.rev += 1;
        app.toggle = None;
        for _ in 0..3 {
            at += 0.02;
            run(&mut ctx, &mut app, &mut target, at);
        }
        ctx.input.pressed = true;
        ctx.input.down = true;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        ctx.input.released = true;
        ctx.input.down = false;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        assert_eq!(
            app.toggle.map(|(id, _)| id),
            Some(9),
            "再点思考正文该请求收起"
        );
    }

    /// 入场展开只改裁剪宽度，不改行高：展开途中块高仍是 22，整列不会跟着跳。
    #[test]
    fn reveal_row_clips_left_to_right_without_changing_height() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};

        struct Probe {
            width: f32,
            progress: f32,
            drawn: f32,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let (_, response) = ui
                    .container(Style::column().w(self.width))
                    .children_with_response(|ui| {
                        reveal_row(ui, self.progress, |ui| {
                            ui.container(
                                Style::row()
                                    .w_fill()
                                    .h(STEP_ROW_H)
                                    .bg(Color::hex(0x00ff66)),
                            );
                        });
                    });
                self.drawn = response.rect().h;
            }
        }

        let shot = |progress: f32| -> (f32, Vec<u32>) {
            let mut target = Offscreen::new(460.0, 80.0, 1.0).unwrap();
            let mut ctx = Context::new(Theme::dark());
            let mut app = Probe {
                width: 400.0,
                progress,
                drawn: 0.0,
            };
            for _ in 0..3 {
                ctx.frame(&mut target, &mut app);
            }
            let snap = target.snapshot();
            // 容器只占 400 宽，取右侧外面的角落当背景色，免受展开层影响。
            let bg = snap.pixels[(79 * snap.width as usize) + 459];
            let row = &snap.pixels[11 * snap.width as usize..12 * snap.width as usize];
            let left = row[40..180].iter().filter(|&&p| p != bg).count();
            let right = row[240..380].iter().filter(|&&p| p != bg).count();
            (app.drawn, vec![left as u32, right as u32])
        };

        let (h0, at0) = shot(0.0);
        let (h_mid, at_mid) = shot(0.5);
        let (h_full, at_full) = shot(1.0);
        assert!((h0 - STEP_ROW_H).abs() < 0.5, "起点的行高应保持 {STEP_ROW_H}：{h0}");
        assert!(
            (h_mid - STEP_ROW_H).abs() < 0.5,
            "展开中的行高应保持 {STEP_ROW_H}：{h_mid}"
        );
        assert!((h_full - STEP_ROW_H).abs() < 0.5, "终点的行高应保持 {STEP_ROW_H}：{h_full}");
        assert_eq!(at0, vec![0, 0], "进度 0 时整行都还没露出来");
        assert!(
            at_mid[0] > 0 && at_mid[1] == 0,
            "进度过半时只露左半边：左 {:?} 右 {:?}",
            at_mid[0],
            at_mid[1]
        );
        assert!(
            at_full[0] > 0 && at_full[1] > 0,
            "进度满时整行都可见：左 {:?} 右 {:?}",
            at_full[0],
            at_full[1]
        );
    }

    /// 入场进度：只有盖了时间戳的新卡片才播；走完后、关掉动效时直接是 1。
    #[test]
    fn reveal_progress_starts_at_zero_and_finishes() {
        use std::time::{Duration, Instant};

        let theme = Theme::dark();
        let mut card = tool("bash", serde_json::json!({ "command": "ls" }));
        assert_eq!(reveal_progress(&theme, &card), (1.0, false));
        card.reveal_at = Some(Instant::now());
        let (start, active) = reveal_progress(&theme, &card);
        assert!(active && start < 0.1, "刚立起来的卡片应从头展开：{start} {active}");
        card.reveal_at = Some(Instant::now() - Duration::from_millis(220));
        let (mid, active) = reveal_progress(&theme, &card);
        assert!(active && mid > 0.4 && mid < 1.0, "中途应在半开：{mid} {active}");
        card.reveal_at = Some(Instant::now() - Duration::from_secs(1));
        assert_eq!(reveal_progress(&theme, &card), (1.0, false));

        let mut still = Theme::dark();
        still.motion = 0.0;
        card.reveal_at = Some(Instant::now());
        assert_eq!(reveal_progress(&still, &card), (1.0, false), "关掉动效应直接显示");
    }

    /// 工具运行期间逐帧请求重绘，画面随时间连续变化；完成后停止占帧。
    #[test]
    fn running_tool_animates_every_frame_and_stops_when_done() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::time::{Duration, Instant};

        struct Probe {
            block: Block,
            visuals: VisualCache,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let (block, visuals) = (&self.block, &mut self.visuals);
                ui.container(Style::column().w(520.0))
                    .children(|ui| {
                        draw(ui, block, visuals);
                    });
            }
        }

        let mut card = tool("bash", serde_json::json!({ "command": "cargo test" }));
        card.pending = false;
        card.ok = None;
        card.reveal_at = None;
        let block = Block {
            id: 5,
            kind: Kind::Tool,
            text: String::new(),
            tool: Some(card),
            expanded: false,
            rev: 1,
        };
        let mut app = Probe {
            block,
            visuals: VisualCache::default(),
        };
        let mut target = Offscreen::new(560.0, 120.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let epoch = Instant::now();
        let step = |ctx: &mut Context, target: &mut Offscreen, app: &mut Probe, ms: u64| {
            ctx.input.time = Some(epoch + Duration::from_millis(ms));
            ctx.frame(target, app).repaint
        };
        for n in 0..3 {
            step(&mut ctx, &mut target, &mut app, n * 16);
        }
        let before = target.snapshot().pixels.clone();
        let repaint = step(&mut ctx, &mut target, &mut app, 160);
        let after = target.snapshot().pixels.clone();
        assert!(repaint, "调用中必须每帧续帧，旋转指示器和流光才会动");
        assert!(before != after, "不同时刻的运行中画面应连续变化");

        app.block.tool.as_mut().expect("工具").ok = Some(true);
        app.block.rev += 1;
        for n in 0..6 {
            step(&mut ctx, &mut target, &mut app, 300 + n * 16);
        }
        let repaint = step(&mut ctx, &mut target, &mut app, 500);
        assert!(!repaint, "工具结束后应停止动画，不能一直占着帧时钟");
    }

    /// 主题关闭动效时，运行中的工具卡不请求逐帧重绘。
    #[test]
    fn running_tool_honours_reduced_motion() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::time::{Duration, Instant};

        struct Probe {
            block: Block,
            visuals: VisualCache,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let (block, visuals) = (&self.block, &mut self.visuals);
                ui.container(Style::column().w(520.0))
                    .children(|ui| {
                        draw(ui, block, visuals);
                    });
            }
        }

        let mut card = tool("bash", serde_json::json!({ "command": "cargo test" }));
        card.ok = None;
        card.reveal_at = None;
        let mut theme = Theme::dark();
        theme.motion = 0.0;
        let mut app = Probe {
            block: Block {
                id: 6,
                kind: Kind::Tool,
                text: String::new(),
                tool: Some(card),
                expanded: false,
                rev: 1,
            },
            visuals: VisualCache::default(),
        };
        let mut target = Offscreen::new(560.0, 120.0, 1.0).unwrap();
        let mut ctx = Context::new(theme);
        let epoch = Instant::now();
        for n in 0..4 {
            ctx.input.time = Some(epoch + Duration::from_millis(n * 16));
            let out = ctx.frame(&mut target, &mut app);
            if n == 3 {
                assert!(!out.repaint, "关掉动效后运行中卡片不应持续请求重绘");
            }
        }
    }
}
