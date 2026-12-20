use super::*;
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
    let screenshots =
        crate::computer_use::normalize_screenshot_paths(&screenshots, workspace.as_deref());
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
fn run_computer_use_loop(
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
        usage: Default::default(),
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
        review_history: super::super::review::ReviewHistory::from_history(&messages),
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
fn child_config(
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
fn tool_outputs(messages: &[Value]) -> Vec<String> {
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
