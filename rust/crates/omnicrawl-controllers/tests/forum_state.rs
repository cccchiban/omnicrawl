//! Issue 状态机（阶段 A 步骤 2）：R1–R4 的机制化。
//!
//! 设计文档的状态图与 R1 有冲突（图里 `assigned → wontfix` 由执行方发起，R1 却写只有
//! reporter 或主代理能 wontfix）。实现取状态图：执行方可以提 wontfix 但必须给原因，
//! 主代理复核后可 `wontfix → open` 重开；`closed` 与 `rejected` 始终只在主代理手里。

use omnicrawl_controllers::subagents::{
    Actor, Evidence, Forum, ForumOp, IssueStatus, NewIssue, PostKind, ThreadStatus, Transition,
};
use serde_json::json;

const TASK_A: &str = "task-0123456789ab";
const TASK_B: &str = "task-ba9876543210";

fn moderator() -> Actor {
    Actor::Moderator
}

fn task(task_id: &str) -> Actor {
    Actor::Task(task_id.to_string())
}

fn evidence() -> Evidence {
    Evidence {
        code_location: Some("rust/src/a.rs:10-20".to_string()),
        ..Default::default()
    }
}

/// 建 Thread + 一张两要求的 Issue，返回 `(thread_id, issue_id)`。
fn setup(forum: &Forum) -> (String, String) {
    let thread = forum
        .open_thread(&moderator(), "修复轮询", "run-1")
        .unwrap();
    let issue = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue {
                severity: 1,
                ..NewIssue::new(
                    "轮询在超时后返回空任务",
                    "1. 30s 后不应再返回空\n2. 要给出 Err",
                    evidence(),
                )
            },
        )
        .unwrap();
    (thread, issue)
}

fn assigned(forum: &Forum, issue: &str) {
    forum
        .transition(
            &moderator(),
            issue,
            Transition::new(IssueStatus::Assigned).assignee(TASK_A),
        )
        .expect("指派");
    forum
        .transition(&task(TASK_A), issue, Transition::new(IssueStatus::Fixing))
        .expect("开始处理");
}

fn fix_post(forum: &Forum, thread: &str, issue: &str) {
    forum
        .post(
            &task(TASK_A),
            thread,
            PostKind::Fix,
            "改 a.rs:12 的空分支，返回 Err(TimedOut)",
            &[issue.to_string()],
        )
        .expect("fix 帖");
}

fn review(forum: &Forum, thread: &str, issue: &str, verdict: &str, checked: &[&str]) {
    let body = json!({
        "verdict": verdict,
        "issue_id": issue,
        "checked": checked,
        "evidence": ["cargo test -p omnicrawl-controllers forum"],
    })
    .to_string();
    forum
        .post(
            &moderator(),
            thread,
            PostKind::Review,
            &body,
            &[issue.to_string()],
        )
        .expect("review 帖");
}

#[test]
fn happy_path_reaches_closed() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    assigned(&forum, &issue);
    assert_eq!(forum.issue(&issue).unwrap().status, IssueStatus::Fixing);

    fix_post(&forum, &thread, &issue);
    let status = forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .expect("请求关闭");
    assert_eq!(status, IssueStatus::FixedPendingReview);

    review(
        &forum,
        &thread,
        &issue,
        "pass",
        &["1: a.rs:12 已返回 Err", "2: 新增用例覆盖超时"],
    );
    let status = forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Closed).note("两条要求都核过"),
        )
        .expect("关单");
    assert_eq!(status, IssueStatus::Closed);

    let closed = forum.issue(&issue).unwrap();
    assert_eq!(closed.closed_by.as_deref(), Some("moderator"));
    assert_eq!(closed.resolution.as_deref(), Some("两条要求都核过"));
}

#[test]
fn executor_cannot_close() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    assigned(&forum, &issue);
    fix_post(&forum, &thread, &issue);
    forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .unwrap();

    let error = forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::Closed).note("我修好了"),
        )
        .expect_err("执行方不能自己关单");
    assert_eq!(error.code(), "FORUM_CLOSE_FORBIDDEN");
    assert_eq!(
        forum.issue(&issue).unwrap().status,
        IssueStatus::FixedPendingReview,
        "失败迁移不能改状态"
    );
}

#[test]
fn executor_cannot_assign_or_reject() {
    let forum = Forum::new(3600.0);
    let (_, issue) = setup(&forum);

    let error = forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::Assigned).assignee(TASK_A),
        )
        .expect_err("执行方不能指派");
    assert_eq!(error.code(), "FORUM_NOT_MODERATOR");

    let error = forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::Rejected).note("不该修"),
        )
        .expect_err("执行方不能拒单");
    assert_eq!(error.code(), "FORUM_CLOSE_FORBIDDEN");
}

#[test]
fn reporter_can_reject_own_issue() {
    let forum = Forum::new(3600.0);
    let thread = forum
        .open_thread(&moderator(), "子代理开单", "run-1")
        .unwrap();
    let issue = forum
        .open_issue(
            &task(TASK_A),
            &thread,
            NewIssue::new("返回空任务", "1. 超时后返回空", evidence()),
        )
        .unwrap();
    let status = forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::Rejected).note("复现后发现是上游配置问题"),
        )
        .expect("开单人可拒自己的单");
    assert_eq!(status, IssueStatus::Rejected);

    let other_thread = forum.open_thread(&moderator(), "另开", "run-1").unwrap();
    let stranger_issue = forum
        .open_issue(
            &moderator(),
            &other_thread,
            NewIssue::new("返回空任务", "1. 超时后返回空", evidence()),
        )
        .unwrap();
    let error = forum
        .transition(
            &task(TASK_B),
            &stranger_issue,
            Transition::new(IssueStatus::Rejected).note("不该修"),
        )
        .expect_err("非开单人不能拒单");
    assert_eq!(error.code(), "FORUM_CLOSE_FORBIDDEN");
}

#[test]
fn request_close_requires_fix_post() {
    let forum = Forum::new(3600.0);
    let (_, issue) = setup(&forum);
    assigned(&forum, &issue);

    let error = forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .expect_err("没有 fix 帖不能请求关闭");
    assert_eq!(error.code(), "FORUM_FIX_POST_REQUIRED");
}

#[test]
fn fix_post_by_stranger_does_not_count() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    assigned(&forum, &issue);
    forum
        .post(
            &task(TASK_B),
            &thread,
            PostKind::Fix,
            "不是我修的我却挂了 fix 帖",
            std::slice::from_ref(&issue),
        )
        .unwrap();
    let error = forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .expect_err("别人的 fix 帖不能当自己的交付");
    assert_eq!(error.code(), "FORUM_FIX_POST_REQUIRED");
}

#[test]
fn close_requires_pass_review() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    assigned(&forum, &issue);
    fix_post(&forum, &thread, &issue);
    forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .unwrap();

    let error = forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Closed).note("看着没问题"),
        )
        .expect_err("没有 review 帖不能关单");
    assert_eq!(error.code(), "FORUM_REVIEW_REQUIRED");

    review(&forum, &thread, &issue, "reject", &[]);
    let error = forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Closed).note("还是关掉"),
        )
        .expect_err("reject 的 review 不能当通过");
    assert_eq!(error.code(), "FORUM_REVIEW_REQUIRED");
}

#[test]
fn close_requires_every_checked_item() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    assigned(&forum, &issue);
    fix_post(&forum, &thread, &issue);
    forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .unwrap();

    review(&forum, &thread, &issue, "pass", &["1: 已返回 Err"]);
    let error = forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Closed).note("核过一条就关"),
        )
        .expect_err("两条要求只核一条不能关");
    assert_eq!(error.code(), "FORUM_REVIEW_CHECKED_INSUFFICIENT");
}

#[test]
fn reject_returns_to_fixing_and_keeps_history() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    assigned(&forum, &issue);
    fix_post(&forum, &thread, &issue);
    forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .unwrap();

    let before = forum.thread(&thread).unwrap();
    let posts_before = before.posts.len();
    let issues_before = before.issues.len();

    review(
        &forum,
        &thread,
        &issue,
        "reject",
        &["1: 只是把空分支改成 panic"],
    );
    let status = forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Fixing).note("退回返工"),
        )
        .expect("核对不通过应退回 fixing");
    assert_eq!(status, IssueStatus::Fixing);

    let after = forum.thread(&thread).unwrap();
    assert_eq!(after.posts.len(), posts_before + 1, "只多一条 review 帖");
    assert_eq!(after.issues.len(), issues_before, "退回不新开 Issue");
    assert_eq!(
        after.issues[0].assignee.as_deref(),
        Some(TASK_A),
        "指派保留"
    );
}

#[test]
fn terminal_issue_cannot_transition() {
    let forum = Forum::new(3600.0);
    let (_, issue) = setup(&forum);
    forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Rejected).note("不该修"),
        )
        .unwrap();
    let error = forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Assigned).assignee(TASK_A),
        )
        .expect_err("终态不能再迁移");
    assert_eq!(error.code(), "FORUM_ISSUE_TERMINAL");
}

#[test]
fn transitions_outside_the_table_are_rejected() {
    let forum = Forum::new(3600.0);
    let (_, issue) = setup(&forum);
    let error = forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Closed).note("跳过修复直接关"),
        )
        .expect_err("open → closed 不在表里");
    assert_eq!(error.code(), "FORUM_TRANSITION_INVALID");
}

#[test]
fn wontfix_needs_reason_and_can_be_reopened() {
    let forum = Forum::new(3600.0);
    let (_, issue) = setup(&forum);
    forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Assigned).assignee(TASK_A),
        )
        .unwrap();

    let error = forum
        .transition(&task(TASK_A), &issue, Transition::new(IssueStatus::Wontfix))
        .expect_err("wontfix 必须说明原因");
    assert_eq!(error.code(), "FORUM_RESOLUTION_REQUIRED");

    forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::Wontfix).note("在 30s 超时下本来就返回空，属预期"),
        )
        .expect("执行方可提 wontfix");

    let status = forum
        .transition(&moderator(), &issue, Transition::new(IssueStatus::Open))
        .expect("主代理复核后可重开");
    assert_eq!(status, IssueStatus::Open);
    let reopened = forum.issue(&issue).unwrap();
    assert!(reopened.assignee.is_none(), "重开后要重新指派");
    assert!(reopened.resolution.is_none(), "重开要清掉上次结论");
}

#[test]
fn assign_requires_assignee_and_note_on_close_states() {
    let forum = Forum::new(3600.0);
    let (_, issue) = setup(&forum);
    let error = forum
        .transition(&moderator(), &issue, Transition::new(IssueStatus::Assigned))
        .expect_err("指派必须给 assignee");
    assert_eq!(error.code(), "FORUM_ARGUMENT_INVALID");
}

#[test]
fn unknown_issue_reports_not_found() {
    let forum = Forum::new(3600.0);
    let error = forum
        .transition(
            &moderator(),
            "issue-thread-9-9",
            Transition::new(IssueStatus::Assigned).assignee(TASK_A),
        )
        .expect_err("不存在的单");
    assert_eq!(error.code(), "FORUM_ISSUE_NOT_FOUND");
}

#[test]
fn purge_expired_only_drops_closed_threads() {
    let forum = Forum::new(60.0);
    let open_thread = forum.open_thread(&moderator(), "进行中", "run-1").unwrap();
    let done_thread = forum.open_thread(&moderator(), "已结束", "run-1").unwrap();

    let issue = forum
        .open_issue(
            &moderator(),
            &done_thread,
            NewIssue::new("已修的问题", "1. 已修", evidence()),
        )
        .unwrap();
    let error = forum
        .close_thread(&moderator(), &done_thread, ThreadStatus::Resolved)
        .expect_err("还有未关单时不能 resolved");
    assert_eq!(error.code(), "FORUM_THREAD_HAS_OPEN_ISSUES");

    forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Rejected).note("确认不需要改"),
        )
        .unwrap();
    forum
        .close_thread(&moderator(), &done_thread, ThreadStatus::Resolved)
        .expect("Issue 全关后可以 resolved");

    let removed = forum.purge_expired(1.0e12);
    assert_eq!(removed, 1);
    assert!(forum.thread(&done_thread).is_none());
    assert!(
        forum.thread(&open_thread).is_some(),
        "进行中的 Thread 不能被清"
    );
}

#[test]
fn dispatch_rejects_cross_thread_and_unknown_issue_before_posting() {
    let forum = Forum::new(3600.0);
    let (thread_a, issue_a) = setup(&forum);
    let thread_b = forum
        .open_thread(&moderator(), "另一个 Thread", "run-1")
        .unwrap();

    let cross = json!({
        "thread_id": thread_b,
        "assignee": TASK_A,
        "reason": "跨帖指派",
        "issue_ids": [issue_a],
    });
    let error = forum
        .apply(&moderator(), ForumOp::Dispatch, &cross, "run-1")
        .expect_err("不属于本 Thread 的单不能派");
    assert_eq!(error.code(), "FORUM_THREAD_MISMATCH");
    assert!(
        forum.thread(&thread_b).unwrap().posts.is_empty(),
        "预校验失败不能留下 dispatch 帖"
    );

    let ghost = json!({
        "thread_id": thread_a,
        "assignee": TASK_A,
        "reason": "幽灵单",
        "issue_ids": ["issue-thread-9-9"],
    });
    let error = forum
        .apply(&moderator(), ForumOp::Dispatch, &ghost, "run-1")
        .expect_err("不存在的单不能派");
    assert_eq!(error.code(), "FORUM_ISSUE_NOT_FOUND");
}
