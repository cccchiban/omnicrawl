//! 由 `state.rs` 按职责拆出，语义未变。

use super::*;

impl AppState {
        /// 压缩后刷新遥测：上下文占用与 ↑ 换成压缩后的真实大小，↓/† 清零。
        ///
        /// 压缩发生在回合收尾之后，此后不会再发模型请求，`turn.token_usage` 会一直停在压缩前那次
        /// 的用量上；不在这里改写，底部遥测就会显示一个已经被替换掉的旧上下文大小。
        ///
        /// ↓（本次输出）与 †（缓存命中输入）属于**那一次已经过去的请求**，压缩后不再成立，因此清零
        /// 而不是保留；缓存率由 ↑/† 现算，清零后自然回到 `CH0%`。速率是会话累计均值，与上下文大小无关，不动。
        ///
        /// 底部文本由 `refresh_hud` 每帧按最新遥测重建，这里只改数值即可在下一帧显示。
        pub fn refresh_after_compaction(&mut self, context_tokens: i64) {
            self.telemetry.input_tokens = context_tokens.max(0) as u64;
            self.telemetry.output_tokens = 0;
            self.telemetry.cached_input_tokens = 0;
        }

        /// 打开 `/sessions` 的会话选择菜单（输入框上方）。
        pub fn open_sessions_menu(&mut self, items: Vec<SessionMenuItem>) {
            self.model_menu.close();
            self.sessions_menu.open(items);
            self.touch_composer();
        }

        /// 打开 `/model` 的模型选择菜单（输入框上方），默认定位当前模型项。
        pub fn open_model_menu(&mut self, items: Vec<ModelMenuItem>) {
            self.sessions_menu.close();
            self.model_menu.open(items);
            self.touch_composer();
        }

        /// 归并一条后台任务日志（工具卡形状）；不改动回合状态。
        ///
        /// 与 Python 的差异（Rust 侧刻意）：Python 把每个 Monitor 批次当 `tool` 消息追加进
        /// 对话区，同一个任务每 0.5 秒就多一条卡片；这里按 `monitor_id` 归并到同一张卡片——
        /// 状态行原地替换为最新快照，事件行追加到正文尾部。因此一个后台任务在会话流里
        /// 始终只占一张卡。`call_id` 用 `monitor:<id>` 前缀既做归并键，也避免与真实工具
        /// 调用的 id 相撞（工具卡靠它做展开/收起）。
        ///
        /// `text` 是 `format_monitor_display_batch` 的输出：首行是状态行，其余是本次事件行。
        pub fn push_monitor_batch(&mut self, monitor_id: &str, status: &str, text: String) {
            let call_id = format!("monitor:{monitor_id}");
            let mut lines = text.lines();
            // 首行是任务状态行，其余是本次增量的事件行。
            let header = lines.next().unwrap_or_default().to_string();
            let events: Vec<String> = lines.map(str::to_string).collect();
            let status = monitor_status(status);
            if let Some(index) = self.tool_card_slot(&call_id) {
                if let Some(Record::Tool(card)) = self.records.get_mut(index) {
                    card.status = status;
                    // 状态行原地替换为最新快照，事件行接在尾部。
                    let mut body = header;
                    if let Some((_, rest)) = card.body.split_once('\n') {
                        if !rest.is_empty() {
                            body.push('\n');
                            body.push_str(rest);
                        }
                    }
                    if !events.is_empty() {
                        body.push('\n');
                        body.push_str(&events.join("\n"));
                    }
                    card.body = body;
                    // 终态后不再计时：卡片会一直留在会话流里，不能让耗时继续涨。
                    if status != ToolStatus::Running {
                        card.elapsed = Some(Instant::now().saturating_duration_since(card.started));
                    }
                }
                self.touch_record(index);
                return;
            }
            self.records.push(Record::Tool(ToolCard {
                call_id,
                name: "monitor".to_string(),
                summary: monitor_id.to_string(),
                // Monitor 批次不是模型发起的工具调用，没有参数可拼标题。
                arguments: serde_json::Value::Null,
                status,
                elapsed: None,
                started: Instant::now(),
                body: std::iter::once(header)
                    .chain(events)
                    .collect::<Vec<_>>()
                    .join("\n"),
            }));
            self.touch_appended();
        }

}
