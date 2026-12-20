//! 底部单行 HUD（对映 Python `#bottom-carousel`）。
//!
//! 内容由对映层拼好：`fullscreen/status/hud.rs` 负责分段文本（遥测 + 工作区路径），
//! `fullscreen/status/indicators.rs` 把两段接成一行。本模块只做装配：把
//! [`AppState::hud_text`] 画成贴齐屏幕底缘的一行——左侧内边距与输入框卡片的左边框
//! 对齐（对映 CSS `padding: 0 1 0 0`），超宽按显示宽度以 `…` 收尾
//! （对映 `text-overflow: ellipsis`）。
//!
//! 不再轮播（留言页已移除）：模型与各开关改在欢迎 Logo 下方的会话徽标里显示。
//! 常驻底栏只保留会话态数据，末尾跟一段版本号与模型检测状态
//! （`… t/s ⁕ <工作区名> ⁕ v0.4.6 ● 正常`）；有新版本时版本号旁多一个淡黄色 ↑；
//! 检测状态用有色圆点加中文（绿 正常 / 黄 偏移 / 红 降智）。窄终端放不下整行时
//! 优先保留右侧的版本号与检测状态，左侧遥测与工作区按宽度截断。工作区名是可点的一段：
//! 常色纯白，鼠标悬停变淡黄，点一下用系统文件管理器打开仓库根目录。
//!
//! [`AppState::hud_text`]: crate::state::AppState::hud_text

use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{display_width, truncate_styled};
use crate::state::AppState;
use crate::ui::fullscreen::status::hud::{WORKSPACE_HOVER_COLOR, WORKSPACE_LINK_COLOR};
use crate::ui::fullscreen::status::indicators::hud_status_text;
use crate::ui::fullscreen::terminal::theme;
use crate::ui::fullscreen::text::StyledText;

/// 底部 HUD 的左内边距：内容与输入框卡片内的文字同列（对映 CSS `padding: 0 1 0 0`
/// 与 `#composer-wrap` 的左边框/内边距）。
const LEFT_PAD: usize = 1;
pub const PROGRESS_FRAME_MS: u64 = 75;

pub fn render(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let hovered = state.hud_workspace_hover();
    let line = tint_workspace(context_line(state, usize::from(area.width)), hovered);
    // 记下工作区名的屏幕矩形：鼠标据此悬停变淡黄、点击打开仓库文件夹。
    // 与 `[ ESC ]` 同一思路——渲染只拿得到 `&AppState`，位置由渲染路径回填。
    state.set_hud_workspace_area(workspace_area(&line, area, hovered));
    frame.render_widget(Paragraph::new(line), area);
}

fn context_line(state: &AppState, width: usize) -> Line<'static> {
    let mut line = fit_hud_line(state, width);
    let Some(limit) = state.telemetry.context_window.filter(|&limit| limit > 0) else {
        return line;
    };
    let cells = width.saturating_sub(line.width() + 1).min(15);
    if cells < 6 {
        return line;
    }
    let bar = progress_spans(
        cells,
        state.telemetry.input_tokens,
        limit,
        state.hud_progress_frame,
    );
    line.spans.splice(1..1, bar);
    line
}

/// 把底栏文本放进给定宽度。
///
/// 放得下就整行画；放不下时优先保留右侧的版本号（含升级箭头）与模型检测状态，
/// 左侧遥测与工作区按剩余宽度截断并以 `…` 收尾；窄到连尾部都放不下时再从尾部
/// 右侧截断（保留版本号开头）。
fn fit_hud_line(state: &AppState, width: usize) -> Line<'static> {
    if width <= LEFT_PAD || state.hud_text.display_width() <= width - LEFT_PAD {
        return line_of(&state.hud_text, width);
    }
    let budget = width - LEFT_PAD;
    let tail = hud_status_text(
        &state.version,
        state.upgrade_available,
        state.telemetry.model_health,
    );
    let tail_width = tail.display_width();
    let mut spans: Vec<Span<'static>> = vec![Span::raw(" ".repeat(LEFT_PAD))];
    if budget <= tail_width {
        spans.extend(truncate_styled(&tail, budget));
        return Line::from(spans);
    }
    let head_cells = budget - tail_width - 1;
    if head_cells > 0 {
        spans.extend(truncate_styled(&state.hud_text, head_cells));
        spans.push(Span::styled(" ", theme::rich_style(theme::TEXT_MUTED)));
    }
    spans.extend(tail.to_spans());
    Line::from(spans)
}

fn progress_spans(cells: usize, used: u64, limit: u64, frame: u64) -> Vec<Span<'static>> {
    let columns = cells * 2 - 2;
    let filled = if used >= limit {
        columns
    } else if used == 0 {
        0
    } else {
        let scaled = u128::from(used) * columns as u128 + u128::from(limit / 2);
        (scaled / u128::from(limit)).clamp(1, columns as u128 - 1) as usize
    };
    let period = (columns + 16) as u64;
    let front = (frame % period) as usize;
    let mut spans = Vec::with_capacity(cells + 1);
    for cell in 0..cells {
        // 两端最外侧只保留中间两点，内侧上下两行连成胶囊轮廓。
        let mut dots = if cell == 0 {
            0x8e
        } else if cell == cells - 1 {
            0x71
        } else {
            0xc9
        };
        let mut glow = 0;
        for (side, middle) in [(0, 0x06), (1, 0x30)] {
            let column = cell * 2 + side;
            if column == 0 || column > columns {
                continue;
            }
            let x = column - 1;
            if x < filled {
                dots |= middle;
            }
            if filled == columns || x > front {
                continue;
            }
            let age = front - x;
            let light = match age {
                0 => 3,
                1..=2 => 2,
                3..=7 if (age + x * 3) % 5 < 2 => 1,
                _ => 0,
            };
            glow = glow.max(light);
            if light > 0 && age != 1 {
                let upper = (x * 7 + age + (frame / period % 5) as usize) % 5 < 2;
                dots |= middle & if upper { 0x12 } else { 0x24 };
            }
        }
        let rgb = if filled > 0 && cell * 2 <= filled {
            [
                (59, 191, 181),
                (90, 214, 198),
                (145, 242, 220),
                (222, 255, 239),
            ]
        } else {
            [
                (64, 85, 111),
                (81, 113, 152),
                (109, 161, 213),
                (165, 210, 255),
            ]
        };
        let (r, g, b) = rgb[glow];
        let ch = char::from_u32(0x2800 | dots).unwrap();
        spans.push(Span::styled(ch.to_string(), Color::Rgb(r, g, b)));
    }
    spans.push(Span::raw(" "));
    spans
}

/// 工作区名的样式：常色纯白，悬停淡黄色。渲染层靠它认出这一段。
fn workspace_color(hovered: bool) -> Color {
    theme::rich_style(if hovered {
        WORKSPACE_HOVER_COLOR
    } else {
        WORKSPACE_LINK_COLOR
    })
    .fg
    .unwrap_or(Color::Reset)
}

/// 悬停时把工作区段换色：只改那一段连续的前景，不重建整行。
///
/// 「连续」是必须的：版本号前的新版本 `↑` 与被悬停的工作区名同色，按颜色全改会把
/// 箭头也染一遍。
fn tint_workspace(mut line: Line<'static>, hovered: bool) -> Line<'static> {
    if !hovered {
        return line;
    }
    let link = workspace_color(false);
    let hover = workspace_color(true);
    let mut running = false;
    for span in line.spans.iter_mut() {
        if span.style.fg == Some(link) {
            span.style = span.style.fg(hover);
            running = true;
        } else if running {
            // 连续段到此结束：后面即使还有同色 span（升级箭头）也不动。
            break;
        }
    }
    line
}

/// 工作区名在本帧那一行里的矩形；这段整段被宽度截掉时为 `None`（那时点不到它）。
///
/// 按**实际画出来的**行量：工作区段独占一种前景色，截断之后剩几格就报几格，
/// 命中区与屏幕上的字永远对齐。
fn workspace_area(line: &Line<'static>, area: Rect, hovered: bool) -> Option<Rect> {
    let color = Some(workspace_color(hovered));
    let mut column = 0usize;
    let mut start = None;
    let mut end = 0usize;
    for span in &line.spans {
        let width = display_width(&span.content);
        if span.style.fg == color {
            start.get_or_insert(column);
            end = column + width;
        } else if start.is_some() {
            // 连续段结束了：后面即使还有同色段（升级箭头）也不属于工作区名。
            break;
        }
        column += width;
    }
    let (start, end) = (start?.max(LEFT_PAD), end.min(usize::from(area.width)));
    if end <= start {
        return None;
    }
    Some(Rect {
        x: area.x.saturating_add(start as u16),
        y: area.y,
        width: (end - start) as u16,
        height: 1,
    })
}

/// HUD 整行 → ratatui 行：左内边距 + 逐字符按显示宽度截断（带省略号）。
///
/// 纯函数，便于单测：给定任意 [`StyledText`] 与列宽都返回不超过该宽度的行。
pub fn line_of(text: &StyledText, width: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    if width == 0 {
        return Line::from(spans);
    }
    spans.push(Span::raw(" ".repeat(LEFT_PAD.min(width))));
    if width <= LEFT_PAD {
        return Line::from(spans);
    }
    spans.extend(truncate_styled(text, width - LEFT_PAD));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::fullscreen::status::indicators::{hud_line_text, HudSource};
    use crate::ui::fullscreen::terminal::theme;

    fn telemetry_line(width: usize) -> Line<'static> {
        line_of(&hud_line_text(&source()), width)
    }

    fn source() -> HudSource {
        HudSource {
            workspace: "D:/work".to_string(),
            input_tokens: 1_200,
            output_tokens: 300,
            cached_input_tokens: 600,
            context_limit: 128_000,
            tokens_per_second: 12.3,
            version: "v0.4.6".to_string(),
            upgrade_available: false,
            model_health: 0,
        }
    }

    fn line_text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.to_string())
            .collect()
    }

    #[test]
    fn capsule_keeps_its_outline_and_fill_during_every_pulse() {
        for cells in 6..=15 {
            let columns = cells * 2 - 2;
            for used in 0..=columns + 1 {
                for frame in 0..columns + 16 {
                    let bar = progress_spans(cells, used as u64, columns as u64, frame as u64);
                    assert_eq!(bar.len(), cells + 1);
                    assert_eq!(bar[cells].content, " ");
                    let mut count = 0;
                    for (i, span) in bar[..cells].iter().enumerate() {
                        assert_eq!(span.width(), 1);
                        let ch = span.content.chars().next().unwrap();
                        assert!(('⠀'..='⣿').contains(&ch));
                        let bits = ch as u8;
                        let outline = if i == 0 {
                            0x8e
                        } else if i == cells - 1 {
                            0x71
                        } else {
                            0xc9
                        };
                        assert_eq!(bits & outline, outline);
                        for mask in [0x06, 0x30] {
                            if outline & mask == 0 {
                                assert_eq!(bits & mask == mask, count < used);
                                count += 1;
                            }
                        }
                    }
                    assert_eq!(count, columns);
                }
            }
        }
        assert_eq!(
            progress_spans(15, u64::MAX, u64::MAX, 7),
            progress_spans(15, 100, 100, 0)
        );
    }

    #[test]
    fn stars_sweep_right_then_pause_and_repeat() {
        let render = |frame| progress_spans(15, 0, 100, frame);
        let rest = render(37);
        let text = |bar: &[Span<'_>]| bar.iter().map(|s| s.content.as_ref()).collect::<String>();
        assert_eq!(text(&rest), "⢎⣉⣉⣉⣉⣉⣉⣉⣉⣉⣉⣉⣉⣉⡱ ");
        assert_eq!(text(&progress_spans(15, 50, 100, 37)), "⢾⣿⣿⣿⣿⣿⣿⣏⣉⣉⣉⣉⣉⣉⡱ ");
        for frame in 0..28 {
            let bar = render(frame);
            let head = (frame as usize + 1) / 2;
            assert_eq!(bar[head].style.fg, Some(Color::Rgb(165, 210, 255)));
            assert_ne!(bar[head].content, rest[head].content);
            assert_eq!(bar[head + 1..], rest[head + 1..]);
        }
        assert_eq!(render(43), rest);
        assert_ne!(render(44), rest);
        assert_eq!(render(220), render(0));
    }

    #[test]
    fn context_progress_keeps_usage_and_workspace_at_every_width() {
        let mut state = AppState::new(
            "工作区".into(),
            "m".into(),
            crate::args::ApprovalMode::Manual,
        );
        for limit in [None, Some(0), Some(100)] {
            state.telemetry.context_window = limit;
            for used in [0u64, 1, 50, 99, 100, 150] {
                state.telemetry.input_tokens = used;
                state.refresh_hud();
                let base = line_of(&state.hud_text, 200).width();
                for (extra, added) in [(0, 0), (6, 0), (7, 7), (9, 9), (13, 13), (16, 16), (21, 16)]
                {
                    let width = base + extra;
                    let line = context_line(&state, width);
                    let added = if limit == Some(100) { added } else { 0 };
                    assert_eq!(line.width(), base + added);
                    assert!(line_text(&line).ends_with(&state.hud_text.plain()));
                    if added > 0 {
                        assert_eq!(
                            line.spans[1..=added],
                            progress_spans(added - 1, used, 100, state.hud_progress_frame)
                        );
                    }
                    let area = Rect::new(0, 2, width as u16, 1);
                    let region = workspace_area(&line, area, false).unwrap();
                    let text = line_text(&line);
                    assert_eq!(
                        display_width(text.split_once("工作区").unwrap().0),
                        region.x as usize
                    );
                    assert_eq!(region.width, 6);
                }
            }
        }
    }

    #[test]
    fn telemetry_line_carries_usage_rate_workspace_and_version() {
        let text = line_text(&telemetry_line(120));
        assert!(text.contains("1.2K/128K 1%"), "{text}");
        assert!(text.contains("t/s"), "{text}");
        assert!(text.contains("⁕ D:/work"), "{text}");
        assert!(!text.contains("工作区"), "工作区前缀已删：{text}");
        assert!(text.contains("D:/work ⁕ v0.4.6 ● 正常"), "{text}");
        // 只查版本号前的箭头：遥测段的 `↑1.2K` 是上行 token 标记，同字形但无关。
        assert!(
            !text.contains("⁕ ↑v0.4.6"),
            "无更新时版本号前不画箭头：{text}"
        );
        // 模型与各开关已移到欢迎 Logo 下的会话徽标，底部不再重复。
        assert!(!text.contains("THINKING"), "{text}");
        assert!(!text.contains("MCP"), "{text}");
        assert!(!text.contains('│'), "底栏用 ⁕ 分隔，不用竖线：{text}");
    }

    #[test]
    fn upgrade_arrow_shows_next_to_the_version() {
        let source = HudSource {
            workspace: "D:/work".to_string(),
            version: "v0.4.6".to_string(),
            upgrade_available: true,
            ..HudSource::default()
        };
        let text = line_text(&line_of(&hud_line_text(&source), 120));
        assert!(text.contains("D:/work ⁕ ↑v0.4.6 ● 正常"), "{text}");
    }

    #[test]
    fn hud_renders_three_model_health_states_from_telemetry() {
        for (health, badge, token, resolved) in [
            (0u8, "● 正常", theme::ACCENT_GREEN, Color::Green),
            (1, "● 偏移", theme::ACCENT_AMBER, Color::Yellow),
            (2, "● 降智", theme::ACCENT_RED, Color::Red),
        ] {
            let mut state = AppState::new(
                "工作区".into(),
                "m".into(),
                crate::args::ApprovalMode::Manual,
            );
            state.telemetry.model_health = health;
            state.refresh_hud();
            let line = context_line(&state, 120);
            let text = line_text(&line);
            let expected = format!("{} {badge}", state.version);
            assert!(text.ends_with(&expected), "检测状态 {health}：{text}");
            let span = line
                .spans
                .iter()
                .find(|span| span.content == badge)
                .unwrap_or_else(|| panic!("缺少检测状态段 {badge}：{text}"));
            assert_eq!(span.style.fg, theme::rich_style(token).fg);
            assert_eq!(span.style.fg, Some(resolved));
        }
    }

    #[test]
    fn hud_keeps_upgrade_arrow_before_version_with_health_badge() {
        let mut state = AppState::new(
            "工作区".into(),
            "m".into(),
            crate::args::ApprovalMode::Manual,
        );
        state.telemetry.model_health = 2;
        state.set_upgrade_available(true);
        let line = context_line(&state, 120);
        let text = line_text(&line);
        let expected = format!("⁕ ↑{} ● 降智", state.version);
        assert!(text.contains(&expected), "{text}");
        let arrow = line
            .spans
            .iter()
            .find(|span| span.content == "↑")
            .expect("缺少升级箭头");
        assert_eq!(
            arrow.style.fg,
            theme::rich_style(theme::ACCENT_PALE_AMBER).fg
        );
        let badge = line
            .spans
            .iter()
            .find(|span| span.content == "● 降智")
            .expect("缺少检测状态段");
        assert_eq!(badge.style.fg, theme::rich_style(theme::ACCENT_RED).fg);
    }

    #[test]
    fn narrow_hud_keeps_version_and_health_over_telemetry_and_workspace() {
        let mut state = AppState::new(
            "工作区".into(),
            "m".into(),
            crate::args::ApprovalMode::Manual,
        );
        state.telemetry.context_window = Some(128_000);
        state.telemetry.input_tokens = 1_200;
        state.telemetry.output_tokens = 300;
        state.telemetry.cached_input_tokens = 600;
        state.telemetry.model_health = 1;
        state.set_upgrade_available(true);
        state.refresh_hud();
        let version = state.version.clone();
        let tail = format!("↑{version} ● 偏移");
        let tail_width = display_width(&tail);
        let base = line_of(&state.hud_text, 200).width();
        assert!(base > tail_width + LEFT_PAD + 16, "{base} vs {tail_width}");

        // 整行放不下但能容下尾部：左侧遥测/工作区截断为 …，版本号（含箭头）与检测状态完整保留。
        for width in [
            tail_width + LEFT_PAD + 2,
            tail_width + LEFT_PAD + 1 + 6,
            base / 2,
            base - 1,
        ] {
            let line = context_line(&state, width);
            let text = line_text(&line);
            assert!(line.width() <= width, "宽度 {width} 超宽：{text:?}");
            assert!(text.starts_with(' '), "宽度 {width} 缺少左内边距：{text:?}");
            assert!(
                text.ends_with(&tail),
                "宽度 {width} 应优先保留版本与检测状态：{text:?}"
            );
            assert!(text.contains('…'), "宽度 {width} 左侧应截断：{text:?}");
            assert!(
                !text.chars().any(|ch| ('⠀'..='⣿').contains(&ch)),
                "宽度 {width} 不应插入进度条：{text:?}"
            );
            let arrow = line
                .spans
                .iter()
                .find(|span| span.content == "↑")
                .unwrap_or_else(|| panic!("宽度 {width} 丢了升级箭头：{text:?}"));
            assert_eq!(
                arrow.style.fg,
                theme::rich_style(theme::ACCENT_PALE_AMBER).fg
            );
            let badge = line
                .spans
                .iter()
                .find(|span| span.content == "● 偏移")
                .unwrap_or_else(|| panic!("宽度 {width} 丢了检测状态：{text:?}"));
            assert_eq!(
                badge.style.fg,
                theme::rich_style(theme::ACCENT_AMBER).fg
            );
        }

        // 再窄就只能在尾部预算内截断：任何宽度都不超宽、不 panic，且尽量保住版本号。
        for width in [
            0usize,
            1,
            2,
            LEFT_PAD + tail_width - 1,
            LEFT_PAD + tail_width,
            LEFT_PAD + tail_width + 1,
        ] {
            let line = context_line(&state, width);
            let text = line_text(&line);
            assert!(
                display_width(&text) <= width,
                "宽度 {width} 超宽：{text:?}"
            );
            if width > LEFT_PAD {
                assert!(text.starts_with(' '), "宽度 {width} 缺少左内边距：{text:?}");
            }
            if width >= LEFT_PAD + tail_width {
                assert!(
                    text.ends_with(&tail),
                    "宽度 {width} 容得下尾部时应完整保留：{text:?}"
                );
            }
            if width == LEFT_PAD + tail_width - 1 {
                assert!(text.contains(&version), "宽度 {width} 至少保留版本号：{text:?}");
                assert!(text.ends_with('…'), "宽度 {width} 应以省略号收尾：{text:?}");
            }
        }
    }

    #[test]
    fn line_starts_with_the_left_padding_and_never_exceeds_width() {
        for width in [8usize, 20, 40, 120, 200] {
            let line = telemetry_line(width);
            let text = line_text(&line);
            assert!(
                display_width(&text) <= width,
                "宽度 {width} 下超宽：{text:?}"
            );
            if width > LEFT_PAD {
                assert!(text.starts_with(' '), "缺少左内边距：{text:?}");
            }
        }
    }

    #[test]
    fn overlong_text_is_ellipsized() {
        let mut text = StyledText::new();
        text.push(&"a".repeat(60), theme::TEXT_PRIMARY);
        let line = line_of(&text, 20);
        let rendered = line_text(&line);
        assert_eq!(display_width(&rendered), 20);
        assert!(rendered.ends_with('…'), "{rendered:?}");
        // 空宽度只保留内边距，不 panic。
        assert!(line_text(&line_of(&text, 0)).is_empty());
    }

    #[test]
    fn styles_survive_the_truncation() {
        let mut text = StyledText::new();
        text.push("问题", theme::ACCENT_RED);
        text.push(" ", theme::TEXT_MUTED);
        text.push("ok", theme::ACCENT_GREEN);
        let line = line_of(&text, 40);
        let styles: Vec<String> = line
            .spans
            .iter()
            .map(|span| format!("{:?}", span.style))
            .collect();
        assert_eq!(line.spans.len(), 4, "内边距 + 三段样式：{styles:?}");
    }

    /// 工作区名的命中区按实际画出的那一行量：整行里只有它是纯白，悬停后变淡黄。
    #[test]
    fn workspace_area_covers_the_white_workspace_span() {
        let area = Rect::new(0, 20, 120, 1);
        let line = line_of(&hud_line_text(&source()), 120);
        let region = workspace_area(&line, area, false).expect("工作区名在屏上");
        assert_eq!(region.y, 20);
        assert_eq!(region.height, 1);
        // 命中区里画出来的正是那一段路径（左右各扣 1 个空格）。
        assert_eq!(u16::from(region.width), 7, "D:/work 共 7 列");
        let text = line_text(&line);
        let start = usize::from(region.x);
        let slice: String = text
            .chars()
            .skip(start)
            .take(usize::from(region.width))
            .collect();
        assert_eq!(slice, "D:/work");
    }

    #[test]
    fn hovered_workspace_area_follows_the_amber_span() {
        let area = Rect::new(0, 20, 120, 1);
        let normal = line_of(&hud_line_text(&source()), 120);
        let hovered = tint_workspace(normal.clone(), true);
        assert_eq!(
            workspace_area(&hovered, area, false),
            None,
            "换色后不再有纯白段"
        );
        let region = workspace_area(&hovered, area, true).expect("淡黄段仍可命中");
        assert_eq!(u16::from(region.width), 7);
    }

    /// 工作区段被窄窗口整段截掉时没有命中区（那时屏幕上点不到它）。
    #[test]
    fn workspace_area_is_absent_when_the_span_is_truncated_away() {
        let area = Rect::new(0, 20, 12, 1);
        let line = line_of(&hud_line_text(&source()), 12);
        assert_eq!(workspace_area(&line, area, false), None);
    }

    /// 有新版本时版本号前的 ↑ 是淡黄色：悬停换色不能连它一起改，命中区也不能扩到那里。
    #[test]
    fn upgrade_arrow_is_not_part_of_the_workspace_link() {
        let area = Rect::new(0, 20, 120, 1);
        let mut upgraded = source();
        upgraded.upgrade_available = true;
        let line = line_of(&hud_line_text(&upgraded), 120);
        let hovered = tint_workspace(line, true);
        let region = workspace_area(&hovered, area, true).expect("工作区名在屏上");
        assert_eq!(u16::from(region.width), 7, "只有 D:/work 这一段");
        let text = line_text(&hovered);
        let start = usize::from(region.x);
        let slice: String = text
            .chars()
            .skip(start)
            .take(usize::from(region.width))
            .collect();
        assert_eq!(slice, "D:/work");
    }
}
