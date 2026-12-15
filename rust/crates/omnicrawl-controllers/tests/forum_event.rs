//! 收尾尾块 `<forum_event>`（阶段 B 步骤 6）：解析、剥离、落库。
//!
//! 这里锁三件事：只认包裹块（不碰 review 的裸 JSON）、块必须在末尾、超限整块丢弃。
//! 落库部分只验「谁有权写什么」已经被底层挡住，事件层不做第二套权限判断。

use omnicrawl_controllers::subagents::{
    parse_forum_event, Actor, Evidence, Forum, ForumEvent, ForumFinding, ForumFix, IssueStatus,
    NewIssue, Transition,
};
use serde_json::json;

const TASK_A: &str = "task-0123456789ab";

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
                ..NewIssue::new("轮询超时返回空", "1. 要给出 Err", evidence())
            },
        )
        .unwrap();
    forum
        .transition(
            &moderator(),
            &issue,
            Transition::new(IssueStatus::Assigned).assignee(TASK_A),
        )
        .unwrap();
    (thread, issue)
}

#[test]
fn parses_and_strips_tail_block() {
    let text = "改完了，见 diff。\n\n<forum_event>\n{\"fix\":{\"issue_id\":\"issue-1-1\",\"files\":[\"a.rs\"],\"verify\":\"cargo test\"}}\n</forum_event>";
    let (body, event) = parse_forum_event(text);
    assert_eq!(body, "改完了，见 diff。");
    let event = event.expect("合法块");
    assert_eq!(event.fix.as_ref().unwrap().issue_id, "issue-1-1");
    assert_eq!(event.fix.unwrap().files, vec!["a.rs".to_string()]);
}

#[test]
fn plain_text_without_block_is_untouched() {
    let text = "就是一段普通回复，没有任何块。";
    let (body, event) = parse_forum_event(text);
    assert_eq!(body, text);
    assert!(event.is_none());
}

#[test]
fn bare_review_json_is_not_an_event() {
    // review 角色的输出就是整段 JSON；把它当事件会把 findings 误开成单。
    let text = r#"{"findings":[{"title":"x","body":"y","evidence":{"code_location":"a.rs:1"}}]}"#;
    let (body, event) = parse_forum_event(text);
    assert_eq!(body, text);
    assert!(event.is_none());
}

#[test]
fn invalid_json_strips_block_but_drops_event() {
    let text = "正文\n<forum_event>{not json}</forum_event>";
    let (body, event) = parse_forum_event(text);
    assert_eq!(body, "正文");
    assert!(event.is_none());
}

#[test]
fn block_must_be_at_the_end() {
    let text = "引用了别人的格式：<forum_event>{\"request_close\":[\"issue-1-1\"]}</forum_event>\n后面还有正文";
    let (body, event) = parse_forum_event(text);
    assert_eq!(body, text);
    assert!(event.is_none());
}

#[test]
fn over_limit_findings_drop_whole_event() {
    let findings: Vec<_> = (0..5)
        .map(|index| {
            json!({
                "title": format!("问题{index}"),
                "body": "正文",
                "evidence": {"code_location": "a.rs:1"}
            })
        })
        .collect();
    let text = format!(
        "正文\n<forum_event>{}</forum_event>",
        json!({"findings": findings})
    );
    let (body, event) = parse_forum_event(&text);
    assert_eq!(body, "正文");
    assert!(event.is_none(), "超限应整块丢弃");
}

#[test]
fn finding_without_evidence_drops_event() {
    let text = r#"正文<forum_event>{"findings":[{"title":"t","body":"b"}]}</forum_event>"#;
    let (_, event) = parse_forum_event(text);
    assert!(event.is_none());
}

#[test]
fn applies_fix_and_moves_issue_to_pending_review() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    let event = ForumEvent {
        fix: Some(ForumFix {
            issue_id: issue.clone(),
            files: vec!["src/a.rs".to_string()],
            verify: "cargo test -p demo".to_string(),
        }),
        ..Default::default()
    };
    let notes = forum.apply_event(&task(TASK_A), &thread, &event);
    assert!(
        notes
            .iter()
            .any(|note| note.contains("fixed_pending_review")),
        "{notes:?}"
    );
    assert_eq!(
        forum.issue(&issue).unwrap().status,
        IssueStatus::FixedPendingReview
    );
}

#[test]
fn applies_wontfix_and_moves_issue_out_of_fixing() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    let text = format!(
        "<forum_event>{}</forum_event>",
        json!({"wontfix": {"issue_id": issue, "reason": "当前 HEAD 无法复现"}})
    );
    let (_, event) = parse_forum_event(&text);
    let event = event.expect("wontfix 事件应被解析");
    let notes = forum.apply_event(&task(TASK_A), &thread, &event);
    assert!(
        notes.iter().any(|note| note.contains("wontfix")),
        "{notes:?}"
    );
    assert_eq!(forum.issue(&issue).unwrap().status, IssueStatus::Wontfix);
}

#[test]
fn request_close_without_fix_post_is_reported_not_fatal() {
    let forum = Forum::new(3600.0);
    let (thread, issue) = setup(&forum);
    let event = ForumEvent {
        request_close: vec![issue.clone()],
        ..Default::default()
    };
    let notes = forum.apply_event(&task(TASK_A), &thread, &event);
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("请求关闭失败"), "{notes:?}");
    assert_eq!(forum.issue(&issue).unwrap().status, IssueStatus::Assigned);
}

#[test]
fn applies_findings_as_issues_with_evidence() {
    let forum = Forum::new(3600.0);
    let (thread, _) = setup(&forum);
    let event = ForumEvent {
        findings: vec![ForumFinding {
            title: "另一个空指针".to_string(),
            body: "在超时分支里".to_string(),
            severity: 3,
            evidence: evidence(),
        }],
        ..Default::default()
    };
    let notes = forum.apply_event(&task(TASK_A), &thread, &event);
    assert!(notes[0].starts_with("开单 issue-"), "{notes:?}");
    assert_eq!(forum.thread(&thread).unwrap().issues.len(), 2);
}

#[test]
fn event_from_subagent_cannot_open_thread_level_writes() {
    // 事件层没有 review / close 字段：主代理的动作不能借尾块提权。
    let text =
        r#"正文<forum_event>{"review":{"issue_id":"issue-1-1","verdict":"pass"}}</forum_event>"#;
    let (_, event) = parse_forum_event(text);
    assert!(event.is_none());
}
