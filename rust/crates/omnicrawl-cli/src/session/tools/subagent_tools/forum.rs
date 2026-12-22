use omnicrawl_controllers::subagents::forum::ForumEvent;

use super::*;
/// `forum`：主代理的协作入口。动作语义在 `controllers::subagents::forum`，这里只做
/// 「解析 action → 纯校验 → 执行」三步，并保证论坛实例在第一调用时才落地。
/// 子代理拿不到这个入口：`child_connection` 建的 `Conn` 里 `forum` 恒为 `None`，
/// 它们只能在收尾的 `<forum_event>` 里请求关闭或提交修复（见阶段 B 尾块解析）。
pub(super) fn run_forum_tool(
    conn: &Rc<RefCell<Conn>>,
    arguments: &Map<String, Value>,
    retention_seconds: f64,
    runtime: &SubAgentRuntime,
) -> (bool, String) {
    use omnicrawl_controllers::subagents::forum::{
        validate_forum_op, Actor, BaselinePolicy, Forum, ForumOp,
    };
    // 子连接永远拿不到论坛句柄：`get_or_insert_with` 会新建一个独立论坛，等于让
    // 子代理绕开主代理自己开单、自己审自己。执行方只能走收尾的 forum_event。
    if conn.borrow().child_cancel.is_some() {
        return (
            false,
            json_result_text(&top_level_error(
                "FORUM_PERMISSION_DENIED",
                "子代理不能直接操作论坛；请在收尾的 forum_event 里提交 finding/fix/request_close/wontfix。",
            )),
        );
    }
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let Some(op) = ForumOp::parse(&action) else {
        return (
            false,
            json_result_text(&top_level_error(
                "FORUM_ARGUMENT_INVALID",
                &format!("未知 action：{action}，可用 open_thread|dispatch|finding|review|reject|close|close_thread|assign|read。"),
            )),
        );
    };
    let mut payload = arguments.clone();
    payload.remove("action");
    let mut payload = Value::Object(payload);
    let actor = Actor::Moderator;
    if let Some((code, message)) = validate_forum_op(&op, &actor, &payload) {
        return (false, json_result_text(&top_level_error(&code, &message)));
    }
    // 指派对象必须是已存在的任务：查不到 task 的 assignee 会让单永久挂在虚空里，
    // 既没人修也没法审。没有任务管理器（单测/纯论坛模式）时跳过这一层。
    if matches!(op, ForumOp::Dispatch | ForumOp::Assign) {
        if let Some((code, message)) = missing_assignee(conn, &payload) {
            return (false, json_result_text(&top_level_error(&code, &message)));
        }
    }
    let forum = {
        let mut borrowed = conn.borrow_mut();
        borrowed
            .forum
            .get_or_insert_with(|| Forum::new(retention_seconds))
            .clone()
    };
    // 论坛不单独起清理线程：每次真正用到它时顺手回收过期 Thread，和任务表同生命周期。
    forum.purge_expired_now();
    // 背压先于落库：审核积压或 Thread 到顶时，dispatch 本身就该被挡住。
    if matches!(op, ForumOp::Dispatch) {
        if let Some(reason) = dispatch_stop_reason(conn, runtime, &forum, &payload) {
            return (
                false,
                json_result_text(&top_level_error("FORUM_DISPATCH_STOPPED", &reason)),
            );
        }
    }
    // shared 工作区派发必须带基线：模型没给就在这里补，补不到就拒绝。
    let mut baseline_policy = BaselinePolicy::Optional;
    if matches!(op, ForumOp::Dispatch) {
        baseline_policy = dispatch_baseline_policy(conn, runtime, &payload);
        if baseline_policy == BaselinePolicy::Required && payload.get("baseline").is_none() {
            match crate::worktree::capture_baseline(&runtime.workspace_root) {
                Ok(baseline) => {
                    if let Some(object) = payload.as_object_mut() {
                        object.insert("baseline".to_string(), baseline.to_value());
                    }
                }
                Err(error) => {
                    return (
                        false,
                        json_result_text(&top_level_error(
                            "FORUM_BASELINE_REQUIRED",
                            &format!("shared 工作区派发必须带基线，自动记录失败：{error}"),
                        )),
                    )
                }
            }
        }
    }
    match forum.apply_with_baseline_policy(&actor, op, &payload, actor.as_str(), baseline_policy) {
        Ok(value) => (true, json_result_text(&value)),
        Err(error) => (
            false,
            json_result_text(&top_level_error(error.code(), error.message())),
        ),
    }
}

/// dispatch 前的背压判定：审核积压优先于新派发，Thread 活跃数到顶就停。
///
/// `Queue` 不挡：派发只是把单挂到已存在的任务上，真正排队由任务管理器负责。
fn dispatch_stop_reason(
    conn: &Rc<RefCell<Conn>>,
    runtime: &SubAgentRuntime,
    forum: &omnicrawl_controllers::subagents::forum::Forum,
    payload: &Value,
) -> Option<String> {
    use omnicrawl_controllers::subagents::coordinator::{decide_dispatch, Decision, DispatchInput};
    let thread_id = payload
        .get("thread_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let load = forum.thread_load(thread_id)?;
    let (running, queued) = {
        let borrowed = conn.borrow();
        borrowed
            .tasks
            .as_ref()
            .map(|manager| {
                let load = manager.load(SUBAGENT_OWNER_ID, None);
                (load.running, load.queued)
            })
            .unwrap_or((0, 0))
    };
    let input = DispatchInput {
        thread_active: load.active,
        global_running: running + queued,
        max_workers: runtime.config.model_request_concurrency as usize,
        review_backlog: load.review,
        dispatch_backlog: load.open,
        depends_on_active: false,
        idle_same_role: None,
    };
    match decide_dispatch(&input) {
        Decision::Stop { reason } => Some(reason),
        _ => None,
    }
}

/// 指派前核对任务存在：模型常用「猜的 task id」或旧 id，落库前挡住比事后排查便宜。
fn missing_assignee(conn: &Rc<RefCell<Conn>>, payload: &Value) -> Option<(String, String)> {
    let assignee = payload.get("assignee")?.as_str()?.trim();
    if assignee.is_empty() {
        return None;
    }
    let borrowed = conn.borrow();
    let manager = borrowed.tasks.as_ref()?;
    if manager.get(assignee, SUBAGENT_OWNER_ID, None).is_some() {
        return None;
    }
    Some((
        "FORUM_ASSIGNEE_NOT_FOUND".to_string(),
        format!("assignee 不存在：{assignee}。先用 subagent(action=\"run\") 建任务，再填它的 task id。"),
    ))
}

/// 派发对象的隔离模式决定基线要求：能查到任务且定义是 worktree 才可空，
/// 其余（含查不到任务）一律按 shared 从严。
fn dispatch_baseline_policy(
    conn: &Rc<RefCell<Conn>>,
    runtime: &SubAgentRuntime,
    payload: &Value,
) -> omnicrawl_controllers::subagents::forum::BaselinePolicy {
    use omnicrawl_controllers::subagents::forum::BaselinePolicy;
    let assignee = payload
        .get("assignee")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let agent_type = conn
        .borrow()
        .tasks
        .as_ref()
        .and_then(|manager| manager.get(assignee, SUBAGENT_OWNER_ID, None))
        .and_then(|task| {
            task.get("agent_type")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let isolation = agent_type
        .as_deref()
        .and_then(|name| runtime.registry.get(name))
        .map(|definition| definition.isolation.clone());
    if isolation.as_deref() == Some("worktree") {
        BaselinePolicy::Optional
    } else {
        BaselinePolicy::Required
    }
}

/// `thread_read`：子代理在干活途中自查 Thread 的未关单；只读，不写论坛。
///
/// `task_id` 取子回合的 `turn_id`（`BackgroundTools` 按任务号构造），用来标 `mine`。
pub(crate) fn run_thread_read(
    conn: &Rc<RefCell<Conn>>,
    arguments: &Map<String, Value>,
    task_id: &str,
) -> (bool, String) {
    use omnicrawl_controllers::subagents::forum::thread_read_view;
    let thread_id = arguments
        .get("thread_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if thread_id.is_empty() {
        return (
            false,
            json_result_text(&top_level_error(
                "FORUM_ARGUMENT_INVALID",
                "缺少 thread_id。",
            )),
        );
    }
    let Some(forum) = conn.borrow().forum.clone() else {
        return (
            false,
            json_result_text(&top_level_error(
                "FORUM_THREAD_NOT_FOUND",
                &format!("未找到 Thread：{thread_id}。"),
            )),
        );
    };
    let Some(thread) = forum.thread(&thread_id) else {
        return (
            false,
            json_result_text(&top_level_error(
                "FORUM_THREAD_NOT_FOUND",
                &format!("未找到 Thread：{thread_id}。"),
            )),
        );
    };
    let value = thread_read_view(&thread, task_id, 20);
    (true, json_result_text(&value))
}
/// 把子代理收尾事件落到论坛上：没绑 Thread 或论坛不存在时只告警，不改任务结果。
///
/// `facts` 是层级一的结构核对来源；带 `collected=false` 时只核对 fix 帖归属。
pub(super) fn apply_forum_event(
    conn: &Rc<RefCell<Conn>>,
    task: &PreparedTask,
    event: &ForumEvent,
    facts: &omnicrawl_controllers::subagents::forum::DiffFacts,
) {
    use omnicrawl_controllers::subagents::forum::Actor;
    let Some(thread_id) = task.thread_id.as_deref() else {
        notify_notice(
            conn,
            &format!(
                "{} 提交了 forum_event，但该任务没有绑定 Thread，事件已忽略。",
                task.task_id
            ),
        );
        return;
    };
    let Some(forum) = conn.borrow().forum.clone() else {
        notify_notice(conn, "forum_event 到达时论坛尚未创建，事件已忽略。");
        return;
    };
    let actor = Actor::Task(task.task_id.clone());
    for note in forum.apply_event_with_facts(&actor, thread_id, event, facts) {
        emit_subagent_event(
            conn,
            "subagent.forum.event",
            json!({
                "task_id": task.task_id,
                "thread_id": thread_id,
                "note": note,
            }),
        );
    }
}

/// 层级一需要的 diff 事实：worktree 用产物清单，shared 用 dispatch 基线做差集。
///
/// 拿不到可靠来源时退回 `DiffFacts::unknown()`（只核对归属），并把原因告诉主代理：
/// 用「没数据」去判文件范围会误伤所有任务。
pub(super) fn structural_facts(
    conn: &Rc<RefCell<Conn>>,
    task: &PreparedTask,
    artifacts: &Option<Result<WorktreeArtifacts, crate::worktree::WorktreeError>>,
    workspace: &std::path::Path,
) -> omnicrawl_controllers::subagents::forum::DiffFacts {
    use omnicrawl_controllers::subagents::forum::DiffFacts;
    match artifacts {
        Some(Ok(artifacts)) => DiffFacts::new(artifacts.changed_files.clone()),
        Some(Err(error)) => {
            notify_notice(
                conn,
                &format!(
                    "{} 的 worktree 产物收集失败（{}），结构核对只查 fix 帖归属。",
                    task.task_id,
                    error.message()
                ),
            );
            DiffFacts::unknown()
        }
        None => shared_structural_facts(conn, task, workspace),
    }
}

/// shared 模式：按该任务最近一次 dispatch 的 baseline 算改动文件。
fn shared_structural_facts(
    conn: &Rc<RefCell<Conn>>,
    task: &PreparedTask,
    workspace: &std::path::Path,
) -> omnicrawl_controllers::subagents::forum::DiffFacts {
    use omnicrawl_controllers::subagents::forum::DiffFacts;
    let Some(thread_id) = task.thread_id.as_deref() else {
        return DiffFacts::unknown();
    };
    let baseline = conn
        .borrow()
        .forum
        .clone()
        .and_then(|forum| forum.latest_dispatch_baseline(thread_id, &task.task_id));
    let Some(baseline) = baseline else {
        notify_notice(
            conn,
            &format!(
                "{} 没有可用的 dispatch baseline，结构核对只查 fix 帖归属。",
                task.task_id
            ),
        );
        return DiffFacts::unknown();
    };
    match crate::worktree::diff_since_baseline(workspace, &baseline) {
        Ok(files) => DiffFacts::new(files),
        Err(error) => {
            notify_notice(
                conn,
                &format!(
                    "{} 计算 dispatch 后改动失败（{}），结构核对只查 fix 帖归属。",
                    task.task_id,
                    error.message()
                ),
            );
            DiffFacts::unknown()
        }
    }
}

/// 一行宿主通知：论坛相关的问题都走这里，不顶掉主会话状态行。
pub(super) fn notify_notice(conn: &Rc<RefCell<Conn>>, message: &str) {
    conn.borrow_mut().notify(HostEvent::Notice(MessagePayload {
        message: message.to_string(),
    }));
}

/// 把绑定 Thread 的注入快照提前算好，填进每个任务的 `thread_snapshot`。
/// 三条约束：Thread 必须存在且未结束；快照按本任务号过滤 Issue；论坛还没建时直接报
/// `FORUM_THREAD_NOT_FOUND`——能引用 `thread-N` 说明主代理先开过帖，这里正常不会走到。
pub(super) fn attach_thread_snapshots(
    conn: &Rc<RefCell<Conn>>,
    tasks: &mut [PreparedTask],
) -> Result<(), (String, String)> {
    use omnicrawl_controllers::subagents::forum::{codes, thread_snapshot};
    if tasks.iter().all(|task| task.thread_id.is_none()) {
        return Ok(());
    }
    let Some(forum) = conn.borrow().forum.clone() else {
        return Err((
            codes::THREAD_NOT_FOUND.to_string(),
            "论坛尚未创建：先调用 forum 的 open_thread 再绑定 thread_id。".to_string(),
        ));
    };
    for task in tasks.iter_mut() {
        let Some(thread_id) = task.thread_id.clone() else {
            continue;
        };
        let Some(thread) = forum.thread(&thread_id) else {
            return Err((
                codes::THREAD_NOT_FOUND.to_string(),
                format!("未找到 Thread：{thread_id}。"),
            ));
        };
        if !thread.status.is_closed() {
            task.thread_snapshot = Some(thread_snapshot(&thread, &task.task_id));
            continue;
        }
        return Err((
            codes::THREAD_CLOSED.to_string(),
            format!("Thread {thread_id} 已结束，不能再派任务进去。"),
        ));
    }
    Ok(())
}
