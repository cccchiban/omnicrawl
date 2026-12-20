//! 交互式设置使用的通用功能开关读写（对应 `omnicrawl/config/core/settings.py`）。
//!
//! 这些函数都遵循同一条约定：只改目标键，其余段与键原样保留后原子写回。

use std::path::{Path, PathBuf};

use crate::core::runtime::{
    get_section, load_config_data, resolve_subagents_path, resolve_subagents_write_path,
    save_config_data, ConfigEnvironment,
};
use crate::error::ConfigError;
use crate::features::subagents::{
    validate_subagent_advanced_setting, validate_subagent_switch_setting, AdvancedValue,
};
use crate::models::llm_multi::is_multi_model_section;
use crate::models::model_store::{load_model_store, save_model_store, ModelStore};
use crate::toml::{Table, Value};

/// MCP 单个服务端的可写回视图。
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerData {
    pub enabled: bool,
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    pub url: String,
    pub env: Table,
    pub headers: Table,
    pub timeout_seconds: i64,
    pub risk_level: String,
}

/// MCP 审批策略。
#[derive(Debug, Clone, PartialEq)]
pub struct McpPolicyData {
    pub require_confirmation_for_write: bool,
    pub require_confirmation_for_command: bool,
    pub allow_external_network_tools: bool,
    pub audit_log_enabled: bool,
}

/// MCP 配置的可写回视图；服务端顺序即写回顺序。
#[derive(Debug, Clone, PartialEq)]
pub struct McpConfigData {
    pub enabled: bool,
    pub default_timeout_seconds: i64,
    pub servers: Vec<(String, McpServerData)>,
    pub policy: McpPolicyData,
}

/// 保留其他配置段，只更新完整的 MCP 配置并原子写回。
pub fn save_mcp_config(
    env: &ConfigEnvironment,
    config: &McpConfigData,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let mut data = load_config_data(env, config_path)?;
    data.insert(
        "mcp".to_string(),
        Value::Table(serialize_mcp_config(config)),
    );
    save_config_data(env, &data, config_path)
}

fn serialize_mcp_config(config: &McpConfigData) -> Table {
    let mut servers = Table::new();
    for (name, server) in &config.servers {
        let mut item = Table::new();
        item.insert("enabled".to_string(), Value::Boolean(server.enabled));
        item.insert(
            "transport".to_string(),
            Value::String(server.transport.clone()),
        );
        item.insert("command".to_string(), Value::String(server.command.clone()));
        item.insert(
            "args".to_string(),
            Value::Array(
                server
                    .args
                    .iter()
                    .map(|item| Value::String(item.clone()))
                    .collect(),
            ),
        );
        item.insert("url".to_string(), Value::String(server.url.clone()));
        item.insert("env".to_string(), Value::Table(server.env.clone()));
        item.insert("headers".to_string(), Value::Table(server.headers.clone()));
        item.insert(
            "timeout_seconds".to_string(),
            Value::Integer(server.timeout_seconds),
        );
        item.insert(
            "risk_level".to_string(),
            Value::String(server.risk_level.clone()),
        );
        servers.insert(name.clone(), Value::Table(item));
    }
    let mut policy = Table::new();
    policy.insert(
        "require_confirmation_for_write".to_string(),
        Value::Boolean(config.policy.require_confirmation_for_write),
    );
    policy.insert(
        "require_confirmation_for_command".to_string(),
        Value::Boolean(config.policy.require_confirmation_for_command),
    );
    policy.insert(
        "allow_external_network_tools".to_string(),
        Value::Boolean(config.policy.allow_external_network_tools),
    );
    policy.insert(
        "audit_log_enabled".to_string(),
        Value::Boolean(config.policy.audit_log_enabled),
    );
    let mut out = Table::new();
    out.insert("enabled".to_string(), Value::Boolean(config.enabled));
    out.insert(
        "default_timeout_seconds".to_string(),
        Value::Integer(config.default_timeout_seconds),
    );
    out.insert("servers".to_string(), Value::Table(servers));
    out.insert("policy".to_string(), Value::Table(policy));
    out
}

/// 读过名字的段：旧名里的 `enabled` 当作新段的开关继续生效。
///
/// 工作日志在 Python 版叫 `[knowledge]`，Rust 版改名 `[worklog]`；老配置里只有旧段，
/// 升级后不该让用户的显式「关掉」悄悄变回「开启」。
const LEGACY_SECTIONS: &[(&str, &str)] = &[("worklog", "knowledge")];

/// 读取 `<section>.enabled`，缺省时保持既有默认行为。
///
/// `subagents` 段已迁到独立文件：该段的开关只从子代理设置文件读取。
pub fn load_feature_enabled(
    env: &ConfigEnvironment,
    section_name: &str,
    default: bool,
    config_path: Option<&Path>,
    subagents_path: Option<&Path>,
) -> Result<bool, ConfigError> {
    let data = if section_name == "subagents" {
        let target = resolve_subagents_path(env, subagents_path)?;
        load_config_data(env, Some(&target))?
    } else {
        load_config_data(env, config_path)?
    };
    let section = get_section(&data, section_name)?;
    match section.get("enabled") {
        None => {
            // 新段没写开关：看看旧名里有没有（`[knowledge]` → `[worklog]`）。
            if let Some((_, legacy)) = LEGACY_SECTIONS
                .iter()
                .find(|(current, _)| *current == section_name)
            {
                let old = get_section(&data, legacy)?;
                if let Some(Value::Boolean(flag)) = old.get("enabled") {
                    return Ok(*flag);
                }
            }
            Ok(default)
        }
        Some(Value::Boolean(flag)) => Ok(*flag),
        Some(_) => Err(ConfigError::new(format!(
            "配置项 {section_name}.enabled 必须是布尔值。"
        ))),
    }
}

/// 持久化当前模型的上下文窗口，单位由调用方换算成 Token。
pub fn save_context_window_tokens(
    env: &ConfigEnvironment,
    tokens: i64,
    model_source: &str,
    catalog_key: &str,
    config_path: Option<&Path>,
    models_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    if tokens <= 0 {
        return Err(ConfigError::new("上下文长度必须是正整数 Token。"));
    }
    if model_source == "custom" {
        let key = catalog_key.trim();
        if key.is_empty() {
            return Err(ConfigError::new(
                "当前自定义模型缺少 catalog key，无法保存上下文长度。",
            ));
        }
        let store = load_model_store(env, models_path)?;
        let current = store
            .by_key(key)
            .ok_or_else(|| ConfigError::new(format!("models.toml 中不存在当前模型：{key}。")))?;
        let mut updated = current.clone();
        updated.context_window_tokens = tokens;
        updated.capabilities.context_window_tokens = tokens;
        let models = store
            .models
            .iter()
            .map(|item| {
                if item.key == key {
                    updated.clone()
                } else {
                    item.clone()
                }
            })
            .collect();
        let next = ModelStore {
            version: store.version,
            models,
            path: store.path.clone(),
        };
        return save_model_store(env, &next, models_path);
    }

    let mut data = load_config_data(env, config_path)?;
    let mut section = get_section(&data, "llm")?;
    if is_multi_model_section(&section) {
        let mut defaults = match section.get("defaults") {
            Some(Value::Table(table)) => table.clone(),
            _ => Table::new(),
        };
        defaults.insert("context_window_tokens".to_string(), Value::Integer(tokens));
        section.insert("defaults".to_string(), Value::Table(defaults));
    } else {
        section.insert("context_window_tokens".to_string(), Value::Integer(tokens));
    }
    data.insert("llm".to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

/// 按当前上下文窗口的百分比换算触发阈值并写回。
pub fn save_context_compaction_trigger_percent(
    env: &ConfigEnvironment,
    percent: i64,
    context_window_tokens: i64,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    if percent <= 0 {
        return Err(ConfigError::new("上下文压缩阈值百分比必须是正整数。"));
    }
    if context_window_tokens <= 0 {
        return Err(ConfigError::new("上下文长度必须是正整数 Token。"));
    }
    let tokens = std::cmp::max(1, context_window_tokens * percent / 100);
    let mut data = load_config_data(env, config_path)?;
    let mut section = get_section(&data, "context_compaction")?;
    section.insert("trigger_context_tokens".to_string(), Value::Integer(tokens));
    section.insert(
        "trigger_context_percent".to_string(),
        Value::Integer(percent),
    );
    data.insert("context_compaction".to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

/// 保留 `subagents` 其他配置，只更新面板允许的资源参数。
pub fn save_subagent_setting(
    env: &ConfigEnvironment,
    name: &str,
    value: &Value,
    subagents_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let normalized = validate_subagent_advanced_setting(name, value)?;
    let target = resolve_subagents_write_path(env, subagents_path)?;
    let mut data = load_config_data(env, Some(&target))?;
    let mut section = get_section(&data, "subagents")?;
    section.insert(name.to_string(), advanced_value(normalized));
    data.insert("subagents".to_string(), Value::Table(section));
    save_config_data(env, &data, Some(&target))
}

/// 保留 `subagents` 其他配置，只更新一个能力开关（布尔边界）。
pub fn save_subagent_switch(
    env: &ConfigEnvironment,
    name: &str,
    enabled: bool,
    subagents_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    validate_subagent_switch_setting(name, &Value::Boolean(enabled))?;
    let target = resolve_subagents_write_path(env, subagents_path)?;
    let mut data = load_config_data(env, Some(&target))?;
    let mut section = get_section(&data, "subagents")?;
    section.insert(name.to_string(), Value::Boolean(enabled));
    data.insert("subagents".to_string(), Value::Table(section));
    save_config_data(env, &data, Some(&target))
}

/// 保留 `subagents.models.<role>` 的窗口与其他字段，只更新该角色的模型覆盖。
///
/// 角色名按运行期口径归一化为小写；`model` 为 `None`、空串或 `inherit` 时移除
/// `model` 键恢复继承，角色表若因此变空则一并删掉。`computer-use` 走独立的
/// `[computer_use]` 配置，不接受这里的覆盖。
pub fn save_subagent_model_override(
    env: &ConfigEnvironment,
    role: &str,
    model: Option<&str>,
    subagents_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let normalized_role = role.trim().to_lowercase();
    if normalized_role.is_empty() {
        return Err(ConfigError::new("子代理角色名不能为空。"));
    }
    if normalized_role == "computer-use" {
        return Err(ConfigError::new(
            "computer-use 使用独立的 [computer_use] 模型配置，不能在 subagents.models 中设置。",
        ));
    }
    let selection = model
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("inherit"))
        .map(str::to_string);

    let target = resolve_subagents_write_path(env, subagents_path)?;
    let mut data = load_config_data(env, Some(&target))?;
    let mut section = get_section(&data, "subagents")?;
    let mut models = match section.remove("models") {
        None => Table::new(),
        Some(Value::Table(table)) => table,
        Some(Value::String(text)) if text.trim().is_empty() => Table::new(),
        Some(_) => return Err(ConfigError::new("配置项 subagents.models 必须是对象。")),
    };
    // 合并大小写/空白等价的已有角色表，避免写回后同一角色出现多条配置。
    let matching_keys: Vec<String> = models
        .keys()
        .filter(|key| key.trim().to_lowercase() == normalized_role)
        .cloned()
        .collect();
    let mut entry = Table::new();
    for key in matching_keys {
        match models.remove(&key) {
            Some(Value::Table(table)) => {
                for (field, value) in table {
                    entry.entry(field).or_insert(value);
                }
            }
            Some(_) => {
                return Err(ConfigError::new(format!(
                    "配置项 subagents.models.{key} 必须是对象。"
                )))
            }
            None => {}
        }
    }
    if let Some(selection) = selection {
        entry.insert("model".to_string(), Value::String(selection));
        models.insert(normalized_role, Value::Table(entry));
    } else {
        entry.remove("model");
        if !entry.is_empty() {
            models.insert(normalized_role, Value::Table(entry));
        }
    }
    if models.is_empty() {
        section.remove("models");
    } else {
        section.insert("models".to_string(), Value::Table(models));
    }
    data.insert("subagents".to_string(), Value::Table(section));
    save_config_data(env, &data, Some(&target))
}

fn advanced_value(value: AdvancedValue) -> Value {
    match value {
        AdvancedValue::Int(number) => Value::Integer(number),
        AdvancedValue::Number(number) => Value::Float(number),
    }
}

/// 保留功能段其余字段，只更新 `enabled` 并原子写回。
pub fn save_feature_enabled(
    env: &ConfigEnvironment,
    section_name: &str,
    enabled: bool,
    config_path: Option<&Path>,
    subagents_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    if section_name == "subagents" {
        let target = resolve_subagents_write_path(env, subagents_path)?;
        let mut data = load_config_data(env, Some(&target))?;
        let mut section = get_section(&data, "subagents")?;
        section.insert("enabled".to_string(), Value::Boolean(enabled));
        data.insert("subagents".to_string(), Value::Table(section));
        return save_config_data(env, &data, Some(&target));
    }
    let mut data = load_config_data(env, config_path)?;
    let mut section = get_section(&data, section_name)?;
    section.insert("enabled".to_string(), Value::Boolean(enabled));
    data.insert(section_name.to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

/// 读取 `ui.show_thinking`，缺省时默认开启。
pub fn load_show_thinking(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
) -> Result<bool, ConfigError> {
    let data = load_config_data(env, config_path)?;
    let section = get_section(&data, "ui")?;
    match section.get("show_thinking") {
        None => Ok(true),
        Some(Value::Boolean(flag)) => Ok(*flag),
        Some(_) => Err(ConfigError::new("配置项 ui.show_thinking 必须是布尔值。")),
    }
}

/// 读取 `ui.thinking_collapsed`，缺省时默认折叠。
pub fn load_thinking_collapsed(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
) -> Result<bool, ConfigError> {
    let data = load_config_data(env, config_path)?;
    let section = get_section(&data, "ui")?;
    match section.get("thinking_collapsed") {
        None => Ok(true),
        Some(Value::Boolean(flag)) => Ok(*flag),
        Some(_) => Err(ConfigError::new(
            "配置项 ui.thinking_collapsed 必须是布尔值。",
        )),
    }
}

/// 保留 `ui` 段其余字段，只更新 `thinking_collapsed` 并原子写回。
pub fn save_thinking_collapsed(
    env: &ConfigEnvironment,
    collapsed: bool,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let mut data = load_config_data(env, config_path)?;
    let mut section = get_section(&data, "ui")?;
    section.insert(
        "thinking_collapsed".to_string(),
        Value::Boolean(collapsed),
    );
    data.insert("ui".to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

/// 保留 `ui` 段其余字段，只更新 `show_thinking` 并原子写回。
pub fn save_show_thinking(
    env: &ConfigEnvironment,
    enabled: bool,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let mut data = load_config_data(env, config_path)?;
    let mut section = get_section(&data, "ui")?;
    section.insert("show_thinking".to_string(), Value::Boolean(enabled));
    data.insert("ui".to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

/// 设置面板的只读快照：整份 `config.toml`（`subagents` 段从独立文件补齐）。
///
/// 返回的是段表本身，界面按段逐个展开成「键 → 值」行；调用方负责把凭据类叶子脱敏。
/// `subagents` 在 Rust 侧已迁到独立文件，这里按面板语义合并回来，免得设置页少一段。
pub fn load_settings_snapshot(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
) -> Result<Table, ConfigError> {
    let mut data = load_config_data(env, config_path)?;
    let subagents_path = resolve_subagents_path(env, None)?;
    if subagents_path.exists() {
        let subagents = load_config_data(env, Some(&subagents_path))?;
        if let Some(Value::Table(section)) = subagents.get("subagents") {
            data.insert("subagents".to_string(), Value::Table(section.clone()));
        }
    }
    Ok(data)
}

/// 按「段 + 点分键」写回一个叶子值（设置面板的通用写入）。
///
/// 三条边界：
/// - `subagents` 段落在独立文件里，写回目标随之切换，否则会写出一个各段读不到的影子配置；
/// - 只允许写叶子。目标已有值时必须同族（整数可写进浮点叶子，反之拒绝），避免把
///   `tools` 这种表写成字符串后整段失效；
/// - 目标不存在时允许新增，但父级必须已经是表。
pub fn save_setting_leaf(
    env: &ConfigEnvironment,
    section: &str,
    key: &str,
    value: Value,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let section = section.trim();
    let key = key.trim();
    if section.is_empty() || key.is_empty() {
        return Err(ConfigError::new("配置段与键名都不能为空。"));
    }
    if key.split('.').any(|part| part.trim().is_empty()) {
        return Err(ConfigError::new(format!("配置键不合法：{key}。")));
    }
    // `[subagents]` 走独立文件，与 `save_subagent_switch` 同一条写回路径。
    let (mut data, target) = if section == "subagents" {
        let path = resolve_subagents_write_path(env, None)?;
        (load_config_data(env, Some(&path))?, Some(path))
    } else {
        (load_config_data(env, config_path)?, None)
    };
    let mut table = get_section(&data, section)?;
    insert_leaf(&mut table, key, value)?;
    data.insert(section.to_string(), Value::Table(table));
    match target {
        Some(path) => save_config_data(env, &data, Some(&path)),
        None => save_config_data(env, &data, config_path),
    }
}

/// 沿点分路径把值写进表；类型必须与现值同族。
fn insert_leaf(table: &mut Table, key: &str, value: Value) -> Result<(), ConfigError> {
    let (head, rest) = match key.split_once('.') {
        Some((head, rest)) => (head, Some(rest)),
        None => (key, None),
    };
    match rest {
        Some(rest) => {
            let mut child = match table.get(head) {
                None => Table::new(),
                Some(Value::Table(child)) => child.clone(),
                Some(_) => {
                    return Err(ConfigError::new(format!(
                        "配置项 {head} 是叶子值，不能再往下写 {key}。"
                    )))
                }
            };
            insert_leaf(&mut child, rest, value)?;
            table.insert(head.to_string(), Value::Table(child));
            Ok(())
        }
        None => {
            if let Some(existing) = table.get(head) {
                if !same_family(existing, &value) {
                    return Err(ConfigError::new(format!(
                        "配置项 {key} 的类型是 {}，不能写成 {}。",
                        type_name(existing),
                        type_name(&value)
                    )));
                }
            }
            table.insert(head.to_string(), value);
            Ok(())
        }
    }
}

fn same_family(existing: &Value, next: &Value) -> bool {
    matches!(
        (existing, next),
        (Value::Boolean(_), Value::Boolean(_))
            | (Value::String(_), Value::String(_))
            | (Value::Integer(_), Value::Integer(_))
            | (Value::Integer(_), Value::Float(_))
            | (Value::Float(_), Value::Float(_))
            | (Value::Array(_), Value::Array(_))
            | (Value::Table(_), Value::Table(_))
            | (Value::Datetime(_), Value::Datetime(_))
    )
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::String(_) => "字符串",
        Value::Integer(_) => "整数",
        Value::Float(_) => "浮点数",
        Value::Boolean(_) => "布尔",
        Value::Datetime(_) => "时间",
        Value::Array(_) => "数组",
        Value::Table(_) => "表",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::runtime::ConfigEnvironment;

    fn environment(tag: &str) -> ConfigEnvironment {
        let root = std::env::temp_dir().join(format!("oc-settings-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(crate::core::runtime::USER_CONFIG_DIRNAME))
            .expect("建立临时配置目录");
        ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32")
    }

    fn seed(env: &ConfigEnvironment, text: &str) {
        let path = env
            .home()
            .join(crate::core::runtime::USER_CONFIG_DIRNAME)
            .join("config.toml");
        std::fs::write(path, text).expect("写 config.toml");
    }

    /// 旧段名 `[knowledge]` 里的开关要继续管用：改名不该把「关掉」变成「开启」。
    #[test]
    fn legacy_knowledge_section_still_drives_worklog() {
        let env = environment("legacy-worklog");
        seed(&env, "[knowledge]\nenabled = false\n");
        let off = load_feature_enabled(&env, "worklog", true, None, None).expect("读旧段");
        assert!(!off, "旧段明确关掉时不该回落到默认开启");
        // 写回新段之后以新段为准。
        save_feature_enabled(&env, "worklog", true, None, None).expect("写新段");
        let on = load_feature_enabled(&env, "worklog", false, None, None).expect("读新段");
        assert!(on);
    }

    /// 两段都没写的时候仍然吃默认值，别把缺省行为也一起改了。
    #[test]
    fn legacy_lookup_falls_back_to_the_default() {
        let env = environment("legacy-default");
        seed(&env, "[worklog]\nenabled = true\n");
        assert!(load_feature_enabled(&env, "worklog", false, None, None).expect("读新段"));
        seed(&env, "");
        assert!(load_feature_enabled(&env, "worklog", true, None, None).expect("空配置走默认"));
    }
    /// 写一个叶子不能带动同段的兄弟键：设置面板一次只改一格。
    #[test]
    fn writing_one_leaf_keeps_its_siblings() {
        let env = environment("leaf");
        seed(
            &env,
            "[sandbox]\nenabled = false\nmode = \"off\"\n\n[sandbox.net]\npolicy = \"ask\"\n",
        );
        save_setting_leaf(
            &env,
            "sandbox",
            "net.policy",
            Value::String("allowlist".to_string()),
            None,
        )
        .expect("写网络策略");
        let snapshot = load_settings_snapshot(&env, None).expect("读回快照");
        let sandbox = snapshot
            .get("sandbox")
            .and_then(|value| match value {
                Value::Table(table) => Some(table.clone()),
                _ => None,
            })
            .expect("sandbox 段");
        assert_eq!(sandbox.get("enabled"), Some(&Value::Boolean(false)));
        let policy = match sandbox.get("net") {
            Some(Value::Table(net)) => net.get("policy").cloned(),
            _ => None,
        };
        assert_eq!(policy, Some(Value::String("allowlist".to_string())));
        let _ = std::fs::remove_dir_all(env.home());
    }

    /// 类型漂移必须被拒：把布尔写成字符串会让整段读不出来。
    #[test]
    fn type_drift_is_rejected() {
        let env = environment("drift");
        seed(&env, "[sandbox]\nenabled = true\n");
        let failed = save_setting_leaf(
            &env,
            "sandbox",
            "enabled",
            Value::String("yes".to_string()),
            None,
        );
        assert!(failed.is_err(), "布尔叶子不能写成字符串");
        let _ = std::fs::remove_dir_all(env.home());
    }

    /// 新键允许落盘：默认配置里没有的键（用户自己加的）也要能改。
    #[test]
    fn new_leaf_is_created() {
        let env = environment("new-leaf");
        seed(&env, "[worklog]\nenabled = true\n");
        save_setting_leaf(&env, "worklog", "flush_seconds", Value::Integer(30), None)
            .expect("新增键");
        let snapshot = load_settings_snapshot(&env, None).expect("读回快照");
        let worklog = match snapshot.get("worklog") {
            Some(Value::Table(table)) => table.clone(),
            _ => panic!("应有 worklog 段"),
        };
        assert_eq!(worklog.get("flush_seconds"), Some(&Value::Integer(30)));
        assert_eq!(worklog.get("enabled"), Some(&Value::Boolean(true)));
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn subagent_model_override_preserves_window_and_other_fields() {
        let env = environment("subagent-model");
        let path = env
            .home()
            .join(crate::core::runtime::USER_CONFIG_DIRNAME)
            .join("subagents.toml");
        std::fs::write(
            &path,
            r#"version = 1

[subagents]
enabled = false
model_request_concurrency = 3

[subagents.models.explore]
context_window_tokens = 128000
extra = "keep"

[subagents.models.my-helper]
model = "old-model"
context_window_tokens = 64000
"#,
        )
        .expect("写 subagents.toml");

        let written =
            save_subagent_model_override(&env, " Explore ", Some("gpt-5.2"), None).expect("保存模型");
        assert_eq!(written, path);
        let loaded = crate::features::subagents::load_subagent_config(&env, None).expect("读回配置");
        assert!(!loaded.enabled, "只改模型，总开关保持关闭");
        assert_eq!(loaded.model_request_concurrency, 3);
        assert_eq!(
            loaded.model_overrides.get("explore").map(String::as_str),
            Some("gpt-5.2")
        );
        assert_eq!(loaded.context_window_overrides.get("explore"), Some(&128_000));
        assert_eq!(
            loaded.model_overrides.get("my-helper").map(String::as_str),
            Some("old-model")
        );
        let text = std::fs::read_to_string(&path).expect("读回文本");
        assert!(text.contains("context_window_tokens = 128000"));
        assert!(text.contains("extra = \"keep\""));

        save_subagent_model_override(&env, "my-helper", None, None).expect("恢复继承");
        let loaded = crate::features::subagents::load_subagent_config(&env, None).expect("读回配置");
        assert!(!loaded.model_overrides.contains_key("my-helper"));
        assert_eq!(
            loaded.context_window_overrides.get("my-helper"),
            Some(&64_000),
            "恢复继承仍保留窗口字段"
        );

        save_subagent_model_override(&env, "explore", Some("inherit"), None).expect("inherit 同义清空");
        let loaded = crate::features::subagents::load_subagent_config(&env, None).expect("读回配置");
        assert!(!loaded.model_overrides.contains_key("explore"));
        assert_eq!(loaded.context_window_overrides.get("explore"), Some(&128_000));
        let text = std::fs::read_to_string(&path).expect("读回文本");
        assert!(text.contains("extra = \"keep\""));

        let rejected = save_subagent_model_override(&env, " computer-use ", Some("gpt-5.2"), None);
        assert!(rejected.is_err(), "computer-use 走独立配置，不能写入 subagents.models");
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn subagent_model_override_merges_case_variants_and_removes_empty_role() {
        let env = environment("subagent-model-case");
        let path = env
            .home()
            .join(crate::core::runtime::USER_CONFIG_DIRNAME)
            .join("subagents.toml");
        std::fs::write(
            &path,
            r#"[subagents.models.Explore]
model = "old"
context_window_tokens = 32000

[subagents.models."  Explore  "]
model = "old2"

[subagents.models.plan]
model = "old3"
"#,
        )
        .expect("写 subagents.toml");
        save_subagent_model_override(&env, "explore", Some("gpt-5.2"), None).expect("保存模型");
        let loaded = crate::features::subagents::load_subagent_config(&env, None).expect("读回配置");
        assert_eq!(
            loaded.model_overrides.get("explore").map(String::as_str),
            Some("gpt-5.2")
        );
        assert_eq!(loaded.context_window_overrides.get("explore"), Some(&32_000));
        let text = std::fs::read_to_string(&path).expect("读回文本");
        assert!(!text.contains("models.Explore"), "归一化后只留一条角色配置：{text}");
        assert!(!text.contains("Explore"), "重复大小写变体应被合并：{text}");

        save_subagent_model_override(&env, "explore", None, None).expect("恢复继承");
        save_subagent_model_override(&env, "plan", None, None).expect("清空只有模型的角色");
        let data = load_config_data(&env, Some(&path)).unwrap();
        let models = data["subagents"]["models"].as_table().unwrap();
        assert!(!models.contains_key("plan"));
        let loaded = crate::features::subagents::load_subagent_config(&env, None).expect("读回配置");
        assert!(loaded.model_overrides.is_empty());
        assert_eq!(loaded.context_window_overrides.get("explore"), Some(&32_000));
        let _ = std::fs::remove_dir_all(env.home());
    }
}
