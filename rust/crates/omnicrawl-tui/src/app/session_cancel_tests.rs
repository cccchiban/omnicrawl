use super::*;

fn app() -> App {
    let options = Options {
        kernel: "omnicrawl".into(),
        model: "stub".into(),
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: String::new(),
        system_prompt: Some("test".into()),
        session_root: None,
        context_window_tokens: Some(128_000),
        approval: ApprovalMode::Auto,
        approval_from_cli: true,
        command_timeout_seconds: 1,
        tool_timeout_seconds: 1,
        native_vision: false,
        image_gen: Default::default(),
        advisor: Default::default(),
    };
    let kernel = KernelClient::from_streams(
        Box::new(std::io::BufReader::new(std::io::Cursor::new(
            Vec::<u8>::new(),
        ))),
        Box::new(std::io::sink()),
    );
    App::new(options, kernel, &std::env::temp_dir()).unwrap()
}

#[test]
fn new_session_does_not_wait_for_the_mcp_capability_lock() {
    let mut app = app();
    let manager = Arc::new(
        omnicrawl_mcp::client::McpClientManager::new(
            omnicrawl_mcp::config::McpConfig::default(),
            std::env::temp_dir(),
        )
        .without_capability_cache(),
    );
    app.registry_options.mcp = Some(manager.clone());
    app.rebuild_registry().unwrap();
    let (sender, receiver) = mpsc::channel();
    let worker = thread::spawn(move || {
        let _guard = manager.registry();
        sender.send(()).unwrap();
        thread::sleep(Duration::from_secs(1));
    });
    receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    let started = Instant::now();
    app.apply_new_session(&json!({"session_id":"20260102-000000-abcdef"}))
        .unwrap();
    let elapsed = started.elapsed();
    println!("new_session_receipt_elapsed={elapsed:?}");
    worker.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(250),
        "切会话不能重建能力表而等待旧任务：{elapsed:?}"
    );
    assert_eq!(
        app.registry.memory().session_id.as_deref(),
        Some("20260102-000000-abcdef")
    );
}

#[test]
fn late_completion_is_not_recorded_in_a_different_batch() {
    let mut app = app();
    let old = ToolCall {
        id: "old".into(),
        name: "read".into(),
        function_name: String::new(),
        arguments: Default::default(),
    };
    let new = ToolCall {
        id: "new".into(),
        name: "read".into(),
        function_name: String::new(),
        arguments: Default::default(),
    };
    app.state.start_batch(Id::Number(701), vec![new]);
    app.completion_sender
        .send(ToolCompletion {
            batch_id: Id::Number(700),
            index: 0,
            call: old,
            result: ToolResult {
                ok: true,
                output: "旧结果".into(),
                full_output: String::new(),
                error_code: None,
                retryable: false,
            },
            vision: None,
        })
        .unwrap();
    app.drain_completions();
    assert_eq!(
        app.state.batch_request_id(),
        Some(Id::Number(701)),
        "旧结果不能完成新批次"
    );
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        function_name: String::new(),
        arguments: arguments.as_object().cloned().unwrap_or_default(),
    }
}

fn ok_result(output: &str) -> ToolResult {
    ToolResult {
        ok: true,
        output: output.into(),
        full_output: String::new(),
        error_code: None,
        retryable: false,
    }
}

fn push_running(
    app: &mut App,
    batch_id: Id,
    index: usize,
    call: &ToolCall,
    timeout_seconds: i64,
    deadline: Option<Instant>,
) -> crate::tools::command::CancelToken {
    let cancel = app.registry.cancel_token().fork();
    app.running_tools.push(super::super::RunningToolCall {
        batch_id,
        index,
        call: call.clone(),
        cancel: cancel.clone(),
        timeout_seconds,
        deadline,
    });
    cancel
}

#[test]
fn interrupt_tool_stops_only_earliest_call_and_drops_its_late_completion() {
    let mut app = app();
    let batch_id = Id::Number(801);
    let shell = call("call-shell", "bash", json!({"command": "sleep 30"}));
    let read = call("call-read", "read", json!({"path": "README.md"}));
    let step = app.state.start_batch(batch_id.clone(), vec![shell.clone(), read.clone()]);
    assert!(matches!(step, crate::host::BatchStep::Execute(_)));
    app.state.begin_tool_run(&shell, Instant::now());
    app.state.begin_tool_run(&read, Instant::now());
    let shell_cancel = push_running(&mut app, batch_id.clone(), 0, &shell, 120, None);
    let read_cancel = push_running(&mut app, batch_id.clone(), 1, &read, 120, None);
    assert_eq!(app.running_tool_count(), 2);
    assert!(app.has_running_tool());

    assert!(app.interrupt_tool(), "应中断最早开始的调用");
    assert!(shell_cancel.is_cancelled(), "被中断调用的子令牌要取消");
    assert!(!read_cancel.is_cancelled(), "其他并行调用不受影响");
    assert_eq!(app.running_tool_count(), 1);
    assert!(app.has_running_tool());
    assert!(app.state.batch_has_result(0));
    assert!(!app.state.batch_has_result(1));
    assert!(
        !app.state.is_tool_stoppable("call-shell"),
        "被中断调用的停止入口应收起"
    );
    assert!(app.state.is_tool_stoppable("call-read"));

    // 迟到回执不得覆盖用户中断结果，也不能提前完成整批。
    app.completion_sender
        .send(ToolCompletion {
            batch_id: batch_id.clone(),
            index: 0,
            call: shell.clone(),
            result: ok_result("late-shell-output"),
            vision: None,
        })
        .unwrap();
    app.drain_completions();
    assert!(!app.state.batch_has_result(1), "其他调用仍在等待");

    assert!(app.state.record_tool_result(1, ok_result("read-ok"), None));
    let observations = app.state.take_observations(false).expect("整批就绪");
    let interrupted = &observations[0].result;
    assert!(!interrupted.ok);
    assert!(!interrupted.retryable, "用户中断不可自动重试");
    assert!(
        interrupted.output.contains("进程树"),
        "shell 中断应说明终止进程树：{}",
        interrupted.output
    );
    assert!(
        !interrupted.output.contains("late-shell-output"),
        "迟到结果不能覆盖已回填的中断结果：{}",
        interrupted.output
    );
    assert_eq!(observations[1].result.output, "read-ok");

    app.stop_all_running_tools();
    assert_eq!(app.running_tool_count(), 0);
    assert!(!app.has_running_tool());
    assert!(read_cancel.is_cancelled());
    assert!(!app.interrupt_tool(), "无批次时中断返回 false");
}

#[test]
fn interrupt_tool_reports_wait_only_for_non_shell_calls() {
    let mut app = app();
    let batch_id = Id::Number(802);
    let read = call("call-read", "read", json!({"path": "README.md"}));
    let later = call("call-bash", "bash", json!({"command": "echo ok"}));
    let _ = app
        .state
        .start_batch(batch_id.clone(), vec![read.clone(), later.clone()]);
    app.state.begin_tool_run(&read, Instant::now());
    app.state.begin_tool_run(&later, Instant::now());
    let _read_cancel = push_running(&mut app, batch_id.clone(), 0, &read, 10, None);
    let later_cancel = push_running(&mut app, batch_id.clone(), 1, &later, 10, None);

    assert!(app.interrupt_tool());
    assert!(!later_cancel.is_cancelled());
    assert!(app.state.record_tool_result(1, ok_result("done"), None));
    let observations = app.state.take_observations(false).expect("整批就绪");
    let interrupted = &observations[0].result;
    assert!(!interrupted.ok);
    assert!(!interrupted.retryable);
    assert!(
        interrupted.output.contains("无法硬停止") && interrupted.output.contains("副作用"),
        "不可硬停的工具要说明仅停止等待且可能有副作用：{}",
        interrupted.output
    );
}

#[test]
fn interrupt_tool_by_id_and_per_call_deadline_stay_within_current_batch() {
    let mut app = app();
    let batch_id = Id::Number(803);
    let first = call("call-first", "bash", json!({"command": "sleep 30"}));
    let second = call("call-second", "bash", json!({"command": "sleep 30"}));
    let _ = app
        .state
        .start_batch(batch_id.clone(), vec![first.clone(), second.clone()]);
    app.state.begin_tool_run(&first, Instant::now());
    app.state.begin_tool_run(&second, Instant::now());
    // 按原调用顺序登记；F8 取 Vec 中最前面的可停止调用。
    let first_cancel = push_running(&mut app, batch_id.clone(), 0, &first, 10, None);
    let second_cancel =
        push_running(&mut app, batch_id.clone(), 1, &second, 10, None);
    // 旧批次的残留追踪不应被当前批次的中断/超时选中。
    let old = call("call-old", "bash", json!({"command": "sleep 1"}));
    let old_cancel = push_running(
        &mut app,
        Id::Number(700),
        0,
        &old,
        10,
        Some(Instant::now().checked_sub(Duration::from_secs(1)).unwrap_or_else(Instant::now)),
    );

    assert!(!app.interrupt_tool_by_id(""));
    assert!(!app.interrupt_tool_by_id("not-running"));
    assert!(app.interrupt_tool_by_id("call-second"));
    assert!(second_cancel.is_cancelled());
    assert!(!first_cancel.is_cancelled());
    assert!(!old_cancel.is_cancelled());

    // 当前批次里只剩 first；旧批次残留不在当前批次，`interrupt_tool` 不会选中它。
    assert_eq!(app.running_tool_count(), 1);
    let _ = old;
    let _ = old_cancel;

    // 按调用计时：只有过了自己 deadline 的调用被收口，另一个继续运行。
    let slow = call("call-slow", "bash", json!({"command": "sleep 30"}));
    let slow2 = call("call-fast", "bash", json!({"command": "echo fast"}));
    let deadline_batch = Id::Number(804);
    let _ = app
        .state
        .start_batch(deadline_batch.clone(), vec![slow.clone(), slow2.clone()]);
    app.state.begin_tool_run(&slow, Instant::now());
    app.state.begin_tool_run(&slow2, Instant::now());
    let slow_cancel = push_running(
        &mut app,
        deadline_batch.clone(),
        0,
        &slow,
        1,
        Some(Instant::now().checked_sub(Duration::from_secs(1)).unwrap_or_else(Instant::now)),
    );
    let slow2_cancel = push_running(
        &mut app,
        deadline_batch.clone(),
        1,
        &slow2,
        10,
        Some(Instant::now() + Duration::from_secs(60)),
    );
    app.enforce_tool_deadline();
    assert!(slow_cancel.is_cancelled(), "超时调用要终止其子进程树");
    assert!(!slow2_cancel.is_cancelled(), "未到期的并行调用继续运行");
    assert_eq!(app.running_tool_count(), 1);
    assert!(app.state.batch_has_result(0));
    assert!(!app.state.batch_has_result(1));

    // 超时槽位同样拒绝迟到回执。
    app.completion_sender
        .send(ToolCompletion {
            batch_id: deadline_batch.clone(),
            index: 0,
            call: slow.clone(),
            result: ok_result("late-timeout-output"),
            vision: None,
        })
        .unwrap();
    app.drain_completions();
    assert!(!app.state.batch_has_result(1));
    assert!(app.state.record_tool_result(1, ok_result("fast-ok"), None));
    let observations = app.state.take_observations(false).expect("整批就绪");
    let timed_out = &observations[0].result;
    assert!(!timed_out.ok);
    assert!(
        timed_out.output.contains("timeout_seconds") && timed_out.output.contains("monitor"),
        "超时结果要建议显式 timeout_seconds 或 monitor：{}",
        timed_out.output
    );
    assert!(
        timed_out.output.contains("副作用"),
        "超时建议要先核查副作用：{}",
        timed_out.output
    );
    assert!(!timed_out.output.contains("late-timeout-output"));
    assert_eq!(observations[1].result.output, "fast-ok");
}

#[test]
fn continue_prompt_keeps_original_review_context_for_click_and_queue() {
    let original_intent = "把临时文件删掉，保留源码";
    let original_qa = "问题：要删除哪些？\n用户回答：只删 build 目录";
    for queued in [false, true] {
        let mut app = app();
        app.state.begin_turn(
            "turn-1".to_string(),
            original_intent.to_string(),
            Vec::new(),
            Vec::new(),
        );
        app.review_context.record_user_text(original_intent);
        app.review_context.record_ask_user("要删除哪些？", "只删 build 目录");
        app.state.interrupt_turn();
        assert!(app.state.can_continue_turn());
        if queued {
            app.pending_turn_submit = Some(Id::Number(1));
        }
        app.continue_interrupted_turn();
        if queued {
            assert!(app.state.has_queued_continue());
            app.pending_turn_submit = None;
            assert!(app.consume_pending_continue());
        }
        assert!(app.pending_turn_submit.is_some(), "继续应发出一次 turn.submit");
        assert_eq!(app.review_context.user_intent_summary, original_intent);
        assert_eq!(app.review_context.ask_user_qa, original_qa);
    }
}

#[test]
fn normal_submission_refreshes_review_user_intent() {
    let mut app = app();
    app.skill_suggest = None;
    app.review_context.record_user_text("旧任务");
    app.review_context.record_ask_user("要删除哪些？", "只删 build 目录");
    app.state.composer.insert("清理临时文件");
    app.submit_or_queue();
    assert_eq!(app.review_context.user_intent_summary, "清理临时文件");
    assert!(app.pending_turn_submit.is_some());
}

#[test]
fn startup_transition_preserves_first_key_and_paste() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    for (event, expected) in [
        (
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            "x",
        ),
        (Event::Paste("第一段文字".to_owned()), "第一段文字"),
    ] {
        let mut app = app();
        app.set_viewport(Rect::new(0, 0, 120, 32));
        let start = Instant::now();
        assert!(app.start_startup_transition(start));
        assert!(app.needs_redraw());
        app.tick_startup_transition(start + Duration::from_millis(320));
        assert!(app.needs_redraw());
        app.handle_event(event);
        assert!(!app.state.startup_transition_active());
        assert!(app.needs_redraw());
        assert_eq!(app.state.composer.text(), expected);
    }
}
