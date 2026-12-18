use super::*;

fn submit_count(harness: &Harness) -> usize {
    harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .count()
}

fn last_submit(harness: &Harness) -> Frame {
    harness
        .frames()
        .into_iter()
        .filter(|frame| frame.method() == Some("turn.submit"))
        .next_back()
        .expect("应有 turn.submit 帧")
}

/// 发一条成功确认，把 `pending_turn_submit` 收干净（否则 Esc 后的继续会走排队路径）。
fn acknowledge_submit(harness: &mut Harness, submit: &Frame) {
    let id = submit.id().expect("turn.submit 带 id");
    let id_text = match &id {
        Id::Number(value) => value.to_string(),
        other => panic!("id 应为数字：{other:?}"),
    };
    harness.send(&format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id_text},\"result\":{{\"turn_id\":\"turn-0\"}}}}\n"
    ));
    // 再跟一条可见通知做栅栏：看到它说明前面的响应已按顺序处理完，
    // `pending_turn_submit` 已经清空。
    harness.send(
        "{\"jsonrpc\":\"2.0\",\"method\":\"turn.notice\",\"params\":{\"message\":\"ack-marker\"}}\n",
    );
    harness.expect_ready(
        |app| {
            app.state
                .records
                .iter()
                .any(|record| matches!(record, Record::Notice(text) if text == "ack-marker"))
        },
        "等待 turn.submit 回执处理完",
    );
}

fn interrupt_after_ack(harness: &mut Harness) {
    harness.app.handshake().expect("握手");
    disable_suggestions(harness);
    type_text(harness, "旧任务");
    harness.press(KeyCode::Enter);
    let submit = last_submit(harness);
    acknowledge_submit(harness, &submit);
    assert!(harness.app.state.turn.is_running());
    harness.press(KeyCode::Esc);
    assert!(!harness.app.state.turn.is_running());
    assert!(
        harness.app.state.can_continue_turn(),
        "前台 Esc 取消后应提供继续入口"
    );
}

#[test]
fn f6_after_foreground_cancel_submits_a_resume_turn_and_keeps_the_draft() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    interrupt_after_ack(&mut harness);
    assert!(
        harness
            .app
            .state
            .records
            .iter()
            .any(|record| matches!(record, Record::Failure { message, retryable: false } if message == "已取消当前回合。")),
        "保留原取消文案"
    );
    assert_eq!(
        harness.app.state.status.as_deref(),
        Some(omnicrawl_tui::state::TURN_INTERRUPTED_STATUS),
        "状态行要明确标出前台取消"
    );

    // 输入框草稿：继续不能吞掉它。
    harness.app.state.composer.insert("未发送草稿");
    let before = submit_count(&harness);
    harness.press(KeyCode::F(6));

    assert_eq!(submit_count(&harness), before + 1, "F6 只提交一条继续提示");
    assert!(harness.app.state.turn.is_running());
    assert_eq!(
        harness.app.state.composer.text(),
        "未发送草稿",
        "继续不能清空或吞掉输入框草稿"
    );
    let params = last_submit(&harness).params.unwrap_or(Value::Null);
    assert_eq!(params["resume"], json!(true), "继续是内核侧续跑（resume），不塞提示词：{params}");
    assert_eq!(params["user_text"], json!(""), "续跑不带任何合成提示词：{params}");
    assert!(
        params.get("retry").is_none() || params["retry"] == json!(false),
        "继续不是失败重试：{params}"
    );
    assert!(
        params.get("background").is_none() || params["background"] == json!(false),
        "继续是前台回合：{params}"
    );
    assert!(
        params.get("images").is_none() || params["images"] == json!([]),
        "继续不能重发任何附件：{params}"
    );
    assert_eq!(
        harness
            .app
            .state
            .records
            .iter()
            .filter(|record| matches!(record, Record::User(user) if user.text == "旧任务"))
            .count(),
        1,
        "继续不能重发原始用户消息"
    );

    // 再按 F6 / 再点不能重复提交（入口已消费 + 回合在跑）。
    harness.press(KeyCode::F(6));
    assert_eq!(submit_count(&harness), before + 1);
    assert!(!harness.app.state.can_continue_turn());
}

#[test]
fn clicking_continue_submits_once_and_ignores_repeat_clicks() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    interrupt_after_ack(&mut harness);
    let viewport = Rect::new(0, 0, 80, 24);
    harness.app.set_viewport(viewport);
    let conversation = omnicrawl_tui::ui::layout(viewport, &harness.app.state).conversation;
    let row = (0..conversation.height as usize)
        .find(|row| {
            matches!(
                omnicrawl_tui::ui::conversation::hit_test(
                    &harness.app.state,
                    conversation,
                    harness.app.state.scroll_from_bottom,
                    *row,
                ),
                Some(omnicrawl_tui::ui::conversation::LineHit::ContinueTurn { .. })
            )
        })
        .expect("前台取消后应画出 [ 继续 ] 按钮");
    let text = omnicrawl_tui::ui::conversation::text_area(conversation);
    let (start, width) = omnicrawl_tui::ui::conversation::continue_button_columns(
        &harness.app.state,
        conversation,
        harness.app.state.scroll_from_bottom,
        row,
    )
    .expect("继续按钮列区间");
    let column = text.x + start + width / 2;
    let y = conversation.y + row as u16;

    // 悬停：继续按钮记下悬停态。
    harness
        .app
        .handle_event(mouse(MouseEventKind::Moved, column, y));
    assert!(harness.app.state.continue_button_hover());

    let before = submit_count(&harness);
    harness
        .app
        .handle_event(mouse(MouseEventKind::Down(MouseButton::Left), column, y));
    assert_eq!(submit_count(&harness), before + 1, "点 [ 继续 ] 应提交一次");
    assert_eq!(
        last_submit(&harness).params.unwrap_or(Value::Null)["resume"],
        json!(true)
    );

    // 连点：按钮已消失/入口已消费，不能再次提交。
    harness
        .app
        .handle_event(mouse(MouseEventKind::Down(MouseButton::Left), column, y));
    assert_eq!(submit_count(&harness), before + 1);
}

#[test]
fn continue_hover_and_click_only_accept_button_columns() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    interrupt_after_ack(&mut harness);
    let viewport = Rect::new(0, 0, 80, 24);
    harness.app.set_viewport(viewport);
    let conversation = omnicrawl_tui::ui::layout(viewport, &harness.app.state).conversation;
    let row = (0..conversation.height as usize)
        .find(|row| {
            matches!(
                omnicrawl_tui::ui::conversation::hit_test(
                    &harness.app.state,
                    conversation,
                    harness.app.state.scroll_from_bottom,
                    *row,
                ),
                Some(omnicrawl_tui::ui::conversation::LineHit::ContinueTurn { .. })
            )
        })
        .expect("前台取消后应画出 [ 继续 ] 按钮");
    let text = omnicrawl_tui::ui::conversation::text_area(conversation);
    let (start, width) = omnicrawl_tui::ui::conversation::continue_button_columns(
        &harness.app.state,
        conversation,
        harness.app.state.scroll_from_bottom,
        row,
    )
    .expect("继续按钮列区间");
    let y = conversation.y + row as u16;
    let before = submit_count(&harness);
    for column in [
        text.x + start - 1,
        text.x + start + width,
        text.x + start + width + 1,
        text.x + start + width + 2,
        text.x + start + width + 10,
    ] {
        harness
            .app
            .handle_event(mouse(MouseEventKind::Moved, column, y));
        assert!(
            !harness.app.state.continue_button_hover(),
            "空白或 F6 提示列不应触发悬停：{column}"
        );
        harness
            .app
            .handle_event(mouse(MouseEventKind::Down(MouseButton::Left), column, y));
        assert_eq!(submit_count(&harness), before, "空白或 F6 提示列不应提交：{column}");
    }

    // 落在 [ 继续 ] 字符列内仍然悬停并点击生效。
    let inside = text.x + start + width / 2;
    harness
        .app
        .handle_event(mouse(MouseEventKind::Moved, inside, y));
    assert!(harness.app.state.continue_button_hover());
    harness
        .app
        .handle_event(mouse(MouseEventKind::Down(MouseButton::Left), inside, y));
    assert_eq!(submit_count(&harness), before + 1);
}

#[test]
fn continue_clicked_while_previous_submit_is_still_wrapping_up_queues_instead_of_submitting() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手");
    disable_suggestions(&mut harness);
    type_text(&mut harness, "旧任务");
    harness.press(KeyCode::Enter);
    // 故意不确认 turn.submit：Esc 后 pending_turn_submit 仍挂着。
    harness.press(KeyCode::Esc);
    assert!(harness.app.state.can_continue_turn());
    let before = submit_count(&harness);
    harness.press(KeyCode::F(6));
    assert_eq!(
        submit_count(&harness),
        before,
        "上轮还在收尾时不能抢发第二条 turn.submit"
    );
    assert!(
        harness.app.state.has_queued_continue(),
        "应先排入待执行状态，交给接线方在响应后消费"
    );
    assert!(!harness.app.state.can_continue_turn());

    // 防连击：再按一次不会重复排入，也不会有新的提交。
    harness.press(KeyCode::F(6));
    assert!(harness.app.state.has_queued_continue());
    assert_eq!(submit_count(&harness), before);
}

#[test]
fn continue_is_not_offered_for_background_cancel_or_after_user_submits_next_turn() {
    // 后台回合取消：不提供继续。
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    harness.app.handshake().expect("握手");
    disable_suggestions(&mut harness);
    harness.app.state.begin_background_turn("background-0".to_string());
    harness.app.state.interrupt_turn();
    assert!(!harness.app.state.can_continue_turn());
    let before = submit_count(&harness);
    harness.press(KeyCode::F(6));
    assert_eq!(submit_count(&harness), before);

    // 前台取消后用户提交下一轮：继续入口立即作废。
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    interrupt_after_ack(&mut harness);
    type_text(&mut harness, "下一轮");
    harness.press(KeyCode::Enter);
    assert!(!harness.app.state.can_continue_turn());
    let before = submit_count(&harness);
    harness.press(KeyCode::F(6));
    assert_eq!(submit_count(&harness), before, "已提交下一轮后 F6 不能继续旧回合");
}

fn setup_running_tool(harness: &mut Harness, id: &str, second: Option<&str>) {
    harness.app.handshake().expect("握手");
    harness.app.set_viewport(VIEWPORT);
    harness.app.state.begin_turn(
        "turn-1".to_string(),
        "跑工具".to_string(),
        Vec::new(),
        Vec::new(),
    );
    let mut calls = vec![("bash", id)];
    if let Some(second) = second {
        calls.push(("read", second));
    }
    for (name, call_id) in calls {
        let call = omnicrawl_core::ToolCall {
            name: name.to_string(),
            arguments: json!({"command": "sleep 9"}).as_object().cloned().unwrap_or_default(),
            id: call_id.to_string(),
            function_name: name.to_string(),
        };
        let now = Instant::now();
        harness.app.state.apply(
            &omnicrawl_ipc::bridge::HostEvent::ToolStarted(
                omnicrawl_ipc::bridge::ToolStartedPayload {
                    step: 1,
                    call: call.clone(),
                },
            ),
            now,
        );
        harness.app.state.begin_tool_run(&call, now);
    }
}

const VIEWPORT: Rect = Rect::new(0, 0, 100, 30);

fn tool_button_at(harness: &Harness, target_id: &str) -> Option<(usize, (u16, u16))> {
    let conversation =
        omnicrawl_tui::ui::layout(VIEWPORT, &harness.app.state).conversation;
    (0..conversation.height as usize).find_map(|row| {
        let kind = omnicrawl_tui::ui::conversation::card_button_kind(
            &harness.app.state,
            conversation,
            harness.app.state.scroll_from_bottom,
            row,
        )?;
        if kind != omnicrawl_tui::ui::conversation::CardButtonKind::ToolStop {
            return None;
        }
        let hit = omnicrawl_tui::ui::conversation::hit_test(
            &harness.app.state,
            conversation,
            harness.app.state.scroll_from_bottom,
            row,
        )?;
        let omnicrawl_tui::ui::conversation::LineHit::ToolCard { call_id } = hit else {
            return None;
        };
        (call_id == target_id).then(|| {
            let button = omnicrawl_tui::ui::conversation::card_button_columns(
                &harness.app.state,
                conversation,
                harness.app.state.scroll_from_bottom,
                row,
            )
            .expect("按钮列区间");
            (row, button)
        })
    })
}

#[test]
fn stop_tool_button_is_scoped_to_its_own_call_and_f8_handles_earliest() {
    let mut harness = Harness::start(HANDSHAKE, ApprovalMode::Manual);
    setup_running_tool(&mut harness, "c1", Some("c2"));
    assert!(harness.app.state.is_tool_stoppable("c1"));
    assert!(harness.app.state.is_tool_stoppable("c2"));
    assert_eq!(harness.app.state.first_stoppable_tool(), Some("c1"));

    let conversation = omnicrawl_tui::ui::layout(VIEWPORT, &harness.app.state).conversation;
    let text = omnicrawl_tui::ui::conversation::text_area(conversation);

    // 只有目标卡自己的按钮命中；点 c2 的按钮只针对 c2。
    let (row, (start, width)) = tool_button_at(&harness, "c2").expect("c2 卡应有 [ 停止 ]");
    let column = text.x + start + width / 2;
    let y = conversation.y + row as u16;
    harness
        .app
        .handle_event(mouse(MouseEventKind::Moved, column, y));
    assert_eq!(harness.app.state.stop_button_hover(), Some("c2"));
    assert_eq!(
        harness.app.state.subagent_view_hover(),
        None,
        "停止按钮不能点亮查看会话按钮"
    );
    harness
        .app
        .handle_event(mouse(MouseEventKind::Down(MouseButton::Left), column, y));
    let notice = harness
        .app
        .state
        .notice_line_text(Instant::now())
        .unwrap_or_default()
        .to_string();
    assert!(notice.contains("c2"), "点击应按 call_id 命中 c2：{notice:?}");
    assert!(!notice.contains("c1"), "不能误停另一条调用：{notice:?}");

    // 点卡片正文（同一行但不在按钮列上）只做折叠，不触发停止。
    let body_column = if start > 0 {
        text.x + start - 1
    } else {
        text.x + start + width
    };
    assert!(
        !(body_column >= text.x + start && body_column < text.x + start + width),
        "测试点必须落在按钮列之外"
    );
    let before_notice = harness
        .app
        .state
        .notice_line_text(Instant::now())
        .unwrap_or_default()
        .to_string();
    harness
        .app
        .handle_event(mouse(MouseEventKind::Down(MouseButton::Left), body_column, y));
    let after_notice = harness
        .app
        .state
        .notice_line_text(Instant::now())
        .unwrap_or_default()
        .to_string();
    assert_eq!(before_notice, after_notice, "点正文不能误触停止");

    // F8：没有面板阻挡时走 interrupt_tool（默认最早 c1），不是「没有可停止工具」。
    harness.press(KeyCode::F(8));
    let notice = harness
        .app
        .state
        .notice_line_text(Instant::now())
        .unwrap_or_default()
        .to_string();
    assert!(!notice.is_empty());
    assert!(
        !notice.contains("当前没有正在执行且可停止的工具"),
        "有可停止工具时 F8 应走停止逻辑：{notice:?}"
    );

    // 都结束后按 F8 只给提示，不误触。
    harness.app.state.cancel_batch();
    harness.press(KeyCode::F(8));
    let notice = harness
        .app
        .state
        .notice_line_text(Instant::now())
        .unwrap_or_default()
        .to_string();
    assert!(notice.contains("当前没有正在执行且可停止的工具"), "{notice:?}");
}