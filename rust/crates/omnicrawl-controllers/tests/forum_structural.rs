//! 阶段 D 步骤 10：层级一结构核对的五组用例。
//!
//! 结构核对只回答「这张单子真的对应一次改动吗」，不判断改动质量：
//! 归属（谁发的、挂在哪张单上）、范围（声明文件 == 实际 diff）、定位（Issue 指的文件被碰过）。

use omnicrawl_controllers::subagents::{
    structural_check, Actor, DiffFacts, Evidence, Forum, ForumEvent, ForumFix, ForumOp, Issue,
    IssueStatus, NewIssue, Post, PostKind, Transition, FIX_LOCATION_UNTOUCHED, FIX_NOT_ASSIGNEE,
    FIX_SCOPE_MISMATCH,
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

#[test]
fn close_without_fix_post_is_refused() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    // fix 帖现在是进入待审的前置条件：没有它连 fixed_pending_review 都到不了。
    let error = forum
        .transition(
            &task(TASK_A),
            &issue_id,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .expect_err("没有 fix 帖不能请求关闭");
    assert_eq!(error.code(), "FORUM_FIX_POST_REQUIRED");
    assert_eq!(forum.issue(&issue_id).unwrap().status, IssueStatus::Fixing);

    let close = json!({"issue_id": issue_id, "resolution": "核过"});
    let error = forum
        .apply(&moderator(), ForumOp::Close, &close, "run-1")
        .expect_err("没有 fix 帖不能关单");
    assert_eq!(error.code(), "FORUM_FIX_POST_REQUIRED");
    let _ = thread;
}

// ===== 接线：apply_event 在进入待审前先跑层级一 =====

fn fix_event(issue_id: &str, files: &[&str]) -> ForumEvent {
    ForumEvent {
        fix: Some(ForumFix {
            issue_id: issue_id.to_string(),
            files: files.iter().map(|file| (*file).to_string()).collect(),
            verify: "cargo test -p demo".to_string(),
        }),
        ..Default::default()
    }
}

#[test]
fn event_with_matching_facts_moves_issue_to_pending_review() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    let facts = DiffFacts::new(vec!["rust/src/a.rs".to_string()]);

    let notes = forum.apply_event_with_facts(
        &task(TASK_A),
        &thread,
        &fix_event(&issue_id, &["rust/src/a.rs"]),
        &facts,
    );
    assert!(
        notes
            .iter()
            .any(|note| note.contains("fixed_pending_review")),
        "{notes:?}"
    );
    assert_eq!(
        forum.issue(&issue_id).unwrap().status,
        IssueStatus::FixedPendingReview
    );
}

#[test]
fn event_with_extra_changed_file_stays_fixing() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    let facts = DiffFacts::new(vec![
        "rust/src/a.rs".to_string(),
        "rust/src/unrelated.rs".to_string(),
    ]);

    let notes = forum.apply_event_with_facts(
        &task(TASK_A),
        &thread,
        &fix_event(&issue_id, &["rust/src/a.rs"]),
        &facts,
    );
    assert!(
        notes.iter().any(|note| note.contains(FIX_SCOPE_MISMATCH)),
        "{notes:?}"
    );
    assert_eq!(forum.issue(&issue_id).unwrap().status, IssueStatus::Fixing);
    // fix 帖仍然落库：证据不能因为不合规被丢掉。
    assert!(last_fix(&forum, &thread)
        .files
        .contains(&"rust/src/a.rs".to_string()));
}

#[test]
fn event_that_never_touched_the_location_stays_fixing() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    let facts = DiffFacts::new(vec!["rust/src/b.rs".to_string()]);

    let notes = forum.apply_event_with_facts(
        &task(TASK_A),
        &thread,
        &fix_event(&issue_id, &["rust/src/b.rs"]),
        &facts,
    );
    assert!(
        notes
            .iter()
            .any(|note| note.contains(FIX_LOCATION_UNTOUCHED)),
        "{notes:?}"
    );
    assert_eq!(forum.issue(&issue_id).unwrap().status, IssueStatus::Fixing);
}

#[test]
fn event_without_facts_falls_back_to_authorship_only() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);

    let notes = forum.apply_event(
        &task(TASK_A),
        &thread,
        &fix_event(&issue_id, &["rust/src/a.rs"]),
    );
    assert!(
        notes
            .iter()
            .any(|note| note.contains("fixed_pending_review")),
        "{notes:?}"
    );
    assert_eq!(
        forum.issue(&issue_id).unwrap().status,
        IssueStatus::FixedPendingReview
    );
}

#[test]
fn request_close_with_mismatched_facts_is_rejected() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    post_fix(&forum, &thread, &issue_id, &["rust/src/a.rs"]);
    let facts = DiffFacts::new(vec!["rust/src/b.rs".to_string()]);
    let event = ForumEvent {
        request_close: vec![issue_id.clone()],
        ..Default::default()
    };

    let notes = forum.apply_event_with_facts(&task(TASK_A), &thread, &event, &facts);
    assert!(
        notes.iter().any(|note| note.contains("请求关闭失败")),
        "{notes:?}"
    );
    assert_eq!(forum.issue(&issue_id).unwrap().status, IssueStatus::Fixing);
}

#[test]
fn thread_load_counts_active_review_and_open() {
    let forum = Forum::new(3600.0);
    let (thread, issue_id) = setup(&forum);
    let load = forum.thread_load(&thread).unwrap();
    assert_eq!((load.active, load.review, load.open), (1, 0, 0));

    let _open = forum
        .open_issue(
            &moderator(),
            &thread,
            NewIssue::new("还没派", "正文", evidence()),
        )
        .expect("open issue");
    let load = forum.thread_load(&thread).unwrap();
    assert_eq!((load.active, load.review, load.open), (1, 0, 1));

    post_fix(&forum, &thread, &issue_id, &["rust/src/a.rs"]);
    forum
        .transition(
            &task(TASK_A),
            &issue_id,
            Transition::new(IssueStatus::FixedPendingReview),
        )
        .expect("进入待审");
    let load = forum.thread_load(&thread).unwrap();
    assert_eq!((load.active, load.review, load.open), (1, 1, 1));

    // 本批任务自己名下的单不算：spawn 前不能拿自己的单挡自己。
    let load = forum.thread_load_excluding(&thread, &[TASK_A]).unwrap();
    assert_eq!((load.active, load.review, load.open), (0, 0, 1));
}
