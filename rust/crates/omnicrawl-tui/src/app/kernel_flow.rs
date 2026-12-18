//! 内核帧与工具批次编排：`handle_frame` 分发、批次步骤推进、审查闸与截止时间。
//!
//! 这一块决定「一条内核帧变成什么界面动作」，也决定一批工具怎么发出去、怎么收回来。
//! 与输入处理分开：改批次编排不该动键盘派发，反之亦然。

use super::*;

impl App {
    /// 是否把图片交给内核：原生视觉或 `[vision]` 代理任一可用即可（与 Python
    /// `route_image_result` 同义）。两者都没有时图片不会进请求——主模型看不懂图，
    /// 交出去只会白跑一趟 base64 过管道。
    pub(super) fn attach_vision_images(&self) -> bool {
        self.native_vision_enabled() || vision_proxy_configured(&ConfigEnvironment::from_process())
    }

    /// 当前生效的原生视觉开关（握手与图片注入共用同一份判定）。
    pub(super) fn native_vision_enabled(&self) -> bool {
        effective_native_vision(
            uses_external_channel(&self.options),
            self.options.native_vision,
            &self.llm,
        )
    }

    /// 下发给内核的原生视觉三态：`None` 表示用户没动过开关，由内核按模型能力回落。
    ///
    /// `--native-vision` 与外部渠道两条短路仍在宿主侧判定（它们描述的是命令行语义，
    /// 内核看不到），只有「未配置」这一种情况才把决定权交出去。
    pub(super) fn native_vision_override(&self) -> Option<bool> {
        if self.options.native_vision {
            return Some(true);
        }
        if uses_external_channel(&self.options) {
            return Some(false);
        }
        self.llm.native_vision
    }

    /// 回合落地后按 `[ui] session_release_seconds` 安排一次上下文换出。
    ///
    /// 关闭（0）时清掉排程：改配置后不需要重启也能生效。
    pub(super) fn schedule_session_release(&mut self) {
        if self.session_release_seconds == 0 {
            self.session_release_at = None;
            return;
        }
        self.session_released = false;
        self.session_release_at =
            Some(Instant::now() + Duration::from_secs(self.session_release_seconds));
    }

    pub(super) fn handle_frame(&mut self, frame: Frame) {
        if frame.is_notification() {
            if self.pending_turn_submit.is_some()
                && !self.state.turn.is_running()
                && frame.method() != Some(omnicrawl_ipc::method::SUBAGENT_EVENT)
            {
                return;
            }
            match HostEvent::from_frame(&frame) {
                Ok(event) => {
                    // 回合落地后按 FIFO 排空排队消息（对映 Python `_finish` 里的排空调用）。
                    let finished = matches!(event, HostEvent::TurnFinished(_));
                    // `state.apply` 会在 `TurnFinished` 里复位后台标记，先把“这是不是后台回合”留住。
                    let was_background = self.state.background_turn;
                    self.state.apply(&event, Instant::now());
                    if let HostEvent::SubagentEvent(payload) = &event {
                        self.observe_background_batch(&payload.name, &payload.payload);
                    }
                    if finished {
                        self.pending_turn_submit = None;
                        // `/skill:` 的上下文消息只覆盖本轮：落地后换回常规装配。
                        self.restore_skill_context();
                        if let HostEvent::TurnFinished(payload) = &event {
                            if !was_background {
                                self.speak_reply(&payload.final_text);
                            }
                        }
                        // 回合落地即开始计闲置：到点把内核里的历史缓冲换出（默认 30 分钟）。
                        self.schedule_session_release();
                        if was_background {
                            self.settle_background_turn();
                        } else {
                            self.drain_pending_inputs();
                            self.maybe_start_background_wake();
                        }
                    }
                }
                Err(error) => diagnostics::warn(format!("[tui] 未识别的内核通知：{error}")),
            }
            return;
        }
        let Some(id) = frame.id().cloned() else {
            diagnostics::warn("[tui] 内核发来没有 id 的帧，已忽略。");
            return;
        };
        match frame.method() {
            Some(method) if method == omnicrawl_ipc::method::TOOL_BATCH => {
                self.handle_tool_batch(id, &frame);
            }
            Some(method) if method == omnicrawl_ipc::method::MODEL_REPLY => {
                // 内核自带 provider runtime 发模型请求，宿主代答路径不再需要。
                let _ = self.kernel.respond_unsupported(&id, method);
            }
            Some(method) if method == omnicrawl_ipc::method::CONTEXT_PRUNE => {
                self.handle_context_prune(id, &frame);
            }
            Some(method) => {
                let _ = self.kernel.respond_unsupported(&id, method);
            }
            // 响应帧：宿主命令（`turn.undo`、`session.compact`）与 `session.settings`
            // 的结果要回填界面，其余（如 `turn.submit` 的确认）由通知驱动。
            None => {
                if self.sessions_request.as_ref() == Some(&id) {
                    // 会话管理页的列表：响应要回填面板，不能当无关帧丢掉。
                    self.sessions_request = None;
                    self.apply_sessions_response(&frame);
                } else if let Some(command) = self.pending_commands.remove(&id) {
                    let is_new_session = matches!(&command, KernelCommand::New { .. });
                    self.finish_kernel_command(command, &frame);
                    if is_new_session {
                        self.drain_pending_inputs();
                    }
                } else if self.pending_turn_submit.as_ref() == Some(&id) {
                    // `turn.submit` 的确认帧：成功不带错误，失败带回合终止原因。
                    self.pending_turn_submit = None;
                    let was_background = self.state.background_turn;
                    if let Some(error) = frame.error.as_ref() {
                        if was_background {
                            // 后台回合失败不进消息流（用户没发起它）：复位运行态后继续排队，
                            // 否则「重试」会把隐藏的触发文本当成用户提问重发。
                            self.state.abandon_background_turn();
                            self.state
                                .notice(format!("后台任务处理失败：{}", error.message));
                            self.settle_background_turn();
                        } else {
                            self.fail_submitted_turn(&error.message);
                            self.drain_pending_inputs();
                            self.maybe_start_background_wake();
                        }
                        self.restore_skill_context();
                    } else {
                        // 成功确认只表示内核接下了回合；真正的收尾等 `turn.finished`。
                        self.restore_skill_context();
                    }
                } else if self.prompt_request.as_ref() == Some(&id) {
                    self.prompt_request = None;
                    if let Some(error) = frame.error.as_ref() {
                        self.state.notice(format!(
                            "内核未接受提示词更新（{}），模式提示词只在本宿主生效。",
                            error.message
                        ));
                    }
                } else if let Some((pending, change)) = self.settings_request.clone() {
                    if pending == id {
                        self.settings_request = None;
                        self.apply_settings_response(&change, &frame);
                    }
                }
            }
        }
    }

    /// 服务内核的 `context.prune`：把「刚变老」的那批调用交决策模型裁决，回可以移除的调用 ID。
    ///
    /// 与 `omnicrawl-host::turn` 的 `run_context_prune` 同一口径：开关没开、没有可用渠道、
    /// 缺凭据、请求失败、响应不可解析都回**空列表**（等于「都留着」）——淘汰是 fail-open 的
    /// 省上下文手段，不值得让回合失败，也绝不能在裁决不可用时误删内容。
    ///
    /// 任务背景直接用内核随请求带来的 `task`（内核侧就是本轮提交的原文），宿主不必另存一份。
    ///
    /// 裁决是网络请求（`PRUNE_TIMEOUT_SECONDS` 20s），与审查同档：**不能放在 UI 线程上**，
    /// 否则每批工具后的这次送审都会冻住整个界面（动画停、按键无响应）。这里只解析请求，
    /// 真正的裁决交给 [`Self::spawn_prune_job`]，应答在 [`Self::drain_prune_results`] 里发。
    pub(super) fn handle_context_prune(&mut self, id: Id, frame: &Frame) {
        let request = match ContextPruneRequest::from_frame(frame) {
            Ok(request) => request,
            Err(error) => {
                let _ = self.kernel.respond_error(
                    &id,
                    error_code::INVALID_PARAMS,
                    &format!("context.prune 负载不符：{error}"),
                );
                return;
            }
        };
        let groups = request
            .groups
            .iter()
            .map(|group| {
                PruneCandidate::bounded(
                    group.call_id.clone(),
                    group.tool.clone(),
                    group.arguments.clone(),
                    group.ok,
                    group.output.clone(),
                )
            })
            .collect::<Vec<_>>();
        self.spawn_prune_job(id, request.task, groups);
    }

    /// 后台线程跑淘汰裁决，结果经 [`App::prune_results`] 回填。
    ///
    /// 与 [`Self::spawn_review_job`] 同一手法：一个请求一个线程，UI 线程不等它。
    /// 运行期缺失（开关关、无渠道）时不值得起线程，直接回空列表。
    pub(super) fn spawn_prune_job(&mut self, id: Id, task: String, groups: Vec<PruneCandidate>) {
        let Some(prune) = self.prune.clone() else {
            let _ = self.kernel.respond(
                &id,
                ContextPruneResult {
                    evicted_call_ids: Vec::new(),
                }
                .to_result(),
            );
            return;
        };
        let sender = self.prune_sender.clone();
        self.prune_in_flight += 1;
        thread::spawn(move || {
            let evicted_call_ids = evicted_call_ids_for(&prune, &task, &groups).unwrap_or_default();
            let _ = sender.send(PruneTaskResult {
                id,
                evicted_call_ids,
            });
        });
    }

    /// 取回后台版本检测结果：底栏版本号旁标「有更新」，并在会话区顶一条提示
    /// （整个进程只提示一次）。
    ///
    /// 检测失败一律静默：网络不可达、registry 改版都不该变成启动噪音。
    pub(super) fn drain_update_check(&mut self) {
        if self.update_notified {
            // 已经提示过就不必再轮询：句柄丢掉，线程按自己的超时自然结束。
            self.update_check = None;
            return;
        }
        // 先把结论取出来（`poll` 借用 `self.update_check`），再动 `self` 的其它字段。
        let notice = match self.update_check.as_mut() {
            Some(check) => match check.poll() {
                Some(Ok(status)) => {
                    // 底栏的常驻标记与一次性的会话提示来自同一份结论。
                    self.state.set_upgrade_available(status.has_update);
                    status.notice()
                }
                // 失败与「没有更新」同义：都不打扰用户，底栏保持无箭头。
                _ => None,
            },
            None => return,
        };
        if let Some(notice) = notice {
            self.state.notice(notice);
        }
        // 无论有没有更新都算「本次已处理」：同一进程不再重复插入提示。
        self.update_notified = true;
        self.update_check = None;
    }

    /// 取回后台裁决结果并应答内核。
    pub(super) fn drain_prune_results(&mut self) {
        while let Ok(result) = self.prune_results.try_recv() {
            self.prune_in_flight = self.prune_in_flight.saturating_sub(1);
            let payload = ContextPruneResult {
                evicted_call_ids: result.evicted_call_ids,
            };
            let _ = self.kernel.respond(&result.id, payload.to_result());
        }
    }

    pub(super) fn handle_tool_batch(&mut self, id: Id, frame: &Frame) {
        // 协议上内核会等前一批的响应再发下一批；真的撞上时明确拒绝，
        // 而不是让新批次覆盖旧批次（那会让前一批永远等不到响应）。
        if self.state.batch_request_id().is_some() {
            let _ = self.kernel.respond_error(
                &id,
                error_code::INTERNAL_ERROR,
                "宿主仍有未完成的工具批次，拒绝并发批次。",
            );
            return;
        }
        let batch = match ToolBatch::from_frame(frame) {
            Ok(batch) => batch,
            Err(error) => {
                let _ = self.kernel.respond_error(
                    &id,
                    error_code::INVALID_PARAMS,
                    &format!("tool.batch 负载不符：{error}"),
                );
                return;
            }
        };
        let quiet = host::is_subagent_turn(&batch.turn_id);
        if !quiet && self.registry.cancel_token().is_cancelled() {
            let _ = self
                .kernel
                .respond_error(&id, error_code::TURN_CANCELLED, "回合已取消。");
            return;
        }
        // 子任务的工具批次带着隔离根：本批改用「根在该目录」的临时工具表，
        // 路径保护与命令工作目录因此都落在隔离区里；没有根的批次照旧用共享表。
        self.batch_registry = match batch.workspace_root.as_deref() {
            Some(root) if !root.trim().is_empty() => {
                // 隔离工作区的临时工具表也挂在共享取消令牌上：整回合 Esc/取消仍能
                // 终止本批 shell 进程树（取消语义不因工作区隔离改变）。
                let mut options = self.registry_options.clone();
                options.cancel = Some(self.registry.cancel_token());
                match ToolRegistry::new(root, &options, self.options.command_timeout_seconds) {
                    Ok(registry) => Some(Arc::new(registry)),
                    Err(error) => {
                        let _ = self.kernel.respond_error(
                            &id,
                            error_code::INTERNAL_ERROR,
                            &format!("隔离工具表构建失败：{}", error.message),
                        );
                        return;
                    }
                }
            }
            _ => None,
        };
        // 子代理回合的调用不算主代理的动作：照旧执行，但不往主会话挂卡片，否则子代理的
        // 过程会混进主代理的消息区（它们由子代理独立窗口渲染）。
        let step = if quiet {
            self.state.start_subagent_batch(id.clone(), batch.calls)
        } else {
            self.state.start_batch(id.clone(), batch.calls)
        };
        self.handle_batch_step(id, step);
    }

    pub(super) fn handle_batch_step(&mut self, request_id: Id, step: BatchStep) {
        // 批次推进可能已经在宿主内定调了某些调用（update_todos / pause_work / ask_user）：
        // 它们不经过执行层，卡片要在这里补上终态，否则会一直停在「调用中」并继续计时。
        self.state.settle_internal_batch_calls();
        match step {
            BatchStep::Awaiting => {
                // 提问托管：开关打开且提问带选项时，先让决策模型替你选一项，
                // 选出来就跳过面板（并在会话流里留一条提示）。任何失败都退回人工提问。
                if let Some(next) = self.try_custody_pending_question() {
                    self.handle_batch_step(request_id, next);
                }
            }
            BatchStep::Execute(jobs) => {
                // 本批的工具属于当前回合：回合取消时只回收它自己的后台任务。
                self.refresh_advisor_context();
                self.batch().set_monitor_scope(self.state.turn.turn_id());
                let batch_id = request_id.clone();
                let default_command_timeout = self.options.command_timeout_seconds;
                let batch_timeout = self.options.tool_timeout_seconds;
                // 自动审查沙盒外请求只用于正常用户前台回合：后台唤醒与子代理 / Computer Use
                // 静默批次一律不自动批准，保持原有闸门行为。
                let escape_auto_review_allowed = self.options.approval == ApprovalMode::Review
                    && !self.state.background_turn
                    && !self
                        .state
                        .turn
                        .turn_id()
                        .is_some_and(omnicrawl_host::wake::is_background_turn)
                    && !self.state.batch_is_quiet();
                for (index, call) in jobs {
                    let timeout_seconds = omnicrawl_host::tools::call_timeout_seconds(
                        &call.name,
                        &call.arguments,
                        default_command_timeout,
                        batch_timeout,
                    );
                    let deadline = omnicrawl_host::tools::deadline_after_seconds(timeout_seconds);
                    let cancel = self.batch().cancel_token().fork();
                    self.running_tools.push(RunningToolCall {
                        batch_id: batch_id.clone(),
                        index,
                        call: call.clone(),
                        cancel: cancel.clone(),
                        timeout_seconds,
                        deadline,
                    });
                    self.state.begin_tool_run(&call, Instant::now());
                    if escape_auto_review_allowed && self.batch().auto_reviews_escape(&call) {
                        // 沙盒外自动审查：审查与执行都在后台线程里由专用入口完成，
                        // 不再走这里的普通审查（避免双审），也不在 UI 线程联网。
                        self.spawn_escape_review_job(batch_id.clone(), index, call, cancel);
                        continue;
                    }
                    // 审查闸：`review` 模式下判定为 Review 的调用交给审查模型（与
                    // `omnicrawl-host::turn` 同序）。审查是一次网络请求，同步跑会卡界面，
                    // 因此这里只做判定：需要审查的调用单独起一个后台线程跑模型，
                    // 结果经 [`ToolCompletion`] 通道回填（拒绝时写拒绝结果）。
                    if self.needs_review_gate(&call) {
                        self.spawn_review_job(batch_id.clone(), index, call, cancel);
                        continue;
                    }
                    // 走到执行层的调用都已被放行（需人工审批的调用已在 `Awaiting` 分支消费）。
                    self.spawn_tool_job(batch_id.clone(), index, call, cancel);
                }
            }
            BatchStep::Complete => {
                self.stop_running_tools_for(&request_id);
                self.batch_registry = None;
                let attach_images = self.attach_vision_images();
                if let Some(observations) = self.state.take_observations(attach_images) {
                    self.respond_batch(&request_id, observations);
                }
            }
        }
    }

    /// 提问托管：待决提问带选项且托管可用时自动作答，返回推进后的步骤。
    ///
    /// `None` 表示本次不托管（开关关、没有选项、决策服务不可用或这一趟失败），
    /// 面板照旧留在界面上等用户——托管的目的是省一次人工往返，不值当替用户瞎猜。
    /// 语义与 `omnicrawl-host::turn` 的 `custody_answer` 同源。
    pub(super) fn try_custody_pending_question(&mut self) -> Option<host::BatchStep> {
        let Some(host::Waiting::Question(panel)) = self.state.waiting() else {
            return None;
        };
        if !panel.is_select() {
            return None;
        }
        let panel = panel.clone();
        // 托管请求的 state 里带上本回合的提问正文与用户请求。
        self.custody_context.question = panel.prompt.clone();
        let custody = self.custody.as_ref()?;
        let index =
            omnicrawl_host::tools::chosen_option(custody, &self.custody_context, &panel.options)?;
        let answer = panel.options.get(index)?.clone();
        self.state
            .notice(omnicrawl_host::turn::custody_notice(&panel.prompt, &answer));
        self.answer_pending_question(answer)
    }

    /// 回答待决提问：先把问答记进审查上下文（授权边界的最新事实），再推进批次。
    ///
    /// 与 `omnicrawl-host::turn` 的 `record_ask_user` 同位：问答是审查模型判断授权
    /// 范围的最新依据，先记下来再继续推进。
    pub(super) fn answer_pending_question(&mut self, answer: String) -> Option<host::BatchStep> {
        if let Some(Waiting::Question(panel)) = self.state.waiting() {
            self.review_context.record_ask_user(&panel.prompt, &answer);
        }
        self.state.answer_question(answer)
    }

    /// 审查闸判定：`review` 模式下删除类 / 下载并执行类 / 高风险 Git 调用需要审查。
    ///
    /// 判定复用 `omnicrawl-host::review::needs_review`（语义基准是 Python
    /// `_approve_tool_call` 的 `Review` 分支）；工具说明与参数 schema 取自本批工具表。
    pub(super) fn needs_review_gate(&self, call: &ToolCall) -> bool {
        if self.options.approval != ApprovalMode::Review {
            return false;
        }
        let (description, schema) = self.batch().approval_facts(&call.name).unwrap_or_default();
        omnicrawl_host::review::needs_review(
            self.options.approval,
            &call.name,
            &description,
            &schema,
            &call.arguments,
        )
    }

    /// 后台线程跑审查模型，结果经 [`ToolCompletion`] 回填：批准则转正常执行，
    /// 拒绝（含审查运行期不可用）则写拒绝结果。
    ///
    /// 审查模型调用是网络请求（与主回合的模型请求同一档超时），不能放在 UI 线程上；
    /// 与 [`Self::spawn_tool_job`] 一样，一个调用一个线程。
    pub(super) fn spawn_review_job(
        &self,
        batch_id: Id,
        index: usize,
        call: ToolCall,
        cancel: crate::tools::command::CancelToken,
    ) {
        let review = self.review.clone();
        let context = self.review_context.clone();
        let registry = Arc::clone(self.batch());
        let sender = self.completion_sender.clone();
        let workspace_root = self.workspace.to_string_lossy().to_string();
        thread::spawn(move || {
            if cancel.is_cancelled() {
                return;
            }
            let verdict = match review.as_ref() {
                Some(options) => {
                    let (description, _) =
                        registry.approval_facts(&call.name).unwrap_or_default();
                    omnicrawl_host::review::review_tool_call(
                        options,
                        &omnicrawl_host::review::ReviewRequest {
                            tool_name: &call.name,
                            description: &description,
                            arguments: &call.arguments,
                            workspace_root: &workspace_root,
                            context: &context,
                        },
                    )
                }
                // 审查运行期缺失：与 host 侧同一 fail-closed 文案。
                None => Err(
                    omnicrawl_controllers::approval::review_request_failed_reason(
                        "审查模型不可用：宿主未装配审查运行期。",
                    ),
                ),
            };
            // 审查等待期间被用户中断/整回合取消：不得在审查通过后迟发执行，
            // 对应结果槽位已由中断路径回填。
            if cancel.is_cancelled() {
                return;
            }
            match verdict {
                Ok(()) => {
                    // 批准：接着走正常执行（带按调用取消令牌）。
                    let executed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if cancel.is_cancelled() {
                            return None;
                        }
                        registry.execute_with_vision_cancel(&call, &cancel)
                    }));
                    let (result, vision) = match executed {
                        Ok(Some(execution)) => {
                            let vision = if execution.images.is_empty() {
                                None
                            } else {
                                Some(host::VisionPayload {
                                    prompt: execution.vision_prompt,
                                    images: execution.images,
                                })
                            };
                            (execution.result, vision)
                        }
                        Ok(None) => (host::unavailable_result(&call.name), None),
                        Err(_) => (host::panicked_result(&call.name), None),
                    };
                    if cancel.is_cancelled() {
                        return;
                    }
                    let _ = sender.send(ToolCompletion {
                        batch_id,
                        index,
                        call,
                        result,
                        vision,
                    });
                }
                Err(reason) => {
                    // 审查拒绝也属「未批准」：MCP 调用落一条拒绝审计。
                    host::record_mcp_denial(&registry, &call.name, &call.arguments, &reason);
                    let _ = sender.send(ToolCompletion {
                        batch_id,
                        index,
                        call,
                        result: host::denied_with_reason(&reason),
                        vision: None,
                    });
                }
            }
        });
    }

    /// 沙盒外自动审查：专用执行入口在 `run_shell` 内完成严格审查并执行，结果经
    /// [`ToolCompletion`] 回填；审查与执行都不占 UI 线程。取消后不再迟发回执。
    pub(super) fn spawn_escape_review_job(
        &self,
        batch_id: Id,
        index: usize,
        call: ToolCall,
        cancel: crate::tools::command::CancelToken,
    ) {
        let review = self.review.clone();
        let context = self.review_context.clone();
        let registry = Arc::clone(self.batch());
        let sender = self.completion_sender.clone();
        thread::spawn(move || {
            if cancel.is_cancelled() {
                return;
            }
            let tool_name = call.name.clone();
            let executed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                registry.execute_with_review(&call, &cancel, review.as_ref(), &context)
            }));
            let (result, vision) = match executed {
                Ok(Some(execution)) => {
                    let vision = if execution.images.is_empty() {
                        None
                    } else {
                        Some(host::VisionPayload {
                            prompt: execution.vision_prompt,
                            images: execution.images,
                        })
                    };
                    (execution.result, vision)
                }
                Ok(None) => (host::unavailable_result(&tool_name), None),
                Err(_) => (host::panicked_result(&tool_name), None),
            };
            if cancel.is_cancelled() {
                return;
            }
            let _ = sender.send(ToolCompletion {
                batch_id,
                index,
                call,
                result,
                vision,
            });
        });
    }

    /// 一个调用一个线程：同批工具并发执行（与 Python 宿主一致）。
    ///
    /// 执行体的 panic 必须转成一条失败观察：线程静默消失会让整批永远凑不齐，
    /// 内核就会一直等这个 `tool.batch` 的响应。
    pub(super) fn spawn_tool_job(
        &self,
        batch_id: Id,
        index: usize,
        call: ToolCall,
        cancel: crate::tools::command::CancelToken,
    ) {
        let registry = Arc::clone(self.batch());
        let sender = self.completion_sender.clone();
        thread::spawn(move || {
            if cancel.is_cancelled() {
                return;
            }
            let tool_name = call.name.clone();
            let executed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                registry.execute_with_vision_cancel(&call, &cancel)
            }));
            let (result, vision) = match executed {
                Ok(Some(execution)) => {
                    let vision = if execution.images.is_empty() {
                        None
                    } else {
                        Some(host::VisionPayload {
                            prompt: execution.vision_prompt,
                            images: execution.images,
                        })
                    };
                    (execution.result, vision)
                }
                Ok(None) => (host::unavailable_result(&tool_name), None),
                Err(_) => (host::panicked_result(&tool_name), None),
            };
            if cancel.is_cancelled() {
                return;
            }
            let _ = sender.send(ToolCompletion {
                batch_id,
                index,
                call,
                result,
                vision,
            });
        });
    }

    /// 按调用分别检查超时：每个调用只看自己的截止时间，超时只收口自己并终止
    /// 对应子进程树；其他并行调用继续运行。
    pub(super) fn enforce_tool_deadline(&mut self) {
        let Some(batch_id) = self.state.batch_request_id() else {
            self.stop_all_running_tools();
            return;
        };
        let now = Instant::now();
        let mut timed_out = Vec::new();
        self.running_tools.retain(|entry| {
            if entry.batch_id != batch_id {
                // 不属于当前批次的残留追踪：一并回收其令牌，避免遗漏的子进程树。
                entry.cancel.cancel();
                return false;
            }
            if entry.deadline.is_some_and(|deadline| now >= deadline) {
                // 先取消本调用的子令牌：shell 会立刻回收进程树。
                entry.cancel.cancel();
                timed_out.push((entry.index, entry.call.clone(), entry.timeout_seconds));
                false
            } else {
                true
            }
        });
        if timed_out.is_empty() {
            return;
        }
        let quiet = self.state.batch_is_quiet();
        let mut ready = false;
        for (index, call, seconds) in timed_out {
            let fresh = !self.state.batch_has_result(index);
            let batch_ready = self.state.fill_tool_timeout_for(index, seconds);
            if fresh && !quiet {
                // 不再直接写终端（会盖住输入框）：作为会话区提示显示。
                self.state.notice(format!(
                    "工具 {} 执行超过 {} 秒仍未完成，已按超时回收等待（后台线程的结果会被丢弃）。",
                    call.name, seconds
                ));
            }
            ready |= batch_ready;
        }
        if ready {
            self.flush_ready_batch();
        }
    }

    /// 当前仍在执行的工具调用数（供后续 UI 判断是否可显示/触发中断）。
    pub fn running_tool_count(&self) -> usize {
        let Some(batch_id) = self.state.batch_request_id() else {
            return 0;
        };
        self.running_tools
            .iter()
            .filter(|entry| entry.batch_id == batch_id)
            .count()
    }

    /// 当前是否有正在执行的工具调用（供后续 UI 绑定停止入口）。
    pub fn has_running_tool(&self) -> bool {
        self.running_tool_count() > 0
    }

    /// 中断正在执行的最早一个调用（F8 / 后续 UI 通用入口）。
    ///
    /// 只取消这一个调用的令牌并回填一条明确的用户中断结果（不可自动重试），
    /// 让本轮模型继续；其他并行调用不受影响。
    pub(super) fn interrupt_tool(&mut self) -> bool {
        let Some(batch_id) = self.state.batch_request_id() else {
            return false;
        };
        let Some(pos) = self.running_tools.iter().position(|entry| {
            entry.batch_id == batch_id && self.state.is_tool_stoppable(&entry.call.id)
        }) else {
            return false;
        };
        let entry = self.running_tools.remove(pos);
        self.finish_interrupted_call(entry)
    }

    /// 按 call_id 中断指定调用（工具卡 `[ 停止 ]` 按钮）；不属于当前批次或已结束返回 false。
    pub(super) fn interrupt_tool_by_id(&mut self, call_id: &str) -> bool {
        if call_id.is_empty() || !self.state.is_tool_stoppable(call_id) {
            return false;
        }
        let Some(batch_id) = self.state.batch_request_id() else {
            return false;
        };
        let Some(pos) = self
            .running_tools
            .iter()
            .position(|entry| entry.batch_id == batch_id && entry.call.id == call_id)
        else {
            return false;
        };
        let entry = self.running_tools.remove(pos);
        self.finish_interrupted_call(entry)
    }

    fn finish_interrupted_call(&mut self, entry: RunningToolCall) -> bool {
        // 取消子令牌：可硬停的 shell 立即回收进程树；审查/执行线程看到后不再迟发
        // 执行或回执，迟到回执也会被批次结果槽位拦下。
        entry.cancel.cancel();
        let result = omnicrawl_host::tools::tool_interrupted_result(&entry.call.name);
        let now = Instant::now();
        self.state.finish_tool_run(&entry.call, &result, now);
        let ready = self.state.record_tool_result(entry.index, result, None);
        if ready {
            self.flush_ready_batch();
        }
        true
    }

    /// 取消并清空指定批次的运行中调用追踪（批次完成/取消）。
    pub(super) fn stop_running_tools_for(&mut self, batch_id: &Id) {
        let mut removed = Vec::new();
        self.running_tools.retain(|entry| {
            if &entry.batch_id == batch_id {
                removed.push(entry.cancel.clone());
                false
            } else {
                true
            }
        });
        for cancel in removed {
            cancel.cancel();
        }
    }

    /// 整回合取消/内核丢失：取消并清空所有运行中调用追踪。
    pub(super) fn stop_all_running_tools(&mut self) {
        for entry in self.running_tools.drain(..) {
            entry.cancel.cancel();
        }
    }

    pub(super) fn respond_batch(
        &mut self,
        id: &Id,
        observations: Vec<omnicrawl_core::AgentLoopObservation>,
    ) {
        let result = omnicrawl_ipc::ToolBatchResult { observations }.to_result();
        if let Err(error) = self.kernel.respond(id, result) {
            self.state.notice(format!("回工具批次失败：{error}"));
        }
    }
}
