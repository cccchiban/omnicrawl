//! 设置页「配置」部分的数据模型：段 → 键 → 值。
//!
//! 这一块对映 TUI 24 页设置里所有的纯配置页（模型参数、审批、工具、沙盒、记忆、
//! 工作日志、TTS、脱敏、持续运转、隔离工作区……）。后端只把 `config.toml` 如实铺开
//! 并脱敏，键的中文名与哪些键该给按钮由这里决定，界面只管画。

use serde_json::Value;

/// 配置页里的一行。
pub struct ConfigRow {
    /// 点分键，相对所在段（`net.policy` 这种）。
    pub key: String,
    /// `bool` / `int` / `float` / `string` / `array` / `table` / `datetime`。
    pub kind: String,
    /// 展示值：凭据已脱敏成 `******`。
    pub value: String,
    /// 凭据类：改动前要用户自己填新值。
    pub secret: bool,
}

/// 一个配置段。
pub struct ConfigSection {
    pub key: String,
    pub rows: Vec<ConfigRow>,
}

/// 配置段的顺序与中文名；顺序就是界面上的顺序。
///
/// 与 `omnicrawl-api` 的 `SETTINGS_SECTION_ORDER` 对齐，但这里多给一层中文名：
/// 后端不认识「沙盒」这种文案，界面不该为了加一句话去改协议。
pub const SECTIONS: &[(&str, &str)] = &[
    ("llm", "模型参数"),
    ("approval", "审批"),
    ("tools", "工具开关"),
    ("sandbox", "沙盒"),
    ("background", "后台活跃"),
    ("context_compaction", "上下文压缩"),
    ("suggestion", "skills 管理"),
    ("advisor", "顾问"),
    ("tool_output_compression", "工具输出压缩"),
    ("web_search", "联网搜索"),
    ("fetcher", "抓取引擎"),
    ("vision", "视觉"),
    ("image_gen", "图像生成"),
    ("computer_use", "桌面操作"),
    ("tts", "TTS 语音"),
    ("tts_cloud", "云端 TTS"),
    ("run_guard", "持续运转"),
    ("agent_workspace", "隔离工作区"),
    ("desensitization", "消息脱敏"),
    ("memory", "记忆"),
    ("worklog", "工作日志"),
    ("subagents", "子任务"),
    ("session_release", "会话释放"),
    ("mcp", "MCP"),
    ("ui", "界面"),
];

/// 段的中文名；表里没有的段直接显示键名。
pub fn section_label(key: &str) -> String {
    SECTIONS
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, label)| (*label).to_string())
        .unwrap_or_else(|| key.to_string())
}

/// 后端快照 → 段列表。
pub fn sections_from_json(snapshot: &Value) -> Vec<ConfigSection> {
    let Some(items) = snapshot.get("sections").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let key = item.get("key").and_then(Value::as_str)?.to_string();
            let rows = item
                .get("rows")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| {
                            let name = row.get("key").and_then(Value::as_str)?;
                            Some(ConfigRow {
                                key: name.to_string(),
                                kind: row
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or("string")
                                    .to_string(),
                                value: render_value(row.get("value")),
                                secret: row
                                    .get("secret")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(ConfigSection { key, rows })
        })
        .collect()
}

/// 值 → 一行字：数组用「、」连，布尔写开/关，其余照原样。
fn render_value(value: Option<&Value>) -> String {
    match value {
        Some(Value::Bool(true)) => "开".to_string(),
        Some(Value::Bool(false)) => "关".to_string(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<&str>>()
            .join("、"),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// 某个段的行（找不到时给空表，界面显示「这一段还没有配置」）。
pub fn section<'a>(sections: &'a [ConfigSection], key: &str) -> Option<&'a ConfigSection> {
    sections.iter().find(|section| section.key == key)
}
