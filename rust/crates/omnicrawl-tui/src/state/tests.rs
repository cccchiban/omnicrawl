//! 由 `state.rs` 迁出：状态机与回放用例。

use super::*;

#[cfg(test)]
mod tests {
    use super::*;
    use omnicrawl_core::{ToolCall, ToolResult};
    use omnicrawl_ipc::bridge::{
        TextPayload, TodoUpdatePayload, TokenUsagePayload, ToolEventPayload, ToolStartedPayload,
        TurnFinishedPayload,
    };
    use serde_json::json;

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            name: name.to_string(),
            arguments: json!({"path": "a.py"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            id: id.to_string(),
            function_name: name.to_string(),
        }
    }

    fn state() -> AppState {
        let mut state = AppState::new(
            "demo".to_string(),
            "test-model".to_string(),
            ApprovalMode::Manual,
        );
        // 用例只验流水：目录指到临时区，且不给可执行文件（否则真会弹窗跑起工作台）。
        // 每次新建一个子目录：用例并行跑，共用目录时清理会互相删掉对方的流水。
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        state.subagent_stream_root =
            std::env::temp_dir().join(format!("oc-state-subwin-{}-{unique}", std::process::id()));
        state
    }

    #[test]
    fn opening_model_menu_closes_sessions_menu_and_locates_current() {
        let mut state = state();
        state.open_sessions_menu(vec![SessionMenuItem {
            session_id: "s1".to_string(),
            updated_at: "09-25 14:30".to_string(),
            message_count: 1,
            title: "会话".to_string(),
            is_current: true,
        }]);
        assert!(state.sessions_menu.is_open());
        state.open_model_menu(vec![
            ModelMenuItem {
                selection: "m1".to_string(),
                label: "模型 1".to_string(),
                detail: "p1/m1".to_string(),
                is_current: false,
            },
            ModelMenuItem {
                selection: "m2".to_string(),
                label: "模型 2".to_string(),
                detail: "p2/m2".to_string(),
                is_current: true,
            },
        ]);
        assert!(state.model_menu.is_open());
        assert!(!state.sessions_menu.is_open(), "打开模型菜单会收起会话菜单");
        assert_eq!(state.model_menu.selection(), 1, "默认定位当前模型项");
    }

    #[test]
    fn deltas_merge_into_one_record_per_segment() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload { text: "想".into() }),
            now,
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "一下".into(),
            }),
            now,
        );
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "回答".into(),
            }),
            now,
        );
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "结束".into(),
            }),
            now,
        );

        assert_eq!(
            state.records.len(),
            3,
            "用户 + 思考 + 正文：{:?}",
            state.records
        );
        assert_eq!(
            state.records[0],
            Record::User(UserRecord::text_only("问一句"))
        );
        assert_eq!(state.records[1], Record::Reasoning("想一下".to_string()));
        assert_eq!(state.records[2], Record::Assistant("回答结束".to_string()));
    }

    /// 空增量不立记录：渠道在思考开始/结束时送来的空串曾让会话区多出一条空思考段。
    #[test]
    fn empty_deltas_never_create_records() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload { text: "".into() }),
            now,
        );
        state.apply(&HostEvent::Delta(TextPayload { text: "".into() }), now);
        assert_eq!(state.records.len(), 1, "只剩用户那条：{:?}", state.records);

        // 已经有思考段时，随后的空片也不该改变它的内容。
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload { text: "想".into() }),
            now,
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload { text: "".into() }),
            now,
        );
        assert_eq!(state.records[1], Record::Reasoning("想".to_string()));
    }

    /// 思考段按时间铺开：大突发不会在同一帧里整段蹦出，但几帧内一定能铺完。
    #[test]
    fn reasoning_reveal_spreads_a_burst_across_frames() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        let burst: String = "想".repeat(300);
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: burst.clone(),
            }),
            now,
        );

        let total = burst.chars().count();
        assert_eq!(
            state.reasoning_visible_chars(1, total),
            total,
            "首片到达就该整片可见：慢流不必等显现器追上来"
        );

        // 再来一大批：这一段才需要摊开。
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "续".repeat(600),
            }),
            now,
        );
        let total = 900;
        assert!(
            state.reasoning_visible_chars(1, total) < total,
            "同一段里的后续突发不该立刻整段可见"
        );
        assert!(state.is_reasoning_revealing());

        // 逐帧推进：每帧只铺开一部分，绝不会一帧到齐。
        let mut frames = 0;
        let mut at = now;
        while state.tick_reasoning_reveal(at) {
            frames += 1;
            // 模拟 20ms 一帧。
            at += Duration::from_millis(20);
            let visible = state.reasoning_visible_chars(1, total);
            assert!(visible < total, "还有剩就该「没铺完」，第 {frames} 帧");
            assert!(frames < 400, "铺开过程不该无限长");
        }
        assert_eq!(
            state.reasoning_visible_chars(1, total),
            total,
            "最终必须铺完"
        );
        assert!(!state.is_reasoning_revealing());

        // 记录本身始终是完整思考：截断只发生在渲染层。
        assert_eq!(
            state.records[1],
            Record::Reasoning("想".repeat(300) + &"续".repeat(600))
        );
    }

    /// 慢流与到达节奏一致：每一片到达就立刻可见，不额外滞后于模型。
    #[test]
    fn reasoning_reveal_keeps_up_with_a_slow_stream() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload { text: "想".into() }),
            now,
        );
        assert_eq!(
            state.reasoning_visible_chars(1, 1),
            1,
            "首片到达立刻显示，不必等一帧"
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "一下".into(),
            }),
            now,
        );
        assert_eq!(
            state.reasoning_visible_chars(1, 3),
            1,
            "后续分片按显现节奏补上，不抢在到达当刻全部甩出"
        );
        state.tick_reasoning_reveal(now + Duration::from_millis(50));
        assert_eq!(
            state.reasoning_visible_chars(1, 3),
            3,
            "50ms 内就该跟上这十几个字符级的增量"
        );
    }

    #[test]
    fn reasoning_reveal_keeps_fast_stream_backlog_bounded() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".into(), "问".into(), Vec::new(), Vec::new());
        let mut total = 0;
        for frame in 0..50 {
            let at = now + Duration::from_millis(frame * 20);
            state.apply(
                &HostEvent::ReasoningDelta(TextPayload {
                    text: "想".repeat(1000),
                }),
                at,
            );
            total += 1000;
            state.tick_reasoning_reveal(at);
        }
        let visible = state.reasoning_visible_chars(1, total);
        assert!(
            total - visible <= 12_000,
            "高速流积压过大：{visible}/{total}"
        );
        assert!(visible < total, "仍须保留突发内容的平滑显现");
        for frame in 50..100 {
            state.tick_reasoning_reveal(now + Duration::from_millis(frame * 20));
        }
        assert_eq!(state.reasoning_visible_chars(1, total), total);
        assert!(!state.is_reasoning_revealing());
    }

    #[test]
    fn reasoning_reveal_budget_depends_on_time_not_tick_count() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".into(), "问".into(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload { text: "首".into() }),
            now,
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "续".repeat(1000),
            }),
            now,
        );
        let at = now + Duration::from_millis(20);
        state.tick_reasoning_reveal(at);
        let visible = state.reasoning_visible_chars(1, 1001);
        for _ in 0..100 {
            state.tick_reasoning_reveal(at);
        }
        assert_eq!(state.reasoning_visible_chars(1, 1001), visible);
    }

    /// 折叠/展开正在流式输出的思考段：不能把已铺开的内容清掉重铺。
    ///
    /// 回归的是「点击折叠（或展开）后，后续增量被当成首片、整段思考从头再流一遍」：
    /// `settle` 只关掉逐帧揭示，必须保留当前下标，后续增量才认得「还是这一条」。
    #[test]
    fn toggling_a_reasoning_block_does_not_restart_the_stream() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "第一段".repeat(20),
            }),
            now,
        );
        // 铺一部分但还没铺完，此时用户点了折叠。
        state.tick_reasoning_reveal(now);
        state.toggle_reasoning_expanded(1);
        assert_eq!(
            state.reasoning_visible_chars(1, 60),
            60,
            "用户操作后当场显示全文，不等逐帧铺开"
        );
        assert!(!state.is_reasoning_revealing(), "不该还在逐帧揭示");

        // 思考继续流：新内容直接追加显示，不能退回从第 0 个字符重铺。
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "第二段".to_string(),
            }),
            now,
        );
        assert_eq!(
            state.reasoning_visible_chars(1, 63),
            63,
            "后续增量应整段可见，不得从头重铺"
        );
        assert!(
            !state.tick_reasoning_reveal(now),
            "已经停止揭示的段不该再驱动帧循环"
        );
        assert_eq!(
            state.reasoning_visible_chars(1, 63),
            63,
            "推进帧也不能把可见长度退回去"
        );
    }

    /// 同一段思考反复折叠/展开，可见长度始终等于全文。
    #[test]
    fn repeated_toggles_keep_the_full_text_visible() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "想".repeat(100),
            }),
            now,
        );
        for _ in 0..4 {
            state.toggle_reasoning_expanded(1);
            assert_eq!(state.reasoning_visible_chars(1, 100), 100);
            state.apply(
                &HostEvent::ReasoningDelta(TextPayload { text: "续".into() }),
                now,
            );
        }
        assert_eq!(
            state.reasoning_visible_chars(1, 104),
            104,
            "四次折叠/展开后仍应按全文显示"
        );
    }

    /// 收口路径：回合结束时把还没铺的部分补完，但**不退回**「整段一次性塌下来」的老行为。
    ///
    /// 回归的是「一口气输出」：以前 `turn.finished` 直接 `settle()`，最后一大段思考会在
    /// 收口那一瞬整块出现。现在是先把 backlog 补到最新，收口后到达的增量仍按节奏铺开。
    #[test]
    fn reasoning_reveal_catches_up_on_turn_end_and_keeps_streaming_after() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "想".repeat(200),
            }),
            now,
        );
        // 首片立即可见。
        assert_eq!(state.reasoning_visible_chars(1, 200), 200);

        // 又一波突发：先只显示一部分，回合收口后补完。
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "再".repeat(200),
            }),
            now,
        );
        assert!(
            state.reasoning_visible_chars(1, 400) < 400,
            "突发不该在到达当刻整段可见（否则这条用例是空的）"
        );
        state.apply(
            &HostEvent::TurnFinished(TurnFinishedPayload {
                turn_id: "t1".to_string(),
                final_text: "答复".to_string(),
                reasoning: String::new(),
                model_turns: 1,
                tool_calls: 0,
                paused: false,
                post_compaction_context_tokens: None,
            }),
            now,
        );
        assert_eq!(
            state.reasoning_visible_chars(1, 400),
            400,
            "收口要把没铺完的补到最新，不留半句在屏幕上"
        );

        // 回放历史属于「已发生的事实」，直接全文显示。
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "又".repeat(100),
            }),
            now,
        );
        state.replay_history(&[]);
        assert!(!state.is_reasoning_revealing());
    }

    /// 展开/收起与收口不同：那是用户主动查看，必须当场给全文并停止逐帧揭示。
    #[test]
    fn settling_is_reserved_for_user_actions_and_replay() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "想".repeat(200),
            }),
            now,
        );
        state.settle_reasoning_reveal();
        assert_eq!(state.reasoning_visible_chars(1, 200), 200);
        assert!(!state.is_reasoning_revealing());
    }

    /// 正文（非思考）不受显现机制影响：它一直是即时逐片追加。
    #[test]
    fn reasoning_reveal_never_truncates_assistant_text() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "正".repeat(500),
            }),
            now,
        );
        assert_eq!(state.records[1], Record::Assistant("正".repeat(500)));
        assert!(
            !state.is_reasoning_revealing(),
            "正文不参与显现，不该出现「还在铺」的状态"
        );
    }

    #[test]
    fn tool_cards_track_status_body_and_elapsed() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn(
            "t1".to_string(),
            "跑一下".to_string(),
            Vec::new(),
            Vec::new(),
        );
        let tool_call = call("c1", "bash");
        state.apply(
            &HostEvent::ToolStarted(ToolStartedPayload {
                step: 1,
                call: tool_call.clone(),
            }),
            now,
        );
        state.apply(
            &HostEvent::ToolFinished(ToolEventPayload {
                call: tool_call.clone(),
                result: ToolResult {
                    ok: false,
                    output: "第一行\n第二行".to_string(),
                    full_output: String::new(),
                    error_code: Some("denied".to_string()),
                    retryable: false,
                },
            }),
            now + Duration::from_millis(120),
        );

        match state.records.last() {
            Some(Record::Tool(card)) => {
                assert_eq!(card.status, ToolStatus::Denied);
                assert_eq!(card.body, "第一行\n第二行");
                assert_eq!(card.elapsed, Some(Duration::from_millis(120)));
            }
            other => panic!("应当有工具卡，实际：{other:?}"),
        }
    }

    /// 同一个后台任务的每批增量都落在同一张卡上：状态行换新、事件行累积。
    #[test]
    fn monitor_batches_merge_into_one_card_per_task() {
        let mut state = state();
        state.push_monitor_batch(
            "m1",
            "running",
            "Monitor · m1 · running\n[system] 已启动，shell=bash。".to_string(),
        );
        state.push_monitor_batch(
            "m1",
            "running",
            "Monitor · m1 · running\n[stdout] ready in 300ms".to_string(),
        );
        state.push_monitor_batch(
            "m1",
            "completed",
            "Monitor · m1 · completed\n[stdout] done".to_string(),
        );

        let cards: Vec<&ToolCard> = state
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Tool(card) => Some(card),
                _ => None,
            })
            .collect();
        assert_eq!(cards.len(), 1, "一个后台任务只占一张卡：{cards:?}");
        assert_eq!(cards[0].call_id, "monitor:m1");
        assert_eq!(cards[0].status, ToolStatus::Ok, "终态跟随最新快照");
        assert_eq!(
            cards[0].body,
            "Monitor · m1 · completed\n[system] 已启动，shell=bash。\n[stdout] ready in 300ms\n[stdout] done",
            "状态行原地替换，事件行按批追加"
        );
        assert!(cards[0].elapsed.is_some(), "终态卡片的耗时要落定");
    }

    /// 不同后台任务各自一张卡，互不覆盖。
    #[test]
    fn monitor_batches_of_different_tasks_keep_separate_cards() {
        let mut state = state();
        state.push_monitor_batch("m1", "running", "Monitor · m1 · running".to_string());
        state.push_monitor_batch("m2", "running", "Monitor · m2 · running".to_string());
        state.push_monitor_batch(
            "m1",
            "running",
            "Monitor · m1 · running\n[stdout] 一行".to_string(),
        );

        let ids: Vec<&str> = state
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Tool(card) => Some(card.call_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["monitor:m1", "monitor:m2"]);
        let m1 = match &state.records[0] {
            Record::Tool(card) => card,
            other => panic!("第一张应是 m1 的卡：{other:?}"),
        };
        assert_eq!(m1.body.lines().count(), 2, "m1 的第二批追加到自己的卡上");
    }

    /// 「立即结束」按钮的两类卡片都要能定位到任务 id。
    ///
    /// 真实 `monitor` 工具卡的 `call_id` 是内核 id（如 `call_1`），任务 id 只在参数里；
    /// 只认 `monitor:` 前缀时按钮画得出来却点不动、也不亮——用户报的正是这个。
    #[test]
    fn monitor_task_id_resolves_both_card_shapes() {
        let mut state = state();
        // 归并卡：任务 id 在 call_id 里。
        state.push_monitor_batch("m1", "running", "Monitor · m1 · running".to_string());
        assert_eq!(state.monitor_task_id("monitor:m1").as_deref(), Some("m1"));

        // 真实工具卡：任务 id 在参数里，工具名可能带命名空间前缀。
        let mut running = call("call_1", "monitor");
        running.arguments = json!({"action": "poll", "monitor_id": "m2", "wait_seconds": 30})
            .as_object()
            .cloned()
            .unwrap_or_default();
        state.begin_tool_run(&running, Instant::now());
        assert_eq!(state.monitor_task_id("call_1").as_deref(), Some("m2"));

        // 非 monitor 工具、缺 monitor_id、终态卡片都不该给出任务 id。
        let bash = call("call_2", "bash");
        state.begin_tool_run(&bash, Instant::now());
        assert_eq!(state.monitor_task_id("call_2"), None);
        let mut no_id = call("call_3", "monitor");
        no_id.arguments = json!({"action": "list"})
            .as_object()
            .cloned()
            .unwrap_or_default();
        state.begin_tool_run(&no_id, Instant::now());
        assert_eq!(state.monitor_task_id("call_3"), None);
        assert_eq!(state.monitor_task_id("monitor:"), None);
        assert_eq!(state.monitor_task_id("不存在"), None);

        state.finish_tool_run(
            &running,
            &ToolResult {
                ok: true,
                output: "已返回".to_string(),
                full_output: String::new(),
                error_code: None,
                retryable: false,
            },
            Instant::now(),
        );
        assert_eq!(
            state.monitor_task_id("call_1"),
            None,
            "跑完的卡片没有按钮，也就不该再给出任务 id"
        );
    }

    #[test]
    fn stream_rollback_drops_half_streamed_record() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "半截".into(),
            }),
            now,
        );
        state.apply(&HostEvent::StreamRollback, now);
        assert_eq!(state.records.len(), 1, "正文记录应被撤销");
        assert!(state.telemetry.rate.value().is_none(), "回滚后速度归零");
    }

    /// 状态行写在输入块里：`Status` / `RetryStatus` / `ProtocolWait` 都必须把输入块置脏。
    ///
    /// 这三个事件以前直接给 `state.status` 赋值（绕过 `set_status`），三块刷新判定「没变」
    /// 就让事件循环整帧跳过绘制——状态文字停在旧值上不刷新。用户报的「模型重试之后状态
    /// 显示不会自动刷新」就是这条。
    #[test]
    fn kernel_status_events_mark_the_composer_dirty() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        let base = state.refresh_versions();

        state.apply(
            &HostEvent::RetryStatus(omnicrawl_ipc::bridge::MessagePayload {
                message: "正在重试(第1次)".to_string(),
            }),
            now,
        );
        let after_retry = state.refresh_versions();
        assert_eq!(state.status.as_deref(), Some("正在重试(第1次)"));
        assert_eq!(
            after_retry.composer,
            base.composer + 1,
            "重试提示写在输入框上边框上，必须置脏输入块"
        );

        state.apply(&HostEvent::ProtocolWait, now);
        let after_wait = state.refresh_versions();
        assert_eq!(state.status.as_deref(), Some("等待协议…"));
        assert_eq!(after_wait.composer, after_retry.composer + 1);

        state.apply(
            &HostEvent::Status(omnicrawl_ipc::bridge::MessagePayload {
                message: "网关降级，正在重试".to_string(),
            }),
            now,
        );
        assert_eq!(
            state.refresh_versions().composer,
            after_wait.composer + 1,
            "普通状态提示同样要置脏"
        );
    }

    /// 重试提示只是「此刻在等什么」，模型一旦重新出内容就该让位回运行态。
    ///
    /// 不留旧提示的话，状态行会一直写着「正在重试(第N次)」，看起来像卡在重试上。
    #[test]
    fn streaming_clears_the_retry_prompt() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::RetryStatus(omnicrawl_ipc::bridge::MessagePayload {
                message: "请求失败，正在自动重试（第1次）".to_string(),
            }),
            now,
        );
        assert!(state.status.is_some());

        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "答复".into(),
            }),
            now,
        );
        assert_eq!(state.status, None, "正文到达后重试提示应当让位");
        let after = state.refresh_versions();
        state.apply(
            &HostEvent::RetryStatus(omnicrawl_ipc::bridge::MessagePayload {
                message: "请求失败，正在自动重试（第2次）".to_string(),
            }),
            now,
        );
        assert_eq!(
            state.status.as_deref(),
            Some("请求失败，正在自动重试（第2次）")
        );

        // 思考增量同理：模型重新动起来就不再是「等待」。
        state.apply(
            &HostEvent::ReasoningDelta(TextPayload {
                text: "再想想".into(),
            }),
            now,
        );
        assert_eq!(state.status, None, "思考增量到达后提示也应当让位");
        assert!(state.refresh_versions().composer >= after.composer);
    }

    /// 空闲时的状态行（慢命令的「正在评审」）不被子代理的流式增量顶掉。
    #[test]
    fn idle_status_survives_subagent_streaming() {
        let mut state = state();
        let now = Instant::now();
        state.set_status(Some("正在评审".to_string()));
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "评审正文".into(),
            }),
            now,
        );
        assert_eq!(
            state.status.as_deref(),
            Some("正在评审"),
            "回合没在跑时不能清掉慢命令的状态行"
        );
    }

    #[test]
    fn model_health_only_updates_from_primary_responses_and_resets_with_session() {
        let mut state = state();
        for (health, expected) in [(Some(1), 1), (None, 1), (Some(2), 2), (Some(9), 2)] {
            let response = HostEvent::ModelResponseAfter(omnicrawl_ipc::bridge::ModelResponseAfterPayload {
                model: state.model.clone(),
                content: String::new(),
                tool_call_count: 0,
                model_health: health,
            });
            state.apply(&HostEvent::from_frame(&response.to_frame()).unwrap(), Instant::now());
            assert_eq!(state.telemetry.model_health, expected);
        }
        state.reset_telemetry();
        assert_eq!(state.telemetry.model_health, 0);
    }

    #[test]
    fn token_usage_and_finish_reset_status() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::Status(omnicrawl_ipc::bridge::MessagePayload {
                message: "正在分析".to_string(),
            }),
            now,
        );
        assert_eq!(state.status.as_deref(), Some("正在分析"));
        state.apply(
            &HostEvent::TokenUsage(TokenUsagePayload {
                input_tokens: 10,
                output_tokens: 20,
                cached_input_tokens: 5,
            }),
            now,
        );
        state.apply(
            &HostEvent::TurnFinished(TurnFinishedPayload {
                turn_id: "t1".to_string(),
                final_text: "完成".to_string(),
                reasoning: String::new(),
                model_turns: 1,
                tool_calls: 0,
                paused: false,
                post_compaction_context_tokens: None,
            }),
            now,
        );
        assert!(!state.turn.is_running());
        assert_eq!(state.status, None);
        assert_eq!(state.telemetry.input_tokens, 10);
        assert_eq!(state.telemetry.cached_input_tokens, 5);
    }

    /// 标签页标题的四态标记：回合收尾写完成/暂停，失败写失败，新回合开始时仍按运行态。
    #[test]
    fn turn_outcome_marks_the_tab_title() {
        let mut state = state();
        let now = Instant::now();
        assert_eq!(state.turn_outcome, None, "还没跑过回合");
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        assert_eq!(state.turn_outcome, None, "进行中不写结局");
        state.apply(
            &HostEvent::TurnFinished(TurnFinishedPayload {
                turn_id: "t1".to_string(),
                final_text: "完成".to_string(),
                reasoning: String::new(),
                model_turns: 1,
                tool_calls: 0,
                paused: false,
                post_compaction_context_tokens: None,
            }),
            now,
        );
        assert_eq!(state.turn_outcome, Some(TurnOutcome::Done));

        state.begin_turn("t2".to_string(), "再问".to_string(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::TurnFinished(TurnFinishedPayload {
                turn_id: "t2".to_string(),
                final_text: String::new(),
                reasoning: String::new(),
                model_turns: 1,
                tool_calls: 0,
                paused: true,
                post_compaction_context_tokens: None,
            }),
            now,
        );
        assert_eq!(state.turn_outcome, Some(TurnOutcome::Warning));

        state.begin_turn("t3".to_string(), "三问".to_string(), Vec::new(), Vec::new());
        state.fail_turn("上游错误".to_string());
        assert_eq!(state.turn_outcome, Some(TurnOutcome::Failed));
    }

    /// 压缩后遥测要换成压缩后的真实上下文大小，↓/† 清零（它们属于那一次已经过去的请求）。
    #[test]
    fn context_compaction_refreshes_telemetry_to_the_post_compaction_size() {
        let mut state = state();
        let now = Instant::now();
        state.apply(
            &HostEvent::TokenUsage(TokenUsagePayload {
                input_tokens: 10,
                output_tokens: 20,
                cached_input_tokens: 5,
            }),
            now,
        );
        state.apply(
            &HostEvent::ContextCompaction(omnicrawl_ipc::bridge::ContextCompactionPayload {
                post_turn_context_tokens: 150_000,
                trigger_context_tokens: 100_000,
                turn_id: "t1".to_string(),
                post_compaction_context_tokens: Some(12_000),
            }),
            now,
        );
        assert_eq!(
            state.telemetry.input_tokens, 12_000,
            "CTX 与 ↑ 换成压缩后大小"
        );
        assert_eq!(
            state.telemetry.output_tokens, 0,
            "↓ 属于上一次请求，压缩后清零"
        );
        assert_eq!(state.telemetry.cached_input_tokens, 0, "† 同上");
    }

    /// 回合末工具调用压缩走 `turn.finished` 带同一字段。
    #[test]
    fn turn_finished_carries_the_tool_compaction_size() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::TokenUsage(TokenUsagePayload {
                input_tokens: 10,
                output_tokens: 20,
                cached_input_tokens: 5,
            }),
            now,
        );
        state.apply(
            &HostEvent::TurnFinished(TurnFinishedPayload {
                turn_id: "t1".to_string(),
                final_text: "完成".to_string(),
                reasoning: String::new(),
                model_turns: 1,
                tool_calls: 1,
                paused: false,
                post_compaction_context_tokens: Some(8_000),
            }),
            now,
        );
        assert_eq!(state.telemetry.input_tokens, 8_000);
        assert_eq!(state.telemetry.output_tokens, 0);
        assert_eq!(state.telemetry.cached_input_tokens, 0);
    }

    /// 换到空会话时遥测清零，但窗口大小（模型上下文上限）保留：它与哪份会话无关。
    #[test]
    fn reset_telemetry_clears_usage_and_keeps_the_context_window() {
        let mut state = state();
        state.telemetry.context_window = Some(200_000);
        state.apply(
            &HostEvent::TokenUsage(TokenUsagePayload {
                input_tokens: 1_234,
                output_tokens: 56,
                cached_input_tokens: 7,
            }),
            Instant::now(),
        );
        state.refresh_hud();
        assert!(state.hud_text.plain().contains("↑1.2K"));

        state.reset_telemetry();

        assert_eq!(state.telemetry.input_tokens, 0, "↑ 是上一个会话的用量");
        assert_eq!(state.telemetry.output_tokens, 0, "↓ 同上");
        assert_eq!(state.telemetry.cached_input_tokens, 0, "† 同上");
        assert!(state.telemetry.rate.value().is_none(), "速率属于上一个会话");
        assert_eq!(
            state.telemetry.context_window,
            Some(200_000),
            "窗口大小按配置口径算，不随会话变"
        );
        let hud = state.hud_text.plain();
        assert!(hud.contains("↑0") && hud.contains("↓0") && hud.contains("†0"));
        assert!(hud.contains("0/200K"), "CTX 分母仍是窗口大小：{hud}");
    }

    /// 没有压缩的回合不能动遥测：字段缺省时维持模型请求回报的用量。
    #[test]
    fn turn_finished_without_compaction_keeps_the_usage() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::TokenUsage(TokenUsagePayload {
                input_tokens: 10,
                output_tokens: 20,
                cached_input_tokens: 5,
            }),
            now,
        );
        state.apply(
            &HostEvent::TurnFinished(TurnFinishedPayload {
                turn_id: "t1".to_string(),
                final_text: "完成".to_string(),
                reasoning: String::new(),
                model_turns: 1,
                tool_calls: 0,
                paused: false,
                post_compaction_context_tokens: None,
            }),
            now,
        );
        assert_eq!(state.telemetry.input_tokens, 10);
        assert_eq!(state.telemetry.output_tokens, 20);
        assert_eq!(state.telemetry.cached_input_tokens, 5);
    }

    /// 会话区提示不能走状态行：状态行要留着显示「正在调用」等运行状态。
    #[test]
    fn notice_events_go_to_the_conversation_and_keep_the_status_line() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::Status(omnicrawl_ipc::bridge::MessagePayload {
                message: "正在调用".to_string(),
            }),
            now,
        );
        state.apply(
            &HostEvent::Notice(omnicrawl_ipc::bridge::MessagePayload {
                message: "检测到 1 处疑似畸形脱敏占位符，已按原样保留。".to_string(),
            }),
            now,
        );
        assert_eq!(
            state.status.as_deref(),
            Some("正在调用"),
            "会话区提示不得覆盖运行状态行"
        );
        assert!(
            state.records.iter().any(|record| matches!(
                record,
                Record::Notice(text) if text.contains("疑似畸形")
            )),
            "会话区应当出现这条提示：{:?}",
            state.records
        );
    }

    /// 提示插在流式正文中间时不能把一段回复拆成两条记录。
    #[test]
    fn notice_mid_stream_does_not_split_the_reply() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "前半".into(),
            }),
            now,
        );
        state.apply(
            &HostEvent::Notice(omnicrawl_ipc::bridge::MessagePayload {
                message: "检测到 1 处疑似畸形脱敏占位符，已按原样保留。".to_string(),
            }),
            now,
        );
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "后半".into(),
            }),
            now,
        );

        let assistants: Vec<String> = state
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Assistant(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            assistants,
            vec!["前半后半".to_string()],
            "提示不得把一段回复拆开：{:?}",
            state.records
        );
    }

    #[test]
    fn todos_arrive_from_both_tool_and_notification() {
        let mut state = state();
        let now = Instant::now();
        let step = state.start_batch(
            Id::Number(1),
            vec![ToolCall {
                name: host::TODO_TOOL.to_string(),
                arguments: json!({"todos": [{"id": "1", "step": "写骨架", "completed": false}]})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                id: "c1".to_string(),
                function_name: host::TODO_TOOL.to_string(),
            }],
        );
        assert_eq!(step, host::BatchStep::Complete, "自持工具不需要用户介入");
        assert_eq!(state.todos.len(), 1);
        assert_eq!(state.todos[0].step, "写骨架");

        state.apply(
            &HostEvent::TodoUpdate(TodoUpdatePayload {
                todos: json!([{"id": "2", "step": "接审批", "completed": true}]),
            }),
            now,
        );
        assert_eq!(state.todos.len(), 1);
        assert!(state.todos[0].completed);
    }

    #[test]
    fn remember_no_more_asks_skips_same_tool_for_the_session() {
        let mut state = state();
        // 同一批里两个 bash：批准第一个时选了「不再过问」，第二个不该再弹面板。
        let step = state.start_batch(Id::Number(31), vec![call("c1", "bash"), call("c2", "bash")]);
        assert_eq!(step, host::BatchStep::Awaiting);
        match state.decide_approval(true, true).expect("批准后应有下一步") {
            host::BatchStep::Execute(jobs) => {
                assert_eq!(jobs.len(), 2, "本批剩余的同名调用应一并放行：{jobs:?}")
            }
            other => panic!("批准后应派发执行，实际：{other:?}"),
        }
        assert!(state.skip_approval_tools().contains("bash"));
        state.cancel_batch();

        // 后续批次同样不再询问；换一个 shell 工具照旧要问。
        let step = state.start_batch(Id::Number(32), vec![call("c3", "bash")]);
        assert!(
            matches!(step, host::BatchStep::Execute(_)),
            "同一会话里 bash 不该再弹面板：{step:?}"
        );
        state.cancel_batch();
        let step = state.start_batch(Id::Number(33), vec![call("c4", "powershell")]);
        assert_eq!(step, host::BatchStep::Awaiting, "其他工具仍要人工确认");
        state.cancel_batch();

        // 换会话即作废：授权只对说出口的那个会话有效。
        state.clear_skip_approval();
        let step = state.start_batch(Id::Number(34), vec![call("c5", "bash")]);
        assert_eq!(step, host::BatchStep::Awaiting, "换会话后 bash 重新要确认");
    }

    #[test]
    fn batch_waiting_for_approval_can_be_decided_through_state() {
        let mut state = state();
        let step = state.start_batch(Id::Number(9), vec![call("c1", "bash")]);
        assert_eq!(step, host::BatchStep::Awaiting, "manual 模式应停在审批");
        assert!(matches!(state.waiting(), Some(Waiting::Approval(_))));

        let jobs = match state
            .decide_approval(true, false)
            .expect("批准后应有下一步")
        {
            host::BatchStep::Execute(jobs) => jobs,
            other => panic!("批准后应派发执行，实际：{other:?}"),
        };
        assert_eq!(jobs.len(), 1);

        // 执行层回填结果：整批就绪后取走观察。
        let call = jobs[0].1.clone();
        assert!(state.record_tool_result(
            jobs[0].0,
            omnicrawl_core::ToolResult {
                ok: true,
                output: "文件内容".to_string(),
                full_output: "文件内容".to_string(),
                error_code: None,
                retryable: false,
            },
            None
        ));
        let observations = state.take_observations(false).expect("整批就绪应能取观察");
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].tool_call.id, call.id);
        assert_eq!(observations[0].result.output, "文件内容");
        assert!(state.batch_request_id().is_none(), "整批结束后不再挂起");
    }

    #[test]
    fn cancelling_a_batch_drops_it_without_observations() {
        let mut state = state();
        state.start_batch(Id::Number(11), vec![call("c1", "bash")]);
        assert!(state.waiting().is_some());
        state.cancel_batch();
        assert!(state.waiting().is_none());
        assert!(state.take_observations(false).is_none());
    }

    /// 回合失败必须把未决批次一起卸下。
    ///
    /// 回归的对象：`fail_turn_with` 只复位回合状态，残留的批次让 `waiting()` 继续返回
    /// 「等审批」，鼠标事件被整段屏蔽——失败提示上的「重试」按钮画得出来却点不动。
    #[test]
    fn failing_a_turn_drops_the_pending_batch() {
        let mut state = state();
        state.begin_turn(
            "t1".to_string(),
            "跑个工具".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state.start_batch(Id::Number(12), vec![call("c1", "bash")]);
        assert!(state.waiting().is_some(), "批次应当挂起等审批");

        state.fail_turn_with("上游错误已达到本回合自动重试上限".to_string(), true);
        assert!(
            state.waiting().is_none(),
            "回合已经失败，残留批次不能再把界面留在「等审批」"
        );
    }

    /// 子代理批次的调用照旧要执行，但卡片属于子代理窗口：主会话里一张都不该多出来。
    #[test]
    fn subagent_batches_never_reach_the_main_conversation() {
        let mut state = AppState::new(
            "demo".to_string(),
            "test-model".to_string(),
            ApprovalMode::Auto,
        );
        let tool_call = call("c1", "bash");
        let step = state.start_subagent_batch(Id::Number(31), vec![tool_call.clone()]);
        let jobs = match step {
            host::BatchStep::Execute(jobs) => jobs,
            other => panic!("auto 模式应派发执行，实际：{other:?}"),
        };
        state.begin_tool_run(&jobs[0].1, Instant::now());
        assert!(
            !state
                .records
                .iter()
                .any(|record| matches!(record, Record::Tool(_))),
            "子代理的工具卡不该进主会话：{:?}",
            state.records
        );

        // 结果照旧回填：批次仍要整批就绪，否则内核会一直等观察。
        assert!(state.record_tool_result(
            0,
            omnicrawl_core::ToolResult {
                ok: true,
                output: "输出".to_string(),
                full_output: "输出".to_string(),
                error_code: None,
                retryable: false,
            },
            None
        ));
        let observations = state.take_observations(false).expect("整批就绪");
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].result.output, "输出");
        assert!(
            !state
                .records
                .iter()
                .any(|record| matches!(record, Record::Tool(_))),
            "回填之后也不该冒出一张卡：{:?}",
            state.records
        );
    }

    /// 安静批次结束（卸下批次）之后，下一次普通批次照旧画卡。
    #[test]
    fn quiet_batches_do_not_poison_the_next_batch() {
        let mut state = AppState::new(
            "demo".to_string(),
            "test-model".to_string(),
            ApprovalMode::Auto,
        );
        let _ = state.start_subagent_batch(Id::Number(41), vec![call("c1", "bash")]);
        state.cancel_batch();
        let step = state.start_batch(Id::Number(42), vec![call("c2", "bash")]);
        let jobs = match step {
            host::BatchStep::Execute(jobs) => jobs,
            other => panic!("auto 模式应派发执行，实际：{other:?}"),
        };
        state.begin_tool_run(&jobs[0].1, Instant::now());
        assert!(
            state
                .records
                .iter()
                .any(|record| matches!(record, Record::Tool(card) if card.call_id == "c2")),
            "普通批次的卡片要照旧出现：{:?}",
            state.records
        );
    }

    #[test]
    fn tool_timeout_reaps_running_cards_and_notes_the_user() {
        let mut state = AppState::new(
            "demo".to_string(),
            "test-model".to_string(),
            ApprovalMode::Auto,
        );
        let tool_call = call("c1", "bash");
        let step = state.start_batch(Id::Number(21), vec![tool_call.clone()]);
        let jobs = match step {
            host::BatchStep::Execute(jobs) => jobs,
            other => panic!("auto 模式应派发执行，实际：{other:?}"),
        };
        assert_eq!(jobs.len(), 1);
        state.begin_tool_run(&jobs[0].1, Instant::now());

        assert!(state.fill_tool_timeout(600), "超时回填后整批就绪");

        match state
            .records
            .iter()
            .rev()
            .find(|record| matches!(record, Record::Tool(_)))
        {
            Some(Record::Tool(card)) => {
                assert_eq!(card.status, ToolStatus::Failed, "运行中的卡片要被收口");
                assert!(
                    card.body.lines().any(|line| line.contains("工具执行超时")),
                    "{:?}",
                    card.body
                );
            }
            other => panic!("应当有工具卡，实际：{other:?}"),
        }
        assert!(
            state.records.iter().any(
                |record| matches!(record, Record::Notice(text) if text.contains("已按超时继续"))
            ),
            "应当给用户一条超时提示：{:?}",
            state.records
        );
        let observations = state.take_observations(false).expect("整批就绪");
        assert!(observations[0].result.output.contains("工具执行超时"));
        assert_eq!(
            observations[0].result.error_code, None,
            "与 Python 一致：超时结果只有文案，不带错误码"
        );
    }

    #[test]
    fn tool_runs_are_rendered_as_cards() {
        let mut state = state();
        let now = Instant::now();
        let tool_call = call("c1", "bash");
        state.begin_tool_run(&tool_call, now);
        match state.records.last() {
            Some(Record::Tool(card)) => {
                assert_eq!(card.status, ToolStatus::Running);
                assert_eq!(card.name, "bash");
                assert!(card.elapsed.is_none());
            }
            other => panic!("应落一张运行中的工具卡，实际：{other:?}"),
        }
        state.finish_tool_run(
            &tool_call,
            &omnicrawl_core::ToolResult {
                ok: false,
                output: "出错了".to_string(),
                full_output: "出错了".to_string(),
                error_code: Some("FS_EDIT_NOT_FOUND".to_string()),
                retryable: false,
            },
            now + Duration::from_millis(30),
        );
        match state.records.last() {
            Some(Record::Tool(card)) => {
                assert_eq!(card.status, ToolStatus::Failed);
                assert_eq!(card.body, "出错了");
                assert_eq!(card.elapsed, Some(Duration::from_millis(30)));
            }
            other => panic!("应更新同一张工具卡，实际：{other:?}"),
        }
    }

    #[test]
    fn subagent_batch_waits_for_the_click_before_opening_a_window() {
        let mut state = state();
        let now = Instant::now();
        let call = call("c1", "subagent_run");
        state.begin_tool_run(&call, now);
        state.apply(
            &subagent_event_with_call("subagent.task.queued", "t1", "batch-1", "c1"),
            now,
        );
        state.apply(
            &subagent_event("subagent.task.completed", "t1", "batch-1"),
            now,
        );

        // 没有工具卡发起的批次（`/review` 那类）照旧直接开窗并留一行受理提示。
        assert!(
            state
                .records
                .iter()
                .all(|record| !matches!(record, Record::SubagentWindow(_))),
            "工具卡发起的批次不该自动开窗：{:?}",
            state.records
        );
        assert!(!state.subagent_window.is_opened("batch-1"));
        // 但按钮的归属已经绑定在那张卡上。
        assert_eq!(state.subagent_view_batch("c1"), Some("batch-1"));

        // 流水照旧按到达顺序记下两次状态。
        let stream = state.subagent_stream_root.join("batch-1.jsonl");
        let text = std::fs::read_to_string(&stream).expect("流水可读");
        let statuses: Vec<String> = text
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).expect("每行都是 JSON")["status"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(statuses, vec!["queued", "completed"]);
        cleanup_state(&state);
    }

    #[test]
    fn a_host_driven_batch_still_opens_its_window_and_leaves_one_notice() {
        let mut state = state();
        let now = Instant::now();
        state.apply(
            &subagent_event("subagent.task.queued", "t1", "batch-1"),
            now,
        );
        state.apply(
            &subagent_event("subagent.task.running", "t2", "batch-2"),
            now,
        );

        let notices: Vec<&SubagentWindowNotice> = state
            .records
            .iter()
            .filter_map(|record| match record {
                Record::SubagentWindow(notice) => Some(notice),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices.len(),
            2,
            "每个 batch_id 开一次窗口：{:?}",
            state.records
        );
        assert!(notices[0].stream.ends_with("batch-1.jsonl"));
        assert!(state.subagent_window.is_opened("batch-1"));
        cleanup_state(&state);
    }

    #[test]
    fn conversation_events_join_the_open_window_without_new_records() {
        let mut state = state();
        let now = Instant::now();
        state.apply(
            &subagent_event("subagent.task.started", "t1", "batch-1"),
            now,
        );
        let before = state.records.len();
        state.apply(
            &conversation_event(
                "subagent.turn.text",
                "t1",
                "batch-1",
                json!({"text": "正在看代码"}),
            ),
            now,
        );
        state.apply(
            &conversation_event(
                "subagent.tool.started",
                "t1",
                "batch-1",
                json!({"tool": "read", "arguments": {"path": "a.py"}}),
            ),
            now,
        );
        assert_eq!(
            state.records.len(),
            before,
            "过程事件只进窗口，不再往消息流里加记录"
        );
        let text = std::fs::read_to_string(state.subagent_stream_root.join("batch-1.jsonl"))
            .expect("流水可读");
        assert!(text.contains("正在看代码"), "{text}");
        assert!(text.contains("\"tool\":\"read\""), "{text}");
        cleanup_state(&state);
    }

    #[test]
    fn batch_events_alone_do_not_open_a_window() {
        let mut state = state();
        let now = Instant::now();
        state.apply(
            &HostEvent::SubagentEvent(omnicrawl_ipc::bridge::SubagentEventPayload {
                name: "subagent.batch.created".to_string(),
                payload: json!({"batch_id": "batch-9", "task_count": 2}),
            }),
            now,
        );
        assert!(state.records.is_empty(), "{:?}", state.records);
        assert!(!state.subagent_window.is_opened("batch-9"));
    }

    fn subagent_event(name: &str, task_id: &str, batch_id: &str) -> HostEvent {
        HostEvent::SubagentEvent(omnicrawl_ipc::bridge::SubagentEventPayload {
            name: name.to_string(),
            payload: json!({
                "task_id": task_id,
                "batch_id": batch_id,
                "agent_type": "reviewer",
                "description": format!("审查 {task_id}"),
            }),
        })
    }

    fn conversation_event(
        name: &str,
        task_id: &str,
        batch_id: &str,
        extra: serde_json::Value,
    ) -> HostEvent {
        let mut payload = json!({
            "task_id": task_id,
            "batch_id": batch_id,
            "agent_type": "reviewer",
        });
        if let (Some(target), Some(source)) = (payload.as_object_mut(), extra.as_object()) {
            for (key, value) in source {
                target.insert(key.clone(), value.clone());
            }
        }
        HostEvent::SubagentEvent(omnicrawl_ipc::bridge::SubagentEventPayload {
            name: name.to_string(),
            payload,
        })
    }

    /// 带发起调用 id 的子任务事件（模型自己调的 `subagent` / `computer_use`）。
    fn subagent_event_with_call(
        name: &str,
        task_id: &str,
        batch_id: &str,
        call_id: &str,
    ) -> HostEvent {
        HostEvent::SubagentEvent(omnicrawl_ipc::bridge::SubagentEventPayload {
            name: name.to_string(),
            payload: json!({
                "task_id": task_id,
                "batch_id": batch_id,
                "agent_type": "explore",
                "description": format!("审查 {task_id}"),
                "origin_call_id": call_id,
            }),
        })
    }

    /// 受理提示里带着流水路径：用例跑完把该目录删掉，别在临时目录留垃圾。
    fn cleanup_state(state: &AppState) {
        let _ = std::fs::remove_dir_all(&state.subagent_stream_root);
    }

    #[test]
    fn composer_edits_by_character_not_byte() {
        let mut composer = Composer::default();
        composer.insert("你好ab");
        composer.move_left();
        composer.insert("世界");
        assert_eq!(composer.text, "你好a世界b");
        assert_eq!(composer.cursor, 5);
        // 光标停在 'b' 之前，退格删掉它左边的 '界'。
        composer.backspace();
        assert_eq!(composer.text, "你好a世b");
        composer.move_home();
        composer.delete();
        assert_eq!(composer.text, "好a世b");
        composer.move_end();
        composer.insert("\n第二行");
        assert_eq!(composer.text, "好a世b\n第二行");
    }

    /// 鼠标坐标 → 字符下标：宽字符按显示列算，行尾之后算行尾，整个文本之后算末尾。
    #[test]
    fn click_maps_to_the_character_under_the_cursor() {
        let mut composer = Composer::default();
        composer.set_text("中文abc");
        // 「中」占列 0-1、「文」占 2-3、`a` 在列 4：点某一格就落在该格所属的字符之前。
        assert_eq!(composer.char_index_at(40, 0, 0), 0);
        assert_eq!(composer.char_index_at(40, 0, 2), 1);
        assert_eq!(composer.char_index_at(40, 0, 4), 2);
        assert_eq!(composer.char_index_at(40, 0, 5), 3);
        // 行尾之后：插入点落在末尾（这一行没有换行符）。
        assert_eq!(composer.char_index_at(40, 0, 99), 5);
    }

    /// 软折行与窗口滚动下也要对得上：行号是**可见窗口内**的行号，不是全文行号。
    #[test]
    fn click_maps_across_wrapped_and_scrolled_rows() {
        let mut composer = Composer::default();
        composer.set_text("abcd");
        // 宽 2：两行 `ab` / `cd`；点第二行第 1 格 → 第 3 个字符。
        assert_eq!(composer.char_index_at(2, 0, 1), 1);
        assert_eq!(composer.char_index_at(2, 1, 0), 2);
        assert_eq!(composer.char_index_at(2, 1, 9), 4);

        // 超过 5 行时窗口跟着光标滚：`visible_rows` 给的是窗口里的行，
        // 点窗口第一行应当落到被滚上去的那一行，而不是全文第一行。
        let mut composer = Composer::default();
        composer.set_text("1\n2\n3\n4\n5\n6\n7");
        let (rows, cursor, start, total) = composer.visible_rows(40);
        assert_eq!((rows.len(), cursor, start, total), (5, Some(4), 2, 7));
        assert_eq!(rows[0].text, "3");
        // 窗口第一行第 0 格 → 全文里的「3」（下标 4：`1\n2\n` 各占一格）。
        assert_eq!(composer.char_index_at(40, 0, 0), 4);
        // 每行的字符区间要跳过行与行之间的换行符。
        assert_eq!((rows[0].start, rows[0].end), (4, 5));
        assert_eq!((rows[1].start, rows[1].end), (6, 7));
    }

    /// 拖选：两个端点的字符下标取自全文，反向拖也照样归一化；空选区不算选区。
    #[test]
    fn mouse_selection_reads_back_the_selected_characters() {
        let mut composer = Composer::default();
        composer.set_text("中文 abc");
        composer.begin_selection(2);
        assert_eq!(composer.selection(), None, "只按下还没拖：不是选区");
        assert_eq!(composer.selected_text(), None);

        composer.extend_selection(6);
        assert_eq!(composer.selection(), Some((2, 6)));
        assert_eq!(composer.selected_text().as_deref(), Some(" abc"));
        // 锚点在心里是 2，反向拖到 0：归一化后是 (0, 2)。
        composer.extend_selection(0);
        assert_eq!(composer.selection(), Some((0, 2)));
        assert_eq!(composer.selected_text().as_deref(), Some("中文"));

        composer.clear_selection();
        assert_eq!(composer.selection(), None);
        assert_eq!(composer.selected_text(), None);
    }

    /// 文本一改、光标一动，旧选区就作废：下标会指向别的字符，高亮与复制就会不一致。
    #[test]
    fn editing_or_moving_the_caret_drops_the_mouse_selection() {
        let mut composer = Composer::default();
        composer.set_text("abcd");
        composer.begin_selection(1);
        composer.extend_selection(3);
        composer.insert("x");
        assert_eq!(composer.selection(), None, "插入后选区作废");

        composer.begin_selection(1);
        composer.extend_selection(3);
        composer.move_left();
        assert_eq!(composer.selection(), None, "左右键后选区作废");
    }

    /// 鼠标点在占位符块中间时取近端：块在输入框里是一整块，光标不停在块里。
    #[test]
    fn click_inside_a_placeholder_snaps_to_the_nearer_edge() {
        let mut composer = Composer::default();
        composer.insert_paste(&"a\n".repeat(7));
        let placeholder = "[粘贴 #1 +8 行]";
        assert_eq!(composer.text(), placeholder, "8 行会被折成占位符");
        let length = placeholder.chars().count();
        // 块内取近端：左半边回块首，右半边到块尾。
        assert_eq!(composer.snap_to_placeholder(1), 0);
        assert_eq!(composer.snap_to_placeholder(length - 1), length);
        // 块外照旧，一点不动。
        assert_eq!(composer.snap_to_placeholder(0), 0);
        assert_eq!(composer.snap_to_placeholder(length), length);
        // 点在块首那一格：光标就落在块首，不会跑进块里。
        assert_eq!(composer.char_index_at(40, 0, 0), 0);
    }

    #[test]
    fn composer_menu_follows_text_and_answers_selection_keys() {
        let mut composer = Composer::default();
        composer.set_commands(crate::commands::command_options());
        assert!(!composer.menu().is_open(), "空输入不弹菜单");

        composer.insert("/set");
        let names: Vec<&str> = composer
            .menu()
            .matches()
            .iter()
            .map(|option| option.command.as_str())
            .collect();
        assert_eq!(names, vec!["/settings"]);

        // Tab 补全：菜单把插入文本交回调用方，自己不写输入框。
        assert_eq!(
            composer.menu_handle_key(MenuKey::Tab),
            MenuAction::Complete {
                insert: "/settings".to_string()
            }
        );
        composer.set_text("/settings");
        // 完整命令名：候选后面附上参数提示，Enter 放行提交。
        let names: Vec<&str> = composer
            .menu()
            .matches()
            .iter()
            .map(|option| option.command.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["/settings"],
            "/settings 没有声明参数，不再附参数提示"
        );
        assert_eq!(
            composer.menu_handle_key(MenuKey::Enter),
            MenuAction::Passthrough
        );

        // 输入不再是命令前缀（普通提问）：菜单立即收起。
        composer.set_text("帮我看看这个报错");
        assert!(!composer.menu().is_open());
        assert_eq!(
            composer.menu_handle_key(MenuKey::Down),
            MenuAction::Passthrough,
            "菜单收起时不能吃掉选择键"
        );
    }

    /// 真实注册表里已没有声明可选参数的命令：输入空格后不再出现参数候选。
    ///
    /// 参数候选本身的筛选与补全由 `ui::fullscreen::input::menu` 的夹具用例覆盖。
    #[test]
    fn composer_menu_has_no_parameter_candidates_for_builtin_commands() {
        let mut composer = Composer::default();
        composer.set_commands(crate::commands::command_options());
        composer.insert("/settings --");
        assert!(
            composer.menu().matches().is_empty(),
            "没有声明参数的命令不该给出参数候选：{:?}",
            composer.menu().matches()
        );
    }

    #[test]
    fn composer_wraps_by_display_width() {
        let mut composer = Composer::default();
        // 全角字符各占 2 列：宽度 4 时每行两个。
        composer.insert("中文测试");
        assert_eq!(composer.wrapped_lines(4), vec!["中文", "测试"]);
        composer.move_home();
        assert_eq!(composer.cursor_position(4), (0, 0));
        assert_eq!(composer.wrapped_lines(1), vec!["中", "文", "测", "试"]);
    }

    /// 上下键在多行输入里按显示行移动：显式换行、宽字符、短行截尾，
    /// 连续经过短行仍保持最初的目标显示列；只有首行再上 / 尾行再下才交还历史。
    #[test]
    fn composer_vertical_movement_keeps_display_column_across_short_lines() {
        let mut composer = Composer::default();
        composer.set_text("abcdef\n短\n中文测试\n末尾");
        composer.cursor = 4;
        assert!(composer.move_vertical(1, 40));
        assert_eq!(composer.cursor_position(40), (1, 2), "短行截到行尾");
        assert!(composer.move_vertical(1, 40));
        assert_eq!(composer.cursor_position(40), (2, 4), "宽字符行按显示列落点");
        assert_eq!(composer.cursor, 11, "落在「中文」之后");
        assert!(composer.move_vertical(1, 40));
        assert_eq!(composer.cursor_position(40), (3, 4), "尾行短也截到行尾");
        assert!(!composer.move_vertical(1, 40), "尾行再下交还历史/滚动");
        assert!(composer.move_vertical(-1, 40));
        assert_eq!(composer.cursor_position(40), (2, 4));
        assert!(composer.move_vertical(-1, 40));
        assert_eq!(composer.cursor_position(40), (1, 2), "短行仍截到行尾");
        assert!(composer.move_vertical(-1, 40));
        assert_eq!(composer.cursor_position(40), (0, 4), "回到原显示列");
        assert_eq!(composer.cursor, 4);
        assert!(!composer.move_vertical(-1, 40), "首行再上交还历史/滚动");
        assert_eq!(composer.cursor, 4, "到边界不移动光标");
    }

    /// 自动折行与空行都按独立的显示行处理，宽字符按显示宽度计列。
    #[test]
    fn composer_vertical_movement_follows_wrapped_chinese_and_empty_lines() {
        let mut composer = Composer::default();
        // 自动折行切到第 0 列时要显示为下一行行首：连续下下上上不能卡在上一行行尾。
        composer.set_text("abcdefghijkl");
        composer.move_home();
        assert!(composer.move_vertical(1, 4));
        assert_eq!((composer.cursor, composer.cursor_position(4)), (4, (1, 0)));
        assert!(composer.move_vertical(1, 4));
        assert_eq!((composer.cursor, composer.cursor_position(4)), (8, (2, 0)));
        assert!(!composer.move_vertical(1, 4));
        assert_eq!(composer.cursor_position(4), (2, 0));
        assert!(composer.move_vertical(-1, 4));
        assert_eq!((composer.cursor, composer.cursor_position(4)), (4, (1, 0)));
        assert!(composer.move_vertical(-1, 4));
        assert_eq!((composer.cursor, composer.cursor_position(4)), (0, (0, 0)));

        composer.set_text("abcdefgh");
        assert_eq!(composer.cursor_position(4), (1, 4));
        assert!(composer.move_vertical(-1, 4));
        assert_eq!(composer.cursor, 4);
        assert_eq!(composer.cursor_position(4), (0, 4));
        assert!(!composer.move_vertical(-1, 4), "顶行再上");
        assert!(composer.move_vertical(1, 4));
        assert_eq!(composer.cursor, 8);

        // 宽 4 时「中文测试」折成两行，每行两个全角字。
        composer.set_text("中文测试");
        assert_eq!(composer.wrapped_lines(4), vec!["中文", "测试"]);
        assert_eq!(composer.cursor_position(4), (1, 4));
        assert!(composer.move_vertical(-1, 4));
        assert_eq!(composer.cursor, 2);
        assert_eq!(composer.cursor_position(4), (0, 4));
        assert!(composer.move_vertical(1, 4));
        assert_eq!(composer.cursor, 4);

        // 空行也是独立的显示行；行区间不能把连续换行一次吞掉。
        composer.set_text("abcd\n\n中文\nx");
        let (rows, _, _, _) = composer.visible_rows(40);
        assert_eq!((rows[1].start, rows[1].end), (5, 5), "空行的字符区间");
        assert_eq!((rows[2].start, rows[2].end), (6, 8));
        composer.cursor = 3;
        assert!(composer.move_vertical(1, 40));
        assert_eq!(composer.cursor, 5, "空行落在两个换行之间");
        assert_eq!(composer.cursor_position(40), (1, 0));
        assert!(composer.move_vertical(1, 40));
        assert_eq!(composer.cursor, 8);
        assert_eq!(composer.cursor_position(40), (2, 4));
        assert!(composer.move_vertical(1, 40));
        assert_eq!(composer.cursor_position(40), (3, 1));
        assert!(composer.move_vertical(-1, 40));
        assert_eq!(composer.cursor_position(40), (2, 4));
        assert!(composer.move_vertical(-1, 40));
        assert_eq!(composer.cursor, 5);
        assert_eq!(composer.cursor_position(40), (1, 0), "空行截到行首");
        assert!(composer.move_vertical(-1, 40));
        assert_eq!(composer.cursor, 3);
        assert_eq!(composer.cursor_position(40), (0, 3));
        assert!(!composer.move_vertical(-1, 40));
    }

    #[test]
    fn composer_line_with_caret_follows_the_cursor() {
        let mut composer = Composer::default();
        composer.insert("https://example.com/v1");
        // 光标默认在末尾：块光标贴在最后一行尾部，与旧行为一致。
        assert_eq!(composer.line_with_caret(40), "https://example.com/v1▌");

        // 左移 3 格后插入点落在结尾三字符之前，界面必须在这儿显示光标。
        for _ in 0..3 {
            composer.move_left();
        }
        assert_eq!(composer.line_with_caret(40), "https://example.com▌/v1");
    }

    #[test]
    fn composer_line_with_caret_stays_on_the_cursor_row() {
        let mut composer = Composer::default();
        // 宽度 5 时折成三行；把光标移进中间一行，显示的就该是中间那行。
        composer.insert("aaaaabbbbbccccc");
        assert_eq!(composer.wrapped_lines(5), vec!["aaaaa", "bbbbb", "ccccc"]);
        for _ in 0..7 {
            composer.move_left();
        }
        assert_eq!(composer.cursor_position(5), (1, 3));
        assert_eq!(composer.line_with_caret(5), "bbb▌bb");
    }

    #[test]
    fn composer_text_with_caret_marks_the_insertion_point() {
        let mut composer = Composer::default();
        composer.insert("abc");
        assert_eq!(composer.text_with_caret(), "abc▌");
        composer.move_home();
        assert_eq!(composer.text_with_caret(), "▌abc");
        composer.move_right();
        assert_eq!(composer.text_with_caret(), "a▌bc");
    }

    #[test]
    fn composer_scrolls_to_cursor_after_five_lines() {
        let mut composer = Composer::default();
        for index in 1..=7 {
            if index > 1 {
                composer.newline();
            }
            composer.insert(&format!("第{index}行"));
        }
        let (lines, cursor_row) = composer.visible_lines(40);
        assert_eq!(lines.len(), COMPOSER_MAX_LINES);
        let cursor_row = cursor_row.expect("跟随光标时插入点必在窗口内");
        assert_eq!(lines[cursor_row], "第7行", "光标所在行必须在窗口内");
    }

    /// 滚轮翻看：窗口按行上下移动，翻到看不见插入点的位置时光标行号消失。
    #[test]
    fn wheel_scroll_moves_the_window_and_drops_the_caret_row() {
        let mut composer = Composer::default();
        composer.set_text("1\n2\n3\n4\n5\n6\n7");
        let (_, cursor, start, _) = composer.visible_rows(40);
        assert_eq!((cursor, start), (Some(4), 2), "默认跟随光标：显示末五行");

        // 向上翻两行：窗口到顶，插入点在窗口之外。
        assert!(composer.scroll_rows(-2, 40));
        let (rows, cursor, start, total) = composer.visible_rows(40);
        assert_eq!((start, total), (0, 7));
        assert_eq!(rows[0].text, "1");
        assert_eq!(cursor, None, "光标行滚出窗口后不画光标");

        // 向下翻回光标所在那一屏：交还给「跟随光标」。
        assert!(composer.scroll_rows(2, 40));
        let (_, cursor, start, _) = composer.visible_rows(40);
        assert_eq!((cursor, start), (Some(4), 2));

        // 越界不外溢：已经到底再往下滚还是那一屏。
        assert!(composer.scroll_rows(9, 40));
        let (_, _, start, _) = composer.visible_rows(40);
        assert_eq!(start, 2);

        // 内容装得下时没有可翻的，滚轮交还给消息区。
        composer.set_text("一行");
        assert!(!composer.scroll_rows(-3, 40));
    }

    /// 翻过之后一打字就回到跟随光标：否则插入点在窗口外，自己敲的字看不见。
    #[test]
    fn editing_after_wheel_scroll_follows_the_caret_again() {
        let mut composer = Composer::default();
        composer.set_text("1\n2\n3\n4\n5\n6\n7");
        composer.scroll_rows(-3, 40);
        assert_eq!(composer.visible_rows(40).1, None, "先确认光标已滚出窗口");

        composer.move_left();
        let (_, cursor, start, _) = composer.visible_rows(40);
        assert_eq!(start, 2, "移动光标后窗口回到跟随");
        assert_eq!(cursor, Some(4));

        composer.scroll_rows(-3, 40);
        composer.insert("x");
        let (_, cursor, start, _) = composer.visible_rows(40);
        assert_eq!(start, 2, "编辑文本后窗口回到跟随");
        assert_eq!(cursor, Some(4));
    }

    #[test]
    fn rate_estimator_ignores_long_idle_gaps() {
        let mut rate = RateEstimator::default();
        let start = Instant::now();
        rate.record("一二三四", start);
        assert!(rate.value().is_none(), "只有一次增量时没有可用的时长");
        rate.record("五六七八", start + Duration::from_millis(500));
        let first = rate.value().expect("累计时长超过 0.2 秒后应有速度");
        assert!((first - 8.0 / 0.5).abs() < 0.01, "实际：{first}");
        // 间隔超过 2 秒视为待机：token 计入，时长不计入。
        rate.record("九十", start + Duration::from_secs(3));
        let value = rate.value().expect("仍应保留平均值");
        assert!((value - 10.0 / 0.5).abs() < 0.01, "实际：{value}");
    }

    /// 首字响应时间必须计入：请求发出后等 3 秒才出第一个字，
    /// 这 3 秒属于等待输出，不能按「待机」丢掉（否则首字越慢速率越高）。
    #[test]
    fn rate_estimator_counts_first_token_latency() {
        let mut rate = RateEstimator::default();
        let start = Instant::now();
        rate.begin_request(start);
        rate.record("一二三四", start + Duration::from_secs(3));
        let value = rate.value().expect("首字到达后应能给出速率");
        assert!((value - 4.0 / 3.0).abs() < 0.01, "实际：{value}");
    }

    /// 回滚重试也是一次新请求：首字响应时间从回滚时刻起算，不再被丢掉。
    #[test]
    fn rollback_starts_a_new_first_token_wait() {
        let mut rate = RateEstimator::default();
        let start = Instant::now();
        rate.record("半截", start);
        rate.rollback(start + Duration::from_secs(1));
        rate.record("重试", start + Duration::from_secs(5));
        let value = rate.value().expect("重试首字到达后应能给出速率");
        // 撤销前半截后只剩「重试」2 个 token，分母是回滚后的 4 秒。
        assert!((value - 2.0 / 4.0).abs() < 0.01, "实际：{value}");
    }

    /// 回合起点要接上估算器：只靠 `record` 自己配对，首字那段永远没有分母。
    #[test]
    fn begin_turn_counts_the_first_token_wait() {
        let mut state = state();
        let now = Instant::now();
        state.begin_turn("t1".to_string(), "问".to_string(), Vec::new(), Vec::new());
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "一二三四".into(),
            }),
            now + Duration::from_secs(2),
        );
        let value = state
            .telemetry
            .rate
            .value()
            .expect("首字到达后应能给出速率");
        assert!((value - 2.0).abs() < 0.1, "首字响应时间应计入分母：{value}");
    }

    #[test]
    fn token_estimate_counts_cjk_as_one_token() {
        assert_eq!(estimated_tokens("你好世界"), 4);
        assert_eq!(estimated_tokens("abcdefgh"), 2);
        assert_eq!(estimated_tokens("你好abcd"), 3);
    }

    /// 用户消息可以带粘贴的图片：附件交给预览后，记录只留锚点。
    #[test]
    fn begin_turn_keeps_the_pasted_images_on_the_user_message() {
        let mut state = state();
        let image = TurnImageAttachment {
            media_type: "image/png".to_string(),
            data_base64: "AAA".to_string(),
            detail: "auto".to_string(),
        };
        state.begin_turn(
            "t1".to_string(),
            "看图".to_string(),
            vec![image],
            Vec::new(),
        );

        let Some(Record::User(message)) = state.records.first() else {
            panic!("第一条记录应当是用户消息：{:?}", state.records);
        };
        assert_eq!(message.text, "看图");
        assert!(message.has_images(), "有附件就该出图片块");
        assert!(!message.image_key.is_empty(), "图片块要有锚点");
        assert!(
            state
                .image_previews()
                .borrow()
                .shows_image(&message.image_key),
            "附件应当已经交给预览存储"
        );
    }

    /// 纯文本消息不带锚点：不然界面上会多铺一块空的图片区。
    #[test]
    fn a_text_only_message_has_no_image_block() {
        let mut state = state();
        state.begin_turn(
            "t1".to_string(),
            "只有字".to_string(),
            Vec::new(),
            Vec::new(),
        );
        let Some(Record::User(message)) = state.records.first() else {
            panic!("第一条记录应当是用户消息");
        };
        assert!(!message.has_images());
        assert!(message.image_key.is_empty());
    }

    #[test]
    fn background_turn_hides_deltas_and_tool_cards_but_shows_notify() {
        let mut state = state();
        let now = Instant::now();
        state.begin_background_turn("background-1".to_string());
        state.apply(
            &HostEvent::Delta(TextPayload {
                text: "内部推理不应出现".into(),
            }),
            now,
        );
        state.apply(
            &HostEvent::ToolCallStarted(omnicrawl_ipc::bridge::ToolCallStartedPayload {
                call_id: "call-1".to_string(),
                tool: "forum".to_string(),
            }),
            now,
        );
        assert!(state.records.is_empty(), "后台回合不铺正文与工具卡");

        let mut arguments = serde_json::Map::new();
        arguments.insert("message".to_string(), json!("后台完成：待审 1 条"));
        let call = ToolCall {
            name: omnicrawl_host::wake::NOTIFY_USER_TOOL.to_string(),
            arguments,
            id: "call-notify".to_string(),
            function_name: omnicrawl_host::wake::NOTIFY_USER_TOOL.to_string(),
        };
        state.apply(
            &HostEvent::ToolStarted(ToolStartedPayload {
                step: 1,
                call: call.clone(),
            }),
            now,
        );
        assert!(state.records.is_empty(), "推送工具不立卡片");
        state.apply(
            &HostEvent::ToolFinished(ToolEventPayload {
                call,
                result: ToolResult {
                    ok: true,
                    output: "已推送。".to_string(),
                    full_output: String::new(),
                    error_code: None,
                    retryable: false,
                },
            }),
            now,
        );
        assert_eq!(
            state.records,
            vec![Record::Assistant("后台完成：待审 1 条".to_string())],
            "只有 notify_user 的消息进前台"
        );

        state.apply(
            &HostEvent::TurnFinished(TurnFinishedPayload {
                turn_id: "background-1".to_string(),
                final_text: "不应展示的最终回复".to_string(),
                reasoning: String::new(),
                model_turns: 1,
                tool_calls: 1,
                paused: false,
                post_compaction_context_tokens: None,
            }),
            now,
        );
        assert!(!state.background_turn);
        assert_eq!(
            state.records,
            vec![Record::Assistant("后台完成：待审 1 条".to_string())],
            "收尾不能把后台最终回复补进前台"
        );

        // 任何新的用户回合都从「普通回合」起算：后台标记不能漏到下一次提问上。
        state.begin_turn(
            "t2".to_string(),
            "再问一句".to_string(),
            Vec::new(),
            Vec::new(),
        );
        assert!(!state.background_turn);
    }

    #[test]
    fn replay_skips_background_trigger_messages() {
        let mut state = state();
        state.replay_events(&[
            json!({
                "type": "user_message",
                "payload": {
                    "content": "[后台任务完成]批次 batch-1 已完成。",
                    "visibility": "background"
                }
            }),
            json!({
                "type": "assistant_message",
                "payload": {"content": "已处理。"}
            }),
        ]);
        assert!(
            state
                .records
                .iter()
                .all(|record| !matches!(record, Record::User(_))),
            "后台触发消息不能伪装成用户发言：{:?}",
            state.records
        );
        assert_eq!(
            state.records,
            vec![Record::Assistant("已处理。".to_string())]
        );
    }
}

#[cfg(test)]
mod replay_tests {
    use super::*;
    use serde_json::{json, Value};

    fn state() -> AppState {
        let mut state = AppState::new(
            "demo".to_string(),
            "test-model".to_string(),
            ApprovalMode::Manual,
        );
        // 用例只验流水：目录指到临时区，且不给可执行文件（否则真会弹窗跑起工作台）。
        state.subagent_stream_root =
            std::env::temp_dir().join(format!("oc-state-subwin-{}", std::process::id()));
        state
    }

    fn event(event_type: &str, payload: Value) -> Value {
        json!({
            "version": 1,
            "session_id": "20260101-000000-abcdef",
            "event_id": "e1",
            "created_at": "2026-01-01T00:00:00Z",
            "type": event_type,
            "payload": payload,
        })
    }

    fn tool_cards(state: &AppState) -> Vec<&ToolCard> {
        state
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Tool(card) => Some(card),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn replay_events_rebuilds_messages_and_closes_unfinished_cards() {
        let mut state = state();
        state.replay_events(&[
            event("user_message", json!({"content": "读一下 a.py"})),
            event("assistant_message", json!({"content": "我看看"})),
            event(
                "tool_call_requested",
                json!({"tool": "read", "tool_call_id": "c1", "arguments": {"path": "a.py"}}),
            ),
            event(
                "tool_result",
                json!({"tool": "read", "tool_call_id": "c1", "ok": true, "output": "   1: print(1)"}),
            ),
            // 没有结果的事件：尾部要按「未收到结果」收口，而不是留一张永远在跑的工具卡。
            event(
                "tool_call_requested",
                json!({"tool": "bash", "tool_call_id": "c2", "arguments": {"command": "ls"}}),
            ),
        ]);

        assert!(
            matches!(state.records.first(), Some(Record::User(message)) if message.text == "读一下 a.py")
        );
        assert!(matches!(state.records.get(1), Some(Record::Assistant(text)) if text == "我看看"));
        let cards = tool_cards(&state);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].name, "read");
        assert_eq!(cards[0].status, ToolStatus::Ok);
        assert_eq!(cards[0].body, "   1: print(1)");
        assert_eq!(cards[1].name, "bash");
        assert_eq!(cards[1].status, ToolStatus::Failed);
        assert_eq!(cards[1].body, "工具调用在会话结束前未收到结果。");
    }

    #[test]
    fn replay_events_marks_denied_cards_and_skips_control_tools() {
        let mut state = state();
        state.replay_events(&[
            event(
                "tool_call_requested",
                json!({"tool": "bash", "tool_call_id": "c1", "arguments": {"command": "rm -rf /"}}),
            ),
            event(
                "tool_call_denied",
                json!({"tool": "bash", "reason": "用户拒绝执行。"}),
            ),
            // 计划清单与提问是展示层/入口状态，不生成工具卡。
            event(
                "tool_call_requested",
                json!({"tool": host::TODO_TOOL, "arguments": {"todos": [{"step": "改 bug"}]}}),
            ),
            event("tool_call_requested", json!({"tool": host::ASK_USER_TOOL})),
        ]);

        let cards = tool_cards(&state);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].status, ToolStatus::Denied);
        assert_eq!(cards[0].body, "用户拒绝执行。");
        assert_eq!(state.todos.len(), 1);
    }

    #[test]
    fn replay_events_restores_subagent_trees_and_compaction_boundary() {
        let mut state = state();
        state.replay_events(&[
            event(
                "subagent_task_started",
                json!({"task_id": "t1", "batch_id": "b1", "agent_type": "review"}),
            ),
            event(
                "subagent_task_completed",
                json!({"task_id": "t1", "batch_id": "b1"}),
            ),
            event("compact_summary", json!({"content": "前情提要"})),
            event("session_interrupted", json!({})),
            event("turn_cancelled", json!({})),
        ]);

        assert!(state
            .records
            .iter()
            .any(|record| matches!(record, Record::SubagentWindow(_))));
        assert!(state
            .records
            .iter()
            .any(|record| matches!(record, Record::Assistant(text)
                if text == "会话压缩摘要：\n前情提要")));
        assert!(state
            .records
            .iter()
            .any(|record| matches!(record, Record::Notice(text)
                if text == "上一回合在会话恢复前中断。")));
        assert!(state
            .records
            .iter()
            .any(|record| matches!(record, Record::Assistant(text)
                if text == "（上一回合被取消，未生成最终回复）")));
    }

    #[test]
    fn replay_events_clears_the_view_on_an_empty_stream() {
        let mut state = state();
        state.notice("旧消息".to_string());
        // 空事件流是权威结果（`/undo` 撤掉唯一一轮）：视图必须清空，不能保留旧记录。
        state.replay_events(&[]);
        assert!(state.records.is_empty());
    }

    /// 后台回合在转录里的残留不能回到用户视图，推送则必须落成助手消息（与实时一致）。
    #[test]
    fn replay_hides_background_events_and_renders_notify_as_a_message() {
        let mut state = state();
        state.replay_events(&[
            event(
                "tool_call_requested",
                json!({"tool": "forum", "tool_call_id": "c1", "arguments": {}}),
            ),
            event(
                "tool_result",
                json!({"tool": "forum", "tool_call_id": "c1", "ok": true, "output": "{}"}),
            ),
            // 旧会话里后台回合的正文与工具事件带 `visibility=background`：一律不进视图。
            event(
                "assistant_message",
                json!({"content": "内部协调回复", "visibility": "background"}),
            ),
            event(
                "tool_call_requested",
                json!({"tool": "subagent_list", "tool_call_id": "c2", "visibility": "background", "arguments": {}}),
            ),
            event(
                "tool_result",
                json!({"tool": "subagent_list", "tool_call_id": "c2", "visibility": "background", "ok": true, "output": "[]"}),
            ),
            // 前台推送不是工具卡：它是用户在后台回合里唯一能看到的正文。
            event(
                "tool_call_requested",
                json!({"tool": omnicrawl_host::wake::NOTIFY_USER_TOOL, "tool_call_id": "c3", "arguments": {"message": "后台完成：待审 1 条"}}),
            ),
            event(
                "tool_result",
                json!({"tool": omnicrawl_host::wake::NOTIFY_USER_TOOL, "tool_call_id": "c3", "ok": true, "output": "已推送到用户前台。"}),
            ),
            // 内核把推送正文单独落成一条可见的助手消息（与实时界面一致）。
            event("assistant_message", json!({"content": "后台完成：待审 1 条"})),
        ]);

        let cards = tool_cards(&state);
        assert_eq!(cards.len(), 1, "只应有 forum 一张卡：{:?}", cards);
        assert_eq!(cards[0].name, "forum");
        assert!(
            !state.records.iter().any(|record| matches!(
                record,
                Record::Assistant(text) if text == "内部协调回复"
            )),
            "后台正文不能出现在回放里：{:?}",
            state.records
        );
        assert_eq!(
            state
                .records
                .iter()
                .filter(|record| matches!(
                    record,
                    Record::Assistant(text) if text == "后台完成：待审 1 条"
                ))
                .count(),
            1,
            "推送只出现一次：{:?}",
            state.records
        );
    }

    /// 用户报的场景：`/new` 之后输入框上方仍挂着上一条会话的计划清单。
    ///
    /// 计划清单是这一屏的会话现场，整视图重建（清空 / 回放）必须一并复位；
    /// 事件流里真有 `update_todos` 时由重放再写回来。
    #[test]
    fn replaying_the_view_resets_the_todo_plan() {
        let mut state = state();
        state.todos.push(crate::host::TodoItem {
            id: "1".to_string(),
            step: "旧计划".to_string(),
            completed: false,
        });
        let composer_before = state.refresh_versions().composer;

        state.replay_events(&[]);
        assert!(state.todos.is_empty(), "回放后不该留着旧计划");
        assert!(
            state.refresh_versions().composer > composer_before,
            "计划清单画在输入块里，清空必须一并置脏（否则高度与内容都停在旧值）"
        );

        state.todos.push(crate::host::TodoItem {
            id: "2".to_string(),
            step: "又一条旧计划".to_string(),
            completed: false,
        });
        state.replay_history(&[]);
        assert!(state.todos.is_empty(), "消息投影回放同样要复位计划");

        state.todos.push(crate::host::TodoItem {
            id: "3".to_string(),
            step: "清空视图前的计划".to_string(),
            completed: false,
        });
        state.clear_conversation();
        assert!(state.todos.is_empty(), "清空会话视图同样要复位计划");

        // 事件流里带着清单时仍要重建出来（复位不是「一律丢掉」）。
        state.replay_events(&[event(
            "tool_call_requested",
            json!({"tool": "update_todos", "tool_call_id": "c1",
                   "arguments": {"todos": [{"id": "9", "step": "写骨架", "completed": false}]}}),
        )]);
        assert_eq!(state.todos.len(), 1);
        assert_eq!(state.todos[0].step, "写骨架");
    }

    /// 旧会话（没有 `turn_compaction` 合并事件）仍按分项事件重建计量行：
    /// 逐批工具调用压缩按字符数折算、淘汰按记账的实测值各出一行。
    #[test]
    fn replay_events_shows_the_tool_compaction_notice() {
        let mut state = state();
        state.replay_events(&[
            event("user_message", json!({"content": "看一下日志"})),
            event(
                "tool_call_requested",
                json!({"tool": "bash", "tool_call_id": "c1", "arguments": {}}),
            ),
            event(
                "tool_result",
                json!({"tool": "bash", "tool_call_id": "c1", "ok": true, "output": "很长"}),
            ),
            event(
                "tool_call_summary",
                json!({
                    "content": "本轮工具调用概括：\n看了日志。",
                    "covered_event_ids": ["e1"],
                    "raw_chars": 12_345,
                    "summary_chars": 1_234,
                }),
            ),
        ]);

        assert!(
            state
                .records
                .iter()
                .any(|record| matches!(record, Record::Notice(text)
                if text == "已压缩：2,778 Token")),
            "会话区应当出现压缩计量：{:?}",
            state.records
        );
        assert!(
            matches!(state.records.last(), Some(Record::Notice(text))
                if text == "已压缩：2,778 Token"),
            "计量画在工具调用之后（压缩本来就发生在整轮调用之后）：{:?}",
            state.records
        );
    }

    /// 新会话的回合末只画一行合并计量：同回合的分项事件（逐批压缩、淘汰记账）不再各自成行。
    #[test]
    fn replay_events_merges_the_turn_compaction_notices() {
        let mut state = state();
        state.replay_events(&[
            event("user_message", json!({"content": "看一下日志"})),
            event(
                "tool_call_summary",
                json!({
                    "content": "本轮工具调用概括：\n看了日志。",
                    "covered_event_ids": ["e1"],
                    "raw_chars": 12_345,
                    "summary_chars": 1_234,
                }),
            ),
            event(
                "tool_call_eviction",
                json!({"evicted_count": 1, "saved_tokens": 8_900}),
            ),
            event("turn_compaction", json!({"saved_tokens": 11_678})),
        ]);

        let notices: Vec<&str> = state
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            vec!["已压缩：11,678 Token"],
            "一回合只留一行合并计量：{:?}",
            state.records
        );
    }

    /// 决策模型标记淘汰的记账同样在会话区留一行计量，且回放按载荷重建同一行。
    ///
    /// 淘汰的净省量是事件里记着的实测值（不是按字符数折算），回放照原样显示。
    #[test]
    fn replay_events_shows_the_tool_eviction_notice() {
        let mut state = state();
        state.replay_events(&[
            event("user_message", json!({"content": "看一下日志"})),
            event(
                "tool_call_evicted",
                json!({"evicted_call_ids": ["c0"], "evicted_tool_names": ["grep"]}),
            ),
            event(
                "tool_call_eviction",
                json!({"evicted_count": 1, "saved_tokens": 8_900}),
            ),
        ]);

        assert!(
            matches!(state.records.last(), Some(Record::Notice(text))
                if text == "已压缩：8,900 Token"),
            "淘汰记账应当落成一行计量：{:?}",
            state.records
        );
    }

    /// 缺计量字段的旧事件不假装有计量（宁可不显示，也不显示 0 → 0）。
    #[test]
    fn replay_events_skips_the_notice_without_char_counts() {
        let mut state = state();
        state.replay_events(&[event("tool_call_summary", json!({"content": "概括"}))]);
        assert!(
            state
                .records
                .iter()
                .all(|record| !matches!(record, Record::Notice(_))),
            "没有 char 计量就不显示提示：{:?}",
            state.records
        );
    }

    /// 重放用户消息时把随消息发出的图片也装回来：否则 `/resume` 之后图片就没了。
    #[test]
    fn replay_events_restores_the_user_message_images() {
        let mut state = state();
        state.replay_events(&[event(
            "user_message",
            json!({
                "content": "看一下这张图",
                "images": [
                    {"media_type": "image/png", "data_base64": "AAA", "detail": "auto"},
                ],
            }),
        )]);

        let Some(Record::User(message)) = state.records.first() else {
            panic!("第一条记录应当是用户消息：{:?}", state.records);
        };
        assert_eq!(message.text, "看一下这张图");
        assert!(message.has_images(), "重放的图片也要出图片块");
        assert!(
            state
                .image_previews()
                .borrow()
                .shows_image(&message.image_key),
            "重放的附件应当交给预览存储，而不是留在记录里"
        );
    }

    /// 旧事件没有 `images` 字段：照旧是纯文本消息，不能凭空多出一块图片区。
    #[test]
    fn replay_events_without_images_stays_text_only() {
        let mut state = state();
        state.replay_events(&[event("user_message", json!({"content": "纯文本"}))]);
        let Some(Record::User(message)) = state.records.first() else {
            panic!("第一条记录应当是用户消息");
        };
        assert!(!message.has_images());
        assert!(message.image_key.is_empty());
    }
}

#[cfg(test)]
mod notice_line_tests {
    use super::{AppState, NOTICE_LINE_LINGER};
    use crate::args::ApprovalMode;
    use std::time::{Duration, Instant};

    #[test]
    fn notice_line_shows_then_expires() {
        let mut state = AppState::new("项目".to_string(), "模型".to_string(), ApprovalMode::Manual);
        let now = Instant::now();
        assert!(state.notice_line_text(now).is_none(), "默认没有提示行");

        state.show_notice_line("已复制 2 行到剪切板。", now);
        assert_eq!(state.notice_line_text(now), Some("已复制 2 行到剪切板。"));

        let later = now + NOTICE_LINE_LINGER + Duration::from_millis(10);
        assert!(state.notice_line_text(later).is_none(), "超时后不再显示");
        state.tick_notice_line(later);
        assert!(state.notice_line.is_none(), "tick 要把过期提示真的回收掉");
    }
}

/// 粘贴折叠：多行粘贴折成 `[粘贴 #n +N 行]`，提交时还原，删除时整块删
/// （对映 Python `editing.py` 的 `_compact_paste_if_needed` / `_expand_compact_paste_placeholders`）。
#[cfg(test)]
mod paste_tests {
    use super::*;

    fn pasted(lines: usize) -> String {
        (1..=lines)
            .map(|index| format!("第 {index} 行"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn multiline_paste_is_folded_and_expands_on_take() {
        let original = pasted(8);
        let mut composer = Composer::default();
        composer.insert_paste(&original);

        assert_eq!(composer.text(), "[粘贴 #1 +8 行]", "多行粘贴要折成占位符");
        assert_eq!(
            composer.expanded_text(),
            original,
            "展开后要拿回原文（提交路径读的就是它）"
        );
        assert_eq!(composer.take(), original, "take 必须还原原文");
        assert!(composer.is_empty(), "take 之后输入框要清空");
    }

    #[test]
    fn short_paste_stays_verbatim() {
        let mut composer = Composer::default();
        composer.insert_paste("第一行\n第二行\n第三行");
        assert_eq!(
            composer.text(),
            "第一行\n第二行\n第三行",
            "5 行及以内不折叠（阈值对映 Python）"
        );
    }

    #[test]
    fn crlf_paste_is_normalized_and_counted_like_python() {
        let mut composer = Composer::default();
        composer.insert_paste("a\r\nb\r\nc\r\nd\r\ne\r\nf");
        // 6 行 → 折叠；CRLF 已归一化，因此展开后是 LF。
        assert_eq!(composer.text(), "[粘贴 #1 +6 行]");
        assert_eq!(composer.take(), "a\nb\nc\nd\ne\nf");
    }

    #[test]
    fn backspace_and_delete_remove_the_whole_block() {
        let mut composer = Composer::default();
        composer.insert_paste(&pasted(9));
        composer.backspace();
        assert!(composer.is_empty(), "退格要整块删，而不是逐字符删");

        composer.insert_paste(&pasted(9));
        composer.move_home();
        composer.delete();
        assert!(composer.is_empty(), "块首的 Delete 也要整块删");
    }

    #[test]
    fn arrows_treat_the_block_as_a_single_cell() {
        let mut composer = Composer::default();
        composer.insert_paste(&pasted(9));
        composer.move_left();
        // 已在块首：再退格不会删到块里的字符（否则会变成残缺的占位符文本）。
        composer.backspace();
        assert_eq!(composer.text(), "[粘贴 #1 +9 行]");
        composer.move_right();
        composer.insert("尾巴");
        assert_eq!(composer.take(), format!("{}尾巴", pasted(9)));
    }

    #[test]
    fn typing_then_submitting_keeps_the_order() {
        let mut composer = Composer::default();
        composer.insert_paste(&pasted(7));
        composer.insert("（请按这个格式）");
        assert_eq!(composer.take(), format!("{}（请按这个格式）", pasted(7)));
    }
}

/// 粘贴图片：`Ctrl+V` 贴进来的位图在会话里以 `[ #n Image ]` 占位，
/// 与文本粘贴折叠同一套占位符语义（对映用户要求）。
#[cfg(test)]
mod image_paste_tests {
    use super::*;

    fn png() -> Vec<u8> {
        vec![0x89, b'P', b'N', b'G', 1, 2, 3]
    }

    #[test]
    fn pasted_images_get_numbered_placeholders() {
        let mut composer = Composer::default();
        composer.insert_image("image/png", png());
        composer.insert("看一下");
        composer.insert_image("image/png", png());
        assert_eq!(
            composer.text(),
            "[ #1 Image ]看一下[ #2 Image ]",
            "序号按粘贴顺序递增，占位符插在光标处"
        );
        assert_eq!(composer.image_count(), 2);
    }

    #[test]
    fn backspace_removes_the_whole_image_block() {
        let mut composer = Composer::default();
        composer.insert("前");
        composer.insert_image("image/png", png());
        composer.backspace();
        assert_eq!(composer.text(), "前", "退格要整块删掉占位符");
        assert_eq!(composer.image_count(), 0, "占位符没了附件也要跟着丢");
    }

    #[test]
    fn arrows_treat_the_image_block_as_a_single_cell() {
        let mut composer = Composer::default();
        composer.insert_image("image/png", png());
        composer.insert("尾巴");
        composer.move_home();
        composer.move_right();
        // 右移一次跨过整个块，不会停在块中间。
        composer.insert("这里");
        assert_eq!(composer.text(), "[ #1 Image ]这里尾巴");
    }

    #[test]
    fn take_images_hands_out_attachments_in_order() {
        let mut composer = Composer::default();
        composer.insert_image("image/png", png());
        composer.insert_image("image/png", png());
        let images = composer.take_images();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].placeholder, "[ #1 Image ]", "顺序与序号一致");
        assert_eq!(images[1].placeholder, "[ #2 Image ]");
        assert_eq!(composer.image_count(), 0, "取走后不残留");
    }

    #[test]
    fn take_keeps_images_for_take_images_and_clears_with_it() {
        let mut composer = Composer::default();
        composer.insert_image("image/png", png());
        // 文本仍带占位符（提交时随 prompt 一起送），附件由 `take_images` 单独取。
        // 顺序固定：`take()` 先展开、`take_images()` 再取走，两者合起来才交空。
        assert_eq!(composer.take(), "[ #1 Image ]");
        assert_eq!(composer.image_count(), 1, "附件留给 take_images");
        assert_eq!(composer.take_images().len(), 1);
        assert_eq!(composer.image_count(), 0, "取走后不残留");
    }

    #[test]
    fn clearing_the_composer_drops_pending_images() {
        let mut composer = Composer::default();
        composer.insert_image("image/png", png());
        composer.clear();
        assert!(composer.is_empty());
        assert_eq!(composer.image_count(), 0);
    }

    #[test]
    fn a_pasted_document_folds_into_one_block_naming_its_type() {
        let mut composer = Composer::default();
        composer.insert_document("C:/a/报告.pdf");
        composer.insert_document("C:/a/名单.docx");
        assert_eq!(composer.text(), "[ #1 .pdf ][ #2 .docx ]");
        assert_eq!(composer.document_count(), 2);
    }

    #[test]
    fn a_document_block_is_deleted_whole() {
        let mut composer = Composer::default();
        composer.insert_document("C:/a/报告.pdf");
        // 光标在块尾：退格整块删掉，不留半个占位符。
        composer.backspace();
        assert!(composer.is_empty(), "{}", composer.text());
        assert_eq!(composer.document_count(), 0, "删掉占位符后路径也要回收");
    }

    #[test]
    fn take_expands_a_document_block_into_its_file_name() {
        let mut composer = Composer::default();
        composer.insert("看看这个 ");
        composer.insert_document("C:/a/报告.pdf");
        // 正文里只留文件名（后跟一个空格，免得与相邻块粘连）：完整路径由
        // `take_documents` 单独交给消息流与正文注脚。
        assert_eq!(composer.take(), "看看这个 报告.pdf ");
        assert_eq!(composer.document_count(), 1, "文档表留给 take_documents 清");
        assert_eq!(composer.take_documents().len(), 1);
        assert_eq!(composer.document_count(), 0, "取走路径后不残留");
    }
}

/// 已发送消息的上下键回看（对映 Python `input/composer.py` 的历史浏览部分）。
#[cfg(test)]
mod history_tests {
    use super::*;

    fn composer_with(entries: &[&str]) -> Composer {
        let mut composer = Composer::default();
        for entry in entries {
            composer.history_record(entry);
        }
        composer
    }

    #[test]
    fn without_history_up_key_is_not_consumed() {
        let mut composer = Composer::default();
        assert!(!composer.navigate_history(-1), "没有历史要让位给会话滚动");
        assert!(!composer.navigate_history(1));
    }

    #[test]
    fn down_key_without_browsing_is_not_consumed() {
        let mut composer = composer_with(&["第一条", "第二条"]);
        assert!(
            !composer.navigate_history(1),
            "未在浏览时下键不该被消费（否则会话滚不下去）"
        );
    }

    #[test]
    fn repeated_submissions_are_recorded_once() {
        let mut composer = Composer::default();
        composer.history_record("同一句");
        composer.history_record("同一句");
        composer.history_record("");
        assert_eq!(composer.history.len(), 1, "重复与空提交不入列");
    }

    /// 历史必须封顶：无上限时任何一处反复提交（死循环、重试抖动）都会把内存顶到分配失败。
    #[test]
    fn history_is_capped_and_keeps_the_newest_entries() {
        let mut composer = Composer::default();
        for index in 0..COMPOSER_HISTORY_LIMIT + 50 {
            composer.history_record(&format!("第 {index} 条"));
        }
        assert_eq!(composer.history.len(), COMPOSER_HISTORY_LIMIT);
        let newest = format!("第 {} 条", COMPOSER_HISTORY_LIMIT + 49);
        assert_eq!(
            composer.history.last().map(String::as_str),
            Some(newest.as_str())
        );
        // 最早那条已被挤掉，上键翻到的第一条就是窗口内的第一条。
        assert!(composer.navigate_history(-1));
        assert_eq!(
            composer.history.first().map(String::as_str),
            Some("第 50 条")
        );
    }

    #[test]
    fn up_key_walks_backwards_and_down_key_restores_the_draft() {
        let mut composer = composer_with(&["第一条", "第二条"]);
        composer.insert("还没发出去的草稿");

        // 上键：从草稿进入最新一条。
        assert!(composer.navigate_history(-1));
        assert_eq!(composer.text(), "第二条");
        // 全角按显示宽度计列：三个全角字占 6 列。
        assert_eq!(composer.cursor_position(40), (0, 6), "光标要落在末尾");

        // 再上：向更早翻；到头后停在最早一条。
        assert!(composer.navigate_history(-1));
        assert_eq!(composer.text(), "第一条");
        assert!(composer.navigate_history(-1));
        assert_eq!(composer.text(), "第一条", "到头不循环");

        // 下键逐条回来，翻过最新一条后恢复草稿并退出浏览态。
        assert!(composer.navigate_history(1));
        assert_eq!(composer.text(), "第二条");
        assert!(composer.is_browsing_history());
        assert!(composer.navigate_history(1));
        assert_eq!(composer.text(), "还没发出去的草稿", "草稿要能切回来");
        assert!(!composer.is_browsing_history());
    }

    #[test]
    fn submit_exits_browse_so_next_up_starts_from_the_latest() {
        let mut composer = composer_with(&["第一条", "第二条"]);
        composer.navigate_history(-1);
        composer.navigate_history(-1);
        assert_eq!(composer.text(), "第一条");

        composer.history_record("第三条");
        assert!(!composer.is_browsing_history(), "提交即退出浏览态");
        assert!(composer.navigate_history(-1));
        assert_eq!(composer.text(), "第三条", "下一条上键从最新一条开始");
    }

    #[test]
    fn manual_edit_ends_browsing_and_keeps_the_edited_text() {
        let mut composer = composer_with(&["第一条", "第二条"]);
        composer.navigate_history(-1);
        composer.insert("补充");

        assert!(!composer.is_browsing_history(), "手动编辑结束浏览态");
        assert_eq!(composer.text(), "第二条补充");
        // 再上键从最新一条重新开始（草稿是编辑后的内容）。
        assert!(composer.navigate_history(-1));
        assert_eq!(composer.text(), "第二条");
        assert!(composer.navigate_history(1));
        assert_eq!(composer.text(), "第二条补充");
    }

    #[test]
    fn browsing_does_not_leave_the_command_menu_open() {
        let mut composer = Composer::default();
        composer.set_commands(crate::commands::command_options());
        composer.history_record("/settings");
        composer.insert("/ne");
        assert!(composer.menu().is_open(), "正常输入时菜单照常弹出");

        // 回看以 `/` 开头的历史时菜单必须收起，否则接下来的上下键会被菜单抢走。
        assert!(composer.navigate_history(-1));
        assert_eq!(composer.text(), "/settings");
        assert!(!composer.menu().is_open(), "浏览历史不该弹出候选菜单");

        // 手动编辑才让菜单回来：退回到 `/se` 前缀，候选立即重新出现。
        while composer.text() != "/se" {
            composer.backspace();
        }
        assert!(composer.menu().is_open(), "手动编辑后菜单要恢复刷新");
    }
}

#[cfg(test)]
mod streaming_tests {
    use super::*;
    use omnicrawl_ipc::bridge::{
        ToolCallArgumentsPayload, ToolCallStartedPayload, ToolOutputCompressionPayload,
    };
    use serde_json::json;

    #[test]
    fn partial_arguments_reads_what_has_arrived() {
        // 完整 JSON 直接解析。
        let full = partial_arguments(r#"{"path": "a.py", "line": 3}"#);
        assert_eq!(full["path"], json!("a.py"));
        assert_eq!(full["line"], json!(3));
        // 半截：字符串还没闭合、对象也没闭合——已到达的那一段要能取出来。
        let half = partial_arguments(HALF_JSON);
        assert_eq!(half["path"], json!("a.py"));
        assert_eq!(
            half["content"],
            json!(
                "第一
第二"
            )
        );
        // 连值都没开始的半截：只拿到前面的字段。
        let broken = partial_arguments(r#"{"path": "a.py", "cont"#);
        assert_eq!(broken["path"], json!("a.py"));
        // 完全不是 JSON：给空对象（渲染退回卡片自己的参数）。
        assert_eq!(
            partial_arguments("not json"),
            serde_json::Value::Object(serde_json::Map::new())
        );
    }

    #[test]
    fn streaming_card_grows_with_argument_deltas() {
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        let now = Instant::now();
        state.apply(
            &omnicrawl_ipc::HostEvent::ToolCallStarted(ToolCallStartedPayload {
                call_id: "call-1".to_string(),
                tool: "bash".to_string(),
            }),
            now,
        );
        for delta in [r#"{"command": "#, r#""ls -la""#, "}"] {
            state.apply(
                &omnicrawl_ipc::HostEvent::ToolCallArguments(ToolCallArgumentsPayload {
                    call_id: "call-1".to_string(),
                    delta: delta.to_string(),
                }),
                now,
            );
        }
        let entry = state.streaming_tool("call-1").expect("应当有侧信道状态");
        assert!(entry.streaming, "批次执行前仍处于流式阶段");
        assert_eq!(entry.arguments["command"], json!("ls -la"));
        assert_eq!(entry.text, r#"{"command": "ls -la"}"#);
        // 卡片在流式阶段就已经立起来了（标题走的是容错解析出来的参数）。
        let lines = crate::ui::conversation::display_lines(&state, 80);
        let title = lines
            .iter()
            .map(|line| {
                line.line
                    .spans
                    .iter()
                    .map(|span| span.content.to_string())
                    .collect::<String>()
            })
            .find(|text| text.contains("bash"))
            .expect("流式阶段应当已经有工具卡");
        assert!(title.contains("ls -la"), "标题应带上已到达的命令：{title}");
    }

    #[test]
    fn running_card_shows_real_arguments_when_no_deltas_arrive() {
        // 回归：anthropic / gemini 协议只发 ToolCallStarted，不发参数增量——侧信道参数
        // 整轮都是空对象。执行开始后真实参数已经由 ToolStarted 填进卡片，此时标题必须
        // 立刻显示参数，否则「参数」要等结果回填才和结果一起冒出来（用户报的现象）。
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        let now = Instant::now();
        state.apply(
            &omnicrawl_ipc::HostEvent::ToolCallStarted(ToolCallStartedPayload {
                call_id: "call-1".to_string(),
                tool: "bash".to_string(),
            }),
            now,
        );
        // 没有 ToolCallArguments：模拟不发增量的协议。
        let call = omnicrawl_core::ToolCall {
            name: "bash".to_string(),
            arguments: json!({"command": "cargo check"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            id: "call-1".to_string(),
            function_name: "bash".to_string(),
        };
        state.begin_tool_run(&call, now);
        let entry = state.streaming_tool("call-1").expect("应当有侧信道状态");
        assert!(
            entry
                .arguments
                .as_object()
                .is_some_and(|map| map.is_empty()),
            "前提：这条协议没有喂过参数增量"
        );
        assert!(!entry.streaming, "执行开始后不再是流式态");

        let title_now = tool_card_title(&state);
        assert!(
            title_now.contains("cargo check"),
            "执行中就该显示参数，实际：{title_now}"
        );

        // 结果回填后标题保持同一份参数（不能变空，也不能退回流式预览）。
        state.finish_tool_run(
            &call,
            &omnicrawl_core::ToolResult {
                ok: true,
                output: "ok".to_string(),
                full_output: String::new(),
                error_code: None,
                retryable: false,
            },
            now,
        );
        let title_done = tool_card_title(&state);
        assert!(
            title_done.contains("cargo check"),
            "完成后仍应显示参数，实际：{title_done}"
        );
    }

    /// 会话区里第一条含工具名的标题行文本。
    fn tool_card_title(state: &AppState) -> String {
        crate::ui::conversation::display_lines(state, 100)
            .iter()
            .map(|line| {
                line.line
                    .spans
                    .iter()
                    .map(|span| span.content.to_string())
                    .collect::<String>()
            })
            .find(|text| text.contains("bash"))
            .unwrap_or_default()
    }

    #[test]
    fn compression_note_tracks_the_two_phases() {
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        let now = Instant::now();
        state.apply(
            &omnicrawl_ipc::HostEvent::ToolCallStarted(ToolCallStartedPayload {
                call_id: "call-1".to_string(),
                tool: "bash".to_string(),
            }),
            now,
        );
        let phase = |phase: &str, before: usize, after: usize| {
            omnicrawl_ipc::HostEvent::ToolOutputCompression(ToolOutputCompressionPayload {
                call_id: "call-1".to_string(),
                tool: "bash".to_string(),
                phase: phase.to_string(),
                before_chars: before,
                after_chars: after,
                output: if phase == "finished" {
                    "压缩后的正文".to_string()
                } else {
                    String::new()
                },
                error: if phase == "failed" {
                    "压缩超时（120 秒），保留原始输出：请求超时。".to_string()
                } else {
                    String::new()
                },
            })
        };
        state.apply(&phase("started", 12_345, 0), now);
        assert_eq!(
            state
                .streaming_tool("call-1")
                .unwrap()
                .compression
                .as_deref(),
            Some("正在压缩…")
        );
        state.apply(&phase("finished", 12_345, 1_234), now);
        assert_eq!(
            state
                .streaming_tool("call-1")
                .unwrap()
                .compression
                .as_deref(),
            None,
            "压缩完成后不在卡片上留计量行（省下的量由回合末的合并提示统一回答）"
        );
        // 压缩完成后用**压缩后的正文替换**卡片里的原始输出（用户要求）。
        let card = match state
            .records
            .iter()
            .find(|record| matches!(record, Record::Tool(_)))
        {
            Some(Record::Tool(card)) => card.clone(),
            other => panic!("应当有工具卡：{other:?}"),
        };
        assert_eq!(card.body, "压缩后的正文");
    }

    #[test]
    fn internal_calls_are_settled_after_the_question_is_answered() {
        // 回归（用户报）：ask_user 由批次推进在宿主内直接定调结果，从不经过执行层，
        // 卡片因此一直停在「调用中」并继续计时。update_todos 同理。
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        let call = |name: &str, arguments: serde_json::Value| omnicrawl_core::ToolCall {
            name: name.to_string(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
            id: format!("call-{name}"),
            function_name: name.to_string(),
        };
        let todos = call(
            "update_todos",
            json!({"todos": [{"step": "写骨架", "completed": false}]}),
        );
        let ask = call(
            "ask_user",
            json!({"question": "要不要继续？", "options": ["继续", "停下"]}),
        );
        let _ = state.start_batch(
            omnicrawl_ipc::Id::Number(1),
            vec![todos.clone(), ask.clone()],
        );
        // 推进到提问点：任务清单已在宿主内定调，提问还在等答案。
        state.settle_internal_batch_calls();
        assert_eq!(
            state.tool_card(&todos.id).map(|card| card.status),
            Some(ToolStatus::Ok),
            "update_todos 是内部定调的，应当立刻收口"
        );
        assert!(
            state.tool_card(&ask.id).is_none(),
            "提问在回答前不该有终态卡片"
        );

        state
            .answer_question("继续".to_string())
            .expect("应当在等提问");
        assert_eq!(
            state.settle_internal_batch_calls(),
            1,
            "回答之后提问卡片要收口"
        );
        let card = state.tool_card(&ask.id).expect("提问应当有卡片");
        assert_eq!(
            card.status,
            ToolStatus::Ok,
            "提问结束后不能再停在「调用中」"
        );
        assert!(
            card.body.lines().any(|line| line.contains("继续")),
            "卡片正文带回答：{:?}",
            card.body
        );
    }

    #[test]
    fn compression_failure_note_is_shown_on_the_card() {
        // 用户要求：压缩超时显示「压缩超时」，其他错误显示错误（以前只 eprintln，界面看不到）。
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        let now = Instant::now();
        state.apply(
            &omnicrawl_ipc::HostEvent::ToolCallStarted(ToolCallStartedPayload {
                call_id: "call-1".to_string(),
                tool: "bash".to_string(),
            }),
            now,
        );
        state.apply(
            &omnicrawl_ipc::HostEvent::ToolOutputCompression(ToolOutputCompressionPayload {
                call_id: "call-1".to_string(),
                tool: "bash".to_string(),
                phase: "failed".to_string(),
                before_chars: 100_000,
                after_chars: 0,
                output: String::new(),
                error: "压缩超时（120 秒），保留原始输出：请求超时。".to_string(),
            }),
            now,
        );
        let entry = state.streaming_tool("call-1").expect("应当有侧信道条目");
        assert!(
            entry
                .compression
                .as_deref()
                .unwrap_or_default()
                .contains("压缩超时"),
            "卡片上要显示压缩超时：{:?}",
            entry.compression
        );
        assert!(entry.compression_failed, "失败提示要走错误样式");
    }

    #[test]
    fn a_streamed_call_keeps_one_card_and_gets_finished() {
        // 回归：流式阶段立过卡片后，批次执行**不能**再推一张卡片，
        // 否则流式那张永远停在「调用中」（用户报「工具调用一直不结束」）。
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        let now = Instant::now();
        state.apply(
            &omnicrawl_ipc::HostEvent::ToolCallStarted(ToolCallStartedPayload {
                call_id: "call-1".to_string(),
                tool: "bash".to_string(),
            }),
            now,
        );
        let call = omnicrawl_core::ToolCall {
            name: "bash".to_string(),
            arguments: json!({"command": "ls"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            id: "call-1".to_string(),
            function_name: "bash".to_string(),
        };
        state.begin_tool_run(&call, now);
        state.begin_tool_run(&call, now);
        let cards: Vec<&ToolCard> = state
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Tool(card) if card.call_id == "call-1" => Some(card),
                _ => None,
            })
            .collect();
        assert_eq!(cards.len(), 1, "同一 call_id 只应有一张卡片");
        assert!(
            !state.streaming_tool("call-1").unwrap().streaming,
            "批次执行后不再是流式态"
        );

        // 结果回填后卡片进入终态（不会一直是「调用中」）。
        state.finish_tool_run(
            &call,
            &omnicrawl_core::ToolResult {
                ok: true,
                output: "文件内容：42".to_string(),
                full_output: String::new(),
                error_code: None,
                retryable: false,
            },
            now,
        );
        let card = match state
            .records
            .iter()
            .find(|record| matches!(record, Record::Tool(_)))
        {
            Some(Record::Tool(card)) => card,
            other => panic!("应当有工具卡：{other:?}"),
        };
        assert_eq!(card.status, ToolStatus::Ok, "完成后状态必须是终态");
    }

    #[test]
    fn turn_end_closes_cards_still_marked_running() {
        // 回合结束仍停在「调用中」的卡片必须收口（用户报「工具调用一直不结束」）。
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        let now = Instant::now();
        state.apply(
            &omnicrawl_ipc::HostEvent::ToolCallStarted(ToolCallStartedPayload {
                call_id: "call-1".to_string(),
                tool: "bash".to_string(),
            }),
            now,
        );
        state.apply(
            &omnicrawl_ipc::HostEvent::TurnFinished(omnicrawl_ipc::bridge::TurnFinishedPayload {
                turn_id: "t1".to_string(),
                final_text: String::new(),
                reasoning: String::new(),
                model_turns: 1,
                tool_calls: 1,
                paused: false,
                post_compaction_context_tokens: None,
            }),
            now,
        );
        let card = match state
            .records
            .iter()
            .find(|record| matches!(record, Record::Tool(_)))
        {
            Some(Record::Tool(card)) => card,
            other => panic!("应当有工具卡：{other:?}"),
        };
        assert_eq!(card.status, ToolStatus::Failed, "回合结束不能再停在调用中");
        assert_eq!(card.body, "工具调用在回合结束前未收到结果。");
    }

    #[test]
    fn batch_waits_for_every_call_before_observations() {
        // 并发工具调用：整批**全部**回填后才打包成观察交给下一轮模型请求。
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        let calls: Vec<omnicrawl_core::ToolCall> = ["call-1", "call-2"]
            .iter()
            .map(|id| omnicrawl_core::ToolCall {
                name: "read_file".to_string(),
                arguments: json!({"path": "a.py"})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                id: (*id).to_string(),
                function_name: "read_file".to_string(),
            })
            .collect();
        let _ = state.start_batch(omnicrawl_ipc::Id::Number(1), calls.clone());
        let result = omnicrawl_core::ToolResult {
            ok: true,
            output: "文件内容：42".to_string(),
            full_output: String::new(),
            error_code: None,
            retryable: false,
        };
        assert!(
            !state.record_tool_result(0, result.clone(), None),
            "只回填一条时整批未就绪"
        );
        assert!(
            state.take_observations(false).is_none(),
            "未整批回填时不能打包观察"
        );
        assert!(
            state.record_tool_result(1, result, None),
            "两条都回填后整批就绪"
        );
        let observations = state
            .take_observations(false)
            .expect("整批就绪后应当能取观察");
        assert_eq!(observations.len(), 2, "观察按模型调用顺序整批产出");
        let _ = &calls;
    }

    /// 半截 JSON：字符串与对象都没闭合（模型流中断在这一刻的样子）。
    const HALF_JSON: &str = r#"{"path": "a.py", "content": "第一\n第二"#;

    // ---- 三块刷新（会话 / 输入框 / 底部） ------------------------------------------

    fn three_block_state() -> AppState {
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
        state
    }

    /// 只读操作（取行、取窗口、算滚动条）不能把任何一块置脏。
    ///
    /// 事件循环就是靠「三块都没变」来跳过整帧绘制；空转刷新一旦置脏，
    /// 2000 行的会话又会回到每帧重画。
    #[test]
    fn idle_reads_never_mark_any_block_dirty() {
        let state = three_block_state();
        let before = state.refresh_versions();
        for _ in 0..10 {
            let _ = crate::ui::conversation::display_lines(&state, 80);
            let _ = crate::ui::conversation::visible_window(&state, 80, 20, 0);
            let _ = &state.hud_text;
        }
        assert_eq!(state.refresh_versions(), before, "只读跟踪不得置脏");
    }

    /// 三块各管各的：改会话不会带脏底部，底部遥测刷新不会把会话整块失效。
    #[test]
    fn the_three_blocks_are_versioned_independently() {
        let mut state = three_block_state();
        let _ = crate::ui::conversation::display_lines(&state, 80);
        let base = state.refresh_versions();
        let rebuilds = state.conversation_cache().borrow().rebuilds;

        // 底部遥测刷新：只有底部版本动，会话的显示行缓存连一行都不重算。
        state.touch_bottom();
        let after_bottom = state.refresh_versions();
        assert_eq!(after_bottom.bottom, base.bottom + 1);
        assert_eq!(after_bottom.conversation, base.conversation);
        assert_eq!(after_bottom.composer, base.composer);

        // 会话区滚动：只换窗口，不是内容变化。
        state.scroll_by(-4);
        let after_scroll = state.refresh_versions();
        assert_eq!(after_scroll.conversation, after_bottom.conversation + 1);
        assert_eq!(after_scroll.bottom, after_bottom.bottom);
        let _ = crate::ui::conversation::display_lines(&state, 80);
        assert_eq!(
            state.conversation_cache().borrow().rebuilds,
            rebuilds,
            "滚动不得触发显示行重算"
        );

        // 拖选同理：只加高亮。
        state.begin_selection(1, 0);
        state.extend_selection(2, 3);
        state.clear_selection();
        let after_selection = state.refresh_versions();
        assert_eq!(after_selection.conversation, after_scroll.conversation + 3);
        assert_eq!(after_selection.composer, after_scroll.composer);

        // 新记录：会话与输入框都变（输入框上是排队/状态信息），底部不变。
        state.notice("提示".to_string());
        let after_notice = state.refresh_versions();
        assert_eq!(after_notice.conversation, after_selection.conversation + 1);
        assert_eq!(after_notice.bottom, after_selection.bottom);
    }

    /// 读者滚上去看历史时，尾部新增的行要把偏移一起推高，画面上的同一行才留在原处。
    ///
    /// 用户报的场景：模型正在输出时往上翻历史，正文每长几行画面就被顶下去一截，
    /// 只能一路往上补滑。贴底（偏移 0）时不能补，否则就看不到最新输出了。
    #[test]
    fn reading_history_holds_the_line_when_the_tail_grows() {
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        state.scroll_by(-8);
        assert_eq!(state.scroll_from_bottom, 8);

        // 尾部新增 3 行：偏移跟着 +3，可见窗口原地不动。
        state.hold_reading_position(3, 200, 20);
        assert_eq!(state.scroll_from_bottom, 11, "尾部增长要把偏移一起推高");

        // 贴底时不补：继续跟随最新输出。
        state.scroll_to_bottom();
        state.hold_reading_position(3, 200, 20);
        assert_eq!(state.scroll_from_bottom, 0, "贴底时不该被钉在历史里");

        // 没有新增行就什么也不做。
        state.scroll_by(-8);
        state.hold_reading_position(0, 200, 20);
        assert_eq!(state.scroll_from_bottom, 8);

        // 上界对齐「贴到最顶」：超出部分会让之后的向下滚动先空走几格。
        state.hold_reading_position(500, 200, 20);
        assert_eq!(
            state.scroll_from_bottom, 180,
            "最多推到最顶（总行数 − 可见高），不能留下用不到的偏移"
        );
    }

    /// 空闲时 `tick_activity` 什么也不做；回合在跑时它维持 spinner 与活动耗时。
    #[test]
    fn activity_tick_only_runs_while_a_turn_is_in_flight() {
        let mut state = AppState::new(
            "proj".to_string(),
            "model".to_string(),
            ApprovalMode::Manual,
        );
        // 空闲：一条版本都不动。
        let idle = state.refresh_versions();
        state.tick_activity();
        assert_eq!(state.refresh_versions(), idle, "空闲时不该有活动刷新");

        // 回合在跑：状态行 spinner 与运行中卡片耗时都要重画。
        state.begin_turn("t1".to_string(), "问题".to_string(), Vec::new(), Vec::new());
        let running = state.refresh_versions();
        state.tick_activity();
        let ticked = state.refresh_versions();
        assert_eq!(
            ticked.composer,
            running.composer + 1,
            "spinner 在输入框上边框"
        );
        assert_eq!(
            ticked.conversation, running.conversation,
            "没有运行中的卡片就不动会话"
        );

        // 有一张运行中的卡片：它的耗时按帧重算。
        let mut state = three_block_state();
        let _ = crate::ui::conversation::display_lines(&state, 80);
        let rebuilds = state.conversation_cache().borrow().rebuilds;
        let call = omnicrawl_core::ToolCall {
            name: "bash".to_string(),
            arguments: serde_json::json!({"command": "pytest -q"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            id: "c1".to_string(),
            function_name: "bash".to_string(),
        };
        state.begin_tool_run(&call, Instant::now());
        state.tick_activity();
        let _ = crate::ui::conversation::display_lines(&state, 80);
        assert!(
            state.conversation_cache().borrow().rebuilds > rebuilds,
            "运行中卡片的耗时应当被重新算过"
        );
    }
}

/// 输入框的撤回 / 复原（`Ctrl+Z` / `Ctrl+Y`）：文本与三类块表同一份快照。
#[cfg(test)]
mod undo_tests {
    use super::*;

    fn png() -> Vec<u8> {
        vec![0x89, b'P', b'N', b'G', 1, 2, 3]
    }

    #[test]
    fn a_run_of_typing_is_taken_back_in_one_step() {
        let mut composer = Composer::default();
        for ch in "你好世界".chars() {
            composer.insert(&ch.to_string());
        }
        assert_eq!(composer.text(), "你好世界");
        assert!(composer.undo());
        assert_eq!(composer.text(), "", "一段连打合成一组，撤回一次退掉整段");
        assert!(!composer.undo(), "没有更多可撤回的内容");
    }

    #[test]
    fn redo_puts_the_run_back() {
        let mut composer = Composer::default();
        composer.insert("abc");
        composer.undo();
        assert!(composer.redo());
        assert_eq!(composer.text(), "abc");
        assert!(!composer.redo(), "复原栈见底后不再有动作");
    }

    #[test]
    fn a_new_edit_drops_the_redo_branch() {
        let mut composer = Composer::default();
        composer.insert("abc");
        composer.undo();
        composer.insert("xyz");
        assert!(!composer.redo(), "改了东西之后先前那条分支已经不存在");
        assert_eq!(composer.text(), "xyz");
    }

    #[test]
    fn deletion_is_its_own_group_and_paste_is_another() {
        let mut composer = Composer::default();
        composer.insert("正文");
        composer.insert_paste("第一行\n第二行\n第三行\n第四行\n第五行\n第六行");
        assert_eq!(composer.text(), "正文[粘贴 #1 +6 行]");
        composer.backspace();
        assert_eq!(composer.text(), "正文", "退格整块删掉粘贴块");
        assert_eq!(composer.image_count(), 0);

        // 撤回一次回到块还在的状态。
        assert!(composer.undo());
        assert_eq!(composer.text(), "正文[粘贴 #1 +6 行]");
        // 再撤一次退掉粘贴本身。
        assert!(composer.undo());
        assert_eq!(composer.text(), "正文");
    }

    #[test]
    fn undo_brings_back_the_image_attachment_not_just_the_placeholder() {
        let mut composer = Composer::default();
        composer.insert_image("image/png", png());
        assert_eq!(composer.image_count(), 1);
        composer.backspace();
        assert_eq!(composer.image_count(), 0, "占位符没了附件也丢");
        assert!(composer.undo());
        assert_eq!(composer.text(), "[ #1 Image ]");
        assert_eq!(
            composer.image_count(),
            1,
            "撤回要连同附件一起回来，否则占位符是空的"
        );
        assert_eq!(composer.take_images().len(), 1);
    }

    #[test]
    fn undo_brings_back_documents_and_keeps_numbering_consistent() {
        let mut composer = Composer::default();
        composer.insert_document("C:/a/报告.pdf");
        composer.backspace();
        assert_eq!(composer.document_count(), 0);
        assert!(composer.undo());
        assert_eq!(composer.document_count(), 1);
        // 接着粘贴下一份：序号接在撤回前的位置上，不会出现两块同号。
        composer.insert_document("C:/a/名单.docx");
        assert_eq!(composer.text(), "[ #1 .pdf ][ #2 .docx ]");
    }

    #[test]
    fn clearing_an_empty_composer_does_not_use_up_an_undo_step() {
        let mut composer = Composer::default();
        composer.insert("abc");
        composer.clear();
        assert_eq!(composer.text(), "");
        composer.clear();
        // 空清空是空操作：栈顶不变，撤回一步就回到 "abc"。
        assert!(composer.undo());
        assert_eq!(composer.text(), "abc");
    }

    #[test]
    fn submitting_clears_the_undo_history() {
        let mut composer = Composer::default();
        composer.insert("发出去的话");
        assert_eq!(composer.take(), "发出去的话");
        assert!(
            !composer.undo(),
            "内容已经发出去了，撤回它只会在回车时重发一遍"
        );
    }
}

#[cfg(test)]
mod interrupt_and_stop_tests {
    use super::super::*;
    use serde_json::Map;
    use std::time::Instant;

    fn call(id: &str, name: &str) -> omnicrawl_core::ToolCall {
        omnicrawl_core::ToolCall {
            name: name.to_string(),
            arguments: Map::new(),
            id: id.to_string(),
            function_name: name.to_string(),
        }
    }

    fn running_state() -> AppState {
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_turn(
            "t1".to_string(),
            "旧任务".to_string(),
            Vec::new(),
            Vec::new(),
        );
        state
    }

    #[test]
    fn foreground_interrupt_keeps_the_original_message_and_offers_continue() {
        let mut state = running_state();
        assert!(!state.can_continue_turn());
        state.interrupt_turn();
        assert!(!state.turn.is_running());
        assert_eq!(state.turn_outcome, Some(TurnOutcome::Failed));
        assert_eq!(state.records.len(), 2);
        match &state.records[1] {
            Record::Failure { message, retryable } => {
                assert_eq!(message, "已取消当前回合。");
                assert!(!retryable, "取消不是失败重试，不能挂 [ 重试 ]");
            }
            other => panic!("取消提示应为失败记录，实际 {other:?}"),
        }
        assert_eq!(state.continue_turn_state(), ContinueTurnState::Ready);
        assert!(state.records.iter().all(
            |record| !matches!(record, Record::Failure { retryable: true, .. })
        ));
        assert_eq!(state.status.as_deref(), Some(TURN_INTERRUPTED_STATUS));
    }

    #[test]
    fn background_interrupt_never_offers_continue() {
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_background_turn("background-0".to_string());
        // 模拟 kernel.rs 取消路径先取走 background_turn 再调用 interrupt_turn。
        let _ = std::mem::take(&mut state.background_turn);
        state.interrupt_turn();
        assert_eq!(state.continue_turn_state(), ContinueTurnState::Unavailable);
        assert!(!state.can_continue_turn());
        assert_eq!(state.status, None);
    }

    #[test]
    fn new_turn_failure_and_replay_all_invalidate_the_continue_entry() {
        let mut state = running_state();
        state.interrupt_turn();
        state.begin_retry_turn("t2".to_string());
        assert_eq!(state.continue_turn_state(), ContinueTurnState::Unavailable);

        let mut state = running_state();
        state.interrupt_turn();
        state.fail_turn("更新失败".to_string());
        assert_eq!(state.continue_turn_state(), ContinueTurnState::Unavailable);

        let mut state = running_state();
        state.interrupt_turn();
        state.replay_history(&[]);
        assert_eq!(state.continue_turn_state(), ContinueTurnState::Unavailable);
        assert_eq!(state.status, None);

        let mut state = running_state();
        state.interrupt_turn();
        state.clear_conversation();
        assert_eq!(state.continue_turn_state(), ContinueTurnState::Unavailable);
    }

    #[test]
    fn queued_continue_cannot_be_triggered_twice_and_is_consumed_once() {
        let mut state = running_state();
        state.interrupt_turn();
        assert!(state.queue_continue_turn());
        assert_eq!(state.continue_turn_state(), ContinueTurnState::Queued);
        assert!(state.has_queued_continue());
        assert!(!state.can_continue_turn());
        assert!(!state.queue_continue_turn(), "排队后不能再次排队");
        assert!(!state.begin_continue_turn(), "排队后不能直接重复触发");
        assert!(state.take_queued_continue());
        assert_eq!(state.continue_turn_state(), ContinueTurnState::Unavailable);
        assert!(!state.take_queued_continue(), "只能消费一次");
    }

    #[test]
    fn continue_button_targets_only_the_latest_cancel_slot() {
        let mut state = running_state();
        state.interrupt_turn();
        let first_slot = state.last_failure_slot().unwrap();
        assert_eq!(
            state.continue_button_state(first_slot),
            ContinueTurnState::Ready
        );
        assert_eq!(
            state.continue_button_state(first_slot + 1),
            ContinueTurnState::Unavailable
        );

        // 新的前台取消取代旧的：只有最近一次能继续。
        state.begin_retry_turn("t2".to_string());
        state.interrupt_turn();
        let second_slot = state.last_failure_slot().unwrap();
        assert_eq!(
            state.continue_button_state(first_slot),
            ContinueTurnState::Unavailable
        );
        assert_eq!(
            state.continue_button_state(second_slot),
            ContinueTurnState::Ready
        );
    }

    #[test]
    fn stoppable_tools_track_execution_order_and_cleanup() {
        let mut state = running_state();
        let c1 = call("c1", "bash");
        let c2 = call("c2", "read");
        state.begin_tool_run(&c1, Instant::now());
        state.begin_tool_run(&c2, Instant::now());
        assert!(state.has_stoppable_tools());
        assert_eq!(state.stoppable_tool_ids(), &["c1".to_string(), "c2".to_string()]);
        assert_eq!(state.first_stoppable_tool(), Some("c1"));
        assert!(state.is_tool_stoppable("c1"));
        assert!(state.is_tool_stoppable("c2"));
        assert!(!state.is_tool_stoppable("nope"));

        let result = omnicrawl_core::ToolResult {
            ok: true,
            output: "ok".to_string(),
            full_output: String::new(),
            error_code: None,
            retryable: false,
        };
        state.finish_tool_run(&c1, &result, Instant::now());
        assert!(!state.is_tool_stoppable("c1"));
        assert_eq!(state.first_stoppable_tool(), Some("c2"));

        state.cancel_batch();
        assert!(!state.has_stoppable_tools());
        assert!(!state.is_tool_stoppable("c2"));
    }

    #[test]
    fn streaming_cards_background_and_quiet_batches_are_not_stoppable() {
        // 只有流式参数卡（尚未进入执行层）时不可停止。
        let mut state = running_state();
        state.apply(
            &omnicrawl_ipc::HostEvent::ToolCallStarted(omnicrawl_ipc::bridge::ToolCallStartedPayload {
                call_id: "stream".to_string(),
                tool: "bash".to_string(),
            }),
            Instant::now(),
        );
        assert!(!state.has_stoppable_tools());
        assert!(!state.is_tool_stoppable("stream"));

        // 后台回合的工具不进可停止名单。
        let mut state = AppState::new("prj".to_string(), "m".to_string(), ApprovalMode::Manual);
        state.begin_background_turn("background-0".to_string());
        state.begin_tool_run(&call("bg", "bash"), Instant::now());
        assert!(!state.has_stoppable_tools());

        // 子代理静默批次也不挂主会话的停止入口。
        let mut state = running_state();
        let _ = state.start_subagent_batch(
            Id::Number(1),
            vec![call("sub1", "bash"), call("sub2", "read")],
        );
        for call in [call("sub1", "bash"), call("sub2", "read")] {
            state.begin_tool_run(&call, Instant::now());
        }
        assert!(!state.has_stoppable_tools());
    }

    #[test]
    fn explicit_wiring_updates_and_timeout_clear_stoppable_flags() {
        let mut state = running_state();
        state.set_tool_stoppable("late", true);
        assert!(state.is_tool_stoppable("late"));
        state.set_tool_stoppable("late", false);
        assert!(!state.is_tool_stoppable("late"));
        // 空 id 不能参与按 call_id 停止。
        state.set_tool_stoppable("", true);
        assert!(!state.has_stoppable_tools());

        let mut state = AppState::new(
            "prj".to_string(),
            "m".to_string(),
            ApprovalMode::Auto,
        );
        state.begin_turn(
            "t1".to_string(),
            "旧任务".to_string(),
            Vec::new(),
            Vec::new(),
        );
        let c1 = call("c1", "bash");
        let step = state.start_batch(Id::Number(2), vec![c1.clone()]);
        assert!(matches!(step, host::BatchStep::Execute(_)));
        // 只给真正进入执行的 c1 挂上停止标志，然后模拟超时收口。
        state.begin_tool_run(&c1, Instant::now());
        assert!(state.is_tool_stoppable("c1"));
        assert!(state.fill_tool_timeout(600));
        assert!(!state.has_stoppable_tools());
    }

    #[test]
    fn idle_context_progress_animates_until_full() {
        let frame = Duration::from_millis(crate::ui::hud::PROGRESS_FRAME_MS);
        let mut state = AppState::new("demo".into(), "test-model".into(), ApprovalMode::Manual);
        state.telemetry.context_window = Some(128_000);
        let start = state.hud_progress_epoch;
        assert!(state.next_animation_frame(start).unwrap() <= frame);
        let before = state.refresh_versions().bottom;
        let later = start + frame * 3;
        assert!(state.tick_hud_progress(later));
        assert_ne!(state.refresh_versions().bottom, before);
        assert!(!state.tick_hud_progress(later));
        let before = state.refresh_versions().bottom;
        for limit in [None, Some(0), Some(100), Some(99)] {
            state.telemetry.context_window = limit;
            state.telemetry.input_tokens = 100;
            assert!(!state.tick_hud_progress(later + frame));
            assert_eq!(state.refresh_versions().bottom, before);
        }
    }
}
