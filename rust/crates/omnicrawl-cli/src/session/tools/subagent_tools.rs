//! 由 `tools.rs` 按职责拆出，语义未变。

use super::*;
use omnicrawl_controllers::subagents::forum::{parse_forum_event, ForumEvent};

/// 内核自持的 `computer_use`：把桌面目标交给专职子代理，按时间收敛并回报结果。
///
/// 与 `subagent` 的三个差异都落在这里：桌面独占（全程持锁）、不设步数上限（靠
/// `timeout_seconds`）、子代理可主动停下（`stop_check` 以 `Ok` 结束而非报错）。
pub(crate) fn run_computer_use(
    conn: &Rc<RefCell<Conn>>,
    arguments: &Map<String, Value>,
    call_id: &str,
) -> (bool, String) {
    let runtime = match crate::computer_use::ComputerUseRuntime::load() {
        Ok(runtime) => runtime,
        Err(detail) => return (false, detail),
    };
    let (prompt, timeout_seconds) = match runtime.read_prompt(arguments) {
        Ok(value) => value,
        Err(detail) => return (false, detail),
    };
    let inherit_context = match runtime.read_inherit_context(arguments) {
        Ok(value) => value,
        Err(detail) => return (false, detail),
    };
    let model_config = {
        let borrowed = conn.borrow();
        let Some(model) = borrowed.model.clone() else {
            return (
                false,
                json_result_text(&top_level_error(
                    "COMPUTER_USE_MODEL_ERROR",
                    "内核未持有模型配置，无法执行桌面任务。",
                )),
            );
        };
        model
    };
    // 子代理的工具由白名单直供：主代理不再声明 `windows_*`，因此不能按父工具表取交集。
    let tool_names = crate::computer_use::child_tool_names();
    // 桌面独占：排队等前一个任务结束，等待时间同样计入本次的时间预算。
    let started = std::time::Instant::now();
    let _desktop = crate::computer_use::acquire_desktop();
    let remaining = timeout_seconds - started.elapsed().as_secs_f64();
    if remaining <= 1.0 {
        return (
            false,
            json_result_text(&top_level_error(
                "COMPUTER_USE_TIMEOUT",
                "等待桌面独占超时，本次任务未开始。",
            )),
        );
    }

    let batch_id = next_subagent_batch_id();
    let task_id = format!("computer-use-{}", batch_id);
    // 先登记批次与发起它的工具调用：桌面任务不发 `subagent.task.*`，宿主只能靠这条
    // 事件把「查看会话」挂到那张 `computer_use` 卡上（不带它会被当成宿主自发批次直接开窗）。
    emit_subagent_event(
        conn,
        "subagent.batch.created",
        json!({
            "batch_id": batch_id,
            "status": "queued",
            "task_count": 1,
            "origin_call_id": call_id,
        }),
    );
    // 父代理的对话：默认作为背景带进子回合，配置或本次调用都能把它关掉。
    let history = if inherit_context {
        parent_conversation(conn)
    } else {
        Vec::new()
    };
    let messages = crate::computer_use::initial_messages(&prompt, &history, inherit_context);
    let cancel = CancelToken::new();
    let child_model = child_config(&model_config, &runtime, &tool_names);
    let runtime = std::sync::Arc::new(runtime);

    // 子回合就地跑：工具批次直接借连接执行，模型请求直连，因此不再需要独立线程。
    let outcome = run_computer_use_loop(
        &runtime,
        child_model,
        messages,
        Rc::clone(conn),
        &cancel,
        &task_id,
        &batch_id,
        remaining,
    );
    let cancelled_by_parent = cancel.is_set() && outcome.status == "cancelled";
    let mut screenshots = outcome.screenshots;
    for path in crate::computer_use::collect_screenshots(&outcome.tool_outputs) {
        if !screenshots.iter().any(|item| item == &path) {
            screenshots.push(path);
        }
    }
    // 子代理常把工作区路径写成 `C:\Users\...\\.omnicrawl/...` 这种不存在的绝对路径，
    // 也常与工作区相对路径一起回报；不归一会让父代理的 read_image 全部报「不是文件」。
    let workspace = conn
        .borrow()
        .session
        .as_ref()
        .and_then(|session| session.workspace.clone())
        .map(std::path::PathBuf::from);
    let screenshots = crate::computer_use::normalize_screenshot_paths(
        &screenshots,
        workspace.as_deref(),
    );
    let status = if cancelled_by_parent && outcome.status == "cancelled" {
        "cancelled".to_string()
    } else {
        outcome.status.clone()
    };
    let payload = runtime.result_payload(
        &status,
        &outcome.summary,
        &outcome.obstacle,
        &screenshots,
        outcome.model_turns,
        outcome.tool_calls,
    );
    // `timeout` / `blocked` 是可用的业务结果，`ok` 只用来表达「调用本身没出错」。
    let ok = !matches!(status.as_str(), "failed" | "cancelled");
    // 桌面任务不发 `subagent.task.*`：窗口靠收尾事件关闭，否则会一直挂着。
    emit_batch_finished(conn, &batch_id);
    (ok, json_result_text(&payload))
}

/// 父代理此刻的对话，供桌面子代理继承。
///
/// 优先取本轮最近一次模型请求的输入：它含当前用户消息和本轮已经发生的工具往返，
/// 而 `session.history` 只到上一个回合为止，光靠它子代理看不到这次的任务从哪来。
/// 压缩后快照会被清空、宿主代答路径也不会写它，这时退回已落盘的会话历史。
///
/// 请求快照前面带着宿主给的上下文消息（项目规范、Skill、运行环境）；子回合会用自己的
/// 那份重新插一遍，因此这里按同一口径剥掉，否则同一段规范会在子请求里出现两次。
fn parent_conversation(conn: &Rc<RefCell<Conn>>) -> Vec<Value> {
    let (context, live) = {
        let borrowed = conn.borrow();
        let context = borrowed
            .model
            .as_ref()
            .map(|model| model.context_messages.clone())
            .unwrap_or_default();
        let live = borrowed.usage.borrow().last_request_messages.clone();
        (context, live)
    };
    // 前缀对不上说明快照来自另一套上下文（回合中途改过设置），宁可不继承也不重复发送。
    let rest = crate::computer_use::strip_context(&live, &context);
    if !rest.is_empty() {
        return rest.to_vec();
    }
    conn.borrow()
        .session
        .as_ref()
        .map(|session| session.history.clone())
        .unwrap_or_default()
}

/// 跑一个 Computer Use 子回合：与主回合同在一条线程，模型请求直连、工具批次直接借连接。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_computer_use_loop(
    runtime: &crate::computer_use::ComputerUseRuntime,
    config: KernelModelConfig,
    mut messages: Vec<Value>,
    conn: Rc<RefCell<Conn>>,
    cancel: &CancelToken,
    task_id: &str,
    batch_id: &str,
    timeout_seconds: f64,
) -> crate::computer_use::ComputerUseOutcome {
    let mut model = BackgroundModelPort {
        config,
        conn: Rc::clone(&conn),
        cancel: cancel.clone(),
        task_id: task_id.to_string(),
        batch_id: batch_id.to_string(),
        agent_type: crate::computer_use::COMPUTER_USE_ROLE.to_string(),
        stream: true,
        runtime: None,
        model_turns: 0,
        overflow_relieved: false,
    };
    let mut tools = BackgroundTools {
        read_only: false,
        conn: Rc::clone(&conn),
        turn_id: task_id.to_string(),
        workspace_root: None,
        batch_id: batch_id.to_string(),
        agent_type: crate::computer_use::COMPUTER_USE_ROLE.to_string(),
        stream: true,
        review_history: super::review::ReviewHistory::from_history(&messages),
        tool_calls: 0,
    };
    let runner = AgentLoopRunner::new(Box::new(SystemClock::new()));
    let cancel_for_check = cancel.clone();
    let mut cancel_check = move || {
        if cancel_for_check.is_set() {
            Err(LoopError::Cancelled("桌面任务已取消。".to_string()))
        } else {
            Ok(())
        }
    };
    let guards = LoopGuards {
        cancel_check: Some(&mut cancel_check),
        // 子代理判定受阻时以「不再请求工具」自然收尾，回报里带 `status=blocked`；
        // 额外加停止信号会变成一个没人能触发的死钩子。
        stop_check: None,
    };
    let limits = AgentLoopLimits {
        // 不设步数上限：单步耗时差异太大，按时间收敛才是有意义的成本边界。
        max_model_turns: None,
        max_tool_calls: None,
        timeout_seconds: Some(timeout_seconds),
    };
    let outcome = runner.run(&mut messages, &mut model, &mut tools, limits, guards);
    let _ = runtime;
    let tool_outputs = tool_outputs(&messages);
    // 用量取自模型端口，不取自 `AgentLoopResult`：预算超限与取消走的是 `Err` 分支，
    // 那里没有结果结构体，若沿用 0 就会把「确实跑了 N 轮」报成「一轮都没跑」。
    let model_turns = model.model_turns;
    let tool_calls = tools.tool_calls;
    match outcome {
        Ok(result) => {
            let (status, summary, obstacle, screenshots) =
                crate::computer_use::parse_child_report(&result.final_text);
            crate::computer_use::ComputerUseOutcome {
                status,
                summary,
                obstacle,
                screenshots,
                model_turns,
                tool_calls,
                tool_outputs,
            }
        }
        // 超时不是失败：已完成的操作仍然有效，把已有进度交回去比丢掉更有用。
        Err(LoopError::BudgetExceeded(message)) => crate::computer_use::ComputerUseOutcome {
            status: "timeout".to_string(),
            summary: format!("时间预算用尽，任务未完成：{message}"),
            obstacle: String::new(),
            screenshots: Vec::new(),
            model_turns,
            tool_calls,
            tool_outputs,
        },
        Err(LoopError::Cancelled(_)) => crate::computer_use::ComputerUseOutcome {
            status: "cancelled".to_string(),
            summary: "桌面任务已取消。".to_string(),
            obstacle: String::new(),
            screenshots: Vec::new(),
            model_turns,
            tool_calls,
            tool_outputs,
        },
        Err(error) => crate::computer_use::ComputerUseOutcome {
            status: "failed".to_string(),
            summary: format!("桌面任务中止：{}", error.tag()),
            obstacle: String::new(),
            screenshots: Vec::new(),
            model_turns,
            tool_calls,
            tool_outputs,
        },
    }
}

/// 专职子代理的模型配置：换掉系统提示词与模型，工具只留桌面那几件。
///
/// 工具声明不能从父表过滤：主代理**不再声明** `windows_*`（桌面操作由本子代理全权负责），
/// 从父表取子集的结果就是空表——模型看不到任何桌面工具，Computer Use 直接失效。
/// 因此走 [`crate::computer_use::child_tool_declarations`]：父表有的沿用，缺的按白名单补。
pub(crate) fn child_config(
    parent: &KernelModelConfig,
    runtime: &crate::computer_use::ComputerUseRuntime,
    tool_names: &[String],
) -> KernelModelConfig {
    let mut config = parent.clone();
    config.tools = crate::computer_use::child_tool_declarations(&parent.tools, tool_names);
    config.system_prompt = runtime.definition.system_prompt.clone();
    // 模型优先级：定义文件 < `[computer_use] model`（显式配置优先于角色模板）。
    let model = runtime
        .config
        .effective_model()
        .map(str::to_string)
        .or_else(|| {
            let from_definition = runtime.definition.model.trim();
            if from_definition.is_empty() || from_definition.eq_ignore_ascii_case("inherit") {
                None
            } else {
                Some(from_definition.to_string())
            }
        });
    if let Some(model) = model {
        config.model = model;
    }
    // 思考强度只覆盖生成选项里的那一项，其余选项沿用主模型通道。
    if !config.options.is_object() {
        // `null` 是「没给 options」的正常形状；非对象则说明宿主给错了，按没给处理。
        config.options = serde_json::json!({});
    }
    if let Some(options) = config.options.as_object_mut() {
        options.insert(
            "reasoning_effort".to_string(),
            Value::String(runtime.config.thinking_effort.clone()),
        );
    }
    config
}

/// 从子回合的消息流里取回工具结果文本：截图路径只能从这里补。
pub(crate) fn tool_outputs(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|message| {
            message
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

/// 内核自持的 SubAgent 工具入口：按工具名分发到任务执行、查询取消或 worktree 控制。
///
/// `call_id` 是发起本次批次的工具调用 id：随 `subagent.batch.created` 外发后，宿主才能把
/// 「查看会话」按钮挂到那张工具卡上（没有它的批次属于宿主自发入口，如 `/review`）。
pub(crate) fn run_subagent_tool(
    tool_name: &str,
    conn: &Rc<RefCell<Conn>>,
    arguments: &Map<String, Value>,
    call_id: &str,
) -> (bool, String) {
    let runtime = match SubAgentRuntime::load() {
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
    match tool_name {
        "forum" => {
            return run_forum_tool(
                conn,
                arguments,
                runtime.config.task_retention_minutes as f64 * 60.0,
                &runtime,
            )
        }
        "subagent_list" | "subagent_cancel" => {
            return run_subagent_query(tool_name, conn, arguments)
        }
        "subagent_wait" => return run_subagent_wait(conn, arguments),
        "subagent_apply_worktree" | "subagent_discard_worktree" => {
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
            return run_worktree_control(tool_name, arguments);
        }
        _ => {}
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

/// 内核侧的 SubAgent 所有者标识（协议一条连接只服务一个宿主）。
pub(crate) const SUBAGENT_OWNER_ID: &str = "kernel";

/// `forum`：主代理的协作入口。动作语义在 `controllers::subagents::forum`，这里只做
/// 「解析 action → 纯校验 → 执行」三步，并保证论坛实例在第一调用时才落地。
/// 子代理拿不到这个入口：`child_connection` 建的 `Conn` 里 `forum` 恒为 `None`，
/// 它们只能在收尾的 `<forum_event>` 里请求关闭或提交修复（见阶段 B 尾块解析）。
fn run_forum_tool(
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
        format!("assignee 不存在：{assignee}。先用 subagent_run 建任务，再填它的 task id。"),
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

/// `verify_command`：按工作区检查表跑固定 argv。
///
/// 这是 `verify` 角色唯一的执行入口。argv 全部来自 `verify.rs` 的表，模型只能选
/// 标识与更短超时，不能塞命令文本；cwd 固定在工作区根（Rust 仓库落在 `rust/`）。
pub(crate) fn run_verify_command(
    _conn: &Rc<RefCell<Conn>>,
    arguments: &Map<String, Value>,
) -> (bool, String) {
    use omnicrawl_controllers::subagents::verify::parse_verify_arguments_for;
    let runtime = match SubAgentRuntime::load() {
        Ok(runtime) => runtime,
        Err(detail) => {
            return (
                false,
                json_result_text(&top_level_error("SUBAGENT_DISABLED", &detail)),
            )
        }
    };
    let value = Value::Object(arguments.clone());
    let (check, timeout) = match parse_verify_arguments_for(
        runtime.workspace_kind,
        &value,
        "python3",
        runtime.config.verify_command_timeout_seconds,
    ) {
        Ok(parsed) => parsed,
        Err(error) => {
            return (
                false,
                json_result_text(&top_level_error("VERIFY_ARGUMENT_INVALID", error.message())),
            )
        }
    };
    let cwd = runtime.workspace_kind.command_root(&runtime.workspace_root);
    let outcome = match run_fixed_command(&check.argv, &cwd, timeout) {
        Ok(outcome) => outcome,
        Err(detail) => {
            return (
                false,
                json_result_text(&top_level_error("VERIFY_EXEC_FAILED", &detail)),
            )
        }
    };
    let ok = !outcome.timed_out && outcome.exit_code == Some(0);
    let result = json!({
        "ok": ok,
        "check": check.identifier,
        "label": check.label,
        "exit_code": outcome.exit_code,
        "timed_out": outcome.timed_out,
        "stdout": outcome.stdout,
        "stderr": outcome.stderr,
    });
    (ok, json_result_text(&result))
}

struct FixedCommandOutcome {
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

/// 跑一条固定 argv：并发收 stdout/stderr，按秒级超时强杀，输出只留尾部。
fn run_fixed_command(
    argv: &[String],
    cwd: &std::path::Path,
    timeout_seconds: i64,
) -> Result<FixedCommandOutcome, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let Some((program, args)) = argv.split_first() else {
        return Err("检查表里的命令为空。".to_string());
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 不弹控制台窗口：内核可能以 GUI 形态运行。
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动 {program} 失败：{error}"))?;
    let stdout = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    });
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_seconds.max(1) as u64);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().ok();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(error) => return Err(format!("等待 {program} 失败：{error}")),
        }
    };
    let stdout = stdout
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    let stderr = stderr
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    Ok(FixedCommandOutcome {
        exit_code: status.and_then(|status| status.code()),
        timed_out,
        stdout: tail_chars(&stdout, 4000),
        stderr: tail_chars(&stderr, 4000),
    })
}

/// 只留尾部：失败信息通常在最后，前面几万行对模型没价值。
fn tail_chars(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let tail: String = chars[chars.len() - limit..].iter().collect();
    format!("…（前 {} 字符已省略）\n{tail}", chars.len() - limit)
}

/// 把子代理收尾事件落到论坛上：没绑 Thread 或论坛不存在时只告警，不改任务结果。
///
/// `facts` 是层级一的结构核对来源；带 `collected=false` 时只核对 fix 帖归属。
fn apply_forum_event(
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
fn structural_facts(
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
fn notify_notice(conn: &Rc<RefCell<Conn>>, message: &str) {
    conn.borrow_mut().notify(HostEvent::Notice(MessagePayload {
        message: message.to_string(),
    }));
}

/// 把绑定 Thread 的注入快照提前算好，填进每个任务的 `thread_snapshot`。
/// 三条约束：Thread 必须存在且未结束；快照按本任务号过滤 Issue；论坛还没建时直接报
/// `FORUM_THREAD_NOT_FOUND`——能引用 `thread-N` 说明主代理先开过帖，这里正常不会走到。
fn attach_thread_snapshots(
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

/// `subagent_wait`：显式等待后台批次落定，再按 `subagent_list` 的形状返回结果。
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
                        "当前会话中未找到匹配的任务或批次，请用 subagent_list 核对。",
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
    let (ok, body) = run_subagent_query("subagent_list", conn, &query);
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

/// `subagent_list` / `subagent_cancel`：查询全部任务与取消活动任务。
pub(crate) fn run_subagent_query(
    tool_name: &str,
    conn: &Rc<RefCell<Conn>>,
    arguments: &Map<String, Value>,
) -> (bool, String) {
    let request = match query_request(tool_name, &Value::Object(arguments.clone())) {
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

/// 一个子任务从隔离区到公开结果的全过程：建工作树 → 跑子回合 → 收集产物 → 发事件。
///
/// `keep_full_text` 为真时把子 Agent 的收尾文本原样挂进结果的 `full_text`：
/// `/review` 这类宿主入口要自己解析结构化 JSON 报告，而公开的 `summary` 会按
/// `result_summary_chars` 截断，截断会直接把 JSON 打碎（与 Python `keep_full_text=True` 同义）。
///
/// `stream_conversation` 为真时子回合的过程文本与工具调用另发 `subagent.turn.text` /
/// `subagent.tool.*` 事件：宿主的子代理窗口靠这条流渲染，与「要不要完整结果」无关。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_task_in_isolation(
    runtime: &SubAgentRuntime,
    model_config: &KernelModelConfig,
    task: &PreparedTask,
    fork_messages: &[Value],
    conn: &Rc<RefCell<Conn>>,
    cancel: &CancelToken,
    workspace: &std::path::Path,
    keep_full_text: bool,
    stream_conversation: bool,
) -> Value {
    let view = task.view();
    if cancel.is_set() {
        return omnicrawl_controllers::subagents::coordinator::cancelled_payload(
            &view,
            "子任务已取消。",
        );
    }
    let session = if task.definition.isolation == "worktree" {
        match crate::worktree::create_session(workspace, &task.task_id, "HEAD", None) {
            Ok(session) => Some(session),
            Err(error) => {
                let result =
                    failure_payload(&view, "SUBAGENT_WORKTREE_ERROR", error.message(), None);
                return result;
            }
        }
    } else {
        None
    };
    let root = session
        .as_ref()
        .map(|session| session.worktree_path.to_string_lossy().to_string())
        .unwrap_or_else(|| workspace.to_string_lossy().to_string());
    let outcome = run_background_task(
        runtime,
        model_config,
        task,
        fork_messages,
        conn,
        cancel,
        Some(&root),
        stream_conversation,
    );
    // 产物先收：层级一要用 worktree 的真实改动清单，晚收就只能退回归属核对。
    let artifacts = session.as_ref().map(crate::worktree::collect_artifacts);
    let result = match outcome {
        Ok(execution) => {
            // 收尾尾块：先剥离再当结果正文，事件落到论坛上。解析失败只告警，
            // 「子代理没按格式交付」是质量问题，不是任务失败。
            let original = execution.final_text.clone();
            let (text, event) = parse_forum_event(&original);
            if event.is_none() && text.len() != original.len() {
                notify_notice(
                    conn,
                    "子代理的 <forum_event> 已剥离但内容无效（JSON 不合法、缺 evidence 或超限），按纯文本结果处理。",
                );
            }
            if let Some(event) = &event {
                let facts = structural_facts(conn, task, &artifacts, workspace);
                apply_forum_event(conn, task, event, &facts);
            }
            let execution = SubAgentExecution {
                final_text: text,
                ..execution
            };
            let mut result = runtime.completed_result(task, &execution);
            if keep_full_text {
                if let Some(object) = result.as_object_mut() {
                    object.insert("full_text".to_string(), Value::String(execution.final_text));
                }
            }
            result
        }
        Err((code, message)) if code == "SUBAGENT_CANCELLED" => {
            omnicrawl_controllers::subagents::coordinator::cancelled_payload(&view, &message)
        }
        Err((code, message)) => failure_payload(&view, &code, &message, None),
    };
    let result = match artifacts {
        Some(Ok(artifacts)) => attach_worktree_artifacts(result, &artifacts),
        Some(Err(error)) => attach_worktree_note(
            result,
            &format!("worktree 产物收集失败：{}", error.message()),
        ),
        None => result,
    };
    result
}

/// 把 worktree 产物摘要挂到子任务结果的 `artifacts` 上（与 Python 的 `[worktree]` 标记同义）。
pub(crate) fn attach_worktree_artifacts(mut result: Value, artifacts: &WorktreeArtifacts) -> Value {
    let lines = artifact_lines(Some(artifacts));
    if lines.is_empty() {
        return result;
    }
    if let Some(object) = result.as_object_mut() {
        let entry = json!({"type": "worktree", "content": lines.join("\n")});
        match object.get_mut("artifacts").and_then(Value::as_array_mut) {
            Some(items) => items.push(entry),
            None => {
                object.insert("artifacts".to_string(), Value::Array(vec![entry]));
            }
        }
    }
    result
}

/// 产物收集失败时留下可诊断的说明，不改动任务状态。
pub(crate) fn attach_worktree_note(mut result: Value, note: &str) -> Value {
    if let Some(object) = result.as_object_mut() {
        object.insert("worktree_note".to_string(), Value::String(note.to_string()));
    }
    result
}

/// `subagent_apply_worktree` / `subagent_discard_worktree`：把隔离改动写回主工作区或丢弃。
pub(crate) fn run_worktree_control(
    tool_name: &str,
    arguments: &Map<String, Value>,
) -> (bool, String) {
    let request = match worktree_control_request(tool_name, &Value::Object(arguments.clone())) {
        Ok(request) => request,
        Err((code, message)) => {
            return (false, json_result_text(&top_level_error(&code, &message)))
        }
    };
    match request {
        WorktreeControlRequest::Apply {
            key,
            strategy,
            cleanup,
        } => {
            let Some(session) = crate::worktree::find_session(&key, None) else {
                return (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_NOT_FOUND",
                        &format!("未找到 SubAgent worktree 会话：{key}"),
                    )),
                );
            };
            match crate::worktree::apply_to_main(&session, &strategy) {
                Ok(message) => {
                    if cleanup {
                        let _ = crate::worktree::cleanup_session(&session, true);
                    }
                    (
                        true,
                        json_result_text(&json!({
                            "applied": true,
                            "key": key,
                            "strategy": strategy,
                            "cleanup": cleanup,
                            "message": message,
                        })),
                    )
                }
                Err(error) => (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_MODEL_ERROR",
                        &format!("应用 worktree 失败：{}", error.message()),
                    )),
                ),
            }
        }
        WorktreeControlRequest::Discard {
            key,
            remove_branch,
            force,
        } => {
            let Some(session) = crate::worktree::find_session(&key, None) else {
                return (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_NOT_FOUND",
                        &format!("未找到 SubAgent worktree 会话：{key}"),
                    )),
                );
            };
            if !force {
                match crate::worktree::summarize_changes(&session) {
                    Ok(Some(changes)) => {
                        if let Some(reason) = discard_guard(changes) {
                            return (
                                false,
                                json_result_text(&top_level_error(
                                    "SUBAGENT_PERMISSION_DENIED",
                                    &reason,
                                )),
                            );
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        return (
                            false,
                            json_result_text(&top_level_error(
                                "SUBAGENT_MODEL_ERROR",
                                &format!(
                                    "worktree 变更检查失败（可传 force=true 强制丢弃）：{}",
                                    error.message()
                                ),
                            )),
                        )
                    }
                }
            }
            match crate::worktree::cleanup_session(&session, remove_branch) {
                Ok(()) => (
                    true,
                    json_result_text(&json!({
                        "discarded": true,
                        "key": key,
                        "remove_branch": remove_branch,
                        "force": force,
                        "message": format!("已清理 worktree 会话：{}", session.branch_name),
                    })),
                ),
                Err(error) => (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_MODEL_ERROR",
                        &format!("清理 worktree 失败：{}", error.message()),
                    )),
                ),
            }
        }
    }
}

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
fn forum_threads_projection(conn: &Conn) -> (Value, bool) {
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
            let (ok, body) = run_subagent_query("subagent_list", &conn, args.as_object().unwrap());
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
