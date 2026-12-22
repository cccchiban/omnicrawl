//! 工具注册表：工具表、名称/参数归一化、Schema 校验与执行分发。
//!
//! 工具表来自内核已搬好的 `omnicrawl-controllers::tool_catalog`（数据由
//! `omnicrawl/agent/toolkit/tools.py` 导出），归一化与校验来自同 crate 的
//! `tool_args`，本模块只负责「这张表里哪些工具这个宿主真的能执行」。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use omnicrawl_config::core::runtime::{user_config_dir, ConfigEnvironment};
use omnicrawl_controllers::tool_args::{
    mcp_fields, mcp_prompt_arguments_error, mcp_prompt_result, mcp_resource_result,
    mcp_tool_result, normalize_tool_call, tool_validation_error_result, validate_tool_arguments,
};
use omnicrawl_controllers::tool_catalog::{
    build_agent_tools, McpItemRef, McpToolRef, ToolCatalogOptions, ToolSpec,
};
use omnicrawl_controllers::tool_declarations::declaration;
use omnicrawl_controllers::types::ToolImageAttachment;
use omnicrawl_core::{ToolCall, ToolResult};
use omnicrawl_mcp::client::McpClientManager;
use serde_json::{Map, Value};

use super::advisor::{self, AdvisorOptions};
use super::command::{CancelToken, CommandRunner, Shell, DEFAULT_COMMAND_TIMEOUT_SECONDS};
use super::config_tool;
use super::decision_search::RerankOptions;
use super::error::{attach_notice, command_result, text_failure, text_success, ToolError};
use super::fetcher::{self, FetcherOptions};
use super::image_gen::{self, ImageGenOptions};
use super::memory::{self, MemoryOptions};
use super::monitor::MonitorManager;
use super::paths::WorkspacePaths;
use super::tts::TtsOptions;
use super::web_search::{self, WebSearchOptions};
use super::windows;
use super::worklog::{self, WorklogBase};
use super::{edit, read_image, skills, write};
mod catalog;

pub use catalog::{
    RegistryOptions, ToolExecution, ADVISOR_RUNNER, BASH_UNAVAILABLE_IN_SANDBOX, BOUND_RUNNERS,
    COMPUTER_USE_RUNNER, FORUM_RUNNER, IMAGE_RUNNERS, IMPLEMENTED_TOOLS, MEMORY_RUNNERS,
    META_RUNNERS, NET_RUNNERS, NOTIFY_RUNNER, SESSION_CONTEXT_RUNNER, SKILL_RUNNERS,
    SUBAGENT_RUNNERS, TTS_RUNNERS, VISION_RUNNERS, WINDOWS_RUNNERS, WORKLOG_RUNNERS,
};

use catalog::build_sandbox;
impl crate::host::ToolFacts for ToolRegistry {
    fn facts(&self, tool: &str) -> Option<(String, String)> {
        self.approval_facts(tool)
    }

    fn is_mcp_tool(&self, tool: &str) -> bool {
        ToolRegistry::is_mcp_tool(self, tool)
    }
}
#[derive(Clone)]
pub struct ToolRegistry {
    paths: WorkspacePaths,
    commands: Arc<CommandRunner>,
    monitors: MonitorManager,
    worklog: Arc<WorklogBase>,
    skill_rerank: Arc<RerankOptions>,
    search_embedding: Arc<crate::embedding_client::EmbeddingOptions>,
    memory: MemoryOptions,
    web_search: WebSearchOptions,
    fetcher: FetcherOptions,
    image_gen: ImageGenOptions,
    tts: Option<Arc<TtsOptions>>,
    advisor: AdvisorOptions,
    mcp: Option<Arc<McpClientManager>>,
    /// 配置工具的配置环境（构造时定下，之后不随工作区切换而变）。
    config_env: ConfigEnvironment,
    /// 沙盒策略：判定读/写/网络目标；关闭时是空操作。
    sandbox: Arc<crate::sandbox::Sandbox>,
    /// MCP 能力名：工具用逻辑名，资源/Prompt 用各自的适配工具名。
    mcp_tool_names: BTreeSet<String>,
    mcp_resource_names: Vec<(String, String)>,
    mcp_prompt_names: Vec<(String, String)>,
    /// SubAgent 角色清单（名称 + 定义里的一句话描述）：与 `subagent` 工具的角色枚举同源。
    subagent_roles: Vec<(String, String)>,
    specs: Vec<ToolSpec>,
    cancel: CancelToken,
}
impl ToolRegistry {
    pub fn new(
        root: impl Into<PathBuf>,
        options: &RegistryOptions,
        command_timeout_seconds: i64,
    ) -> Result<Self, ToolError> {
        // 编辑锁落在用户配置目录，不写进工作区：用户的项目树里不该出现 `*.omnicrawl.edit.lock`。
        let config_env = options
            .config_env
            .clone()
            .unwrap_or_else(ConfigEnvironment::from_process);
        let paths = WorkspacePaths::new(root)
            .with_lock_root(user_config_dir(&config_env).join("edit-locks"));
        let mut available: Vec<String> = META_RUNNERS
            .iter()
            .chain([NOTIFY_RUNNER].iter())
            .chain(BOUND_RUNNERS.iter())
            .chain(MEMORY_RUNNERS.iter())
            .chain(NET_RUNNERS.iter())
            .chain(SKILL_RUNNERS.iter())
            .chain(IMAGE_RUNNERS.iter())
            .map(|name| (*name).to_string())
            .collect();
        // 工作日志组整组进表或整组不进表（`[worklog] enabled`）：与记忆组同一口径，
        // 关掉之后模型看不到 `worklog`，也就不会去调用必然失败的入口。
        if options.worklog_enabled {
            available.extend(WORKLOG_RUNNERS.iter().map(|name| (*name).to_string()));
        }
        if options.tts.is_some() {
            available.extend(TTS_RUNNERS.iter().map(|name| (*name).to_string()));
        }
        // 桌面工具只在专职 Computer Use 子代理的子回合里声明（见 `windows_tools`）。
        if options.windows_tools {
            available.extend(WINDOWS_RUNNERS.iter().map(|name| (*name).to_string()));
        }
        if options.advisor.active() {
            available.push(ADVISOR_RUNNER.to_string());
        }
        // 视觉工具始终进表（与 Python 的 `_build_tools` 一致）：图片的去向由路由决定——
        // 原生视觉直送主模型，否则交给 `[vision]` 代理，两者都没有时只把图片元数据给模型。
        available.extend(VISION_RUNNERS.iter().map(|name| (*name).to_string()));
        if options.session_held_by_kernel {
            available.push("evidence_recall".to_string());
            available.push(SESSION_CONTEXT_RUNNER.to_string());
        }
        // SubAgent 工具族由内核自持执行（子回合需要模型运行时），宿主只把它们声明给模型；
        // 角色为空时不进表，避免模型看到必然失败的入口。
        if !options.subagent_roles.is_empty() {
            available.extend(SUBAGENT_RUNNERS.iter().map(|name| (*name).to_string()));
            // 论坛与子代理同生共死：没有角色就没有协作面，不声明这个入口。
            available.push(FORUM_RUNNER.to_string());
        }
        // `computer_use` 同样由内核自持（子回合需要模型运行时），只受自己的开关约束：
        // 它不受 `[subagents] enabled` 影响，关掉普通子代理不该连坐关掉桌面操作。
        if options.computer_use {
            available.push(COMPUTER_USE_RUNNER.to_string());
        }
        let available_refs: Vec<&str> = available.iter().map(String::as_str).collect();
        // MCP 能力来自管理器的注册表快照：工具直接以 `server.tool` 进表，资源与 Prompt
        // 各生成一个适配工具（与 Python 的 `build_mcp_tools` 一致）。发现时机在宿主启动时，
        // 因此这张表在声明给内核之后不会再变。
        let mcp_tools: Vec<McpToolRef> = options
            .mcp
            .as_ref()
            .map(|manager| {
                manager
                    .tools()
                    .iter()
                    .map(|meta| McpToolRef {
                        logical_name: meta.logical_name.clone(),
                        server_name: meta.server_name.clone(),
                        description: meta.description.clone(),
                        argument_schema: meta.argument_schema(),
                        requires_confirmation: meta.requires_confirmation,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mcp_resources: Vec<McpItemRef> = options
            .mcp
            .as_ref()
            .map(|manager| {
                manager
                    .resources()
                    .iter()
                    .map(|meta| McpItemRef {
                        logical_name: meta.logical_uri.clone(),
                        server_name: meta.server_name.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mcp_prompts: Vec<McpItemRef> = options
            .mcp
            .as_ref()
            .map(|manager| {
                manager
                    .prompts()
                    .iter()
                    .map(|meta| McpItemRef {
                        logical_name: meta.logical_name.clone(),
                        server_name: meta.server_name.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mcp_tool_names: BTreeSet<String> = mcp_tools
            .iter()
            .map(|meta| meta.logical_name.clone())
            .collect();
        let mcp_resource_names: Vec<(String, String)> = mcp_resources
            .iter()
            .map(|meta| {
                (
                    format!("mcp_read_resource__{}", meta.logical_name),
                    meta.logical_name.clone(),
                )
            })
            .collect();
        let mcp_prompt_names: Vec<(String, String)> = mcp_prompts
            .iter()
            .map(|meta| {
                (
                    format!("mcp_get_prompt__{}", meta.logical_name),
                    meta.logical_name.clone(),
                )
            })
            .collect();
        let subagent_types: Vec<String> = options
            .subagent_roles
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        // 沙盒默认从 `[sandbox]` 段构造；配置读不出来时按**关闭**处理并留警告，
        // 不阻塞 Agent 启动。构造顺序在 `CommandRunner` 之前：它需要拿到策略。
        let sandbox = build_sandbox(options, &paths, &config_env);
        // 沙盒不再改写工具表：`bash` 在隔离内执行的是自带的 `omnicrawl-brush`，与
        // `powershell` 一样按 `[tools]` 的配置来。表里留不留，完全由用户决定。
        let disabled_tools = options.disabled_tools.clone();
        let catalog_options = ToolCatalogOptions {
            available: &available_refs,
            memory_enabled: options.memory_enabled,
            subagent_types: &subagent_types,
            mcp_tools: &mcp_tools,
            mcp_resources: &mcp_resources,
            mcp_prompts: &mcp_prompts,
            disabled_tools: &disabled_tools,
            windows_tools: options.windows_tools,
        };
        let specs = build_agent_tools(&catalog_options)
            .map_err(|error| ToolError::new(error.message().to_string()))?;
        // 白名单在最后一道过滤：表即权限——声明与执行都查这份 specs，
        // 过滤一次就同时挡住「模型看得见」与「宿主肯执行」。
        let specs: Vec<_> = match options.allowed_tools.as_ref() {
            Some(allowed) => specs
                .into_iter()
                .filter_map(|mut spec| {
                    if allowed.contains(&spec.name) {
                        return Some(spec);
                    }
                    if spec.name != "worklog" {
                        return None;
                    }
                    let actions: Vec<_> = ["search", "read"]
                        .into_iter()
                        .filter(|action| {
                            allowed.iter().any(|name| {
                                name == &format!("worklog.{action}")
                                    || name == &format!("worklog_{action}")
                            })
                        })
                        .collect();
                    if actions.is_empty() {
                        return None;
                    }
                    let mut schema: Value = serde_json::from_str(&spec.argument_schema).ok()?;
                    schema["properties"]["action"]["enum"] = serde_json::json!(actions);
                    spec.argument_schema = schema.to_string();
                    spec.description = format!(
                        "只读工作日志。允许的 action 为 {}。search 传 query，read 传 path。",
                        actions.join("、")
                    );
                    Some(spec)
                })
                .collect(),
            None => specs,
        };
        // 同步命令与后台命令共用同一份沙盒策略：两者必须走同一套隔离规则。
        let commands = CommandRunner::with_sandbox(
            paths.root(),
            if command_timeout_seconds <= 0 {
                DEFAULT_COMMAND_TIMEOUT_SECONDS
            } else {
                command_timeout_seconds
            },
            sandbox.clone(),
        );
        let monitors = match options.monitors.clone() {
            Some(monitors) => monitors,
            None => MonitorManager::new(paths.root()),
        };
        // 后台命令与同步命令走同一套隔离规则：`monitor` 起的进程必须也进容器，
        // 否则沙盒下它是一条以宿主身份运行的旁路。
        monitors.use_sandbox(sandbox.clone());
        let worklog = WorklogBase::new(
            options
                .worklog_root
                .clone()
                .unwrap_or_else(|| worklog::default_root_for(paths.root())),
        );
        if options.worklog_enabled && options.search_embedding.active() {
            super::worklog_vector::prepare_worklog_vectors(&worklog, &options.search_embedding);
        }
        let memory = MemoryOptions {
            workspace_root: paths.root().to_path_buf(),
            ..options.memory.clone()
        };
        if options.memory_enabled {
            memory.prepare_vectors(false);
        }
        let image_gen = ImageGenOptions {
            workspace_root: paths.root().to_path_buf(),
            ..options.image_gen.clone()
        };
        let advisor = AdvisorOptions {
            workspace_root: paths.root().to_path_buf(),
            ..options.advisor.clone()
        };
        Ok(Self {
            paths,
            commands: Arc::new(commands),
            monitors,
            worklog: Arc::new(worklog),
            skill_rerank: options.skill_rerank.clone(),
            search_embedding: options.search_embedding.clone(),
            memory,
            web_search: options.web_search.clone(),
            fetcher: options.fetcher.clone(),
            image_gen,
            tts: options.tts.clone(),
            advisor,
            mcp: options.mcp.clone(),
            config_env,
            sandbox,
            mcp_tool_names,
            mcp_resource_names,
            mcp_prompt_names,
            subagent_roles: options.subagent_roles.clone(),
            specs,
            cancel: options.cancel.clone().unwrap_or_default(),
        })
    }

    /// 只替换会话记忆绑定，旧任务继续使用自己的快照。
    pub fn for_session(&self, session_id: Option<String>) -> Self {
        let mut registry = self.clone();
        registry.memory.session_enabled = session_id.is_some();
        registry.memory.session_id = session_id;
        if registry.memory.session_enabled
            && registry
                .specs
                .iter()
                .any(|spec| spec.name == "memory")
        {
            registry.memory.prepare_vectors(true);
        }
        registry
    }

    pub fn paths(&self) -> &WorkspacePaths {
        &self.paths
    }

    pub fn monitors(&self) -> &MonitorManager {
        &self.monitors
    }

    /// 把本回合内启动的后台任务挂到该回合：回合取消时只回收自己的任务。
    pub fn set_monitor_scope(&self, scope: Option<&str>) {
        self.monitors
            .set_scope(scope.map(|value| value.to_string()));
    }

    /// 取消一个回合的后台任务；返回被回收的任务 id。
    pub fn stop_monitors_in_scope(&self, scope: &str, reason: &str) -> Vec<String> {
        self.monitors.stop_scope(scope, reason)
    }

    /// 宿主退出：回收仍在运行的后台进程，避免留下孤儿。
    pub fn close_monitors(&self) {
        self.monitors.close();
    }

    /// 宿主退出：销毁本次会话建过的沙盒容器 profile。
    ///
    /// 容器名按「用户 + 工作区」派生，一个工作区对应一个 profile；不清理就会随
    /// 换工作区不断累积（实测本机已积 43 个）。销毁是安全的：同名容器派生的 SID
    /// 恒定，磁盘上给该 SID 的 ACE 在下次重建 profile 后继续有效。
    ///
    /// 返回被销毁的容器名，供调用方写进退出诊断。
    pub fn discard_sandbox_container(&self) -> Option<String> {
        self.sandbox.discard_container()
    }

    /// 宿主退出：关闭 MCP 连接，不给系统留下孤儿子进程。
    pub fn close_mcp(&self) {
        if let Some(manager) = self.mcp.as_ref() {
            manager.close();
        }
    }

    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// provider 声明（`initialize.model.tools`）。
    ///
    /// 桌面工具在这里被排除：它们进执行表（宿主能执行 Computer Use 子代理发来的调用），
    /// 但不进主代理的声明——主代理只持有 `computer_use(prompt)` 这一个入口，而
    /// `windows_*` 的声明由内核在子回合里按 `child_tool_names()` 自己生成。
    pub fn declarations(&self) -> Vec<Value> {
        self.specs
            .iter()
            .filter(|spec| !WINDOWS_RUNNERS.contains(&spec.name.as_str()))
            .map(declaration)
            .collect()
    }

    /// 审批判定所需的两条事实：工具说明与参数 schema 文本。
    ///
    /// `review` 模式的删除意图识别要用它们（`is_delete_behavior_tool_call`）；
    /// 工具不在表里时返回 `None`，判定方按空串处理。
    pub fn approval_facts(&self, name: &str) -> Option<(String, String)> {
        self.specs
            .iter()
            .find(|spec| spec.name == name)
            .map(|spec| (spec.description.clone(), spec.argument_schema.clone()))
    }

    pub fn tool_pairs(&self) -> Vec<(&str, &str)> {
        self.specs
            .iter()
            .map(|spec| (spec.name.as_str(), spec.argument_schema.as_str()))
            .collect()
    }

    /// 执行者可用工具面（工具名 + 说明），供 advisor 了解执行者手段。
    pub fn tool_inventory(&self) -> Vec<(String, String)> {
        self.specs
            .iter()
            .map(|spec| (spec.name.clone(), spec.description.clone()))
            .collect()
    }

    /// SubAgent 角色清单（名称 + 描述）：与 `subagent` 工具的角色枚举同源。
    pub fn subagent_roles(&self) -> &[(String, String)] {
        &self.subagent_roles
    }

    /// 构建工具表时定下的配置环境（Skill 建议扫索引时要用它读 `extra_paths`）。
    pub fn config_environment(&self) -> &ConfigEnvironment {
        &self.config_env
    }

    /// 沙盒策略（判定读/写/网络；关闭时是空操作）。
    pub fn sandbox(&self) -> &crate::sandbox::Sandbox {
        &self.sandbox
    }

    pub fn is_implemented(&self, name: &str) -> bool {
        IMPLEMENTED_TOOLS.contains(&name)
            || self.mcp_tool_names.contains(name)
            || self.mcp_resource_names.iter().any(|(tool, _)| tool == name)
            || self.mcp_prompt_names.iter().any(|(tool, _)| tool == name)
    }

    /// MCP 管理器（未配置时为 `None`）。
    pub fn mcp(&self) -> Option<&Arc<McpClientManager>> {
        self.mcp.as_ref()
    }

    /// 记忆作用域选项。
    ///
    /// 这里的 `workspace_root` 已在构造时按工作区补全（与 `paths.root()` 同源），
    /// 因此调用方拿到的是可直接 `store(scope)` 的选项，而不是注册表外的原始入参。
    pub fn memory(&self) -> &MemoryOptions {
        &self.memory
    }

    /// 该名称是不是 MCP Server 提供的 **Tool**（Resource / Prompt 的适配工具不算）。
    ///
    /// 审批拒绝的审计只用这张表：Python 的 `_approve_tool_call` 用
    /// `tool.name in mcp_manager.registry.tools` 判定，Resource / Prompt 不在其中。
    pub fn is_mcp_tool(&self, name: &str) -> bool {
        self.mcp_tool_names.contains(name)
    }

    /// 执行一次工具调用。
    ///
    /// 返回 `None` 表示这个宿主不认识该工具（调用方按「不可用」回观察），
    /// 参数校验失败会返回结构化的 `invalid_arguments` 结果供模型修正。
    pub fn execute(&self, call: &ToolCall) -> Option<ToolResult> {
        self.execute_with_vision(call)
            .map(|execution| execution.result)
    }

    /// 执行一次工具调用，并带回需要随结果注入的视觉附件（目前只有 `read_image` 用得上）。
    pub fn execute_with_vision(&self, call: &ToolCall) -> Option<ToolExecution> {
        self.execute_with_vision_cancel(call, &self.cancel)
    }

    /// 与 [`Self::execute_with_vision`] 相同，但使用按调用分配的取消令牌。
    ///
    /// 调用方通常传入 `registry.cancel_token().fork()`：超时/用户中断只取消这一次调用的
    /// 子进程树，整回合取消仍通过父令牌级联。宿主执行申请在命令执行前按代码判定与用户
    /// 授权处理，与直接调用 `run_shell` 一致。
    pub fn execute_with_vision_cancel(
        &self,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> Option<ToolExecution> {
        self.execute_inner(call, cancel)
    }

    fn execute_inner(&self, call: &ToolCall, cancel: &CancelToken) -> Option<ToolExecution> {
        let pairs = self.tool_pairs();
        let (name, arguments) = normalize_tool_call(&call.name, &call.arguments, &pairs);
        let Some(spec) = self.specs.iter().find(|spec| spec.name == name) else {
            if let Some(message) = legacy_tool_hint(&name) {
                return Some(ToolExecution {
                    result: text_failure(&ToolError::new(message)),
                    ..ToolExecution::default()
                });
            }
            return None;
        };
        if !self.is_implemented(&name) {
            return None;
        }
        // 旧 `unsandboxed` 参数在 schema 验证之前就明确拒绝：模型不能自行请求跳出
        // 沙盒，也不该得到易被误解成普通参数错误的提示。
        if matches!(name.as_str(), "bash" | "powershell") && arguments.contains_key("unsandboxed") {
            return Some(ToolExecution {
                result: text_failure(&ToolError::new(
                    "不再支持参数 unsandboxed：模型不能自行请求跳出沙盒执行；需要访问沙盒外资源的受支持命令\
                     会在执行前由代码判定并交由用户决定是否以宿主身份执行，本次命令未执行。",
                )),
                ..ToolExecution::default()
            });
        }
        let issues =
            validate_tool_arguments(&spec.argument_schema, &Value::Object(arguments.clone()));
        if !issues.is_empty() {
            let rejected = tool_validation_error_result(&spec.name, &spec.argument_schema, &issues);
            return Some(ToolExecution {
                result: from_controllers(rejected),
                ..ToolExecution::default()
            });
        }
        if matches!(
            name.as_str(),
            "windows_screenshot"
                | "windows_input"
                | "windows_control"
                | "windows_window"
                | "windows_batch"
        ) {
            #[cfg(windows)]
            if matches!(
                name.as_str(),
                "windows_control" | "windows_batch" | "windows_window"
            ) {
                let enabled = omnicrawl_config::features::computer_use::load_computer_use_config(
                    &self.config_env,
                    None,
                )
                .map(|config| config.uia_worker)
                .unwrap_or(false);
                windows::configure_worker(enabled);
            }
            let outcome = match name.as_str() {
                "windows_screenshot" => windows::windows_screenshot(&self.paths, &arguments),
                "windows_input" => windows::windows_input(&self.paths, &arguments),
                "windows_control" => windows::windows_control(&self.paths, &arguments),
                "windows_batch" => windows::windows_batch(&self.paths, &arguments),
                _ => windows::windows_window(&self.paths, &arguments),
            };
            // 操作类工具自带确认截图：点明它来自刚才的动作，别让模型以为还要再截一次。
            return Some(match outcome {
                Ok(outcome) => ToolExecution {
                    vision_prompt: if name == "windows_screenshot" || outcome.images.is_empty() {
                        String::new()
                    } else {
                        windows::snapshot_vision_prompt()
                    },
                    result: text_success(outcome.output),
                    images: outcome.images,
                },
                Err(error) => ToolExecution {
                    result: text_failure(&error),
                    ..ToolExecution::default()
                },
            });
        }
        if name == "read_image" {
            return Some(match read_image::read_image(&self.paths, &arguments) {
                Ok(outcome) => ToolExecution {
                    result: text_success(outcome.output),
                    images: outcome.images,
                    vision_prompt: outcome.prompt,
                },
                Err(error) => ToolExecution {
                    result: text_failure(&error),
                    ..ToolExecution::default()
                },
            });
        }
        if self.mcp_tool_names.contains(&name) {
            return Some(self.call_mcp_tool(&name, &arguments));
        }
        if let Some((_, logical_uri)) = self
            .mcp_resource_names
            .iter()
            .find(|(tool, _)| tool == &name)
        {
            return Some(self.read_mcp_resource(logical_uri));
        }
        if let Some((_, logical_name)) =
            self.mcp_prompt_names.iter().find(|(tool, _)| tool == &name)
        {
            return Some(self.get_mcp_prompt(logical_name, &arguments));
        }
        let result = match name.as_str() {
            "write_file" => outcome_result(write::write_file(&self.paths, &arguments)),
            "Edit_file" => outcome_result(edit::edit_file(&self.paths, &arguments)),
            "bash" => self.run_command(&arguments, Shell::Bash, cancel),
            "powershell" => self.run_command(&arguments, Shell::PowerShell, cancel),
            "skill_search" => outcome_result(skills::skill_search(
                self.paths.root(),
                &self.config_env,
                &self.skill_rerank,
                &self.search_embedding,
                &arguments,
            )),
            "monitor" => self.run_monitor(&arguments, cancel),
            "worklog" => outcome_result(worklog::worklog_dispatch(
                &self.worklog,
                &self.search_embedding,
                &arguments,
            )),
            "memory" => outcome_result(memory::memory_dispatch(&self.memory, &arguments)),
            "web_search" => outcome_result(web_search::web_search(&self.web_search, &arguments)),
            "fetcher" => outcome_result(fetcher::fetcher(&self.fetcher, &arguments)),
            "image_gen" => outcome_result(image_gen::image_gen(&self.image_gen, &arguments)),
            "tts_synthesize" => match self.tts.as_ref() {
                Some(tts) => tts.tts_synthesize(&arguments),
                None => text_failure(&ToolError::new("TTS 未启用。")),
            },
            "windows_clipboard" => outcome_result(windows::windows_clipboard(&arguments)),
            "advisor" => outcome_result(advisor::advisor(&self.advisor, &arguments)),
            "config_edit" => outcome_result(config_tool::config_edit(&self.config_env, &arguments)),
            // 推送消息本身由宿主在消费 `ToolFinished` 时取 `arguments.message`；
            // 执行层只负责让内核看到一次成功结果，避免调用悬空。
            "notify_user" => text_success("已推送到用户前台。".to_string()),
            _ => return None,
        };
        Some(ToolExecution {
            result,
            ..ToolExecution::default()
        })
    }

    fn call_mcp_tool(&self, name: &str, arguments: &Map<String, Value>) -> ToolExecution {
        let Some(manager) = self.mcp.as_ref() else {
            return ToolExecution::default();
        };
        let result = manager.call_tool(name, arguments);
        ToolExecution {
            result: from_controllers(mcp_tool_result(mcp_fields(
                result.ok,
                &result.server_name,
                &result.tool_name,
                &result.audit_id,
                result.duration_ms,
                result.error_code.as_deref().unwrap_or_default(),
                result.retryable,
                &result.output,
                &result.full_output,
            ))),
            ..ToolExecution::default()
        }
    }

    fn read_mcp_resource(&self, logical_uri: &str) -> ToolExecution {
        let Some(manager) = self.mcp.as_ref() else {
            return ToolExecution::default();
        };
        let result = manager.read_resource(logical_uri);
        ToolExecution {
            result: from_controllers(mcp_resource_result(mcp_fields(
                result.ok,
                &result.server_name,
                &result.uri,
                "",
                result.duration_ms,
                result.error_code.as_deref().unwrap_or_default(),
                result.retryable,
                &result.output,
                &result.full_output,
            ))),
            ..ToolExecution::default()
        }
    }

    fn get_mcp_prompt(&self, logical_name: &str, arguments: &Map<String, Value>) -> ToolExecution {
        let Some(manager) = self.mcp.as_ref() else {
            return ToolExecution::default();
        };
        // 与 Python 一致：`arguments` 缺失按空对象处理，给了非对象直接拒绝。
        let prompt_arguments = match arguments.get("arguments") {
            None => Some(Map::new()),
            Some(Value::Object(map)) => Some(map.clone()),
            Some(_) => None,
        };
        let Some(prompt_arguments) = prompt_arguments else {
            return ToolExecution {
                result: from_controllers(mcp_prompt_arguments_error()),
                ..ToolExecution::default()
            };
        };
        let result = manager.get_prompt(logical_name, Some(&prompt_arguments));
        ToolExecution {
            result: from_controllers(mcp_prompt_result(mcp_fields(
                result.ok,
                &result.server_name,
                &result.prompt_name,
                "",
                result.duration_ms,
                result.error_code.as_deref().unwrap_or_default(),
                result.retryable,
                &result.output,
                &result.full_output,
            ))),
            ..ToolExecution::default()
        }
    }

    fn run_command(
        &self,
        arguments: &Map<String, Value>,
        shell: Shell,
        cancel: &CancelToken,
    ) -> ToolResult {
        // 真隔离下 `bash` 曾经一律拒绝：Git Bash 是 MSYS/Cygwin 程序，启动时要打开
        // `/dev/null`（映射到 `NUL` 设备），而 AppContainer 身份对这个设备拿不到任何访问权
        // （实测 `CreateFileW` 返回 ERROR_ACCESS_DENIED 5），于是 `bash.exe` 在 DLL 初始化
        // 阶段就以 0xC0000142 退出。这条限制依然成立，但**换执行形态**就能绕开它——
        // 隔离时改由自带的 `omnicrawl-brush`（纯 Rust 的 bash/POSIX 兼容 shell）解释同一份
        // 脚本：它不经 MSYS、不打开 `NUL`，而它自己仍是独立进程、依旧以容器身份启动，
        // 它 spawn 的外部程序同样继承容器令牌。所以隔离没有放松，只是换了实现者。
        // 绝不能改成「在宿主进程内解释脚本」——那会让脚本里每条命令都以宿主权限执行。
        let notice = if let Some(Value::String(command)) = arguments.get("command") {
            self.sandbox.dry_run_notice_for_command(command)
        } else {
            String::new()
        };
        let outcome = self.commands.run_shell(arguments, shell, cancel);
        match outcome {
            Ok(outcome) => command_result(outcome.ok, attach_notice(outcome.output, &notice)),
            Err(error) => text_failure(&error),
        }
    }

    fn run_monitor(&self, arguments: &Map<String, Value>, cancel: &CancelToken) -> ToolResult {
        match self.monitors.run_cancellable(arguments, cancel) {
            Ok(outcome) => command_result(outcome.ok, outcome.output),
            Err(error) => text_failure(&error),
        }
    }
}

/// 旧会话可能模仿历史转录调用已合并或已移除的旧工具名：返回一次即可纠正的文本错误，不注册别名。
fn legacy_tool_hint(name: &str) -> Option<String> {
    if name == "read" {
        return Some(
            "未知工具 read：read 工具已移除，读取文件请改用 bash 或 powershell 命令\
             （如 cat/sed -n 或 Get-Content）重试。"
                .to_string(),
        );
    }
    let (tool, label, action) = match name {
        "worklog_search" => ("worklog", "工作日志的六个工具已合并为 worklog", "search"),
        "worklog_read" => ("worklog", "工作日志的六个工具已合并为 worklog", "read"),
        "worklog_write" => ("worklog", "工作日志的六个工具已合并为 worklog", "write"),
        "worklog_append" => ("worklog", "工作日志的六个工具已合并为 worklog", "append"),
        "worklog_list" => ("worklog", "工作日志的六个工具已合并为 worklog", "list"),
        "worklog_delete" => ("worklog", "工作日志的六个工具已合并为 worklog", "delete"),
        "memory_search" => ("memory", "记忆的五个工具已合并为 memory", "search"),
        "memory_read" => ("memory", "记忆的五个工具已合并为 memory", "read"),
        "memory_expand_related" => ("memory", "记忆的五个工具已合并为 memory", "expand_related"),
        "memory_write" => ("memory", "记忆的五个工具已合并为 memory", "write"),
        "memory_delete" => ("memory", "记忆的五个工具已合并为 memory", "delete"),
        "subagent_run" => ("subagent", "子代理的六个工具已合并为 subagent", "run"),
        "subagent_wait" => ("subagent", "子代理的六个工具已合并为 subagent", "wait"),
        "subagent_list" => ("subagent", "子代理的六个工具已合并为 subagent", "list"),
        "subagent_cancel" => ("subagent", "子代理的六个工具已合并为 subagent", "cancel"),
        "subagent_apply_worktree" => (
            "subagent",
            "子代理的六个工具已合并为 subagent",
            "apply_worktree",
        ),
        "subagent_discard_worktree" => (
            "subagent",
            "子代理的六个工具已合并为 subagent",
            "discard_worktree",
        ),
        _ => return None,
    };
    Some(format!(
        "未知工具 {name}：{label}，请改用 {tool}(action=\"{action}\") 重试。"
    ))
}

fn outcome_result(outcome: super::error::ToolOutcome) -> ToolResult {
    match outcome {
        Ok(output) => text_success(output),
        Err(error) => text_failure(&error),
    }
}

/// 控制器域的结果类型 → 内核工具结果（去掉 UIKit 侧字段）。
fn from_controllers(result: omnicrawl_controllers::types::ToolResult) -> ToolResult {
    ToolResult {
        ok: result.ok,
        output: result.output,
        full_output: result.full_output,
        error_code: result.error_code,
        retryable: result.retryable,
    }
}

/// 声明里的工具名集合（供测试与诊断）。
pub fn declared_names(registry: &ToolRegistry) -> BTreeSet<String> {
    registry
        .specs()
        .iter()
        .map(|spec| spec.name.clone())
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::web_transport::{WebError, WebRequest, WebResponse, WebTransport};
    use serde_json::json;
    use std::sync::Arc;

    fn registry(name: &str) -> (ToolRegistry, PathBuf) {
        let root = std::env::temp_dir().join(format!("omnicrawl-tui-registry-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let registry =
            ToolRegistry::new(&root, &RegistryOptions::default(), 360).expect("工具表应当构建成功");
        (registry, root)
    }

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            name: name.to_string(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
            id: "c1".to_string(),
            function_name: name.to_string(),
        }
    }

    /// 关掉的内置工具必须真的不进声明表：模型不可见才不可调用。
    ///
    /// 回归的是「设置里关掉了、启动后仍然可调」：`RegistryOptions::disabled_tools`
    /// 若在装配时漏填，`build_agent_tools` 的过滤就退化成不过滤（空表即全放行）。
    #[test]
    fn disabled_tools_stay_out_of_the_table() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-disabled");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let options = RegistryOptions {
            disabled_tools: vec!["powershell".to_string(), "web_search".to_string()],
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        let names = declared_names(&registry);
        assert!(
            !names.contains("powershell"),
            "关掉的工具不得进表：{names:?}"
        );
        assert!(
            !names.contains("web_search"),
            "关掉的工具不得进表：{names:?}"
        );
        assert!(names.contains("read_image"), "其余工具照旧进表：{names:?}");
        assert!(!names.contains("read"), "read 已移除，不得进表：{names:?}");
    }

    /// 编辑锁不落进工作区：`Edit_file` 的锁文件进用户配置目录，项目树保持干净。
    #[test]
    fn edit_lock_lands_in_the_config_dir_not_the_workspace() {
        let root = std::env::temp_dir().join("omnicrawl-registry-edit-lock");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let options = RegistryOptions {
            config_env: Some(omnicrawl_config::core::runtime::ConfigEnvironment::new(
                &root, "windows",
            )),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");

        std::fs::write(root.join("note.md"), "旧内容\n").expect("预置文件");
        let result = registry
            .execute(&call(
                "Edit_file",
                json!({"path": "note.md", "old_text": "旧内容", "new_text": "新内容"}),
            ))
            .expect("Edit_file 应当可用");
        assert!(result.ok, "编辑应当成功：{:?}", result.output);

        assert!(
            !root.join("note.md.omnicrawl.edit.lock").exists(),
            "工作区里不该出现锁文件"
        );
        let locks = std::fs::read_dir(root.join(".OmniCrawl").join("edit-locks"))
            .expect("锁目录应当存在")
            .count();
        assert_eq!(locks, 1, "锁应当落在配置目录");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 无人值守白名单只留列出的工具：表里没有的既不可见、也执行不了。
    ///
    /// 这是 MQTT 回路的安全面——模型由传感器报文触发，报文本身来自现场设备，
    /// 不能因为「工具默认全开」就把 shell 交出去。
    #[test]
    fn worklog_allowlist_preserves_read_only_actions() {
        let root = std::env::temp_dir().join(format!("oc-log-allow-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for key in ["worklog.search", "worklog_search"] {
            let options = RegistryOptions {
                allowed_tools: Some(vec![key.to_string()]),
                worklog_root: Some(root.clone()),
                ..Default::default()
            };
            let registry = ToolRegistry::new(&root, &options, 60).unwrap();
            let spec = registry
                .specs()
                .iter()
                .find(|s| s.name == "worklog")
                .unwrap();
            let schema: Value = serde_json::from_str(&spec.argument_schema).unwrap();
            assert_eq!(schema["properties"]["action"]["enum"], json!(["search"]));
            for action in ["write", "delete", "read"] {
                let result = registry
                    .execute(&call(
                        "worklog",
                        json!({"action":action,"path":"test.md","content":"x"}),
                    ))
                    .unwrap();
                assert!(
                    !result.ok
                        && result.output.contains("invalid_arguments")
                        && result.output.contains("action"),
                    "{}",
                    result.output
                );
                assert!(!root.join("test.md").exists());
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn allowed_tools_keep_only_the_listed_ones() {
        let root = std::env::temp_dir().join("omnicrawl-registry-allowed");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let options = RegistryOptions {
            allowed_tools: Some(vec!["read_image".to_string(), "config_edit".to_string()]),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        let names = declared_names(&registry);
        assert!(names.contains("config_edit"), "白名单内工具应当进表：{names:?}");
        assert!(
            names.contains("read_image"),
            "白名单内工具应当进表：{names:?}"
        );
        assert!(!names.contains("bash"), "白名单外工具不得进表：{names:?}");
        assert!(
            !names.contains("write_file"),
            "白名单外工具不得进表：{names:?}"
        );
        // 执行面同样兜住：不进表的名字宿主一律不认，模型硬编也调不动。
        assert!(registry
            .execute(&call("bash", json!({"command": "echo hi"})))
            .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn table_declares_only_tools_this_host_can_run() {
        let (registry, _root) = registry("table");
        let names = declared_names(&registry);
        for expected in [
            "write_file",
            "Edit_file",
            "bash",
            "powershell",
            "skill_search",
            "monitor",
            "worklog",
            "web_search",
            "fetcher",
            "image_gen",
            // 视觉工具始终进表（与 Python `_build_tools` 一致），图片去向由内核路由。
            "read_image",
            "config_edit",
        ] {
            assert!(names.contains(expected), "缺少 {expected}：{names:?}");
        }
        // 桌面操作由专职 Computer Use 子代理全权负责：主代理只保留 `computer_use` 入口，
        // 不直接持有 windows_*（子代理在自己的子回合里按自己的白名单调用它们）。
        for hidden in [
            "list",
            "find",
            "grep",
            "git",
            "read",
            "subagent",
            "worklog_search",
            "worklog_read",
            "worklog_write",
            "worklog_append",
            "worklog_list",
            "worklog_delete",
            "memory",
            "windows_window",
            "windows_control",
            "windows_input",
            "windows_clipboard",
            "windows_screenshot",
            "windows_batch",
        ] {
            assert!(!names.contains(hidden), "{hidden} 不该出现：{names:?}");
        }
        // 内核自持的三个工具仍在表里（界面负责交互）。
        for meta in META_RUNNERS {
            assert!(names.contains(meta), "缺少 {meta}");
        }
    }

    /// `config_edit` 真的经工具表读配置：读出来的是注入环境指到的文件，不是进程家目录。
    ///
    /// 顺带钉住两点：写操作在声明里标了需要确认；`RegistryOptions.config_env` 一旦漏接，
    /// 工具就会去读真实用户配置，这个用例会立刻发现。
    #[test]
    fn config_edit_reads_and_writes_through_the_registry() {
        let root = std::env::temp_dir().join("omnicrawl-config-edit-registry");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".OmniCrawl")).expect("建配置目录");
        std::fs::write(
            root.join(".OmniCrawl").join("config.toml"),
            "[approval]
mode = \"review\"
",
        )
        .expect("写测试配置");
        let options = RegistryOptions {
            config_env: Some(omnicrawl_config::core::runtime::ConfigEnvironment::new(
                &root, "windows",
            )),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        let names = declared_names(&registry);
        assert!(names.contains("config_edit"), "配置工具应当进表：{names:?}");
        let spec = registry
            .specs()
            .iter()
            .find(|spec| spec.name == "config_edit")
            .expect("config_edit 声明");
        assert!(spec.requires_confirmation, "写配置必须走确认/审查");

        let read = registry
            .execute(&call("config_edit", json!({"action": "read"})))
            .expect("宿主认识这个工具");
        assert!(read.ok, "{}", read.output);
        assert!(read.output.contains("mode = \"review\""), "{}", read.output);

        let written = registry
            .execute(&call(
                "config_edit",
                json!({"action": "set", "path": "memory.enabled", "value": true}),
            ))
            .expect("宿主认识这个工具");
        assert!(written.ok, "{}", written.output);
        let text =
            std::fs::read_to_string(root.join(".OmniCrawl").join("config.toml")).expect("读回配置");
        assert!(
            text.contains("[memory]") && text.contains("enabled = true"),
            "新段应当写进去：{text}"
        );
        assert!(
            text.contains("mode = \"review\""),
            "其余配置段必须保留：{text}"
        );

        // 显式 file 落到对应文件，且不碰主配置。
        let models = registry
            .execute(&call(
                "config_edit",
                json!({"action": "set", "file": "models", "path": "llm.defaults.context_window_tokens", "value": 200000}),
            ))
            .expect("宿主认识这个工具");
        assert!(models.ok, "{}", models.output);
        let models_text = std::fs::read_to_string(root.join(".OmniCrawl").join("models.toml"))
            .expect("读回模型配置");
        assert!(
            models_text.contains("context_window_tokens = 200000"),
            "{models_text}"
        );
        let config_text =
            std::fs::read_to_string(root.join(".OmniCrawl").join("config.toml")).expect("读回配置");
        assert!(
            !config_text.contains("context_window_tokens"),
            "写 models.toml 不得污染 config.toml：{config_text}"
        );
    }

    #[test]
    fn session_snapshot_preserves_resources_and_the_old_memory_binding() {
        let (registry, _root) = registry("session-snapshot");
        let old_id = registry.memory.session_id.clone();
        let next = registry.for_session(Some("20260102-000000-abcdef".to_string()));
        assert_eq!(registry.memory.session_id, old_id);
        assert_eq!(
            next.memory.session_id.as_deref(),
            Some("20260102-000000-abcdef")
        );
        assert!(next.memory.session_enabled);
        assert!(Arc::ptr_eq(&registry.commands, &next.commands));
        assert!(Arc::ptr_eq(&registry.worklog, &next.worklog));
        assert!(Arc::ptr_eq(&registry.sandbox, &next.sandbox));
        assert_eq!(registry.declarations(), next.declarations());
    }

    #[test]
    fn declarations_carry_real_parameter_schemas() {
        let (registry, _root) = registry("declarations");
        let declarations = registry.declarations();
        assert!(
            !declarations
                .iter()
                .any(|item| item["function"]["name"] == "read"),
            "read 已移除，声明表里不应再有它"
        );
        let read_image = declarations
            .iter()
            .find(|item| item["function"]["name"] == "read_image")
            .expect("read_image 声明");
        assert_eq!(read_image["type"], "function");
        assert_eq!(read_image["function"]["parameters"]["type"], "object");
        assert_eq!(
            read_image["function"]["parameters"]["properties"]["path"]["type"],
            "string"
        );
        let description = read_image["function"]["description"].as_str().unwrap_or_default();
        assert!(!description.contains('\n'), "描述应当折叠空白");

        let bash = declarations
            .iter()
            .find(|item| item["function"]["name"] == "bash")
            .expect("bash 声明");
        assert_eq!(bash["function"]["parameters"]["required"][0], "command");
    }

    #[test]
    fn read_is_removed_and_points_to_shell_tools() {
        let (registry, _root) = registry("read-removed");
        assert!(!declared_names(&registry).contains("read"));
        assert!(registry.specs().iter().all(|spec| spec.name != "read"));
        let result = registry
            .execute(&call("read", json!({"path": "a.txt"})))
            .expect("旧名应返回一次纠正提示");
        assert!(!result.ok);
        assert!(result.output.contains("read 工具已移除"), "{}", result.output);
        assert!(result.output.contains("bash"), "{}", result.output);
        assert!(result.output.contains("powershell"), "{}", result.output);
    }

    #[test]
    fn argument_aliases_are_normalized_before_execution() {
        let (registry, root) = registry("aliases");
        std::fs::write(root.join("a.txt"), "x\n").expect("写测试文件");
        // oldText / newText 是工具表声明的别名。
        let result = registry
            .execute(&call(
                "Edit_file",
                json!({"path": "a.txt", "oldText": "x", "newText": "y"}),
            ))
            .expect("别名参数应当被归一化");
        assert!(result.ok, "{}", result.output);
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "y\n");
    }

    #[test]
    fn invalid_arguments_return_structured_error() {
        let (registry, _root) = registry("invalid");
        let result = registry
            .execute(&call("bash", json!({"timeout_seconds": 9999})))
            .expect("bash 应当被本宿主处理");
        assert!(!result.ok);
        // 结构化错误信封把码与可重试标记写进 JSON 载荷（与 Python `_error_result` 一致）。
        assert!(
            result.output.contains("\"code\": \"invalid_arguments\""),
            "{}",
            result.output
        );
        assert!(
            result.output.contains("\"retryable\": true"),
            "{}",
            result.output
        );
        assert!(result.output.contains("command"), "{}", result.output);
    }

    #[test]
    fn unknown_tools_are_left_to_the_caller() {
        let (registry, _root) = registry("unknown");
        assert!(registry
            .execute(&call("advisor", json!({"question": "?"})))
            .is_none());
        assert!(registry.execute(&call("update_todos", json!({}))).is_none());
        assert!(registry.execute(&call("no_such_tool", json!({}))).is_none());
    }

    #[test]
    fn monitor_starts_and_reports_through_the_registry() {
        let (registry, _root) = registry("monitor");
        let result = registry
            .execute(&call("monitor", json!({"action": "list"})))
            .expect("monitor 应当被本宿主处理");
        assert!(result.ok, "{}", result.output);
        assert_eq!(result.output, "当前没有后台任务。");

        let empty = registry
            .execute(&call(
                "monitor",
                json!({"action": "start", "command": "  "}),
            ))
            .expect("monitor 应当被本宿主处理");
        assert!(!empty.ok);
        assert_eq!(empty.output, "启动监控时 command 不能为空。");
    }

    #[test]
    fn edit_executes_and_reports_through_the_registry() {
        let (registry, root) = registry("edit");
        std::fs::write(root.join("a.txt"), "old\n").expect("写测试文件");
        let result = registry
            .execute(&call(
                "Edit_file",
                json!({"path": "a.txt", "old_text": "old", "new_text": "new"}),
            ))
            .expect("Edit_file 应当被本宿主处理");
        assert!(result.ok, "{}", result.output);
        assert!(
            result.output.starts_with("已修改 a.txt，替换 1 处。"),
            "{}",
            result.output
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).expect("读回"),
            "new\n"
        );
    }

    /// `computer_use` 只受自己的开关控制：普通子代理关闭时它照样进表，且不会把
    /// `subagent` 一起带出来（注册条件看的是角色清单，不是总开关）。
    #[test]
    fn computer_use_registers_independently_from_subagents() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-computer-use");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");

        // 桌面开、子代理关：只有 computer_use，且不出现 subagent。
        let options = RegistryOptions {
            computer_use: true,
            subagent_roles: Vec::new(),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        let names = declared_names(&registry);
        assert!(names.contains("computer_use"), "{names:?}");
        assert!(!names.contains("subagent"), "{names:?}");

        // 桌面关：不进表。
        let options = RegistryOptions {
            computer_use: false,
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        assert!(!declared_names(&registry).contains("computer_use"));
    }

    #[test]
    fn tts_tool_registers_only_when_enabled() {
        let (disabled, _root) = registry("tts-disabled");
        assert!(!declared_names(&disabled).contains("tts_synthesize"));

        let root = std::env::temp_dir().join("omnicrawl-tui-registry-tts");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let options = RegistryOptions {
            tts: Some(Arc::new(TtsOptions::new(
                omnicrawl_config::features::tts::TtsConfiguration {
                    enabled: true,
                    auto_play: false,
                    ..Default::default()
                },
                crate::tools::tts::tts_backend(
                    &omnicrawl_config::features::tts_cloud::TtsCloudConfiguration::default(),
                    omnicrawl_config::features::tts_cloud::TtsApiConfiguration::default(),
                    omnicrawl_config::features::tts_cloud::GeminiTtsConfiguration::default(),
                    omnicrawl_config::features::tts_cloud::DeepSeekTtsConfiguration::default(),
                ),
                root.clone(),
            ))),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        assert!(declared_names(&registry).contains("tts_synthesize"));

        let result = registry
            .execute(&call("tts_synthesize", json!({"text": "   "})))
            .expect("tts_synthesize 应当被本宿主处理");
        assert!(!result.ok);
        assert_eq!(result.output, r#"{"ok":false,"error":"text 不能为空。"}"#);
    }

    #[test]
    fn worklog_tools_run_through_the_registry() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-worklog");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let worklog_root = root.join("kb");
        let options = RegistryOptions {
            worklog_root: Some(worklog_root.clone()),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");

        let written = registry
            .execute(&call(
                "worklog",
                json!({
                    "action": "write",
                    "path": "projects/demo/note",
                    "content": "正文",
                    "title": "示例",
                    "mode": "create",
                }),
            ))
            .expect("worklog write 应当被本宿主处理");
        assert!(written.ok, "{}", written.output);
        assert!(worklog_root.join("projects/demo/note.md").is_file());
        assert!(worklog_root.join("INDEX.md").is_file());

        let listed = registry
            .execute(&call("worklog", json!({"action": "list"})))
            .expect("worklog list 应当被本宿主处理");
        assert!(listed.ok, "{}", listed.output);
        assert!(
            listed
                .output
                .contains("\"path\": \"projects/demo/note.md\""),
            "{}",
            listed.output
        );

        let searched = registry
            .execute(&call(
                "worklog",
                json!({"action": "search", "query": "正文"}),
            ))
            .expect("worklog search 应当被本宿主处理");
        assert!(searched.ok, "{}", searched.output);
        assert!(
            searched.output.contains("\"score\":"),
            "{}",
            searched.output
        );

        // 扁平 schema 放行的跨动作字段由分发入口按动作拒绝。
        let rejected = registry
            .execute(&call(
                "worklog",
                json!({"action": "search", "query": "正文", "content": "不该出现"}),
            ))
            .expect("worklog 应当被本宿主处理");
        assert!(!rejected.ok);
        assert!(
            rejected.output.contains("search 不支持参数 content"),
            "{}",
            rejected.output
        );
        assert!(
            rejected.output.contains("search 可用字段"),
            "{}",
            rejected.output
        );

        let deleted = registry
            .execute(&call(
                "worklog",
                json!({"action": "delete", "path": "projects/demo/note"}),
            ))
            .expect("worklog delete 应当被本宿主处理");
        assert!(deleted.ok, "{}", deleted.output);
        assert!(!worklog_root.join("projects/demo/note.md").exists());
    }

    #[test]
    fn legacy_tool_names_return_correction_hint() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-worklog-legacy");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let registry =
            ToolRegistry::new(&root, &RegistryOptions::default(), 360).expect("工具表应当构建成功");
        for (legacy, tool, action) in [
            ("worklog_search", "worklog", "search"),
            ("worklog_read", "worklog", "read"),
            ("worklog_write", "worklog", "write"),
            ("worklog_append", "worklog", "append"),
            ("worklog_list", "worklog", "list"),
            ("worklog_delete", "worklog", "delete"),
            ("memory_search", "memory", "search"),
            ("memory_read", "memory", "read"),
            ("memory_expand_related", "memory", "expand_related"),
            ("memory_write", "memory", "write"),
            ("memory_delete", "memory", "delete"),
            ("subagent_run", "subagent", "run"),
            ("subagent_wait", "subagent", "wait"),
            ("subagent_list", "subagent", "list"),
            ("subagent_cancel", "subagent", "cancel"),
            ("subagent_apply_worktree", "subagent", "apply_worktree"),
            ("subagent_discard_worktree", "subagent", "discard_worktree"),
        ] {
            let result = registry
                .execute(&call(legacy, json!({})))
                .expect("旧名应走提示兜底而不是静默忽略");
            assert!(!result.ok, "{legacy} 不应被当作可用工具");
            assert!(
                result
                    .output
                    .contains(&format!("{tool}(action=\"{action}\")")),
                "{legacy}: {}",
                result.output
            );
        }
        assert!(registry.execute(&call("no_such_tool", json!({}))).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `skill_search` 经工具表可取到工作区内的 Skill（默认不开重排）。
    #[test]
    fn skill_search_runs_through_the_registry() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-skill");
        let _ = std::fs::remove_dir_all(&root);
        let skill_dir = root.join(".omnicrawl").join("skills").join("demo");
        std::fs::create_dir_all(&skill_dir).expect("建 skill 目录");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: 演示用 Skill\n---\n\n正文\n",
        )
        .expect("写 SKILL.md");

        let registry =
            ToolRegistry::new(&root, &RegistryOptions::default(), 360).expect("工具表应当构建成功");
        let found = registry
            .execute(&call(
                "skill_search",
                json!({"scope": "project", "query": "demo"}),
            ))
            .expect("skill_search 应当被本宿主处理");
        assert!(found.ok, "{}", found.output);
        assert!(
            found.output.contains("\"name\": \"demo\""),
            "{}",
            found.output
        );
        assert!(
            found.output.contains("\"scope\": \"project\""),
            "{}",
            found.output
        );
    }

    #[test]
    fn worklog_tools_follow_the_switch() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-worklog-switch");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");

        let on = RegistryOptions {
            worklog_enabled: true,
            worklog_root: Some(root.join("kb-on")),
            ..RegistryOptions::default()
        };
        let names =
            declared_names(&ToolRegistry::new(&root, &on, 360).expect("工具表应当构建成功"));
        for expected in WORKLOG_RUNNERS {
            assert!(names.contains(expected), "开关开启时缺少 {expected}");
        }

        // 关掉之后整组消失：模型看不到入口，也就不会去调用必然失败的 `worklog`。
        let off = RegistryOptions {
            worklog_enabled: false,
            worklog_root: Some(root.join("kb-off")),
            ..RegistryOptions::default()
        };
        let names =
            declared_names(&ToolRegistry::new(&root, &off, 360).expect("工具表应当构建成功"));
        for gone in WORKLOG_RUNNERS {
            assert!(!names.contains(gone), "开关关闭时不该出现 {gone}");
        }
        // 别的组不受牵连（记忆组在 default() 里本就是关闭的，换 core 工具做对照）。
        assert!(names.contains("read_image"), "核心工具不该被连坐");
        assert!(names.contains("web_search"), "联网工具不该被连坐");
    }

    #[test]
    fn memory_tools_register_and_run_when_enabled() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-memory");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let options = RegistryOptions {
            memory_enabled: true,
            memory: MemoryOptions {
                project_directory: ".omnicrawl/.oclmemory".to_string(),
                project_enabled: true,
                ..MemoryOptions::default()
            },
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        let names = declared_names(&registry);
        for expected in MEMORY_RUNNERS {
            assert!(names.contains(expected), "缺少 {expected}：{names:?}");
        }
        assert!(!names.iter().any(|name| name.starts_with("memory_")), "{names:?}");

        let missing_action = registry
            .execute(&call("memory", json!({"query": "Rust 化"})))
            .expect("memory 应当被本宿主处理");
        assert!(!missing_action.ok);
        assert!(
            missing_action.output.contains("invalid_arguments")
                && missing_action.output.contains("action"),
            "{}",
            missing_action.output
        );
        let bad_action = registry
            .execute(&call("memory", json!({"action": "bogus"})))
            .expect("memory 应当被本宿主处理");
        assert!(!bad_action.ok);
        assert!(
            bad_action.output.contains("invalid_arguments")
                && bad_action.output.contains("action"),
            "{}",
            bad_action.output
        );

        let written = registry
            .execute(&call(
                "memory",
                json!({
                    "action": "write",
                    "memories": [{
                        "content": "内核工具已经用 Rust 化。",
                        "related_directories": ["rust/crates"],
                    }],
                }),
            ))
            .expect("memory write 应当被本宿主处理");
        assert!(written.ok, "{}", written.output);

        let searched = registry
            .execute(&call(
                "memory",
                json!({"action": "search", "query": "Rust 化", "reason": "确认写入生效"}),
            ))
            .expect("memory search 应当被本宿主处理");
        assert!(searched.ok, "{}", searched.output);
        assert!(searched.output.contains("\"id\":"), "{}", searched.output);

        // 删除走同一条分发：先取 id 再删，删完检索不到。
        let found: serde_json::Value = serde_json::from_str(&searched.output).expect("结果是 JSON");
        let memory_id = found[0]["id"].as_str().expect("有 id").to_string();
        let deleted = registry
            .execute(&call(
                "memory",
                json!({"action": "delete", "memory_ids": [memory_id]}),
            ))
            .expect("memory delete 应当被本宿主处理");
        assert!(deleted.ok, "{}", deleted.output);
        assert!(
            deleted.output.contains("\"deleted_count\": 1"),
            "{}",
            deleted.output
        );
    }

    /// 联网工具的传输桩：搜索端点返回结果页，其余返回普通页面。
    struct StubTransport;

    impl WebTransport for StubTransport {
        fn send(&self, request: &WebRequest) -> Result<WebResponse, WebError> {
            let body = if request.url.contains("duckduckgo.com") {
                r#"<a class="result__a" href="https://example.com/1">标题一</a>
<a class="result__snippet">摘要一</a>"#
            } else if request.url.contains("/images/generations") {
                r#"{"data": [{"b64_json": "aGVsbG8=", "output_format": "png"}]}"#
            } else {
                "<html><head><title>示例页</title></head><body><main><p>正文内容</p></main></body></html>"
            };
            Ok(WebResponse {
                status: 200,
                final_url: request.url.clone(),
                body: body.as_bytes().to_vec(),
                headers: Vec::new(),
            })
        }
    }

    #[test]
    fn network_tools_run_through_the_registry() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-network");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let transport = Arc::new(StubTransport);
        let options = RegistryOptions {
            web_search: WebSearchOptions {
                transport: transport.clone(),
                // 显式禁用代理：测试不读系统代理、不起网络。
                proxy: Some(String::new()),
                ..WebSearchOptions::default()
            },
            fetcher: FetcherOptions {
                transport,
                ..FetcherOptions::default()
            },
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");

        let searched = registry
            .execute(&call("web_search", json!({"query": "rust 工具"})))
            .expect("web_search 应当被本宿主处理");
        assert!(searched.ok, "{}", searched.output);
        assert!(
            searched.output.contains("来源：duckduckgo"),
            "{}",
            searched.output
        );
        assert!(searched.output.contains("标题一"), "{}", searched.output);

        // 内网地址直连，不触发系统代理检测。
        let fetched = registry
            .execute(&call(
                "fetcher",
                json!({"urls": "http://127.0.0.1/page", "parallel": false}),
            ))
            .expect("fetcher 应当被本宿主处理");
        assert!(fetched.ok, "{}", fetched.output);
        assert!(
            fetched.output.contains("网页抓取完成（1 个 URL"),
            "{}",
            fetched.output
        );
        assert!(
            fetched.output.contains("标题: 示例页"),
            "{}",
            fetched.output
        );
        assert!(
            fetched.output.contains("内容: 正文内容"),
            "{}",
            fetched.output
        );
    }

    #[test]
    fn read_image_returns_a_vision_attachment_through_the_registry() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-image");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        std::fs::write(root.join("pic.png"), b"\x89PNG\r\n\x1a\n0000").expect("写测试图片");
        let registry =
            ToolRegistry::new(&root, &RegistryOptions::default(), 360).expect("工具表应当构建成功");
        // 图片的去向不由工具表决定：默认表里也有 read_image（与 Python `_build_tools` 一致），
        // 未开原生视觉时由 `[vision]` 代理接手，两者都没有时模型只收到图片元数据。
        let default_registry =
            ToolRegistry::new(&root, &RegistryOptions::default(), 360).expect("工具表应当构建成功");
        assert!(declared_names(&default_registry).contains("read_image"));

        let execution = registry
            .execute_with_vision(&call(
                "read_image",
                json!({"path": "pic.png", "prompt": "描述这张图"}),
            ))
            .expect("read_image 应当被本宿主处理");
        assert!(execution.result.ok, "{}", execution.result.output);
        assert!(
            execution
                .result
                .output
                .contains("\"vision_attachment\":true"),
            "{}",
            execution.result.output
        );
        assert_eq!(execution.images.len(), 1);
        assert_eq!(execution.images[0].media_type, "image/png");
        assert_eq!(execution.images[0].filename, "pic.png");
        assert_eq!(execution.vision_prompt, "描述这张图");

        // 纯文本执行体的附件恒为空。
        let plain = registry
            .execute_with_vision(&call("read", json!({"path": "pic.png"})))
            .expect("read 应当被本宿主处理");
        assert!(plain.images.is_empty());
        assert!(plain.vision_prompt.is_empty());
    }

    /// 桌面工具注册进执行表、但不进主代理的声明：宿主能执行子代理发来的调用，
    /// 主代理的模型仍然只看得到 `computer_use` 这一个入口。
    #[test]
    fn desktop_tools_execute_but_are_not_declared() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-windows-declared");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let options = RegistryOptions {
            windows_tools: true,
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");

        // 进执行表：`specs` 里有，`execute` 才找得到执行体（否则回 None 变成「不可用」）。
        let specs: Vec<&str> = registry
            .specs()
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        for tool in WINDOWS_RUNNERS {
            assert!(specs.contains(&tool), "{tool} 应当进执行表：{specs:?}");
        }

        // 不进声明：模型侧看不到它们，桌面操作只能经 `computer_use` 驱动。
        let declared: Vec<String> = registry
            .declarations()
            .iter()
            .filter_map(|item| {
                item.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        for tool in WINDOWS_RUNNERS {
            assert!(
                !declared.contains(&tool.to_string()),
                "{tool} 不该出现在主代理的声明里：{declared:?}"
            );
        }
        assert!(
            declared.iter().any(|name| name == "bash"),
            "其余工具照常声明：{declared:?}"
        );
    }

    /// 桌面操作工具的确认截图必须走宿主同一条视觉附件通路，否则模型仍然看不到画面。
    ///
    /// 这类调用只发生在专职 Computer Use 子代理的子回合里，因此这里显式按子代理的
    /// 工具表构建（主代理的表里没有 `windows_*`）。
    #[cfg(windows)]
    #[test]
    fn windows_input_returns_a_snapshot_through_the_registry() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-windows-snapshot");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let options = RegistryOptions {
            windows_tools: true,
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        // release 未按下时幂等：不产生任何输入事件，却能覆盖「操作后截图」这条通路。
        for (args, status) in [
            (json!({"action": "release", "settle_ms": 0}), true),
            (json!({"action": "release", "observe": "none"}), false),
        ] {
            let result = registry
                .execute_with_vision(&call("windows_input", args))
                .unwrap();
            assert!(result.result.ok, "{}", result.result.output);
            assert!(result.images.is_empty() && result.vision_prompt.is_empty());
            let payload: Value = serde_json::from_str(&result.result.output).unwrap();
            assert_eq!(payload["frame_bound"], false);
            for key in [
                "settled",
                "waited_ms",
                "verified",
                "screen_changed",
                "changed_region",
                "elapsed_ms",
                "foreground_changed",
            ] {
                assert_eq!(payload.get(key).is_some(), status, "{key}");
            }
        }
        let execution = registry
            .execute_with_vision(&call(
                "windows_input",
                json!({"action": "release", "observe": "image"}),
            ))
            .expect("windows_input 应当被本宿主处理");
        assert!(execution.result.ok, "{}", execution.result.output);
        assert!(
            execution.result.output.contains("\"screenshot\""),
            "结果里要有截图的路径与区域：{}",
            execution.result.output
        );
        assert_eq!(execution.images.len(), 1, "确认截图应当作为视觉附件交出去");
        assert_eq!(execution.images[0].media_type, "image/png");
        assert!(execution.images[0].filename.ends_with(".png"));
        assert!(
            execution.vision_prompt.contains("windows_screenshot"),
            "提示词要拦掉多余的补截：{}",
            execution.vision_prompt
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `windows_batch` 也必须真的走注册表执行体，而不只是进 `specs`。
    ///
    /// 用 `dry_run` 验证：整段脚本被解析并走完，但不产生任何输入事件，因此这条用例
    /// 可以在无人值守的测试机上跑。
    #[cfg(windows)]
    #[test]
    fn windows_batch_parses_and_walks_a_script_through_the_registry() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-windows-batch");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let options = RegistryOptions {
            windows_tools: true,
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");

        let execution = registry
            .execute_with_vision(&call(
                "windows_batch",
                json!({
                    "dry_run": true,
                    "steps": [
                        {"op": "click", "at": [10, 20]},
                        {"op": "repeat", "times": 2, "steps": [{"op": "wait", "ms": 1}]}
                    ]
                }),
            ))
            .expect("windows_batch 应当被本宿主处理");
        assert!(execution.result.ok, "{}", execution.result.output);
        assert!(
            execution.result.output.contains("\"completed\": 3"),
            "预演应当走完全部步骤：{}",
            execution.result.output
        );
        assert!(execution.images.is_empty(), "预演不该产生截图");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn image_gen_writes_files_through_the_registry() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-image-gen");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let options = RegistryOptions {
            image_gen: ImageGenOptions {
                transport: Arc::new(StubTransport),
                enabled: true,
                api_key: "test-key".to_string(),
                ..ImageGenOptions::default()
            },
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");

        let result = registry
            .execute(&call("image_gen", json!({"prompt": "一只猫"})))
            .expect("image_gen 应当被本宿主处理");
        assert!(result.ok, "{}", result.output);
        assert!(
            result
                .output
                .starts_with("已生成 1 张图片（模型 gpt-image-2）："),
            "{}",
            result.output
        );

        let images = root.join(".omnicrawl").join(".agent_tmp").join("images");
        let entries: Vec<std::fs::DirEntry> = std::fs::read_dir(&images)
            .expect("默认图片目录应当存在")
            .flatten()
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            std::fs::read(entries[0].path()).expect("读生成的图片"),
            b"hello"
        );

        // 未启用时同一个工具给出明确错误（与 Python 一致：工具始终进表）。
        let disabled =
            ToolRegistry::new(&root, &RegistryOptions::default(), 360).expect("工具表应当构建成功");
        let result = disabled
            .execute(&call("image_gen", json!({"prompt": "一只猫"})))
            .expect("image_gen 应当被本宿主处理");
        assert!(!result.ok);
        assert!(
            result.output.starts_with("图像生成未启用："),
            "{}",
            result.output
        );
    }

    /// 脚本化 MCP 连接：验证能力进表与三类执行体的分发（不依赖真实子进程）。
    struct FakeConnection;

    impl omnicrawl_mcp::client::McpConnection for FakeConnection {
        fn discover(
            &self,
        ) -> Result<
            omnicrawl_mcp::client::DiscoveredCapabilities,
            omnicrawl_mcp::jsonrpc::McpCallError,
        > {
            let maps = |value: Value| value.as_object().cloned().unwrap_or_default();
            Ok(omnicrawl_mcp::client::DiscoveredCapabilities {
                tools: vec![maps(json!({
                    "name": "read",
                    "description": "读一个文件",
                    "inputSchema": {"type": "object", "required": ["path"]},
                }))],
                resources: vec![maps(json!({"uri": "file:///a", "name": "a"}))],
                prompts: vec![maps(json!({"name": "review", "description": "审查"}))],
            })
        }

        fn call_tool(
            &self,
            _name: &str,
            _arguments: &Map<String, Value>,
        ) -> Result<Map<String, Value>, omnicrawl_mcp::jsonrpc::McpCallError> {
            Ok(json!({"content": [{"type": "text", "text": "内容"}]})
                .as_object()
                .cloned()
                .unwrap_or_default())
        }

        fn read_resource(
            &self,
            uri: &str,
        ) -> Result<Map<String, Value>, omnicrawl_mcp::jsonrpc::McpCallError> {
            Ok(json!({"contents": [{"uri": uri, "text": "正文"}]})
                .as_object()
                .cloned()
                .unwrap_or_default())
        }

        fn get_prompt(
            &self,
            name: &str,
            _arguments: Option<&Map<String, Value>>,
        ) -> Result<Map<String, Value>, omnicrawl_mcp::jsonrpc::McpCallError> {
            Ok(json!({"messages": [{"role": "user", "content": {"type": "text", "text": format!("{name} 模板")}}]})
                .as_object()
                .cloned()
                .unwrap_or_default())
        }

        fn close(&self) {}
    }

    fn mcp_registry(name: &str) -> (ToolRegistry, PathBuf) {
        use omnicrawl_mcp::client::McpConnection;
        use omnicrawl_mcp::config::{McpConfig, McpPolicyConfig, McpServerConfig};

        let root = std::env::temp_dir().join(format!("omnicrawl-tui-mcp-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let mut server = McpServerConfig::new("files", "stdio");
        server.command = Some("npx".to_string());
        let manager = Arc::new(
            McpClientManager::new(
                McpConfig {
                    enabled: true,
                    default_timeout_seconds: 30,
                    servers: vec![(server.name.clone(), server)],
                    policy: McpPolicyConfig::default(),
                    idle_release_seconds: 0,
                },
                &root,
            )
            .with_connector(Arc::new(|_server, _root| {
                Ok(Arc::new(FakeConnection) as Arc<dyn McpConnection>)
            })),
        );
        manager.discover();
        let options = RegistryOptions {
            mcp: Some(manager),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        (registry, root)
    }

    #[test]
    fn mcp_capabilities_enter_the_table_and_run_through_the_manager() {
        let (registry, root) = mcp_registry("wiring");
        let names = declared_names(&registry);
        for expected in [
            "files.read",
            "mcp_read_resource__files:file:///a",
            "mcp_get_prompt__files.review",
        ] {
            assert!(names.contains(expected), "缺少 {expected}：{names:?}");
        }

        let tool = registry
            .execute(&call("files.read", json!({"path": "/tmp/a"})))
            .expect("MCP 工具应当由本宿主执行");
        assert!(tool.ok, "{}", tool.output);
        assert!(
            tool.output.contains("MCP Tool：files.read"),
            "{}",
            tool.output
        );

        let resource = registry
            .execute(&call("mcp_read_resource__files:file:///a", json!({})))
            .expect("MCP 资源读取器应当由本宿主执行");
        assert!(resource.ok, "{}", resource.output);
        assert!(resource.output.contains("正文"), "{}", resource.output);

        let prompt = registry
            .execute(&call(
                "mcp_get_prompt__files.review",
                json!({"arguments": {"path": "a"}}),
            ))
            .expect("MCP Prompt 读取器应当由本宿主执行");
        assert!(prompt.ok, "{}", prompt.output);
        assert!(prompt.output.contains("review 模板"), "{}", prompt.output);

        // 参数不是对象时按 Python 的文案拒绝，不落到管理器。
        let invalid = registry
            .execute(&call(
                "mcp_get_prompt__files.review",
                json!({"arguments": 7}),
            ))
            .expect("MCP Prompt 读取器应当由本宿主执行");
        assert!(
            invalid.output.contains("arguments 必须是 JSON 对象。"),
            "{}",
            invalid.output
        );

        registry.close_mcp();
        let _ = std::fs::remove_dir_all(root);
    }

    /// 沙盒 dry-run 必须真的在 `bash` 的输出里露出提示，而不是只活在配置里。
    #[test]
    fn dry_run_appends_a_notice_to_command_output() {
        let root = std::env::temp_dir().join("omnicrawl-registry-sandbox-notice");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::Off,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            root.clone(),
            root.join(".omnicrawl").join(".agent_tmp"),
        ));
        let options = RegistryOptions {
            sandbox: Some(sandbox.clone()),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功");

        // 只做判定、不真的写盘：命令本身是无副作用的 echo，但引用了工作区外的目标路径。
        let outside = root.join("..").join("outside-sb.txt");
        let command = format!("echo {}", outside.display());
        let result = registry
            .execute(&call("bash", json!({"command": command})))
            .expect("bash 应当被本宿主处理");
        assert!(result.ok, "{}", result.output);
        assert!(
            result.output.contains("[sandbox dry-run]"),
            "缺少 dry-run 提示：{}",
            result.output
        );
        // 记录也进了沙盒（`/sandbox` 与日志据此统计）。
        assert!(!sandbox.blocked_summary().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 真隔离：`powershell` 里读宿主用户目录被拒，工作区内可写，输出带隔离标记。
    ///
    /// 会真的创建 AppContainer 容器并改工作区 ACL，因此只在 Windows 上跑；
    /// 验的是设计文档 §13 P1 的验收条件，不是内部实现。
    #[cfg(windows)]
    #[test]
    fn appcontainer_isolates_the_powershell_tool() {
        // 不能落在 `%TEMP%`（在 `AppData` 下，容器读不到）——那正是沙盒要挡的地方。
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join("sandbox-appcontainer-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            root.clone(),
            root.join(".omnicrawl").join(".agent_tmp"),
        ));
        let options = RegistryOptions {
            sandbox: Some(sandbox),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功");

        let result = registry
            .execute(&call(
                "powershell",
                json!({"command": "Set-Content -Path inside.txt -Value ok; Get-Content inside.txt"}),
            ))
            .expect("powershell 应当被本宿主处理");
        assert!(
            result.output.contains("[sandbox:appcontainer]"),
            "{}",
            result.output
        );
        assert!(result.ok, "工作区内必须能写：{}", result.output);

        // 宿主用户目录在容器内不可见——这正是沙盒存在的理由。
        let denied = registry
            .execute(&call(
                "powershell",
                json!({"command": "Get-ChildItem C:/Users/Administrator -ErrorAction Stop | Out-Null; 'visible'"}),
            ))
            .expect("powershell 应当被本宿主处理");
        assert!(
            !denied.output.contains("visible"),
            "宿主用户目录必须不可读：{}",
            denied.output
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 沙盒内 PowerShell 优先用 7.*：装了 pwsh 就必须真的选中它，并且它得能跑。
    ///
    /// 这条守的是「优先 7.*」这一半。修复前的表现是：容器内 `C:\` 不可遍历，pwsh 建立
    /// `C:` 驱动器失败，它自己的内置模块全部导入不了，于是连 `Write-Output` 都报「无法识别」，
    /// 探测只能一路回退到 5.1——本用例会失败。回退路径本身由
    /// [`crate::sandbox::runtime::tests::powershell_falls_back_to_windows_powershell_last`] 覆盖。
    #[cfg(windows)]
    #[test]
    fn appcontainer_prefers_powershell_7_when_it_works() {
        let env = |name: &str| std::env::var(name).ok();
        let has_pwsh = crate::sandbox::runtime::powershell_candidates(&env)
            .iter()
            .any(|path| {
                path.to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with("pwsh.exe")
            });
        if !has_pwsh {
            // 没装 pwsh 的机器上这条无从验证，交给回退用例。
            return;
        }
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join("sandbox-pwsh-preference-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            root.clone(),
            root.join(".omnicrawl").join(".agent_tmp"),
        ));
        let options = RegistryOptions {
            sandbox: Some(sandbox),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功");
        let result = registry
            .execute(&call(
                "powershell",
                json!({"command": "$PSVersionTable.PSVersion.Major"}),
            ))
            .expect("powershell 应当被本宿主处理");
        let selected = registry
            .sandbox()
            .isolation()
            .ok()
            .and_then(|isolation| isolation.powershell());
        assert!(
            selected
                .as_ref()
                .map(|path| path
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with("pwsh.exe"))
                .unwrap_or(false),
            "装了 pwsh 就必须选中它，实际：{selected:?}"
        );
        assert!(result.ok, "选中 pwsh 后必须能跑命令：{}", result.output);
        assert!(
            result.output.contains('7'),
            "选中 pwsh 时版本应是 7.*：{}",
            result.output
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 真隔离下 `bash` 与 `powershell` 都按 `[tools]` 的配置来：沙盒不再改写工具表。
    ///
    /// 这条曾经断言的是相反的行为（踢掉 `bash`、强行补上 `powershell`）。改的理由是
    /// `bash` 在容器里执行的是自带的 `omnicrawl-brush`，不再必然失败；而擅自打开用户
    /// 关掉的工具，是沙盒代替用户改主意。
    #[cfg(windows)]
    #[test]
    fn appcontainer_keeps_the_tool_table_as_configured() {
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join("sandbox-tool-switch-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            ..Default::default()
        };
        let options = RegistryOptions {
            sandbox: Some(Arc::new(crate::sandbox::Sandbox::new(
                config,
                root.clone(),
                root.join(".omnicrawl").join(".agent_tmp"),
            ))),
            // 与 `[tools]` 的默认一致：`powershell` 关、其余开。
            disabled_tools: vec!["powershell".to_string()],
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功");
        let names = declared_names(&registry);
        assert!(
            names.contains("bash"),
            "真隔离下 bash 仍该进表（执行体是 omnicrawl-brush）：{names:?}"
        );
        assert!(
            !names.contains("powershell"),
            "用户关掉的 powershell 不该被沙盒擅自打开：{names:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 沙盒关闭时工具表一字不改：`[tools]` 关掉的 `powershell` 不能被悄悄打开。
    #[test]
    fn a_disabled_sandbox_leaves_the_tool_table_alone() {
        let options = RegistryOptions {
            disabled_tools: vec!["powershell".to_string()],
            sandbox: Some(Arc::new(crate::sandbox::Sandbox::disabled(
                std::env::temp_dir(),
                std::env::temp_dir(),
            ))),
            ..RegistryOptions::default()
        };
        let registry =
            ToolRegistry::new(std::env::temp_dir(), &options, 60).expect("工具表应当构建成功");
        let names = declared_names(&registry);
        assert!(
            names.contains("bash"),
            "关掉 sandbox 后 bash 照旧在表里：{names:?}"
        );
        assert!(
            !names.contains("powershell"),
            "关掉 sandbox 也不该擅自打开 powershell：{names:?}"
        );
    }

    /// P2：解释器目录未被授权时，沙盒内**如实不可用**，而不是给出误导性报错。
    ///
    /// 这台机器把 node 装在 Program Files 下的 nodejs 目录，而该目录的 DACL 里没有
    /// `ALL APPLICATION PACKAGES`，容器读不到——`node` 必须失败，且失败要说清楚
    /// （"不是内部或外部命令" 是 cmd 的措辞，不该由我们制造）。
    #[cfg(windows)]
    #[test]
    fn appcontainer_reports_interpreters_it_cannot_reach() {
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join("sandbox-interpreter-reach-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            root.clone(),
            root.join(".omnicrawl").join(".agent_tmp"),
        ));
        let isolation = sandbox.isolation().expect("准备隔离环境");
        // 至少要能给出"可用/跳过"两类结论之一，不能全无声息。
        assert!(
            !isolation.runtimes().is_empty() || !isolation.skipped_runtimes().is_empty(),
            "解释器目录既不可用也未报告，用户无从得知原因"
        );
        // 但凡被跳过，必须说明怎么办。
        for (path, reason) in isolation.skipped_runtimes() {
            assert!(
                reason.contains("sandbox.fs") || reason.contains("readable"),
                "跳过的 {} 缺少可操作说明：{reason}",
                path.display()
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 真隔离下 `bash` 必须真的能跑：执行体是自带的 `omnicrawl-brush`。
    ///
    /// 这条用例守住 §25 的全部承诺：容器内 `bash` 不再是"装了却跑不了"的入口。
    /// 它同时验证三件容易分开失效的事：能在容器里启动、内建 coreutils 可用
    /// （`cat`/`wc` 不 spawn 进程，因此不碰 `NUL`）、退出码与管道如实透传。
    #[cfg(windows)]
    #[test]
    fn appcontainer_runs_bash_through_brush() {
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join(format!(
                "sandbox-brush-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            root.clone(),
            root.join(".omnicrawl").join(".agent_tmp"),
        ));
        let options = RegistryOptions {
            sandbox: Some(sandbox),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功");

        // brush 必须位于容器**可读**处：构建目录（`D:\build_temp`）不在授权范围，
        // 直接跑只会得到「拒绝访问」，那样测到的不是通路本身。生产形态里它与主程序
        // 同目录，而安装目录本就在授权范围内；这里把产物复制进授权工作区并临时加进
        // PATH，复现同一个条件。
        //
        // 找不到产物时**跳过**而不是失败：这条用例验证的是通路，不是「有没有构建过」。
        let source = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
            .and_then(|dir| {
                [
                    dir.join("omnicrawl-brush.exe"),
                    dir.join("..").join("omnicrawl-brush.exe"),
                ]
                .into_iter()
                .find(|candidate| candidate.is_file())
            });
        let Some(source) = source else {
            eprintln!("跳过：未找到 omnicrawl-brush 产物，先跑 `cargo build -p omnicrawl-brush`");
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        std::fs::copy(&source, root.join("omnicrawl-brush.exe")).expect("复制 brush 进工作区");
        let original_path = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", format!("{};{}", root.display(), original_path));

        // 写文件再读回来：确认容器内的工作区可写，且内建 `cat` 工作。
        let result = registry
            .execute(&call(
                "bash",
                json!({"command": "printf 'a\\nb\\n' > bt.txt && wc -l < bt.txt && cat bt.txt"}),
            ))
            .expect("bash 应当被本宿主处理");
        let text = result.output.clone();
        assert!(
            !text.contains("omnicrawl-brush"),
            "bash 不该再报执行体缺失：{text}"
        );
        assert!(result.ok, "沙盒内 bash 应当执行成功：{text}");
        assert!(text.contains('2'), "wc -l 应给出 2 行：{text}");
        assert!(
            text.contains('a') && text.contains('b'),
            "cat 应读回内容：{text}"
        );

        // 退出码必须如实透传，否则调用方无法判断成败。
        let status = registry
            .execute(&call("bash", json!({"command": "exit 7"})))
            .expect("bash 应当被本宿主处理");
        assert!(!status.ok, "退出码 7 应当被判定为失败：{}", status.output);

        std::env::set_var("PATH", original_path);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 沙盒内必须能删掉自己创建的东西。
    ///
    /// 授权掩码曾经只给 `GENERIC_READ|WRITE|EXECUTE`，其中**不含删除**：
    /// 目录能建、文件能写，但 `Remove-Item`、`rmdir /s`、`Directory.Delete`
    /// 一律报「访问被拒绝」。删除刚生成的构建产物是最日常的动作，
    /// 这条用例守住 `DELETE`/`FILE_DELETE_CHILD` 不被删掉。
    #[cfg(windows)]
    #[test]
    fn appcontainer_can_delete_what_it_created() {
        // 目录名唯一：容器 SID 由工作区派生，复用同名目录会让这条用例拿到上一次运行
        // 留下的 ACE 与残留文件，测到的就不是「首次进入容器」的真实条件。
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join(format!(
                "sandbox-delete-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis())
                    .unwrap_or_default()
            ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            ..Default::default()
        };
        let options = RegistryOptions {
            sandbox: Some(Arc::new(crate::sandbox::Sandbox::new(
                config,
                root.clone(),
                root.join(".omnicrawl").join(".agent_tmp"),
            ))),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功");

        let result = registry
            .execute(&call(
                "powershell",
                json!({"command": "New-Item -ItemType Directory -Force d | Out-Null; \
                         Set-Content d/x.txt -Value hi; \
                         Remove-Item d -Recurse -Force; \
                         if (Test-Path d) { 'still-there' } else { 'gone' }"}),
            ))
            .expect("powershell 应当被本宿主处理");
        assert!(
            result.output.contains("gone"),
            "沙盒内必须能删掉自己创建的目录：{}",
            result.output
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 执行体缺失时的文案必须指出**真正缺的东西**（`omnicrawl-brush`），而不是重复
    /// 已被推翻的「沙盒内 bash 不可用」结论。
    ///
    /// 文案是模型唯一的迁移依据：它得知道是安装不完整，而不是脚本写错了。
    #[test]
    fn bash_refusal_names_the_missing_brush_executable() {
        assert!(
            BASH_UNAVAILABLE_IN_SANDBOX.contains("omnicrawl-brush"),
            "文案要点名缺失的执行体：{BASH_UNAVAILABLE_IN_SANDBOX}"
        );
        assert!(
            BASH_UNAVAILABLE_IN_SANDBOX.contains("bash"),
            "文案要说清是 bash 通路：{BASH_UNAVAILABLE_IN_SANDBOX}"
        );
        assert!(
            BASH_UNAVAILABLE_IN_SANDBOX.contains("powershell"),
            "文案要给出可用的替代入口：{BASH_UNAVAILABLE_IN_SANDBOX}"
        );
    }

    /// P2：沙盒内 PATH 必须**只含容器可读目录**，否则程序查找会在解析阶段失败。
    ///
    /// `npm.cmd` 是最敏感的探针：它是批处理包装，靠 PATH 找 `node.exe`；
    /// 只要 PATH 前面有不存在的项，就会报"不是内部或外部命令"，把根因完全掩盖。
    #[cfg(windows)]
    #[test]
    fn appcontainer_does_not_inherit_the_host_path() {
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join("sandbox-path-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            root.clone(),
            root.join(".omnicrawl").join(".agent_tmp"),
        ));
        let options = RegistryOptions {
            sandbox: Some(sandbox),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功");

        let result = registry
            .execute(&call("powershell", json!({"command": "$env:PATH"})))
            .expect("powershell 应当被本宿主处理");
        assert!(result.ok, "{}", result.output);
        // 宿主 PATH 里典型但容器读不到的项不能出现。
        //
        // `\.cargo\bin` 不在此列：它是本次新增的自动授权项，`cargo` 要用就得在 PATH 里，
        // 出现在这里是**预期**的（能否读到由 `runtime_ready` 判定，读不到就不会进列表）。
        for forbidden in [r"\WindowsApps", r"\Microsoft\WinGet"] {
            assert!(
                !result.output.contains(forbidden),
                "沙盒 PATH 不应包含宿主私有目录 {forbidden}：{}",
                result.output
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 沙盒关闭时，命令输出里**不能**出现任何沙盒痕迹。
    #[test]
    fn a_disabled_sandbox_leaves_command_output_untouched() {
        let root = std::env::temp_dir().join("omnicrawl-registry-sandbox-silent");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let options = RegistryOptions {
            sandbox: Some(Arc::new(crate::sandbox::Sandbox::disabled(
                root.clone(),
                root.join(".omnicrawl").join(".agent_tmp"),
            ))),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功");
        let result = registry
            .execute(&call("bash", json!({"command": "echo silent"})))
            .expect("bash 应当被本宿主处理");
        assert!(result.ok, "{}", result.output);
        assert!(!result.output.contains("sandbox"), "{}", result.output);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `monitor` 起的后台命令必须也进沙盒，不能是宿主身份的旁路。
    ///
    /// 这条守的是一处真实旁路：`MonitorManager` 曾经用裸 `Command` 起进程且完全不看
    /// 沙盒策略，于是同步 `powershell` 被容器限制住、`monitor(shell=powershell)`
    /// 却能以宿主身份删掉容器删不掉的东西。
    #[cfg(windows)]
    #[test]
    fn background_monitors_run_inside_the_sandbox_too() {
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join("sandbox-monitor-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            root.clone(),
            root.join(".omnicrawl").join(".agent_tmp"),
        ));
        let options = RegistryOptions {
            sandbox: Some(sandbox.clone()),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功");

        // 同一条命令在同步路径里会被容器执行；后台路径必须一致。
        let started = registry
            .execute(&call(
                "monitor",
                json!({"action": "start", "command": "Write-Output sandbox-probe", "shell": "powershell"}),
            ))
            .expect("monitor 应当被本宿主处理");
        assert!(started.ok, "{}", started.output);
        let monitor_id = started
            .output
            .lines()
            .find_map(|line| line.strip_prefix("已启动后台任务："))
            .expect("启动结果里应有任务 id")
            .trim()
            .to_string();

        // 启动事件必须如实标注隔离身份，否则用户无法分辨任务跑在哪。
        let polled = registry
            .execute(&call(
                "monitor",
                json!({"action": "poll", "monitor_id": monitor_id, "cursor": 0, "wait_seconds": 20}),
            ))
            .expect("monitor 应当被本宿主处理");
        assert!(
            polled.output.contains("[sandbox:appcontainer]"),
            "后台任务没有走沙盒：{}",
            polled.output
        );

        let listed = registry
            .execute(&call("monitor", json!({"action": "list"})))
            .expect("monitor 应当被本宿主处理");
        assert!(
            listed.output.contains("[sandbox:appcontainer]"),
            "list 未标出隔离身份：{}",
            listed.output
        );

        registry.close_monitors();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 退出清理要能把本次建过的容器 profile 删掉。
    ///
    /// 容器名按「用户 + 工作区」派生，不清理就会随工作区切换不断累积。
    /// 删除是安全的：同名容器派生的 SID 恒定，磁盘上给该 SID 的 ACE 下次仍然有效。
    #[cfg(windows)]
    #[test]
    fn discarding_a_container_removes_its_profile() {
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join("sandbox-discard-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建工作区");
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            root.clone(),
            root.join(".omnicrawl").join(".agent_tmp"),
        ));
        let isolation = sandbox.isolation().expect("准备隔离环境");
        let name = isolation.container_name().to_string();
        drop(isolation);

        let removed = sandbox.discard_container();
        assert_eq!(
            removed.as_deref(),
            Some(name.as_str()),
            "退出清理应当报告被销毁的容器名"
        );
        // 已经销毁过，再清一次没有可清理的对象。
        assert!(sandbox.discard_container().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 没进过隔离的沙盒不该去删同名的既存 profile。
    ///
    /// 容器名只由「用户 + 工作区」决定，同工作区的两个实例同名；一个从未用过沙盒的
    /// 实例若照删不误，就会把另一个正在用的实例的容器删掉。
    #[test]
    fn a_sandbox_that_never_ran_isolated_discards_nothing() {
        let sandbox = crate::sandbox::Sandbox::disabled(
            std::env::temp_dir(),
            std::env::temp_dir().join(".omnicrawl").join(".agent_tmp"),
        );
        assert!(sandbox.discard_container().is_none());
    }
}
