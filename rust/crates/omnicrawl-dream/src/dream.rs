//! 一轮整理：起一个独立 Agent 会话，把清单交给模型，等它整理完再落状态。
//!
//! 复用的是 [`omnicrawl_api::AgentService`]——与触发接口同一套形态：自己的内核子进程、
//! 自己的工具表、自己的会话根。不写第二套 Agent。
//!
//! 三件事按顺序做完才算一次成功的做梦：
//!
//! 1. 记尝试（在拉起之前）——失败时修订号不前进，靠它免掉同一修订号的反复重试；
//! 2. 跑一个回合；
//! 3. 落「已整理到当前修订号」。第 3 步失败只记警告：下次轮询会重试，不会丢数据。
//!
//! 静默是硬要求：整个过程不开窗口、不写用户会话、不落投递。它是后台整理，不是一次交互。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use serde_json::Value;

use omnicrawl_api::{AgentService, RunRecord, ServiceOptions};
use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_host::approval::ApprovalMode;
use omnicrawl_session::memory_dream::{mark_dreamed, record_attempt};

use crate::memory_dream_task::{
    dream_message, load_listing, render_listing, DreamScope, DreamTarget,
    DREAM_PROMPT_APPEND,
};

/// 单次整理的时间上限（秒）。
///
/// 一次整理是读清单 + 若干次合并，正常几十秒就结束。上限用来兜住「模型卡住」与
/// 「内核起不来」两种情形：后台进程不该整夜空转。
pub const DREAM_TIMEOUT_SECONDS: u64 = 900;

/// 整理回合允许的工具（白名单，不是黑名单）。
///
/// 只给记忆工具：整理要读写记忆、按需读正文。刻意不给 `bash`／`write_file`／联网——
/// 后台无人看守的回合不该有改动工作区或出网的能力，而整理也真的用不到。
pub const DREAM_TOOLS: [&str; 6] = [
    "memory_search",
    "memory_read",
    "memory_expand_related",
    "memory_write",
    "memory_delete",
    "update_todos",
];

/// 工作日志整理回合允许的工具（白名单，不是黑名单）。
///
/// 比记忆那组多一组 `worklog_*` 与 `read`：整理要读笔记正文，正文往往引用工作区里的文件。
/// 仍然没有 `bash`／`write_file`／`Edit_file`／联网——工作日志的增删改只能经 `worklog_*`，
/// 因此这个回合改不到工作区，也改不到工作日志之外的任何文件。
pub const WORKLOG_TOOLS: [&str; 11] = [
    "worklog_search",
    "worklog_read",
    "worklog_write",
    "worklog_append",
    "worklog_list",
    "worklog_delete",
    "read",
    "list",
    "find",
    "grep",
    "update_todos",
];

/// 一次整理的结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DreamOutcome {
    /// 整理完成；`targets` 是本次覆盖的作用域。
    Completed { targets: Vec<DreamScope> },
    /// 没有待整理的内容（不需要起进程）。
    NothingToDo,
    /// 失败：原因可读，状态保留为未整理。
    Failed { target: DreamScope, error: String },
}

impl DreamOutcome {
    pub fn summary(&self) -> String {
        match self {
            Self::Completed { targets } => format!(
                "记忆整理完成：{}。",
                targets
                    .iter()
                    .map(|scope| scope.label())
                    .collect::<Vec<&str>>()
                    .join("、")
            ),
            Self::NothingToDo => "没有需要整理的记忆变更。".to_string(),
            Self::Failed { target, error } => {
                format!("记忆整理失败（{}）：{error}", target.label())
            }
        }
    }

    /// 进程退出码：失败时非零，便于托盘与脚本判断。
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Failed { .. } => 1,
            _ => 0,
        }
    }
}

/// 一次工作日志整理的结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorklogOutcome {
    /// 整理完成。
    Completed,
    /// 没有待整理的内容（不需要起进程）。
    NothingToDo,
    /// 失败：原因可读，状态保留为未整理。
    Failed { error: String },
}

impl WorklogOutcome {
    pub fn summary(&self) -> String {
        match self {
            Self::Completed => "工作日志整理完成。".to_string(),
            Self::NothingToDo => "没有需要整理的工作日志变更。".to_string(),
            Self::Failed { error } => format!("工作日志整理失败：{error}"),
        }
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Failed { .. } => 1,
            _ => 0,
        }
    }
}

/// 跑一次工作日志整理：有变更才动，跑完落水位。
pub fn worklog_once(environment: &ConfigEnvironment, workspace: &Path) -> WorklogOutcome {
    let Some(root) = crate::worklog_task::due_target(environment) else {
        return WorklogOutcome::NothingToDo;
    };
    let notes = omnicrawl_host::tools::worklog::WorklogBase::new(&root).list_notes();
    if notes.is_empty() {
        // 空工作日志没有可整理的内容：照样记水位，免得留着待整理标记反复触发。
        let _ = omnicrawl_session::worklog_dream::mark_dreamed(&root, Local::now().fixed_offset());
        return WorklogOutcome::Completed;
    }
    let state = omnicrawl_session::worklog_dream::load_state(&root);
    let message = crate::worklog_task::worklog_message(
        &state,
        &crate::worklog_task::render_listing(&notes),
    );
    omnicrawl_session::worklog_dream::record_attempt(&root, Local::now().fixed_offset());
    match run_turn_with(
        environment,
        workspace,
        &message,
        &WORKLOG_TOOLS,
        crate::worklog_task::WORKLOG_PROMPT_APPEND,
    ) {
        Ok(()) => {
            if let Err(error) =
                omnicrawl_session::worklog_dream::mark_dreamed(&root, Local::now().fixed_offset())
            {
                eprintln!("[dream] 写工作日志整理状态失败：{error}");
            }
            WorklogOutcome::Completed
        }
        Err(error) => WorklogOutcome::Failed { error },
    }
}

/// 跑一次做梦：处理全部有待整理变更的作用域。
///
/// 每个作用域各起一个 `AgentService`：两次整理之间没有任何共享状态，复用会把上一个
/// 会话（以及它占用的内核进程）带进下一个。
pub fn dream_once(
    environment: &ConfigEnvironment,
    workspace: &Path,
    targets: &[DreamTarget],
) -> DreamOutcome {
    if targets.is_empty() {
        return DreamOutcome::NothingToDo;
    }
    let mut completed: Vec<DreamScope> = Vec::new();
    for target in targets {
        let listing = load_listing(&target.root);
        let entries = listing.len();
        // 空索引没有可整理的内容：直接记为已整理，免得留着待整理标记反复触发。
        if entries == 0 {
            let _ = mark_dreamed(&target.root, Local::now().fixed_offset());
            completed.push(target.scope);
            continue;
        }
        let state = omnicrawl_session::memory_dream::load_state(&target.root);
        let message = dream_message(target.scope, &state, &render_listing(&listing));
        record_attempt(&target.root, Local::now().fixed_offset());
        match run_turn(environment, workspace, &message) {
            Ok(()) => {
                if let Err(error) = mark_dreamed(&target.root, Local::now().fixed_offset()) {
                    // 只记警告：内容已经整理过，状态没落盘只会让下次再整理一遍。
                    eprintln!("[dream] 写整理状态失败：{error}");
                }
                completed.push(target.scope);
            }
            Err(error) => {
                return DreamOutcome::Failed {
                    target: target.scope,
                    error,
                };
            }
        }
    }
    DreamOutcome::Completed { targets: completed }
}

/// 起一个整理会话并等它跑完；成功即表示回合正常结束。
fn run_turn(
    environment: &ConfigEnvironment,
    workspace: &Path,
    message: &str,
) -> Result<(), String> {
    run_turn_with(
        environment,
        workspace,
        message,
        &DREAM_TOOLS,
        DREAM_PROMPT_APPEND,
    )
}

/// 同上，工具白名单与提示词追加段由调用方给出（工作日志整理与记忆整理各用一套）。
fn run_turn_with(
    environment: &ConfigEnvironment,
    workspace: &Path,
    message: &str,
    tools: &[&str],
    prompt_append: &str,
) -> Result<(), String> {
    let mut options: ServiceOptions = omnicrawl_api::service::connector_options_from_process(environment)?;
    // 没有人在终端前点确认：审批只能靠自动审查（审查闸仍会拦下危险调用）。
    options.approval = ApprovalMode::Review;
    options.registry_options.allowed_tools = Some(tools.iter().map(|name| name.to_string()).collect());
    // 等人工确认的上限压到几秒：等不到就按拒绝处理。
    options.confirmation_timeout_seconds = options.confirmation_timeout_seconds.min(5.0);
    // 托管提问不启用：后台整理没有答主，宁可让模型按现有清单给结论。
    options.custody = None;
    // 会话根独立：整理过程不进用户的对话历史，`/sessions` 里也翻不到。
    options.session_root = Some(dream_session_root(environment));
    options.workspace_root = workspace.to_path_buf();
    // 提示词与 TUI 同源，只在末尾追加后台约束：改写 `model.system_prompt` 会被
    // `runner_options` 用装配结果覆盖掉。
    if let Some(runtime) = options.prompt.as_ref() {
        runtime.set_system_prompt_append(prompt_append.to_string());
    } else {
        options.model.system_prompt = append_prompt(&options.model.system_prompt, prompt_append);
    }
    // 内核可执行文件由宿主那套解析链给出，随宿主目录猜会在安装后找不到。
    let kernel = omnicrawl_api::service::resolve_kernel_program(environment, None);
    let service = Arc::new(
        AgentService::spawn(options, &kernel).map_err(|error| format!("启动内核失败：{error}"))?,
    );
    let outcome = drive(&service, message);
    service.close();
    outcome
}

/// 整理回合的会话根：与 TUI / 本地 API / 触发接口都不共享。
pub fn dream_session_root(environment: &ConfigEnvironment) -> PathBuf {
    omnicrawl_config::core::runtime::user_config_dir(environment).join("dream_sessions")
}

/// 提交回合并等它进入终态；超时即请求取消并如实报错。
fn drive(service: &Arc<AgentService>, message: &str) -> Result<(), String> {
    let run: RunRecord = service
        .start_run(message)
        .map_err(|error| format!("受理回合失败：{}", error.message))?;
    let run_id = run.run_id.clone();
    let deadline = Instant::now() + Duration::from_secs(DREAM_TIMEOUT_SECONDS);
    let mut cursor = 0u64;
    loop {
        if Instant::now() >= deadline {
            let _ = service.cancel_run(&run_id);
            return Err(format!("回合超时（{DREAM_TIMEOUT_SECONDS} 秒）已取消。"));
        }
        let events = match service.events_after(&run_id, cursor) {
            Ok(events) => events,
            // 长流把早期增量挤出保留窗口：从窗口起点续读，不因此判整轮失败。
            // 取不到起点（`earliest_event_id` 为 0）说明这是另一条流的游标，按失败处理，
            // 否则 `cursor` 会停在原地空转。
            Err(error) if error.code == "EVENT_CURSOR_EXPIRED" => {
                let earliest = error
                    .details
                    .as_deref()
                    .and_then(|details| details.get("earliest_event_id"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if earliest == 0 {
                    return Err(format!("读取回合事件失败：{}", error.message));
                }
                cursor = earliest.saturating_sub(1);
                continue;
            }
            Err(error) => return Err(format!("读取回合事件失败：{}", error.message)),
        };
        for item in events {
            cursor = item.id;
            match item.event.as_str() {
                "run.completed" => return Ok(()),
                "run.cancelled" => return Err("回合被取消。".to_string()),
                "run.failed" => {
                    let text = item
                        .data
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("回合失败。")
                        .to_string();
                    return Err(text);
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// 装不出 `PromptRuntime` 时的兜底：把约束直接接到整份系统提示词末尾。
fn append_prompt(base: &str, prompt_append: &str) -> String {
    let mut out = base.trim_end().to_string();
    out.push_str("\n\n");
    out.push_str(prompt_append);
    out
}

/// 托盘与 CLI 共用的入口：按当前配置与工作台状态判断要不要做，然后做一次。
///
/// 返回值里的 `NothingToDo` 覆盖「开关关了」「工作台还开着」两种不该动手的情形——
/// 它们对调用方是同一件事：这次什么都不用做。
pub fn maybe_dream(environment: &ConfigEnvironment, workspace: &Path) -> DreamOutcome {
    if !crate::memory_dream_task::dreams_enabled(environment) {
        return DreamOutcome::NothingToDo;
    }
    if omnicrawl_workspace::workspace_running(environment) {
        return DreamOutcome::NothingToDo;
    }
    let targets = crate::memory_dream_task::due_targets(environment, workspace);
    dream_once(environment, workspace, &targets)
}

/// 托盘与 CLI 共用的入口：同一次轮询里先整理记忆，再整理工作日志。
///
/// 两件事各看各的水位、各有各的白名单，因此一条失败不影响另一条；工作台还开着时
/// 两条都不做（后台整理的前提就是没人在看）。
pub fn maybe_tidy(
    environment: &ConfigEnvironment,
    workspace: &Path,
) -> (DreamOutcome, WorklogOutcome) {
    if omnicrawl_workspace::workspace_running(environment) {
        return (DreamOutcome::NothingToDo, WorklogOutcome::NothingToDo);
    }
    let memory = maybe_dream(environment, workspace);
    let worklog = worklog_once(environment, workspace);
    (memory, worklog)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(name: &str) -> ConfigEnvironment {
        let home = std::env::temp_dir().join(format!("omnicrawl-dream-turn-{name}"));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("建临时家目录");
        ConfigEnvironment::new(home, std::env::consts::OS)
    }

    #[test]
    fn the_tool_whitelist_is_memory_only() {
        // 后台无人看守的回合不该有改工作区或出网的能力。
        for forbidden in ["bash", "powershell", "write_file", "fetcher", "web_search", "git"] {
            assert!(
                !DREAM_TOOLS.iter().any(|name| *name == forbidden),
                "整理工具白名单不该含 {forbidden}"
            );
        }
        assert!(DREAM_TOOLS.iter().any(|name| *name == "memory_write"));
        assert!(DREAM_TOOLS.iter().any(|name| *name == "memory_delete"));
    }

    #[test]
    fn the_session_root_is_separate_from_the_user_history() {
        let environment = temp_home("root");
        let root = dream_session_root(&environment);
        assert!(root.ends_with("dream_sessions"));
        assert!(root.is_absolute() || root.components().count() > 1);
        let _ = std::fs::remove_dir_all(environment.home());
    }

    #[test]
    fn a_disabled_switch_or_a_running_workspace_means_nothing_to_do() {
        let environment = temp_home("noop");
        // 没有变更：什么都不做。
        assert_eq!(
            maybe_dream(&environment, &std::env::temp_dir()),
            DreamOutcome::NothingToDo
        );
        let _ = std::fs::remove_dir_all(environment.home());
    }

    #[test]
    fn the_outcome_reads_like_a_report_and_fails_nonzero() {
        assert_eq!(DreamOutcome::NothingToDo.exit_code(), 0);
        let done = DreamOutcome::Completed {
            targets: vec![DreamScope::User],
        };
        assert_eq!(done.exit_code(), 0);
        assert!(done.summary().contains("用户级记忆"));

        let failed = DreamOutcome::Failed {
            target: DreamScope::Project,
            error: "内核起不来".to_string(),
        };
        assert_eq!(failed.exit_code(), 1);
        assert!(failed.summary().contains("项目级记忆"));
        assert!(failed.summary().contains("内核起不来"));
    }

    #[test]
    fn the_fallback_prompt_keeps_the_original_text() {
        let prompt = append_prompt("基础提示词", DREAM_PROMPT_APPEND);
        assert!(prompt.starts_with("基础提示词"));
        assert!(prompt.contains("不要调用 ask_user"));
        assert!(!prompt.ends_with("\n\n"));
    }
}