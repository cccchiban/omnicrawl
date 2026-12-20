//! 子代理协作论坛：Thread / Post / Issue 的内存事实面。
//!
//! 对应设计 `designs/subagent_forum_design.md`。落点与文档不同：论坛**不进** `tasks.rs`
//! （那里只认任务，不持有 Session、角色身份与 diff 基线），由宿主与 `SubAgentTaskManager`
//! 并列持有、同生命周期（默认 60 分钟保留期，不落盘）。
//!
//! 三条硬规则在这里机制化，而不是靠提示词：
//!
//! - **执行方不能自己关单**：`closed` 只接受主代理，且必须先有 `verdict: pass` 的 review 帖；
//! - **核对不通过只能退回**：`fixed_pending_review → fixing` 保留 Issue 与全部帖子；
//! - **一切文本入库前脱敏**：`redact_sensitive_text`，因为论坛正文会被注入回双方上下文。
//!
//! 设计文档 R1 写「只有 reporter 或主代理能 closed / rejected / wontfix」，状态图却写
//! 「assigned → wontfix 由执行方发起」。这里按状态图实现：执行方可以提 `wontfix`（必须
//! 给原因），但它不是终点——主代理复核后可 `wontfix → open` 重新开。`closed` 与
//! `rejected` 始终只在主代理手里，与 R1 的意图一致。
mod events;
mod model;
mod ops;
mod store;
mod views;
pub use events::{
    parse_forum_event, ForumEvent, ForumFinding, ForumFix, ForumWontfix, MAX_EVENT_CLOSE_REQUESTS,
    MAX_EVENT_FINDINGS,
};
pub use model::{
    codes, validate_review_post, Actor, Baseline, BaselinePolicy, DispatchPayload, Evidence, Forum,
    ForumError, Issue, IssueStatus, NewIssue, Post, PostKind, ReviewPayload, Thread, ThreadLoad,
    ThreadStatus, Transition, Verdict, MAX_ACTIVE_PER_THREAD, MAX_BODY_CHARS,
    MAX_ISSUES_PER_THREAD, MAX_ISSUE_TITLE_CHARS, MAX_POSTS_PER_THREAD, THREAD_SUMMARY_CHARS,
};
pub use ops::{validate_forum_op, ForumOp};
pub use views::{
    issue_digest, structural_check, thread_read_view, thread_snapshot, thread_summary, DiffFacts,
    Violation, FIX_LOCATION_UNTOUCHED, FIX_NOT_ASSIGNEE, FIX_SCOPE_MISMATCH, THREAD_READ_TOOL_NAME,
};
