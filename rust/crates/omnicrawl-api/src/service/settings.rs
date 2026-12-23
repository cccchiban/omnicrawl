//! 由 `service.rs` 按职责拆出，语义未变。

use super::*;
use omnicrawl_config::core::settings::load_settings_snapshot;
use omnicrawl_config::toml::{Table as TomlTable, Value as TomlValue};

impl AgentService {
        /// 审查配置的热应用：外部改 `config.toml` / `decision_models.toml` 后即时换掉运行期。
        ///
        /// 覆盖 `[approval] mode`、`review_model` 与 `[decision_models.features] tool_call_review`
        /// 及默认决策渠道；与设置端点写盘后的效果同源，区别只是配置来自文件而不是请求。
        /// 读取失败时保留现有运行期并留待下一次轮询重试（不 accept），避免一次瞬时读失败把审查降级。
        pub(super) fn apply_review_config(&self, runner: &mut TurnRunner) {
            let env = &self.options.env;
            let Ok(mut watch) = self.review_watch.lock() else {
                return;
            };
            let Some(change) = watch.poll(env) else {
                return;
            };
            let review = if change.rebuild_runtime {
                match load_llm_config(env) {
                    Ok(llm) => Some(build_review_options(&llm, env)),
                    Err(error) => {
                        eprintln!("[api] 审查配置读取失败，沿用当前审查运行期：{error}");
                        return;
                    }
                }
            } else {
                None
            };
            let approval = change
                .approval_mode
                .as_deref()
                .and_then(runtime_approval_mode);
            let rebuild_runtime = change.rebuild_runtime;
            let approval_from_file = change.approval_mode.is_some();
            if let Some(options) = review.as_ref() {
                runner.set_review(options.clone());
            }
            if let Some(mode) = approval {
                runner.set_approval_mode(mode);
            }
            watch.accept();
            // 先放掉探测器锁再同步重起模板：锁顺序与 `set_runtime_approval_mode` 保持一致
            // （那个入口的顺序是 runner → spawner → watch）。
            drop(watch);
            // 重起内核（切换会话 / 工作区）会按 `spawner.runner` 重建运行器：不同步就会退回旧配置。
            if let Ok(mut spawner) = self.spawner.lock() {
                if let Some(spawner) = spawner.as_mut() {
                    if let Some(options) = review {
                        spawner.runner.review = options;
                    }
                    if let Some(mode) = approval {
                        spawner.runner.approval = mode;
                    }
                }
            }
            let mut applied: Vec<&str> = Vec::new();
            if rebuild_runtime {
                applied.push("审查运行期");
            }
            if approval_from_file {
                applied.push("审批模式");
            }
            if !applied.is_empty() {
                eprintln!("[api] 审查配置已热应用：{}。", applied.join("、"));
            }
        }

        pub fn native_vision_enabled(&self) -> bool {
            self.native_vision.load(Ordering::Relaxed)
        }

        /// 当前模型：启动值，或最近一次运行期切换后的值。
        pub fn current_model(&self) -> String {
            self.model
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }

        /// 运行期切换成功后同步当前模型。
        pub(super) fn set_current_model(&self, model: &str) {
            if let Ok(mut guard) = self.model.lock() {
                *guard = model.to_string();
            }
        }

        /// 审批模式取 `config.toml` 当前值；读不到时退到启动时解析的结果。
        pub fn approval_mode(&self) -> String {
            match load_approval_mode(&self.options.env, None) {
                Ok(mode) => mode,
                Err(_) => match self.options.approval {
                    ApprovalMode::Auto => "auto".to_string(),
                    ApprovalMode::Review => "review".to_string(),
                    ApprovalMode::Manual => "manual".to_string(),
                },
            }
        }

        /// 推理强度取 `config.toml` 当前值；空值与缺失统一报 `none`。
        pub fn reasoning_effort(&self) -> String {
            let effort = load_llm_config(&self.options.env)
                .map(|config| config.reasoning_effort)
                .unwrap_or_default();
            let effort = effort.trim();
            if effort.is_empty() {
                "none".to_string()
            } else {
                effort.to_string()
            }
        }

        /// `GET /runtime` 的响应体。
        pub fn runtime_snapshot(&self) -> Value {
            json!({
                "workspace_root": self.workspace_root().to_string_lossy(),
                "session_id": self.current_session_id(),
                "model": self.current_model(),
                "reasoning_effort": self.reasoning_effort(),
                "approval_mode": self.approval_mode(),
                "active_run_id": self.store.active_run_id(),
            })
        }

        /// 替换顾问运行期配置并重建工具表（连接器 `/advisor`）。
        ///
        /// 与 TUI 的 `command_apply_advisor_config` 同义：写盘由命令处理器负责，这里只把新配置
        /// 映射成运行期选项再重建工具表，让 advisor 工具即时出现/消失。
        pub fn apply_advisor_config(
            &self,
            config: &omnicrawl_config::features::advisor::AdvisorConfig,
        ) -> Result<(), ApiError> {
            let environment = self.options.env.clone();
            let mut registry_options = self.current_registry_options();
            let previous = registry_options.advisor.clone();
            let mut advisor = previous.clone();
            advisor.enabled = config.enabled && !config.model_key.trim().is_empty();
            advisor.effort = config.effort.clone();
            advisor.disabled_for_models = config.disabled_for_models.clone();
            match omnicrawl_config::models::channels::load_channel_configuration(
                &environment,
                None,
                None,
            )
            .ok()
            .and_then(|channels| {
                channels
                    .channels
                    .into_iter()
                    .find(|channel| channel.key == config.model_key)
            }) {
                Some(channel) => {
                    advisor.model = channel.model_id.clone();
                    advisor.base_url = if channel.base_url.trim().is_empty() {
                        self.options.model.base_url.clone()
                    } else {
                        channel.base_url.clone()
                    };
                    // 顾问凭据只认渠道里的明文密钥（与运行期 `resolve_api_key` 同口径）。
                    advisor.api_key = channel.api_key.clone();
                }
                None => {
                    advisor.model = config.model_key.clone();
                    advisor.base_url = self.options.model.base_url.clone();
                    advisor.api_key = String::new();
                }
            }
            registry_options.advisor = advisor;
            if let Err(error) = self.reload_registry_options(&registry_options, "顾问设置") {
                // 回滚：不能让磁盘是新值、运行期是旧值这种看不见的错配留在进程里。
                let mut rollback = self.current_registry_options();
                rollback.advisor = previous;
                let _ = self.reload_registry_options(&rollback, "顾问回滚");
                return Err(error);
            }
            Ok(())
        }

        /// 运行期下发一次 `session.settings`。
        ///
        /// 内核主循环在跑回合时被占用，`session.settings` 要到回合结束才会被处理，因此
        /// 这里的规约是「对后续回合生效」：
        /// - 没有回合在途：直接下发；`try_lock` 只用来区分「事件泵的短暂持锁」与「回合整段持锁」；
        /// - 回合在途：把这批设置按序挂起，回合收尾（或空闲泵）里补发。
        ///
        /// 以前这里一律回 `kernel_busy`，于是「生成中点一下换模型」只弹一条一闪而过的提示，
        /// 下一轮请求照旧用旧模型——桌面端的「换了模型还在用旧的」正是这条路径。
        pub(super) fn apply_session_settings(&self, params: SessionSettingsParams) -> Result<Value, ApiError> {
            let mut guard = match self.runner.try_lock() {
                Ok(guard) => guard,
                Err(_) => {
                    // 回合整段持锁：挂起，回合收尾补发（同名字段后一条覆盖前一条）。
                    if self.store.ensure_mutation_allowed().is_err() {
                        self.defer_settings(params);
                        return Ok(json!({ "applied": [], "deferred": true }));
                    }
                    // 只是事件泵持锁：等它放开即可，不算「忙」。
                    self.runner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                }
            };
            match guard.as_mut() {
                Some(runner) => runner
                    .apply_session_settings(params, &mut |_| {})
                    .map_err(|message| {
                        ApiError::new(
                            "KERNEL_SETTINGS_FAILED",
                            message,
                            StatusCode::BAD_GATEWAY,
                            None,
                        )
                    }),
                None => Err(ApiError::service_unavailable()),
            }
        }

        /// 把一批运行期设置挂进「回合收尾补发」队列。
        fn defer_settings(&self, params: SessionSettingsParams) {
            match self.pending_settings.lock() {
                Ok(mut queue) => queue.push(params),
                Err(poisoned) => poisoned.into_inner().push(params),
            }
        }

        /// 补发挂起的运行期设置（拿锁版本）；取走即清空，可重复调用。
        pub(super) fn flush_pending_settings(&self) {
            let mut guard = match self.runner.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let Some(runner) = guard.as_mut() else {
                return;
            };
            self.flush_pending_settings_locked(runner);
        }

        /// 补发挂起的运行期设置（调用方已持有运行器锁）。
        ///
        /// 回合线程在放开运行器锁之后调用它：这样「回合在途时换的模型」一定赶在下一次
        /// 提交之前落进内核，不会出现「界面说换了、下一次请求还用旧的」。
        pub(super) fn flush_pending_settings_locked(&self, runner: &mut TurnRunner) {
            // 「交不交图」是宿主侧的判定，不随 `session.settings` 下发：回合在途时换的模型
            // 只能先把值记下，到这里才落到运行器上（下一次提交立刻按新模型决定交不交图）。
            if let Ok(desired) = self.vision_attach.lock() {
                runner.set_attach_vision_images(*desired);
            }
            let pending: Vec<SessionSettingsParams> = {
                let mut queue = match self.pending_settings.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                std::mem::take(&mut *queue)
            };
            if let Ok(mut review) = self.pending_review.lock() {
                if let Some(desired) = review.take() {
                    runner.set_review(desired);
                }
            }
            for params in pending {
                if let Err(detail) = runner.apply_session_settings(params, &mut |_| {}) {
                    // 逐条补发：一条被内核拒掉（例如取值非法）不该吃掉后面那几条。
                    eprintln!("[api] 挂起的运行期设置补发失败：{detail}");
                }
            }
        }

        /// 切换模型：把新模型视图整理成 `session.settings` 下发，成功后同步当前模型。
        ///
        /// 工具声明不下发（切换模型不动工具表）；空字符串按「不改」处理，与协议语义一致。
        pub fn apply_model_switch(&self, llm: &LlmConfig) -> Result<(), ApiError> {
            let settings = SessionModelSettings {
                model: Some(llm.model.clone()),
                options: Some(generation_options(llm)),
                reasoning_effort: non_empty(&llm.reasoning_effort),
                system_prompt: None,
                context_messages: None,
                tools: None,
                context_window_tokens: Some(llm.context_window_tokens),
                provider: non_empty(&llm.provider),
                protocol: non_empty(&llm.protocol),
                base_url: non_empty(&llm.base_url),
                api_key: non_empty(&llm.api_key),
                // 原生视觉随模型走：显式开关保持三态，模型能力单独下发——内核按
                // 「开关优先、未配置看能力」重新判定，不能把启动时那份开关焊死在这里。
                native_vision: llm.native_vision,
                vision_capability: Some(llm.vision_capability.unwrap_or(false)),
                // 淘汰能力不是模型配置的一部分：它是宿主运行期的开关，由 `rebuild_prune` 单独下发。
                ..SessionModelSettings::default()
            };
            // 窗口变了要同步触发阈值：「窗口的百分之几时压缩」是一个配置关系，
            // 只改窗口会留下「新窗口 + 旧阈值」的自相矛盾组合（TUI 侧同样成对下发）。
            let compaction = window_compaction_settings(&self.options, llm.context_window_tokens);
            self.apply_session_settings(SessionSettingsParams {
                model: Some(Box::new(settings)),
                compaction,
            })?;
            self.set_current_model(&llm.model);
            // 宿主侧「交不交图」也必须跟着新模型走：运行器与重起内核用的快照一起更新，
            // 否则新模型看得见图，图片却在 runner 那一层就被拦下了。
            //
            // 运行器的锁可能被整段回合占着，这里只记判定值 + `try_lock`：抢到就当场生效，
            // 抢不到由回合收尾的补发统一落到运行器上（换模型不能为了写一个布尔等一整段生成）。
            let review = build_review_options(llm, &self.options.env);
            self.native_vision.store(native_vision_effective(llm), Ordering::Relaxed);
            let attach = self.native_vision_enabled() || vision_proxy_configured(&self.options.env);
            if let Ok(mut desired) = self.pending_review.lock() {
                *desired = Some(review.clone());
            }
            if let Ok(mut desired) = self.vision_attach.lock() {
                *desired = attach;
            }
            if let Ok(mut guard) = self.runner.try_lock() {
                if let Some(runner) = guard.as_mut() {
                    self.flush_pending_settings_locked(runner);
                }
            }
            if let Ok(mut spawner) = self.spawner.lock() {
                if let Some(spawner) = spawner.as_mut() {
                    spawner.runner.attach_vision_images = attach;
                    spawner.runner.review = review;
                    // 重起内核（切会话 / 切工作区）会按 `spawner.runner` 重建运行器并重新
                    // 握手：只改运行中的那份，换过模型后一重起就退回旧模型与旧窗口
                    // （审批模式与审查运行期早就按同一条路径同步了）。提示词与工具表由握手
                    // 重新装配，这里只换模型、渠道与能力。
                    let prompt = spawner.runner.model.system_prompt.clone();
                    let mut fresh = kernel_model_config(llm, &prompt);
                    fresh.context_messages = spawner.runner.model.context_messages.clone();
                    fresh.tools = spawner.runner.model.tools.clone();
                    fresh.prompt_cache_identity = spawner.runner.model.prompt_cache_identity.clone();
                    spawner.runner.model = fresh;
                }
            }
            Ok(())
        }

        /// 运行期切换推理强度：只写内核生成选项里的这一个键。
        pub fn apply_reasoning_effort(&self, effort: &str) -> Result<(), ApiError> {
            let settings = SessionModelSettings {
                reasoning_effort: Some(effort.to_string()),
                ..SessionModelSettings::default()
            };
            self.apply_session_settings(SessionSettingsParams {
                model: Some(Box::new(settings)),
                compaction: None,
            })?;
            Ok(())
        }

        /// 运行期切换审批模式（下一次工具批次生效；审批由宿主定调）。
        pub fn set_runtime_approval_mode(&self, mode: ApprovalMode) -> Result<(), ApiError> {
            // 与 `apply_session_settings` 同一条判据：回合整段持锁才叫「忙」，事件泵的
            // 短暂持锁等它放开即可——判错一次就是「磁盘改了、内核没改」的错配。
            let mut guard = match self.runner.try_lock() {
                Ok(guard) => guard,
                Err(_) => {
                    if self.store.ensure_mutation_allowed().is_err() {
                        return Err(kernel_busy("生成任务进行中，暂不能切换审批模式。"));
                    }
                    self.runner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                }
            };
            match guard.as_mut() {
                Some(runner) => {
                    runner.set_approval_mode(mode);
                }
                None => return Err(ApiError::service_unavailable()),
            }
            // 重起内核会按 `spawner.runner` 重建运行器；不同步就会退回旧模式。
            if let Ok(mut spawner) = self.spawner.lock() {
                if let Some(spawner) = spawner.as_mut() {
                    spawner.runner.approval = mode;
                }
            }
            // 值已由请求写入磁盘：重取基线，免得下一次轮询把这次改动当成外部变更再应用一遍。
            if let Ok(mut watch) = self.review_watch.lock() {
                watch.baseline(&self.options.env);
            }
            Ok(())
        }

        /// 运行期切换模型：解析选择 → 下发内核 → 写回配置，三处保持同一口径。
        ///
        /// 选择串与 `PUT /models/current` 同语法：`models.toml` 的 key / 别名、`profile/model_id`
        /// 或裸 `model_id`。解析一律走 `apply_model_selection`——它会给自定义条目换上该模型的
        /// 窗口、生成参数与能力位，裸 id 则沿用当前 Profile 的端点与凭据（切换不会替用户
        /// 凭空发明凭据）。
        ///
        /// **必须写盘**：只改运行期时，重启桌面端、切会话或切工作区（都会按配置重新握手）
        /// 就会退回旧模型；设置页与配置栏读的也是磁盘，不写盘等于「切了却不认」。
        /// 顺序是先下发再落盘：落盘失败时把运行期切回原样，不留「磁盘旧、运行期新」的错配。
        pub fn switch_model(&self, model_id: &str) -> Result<String, ApiError> {
            let selection = model_id.trim();
            if selection.is_empty() {
                return Err(ApiError::bad_request("INVALID_MODEL", "模型 ID 不能为空。"));
            }
            let env = self.options.env.clone();
            // 磁盘上的当前视图：裸 model_id 拿它当底（沿用同一 Profile 的端点与凭据）。
            let current = load_llm_config(&env)
                .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
            // 桌面端「模型」栏的候选来自模型发现，是裸 model_id；聚合网关的模型名自带
            // `/`（`doubao/doubao-auto`），直接解析会被当成 `profile=doubao`。先归一成
            // 当前 Profile 的引用，再走同一套解析（见 `qualify_selection`）。
            let qualified = omnicrawl_config::models::llm_multi::qualify_selection(
                &env, &current, selection,
            );
            let next = omnicrawl_config::models::llm_multi::apply_model_selection(
                &env, &current, &qualified,
            )
            .map_err(|error| ApiError::bad_request("INVALID_MODEL", error.to_string()))?;
            // 回合在途时这一批会挂起、由回合收尾补发，因此这里不会因为「正在生成」而丢切换。
            self.apply_model_switch(&next)?;
            // 落盘用「解析出来的那份视图」而不是原始选择串：裸 model_id 的 Profile 是推断
            // 出来的（沿用当前 Profile），交给 `save_llm_model` 重新猜一遍可能猜到另一个
            // Profile，结果就是「磁盘指向 A 渠道、运行期还在 B 渠道」。
            if let Err(error) = persist_model_selection(&env, &next, &qualified) {
                // 落盘失败：运行期不能停在新模型上，否则「磁盘旧、运行期新」重启就回退。
                let _ = self.apply_model_switch(&current);
                return Err(ApiError::bad_request(
                    "INVALID_SETTING",
                    format!("切换模型失败，已保持原模型：{}", error.message()),
                ));
            }
            Ok(self.current_model())
        }

    /// 设置面板的通用快照：`config.toml` 全部段，逐层摊平成「段 → 键 → 值」。
    ///
    /// 这一层只负责「把配置如实铺开并脱敏」，不做语义解释：段的顺序、中文标签、
    /// 哪些键该给下拉框，都是界面的判断。TUI 那 24 页设置里凡是纯配置页的，
    /// 桌面都靠这一份快照画出来，不必为每个字段单独开接口。
    pub fn settings_sections(&self) -> Result<Value, ApiError> {
        let snapshot = load_settings_snapshot(&self.options.env, None)
            .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
        let mut sections: Vec<(String, Value)> = Vec::new();
        for key in SETTINGS_SECTION_ORDER {
            if let Some(value) = snapshot.get(*key) {
                sections.push(((*key).to_string(), flatten_section(value)));
            }
        }
        // 顺序表之外的自定义段照原样排在后面，免得用户手写的段在界面里消失。
        let mut others: Vec<&String> = snapshot.keys().collect();
        others.sort();
        for key in others {
            if SETTINGS_SECTION_ORDER.contains(&key.as_str()) {
                continue;
            }
            sections.push((key.clone(), flatten_section(&snapshot[key])));
        }
        Ok(json!({
            "sections": sections
                .into_iter()
                .map(|(key, rows)| json!({"key": key, "rows": rows}))
                .collect::<Vec<Value>>(),
        }))
    }

    /// 通用写回：段 + 点分键 + 值。类型必须与现值同族（整数可写进浮点叶子）。
    ///
    /// 写盘后按新配置重建工具表，让 `[tools]` 这类开关立刻生效；其余段由内核在下次
    /// 请求或下次启动时读取，与 TUI 写盘后的行为一致。
    pub fn set_setting_leaf(
        &self,
        section: &str,
        key: &str,
        value: Value,
    ) -> Result<Value, ApiError> {
        self.ensure_mutation_allowed()?;
        let env = self.options.env.clone();
        let current = load_settings_snapshot(&env, None)
            .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
        let existing = lookup_leaf(&current, section, key);
        let toml_value = match value {
            // `skills.resident_skills` 在界面上是一条「a、b」文本，但配置里必须是数组。
            // 通用路径只在「现值已经是数组」时才拆开：键还不存在（用户第一次填）时
            // 会写成字符串，下一次读取就按类型报错，等于把配置写坏。
            Value::String(text) if list_setting_keys(section, key) => {
                Some(TomlValue::Array(split_list_text(&text)))
            }
            value => to_toml_value(value, existing),
        }
        .ok_or_else(|| {
            ApiError::bad_request("INVALID_SETTING", format!("配置项 {section}.{key} 的值无法识别。"))
        })?;
        if toml_value.is_secret_placeholder() && existing.is_some() {
            return Err(ApiError::bad_request(
                "INVALID_SETTING",
                "凭据没有改动，不需要写回。",
            ));
        }
        let reload_tools = matches!(section, "tools" | "memory" | "worklog" | "memory_embedding" | "memory_rerank"
            | "advisor" | "computer_use" | "image_gen" | "web_search" | "fetcher" | "tls_resumption" | "sandbox");
        let review_model = if section == "approval" && key == "codex_auto_review" {
            if !matches!(toml_value, TomlValue::Boolean(_)) {
                return Err(ApiError::bad_request("INVALID_SETTING", "自动审查开关必须是布尔值。"));
            }
            Some(load_llm_config(&env)
                .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?)
        } else { None };
        omnicrawl_config::core::settings::save_setting_leaf(
            &env, section, key, toml_value.clone(), None,
        )
        .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
        if reload_tools {
            if let Err(error) = self.reload_configured_tools() {
                use omnicrawl_config::core::runtime::{load_config_data, save_config_data};
                let mut latest = load_config_data(&env, None)
                    .map_err(|_| ApiError::bad_request("ROLLBACK_FAILED", "热更新失败，无法读取配置以恢复原值。"))?;
                if lookup_leaf(&latest, section, key) == Some(&toml_value) {
                    let mut table = &mut latest;
                    for part in std::iter::once(section).chain(key.split('.').take(key.matches('.').count())) {
                        let Some(TomlValue::Table(child)) = table.get_mut(part) else { return Err(error) };
                        table = child;
                    }
                    let leaf = key.rsplit('.').next().unwrap_or(key);
                    match existing {
                        Some(value) => { table.insert(leaf.into(), value.clone()); }
                        None => { table.remove(leaf); }
                    }
                    save_config_data(&env, &latest, None)
                        .map_err(|_| ApiError::bad_request("ROLLBACK_FAILED", "热更新失败，配置原值未能恢复。"))?;
                }
                return Err(error);
            }
        }
        // `[llm]` 段（当前模型 / active_model / Profile 凭据与地址）：内核整段回合都按
        // 握手时的模型配置发请求，不会自己去读盘。改完不推一次，前台请求就还用旧模型。
        if section == "llm" {
            self.apply_current_model_from_disk();
        }
        if let Some(llm) = review_model {
            let review = build_review_options(&llm, &env);
            if let Ok(mut guard) = self.runner.lock() {
                if let Some(runner) = guard.as_mut() {
                    runner.set_review(review.clone());
                }
            }
            if let Ok(mut guard) = self.spawner.lock() {
                if let Some(spawner) = guard.as_mut() {
                    spawner.runner.review = review;
                }
            }
        }
        // `[skills]` 段：常驻 Skill 与额外路径进的是每轮都带的上下文消息，写完要重建
        // 一次提示词装配。生成中拿不到运行器锁时当场放弃（下次重建会带新配置），
        // 不把「已写入」变成错误——配置确实已经落盘了。
        if section == "skills" {
            let mode = self.active_mode();
            let _ = self.rebuild_prompt(&mode);
        }
        self.settings_sections()
    }

    /// 沙盒状态说明：配置意图（开没开、哪种模式、网络策略）与本机实际能做到什么。
    ///
    /// 对应 `/sandbox` 查询命令的输出，但只保留「配置 → 能力」这两层事实：宿主侧的
    /// 能力探测要运行器，API 侧没有 `CommandAgent` 那层抽象，就不在这里假装有。
    pub fn sandbox_status(&self) -> Result<String, ApiError> {
        let config = omnicrawl_config::features::sandbox::load_sandbox_config(&self.options.env, None)
            .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
        let mut lines = vec![config.status_line()];
        if config.enabled {
            lines.push(format!(
                "可写：工作区 + `.agent_tmp`{}",
                if config.writable.is_empty() {
                    String::new()
                } else {
                    format!(" + {}", config.writable.join("、"))
                }
            ));
            if !config.readable.is_empty() {
                lines.push(format!("额外可读：{}", config.readable.join("、")));
            }
            if !config.net_allow.is_empty() {
                lines.push(format!("网络白名单：{}", config.net_allow.join("、")));
            }
            if !config.net_deny.is_empty() {
                lines.push(format!("网络黑名单：{}", config.net_deny.join("、")));
            }
            if config.read_only {
                lines.push("只读档：工作区只读（仅 `.agent_tmp` 与沙盒临时目录可写）".to_string());
            }
            if !config.deny.is_empty() {
                lines.push(format!(
                    "拒绝访问（优先级最高）：{}",
                    config.deny.join("、")
                ));
            }
            if config.net_policy != omnicrawl_config::features::sandbox::NetPolicy::Offline {
                lines.push(format!(
                    "网络限制：SOCKS5 {}，私网/链路本地目标{}",
                    if config.net_socks5 { "已开启" } else { "已关闭" },
                    if config.net_allow_private {
                        "允许（allow_private = true）"
                    } else {
                        "默认拒绝"
                    }
                ));
            }
            lines.push(
                "改开 / 关 / 模式 / 网络策略：翻下面的 `enabled`、`mode`、`net.policy` 三项即时落盘。"
                    .to_string(),
            );
        }
        Ok(lines.join("\n"))
    }

    /// 结构化清单：字段表 + 一份清单的当前内容（模型 / 渠道 / 向量 / 重排序 / 决策 / TTS）。
    ///
    /// 这几样是「对象」而不是键值叶子：一条十来个字段、能增能删、能指定当前用哪条。
    /// 界面拿这份载荷画表单即可，不必为每一样单独开一组字段定义。
    pub fn entity_view(&self, collection: &str) -> Result<Value, ApiError> {
        let collection = parse_collection(collection)?;
        let view = omnicrawl_config::entities::load(&self.options.env, collection)
            .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
        Ok(entity_payload(collection, view))
    }

    /// 新增或改一条实体，返回写回后的整份清单。
    pub fn save_entity(
        &self,
        collection: &str,
        original: Option<&str>,
        values: BTreeMap<String, String>,
    ) -> Result<Value, ApiError> {
        let collection = parse_collection(collection)?;
        self.ensure_mutation_allowed()?;
        self.update_tool_entity(collection, || {
            omnicrawl_config::entities::upsert(&self.options.env, collection, original, &values)
        })?;
        // 改的可能是「当前模型」自己（模型 id / 渠道 / 窗口）：运行期跟着磁盘走一次。
        if matches!(
            collection,
            omnicrawl_config::entities::Collection::Models
                | omnicrawl_config::entities::Collection::Channels
        ) {
            self.apply_current_model_from_disk();
        }
        self.entity_view(collection.key())
    }

    /// 删一条实体（TTS 服务商固定三家，不允许删）。
    pub fn delete_entity(&self, collection: &str, key: &str) -> Result<Value, ApiError> {
        let collection = parse_collection(collection)?;
        self.ensure_mutation_allowed()?;
        self.update_tool_entity(collection, || {
            omnicrawl_config::entities::remove(&self.options.env, collection, key)
        })?;
        self.entity_view(collection.key())
    }

    /// 把某一条设成当前（默认渠道 / 当前模型 / 当前 TTS 服务商）。
    pub fn activate_entity(&self, collection: &str, key: &str) -> Result<Value, ApiError> {
        let collection = parse_collection(collection)?;
        self.ensure_mutation_allowed()?;
        self.update_tool_entity(collection, || {
            omnicrawl_config::entities::activate(&self.options.env, collection, key)
        })?;
        // 模型 / 渠道的「设为当前」就是在换模型：磁盘已经是新值，运行期必须跟上。
        // 只写盘的话，前台请求会继续用旧模型，直到重起内核才认（桌面端「设为当前」
        // 之后仍然走旧模型就是这个原因）。其他清单（向量 / 重排 / TTS）不碰模型。
        if matches!(
            collection,
            omnicrawl_config::entities::Collection::Models
                | omnicrawl_config::entities::Collection::Channels
        ) {
            self.apply_current_model_from_disk();
        }
        self.entity_view(collection.key())
    }

    /// 磁盘上的当前模型 → 运行期（不写盘）。
    ///
    /// 给「磁盘已经改好、只差让内核认」的入口用：`设为当前`、以及配置栏直接改 `[llm]`。
    /// 读不到或解析不出来时保留现有运行期并告警——用户可能正改到一半（缺 Key、Profile 未落）。
    fn apply_current_model_from_disk(&self) {
        let env = self.options.env.clone();
        match load_llm_config(&env) {
            Ok(llm) => {
                if let Err(error) = self.apply_model_switch(&llm) {
                    eprintln!("[api] 配置里的当前模型未能应用到运行期：{}", error.message);
                }
            }
            Err(error) => {
                eprintln!("[api] 配置里的当前模型读不出来，运行期保持原样：{error}");
            }
        }
    }
}

/// 设置页认为值得单独列出的配置段（顺序就是界面顺序）。
///
/// 只列 `config.toml` 里的段：`models.toml` / `subagents.toml` 之外的独立文件
/// （模型目录、渠道、决策模型）各有专门入口，不在这里重复展开。
const SETTINGS_SECTION_ORDER: &[&str] = &[
    "llm",
    "approval",
    "tools",
    "background",
    "context_compaction",
    "suggestion",
    "skills",
    "advisor",
    "tool_output_compression",
    "web_search",
    "fetcher",
    "vision",
    "image_gen",
    "computer_use",
    "tts",
    "tts_cloud",
    "run_guard",
    "agent_workspace",
    "desensitization",
    "memory",
    "worklog",
    "subagents",
    "sandbox",
    "mcp",
    "ui",
];

/// 段 → 行列表；嵌套表用点分键摊平，数组原样成一格。
fn flatten_section(value: &TomlValue) -> Value {
    let TomlValue::Table(table) = value else {
        return json!([]);
    };
    let mut rows: Vec<Value> = Vec::new();
    flatten_table(table, "", 0, &mut rows);
    Value::Array(rows)
}

fn flatten_table(table: &TomlTable, prefix: &str, depth: usize, rows: &mut Vec<Value>) {
    let mut keys: Vec<&String> = table.keys().collect();
    keys.sort();
    for key in keys {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match &table[key] {
            TomlValue::Table(nested) if depth < 2 => flatten_table(nested, &path, depth + 1, rows),
            TomlValue::Table(nested) => {
                // 第三层以下不再展开：数组表（渠道清单之类）本来就没有单值可编辑。
                rows.push(json!({
                    "key": path,
                    "kind": "table",
                    "value": format!("{} 项", nested.len()),
                    "secret": false,
                }));
            }
            leaf => rows.push(json!({
                "key": path,
                "kind": leaf_kind(leaf),
                "value": display_leaf(&path, leaf),
                "secret": is_secret_key(&path),
            })),
        }
    }
}

fn leaf_kind(value: &TomlValue) -> &'static str {
    match value {
        TomlValue::Boolean(_) => "bool",
        TomlValue::Integer(_) => "int",
        TomlValue::Float(_) => "float",
        TomlValue::String(_) => "string",
        TomlValue::Array(_) => "array",
        TomlValue::Datetime(_) => "datetime",
        TomlValue::Table(_) => "table",
    }
}

fn is_secret_key(path: &str) -> bool {
    let tail = path.rsplit('.').next().unwrap_or(path);
    matches!(
        tail,
        "api_key" | "token" | "secret" | "password" | "access_token" | "app_secret"
    )
}

/// 凭据一律脱敏：界面只需要知道「这里配了/没配」，不需要看到明文。
fn display_leaf(path: &str, value: &TomlValue) -> Value {
    if is_secret_key(path) {
        return match value {
            TomlValue::String(text) if !text.trim().is_empty() => json!("******"),
            _ => json!(""),
        };
    }
    match value {
        TomlValue::String(text) => json!(text),
        TomlValue::Integer(number) => json!(number),
        TomlValue::Float(number) => json!(number),
        TomlValue::Boolean(flag) => json!(flag),
        TomlValue::Datetime(time) => json!(time.to_string()),
        TomlValue::Array(items) => json!(items
            .iter()
            .map(|item| match item {
                TomlValue::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<String>>()),
        TomlValue::Table(_) => json!(""),
    }
}

/// JSON 值 → TOML 叶子；`existing` 只用来决定数字写整数还是浮点。
fn to_toml_value(value: Value, existing: Option<&TomlValue>) -> Option<TomlValue> {
    match value {
        Value::Bool(flag) => Some(TomlValue::Boolean(flag)),
        Value::String(text) => {
            if let Some(TomlValue::Integer(_)) = existing {
                return text.trim().parse::<i64>().ok().map(TomlValue::Integer);
            }
            if let Some(TomlValue::Float(_)) = existing {
                return text.trim().parse::<f64>().ok().map(TomlValue::Float);
            }
            if let Some(TomlValue::Boolean(_)) = existing {
                return match text.trim() {
                    "true" => Some(TomlValue::Boolean(true)),
                    "false" => Some(TomlValue::Boolean(false)),
                    _ => None,
                };
            }
            // 列表字段（`skills.extra_paths`、`sandbox.fs.writable` 等）在界面上是一条
            // 「a、b」文本；写回时拆成字符串数组。若照原样写成字符串，下一次读取会
            // 按类型校验失败，等于把配置写坏。
            if let Some(TomlValue::Array(_)) = existing {
                return Some(TomlValue::Array(split_list_text(&text)));
            }
            Some(TomlValue::String(text))
        }
        Value::Number(number) => {
            if matches!(existing, Some(TomlValue::Float(_))) {
                number.as_f64().map(TomlValue::Float)
            } else {
                number.as_i64().map(TomlValue::Integer)
            }
        }
        Value::Array(items) => Some(TomlValue::Array(
            items
                .into_iter()
                .filter_map(|item| item.as_str().map(|text| TomlValue::String(text.to_string())))
                .collect(),
        )),
        _ => None,
    }
}

/// 「a、b」或换行分隔的文本 → 字符串数组。
///
/// 与桌面端 `render_value` 的「、」拼接对齐；空文本给空数组，用来清空列表字段。
fn split_list_text(text: &str) -> Vec<TomlValue> {
    text.split(['、', '\n', '\r'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| TomlValue::String(item.to_string()))
        .collect()
}

/// 界面上按「a、b」文本编辑、但配置里必须是数组的键。
///
/// 目前只有常驻 Skill 列表：键首次写入时现值为空，通用路径会把文本写成字符串。
fn list_setting_keys(section: &str, key: &str) -> bool {
    matches!((section, key), ("skills", "resident_skills"))
}

fn lookup_leaf<'a>(data: &'a TomlTable, section: &str, key: &str) -> Option<&'a TomlValue> {
    let mut current = data.get(section)?;
    for part in key.split('.') {
        current = match current {
            TomlValue::Table(table) => table.get(part)?,
            _ => return None,
        };
    }
    Some(current)
}

/// 脱敏占位符：写回时若还是这个字符串，说明用户没改凭据，不该把星号写进配置。
trait SecretPlaceholder {
    fn is_secret_placeholder(&self) -> bool;
}

impl SecretPlaceholder for TomlValue {
    fn is_secret_placeholder(&self) -> bool {
        matches!(self, TomlValue::String(text) if text == "******")
    }
}

/// 把一次已解析的模型选择写回配置（`switch_model` 与「设为当前」共用）。
///
/// - 旧式单模型（`model_source == "legacy"`）：写 `[llm] model`；
/// - 其余：写 `[llm.active_model]`，`source` / `key` / `profile` / `model_id` 全部取解析结果，
///   保证下次握手读出来的就是刚下发的那一份。
fn persist_model_selection(
    env: &ConfigEnvironment,
    next: &LlmConfig,
    selection: &str,
) -> Result<std::path::PathBuf, omnicrawl_config::ConfigError> {
    use omnicrawl_config::models::llm::ActiveModelRef;
    if next.model_source == "legacy" {
        return omnicrawl_config::models::model_catalog::save_llm_model(env, selection, None);
    }
    // 有 `catalog_key` 才是 models.toml 里的自定义条目；裸 model_id 一律按 detected 落盘
    // （`apply_model_selection` 的裸 id 分支会保留上一份的 `model_source`，不能直接照抄）。
    let source = if next.catalog_key.is_empty() {
        "detected"
    } else {
        "custom"
    };
    let reference = ActiveModelRef {
        source: source.to_string(),
        key: next.catalog_key.clone(),
        profile: next.profile_id.clone(),
        model_id: next.model.clone(),
        protocol: next.protocol.clone(),
    };
    omnicrawl_config::models::llm::save_active_model_ref(env, &reference, None)
}

/// 清单名 → 枚举；认不出就当请求写错。
fn parse_collection(name: &str) -> Result<omnicrawl_config::entities::Collection, ApiError> {
    omnicrawl_config::entities::Collection::parse(name).ok_or_else(|| {
        ApiError::bad_request(
            "INVALID_COLLECTION",
            format!("没有名为 {name} 的清单：models / channels / embeddings / rerank / decisions / tts。"),
        )
    })
}

/// 一份清单 → 载荷：字段表（给界面画表单）+ 行（按字段顺序给值）。
fn entity_payload(
    collection: omnicrawl_config::entities::Collection,
    view: omnicrawl_config::entities::EntityView,
) -> Value {
    use omnicrawl_config::entities::FieldKind;
    let fields: Vec<Value> = collection
        .fields()
        .iter()
        .map(|spec| {
            let (kind, options) = match spec.kind {
                FieldKind::Text => ("text", Vec::new()),
                FieldKind::Secret => ("secret", Vec::new()),
                FieldKind::Bool => ("bool", vec!["true".to_string(), "false".to_string()]),
                FieldKind::Int => ("int", Vec::new()),
                FieldKind::Float => ("float", Vec::new()),
                FieldKind::Choice(options) => (
                    "choice",
                    options.iter().map(|item| (*item).to_string()).collect(),
                ),
            };
            json!({
                "key": spec.key,
                "label": spec.label,
                "kind": kind,
                "hint": spec.hint,
                "options": options,
            })
        })
        .collect();
    let rows: Vec<Value> = view
        .rows
        .iter()
        .map(|row| {
            json!({
                "key": row.key,
                "group": row.group,
                "title": row.title,
                "active": row.active,
                "values": row.values,
            })
        })
        .collect();
    json!({
        "collection": collection.key(),
        "label": collection.label(),
        "note": view.note,
        "allows_new": collection.allows_new(),
        "allows_delete": collection.allows_delete(),
        "fields": fields,
        "rows": rows,
    })
}

#[cfg(test)]
mod tests {
    use super::{list_setting_keys, split_list_text, to_toml_value};
    use omnicrawl_config::toml::Value as TomlValue;
    use serde_json::json;

    #[test]
    fn list_text_splits_on_ideographic_comma_and_newlines() {
        assert_eq!(
            split_list_text("D:\\skills、D:\\team-skills"),
            vec![
                TomlValue::String("D:\\skills".to_string()),
                TomlValue::String("D:\\team-skills".to_string()),
            ]
        );
        assert_eq!(
            split_list_text("a\n b \r\n"),
            vec![
                TomlValue::String("a".to_string()),
                TomlValue::String("b".to_string()),
            ]
        );
        assert!(split_list_text("  ").is_empty());
    }

    #[test]
    fn string_written_to_an_array_leaf_stays_an_array() {
        let existing = TomlValue::Array(vec![TomlValue::String("old".to_string())]);
        let written = to_toml_value(json!("a、b"), Some(&existing));
        assert_eq!(
            written,
            Some(TomlValue::Array(vec![
                TomlValue::String("a".to_string()),
                TomlValue::String("b".to_string()),
            ]))
        );
        // 别的叶子仍是字符串，列表规则不能外溢到普通字段。
        assert_eq!(
            to_toml_value(json!("plain"), Some(&TomlValue::String("old".to_string()))),
            Some(TomlValue::String("plain".to_string()))
        );
    }

    #[test]
    fn list_setting_keys_cover_the_resident_skill_list() {
        // 首次写入（现值不存在）也必须落到数组上，否则读配置时会按类型报错。
        assert!(list_setting_keys("skills", "resident_skills"));
        assert!(!list_setting_keys("skills", "extra_paths"));
        assert!(!list_setting_keys("skills", "resident_skill"));
        assert!(!list_setting_keys("suggestion", "skills"));
        let written = split_list_text("kimi-docx、ego-browser");
        assert_eq!(written.len(), 2);
        // 清空列表＝写空数组（`[skills] resident_skills = []`）。
        assert!(split_list_text("").is_empty());
    }
}
