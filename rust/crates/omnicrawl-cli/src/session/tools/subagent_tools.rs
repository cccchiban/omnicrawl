//! 由 `tools.rs` 按职责拆出，语义未变。

use super::*;
mod computer_use;
mod events;
mod forum;
mod verify;
mod worktree;
pub(crate) use computer_use::run_computer_use;
pub(crate) use events::{
    emit_batch_finished, emit_subagent_event, forum_issue_counts_for, forum_posts_projection_for,
    forum_threads_projection_for, next_subagent_batch_id, subagent_failure_code,
    subagent_query_on_conn, subagent_query_value,
};
pub(crate) use forum::run_thread_read;
pub(crate) use verify::run_verify_command;
pub(crate) use worktree::{run_task_in_isolation, run_worktree_control};

use events::forum_threads_projection;
use forum::{attach_thread_snapshots, run_forum_tool};

#[cfg(test)]
use verify::{run_fixed_command, tail_chars};
/// 内核侧的 SubAgent 所有者标识（协议一条连接只服务一个宿主）。
pub(crate) const SUBAGENT_OWNER_ID: &str = "kernel";
/// 内核自持的 SubAgent 工具入口：按 `action` 分发到任务执行、等待、查询取消或 worktree 控制。
///
/// 传入的 `tool_name` 是 `subagent`（合并后的统一工具）或 `forum`（独立工具名，自带 action）。
/// `call_id` 是发起本次批次的工具调用 id：随 `subagent.batch.created` 外发后，宿主才能把
/// 「查看会话」按钮挂到那张工具卡上（没有它的批次属于宿主自发入口，如 `/review`）。
pub(crate) fn run_subagent_tool(
    tool_name: &str,
    conn: &Rc<RefCell<Conn>>,
    arguments: &Map<String, Value>,
    call_id: &str,
    workspace_root: Option<&str>,
) -> (bool, String) {
    let runtime = match conn.borrow().subagent_runtime(workspace_root) {
        Ok(runtime) => runtime,
        Err(detail) => {
            return (
                false,
                json_result_text(&top_level_error("SUBAGENT_DISABLED", &detail)),
            )
        }
    };
    if !runtime.enabled() {
        return (false, runtime.disabled_text());
    }
    // 任务表与 worktree 元数据都在内核里：查询、取消与控制一律本地作答。
    if tool_name == "forum" {
        return run_forum_tool(
            conn,
            arguments,
            runtime.config.task_retention_minutes as f64 * 60.0,
            &runtime,
        );
    }
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    match action {
        "list" | "cancel" => {
            return run_subagent_query(action, conn, arguments)
        }
        "wait" => return run_subagent_wait(conn, arguments),
        "apply_worktree" | "discard_worktree" => {
            let key = arguments
                .get("task_id")
                .or_else(|| arguments.get("branch"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(session) = crate::worktree::find_session(key, None) {
                let active = conn
                    .borrow()
                    .tasks
                    .as_ref()
                    .and_then(|manager| manager.get(&session.task_id, SUBAGENT_OWNER_ID, None))
                    .is_some_and(|task| {
                        task["status"].as_str().is_some_and(|status| {
                            !omnicrawl_controllers::subagents::tasks::is_terminal(status)
                        })
                    });
                if active {
                    return (
                        false,
                        json_result_text(&top_level_error(
                            "SUBAGENT_PERMISSION_DENIED",
                            "子任务仍在执行，不能应用或丢弃隔离目录。",
                        )),
                    );
                }
            }
            return run_worktree_control(action, arguments);
        }
        "run" => {}
        other => {
            let received = if other.is_empty() { "（缺失）" } else { other };
            return (
                false,
                json_result_text(&top_level_error(
                    "SUBAGENT_ARGUMENT_INVALID",
                    &format!(
                        "subagent 需要 action：run、wait、list、cancel、apply_worktree、discard_worktree；收到：{received}。"
                    ),
                )),
            );
        }
    }
    let (model_config, fork_messages) = {
        let borrowed = conn.borrow();
        let Some(model) = borrowed.model.clone() else {
            return (
                false,
                json_result_text(&top_level_error(
                    "SUBAGENT_MODEL_ERROR",
                    "内核未持有模型配置，无法执行子任务。",
                )),
            );
        };
        let history = borrowed
            .session
            .as_ref()
            .map(|session| session.history.clone())
            .unwrap_or_default();
        (model, history)
    };
    let parent_tools = SubAgentRuntime::parent_tool_names(&model_config);
    let batch_id = next_subagent_batch_id();
    let mut tasks = match runtime.prepare(arguments, &parent_tools, &batch_id) {
        Ok(tasks) => tasks,
        Err((code, message)) => {
            return (false, json_result_text(&top_level_error(&code, &message)))
        }
    };
    // 注入快照必须在这里取：派发后的 `TaskRunner` 闭包不是 `Send`，拿不到连接。
    if let Err((code, message)) = attach_thread_snapshots(conn, &mut tasks) {
        return (false, json_result_text(&top_level_error(&code, &message)));
    }

    match execute_tasks(
        runtime,
        model_config,
        tasks,
        fork_messages,
        conn,
        false,
        call_id,
    ) {
        // 后台批次立刻交回任务编号（`task_ids`），前台批次交回整批摘要；两者形状不同，
        // 因此按形状区分而不重复推算运行方式。
        Ok(result) if result.get("task_ids").is_some() => (true, json_result_text(&result)),
        Ok(result) => (
            result["status"].as_str() == Some("completed"),
            json_result_text(&result),
        ),
        Err((code, message)) => (false, json_result_text(&top_level_error(&code, &message))),
    }
}
/// `subagent(action="wait")`：显式等待后台批次落定，再按 `list` 的形状返回结果。
///
/// 宿主现在会在后台批次完成后自动唤醒主代理；这个工具仍保留，用于主代理已经在前台
/// 回合里、需要把「等结果」变成一次可阻塞调用，或唤醒回合想同步收口时。返回的仍是
/// 同一份任务快照与论坛欠账，不会另造一套结果形状。
fn run_subagent_wait(conn: &Rc<RefCell<Conn>>, arguments: &Map<String, Value>) -> (bool, String) {
    let batch_id = arguments
        .get("batch_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let task_id = arguments
        .get("task_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if batch_id.is_empty() && task_id.is_empty() {
        return (
            false,
            json_result_text(&top_level_error(
                "SUBAGENT_ARGUMENT_INVALID",
                "batch_id 与 task_id 至少给一个。",
            )),
        );
    }
    let timeout = arguments
        .get("timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(300)
        .clamp(1, 1800);
    let session_id = conn
        .borrow()
        .session
        .as_ref()
        .map(|session| session.session_id.clone())
        .unwrap_or_default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout);
    let mut cancelled = false;
    let idle = loop {
        // 等待期间必须继续给子代理转发模型请求：后台 worker 的请求要靠主循环泵，
        // 直接 `wait_for_idle` 会把双方一起卡死。
        crate::session::subagent_dispatch::pump_child_tasks(conn);
        let (is_idle, exiting) = {
            let borrowed = conn.borrow();
            let Some(manager) = borrowed.tasks.as_ref() else {
                return (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_NOT_FOUND",
                        "当前会话没有任务管理器，无法等待后台任务。",
                    )),
                );
            };
            let Some(terminal) = manager.target_is_terminal(
                SUBAGENT_OWNER_ID,
                &session_id,
                (!task_id.is_empty()).then_some(task_id.as_str()),
                (!batch_id.is_empty()).then_some(batch_id.as_str()),
            ) else {
                return (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_NOT_FOUND",
                        "当前会话中未找到匹配的任务或批次，请用 subagent(action=\"list\") 核对。",
                    )),
                );
            };
            (terminal, borrowed.exit_requested)
        };
        if is_idle {
            break true;
        }
        if exiting
            || conn
                .borrow()
                .cancel
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            cancelled = true;
            break false;
        }
        if std::time::Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let mut query = Map::new();
    if !batch_id.is_empty() {
        query.insert("batch_id".to_string(), Value::String(batch_id));
    }
    if !task_id.is_empty() {
        query.insert("task_id".to_string(), Value::String(task_id));
    }
    let (ok, body) = run_subagent_query("list", conn, &query);
    if cancelled {
        // 回合被取消：快照照常交回，但不要冒充「超时」。
        let mut value: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
        if let Some(object) = value.as_object_mut() {
            object.insert("cancelled".to_string(), Value::Bool(true));
        }
        return (ok, json_result_text(&value));
    }
    if !idle {
        // 超时不是失败：把当前快照照常交回去，另加一个可判定的 timed_out 标记
        // 让模型决定继续等还是先处理已完成的部分。
        let mut value: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
        if let Some(object) = value.as_object_mut() {
            object.insert("timed_out".to_string(), Value::Bool(true));
            object.insert("timeout_seconds".to_string(), json!(timeout));
        }
        return (ok, json_result_text(&value));
    }
    (ok, body)
}
/// `subagent(action="list")` / `subagent(action="cancel")`：查询全部任务与取消活动任务。
pub(crate) fn run_subagent_query(
    action: &str,
    conn: &Rc<RefCell<Conn>>,
    arguments: &Map<String, Value>,
) -> (bool, String) {
    let request = match query_request(action, &Value::Object(arguments.clone())) {
        Ok(request) => request,
        Err((code, message)) => {
            return (false, json_result_text(&top_level_error(&code, &message)))
        }
    };
    let borrowed = conn.borrow();
    if let Some(forum) = borrowed.forum.as_ref() {
        forum.purge_expired_now();
    }
    let manager = borrowed.tasks.as_ref();
    let session_id = borrowed
        .session
        .as_ref()
        .map(|session| session.session_id.as_str())
        .unwrap_or_default();
    let batch_id = arguments
        .get("batch_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let worktrees: Vec<Value> = crate::worktree::list_sessions(None)
        .iter()
        .map(crate::worktree::session_value)
        .collect();
    let (threads, threads_truncated) = forum_threads_projection(&borrowed);
    let mut tasks = manager
        .map(|manager| manager.list(SUBAGENT_OWNER_ID, Some(session_id)))
        .unwrap_or_default();
    tasks.retain(|task| batch_id.is_empty() || task["batch_id"].as_str() == Some(batch_id));
    match request {
        QueryRequest::List => {
            let notifications = manager
                .map(|manager| {
                    manager.drain_notifications_for_batch(
                        SUBAGENT_OWNER_ID,
                        Some(session_id),
                        (!batch_id.is_empty()).then_some(batch_id),
                    )
                })
                .unwrap_or_default();
            (
                true,
                json_result_text(
                    &json!({"tasks": tasks, "notifications": notifications, "worktrees": worktrees, "threads": threads, "threads_truncated": threads_truncated}),
                ),
            )
        }
        QueryRequest::Get { task_id } => match tasks
            .into_iter()
            .find(|task| task["task_id"].as_str() == Some(task_id.as_str()))
        {
            Some(task) => (
                true,
                json_result_text(
                    &json!({"task": task, "worktrees": worktrees, "threads": threads, "threads_truncated": threads_truncated}),
                ),
            ),
            None => (
                false,
                json_result_text(&top_level_error(
                    "SUBAGENT_NOT_FOUND",
                    "未找到当前 Agent 的任务。",
                )),
            ),
        },
        QueryRequest::Cancel { task_id, batch_id } => {
            let value = manager.map(|manager| manager.cancel(
                SUBAGENT_OWNER_ID, Some(session_id),
                (!task_id.is_empty()).then_some(task_id.as_str()),
                (!batch_id.is_empty()).then_some(batch_id.as_str()),
            )).unwrap_or_else(|| json!({"ok": false, "code": "SUBAGENT_NOT_FOUND", "message": "未找到任务或批次。"}));
            (
                value["ok"].as_bool().unwrap_or(false),
                json_result_text(&value),
            )
        }
    }
}
#[cfg(test)]
mod wait_tests {
    use super::*;
    use omnicrawl_controllers::subagents::tasks::{SubAgentTaskManager, SubAgentTaskSpec};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    fn busy_connection() -> Rc<RefCell<Conn>> {
        let (sender, inbound) = mpsc::channel();
        let mut conn = Conn::new(sender, inbound, Box::new(std::io::sink()));
        let manager = SubAgentTaskManager::new(60.0, 1);
        let (started, running) = mpsc::channel();
        manager
            .spawn(
                SUBAGENT_OWNER_ID,
                "",
                &[
                    SubAgentTaskSpec::new("active", "运行中", "review", "first"),
                    SubAgentTaskSpec::new("done", "已取消", "review", "first"),
                ],
                Arc::new(move |_, cancel| {
                    started.send(()).unwrap();
                    while !cancel.is_set() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Map::new()
                }),
                None,
            )
            .unwrap();
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        manager
            .spawn(
                SUBAGENT_OWNER_ID,
                "",
                &[SubAgentTaskSpec::new("other", "另一批", "review", "second")],
                Arc::new(|_, _| Map::new()),
                None,
            )
            .unwrap();
        for id in ["done", "other"] {
            manager.cancel(SUBAGENT_OWNER_ID, Some(""), Some(id), None);
        }
        conn.tasks = Some(manager);
        Rc::new(RefCell::new(conn))
    }

    #[test]
    fn wait_only_blocks_for_selected_tasks() {
        let conn = busy_connection();
        for mut args in [json!({"task_id":"done"}), json!({"batch_id":"second"})] {
            args["timeout_seconds"] = json!(1);
            let (ok, body) = run_subagent_wait(&conn, args.as_object().unwrap());
            assert!(ok && !body.contains("timed_out"), "{body}");
        }
        for args in [
            json!({"batch_id":"absent", "timeout_seconds":1}),
            json!({"batch_id":"second", "task_id":"done", "timeout_seconds":1}),
        ] {
            let (ok, body) = run_subagent_wait(&conn, args.as_object().unwrap());
            assert!(
                !ok && body.contains("SUBAGENT_NOT_FOUND") && !body.contains("timed_out"),
                "{body}"
            );
        }
        let args = json!({"batch_id":"first", "timeout_seconds":1});
        let (ok, body) = run_subagent_wait(&conn, args.as_object().unwrap());
        let result: Value = serde_json::from_str(&body).unwrap();
        assert!(ok && result["timed_out"] == true, "{body}");
        assert_eq!(result["tasks"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn host_exit_interrupts_wait_without_reporting_timeout() {
        let conn = busy_connection();
        conn.borrow_mut().exit_requested = true;
        let args = json!({"task_id":"active", "timeout_seconds":1});
        let (ok, body) = run_subagent_wait(&conn, args.as_object().unwrap());
        let result: Value = serde_json::from_str(&body).unwrap();
        assert!(ok && result["cancelled"] == true && result.get("timed_out").is_none());
        assert_eq!(result["task"]["task_id"], "active");
    }

    #[test]
    fn listing_one_batch_preserves_unrelated_notifications() {
        let conn = busy_connection();
        for (args, expected) in [(json!({"batch_id":"second"}), "other"), (json!({}), "done")] {
            let (ok, body) = run_subagent_query("list", &conn, args.as_object().unwrap());
            assert!(ok, "{body}");
            let result: Value = serde_json::from_str(&body).unwrap();
            let notices = result["notifications"].as_array().unwrap();
            assert_eq!(notices.len(), 1, "{body}");
            assert_eq!(notices[0]["task_id"], expected);
        }
    }
}

#[cfg(test)]
mod verify_command_tests {
    use super::*;

    #[test]
    fn tail_keeps_the_last_chars() {
        assert_eq!(tail_chars("short", 10), "short");
        let text = "0123456789";
        let tail = tail_chars(text, 4);
        assert!(tail.ends_with("6789"));
        assert!(!tail.contains("0123"));
    }

    #[test]
    fn fixed_command_reports_exit_code_and_output() {
        #[cfg(windows)]
        let argv = vec![
            "cmd".to_string(),
            "/C".to_string(),
            "echo hello-verify".to_string(),
        ];
        #[cfg(not(windows))]
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo hello-verify".to_string(),
        ];
        let outcome = run_fixed_command(&argv, std::path::Path::new("."), 10).expect("run");
        assert_eq!(outcome.exit_code, Some(0));
        assert!(!outcome.timed_out);
        assert!(outcome.stdout.contains("hello-verify"));
    }

    #[cfg(windows)]
    #[test]
    fn fixed_command_kills_on_timeout() {
        let argv = vec![
            "cmd".to_string(),
            "/C".to_string(),
            "ping -n 10 127.0.0.1 > nul".to_string(),
        ];
        let outcome = run_fixed_command(&argv, std::path::Path::new("."), 1).expect("run");
        assert!(outcome.timed_out);
    }
}
