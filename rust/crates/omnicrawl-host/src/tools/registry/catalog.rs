use super::*;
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
    /// Skill 检索重排（`decision_models.toml` 的 `skill_search_rerank` 开关）。
    pub skill_rerank: Arc<RerankOptions>,
    /// 记忆搜索、工作日志检索与 Skill 检索的第二阶段精排（`[memory_rerank] enabled` 的重排序模型）。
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
/// 由 `[sandbox]` 段构造沙盒策略。
///
/// 配置读不出来时按**关闭**处理并留警告，不中断工具表构建：沙盒是增量能力，
/// 不能因为它的配置写错就让整个 Agent 起不来。
pub(super) fn build_sandbox(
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
