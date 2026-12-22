//! `omnicrawl-dream` 二进制：做梦的三种调用形态。
//!
//! 用法：
//!
//! ```text
//! omnicrawl-dream run       做一次整理（没有可整理的变更就什么也不做）
//! omnicrawl-dream status    打印开关、变更水位与上次整理时间
//! omnicrawl-dream trigger   强制做一次（不看窗口与工作台状态，排障用）
//! ```
//!
//! 托盘以脱离方式拉起的就是 `run`：静默、无窗口、跑完即退。

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use omnicrawl_config::core::runtime::ConfigEnvironment;

const RUN_COMMAND: &str = "run";
const STATUS_COMMAND: &str = "status";
const TRIGGER_COMMAND: &str = "trigger";

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(code) => ExitCode::from(code as u8),
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> Result<i32, String> {
    let environment = ConfigEnvironment::from_process();
    let workspace = workspace_root(args.as_slice());
    let command = args
        .iter()
        .find(|arg| !arg.starts_with("--"))
        .map(String::as_str)
        .unwrap_or(RUN_COMMAND);
    match command {
        RUN_COMMAND => {
            let (memory, worklog) = omnicrawl_dream::maybe_tidy(&environment, &workspace);
            Ok(memory.exit_code().max(worklog.exit_code()))
        }
        TRIGGER_COMMAND => {
            let targets = omnicrawl_dream::due_targets(&environment, &workspace);
            let targets = if targets.is_empty() {
                // 强制跑一次：把两个作用域都当成待整理，状态回执仍由各自落盘。
                forced_targets(&environment, &workspace)
            } else {
                targets
            };
            let memory = omnicrawl_dream::dream_once(&environment, &workspace, &targets);
            let worklog = omnicrawl_dream::worklog_once(&environment, &workspace);
            Ok(memory.exit_code().max(worklog.exit_code()))
        }
        STATUS_COMMAND => {
            println!("{}", omnicrawl_dream::describe_targets(&environment, &workspace));
            println!("{}", omnicrawl_dream::describe_worklog(&environment, &workspace));
            println!(
                "工作台：{}",
                if omnicrawl_workspace::workspace_running(&environment) {
                    "在前台运行（不整理）"
                } else {
                    "已关闭（可以整理）"
                }
            );
            Ok(0)
        }
        other => Err(format!(
            "未知子命令：{other}\n\n用法：omnicrawl-dream run | status | trigger [--workspace <目录>]"
        )),
    }
}

/// `--workspace <目录>`：托盘把当前工作区传进来；缺省用启动目录（与宿主其它入口同源）。
fn workspace_root(args: &[String]) -> PathBuf {
    if let Some(index) = args.iter().position(|arg| arg == "--workspace") {
        if let Some(value) = args.get(index + 1) {
            let path = PathBuf::from(value);
            if path.is_dir() {
                return path;
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// `trigger` 用：把实际存在的作用域都列出来，不看变更水位。
fn forced_targets(
    environment: &ConfigEnvironment,
    workspace: &Path,
) -> Vec<omnicrawl_dream::DreamTarget> {
    let mut targets = Vec::new();
    if let Some(root) = omnicrawl_dream::user_root(environment) {
        targets.push(omnicrawl_dream::DreamTarget {
            scope: omnicrawl_dream::DreamScope::User,
            root,
        });
    }
    if let Some(root) = omnicrawl_dream::project_root(workspace) {
        targets.push(omnicrawl_dream::DreamTarget {
            scope: omnicrawl_dream::DreamScope::Project,
            root,
        });
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_names_are_stable() {
        assert_eq!(RUN_COMMAND, "run");
        assert_eq!(STATUS_COMMAND, "status");
        assert_eq!(TRIGGER_COMMAND, "trigger");
    }

    #[test]
    fn an_unknown_subcommand_is_an_error() {
        let error = run(vec!["nonsense".to_string()]).expect_err("未知子命令应报错");
        assert!(error.contains("nonsense"), "{error}");
    }

    #[test]
    fn an_explicit_workspace_wins_over_the_start_directory() {
        let root = std::env::temp_dir().join(format!("oc-dream-ws-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("建临时目录");
        let args = vec![
            "--workspace".to_string(),
            root.display().to_string(),
            "status".to_string(),
        ];
        assert_eq!(workspace_root(&args), root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_workspace_argument_falls_back_to_the_start_directory() {
        let args = vec!["--workspace".to_string(), "nope".to_string()];
        let resolved = workspace_root(&args);
        assert!(resolved.is_dir(), "退回启动目录而不是一个不存在的路径");
    }
}