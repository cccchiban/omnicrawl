//! 启动进入空会话时的一次性转场。
//!
//! 加载页成功后，终端里只留下与 `ui/splash.rs` 首帧同坐标、同配色的 Braille 薯片：
//! 薯片约 0.9 秒向右滑行（加速、减速、轻微过冲后回弹），尾部从左到右逐格显露正常
//! 会话最终布局里的 OmniCrawl 块字；块字显露完成后，依次柔和淡入模型徽标、输入框与
//! 底部遥测栏。转场全部发生在渲染层（对正常最终帧做遮罩），不改字形与布局，也不阻塞
//! 事件循环；任意按键/粘贴/鼠标操作可立即跳到最终静态帧。

use std::f64::consts::PI;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};

use crate::state::AppState;
use crate::ui;
use crate::ui::conversation;
use crate::ui::splash;

/// 薯片滑行/字标显露阶段的总时长。
pub(crate) const SLIDE_DURATION: Duration = Duration::from_millis(900);
/// 字标完成后的三段柔和淡入（彼此首尾相接，依次出现）。
pub(crate) const BADGE_FADE_START: Duration = Duration::from_millis(900);
pub(crate) const BADGE_FADE_DURATION: Duration = Duration::from_millis(160);
pub(crate) const COMPOSER_FADE_START: Duration = Duration::from_millis(1060);
pub(crate) const COMPOSER_FADE_DURATION: Duration = Duration::from_millis(220);
pub(crate) const HUD_FADE_START: Duration = Duration::from_millis(1280);
pub(crate) const HUD_FADE_DURATION: Duration = Duration::from_millis(160);
pub(crate) const TRANSITION_TOTAL: Duration = Duration::from_millis(1440);

/// 转场帧间隔：事件循环按经过时间推进，不阻塞等待。
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// 窗口过小时直接跳过转场，避免把块字/输入框挤成不可读的残片。
pub(crate) const MIN_TRANSITION_WIDTH: u16 = 60;
pub(crate) const MIN_TRANSITION_HEIGHT: u16 = 19;

const CHIP_FADE_START: f64 = 0.81;
const CHIP_FADE_SPAN: f64 = 0.19;
const CHIP_OVERSHOOT: f64 = 0.026;
const TRAIL_GAP: f64 = 4.0;

const BAYER_4X4: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

/// 一帧转场的全部时间量；只由已存储的经过时间换算，测试可确定性复现。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TransitionFrame {
    /// 薯片向右滑行的归一化位移（含微回弹，可能略大于 1）。
    slide: f64,
    /// 薯片 1→0 淡出进度；同时薯片本身会滑出右边界。
    chip_alpha: f64,
    /// 字标完成后依次淡入的三段进度。
    badge_alpha: f64,
    composer_alpha: f64,
    hud_alpha: f64,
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
        let elapsed_s = self.elapsed.as_secs_f64();
        let slide_s = (elapsed_s / SLIDE_DURATION.as_secs_f64()).clamp(0.0, 1.0);
        // 主体平滑加速再减速；后段叠加一个很小的正弦过冲并回落到 1，形成微回弹。
        let base = smootherstep((slide_s / 0.80).clamp(0.0, 1.0));
        let bounce_u = ((slide_s - 0.72) / 0.18).clamp(0.0, 1.0);
        let bounce = CHIP_OVERSHOOT * (PI * bounce_u).sin().powi(2);
        let slide = base + bounce;
        let chip_alpha =
            1.0 - smootherstep(((slide_s - CHIP_FADE_START) / CHIP_FADE_SPAN).clamp(0.0, 1.0));
        TransitionFrame {
            slide,
            chip_alpha,
            badge_alpha: stage_progress(self.elapsed, BADGE_FADE_START, BADGE_FADE_DURATION),
            composer_alpha: stage_progress(
                self.elapsed,
                COMPOSER_FADE_START,
                COMPOSER_FADE_DURATION,
            ),
            hud_alpha: stage_progress(self.elapsed, HUD_FADE_START, HUD_FADE_DURATION),
        }
    }
}

impl AppState {
    /// 仅在空会话首屏启动转场；有记录、正在跑回合、输入框已有内容时直接跳过。
    pub fn start_startup_transition(&mut self, now: Instant, viewport: Rect) -> bool {
        if !self.records.is_empty()
            || !self.welcome_logo_visible()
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
            || !self.welcome_logo_visible()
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

    /// 渲染层读取当前帧；会话内容变化或欢迎块不可见时绝不再套遮罩。
    pub(crate) fn startup_transition_frame(&self) -> Option<TransitionFrame> {
        if !self.startup_transition.is_active()
            || !self.records.is_empty()
            || !self.welcome_logo_visible()
        {
            return None;
        }
        Some(self.startup_transition.frame())
    }

    /// 窗口缩到无法安全展示转场时取消并回落到正常最终帧。
    pub(crate) fn on_viewport_changed(&mut self, area: Rect) {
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

fn bayer_threshold(x: u16, y: u16) -> f64 {
    let value = BAYER_4X4[usize::from(y % 4)][usize::from(x % 4)];
    (f64::from(value) + 0.5) / 16.0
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

// 横线和文字从中心连续展开，边缘先变暗，避免单行控件出现棋盘状断点。
fn mask_fade(buffer: &mut Buffer, region: Rect, progress: f64) {
    if progress >= 1.0 {
        return;
    }
    let radius = f64::from(region.width) / 2.0;
    let edge = progress * (radius + 6.0);
    for y in region.y..region.bottom() {
        for x in region.x..region.right() {
            let depth = edge - (f64::from(x - region.x) + 0.5 - radius).abs();
            if depth <= 0.0 {
                hide_cell(buffer, x, y, region);
            } else if depth < 6.0 {
                buffer[(x, y)].modifier.insert(Modifier::DIM);
            }
        }
    }
}

fn reveal_wordmark(buffer: &mut Buffer, region: Rect, front: f64) {
    let middle = (f64::from(region.height) - 1.0) / 2.0;
    for y in region.y..region.bottom() {
        let dy = (f64::from(y - region.y) - middle) / middle.max(1.0);
        let edge = front - 1.0 - 3.0 * (1.0 - dy * dy);
        for x in region.x..region.right() {
            if f64::from(x) >= edge {
                hide_cell(buffer, x, y, region);
            }
        }
    }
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
    let origin = splash::logo_geometry(area.width, area.height);
    let start_x = f64::from(area.x) + origin.left as f64;

    let end = f64::from(wordmark.right());
    let target_x = (end + 2.0).min(f64::from(area.right()) - 20.0).max(start_x);
    let travel = target_x - start_x;
    let chip_x = (start_x + travel * frame.slide).round() as u16;
    let chip_y = area.y + origin.top as u16;
    // 回弹只影响薯片，显露边界始终向右，收尾时继续穿过消散的点阵。
    let trail =
        f64::from(chip_x).min(target_x) - TRAIL_GAP * (1.0 - smootherstep(frame.slide / 0.15));
    let front = trail + (end + TRAIL_GAP - trail) * (1.0 - frame.chip_alpha);
    reveal_wordmark(buffer, wordmark, front);
    if let Some(rect) = geometry.badge {
        mask_fade(buffer, rect, frame.badge_alpha);
    }
    mask_fade(buffer, regions.panel, frame.composer_alpha);
    mask_fade(buffer, regions.composer_box, frame.composer_alpha);
    mask_fade(buffer, regions.hud, frame.hud_alpha);
    if frame.chip_alpha <= 0.0 {
        return;
    }
    for cell in chip_cells() {
        let x = chip_x.saturating_add(cell.col);
        let y = chip_y.saturating_add(cell.row);
        if x >= area.right() || y >= area.bottom() || f64::from(x) < front && x < wordmark.right() {
            continue;
        }
        if frame.chip_alpha <= bayer_threshold(cell.col, cell.row) {
            continue;
        }
        let slot = &mut buffer[(x, y)];
        slot.reset();
        slot.set_char(cell.glyph);
        slot.set_fg(Color::Rgb(cell.rgb.0, cell.rgb.1, cell.rgb.2));
    }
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
        let mut occupied = 0usize;
        for y in 0..height {
            for x in 0..width {
                if is_occupied(&buffer[(x, y)]) {
                    occupied += 1;
                }
            }
        }
        assert_eq!(
            occupied,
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
    fn wordmark_matches_final_frame_and_never_flickers_or_changes_glyphs() {
        let (width, height) = (120, 32);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();

        let reference_state = empty_state();
        let final_buffer = render(&reference_state, width, height);
        let regions = ui::layout(viewport, &reference_state);
        let wordmark =
            conversation::welcome_screen_geometry(&reference_state, regions.conversation)
                .wordmark
                .expect("正常空会话应显示字标");
        let cell_count = usize::from(wordmark.width) * usize::from(wordmark.height);
        let mut shown = vec![false; cell_count];

        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));

        let slide_end_ms = SLIDE_DURATION.as_millis() as u64;
        let mut visible_early = 0usize;
        let sample_times = (0..TRANSITION_TOTAL.as_millis() as u64)
            .step_by(16)
            .chain(std::iter::once(TRANSITION_TOTAL.as_millis() as u64));
        for elapsed_ms in sample_times {
            state.tick_startup_transition(start + Duration::from_millis(elapsed_ms));
            let buffer = render(&state, width, height);
            for dy in 0..wordmark.height {
                for dx in 0..wordmark.width {
                    let x = wordmark.x + dx;
                    let y = wordmark.y + dy;
                    let current = &buffer[(x, y)];
                    let target = &final_buffer[(x, y)];
                    let index = usize::from(dy) * usize::from(wordmark.width) + usize::from(dx);

                    // 薯片经过时会覆盖在字标前面；Braille 格属于薯片而非字标本身。
                    if current.symbol().chars().next().is_some_and(is_braille) {
                        assert!(!shown[index], "回弹不能盖住已经显现的笔画");
                        continue;
                    }
                    if elapsed_ms >= slide_end_ms {
                        assert_eq!(current, target);
                    }
                    if target.symbol() == " " {
                        continue;
                    }
                    if is_occupied(current) {
                        assert_eq!(
                            current, target,
                            "字标第 {elapsed_ms}ms 的可见格必须就是最终字符与样式"
                        );
                        shown[index] = true;
                    } else {
                        assert!(!shown[index], "字标可见格一旦出现就不能回退或抖动");
                    }
                }
            }
            if elapsed_ms < slide_end_ms / 2 {
                visible_early = visible_early.max(shown.iter().filter(|visible| **visible).count());
            }
        }
        let visible_final = shown.iter().filter(|visible| **visible).count();
        assert!(visible_early > 0, "字标应在滑行前半程开始从左到右显露");
        assert!(
            visible_final > visible_early,
            "字标应在滑行结束时完成显露（早段 {visible_early} / 最终 {visible_final}）"
        );

        // 0.9 秒时字标已完全显露；此时与正常最终帧的字标区域逐格一致。
        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));
        state.tick_startup_transition(start + SLIDE_DURATION);
        let at_wordmark_done = render(&state, width, height);
        for dy in 0..wordmark.height {
            for dx in 0..wordmark.width {
                let x = wordmark.x + dx;
                let y = wordmark.y + dy;
                assert_eq!(
                    at_wordmark_done[(x, y)],
                    final_buffer[(x, y)],
                    "字标完成后应与最终布局同格同字同色"
                );
            }
        }
        assert!(cell_count > 0);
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
    fn slide_has_acceleration_deceleration_and_micro_rebound() {
        let (width, height) = (120, 32);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));

        let slide_at = |state: &mut AppState, ms: u64| {
            state.tick_startup_transition(start + Duration::from_millis(ms));
            state.startup_transition.frame().slide
        };
        assert_eq!(slide_at(&mut state, 0), 0.0);
        let early = slide_at(&mut state, 120);
        let middle = slide_at(&mut state, 420);
        let late = slide_at(&mut state, 640);
        assert!(
            early < middle && middle < late && late < 1.0,
            "应有加速与减速段"
        );

        let mut peak = 0.0f64;
        for ms in (640..=SLIDE_DURATION.as_millis() as u64).step_by(4) {
            peak = peak.max(slide_at(&mut state, ms));
        }
        assert!(peak > 1.0 && peak < 1.03, "末段应有轻微过冲回弹");
        assert_eq!(slide_at(&mut state, SLIDE_DURATION.as_millis() as u64), 1.0);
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
    fn chip_keeps_splash_row_during_horizontal_slide() {
        for (width, height) in [(96, 22), (118, 29), (120, 32), (176, 52)] {
            let mut state = empty_state();
            let start = Instant::now();
            assert!(state.start_startup_transition(start, Rect::new(0, 0, width, height)));
            let origin = splash::logo_geometry(width, height);
            let top = origin.top as u16;
            let bottom = top + origin.rows as u16;
            for ms in (0..SLIDE_DURATION.as_millis() as u64).step_by(16) {
                state.tick_startup_transition(start + Duration::from_millis(ms));
                let buffer = render(&state, width, height);
                let mut rows = (0..height).filter(|&y| {
                    (0..width).any(|x| {
                        buffer[(x, y)].symbol().chars().next().is_some_and(is_braille)
                    })
                });
                if state.startup_transition.frame().chip_alpha == 1.0 {
                    assert_eq!(rows.next(), Some(top), "{width}×{height} at {ms}ms");
                }
                assert!(rows.all(|y| (top..bottom).contains(&y)), "{width}×{height} at {ms}ms");
            }
        }
    }

    #[test]
    fn moving_braille_chip_matches_splash_and_stays_above_composer_caret() {
        let (width, height) = (118, 29);
        let viewport = Rect::new(0, 0, width, height);
        let start = Instant::now();
        let expected: Vec<(u16, u16, char)> = splash::logo_render_lines()
            .iter()
            .enumerate()
            .flat_map(|(y, line)| {
                line.chars()
                    .filter(|ch| *ch == ' ' || is_braille(*ch))
                    .enumerate()
                    .filter_map(move |(x, ch)| {
                        is_braille(ch).then_some((x as u16, y as u16, ch))
                    })
            })
            .collect();
        assert!(!expected.is_empty(), "splash 点阵不应为空");

        let mut state = empty_state();
        assert!(state.start_startup_transition(start, viewport));
        let mut previous_x = None;
        for elapsed_ms in [0u64, 100, 180, 280] {
            state.tick_startup_transition(start + Duration::from_millis(elapsed_ms));
            let buffer = render(&state, width, height);
            let actual: Vec<(u16, u16, char)> = (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .filter_map(|(x, y)| {
                    let ch = buffer[(x, y)].symbol().chars().next()?;
                    is_braille(ch).then_some((x, y, ch))
                })
                .collect();
            let origin_x = actual.iter().map(|(x, _, _)| *x).min().expect("应渲染出盲文薯片");
            let origin_y = actual.iter().map(|(_, y, _)| *y).min().unwrap();
            let relative: Vec<_> = actual
                .iter()
                .map(|(x, y, ch)| (x - origin_x, y - origin_y, *ch))
                .collect();
            assert_eq!(relative, expected, "{elapsed_ms}ms 时渲染缓冲应与 splash 点阵逐格一致");
            if let Some(previous) = previous_x {
                assert!(origin_x > previous, "{elapsed_ms}ms 时薯片原点应比上一帧更靠右");
            }
            previous_x = Some(origin_x);
            let caret = state.composer_caret().expect("每帧都应登记输入框插入点");
            let bottom_row = origin_y + expected.iter().map(|(_, y, _)| *y).max().unwrap();
            assert!(
                caret.y > bottom_row,
                "{elapsed_ms}ms 时插入点 {caret:?} 应在薯片最底行 {bottom_row} 以下"
            );
        }
    }
}
