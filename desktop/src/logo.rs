//! 欢迎页的块字 Logo：与 TUI 的 `welcome_logo.rs` 同一份字面量（`assets/ASCII.txt`
//! 前 8 行），行首缩进与行尾去空白都照抄，两边看到的才是同一个标志。
//!
//! 两个约束决定了这里怎么写：
//!
//! * **一行一个文本节点。** cpui 的多行文本行距是 `max(字号 * 1.5, 行高)`，块字会被拉开
//!   成 8 条互不相连的横杠；摆进 `gap(0)` 的列里，行距就等于行高，上下两行才接得上。
//! * **必须走等宽栈。** 界面字 HarmonyOS Sans SC 没有 `▒`（U+2592），缺字会落到雅黑，
//!   字宽一变 8×93 的网格就歪——原来那句「这里不用 ASCII 艺术字」说的就是这件事。
//!   方块字与空格同宽，整块才拼得起来（Cascadia Mono 与 Consolas 都是这个宽度）。

use cpui::{FontKind, Style, Ui};

/// Logo 用的等宽栈在 [`cpui::FontSet`] 里的下标。
///
/// `FontSet::add` 返回的就是栈在 `stacks` 里的位置，所以 [`crate::font_set`] 必须把这个
/// 栈**第一个**加进去：顺序一变，这里就指到别的字体上（`font_set` 里有断言兜着）。
pub const LOGO_FONT: FontKind = FontKind::Custom(0);

/// 块字字号。93 列 × 0.586em ≈ 54.5em：11px 时整块约 600px 宽、100px 高，
/// 1280 的窗口去掉侧栏还剩 1030px，两边都留得出空白。
pub const LOGO_SIZE: f32 = 11.0;

/// 8 行块字。行首缩进是字形定位（`i` 的点、`l` 的顶），行尾不保留填充空白。
const LOGO_LINES: [&str; 8] = [
    "                                      ███                                               ████",
    "                                     ▒▒▒                                               ▒▒███",
    "  ██████  █████████████   ████████   ████   ██████  ████████   ██████   █████ ███ █████ ▒███",
    " ███▒▒███▒▒███▒▒███▒▒███ ▒▒███▒▒███ ▒▒███  ███▒▒███▒▒███▒▒███ ▒▒▒▒▒███ ▒▒███ ▒███▒▒███  ▒███",
    "▒███ ▒███ ▒███ ▒███ ▒███  ▒███ ▒███  ▒███ ▒███ ▒▒▒  ▒███ ▒▒▒   ███████  ▒███ ▒███ ▒███  ▒███",
    "▒███ ▒███ ▒███ ▒███ ▒███  ▒███ ▒███  ▒███ ▒███  ███ ▒███      ███▒▒███  ▒▒███████████   ▒███",
    "▒▒██████  █████▒███ █████ ████ █████ █████▒▒██████  █████    ▒▒████████  ▒▒████▒████    █████",
    " ▒▒▒▒▒▒  ▒▒▒▒▒ ▒▒▒ ▒▒▒▒▒ ▒▒▒▒ ▒▒▒▒▒ ▒▒▒▒▒  ▒▒▒▒▒▒  ▒▒▒▒▒      ▒▒▒▒▒▒▒▒    ▒▒▒▒ ▒▒▒▒    ▒▒▒▒▒",
];

/// 画块字：8 行按行高紧挨着排，列宽取最长那行。
///
/// 横向居中交给调用方（欢迎页的父容器是 `items_center`），这里只管左对齐：
/// 行首缩进是字形的一部分，逐行居中会把它们吃掉。
pub fn draw(ui: &mut Ui<'_>, size: f32) {
    let theme = ui.theme();
    ui.container(Style::column().items_start().gap(0.0))
        .children(|ui| {
            for line in LOGO_LINES {
                ui.text(line)
                    .font(LOGO_FONT)
                    .text_size(size)
                    .text_color(theme.foreground);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`LOGO_SIZE`] 与行数、列宽一起决定整块的尺寸，改了要知道会变成多大。
    #[test]
    fn keeps_the_tui_grid() {
        assert_eq!(LOGO_LINES.len(), 8);
        assert_eq!(
            LOGO_LINES.iter().map(|line| line.chars().count()).max(),
            Some(93),
            "最宽的一行是第 7 行（93 列），整体宽度由它决定"
        );
        let lead = |index: usize| {
            let line = LOGO_LINES[index];
            line.chars().count() - line.trim_start_matches(' ').chars().count()
        };
        // `i` 的点在第 38 列，左对齐基线行只留 2 列：与 TUI 逐字一致，动了就对不上。
        assert_eq!(lead(0), 38);
        assert_eq!(lead(2), 2);
        for line in LOGO_LINES {
            assert_eq!(line, line.trim_end(), "行尾不得留填充空白：{line:?}");
            assert!(
                line.chars()
                    .all(|ch| matches!(ch, ' ' | '\u{2588}' | '\u{2592}')),
                "块字只用空格与两种字形，别的字宽会把网格挤歪：{line:?}"
            );
        }
    }
}
