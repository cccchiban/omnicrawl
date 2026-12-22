//! `omnicrawl/agent/subagents/coordinator.py` 的判定与投影面。
//!
//! Python 侧 Coordinator 把「参数校验、权限 profile 收窄、结果与事件投影」和线程池、
//! 模型运行时、Session 落盘混在同一个类里。本模块只收前者：需要线程、进程或模型运行时
//! 的地方由宿主注入，失败诊断的异常分类也由宿主按 `llm::errors` 的映射结果传入。

use serde_json::{json, Map, Value};

use omnicrawl_config::features::subagents::SubAgentConfig;

use crate::subagents::definitions::{AgentDefinition, AgentDefinitionRegistry};
use crate::subagents::read_only::READ_ONLY_COMMAND_TOOL_NAMES;
use crate::subagents::verify::VERIFY_COMMAND_TOOL_NAME;

/// delegated-read-only 可直接继承的只读工具（旧 `read` 已由读取型 shell 命令替代表达，
/// 旧 `list`/`find`/`grep` 也由 shell 替代表达，这里不再放行它们自动免确认）。
///
/// 合并后的 `memory` 含 write/delete，不再整条视为只读；只读 profile 明确拒绝它，
/// 避免子代理绕过「不得修改 Memory」的约束。
pub const READ_ONLY_TOOL_NAMES: [&str; 3] = ["read_image", "web_search", "thread_read"];

/// 子代理专属工具：父代理不声明，内核在子回合里按角色白名单补声明。
///
/// 名单必须与 `tool_catalog::subagent_child` 组一致；这里只用于 `available` 放行，
/// 真正的 schema 由 `subagent_child_tool_spec` 提供。
pub const CHILD_ONLY_TOOL_NAMES: [&str; 1] = [crate::subagents::forum::THREAD_READ_TOOL_NAME];

/// 只读 profile 硬拒绝的本地写入口、记忆入口与递归调度。
pub const READ_ONLY_BLOCKED_TOOL_NAMES: [&str; 6] = [
    "write_file",
    "Edit_file",
    "memory",
    "subagent",
    "worklog",
    "session_context",
];

/// standard 写 Agent 额外允许的写入与命令工具。
pub const STANDARD_WRITE_TOOL_NAMES: [&str; 4] = ["write_file", "Edit_file", "bash", "powershell"];

/// 任务级允许的字段。
pub const TASK_FIELDS: [&str; 5] =
    ["description", "prompt", "subagent_type", "context", "thread_id"];

/// 只由专属入口驱动的角色：`computer_use` 等自持工具自己创建子回合，
/// 因此这些角色既不进 `subagent` 的 `subagent_type` 枚举，也不能被显式指定。
///
/// 判据只能是这里，不能靠 `[subagents] enabled`：注册 `subagent` 工具看的是角色清单非空，
/// 若把专属角色混进清单，普通子代理关闭时也会冒出 `subagent` 工具。
pub const RESERVED_ROLE_NAMES: [&str; 1] = ["computer-use"];

/// 该角色是否由专属入口独占。
pub fn is_reserved_role(name: &str) -> bool {
    let normalized = name.trim().to_lowercase();
    RESERVED_ROLE_NAMES.contains(&normalized.as_str())
}

/// `subagent(action="run")` 允许的任务与运行方式。
pub const RUN_FIELDS: [&str; 3] = ["action", "tasks", "background"];
/// 一次派发的任务数上限。
pub const MAX_TASKS_PER_BATCH: usize = 8;
/// `subagent(action="list")` 允许的字段。
pub const LIST_FIELDS: [&str; 3] = ["action", "task_id", "batch_id"];
/// `subagent(action="cancel")` 允许的字段。
pub const CANCEL_FIELDS: [&str; 3] = ["action", "task_id", "batch_id"];
/// `subagent(action="apply_worktree")` 允许的字段。
pub const APPLY_WORKTREE_FIELDS: [&str; 5] =
    ["action", "task_id", "branch", "strategy", "cleanup"];
/// `subagent(action="discard_worktree")` 允许的字段。
pub const DISCARD_WORKTREE_FIELDS: [&str; 5] =
    ["action", "task_id", "branch", "remove_branch", "force"];

/// 派发判定的事实面。
///
/// `thread_active` 与 `global_running` 由调用方提供；两者来源不同（论坛 / 任务管理器）
/// 可能瞬时不一致，调用方应取「两者取大」，宁可多排一次队。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchInput {
    pub thread_active: usize,
    pub global_running: usize,
    pub max_workers: usize,
    pub review_backlog: usize,
    pub dispatch_backlog: usize,
    pub depends_on_active: bool,
    /// 同角色、空闲且可复用的任务号；`None` 表示没有可复用对象。
    pub idle_same_role: Option<String>,
}

/// `decide_dispatch` 的结论：复用 / 新开 / 排队 / 停。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Reuse { task_id: String },
    Spawn,
    Queue { reason: String },
    Stop { reason: String },
}

/// 调度判定：顺序固定，先保审核、再保并发，最后才谈复用与新开。
///
/// 判定顺序不能换：审核积压时继续派发只会制造更多待审单；线程到顶时新任务
/// 没有位置可挂；全局并发到顶先排队而不是停。
pub fn decide_dispatch(input: &DispatchInput) -> Decision {
    if input.review_backlog > input.dispatch_backlog {
        return Decision::Stop {
            reason: format!(
                "审核积压 {} 已超过待派发 {}：先消化 review，别再开单。",
                input.review_backlog, input.dispatch_backlog
            ),
        };
    }
    if input.thread_active >= crate::subagents::forum::MAX_ACTIVE_PER_THREAD {
        return Decision::Stop {
            reason: format!(
                "Thread 内活跃任务 {} 已达上限 {}：等其中一个收尾再派。",
                input.thread_active,
                crate::subagents::forum::MAX_ACTIVE_PER_THREAD
            ),
        };
    }
    if input.global_running >= input.max_workers {
        return Decision::Queue {
            reason: format!(
                "全局并发 {}/{} 已满：排队，等 worker 空出来。",
                input.global_running, input.max_workers
            ),
        };
    }
    if input.depends_on_active {
        return Decision::Queue {
            reason: "依赖的任务还在跑：排队，等依赖收尾。".to_string(),
        };
    }
    if let Some(task_id) = input.idle_same_role.as_deref() {
        if !task_id.trim().is_empty() {
            return Decision::Reuse {
                task_id: task_id.to_string(),
            };
        }
    }
    Decision::Spawn
}

pub fn verify_tool_names() -> Vec<String> {    let mut names: Vec<String> = READ_ONLY_TOOL_NAMES
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    names.push(VERIFY_COMMAND_TOOL_NAME.to_string());
    names
}

pub fn standard_tool_names() -> Vec<String> {
    let mut names: Vec<String> = READ_ONLY_TOOL_NAMES
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    for name in STANDARD_WRITE_TOOL_NAMES {
        names.push(name.to_string());
    }
    names
}

/// 一次批量请求里已完成权限收窄的任务投影。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedTaskView {
    pub batch_id: String,
    pub task_id: String,
    pub description: String,
    pub agent_type: String,
    pub definition_source: String,
}

/// 工具表的收窄结果；宿主据此构造真正的工具对象。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolSelection {
    /// 保留的工具名（已排序、去重）。
    pub names: Vec<String>,
    /// 需要套只读命令包装的工具名。
    pub wrap_read_only_command: Vec<String>,
    /// 需要清除审批要求的工具名。
    pub clear_confirmation: Vec<String>,
}

/// 失败诊断的事实面；分类与映射由宿主持有，内核只做投影与脱敏。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailureFacts {
    pub exception_type: String,
    pub category: String,
    pub retryable: bool,
    pub provider: String,
    pub status_code: Option<i64>,
    pub detail: String,
}

/// worktree 控制工具的判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeControlRequest {
    Apply {
        key: String,
        strategy: String,
        cleanup: bool,
    },
    Discard {
        key: String,
        remove_branch: bool,
        force: bool,
    },
}

/// 查询动作的判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryRequest {
    List,
    Get { task_id: String },
    Cancel { task_id: String, batch_id: String },
}

/// `available_agent_types`：当前配置下可以实际创建任务的角色名称。
pub fn available_agent_types(
    config: &SubAgentConfig,
    registry: &AgentDefinitionRegistry,
) -> Vec<String> {
    registry
        .list_all()
        .iter()
        .filter(|definition| !is_reserved_role(&definition.name))
        .filter(|definition| unsupported_definition_reason(definition, config).is_empty())
        .map(|definition| definition.name.clone())
        .collect()
}

/// `_unsupported_definition_reason`：定义只能选择已实现且已显式开启的权限 profile。
pub fn unsupported_definition_reason(
    definition: &AgentDefinition,
    config: &SubAgentConfig,
) -> String {
    let mut unsupported: Vec<String> = Vec::new();
    match definition.permission_mode.as_str() {
        "delegated-read-only" => {}
        "explicit-command-allowlist" => {
            if !config.enable_verify_agent {
                unsupported.push(
                    "explicit-command-allowlist 需要 subagents.enable_verify_agent=true"
                        .to_string(),
                );
            }
        }
        "standard" => {
            if !config.allow_standard_agent {
                unsupported
                    .push("standard profile 需要 subagents.allow_standard_agent=true".to_string());
            }
            if definition.isolation == "shared" && !config.allow_shared_workspace_writes {
                unsupported.push(
                    "standard + isolation=shared 需要 \
subagents.allow_shared_workspace_writes=true；推荐改用 isolation=worktree"
                        .to_string(),
                );
            }
        }
        _ => unsupported.push("permissionMode 不受当前 SubAgent 阶段支持".to_string()),
    }
    if !matches!(definition.isolation.as_str(), "shared" | "worktree") {
        unsupported.push(format!("isolation 不受支持：{}", definition.isolation));
    } else if definition.isolation == "worktree" && !config.allow_worktree {
        unsupported.push("isolation=worktree 需要 subagents.allow_worktree=true".to_string());
    }
    if definition.background && !config.allow_background {
        unsupported.push("background 需要 subagents.allow_background=true".to_string());
    }
    if !definition.skills.is_empty() {
        unsupported.push("当前阶段尚不注入 skills".to_string());
    }
    if !definition.mcp_servers.is_empty() {
        unsupported.push("当前阶段尚不开放 mcpServers".to_string());
    }
    if unsupported.is_empty() {
        return String::new();
    }
    let source = definition
        .source_path
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| definition.source.clone());
    format!(
        "Agent 定义超出当前 SubAgent 能力：{}（{source}）。",
        unsupported.join("; ")
    )
}

/// `_tools_for_definition`：按 profile 选择工具，再应用定义自身的白名单与黑名单。
pub fn select_profile_tools(
    definition: &AgentDefinition,
    parent_tools: &[String],
    verify_tools: &[String],
) -> ToolSelection {
    // 子代理专属工具不在父代理的声明里，但角色模板可以点名要它：只补「模板里明确列了」
    // 的那几个，避免无白名单的只读角色凭空多出一个入口（那会改变既有角色的工具面）。
    let mut available: Vec<String> = parent_tools.to_vec();
    for name in CHILD_ONLY_TOOL_NAMES {
        if definition.tools.iter().any(|item| item == name)
            && !available.iter().any(|item| item == name)
        {
            available.push(name.to_string());
        }
    }
    if definition.permission_mode == "explicit-command-allowlist" {
        for name in verify_tools {
            if !available.contains(name) {
                available.push(name.clone());
            }
        }
        return filter_profile_tools(definition, &available, &verify_tool_names(), true);
    }
    if definition.permission_mode == "standard" {
        return filter_profile_tools(definition, &available, &standard_tool_names(), false);
    }

    let profile: Vec<String> = available
        .iter()
        .filter(|name| !READ_ONLY_BLOCKED_TOOL_NAMES.contains(&name.as_str()))
        .cloned()
        .collect();
    let mut selection = filter_profile_tools(definition, &available, &profile, false);
    for name in selection.names.clone() {
        if READ_ONLY_TOOL_NAMES.contains(&name.as_str())
            && !selection.clear_confirmation.contains(&name)
        {
            selection.clear_confirmation.push(name);
        }
    }
    for name in selection.names.clone() {
        if READ_ONLY_COMMAND_TOOL_NAMES.contains(&name.as_str())
            && !selection.wrap_read_only_command.contains(&name)
        {
            // 包装器同时把审批要求关掉（只读代理由运行前判定负责）。
            selection.clear_confirmation.push(name.clone());
            selection.wrap_read_only_command.push(name);
        }
    }
    selection
}

fn filter_profile_tools(
    definition: &AgentDefinition,
    available: &[String],
    profile: &[String],
    clear_confirmation: bool,
) -> ToolSelection {
    let base: Vec<String> = if definition.tools.is_empty() {
        profile.to_vec()
    } else {
        definition.tools.clone()
    };
    let mut names: Vec<String> = base
        .into_iter()
        .filter(|name| profile.contains(name))
        .filter(|name| !definition.disallowed_tools.contains(name))
        .filter(|name| available.contains(name))
        .collect();
    names.sort();
    names.dedup();
    let clear_confirmation = if clear_confirmation {
        names.clone()
    } else {
        Vec::new()
    };
    ToolSelection {
        names,
        wrap_read_only_command: Vec::new(),
        clear_confirmation,
    }
}

/// `subagent(action="run")` 一类任务参数的校验：返回 `None` 表示通过，否则是稳定的 `(code, message)`。
///
/// 接受可选的 `action`（必须是 `run`）：直接来自合并工具的原始参数；宿主 IPC 入口不带它。
/// `tasks` 是任务数组：一批里的每个任务各自成子回合，权限与定义校验逐项进行。
pub fn validate_task_arguments(
    arguments: &Value,
    config: &SubAgentConfig,
    registry: &AgentDefinitionRegistry,
) -> Option<(String, String)> {
    let Some(object) = arguments.as_object() else {
        return Some((
            "AGENT_DEFINITION_INVALID".to_string(),
            "subagent 参数必须是对象。".to_string(),
        ));
    };
    if let Some(action) = object.get("action") {
        if action.as_str() != Some("run") {
            return Some((
                "AGENT_DEFINITION_INVALID".to_string(),
                "action 必须是 run。".to_string(),
            ));
        }
    }
    let mut unknown_top_level: Vec<String> = object
        .keys()
        .filter(|key| !RUN_FIELDS.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown_top_level.is_empty() {
        unknown_top_level.sort();
        return Some((
            "SUBAGENT_PERMISSION_DENIED".to_string(),
            format!("subagent 不允许参数：{}。", unknown_top_level.join(", ")),
        ));
    }
    if let Some(background) = object.get("background") {
        if !background.is_boolean() {
            return Some(("AGENT_DEFINITION_INVALID".to_string(), "background 必须是布尔值。".to_string()));
        }
        if background.as_bool() == Some(true) && !config.allow_background {
            return Some(("SUBAGENT_PERMISSION_DENIED".to_string(),
                "后台 SubAgent 已关闭，请设置 subagents.allow_background=true。".to_string()));
        }
    }
    let Some(tasks_value) = object.get("tasks") else {
        return Some((
            "AGENT_DEFINITION_INVALID".to_string(),
            "subagent 需要 tasks。".to_string(),
        ));
    };
    let Some(tasks) = tasks_value.as_array() else {
        return Some((
            "AGENT_DEFINITION_INVALID".to_string(),
            "tasks 必须是数组。".to_string(),
        ));
    };
    if tasks.is_empty() {
        return Some((
            "AGENT_DEFINITION_INVALID".to_string(),
            "tasks 至少要有一个任务。".to_string(),
        ));
    }
    if tasks.len() > MAX_TASKS_PER_BATCH {
        return Some((
            "SUBAGENT_PERMISSION_DENIED".to_string(),
            format!(
                "一次最多派发 {MAX_TASKS_PER_BATCH} 个任务，收到 {} 个。",
                tasks.len()
            ),
        ));
    }
    for (index, task) in tasks.iter().enumerate() {
        let prefix = if tasks.len() > 1 {
            format!("tasks[{index}]")
        } else {
            "task".to_string()
        };
        if let Some(error) = validate_task_entry(task, &prefix, config, registry) {
            return Some(error);
        }
    }
    None
}

/// 单个任务的字段与定义校验；`prefix` 只用来把报错指到具体那一项。
fn validate_task_entry(
    task_value: &Value,
    prefix: &str,
    config: &SubAgentConfig,
    registry: &AgentDefinitionRegistry,
) -> Option<(String, String)> {
    let Some(task) = task_value.as_object() else {
        return Some((
            "AGENT_DEFINITION_INVALID".to_string(),
            format!("{prefix} 必须是对象。"),
        ));
    };
    let mut unknown_task_fields: Vec<String> = task
        .keys()
        .filter(|key| !TASK_FIELDS.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown_task_fields.is_empty() {
        unknown_task_fields.sort();
        return Some((
            "SUBAGENT_PERMISSION_DENIED".to_string(),
            format!(
                "当前 SubAgent 阶段不允许任务字段：{}。",
                unknown_task_fields.join(", ")
            ),
        ));
    }
    let description = task.get("description").and_then(Value::as_str);
    let prompt = task.get("prompt").and_then(Value::as_str);
    let agent_type = task.get("subagent_type").and_then(Value::as_str);
    let context = task
        .get("context")
        .and_then(Value::as_str)
        .unwrap_or("fresh");
    if description
        .map(|text| text.trim().is_empty())
        .unwrap_or(true)
    {
        return Some((
            "AGENT_DEFINITION_INVALID".to_string(),
            format!("{prefix}.description 必须是非空字符串。"),
        ));
    }
    if prompt.map(|text| text.trim().is_empty()).unwrap_or(true) {
        return Some((
            "AGENT_DEFINITION_INVALID".to_string(),
            format!("{prefix}.prompt 必须是非空字符串。"),
        ));
    }
    if agent_type
        .map(|text| text.trim().is_empty())
        .unwrap_or(true)
    {
        return Some((
            "AGENT_DEFINITION_INVALID".to_string(),
            format!("{prefix}.subagent_type 必须是非空字符串。"),
        ));
    }
    let normalized = agent_type.unwrap_or_default().trim().to_lowercase();
    // 专属角色只能由它自己的工具创建子回合，显式指定要给出明确原因，
    // 而不是让它变成「未找到定义」那种含糊的提示。
    if is_reserved_role(&normalized) {
        return Some((
            "AGENT_TYPE_RESERVED".to_string(),
            format!("{normalized} 由专属工具驱动，不能通过 subagent 调用。"),
        ));
    }
    let Some(definition) = registry.get(&normalized) else {
        let available = available_agent_types(config, registry).join(", ");
        let available = if available.is_empty() {
            "无".to_string()
        } else {
            available
        };
        return Some((
            "AGENT_TYPE_NOT_FOUND".to_string(),
            format!("未找到 Agent 定义：{normalized}。当前可用：{available}。"),
        ));
    };
    let unsupported = unsupported_definition_reason(definition, config);
    if !unsupported.is_empty() {
        return Some(("AGENT_DEFINITION_INVALID".to_string(), unsupported));
    }
    if !matches!(context, "fresh" | "fork") {
        return Some((
            "AGENT_DEFINITION_INVALID".to_string(),
            "context 仅支持 fresh 或 fork。".to_string(),
        ));
    }
    if let Some(thread_id) = task.get("thread_id") {
        let shape_ok = thread_id
            .as_str()
            .map(|text| text.trim().starts_with("thread-") && text.trim().len() > 7)
            .unwrap_or(false);
        if !shape_ok {
            return Some((
                "FORUM_ARGUMENT_INVALID".to_string(),
                format!("{prefix}.thread_id 必须是 thread-<序号>。"),
            ));
        }
    }
    if context == "fork" && !config.allow_fork {
        return Some((
            "SUBAGENT_PERMISSION_DENIED".to_string(),
            "Fork SubAgent 默认关闭，请在配置中显式设置 allow_fork=true。".to_string(),
        ));
    }
    None
}

/// 合并后 `subagent` 工具两个 worktree 控制动作（`apply_worktree` / `discard_worktree`）的参数判定。
///
/// 两个动作共用 `WorktreeControlRequest`，但各自只接受自己的字段：`strategy`/`cleanup`
/// 只对 apply 有意义，`force` 只对 discard 有意义。
pub fn worktree_control_request(
    action: &str,
    arguments: &Value,
) -> Result<WorktreeControlRequest, (String, String)> {
    let Some(object) = arguments.as_object() else {
        return Err((
            "AGENT_DEFINITION_INVALID".to_string(),
            "subagent 参数必须是对象。".to_string(),
        ));
    };
    let is_apply = match action {
        "apply_worktree" => true,
        "discard_worktree" => false,
        _ => {
            return Err((
                "AGENT_DEFINITION_INVALID".to_string(),
                format!("subagent 不支持 worktree 动作：{action}。"),
            ))
        }
    };
    if let Some(raw_action) = object.get("action") {
        if raw_action.as_str() != Some(action) {
            return Err((
                "AGENT_DEFINITION_INVALID".to_string(),
                "action 与当前 worktree 控制动作不一致。".to_string(),
            ));
        }
    }
    let allowed: &[&str] = if is_apply {
        &APPLY_WORKTREE_FIELDS
    } else {
        &DISCARD_WORKTREE_FIELDS
    };
    let mut unknown: Vec<String> = object
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err((
            "SUBAGENT_PERMISSION_DENIED".to_string(),
            format!("subagent 不允许参数：{}。", unknown.join(", ")),
        ));
    }
    let key = match object.get("task_id").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => value,
        _ => match object.get("branch").and_then(Value::as_str) {
            Some(value) if !value.trim().is_empty() => value,
            _ => {
                return Err((
                    "AGENT_DEFINITION_INVALID".to_string(),
                    "subagent 需要 task_id 或 branch。".to_string(),
                ))
            }
        },
    };
    let key = key.trim().to_string();

    if is_apply {
        let strategy = object
            .get("strategy")
            .and_then(Value::as_str)
            .unwrap_or("checkout")
            .to_string();
        if !matches!(strategy.as_str(), "checkout" | "merge") {
            return Err((
                "AGENT_DEFINITION_INVALID".to_string(),
                "strategy 仅支持 checkout 或 merge。".to_string(),
            ));
        }
        let cleanup = object
            .get("cleanup")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return Ok(WorktreeControlRequest::Apply {
            key,
            strategy,
            cleanup,
        });
    }

    let remove_branch = object
        .get("remove_branch")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let force = object
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(WorktreeControlRequest::Discard {
        key,
        remove_branch,
        force,
    })
}

/// 合并后 `subagent` 工具查询动作（`list` / `cancel`）的参数判定与请求投影。
///
/// `list` 带 `task_id` 即退化成单任务详情查询，因此不再需要独立的 get 动作。
pub fn query_request(action: &str, arguments: &Value) -> Result<QueryRequest, (String, String)> {
    let Some(object) = arguments.as_object() else {
        return Err((
            "AGENT_DEFINITION_INVALID".to_string(),
            "subagent 参数必须是对象。".to_string(),
        ));
    };
    let is_list = match action {
        "list" => true,
        "cancel" => false,
        _ => {
            return Err((
                "AGENT_DEFINITION_INVALID".to_string(),
                format!("subagent 不支持查询动作：{action}。"),
            ))
        }
    };
    if let Some(raw_action) = object.get("action") {
        if raw_action.as_str() != Some(action) {
            return Err((
                "AGENT_DEFINITION_INVALID".to_string(),
                "action 与当前查询动作不一致。".to_string(),
            ));
        }
    }
    let allowed: &[&str] = if is_list {
        &LIST_FIELDS
    } else {
        &CANCEL_FIELDS
    };
    let mut unknown: Vec<String> = object
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err((
            "SUBAGENT_PERMISSION_DENIED".to_string(),
            format!("subagent 不允许参数：{}。", unknown.join(", ")),
        ));
    }
    let task_id = object
        .get("task_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let batch_id = object
        .get("batch_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if is_list {
        if !task_id.is_empty() {
            return Ok(QueryRequest::Get { task_id });
        }
        return Ok(QueryRequest::List);
    }
    if task_id.is_empty() && batch_id.is_empty() {
        return Err((
            "AGENT_DEFINITION_INVALID".to_string(),
            "subagent 取消任务需要 task_id 或 batch_id。".to_string(),
        ));
    }
    Ok(QueryRequest::Cancel { task_id, batch_id })
}

/// `_failure_payload`：失败任务的公开结果。
pub fn failure_payload(
    task: &PreparedTaskView,
    code: &str,
    message: &str,
    diagnostic: Option<&Value>,
) -> Value {
    let mut error = Map::new();
    error.insert("code".to_string(), Value::String(code.to_string()));
    error.insert(
        "message".to_string(),
        Value::String(omnicrawl_session::redaction::redact_sensitive_text(message)),
    );
    if let Some(diagnostic) = diagnostic {
        error.insert("diagnostic".to_string(), diagnostic.clone());
    }
    json!({
        "task_id": task.task_id,
        "description": task.description,
        "agent_type": task.agent_type,
        "definition_source": task.definition_source,
        "status": "failed",
        "summary": "",
        "evidence": [],
        "artifacts": [],
        "usage": {
            "input_tokens": 0,
            "output_tokens": 0,
            "cached_input_tokens": 0,
            "model_turns": 0,
            "tool_calls": 0,
        },
        "error": Value::Object(error),
    })
}

/// `_cancelled_payload`：取消任务的公开结果。
pub fn cancelled_payload(task: &PreparedTaskView, message: &str) -> Value {
    let mut payload = failure_payload(task, "SUBAGENT_CANCELLED", message, None);
    if let Some(object) = payload.as_object_mut() {
        object.insert("status".to_string(), Value::String("cancelled".to_string()));
    }
    payload
}

/// `_top_level_error`：整批失败时的顶层结果。
pub fn top_level_error(code: &str, message: &str) -> Value {
    json!({
        "batch_id": Value::Null,
        "status": "failed",
        "results": [],
        "error": {"code": code, "message": message},
    })
}

/// `_json_result` 的文本面：`json.dumps(payload, ensure_ascii=False, indent=2)`。
pub fn json_result_text(payload: &Value) -> String {
    crate::json::python_dumps(payload, 2)
}

/// `_emit_task_event` 的 payload。
pub fn task_event_payload(task: &PreparedTaskView, status: &str) -> Value {
    let public_status = if status == "started" {
        "running"
    } else {
        status
    };
    json!({
        "batch_id": task.batch_id,
        "task_id": task.task_id,
        "agent_type": task.agent_type,
        "description": task.description,
        "definition_source": task.definition_source,
        "status": public_status,
    })
}

/// `_emit_terminal_event` 的 payload。
pub fn terminal_event_payload(task: &PreparedTaskView, result: &Value) -> Value {
    json!({
        "batch_id": task.batch_id,
        "task_id": task.task_id,
        "agent_type": task.agent_type,
        "description": task.description,
        "definition_source": task.definition_source,
        "status": result.get("status").cloned().unwrap_or(Value::Null),
        "summary": result.get("summary").cloned().unwrap_or(Value::String(String::new())),
        "artifacts": result.get("artifacts").cloned().unwrap_or_else(|| json!([])),
        "usage": result.get("usage").cloned().unwrap_or_else(|| json!({})),
        "error": result.get("error").cloned().unwrap_or(Value::Null),
    })
}

/// `_build_failure_diagnostics`：把宿主给出的失败事实投影为可持久化诊断。
pub fn build_failure_diagnostics(
    facts: Option<&FailureFacts>,
    model: &str,
    wire_model: &str,
) -> Value {
    use omnicrawl_session::redaction::redact_sensitive_text;

    let mut diagnostic = Map::new();
    let facts = facts.cloned().unwrap_or_default();
    let category = if facts.category.is_empty() {
        "UNKNOWN".to_string()
    } else {
        facts.category.clone()
    };
    diagnostic.insert("category".to_string(), Value::String(category));
    diagnostic.insert(
        "exception_type".to_string(),
        Value::String(if facts.exception_type.is_empty() {
            "Exception".to_string()
        } else {
            facts.exception_type.clone()
        }),
    );
    diagnostic.insert("retryable".to_string(), Value::Bool(facts.retryable));
    if !facts.provider.is_empty() {
        diagnostic.insert(
            "provider".to_string(),
            Value::String(redact_sensitive_text(&facts.provider)),
        );
    }
    if let Some(status_code) = facts.status_code {
        diagnostic.insert("status_code".to_string(), Value::from(status_code));
    }
    if !facts.detail.is_empty() {
        let detail = redact_sensitive_text(&facts.detail);
        diagnostic.insert(
            "detail".to_string(),
            Value::String(take_chars(&detail, 400)),
        );
    }
    if !model.is_empty() {
        let safe_selection = redact_sensitive_text(model);
        diagnostic.insert("model".to_string(), Value::String(safe_selection.clone()));
        diagnostic.insert("model_selection".to_string(), Value::String(safe_selection));
    }
    if !wire_model.is_empty() {
        diagnostic.insert(
            "wire_model".to_string(),
            Value::String(redact_sensitive_text(wire_model)),
        );
    }
    Value::Object(diagnostic)
}

fn take_chars(text: &str, limit: usize) -> String {
    if text.chars().count() > limit {
        return text.chars().take(limit).collect();
    }
    text.to_string()
}
