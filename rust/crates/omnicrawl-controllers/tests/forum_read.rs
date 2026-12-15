//! 阶段 C：`thread_read` 只读视图与 `fix` 角色的权限收窄。
//!
//! 两条线各自锁一个事实：子代理只看得到未关单、且自己的单被标出来；`fix` 模板点名要的
//! 工具能进子回合，而递归调度与 `ask_user` 一个都进不来。

use omnicrawl_controllers::subagents::{
    parse_agent_definition, select_profile_tools, thread_read_view, Actor, Evidence, Forum,
    ForumOp, IssueStatus, NewIssue, ThreadStatus, Transition,
};
use serde_json::json;
use std::path::Path;

const TASK_A: &str = "task-0123456789ab";
const TASK_B: &str = "task-ba9876543210";

fn evidence() -> Evidence {
    Evidence {
        code_location: Some("rust/src/a.rs:10-20".to_string()),
        ..Default::default()
    }
}

fn forum_with_issues() -> (Forum, String) {
    let forum = Forum::new(3600.0);
    let thread = forum
        .open_thread(&Actor::Moderator, "修轮询", "run-1")
        .unwrap();
    for (title, severity) in [("空任务", 1u8), ("日志缺失", 3u8)] {
        forum
            .open_issue(
                &Actor::Moderator,
                &thread,
                NewIssue {
                    severity,
                    ..NewIssue::new(title, "1. 复现", evidence())
                },
            )
            .unwrap();
    }
    // 第二张单指派给 B，未关；A 只领第一张。
    let issue_b = forum.thread(&thread).unwrap().issues[1].id.clone();
    forum
        .transition(
            &Actor::Moderator,
            &issue_b,
            Transition::new(IssueStatus::Assigned).assignee(TASK_B),
        )
        .unwrap();
    (forum, thread)
}

#[test]
fn view_keeps_only_open_issues_and_marks_mine() {
    let (forum, thread) = forum_with_issues();
    let thread = forum.thread(&thread).unwrap();
    let view = thread_read_view(&thread, TASK_B, 20);
    assert_eq!(view["items"].as_array().unwrap().len(), 2);
    assert_eq!(view["mine"], serde_json::json!([view["mine"][0].clone()]));
    // 按 severity 升序：P1 在前，P3 在后。
    assert_eq!(view["items"][0]["severity"], 1);
    assert_eq!(view["items"][1]["severity"], 3);
    let mine_flags: Vec<bool> = view["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["mine"].as_bool().unwrap())
        .collect();
    assert_eq!(mine_flags, vec![false, true], "只有 B 名下的单标 mine");
}

#[test]
fn view_truncates_after_limit() {
    let (forum, thread) = forum_with_issues();
    let thread = forum.thread(&thread).unwrap();
    let view = thread_read_view(&thread, TASK_A, 1);
    assert_eq!(view["items"].as_array().unwrap().len(), 1);
    assert_eq!(view["truncated"], true);
}

#[test]
fn view_ignores_closed_issues() {
    let (forum, thread) = forum_with_issues();
    let thread_handle = forum.thread(&thread).unwrap();
    let first = thread_handle.issues[0].id.clone();
    forum
        .transition(
            &Actor::Moderator,
            &first,
            Transition::new(IssueStatus::Rejected).note("不是问题"),
        )
        .unwrap();
    let view = thread_read_view(&forum.thread(&thread).unwrap(), TASK_A, 20);
    assert_eq!(view["items"].as_array().unwrap().len(), 1);
    assert!(view["mine"].as_array().unwrap().is_empty());
}

#[test]
fn mine_issue_digest_carries_body_and_resolution() {
    let (forum, thread) = forum_with_issues();
    let thread = forum.thread(&thread).unwrap();
    let view = thread_read_view(&thread, TASK_B, 20);
    let mine = view["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["mine"].as_bool() == Some(true))
        .expect("B 名下的单");
    assert_eq!(mine["body"], "1. 复现");
    assert!(mine.get("evidence").is_some());
}

#[test]
fn read_action_returns_issue_details_and_recent_posts() {
    let (forum, thread) = forum_with_issues();
    let first = forum.thread(&thread).unwrap().issues[0].id.clone();
    forum
        .apply(
            &Actor::Moderator,
            ForumOp::Read,
            &json!({"issue_id": first}),
            "run-1",
        )
        .expect("按 issue 读取");

    let value = forum
        .apply(
            &Actor::Moderator,
            ForumOp::Read,
            &json!({"thread_id": thread, "limit": 10}),
            "run-1",
        )
        .expect("按 thread 读取");
    let detail = &value["thread"];
    assert_eq!(detail["issues"].as_array().unwrap().len(), 2);
    assert_eq!(detail["posts"].as_array().unwrap().len(), 0);
    assert_eq!(detail["open_count"], 2);
}

#[test]
fn close_thread_action_accepts_abandoned() {
    let (forum, thread) = forum_with_issues();
    let value = forum
        .apply(
            &Actor::Moderator,
            ForumOp::CloseThread,
            &json!({"thread_id": thread, "status": "abandoned"}),
            "run-1",
        )
        .expect("放弃 Thread");
    assert_eq!(value["status"], "abandoned");
    assert_eq!(
        forum.thread(&thread).unwrap().status,
        ThreadStatus::Abandoned
    );
}

fn fix_template_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/templates/subagents/fix.md")
}

#[test]
fn fix_template_parses_with_expected_profile() {
    let definition = parse_agent_definition(&fix_template_path(), "builtin").expect("解析 fix.md");
    assert_eq!(definition.name, "fix");
    assert_eq!(definition.permission_mode, "standard");
    assert_eq!(definition.isolation, "worktree");
    assert!(definition.tools.iter().any(|name| name == "thread_read"));
    assert!(!definition.tools.iter().any(|name| name == "ask_user"));
    assert!(!definition
        .tools
        .iter()
        .any(|name| name.starts_with("subagent_")));
}

/// 父代理不声明 `thread_read` 时，角色仍应拿到它；写入与递归调度同时被收窄。
#[test]
fn fix_selection_injects_thread_read_without_parent_declaration() {
    let definition = parse_agent_definition(&fix_template_path(), "builtin").expect("解析 fix.md");
    let parent: Vec<String> = [
        "list",
        "find",
        "read",
        "read_image",
        "grep",
        "write_file",
        "Edit_file",
        "bash",
        "powershell",
        "ask_user",
        "subagent_run",
        "subagent_list",
        "monitor",
        "memory_write",
    ]
    .iter()
    .map(|name| (*name).to_string())
    .collect();
    let selection = select_profile_tools(&definition, &parent, &[]);
    assert!(selection.names.iter().any(|name| name == "thread_read"));
    assert!(!selection.names.iter().any(|name| name == "ask_user"));
    assert!(!selection
        .names
        .iter()
        .any(|name| name.starts_with("subagent_")));
    assert!(!selection.names.iter().any(|name| name == "memory_write"));
    assert!(selection.names.iter().any(|name| name == "write_file"));
}
