//! `omnicrawl/agent/subagents/verify.py` 的移植：`verify` SubAgent 的固定检查工具。
//!
//! 这里刻意不接收任意 Shell 文本，也不把命令列表放到用户配置中：模型只能选择 Host 维护的
//! 检查标识，再由宿主把它解析为固定 argv 并以 `shell=False` 启动。这样 verify profile 能跑
//! 必要的本地回归检查，同时不会成为 Bash、PowerShell、文件写入或联网执行的权限旁路。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::error::AgentError;
use crate::json::python_dumps;
use crate::tool_catalog::ToolSpec;

/// 受控检查工具名。
pub const VERIFY_COMMAND_TOOL_NAME: &str = "verify_command";
const ALLOWED_ARGUMENTS: [&str; 2] = ["check", "timeout_seconds"];

/// 工作区语言：检查表按它切换。Python 是原有的移植基线，Rust 是本仓库真身。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceKind {
    #[default]
    Python,
    Rust,
}

impl WorkspaceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Rust => "rust",
        }
    }

    /// 从 cwd 向上找 Rust 工作区：目录自己有 `Cargo.toml`，或本仓库布局下的 `rust/Cargo.toml`。
    pub fn detect(root: &Path) -> Self {
        if Self::rust_root(root).is_some() {
            Self::Rust
        } else {
            Self::Python
        }
    }

    /// 命令实际执行的目录：Rust 工作区落在有 `Cargo.toml` 的那一层，其余原样返回。
    pub fn command_root(&self, root: &Path) -> PathBuf {
        match self {
            Self::Rust => Self::rust_root(root).unwrap_or_else(|| root.to_path_buf()),
            Self::Python => root.to_path_buf(),
        }
    }

    fn rust_root(start: &Path) -> Option<PathBuf> {
        let mut current = Some(start);
        for _ in 0..8 {
            let dir = current?;
            if dir.join("Cargo.toml").is_file() {
                return Some(dir.to_path_buf());
            }
            let nested = dir.join("rust");
            if nested.join("Cargo.toml").is_file() {
                return Some(nested);
            }
            current = dir.parent();
        }
        None
    }
}

/// 一项由 Host 固定维护的、无模型可控 argv 的验证检查。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyCheck {
    pub identifier: String,
    pub label: String,
    pub argv: Vec<String>,
}

/// 按工作区切换检查表：Rust 仓跑 cargo，Python 仓维持原有三项。
///
/// Rust 表刻意不跑全仓 `--workspace` 之外的组合参数：`cargo_tests` 用
/// `--workspace --quiet` 与设计文档一致，超时由配置项兜底（`verify_command_timeout_seconds`）。
pub fn verify_checks_for(kind: WorkspaceKind, python_executable: &str) -> Vec<VerifyCheck> {
    match kind {
        WorkspaceKind::Python => python_checks(python_executable),
        WorkspaceKind::Rust => vec![
            VerifyCheck {
                identifier: "cargo_tests".to_string(),
                label: "Rust 工作区测试".to_string(),
                argv: vec![
                    "cargo".to_string(),
                    "test".to_string(),
                    "--workspace".to_string(),
                    "--quiet".to_string(),
                ],
            },
            VerifyCheck {
                identifier: "cargo_fmt_check".to_string(),
                label: "Rust 格式检查".to_string(),
                argv: vec![
                    "cargo".to_string(),
                    "fmt".to_string(),
                    "--all".to_string(),
                    "--".to_string(),
                    "--check".to_string(),
                ],
            },
            VerifyCheck {
                identifier: "git_diff_check".to_string(),
                label: "Git 差异空白检查".to_string(),
                argv: vec!["git".to_string(), "diff".to_string(), "--check".to_string()],
            },
        ],
    }
}

/// 固定检查表；`python_executable` 对应 Python 侧的 `sys.executable`，由宿主注入。
pub fn verify_checks(python_executable: &str) -> Vec<VerifyCheck> {
    python_checks(python_executable)
}

fn python_checks(python_executable: &str) -> Vec<VerifyCheck> {
    vec![
        VerifyCheck {
            identifier: "unit_tests".to_string(),
            label: "Python 单元测试".to_string(),
            argv: vec![
                python_executable.to_string(),
                "-m".to_string(),
                "unittest".to_string(),
                "discover".to_string(),
                "-s".to_string(),
                "tests".to_string(),
                "-q".to_string(),
            ],
        },
        VerifyCheck {
            identifier: "compileall".to_string(),
            label: "Python 编译检查".to_string(),
            argv: vec![
                python_executable.to_string(),
                "-m".to_string(),
                "compileall".to_string(),
                "-q".to_string(),
                "omnicrawl".to_string(),
                "main.py".to_string(),
                "tests".to_string(),
            ],
        },
        VerifyCheck {
            identifier: "git_diff_check".to_string(),
            label: "Git 差异空白检查".to_string(),
            argv: vec!["git".to_string(), "diff".to_string(), "--check".to_string()],
        },
    ]
}

pub fn verify_command_description() -> &'static str {
    verify_command_description_for(WorkspaceKind::Python)
}

pub fn verify_command_description_for(kind: WorkspaceKind) -> &'static str {
    match kind {
        WorkspaceKind::Python => {
            "执行 Host 固定的本地验证检查。仅支持 unit_tests、compileall、git_diff_check；\
不能传递 Bash、PowerShell、命令文本、路径、环境变量或网络参数。"
        }
        WorkspaceKind::Rust => {
            "执行 Host 固定的本地验证检查。仅支持 cargo_tests、cargo_fmt_check、git_diff_check；\
不能传递 Bash、PowerShell、命令文本、路径、环境变量或网络参数。"
        }
    }
}

/// 工具声明用的参数 Schema；与 Python `build_verify_command_tool` 逐字对齐。
pub fn verify_command_schema(
    python_executable: &str,
    max_timeout_seconds: i64,
) -> Result<String, AgentError> {
    verify_command_schema_for(
        WorkspaceKind::Python,
        python_executable,
        max_timeout_seconds,
    )
}

/// 按工作区生成参数 Schema：`check` 的枚举随检查表走。
pub fn verify_command_schema_for(
    kind: WorkspaceKind,
    python_executable: &str,
    max_timeout_seconds: i64,
) -> Result<String, AgentError> {
    if max_timeout_seconds < 1 {
        return Err(AgentError::new("verify 命令超时必须大于 0。"));
    }
    let ids: Vec<String> = verify_checks_for(kind, python_executable)
        .iter()
        .map(|check| check.identifier.clone())
        .collect();
    let schema = json!({
        "type": "object",
        "properties": {
            "check": {
                "type": "string",
                "enum": ids,
                "description": "Host 固定验证检查的标识，不接受命令文本。",
            },
            "timeout_seconds": {
                "type": "integer",
                "minimum": 1,
                "maximum": max_timeout_seconds,
                "description": "可选的更短超时，不能超过 Host 配置上限。",
            },
        },
        "required": ["check"],
        "additionalProperties": false,
    });
    Ok(python_dumps(&schema, 0))
}

/// 只接受检查标识和不超过 Host 上限的整数超时。
pub fn parse_verify_arguments(
    arguments: &Value,
    python_executable: &str,
    max_timeout_seconds: i64,
) -> Result<(VerifyCheck, i64), AgentError> {
    parse_verify_arguments_for(
        WorkspaceKind::Python,
        arguments,
        python_executable,
        max_timeout_seconds,
    )
}

/// 按工作区解析并校验参数：枚举只认该工作区的检查标识。
pub fn parse_verify_arguments_for(
    kind: WorkspaceKind,
    arguments: &Value,
    python_executable: &str,
    max_timeout_seconds: i64,
) -> Result<(VerifyCheck, i64), AgentError> {
    let Some(object) = arguments.as_object() else {
        return Err(AgentError::new("verify_command 参数必须是对象。"));
    };
    let mut unsupported: Vec<String> = object
        .keys()
        .filter(|key| !ALLOWED_ARGUMENTS.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unsupported.is_empty() {
        unsupported.sort();
        return Err(AgentError::new(format!(
            "verify_command 不支持参数：{}。",
            unsupported.join("、")
        )));
    }

    let checks = verify_checks_for(kind, python_executable);
    let check_id = match object.get("check") {
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    };
    let Some(check) = checks.iter().find(|item| item.identifier == check_id) else {
        let available = checks
            .iter()
            .map(|item| item.identifier.clone())
            .collect::<Vec<_>>()
            .join("、");
        return Err(AgentError::new(format!(
            "check 必须是固定检查标识：{available}。"
        )));
    };

    let timeout = match object.get("timeout_seconds") {
        None => max_timeout_seconds,
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
            number.as_i64().unwrap_or_default()
        }
        Some(_) => return Err(AgentError::new("timeout_seconds 必须是整数。")),
    };
    if timeout < 1 || timeout > max_timeout_seconds {
        return Err(AgentError::new(format!(
            "timeout_seconds 必须在 1 到 {max_timeout_seconds} 之间。"
        )));
    }
    Ok((check.clone(), timeout))
}

/// 子代理拿到的 `verify_command` 声明。
///
/// 它不在 `agent_tools.json` 里：`check` 的枚举取决于工作区，只能按 kind 动态生成。
pub fn verify_command_tool_spec(
    kind: WorkspaceKind,
    python_executable: &str,
    max_timeout_seconds: i64,
) -> Result<ToolSpec, AgentError> {
    Ok(ToolSpec {
        name: VERIFY_COMMAND_TOOL_NAME.to_string(),
        description: verify_command_description_for(kind).to_string(),
        argument_schema: verify_command_schema_for(kind, python_executable, max_timeout_seconds)?,
        requires_confirmation: false,
        model_output_is_bounded: false,
        run_in_subprocess: false,
    })
}
