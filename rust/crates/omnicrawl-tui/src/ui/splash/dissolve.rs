//! 启动画面加载完成后的像素消散动画。
//!
//! 把加载结束瞬间屏幕上的日志框、文本与滚动条快照为格子，再按 Bayer 抖动与
//! 确定性噪声逐格散射消失，只留下原色 Braille 薯片交给工作台首帧。

use std::io::Write;
use std::thread;
use std::time::{Duration, Instant};

use super::{
    char_width, display_line_style, display_lines, pad_to_width, progress_bar_slider_bounds,
    visible_display_lines, Layout, LogLevel, FG_BRIGHT_YELLOW, HOME, RESET, SHOW_CURSOR, SLIDER_BG,
    TRACK_BG,
};

/// 加载完成后，除薯片外的日志框、边框与滚动条像素消散的时长与帧间隔。
const DISSOLVE_DURATION: Duration = Duration::from_millis(450);
const DISSOLVE_FRAME_INTERVAL: Duration = Duration::from_millis(30);
/// 消散前沿的粒子化带宽（阈值进度差）：阈值落入 `[p - FADE, p)` 的格暂显为飞散光点。
const DISSOLVE_FADE: f64 = 0.15;
/// 消散前沿光点使用的单宽字形（按格位置确定性挑选）。
const DISSOLVE_GLYPHS: [&str; 5] = ["·", "⠂", "⠄", "⠈", "⡀"];
/// 消散阈值做抖动用的 Bayer 4×4 矩阵。
const DISSOLVE_BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];


/// 消散快照里的一个屏幕格（坐标 0 起始；宽字符的后续占位列不单独成项）。
#[derive(Debug, Clone)]
struct DissolveCell {
    col: usize,
    row: usize,
    width: usize,
    fg: &'static str,
    /// 该格开始消散的归一化进度阈值（0..=0.85）。
    threshold: f64,
    /// 消散前沿的瞬时粒子字形。
    glyph: &'static str,
}

/// 一个尚未收集为 [`DissolveCell`] 的快照格；`width == 0` 表示宽字符的占位列。
#[derive(Debug, Clone)]
struct SnapCell {
    symbol: String,
    width: usize,
    fg: &'static str,
    bg: &'static str,
}

/// 加载结束瞬间屏幕内容的格快照：按实际绘制顺序（边框 → 日志文本 → 滚动条）
/// 覆盖落格，保证与终端上看到的最后状态一致；Logo 区域永远不会被写进来。
struct SnapGrid {
    width: usize,
    height: usize,
    cells: Vec<Option<SnapCell>>,
}

impl SnapGrid {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            cells: vec![None; width * height],
        }
    }

    fn index(&self, col: usize, row: usize) -> Option<usize> {
        (col < self.width && row < self.height).then(|| row * self.width + col)
    }

    /// 清除会与新写入 (col..col+width, row) 冲突的旧字：宽字符的任一半被覆盖时整字清掉。
    fn clear_overlap(&mut self, col: usize, row: usize) {
        let Some(index) = self.index(col, row) else {
            return;
        };
        let Some(existing) = self.cells[index].clone() else {
            return;
        };
        if existing.width == 0 {
            // 自己是宽字符的右半：连同左半一起清掉。
            if col > 0 {
                if let Some(left) = self.index(col - 1, row) {
                    self.cells[left] = None;
                }
            }
        } else if existing.width > 1 {
            for offset in 1..existing.width {
                if let Some(next) = self.index(col + offset, row) {
                    self.cells[next] = None;
                }
            }
        }
        self.cells[index] = None;
    }

    fn put(&mut self, col: usize, row: usize, symbol: &str, width: usize, fg: &'static str, bg: &'static str) {
        for offset in 0..width.max(1) {
            self.clear_overlap(col + offset, row);
        }
        let Some(index) = self.index(col, row) else {
            return;
        };
        if width == 1 && symbol == " " && bg.is_empty() {
            return;
        }
        self.cells[index] = Some(SnapCell {
            symbol: symbol.to_string(),
            width,
            fg,
            bg,
        });
        if width > 1 {
            for offset in 1..width {
                if let Some(next) = self.index(col + offset, row) {
                    self.cells[next] = Some(SnapCell {
                        symbol: String::new(),
                        width: 0,
                        fg,
                        bg,
                    });
                }
            }
        }
    }

    fn put_text(&mut self, col: usize, row: usize, text: &str, fg: &'static str, bg: &'static str) {
        let mut cursor = col;
        for ch in text.chars() {
            let width = char_width(ch).max(1);
            let mut buf = [0u8; 4];
            self.put(cursor, row, ch.encode_utf8(&mut buf), width, fg, bg);
            cursor += width;
        }
    }
}

fn hash_unit(col: usize, row: usize) -> f64 {
    let mut x = (col as u64) << 32 | row as u64;
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    (x >> 11) as f64 / ((1u64 << 53) as f64)
}

/// 把加载结束时的日志框（边框、文本）与滚动条采集为可消散的屏幕格。
///
/// 坐标与 `draw_box_border` / `draw_box_content` / `draw_progress_bar` 完全一致
/// （含它们各自 1 起始与 0 起始坐标的历史写法），只收集实际可见的字形与带底色格，
/// Logo 区域（`layout.left..left+logo宽度`）不会进入快照。
fn snapshot_loading_cells(
    layout: &Layout,
    entries: &[(LogLevel, String)],
    bar_frame: u64,
) -> Vec<DissolveCell> {
    let right = layout.box_left + layout.inner_width + 1;
    let max_col = right.max(layout.bar_left + layout.bar_width);
    let box_bottom = layout.box_top + layout.box_inner_rows;
    let bar_row = layout.bar_row.saturating_sub(1);
    let max_row = box_bottom.max(bar_row);
    let mut grid = SnapGrid::new(max_col + 1, max_row + 1);

    // 边框：与 draw_box_border 同一组 0 起始坐标（上边 box_top、侧边 box_top+1..、
    // 下边 box_top+inner_rows 覆盖最后一行侧边）。
    grid.put(layout.box_left, layout.box_top, "╭", 1, FG_BRIGHT_YELLOW, "");
    for col in layout.box_left + 1..=layout.box_left + layout.inner_width {
        grid.put(col, layout.box_top, "─", 1, FG_BRIGHT_YELLOW, "");
    }
    grid.put(right, layout.box_top, "╮", 1, FG_BRIGHT_YELLOW, "");
    for row in 1..=layout.box_inner_rows {
        let y = layout.box_top + row;
        grid.put(layout.box_left, y, "│", 1, FG_BRIGHT_YELLOW, "");
        grid.put(right, y, "│", 1, FG_BRIGHT_YELLOW, "");
    }
    grid.put(layout.box_left, box_bottom, "╰", 1, FG_BRIGHT_YELLOW, "");
    for col in layout.box_left + 1..=layout.box_left + layout.inner_width {
        grid.put(col, box_bottom, "─", 1, FG_BRIGHT_YELLOW, "");
    }
    grid.put(right, box_bottom, "╯", 1, FG_BRIGHT_YELLOW, "");

    // 日志文本：与 draw_box_content 共用折行/尾窗口/样式算法，保证快照与屏幕一致。
    let display = display_lines(entries, layout.inner_width);
    for (row, line) in visible_display_lines(&display, layout.box_inner_rows).iter().enumerate() {
        let style = display_line_style(line);
        let padded = pad_to_width(line, layout.inner_width);
        // draw_box_content 使用 1 起始行 `box_top + 1 + row` → 0 起始 `box_top + row`。
        grid.put_text(layout.box_left + 1, layout.box_top + row, &padded, style, "");
    }

    // 滚动条：与 draw_progress_bar 同一行（它直接用 1 起始的 bar_row）与滑块区间。
    let (slider_start, slider_end) = progress_bar_slider_bounds(layout, bar_frame);
    for offset in 0..layout.bar_width {
        let bg = if offset >= slider_start && offset < slider_end {
            SLIDER_BG
        } else {
            TRACK_BG
        };
        grid.put(layout.bar_left + offset, bar_row, " ", 1, "", bg);
    }

    let min_col = layout.box_left.min(layout.bar_left);
    let span = (max_col.saturating_sub(min_col)).max(1) as f64;
    let mut cells = Vec::new();
    for row in 0..grid.height {
        for col in 0..grid.width {
            let Some(Some(cell)) = grid.cells.get(row * grid.width + col).cloned() else {
                continue;
            };
            if cell.width == 0 {
                continue;
            }
            // 只收集可见内容：空文本且无底色不参与消散。
            if cell.symbol.trim().is_empty() && cell.bg.is_empty() {
                continue;
            }
            let sweep = (col.saturating_sub(min_col)) as f64 / span;
            let bayer = (f64::from(DISSOLVE_BAYER[row % 4][col % 4]) + 0.5) / 16.0;
            let noise = hash_unit(col, row);
            let threshold = ((0.12 * sweep + 0.58 * bayer + 0.30 * noise) * 0.85).clamp(0.0, 0.85);
            let glyph_index = (hash_unit(col + 7, row + 3) * DISSOLVE_GLYPHS.len() as f64) as usize;
            cells.push(DissolveCell {
                col,
                row,
                width: cell.width,
                fg: cell.fg,
                threshold,
                glyph: DISSOLVE_GLYPHS[glyph_index.min(DISSOLVE_GLYPHS.len() - 1)],
            });
        }
    }
    cells
}

/// 消散状态：0 完整、1 前沿粒子、2 已消失。
fn dissolve_state(progress: f64, threshold: f64) -> u8 {
    if progress <= threshold {
        0
    } else if progress >= threshold + DISSOLVE_FADE {
        2
    } else {
        1
    }
}

/// 播放加载完成后的像素消散动画：除薯片外的日志框/文本/滚动条以 Bayer 抖动
/// 从左到右逐格消散，前沿短暂显示为飞散光点，播完只留原色薯片在原位。
pub(super) fn dissolve_loading_details(
    out: &mut impl Write,
    layout: &Layout,
    entries: &[(LogLevel, String)],
    bar_frame: u64,
) {
    let cells = snapshot_loading_cells(layout, entries, bar_frame);
    let steps = (DISSOLVE_DURATION.as_millis() / DISSOLVE_FRAME_INTERVAL.as_millis()).max(1) as u64;
    let mut states = vec![0u8; cells.len()];
    let start = Instant::now();
    for step in 1..=steps {
        let progress = step as f64 / steps as f64;
        let mut buffer = String::new();
        for (index, cell) in cells.iter().enumerate() {
            let next = dissolve_state(progress, cell.threshold);
            if next == states[index] {
                continue;
            }
            states[index] = next;
            buffer.push_str(&format!("\x1b[{};{}H", cell.row + 1, cell.col + 1));
            buffer.push_str(RESET);
            if next == 1 {
                let fg = if cell.fg.is_empty() {
                    FG_BRIGHT_YELLOW
                } else {
                    cell.fg
                };
                buffer.push_str(fg);
                buffer.push_str(cell.glyph);
                for _ in 1..cell.width {
                    buffer.push(' ');
                }
            } else {
                for _ in 0..cell.width {
                    buffer.push(' ');
                }
            }
            buffer.push_str(RESET);
        }
        if !buffer.is_empty() {
            let _ = out.write_all(buffer.as_bytes());
            let _ = out.flush();
        }
        let target = Duration::from_millis(
            DISSOLVE_FRAME_INTERVAL.as_millis() as u64 * step,
        );
        let elapsed = start.elapsed();
        if target > elapsed {
            thread::sleep(target - elapsed);
        }
    }
    // 收尾：清零属性与光标，保证后续备用屏幕接管时屏幕只剩薯片与干净光标状态。
    let _ = write!(out, "{RESET}{HOME}{SHOW_CURSOR}");
    let _ = out.flush();
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::splash::{Layout, LogLevel, FG_YELLOW};

    #[test]
    fn dissolve_snapshot_covers_border_text_and_scrollbar() {
        let layout = Layout::new(120, 40, 50, 14);
        let entries = vec![
            (LogLevel::Info, "加载配置".to_string()),
            (LogLevel::Warning, "MCP 连接失败".to_string()),
        ];
        let cells = snapshot_loading_cells(&layout, &entries, 10);
        assert!(
            cells
                .iter()
                .any(|cell| cell.col == layout.box_left && cell.row == layout.box_top),
            "日志框边框必须参与消散"
        );
        assert!(
            cells.iter().any(|cell| cell.fg == FG_YELLOW),
            "警告日志文本必须参与消散"
        );
        assert!(
            cells
                .iter()
                .any(|cell| cell.row == layout.bar_row - 1 && cell.fg.is_empty()),
            "底部滚动条必须参与消散"
        );
        assert!(
            cells.iter().all(|cell| cell.width >= 1),
            "宽字符的占位列不单独成项，避免重复消散"
        );
        assert!(
            cells.iter().any(|cell| cell.width == 2),
            "中文宽字符应整格参与消散"
        );
        assert!(
            cells
                .iter()
                .all(|cell| (0.0..=0.85).contains(&cell.threshold)),
            "消散阈值必须控制在 0.85 以内，保证清除半径收敛"
        );
        let distinct: std::collections::HashSet<u64> = cells
            .iter()
            .map(|cell| cell.threshold.to_bits())
            .collect();
        assert!(distinct.len() > 20, "阈值应由抖动/噪声分散，而非整屏同时消失");
        // 快照不落在薯片点阵本身：没有任何格子位于薯片的 50×14 包络内。
        let logo_width = 50usize;
        let logo_bottom = layout.top + 14;
        assert!(
            cells.iter().all(|cell| {
                cell.col < layout.left
                    || cell.col >= layout.left + logo_width
                    || cell.row < layout.top
                    || cell.row >= logo_bottom
            }),
            "薯片点阵区不应被消散快照覆盖"
        );
    }

    #[test]
    fn dissolve_state_moves_from_intact_to_fade_to_gone() {
        assert_eq!(dissolve_state(0.0, 0.2), 0);
        assert_eq!(dissolve_state(0.2, 0.2), 0, "未到阈值保持完整");
        assert_eq!(dissolve_state(0.21, 0.2), 1, "越过阈值先显示飞散光点");
        assert_eq!(dissolve_state(0.34, 0.2), 1, "前沿窗口内显示飞散光点");
        assert_eq!(dissolve_state(0.36, 0.2), 2, "前沿窗口之后彻底消失");
        assert_eq!(dissolve_state(1.0, 0.85), 2, "最后一帧全部清除");
        assert_eq!(dissolve_state(0.86, 0.85), 1, "最大阈值处仍会经过前沿帧");
    }
}
