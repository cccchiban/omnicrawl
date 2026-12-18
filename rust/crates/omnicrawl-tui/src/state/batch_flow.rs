//! 由 `state.rs` 按职责拆出，语义未变。

use super::*;

impl AppState {
        /// 待决审批对应的调用（工具名 + 当前参数）；没有待决审批时 `None`。
        ///
        /// 拒绝时的 MCP 审计要用它，而且要用批次里的**当前**参数——审计应与用户看到的、
        /// 执行层拿到的版本一致。
        pub fn pending_approval_call(&self) -> Option<omnicrawl_core::ToolCall> {
            let batch = self.batch.as_ref()?;
            if !matches!(batch.waiting(), Some(host::Waiting::Approval(_))) {
                return None;
            }
            batch.current().map(|(_, call)| call.clone())
        }

        /// 待决批次的请求 id：界面把决定回给内核时要用它配对。
        pub fn batch_request_id(&self) -> Option<Id> {
            self.batch.as_ref().map(|batch| batch.request_id().clone())
        }

        /// 开始处理一个工具批次，推进到等待点、执行点或整批结束。
        pub fn start_batch(
            &mut self,
            request_id: Id,
            calls: Vec<omnicrawl_core::ToolCall>,
        ) -> host::BatchStep {
            self.start_batch_quiet(request_id, calls, false)
        }

        /// 开始一个子代理批次的工具批次：照旧执行并回填结果，但不在主会话里挂工具卡
        /// （子代理的过程由它自己的窗口渲染）。
        pub fn start_subagent_batch(
            &mut self,
            request_id: Id,
            calls: Vec<omnicrawl_core::ToolCall>,
        ) -> host::BatchStep {
            self.start_batch_quiet(request_id, calls, true)
        }

        pub(super) fn start_batch_quiet(
            &mut self,
            request_id: Id,
            calls: Vec<omnicrawl_core::ToolCall>,
            quiet: bool,
        ) -> host::BatchStep {
            let mut batch = host::PendingBatch::new(request_id, calls);
            let step = {
                let mut ctx = self.context();
                batch.advance(&mut ctx)
            };
            self.batch = Some(batch);
            self.batch_quiet = quiet;
            // 新批次开始：上一批的残留（正常收尾不会留下）一并清掉。
            self.clear_stoppable_tools();
            // 待决面板与任务清单都在输入块里。
            self.touch_composer();
            step
        }

        pub fn select_question(&mut self, delta: isize) {
            if let Some(batch) = self.batch.as_mut() {
                batch.select_question(delta);
            }
            self.touch_composer();
        }

        /// 上下键移动待决审批的选择：三行选项（确认执行 / 不再过问 / 取消）。
        pub fn select_approval(&mut self, delta: isize) {
            if let Some(batch) = self.batch.as_mut() {
                batch.select_approval(delta);
            }
            self.touch_composer();
        }

        /// 回答待决提问；返回下一步（派发执行或整批结束）。
        pub fn answer_question(&mut self, answer: String) -> Option<host::BatchStep> {
            let mut batch = self.batch.take()?;
            let step = {
                let mut ctx = self.context();
                batch.answer(answer, &mut ctx)
            };
            let step = step?;
            self.batch = Some(batch);
            // 待决面板与任务清单都在输入块里。
            self.touch_composer();
            Some(step)
        }

        /// 审批待决工具调用；返回下一步（派发执行或整批结束）。
        ///
        /// `remember` 为真时把当前工具记进本会话的「不再过问」名单：本批剩余的同名调用
        /// 与后续批次都不再弹面板。名单先记再推进，因为 `decide` 会一口气推进到下一个
        /// 等待点——里面可能已经排着同名调用。
        pub fn decide_approval(
            &mut self,
            approved: bool,
            remember: bool,
        ) -> Option<host::BatchStep> {
            if approved && remember {
                if let Some(call) = self.pending_approval_call() {
                    self.skip_approval.insert(call.name);
                }
            }
            let mut batch = self.batch.take()?;
            let step = {
                let mut ctx = self.context();
                batch.decide(approved, &mut ctx)
            };
            let step = step?;
            self.batch = Some(batch);
            self.touch_composer();
            Some(step)
        }

        /// 本会话已「不再过问」的工具名（供界面提示与测试断言）。
        pub fn skip_approval_tools(&self) -> &host::SkipApprovalSet {
            &self.skip_approval
        }

        /// 换会话：把「不再过问」的授权一并作废。
        ///
        /// 授权说的是「这个会话里这类工具」，换一份会话就是另一件事。
        pub fn clear_skip_approval(&mut self) {
            self.skip_approval.clear();
        }

        /// 执行层回填一个调用的结果；返回是否整批就绪。
        pub fn record_tool_result(
            &mut self,
            index: usize,
            result: omnicrawl_core::ToolResult,
            vision: Option<host::VisionPayload>,
        ) -> bool {
            // 超时/用户中断已经回填的槽位不接受迟到回执，避免覆盖已给模型的结果。
            if self
                .batch
                .as_ref()
                .is_some_and(|batch| batch.has_result(index))
            {
                return self.batch.as_ref().is_some_and(|batch| batch.is_ready());
            }
            // 图片预览与「模型是否在看图」无关：附件到了就先交给后台解码，随后出示缩略图。
            if let Some(vision) = vision.as_ref() {
                let call_id = self
                    .batch
                    .as_ref()
                    .and_then(|batch| batch.calls().get(index))
                    .map(|call| call.id.clone())
                    .unwrap_or_default();
                self.register_tool_images(&call_id, &vision.images);
            }
            let ready = match self.batch.as_mut() {
                Some(batch) => batch.record_result(index, result, vision),
                None => false,
            };
            // 该调用已有结果，不再可停止（按批次下标取 call_id）。
            if let Some(call_id) = self
                .batch
                .as_ref()
                .and_then(|batch| batch.calls().get(index))
                .map(|call| call.id.clone())
            {
                self.set_tool_stoppable(&call_id, false);
            }
            // 待决面板的进度（还差几个工具）画在输入块里。
            self.touch_composer();
            ready
        }

        /// 当前批次里指定下标是否已有结果（含超时/中断回填）。
        pub fn batch_has_result(&self, index: usize) -> bool {
            self.batch
                .as_ref()
                .is_some_and(|batch| batch.has_result(index))
        }

        /// 当前批次是不是子代理静默批次（不挂主会话卡片与提示）。
        pub fn batch_is_quiet(&self) -> bool {
            self.batch_quiet
        }

        /// 整批就绪时取走观察并卸下批次；`attach_images` 决定是否把图片注入下一步请求。
        pub fn take_observations(&mut self, attach_images: bool) -> Option<Vec<AgentLoopObservation>> {
            if !self.batch.as_ref().is_some_and(|batch| batch.is_ready()) {
                return None;
            }
            let batch = self.batch.take()?;
            self.batch_quiet = false;
            self.clear_stoppable_tools();
            Some(batch.observations(attach_images))
        }

        /// 执行超时：把未回填的调用写成超时结果、把仍在运行的工具卡收口，并留一条提示；
        /// 返回是否整批就绪。
        pub fn fill_tool_timeout(&mut self, timeout_seconds: i64) -> bool {
            let Some(batch) = self.batch.as_mut() else {
                return false;
            };
            let timed_out = batch.fill_timeout(timeout_seconds);
            let ready = batch.is_ready();
            let mut filled = Vec::with_capacity(timed_out.len());
            for (index, call) in &timed_out {
                if let Some(Some(result)) = batch.results().get(*index) {
                    filled.push((call.clone(), result.clone()));
                }
            }
            let now = Instant::now();
            for (call, result) in &filled {
                self.update_tool(call, result, now);
                self.set_tool_stoppable(&call.id, false);
            }
            if !timed_out.is_empty() && !self.batch_quiet {
                self.records.push(Record::Notice(format!(
                    "工具执行超过 {timeout_seconds} 秒未完成，已按超时继续（后台结果会被丢弃）。"
                )));
            }
            ready
        }

        /// 执行超时（按单个调用计时）：只收口该下标，其他并行调用继续等待；
        /// 返回是否整批就绪。
        pub fn fill_tool_timeout_for(&mut self, index: usize, timeout_seconds: i64) -> bool {
            let Some(batch) = self.batch.as_mut() else {
                return false;
            };
            let Some(call) = batch.fill_timeout_for(index, timeout_seconds) else {
                return batch.is_ready();
            };
            let ready = batch.is_ready();
            let Some(result) = batch.results().get(index).and_then(Option::clone) else {
                return ready;
            };
            self.update_tool(&call, &result, Instant::now());
            self.set_tool_stoppable(&call.id, false);
            ready
        }

        /// 取消当前批次（`Esc`）：批次卸下，已在执行的工具由取消令牌回收。
        pub fn cancel_batch(&mut self) {
            self.batch = None;
            self.batch_quiet = false;
            self.clear_stoppable_tools();
            self.touch_composer();
        }

        /// 标记某个调用当前是否「正在执行且可停止」。
        ///
        /// 接线层在真正开始执行 / 结束时调用（内部也由 `begin_tool_run` / `finish_tool_run`
        /// 自动维护）；只在状态变化时刷新对应卡片，避免无谓重算。
        pub fn set_tool_stoppable(&mut self, call_id: &str, stoppable: bool) {
            if call_id.is_empty() {
                return;
            }
            let changed = if stoppable {
                if self.stoppable_tools.iter().any(|id| id == call_id) {
                    false
                } else {
                    self.stoppable_tools.push(call_id.to_string());
                    true
                }
            } else {
                let before = self.stoppable_tools.len();
                self.stoppable_tools.retain(|id| id != call_id);
                self.stoppable_tools.len() != before
            };
            if !changed {
                return;
            }
            if let Some(index) = self.tool_card_slot(call_id) {
                self.touch_record(index);
            }
        }

        /// 清空可停止工具名单（回合收尾、批次取消等）。
        pub fn clear_stoppable_tools(&mut self) {
            let ids = std::mem::take(&mut self.stoppable_tools);
            for call_id in ids {
                if let Some(index) = self.tool_card_slot(&call_id) {
                    self.touch_record(index);
                }
            }
        }

        /// 当前可停止的工具调用（按开始顺序，最早一个在最前）。
        pub fn stoppable_tool_ids(&self) -> &[String] {
            &self.stoppable_tools
        }

        /// 某个调用现在能不能被「[ 停止 ]」或 F8 打断。
        pub fn is_tool_stoppable(&self, call_id: &str) -> bool {
            !call_id.is_empty() && self.stoppable_tools.iter().any(|id| id == call_id)
        }

        /// 当前是否存在可停止的工具调用（渲染层据此显示 F8 提示、卡片据此挂按钮）。
        pub fn has_stoppable_tools(&self) -> bool {
            !self.stoppable_tools.is_empty()
        }

        /// 最早开始、当前仍可停止的调用 id（F8 默认目标）。
        pub fn first_stoppable_tool(&self) -> Option<&str> {
            self.stoppable_tools.first().map(String::as_str)
        }

        pub(super) fn close_running_cards(&mut self, message: &str) {
            let now = Instant::now();
            let pending: Vec<usize> = self
                .records
                .iter()
                .enumerate()
                .filter_map(|(index, record)| match record {
                    Record::Tool(card) if card.status == ToolStatus::Running => Some(index),
                    _ => None,
                })
                .collect();
            for index in pending {
                if let Some(Record::Tool(card)) = self.records.get_mut(index) {
                    card.status = ToolStatus::Failed;
                    card.elapsed = Some(now.saturating_duration_since(card.started));
                    if card.body.is_empty() {
                        card.body = message.to_string();
                    }
                }
                self.touch_record(index);
            }
            self.clear_stoppable_tools();
        }

        /// 批次里**已经有结果**、但卡片还停在「调用中」的调用收口；返回收口的数量。
        ///
        /// `update_todos` / `pause_work` / `ask_user` 由批次推进逻辑在宿主内直接写结果
        /// （`PendingBatch::advance` / `answer`），从不经过执行层，也就永远不会走到
        /// `finish_tool_run`——卡片于是停在「调用中」、计时一直涨。用户报的
        /// 「ask_user 提问结束后不显示结束、还在计时」就是这个成因。
        pub fn settle_internal_batch_calls(&mut self) -> usize {
            let Some(batch) = self.batch.as_ref() else {
                return 0;
            };
            let pairs: Vec<(omnicrawl_core::ToolCall, omnicrawl_core::ToolResult)> = batch
                .calls()
                .iter()
                .zip(batch.results())
                .filter_map(|(call, result)| result.clone().map(|result| (call.clone(), result)))
                .collect();
            let now = Instant::now();
            let mut settled = 0;
            for (call, result) in pairs {
                // 空 id 不能参与匹配（`tool_card_mut` 对空 id 的语义是「最近一张运行中的卡」）。
                if call.id.is_empty() {
                    continue;
                }
                let pending = match self.tool_card(&call.id) {
                    Some(card) => card.status == ToolStatus::Running,
                    // 卡片不存在也补一张：这些调用在 Python 侧本来就有工具卡。
                    None => true,
                };
                if !pending {
                    continue;
                }
                self.begin_tool_run(&call, now);
                self.finish_tool_run(&call, &result, now);
                settled += 1;
            }
            settled
        }

        pub fn begin_tool_run(&mut self, call: &omnicrawl_core::ToolCall, now: Instant) {
            // 后台回合的一切工具过程都不进主会话；`notify_user` 即使在前台也没有卡片。
            if self.background_turn || call.name == omnicrawl_host::wake::NOTIFY_USER_TOOL {
                return;
            }
            // 只有主会话里真正进入执行阶段的调用才可停止：流式参数卡、审批等待中的
            // 调用都不算，子代理批次（`batch_quiet`）也不挂到主会话的停止入口上。
            if !self.batch_quiet && !call.id.is_empty() {
                self.set_tool_stoppable(&call.id, true);
            }
            // 流式阶段（`turn.tool_call_started`）可能已经为这次调用立过卡片：
            // 同一 `call_id` 只保留**一张**卡片并就地置为执行中。否则会留下两张卡，
            // 而流式那张永远停在「调用中」——看起来就像工具调用一直不结束，
            // 也像「上一个工具还没完就开始跑下一轮」。
            if let Some(entry) = self.streaming_tools.get_mut(&call.id) {
                // 批次真正开始执行：参数以卡片上的真实载荷为准，不再用半截 JSON 预览。
                entry.streaming = false;
            }
            let arguments = serde_json::Value::Object(call.arguments.clone());
            let summary = host::summarize_arguments(&call.arguments);
            if !call.id.is_empty() {
                if let Some(card) = self.tool_card_mut(&call.id) {
                    card.name = call.name.clone();
                    card.summary = summary;
                    card.arguments = arguments;
                    card.status = ToolStatus::Running;
                    card.elapsed = None;
                    // 计时从**执行层**起算，不是从流式阶段起算：那张卡片在模型刚开始
                    // 吐参数时就立好了，若不重置，卡片上的耗时会把「模型生成参数 +
                    // 审批等待」也算进去（一次 read 因此显示 16 秒）。
                    card.started = now;
                    return;
                }
            }
            // 子代理批次：执行照旧，但卡片不属于主代理的会话区。
            if self.batch_quiet {
                return;
            }
            self.records.push(Record::Tool(ToolCard {
                call_id: call.id.clone(),
                name: call.name.clone(),
                summary,
                arguments,
                status: ToolStatus::Running,
                elapsed: None,
                started: now,
                body: String::new(),
            }));
        }

        /// 执行阶段结束：更新对应工具卡的状态、耗时与正文。
        pub fn finish_tool_run(
            &mut self,
            call: &omnicrawl_core::ToolCall,
            result: &omnicrawl_core::ToolResult,
            now: Instant,
        ) {
            self.set_tool_stoppable(&call.id, false);
            self.update_tool(call, result, now);
        }

        pub(super) fn context(&mut self) -> BatchContext<'_> {
            BatchContext {
                approval: self.approval,
                todos: &mut self.todos,
                paused: &mut self.paused,
                // TUI 侧没有宿主工具事实表可给：删除意图识别按无事实处理。
                tools: None,
                skip_approval: Some(&self.skip_approval),
                background: self.background_turn,
            }
        }

        pub(super) fn append_streamed(&mut self, text: &str, reasoning: bool) {
            // 空增量什么也不改：它既不会让已有正文变长，也不该凭空立一条空记录。
            // 早期版本的思考段就是这么来的——渠道在思考开始/结束时送来一片空串，会话区
            // 因此多出一条 `Record::Reasoning("")`，画出来是一块空暗带 + 一行「⋯ 思考」。
            if text.is_empty() {
                return;
            }
            let target = |record: &Record| match record {
                Record::Reasoning(_) => reasoning,
                Record::Assistant(_) => !reasoning,
                _ => false,
            };
            // 记录尾部可能压着一条会话区提示（`turn.notice`）：它插在正文中间只是中间多一行说明，
            // 但正文合并必须跳过它，否则一段回复会被拆成两条记录、中间硬生生断开。
            let target_index = self
                .records
                .iter()
                .rposition(|record| !matches!(record, Record::Notice(_)));
            if matches!(target_index.and_then(|index| self.records.get(index)), Some(record) if target(record))
            {
                let index = target_index.expect("目标记录存在");
                if let Some(record) = self.records.get_mut(index) {
                    match record {
                        Record::Reasoning(body) | Record::Assistant(body) => body.push_str(text),
                        _ => unreachable!("target 只匹配思考与正文记录"),
                    }
                }
                // 思考段逐帧显现：只按本次增量的字符数推进目标，不对整段重数。
                if reasoning {
                    let length = text.chars().count();
                    let reveal = self.reasoning_reveal.get_mut();
                    if reveal.index != Some(index) {
                        reveal.start(index, length);
                    } else {
                        reveal.extend(index, length);
                    }
                }
                // 正文逐片追加：只重算这一条记录（分块增量缓存的关键路径）。
                self.touch_record(index);
            } else {
                let body = text.to_string();
                self.records.push(if reasoning {
                    Record::Reasoning(body)
                } else {
                    Record::Assistant(body)
                });
                if reasoning {
                    let index = self.records.len() - 1;
                    let length = text.chars().count();
                    self.reasoning_reveal.get_mut().start(index, length);
                }
                self.touch_appended();
            }
        }

}
