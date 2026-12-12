//! 论坛的数据模型、投影与工具入口契约（阶段 A 步骤 1 / 3 / 4）。

use omnicrawl_controllers::subagents::{
    issue_digest, thread_snapshot, thread_summary, validate_forum_op, Actor, Evidence, Forum,
    ForumOp, IssueStatus, NewIssue, PostKind, Transition, MAX_BODY_CHARS, MAX_ISSUES_PER_THREAD,
    MAX_ISSUE_TITLE_CHARS, MAX_POSTS_PER_THREAD,
};
use serde_json::json;

const TASK_A: &str = "task-0123456789ab";
const TASK_B: &str = "task-ba9876543210";

fn forum() -> Forum {
    Forum::new(3600.0)
}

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

fn open_issue(forum: &Forum, thread_id: &str) -> String {
    forum
        .open_issue(
            &moderator(),
            thread_id,
            NewIssue {
                severity: 1,
                ..NewIssue::new(
                    "轮询在超时后返回空任务",
                    "1. 复现：worker 在 30s 后仍返回空\n2. 期望：返回 Err",
                    evidence(),
                )
            },
        )
        .expect("开单")
}

#[test]
fn thread_and_issue_ids_are_monotonic() {
    let forum = forum();
    let first = forum.open_thread(&moderator(), "线程一", "run-1").unwrap();
    let second = forum.open_thread(&moderator(), "线程二", "run-1").unwrap();
    assert_eq!(first, "thread-1");
    assert_eq!(second, "thread-2");

    let issue_a = open_issue(&forum, &first);
    let issue_b = open_issue(&forum, &first);
    let other_thread_issue = open_issue(&forum, &second);
    assert_eq!(issue_a, "issue-thread-1-1");
    assert_eq!(issue_b, "issue-thread-1-2");
    assert_eq!(other_thread_issue, "issue-thread-2-1");
}

#[test]
fn only_moderator_can_open_thread() {
    let forum = forum();
    let error = forum
        .open_thread(&task(TASK_A), "子代理开帖", "run-1")
        .expect_err("子代理不能开 Thread");
    assert_eq!(error.code(), "FORUM_NOT_MODERATOR");
}

#[test]
fn issue_limit_is_enforced_instead_of_truncated() {
    let forum = forum();
    let thread = forum.open_thread(&moderator(), "上限", "run-1").unwrap();
    for index in 0..MAX_ISSUES_PER_THREAD {
        forum
            .open_issue(
                &moderator(),
                &thread,
                NewIssue {
                    required_checks: Some(1),
                    ..NewIssue::new(&format!("第 {index} 张单"), "正文", evidence())
                },
            )
            .expect("未到上限");
    }
    let error = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue::new("超出的单", "正文", evidence()),
        )
        .expect_err("应当到上限");
    assert_eq!(error.code(), "FORUM_LIMIT_REACHED");
    assert_eq!(
        forum.thread(&thread).unwrap().issues.len(),
        MAX_ISSUES_PER_THREAD
    );
}

#[test]
fn post_limit_is_enforced() {
    let forum = forum();
    let thread = forum
        .open_thread(&moderator(), "帖子上限", "run-1")
        .unwrap();
    for index in 0..MAX_POSTS_PER_THREAD {
        forum
            .post(
                &moderator(),
                &thread,
                PostKind::Note,
                &format!("第 {index} 条"),
                &[],
            )
            .expect("未到上限");
    }
    let error = forum
        .post(&moderator(), &thread, PostKind::Note, "超出的一条", &[])
        .expect_err("应当到上限");
    assert_eq!(error.code(), "FORUM_LIMIT_REACHED");
}

#[test]
fn body_is_redacted_before_storage() {
    let forum = forum();
    let thread = forum.open_thread(&moderator(), "脱敏", "run-1").unwrap();
    forum
        .post(
            &moderator(),
            &thread,
            PostKind::Note,
            "复现命令：export api_key = \"sk-live-9f3a2b\" 后再跑",
            &[],
        )
        .unwrap();
    let stored = &forum.thread(&thread).unwrap().posts[0].body;
    assert!(
        !stored.contains("sk-live-9f3a2b"),
        "凭据不能进论坛：{stored}"
    );
    assert!(stored.contains("***"), "应保留键名并打码：{stored}");
}

#[test]
fn body_is_clamped_to_budget() {
    let forum = forum();
    let thread = forum.open_thread(&moderator(), "截断", "run-1").unwrap();
    let long = "很".repeat(MAX_BODY_CHARS + 50);
    forum
        .post(&moderator(), &thread, PostKind::Note, &long, &[])
        .unwrap();
    let stored = &forum.thread(&thread).unwrap().posts[0].body;
    assert_eq!(stored.chars().count(), MAX_BODY_CHARS);
    assert!(stored.ends_with('…'));
}

#[test]
fn issue_title_must_be_bounded_and_imperative() {
    let forum = forum();
    let thread = forum
        .open_thread(&moderator(), "标题规则", "run-1")
        .unwrap();

    let too_long = "长".repeat(MAX_ISSUE_TITLE_CHARS + 1);
    let error = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue::new(&too_long, "正文", evidence()),
        )
        .expect_err("超长标题应被拒");
    assert_eq!(error.code(), "FORUM_ARGUMENT_INVALID");

    let error = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue::new("这里为什么会返回空？", "正文", evidence()),
        )
        .expect_err("问句标题应被拒");
    assert_eq!(error.code(), "FORUM_ARGUMENT_INVALID");
    assert!(error.message().contains("陈述句"));
}

#[test]
fn issue_requires_actionable_evidence() {
    let forum = forum();
    let thread = forum
        .open_thread(&moderator(), "证据规则", "run-1")
        .unwrap();
    let narrative = Evidence {
        detail: Some("我觉得这里有问题".to_string()),
        ..Default::default()
    };
    let error = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue::new("X 有问题", "正文", narrative),
        )
        .expect_err("纯叙述应被拒");
    assert_eq!(error.code(), "FORUM_EVIDENCE_REQUIRED");

    let with_command = Evidence {
        command: Some("cargo test -p omnicrawl-controllers forum".to_string()),
        ..Default::default()
    };
    forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue::new("X 有问题", "正文", with_command),
        )
        .expect("有可复算命令可以开单");
}

#[test]
fn severity_must_be_in_range() {
    let forum = forum();
    let thread = forum.open_thread(&moderator(), "优先级", "run-1").unwrap();
    let error = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue {
                severity: 4,
                ..NewIssue::new("越界优先级", "正文", evidence())
            },
        )
        .expect_err("severity 4 应被拒");
    assert_eq!(error.code(), "FORUM_ARGUMENT_INVALID");
}

#[test]
fn required_checks_follow_body_numbering() {
    let forum = forum();
    let thread = forum
        .open_thread(&moderator(), "核对条数", "run-1")
        .unwrap();
    let numbered = open_issue(&forum, &thread);
    assert_eq!(forum.issue(&numbered).unwrap().required_checks, 2);

    let single = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue::new("没有编号的要求", "只要这条不再成立", evidence()),
        )
        .unwrap();
    assert_eq!(forum.issue(&single).unwrap().required_checks, 1);
}

#[test]
fn summary_only_contains_open_issues() {
    let forum = forum();
    let thread = forum.open_thread(&moderator(), "摘要", "run-1").unwrap();
    let closed = open_issue(&forum, &thread);
    let open = open_issue(&forum, &thread);
    forum
        .transition(
            &moderator(),
            &closed,
            Transition::new(IssueStatus::Rejected).note("与当前设计冲突，不做"),
        )
        .unwrap();

    let summary = thread_summary(&forum.thread(&thread).unwrap(), 4000);
    let ids: Vec<String> = summary["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, vec![open]);
    assert_eq!(summary["open_count"], json!(1));
    assert_eq!(summary["closed_count"], json!(1));
    assert_eq!(summary["truncated"], json!(false));
}

#[test]
fn summary_respects_budget_and_reports_truncation() {
    let forum = forum();
    let thread = forum.open_thread(&moderator(), "预算", "run-1").unwrap();
    for index in 0..6 {
        forum
            .open_issue(
                &moderator(),
                &thread,
                NewIssue {
                    required_checks: Some(1),
                    ..NewIssue::new(
                        &format!("第 {index} 张单：某个具体的空指针解引用"),
                        "正文",
                        Evidence {
                            code_location: Some(
                                "rust/src/very_long_module_name.rs:100-220".to_string(),
                            ),
                            ..Default::default()
                        },
                    )
                },
            )
            .unwrap();
    }
    let summary = thread_summary(&forum.thread(&thread).unwrap(), 200);
    let shown = summary["issues"].as_array().unwrap().len();
    assert!(shown < 6, "预算 200 应装不下 6 张单，实际 {shown}");
    assert_eq!(summary["truncated"], json!(true));
    assert_eq!(summary["open_count"], json!(6));
}

#[test]
fn snapshot_lists_only_my_open_issues() {
    let forum = forum();
    let thread = forum.open_thread(&moderator(), "注入", "run-1").unwrap();
    let mine = open_issue(&forum, &thread);
    let other = open_issue(&forum, &thread);
    forum
        .transition(
            &moderator(),
            &mine,
            Transition::new(IssueStatus::Assigned).assignee(TASK_A),
        )
        .unwrap();
    forum
        .transition(
            &moderator(),
            &other,
            Transition::new(IssueStatus::Assigned).assignee(TASK_B),
        )
        .unwrap();
    forum
        .post(
            &moderator(),
            &thread,
            PostKind::Dispatch,
            "只改 a.rs，不要动测试",
            &[],
        )
        .unwrap();

    let snapshot = thread_snapshot(&forum.thread(&thread).unwrap(), TASK_A);
    assert!(snapshot.contains(&mine));
    assert!(!snapshot.contains(&other));
    assert!(snapshot.contains("职责边界：只改 a.rs"));
    assert!(snapshot.starts_with("<thread id=\"thread-1\""));
    assert!(snapshot.ends_with("</thread>"));
}

#[test]
fn digest_marks_assignee_and_clamps_location() {
    let forum = forum();
    let thread = forum.open_thread(&moderator(), "投影", "run-1").unwrap();
    let issue_id = open_issue(&forum, &thread);
    forum
        .transition(
            &moderator(),
            &issue_id,
            Transition::new(IssueStatus::Assigned).assignee(TASK_A),
        )
        .unwrap();
    let issue = forum.issue(&issue_id).unwrap();
    let digest = issue_digest(&issue, Some(TASK_A));
    assert_eq!(digest["mine"], json!(true));
    assert_eq!(digest["assignee"], json!(TASK_A));
    assert_eq!(digest["severity"], json!(1));
    assert_eq!(issue_digest(&issue, Some(TASK_B))["mine"], json!(false));
}

#[test]
fn ops_reject_unknown_fields_and_wrong_actor() {
    let payload = json!({"title": "开个帖", "extra": 1});
    let error = validate_forum_op(&ForumOp::OpenThread, &moderator(), &payload).unwrap();
    assert_eq!(error.0, "FORUM_PERMISSION_DENIED");
    assert!(error.1.contains("extra"));

    let payload = json!({"title": "子代理开帖"});
    let error = validate_forum_op(&ForumOp::OpenThread, &task(TASK_A), &payload).unwrap();
    assert_eq!(error.0, "FORUM_NOT_MODERATOR");

    let payload = json!({"thread_id": "thread-1", "issue_id": "issue-thread-1-1", "files": ["a.rs"], "verify": "cargo test"});
    let error = validate_forum_op(&ForumOp::Fix, &moderator(), &payload).unwrap();
    assert_eq!(error.0, "FORUM_PERMISSION_DENIED");
}

#[test]
fn finding_op_requires_evidence_and_statement_title() {
    let no_evidence = json!({
        "thread_id": "thread-1",
        "title": "轮询返回空",
        "body": "正文"
    });
    let error = validate_forum_op(&ForumOp::Finding, &task(TASK_A), &no_evidence).unwrap();
    assert_eq!(error.0, "FORUM_EVIDENCE_REQUIRED");

    let question = json!({
        "thread_id": "thread-1",
        "title": "为什么会返回空？",
        "body": "正文",
        "evidence": {"code_location": "a.rs:1"}
    });
    let error = validate_forum_op(&ForumOp::Finding, &task(TASK_A), &question).unwrap();
    assert_eq!(error.0, "FORUM_ARGUMENT_INVALID");

    let ok = json!({
        "thread_id": "thread-1",
        "title": "轮询在超时后返回空任务",
        "body": "1. 30s 后仍返回空",
        "severity": 1,
        "evidence": {"code_location": "a.rs:1", "command": "cargo test"}
    });
    assert!(validate_forum_op(&ForumOp::Finding, &task(TASK_A), &ok).is_none());
}

#[test]
fn assignee_must_look_like_a_task_id() {
    let payload = json!({"issue_id": "issue-thread-1-1", "assignee": "task-XYZ"});
    let error = validate_forum_op(&ForumOp::Assign, &moderator(), &payload).unwrap();
    assert_eq!(error.0, "FORUM_ARGUMENT_INVALID");

    let payload = json!({"issue_id": "issue-thread-1-1", "assignee": TASK_A});
    assert!(validate_forum_op(&ForumOp::Assign, &moderator(), &payload).is_none());
}

#[test]
fn review_op_requires_checked_when_passing() {
    let pass_without_checked = json!({
        "issue_id": "issue-thread-1-1",
        "verdict": "pass",
        "checked": [],
        "evidence": ["cargo test 通过"]
    });
    let error = validate_forum_op(&ForumOp::Review, &moderator(), &pass_without_checked).unwrap();
    assert_eq!(error.0, "FORUM_REVIEW_CHECKED_MISSING");

    let pass_without_evidence = json!({
        "issue_id": "issue-thread-1-1",
        "verdict": "pass",
        "checked": ["1: 已修"],
        "evidence": []
    });
    let error = validate_forum_op(&ForumOp::Review, &moderator(), &pass_without_evidence).unwrap();
    assert_eq!(error.0, "FORUM_EVIDENCE_REQUIRED");

    let reject = json!({
        "issue_id": "issue-thread-1-1",
        "verdict": "reject",
        "evidence": ["a.rs:10 仍是原逻辑"]
    });
    assert!(validate_forum_op(&ForumOp::Review, &moderator(), &reject).is_none());
}

#[test]
fn dispatch_requires_reason_and_non_empty_issue_ids() {
    let missing_reason = json!({"thread_id": "thread-1", "assignee": TASK_A});
    let error = validate_forum_op(&ForumOp::Dispatch, &moderator(), &missing_reason).unwrap();
    assert_eq!(error.0, "FORUM_ARGUMENT_INVALID");

    // 阶段 E 步骤 14：空派发没有意义，issue_ids 必须有单。
    let empty_issue_ids = json!({
        "thread_id": "thread-1",
        "assignee": TASK_A,
        "reason": "首次派发，无需复用",
        "issue_ids": []
    });
    let error = validate_forum_op(&ForumOp::Dispatch, &moderator(), &empty_issue_ids).unwrap();
    assert_eq!(error.0, "FORUM_ARGUMENT_INVALID");

    let valid = json!({
        "thread_id": "thread-1",
        "assignee": TASK_A,
        "reason": "首次派发，无需复用",
        "issue_ids": ["issue-thread-1-1"],
        "baseline": {"head": "8be0b25e", "dirty": []}
    });
    assert!(validate_forum_op(&ForumOp::Dispatch, &moderator(), &valid).is_none());
}
