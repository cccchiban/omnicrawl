//! 记忆做梦的状态层：变更水位、触发判定与整理完成记录。
//!
//! 「做梦」是记忆系统的后台整理：记忆变更后的 24 小时内、工作台关掉而托盘仍在运行
//! 的时候，由托盘静默拉起一次独立回合，对记忆做去重、收敛、清理与总结。
//!
//! 状态随存储根走（每个作用域目录一份 `.dream-state.json`），因此判定是纯比较、
//! 不需要扫描任何记忆正文：
//!
//! * `revision > dreamed_revision` —— 有尚未整理的变更；
//! * `now - changed_at <= 24 小时` —— 那次变更还新鲜。
//!
//! 超过 24 小时的变更不再补偿整理：拖着一批陈旧内容去整理，得到的摘要比不做更不可信。
//!
//! 还有一层**尝试冷却**：整理失败（模型不可用、内核起不来）时修订号不会前进，
//! 没有冷却就会每次轮询都重新拉一遍内核。同一修订号在一次尝试后的冷却窗口内不重试。
//!
//! 记录变更失败一律忽略：丢一次水位最多让这次整理不发生，不该让记忆写入失败。

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, FixedOffset, Local};
use serde_json::{json, Value};

use crate::error::SessionStoreError;
use crate::locking::atomic_write_text;
use crate::memory::{format_memory_datetime, parse_memory_datetime};

/// 状态文件名（落在每个存储根下，与 `index.json` 并列）。
pub const DREAM_STATE_FILENAME: &str = ".dream-state.json";

/// 变更的有效窗口（小时）：超过这个时长还没整理，就不再为它做梦。
pub const DREAM_WINDOW_HOURS: i64 = 24;

/// 失败后同一修订号的冷却时长（小时）。
///
/// 取 6 小时而不是几分钟：整理失败通常是模型或内核起不来，短时间内重试只会反复失败，
/// 而 6 小时足够让一次临时的网络/凭据问题自行恢复。
pub const DREAM_RETRY_COOLDOWN_HOURS: i64 = 6;

/// 做梦状态。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DreamState {
    /// 记忆内容变更的累计次数。
    pub revision: u64,
    /// 最近一次变更的时间（没有变更过为 `None`）。
    pub changed_at: Option<DateTime<FixedOffset>>,
    /// 已经整理到的变更次数。
    pub dreamed_revision: u64,
    /// 上次做梦完成的时间。
    pub last_dream_at: Option<DateTime<FixedOffset>>,
    /// 上次尝试的修订号（失败时它停在 pending，用来免掉同一修订号的反复重试）。
    pub attempted_revision: u64,
    /// 上次尝试的时间。
    pub last_attempt_at: Option<DateTime<FixedOffset>>,
}

impl DreamState {
    /// 是否存在尚未整理的变更。
    pub fn has_pending_changes(&self) -> bool {
        self.revision > self.dreamed_revision
    }

    /// 待整理变更是否仍在 24 小时窗口内。
    pub fn is_fresh(&self, now: DateTime<FixedOffset>) -> bool {
        self.is_fresh_at(now, DREAM_WINDOW_HOURS)
    }

    /// 待整理变更是否仍在 `hours` 小时窗口内。
    pub fn is_fresh_at(&self, now: DateTime<FixedOffset>, hours: i64) -> bool {
        match self.changed_at {
            Some(changed_at) => now - changed_at <= Duration::hours(hours),
            None => false,
        }
    }

    /// 现在该不该尝试整理：有新鲜的未整理变更，且同一修订号不在冷却窗口内。
    pub fn wants_attempt(&self, now: DateTime<FixedOffset>) -> bool {
        self.wants_attempt_at(now, DREAM_WINDOW_HOURS)
    }

    /// 同上，窗口时长由调用方给出（工作日志与记忆的窗口各自独立）。
    pub fn wants_attempt_at(&self, now: DateTime<FixedOffset>, hours: i64) -> bool {
        if !self.has_pending_changes() || !self.is_fresh_at(now, hours) {
            return false;
        }
        if self.attempted_revision != self.revision {
            return true;
        }
        match self.last_attempt_at {
            Some(at) => now - at >= Duration::hours(DREAM_RETRY_COOLDOWN_HOURS),
            None => true,
        }
    }
}

/// 状态文件路径。
pub fn state_path(store_root: &Path) -> PathBuf {
    store_root.join(DREAM_STATE_FILENAME)
}

/// 读取状态；文件不存在、读不动或内容损坏都按「从未整理」处理。
///
/// 坏状态文件不该让整个功能静默失效：退回默认值时 `revision` 为 0，判定就是
/// 「没有变更、不该做梦」，而下一记变更会重新写出完整状态。
pub fn load_state(store_root: &Path) -> DreamState {
    load_state_from(&state_path(store_root))
}

/// 同一个读取逻辑，文件路径由调用方给出（工作日志的状态文件不在记忆根下）。
pub fn load_state_from(path: &Path) -> DreamState {
    let Ok(text) = std::fs::read_to_string(path) else {
        return DreamState::default();
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return DreamState::default();
    };
    let timestamp = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .and_then(|raw| parse_memory_datetime(raw).ok())
    };
    let count = |key: &str| data.get(key).and_then(Value::as_u64).unwrap_or_default();
    DreamState {
        revision: count("revision"),
        changed_at: timestamp("changed_at"),
        dreamed_revision: count("dreamed_revision"),
        last_dream_at: timestamp("last_dream_at"),
        attempted_revision: count("attempted_revision"),
        last_attempt_at: timestamp("last_attempt_at"),
    }
}

/// 落盘状态（原子替换）。
///
/// 不做 fsync：水位是「下次要不要整理」的提示，掉电丢一次最多少整理一次，
/// 不值得在每次记忆写入时多付一次同步。
pub fn save_state(store_root: &Path, state: &DreamState) -> Result<(), SessionStoreError> {
    save_state_to(&state_path(store_root), store_root, state)
}

/// 同一个落盘逻辑，文件路径与要建出来的目录由调用方给出。
pub fn save_state_to(
    path: &Path,
    directory: &Path,
    state: &DreamState,
) -> Result<(), SessionStoreError> {
    std::fs::create_dir_all(directory).map_err(|error| {
        SessionStoreError::new(format!(
            "创建记忆目录失败：{}，{error}",
            directory.display()
        ))
    })?;
    let payload = json!({
        "revision": state.revision,
        "changed_at": state.changed_at.map(format_memory_datetime),
        "dreamed_revision": state.dreamed_revision,
        "last_dream_at": state.last_dream_at.map(format_memory_datetime),
        "attempted_revision": state.attempted_revision,
        "last_attempt_at": state.last_attempt_at.map(format_memory_datetime),
    });
    let text = serde_json::to_string_pretty(&payload).expect("做梦状态可序列化");
    atomic_write_text(&path, &text, false).map_err(|error| {
        SessionStoreError::new(format!("写入做梦状态失败：{}，{error}", path.display()))
    })
}

/// 记一次记忆变更（写入、删除、清理都算）；失败只忽略。
pub fn record_memory_change(store_root: &Path) {
    let mut state = load_state(store_root);
    state.revision = state.revision.saturating_add(1);
    state.changed_at = Some(Local::now().fixed_offset());
    let _ = save_state(store_root, &state);
}

/// 现在该不该为这个存储根做梦。
pub fn should_dream(store_root: &Path, now: DateTime<FixedOffset>) -> bool {
    if !store_root.is_dir() {
        return false;
    }
    load_state(store_root).wants_attempt(now)
}

/// 记下一次尝试（在拉起整理进程之前写）。
///
/// 写失败不影响拉起：那只会让下一次轮询再试一遍，而这里本来就要跑一次。
pub fn record_attempt(store_root: &Path, now: DateTime<FixedOffset>) {
    let mut state = load_state(store_root);
    state.attempted_revision = state.revision;
    state.last_attempt_at = Some(now);
    let _ = save_state(store_root, &state);
}

/// 整理完成：把当前修订号（含本次整理自身的写入）记为已整理，并清掉尝试记录。
///
/// 这正是「单次触发」的落点：整理过程会继续写记忆、继续抬高 `revision`，若只记开始时的
/// 修订号，那些写入会立刻变成「新变更」再触发一次做梦，形成自激循环。
pub fn mark_dreamed(
    store_root: &Path,
    now: DateTime<FixedOffset>,
) -> Result<DreamState, SessionStoreError> {
    let mut state = load_state(store_root);
    state.dreamed_revision = state.revision;
    state.last_dream_at = Some(now);
    state.attempted_revision = 0;
    state.last_attempt_at = None;
    save_state(store_root, &state)?;
    Ok(state)
}

/// 一行状态摘要（CLI 与日志用）。
pub fn describe(store_root: &Path) -> String {
    let state = load_state(store_root);
    let now = Local::now().fixed_offset();
    let pending = if !state.has_pending_changes() {
        "无待整理变更".to_string()
    } else if state.is_fresh(now) {
        "有待整理变更（在 24 小时窗口内）".to_string()
    } else {
        "有已过期的变更（超过 24 小时，不再整理）".to_string()
    };
    let last = match state.last_dream_at {
        Some(at) => format_memory_datetime(at),
        None => "从未整理".to_string(),
    };
    format!(
        "记忆变更 {} 次，已整理到第 {} 次；{pending}；上次整理：{last}。",
        state.revision, state.dreamed_revision
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("omnicrawl-dream-state-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建临时目录");
        root
    }

    fn at(offset_hours: i64) -> DateTime<FixedOffset> {
        Local::now().fixed_offset() + Duration::hours(offset_hours)
    }

    #[test]
    fn a_fresh_store_has_nothing_to_dream_about() {
        let root = temp_root("fresh");
        assert!(!should_dream(&root, at(0)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_change_makes_a_dream_due_within_the_window() {
        let root = temp_root("due");
        record_memory_change(&root);
        let state = load_state(&root);
        assert!(state.wants_attempt(at(0)));

        // 刚好 24 小时仍算窗口内，多出一分钟就不再补偿整理。
        let changed_at = state.changed_at.expect("刚记过变更");
        assert!(state.is_fresh(changed_at + Duration::hours(DREAM_WINDOW_HOURS)));
        assert!(!state.is_fresh(
            changed_at + Duration::hours(DREAM_WINDOW_HOURS) + Duration::minutes(1)
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_attempt_on_the_same_revision_cools_down() {
        let root = temp_root("cooldown");
        record_memory_change(&root);
        record_attempt(&root, at(0));
        // 失败后修订号没前进：冷却期内不再尝试。
        assert!(!should_dream(&root, at(0)));
        assert!(!should_dream(&root, at(DREAM_RETRY_COOLDOWN_HOURS - 1)));
        assert!(should_dream(&root, at(DREAM_RETRY_COOLDOWN_HOURS)));

        // 新的变更换了修订号，冷却不挡它。
        record_memory_change(&root);
        assert!(should_dream(&root, at(0)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dreaming_once_clears_the_pending_change() {
        let root = temp_root("once");
        record_memory_change(&root);
        record_attempt(&root, at(0));
        mark_dreamed(&root, at(0)).expect("记完成功");

        let state = load_state(&root);
        assert!(state.last_dream_at.is_some());
        assert_eq!(state.revision, state.dreamed_revision);
        assert_eq!(state.attempted_revision, 0, "完成后清掉尝试记录");
        assert!(!should_dream(&root, at(0)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writes_during_a_dream_count_as_covered_by_that_same_dream() {
        let root = temp_root("selfwrite");
        record_memory_change(&root);
        let started_at = load_state(&root).revision;

        // 整理过程自身继续写记忆：修订号在完成之前又被抬高。
        record_memory_change(&root);
        record_memory_change(&root);
        mark_dreamed(&root, at(0)).expect("记完成功");

        let state = load_state(&root);
        assert!(state.revision > started_at);
        assert_eq!(state.dreamed_revision, state.revision);
        assert!(!should_dream(&root, at(0)), "自身写入不该触发第二次做梦");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_state_file_falls_back_to_never_dreamed() {
        let root = temp_root("broken");
        std::fs::write(state_path(&root), "这不是 JSON").expect("写坏文件");
        assert_eq!(load_state(&root), DreamState::default());
        assert!(!should_dream(&root, at(0)), "没有变更过就不该做梦");

        // 记一次变更后仍能正常判定：坏文件被新内容覆盖。
        record_memory_change(&root);
        assert!(should_dream(&root, at(0)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_store_root_never_dreams() {
        let root = temp_root("absent");
        let _ = std::fs::remove_dir_all(&root);
        assert!(!should_dream(&root, at(0)));
        // 记变更会顺手把目录建出来（重建记忆目录的路径不该因为状态文件而失败）。
        record_memory_change(&root);
        assert!(state_path(&root).is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_state_file_sits_beside_the_index() {
        let root = temp_root("layout");
        assert_eq!(state_path(&root), root.join(DREAM_STATE_FILENAME));
        record_memory_change(&root);
        assert!(state_path(&root).is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_summary_reports_the_window_state() {
        let root = temp_root("describe");
        assert!(describe(&root).contains("从未整理"));
        record_memory_change(&root);
        assert!(describe(&root).contains("24 小时窗口内"));
        let _ = std::fs::remove_dir_all(&root);
    }
}