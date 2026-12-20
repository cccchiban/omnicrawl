//! 由 `service.rs` 按职责拆出，语义未变。

use super::*;

impl AgentService {
        /// MCP 子系统是否启用（管理器缺失按未启用处理）。
        pub fn mcp_enabled(&self) -> bool {
            self.mcp_handle()
                .map(|manager| manager.enabled())
                .unwrap_or(false)
        }

        /// 当前 MCP 管理器句柄：装配时那份，或设置写入后热更新换上的那份。
        pub(super) fn mcp_handle(&self) -> Option<Arc<McpClientManager>> {
            match self.mcp.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }

        /// 当前最新的工具选项：以内核重起点上那份为准，没有时回落启动输入。
        ///
        /// 不能直接用 `self.options.registry_options`（那是启动时的快照）：设置端点在运行期改过
        /// 的字段（如 MCP 句柄）会因此被打回启动值，下一次内核重起就带上过期配置。
        ///
        /// 加锁顺序固定为 runner → spawner（与 [`Self::reload_registry_options`] 一致），
        /// 因此持 runner 锁时调用它安全，不会与另一条路径构成死锁对。
        pub(super) fn current_registry_options(&self) -> RegistryOptions {
            let from_spawner = self.spawner.lock().ok().and_then(|guard| {
                guard
                    .as_ref()
                    .map(|spawner| spawner.registry_options.clone())
            });
            from_spawner.unwrap_or_else(|| self.options.registry_options.clone())
        }

        /// 按最新配置重建工具表并把新声明下发给内核。
        ///
        /// 设置端点写盘之后让运行期跟上的通用入口：`tools` 里的开关决定了哪些工具对模型可见，
        /// 而「模型可见即不可调用」，所以改完必须当场重建，不能等到下次启动。
        ///
        /// 回合在途时按 `try_lock` 快速失败（调用方如实回报，不假装已生效）；嵌入模式
        /// （`with_runner`）没有可重建的运行器，此时只更新下一次内核重起要用的选项。
        pub(super) fn reload_registry_options(
            &self,
            registry_options: &RegistryOptions,
            label: &str,
        ) -> Result<McpReload, ApiError> {
            let mut guard = self
                .runner
                .try_lock()
                .map_err(|_| kernel_busy("生成任务进行中，设置要等回合结束后才能生效。"))?;
            let mut requires_restart = true;
            if let Some(runner) = guard.as_mut() {
                runner.apply_registry(registry_options).map_err(|message| {
                    ApiError::new(
                        "SETTINGS_RUNTIME_FAILED",
                        format!("{label}更新工具表失败：{message}"),
                        StatusCode::BAD_GATEWAY,
                        None,
                    )
                })?;
                self.adopt_sandbox_approvals(runner.registry().sandbox());
                requires_restart = false;
            }
            drop(guard);

            // 下一次内核重起（切会话 / 切工作区）也要用新选项，否则会被启动时的旧值覆盖回去。
            if let Ok(mut spawner) = self.spawner.lock() {
                if let Some(spawner) = spawner.as_mut() {
                    spawner.registry_options = registry_options.clone();
                }
            }
            Ok(McpReload {
                diagnostics: Vec::new(),
                tool_count: 0,
                requires_restart,
            })
        }

        /// `GET /mcp`：管理器缺失时报「未接入」，否则用管理器自己的状态摘要。
        pub fn mcp_status(&self) -> String {
            match self.mcp_handle() {
                Some(manager) => manager.format_status(),
                None => "MCP 未接入：配置读取失败已跳过。".to_string(),
            }
        }

        /// `PUT /settings/mcp` 的运行期一半：按新配置重连 MCP，并把新工具表推给内核。
        ///
        /// 与 Python `agent.apply_mcp_config` 同义（那里 Agent 就在本进程，改配置即重连），
        /// 差别是这里工具表属于宿主、由 `TurnRunner` 持有，所以要多一步「重建工具表 + 把新
        /// 声明下发给内核」。会话不受影响：换的是工具面，不动模型上下文。
        ///
        /// 回合在途时按 `try_lock` 快速失败（与 `apply_session_settings` 同一理由）；嵌入模式
        /// （`with_runner`）没有可重建的运行器，此时只换状态句柄并回报「需重启生效」。
        pub fn reload_mcp(&self, config: omnicrawl_mcp::McpConfig) -> Result<McpReload, ApiError> {
            let workspace = self.workspace_root();
            let manager = Arc::new(McpClientManager::new(config, workspace));
            manager.discover();
            self.install_mcp_manager(manager)
        }

        /// 装入一份已经完成能力发现的 MCP 管理器：重建工具表、把新声明下发给内核，
        /// 并替换状态句柄。
        ///
        /// 从 [`Self::reload_mcp`] 拆出来给后台预热用：发现可能很慢（逐个拉起 Server），
        /// 可以放在别的线程上做完，再回到这里做一次很快的安装；安装期间遇到回合在途时
        /// 按 `try_lock` 快速失败，调用方可隔一会儿拿同一个管理器重试，不必重新发现。
        pub fn install_mcp_manager(
            &self,
            manager: Arc<McpClientManager>,
        ) -> Result<McpReload, ApiError> {
            let diagnostics: Vec<String> = manager
                .diagnostics()
                .iter()
                .map(|diagnostic| {
                    let server = diagnostic.server_name.clone().unwrap_or_default();
                    format!(
                        "[{}] {}: {}",
                        diagnostic.severity, server, diagnostic.message
                    )
                })
                .collect();
            let tool_count = manager.tools().len();

            let mut guard = self
                .runner
                .try_lock()
                .map_err(|_| kernel_busy("生成任务进行中，MCP 设置要等回合结束后才能生效。"))?;
            let mut requires_restart = true;
            if let Some(runner) = guard.as_mut() {
                let mut registry_options = self.current_registry_options();
                registry_options.mcp = Some(Arc::clone(&manager));
                runner
                    .rebuild_registry(&registry_options)
                    .map_err(|message| {
                        ApiError::new(
                            "MCP_RUNTIME_FAILED",
                            format!("重建工具表失败：{message}"),
                            StatusCode::BAD_GATEWAY,
                            None,
                        )
                    })?;
                // 重建已经换上新沙盒（新审批站）：趁还持有 runner 锁直接刷新，
                // 不等下发结果、也不走 remember_net_approvals 的 try_lock（持锁时必失败）。
                self.adopt_sandbox_approvals(runner.registry().sandbox());
                // 新声明整体替换内核侧的工具表：模型下一轮才看得到新增/消失的 MCP 能力。
                let declarations = runner.registry().declarations();
                let params = SessionSettingsParams {
                    model: Some(Box::new(SessionModelSettings {
                        tools: Some(declarations),
                        ..SessionModelSettings::default()
                    })),
                    compaction: None,
                };
                runner
                    .apply_session_settings(params, &mut |_| {})
                    .map_err(|message| {
                        ApiError::new(
                            "MCP_RUNTIME_FAILED",
                            format!("下发工具声明失败：{message}"),
                            StatusCode::BAD_GATEWAY,
                            None,
                        )
                    })?;
                requires_restart = false;
            }
            drop(guard);

            // 旧连接先关（先建新的、再关旧的，失败路径上不会出现「无 MCP」窗口）。
            if let Some(previous) = self
                .mcp
                .lock()
                .map(|mut guard| guard.replace(Arc::clone(&manager)))
                .unwrap_or(None)
            {
                previous.close();
            }
            // 下一次内核重起（切会话 / 切工作区）也要用新配置，否则会被旧句柄覆盖回去。
            if let Ok(mut spawner) = self.spawner.lock() {
                if let Some(spawner) = spawner.as_mut() {
                    spawner.registry_options.mcp = Some(manager);
                }
            }
            Ok(McpReload {
                diagnostics,
                tool_count,
                requires_restart,
            })
        }

        /// `[tools]` 段的全部开关（名称 → 是否启用），按名称排序（`BTreeMap` 天然有序）。
        pub fn tool_switches(&self) -> Result<BTreeMap<String, bool>, ApiError> {
            load_tool_switches(&self.options.env, None)
                .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))
        }

        /// 写回单个工具开关并让新表即时生效。
        pub fn set_tool_switch(
            &self,
            name: &str,
            enabled: bool,
        ) -> Result<BTreeMap<String, bool>, ApiError> {
            use omnicrawl_config::features::tools::{expand_tool_switch_name, save_tool_switch, save_tool_switches};
            self.ensure_mutation_allowed()?;
            let env = &self.options.env;
            let previous = self.tool_switches()?;
            save_tool_switch(env, name, enabled, None)
                .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))?;
            let reload = load_disabled_tools(env, None)
                .map_err(|error| ApiError::bad_request("INVALID_SETTING", error.to_string()))
                .and_then(|disabled| self.reload_tool_switches(disabled));
            if let Err(error) = reload {
                let restore = expand_tool_switch_name(name).unwrap_or_default().into_iter()
                    .filter_map(|key| previous.get(&key).map(|value| (key, *value)))
                    .collect::<Vec<_>>();
                save_tool_switches(env, &restore, None)
                    .map_err(|_| ApiError::bad_request("ROLLBACK_FAILED", "工具开关未能恢复。"))?;
                return Err(error);
            }
            self.tool_switches()
        }

        /// `PUT /settings/tools` 的运行期一半：按新开关重建工具表并把新声明下发给内核。
        ///
        /// 与 [`Self::reload_mcp`] 同一套事务：配置已由路由写盘，这里负责让运行期跟上——
        /// 否则「设置里关掉的工具」要等下次启动才真的从模型可见面里消失。
        ///
        /// 回合在途时按 `try_lock` 快速失败；嵌入模式（`with_runner`）没有可重建的运行器，
        /// 此时只更新下一次内核重起要用的选项并回报「需重启生效」。
        pub fn reload_tool_switches(&self, disabled_tools: Vec<String>) -> Result<McpReload, ApiError> {
            let mut registry_options = self.current_registry_options();
            registry_options.disabled_tools = disabled_tools;
            self.reload_registry_options(&registry_options, "工具开关")
        }

        pub fn reload_configured_tools(&self) -> Result<(), ApiError> {
            let environment = self.options.env.clone();
            let mut base = self.current_registry_options();
            // MCP 句柄可能已被 `install_mcp_manager` 换过；嵌入模式没有 spawner 时
            // 启动快照会过期，这里显式用当前句柄对齐。
            if let Some(manager) = self.mcp_handle() {
                base.mcp = Some(manager);
            }
            let base_url = self.spawner.lock().ok().and_then(|guard| {
                guard.as_ref().map(|spawner| spawner.runner.model.base_url.clone())
            }).unwrap_or_else(|| self.options.model.base_url.clone());
            let next = assemble_configured_registry_options(
                &environment,
                base,
                &self.current_model(),
                &base_url,
                self.options.tool_timeout_seconds,
            )?;
            self.reload_registry_options(&next, "工具配置").map(|_| ())
        }

    pub(super) fn update_tool_entity<T>(
        &self,
        collection: omnicrawl_config::entities::Collection,
        write: impl FnOnce() -> Result<T, omnicrawl_config::ConfigError>,
    ) -> Result<(), ApiError> {
        use omnicrawl_config::features::embedding::{
            load_embedding_model_configuration, save_embedding_model_configuration,
        };
        let invalid = |error: omnicrawl_config::ConfigError| {
            ApiError::bad_request("INVALID_SETTING", error.to_string())
        };
        if !matches!(collection.key(), "embeddings" | "rerank") {
            return write().map(|_| ()).map_err(invalid);
        }
        let env = &self.options.env;
        let load = || load_embedding_model_configuration(env, None).map_err(invalid);
        let before = load()?;
        write().map_err(invalid)?;
        let written = load()?;
        if let Err(error) = self.reload_configured_tools() {
            if load()? != written {
                return Err(ApiError::bad_request("ROLLBACK_FAILED", "渠道配置已再次变更，无法恢复原值。"));
            }
            save_embedding_model_configuration(env, &before, None)
                .map_err(|_| ApiError::bad_request("ROLLBACK_FAILED", "渠道配置未能恢复。"))?;
            return Err(error);
        }
        Ok(())
    }
}

fn tool_config_error(section: &str, error: &omnicrawl_config::ConfigError) -> ApiError {
    ApiError::bad_request(
        "INVALID_SETTING",
        format!("热更新工具配置失败：{section}：{}", error.message()),
    )
}

/// 把磁盘上当前生效的配置装回一份 `RegistryOptions`。
///
/// 先解析所有会返回错误的配置段，任何一项失败都在触碰运行期之前返回；
/// 随后只覆盖可热更新字段，运行期句柄、白名单、审批交互与会话记忆绑定原样保留。
pub(super) fn assemble_configured_registry_options(
    environment: &ConfigEnvironment,
    mut options: RegistryOptions,
    executor_model: &str,
    fallback_base_url: &str,
    tool_timeout_seconds: i64,
) -> Result<RegistryOptions, ApiError> {
    let memory_enabled = load_feature_enabled(environment, "memory", true, None, None)
        .map_err(|error| tool_config_error("memory", &error))?;
    let worklog_enabled = load_feature_enabled(
        environment,
        "worklog",
        omnicrawl_config::features::worklog::DEFAULT_WORKLOG_ENABLED,
        None,
        None,
    )
    .map_err(|error| tool_config_error("worklog", &error))?;
    let embedding_enabled = load_feature_enabled(environment, "memory_embedding", false, None, None)
        .map_err(|error| tool_config_error("memory_embedding", &error))?;
    let rerank_enabled = load_feature_enabled(environment, "memory_rerank", false, None, None)
        .map_err(|error| tool_config_error("memory_rerank", &error))?;

    let advisor_config =
        omnicrawl_config::features::advisor::load_advisor_config(environment, None)
            .map_err(|error| tool_config_error("advisor", &error))?;
    let computer_use =
        omnicrawl_config::features::computer_use::load_computer_use_config(environment, None)
            .map_err(|error| tool_config_error("computer_use", &error))?
            .active();
    let disabled_tools =
        load_disabled_tools(environment, None).map_err(|error| tool_config_error("tools", &error))?;

    // 宿主装配函数对坏配置内部会回落到默认值；热更新前先显式校验，避免一次磁盘错误
    // 把联网搜索、图像生成、抓取或沙盒悄悄降级成关闭状态。
    omnicrawl_config::features::web_search::load_web_search_configuration(environment, None)
        .map_err(|error| tool_config_error("web_search", &error))?;
    let image_gen_config =
        omnicrawl_config::features::image_gen::load_image_gen_configuration(environment, None)
            .map_err(|error| tool_config_error("image_gen", &error))?;
    omnicrawl_config::features::fetcher::load_fetcher_configuration(environment, None)
        .map_err(|error| tool_config_error("fetcher", &error))?;
    omnicrawl_config::features::tls_resumption::load_tls_resumption_configuration(
        environment,
        None,
    )
    .map_err(|error| tool_config_error("tls_resumption", &error))?;
    if embedding_enabled || rerank_enabled {
        omnicrawl_config::features::embedding::load_embedding_model_configuration(
            environment,
            None,
        )
        .map_err(|error| tool_config_error("embedding_models", &error))?;
    }
    // 生产装配的 `sandbox` 为 `None`，重建时由 `ToolRegistry` 按当前工作区从磁盘构造；
    // 显式注入的沙盒实例保持不替换，避免破坏调用方持有的运行期句柄。
    if options.sandbox.is_none() {
        omnicrawl_config::features::sandbox::load_sandbox_config(environment, None)
            .map_err(|error| tool_config_error("sandbox", &error))?;
    }

    options.config_env = Some(environment.clone());
    options.memory_enabled = memory_enabled;
    options.worklog_enabled = worklog_enabled;
    options.disabled_tools = disabled_tools;

    let embedding = Arc::new(
        omnicrawl_host::embedding_client::embedding_options_from_config(
            environment,
            embedding_enabled,
            rerank_enabled,
        ),
    );
    // 只替换向量/重排运行期；`memory` 的三处作用域、当前会话 ID 与目录配置原样保留。
    options.memory.embedding = Arc::clone(&embedding);
    options.search_embedding = embedding;
    options.skill_rerank = Arc::new(omnicrawl_host::tools::rerank_options_from_config(
        environment,
        DECISION_SWITCH_SKILL_SEARCH,
    ));

    let mut web_search = omnicrawl_host::tools::web_search_options_from_config(environment);
    // 保留宿主注入的传输（测试桩/自定义 HTTP 栈）；其余字段按配置重装。
    web_search.transport = Arc::clone(&options.web_search.transport);
    options.web_search = web_search;

    options.fetcher.tls_session_cache =
        omnicrawl_host::tools::tls_session_cache_from_config(environment);
    options.fetcher.remote = omnicrawl_host::tools::remote_fetch_options_from_config(environment);

    // 字段级同步，保留传输、工作区根与代理等运行期注入项（与 TUI 图像设置热应用同口径）。
    let mut image_gen = options.image_gen.clone();
    image_gen.enabled = image_gen_config.enabled;
    image_gen.provider = image_gen_config.provider;
    image_gen.base_url = image_gen_config.base_url;
    image_gen.api_key = image_gen_config.api_key;
    image_gen.model = image_gen_config.model;
    image_gen.size = image_gen_config.size;
    image_gen.quality = image_gen_config.quality;
    image_gen.output_format = image_gen_config.output_format;
    image_gen.aspect_ratio = image_gen_config.aspect_ratio;
    image_gen.image_size = image_gen_config.image_size;
    image_gen.n = image_gen_config.n;
    image_gen.timeout_seconds = image_gen_config.timeout_seconds as f64;
    options.image_gen = image_gen;

    let mut advisor = options.advisor.clone();
    advisor.enabled = advisor_config.active();
    advisor.effort = advisor_config.display_effort();
    advisor.disabled_for_models = advisor_config.disabled_for_models;
    if !executor_model.trim().is_empty() {
        advisor.executor_model = executor_model.trim().to_string();
    }
    if tool_timeout_seconds > 0 {
        advisor.timeout_seconds = tool_timeout_seconds;
    }
    let fallback_base_url = if fallback_base_url.trim().is_empty() {
        advisor.base_url.clone()
    } else {
        fallback_base_url.trim().to_string()
    };
    match omnicrawl_config::models::channels::load_channel_configuration(
        environment,
        None,
        None,
    )
    .ok()
    .and_then(|channels| {
        channels
            .channels
            .into_iter()
            .find(|channel| channel.key == advisor_config.model_key)
    }) {
        Some(channel) => {
            advisor.model = channel.model_id;
            advisor.base_url = if channel.base_url.trim().is_empty() {
                fallback_base_url
            } else {
                channel.base_url
            };
            // 顾问凭据只认渠道里的明文密钥（与运行期 `resolve_api_key` 同口径）。
            advisor.api_key = channel.api_key;
        }
        None => {
            advisor.model = advisor_config.model_key;
            advisor.base_url = fallback_base_url;
            advisor.api_key = String::new();
        }
    }
    options.advisor = advisor;

    // 与 TUI 启动装配一致：Computer Use 入口与桌面四件套同开同关；
    // 桌面工具不进入主代理声明，模型仍只经 `computer_use` 入口驱动。
    options.computer_use = computer_use;
    options.windows_tools = computer_use;

    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnicrawl_host::tools::command::CancelToken;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn isolated_environment(label: &str) -> (PathBuf, ConfigEnvironment) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "omnicrawl-api-tools-{label}-{}-{unique}",
            std::process::id()
        ));
        let config_dir = root.join(".OmniCrawl");
        std::fs::create_dir_all(&config_dir).expect("临时配置目录");
        let env = ConfigEnvironment::new(root.clone(), std::env::consts::OS.to_string());
        (root, env)
    }

    #[test]
    fn configured_tools_reload_from_disk_and_keep_runtime_bindings() {
        let (root, env) = isolated_environment("reload");
        let config_dir = root.join(".OmniCrawl");
        std::fs::write(
            config_dir.join("config.toml"),
            r#"
[memory]
enabled = false

[worklog]
enabled = false

[tools]
bash = false

[memory_embedding]
enabled = true

[memory_rerank]
enabled = true

[web_search]
engine = "tavily"
tavily_api_key = "tvly-test"

[fetcher]
engine = "tavily"
fallback_local = false

[tls_resumption]
enabled = true
cache_capacity = 32

[image_gen]
enabled = true
provider = "openai"
base_url = "https://img.example/v1"
api_key = "img-test"
model = "img-model"
size = "1024x1024"
quality = "high"
output_format = "webp"
n = 2
timeout_seconds = 77

[computer_use]
enabled = true

[advisor]
enabled = true
model_key = "advisor-ref"
effort = "high"
disabled_for_models = ["executor-blocked"]

[sandbox]
enabled = true
mode = "off"
"#,
        )
        .expect("写 config.toml");
        std::fs::write(
            config_dir.join("embedding_models.toml"),
            r#"
version = 1
default_key = "embed-test"
rerank_default_key = "rerank-test"

[channels.embed-test]
name = "嵌入测试"
base_url = "https://embed.example/v1"
api_key = "embed-secret"
model = "embed-model"
dimensions = 8
batch_size = 16
timeout_seconds = 15
enabled = true

[rerank_channels.rerank-test]
name = "重排测试"
base_url = "https://rerank.example/v1"
api_key = "rerank-secret"
model = "rerank-model"
timeout_seconds = 15
enabled = true
"#,
        )
        .expect("写 embedding_models.toml");
        std::fs::write(
            config_dir.join("decision_models.toml"),
            "[features]\nskill_search_rerank = true\n",
        )
        .expect("写 decision_models.toml");

        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("工作区目录");
        let expected_worklog = workspace.join("worklog");
        let mcp = Arc::new(McpClientManager::new(
            omnicrawl_mcp::McpConfig::default(),
            workspace.clone(),
        ));
        let mut cancel = CancelToken::new();
        cancel.cancel();

        let mut base = RegistryOptions {
            memory_enabled: true,
            memory: MemoryOptions {
                workspace_root: workspace.clone(),
                project_enabled: true,
                project_directory: "custom-memory".to_string(),
                user_enabled: false,
                session_id: Some("session-bound".to_string()),
                session_enabled: true,
                ..MemoryOptions::default()
            },
            subagent_roles: vec![("researcher".to_string(), "调研".to_string())],
            session_held_by_kernel: true,
            disabled_tools: vec!["powershell".to_string()],
            allowed_tools: Some(vec!["read".to_string(), "web_search".to_string()]),
            worklog_root: Some(expected_worklog.clone()),
            worklog_enabled: true,
            sandbox: None,
            mcp: Some(Arc::clone(&mcp)),
            monitors: Some(MonitorManager::new(workspace.clone())),
            cancel: Some(cancel),
            net_approval_interactive: true,
            ..RegistryOptions::default()
        };
        base.image_gen.workspace_root = workspace.clone();

        let next = assemble_configured_registry_options(
            &env,
            base,
            "executor-test",
            "https://fallback.example/v1",
            300,
        )
        .expect("配置应能装配");

        assert!(next.config_env.is_some(), "配置环境应固定为当前服务环境");
        assert!(!next.memory_enabled);
        assert!(!next.worklog_enabled);
        assert_eq!(
            next.disabled_tools,
            vec!["bash".to_string(), "powershell".to_string()],
            "配置文件关掉 bash，powershell 仍保留默认关闭"
        );

        assert_eq!(next.memory.session_id.as_deref(), Some("session-bound"));
        assert!(next.memory.session_enabled);
        assert!(next.memory.project_enabled);
        assert!(!next.memory.user_enabled);
        assert_eq!(next.memory.project_directory, "custom-memory");
        assert_eq!(next.memory.workspace_root, workspace);
        assert!(Arc::ptr_eq(
            &next.memory.embedding,
            &next.search_embedding
        ));
        assert!(next.memory.embedding.active());
        assert!(next.memory.embedding.rerank_active());
        assert_eq!(
            next.memory.embedding.channel.as_ref().map(|c| c.model.as_str()),
            Some("embed-model")
        );
        assert_eq!(
            next.memory
                .embedding
                .rerank_channel
                .as_ref()
                .map(|c| c.model.as_str()),
            Some("rerank-model")
        );
        assert!(next.skill_rerank.active());

        assert_eq!(next.web_search.default_engine, "tavily");
        assert_eq!(next.web_search.tavily_api_key, "tvly-test");
        assert_eq!(next.fetcher.remote.engine, "tavily");
        assert!(next.fetcher.tls_session_cache.is_some());
        assert!(next.image_gen.enabled);
        assert_eq!(next.image_gen.model, "img-model");
        assert_eq!(next.image_gen.n, 2);
        assert!((next.image_gen.timeout_seconds - 77.0).abs() < f64::EPSILON);
        assert_eq!(next.image_gen.workspace_root, workspace);

        assert!(next.advisor.enabled);
        assert_eq!(next.advisor.model, "advisor-ref");
        assert_eq!(next.advisor.effort, "high");
        assert_eq!(next.advisor.base_url, "https://fallback.example/v1");
        assert!(next.advisor.api_key.is_empty());
        assert_eq!(next.advisor.executor_model, "executor-test");
        assert_eq!(next.advisor.timeout_seconds, 300);
        assert_eq!(
            next.advisor.disabled_for_models,
            vec!["executor-blocked".to_string()]
        );
        assert!(next.computer_use);
        assert!(next.windows_tools);

        // 沙盒保持 None，重建时由 ToolRegistry 按当前工作区读取刚校验过的磁盘配置。
        assert!(next.sandbox.is_none());
        assert!(next.net_approval_interactive);
        assert!(next.session_held_by_kernel);
        assert_eq!(next.allowed_tools, Some(vec!["read".into(), "web_search".into()]));
        assert_eq!(next.subagent_roles, vec![("researcher".into(), "调研".into())]);
        assert_eq!(next.worklog_root.as_deref(), Some(expected_worklog.as_path()));
        assert!(next.monitors.is_some());
        assert!(next.cancel.as_ref().is_some_and(|token| token.is_cancelled()));
        assert!(next.mcp.as_ref().is_some_and(|current| Arc::ptr_eq(current, &mcp)));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_configured_tools_are_rejected_before_rebuild() {
        let (root, env) = isolated_environment("invalid");
        std::fs::write(
            root.join(".OmniCrawl").join("config.toml"),
            "[sandbox]\nenabled = \"yes\"\n",
        )
        .expect("写坏配置");

        let error = match assemble_configured_registry_options(
            &env,
            RegistryOptions::default(),
            "executor-test",
            "https://fallback.example/v1",
            300,
        ) {
            Ok(_) => panic!("坏配置必须报错"),
            Err(error) => error,
        };

        assert_eq!(error.code, "INVALID_SETTING");
        assert!(
            error.message.contains("sandbox"),
            "错误文案应指出配置段：{}",
            error.message
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
