//! 阶段 D 步骤 11：review 帖在写入前就被 schema 校验挡住。
//!
//! 阶段 A 只把关单校验；坏 review 帖会先落库、到关单才炸。这里验证工具入口
//! （`Forum::apply` 的 review 动作）在 post 之前就按 Issue 的 required_checks 拒绝，
//! 且失败后 Thread 里没有多出 review 帖。

use omnicrawl_controllers::subagents::{
    validate_review_post, Actor, Evidence, Forum, ForumOp, IssueStatus, NewIssue, PostKind,
    Transition,
};
use serde_json::json;

const TASK_A: &str = "task-0123456789ab";

fn moderator() -> Actor {
    Actor::Moderator
}

fn task(task_id: &str) -> Actor {
    Actor::Task(task_id.to_string())
}

fn setup(forum: &Forum) -> (String, String) {
    let thread = forum
        .open_thread(&moderator(), "review 校验", "run-1")
        .expect("thread");
    let issue = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue {
                severity: 1,
                ..NewIssue::new(
                    "两处要求",
                    "1. 超时返回 Err\n2. 补用例",
                    Evidence {
                        code_location: Some("rust/src/a.rs:10-20".to_string()),
                        ..Default::default()
                    },
                )
            },
        )
        .expect("issue");
    forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Assigned).assignee(TASK_A),
        )
        .expect("指派");
    forum
        .transition(&task(TASK_A), &issue, Transition::new(IssueStatus::Fixing))
        .expect("开始处理");
    forum
        .post(
            &task(TASK_A),
            &thread,
            PostKind::Fix,
            "改完",
            &[issue.clone()],
        )
        .expect("fix 帖");
    forum
        .transition(
            &task(TASK_A),
            &issue,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .expect("请求关闭");
    (thread, issue)
}

fn review_posts(forum: &Forum, thread: &str) -> usize {
    forum
        .thread(thread)
        .expect("thread")
        .posts
        .iter()
        .filter(|post| post.kind == PostKind::Review)
        .count()
}

fn apply_review(
    forum: &Forum,
    issue: &str,
    checked: &[&str],
    evidence: &[&str],
) -> Result<(), String> {
    let payload = json!({
        "issue_id": issue,
        "verdict": "pass",
        "checked": checked,
        "evidence": evidence,
    });
    forum
        .apply(&moderator(), ForumOp::Review, &payload, "run-1")
        .map(|_| ())
        .map_err(|error| error.code().to_string())
}

#[test]
fn insufficient_checked_is_rejected_before_posting() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);

    let error = apply_review(&forum, &issue, &["只核了一条"], &["cargo test"]).unwrap_err();
    assert_eq!(error, "FORUM_REVIEW_CHECKED_INSUFFICIENT");
    assert_eq!(review_posts(&forum, &thread), 0, "坏帖不应落库");
    assert_eq!(
        forum.issue(&issue).unwrap().status,
        IssueStatus::FixedPendingReview
    );
}

#[test]
fn missing_evidence_is_rejected_before_posting() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);

    let error = apply_review(&forum, &issue, &["1: 已改", "2: 已补"], &[]).unwrap_err();
    assert_eq!(error, "FORUM_EVIDENCE_REQUIRED");
    assert_eq!(review_posts(&forum, &thread), 0);
}

#[test]
fn complete_review_passes_and_posts() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);

    apply_review(
        &forum,
        &issue,
        &["1: 超时返回 Err", "2: 新增超时用例"],
        &["cargo test -p omnicrawl-controllers forum_state"],
    )
    .expect("完整 review 应通过");
    assert_eq!(review_posts(&forum, &thread), 1);
}

#[test]
fn reject_review_moves_issue_back_to_fixing_and_can_be_reassigned() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    let payload = json!({
        "issue_id": issue,
        "verdict": "reject",
        "checked": [],
        "evidence": ["复跑仍未返回 Err"],
    });

    let result = forum
        .apply(&moderator(), ForumOp::Review, &payload, "run-1")
        .expect("reject review 应落库并退回 fixing");
    assert_eq!(result["status"], "fixing");
    assert_eq!(review_posts(&forum, &thread), 1);
    assert_eq!(forum.issue(&issue).unwrap().status, IssueStatus::Fixing);

    // 退回后必须还有出口：改派新任务，而不是把单锁死在 fixing。
    forum
        .apply(
            &moderator(),
            ForumOp::Assign,
            &json!({"issue_id": issue, "assignee": TASK_A}),
            "run-1",
        )
        .expect("fixing 可以改派");
    assert_eq!(forum.issue(&issue).unwrap().status, IssueStatus::Assigned);
}

#[test]
fn moderator_reject_action_closes_issue_with_resolution() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);

    let result = forum
        .apply(
            &moderator(),
            ForumOp::Reject,
            &json!({"issue_id": issue, "resolution": "按设计不该修"}),
            "run-1",
        )
        .expect("主代理可以直接 reject");
    assert_eq!(result["status"], "rejected");
    let stored = forum.issue(&issue).unwrap();
    assert_eq!(stored.status, IssueStatus::Rejected);
    assert_eq!(stored.resolution.as_deref(), Some("按设计不该修"));
    assert_eq!(
        forum.thread(&thread).unwrap().status,
        omnicrawl_controllers::subagents::ThreadStatus::Open
    );
}

#[test]
fn non_json_review_is_argument_error() {
    let error = validate_review_post(&json!("已核对"), 2).unwrap_err();
    assert_eq!(error.code(), "FORUM_ARGUMENT_INVALID");
}

#[test]
fn reject_allows_empty_checked_but_needs_evidence() {
    let payload = json!({
        "issue_id": "issue-1-1",
        "verdict": "reject",
        "checked": [],
        "evidence": ["复跑仍未返回 Err"],
    });
    let review = validate_review_post(&payload, 2).expect("reject 允许 checked 为空");
    assert!(review.checked.is_empty());
}
