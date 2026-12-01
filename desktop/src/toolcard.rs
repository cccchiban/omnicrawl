//! 对话块的渲染：用户气泡、助手 Markdown、提示、错误、工具卡（含 diff）。

use cpui::{IconName, Style, Tone, Ui};
use serde_json::Value;

use crate::attach;
use crate::chat::{Block, Kind};
use crate::diff::{self, Op};
use crate::ink;
use crate::render_md;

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
        if let Some(changes) = diff::for_tool(name, arguments) {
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
const BUBBLE_MAX_W: f32 = 760.0;

/// 展开后正文区默认露几行小字（超出在框内滚）。
const TOOL_BODY_ROWS: usize = 5;
/// 小字等宽一行占的高度（12px 字号 + 行距）。
const TOOL_LINE_H: f32 = 14.0;
/// 正文区高度：五行小字 + 上下内边距（cpui 的 `h` 含 padding）。
pub const TOOL_BODY_H: f32 = TOOL_BODY_ROWS as f32 * TOOL_LINE_H + 18.0;
/// 正文区最多排多少行：滚动框只露五行，其余是给滚动条用的余量，再长就截断。
const TOOL_BODY_MAX_OPS: usize = 300;
/// 估一行能排多少个西文字符（中文按两个算）：只为了判断「正文会不会溢出五行」。
const BODY_COLS: usize = 80;

/// 一块画完之后的回执。
#[derive(Default)]
pub struct Drawn {
    /// 点了「收起 / 详情」的工具块 id。
    pub toggle: Option<u64>,
    /// 工具卡正文区（参数 / 输出的定高滚动框）的矩形。
    ///
    /// 对话区靠它判断滚轮落在哪：落在框里就该由卡片自己滚，对话区不能再跟着滚一格。
    pub body: Option<(f32, f32, f32, f32)>,
}

/// 画一块，返回这一帧的回执（要切换哪块、正文区在哪）。
pub fn draw(ui: &mut Ui<'_>, block: &Block) -> Drawn {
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
                        render_md::draw(ui, block.text.as_str());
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
        Kind::Tool => tool_card(ui, block),
        Kind::Thinking => {
            // 思考段：弱化的等宽小字，最多展示 8 行（cpui 没有折叠控件，超长推理靠截断
            // 控制高度；完整内容在会话记录里能查到）。左对齐并收在气泡宽度内。
            let body = block.text.trim();
            if body.is_empty() {
                return Drawn::default();
            }
            let lines: Vec<&str> = body.lines().collect();
            let shown = lines.len().min(8);
            // 整段排成一个文本节点，而不是一行一个 label：label 的行距只有「字体行高 +
            // 容器间距」，而汉字字形比拉丁字形高，逐行堆出来的中文行会挤在一起、英文行
            // 却留出一截空——同一块里两种字的行距就对不上了。合到一段里排，行距统一由
            // cpui 的基线网格（1.5 × 字号）给出，中英文落在同一套行距上。
            let text: String = lines[..shown]
                .iter()
                .filter(|line| !line.trim().is_empty())
                .map(|line| line.trim_end())
                .collect::<Vec<_>>()
                .join("\n");
            ui.row().w_fill().justify_start().children(|ui| {
                ui.column()
                    .w_fill()
                    .max_w(BUBBLE_MAX_W)
                    .gap(2)
                    .children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Lightbulb);
                            ui.text("思考").text_sm().muted();
                            if lines.len() > shown {
                                ui.text(format_args!("… 还有 {} 行", lines.len() - shown))
                                    .text_sm()
                                    .muted();
                            }
                        });
                        ui.text(text.as_str())
                            .text_sm()
                            .mono()
                            .text_color(theme.muted_foreground);
                    });
            });
            Drawn::default()
        }
    }
}

/// 工具卡：状态、名称、路径与 diff、展开后的参数与输出。
///
/// 卡片默认展开（`Tool::expanded` 建卡时为 `true`），但正文不是整段铺开：参数 / diff 与
/// 输出装进一个固定五行高的滚动框，长的在框里滚。以前一展开就是全量内容，一条 grep 输出
/// 能把卡片撑到几千像素，对话区被顶得只剩半屏。
fn tool_card(ui: &mut Ui<'_>, block: &Block) -> Drawn {
    let theme = ui.theme();
    let Some(tool) = block.tool.as_ref() else {
        return Drawn::default();
    };
    let mut drawn = Drawn::default();
    // 还在写参数阶段：卡片先立着，状态是「准备中」，此时既没有结果也没有完整参数。
    // 状态用小徽标（`badge` + 语义色）：底纹与字色的对比由 `Tone` 算，和后面 diff
    // 的加减号比，这里不该再手写成一行彩色小字。
    let (label, tone) = if tool.pending {
        ("准备中", Tone::Neutral)
    } else {
        match tool.ok {
            None => ("执行中", Tone::Neutral),
            Some(true) => ("完成", Tone::Success),
            Some(false) => ("失败", Tone::Danger),
        }
    };
    // 左对齐 + 限宽：工具卡贴左边，宽度收在气泡上限内，右侧留白与用户气泡区分。
    // 扁平化：一层浅底、不描边，卡片不再像浮在正文上的弹窗；正文区也不再套一层
    // 深色圆角框（那是「卡里还有一张卡」的观感），参数与输出直接排在卡片底上。
    ui.row().w_fill().justify_start().children(|ui| {
        ui.container(
            Style::column()
                .w_fill()
                .max_w(BUBBLE_MAX_W)
                .p(10)
                .gap(6)
                .bg(theme.muted)
                .rounded(theme.radius),
        )
        .children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(if tool.pending {
                    IconName::More
                } else {
                    match tool.ok {
                        None => IconName::Loader,
                        Some(true) => IconName::Check,
                        Some(false) => IconName::Close,
                    }
                });
                ui.text(tool.name.as_str()).mono().text_sm();
                ui.badge(label).tone(tone);
                ui.spacer();
                if ui
                    .button(if tool.expanded { "收起" } else { "详情" })
                    .small()
                    .clicked()
                {
                    drawn.toggle = Some(block.id);
                }
            });

            // 参数还在流里：把最后一段原文铺出来，让人看见「它在写什么」。
            // 放进嵌套容器再画——直接跟在状态行后面的裸 text 在 cpui 里量不到高度，会被卡边切掉。
            if tool.pending {
                let tail = tail_of(&tool.raw_arguments, 110);
                ui.container(Style::column().w_fill().p(8)).children(|ui| {
                    ui.text(if tail.is_empty() {
                        "…".to_string()
                    } else {
                        tail
                    })
                    .mono()
                    .text_sm()
                    .muted()
                    .truncate();
                });
                return;
            }

            // 写文件 / 改文件：参数就够还原改动，不用等输出。摘要行（路径 + 加减数）常驻，
            // 收起时也能看出这次动了哪个文件、动了多少。
            let changes = diff::for_tool(&tool.name, &tool.arguments);
            if let Some(changes) = &changes {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text(changes.path.as_str()).text_sm().mono().truncate();
                    ui.text(format_args!("+{}", changes.added))
                        .text_sm()
                        .text_color(ink::on(&theme, theme.muted, theme.success));
                    ui.text(format_args!("-{}", changes.removed))
                        .text_sm()
                        .text_color(ink::on(&theme, theme.muted, theme.danger));
                });
            }

            if tool.expanded {
                // 正文：定高滚动框（五行）。写文件类先排 diff，其余先排参数，输出接在后面。
                // 高度写死是有意的——对话区按每块实测高度算滚动范围，卡片高度随内容浮动就会
                // 一顿一顿；五行封顶之后，再长的输出也只占同样的地方。
                let arguments = serde_json::to_string_pretty(&tool.arguments).unwrap_or_default();
                // 只有真的溢出五行时才把滚轮让给卡片（见 `Drawn::body`），否则指针压在
                // 一张矮卡上滚轮就没了着落。
                let overflowing = match &changes {
                    Some(changes) => changes.ops.len() > TOOL_BODY_ROWS,
                    None => {
                        let mut rows = visual_rows(&arguments);
                        if !tool.output.is_empty() {
                            rows += 1 + visual_rows(&tool.output);
                        }
                        rows > TOOL_BODY_ROWS
                    }
                };
                let (_, body) = ui
                    .scroll()
                    .w_fill()
                    .h(TOOL_BODY_H)
                    .p(8)
                    .gap(2)
                    .children_with_response(|ui| {
                        match &changes {
                            Some(changes) => {
                                for op in changes.ops.iter().take(TOOL_BODY_MAX_OPS) {
                                    let (prefix, color) = match op {
                                        Op::Add(_) => {
                                            ("+", ink::on(&theme, theme.muted, theme.success))
                                        }
                                        Op::Del(_) => {
                                            ("-", ink::on(&theme, theme.muted, theme.danger))
                                        }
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
                                if changes.ops.len() > TOOL_BODY_MAX_OPS {
                                    ui.text(format_args!(
                                        "… 还有 {} 行",
                                        changes.ops.len() - TOOL_BODY_MAX_OPS
                                    ))
                                    .text_sm()
                                    .muted();
                                }
                            }
                            None => {
                                ui.text(arguments.as_str()).mono().text_sm().muted();
                            }
                        }
                        if !tool.output.is_empty() {
                            ui.separator();
                            ui.text(tool.output.as_str()).mono().text_sm();
                        }
                    });
                let rect = body.rect();
                if overflowing {
                    drawn.body = Some((rect.x, rect.y, rect.w, rect.h));
                }
            }

            // 图片类工具（读图、生图、截图）：参数或输出里出现真实存在的图片路径就画出来。
            // 上限两张——工具卡是流水账，不是画廊；完整列表去会话记录里翻。
            let mut shots = attach::json_image_paths(&tool.arguments);
            for path in attach::find_image_paths(&tool.output) {
                if shots.len() >= 2 {
                    break;
                }
                if !shots.contains(&path) {
                    shots.push(path);
                }
            }
            for path in shots.iter().take(2) {
                attach::preview(ui, path, 420.0, 260.0, true);
            }
        });
    });
    drawn
}

/// 粗估一段等宽文本排下来占几行：中文按两个西文字符宽算，一行按 `BODY_COLS` 折。
///
/// 只用来判断「正文会不会溢出五行」，不求精确：估多一行顶多让滚轮在矮卡上被卡片先吃掉，
/// 估少了则会把溢出内容藏在框里滚不到，所以这里宁可往大处算。
fn visual_rows(text: &str) -> usize {
    let mut rows = 0;
    for line in text.lines() {
        let width: usize = line.chars().map(|ch| if is_wide(ch) { 2 } else { 1 }).sum();
        rows += (width.max(1) + BODY_COLS - 1) / BODY_COLS;
    }
    rows.max(1)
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
