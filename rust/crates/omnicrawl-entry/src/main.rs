//! OmniCrawl 统一启动入口：对齐 Python `omnicrawl/entry.py` 的路由职责。
//!
//! 业务实现仍由独立的 Rust TUI、API 和内核二进制提供；本程序只负责选择目标、
//! 继承标准输入输出并传播子进程退出码。

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use omnicrawl_config::core::context::detect_project_context;
use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_entry::startup;

const KERNEL_COMMAND: &str = "kernel";
const API_COMMAND: &str = "api";
const DECISION_COMMAND: &str = "decision";
const FETCH_COMMAND: &str = "fetch";
const TRIGGER_COMMAND: &str = "trigger";
/// 记忆整理（做梦）：`omnicrawl-host dream <run|status|trigger>`（由 `omnicrawl-dream` 承担）。
///
/// 托盘以脱离方式拉起的是它的 `run` 子命令：静默、无窗口、跑完即退。
const DREAM_COMMAND: &str = "dream";
const BINARY_ENV: &str = "OMNICRAWL_BINARY";
const TUI_ENV: &str = "OMNICRAWL_TUI_BINARY";
const API_ENV: &str = "OMNICRAWL_API_BINARY";
const KERNEL_ENV: &str = "OMNICRAWL_KERNEL_BINARY";
const DECISION_ENV: &str = "OMNICRAWL_DECISION_BINARY";
const FETCH_ENV: &str = "OMNICRAWL_FETCH_BINARY";
const TRIGGER_ENV: &str = "OMNICRAWL_TRIGGER_BINARY";
const DREAM_ENV: &str = "OMNICRAWL_DREAM_BINARY";
/// 连接器模式：`omnicrawl-host connector <平台>` 由宿主承载连接器（真实工具表与会话）。
///
/// 与内核的 `--connector <平台>` 并存：无宿主载荷的平台（armv7 等）仍由内核承载，那条
/// 路径的能力边界（只自持三个工具）不变，提示也照旧。
const CONNECTOR_COMMAND: &str = "connector";
/// 托盘子命令：`omnicrawl-host tray <run|stop|status>`（由 `omnicrawl-tray` 承担）。
///
/// 托盘本身就是常驻后台，因此它不经过工作台的启动准备；连接器由托盘进程自己拉起并托管，
/// 工作台关闭后仍继续在后台运行。
const TRAY_COMMAND: &str = "tray";
const TRAY_ENV: &str = "OMNICRAWL_TRAY_BINARY";

fn main() -> ExitCode {
    match run(env::args_os().skip(1).collect()) {
        Ok(code) => ExitCode::from(code as u8),
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<OsString>) -> Result<i32, String> {
    let environment = ConfigEnvironment::from_process();
    let context = detect_project_context(&environment, None);
    let args_text: Vec<String> = args
        .iter()
        .map(|item| item.to_string_lossy().to_string())
        .collect();

    // 与 npm 启动器一致：显式指定内核时，宿主只负责 stdio 透传。
    // 因此即使参数里出现 --help 或 api，也不能被宿主截走。
    if env::var_os(BINARY_ENV).is_some() {
        let target = resolve_target(BINARY_ENV, "omnicrawl", None)?;
        return run_child(&target, &args, &context.workspace_root);
    }

    if args_text.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_help();
        return Ok(0);
    }
    if args_text
        .iter()
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!("omnicrawl-host {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }

    match args_text.first().map(String::as_str) {
        Some(KERNEL_COMMAND) => {
            let target = resolve_target(KERNEL_ENV, "omnicrawl", None)?;
            run_child(&target, &args[1..], &context.workspace_root)
        }
        Some(API_COMMAND) => {
            let target = resolve_target(API_ENV, "omnicrawl-api", None)?;
            run_child(&target, &args[1..], &context.workspace_root)
        }
        Some(DECISION_COMMAND) => {
            let target = resolve_target(DECISION_ENV, "omnicrawl-decision", None)?;
            run_child(&target, &args[1..], &context.workspace_root)
        }
        Some(FETCH_COMMAND) => {
            let target = resolve_target(FETCH_ENV, "omnicrawl-fetch", None)?;
            run_child(&target, &args[1..], &context.workspace_root)
        }
        Some(TRIGGER_COMMAND) => {
            let target = resolve_target(TRIGGER_ENV, "omnicrawl-trigger", None)?;
            run_child(&target, &args[1..], &context.workspace_root)
        }
        // 记忆整理：托盘与脚本都以脱离方式拉起它，不需要终端，也不做启动准备。
        Some(DREAM_COMMAND) => {
            let target = resolve_target(DREAM_ENV, "omnicrawl-dream", None)?;
            run_child(&target, &args[1..], &context.workspace_root)
        }
        // 连接器由宿主承载：连接器自身要真实工具表与会话，只有宿主载荷有这一整套。
        // `--connector <平台>` 同样接住（内核旧写法的转发），两侧行为一致。
        Some(CONNECTOR_COMMAND) | Some("--connector") => {
            let target = resolve_target(API_ENV, "omnicrawl-api", None)?;
            // 两种写法都只取平台名之后的部分：宿主侧统一走 `connector <平台>`。
            let mut forwarded: Vec<OsString> = vec![OsString::from(CONNECTOR_COMMAND)];
            forwarded.extend(args[1..].iter().cloned());
            run_child(&target, &forwarded, &context.workspace_root)
        }
        // 常驻后台：托盘不需要终端、不需要工作台准备，直接就位。
        Some(TRAY_COMMAND) => {
            let target = resolve_target(TRAY_ENV, "omnicrawl-tray", None)?;
            run_child(&target, &args[1..], &context.workspace_root)
        }
        _ => run_tui(&args, &context.workspace_root),
    }
}

/// 默认路由：先跑首次配置与连接器自动启动，再进工作台，退出时先回收连接器。
///
/// 与 Python `entry.py` 的顺序一致：无交互终端直接报错退出（不静默回退），渠道未配置时按
/// 「配置错误 1 / 凭据缺失 2」给退出码。连接器排在 TUI 之前拉起、退出后统一回收，避免
/// 两台宿主同时持有同一平台的连接器。
///
/// 常驻后台（托盘）已经在跑时不再重复拉起连接器：托盘自己托管这些连接器，工作台退出后
/// 它们继续在后台运行；平台单例锁也会挡住重复实例，这里提前跳过只是省掉无谓的告警。
fn run_tui(args: &[OsString], workspace: &Path) -> Result<i32, String> {
    if !startup::interactive_terminal() {
        eprintln!(
            "当前没有交互式终端，无法启动工作台。\n\
             无头/服务器场景请改用：omnicrawl api\n\
             或从 Telegram / 飞书连接器远程接入。"
        );
        return Ok(2);
    }

    let environment = ConfigEnvironment::from_process();
    let outcome = startup::bootstrap(&environment, true)?;
    for line in &outcome.lines {
        println!("{line}");
    }
    if !outcome.ready() {
        return Ok(outcome.exit_code());
    }

    let kernel = resolve_target(KERNEL_ENV, "omnicrawl", Some(workspace))?;
    let connectors = if omnicrawl_tray::is_running(&environment) {
        eprintln!("[connectors] 常驻后台运行中，连接器由后台托管，本次工作台不再重复拉起。");
        None
    } else {
        Some(startup::start_connectors(&environment, workspace, &kernel))
    };
    if let Some(connectors) = connectors.as_ref() {
        for name in connectors.started_connectors() {
            eprintln!("[connectors] {name} 连接器已启动。");
        }
        for line in connectors.diagnostics() {
            eprintln!("[connectors] {line}");
        }
    }

    let target = resolve_target(TUI_ENV, "omnicrawl-tui", None)?;
    let result = run_child(&target, args, workspace);
    // 连接器子进程先于工作台收尾：它们各自持有独立 Agent，退出慢的不能让主进程空等。
    if let Some(connectors) = connectors {
        connectors.close();
    }
    result
}

fn resolve_target(
    variable: &str,
    default_name: &str,
    sibling_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(value) = env::var_os(variable).filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(value));
    }

    let executable_name = if cfg!(windows) {
        format!("{default_name}.exe")
    } else {
        default_name.to_string()
    };
    // 先看调用方给的目录（工作区），再看宿主自身目录：装配包把内核放在 `bin/`、宿主放在
    // `host/`，工作区里通常没有同名可执行文件。只查工作区会退回裸文件名，而下游要靠
    // 「内核路径的同级目录」判断有没有宿主载荷（连接器由谁承载），裸名一律判成没有。
    let mut directories: Vec<PathBuf> = Vec::new();
    if let Some(directory) = sibling_dir {
        directories.push(directory.to_path_buf());
    }
    if let Ok(current) = env::current_exe() {
        if let Some(directory) = current.parent() {
            let directory = directory.to_path_buf();
            if !directories.contains(&directory) {
                directories.push(directory);
            }
        }
    }
    for directory in directories {
        let sibling = directory.join(&executable_name);
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    Ok(PathBuf::from(executable_name))
}

fn run_child(target: &Path, args: &[OsString], workspace: &Path) -> Result<i32, String> {
    let mut command = Command::new(target);
    command
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let mut child = command
        .spawn()
        .map_err(|error| format!("omnicrawl：无法启动 {}：{error}", target.display()))?;
    let status = child
        .wait()
        .map_err(|error| format!("omnicrawl：等待 {} 失败：{error}", target.display()))?;
    Ok(status.code().unwrap_or(1))
}

fn print_help() {
    println!(
        "用法：omnicrawl [选项] [指令]\n\n\
         无参数        启动 Rust 终端工作台\n\
         api           启动 Rust 本地 HTTP 服务\n\
         decision ...  决策接口（serve / ensure / stop / status）\n\
         fetch ...     抓取接口（serve / ensure / stop / status）\n\
         trigger ...   触发接口（serve / ensure / stop / status）\n\
         dream ...     记忆整理（run / status / trigger）\n\
         kernel ...    直连 Rust 内核进程\n\
         connector <平台>  启动宿主承载的连接器\n\
         tray <run|stop|status>   常驻后台（任务栏图标）\n\n\
         --resume <id>  启动终端工作台时恢复指定会话\n\
         --version, -V  打印版本\n\
         --help, -h     打印本说明"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_is_not_empty() {
        let _ = print_help as fn();
        assert_eq!(KERNEL_COMMAND, "kernel");
        assert_eq!(API_COMMAND, "api");
        assert_eq!(DECISION_COMMAND, "decision");
        assert_eq!(FETCH_COMMAND, "fetch");
        assert_eq!(TRIGGER_COMMAND, "trigger");
        assert_eq!(DREAM_COMMAND, "dream");
        assert_eq!(TRAY_COMMAND, "tray");
    }

    #[test]
    fn executable_name_uses_platform_suffix() {
        let target =
            resolve_target("__OMNICRAWL_MISSING__", "omnicrawl", Some(Path::new("."))).unwrap();
        let name = target.file_name().unwrap().to_string_lossy();
        assert!(name == "omnicrawl" || name == "omnicrawl.exe");
    }

    /// 调用方给的目录里能找到可执行文件时就用它；找不到才退回裸文件名（交给 PATH）。
    ///
    /// 装配包把内核放在 `bin/`、宿主放在 `host/`，工作区里没有同名文件；连接器承载方的判定
    /// 依赖这里返回真实路径，裸文件名会让下游以为「没有宿主载荷」。
    #[test]
    fn resolve_target_prefers_the_given_directory() {
        let root = std::env::temp_dir().join(format!("oc-entry-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建立临时目录");
        let name = if cfg!(windows) {
            "omnicrawl.exe"
        } else {
            "omnicrawl"
        };
        let found = root.join(name);
        std::fs::write(&found, b"").expect("写占位可执行文件");

        let resolved = resolve_target("__OMNICRAWL_MISSING__", "omnicrawl", Some(&root)).unwrap();
        assert_eq!(resolved, found);

        let missing =
            resolve_target("__OMNICRAWL_MISSING__", "omnicrawl-absent", Some(&root)).unwrap();
        // 哪儿都找不到时只留裸文件名，交给 PATH；绝不能凭空造路径。
        assert!(
            !missing.is_absolute() && missing.components().count() == 1,
            "{missing:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
