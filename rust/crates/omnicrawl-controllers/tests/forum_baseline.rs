//! 阶段 E 步骤 14：dispatch 帖强制字段与 baseline 落库。
//!
//! shared 工作区（`BaselinePolicy::Required`）缺 baseline 直接拒；worktree 可空
//! （隔离树本身就是基线）。dirty 由 git 侧按 `.gitignore` 过滤后再传进来。

use omnicrawl_controllers::subagents::{
    validate_forum_op, Actor, Baseline, BaselinePolicy, Evidence, Forum, ForumOp, IssueStatus,
    NewIssue, PostKind,
};
use serde_json::json;

const TASK_A: &str = "task-0123456789ab";

fn moderator() -> Actor {
    Actor::Moderator
}

fn setup(forum: &Forum) -> (String, String) {
    let thread = forum
        .open_thread(&moderator(), "派发基线", "run-1")
        .expect("thread");
    let issue = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue {
                severity: 2,
                ..NewIssue::new(
                    "补超时处理",
                    "1. 超时返回 Err",
                    Evidence {
                        code_location: Some("rust/src/a.rs:10-20".to_string()),
                        ..Default::default()
                    },
                )
            },
        )
        .expect("issue");
    (thread, issue)
}

fn dispatch(forum: &Forum, thread: &str, issue: &str, policy: BaselinePolicy, body: serde_json::Value) -> Result<serde_json::Value, String> {
    let payload = json!({
        "thread_id": thread,
        "assignee": TASK_A,
        "reason": "只有它在改 a.rs，复用它",
        "issue_ids": [issue],
        "baseline": body,
    });
    forum
        .apply_with_baseline_policy(&moderator(), ForumOp::Dispatch, &payload, "run-1", policy)
        .map_err(|error| error.code().to_string())
}

fn dispatch_posts(forum: &Forum, thread: &str) -> Vec<omnicrawl_controllers::subagents::Post> {
    forum
        .thread(thread)
        .expect("thread")
        .posts
        .into_iter()
        .filter(|post| post.kind == PostKind::Dispatch)
        .collect()
}

#[test]
fn shared_without_baseline_is_rejected() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);

    let error = dispatch(
        &forum,
        &thread,
        &issue,
        BaselinePolicy::Required,
        serde_json::Value::Null,
    )
    .unwrap_err();
    assert_eq!(error, "FORUM_BASELINE_REQUIRED");
    assert!(dispatch_posts(&forum, &thread).is_empty(), "坏派发不应落帖");
    assert_eq!(forum.issue(&issue).unwrap().status, IssueStatus::Open);
}

#[test]
fn worktree_allows_empty_baseline() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);

    dispatch(
        &forum,
        &thread,
        &issue,
        BaselinePolicy::Optional,
        serde_json::Value::Null,
    )
    .expect("worktree 可空");
    let posts = dispatch_posts(&forum, &thread);
    assert_eq!(posts.len(), 1);
    let payload = posts[0].dispatch.as_ref().expect("结构化 dispatch");
    assert!(payload.baseline.is_none());
    assert_eq!(payload.assignee, TASK_A);
    assert_eq!(payload.issue_ids, vec![issue.clone()]);
    assert_eq!(forum.issue(&issue).unwrap().status, IssueStatus::Assigned);
}

#[test]
fn baseline_is_stored_and_normalized() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);

    dispatch(
        &forum,
        &thread,
        &issue,
        BaselinePolicy::Required,
        json!({
            "head": "8be0b25e",
            "dirty": [".\\rust\\src\\b.rs", "rust/src/a.rs", "rust/src/a.rs"],
        }),
    )
    .expect("带基线派发");

    let posts = dispatch_posts(&forum, &thread);
    let baseline = posts[0]
        .dispatch
        .as_ref()
        .and_then(|payload| payload.baseline.as_ref())
        .expect("baseline");
    assert_eq!(baseline.head, "8be0b25e");
    assert_eq!(baseline.dirty, vec!["rust/src/a.rs", "rust/src/b.rs"]);
}

#[test]
fn baseline_head_must_not_be_empty() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);

    let error = dispatch(
        &forum,
        &thread,
        &issue,
        BaselinePolicy::Required,
        json!({"head": "  ", "dirty": []}),
    )
    .unwrap_err();
    assert_eq!(error, "FORUM_ARGUMENT_INVALID");
}

#[test]
fn empty_issue_ids_is_rejected() {
    let forum = Forum::new(3600.0);
    let (thread, _issue) = setup(&forum);
    let payload = json!({
        "thread_id": thread,
        "assignee": TASK_A,
        "reason": "空派发",
        "issue_ids": [],
    });
    let (code, message) = validate_forum_op(&ForumOp::Dispatch, &moderator(), &payload)
        .expect("应被拒");
    assert_eq!(code, "FORUM_ARGUMENT_INVALID");
    assert!(message.contains("issue_ids"));
}

#[test]
fn baseline_parse_rejects_non_object() {
    let error = Baseline::parse(&json!("head")).unwrap_err();
    assert_eq!(error.code(), "FORUM_ARGUMENT_INVALID");
}
