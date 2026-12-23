//! CLI 注册表（`cli_registry.toml`）：模型登记的 CLI 名称与介绍。
//!
//! 文件形状（键名即 CLI 名称）：
//!
//! ```toml
//! [clis.gh]
//! description = "GitHub CLI：在终端操作 GitHub 仓库、Issue 与 PR。"
//! ```
//!
//! 也兼容简写 `[clis]` 下的 `gh = "介绍"`。注册表随 Skill 列表一起注入 Agent
//! 上下文；模型通过 `config_edit`（`file="cli_registry"`）写入，设置页通过本模块
//! 读取与删除，宿主装配上下文时通过 [`load_cli_registry`] 读取——三处共用同一份
//! 文件与同一套解析规则。

use std::path::{Path, PathBuf};

use crate::core::runtime::{
    atomic_write_text, dump_toml_text, load_raw_file, resolve_cli_registry_path,
    resolve_cli_registry_write_path, ConfigEnvironment,
};
use crate::error::ConfigError;
use crate::toml::{Table, Value};

pub use crate::core::runtime::DEFAULT_CLI_REGISTRY_FILENAME as CLI_REGISTRY_FILENAME;

/// 注册表里承载全部条目的顶层表名。
pub const CLI_REGISTRY_SECTION: &str = "clis";
/// 每个 CLI 条目里介绍字段的键名。
pub const CLI_DESCRIPTION_KEY: &str = "description";

/// 一条 CLI 登记：名称即命令名，介绍说明它能做什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliRegistration {
    pub name: String,
    pub description: String,
}

/// 校验并规范化 CLI 名称。
///
/// 名称是注册表键，也是 `config_edit` 点分路径 `clis.<名称>.description` 的一层，
/// 因此不能为空、不能包含会拆层的「.」。
pub fn normalize_cli_name(raw: &str) -> Result<String, ConfigError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(ConfigError::new("CLI 名称不能为空。"));
    }
    if name.contains('.') {
        return Err(ConfigError::new(
            "CLI 名称不能包含「.」：注册表路径按点分层级解析。",
        ));
    }
    Ok(name.to_string())
}

/// 读取 CLI 注册表；文件不存在时返回空列表。
pub fn load_cli_registry(
    env: &ConfigEnvironment,
    registry_path: Option<&Path>,
) -> Result<Vec<CliRegistration>, ConfigError> {
    let path = resolve_cli_registry_path(env, registry_path)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let data = load_raw_file(&path)?;
    let Some(section) = data.get(CLI_REGISTRY_SECTION) else {
        return Ok(Vec::new());
    };
    let Value::Table(entries) = section else {
        return Err(ConfigError::new(
            "配置项 clis 必须是表（每个 CLI 一项，如 [clis.gh] description = \"...\"）。",
        ));
    };
    let mut registrations = Vec::with_capacity(entries.len());
    for (raw_name, raw_entry) in entries {
        let name = raw_name.trim();
        if name.is_empty() {
            continue;
        }
        let description = match raw_entry {
            Value::Table(entry) => match entry.get(CLI_DESCRIPTION_KEY) {
                Some(Value::String(text)) => text.trim().to_string(),
                Some(_) => {
                    return Err(ConfigError::new(format!(
                        "配置项 clis.{name}.{CLI_DESCRIPTION_KEY} 必须是字符串。"
                    )))
                }
                None => String::new(),
            },
            // 简写：`[clis] gh = "介绍"`。
            Value::String(text) => text.trim().to_string(),
            _ => {
                return Err(ConfigError::new(format!(
                    "配置项 clis.{name} 必须是表（含 description）或字符串。"
                )))
            }
        };
        registrations.push(CliRegistration {
            name: name.to_string(),
            description,
        });
    }
    registrations.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(registrations)
}

/// 新增或覆盖一条 CLI 登记，返回落盘路径。
pub fn upsert_cli_registration(
    env: &ConfigEnvironment,
    name: &str,
    description: &str,
    registry_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let name = normalize_cli_name(name)?;
    let (_, mut data) = load_document(env, registry_path)?;
    let section = clis_section_mut(&mut data)?;
    let mut entry = Table::new();
    entry.insert(
        CLI_DESCRIPTION_KEY.to_string(),
        Value::String(description.trim().to_string()),
    );
    section.insert(name, Value::Table(entry));
    write_document(env, registry_path, &data)
}

/// 删除一条 CLI 登记；返回是否确实删掉了条目。
pub fn remove_cli_registration(
    env: &ConfigEnvironment,
    name: &str,
    registry_path: Option<&Path>,
) -> Result<bool, ConfigError> {
    let name = normalize_cli_name(name)?;
    let (_, mut data) = load_document(env, registry_path)?;
    let removed = match data.get_mut(CLI_REGISTRY_SECTION) {
        Some(Value::Table(section)) => section.remove(&name).is_some(),
        _ => false,
    };
    if !removed {
        return Ok(false);
    }
    write_document(env, registry_path, &data)?;
    Ok(true)
}

fn load_document(
    env: &ConfigEnvironment,
    registry_path: Option<&Path>,
) -> Result<(PathBuf, Table), ConfigError> {
    let path = resolve_cli_registry_path(env, registry_path)?;
    if !path.exists() {
        return Ok((path, Table::new()));
    }
    let data = load_raw_file(&path)?;
    Ok((path, data))
}

fn clis_section_mut(data: &mut Table) -> Result<&mut Table, ConfigError> {
    match data.get(CLI_REGISTRY_SECTION) {
        Some(Value::Table(_)) => {}
        Some(_) => {
            return Err(ConfigError::new(
                "配置项 clis 必须是表（每个 CLI 一项，如 [clis.gh] description = \"...\"）。",
            ))
        }
        None => {
            data.insert(
                CLI_REGISTRY_SECTION.to_string(),
                Value::Table(Table::new()),
            );
        }
    }
    match data.get_mut(CLI_REGISTRY_SECTION) {
        Some(Value::Table(section)) => Ok(section),
        _ => unreachable!("clis 已确认为表"),
    }
}

fn write_document(
    env: &ConfigEnvironment,
    registry_path: Option<&Path>,
    data: &Table,
) -> Result<PathBuf, ConfigError> {
    let path = resolve_cli_registry_write_path(env, registry_path)?;
    atomic_write_text(&path, &dump_toml_text(data))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn env(name: &str) -> (PathBuf, ConfigEnvironment) {
        let root = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&root);
        let environment = ConfigEnvironment::new(&root, "windows");
        (root, environment)
    }

    #[test]
    fn missing_registry_is_empty() {
        let (_, environment) = env("omnicrawl-cli-registry-missing");
        assert!(load_cli_registry(&environment, None).expect("读取成功").is_empty());
    }

    #[test]
    fn upsert_load_and_remove_round_trips() {
        let (root, environment) = env("omnicrawl-cli-registry-round-trip");
        let path = upsert_cli_registration(&environment, " gh ", " GitHub CLI：操作仓库 ", None)
            .expect("登记成功");
        assert_eq!(path, root.join(".OmniCrawl").join("cli_registry.toml"));
        upsert_cli_registration(&environment, "ffmpeg", "音视频转码", None).expect("登记成功");

        let loaded = load_cli_registry(&environment, None).expect("读取成功");
        assert_eq!(
            loaded,
            vec![
                CliRegistration {
                    name: "ffmpeg".to_string(),
                    description: "音视频转码".to_string(),
                },
                CliRegistration {
                    name: "gh".to_string(),
                    description: "GitHub CLI：操作仓库".to_string(),
                },
            ]
        );
        let text = fs::read_to_string(&path).expect("读文件");
        assert!(text.contains("[clis.ffmpeg]"), "{text}");
        assert!(text.contains("description = \"音视频转码\""), "{text}");

        assert!(remove_cli_registration(&environment, "gh", None).expect("删除成功"));
        assert!(!remove_cli_registration(&environment, "gh", None).expect("删除成功"));
        let loaded = load_cli_registry(&environment, None).expect("读取成功");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "ffmpeg");
    }

    #[test]
    fn shorthand_string_entries_are_accepted() {
        let (root, environment) = env("omnicrawl-cli-registry-shorthand");
        let dir = root.join(".OmniCrawl");
        fs::create_dir_all(&dir).expect("建目录");
        fs::write(
            dir.join("cli_registry.toml"),
            "[clis]\ngh = \"GitHub CLI\"\n\n[clis.rg]\ndescription = \"ripgrep\"\n",
        )
        .expect("写文件");
        let loaded = load_cli_registry(&environment, None).expect("读取成功");
        assert_eq!(
            loaded,
            vec![
                CliRegistration {
                    name: "gh".to_string(),
                    description: "GitHub CLI".to_string(),
                },
                CliRegistration {
                    name: "rg".to_string(),
                    description: "ripgrep".to_string(),
                },
            ]
        );
    }

    #[test]
    fn malformed_description_is_reported() {
        let (root, environment) = env("omnicrawl-cli-registry-malformed");
        let dir = root.join(".OmniCrawl");
        fs::create_dir_all(&dir).expect("建目录");
        fs::write(
            dir.join("cli_registry.toml"),
            "[clis.gh]\ndescription = 42\n",
        )
        .expect("写文件");
        let error = load_cli_registry(&environment, None).expect_err("类型不对应报错");
        assert!(error.message().contains("clis.gh.description"), "{error}");
    }

    #[test]
    fn names_are_validated() {
        assert_eq!(normalize_cli_name("  gh  ").expect("合法"), "gh");
        assert!(normalize_cli_name("  ").is_err());
        assert!(normalize_cli_name("my.cli").is_err());
    }
}