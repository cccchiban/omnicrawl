//! 启动后空会话页在输入框上方显示的像素盲文点阵品牌 Logo（OmniCrawl）。
//!
//! 圆体字标有 72、48、36 列三种点阵尺寸。上沿取启动页薯片的亮金色，下沿收至琥珀色。
//!
//! 旧版来自 `assets/ASCII.txt` 的 93 列块字已移除；本模块提供静态字形、静态欢迎块
//! 与常量，启动转场由 `ui::startup_transition` 在渲染层把薯片点阵散开后聚合成这里
//! 的最终字形。

use std::cell::Cell;
use std::f64::consts::PI;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier};
use std::sync::OnceLock;

use crate::ui::fullscreen::terminal::theme::TEXT_MUTED;
use crate::ui::fullscreen::text::{StyleRuns, StyledText};
use crate::ui::splash;

/// 6 行 Braille 点阵字标（行尾空白已去除，行首空白保留用于点阵定位）。
///
/// 每行原始宽度不超过 72 列；[`welcome_logo_lines`] 会把各行右侧补齐到统一宽度
/// 72 列，保证按行居中时点阵不会左右错位。
pub(crate) const WELCOME_LOGO_LINES: [&str; 6] = [
    "                             ⣀⣶⣀                                    ⣾⣷",
    " ⣠⣴⣶⣶⣤⡀  ⣤⣤⣶⣶⣄⣤⣶⣶⣄  ⢠⣦⣤⣶⣶⣦⣄  ⠉⢿⠉  ⣠⣴⣶⣶⣤⡀ ⣠⣦⣤⣴⣶⣦ ⣠⣤⣶⣶⣦⣄  ⣠⣦       ⣴⡄ ⣿⣿",
    "⣼⣿⠋⠉⠉⠻⣿⣆ ⣿⣿⠋⠙⣿⣿⠋⠙⣿⣧ ⢸⣿⠟⠉⠉⠛⣿⣧ ⢠⣤⡄ ⣾⡿⠋⠉⠉⠛⠛ ⣿⣿⡟⠋⠉⠁ ⠻⢟⣉⣉⣙⣿⣷ ⣿⣿  ⢰⣶⡄  ⣿⡇ ⣿⣿",
    "⣿⣿    ⣿⣿ ⣿⣿  ⣿⣿  ⣿⣿ ⢸⣿    ⣿⣿ ⢸⣿⡇ ⣿⡇      ⣿⣿    ⢠⣾⡿⠿⠿⠿⣿⣿ ⣿⣿  ⢸⣿⡇  ⣿⡇ ⣿⣿",
    "⠻⣿⣦⣤⣤⣾⣿⠃ ⣿⣿  ⣿⣿  ⣿⣿ ⢸⣿    ⣿⣿ ⢸⣿⡇ ⠻⣿⣦⣤⣤⣶⣶ ⣿⣿    ⢸⣿⣦⣤⣤⣴⣿⣿ ⠹⣿⣦⣤⣾⣿⣧⣤⣼⣿⠇ ⢻⣿⣤⣀",
    " ⠈⠛⠛⠛⠋⠁  ⠙⠋  ⠙⠋  ⠙⠋ ⠘⠛    ⠙⠋ ⠘⠛⠃  ⠈⠛⠛⠛⠋⠁ ⠙⠛     ⠉⠛⠛⠛⠋⠙⠛  ⠉⠛⠛⠋⠉⠛⠛⠛⠁   ⠙⠛⠋",
];

const MEDIUM: [&str; 4] = [
    "  ⣀    ⢀⡀ ⣀    ⢀⡀  ⢴⣷⠄  ⣀     ⣀  ⢀⡀          ⢸⡇",
    "⣴⡟⠛⠻⣦ ⣿⡟⢻⣼⠛⢿⡆⢸⣿⠛⠛⢷⡄⢀⣅ ⣴⠟⠛⠻⠆⢸⣿⠟⠛⠁⠾⢟⣛⣿⡆⢸⡇ ⢠⡄ ⣿⡇⢸⡇",
    "⣿⡄ ⢀⣿ ⣿⡇⢸⣿ ⢸⡇⢸⣿  ⢸⡇⢸⣿ ⣿⡀ ⢀⡀⢸⡏  ⢠⣿⠛⠛⣻⡇⢸⣇ ⣸⣇ ⣿⡇⢸⡇",
    "⠈⠻⠿⠟⠋ ⠿⠇⠸⠿ ⠸⠇⠸⠿  ⠸⠇⠸⠿ ⠈⠻⠿⠟⠃⠸⠇  ⠈⠛⠿⠿⠻⠇⠈⠻⠿⠏⠙⠿⠿ ⠈⠻⠗",
];

const SMALL: [&str; 3] = [
    "⢀⣀⣀ ⢀⣀⡀⢀⣀ ⣀⣀⣀⡀⠰⡷ ⢀⣀⣀⢀⣀⣀⡀⣀⣀⣀ ⣀   ⢀⡀⣿",
    "⣿⠉⠉⣷⢸⡏⢹⡏⢹⡇⣿⠉⠉⣷⢠⣤⢸⡏⠉⠉⢸⡟⠁⢀⣭⠭⢽⡇⣿ ⣶ ⢸⡇⣿",
    "⠙⠶⠶⠋⠸⠇⠸⠇⠸⠇⠿  ⠿⠸⠿⠈⠳⠶⠟⠸⠇ ⠈⠷⠶⠾⠇⠙⠶⠟⠷⠞⠁⠻⠶",
];

#[derive(Clone, Copy)]
pub(crate) struct Wordmark {
    pub lines: &'static [&'static str],
    pub width: u16,
}

impl Wordmark {
    pub fn fitting(columns: u16) -> Self {
        let (width, lines): (_, &[_]) = match columns {
            72.. => (72, &WELCOME_LOGO_LINES),
            48.. => (48, &MEDIUM),
            36.. => (36, &SMALL),
            9.. => (9, &["OmniCrawl"]),
            2.. => (2, &["OC"]),
            _ => (1, &["O"]),
        };
        Self { lines, width }
    }

    pub fn top(self) -> usize {
        (WELCOME_LOGO_LINES.len() - self.lines.len()).div_ceil(2)
    }
}

/// 徽标里白色取值文本使用的 Rich 风格串（Logo 本身使用逐格琥珀色）。
pub const LOGO_STYLE: &str = "white";

/// 返回 6 行 Braille 点阵 Logo，每行补齐到统一宽度（72 列），行首定位空白原样保留。
pub fn welcome_logo_lines() -> Vec<String> {
    let width = welcome_logo_width();
    WELCOME_LOGO_LINES
        .iter()
        .map(|line| {
            let used = line.chars().count();
            if used < width {
                format!("{line}{}", " ".repeat(width - used))
            } else {
                line.to_string()
            }
        })
        .collect()
}

/// 点阵 Logo 的显示宽度（列）：最宽一行的字符数，所有行补齐到该宽度。
pub fn welcome_logo_width() -> usize {
    WELCOME_LOGO_LINES
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0)
}

impl Wordmark {
    pub fn color(self, col: usize, row: usize) -> (u8, u8, u8) {
        let u = (col as f64 + 0.5) / f64::from(self.width);
        let v = (row as f64 + 0.5) / self.lines.len() as f64;
        let glint = (2.0 * PI * (u * 1.8 + v * 0.18 - 0.32)).cos();
        let shade = if v < 0.34 && (u - 0.425).abs() < 0.035 {
            1.0
        } else {
            (1.13 - 1.19 * v + 0.15 * glint).clamp(0.045, 1.0)
        };
        let palette = splash::chip_palette();
        let index = (shade * palette.len().saturating_sub(1) as f64).round() as usize;
        palette.get(index).copied().unwrap_or((255, 197, 55))
    }

    pub fn styled_row(self, row: usize) -> StyledText {
        let mut runs = StyleRuns::new();
        for (col, ch) in self.lines[row].chars().enumerate() {
            if ch == ' ' {
                runs.push_char(ch, "");
            } else {
                let (r, g, b) = self.color(col, row);
                runs.push_char(ch, &format!("#{r:02x}{g:02x}{b:02x}"));
            }
        }
        let padding = usize::from(self.width) - self.lines[row].chars().count();
        runs.push_str(&" ".repeat(padding), "");
        runs.finish()
    }
}

/// 返回用于 TUI 展示的琥珀色 Braille 点阵 Logo 文本（逐格 24 位真彩）。
pub fn welcome_logo_text() -> StyledText {
    static CACHED: OnceLock<StyledText> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            let mark = Wordmark::fitting(u16::MAX);
            let lines: Vec<_> = (0..mark.lines.len()).map(|row| mark.styled_row(row)).collect();
            StyledText::join_lines(&lines, "\n")
        })
        .clone()
}

/// 空会话首屏的静态欢迎块：6 行 Braille 点阵字标 + 可选的会话徽标。
///
/// 字标从第一帧到结束始终是同一份最终字形；启动转场只在渲染层做薯片散开与
/// 点阵聚合遮罩，不替换字符、不重排。
#[derive(Debug, Clone)]
pub struct WelcomeLogo {
    subtitle: Option<StyledText>,
    text: StyledText,
    area: Cell<Option<Rect>>,
    light: Option<Light>,
}

#[derive(Debug, Clone, Copy)]
struct Light {
    origin: Position,
    started: Instant,
    frame: u32,
    ripple: bool,
}

const LIGHT_FRAME: Duration = Duration::from_millis(32);

/// 光斑点亮后的静置宽限：这段时间内停在最亮最大的第 0 帧，不开始逐帧衰减。
///
/// 没有它，衰减从点亮瞬间就开始：指针在字标上慢慢左右移动时，相邻两个 `Moved`
/// 的间隔常有几帧（约 100–200ms），光斑刚淡下去就被下一个事件拉回第 0 帧（最大最亮），
/// 隔一会又淡下去——看上去就是光斑时不时「突然扩大一点又缩回去」的抽搐。
/// 指针只要还在动（事件间隔落在宽限内）光斑就保持原样跟着走；停住不动之后才走完
/// 12 帧（波纹 22 帧）衰减熄灭。
const LIGHT_HOLD: Duration = Duration::from_millis(32 * 6);

impl Light {
    fn frames(self) -> u32 {
        if self.ripple { 22 } else { 12 }
    }

    fn strength(self, x: u16, y: u16) -> f64 {
        let t = f64::from(self.frame) / f64::from(self.frames());
        let dx = f64::from(x.abs_diff(self.origin.x));
        let dy = 2.0 * f64::from(y.abs_diff(self.origin.y));
        let distance = dx.hypot(dy);
        if self.ripple {
            let radius = 36.0 * t * (2.0 - t);
            falloff((distance - radius) / 6.0) * (1.0 - t * t)
        } else {
            falloff(distance / 10.0) * falloff(t)
        }
    }
}

fn falloff(t: f64) -> f64 {
    (1.0 - t * t).max(0.0).powi(2)
}

pub(crate) fn sweep(buffer: &mut Buffer, area: Rect, progress: f64) {
    let center = (f64::from(area.width) + 32.0) * progress - 16.0;
    brighten(buffer, area, |x, y| {
        let offset = f64::from(x - area.x) + 1.1 * f64::from(y - area.y) - center;
        0.76 * falloff(offset / 4.5) + 0.24 * falloff(offset / 10.0)
    });
}

fn brighten(buffer: &mut Buffer, area: Rect, strength: impl Fn(u16, u16) -> f64) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            let cell = &mut buffer[(x, y)];
            let Color::Rgb(r, g, b) = cell.fg else { continue };
            if cell.symbol() == " " || cell.modifier.contains(Modifier::REVERSED) {
                continue;
            }
            let t = strength(x, y);
            if t > 0.0 {
                let mix = |from: u8, to: f64| (f64::from(from) * (1.0 - t) + to * t).round() as u8;
                cell.set_fg(Color::Rgb(mix(r, 255.0), mix(g, 253.0), mix(b, 226.0)));
            }
        }
    }
}

impl Default for WelcomeLogo {
    fn default() -> Self {
        Self::new()
    }
}

impl WelcomeLogo {
    pub fn new() -> Self {
        Self {
            subtitle: None,
            text: welcome_logo_text(),
            area: Cell::new(None),
            light: None,
        }
    }

    pub(crate) fn illuminate(&mut self, origin: Position, ripple: bool, now: Instant) -> bool {
        if !self.area.get().is_some_and(|area| area.contains(origin)) {
            return false;
        }
        self.light = Some(Light { origin, started: now, frame: 0, ripple });
        true
    }

    pub(crate) fn next_frame_delay(&self, now: Instant) -> Option<Duration> {
        let light = self.light?;
        let due = light.started + LIGHT_HOLD + LIGHT_FRAME * (light.frame + 1);
        Some(due.saturating_duration_since(now))
    }

    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        let Some(light) = &mut self.light else { return false };
        let elapsed = now.saturating_duration_since(light.started);
        let frame = elapsed.saturating_sub(LIGHT_HOLD).as_millis() / LIGHT_FRAME.as_millis();
        if frame >= light.frames().into() || !self.area.get().is_some_and(|a| a.contains(light.origin)) {
            self.light = None;
            return true;
        }
        if frame == u128::from(light.frame) {
            return false;
        }
        light.frame = frame as u32;
        true
    }

    pub(crate) fn paint_light(&self, buffer: &mut Buffer, area: Option<Rect>) {
        self.area.set(area);
        if let (Some(area), Some(light)) = (area, self.light) {
            if area.contains(light.origin) {
                brighten(buffer, area, |x, y| light.strength(x, y));
            }
        }
    }

    /// 同步字标下方那行会话徽标；返回内容是否真的变了。
    pub fn set_subtitle(&mut self, subtitle: StyledText) -> bool {
        let subtitle = if subtitle.is_empty() {
            None
        } else {
            Some(subtitle)
        };
        if self.subtitle == subtitle {
            return false;
        }
        self.subtitle = subtitle;
        self.text = self.compose_static();
        true
    }

    /// 静态终态文本：字标 + 空行 + 徽标。
    fn compose_static(&self) -> StyledText {
        let mut text = welcome_logo_text();
        if let Some(subtitle) = self.subtitle.as_ref() {
            text.push("\n\n", "");
            text.append_text(subtitle);
        }
        text
    }

    /// 徽标原文；没有徽标时为 `None`。
    pub fn subtitle(&self) -> Option<&StyledText> {
        self.subtitle.as_ref()
    }

    /// 当前应展示的静态文本（字标 + 可选徽标）。
    pub fn text(&self) -> &StyledText {
        &self.text
    }
}

/// Logo 下方那行会话徽标：`模型 * THINKING 推理档 APPROVAL 审批模式 MCP 数量`。
///
/// 取值全部来自当前会话/配置（模型、推理强度、审批模式、已启用 MCP 数量），
/// 换配置后下一帧就跟上；标签用弱化灰、取值用白色粗体，与底部遥测的排版语言一致。
pub fn session_badge_text(
    model: &str,
    reasoning_effort: &str,
    approval_mode: &str,
    mcp_count: i64,
) -> StyledText {
    let value_style = format!("{LOGO_STYLE} bold");
    let mut text = StyledText::new();
    text.push(model.trim(), &value_style);
    text.push(" * ", TEXT_MUTED);
    text.push("THINKING ", TEXT_MUTED);
    let effort = reasoning_effort.trim().to_uppercase();
    text.push(if effort.is_empty() { "DEFAULT" } else { &effort }, &value_style);
    text.push(" APPROVAL ", TEXT_MUTED);
    text.push(&approval_code(approval_mode), &value_style);
    text.push(" MCP ", TEXT_MUTED);
    text.push(&mcp_count.max(0).to_string(), &value_style);
    text
}

/// 审批模式 → 徽标里的短码（`MAN` / `REV` / `AUTO`）。
///
/// 传入的既可能是配置里的英文模式名，也可能是界面上显示的中文文案。
fn approval_code(mode: &str) -> String {
    let raw = mode.trim();
    match raw.to_lowercase().as_str() {
        "manual" | "人工确认" => "MAN".to_string(),
        "review" | "模型审查" => "REV".to_string(),
        "auto" | "完全自动批准" => "AUTO".to_string(),
        _ => raw.to_uppercase(),
    }
}

/// 徽标里可点的一段跳到哪个一级设置项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeLink {
    /// 模型名与推理档 → 模型管理。
    ModelManagement,
    /// 审批模式 → 工具设置。
    Tools,
    /// MCP 数量 → MCP 设置。
    Mcp,
}

impl BadgeLink {
    /// 对应的一级项键（与 `settings::ROW_ORDER` 同源）。
    pub fn settings_key(self) -> &'static str {
        match self {
            Self::ModelManagement => "model_management",
            Self::Tools => "tools",
            Self::Mcp => "mcp",
        }
    }
}

/// 徽标里的一段可点区域：字符区间（左闭右开）+ 跳转目标。
///
/// 用字符下标而不是字节，动画帧与静态帧的字符布局一一对应，悬停描色对两者都成立。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadgeSegment {
    pub start: usize,
    pub end: usize,
    pub link: BadgeLink,
}

/// 徽标里可点段的个数（模型 / 推理档 / 审批模式 / MCP 数量）。
pub const BADGE_SEGMENT_COUNT: usize = 4;

/// 从徽标文本里取出可点段。
///
/// 段的位置由 [`session_badge_text`] 的装配顺序决定：
/// `[模型][ * ][THINKING ][档位][ APPROVAL ][模式][ MCP ][数量]`——只有第 0/3/5/7 段可点，
/// 分隔符与标签不参与命中。
pub fn badge_segments(text: &StyledText) -> Vec<BadgeSegment> {
    let mut segments = Vec::with_capacity(BADGE_SEGMENT_COUNT);
    let mut offset = 0usize;
    for (index, span) in text.spans().iter().enumerate() {
        let length = span.text.chars().count();
        let link = match index {
            0 | 3 => Some(BadgeLink::ModelManagement),
            5 => Some(BadgeLink::Tools),
            7 => Some(BadgeLink::Mcp),
            _ => None,
        };
        if let Some(link) = link {
            segments.push(BadgeSegment {
                start: offset,
                end: offset + length,
                link,
            });
        }
        offset += length;
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_light_fades_without_replacing_glyphs_or_selection() {
        let mut logo = WelcomeLogo::new();
        let now = Instant::now();
        let area = Rect::new(3, 5, 48, 4);
        let mut base = Buffer::empty(area);
        for cell in &mut base.content {
            cell.set_char('⣿').set_fg(Color::Rgb(238, 159, 42));
        }
        base[(9, 6)].modifier = Modifier::REVERSED;
        base[(11, 6)].set_char(' ');
        logo.paint_light(&mut base, Some(area));
        assert!(!logo.illuminate(Position::new(2, 6), true, now));
        assert_eq!(logo.next_frame_delay(now), None);
        for ripple in [false, true] {
            assert!(logo.illuminate(Position::new(10, 6), ripple, now));
            assert_eq!(logo.next_frame_delay(now), Some(LIGHT_HOLD + LIGHT_FRAME));
            assert!(!logo.tick(now));
            let mut first = base.clone();
            logo.paint_light(&mut first, Some(area));
            assert_eq!(first[(10, 6)].fg, Color::Rgb(255, 253, 226));
            assert_eq!(first[(10, 6)].symbol(), "⣿");
            for x in [9, 11, 24] {
                assert_eq!(first[(x, 6)], base[(x, 6)]);
            }
            // 静置宽限内停在最亮最大的第 0 帧：不衰减，画面与刚点亮时逐格一致。
            assert!(!logo.tick(now + LIGHT_HOLD + LIGHT_FRAME - Duration::from_millis(1)));
            let mut held = base.clone();
            logo.paint_light(&mut held, Some(area));
            assert_eq!(held, first);
            assert!(logo.tick(now + LIGHT_HOLD + LIGHT_FRAME * 5));
            let mut later = base.clone();
            logo.paint_light(&mut later, Some(area));
            assert_eq!(later[(24, 6)] != base[(24, 6)], ripple);
            assert_ne!(later[(10, 6)], first[(10, 6)]);
            assert!(logo.tick(now + Duration::from_secs(1)));
            assert_eq!(logo.next_frame_delay(now), None);
            assert!(!logo.tick(now + Duration::from_secs(2)));
            let mut settled = base.clone();
            logo.paint_light(&mut settled, Some(area));
            assert_eq!(settled, base);
        }
    }

    #[test]
    fn pointer_light_holds_its_size_while_the_pointer_keeps_moving() {
        // 指针在字标上慢慢左右移动：相邻两次 Moved 间隔几帧（这里 96ms，超过一帧 32ms）。
        // 修复前每个 Moved 都把光斑拉回第 0 帧、间隔里又衰减，亮度/范围忽大忽小（抽搐）；
        // 修复后在静置宽限内始终是最亮最大的第 0 帧，停下才开始 12 帧熄灭。
        let mut logo = WelcomeLogo::new();
        let now = Instant::now();
        let area = Rect::new(3, 5, 48, 4);
        let mut base = Buffer::empty(area);
        for cell in &mut base.content {
            cell.set_char('⣿').set_fg(Color::Rgb(238, 159, 42));
        }
        logo.paint_light(&mut base, Some(area));
        assert!(logo.illuminate(Position::new(10, 6), false, now));
        let mut first = base.clone();
        logo.paint_light(&mut first, Some(area));
        for step in 1..=8u64 {
            let at = now + Duration::from_millis(step * 96);
            // 上一段静置还没走完衰减，指针已经挪到下一格：不应看到变暗变小的中间帧。
            assert!(!logo.tick(at));
            assert!(logo.illuminate(Position::new(10 + step as u16, 6), false, at));
            assert_eq!(logo.next_frame_delay(at), Some(LIGHT_HOLD + LIGHT_FRAME));
            let mut moved = base.clone();
            logo.paint_light(&mut moved, Some(area));
            // 新落点最亮，且与刚点亮时同样宽（不是缩小后的样子）。
            assert_eq!(moved[(10 + step as u16, 6)].fg, Color::Rgb(255, 253, 226));
            assert_eq!(moved[(10 + step as u16, 6)].symbol(), "⣿");
        }
        // 停住不动：静置宽限过后才开始衰减，12 帧后熄灭。
        let stop = now + Duration::from_millis(8 * 96);
        assert!(!logo.tick(stop + LIGHT_HOLD));
        assert!(logo.tick(stop + LIGHT_HOLD + LIGHT_FRAME));
        assert!(logo.tick(stop + LIGHT_HOLD + LIGHT_FRAME * 12));
        assert_eq!(logo.next_frame_delay(stop), None);
    }

    #[test]
    fn lines_are_braille_dot_matrix_with_uniform_padded_width() {
        let lines = welcome_logo_lines();
        assert_eq!(lines.len(), 6, "6 行 Braille 点阵字标");
        assert_eq!(welcome_logo_width(), 72);
        for line in &lines {
            assert_eq!(line.chars().count(), 72, "各行补齐到统一宽度保证居中不错位");
            assert!(
                line.chars().all(|ch| ch == ' ' || ('\u{2800}'..='\u{28FF}').contains(&ch)),
                "只由空格与 Braille 点阵组成：{line:?}"
            );
            assert!(
                line.chars().any(|ch| ('\u{2801}'..='\u{28FF}').contains(&ch)),
                "每行都有实心点阵：{line:?}"
            );
        }
        assert!(lines[0].contains("⣀⣶⣀"), "i 顶部保留星芒");
        assert!(lines[5].starts_with(' '), "末行保留行首定位空白");
    }

    #[test]
    fn logo_text_uses_chip_amber_palette() {
        let text = welcome_logo_text();
        assert_eq!(text.plain(), welcome_logo_lines().join("\n"));
        let palette = splash::chip_palette();
        assert!(palette.len() > 100, "薯片色阶应包含完整的琥珀渐变");
        let (min_r, max_r) = (palette[0].0, palette[palette.len() - 1].0);
        assert_eq!((min_r, max_r), (196, 255));
        let styles = text.char_styles();
        let plain = text.plain();
        let mut colored = 0usize;
        let mut distinct = std::collections::HashSet::new();
        for (ch, style) in plain.chars().zip(styles) {
            if ch == ' ' || ch == '\n' {
                continue;
            }
            assert!(style.starts_with('#') && style.len() == 7, "每格使用 24 位真彩：{style}");
            let color = crate::ui::fullscreen::terminal::theme::parse_color(&style).expect("合法色值");
            let ratatui::style::Color::Rgb(r, g, b) = color else {
                panic!("点阵颜色应为真彩：{color:?}");
            };
            assert!(
                (196..=255).contains(&r) && (120..=236).contains(&g) && (18..=120).contains(&b),
                "颜色必须落在薯片琥珀色阶范围内：{:?}", (r, g, b)
            );
            colored += 1;
            distinct.insert(style);
        }
        assert!(colored > 200, "Braille 点阵实心格数量：{colored}");
        assert!(distinct.len() > 20, "应有明显的琥珀明暗渐变：{}", distinct.len());
    }

    #[test]
    fn badge_packs_model_and_live_flags() {
        let badge = session_badge_text("deepseek-4.1-flash", "high", "review", 1);
        assert_eq!(
            badge.plain(),
            "deepseek-4.1-flash * THINKING HIGH APPROVAL REV MCP 1"
        );
        // 标签弱化、取值白色粗体：与底部遥测的排版语言一致。
        assert_eq!(badge.spans()[1].style, TEXT_MUTED, "分隔符与标签用弱化灰");
        assert_eq!(
            badge.spans().last().map(|span| span.style.as_str()),
            Some(format!("{LOGO_STYLE} bold").as_str()),
            "MCP 数量是白色粗体"
        );
    }

    #[test]
    fn badge_maps_every_approval_mode() {
        let badge = |mode: &str| session_badge_text("m", "low", mode, 0).plain();
        assert!(badge("manual").contains("APPROVAL MAN"));
        assert!(badge("review").contains("APPROVAL REV"));
        assert!(badge("auto").contains("APPROVAL AUTO"));
        assert!(badge("人工确认").contains("APPROVAL MAN"));
        assert!(badge("完全自动批准").contains("APPROVAL AUTO"));
        assert!(badge("-1").contains("MCP 0"), "负数按 0 显示");
    }

    #[test]
    fn badge_preserves_links_when_effort_is_unset() {
        let badge = session_badge_text("m", " ", "manual", 0);
        assert_eq!(badge.plain(), "m * THINKING DEFAULT APPROVAL MAN MCP 0");
        let segments = badge_segments(&badge);
        assert_eq!(segments.len(), BADGE_SEGMENT_COUNT);
        assert_eq!(segments[3].link, BadgeLink::Mcp);
    }

    #[test]
    fn badge_segments_cover_only_the_four_values() {
        let text = session_badge_text("deepseek-4.1-flash", "high", "review", 1);
        let segments = badge_segments(&text);
        assert_eq!(segments.len(), BADGE_SEGMENT_COUNT);
        let pieces: Vec<String> = segments
            .iter()
            .map(|segment| {
                text.plain()
                    .chars()
                    .skip(segment.start)
                    .take(segment.end - segment.start)
                    .collect()
            })
            .collect();
        assert_eq!(
            pieces,
            vec![
                "deepseek-4.1-flash".to_string(),
                "HIGH".to_string(),
                "REV".to_string(),
                "1".to_string()
            ]
        );
        assert_eq!(
            segments[0].link,
            BadgeLink::ModelManagement,
            "模型名 → 模型管理"
        );
        assert_eq!(segments[1].link, BadgeLink::ModelManagement, "推理档 → 模型管理");
        assert_eq!(segments[2].link, BadgeLink::Tools, "审批模式 → 工具设置");
        assert_eq!(segments[3].link, BadgeLink::Mcp, "MCP 数量 → MCP 设置");
        assert_eq!(BadgeLink::Mcp.settings_key(), "mcp");
    }
}