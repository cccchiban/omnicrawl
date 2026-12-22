//! 内置工具开关配置（对应 `omnicrawl/config/features/tools.py`）。
//!
//! 默认除 `powershell` 关闭外全部启用；开关只影响 Agent 工具表的注册。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::core::runtime::{get_section, load_config_data, save_config_data, ConfigEnvironment};
use crate::error::ConfigError;
use crate::toml::Value;

/// 可开关的内置工具（含条件注册工具；未注册条件下配置开关不会报错）。
pub const TOOL_SWITCH_KEYS: [&str; 21] = [
    "read_image",
    "web_search",
    "fetcher",
    "image_gen",
    "tts_synthesize",
    "Edit_file",
    "write_file",
    "bash",
    "powershell",
    "monitor",
    "recall_session_evidence",
    "windows_window",
    "windows_control",
    "windows_input",
    "windows_clipboard",
    "windows_screenshot",
    "subagent",
    "forum",
    "update_todos",
    "memory",
    "config_edit",
];

/// 默认开关：除 `powershell` 外全部启用。
pub fn default_tool_switches() -> BTreeMap<&'static str, bool> {
    let mut switches: BTreeMap<&'static str, bool> = TOOL_SWITCH_KEYS
        .into_iter()
        .map(|name| (name, true))
        .collect();
    switches.insert("powershell", false);
    switches
}

/// 旧版按作用域拆分的记忆工具开关名与旧的 `memory_<action>` 键 → 统一开关名 `memory`。
pub fn legacy_tool_switch_alias(name: &str) -> Option<String> {
    let trimmed = name.trim();
    let rest = ["project_", "session_", "user_"]
        .iter()
        .find_map(|prefix| trimmed.strip_prefix(prefix))
        .unwrap_or(trimmed);
    match rest {
        "memory_search" | "memory_read" | "memory_expand_related" | "memory_write"
        | "memory_delete" => Some("memory".to_string()),
        _ => None,
    }
}

/// 校验工具名是否为可开关的内置工具，返回规范化后的开关名。
pub fn validate_tool_switch_name(name: &str) -> Result<String, ConfigError> {
    let trimmed = name.trim();
    let normalized = legacy_tool_switch_alias(trimmed).unwrap_or_else(|| trimmed.to_string());
    if !TOOL_SWITCH_KEYS.contains(&normalized.as_str()) {
        return Err(ConfigError::new(format!(
            "tools 配置不支持工具：{normalized}。可用：{}。",
            TOOL_SWITCH_KEYS.join(", ")
        )));
    }
    Ok(normalized)
}

/// 已下架或并回统一工具的老键 → 现行键。
///
/// * `list` / `find` / `grep` 下架、`read` 移除后由 `bash` / `powershell` 承担读取：映射到空列表，
///   老配置整段仍能读，但不会再注册对应工具。
/// * `subagent` 的拆分时期留下的 `subagent_*` 键：合并回单个 `subagent` 工具后都并回 `subagent`。
///
/// `project_memory_search` 那种一对一改名仍走 `legacy_tool_switch_alias`。
pub fn legacy_tool_switch_targets(name: &str) -> Option<&'static [&'static str]> {
    match name.trim() {
        "list" | "find" | "grep" | "read" => Some(&[]),
        "subagent_run" | "subagent_wait" | "subagent_list" | "subagent_cancel"
        | "subagent_apply_worktree" | "subagent_discard_worktree" => Some(&["subagent"]),
        _ => None,
    }
}

/// 一个配置键展开成若干现行开关名：旧键可能一对多，其余一对一（含记忆旧名归一化）。
pub fn expand_tool_switch_name(name: &str) -> Result<Vec<String>, ConfigError> {
    if let Some(targets) = legacy_tool_switch_targets(name) {
        return Ok(targets.iter().map(|item| (*item).to_string()).collect());
    }
    validate_tool_switch_name(name).map(|single| vec![single])
}

/// 读取 `tools` 段并与默认开关合并，返回完整工具开关表。
pub fn load_tool_switches(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
) -> Result<BTreeMap<String, bool>, ConfigError> {
    let data = load_config_data(env, config_path)?;
    let section = get_section(&data, "tools")?;
    let mut switches: BTreeMap<String, bool> = default_tool_switches()
        .into_iter()
        .map(|(name, enabled)| (name.to_string(), enabled))
        .collect();
    for (raw_name, value) in &section {
        // 先校验键名再看值：报错顺序与 `tools_load` 的对照用例一致。
        let names = expand_tool_switch_name(raw_name)?;
        let label = raw_name.trim();
        let enabled = match value {
            Value::Boolean(flag) => *flag,
            _ => {
                return Err(ConfigError::new(format!(
                    "配置项 tools.{label} 必须是布尔值。"
                )))
            }
        };
        for name in names {
            switches.insert(name, enabled);
        }
    }
    Ok(switches)
}

/// 当前禁用的内置工具名集合。
pub fn load_disabled_tools(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
) -> Result<Vec<String>, ConfigError> {
    let switches = load_tool_switches(env, config_path)?;
    Ok(switches
        .into_iter()
        .filter(|(_, enabled)| !enabled)
        .map(|(name, _)| name)
        .collect())
}

/// 批量更新多个工具开关并原子写回（单次读写周期）。
///
/// 先校验全部名称与取值，再一次性写盘；任何一项非法都不会产生部分写入。
/// 切片而不是映射：写回顺序要跟调用方给的一致（Python 侧就是 `dict.update` 的入参顺序）。
///
/// 旧键（`subagent`、`subagent_*`、`memory_*`、`read` 等）写回时展开成现行键并把旧键删掉：
/// 否则文件里会一直留着一个界面读不懂、也不该再出现的键。
pub fn save_tool_switches(
    env: &ConfigEnvironment,
    switches: &[(String, bool)],
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let mut validated: Vec<(String, bool)> = Vec::new();
    let mut legacy: Vec<String> = Vec::new();
    for (raw_name, enabled) in switches {
        if let Some(targets) = legacy_tool_switch_targets(raw_name) {
            if targets.is_empty() {
                validate_tool_switch_name(raw_name)?;
            }
            legacy.push(raw_name.trim().to_string());
        }
        if legacy_tool_switch_alias(raw_name).is_some() {
            legacy.push(raw_name.trim().to_string());
        }
        for name in expand_tool_switch_name(raw_name)? {
            validated.push((name, *enabled));
        }
    }
    let mut data = load_config_data(env, config_path)?;
    let mut section = get_section(&data, "tools")?;
    let stale_keys: Vec<String> = section
        .keys()
        .filter(|key| {
            legacy_tool_switch_targets(key).is_some() || legacy_tool_switch_alias(key).is_some()
        })
        .cloned()
        .collect();
    for name in stale_keys {
        section.remove(&name);
    }
    for name in legacy {
        section.remove(&name);
    }
    for (name, enabled) in validated {
        section.insert(name, Value::Boolean(enabled));
    }
    data.insert("tools".to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

/// 保留其他配置段，只更新单个工具开关并原子写回。
pub fn save_tool_switch(
    env: &ConfigEnvironment,
    name: &str,
    enabled: bool,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let switches = vec![(name.to_string(), enabled)];
    save_tool_switches(env, &switches, config_path)
}
