//! 命令层钩子：`commands::TuiHostAgent` 唯一能碰宿主的入口。
//!
//! 内核链路、工具表与配置读写的细节都收在这里，命令层不必知道。拆成独立 `impl App`
//! 块是因为命令层与界面编排的变更理由不同：改斜杠命令语义不该动输入处理。

use super::*;

impl App {
    // ---------- 命令层钩子 ----------
    //
    // `commands::TuiHostAgent` 只经这些入口碰宿主：内核链路、工具表与配置读写的
    // 细节都收在这里，命令层不必知道。

    pub(crate) fn command_workspace_root(&self) -> PathBuf {
        self.workspace.clone()
    }

    /// 沙盒的**实际**能力（`Landlock ABI 6，…` / `AppContainer 可用`），供 `/sandbox` 展示。
    ///
    /// 只在真隔离模式下给值：dry-run 与关闭档下"本机能做什么"与用户当前的意图无关，
    /// 展示出来只会让人以为已经隔离。
    pub(crate) fn sandbox_capability_note(&self) -> Option<String> {
        let sandbox = self.registry.sandbox();
        if !sandbox.isolates() {
            return None;
        }
        #[cfg(target_os = "linux")]
        let note = {
            // 内核能力（ABI 等）与本次实际设的限额是两件事：前者说"能做什么"，
            // 后者说"这次真做了什么"。分开给，否则 `/sandbox` 会声称已设限额而实际没有。
            let mut note = sandbox.capability().describe();
            match sandbox.limits_summary() {
                Some(limits) => {
                    note.push_str("；");
                    note.push_str(&limits);
                }
                // 还没跑过命令就如实说"未折算"，而不是假装已经设好了。
                None => note.push_str("；资源限额尚未折算（本会话还没跑过沙盒命令）"),
            }
            Some(note)
        };
        #[cfg(windows)]
        let note = Some("AppContainer 身份 + Job 限额（Windows）".to_string());
        #[cfg(not(any(windows, target_os = "linux")))]
        let note = {
            let _ = sandbox;
            None
        };
        note
    }

    /// 命令层读取 Skill 索引与诊断：与提示词装配同源（含 `[skills].extra_paths`）。
    pub(crate) fn command_skills(&self) -> (Vec<SkillMeta>, Vec<SkillDiagnostic>) {
        (self.prompt.skill_metas(), self.prompt.skill_diagnostics())
    }

    /// 当前审批模式名（`manual` / `review` / `auto`，与 Python 的 `approval_mode()` 同形）。
    pub(crate) fn command_approval_mode(&self) -> &'static str {
        self.state.approval.as_str()
    }

    /// 运行期切换审批模式；持久化由命令处理器自己写 `config.toml`。
    ///
    /// 审批由宿主执行层判定，内核不知道也不需要知道模式，因此这里只改本进程状态。
    pub(crate) fn command_set_approval_mode(&mut self, mode: &str) -> Result<(), String> {
        let parsed = ApprovalMode::parse(mode)?;
        self.state.approval = parsed;
        self.options.approval = parsed;
        Ok(())
    }

    pub(crate) fn command_llm_config(&self) -> LlmConfig {
        self.llm.clone()
    }

    /// 启用主 Agent 模式：重算 system prompt（含模式区块）并即时下发内核。
    ///
    /// 模式改的是 system prompt，而 system prompt 由宿主装配（模板 + AGENTS.md + Skill），
    /// 因此这里必须与握手走同一份装配结果；内核只按帧里的文本发请求。
    pub(crate) fn command_activate_mode(&mut self, mode: &str) -> Result<String, String> {
        let activated = self.prompt.activate_mode(mode)?;
        self.push_prompt_to_kernel()?;
        Ok(activated)
    }

    /// 关闭当前模式：清掉模式区块后重算并下发，基础提示词保持不变。
    pub(crate) fn command_deactivate_mode(&mut self) -> Result<String, String> {
        let previous = self.prompt.deactivate_mode();
        self.push_prompt_to_kernel()?;
        Ok(previous)
    }

    /// 当前已启用的主 Agent 模式（未启用时为空串）。
    pub(crate) fn command_active_mode(&self) -> String {
        self.prompt.active_mode().to_string()
    }

    /// 把当前提示词装配结果（system prompt + 上下文消息）下发内核。
    pub(super) fn push_prompt_to_kernel(&mut self) -> Result<(), String> {
        let settings = SessionModelSettings {
            system_prompt: Some(self.prompt.system_prompt()),
            context_messages: Some(
                self.prompt
                    .context_messages(!self.registry.declarations().is_empty())?,
            ),
            ..SessionModelSettings::default()
        };
        let params = SessionSettingsParams {
            model: Some(Box::new(settings)),
            compaction: None,
        };
        let id = self.send(Command::SessionSettings(Box::new(params)));
        // 模式提示词已在本进程生效（下一轮请求就带上）；内核拒绝时如实补一句，
        // 不能因为「配置已生效」就把拒绝吞掉。
        self.prompt_request = Some(id);
        Ok(())
    }

    /// 当前模型标识：命中 models.toml 的自定义模型时给 key，否则给真实 model_id
    /// （与 Python `current_model()` 同口径）。
    ///
    /// 同名模型跨渠道时不能只按 model_id 取第一条：优先用已解析出的 `catalog_key`，
    /// 其次按 profile + model_id 匹配，避免提示/定位落到另一个渠道。
    pub(crate) fn command_current_model(&self) -> String {
        let catalog_key = self.llm.catalog_key.trim();
        if !catalog_key.is_empty() {
            return catalog_key.to_string();
        }
        let environment = ConfigEnvironment::from_process();
        if let Ok(store) = load_model_store(&environment, None) {
            let profile = self.llm.profile_id.trim();
            if let Some(record) = store.models.iter().find(|record| {
                record.model_id == self.llm.model
                    && (profile.is_empty() || record.profile == profile)
            }) {
                return record.key.clone();
            }
        }
        self.llm.model.clone()
    }

    /// 把选择解析成新的模型视图；解析失败即报错，不做静默降级。
    pub(crate) fn command_resolve_model(&self, selection: &str) -> Result<LlmConfig, AgentError> {
        let environment = ConfigEnvironment::from_process();
        apply_model_selection(&environment, &self.llm, selection)
            .map_err(|error| AgentError::new(error.message()))
    }

    /// 应用解析好的模型视图：宿主视图＋本会话热更新一并跟上。
    pub(crate) fn command_apply_model_view(&mut self, llm: LlmConfig) {
        self.llm = llm;
        self.state.model = self.llm.model.clone();
        // 关键词识别跟着新渠道走：`/model` 切完还没写盘，读配置会拿到旧渠道。
        self.suggest_keywords = Some(omnicrawl_host::tools::keyword_client(keyword_channel(
            &self.llm,
        )));
        // 自动审查的 codex-auto-review 跟随当前渠道：模型视图换了就重建审查运行期。
        self.rebuild_review(&ConfigEnvironment::from_process());
        // 视觉判定随模型一起下发：内核的能力回落读的是握手时那份，只换模型名会让
        // 带图观察继续按旧模型路由（看得见图的模型也拿不到图片）。
        let native_vision = self.native_vision_override();
        let vision_capability = Some(self.llm.vision_capability.unwrap_or(false));
        self.push_session_settings_raw(SessionSettingsParams {
            model: Some(Box::new(SessionModelSettings {
                model: Some(self.llm.model.clone()),
                provider: Some(self.llm.provider.clone()),
                protocol: Some(self.llm.protocol.clone()),
                base_url: Some(self.llm.base_url.clone()),
                api_key: Some(self.llm.api_key.clone()),
                native_vision,
                vision_capability,
                ..SessionModelSettings::default()
            })),
            compaction: None,
        });
    }

    /// 校验并切换推理强度；返回归一化后的档位（写盘由命令处理器负责）。
    pub(crate) fn command_set_reasoning_effort(
        &mut self,
        effort: &str,
    ) -> Result<String, AgentError> {
        let normalized =
            normalize_reasoning_effort(effort).map_err(|error| AgentError::new(error.message()))?;
        self.llm.reasoning_effort = normalized.to_string();
        self.push_session_settings_raw(SessionSettingsParams {
            model: Some(Box::new(SessionModelSettings {
                reasoning_effort: Some(normalized.to_string()),
                ..SessionModelSettings::default()
            })),
            compaction: None,
        });
        Ok(normalized.to_string())
    }

    /// 会话区是否显示思考段（`ui.show_thinking` 的当前值由启动期读盘决定）。
    pub(crate) fn command_show_thinking(&self) -> bool {
        self.state.show_thinking
    }

    /// 切换思考段显示：只改本机消息流（写盘由命令处理器负责）。
    pub(crate) fn command_set_show_thinking(&mut self, enabled: bool) {
        self.state.set_show_thinking(enabled);
    }

    /// 思考段是否默认折叠（`ui.thinking_collapsed` 的当前值由启动期读盘决定）。
    pub(crate) fn command_thinking_collapsed(&self) -> bool {
        self.state.thinking_collapsed
    }

    /// 切换思考段折叠：只改本机消息流（写盘由命令处理器负责）。
    pub(crate) fn command_set_thinking_collapsed(&mut self, collapsed: bool) {
        self.state.set_thinking_collapsed(collapsed);
    }

    /// 后台 SubAgent 任务的查询与取消：内核持有任务管理器，走一次快速往返。
    pub(crate) fn command_subagent_query(
        &mut self,
        action: &str,
        task_id: &str,
    ) -> Result<Value, String> {
        let params = omnicrawl_ipc::bridge::SubagentQueryParams {
            action: action.to_string(),
            task_id: task_id.to_string(),
        };
        let frame = self.request_kernel(Command::SubagentQuery(params), SUBAGENT_QUERY_TIMEOUT)?;
        Ok(frame.result.clone().unwrap_or(Value::Null))
    }

    // ---------- 会话生命周期（命令层钩子）----------
    //
    // 会话由内核持有，宿主这里是「薄客户端」：每个方法都是一次快速往返加一次视图同步。
    // 往返期间到达的其他帧先进 `deferred_frames`，因此不会丢通知。

    /// 当前会话 id（握手与各会话命令的回执里同步过来）。
    pub fn current_session_id(&self) -> String {
        self.session_id.clone()
    }

    /// 当前会话标题（未命名时为空串）：终端标签页用它。
    pub fn current_session_title(&self) -> &str {
        &self.session_title
    }

    /// 会话类命令的同步往返：内核只在本地会话目录上读写，毫秒级。
    ///
    /// 超时给得比子任务查询宽：`/resume` 要按转录重建历史，大会话的读盘量不小。
    pub(super) fn session_request(&mut self, command: Command) -> Result<Value, String> {
        let frame = self.request_kernel(command, SESSION_COMMAND_TIMEOUT)?;
        Ok(frame.result.clone().unwrap_or(Value::Null))
    }

    /// 提交 `/sessions`：读最近会话并在输入框上方打开可导航菜单。
    ///
    /// 列表读取失败或没有会话时回退到对话区提示（对映 Python `_show_sessions_menu`）。
    pub(super) fn open_sessions_menu(&mut self) {
        let entries = match self.command_session_list(false, 10) {
            Ok(entries) => entries,
            Err(message) => {
                self.state.notice(format!("会话列表读取失败：{message}"));
                return;
            }
        };
        if entries.is_empty() {
            self.state
                .notice("当前工作区还没有可恢复会话。".to_string());
            return;
        }
        let current = self.session_id.clone();
        let items: Vec<SessionMenuItem> = entries
            .iter()
            .map(|entry| SessionMenuItem {
                session_id: entry.session_id.clone(),
                updated_at: entry
                    .updated_at
                    .with_timezone(&chrono::Local)
                    .format("%m-%d %H:%M")
                    .to_string(),
                message_count: entry.message_count,
                title: if entry.title.trim().is_empty() {
                    "未命名会话".to_string()
                } else {
                    entry.title.clone()
                },
                is_current: entry.session_id == current,
            })
            .collect();
        self.state.open_sessions_menu(items);
    }

    /// 提交 `/model`：读取已配置且启用的模型渠道，在输入框上方打开可选菜单。
    ///
    /// 菜单项的选择值直接使用渠道 key，确认后走 `/model <selection>` 现有链路
    /// （解析、持久化与热更新都由命令层负责）；读取失败或空列表时给提示且不改模型。
    pub(super) fn open_model_menu(&mut self) {
        let environment = ConfigEnvironment::from_process();
        let configuration = match load_channel_configuration(&environment, None, None) {
            Ok(configuration) => configuration,
            Err(error) => {
                self.state
                    .notice(format!("模型列表读取失败：{}", error.message()));
                return;
            }
        };
        let items = model_menu_items(
            &configuration.channels,
            &self.llm.catalog_key,
            &self.llm.profile_id,
            &self.llm.model,
        );
        if items.is_empty() {
            self.state.notice(format!(
                "当前模型：{}\n没有已配置的可选模型；用法：/model <key|profile/model_id|model_id>",
                self.command_current_model()
            ));
            return;
        }
        self.state.open_model_menu(items);
    }

    /// 会话 id 变了之后只更新工具表里的会话级记忆绑定。
    ///
    /// 保留旧任务的会话绑定，不重建 MCP 与执行环境。「不再过问」的工具名单属于上一个
    /// 会话，换会话即作废（授权只对说出口的那个会话有效）。
    pub(super) fn retarget_session_memory(&mut self) {
        self.review_context = Default::default();
        self.state.clear_skip_approval();
        // 「总是允许」只限本工作区当前会话、同 Shell、精确命令组合；换会话即清空
        // 全部长期授权并撤销上一个会话遗留的待决请求（等待线程按拒绝返回）。
        let escape = self.registry.sandbox().escape();
        escape.set_session(self.session_id.clone());
        escape.cancel_all();
        self.state.escape_approval = None;
        self.sync_session_memory();
        self.registry = Arc::new(self.registry.for_session(self.registry_options.memory.session_id.clone()));
    }

    /// 会话列表（`/sessions` / `/archives`）：顺带把当前会话 id 对齐到内核。
    pub(crate) fn command_session_list(
        &mut self,
        archived: bool,
        limit: usize,
    ) -> Result<Vec<SessionIndexEntry>, String> {
        let params = SessionListParams {
            archived,
            limit: session_limit(limit),
        };
        let result = self.session_request(Command::SessionList(params))?;
        let previous = self.session_id.clone();
        if let Some(current) = result.get("current_session_id").and_then(Value::as_str) {
            self.session_id = current.to_string();
        }
        if self.session_id != previous {
            self.retarget_session_memory();
        }
        session_entries(&result)
    }

    /// 重命名当前会话（`/rename`）。
    pub(crate) fn command_session_rename(&mut self, title: &str) -> Result<SessionSummary, String> {
        let params = SessionRenameParams {
            title: title.to_string(),
        };
        let result = self.session_request(Command::SessionRename(params))?;
        let summary = session_summary(&result)?;
        self.session_title = summary.title.clone();
        self.session_has_messages = summary.message_count > 0;
        Ok(summary)
    }

    /// 归档当前会话（`/archive`）：内核归档后已自动开好新会话，这里跟上新 id 并清空视图。
    pub(crate) fn command_session_archive(&mut self) -> Result<SessionSummary, String> {
        let result = self.session_request(Command::SessionArchive)?;
        if let Some(new_id) = result.get("new_session_id").and_then(Value::as_str) {
            self.session_id = new_id.to_string();
        }
        // 新会话没有历史也没有标题：标签页回到「未命名」。
        self.session_title.clear();
        self.session_has_messages = false;
        // 标签页标记属于上一个会话的回合：新会话还没跑过回合，退回待机标记。
        self.state.turn_outcome = None;
        // 新会话没有历史可换出：清掉上一个会话的排程。
        self.session_release_at = None;
        self.session_released = false;
        // 换了一份空会话：底部遥测同样不能留着上一份的用量。
        self.state.reset_telemetry();
        // 新会话没有历史：视图清空是「已归档并新开」的如实投影，不只是提示文案。
        self.state.replay_history(&[]);
        self.reset_background_wakes();
        self.retarget_session_memory();
        session_summary(&result)
    }

    /// 彻底删除指定会话（设置面板「会话管理」页）。
    ///
    /// 内核拒绝删除当前会话，这里不做第二道判断：直接把内核的拒绝文案透给调用方，
    /// 免得两处规则不一致。
    pub(crate) fn command_session_delete(&mut self, session_id: &str) -> Result<String, String> {
        let params = SessionDeleteParams {
            session_id: session_id.to_string(),
        };
        let result = self.session_request(Command::SessionDelete(params))?;
        Ok(result
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or(session_id)
            .to_string())
    }

    /// 新开会话（`/new`）：返回旧会话 id 之外的新会话 id。
    pub(crate) fn command_session_new(&mut self) -> Result<String, String> {
        let result = self.session_request(Command::SessionNew)?;
        self.apply_new_session(&result)
    }

    pub(super) fn apply_new_session(&mut self, result: &Value) -> Result<String, String> {
        let Some(session_id) = result.get("session_id").and_then(Value::as_str) else {
            return Err("内核没有返回新会话 id。".to_string());
        };
        self.session_id = session_id.to_string();
        self.session_title.clear();
        self.session_has_messages = false;
        // 新会话还没跑过回合：标签页标记退回待机。
        self.state.turn_outcome = None;
        // 新会话没有历史可换出：清掉上一个会话的排程。
        self.session_release_at = None;
        self.session_released = false;
        // 上一个会话的用量/速率不属于新会话：底部遥测跟着清零。
        self.state.reset_telemetry();
        // 新会话直接显示静态首屏块字；旧版乱码入场已移除，启动转场也不在这里重播。
        self.state.replay_history(&[]);
        self.reset_background_wakes();
        self.retarget_session_memory();
        Ok(self.session_id.clone())
    }

    /// `/resume`：切换内核会话，并用事件流重放对话视图。
    ///
    /// 先发一条 `session.events` 请内核给出有效事件流（与 Python
    /// `current_session_events()` 同源），读不到时才再要一次带历史的回执。
    ///
    /// `session.resume` 本身传 `include_history=false`：正常路径只用事件流重放，
    /// 避免内核为每条消息再克隆一份完整历史；历史只在事件流读不到时按需补取。
    ///
    /// 会话带着它自己的落点：目标会话记录的工作区与当前不同时，先按
    /// [`Self::command_switch_workspace`] 换根，再切会话。
    pub(crate) fn command_session_resume(
        &mut self,
        session_id: &str,
    ) -> Result<SessionSummary, String> {
        let summary = self.resume_session_in_workspace(session_id)?;
        // 标题属于「当前会话」的一部分：切过去之后标签页要显示被恢复会话的名字。
        self.session_title = summary.title.clone();
        self.session_has_messages = summary.message_count > 0;
        // 恢复的会话在本进程里还没跑过回合：标签页标记退回待机。
        self.state.turn_outcome = None;
        // 换了会话就重新计闲置：上一份会话的换出状态不适用于这一份。
        self.session_release_at = None;
        self.session_released = false;
        // 用量属于会话：被恢复的会话在本进程里还没跑过回合，内核回包也不带它的历史用量，
        // 因此清零而不是留着上一份会话的数（下一回合的 `turn.token_usage` 会带回真实值）。
        self.state.reset_telemetry();
        self.reset_background_wakes();
        self.retarget_session_memory();
        Ok(summary)
    }

    /// 恢复会话的编排：目标工作区跟随 → `session.resume` → 历史/事件重放。
    fn resume_session_in_workspace(
        &mut self,
        session_id: &str,
    ) -> Result<SessionSummary, String> {
        let workspace_root = self.session_workspace_of(session_id)?;
        if let Some(root) = workspace_root.as_deref() {
            // `WorkspaceSwitch::requested` 原样落 config.toml：用目标会话记录的那条根。
            let requested = root.to_string();
            if let Some(target) = self.workspace_switch_target(&requested)? {
                let (registry_options, options, environment, timeout) =
                    self.workspace_prepare_inputs(&target);
                let prepared = prepare_workspace(
                    &environment,
                    &options,
                    &target,
                    registry_options,
                    timeout,
                )?;
                // 提交后内核已把会话的工作区指到新根，这里再切会话就不会互相覆盖。
                self.commit_workspace_switch(&target, &requested, prepared)?;
            }
        }
        let params = SessionResumeParams {
            session_id: session_id.to_string(),
            include_history: false,
        };
        let result = self.session_request(Command::SessionResume(params))?;
        let summary = session_summary(&result)?;
        if let Some(target) = result.get("session_id").and_then(Value::as_str) {
            self.session_id = target.to_string();
        }
        // 兼容旧内核/测试桩：它们可能忽略 `include_history=false` 仍然带回历史；
        // 这份历史已经拿到，直接用它，不再额外等一次 `session.events`。
        let inline_history = result
            .get("history")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !inline_history.is_empty() {
            self.state.replay_history(&inline_history);
        } else {
            match self.session_events_result() {
                Some(events) => self.state.replay_events(&events),
                None => match self.session_history_result(session_id) {
                    Ok(history) => self.state.replay_history(&history),
                    Err(error) => {
                        self.state.replay_history(&[]);
                        self.state
                            .notice(format!("会话事件读取失败，历史回退也失败：{error}"));
                    }
                },
            }
        }
        Ok(summary)
    }

    /// 目标会话记录的工作区；读不到条目或目录已不存在时返回 `None`（不跟随）。
    ///
    /// 索引里的工作区由内核在 `workspace_switched` 时同步更新，因此这里是会话
    /// 最后一次所在的根，不是它创建时的根。目录已经不在（盘符下线、目录被删）时
    /// 只跳过跟随：为一条失效的落点把整次恢复挡下来，用户连历史都看不到。
    fn session_workspace_of(&mut self, session_id: &str) -> Result<Option<String>, String> {
        let entries = self.command_session_list(false, 100)?;
        if let Some(entry) = entries.iter().find(|entry| entry.session_id == session_id) {
            let root = entry.workspace_root.trim();
            if !root.is_empty() && Path::new(root).is_dir() {
                return Ok(Some(root.to_string()));
            }
        }
        Ok(None)
    }

    /// 事件流读不到时的回退：再要一次带消息投影的 `session.resume`。
    fn session_history_result(&mut self, session_id: &str) -> Result<Vec<Value>, String> {
        let params = SessionResumeParams {
            session_id: session_id.to_string(),
            include_history: true,
        };
        let result = self.session_request(Command::SessionResume(params))?;
        Ok(result
            .get("history")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// 请内核给出当前会话的有效事件流（`session.events`）；读不到时为 `None`。
    pub(crate) fn session_events_result(&mut self) -> Option<Vec<Value>> {
        let result = self
            .session_request(Command::SessionEvents(SessionEventsParams {
                limit: None,
                before_event_id: None,
            }))
            .ok()?;
        Some(
            result
                .get("events")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        )
    }

    /// 异步请求一次会话回放（`/undo` 回执与命令层的 `replay_conversation` 标记）。
    ///
    /// `fallback` 是事件流读不到时用的消息投影，`notice` 是回放完成后再进消息流的
    /// 命令提示（顺序不能颠倒：回放会清空消息流）。已经有一条回放在途时不重复下发。
    pub(super) fn request_session_replay(&mut self, fallback: Vec<Value>, notice: Option<String>) {
        if self
            .pending_commands
            .values()
            .any(|pending| matches!(pending, KernelCommand::Replay { .. }))
        {
            // 回放是幂等的整视图重建，在途时用回退投影先把视图对齐，不再排队。
            if !fallback.is_empty() {
                self.state.replay_history(&fallback);
            }
            if let Some(notice) = notice {
                self.state.notice(notice);
            }
            return;
        }
        self.state.set_status(Some("正在重放会话…".to_string()));
        let id = self.send(Command::SessionEvents(SessionEventsParams {
            limit: None,
            before_event_id: None,
        }));
        self.pending_commands
            .insert(id, KernelCommand::Replay { fallback, notice });
    }

    /// 启动时用内核的提示历史给输入框回看打底：把多个会话的 user 消息串成一条时间线。
    ///
    /// 内核 `session.history` 返回按时间倒序的去重结果（最多 100 条）；输入框约定
    /// 旧 → 新，反转后交给 [`Composer::seed_history`]。失败只影响上键回看，不阻断启动。
    pub fn seed_composer_history(&mut self) -> Result<usize, String> {
        let entries = self.command_session_history("", 100)?;
        let count = entries.len();
        let texts: Vec<String> = entries
            .into_iter()
            .rev()
            .map(|entry| entry.display)
            .collect();
        self.state.composer.seed_history(texts);
        Ok(count)
    }

    /// 提示历史（`/history`）：只读展示，不注入模型上下文。
    pub(crate) fn command_session_history(
        &mut self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<PromptHistoryEntry>, String> {
        let params = SessionHistoryParams {
            query: query.to_string(),
            limit: session_limit(limit),
        };
        let result = self.session_request(Command::SessionHistory(params))?;
        let items = result
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        items
            .iter()
            .map(|value| {
                PromptHistoryEntry::from_dict(value).map_err(|error| error.message().to_string())
            })
            .collect()
    }

    /// 把宿主产生的文本作为 assistant 消息注入内核上下文（`/review` 的报告）。
    pub(crate) fn command_session_append(&mut self, content: &str) -> Result<bool, String> {
        let params = SessionAppendParams {
            role: "assistant".to_string(),
            content: content.to_string(),
        };
        let result = self.session_request(Command::SessionAppend(params))?;
        Ok(result
            .get("appended")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// 下发一条 `session.settings`：设置面板与命令层共用同一条热更新路径。
    pub(super) fn push_session_settings_raw(&mut self, params: SessionSettingsParams) {
        if params.model.is_none() && params.compaction.is_none() {
            return;
        }
        let id = self.send(Command::SessionSettings(Box::new(params)));
        // 命令层不跟踪内生推包的拒绝：设置面板自己会记（见 `settings_request`）。
        let _ = id;
    }
}

fn model_menu_items(
    channels: &[ChannelConfig],
    catalog_key: &str,
    profile: &str,
    model: &str,
) -> Vec<ModelMenuItem> {
    let available = channels.iter().filter(|c| {
        c.enabled && !c.key.trim().is_empty() && !c.model_id.trim().is_empty()
    });
    let current = if catalog_key.is_empty() {
        let mut matches = available.clone().filter(|c| {
            c.model_id == model && (profile.is_empty() || c.profile_id == profile)
        });
        let first = matches.next();
        first.filter(|_| matches.next().is_none()).map(|c| c.key.as_str())
    } else {
        Some(catalog_key)
    };
    available
        .map(|channel| {
            let mut detail = format!("{}/{}", channel.profile_id, channel.model_id);
            if channel.key != channel.name {
                detail = format!("{} · {detail}", channel.key);
            }
            ModelMenuItem {
                selection: channel.key.clone(),
                label: channel.name.clone(),
                detail,
                is_current: current == Some(channel.key.as_str()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(
        key: &str,
        name: &str,
        profile: &str,
        model_id: &str,
        enabled: bool,
    ) -> ChannelConfig {
        ChannelConfig {
            key: key.to_string(),
            name: name.to_string(),
            profile_id: profile.to_string(),
            provider: "openai".to_string(),
            protocol: "openai_chat_completions".to_string(),
            base_url: "https://example.invalid/v1".to_string(),
            api_key: String::new(),
            model_id: model_id.to_string(),
            enabled,
            user_agent: String::new(),
        }
    }

    #[test]
    fn menu_items_disambiguate_same_name_across_channels() {
        let channels = vec![
            channel(
                "deepseek-a",
                "DeepSeek",
                "profile-a",
                "deepseek-chat",
                true,
            ),
            channel(
                "deepseek-b",
                "DeepSeek",
                "profile-b",
                "deepseek-chat",
                true,
            ),
            channel(
                "deepseek-off",
                "DeepSeek",
                "profile-c",
                "deepseek-chat",
                false,
            ),
        ];
        let items = model_menu_items(&channels, "deepseek-b", "", "deepseek-chat");
        assert_eq!(items.len(), 2, "只列出启用渠道");
        assert_eq!(items[0].selection, "deepseek-a");
        assert_eq!(items[1].selection, "deepseek-b");
        assert!(items.iter().all(|item| item.label == "DeepSeek"));
        assert_ne!(items[0].detail, items[1].detail, "同名跨渠道展示不同区分信息");
        assert!(items[0].detail.contains("deepseek-a · profile-a/deepseek-chat"));
        assert!(items[1].detail.contains("deepseek-b · profile-b/deepseek-chat"));
        assert!(!items[0].is_current);
        assert!(items[1].is_current, "按 catalog_key 精确定位当前项");
    }

    #[test]
    fn current_item_falls_back_to_profile_and_model() {
        let channels = vec![
            channel(
                "deepseek-a",
                "DeepSeek",
                "profile-a",
                "deepseek-chat",
                true,
            ),
            channel(
                "deepseek-b",
                "DeepSeek",
                "profile-b",
                "deepseek-chat",
                true,
            ),
        ];

        let items = model_menu_items(&channels, "", "profile-b", "deepseek-chat");
        assert!(!items[0].is_current);
        assert!(items[1].is_current, "无 catalog_key 时按 profile + model_id 定位");

        let ambiguous = model_menu_items(&channels, "", "", "deepseek-chat");
        assert!(
            ambiguous.iter().all(|item| !item.is_current),
            "没有 profile 且存在同名跨渠道时不能错误高亮某一条"
        );

        let single = vec![channel(
            "alpha-main",
            "alpha-main",
            "profile-alpha",
            "alpha-large",
            true,
        )];
        let items = model_menu_items(&single, "", "", "alpha-large");
        assert!(items[0].is_current, "唯一命中时仍可定位 legacy 当前模型");
        assert_eq!(items[0].detail, "profile-alpha/alpha-large");
    }

    #[test]
    fn disabled_or_missing_channels_produce_empty_menu_items() {
        assert!(model_menu_items(&[], "", "", "m").is_empty());
        let disabled = vec![channel(
            "off",
            "Off",
            "profile-off",
            "m",
            false,
        )];
        assert!(model_menu_items(&disabled, "", "", "m").is_empty());
    }
}
