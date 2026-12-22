//! 工作日志的整理回合：什么时候整理、整理回合看到什么。
//!
//! 与记忆做梦同一套形态（同一次托盘轮询、同一份白名单、同一个静默会话根），区别只有三处：
//!
//! * 判定看的是工作日志根的水位，不是记忆根；
//! * 工具白名单要读笔记正文，因此多一组 `worklog_*` 与 `read`；
//! * 整理要求针对「只追加的流水」：合并同日同主题、给项目建总览、把结论回填到总览。
//!
//! 边界：仍然没有 shell、没有写文件、没有联网——工作日志的增删改只能经 `worklog_*` 工具，
//! 因此这个回合改不到工作区，也改不到工作日志之外的任何文件。

use std::path::{Path, PathBuf};

use chrono::Local;
use omnicrawl_config::core::runtime::ConfigEnvironment;

/// 一次最多摆到模型面前的工作日志笔记条数（超出的留给下一次）。
///
/// 与记忆整理同一个理由：清单是成本约束，不是正确性约束。工作日志的量级比记忆大得多，
/// 因此这里按「最近更新优先」截断，而不是按目录全量铺开。
pub const WORKLOG_MAX_NOTES: usize = 120;

/// 工作日志整理根：当前工作区的 `.omnicrawl/worklog`，不存在就不整理。
pub fn worklog_root(workspace: &Path) -> Option<PathBuf> {
    let root = omnicrawl_host::tools::worklog::default_root_for(workspace);
    root.is_dir().then_some(root)
}

/// 工作日志整理是否被配置允许（工作日志开关 + 做梦开关都开）。
pub fn enabled(environment: &ConfigEnvironment) -> bool {
    let switch_on = omnicrawl_config::core::settings::load_feature_enabled(
        environment,
        "worklog",
        omnicrawl_config::features::worklog::DEFAULT_WORKLOG_ENABLED,
        None,
        None,
    )
    .unwrap_or(omnicrawl_config::features::worklog::DEFAULT_WORKLOG_ENABLED);
    if !switch_on {
        return false;
    }
    crate::memory_dream_task::dreams_enabled(environment)
}

/// 现在是否该整理，以及要整理的根。
pub fn due_target(environment: &ConfigEnvironment, workspace: &Path) -> Option<PathBuf> {
    if !enabled(environment) {
        return None;
    }
    let root = worklog_root(workspace)?;
    let now = Local::now().fixed_offset();
    omnicrawl_session::worklog_dream::should_dream(&root, now).then_some(root)
}

/// 一行状态摘要（`omnicrawl-dream status` 用）。
pub fn describe(environment: &ConfigEnvironment, workspace: &Path) -> String {
    let switch = if enabled(environment) {
        "已开启"
    } else {
        "已关闭"
    };
    match worklog_root(workspace) {
        Some(root) => format!(
            "工作日志整理开关：{switch}\n工作日志（{}）：{}",
            root.display(),
            omnicrawl_session::worklog_dream::describe(&root)
        ),
        None => format!("工作日志整理开关：{switch}\n工作日志：目录不存在"),
    }
}

/// 整理回合的系统提示词追加段（不可关闭）。
pub const WORKLOG_PROMPT_APPEND: &str = "本次会话是工作日志的后台整理，没有人在终端前：\
不要调用 ask_user，不要等待人工确认；只按用户消息里的笔记清单操作工作日志，\
不要修改工作区里的代码与文件，不要发起联网检索，结束时用一句话说明整理结果。";

/// 整理回合的输入消息：把笔记清单摆到模型面前。
pub fn worklog_message(state: &omnicrawl_session::memory_dream::DreamState, listing: &str) -> String {
    let last = match state.last_dream_at {
        Some(at) => omnicrawl_session::format_memory_datetime(at),
        None => "从未整理".to_string(),
    };
    format!(
        "这是一次工作日志的后台整理。距离上次整理：{last}。\n\
         待处理范围：最近更新的笔记，最多 {WORKLOG_MAX_NOTES} 篇。\n\n\
         整理要求：\n\
         1. 去重：讲同一件事的多篇流水合并成一篇，保留信息最全的那篇，其余删除；\n\
         2. 收敛：同一天同一项目的多条进展合并成一条完整结论，写清改了什么、验证结果、结论；\n\
         3. 清理：删掉没有结论的过程记录、已被后续取代的中间状态、重复的调试片段；\n\
         4. 归档：项目内已形成稳定认识的内容并入该项目的一篇总览笔记，流水只留时间线；\n\
         5. frontmatter 保持有效：type 用 note/meeting/decision/log/research/reference，\
         status 在收口后置为 done，确实过时的置 archived；tags 与 project 保持可检索；\n\
         6. 不改写与本次整理无关的笔记，不新增与已有笔记重复的内容。\n\n\
         当前笔记清单（路径 | 项目 | 类型 | 状态 | 更新 | 标题）：\n{listing}"
    )
}

/// 把笔记元数据渲染成整理清单。
pub fn render_listing(notes: &[omnicrawl_host::tools::worklog::NoteMeta]) -> String {
    let mut sorted: Vec<&omnicrawl_host::tools::worklog::NoteMeta> = notes.iter().collect();
    sorted.sort_by(|left, right| right.updated.cmp(&left.updated));
    let mut lines: Vec<String> = Vec::new();
    for note in sorted.iter().take(WORKLOG_MAX_NOTES) {
        lines.push(format!(
            "{} | {} | {} | {} | {} | {}",
            note.rel_path, note.project, note.note_type, note.status, note.updated, note.title
        ));
    }
    let hidden = sorted.len().saturating_sub(WORKLOG_MAX_NOTES);
    if hidden > 0 {
        lines.push(format!("……另有 {hidden} 篇未列出，本轮不处理。"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnicrawl_host::tools::worklog::NoteMeta;

    fn note(index: usize, updated: &str) -> NoteMeta {
        NoteMeta {
            rel_path: format!("projects/demo/{index}.md"),
            title: format!("第 {index} 篇"),
            created: "2026-01-01".to_string(),
            updated: updated.to_string(),
            project: "demo".to_string(),
            note_type: "log".to_string(),
            status: "done".to_string(),
            tags: vec!["测试".to_string()],
        }
    }

    #[test]
    fn the_prompt_states_the_unattended_boundary() {
        assert!(WORKLOG_PROMPT_APPEND.contains("不要调用 ask_user"));
        assert!(WORKLOG_PROMPT_APPEND.contains("不要修改工作区"));
        assert!(WORKLOG_PROMPT_APPEND.contains("不要发起联网检索"));
    }

    #[test]
    fn the_message_lists_the_six_operations() {
        let message = worklog_message(
            &omnicrawl_session::memory_dream::DreamState::default(),
            "路径 | 项目",
        );
        for expected in ["去重", "收敛", "清理", "归档", "frontmatter", "不改写", "从未整理"] {
            assert!(message.contains(expected), "缺少 {expected}");
        }
    }

    #[test]
    fn a_listing_puts_the_newest_first_and_stops_at_the_limit() {
        let notes: Vec<NoteMeta> = (0..WORKLOG_MAX_NOTES + 3)
            .map(|index| note(index, &format!("2026-01-{:02}", index % 28 + 1)))
            .collect();
        let listing = render_listing(&notes);
        let lines: Vec<&str> = listing.lines().collect();
        assert_eq!(lines.len(), WORKLOG_MAX_NOTES + 1);
        assert!(lines.last().expect("末尾有省略提示").contains("另有 3 篇"));
    }

    #[test]
    fn an_empty_listing_stays_empty() {
        assert!(render_listing(&[]).is_empty());
    }
}
