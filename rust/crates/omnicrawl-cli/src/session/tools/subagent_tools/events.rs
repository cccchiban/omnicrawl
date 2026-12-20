use super::*;
/// 同步路径的子代理事件：直接经连接外发。
pub(crate) fn emit_subagent_event(conn: &Rc<RefCell<Conn>>, name: &str, payload: Value) {
    conn.borrow_mut()
        .notify(HostEvent::SubagentEvent(SubagentEventPayload {
            name: name.to_string(),
            payload,
        }));
}

/// 批次收尾事件：所有子任务都已落定，宿主的子代理窗口收到后自动关闭。
///
/// 只在批次真的跑完之后发一次；`computer_use` 这类不发 `subagent.task.*` 的入口
/// 也靠它关窗，否则窗口会一直停在「已完成」的状态上等用户手动关。
pub(crate) fn emit_batch_finished(conn: &Rc<RefCell<Conn>>, batch_id: &str) {
    // 批次结束顺带报一次论坛欠账与 Thread 概览：主代理下一轮就知道「有几张单等着我审」，
    // 子代理窗口也能在收尾帧画出 Thread 分栏。
    let (open, pending, threads, threads_truncated, posts) = {
        let borrowed = conn.borrow();
        let (open, pending) = forum_issue_counts(&borrowed);
        let (threads, truncated) = forum_threads_projection(&borrowed);
        (
            open,
            pending,
            threads,
            truncated,
            forum_posts_projection(&borrowed),
        )
    };
    emit_subagent_event(
        conn,
        "subagent.batch.finished",
        json!({
            "batch_id": batch_id,
            "status": "finished",
            "background": false,
            "issues_open": open,
            "issues_pending_review": pending,
            "threads": threads,
            "threads_truncated": threads_truncated,
            "posts": posts,
        }),
    );
}

/// 论坛投影：最多 10 张 Thread 的摘要；没开论坛或还没开帖时是空数组。
///
/// 只投影摘要（每张 ≤ 4000 字符）：长会话里全量铺开会把工具结果挤爆。
pub(super) fn forum_threads_projection(conn: &Conn) -> (Value, bool) {
    forum_threads_projection_for(conn.forum.as_ref())
}

/// 同 [`forum_threads_projection`]，但直接收论坛句柄：后台批次在 worker 线程收尾时
/// 拿不到 `Conn`，只能把 `Forum` 克隆进去算投影。
pub(crate) fn forum_threads_projection_for(
    forum: Option<&omnicrawl_controllers::subagents::forum::Forum>,
) -> (Value, bool) {
    use omnicrawl_controllers::subagents::forum::{thread_summary, THREAD_SUMMARY_CHARS};
    let Some(forum) = forum else {
        return (Value::Array(Vec::new()), false);
    };
    let all = forum.threads();
    let truncated = all.len() > 10;
    let items: Vec<Value> = all
        .iter()
        .take(10)
        .map(|thread| thread_summary(thread, THREAD_SUMMARY_CHARS))
        .collect();
    (Value::Array(items), truncated)
}

/// 窗口右栏的 Post 流：按时间取最近 60 条，正文截到 240 字符。
///
/// 和 Thread 摘要分开投影：摘要进模型上下文，Post 只给窗口看，不占工具结果预算。
fn forum_posts_projection(conn: &Conn) -> Value {
    forum_posts_projection_for(conn.forum.as_ref())
}

pub(crate) fn forum_posts_projection_for(
    forum: Option<&omnicrawl_controllers::subagents::forum::Forum>,
) -> Value {
    const MAX_POSTS: usize = 60;
    const MAX_BODY_CHARS: usize = 240;
    let Some(forum) = forum else {
        return Value::Array(Vec::new());
    };
    let threads = forum.threads();
    let mut posts: Vec<&omnicrawl_controllers::subagents::forum::Post> = threads
        .iter()
        .flat_map(|thread| thread.posts.iter())
        .collect();
    posts.sort_by(|left, right| {
        left.created_at
            .partial_cmp(&right.created_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let start = posts.len().saturating_sub(MAX_POSTS);
    let items: Vec<Value> = posts[start..]
        .iter()
        .map(|post| {
            json!({
                "thread_id": post.thread_id,
                "post_id": post.id,
                "kind": post.kind.as_str(),
                "author": post.author.as_str(),
                "body": clip_chars(&post.body, MAX_BODY_CHARS),
            })
        })
        .collect();
    Value::Array(items)
}

/// 按字符截断（不是字节）：中文正文不能从半个字切开。
fn clip_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit).collect::<String>() + "…"
}

/// 论坛欠账统计：未关单数、等待复核单数。
fn forum_issue_counts(conn: &Conn) -> (usize, usize) {
    forum_issue_counts_for(conn.forum.as_ref())
}

pub(crate) fn forum_issue_counts_for(
    forum: Option<&omnicrawl_controllers::subagents::forum::Forum>,
) -> (usize, usize) {
    use omnicrawl_controllers::subagents::forum::IssueStatus;
    let Some(forum) = forum else {
        return (0, 0);
    };
    let mut open = 0;
    let mut pending = 0;
    for thread in forum.threads() {
        for issue in &thread.issues {
            if issue.status.is_open() {
                open += 1;
            }
            if issue.status == IssueStatus::FixedPendingReview {
                pending += 1;
            }
        }
    }
    (open, pending)
}

/// 批次号：12 位十六进制，时间戳与自增计数混合，避免同进程内重复。
pub(crate) fn next_subagent_batch_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let tick = COUNTER.fetch_add(1, Ordering::SeqCst);
    let mixed = nanos ^ tick.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("batch-{:012x}", mixed & 0xffff_ffff_ffff)
}

/// `subagent.query`：当前会话任务的查询与取消，无任务时列表为空。
pub(crate) fn subagent_query_value(
    conn: &Rc<RefCell<Conn>>,
    params: &SubagentQueryParams,
) -> Result<Value, String> {
    subagent_query_on_conn(&conn.borrow(), params)
}

pub(crate) fn subagent_query_on_conn(
    conn: &Conn,
    params: &SubagentQueryParams,
) -> Result<Value, String> {
    let action = params.action.trim().to_lowercase();
    // worktree 清单放在任务表检查之前：托管根里的残留 worktree 与后台任务管理器是否启用无关，
    // 切换工作区前必须能看到它们（对映 Python `list_subagent_worktrees` 的拦阻项）。
    if action == "list_worktrees" {
        let sessions: Vec<Value> = crate::worktree::list_sessions(None)
            .iter()
            .map(crate::worktree::session_value)
            .collect();
        let (threads, truncated) = forum_threads_projection(conn);
        return Ok(json!({
            "unavailable": false,
            "action": action,
            "tasks": [],
            "task": Value::Null,
            "result": {},
            "worktrees": sessions,
            "threads": threads,
            "threads_truncated": truncated,
        }));
    }
    if !matches!(action.as_str(), "list" | "get" | "cancel") {
        return Err(format!(
            "action 仅支持 list、get、cancel 或 list_worktrees，收到：{}",
            params.action
        ));
    }
    let borrowed = conn;
    let Some(manager) = borrowed.tasks.as_ref() else {
        let (threads, truncated) = forum_threads_projection(borrowed);
        return Ok(json!({
            "unavailable": false,
            "action": action,
            "tasks": [],
            "task": Value::Null,
            "result": {},
            "threads": threads,
            "threads_truncated": truncated,
        }));
    };
    let session_id = borrowed
        .session
        .as_ref()
        .map(|session| session.session_id.clone())
        .unwrap_or_default();
    let task_id = params.task_id.trim();
    let (threads, threads_truncated) = forum_threads_projection(borrowed);

    Ok(match action.as_str() {
        "list" => json!({
            "unavailable": false,
            "action": action,
            "tasks": manager.list(SUBAGENT_OWNER_ID, Some(&session_id)),
            "task": Value::Null,
            "result": {},
            "threads": threads,
            "threads_truncated": threads_truncated,
        }),
        "get" => json!({
            "unavailable": false,
            "action": action,
            "tasks": [],
            "task": manager
                .get(task_id, SUBAGENT_OWNER_ID, Some(&session_id))
                .unwrap_or(Value::Null),
            "result": {},
            "threads": threads,
            "threads_truncated": threads_truncated,
        }),
        _ => json!({
            "unavailable": false,
            "action": action,
            "tasks": [],
            "task": Value::Null,
            "result": manager.cancel(
                SUBAGENT_OWNER_ID,
                Some(&session_id),
                (!task_id.is_empty()).then_some(task_id),
                None,
            ),
            "threads": threads,
            "threads_truncated": threads_truncated,
        }),
    })
}

/// 失败结果里的可判定代码（`data.kind` 用它分支）；缺失时给一个通用值。
pub(crate) fn subagent_failure_code(summary: &Value) -> String {
    summary
        .pointer("/results/0/error/code")
        .or_else(|| summary.pointer("/error/code"))
        .and_then(Value::as_str)
        .unwrap_or("SUBAGENT_TASK_FAILED")
        .to_string()
}
