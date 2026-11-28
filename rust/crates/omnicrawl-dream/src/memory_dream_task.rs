//! 做梦的任务构造：什么时候该做梦、整理回合看到什么。
//!
//! 这里只产出「该不该做」与「怎么描述这件事」，真正的模型回合在 [`crate::dream`]。
//!
//! 判定三条件同时成立才做梦：
//!
//! 1. `[memory] enabled` 与 `[memory] dream` 都为真；
//! 2. 至少一个记忆存储根有尚未整理、且仍在 24 小时窗口内的变更；
//! 3. 终端工作台没有在前台运行（后台发起，用户不在看）。
//!
//! 安全边界：整理回合没有人工审批入口，因此工具表必须是白名单。

use chrono::Local;
use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_session::memory_dream::{DreamState, DREAM_WINDOW_HOURS};

/// 一次做梦最多整理的记忆条数（超出的留给下一次）。
///
/// 这不是正确性约束而是成本约束：整份索引进上下文会让小窗口模型直接超限，
/// 而分多次整理的效果不比一次全量差。
pub const DREAM_MAX_MEMORIES: usize = 80;

/// 一次做梦覆盖的作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DreamScope {
    /// 用户级记忆（跨项目、跨会话）。
    User,
    /// 项目级记忆（当前工作区）。
    Project,
}

impl DreamScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::User => "用户级记忆",
            Self::Project => "项目级记忆",
        }
    }
}

/// 一个待整理的存储根。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DreamTarget {
    pub scope: DreamScope,
    pub root: std::path::PathBuf,
}

/// 一次做梦要处理的全部目标：只含确有新鲜变更的作用域。
pub fn due_targets(environment: &ConfigEnvironment, workspace: &std::path::Path) -> Vec<DreamTarget> {
    let now = Local::now().fixed_offset();
    let mut targets = Vec::new();
    for (scope, root) in [
        (DreamScope::User, user_root(environment)),
        // 项目级目录没有对应配置项：宿主侧一律用默认相对目录，与 `MemoryOptions` 同源。
        (
            DreamScope::Project,
            project_root(workspace),
        ),
    ] {
        let Some(root) = root else {
            continue;
        };
        if omnicrawl_session::memory_dream::should_dream(&root, now) {
            targets.push(DreamTarget { scope, root });
        }
    }
    targets
}

/// 用户级记忆根：`~/.OmniCrawl/memory/User_memory`。
pub fn user_root(environment: &ConfigEnvironment) -> Option<std::path::PathBuf> {
    let root = omnicrawl_controllers::memory::user_memory_root(
        &omnicrawl_controllers::memory::user_data_root(environment.home()),
    );
    root.is_dir().then_some(root)
}

/// 项目级记忆根：工作区下的 `.omnicrawl/.oclmemory`。
///
/// 项目级目录没有配置项，宿主侧一律用默认相对目录，因此这里也照抄同一个常量，
/// 不另留一份可覆盖的口径。
pub fn project_root(workspace: &std::path::Path) -> Option<std::path::PathBuf> {
    let root = omnicrawl_controllers::memory::project_memory_root(
        workspace,
        omnicrawl_controllers::memory::DEFAULT_MEMORY_DIRECTORY,
    )
    .ok()?;
    root.is_dir().then_some(root)
}

/// 做梦是否被配置允许（记忆开关 + 做梦开关都开）。
pub fn dreams_enabled(environment: &ConfigEnvironment) -> bool {
    let memory_on = omnicrawl_config::core::settings::load_feature_enabled(
        environment,
        "memory",
        true,
        None,
        None,
    )
    .unwrap_or(true);
    if !memory_on {
        return false;
    }
    omnicrawl_config::features::memory::load_memory_config(environment, None)
        .map(|config| config.dream)
        .unwrap_or(true)
}

/// 一行状态摘要（`omnicrawl-dream status` 与托盘日志用）。
pub fn describe_targets(environment: &ConfigEnvironment, workspace: &std::path::Path) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "做梦开关：{}",
        if dreams_enabled(environment) {
            "已开启"
        } else {
            "已关闭"
        }
    ));
    for (scope, root) in [
        (DreamScope::User, user_root(environment)),
        (
            DreamScope::Project,
            project_root(workspace),
        ),
    ] {
        match root {
            Some(root) => lines.push(format!(
                "{}（{}）：{}",
                scope.label(),
                root.display(),
                omnicrawl_session::memory_dream::describe(&root)
            )),
            None => lines.push(format!("{}：目录不存在", scope.label())),
        }
    }
    lines.join("\n")
}

/// 整理回合的系统提示词追加段（不可关闭）。
///
/// 与触发接口的无人值守约束同源：没有人能回答提问或批准调用。这里额外写清「做什么」——
/// 模型不需要猜测这是一次什么任务，也不需要向谁汇报。
pub const DREAM_PROMPT_APPEND: &str = "本次会话是记忆系统的后台整理（做梦），没有人在终端前：\
不要调用 ask_user，不要等待人工确认；只按用户消息里的整理清单操作记忆，\
不要修改工作区里的代码与文件，不要发起联网检索，结束时用一句话说明整理结果。";

/// 整理回合的输入消息：把当前记忆清单摆到模型面前。
///
/// 清单来自记忆索引本身（id、目录、摘要、时间戳），因此模型不必先看一遍全部正文：
/// 它只在判断两条记忆该合并时才读全文。
pub fn dream_message(scope: DreamScope, state: &DreamState, listing: &str) -> String {
    let window_hours = DREAM_WINDOW_HOURS;
    let last = match state.last_dream_at {
        Some(at) => omnicrawl_session::format_memory_datetime(at),
        None => "从未整理".to_string(),
    };
    format!(
        "这是一次{label}的后台整理（做梦）。距离上次整理：{last}。\n\
         待整理范围：{window_hours} 小时内产生的变更，最多 {limit} 条。\n\n\
         整理要求：\n\
         1. 去重：内容相同或几乎相同的记忆合并成一条，保留信息更全的那条；\n\
         2. 收敛：同一主题多条碎片合并成一条完整结论，删掉被取代的旧条目；\n\
         3. 清理：删掉临时过程、无结论的推理、已被推翻的旧事实；\n\
         4. 总结：把一批相关碎片总结成一条密度更高的记忆，并在关联目录里保留原有线索；\n\
         5. 不新增与已有记忆重复的内容，不改写与本次整理无关的记忆。\n\n\
         当前记忆清单（id | 目录 | 摘要）：\n{listing}"
    ,
        label = scope.label(),
        last = last,
        window_hours = window_hours,
        limit = DREAM_MAX_MEMORIES,
        listing = listing
    )
}

/// 把索引条目渲染成整理清单。
///
/// 只给摘要而不是全文：整理要判断的是「哪两条讲同一件事」，摘要足够；全文留给模型按需
/// 读取，这样一次整理不会因为记忆总量增长而线性吃满上下文。
pub fn render_listing(entries: &[omnicrawl_session::MemoryIndexEntry]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for entry in entries.iter().take(DREAM_MAX_MEMORIES) {
        lines.push(format!(
            "{} | {} | {}",
            entry.id,
            entry.storage_directory,
            entry.summary.replace('\n', " ")
        ));
    }
    let hidden = entries.len().saturating_sub(DREAM_MAX_MEMORIES);
    if hidden > 0 {
        lines.push(format!("……另有 {hidden} 条未列出，本轮不处理。"));
    }
    lines.join("\n")
}

/// 读取某个存储根下的索引条目（按新鲜度排序，供清单渲染）。
pub fn load_listing(root: &std::path::Path) -> Vec<omnicrawl_session::MemoryIndexEntry> {
    let store = omnicrawl_session::MemoryStore::open(root);
    let mut entries = store.load_entries().unwrap_or_default();
    entries.sort_by(|left, right| right.timestamp.cmp(&left.timestamp));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_home(name: &str) -> ConfigEnvironment {
        let home = std::env::temp_dir().join(format!("omnicrawl-dream-{name}"));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("建临时家目录");
        ConfigEnvironment::new(home, std::env::consts::OS)
    }

    #[test]
    fn the_prompt_states_the_unattended_boundary() {
        let prompt = DREAM_PROMPT_APPEND;
        assert!(prompt.contains("不要调用 ask_user"), "没有答主");
        assert!(prompt.contains("不要修改工作区"), "整理不等于改代码");
        assert!(prompt.contains("不要发起联网检索"));
    }

    #[test]
    fn the_message_lists_the_four_operations() {
        let message = dream_message(DreamScope::User, &DreamState::default(), "id | dir | 摘要");
        assert!(message.contains("去重"));
        assert!(message.contains("收敛"));
        assert!(message.contains("清理"));
        assert!(message.contains("总结"));
        assert!(message.contains("id | dir | 摘要"));
        assert!(message.contains("24 小时"));
    }

    #[test]
    fn a_listing_stops_at_the_cost_limit() {
        let entries: Vec<omnicrawl_session::MemoryIndexEntry> = (0..DREAM_MAX_MEMORIES + 5)
            .map(|index| omnicrawl_session::MemoryIndexEntry {
                id: format!("20260101-0000{index:02}"),
                path: format!("code-knowledge/general/20260101-0000{index:02}.md"),
                storage_directory: "code-knowledge/general".to_string(),
                timestamp: chrono::Local::now().fixed_offset(),
                touch_count: 0,
                related_directories: vec!["code-knowledge/general".to_string()],
                summary: format!("第 {index} 条"),
            })
            .collect();
        let listing = render_listing(&entries);
        let lines: Vec<&str> = listing.lines().collect();
        assert_eq!(lines.len(), DREAM_MAX_MEMORIES + 1);
        assert!(lines.last().expect("末尾有省略提示").contains("另有 5 条"));
    }

    #[test]
    fn an_empty_store_produces_an_empty_listing() {
        assert!(render_listing(&[]).is_empty());
    }

    #[test]
    fn a_project_without_a_memory_directory_is_not_a_target() {
        let workspace = PathBuf::from(std::env::temp_dir()).join("omnicrawl-dream-no-project-memory");
        assert!(project_root(&workspace).is_none());
    }

    #[test]
    fn dream_switch_follows_the_memory_section() {
        let environment = temp_home("switch");
        // 没有配置文件时缺省开启。
        assert!(dreams_enabled(&environment));
        let _ = std::fs::remove_dir_all(environment.home());
    }

    #[test]
    fn the_status_report_mentions_every_scope() {
        let environment = temp_home("status");
        let report = describe_targets(&environment, &std::env::temp_dir());
        assert!(report.contains("做梦开关"));
        assert!(report.contains("用户级记忆"));
        assert!(report.contains("项目级记忆"));
        let _ = std::fs::remove_dir_all(environment.home());
    }
}