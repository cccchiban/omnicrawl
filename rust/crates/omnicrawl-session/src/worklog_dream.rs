//! 工作日志做梦的状态层：变更水位、触发判定与整理完成记录。
//!
//! 与记忆做梦同一套机制，状态落在工作日志根下的独立文件里：工作日志的写入远少于记忆，
//! 但同样是「只追加」的流水，需要被周期性收敛成有结论的笔记。
//!
//! 两份状态互不影响：记忆根与工作日志根是两个目录，各自记各自的修订号，因此
//! 记忆整理不会推迟工作日志整理，反之亦然。

use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset};

pub use crate::memory_dream::DREAM_RETRY_COOLDOWN_HOURS;

/// 工作日志整理状态文件名（落在工作日志根下，与 `INDEX.md` 并列）。
pub const WORKLOG_DREAM_STATE_FILENAME: &str = ".worklog-dream-state.json";

/// 变更的有效窗口（小时）：超过这个时长还没整理，就不再为它整理。
pub const WORKLOG_DREAM_WINDOW_HOURS: i64 = 24;

/// 状态文件路径。
pub fn worklog_state_path(store_root: &Path) -> PathBuf {
    store_root.join(WORKLOG_DREAM_STATE_FILENAME)
}

/// 读取状态；文件不存在、读不动或内容损坏都按「从未整理」处理。
pub fn load_state(store_root: &Path) -> crate::memory_dream::DreamState {
    crate::memory_dream::load_state_from(&worklog_state_path(store_root))
}

/// 落盘状态（原子替换）。
pub fn save_state(
    store_root: &Path,
    state: &crate::memory_dream::DreamState,
) -> Result<(), crate::error::SessionStoreError> {
    crate::memory_dream::save_state_to(&worklog_state_path(store_root), store_root, state)
}

/// 记一次工作日志变更（写入、追加、删除都算）；失败只忽略。
pub fn record_change(store_root: &Path) {
    let mut state = load_state(store_root);
    state.revision = state.revision.saturating_add(1);
    state.changed_at = Some(chrono::Local::now().fixed_offset());
    let _ = save_state(store_root, &state);
}

/// 现在该不该为这个工作日志根整理。
pub fn should_dream(store_root: &Path, now: DateTime<FixedOffset>) -> bool {
    if !store_root.is_dir() {
        return false;
    }
    load_state(store_root).wants_attempt_at(now, WORKLOG_DREAM_WINDOW_HOURS)
}

/// 记下一次尝试（在拉起整理进程之前写）。
pub fn record_attempt(store_root: &Path, now: DateTime<FixedOffset>) {
    let mut state = load_state(store_root);
    state.attempted_revision = state.revision;
    state.last_attempt_at = Some(now);
    let _ = save_state(store_root, &state);
}

/// 整理完成：把当前修订号记为已整理，并清掉尝试记录。
pub fn mark_dreamed(
    store_root: &Path,
    now: DateTime<FixedOffset>,
) -> Result<crate::memory_dream::DreamState, crate::error::SessionStoreError> {
    let mut state = load_state(store_root);
    state.dreamed_revision = state.revision;
    state.last_dream_at = Some(now);
    state.attempted_revision = 0;
    state.last_attempt_at = None;
    save_state(store_root, &state)?;
    Ok(state)
}

/// 一行状态摘要（CLI 与托盘日志用）。
pub fn describe(store_root: &Path) -> String {
    let state = load_state(store_root);
    let now = chrono::Local::now().fixed_offset();
    let pending = if !state.has_pending_changes() {
        "无待整理变更".to_string()
    } else if state.is_fresh_at(now, WORKLOG_DREAM_WINDOW_HOURS) {
        format!("有待整理变更（在 {WORKLOG_DREAM_WINDOW_HOURS} 小时窗口内）")
    } else {
        format!("有已过期的变更（超过 {WORKLOG_DREAM_WINDOW_HOURS} 小时，不再整理）")
    };
    let last = match state.last_dream_at {
        Some(at) => crate::memory::format_memory_datetime(at),
        None => "从未整理".to_string(),
    };
    format!(
        "工作日志变更 {} 次，已整理到第 {} 次；{pending}；上次整理：{last}。",
        state.revision, state.dreamed_revision
    )
}
