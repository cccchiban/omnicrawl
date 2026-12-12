//! 阶段 D 步骤 10：层级一结构核对的五组用例。
//!
//! 结构核对只回答「这张单子真的对应一次改动吗」，不判断改动质量：
//! 归属（谁发的、挂在哪张单上）、范围（声明文件 == 实际 diff）、定位（Issue 指的文件被碰过）。

use omnicrawl_controllers::subagents::{
    structural_check, Actor, DiffFacts, Evidence, Forum, Issue, IssueStatus, NewIssue, Post,
    PostKind, Transition, FIX_LOCATION_UNTOUCHED, FIX_NOT_ASSIGNEE, FIX_SCOPE_MISMATCH,
};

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

/// 建 Thread + 一张 Issue，指派给 TASK_A 并进入 fixing。
fn setup(forum: &Forum) -> (String, String) {
    let thread = forum
        .open_thread(&moderator(), "结构核对", "run-1")
        .expect("thread");
    let issue = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue {
                severity: 1,
                ..NewIssue::new(
                    "超时后返回空任务",
                    "1. 超时后返回 Err\n2. 补一条用例",
                    evidence(),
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
    (thread, issue)
}

fn post_fix(forum: &Forum, thread: &str, issue: &str, files: &[&str]) -> String {
    let files: Vec<String> = files.iter().map(|file| (*file).to_string()).collect();
    forum
        .post_with_files(
            &task(TASK_A),
            thread,
            PostKind::Fix,
            "改动完成",
            &[issue.to_string()],
            &files,
        )
        .expect("fix 帖")
}

fn last_fix(forum: &Forum, thread: &str) -> Post {
    forum
        .thread(thread)
        .expect("thread")
        .posts
        .into_iter()
        .rev()
        .find(|post| post.kind == PostKind::Fix)
        .expect("fix 帖")
}

fn codes(issue: &Issue, post: Option<&Post>, facts: &DiffFacts) -> Vec<&'static str> {
    structural_check(issue, post, facts)
        .into_iter()
        .map(|violation| violation.code)
        .collect()
}

#[test]
fn pass_when_scope_and_location_match() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    post_fix(&forum, &thread, &issue_id, &["rust/src/a.rs"]);
    let issue = forum.issue(&issue_id).unwrap();
    let post = last_fix(&forum, &thread);

    let facts = DiffFacts::new(vec!["rust/src/a.rs".to_string()]);
    assert!(structural_check(&issue, Some(&post), &facts).is_empty());
}

#[test]
fn missing_fix_post_is_not_assignee() {
    let forum = Forum::new(3600.0);
    let (_thread, issue_id) = setup(&forum);
    let issue = forum.issue(&issue_id).unwrap();

    assert_eq!(
        codes(&issue, None, &DiffFacts::unknown()),
        vec![FIX_NOT_ASSIGNEE]
    );
}

#[test]
fn fix_from_other_task_is_not_assignee() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    forum
        .post(
            &task(TASK_B),
            &thread,
            PostKind::Fix,
            "我也改了",
            &[issue_id.clone()],
        )
        .expect("别人的 fix 帖");
    let issue = forum.issue(&issue_id).unwrap();
    let post = last_fix(&forum, &thread);

    let violations = structural_check(&issue, Some(&post), &DiffFacts::unknown());
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].code, FIX_NOT_ASSIGNEE);
    assert!(violations[0].detail.contains(TASK_B));
}

#[test]
fn scope_expanded_flags_extra_files() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    post_fix(&forum, &thread, &issue_id, &["rust/src/a.rs"]);
    let issue = forum.issue(&issue_id).unwrap();
    let post = last_fix(&forum, &thread);

    let facts = DiffFacts::new(vec![
        "rust/src/a.rs".to_string(),
        "rust/src/b.rs".to_string(),
    ]);
    let violations = structural_check(&issue, Some(&post), &facts);
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].code, FIX_SCOPE_MISMATCH);
    assert!(violations[0].detail.contains("改了但没声明"));
    assert!(violations[0].detail.contains("rust/src/b.rs"));
}

#[test]
fn scope_shrunk_flags_missing_files() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    post_fix(
        &forum,
        &thread,
        &issue_id,
        &["rust/src/a.rs", "rust/src/b.rs"],
    );
    let issue = forum.issue(&issue_id).unwrap();
    let post = last_fix(&forum, &thread);

    let facts = DiffFacts::new(vec!["rust/src/a.rs".to_string()]);
    let violations = structural_check(&issue, Some(&post), &facts);
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].code, FIX_SCOPE_MISMATCH);
    assert!(violations[0].detail.contains("声明了但没改"));
    assert!(violations[0].detail.contains("rust/src/b.rs"));
}

#[test]
fn location_untouched_when_diff_misses_issue_file() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    post_fix(&forum, &thread, &issue_id, &["rust/src/b.rs"]);
    let issue = forum.issue(&issue_id).unwrap();
    let post = last_fix(&forum, &thread);

    let facts = DiffFacts::new(vec!["rust/src/b.rs".to_string()]);
    let violations = structural_check(&issue, Some(&post), &facts);
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].code, FIX_LOCATION_UNTOUCHED);
    assert!(violations[0].detail.contains("rust/src/a.rs"));
}

#[test]
fn unknown_facts_skip_scope_and_location() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    post_fix(&forum, &thread, &issue_id, &["rust/src/a.rs"]);
    let issue = forum.issue(&issue_id).unwrap();
    let post = last_fix(&forum, &thread);

    // 没有 baseline：不判范围，也不判定位。
    assert!(structural_check(&issue, Some(&post), &DiffFacts::unknown()).is_empty());
}

#[test]
fn absolute_path_covers_relative_location() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    post_fix(&forum, &thread, &issue_id, &["rust/src/a.rs"]);
    let issue = forum.issue(&issue_id).unwrap();
    let post = last_fix(&forum, &thread);

    let facts = DiffFacts::new(vec!["D:/repo/rust/src/a.rs".to_string()]);
    // 范围会因为路径形态不同而报警，但定位检查必须认出是同一个文件。
    let codes = codes(&issue, Some(&post), &facts);
    assert!(!codes.contains(&FIX_LOCATION_UNTOUCHED));
}
