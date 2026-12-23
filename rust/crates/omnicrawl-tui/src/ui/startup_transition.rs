//! 启动进入空会话时的一次性转场。
//!
//! 加载页完成、日志框与滚动条像素消散之后，终端里只留下与 `ui/splash.rs` 首帧同
//! 坐标、同配色的 Braille 薯片。随后转场在渲染层分四段推进：
//!
//! 1. **移中**：薯片从启动页原位平滑移动到屏幕中央；
//! 2. **散开**：薯片的 Braille 点阵拆成单点（每个 Braille 点是一颗粒子），向四周
//!    飞散成点云；
//! 3. **聚合**：散开的点云按错峰缓动收拢，聚合成会话页 6 行 Braille 点阵 `omnicrawl`
//!    字标，颜色从薯片原色过渡到同色系的琥珀渐变（与静态 Logo 逐格一致）；
//! 4. **淡入**：字标落定后依次柔和淡入会话徽标、输入框与底部遥测栏。
//!
//! 转场全部发生在渲染层（对正常最终帧做遮罩与粒子叠画），不改字形与布局，也不
//! 阻塞事件循环；任意按键/粘贴/鼠标操作可立即跳到最终静态帧。

use std::f64::consts::PI;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};

use crate::state::AppState;
use crate::ui;
use crate::ui::conversation;
use crate::ui::fullscreen::rendering::welcome_logo;
use crate::ui::splash;

/// 薯片从启动页原位平移到屏幕中央的时长。
pub(crate) const MOVE_DURATION: Duration = Duration::from_millis(620);
/// 点阵从屏幕中央散开的时长。
pub(crate) const DISPERSE_DURATION: Duration = Duration::from_millis(420);
/// 散开的点阵再聚合为会话页字标的时长。
pub(crate) const GATHER_DURATION: Duration = Duration::from_millis(760);
/// 散开开始时刻（等于移中结束）。
pub(crate) const DISPERSE_START: Duration = MOVE_DURATION;
/// 聚合开始时刻（等于散开结束）。
pub(crate) const GATHER_START: Duration = Duration::from_millis(1040);
/// 聚合完成时刻（等于字标淡入起点）。
pub(crate) const GATHER_END: Duration = Duration::from_millis(1800);
/// 字标完成后的三段柔和淡入（彼此首尾相接，依次出现）。
pub(crate) const BADGE_FADE_START: Duration = GATHER_END;
pub(crate) const BADGE_FADE_DURATION: Duration = Duration::from_millis(160);
pub(crate) const COMPOSER_FADE_START: Duration = Duration::from_millis(1960);
pub(crate) const COMPOSER_FADE_DURATION: Duration = Duration::from_millis(220);
pub(crate) const HUD_FADE_START: Duration = Duration::from_millis(2180);
pub(crate) const HUD_FADE_DURATION: Duration = Duration::from_millis(160);
pub(crate) const TRANSITION_TOTAL: Duration = Duration::from_millis(2340);

/// 转场帧间隔：事件循环按经过时间推进，不阻塞等待。
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// 窗口过小时直接跳过转场，避免把字标/输入框挤成不可读的残片。
pub(crate) const MIN_TRANSITION_WIDTH: u16 = 60;
pub(crate) const MIN_TRANSITION_HEIGHT: u16 = 19;

/// Braille 点阵的位映射：位 → (点内列, 点内行)。
const BRAILLE_DOT_BITS: [[u8; 4]; 2] = [
    [0x01, 0x02, 0x04, 0x40],
    [0x08, 0x10, 0x20, 0x80],
];

/// 一帧转场的全部时间量；只由已存储的经过时间换算，测试可确定性复现。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TransitionFrame {
    /// 薯片平移到屏幕中央的归一化进度（0→1，已缓动）。
    pub move_progress: f64,
    /// 点阵自中央散开的归一化进度（0→1，线性；每颗粒子另有错峰缓动）。
    pub disperse: f64,
    /// 点阵聚合成会话页字标的归一化进度（0→1，线性）。
    pub gather: f64,
    pub sheen: f64,
    /// 字标完成后依次淡入的三段进度。
    pub badge_alpha: f64,
    pub composer_alpha: f64,
    pub hud_alpha: f64,
}

/// 启动转场状态机；仅主 TUI 启动成功进入空会话时激活一次。
#[derive(Debug, Default)]
pub(crate) struct StartupTransition {
    active: bool,
    started_at: Option<Instant>,
    elapsed: Duration,
    revision: u64,
}

impl StartupTransition {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn start(&mut self, now: Instant, viewport: Rect) -> bool {
        if self.active || !self.elapsed.is_zero() || !can_animate(viewport) {
            return false;
        }
        self.active = true;
        self.started_at = Some(now);
        self.elapsed = Duration::ZERO;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// 推进到 `now`；只在经过时间变化（或刚好落定）时返回 `true`。
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        if !self.active {
            return false;
        }
        let elapsed = self.elapsed_at(now).min(TRANSITION_TOTAL);
        let changed = elapsed != self.elapsed || elapsed >= TRANSITION_TOTAL;
        self.elapsed = elapsed;
        if elapsed >= TRANSITION_TOTAL {
            self.active = false;
            self.started_at = None;
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
        changed
    }

    /// 取消转场并直接显示正常会话（恢复会话、打开设置、窗口过小等安全路径）。
    pub(crate) fn cancel(&mut self) -> bool {
        if !self.active {
            return false;
        }
        self.active = false;
        self.started_at = None;
        self.elapsed = TRANSITION_TOTAL;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    fn elapsed_at(&self, now: Instant) -> Duration {
        self.started_at.map_or(Duration::ZERO, |started| {
            now.saturating_duration_since(started)
        })
    }

    /// 到下一渲染帧还剩多久；转场结束后返回 `None`。
    pub(crate) fn next_frame_delay(&self, now: Instant) -> Option<Duration> {
        if !self.active {
            return None;
        }
        let elapsed = self.elapsed_at(now);
        if elapsed >= TRANSITION_TOTAL {
            return Some(Duration::ZERO);
        }
        let phase = (elapsed.as_nanos() % FRAME_INTERVAL.as_nanos()) as u64;
        let to_next =
            Duration::from_nanos((FRAME_INTERVAL.as_nanos() as u64).saturating_sub(phase));
        Some(to_next.min(TRANSITION_TOTAL.saturating_sub(elapsed)))
    }

    pub(crate) fn frame(&self) -> TransitionFrame {
        let elapsed = self.elapsed;
        let move_s = (elapsed.as_secs_f64() / MOVE_DURATION.as_secs_f64()).clamp(0.0, 1.0);
        let disperse = if elapsed <= DISPERSE_START {
            0.0
        } else {
            ((elapsed - DISPERSE_START).as_secs_f64() / DISPERSE_DURATION.as_secs_f64())
                .clamp(0.0, 1.0)
        };
        let gather = if elapsed <= GATHER_START {
            0.0
        } else {
            ((elapsed - GATHER_START).as_secs_f64() / GATHER_DURATION.as_secs_f64())
                .clamp(0.0, 1.0)
        };
        TransitionFrame {
            move_progress: smootherstep(move_s),
            disperse,
            gather,
            sheen: elapsed.saturating_sub(GATHER_END).as_secs_f64()
                / (TRANSITION_TOTAL - GATHER_END).as_secs_f64(),
            badge_alpha: stage_progress(elapsed, BADGE_FADE_START, BADGE_FADE_DURATION),
            composer_alpha: stage_progress(
                elapsed,
                COMPOSER_FADE_START,
                COMPOSER_FADE_DURATION,
            ),
            hud_alpha: stage_progress(elapsed, HUD_FADE_START, HUD_FADE_DURATION),
        }
    }
}

impl AppState {
    /// 仅在空会话首屏启动转场；有记录、正在跑回合、输入框已有内容时直接跳过。
    pub fn start_startup_transition(&mut self, now: Instant, viewport: Rect) -> bool {
        if !self.records.is_empty()
            || !self.composer.is_empty()
            || self.turn.is_running()
            || self.status.is_some()
            || !self.pending_inputs.is_empty()
        {
            return false;
        }
        self.startup_transition.start(now, viewport)
    }

    /// 主循环每帧调用；推进转场时钟，并在会话不再适合转场时立即取消。
    pub fn tick_startup_transition(&mut self, now: Instant) -> bool {
        if !self.startup_transition.is_active() {
            return false;
        }
        if !self.records.is_empty()
            || self.turn.is_running()
            || self.status.is_some()
        {
            return self.startup_transition.cancel();
        }
        self.startup_transition.tick(now)
    }

    /// 任意用户输入把转场直接跳到最终静态帧。
    pub fn skip_startup_transition(&mut self) -> bool {
        self.startup_transition.cancel()
    }

    /// 恢复会话/新会话/关闭欢迎块时取消转场，绝不遮住恢复出的内容。
    pub(crate) fn cancel_startup_transition(&mut self) -> bool {
        self.startup_transition.cancel()
    }

    pub fn startup_transition_active(&self) -> bool {
        self.startup_transition.is_active()
    }

    pub(crate) fn startup_transition_revision(&self) -> u64 {
        self.startup_transition.revision()
    }

    /// 渲染层读取当前帧；会话内容变化时绝不再套遮罩。
    pub(crate) fn startup_transition_frame(&self) -> Option<TransitionFrame> {
        if !self.startup_transition.is_active() || !self.records.is_empty() {
            return None;
        }
        Some(self.startup_transition.frame())
    }

    /// 窗口缩到无法安全展示转场时取消并回落到正常最终帧。
    pub fn on_viewport_changed(&mut self, area: Rect) {
        if self.startup_transition.is_active() && !can_animate(area) {
            self.startup_transition.cancel();
        }
    }
}

fn can_animate(viewport: Rect) -> bool {
    viewport.width >= MIN_TRANSITION_WIDTH && viewport.height >= MIN_TRANSITION_HEIGHT
}

fn stage_progress(elapsed: Duration, start: Duration, duration: Duration) -> f64 {
    if elapsed <= start {
        return 0.0;
    }
    if elapsed >= start + duration {
        return 1.0;
    }
    let progress = (elapsed - start).as_secs_f64() / duration.as_secs_f64();
    smootherstep(progress.clamp(0.0, 1.0))
}

/// Perlin 的 smootherstep：起点/终点一、二阶导数都为 0，用于加减速与柔和淡入。
fn smootherstep(value: f64) -> f64 {
    let x = value.clamp(0.0, 1.0);
    x * x * x * (x * (x * 6.0 - 15.0) + 10.0)
}

#[derive(Debug, Clone, Copy)]
struct ChipCell {
    col: u16,
    row: u16,
    glyph: char,
    rgb: (u8, u8, u8),
}

/// 解析 `ui/splash.rs` 的原色 Braille 薯片；空格透明，不绘制。
fn chip_cells() -> &'static [ChipCell] {
    static CELLS: OnceLock<Vec<ChipCell>> = OnceLock::new();
    CELLS.get_or_init(parse_chip_cells)
}

fn parse_chip_cells() -> Vec<ChipCell> {
    let mut cells = Vec::new();
    for (row, line) in splash::logo_render_lines().iter().enumerate() {
        let mut color = (255u8, 255u8, 255u8);
        let mut chars = line.chars().peekable();
        let mut col = 0u16;
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                let mut params = String::new();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        if next == 'm' {
                            apply_sgr(&params, &mut color);
                        }
                        break;
                    }
                    params.push(next);
                }
                continue;
            }
            if ch != ' ' {
                cells.push(ChipCell {
                    col,
                    row: row.min(u16::MAX as usize) as u16,
                    glyph: ch,
                    rgb: color,
                });
            }
            col = col.saturating_add(1);
        }
    }
    cells
}

fn apply_sgr(params: &str, color: &mut (u8, u8, u8)) {
    let parts: Vec<u8> = params
        .split(';')
        .filter_map(|part| part.parse::<u8>().ok())
        .collect();
    if parts.len() >= 5 && parts[0] == 38 && parts[1] == 2 {
        *color = (parts[2], parts[3], parts[4]);
    }
}

/// 薯片的格子尺寸（列, 行），由实际 Braille 单元格包络算出。
fn chip_dimensions() -> (u16, u16) {
    static DIMENSIONS: OnceLock<(u16, u16)> = OnceLock::new();
    *DIMENSIONS.get_or_init(|| {
        let cells = chip_cells();
        let cols = cells.iter().map(|cell| cell.col + 1).max().unwrap_or(0);
        let rows = cells.iter().map(|cell| cell.row + 1).max().unwrap_or(0);
        (cols, rows)
    })
}

/// 一颗粒子：薯片上的一个 Braille 点 → 会话页字标上的一个 Braille 点。
#[derive(Debug, Clone, Copy)]
struct Particle {
    src_x: f64,
    src_y: f64,
    src_rgb: (u8, u8, u8),
    dst_x: f64,
    dst_y: f64,
    dst_rgb: (u8, u8, u8),
    /// 散开位移（点阵坐标单位，水平 2 点/列、垂直 4 点/行）。
    scatter_dx: f64,
    scatter_dy: f64,
    /// 错峰参数（0..0.5）：散开/聚合时稍晚出发。
    delay: f64,
    /// 聚合轨迹的弧线摆幅（点阵单位）。
    wobble: f64,
}

/// 遍历一个 Braille 字形里的每个实心点，回调点内列/行偏移（0..2, 0..4）。
fn for_each_braille_dot(ch: char, mut visit: impl FnMut(usize, usize)) {
    let code = ch as u32;
    if !(0x2801..=0x28FF).contains(&code) {
        return;
    }
    let mask = code - 0x2800;
    for (dx, column_bits) in BRAILLE_DOT_BITS.iter().enumerate() {
        for (dy, bit) in column_bits.iter().enumerate() {
            if mask & u32::from(*bit) != 0 {
                visit(dx, dy);
            }
        }
    }
}

/// 字标点阵的相对点坐标与颜色：遍历点阵字标里的每个 Braille 实心点。
fn wordmark_dots(mark: welcome_logo::Wordmark) -> Vec<(f64, f64, (u8, u8, u8))> {
    let mut dots = Vec::new();
    for (row, line) in mark.lines.iter().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            let rgb = mark.color(col, row);
            for_each_braille_dot(ch, |dx, dy| {
                dots.push((
                    col as f64 * 2.0 + dx as f64,
                    row as f64 * 4.0 + dy as f64,
                    rgb,
                ));
            });
        }
    }
    dots
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn hash01(seed: u64) -> f64 {
    (splitmix64(seed) >> 11) as f64 / ((1u64 << 53) as f64)
}

/// 生成薯片点到字标点的粒子表；源点少于目标点时由源点循环复用补齐，
/// 保证字标上的每一个点都有粒子落位。
fn particles(width: u16) -> &'static [Particle] {
    static LARGE: OnceLock<Vec<Particle>> = OnceLock::new();
    static MEDIUM: OnceLock<Vec<Particle>> = OnceLock::new();
    let mark = welcome_logo::Wordmark::fitting(width);
    let cache = if mark.width == 72 { &LARGE } else { &MEDIUM };
    cache.get_or_init(|| {
        let (chip_cols, chip_rows) = chip_dimensions();
        let center_x = f64::from(chip_cols) * 2.0 / 2.0;
        let center_y = f64::from(chip_rows) * 4.0 / 2.0;
        let mut sources: Vec<(f64, f64, (u8, u8, u8))> = Vec::new();
        for cell in chip_cells() {
            for_each_braille_dot(cell.glyph, |dx, dy| {
                sources.push((
                    f64::from(cell.col) * 2.0 + dx as f64,
                    f64::from(cell.row) * 4.0 + dy as f64,
                    cell.rgb,
                ));
            });
        }
        let targets = wordmark_dots(mark);
        if sources.is_empty() || targets.is_empty() {
            return Vec::new();
        }
        let count = sources.len().max(targets.len());
        let mut result = Vec::with_capacity(count);
        for index in 0..count {
            let (src_x, src_y, src_rgb) = sources[index % sources.len()];
            let (dst_x, dst_y, dst_rgb) = targets[index % targets.len()];
            let base_seed = splitmix64(index as u64);
            // 以薯片中心向外的方向为主，叠加随机偏角，形成向四周炸开的点云。
            let outward = (src_y - center_y).atan2(src_x - center_x);
            let jitter = (hash01(base_seed ^ 0x11) - 0.5) * 2.4;
            let angle = if (src_x - center_x).hypot(src_y - center_y) < 2.0 {
                hash01(base_seed ^ 0x22) * 2.0 * PI
            } else {
                outward + jitter
            };
            let radius = 9.0 + hash01(base_seed ^ 0x33) * 36.0;
            let delay = 0.34 * hash01(base_seed ^ 0x44) + 0.10 * (dst_x / (2.0 * f64::from(mark.width))).min(1.0);
            let wobble = (hash01(base_seed ^ 0x55) - 0.5) * 14.0;
            result.push(Particle {
                src_x,
                src_y,
                src_rgb,
                dst_x,
                dst_y,
                dst_rgb,
                scatter_dx: angle.cos() * radius,
                scatter_dy: angle.sin() * radius,
                delay,
                wobble,
            });
        }
        result
    })
}

fn hide_cell(buffer: &mut Buffer, x: u16, y: u16, bounds: Rect) {
    let cell = &buffer[(x, y)];
    if cell.diff_option == CellDiffOption::Skip {
        return;
    }
    let width = unicode_width::UnicodeWidthStr::width(cell.symbol()).max(1) as u16;
    buffer[(x, y)].reset();
    for dx in 1..width {
        let next_x = x.saturating_add(dx);
        if next_x >= bounds.x.saturating_add(bounds.width) {
            break;
        }
        buffer[(next_x, y)].reset();
    }
}

fn clear_area(buffer: &mut Buffer, area: Rect) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            hide_cell(buffer, x, y, area);
        }
    }
}

fn copy_region(buffer: &mut Buffer, snapshot: &Buffer, region: Rect) {
    for y in region.y..region.bottom() {
        for x in region.x..region.right() {
            buffer[(x, y)] = snapshot[(x, y)].clone();
        }
    }
}

// 横线和文字从中心连续展开，边缘先变暗，避免单行控件出现棋盘状断点。
fn restore_fade(buffer: &mut Buffer, snapshot: &Buffer, region: Rect, progress: f64) {
    if progress <= 0.0 || region.width == 0 || region.height == 0 {
        return;
    }
    if progress >= 1.0 {
        copy_region(buffer, snapshot, region);
        return;
    }
    let radius = f64::from(region.width) / 2.0;
    let edge = progress * (radius + 6.0);
    for y in region.y..region.bottom() {
        for x in region.x..region.right() {
            let depth = edge - (f64::from(x - region.x) + 0.5 - radius).abs();
            if depth > 0.0 {
                buffer[(x, y)] = snapshot[(x, y)].clone();
                if depth < 6.0 {
                    buffer[(x, y)].modifier.insert(Modifier::DIM);
                }
            }
        }
    }
}

fn draw_chip(buffer: &mut Buffer, area: Rect, origin_x: i32, origin_y: i32) {
    for cell in chip_cells() {
        let x = origin_x + i32::from(cell.col);
        let y = origin_y + i32::from(cell.row);
        if x < i32::from(area.x)
            || y < i32::from(area.y)
            || x >= i32::from(area.right())
            || y >= i32::from(area.bottom())
        {
            continue;
        }
        let slot = &mut buffer[(x as u16, y as u16)];
        slot.reset();
        slot.set_char(cell.glyph);
        slot.set_fg(Color::Rgb(cell.rgb.0, cell.rgb.1, cell.rgb.2));
    }
}

#[derive(Debug, Clone, Copy)]
struct AccCell {
    bits: u8,
    rgb: (u8, u8, u8),
    weight: f64,
    set: bool,
}

impl Default for AccCell {
    fn default() -> Self {
        Self {
            bits: 0,
            rgb: (255, 255, 255),
            weight: -1.0,
            set: false,
        }
    }
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    if t <= 0.0 {
        return a;
    }
    if t >= 1.0 {
        return b;
    }
    let mix = |from: u8, to: u8| -> u8 {
        (f64::from(from) + (f64::from(to) - f64::from(from)) * t).round() as u8
    };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// 把每颗粒子按点阵坐标落到最近的 Braille 点上，同格的多颗点按位或合成一个
/// Braille 字形；同格混色时取聚合进度最靠前（最接近落位）的那颗粒子的颜色。
#[allow(clippy::too_many_arguments)]
fn draw_particles(
    buffer: &mut Buffer,
    area: Rect,
    wordmark: Rect,
    center_x: i32,
    center_y: i32,
    disperse: f64,
    gather: f64,
) {
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    let mut cells = vec![AccCell::default(); width * height];
    let src_origin_x = f64::from(center_x) * 2.0;
    let src_origin_y = f64::from(center_y) * 4.0;
    let dst_origin_x = f64::from(wordmark.x) * 2.0;
    let dst_origin_y = f64::from(wordmark.y) * 4.0;
    for particle in particles(wordmark.width) {
        let delay = particle.delay;
        // 散开：按粒子错峰缓动，从薯片原位推向飞散点。
        let disperse_local =
            ((disperse - delay * 0.35) / (1.0 - delay * 0.35)).clamp(0.0, 1.0);
        let disperse_ease = smootherstep(disperse_local);
        let mut px = src_origin_x + particle.src_x + particle.scatter_dx * disperse_ease;
        let mut py = src_origin_y + particle.src_y + particle.scatter_dy * disperse_ease;
        let mut rgb = particle.src_rgb;
        let mut weight = disperse_ease * 0.5;
        if gather > 0.0 {
            // 聚合：从当前飞散位置沿带弧度的轨迹收拢到字标点阵。
            let gather_local = ((gather - delay) / (1.0 - delay)).clamp(0.0, 1.0);
            let gather_ease = smootherstep(gather_local);
            let length = (particle.scatter_dx.powi(2) + particle.scatter_dy.powi(2))
                .sqrt()
                .max(1.0);
            let normal_x = -particle.scatter_dy / length;
            let normal_y = particle.scatter_dx / length;
            let wobble = (PI * gather_local).sin() * particle.wobble;
            let target_x = dst_origin_x + particle.dst_x;
            let target_y = dst_origin_y + particle.dst_y;
            px = px + (target_x - px) * gather_ease + normal_x * wobble;
            py = py + (target_y - py) * gather_ease + normal_y * wobble;
            rgb = lerp_rgb(particle.src_rgb, particle.dst_rgb, gather_ease);
            weight = 1.0 + gather_local;
        }
        let x = px.round() as i32;
        let y = py.round() as i32;
        let cell_x = x.div_euclid(2);
        let cell_y = y.div_euclid(4);
        if cell_x < i32::from(area.x)
            || cell_y < i32::from(area.y)
            || cell_x >= i32::from(area.right())
            || cell_y >= i32::from(area.bottom())
        {
            continue;
        }
        let dx = x.rem_euclid(2) as usize;
        let dy = y.rem_euclid(4) as usize;
        let bit = BRAILLE_DOT_BITS[dx][dy];
        let index = (cell_y - i32::from(area.y)) as usize * width
            + (cell_x - i32::from(area.x)) as usize;
        let slot = &mut cells[index];
        slot.bits |= bit;
        if weight >= slot.weight {
            slot.weight = weight;
            slot.rgb = rgb;
            slot.set = true;
        }
    }
    for (index, cell) in cells.iter().enumerate() {
        if !cell.set || cell.bits == 0 {
            continue;
        }
        let Some(glyph) = char::from_u32(0x2800 + u32::from(cell.bits)) else {
            continue;
        };
        let x = area.x + (index % width) as u16;
        let y = area.y + (index / width) as u16;
        let slot = &mut buffer[(x, y)];
        slot.reset();
        slot.set_char(glyph);
        slot.set_fg(Color::Rgb(cell.rgb.0, cell.rgb.1, cell.rgb.2));
    }
}

/// 薯片居中时左上角的屏幕原点。
fn chip_center(area: Rect) -> (i32, i32) {
    let (chip_cols, chip_rows) = chip_dimensions();
    (
        i32::from(area.x) + (i32::from(area.width.saturating_sub(chip_cols)) / 2),
        i32::from(area.y) + (i32::from(area.height.saturating_sub(chip_rows)) / 2),
    )
}

pub(crate) fn apply(
    buffer: &mut Buffer,
    area: Rect,
    regions: ui::UiAreas,
    state: &AppState,
    frame: TransitionFrame,
) {
    let geometry = conversation::welcome_screen_geometry(state, regions.conversation);
    let Some(wordmark) = geometry.wordmark else {
        return;
    };
    let snapshot = buffer.clone();
    clear_area(buffer, area);

    if frame.gather >= 1.0 {
        // 聚合完成：字标直接取最终帧的格子，与静态会话页逐格一致。
        copy_region(buffer, &snapshot, wordmark);
        welcome_logo::sweep(buffer, wordmark, frame.sheen);
    } else if frame.disperse <= 0.0 {
        // 移中阶段：整块 Braille 薯片保持原样，从启动页原位平移到屏幕中央。
        let origin = splash::logo_geometry(area.width, area.height);
        let (center_x, center_y) = chip_center(area);
        let start_x = i32::from(area.x) + origin.left as i32;
        let start_y = i32::from(area.y) + origin.top as i32;
        let progress = frame.move_progress.clamp(0.0, 1.0);
        let chip_x = start_x + ((center_x - start_x) as f64 * progress).round() as i32;
        let chip_y = start_y + ((center_y - start_y) as f64 * progress).round() as i32;
        draw_chip(buffer, area, chip_x, chip_y);
    } else {
        // 散开 + 聚合阶段：薯片拆成点阵粒子，向四周散开后聚合成字标。
        let (center_x, center_y) = chip_center(area);
        draw_particles(
            buffer,
            area,
            wordmark,
            center_x,
            center_y,
            frame.disperse,
            frame.gather,
        );
    }

    if let Some(rect) = geometry.badge {
        restore_fade(buffer, &snapshot, rect, frame.badge_alpha);
    }
    restore_fade(buffer, &snapshot, regions.panel, frame.composer_alpha);
    restore_fade(buffer, &snapshot, regions.composer_box, frame.composer_alpha);
    restore_fade(buffer, &snapshot, regions.hud, frame.hud_alpha);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use crate::args::ApprovalMode;
    use crate::ui::fullscreen::rendering::welcome_logo::session_badge_text;

    fn empty_state() -> AppState {
        let mut state = AppState::new(
            "demo".to_string(),
            "gpt-test".to_string(),
            ApprovalMode::Manual,
        );
        let badge = session_badge_text(&state.model, "medium", state.approval.label(), 0);
        if state.logo.set_subtitle(badge) {
            state.touch_welcome();
        }
        state
    }

    fn render(state: &AppState, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, state, None))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn is_braille(ch: char) -> bool {
        ('\u{2800}'..='\u{28FF}').contains(&ch)
    }

    fn is_occupied(cell: &ratatui::buffer::Cell) -> bool {
        cell.symbol() != " " || cell.fg != Color::Reset || cell.bg != Color::Reset
    }

    fn occupied_count(buffer: &Buffer, width: u16, height: u16) -> usize {
        (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .filter(|&(x, y)| is_occupied(&buffer[(x, y)]))
            .count()
    }

    fn chip_bounds(buffer: &Buffer, width: u16, height: u16) -> Option<(u16, u16, u16, u16)> {
        let mut bounds: Option<(u16, u16, u16, u16)> = None;
        for y in 0..height {
            for x in 0..width {
                if buffer[(x, y)].symbol().chars().next().is_some_and(is_braille) {
                    bounds = Some(match bounds {
                        None => (x, y, x, y),
                        Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                    });
                }
            }
        }
        bounds
    }

    #[test]
    fn first_frame_keeps_only_the_splash_braille_chip_at_original_position() {
        let (width, height) = (120, 32);
        let mut state = empty_state();
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        assert!(state.start_startup_transition(start, viewport));
        state.tick_startup_transition(start);

        let buffer = render(&state, width, height);
        let geometry = splash::logo_geometry(width, height);
        let cells = chip_cells();
        assert_eq!(
            occupied_count(&buffer, width, height),
            cells.len(),
            "首帧只应留下原色薯片，不能有字标/边框/HUD"
        );
        for cell in cells {
            let x = geometry.left as u16 + cell.col;
            let y = geometry.top as u16 + cell.row;
            let slot = &buffer[(x, y)];
            assert_eq!(slot.symbol(), cell.glyph.to_string());
            assert_eq!(
                slot.fg,
                Color::Rgb(cell.rgb.0, cell.rgb.1, cell.rgb.2),
                "薯片必须保留 splash 原色"
            );
        }
    }

    #[test]
    fn chip_moves_to_screen_center_with_identical_braille_matrix() {
        let (width, height) = (120, 32);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        let (chip_cols, chip_rows) = chip_dimensions();
        let center_left = (width - chip_cols) / 2;
        let center_top = (height - chip_rows) / 2;
        let expected: Vec<(u16, u16, char, Color)> = chip_cells()
            .iter()
            .map(|cell| (cell.col, cell.row, cell.glyph, Color::Rgb(cell.rgb.0, cell.rgb.1, cell.rgb.2)))
            .collect();

        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));
        let mut previous_left = None;
        for elapsed_ms in [0u64, 150, 300, 460, MOVE_DURATION.as_millis() as u64] {
            state.tick_startup_transition(start + Duration::from_millis(elapsed_ms));
            let buffer = render(&state, width, height);
            assert_eq!(
                occupied_count(&buffer, width, height),
                expected.len(),
                "{elapsed_ms}ms 移中阶段只显示薯片"
            );
            let (x0, y0, x1, y1) = chip_bounds(&buffer, width, height).expect("应渲染出盲文薯片");
            assert_eq!(x1 - x0 + 1, chip_cols);
            assert_eq!(y1 - y0 + 1, chip_rows);
            for (col, row, glyph, fg) in &expected {
                let slot = &buffer[(x0 + col, y0 + row)];
                assert_eq!(slot.symbol(), glyph.to_string());
                assert_eq!(slot.fg, *fg, "移中不改变薯片颜色");
            }
            if let Some(previous) = previous_left {
                assert!(x0 >= previous, "{elapsed_ms}ms 薯片应持续向屏幕中央移动");
            }
            previous_left = Some(x0);
        }
        // 移中结束时薯片正好落在屏幕中央。
        assert_eq!(previous_left, Some(center_left));
        let buffer = render(&state, width, height);
        let (x0, y0, _, _) = chip_bounds(&buffer, width, height).expect("中央应显示薯片");
        assert_eq!((x0, y0), (center_left, center_top));
    }

    #[test]
    fn chip_lands_on_exact_screen_center() {
        let (width, height) = (120, 32);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        let (chip_cols, chip_rows) = chip_dimensions();
        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));
        state.tick_startup_transition(start + MOVE_DURATION);
        let buffer = render(&state, width, height);
        let (x0, y0, x1, y1) = chip_bounds(&buffer, width, height).expect("中央应显示薯片");
        assert_eq!((x0, y0), ((width - chip_cols) / 2, (height - chip_rows) / 2));
        assert_eq!(x1 - x0 + 1, chip_cols);
        assert_eq!(y1 - y0 + 1, chip_rows);
    }

    #[test]
    fn dots_disperse_then_aggregate_into_final_wordmark() {
        let (width, height) = (120, 32);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        let reference = empty_state();
        let final_buffer = render(&reference, width, height);
        let regions = ui::layout(viewport, &reference);
        let wordmark =
            conversation::welcome_screen_geometry(&reference, regions.conversation)
                .wordmark
                .expect("正常空会话应显示字标");
        let (chip_cols, chip_rows) = chip_dimensions();

        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));

        // 散开中段：点阵应离开薯片原位，占据比薯片更大的范围。
        state.tick_startup_transition(start + Duration::from_millis(780));
        let dispersed = render(&state, width, height);
        let (dx0, dy0, dx1, dy1) = chip_bounds(&dispersed, width, height).expect("散开时应有点阵");
        assert!(
            dx1 - dx0 + 1 > chip_cols || dy1 - dy0 + 1 > chip_rows,
            "散开后点云范围应超过原薯片（{dx0},{dy0}..{dx1},{dy1}）"
        );
        let frame = state.startup_transition_frame().unwrap();
        assert!(frame.disperse > 0.0 && frame.gather == 0.0);
        assert_eq!(frame.badge_alpha, 0.0);
        assert_eq!(frame.composer_alpha, 0.0);

        // 聚合结束时字标区域与正常最终帧逐格一致（同字、同琥珀色）。
        state.tick_startup_transition(start + GATHER_END);
        let assembled = render(&state, width, height);
        for dy in 0..wordmark.height {
            for dx in 0..wordmark.width {
                let x = wordmark.x + dx;
                let y = wordmark.y + dy;
                assert_eq!(
                    assembled[(x, y)],
                    final_buffer[(x, y)],
                    "字标聚合完成应与最终帧同格同字同色：({x},{y})"
                );
            }
        }
        // 此时会话徽标/输入框/HUD 尚未淡入，屏幕上只有字标。
        let wordmark_occupied = (wordmark.y..wordmark.bottom())
            .flat_map(|y| (wordmark.x..wordmark.right()).map(move |x| (x, y)))
            .filter(|&(x, y)| is_occupied(&final_buffer[(x, y)]))
            .count();
        assert_eq!(
            occupied_count(&assembled, width, height),
            wordmark_occupied,
            "聚合完成瞬间只应显示字标"
        );
    }

    #[test]
    fn sheen_moves_over_the_assembled_letters_only() {
        for width in [60, 74, 75, 120] {
            let mut state = empty_state();
            let viewport = Rect::new(0, 0, width, 30);
            let start = Instant::now();
            let reference = render(&state, width, 30);
            let region = ui::layout(viewport, &state).conversation;
            let area = conversation::welcome_screen_geometry(&state, region).wordmark.unwrap();
            assert_eq!(area.width, if width < 75 { 48 } else { 72 });
            assert!(particles(area.width).iter().all(|p| p.dst_x < f64::from(area.width) * 2.0));
            assert!(state.start_startup_transition(start, viewport));
            for ms in [0, 170, 360, 539] {
                state.tick_startup_transition(start + GATHER_END + Duration::from_millis(ms));
                let frame = render(&state, width, 30);
                let mut highlights = 0;
                for y in area.y..area.bottom() {
                    for x in area.x..area.right() {
                        let cell = &frame[(x, y)];
                        let original = &reference[(x, y)];
                        assert_eq!(cell.symbol(), original.symbol());
                        assert_eq!(cell.bg, original.bg);
                        if cell.fg != original.fg {
                            assert_ne!(cell.symbol(), " ");
                            assert_eq!(x < area.x + area.width / 2, ms == 170);
                            highlights += 1;
                        }
                    }
                }
                assert_eq!(highlights > 0, ms == 170 || ms == 360);
            }
        }
    }

    #[test]
    fn dots_actually_scatter_before_gathering() {
        let (width, height) = (120, 32);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));
        state.tick_startup_transition(start + GATHER_START);
        let buffer = render(&state, width, height);
        let (x0, y0, x1, y1) = chip_bounds(&buffer, width, height).expect("散开末帧仍有点阵");
        let (chip_cols, chip_rows) = chip_dimensions();
        assert!(
            x1 - x0 + 1 > chip_cols || y1 - y0 + 1 > chip_rows,
            "散开末帧的点云应明显大于薯片：{}x{}", x1 - x0 + 1, y1 - y0 + 1
        );
        let frame = state.startup_transition_frame().unwrap();
        assert_eq!(frame.disperse, 1.0);
        assert_eq!(frame.gather, 0.0);
    }

    #[test]
    fn wordmark_shares_the_chip_amber_palette() {
        let (width, height) = (120, 32);
        let mut state = empty_state();
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        assert!(state.start_startup_transition(start, viewport));
        state.tick_startup_transition(start + GATHER_END);
        let buffer = render(&state, width, height);
        let regions = ui::layout(viewport, &state);
        let wordmark =
            conversation::welcome_screen_geometry(&state, regions.conversation)
                .wordmark
                .expect("字标区域");
        let mut colors = std::collections::HashSet::new();
        for y in wordmark.y..wordmark.bottom() {
            for x in wordmark.x..wordmark.right() {
                let cell = &buffer[(x, y)];
                if is_braille(cell.symbol().chars().next().unwrap_or(' ')) {
                    let Color::Rgb(r, g, b) = cell.fg else {
                        panic!("字标应为真彩琥珀色：{:?}", cell.fg);
                    };
                    assert!(
                        (196..=255).contains(&r) && (120..=236).contains(&g) && (18..=120).contains(&b),
                        "字标颜色必须来自薯片琥珀色阶：{:?}", (r, g, b)
                    );
                    colors.insert((r, g, b));
                }
            }
        }
        assert!(colors.len() > 20, "字标应有明显的琥珀渐变：{}", colors.len());
    }

    #[test]
    fn fade_stages_follow_wordmark_assembly() {
        let (width, height) = (120, 32);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));
        let frame_at = |state: &mut AppState, ms: u64| {
            state.tick_startup_transition(start + Duration::from_millis(ms));
            state.startup_transition_frame().unwrap()
        };
        let before_gather_end = frame_at(&mut state, GATHER_END.as_millis() as u64 - 1);
        assert_eq!(before_gather_end.badge_alpha, 0.0);
        assert_eq!(before_gather_end.composer_alpha, 0.0);
        assert_eq!(before_gather_end.hud_alpha, 0.0);

        let badge_done = frame_at(
            &mut state,
            (BADGE_FADE_START + BADGE_FADE_DURATION).as_millis() as u64,
        );
        assert_eq!(badge_done.gather, 1.0);
        assert_eq!(badge_done.badge_alpha, 1.0);
        assert_eq!(badge_done.composer_alpha, 0.0);
        assert_eq!(badge_done.hud_alpha, 0.0);

        let composer_done = frame_at(
            &mut state,
            (COMPOSER_FADE_START + COMPOSER_FADE_DURATION).as_millis() as u64,
        );
        assert_eq!(composer_done.badge_alpha, 1.0);
        assert_eq!(composer_done.composer_alpha, 1.0);

        let all_visible = frame_at(&mut state, TRANSITION_TOTAL.as_millis() as u64 - 1);
        assert_eq!(all_visible.badge_alpha, 1.0);
        assert_eq!(all_visible.composer_alpha, 1.0);
        assert!(all_visible.hud_alpha > 0.99, "最后一帧 HUD 应几乎完全显现");
        state.tick_startup_transition(start + TRANSITION_TOTAL);
        assert!(!state.startup_transition_active());
        assert_eq!(state.startup_transition_frame(), None);
    }

    #[test]
    fn move_progress_is_smooth_and_completes_at_center() {
        let (width, height) = (120, 32);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));
        let frame_at = |state: &mut AppState, ms: u64| {
            state.tick_startup_transition(start + Duration::from_millis(ms));
            state.startup_transition_frame().unwrap()
        };
        assert_eq!(frame_at(&mut state, 0).move_progress, 0.0);
        let early = frame_at(&mut state, 120).move_progress;
        let middle = frame_at(&mut state, 310).move_progress;
        let late = frame_at(&mut state, 500).move_progress;
        assert!(early < middle && middle < late && late < 1.0, "应有加速与减速段");
        assert_eq!(frame_at(&mut state, MOVE_DURATION.as_millis() as u64).move_progress, 1.0);
    }

    #[test]
    fn final_and_skipped_frames_match_normal_final_frame_exactly() {
        let (width, height) = (120, 32);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();

        let reference = empty_state();
        let final_buffer = render(&reference, width, height);

        let mut finished = empty_state();
        assert!(finished.start_startup_transition(start, viewport));
        finished.tick_startup_transition(start + TRANSITION_TOTAL);
        assert!(!finished.startup_transition_active());
        assert!(!finished.start_startup_transition(start, viewport));
        assert_eq!(
            finished.startup_transition_frame(),
            None,
            "转场结束后渲染层不应再套遮罩"
        );
        let finished_buffer = render(&finished, width, height);
        assert_eq!(
            finished_buffer, final_buffer,
            "自然落定帧必须与正常最终帧完全一致"
        );

        let mut skipped = empty_state();
        assert!(skipped.start_startup_transition(start, viewport));
        skipped.tick_startup_transition(start + Duration::from_millis(350));
        assert!(skipped.skip_startup_transition());
        let skipped_buffer = render(&skipped, width, height);
        assert_eq!(
            skipped_buffer, final_buffer,
            "输入跳过后也必须直接落到正常最终帧"
        );
    }

    #[test]
    fn tiny_viewport_and_restored_content_skip_transition_safely() {
        let start = Instant::now();
        let mut tiny = empty_state();
        assert!(!tiny.start_startup_transition(start, Rect::new(0, 0, 20, 8)));
        assert!(!tiny.startup_transition_active());

        let mut restored = empty_state();
        restored.records.push(crate::state::Record::User(
            crate::state::UserRecord::text_only("已有历史"),
        ));
        assert!(!restored.start_startup_transition(start, Rect::new(0, 0, 120, 32)));
        assert!(!restored.startup_transition_active());
    }

    #[test]
    fn moving_chip_stays_above_composer_caret() {
        let (width, height) = (118, 29);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));
        for elapsed_ms in (0..MOVE_DURATION.as_millis() as u64).step_by(40) {
            state.tick_startup_transition(start + Duration::from_millis(elapsed_ms));
            let buffer = render(&state, width, height);
            let (_, _, _, bottom) =
                chip_bounds(&buffer, width, height).expect("移中阶段应显示薯片");
            let caret = state.composer_caret().expect("每帧都应登记输入框插入点");
            assert!(
                caret.y > bottom,
                "{elapsed_ms}ms 时插入点 {caret:?} 应在薯片最底行 {bottom} 以下"
            );
        }
        // 屏幕中央的薯片不会盖住输入框插入点。
        state.tick_startup_transition(start + MOVE_DURATION);
        let buffer = render(&state, width, height);
        let (_, _, _, bottom) = chip_bounds(&buffer, width, height).expect("中央应显示薯片");
        let caret = state.composer_caret().expect("每帧都应登记输入框插入点");
        assert!(caret.y > bottom, "插入点应在中央薯片以下：{caret:?} vs {bottom}");
    }
}