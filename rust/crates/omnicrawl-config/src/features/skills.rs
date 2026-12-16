//! Skill 额外路径与常驻选择配置（`[skills]` 段）。
//!
//! `extra_paths` 里的目录或 `.md` 文件与内置作用域一起参与发现，优先级最高
//! （在个人级与项目级之后扫描，同名时不覆盖前面已加载的）。
//!
//! 常驻项是**列表**：`resident_skills = ["a", "b"]`，按配置顺序注入，去重后生效。
//! 旧版的单值键 `resident_skill = "a"` 仍然读得懂（字符串或数组都接受），
//! 但写回一律落到 `resident_skills`，并把旧键删掉——两个键同时存在时只认新键。

use std::path::Path;

use crate::core::runtime::{get_section, load_config_data, save_config_data, ConfigEnvironment};
use crate::error::ConfigError;
use crate::toml::Value;

const CONFIG_SECTION: &str = "skills";
/// 常驻 Skill 列表（数组）。
const RESIDENT_KEY: &str = "resident_skills";
/// 旧版的单值键：只读兼容，写回时清掉。
const LEGACY_RESIDENT_KEY: &str = "resident_skill";

/// `[skills]` 段配置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillsConfig {
    /// 额外 Skill 路径：目录或 `.md` 文件；相对路径按工作区解析。
    pub extra_paths: Vec<String>,
    /// 常驻 Skill 名称（去重、去空白、保持配置顺序）。
    pub resident_skills: Vec<String>,
}

/// 读取 `[skills]` 段；缺省无额外路径、无常驻 Skill。
pub fn load_skills_config(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
) -> Result<SkillsConfig, ConfigError> {
    let data = load_config_data(env, config_path)?;
    let section = get_section(&data, CONFIG_SECTION)?;
    // 新键优先：两个键同时存在时旧键只当历史残留，不再参与解析。
    let resident_skills = match section.get(RESIDENT_KEY) {
        Some(value) => skill_name_list(value)?,
        None => match section.get(LEGACY_RESIDENT_KEY) {
            None => Vec::new(),
            Some(value) => skill_name_list(value)?,
        },
    };
    Ok(SkillsConfig {
        extra_paths: string_list_field(&section, "extra_paths")?,
        resident_skills,
    })
}

/// 写回常驻 Skill 列表；空列表表示「不常驻」，两个键一起清掉。
pub fn save_resident_skills(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
    names: &[String],
) -> Result<std::path::PathBuf, ConfigError> {
    let mut data = load_config_data(env, config_path)?;
    let mut section = get_section(&data, CONFIG_SECTION)?;
    section.remove(LEGACY_RESIDENT_KEY);
    let names = normalize_skill_names(names);
    if names.is_empty() {
        section.remove(RESIDENT_KEY);
    } else {
        section.insert(
            RESIDENT_KEY.to_string(),
            Value::Array(names.into_iter().map(Value::String).collect()),
        );
    }
    data.insert(CONFIG_SECTION.to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

/// 常驻键的取值：字符串（旧版单值 / 手写单个）或字符串数组。
fn skill_name_list(value: &Value) -> Result<Vec<String>, ConfigError> {
    let names = match value {
        Value::String(name) => vec![name.clone()],
        Value::Array(items) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(name) => names.push(name.clone()),
                    _ => return Err(type_error()),
                }
            }
            names
        }
        _ => return Err(type_error()),
    };
    Ok(normalize_skill_names(&names))
}

fn type_error() -> ConfigError {
    ConfigError::new(format!(
        "配置项 {CONFIG_SECTION}.{RESIDENT_KEY} 必须是字符串数组。"
    ))
}

/// 去空白、丢空项、按首次出现去重：`["a", " ", "a", "b"]` → `["a", "b"]`。
fn normalize_skill_names(names: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let name = name.trim();
        if name.is_empty() || kept.iter().any(|kept| kept == name) {
            continue;
        }
        kept.push(name.to_string());
    }
    kept
}

fn string_list_field(section: &crate::toml::Table, name: &str) -> Result<Vec<String>, ConfigError> {
    match section.get(name) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(text) => list.push(text.clone()),
                    _ => {
                        return Err(ConfigError::new(format!(
                            "配置项 {CONFIG_SECTION}.{name} 必须是字符串数组。"
                        )))
                    }
                }
            }
            Ok(list)
        }
        Some(_) => Err(ConfigError::new(format!(
            "配置项 {CONFIG_SECTION}.{name} 必须是字符串数组。"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::runtime::ConfigEnvironment;
    use crate::toml::Table;

    #[test]
    fn missing_section_yields_default() {
        let env = ConfigEnvironment::new("bundle", "test");
        let config = load_skills_config(&env, Some(Path::new("no-such-config.toml")))
            .expect("缺文件时应回落默认值");
        assert!(config.extra_paths.is_empty());
    }

    #[test]
    fn non_string_items_are_rejected() {
        let mut section = Table::new();
        section.insert(
            "extra_paths".to_string(),
            Value::Array(vec![Value::Integer(1)]),
        );
        let error = string_list_field(&section, "extra_paths").expect_err("非字符串项应报错");
        assert_eq!(
            error.message(),
            "配置项 skills.extra_paths 必须是字符串数组。"
        );
    }

    #[test]
    fn resident_skills_defaults_and_rejects_non_list_values() {
        let root = std::env::temp_dir().join(format!("oc-resident-config-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("validation.toml");
        let env = ConfigEnvironment::new(&root, "test");
        for text in ["", r#"[skills]
resident_skills = []
"#, r#"[skills]
resident_skills = ["  ", ""]
"#] {
            std::fs::write(&path, text).unwrap();
            assert!(load_skills_config(&env, Some(&path)).unwrap().resident_skills.is_empty());
        }
        for value in ["true", "1", r#"[["nested"]]"#] {
            std::fs::write(&path, format!("[skills]\nresident_skills = {value}\n")).unwrap();
            assert!(load_skills_config(&env, Some(&path)).is_err());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn resident_skills_accept_legacy_single_value_key() {
        let root = std::env::temp_dir().join(format!("oc-resident-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("legacy.toml");
        let env = ConfigEnvironment::new(&root, "test");
        // 旧版的单值字符串、以及手写成的数组，都要读成同一份列表。
        for (text, expected) in [
            (r#"[skills]
resident_skill = " alpha "
"#, vec!["alpha".to_string()]),
            (r#"[skills]
resident_skill = ["alpha", "beta", "alpha"]
"#, vec!["alpha".to_string(), "beta".to_string()]),
            // 新旧键同时存在时只认新键。
            (r#"[skills]
resident_skill = "old"
resident_skills = ["new"]
"#, vec!["new".to_string()]),
        ] {
            std::fs::write(&path, text).unwrap();
            let config = load_skills_config(&env, Some(&path)).unwrap();
            assert_eq!(config.resident_skills, expected);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn resident_skills_save_replaces_or_clears_only_its_key() {
        let root = std::env::temp_dir().join(format!("oc-resident-save-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("save.toml");
        let env = ConfigEnvironment::new(&root, "test");
        std::fs::write(&path, r#"[skills]
extra_paths = ["./custom"]
resident_skill = "legacy"
other = true
[suggestion]
skills = true
"#).unwrap();
        let cases: [(&[&str], Vec<String>); 3] = [
            (&[" first ", "second", "first"], vec!["first".to_string(), "second".to_string()]),
            (&["third"], vec!["third".to_string()]),
            (&[], Vec::new()),
        ];
        for (names, expected) in cases {
            let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
            save_resident_skills(&env, Some(&path), &names).unwrap();
            let config = load_skills_config(&env, Some(&path)).unwrap();
            assert_eq!(config.resident_skills, expected);
            assert_eq!(config.extra_paths, vec!["./custom".to_string()]);
            let data = load_config_data(&env, Some(&path)).unwrap();
            let section = get_section(&data, "skills").unwrap();
            assert!(section.get(LEGACY_RESIDENT_KEY).is_none(), "旧键应被清掉");
            assert_eq!(section["other"], Value::Boolean(true));
            assert_eq!(get_section(&data, "suggestion").unwrap()["skills"], Value::Boolean(true));
        }
        std::fs::remove_file(path).unwrap();
    }
}
