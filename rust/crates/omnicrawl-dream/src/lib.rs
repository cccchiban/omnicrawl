//! `omnicrawl-dream`：记忆的后台整理（「做梦」）。
//!
//! 人在睡觉时整理记忆，系统在没有人在看的时候做同一件事：记忆发生变更后的 24 小时内、
//! 终端工作台已经关掉、后台托盘仍在运行，就静默发起一次独立回合，对记忆做去重、收敛、
//! 清理与总结。
//!
//! 三个入口：
//!
//! * `omnicrawl-dream run`（默认）——做一次整理，没有可整理的变更就什么也不做；
//! * `omnicrawl-dream status`——打印开关、各作用域的变更水位与上次整理时间；
//! * `omnicrawl-dream trigger`——强制做一次（不看 24 小时窗口与工作台状态，排障用）。
//!
//! 边界：
//!
//! * **单次触发**：一次整理结束会把水位记到「当前修订号」，整理过程自身的写入也算已整理，
//!   因此不会自激；失败有 6 小时冷却，不会每次轮询都重起内核；
//! * **静默无窗口**：整理回合的会话根是独立的 `dream_sessions`，不写用户会话、不投递、
//!   不开任何界面；
//! * **沿用 Agent 但砍掉工具**：工具表收窄到记忆工具与待办，没有 shell、写文件与联网；
//!   上下文压缩沿用内核既有策略，长清单也能跑完。

pub mod dream;
pub mod memory_dream_task;

pub use dream::{
    dream_once, dream_session_root, maybe_dream, maybe_tidy, worklog_once, DreamOutcome,
    WorklogOutcome, DREAM_TIMEOUT_SECONDS, DREAM_TOOLS, WORKLOG_TOOLS,
};
pub use worklog_task::{
    describe as describe_worklog, enabled as worklog_enabled, worklog_message, worklog_root,
    WORKLOG_MAX_NOTES, WORKLOG_PROMPT_APPEND,
};
pub use memory_dream_task::{
    describe_targets, dream_message, dreams_enabled, due_targets, load_listing, project_root,
    render_listing, user_root, DreamScope, DreamTarget, DREAM_MAX_MEMORIES,
    DREAM_PROMPT_APPEND,
};
pub mod worklog_task;
