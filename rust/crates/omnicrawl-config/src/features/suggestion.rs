//! 提问建议配置（`config.toml` 的 `[suggestion]` 段）。
//!
//! 用户发来新提问时，先让建议模型挑出贴合本次提问的几个 Skill，拼在 user 尾部当提示。
//! 默认关闭：建议只是提示，不该默认改变发出去的文本。
//!
//! 建议模型有三种选择：
//! * `main`（缺省）：沿用内置链路——主模型识别技能词 + 本地 BM25 检索；
//! * `model`：指定模型管理里的某个渠道作为建议模型；
//! * `decision_model`：指定决策模型页里的某个渠道作为建议模型。
//!
//! 旧配置只写了 `skills`，新字段缺失时按 `main` 读取，保持升级前的行为不变。

use std::path::Path;

use crate::core::runtime::{get_section, load_config_data, save_config_data, ConfigEnvironment};
use crate::error::ConfigError;
use crate::models::channels::{load_channel_configuration, ChannelConfig};
use crate::toml::{Table, Value};

/// 配置段名。
pub const SUGGESTION_SECTION: &str = "suggestion";

/// 「新提问自动建议 Skill」的配置键。
pub const SUGGESTION_KEY_SKILLS: &str = "skills";

/// 建议模型类型键（`main` / `model` / `decision_model`）。
pub const SUGGESTION_KEY_MODEL_KIND: &str = "model_kind";

/// 建议模型 key（`model_kind != main` 时生效）。
pub const SUGGESTION_KEY_MODEL_KEY: &str = "model_key";

/// 该开关在界面上的文案。
pub const SUGGESTION_SKILLS_LABEL: &str = "建议 Skill";

/// 建议模型行的界面文案。
pub const SUGGESTION_MODEL_LABEL: &str = "建议模型";

/// 建议模型类型：跟随主模型（内置关键词链路）。
pub const SUGGESTION_MODEL_KIND_MAIN: &str = "main";
/// 建议模型类型：指定模型管理里的模型渠道。
pub const SUGGESTION_MODEL_KIND_MODEL: &str = "model";
/// 建议模型类型：指定决策模型渠道。
pub const SUGGESTION_MODEL_KIND_DECISION: &str = "decision_model";

/// 界面里「跟随主模型」选项的显示文案。
pub const SUGGESTION_MODEL_MAIN_LABEL: &str = "跟随主模型";

/// 该键在旧位置（`decision_models.toml [features]`）里的名字。
const LEGACY_KEY_SKILLS: &str = "skill_suggestion";

/// 建议模型的解析结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SuggestionModelSelection {
    /// 跟随主模型，沿用内置关键词识别 + 本地 BM25 链路。
    #[default]
    Main,
    /// 指定模型管理中的某个渠道（key 为渠道 key）。
    Model(String),
    /// 指定决策模型中的某个渠道（key 为决策渠道 key）。
    DecisionModel(String),
}

impl SuggestionModelSelection {
    /// 配置里的 `model_kind` 值。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Main => SUGGESTION_MODEL_KIND_MAIN,
            Self::Model(_) => SUGGESTION_MODEL_KIND_MODEL,
            Self::DecisionModel(_) => SUGGESTION_MODEL_KIND_DECISION,
        }
    }

    /// 配置里的 `model_key` 值（Main 时为空串）。
    pub fn key(&self) -> &str {
        match self {
            Self::Main => "",
            Self::Model(key) | Self::DecisionModel(key) => key,
        }
    }
}

/// 提问建议配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestionConfig {
    pub skills: bool,
    /// `main` / `model` / `decision_model`。
    pub model_kind: String,
    /// 模型渠道 key 或决策渠道 key；Main 时为空。
    pub model_key: String,
}

impl Default for SuggestionConfig {
    fn default() -> Self {
        Self {
            skills: false,
            model_kind: SUGGESTION_MODEL_KIND_MAIN.to_string(),
            model_key: String::new(),
        }
    }
}

impl SuggestionConfig {
    /// 是否有建议需要算（唯一的开关关着时无事可做）。
    pub fn enabled(&self) -> bool {
        self.skills
    }

    /// 解析当前选择；未知类型或缺少 key 的残缺配置按「跟随主模型」处理（兼容旧配置）。
    pub fn selection(&self) -> SuggestionModelSelection {
        let kind = self.model_kind.trim().to_ascii_lowercase();
        let key = self.model_key.trim();
        match kind.as_str() {
            SUGGESTION_MODEL_KIND_MODEL | "model_channel" if !key.is_empty() => {
                SuggestionModelSelection::Model(key.to_string())
            }
            SUGGESTION_MODEL_KIND_DECISION
            | "decision"
            | "decision-model"
            | "decision_model_channel"
                if !key.is_empty() =>
            {
                SuggestionModelSelection::DecisionModel(key.to_string())
            }
            _ => SuggestionModelSelection::Main,
        }
    }

    /// 按解析结果设置模型选择字段。
    pub fn set_selection(&mut self, selection: &SuggestionModelSelection) {
        self.model_kind = selection.kind().to_string();
        self.model_key = selection.key().to_string();
    }

    /// 校验类型与 key 的基本形状（不查磁盘上是否存在对应渠道）。
    pub fn validate_syntax(&self) -> Result<(), ConfigError> {
        let kind = self.model_kind.trim().to_ascii_lowercase();
        match kind.as_str() {
            "" | SUGGESTION_MODEL_KIND_MAIN => Ok(()),
            SUGGESTION_MODEL_KIND_MODEL
            | "model_channel"
            | SUGGESTION_MODEL_KIND_DECISION
            | "decision"
            | "decision-model"
            | "decision_model_channel" => {
                if self.model_key.trim().is_empty() {
                    Err(ConfigError::new("建议模型缺少 model_key。"))
                } else {
                    Ok(())
                }
            }
            other => Err(ConfigError::new(format!(
                "未知的建议模型类型：{other}（可选 main / model / decision_model）。"
            ))),
        }
    }

    /// 按给定的模型渠道与决策渠道校验所选 key 有效且处于启用状态。
    pub fn validate_selection(
        &self,
        model_channels: &[ChannelConfig],
        decision_channels: &[crate::features::decision_model::DecisionChannelConfig],
    ) -> Result<(), ConfigError> {
        self.validate_syntax()?;
        match self.selection() {
            SuggestionModelSelection::Main => Ok(()),
            SuggestionModelSelection::Model(key) => {
                let found = model_channels
                    .iter()
                    .any(|channel| channel.key == key && channel.enabled);
                if found {
                    Ok(())
                } else {
                    Err(ConfigError::new(format!("建议模型 {key} 不存在或未启用。")))
                }
            }
            SuggestionModelSelection::DecisionModel(key) => {
                let found = decision_channels
                    .iter()
                    .any(|channel| channel.key == key && channel.enabled);
                if found {
                    Ok(())
                } else {
                    Err(ConfigError::new(format!(
                        "建议决策模型 {key} 不存在或未启用。"
                    )))
                }
            }
        }
    }
}

/// 读取 `[suggestion]` 段；缺段、缺键时回落到默认值（关闭、跟随主模型）。
///
/// 旧配置把这个开关写在 `decision_models.toml` 的 `[features]` 下，键名不同（`skill_suggestion`）。
/// 本段缺键时沿用旧段的取值，避免升级后用户已开启的建议被静默改成关闭。
pub fn load_suggestion_config(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
) -> SuggestionConfig {
    let section = match load_config_data(env, config_path) {
        Ok(data) => get_section(&data, SUGGESTION_SECTION).unwrap_or_default(),
        Err(_) => Table::new(),
    };
    let skills = match section.get(SUGGESTION_KEY_SKILLS) {
        Some(value) => truthy(value),
        None => legacy_switch(env).unwrap_or(false),
    };
    let model_kind = section
        .get(SUGGESTION_KEY_MODEL_KIND)
        .map(python_text)
        .unwrap_or_default();
    let model_key = section
        .get(SUGGESTION_KEY_MODEL_KEY)
        .map(python_text)
        .unwrap_or_default();
    SuggestionConfig {
        skills,
        model_kind: if model_kind.trim().is_empty() {
            SUGGESTION_MODEL_KIND_MAIN.to_string()
        } else {
            model_kind.trim().to_string()
        },
        model_key: model_key.trim().to_string(),
    }
}

/// 旧位置（`decision_models.toml [features]`）里该开关的取值。
///
/// 旧文件不存在或没有这个键时返回 `None`，与默认行为（关闭）一致。
fn legacy_switch(env: &ConfigEnvironment) -> Option<bool> {
    use crate::core::runtime::resolve_decision_models_path;
    use crate::features::decision_model::DECISION_FEATURES_SECTION;
    let path = resolve_decision_models_path(env, None).ok()?;
    let data = load_config_data(env, Some(&path)).ok()?;
    let section = get_section(&data, DECISION_FEATURES_SECTION).ok()?;
    section.get(LEGACY_KEY_SKILLS).map(truthy)
}

/// 把配置写回 `config.toml`（保留其他段与 `[suggestion]` 里不认识的键）。
pub fn save_suggestion_config(
    env: &ConfigEnvironment,
    config: &SuggestionConfig,
    config_path: Option<&Path>,
) -> Result<std::path::PathBuf, ConfigError> {
    config.validate_syntax()?;
    let mut data = load_config_data(env, config_path)?;
    let mut section = match data.get(SUGGESTION_SECTION) {
        Some(Value::Table(table)) => table.clone(),
        _ => Table::new(),
    };
    let selection = config.selection();
    section.insert(
        SUGGESTION_KEY_SKILLS.to_string(),
        Value::Boolean(config.skills),
    );
    section.insert(
        SUGGESTION_KEY_MODEL_KIND.to_string(),
        Value::String(selection.kind().to_string()),
    );
    section.insert(
        SUGGESTION_KEY_MODEL_KEY.to_string(),
        Value::String(selection.key().to_string()),
    );
    data.insert(SUGGESTION_SECTION.to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

/// 写回开关（保留已选的建议模型）。
pub fn save_suggestion_switch(
    env: &ConfigEnvironment,
    enabled: bool,
    config_path: Option<&Path>,
) -> Result<std::path::PathBuf, ConfigError> {
    let mut config = load_suggestion_config(env, config_path);
    config.skills = enabled;
    save_suggestion_config(env, &config, config_path)
}

/// 按环境里的真实渠道校验并写回建议模型选择（界面保存入口）。
pub fn save_suggestion_selection(
    env: &ConfigEnvironment,
    selection: &SuggestionModelSelection,
    config_path: Option<&Path>,
) -> Result<std::path::PathBuf, ConfigError> {
    let mut config = load_suggestion_config(env, config_path);
    config.set_selection(selection);
    validate_suggestion_selection_against_env(env, &config, config_path)?;
    save_suggestion_config(env, &config, config_path)
}

/// 读环境里的渠道配置，校验当前建议模型选择可用。
pub fn validate_suggestion_selection_against_env(
    env: &ConfigEnvironment,
    config: &SuggestionConfig,
    config_path: Option<&Path>,
) -> Result<(), ConfigError> {
    config.validate_syntax()?;
    match config.selection() {
        SuggestionModelSelection::Main => Ok(()),
        SuggestionModelSelection::Model(_) => {
            let channels = load_channel_configuration(env, config_path, None)?.channels;
            config.validate_selection(&channels, &[])
        }
        SuggestionModelSelection::DecisionModel(_) => {
            let decision =
                crate::features::decision_model::load_decision_model_configuration(env, None)?;
            config.validate_selection(&[], &decision.channels)
        }
    }
}

fn python_text(value: &Value) -> String {
    crate::value::python_str(Some(value))
}

/// Python `bool(...)` 的取值口径（与决策开关一致）。
fn truthy(value: &Value) -> bool {
    crate::value::truthy(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_env(name: &str) -> (std::path::PathBuf, ConfigEnvironment) {
        let home = std::env::temp_dir().join(format!(
            "omnicrawl-suggestion-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).expect("建临时目录");
        let env = ConfigEnvironment::new(&home, "windows");
        (home, env)
    }

    #[test]
    fn defaults_to_disabled_and_main_model() {
        let (root, env) = temp_env("defaults");
        let config = load_suggestion_config(&env, Some(&root.join("config.toml")));
        assert!(!config.enabled());
        assert_eq!(config.selection(), SuggestionModelSelection::Main);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_switch_survives_a_round_trip() {
        let (root, env) = temp_env("roundtrip");
        let path = root.join("config.toml");
        save_suggestion_config(
            &env,
            &SuggestionConfig {
                skills: true,
                ..SuggestionConfig::default()
            },
            Some(&path),
        )
        .expect("写盘");

        let reloaded = load_suggestion_config(&env, Some(&path));
        assert!(reloaded.skills, "Skill 建议应保持开启");
        assert_eq!(reloaded.selection(), SuggestionModelSelection::Main);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn model_and_decision_selections_survive_round_trip_and_switch_toggle() {
        let (root, env) = temp_env("selection");
        let path = root.join("config.toml");
        let mut config = SuggestionConfig {
            skills: true,
            ..SuggestionConfig::default()
        };
        config.set_selection(&SuggestionModelSelection::Model("gpt-main".to_string()));
        save_suggestion_config(&env, &config, Some(&path)).expect("写模型选择");
        let reloaded = load_suggestion_config(&env, Some(&path));
        assert_eq!(
            reloaded.selection(),
            SuggestionModelSelection::Model("gpt-main".to_string())
        );

        // 切开关不能把已选模型清掉。
        save_suggestion_switch(&env, true, Some(&path)).expect("写开关");
        let after_switch = load_suggestion_config(&env, Some(&path));
        assert_eq!(
            after_switch.selection(),
            SuggestionModelSelection::Model("gpt-main".to_string())
        );

        let mut decision = after_switch;
        decision.set_selection(&SuggestionModelSelection::DecisionModel(
            "local-jev".to_string(),
        ));
        save_suggestion_config(&env, &decision, Some(&path)).expect("写决策模型选择");
        let reloaded = load_suggestion_config(&env, Some(&path));
        assert_eq!(
            reloaded.selection(),
            SuggestionModelSelection::DecisionModel("local-jev".to_string())
        );
        assert!(reloaded.skills, "改模型选择不丢开关");
        let _ = fs::remove_dir_all(&root);
    }

    /// 旧配置写在 decision_models 的 `[features]` 下：升级后不该被静默关掉。
    #[test]
    fn the_legacy_decision_switch_is_carried_over() {
        let (root, env) = temp_env("legacy");
        // 直接按旧版形状写盘：旧键已从决策开关表移除，只能用原始 TOML 造这条迁移用例。
        let legacy_path =
            crate::core::runtime::resolve_decision_models_path(&env, None).expect("旧文件路径");
        if let Some(parent) = legacy_path.parent() {
            fs::create_dir_all(parent).expect("建配置目录");
        }
        fs::write(&legacy_path, "[features]\nskill_suggestion = true\n").expect("写旧开关");

        let config = load_suggestion_config(&env, None);
        assert!(config.skills, "旧位置的开启状态应沿用到新段");
        assert_eq!(config.selection(), SuggestionModelSelection::Main);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn selection_validation_rejects_unknown_or_invalid_targets() {
        let channel = ChannelConfig {
            key: "gpt-main".to_string(),
            name: "主渠道".to_string(),
            profile_id: "main".to_string(),
            provider: "openai".to_string(),
            protocol: "openai_chat_completions".to_string(),
            base_url: "https://example.invalid/v1".to_string(),
            api_key: "k".to_string(),
            model_id: "gpt-5".to_string(),
            enabled: true,
            user_agent: String::new(),
        };
        let mut decision = crate::features::decision_model::DecisionChannelConfig::default();
        decision.key = "local-jev".to_string();
        decision.enabled = true;

        let mut config = SuggestionConfig::default();
        config.set_selection(&SuggestionModelSelection::Model("gpt-main".to_string()));
        assert!(config
            .validate_selection(std::slice::from_ref(&channel), &[decision.clone()])
            .is_ok());

        config.set_selection(&SuggestionModelSelection::Model("missing".to_string()));
        assert!(config
            .validate_selection(std::slice::from_ref(&channel), &[decision.clone()])
            .is_err());

        config.set_selection(&SuggestionModelSelection::DecisionModel(
            "local-jev".to_string(),
        ));
        assert!(config
            .validate_selection(std::slice::from_ref(&channel), &[decision.clone()])
            .is_ok());

        config.model_kind = "bogus".to_string();
        assert!(config.validate_syntax().is_err());

        config.model_kind = SUGGESTION_MODEL_KIND_MODEL.to_string();
        config.model_key = String::new();
        assert!(config.validate_syntax().is_err());
    }

    #[test]
    fn saving_preserves_unknown_keys_in_the_suggestion_section() {
        let (root, env) = temp_env("preserve");
        let path = root.join("config.toml");
        fs::write(
            &path,
            "[suggestion]\nskills = false\nfuture_key = \"keep\"\n",
        )
        .expect("写初始配置");
        save_suggestion_switch(&env, true, Some(&path)).expect("保存开关");
        let text = fs::read_to_string(&path).expect("读回配置");
        assert!(text.contains("future_key"), "{text}");
        assert!(text.contains("keep"), "{text}");
        let _ = fs::remove_dir_all(&root);
    }
}
