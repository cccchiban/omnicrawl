//! 遥测与速率估计：按 token 增量与耗时滑动窗口估算速度，并在待机时冻结。
//!
//! 由 `state.rs` 按职责拆出，语义未变。

use super::*;

/// 输出速度估计：累计估算 token 数与真正的连续输出时长，间隔超过 [`IDLE_GAP`] 不计时。
///
/// 唯一的例外是「请求发出 → 首字」这段首字响应时间：它没有前一个增量可以配对，
/// 但确实是等待输出的一部分，必须计入分母，否则首字越慢速率反而越高。
#[derive(Debug, Clone, Default)]
pub struct RateEstimator {
    pub(super) tokens: f64,
    pub(super) active: Duration,
    pub(super) last: Option<Instant>,
    /// 请求已发出、还没等到第一个增量的时刻（首字响应时间的起点）。
    pub(super) request_start: Option<Instant>,
    pub(super) value: Option<f64>,
}

impl RateEstimator {
    /// 记下请求发出的时刻：到第一个增量之间是首字响应时间，不按待机丢弃。
    pub fn begin_request(&mut self, now: Instant) {
        self.request_start = Some(now);
    }

    pub fn record(&mut self, text: &str, now: Instant) {
        self.tokens += estimated_tokens(text) as f64;
        if let Some(start) = self.request_start.take() {
            // 首字响应时间：请求等待不分长短，一律计入输出时长。
            self.active += now.saturating_duration_since(start);
        } else if let Some(last) = self.last {
            let gap = now.saturating_duration_since(last);
            if gap <= IDLE_GAP {
                self.active += gap;
            }
        }
        self.last = Some(now);
        if self.active > Duration::from_millis(200) {
            self.value = Some(self.tokens / self.active.as_secs_f64());
        }
    }

    pub fn value(&self) -> Option<f64> {
        self.value
    }

    /// 模型流中断回滚：撤销本回合累计的量，重新计时。
    ///
    /// 回滚后内核会立刻重发请求，`now` 就是重试的首字响应时间起点。
    pub fn rollback(&mut self, now: Instant) {
        self.tokens = 0.0;
        self.active = Duration::ZERO;
        self.last = None;
        self.request_start = Some(now);
        self.value = None;
    }
}

#[derive(Debug, Clone, Default)]
pub struct Telemetry {
    pub model_health: u8,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub context_window: Option<u64>,
    pub rate: RateEstimator,
}

/// Token 估算：CJK 字符按 1 token，其他字符按 4 字符 1 token。
pub fn estimated_tokens(text: &str) -> u64 {
    let mut cjk = 0u64;
    let mut other = 0u64;
    for ch in text.chars() {
        if is_cjk(ch) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    cjk + other.div_ceil(4)
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3000..=0x303F | 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x20000..=0x3FFFF)
}
