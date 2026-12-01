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
        /// 内核主循环在跑回合时被占用，`session.settings` 要到回合结束才会被处理，因此这里用
        /// `try_lock` 快速失败而不是排队等待——否则 HTTP 请求会挂住整段生成时间。
        pub(super) fn apply_session_settings(&self, params: SessionSettingsParams) -> Result<Value, ApiError> {
            let mut guard = self
                .runner
                .try_lock()
                .map_err(|_| kernel_busy("生成任务进行中，暂不能下发运行期设置。"))?;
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
            let attach = native_vision_effective(llm) || vision_proxy_configured(&self.options.env);
            if let Ok(mut guard) = self.runner.lock() {
                if let Some(runner) = guard.as_mut() {
                    runner.set_attach_vision_images(attach);
                }
            }
            if let Ok(mut spawner) = self.spawner.lock() {
                if let Some(spawner) = spawner.as_mut() {
                    spawner.runner.attach_vision_images = attach;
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
            let mut guard = self
                .runner
                .try_lock()
                .map_err(|_| kernel_busy("生成任务进行中，暂不能切换审批模式。"))?;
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

        /// 运行期切换模型：从配置里取当前 `LlmConfig`，只换模型身份与端点，再走 `apply_model_switch`。
        ///
        /// 端点来源优先级：`[channels]` 里同 `model_id` 且启用的渠道 → 保持当前端点不变。
        /// 找不到渠道时不改 `base_url`/`api_key`，让「同一个网关下的另一个模型」这种常见用法
        /// 直接可用；这也意味着切换不会替用户凭空发明凭据。
        pub fn switch_model(&self, model_id: &str) -> Result<String, ApiError> {
            let id = model_id.trim();
            if id.is_empty() {
                return Err(ApiError::bad_request("INVALID_MODEL", "模型 ID 不能为空。"));
            }
            self.ensure_mutation_allowed()?;
            let env = self.options.env.clone();
            let mut llm = omnicrawl_config::models::llm::load_llm_config(&env)
                .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
            if llm.model == id {
                return Ok(self.current_model());
            }
            let channel = omnicrawl_config::models::channels::load_channel_configuration(
                &env, None, None,
            )
            .ok()
            .and_then(|configuration| {
                configuration
                    .channels
                    .into_iter()
                    .find(|channel| channel.enabled && channel.model_id == id)
            });
            llm.model = id.to_string();
            if let Some(channel) = channel {
                if !channel.provider.trim().is_empty() {
                    llm.provider = channel.provider.clone();
                }
                if !channel.base_url.trim().is_empty() {
                    llm.base_url = channel.base_url.clone();
                }
                if !channel.api_key.trim().is_empty() {
                    llm.api_key = channel.api_key.clone();
                }
            }
            self.apply_model_switch(&llm)?;
            Ok(self.current_model())
        }

        /// `[tools]` 段的全部开关（名称 → 是否启用），按名称排序（`BTreeMap` 天然有序）。
        pub fn tool_switches(&self) -> Result<BTreeMap<String, bool>, ApiError> {
            load_tool_switches(&self.options.env, None)
                .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))
        }

        /// 写回单个工具开关并让新表即时生效。
        ///
        /// 顺序与 TUI 一致：先落盘（失败就整件事失败，不留「磁盘新、运行期旧」），
        /// 再按新配置算出禁用名单重建工具表，最后回读一份当前开关交给界面。
        pub fn set_tool_switch(
            &self,
            name: &str,
            enabled: bool,
        ) -> Result<BTreeMap<String, bool>, ApiError> {
            let env = self.options.env.clone();
            omnicrawl_config::features::tools::save_tool_switch(&env, name, enabled, None)
                .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
            let disabled = load_disabled_tools(&env, None)
                .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
            self.reload_tool_switches(disabled)?;
            self.tool_switches()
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
        let toml_value = to_toml_value(value, existing).ok_or_else(|| {
            ApiError::bad_request("INVALID_SETTING", format!("配置项 {section}.{key} 的值无法识别。"))
        })?;
        if toml_value.is_secret_placeholder() && existing.is_some() {
            return Err(ApiError::bad_request(
                "INVALID_SETTING",
                "凭据没有改动，不需要写回。",
            ));
        }
        omnicrawl_config::core::settings::save_setting_leaf(
            &env, section, key, toml_value, None,
        )
        .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
        // `[tools]` 的开关决定工具进不进表，写盘后必须重建一次。
        if section == "tools" {
            if let Ok(disabled) = load_disabled_tools(&env, None) {
                let _ = self.reload_tool_switches(disabled);
            }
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
        omnicrawl_config::entities::upsert(&self.options.env, collection, original, &values)
            .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
        self.entity_view(collection.key())
    }

    /// 删一条实体（TTS 服务商固定三家，不允许删）。
    pub fn delete_entity(&self, collection: &str, key: &str) -> Result<Value, ApiError> {
        let collection = parse_collection(collection)?;
        self.ensure_mutation_allowed()?;
        omnicrawl_config::entities::remove(&self.options.env, collection, key)
            .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
        self.entity_view(collection.key())
    }

    /// 把某一条设成当前（默认渠道 / 当前模型 / 当前 TTS 服务商）。
    pub fn activate_entity(&self, collection: &str, key: &str) -> Result<Value, ApiError> {
        let collection = parse_collection(collection)?;
        self.ensure_mutation_allowed()?;
        omnicrawl_config::entities::activate(&self.options.env, collection, key)
            .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
        self.entity_view(collection.key())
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
    "session_release",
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
