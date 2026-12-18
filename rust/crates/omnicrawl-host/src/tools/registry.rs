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
use super::{edit, read, read_image, skills, write};

/// 本宿主已实现执行体的工具。
pub const IMPLEMENTED_TOOLS: [&str; 28] = [
    "read",
    "read_image",
    "write_file",
    "Edit_file",
    "bash",
    "powershell",
    "skill_search",
    "monitor",
    "worklog",
    "memory_search",
    "memory_read",
    "memory_expand_related",
    "memory_write",
    "memory_delete",
    "web_search",
    "fetcher",
    "image_gen",
    "tts_synthesize",
    "windows_window",
    "windows_control",
    "windows_input",
    "windows_clipboard",
    "windows_screenshot",
    "windows_batch",
    "advisor",
    "config_edit",
    "computer_use",
    "notify_user",
];
/// 内核自持的工具：声明进表，执行体在本宿主（`update_todos` / `ask_user` / `pause_work`）。
pub const META_RUNNERS: [&str; 3] = ["update_todos", "ask_user", "pause_work"];
/// 后台完成唤醒后的前台推送入口：执行体只回确认，真正的展示由宿主消费
/// `notify_user` 的调用参数完成（TUI 落消息、API 发 `user.notification`）。
pub const NOTIFY_RUNNER: &str = "notify_user";
/// 工具表里按 runner 绑定进表的工具：由宿主绑定后台命令。
pub const BOUND_RUNNERS: [&str; 1] = ["monitor"];
/// 工作日志工具：runner 名即工具名，整组注册或整组不注册。
pub const WORKLOG_RUNNERS: [&str; 1] = ["worklog"];
/// 记忆工具：整组由 `memory_enabled` 控制。
pub const MEMORY_RUNNERS: [&str; 5] = [
    "memory_search",
    "memory_read",
    "memory_expand_related",
    "memory_write",
    "memory_delete",
];
/// 联网工具：runner 名即工具名，整组不依赖开关。
pub const NET_RUNNERS: [&str; 2] = ["web_search", "fetcher"];
/// Skill 检索：runner 名即工具名；索引不再注入上下文，检索入口必须始终在表里。
pub const SKILL_RUNNERS: [&str; 1] = ["skill_search"];
/// 视觉工具：`read_image` 除文本结果外还要把图片作为视觉附件交给循环。
pub const VISION_RUNNERS: [&str; 1] = ["read_image"];
/// 图像生成：与 Python 一致，工具始终进表；未启用时调用会给出明确错误。
pub const IMAGE_RUNNERS: [&str; 1] = ["image_gen"];
/// 语音合成：与 Python 一致，未启用时整组不进表（runner 名与工具名不同）。
pub const TTS_RUNNERS: [&str; 1] = ["tts"];
/// 沙盒真隔离下 `bash` 的执行体缺失时的说明。
///
/// 背景（实测）：Git Bash 是 MSYS/Cygwin 程序，初始化时要打开 `/dev/null`（即 `NUL`），
/// 而 `\Device\Null` 的 NULL DACL 对 AppContainer 受限令牌一律拒绝，`bash.exe` 在 DLL
/// 初始化阶段就以 `0xC0000142` 退出。因此隔离时改由自带的 `omnicrawl-brush`（纯 Rust 的
/// bash/POSIX 兼容 shell）解释同一份脚本：换执行形态，不放宽隔离。
///
/// 只剩一种情况会走到这里：安装不完整（`omnicrawl-brush` 不在主程序同目录、也不在 PATH 上）。
pub const BASH_UNAVAILABLE_IN_SANDBOX: &str =
    "沙盒内找不到 bash 执行体 `omnicrawl-brush`。它是纯 Rust 实现的 bash 兼容 shell，\
     与主程序一起分发，正常情况下与主程序同目录。请确认安装完整；\
     在此之前可改用 `powershell` 工具（`cat/head/tail f` → `Get-Content f`；\
     `ls` → `Get-ChildItem`；`grep pat f` → `Select-String -Path f -Pattern pat`；\
     `test -f f` → `Test-Path f`；`rm -rf d` → `Remove-Item -Recurse -Force d`）。";
/// 顾问工具：只有显式启用并选中顾问模型时才进表（与 Python 的 AdvisorConfig 一致）。
pub const ADVISOR_RUNNER: &str = "advisor";
/// Computer Use 工具：由内核自持执行，只受 `[computer_use] enabled` 约束。
pub const COMPUTER_USE_RUNNER: &str = "computer_use";

/// SubAgent 工具族：由内核自持执行，宿主只负责声明。
pub const SUBAGENT_RUNNERS: [&str; 6] = [
    "subagent_run",
    "subagent_list",
    "subagent_cancel",
    "subagent_wait",
    "subagent_apply_worktree",
    "subagent_discard_worktree",
];
/// 子代理协作论坛：内核自持（数据在 Conn 里），只在启用子代理时进表。
pub const FORUM_RUNNER: &str = "forum";
/// Windows 桌面工具：**不再进主代理工具表**，只供专职 Computer Use 子代理在自己的子回合里
/// 调用（白名单见 `omnicrawl-cli/src/computer_use.rs`）。桌面模拟操作由专职子代理全权负责，
/// 主代理只持有 `computer_use(prompt)` 这一个入口。
pub const WINDOWS_RUNNERS: [&str; 6] = [
    "windows_window",
    "windows_control",
    "windows_input",
    "windows_clipboard",
    "windows_screenshot",
    "windows_batch",
];

/// 一次执行的产物：工具结果 + 随结果注入的视觉附件（含分析提示词）。
#[derive(Debug, Clone)]
pub struct ToolExecution {
    pub result: ToolResult,
    pub images: Vec<ToolImageAttachment>,
    pub vision_prompt: String,
}

impl Default for ToolExecution {
    fn default() -> Self {
        Self {
            result: ToolResult {
                ok: false,
                output: String::new(),
                full_output: String::new(),
                error_code: None,
                retryable: false,
            },
            images: Vec::new(),
            vision_prompt: String::new(),
        }
    }
}

#[derive(Clone)]
pub struct RegistryOptions {
    /// 记忆工具是否注册。
    pub memory_enabled: bool,
    /// 记忆工具的运行期配置（三处作用域与当前会话）。
    pub memory: MemoryOptions,
    /// SubAgent 角色清单（名称 + 定义里的一句话描述）；未启用时不给这个工具。
    pub subagent_roles: Vec<(String, String)>,
    /// 会话由内核自持时，`recall_session_evidence` 由内核本地作答。
    pub session_held_by_kernel: bool,
    /// 被关闭的内置工具（`tools` 配置段里的开关）：这些工具不进表，
    /// 模型不可见即不可调用（与 Python 的 `agent.config.disabled_tools` 同义）。
    pub disabled_tools: Vec<String>,
    /// 无人值守白名单：`Some` 时只保留列出的工具名，其余一律不进表。
    ///
    /// 与 `disabled_tools` 的区别是语义方向：那边是「关掉几个」，这边是「只开这些」。
    /// 无人值守场景（`[mqtt]` 回路）用后者——新增工具不该因为没被拉黑就自动获得无人值守权限。
    pub allowed_tools: Option<Vec<String>>,
    /// 工作日志根目录；未配置时用 `~/.OmniCrawl/worklog`。
    pub worklog_root: Option<PathBuf>,
    /// 工作日志工具是否注册（`[worklog] enabled`）：整组进表或整组不进表。
    ///
    /// 默认开启，与 `[worklog]` 缺省时的业务默认值一致：工作日志是既有能力，
    /// 升级后不该悄悄消失。装配处仍应显式按配置填入真值。
    pub worklog_enabled: bool,
    /// 配置工具的配置环境；未注入时按进程环境解析 `~/.OmniCrawl`。
    pub config_env: Option<ConfigEnvironment>,
    /// 沙盒运行期配置；未注入时按 `~/.OmniCrawl/config.toml` 的 `[sandbox]` 段构造。
    ///
    /// 沙盒关闭（`enabled = false`）时它是空操作，不改变任何执行行为。
    pub sandbox: Option<Arc<crate::sandbox::Sandbox>>,
    /// 工作日志检索重排（`decision_models.toml` 的 `worklog_search_rerank` 开关）。
    pub worklog_rerank: Arc<RerankOptions>,
    /// Skill 检索重排（`decision_models.toml` 的 `skill_search_rerank` 开关）。
    pub skill_rerank: Arc<RerankOptions>,
    /// Skill 与工作日志检索的第二阶段精排（`[memory_rerank] enabled` 的重排序模型）。
    pub search_embedding: Arc<crate::embedding_client::EmbeddingOptions>,
    /// 联网工具的运行期配置（传输可注入，测试用桩替换）。
    pub web_search: WebSearchOptions,
    pub fetcher: FetcherOptions,
    /// 图像生成配置（传输可注入；未启用时工具仍在表里，调用时报错）。
    pub image_gen: ImageGenOptions,
    /// 语音合成配置：未启用时为 `None`，`tts_synthesize` 不进表（与 Python 一致）。
    pub tts: Option<Arc<TtsOptions>>,
    /// 顾问运行期配置（未启用时 advisor 不进表）。
    pub advisor: AdvisorOptions,
    /// Computer Use 是否进表：只受 `[computer_use] enabled` 约束，与 `[subagents]` 无关。
    pub computer_use: bool,
    /// 额外声明的桌面工具：桌面操作由专职 Computer Use 子代理全权负责，主代理的表里没有
    /// `windows_*`；子代理在自己的子回合里用这张清单把它们加回自己的工具表。
    pub windows_tools: bool,
    /// MCP 管理器：已发现的工具/资源/Prompt 进表，执行体走这个句柄。
    pub mcp: Option<Arc<McpClientManager>>,
    /// 复用既有的后台任务管理器：工具表重建时正在跑的后台命令不能被丢掉。
    pub monitors: Option<MonitorManager>,
    /// 复用既有的取消令牌：重建工具表不改取消语义（回合取消仍能回收本回合进程树）。
    pub cancel: Option<CancelToken>,
    /// 是否有交互界面接管沙盒的网络审批（`ask` 档）。
    ///
    /// 必须在**重建工具表**时一并传下去：设置里改沙盒会换掉整个 `Sandbox` 与它的审批站，
    /// 只在新实例上设一次会在下次重建后丢失，表现为"改完设置后 ask 又变成全拒"。
    /// 无人值守（本地 API、触发接口、子代理）保持 `false`，`ask` 因此立即拒绝而不是空等超时。
    pub net_approval_interactive: bool,
}

impl crate::host::ToolFacts for ToolRegistry {
    fn facts(&self, tool: &str) -> Option<(String, String)> {
        self.approval_facts(tool)
    }
}

impl Default for RegistryOptions {
    fn default() -> Self {
        Self {
            memory_enabled: false,
            memory: MemoryOptions::default(),
            subagent_roles: Vec::new(),
            session_held_by_kernel: false,
            disabled_tools: Vec::new(),
            allowed_tools: None,
            worklog_root: None,
            // 工作日志是既有能力：缺省构造也必须开启，否则凡是没显式装配的宿主
            // （测试、子代理子回合）都会看到「工作日志工具整组消失」。
            worklog_enabled: true,
            config_env: None,
            sandbox: None,
            worklog_rerank: Arc::default(),
            skill_rerank: Arc::default(),
            search_embedding: Arc::default(),
            web_search: WebSearchOptions::default(),
            fetcher: FetcherOptions::default(),
            image_gen: ImageGenOptions::default(),
            tts: None,
            advisor: AdvisorOptions::default(),
            computer_use: false,
            windows_tools: false,
            mcp: None,
            monitors: None,
            cancel: None,
            net_approval_interactive: false,
        }
    }
}

/// 本次调用的审查入口：区分无上下文默认人工路径与显式审查入口。
#[derive(Clone, Copy)]
enum ReviewDispatch<'a> {
    /// `execute_with_vision_cancel` 等默认路径：保持人工批准。
    Manual,
    /// `execute_with_review`：显式携带审查配置与上下文。
    Explicit {
        review: Option<&'a crate::review::ReviewOptions>,
        context: &'a crate::review::ReviewContext,
    },
}

/// 显式自动审查入口是否缺少可用审查模型（对话通道缺模型或决策渠道缺失）。
fn review_model_unavailable(review: Option<&crate::review::ReviewOptions>) -> bool {
    match review {
        None => true,
        Some(options) => match &options.channel {
            crate::review::ReviewChannel::Chat => !options.active(),
            crate::review::ReviewChannel::Decision(_) => false,
            crate::review::ReviewChannel::DecisionMissing => true,
        },
    }
}

#[derive(Clone)]
pub struct ToolRegistry {
    paths: WorkspacePaths,
    commands: Arc<CommandRunner>,
    monitors: MonitorManager,
    worklog: Arc<WorklogBase>,
    worklog_rerank: Arc<RerankOptions>,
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

/// 由 `[sandbox]` 段构造沙盒策略。
///
/// 配置读不出来时按**关闭**处理并留警告，不中断工具表构建：沙盒是增量能力，
/// 不能因为它的配置写错就让整个 Agent 起不来。
fn build_sandbox(
    options: &RegistryOptions,
    paths: &WorkspacePaths,
    config_env: &ConfigEnvironment,
) -> Arc<crate::sandbox::Sandbox> {
    if let Some(sandbox) = options.sandbox.clone() {
        // 注入的沙盒也要跟随这个开关：调用方（TUI）重建工具表时传的是同一个实例，
        // 交互与否由选项决定，不在这里另设。
        sandbox
            .approvals()
            .set_interactive(options.net_approval_interactive);
        // 跳出沙盒授权站与网络审批共用「界面是否接管」开关：无界面时一律立即拒绝。
        sandbox
            .escape()
            .set_interactive(options.net_approval_interactive);
        return sandbox;
    }
    let temp_dir = paths.root().join(".omnicrawl").join(".agent_tmp");
    let sandbox = match omnicrawl_config::features::sandbox::load_sandbox_config(config_env, None) {
        Ok(config) => Arc::new(crate::sandbox::Sandbox::new(
            config,
            paths.root().to_path_buf(),
            temp_dir,
        )),
        Err(error) => {
            eprintln!("[sandbox] 配置无法解析，已按关闭处理：{}", error.message());
            Arc::new(crate::sandbox::Sandbox::disabled(
                paths.root().to_path_buf(),
                temp_dir,
            ))
        }
    };
    sandbox
        .approvals()
        .set_interactive(options.net_approval_interactive);
    sandbox
        .escape()
        .set_interactive(options.net_approval_interactive);
    sandbox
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
                .unwrap_or_else(worklog::default_root),
        );
        let memory = MemoryOptions {
            workspace_root: paths.root().to_path_buf(),
            ..options.memory.clone()
        };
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
            worklog_rerank: options.worklog_rerank.clone(),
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
    /// 子进程树，整回合取消仍通过父令牌级联。无审查上下文，跳出沙盒保持默认人工批准路径
    /// （与直接调用 `run_shell` 一致）。
    pub fn execute_with_vision_cancel(
        &self,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> Option<ToolExecution> {
        self.execute_inner(call, cancel, ReviewDispatch::Manual)
    }

    /// 该调用是否满足「沙盒外自动审查」的前提，供上层避免人工与自动双审。
    ///
    /// 仅在当前沙盒真隔离、`[sandbox] escape_auto_review = true`、工具为
    /// bash/powershell 且显式传入 `unsandboxed: true` 时为真。
    pub fn auto_reviews_escape(&self, call: &ToolCall) -> bool {
        let pairs = self.tool_pairs();
        let (name, arguments) = normalize_tool_call(&call.name, &call.arguments, &pairs);
        self.auto_review_target(&name, &arguments)
    }

    fn auto_review_target(&self, name: &str, arguments: &Map<String, Value>) -> bool {
        self.sandbox.isolates()
            && self.sandbox.config().escape_auto_review
            && matches!(name, "bash" | "powershell")
            && matches!(arguments.get("unsandboxed"), Some(Value::Bool(true)))
    }

    /// 与 [`Self::execute_with_vision_cancel`] 相同，并携带本次调用的审查配置与上下文。
    ///
    /// 仅真实隔离下请求 `unsandboxed: true` 的 bash/powershell 且配置开启
    /// `escape_auto_review` 时会使用自动审查；缺审查模型时在入口直接
    /// `approval_denied`，不回退人工、不弹审批框；其余工具与调用行为不变。
    pub fn execute_with_review(
        &self,
        call: &ToolCall,
        cancel: &CancelToken,
        review: Option<&crate::review::ReviewOptions>,
        context: &crate::review::ReviewContext,
    ) -> Option<ToolExecution> {
        self.execute_inner(
            call,
            cancel,
            ReviewDispatch::Explicit { review, context },
        )
    }

    fn execute_inner(
        &self,
        call: &ToolCall,
        cancel: &CancelToken,
        dispatch: ReviewDispatch<'_>,
    ) -> Option<ToolExecution> {
        let pairs = self.tool_pairs();
        let (name, arguments) = normalize_tool_call(&call.name, &call.arguments, &pairs);
        let Some(spec) = self.specs.iter().find(|spec| spec.name == name) else {
            if let Some(message) = legacy_worklog_tool_hint(&name) {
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
        let issues =
            validate_tool_arguments(&spec.argument_schema, &Value::Object(arguments.clone()));
        if !issues.is_empty() {
            let rejected = tool_validation_error_result(&spec.name, &spec.argument_schema, &issues);
            return Some(ToolExecution {
                result: from_controllers(rejected),
                ..ToolExecution::default()
            });
        }
        // 显式自动审查但缺模型：在入口直接拒绝，绝不回退人工或触发审批弹窗。
        if let ReviewDispatch::Explicit { review, .. } = dispatch {
            if self.auto_review_target(&name, &arguments) && review_model_unavailable(review) {
                return Some(ToolExecution {
                    result: text_failure(&super::command::escape_review_missing_model_error()),
                    ..ToolExecution::default()
                });
            }
        }
        if matches!(
            name.as_str(),
            "windows_screenshot"
                | "windows_input"
                | "windows_control"
                | "windows_window"
                | "windows_batch"
        ) {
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
            "read" => outcome_result(read::read(&self.paths, &arguments)),
            "write_file" => outcome_result(write::write_file(&self.paths, &arguments)),
            "Edit_file" => outcome_result(edit::edit_file(&self.paths, &arguments)),
            "bash" => self.run_command(&arguments, Shell::Bash, cancel, dispatch),
            "powershell" => self.run_command(&arguments, Shell::PowerShell, cancel, dispatch),
            "skill_search" => outcome_result(skills::skill_search(
                self.paths.root(),
                &self.config_env,
                &self.skill_rerank,
                &self.search_embedding,
                &arguments,
            )),
            "monitor" => self.run_monitor(&arguments),
            "worklog" => outcome_result(worklog::worklog_dispatch(
                &self.worklog,
                &self.worklog_rerank,
                &self.search_embedding,
                &arguments,
            )),
            "memory_search" => outcome_result(memory::memory_search(&self.memory, &arguments)),
            "memory_read" => outcome_result(memory::memory_read(&self.memory, &arguments)),
            "memory_expand_related" => {
                outcome_result(memory::memory_expand_related(&self.memory, &arguments))
            }
            "memory_write" => outcome_result(memory::memory_write(&self.memory, &arguments)),
            "memory_delete" => outcome_result(memory::memory_delete(&self.memory, &arguments)),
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
        dispatch: ReviewDispatch<'_>,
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
        let outcome = match dispatch {
            ReviewDispatch::Manual => self.commands.run_shell(arguments, shell, cancel),
            ReviewDispatch::Explicit { review, context } => self.commands.run_shell_with_review(
                arguments, shell, cancel, review, context,
            ),
        };
        match outcome {
            Ok(outcome) => command_result(outcome.ok, attach_notice(outcome.output, &notice)),
            Err(error) => text_failure(&error),
        }
    }

    fn run_monitor(&self, arguments: &Map<String, Value>) -> ToolResult {
        match self.monitors.run(arguments) {
            Ok(outcome) => command_result(outcome.ok, outcome.output),
            Err(error) => text_failure(&error),
        }
    }
}

/// 旧会话可能模仿历史转录调用 `worklog_*` 旧名：返回一次即可纠正的文本错误，不注册别名。
fn legacy_worklog_tool_hint(name: &str) -> Option<String> {
    let action = match name {
        "worklog_search" => "search",
        "worklog_read" => "read",
        "worklog_write" => "write",
        "worklog_append" => "append",
        "worklog_list" => "list",
        "worklog_delete" => "delete",
        _ => return None,
    };
    Some(format!(
        "未知工具 {name}：工作日志的六个工具已合并为 worklog，请改用 worklog(action=\"{action}\") 重试。"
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
    use crate::review::{ReviewContext, ReviewOptions};
    use crate::tools::command::TestDir;
    use crate::tools::web_transport::{WebError, WebRequest, WebResponse, WebTransport};
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::Duration;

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
        assert!(names.contains("read"), "其余工具照旧进表：{names:?}");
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
            allowed_tools: Some(vec!["read".to_string(), "read_image".to_string()]),
            ..RegistryOptions::default()
        };
        let registry = ToolRegistry::new(&root, &options, 360).expect("工具表应当构建成功");
        let names = declared_names(&registry);
        assert!(names.contains("read"), "白名单内工具应当进表：{names:?}");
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
            "read",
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
            "subagent_run",
            "subagent_list",
            "subagent_cancel",
            "subagent_apply_worktree",
            "subagent_discard_worktree",
            "worklog_search",
            "worklog_read",
            "worklog_write",
            "worklog_append",
            "worklog_list",
            "worklog_delete",
            "memory_search",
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
        assert_eq!(next.memory.session_id.as_deref(), Some("20260102-000000-abcdef"));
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
        let read = declarations
            .iter()
            .find(|item| item["function"]["name"] == "read")
            .expect("read 声明");
        assert_eq!(read["type"], "function");
        assert_eq!(read["function"]["parameters"]["type"], "object");
        assert_eq!(
            read["function"]["parameters"]["properties"]["path"]["type"],
            "string"
        );
        assert_eq!(read["function"]["parameters"]["minProperties"], 1);
        let description = read["function"]["description"].as_str().unwrap_or_default();
        assert!(!description.contains('\n'), "描述应当折叠空白");

        let bash = declarations
            .iter()
            .find(|item| item["function"]["name"] == "bash")
            .expect("bash 声明");
        assert_eq!(bash["function"]["parameters"]["required"][0], "command");
    }

    #[test]
    fn read_executes_through_the_registry() {
        let (registry, root) = registry("read");
        std::fs::write(root.join("a.txt"), "内容\n").expect("写测试文件");
        let result = registry
            .execute(&call("read", json!({"path": "a.txt"})))
            .expect("read 应当被本宿主处理");
        assert!(result.ok, "{}", result.output);
        assert_eq!(result.output, "1: 内容\n(End of file - total 1 lines)");
    }

    #[test]
    fn argument_aliases_are_normalized_before_execution() {
        let (registry, root) = registry("aliases");
        std::fs::write(root.join("a.txt"), "x\n").expect("写测试文件");
        // maxLines / startLine 是工具表声明的别名。
        let result = registry
            .execute(&call(
                "read",
                json!({"path": "a.txt", "startLine": 1, "maxLines": 5}),
            ))
            .expect("别名参数应当被归一化");
        assert!(result.ok, "{}", result.output);
        assert!(result.output.starts_with("1: x"));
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
        assert!(
            !names.iter().any(|name| name.starts_with("subagent_")),
            "{names:?}"
        );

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
    fn legacy_worklog_tool_names_return_correction_hint() {
        let root = std::env::temp_dir().join("omnicrawl-tui-registry-worklog-legacy");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let registry =
            ToolRegistry::new(&root, &RegistryOptions::default(), 360).expect("工具表应当构建成功");
        for (legacy, action) in [
            ("worklog_search", "search"),
            ("worklog_read", "read"),
            ("worklog_write", "write"),
            ("worklog_append", "append"),
            ("worklog_list", "list"),
            ("worklog_delete", "delete"),
        ] {
            let result = registry
                .execute(&call(legacy, json!({})))
                .expect("旧名应走提示兜底而不是静默忽略");
            assert!(!result.ok, "{legacy} 不应被当作可用工具");
            assert!(
                result
                    .output
                    .contains(&format!("worklog(action=\"{action}\")")),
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
        let names = declared_names(&ToolRegistry::new(&root, &on, 360).expect("工具表应当构建成功"));
        for expected in WORKLOG_RUNNERS {
            assert!(names.contains(expected), "开关开启时缺少 {expected}");
        }

        // 关掉之后整组消失：模型看不到入口，也就不会去调用必然失败的 `worklog`。
        let off = RegistryOptions {
            worklog_enabled: false,
            worklog_root: Some(root.join("kb-off")),
            ..RegistryOptions::default()
        };
        let names = declared_names(&ToolRegistry::new(&root, &off, 360).expect("工具表应当构建成功"));
        for gone in WORKLOG_RUNNERS {
            assert!(!names.contains(gone), "开关关闭时不该出现 {gone}");
        }
        // 别的组不受牵连（记忆组在 default() 里本就是关闭的，换 core 工具做对照）。
        assert!(names.contains("read"), "核心工具不该被连坐");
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

        let written = registry
            .execute(&call(
                "memory_write",
                json!({
                    "memories": [{
                        "content": "内核工具已经用 Rust 化。",
                        "related_directories": ["rust/crates"],
                    }],
                }),
            ))
            .expect("memory_write 应当被本宿主处理");
        assert!(written.ok, "{}", written.output);

        let searched = registry
            .execute(&call(
                "memory_search",
                json!({"query": "Rust 化", "reason": "确认写入生效"}),
            ))
            .expect("memory_search 应当被本宿主处理");
        assert!(searched.ok, "{}", searched.output);
        assert!(searched.output.contains("\"id\":"), "{}", searched.output);

        // 删除走同一条分发：先取 id 再删，删完检索不到。
        let found: serde_json::Value = serde_json::from_str(&searched.output).expect("结果是 JSON");
        let memory_id = found[0]["id"].as_str().expect("有 id").to_string();
        let deleted = registry
            .execute(&call("memory_delete", json!({"memory_ids": [memory_id]})))
            .expect("memory_delete 应当被本宿主处理");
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
        let specs: Vec<&str> = registry.specs().iter().map(|spec| spec.name.as_str()).collect();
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
            declared.iter().any(|name| name == "read"),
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
        let execution = registry
            .execute_with_vision(&call("windows_input", json!({"action": "release"})))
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
            .any(|path| path.to_string_lossy().to_ascii_lowercase().ends_with("pwsh.exe"));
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
                .map(|path| path.to_string_lossy().to_ascii_lowercase().ends_with("pwsh.exe"))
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
        let registry = ToolRegistry::new(std::env::temp_dir(), &options, 60).expect("工具表应当构建成功");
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
        assert!(text.contains('a') && text.contains('b'), "cat 应读回内容：{text}");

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

    /// 自动审查前提只在真隔离 + 配置开启 + 显式 bash/powershell + unsandboxed=true 时成立。
    #[test]
    fn auto_reviews_escape_requires_isolation_config_tool_and_bool_flag() {
        let dir = TestDir::new("omnicrawl-registry-auto-review-gate");
        let root = dir.path().to_path_buf();
        let make = |mode, escape_auto_review| {
            let config = omnicrawl_config::features::sandbox::SandboxConfig {
                enabled: true,
                mode,
                escape_auto_review,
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
            ToolRegistry::new(&root, &options, 60).expect("工具表应当构建成功")
        };

        let isolated = make(
            omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            true,
        );
        assert!(isolated.auto_reviews_escape(&call(
            "bash",
            json!({"command": "echo hi", "unsandboxed": true})
        )));
        assert!(isolated.auto_reviews_escape(&call(
            "powershell",
            json!({"command": "echo hi", "unsandboxed": true})
        )));
        assert!(!isolated.auto_reviews_escape(&call("bash", json!({"command": "echo hi"}))));
        assert!(!isolated.auto_reviews_escape(&call(
            "bash",
            json!({"command": "echo hi", "unsandboxed": "true"})
        )));
        assert!(!isolated.auto_reviews_escape(&call(
            "read",
            json!({"path": "a", "unsandboxed": true})
        )));

        let config_off = make(
            omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            false,
        );
        assert!(!config_off.auto_reviews_escape(&call(
            "bash",
            json!({"command": "echo hi", "unsandboxed": true})
        )));

        let sandbox_off = ToolRegistry::new(
            &root,
            &RegistryOptions {
                sandbox: Some(Arc::new(crate::sandbox::Sandbox::new(
                    omnicrawl_config::features::sandbox::SandboxConfig {
                        enabled: false,
                        mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
                        escape_auto_review: true,
                        ..Default::default()
                    },
                    root.clone(),
                    root.join(".omnicrawl").join(".agent_tmp"),
                ))),
                ..RegistryOptions::default()
            },
            60,
        )
        .expect("工具表应当构建成功");
        assert!(!sandbox_off.auto_reviews_escape(&call(
            "bash",
            json!({"command": "echo hi", "unsandboxed": true})
        )));
    }

    fn escape_auto_registry(root: &std::path::Path) -> ToolRegistry {
        let config = omnicrawl_config::features::sandbox::SandboxConfig {
            enabled: true,
            mode: omnicrawl_config::features::sandbox::SandboxMode::AppContainer,
            escape_auto_review: true,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            root.to_path_buf(),
            root.join(".omnicrawl").join(".agent_tmp"),
        ));
        let options = RegistryOptions {
            sandbox: Some(sandbox),
            ..RegistryOptions::default()
        };
        ToolRegistry::new(root, &options, 60).expect("工具表应当构建成功")
    }

    fn review_options(base_url: &str) -> ReviewOptions {
        ReviewOptions {
            model: "review-model".to_string(),
            base_url: base_url.to_string(),
            api_key: "sk-test".to_string(),
            request_timeout_seconds: 5,
            channel: crate::review::ReviewChannel::Chat,
            ..ReviewOptions::default()
        }
    }

    fn read_review_request(stream: &std::net::TcpStream) -> Option<Vec<u8>> {
        let mut reader = BufReader::new(stream.try_clone().ok()?);
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).ok()? == 0 {
                break;
            }
            let trimmed = header.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some((key, value)) = trimmed.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).ok()?;
        Some(body)
    }

    fn write_review_reply(stream: &mut std::net::TcpStream, content: &str) {
        let chunk = json!({"choices": [{"delta": {"content": content}}]});
        let finish = json!({"choices": [{"delta": {}, "finish_reason": "stop"}]});
        let payload = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }

    /// 紧凑本地回环审查桩：按顺序回放预设结论并记录收到的审查请求数。
    fn serve_review_replies(replies: &[&'static str]) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地回环");
        let port = listener.local_addr().expect("本地地址").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let replies: Vec<&'static str> = replies.to_vec();
        let limit = replies.len().max(1) * 2;
        std::thread::spawn(move || {
            for _ in 0..limit {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if read_review_request(&stream).is_none() {
                    continue;
                }
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let reply = replies
                    .get(index)
                    .or_else(|| replies.last())
                    .copied()
                    .unwrap_or("{\"approve\": false, \"reason\": \"no reply\"}");
                write_review_reply(&mut stream, reply);
            }
        });
        (format!("http://127.0.0.1:{port}"), requests)
    }

    fn serve_delayed_review(reply: &'static str) -> (String, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地回环");
        let port = listener.local_addr().expect("本地地址").port();
        let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            if read_review_request(&stream).is_none() {
                return;
            }
            let _ = arrived_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            write_review_reply(&mut stream, reply);
        });
        (format!("http://127.0.0.1:{port}"), arrived_rx, release_tx)
    }

    /// 显式审查入口缺审查模型：立即 approval_denied，不得落回人工或弹审批框。
    #[test]
    fn execute_with_review_without_model_denies_escape_without_manual_prompt() {
        let dir = TestDir::new("omnicrawl-registry-escape-no-model");
        let root = dir.path().to_path_buf();
        let registry = escape_auto_registry(&root);
        registry.sandbox().escape().set_interactive(true);
        let marker = dir.join("not-created.txt");
        let execution = registry
            .execute_with_review(
                &call(
                    "powershell",
                    json!({
                        "command": format!("Set-Content -Path '{}' -Value ran", marker.display()),
                        "unsandboxed": true,
                    }),
                ),
                &CancelToken::new(),
                None,
                &ReviewContext::default(),
            )
            .expect("powershell 应当被本宿主处理");
        assert!(!execution.result.ok);
        assert_eq!(
            execution.result.error_code.as_deref(),
            Some("approval_denied")
        );
        assert!(
            execution.result.output.contains("自动审查"),
            "{}",
            execution.result.output
        );
        assert!(
            execution.result.output.contains("审查模型不可用"),
            "{}",
            execution.result.output
        );
        assert!(
            !registry.sandbox().escape().has_pending(),
            "不得产生人工审批弹窗请求"
        );
        assert_eq!(
            registry.sandbox().escape().denials(),
            0,
            "不得走人工审批分支"
        );
        assert!(!marker.exists(), "缺模型时不得执行命令");
    }

    /// 自动明确同意只放行当次；两次调用分别送审，第二次拒绝不得写标记。
    #[cfg(windows)]
    #[test]
    fn auto_review_runs_approved_call_once_and_resubmits_second_call() {
        let dir = TestDir::new("omnicrawl-registry-escape-auto-review");
        let root = dir.path().to_path_buf();
        let registry = escape_auto_registry(&root);
        let (base_url, requests) = serve_review_replies(&[
            r#"{"approve": true, "reason": "仅在本次临时目录写标记"}"#,
            r#"{"approve": false, "reason": "第二次不批准"}"#,
        ]);
        let review = review_options(&base_url);
        let context = ReviewContext::default();
        let first_marker = dir.join("first.txt");
        let second_marker = dir.join("second.txt");

        let first = registry
            .execute_with_review(
                &call(
                    "powershell",
                    json!({
                        "command": format!("Set-Content -Path '{}' -Value ok", first_marker.display()),
                        "unsandboxed": true,
                    }),
                ),
                &CancelToken::new(),
                Some(&review),
                &context,
            )
            .expect("powershell 应当被本宿主处理");
        assert!(first.result.ok, "{}", first.result.output);
        assert!(
            first
                .result
                .output
                .contains("已获自动审查批准跳出沙盒"),
            "{}",
            first.result.output
        );
        assert!(first_marker.exists(), "批准后应执行本次命令");

        let second = registry
            .execute_with_review(
                &call(
                    "powershell",
                    json!({
                        "command": format!("Set-Content -Path '{}' -Value denied", second_marker.display()),
                        "unsandboxed": true,
                    }),
                ),
                &CancelToken::new(),
                Some(&review),
                &context,
            )
            .expect("powershell 应当被本宿主处理");
        assert!(!second.result.ok);
        assert_eq!(
            second.result.error_code.as_deref(),
            Some("approval_denied")
        );
        assert!(
            second.result.output.contains("自动审查未批准跳出沙盒"),
            "{}",
            second.result.output
        );
        assert!(!second_marker.exists(), "第二次拒绝不得执行命令");
        assert_eq!(requests.load(Ordering::SeqCst), 2, "两次调用必须分别送审");
    }

    /// 审查批准迟到在取消之后：不得迟发启动命令。
    #[cfg(windows)]
    #[test]
    fn late_auto_review_approval_after_cancel_does_not_start_command() {
        let dir = TestDir::new("omnicrawl-registry-escape-late-review");
        let root = dir.path().to_path_buf();
        let registry = escape_auto_registry(&root);
        let (base_url, arrived, release) =
            serve_delayed_review(r#"{"approve": true, "reason": "迟到批准"}"#);
        let review = review_options(&base_url);
        let cancel = CancelToken::new();
        let marker = dir.join("late.txt");
        let command = format!("Set-Content -Path '{}' -Value late", marker.display());
        let worker_registry = registry.clone();
        let worker_cancel = cancel.clone();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let execution = worker_registry.execute_with_review(
                &call(
                    "powershell",
                    json!({"command": command, "unsandboxed": true}),
                ),
                &worker_cancel,
                Some(&review),
                &ReviewContext::default(),
            );
            let _ = done_tx.send(execution);
        });
        arrived
            .recv_timeout(Duration::from_secs(5))
            .expect("审查请求应已送达本地桩");
        cancel.cancel();
        release.send(()).expect("放行本地桩的迟到响应");
        let execution = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("取消后应尽快返回结果")
            .expect("powershell 应当被本宿主处理");
        assert!(!execution.result.ok);
        assert!(
            execution.result.output.contains("命令已取消"),
            "{}",
            execution.result.output
        );
        assert!(!marker.exists(), "迟到批准不得启动命令");
    }
}
