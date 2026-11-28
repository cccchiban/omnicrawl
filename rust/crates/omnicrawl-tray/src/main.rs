//! `omnicrawl-tray` 二进制：托盘进程与它的两个控制子命令。
//!
//! 用法：
//!
//! ```text
//! omnicrawl-tray run            前台跑一个托盘进程（已是后台在跑时直接返回）
//! omnicrawl-tray --background   静默形态（开机自启动登记的就是这一条）
//! omnicrawl-tray stop           停止常驻后台
//! omnicrawl-tray status         打印当前状态
//! ```
//!
//! 没有交互终端时同样能跑：托盘本来就不需要终端。

use std::process::ExitCode;

use omnicrawl_config::core::runtime::ConfigEnvironment;

const RUN_COMMAND: &str = "run";
const STOP_COMMAND: &str = "stop";
const STATUS_COMMAND: &str = "status";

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
    let background = omnicrawl_tray::wants_background(&args);
    let command = args
        .iter()
        .find(|arg| !arg.starts_with("--"))
        .map(String::as_str);
    match command {
        // 静默形态没有子命令：`--background` 自己就是「起一个托盘」。
        None if background => start(&environment),
        Some(RUN_COMMAND) => start(&environment),
        Some(STOP_COMMAND) => {
            let outcome = omnicrawl_tray::stop(&environment);
            println!("{}", outcome.message);
            Ok(0)
        }
        Some(STATUS_COMMAND) => {
            let running = omnicrawl_tray::live_pid(&environment);
            match running {
                Some(pid) => println!("后台运行中（pid {pid}）。"),
                None => println!("后台未运行。"),
            }
            println!(
                "开机自启动：{}",
                if omnicrawl_tray::autostart_enabled() {
                    "已登记"
                } else {
                    "未登记"
                }
            );
            Ok(0)
        }
        Some(other) => Err(format!(
            "未知子命令：{other}\n\n用法：omnicrawl-tray run | --background | stop | status"
        )),
        None => Err("用法：omnicrawl-tray run | --background | stop | status".to_string()),
    }
}

/// 起托盘：已在跑就复用并立即返回（两个实例并存会出两个图标）。
fn start(environment: &ConfigEnvironment) -> Result<i32, String> {
    if let Some(pid) = omnicrawl_tray::live_pid(environment) {
        // 复用时不再进消息循环：这个进程的使命已经完成。
        if pid != std::process::id() {
            println!("后台已在运行（pid {pid}）。");
            return Ok(0);
        }
    }
    omnicrawl_tray::run_tray(environment)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_names_are_stable() {
        assert_eq!(RUN_COMMAND, "run");
        assert_eq!(STOP_COMMAND, "stop");
        assert_eq!(STATUS_COMMAND, "status");
    }

    #[test]
    fn an_unknown_subcommand_is_an_error() {
        let error = run(vec!["nonsense".to_string()]).expect_err("未知子命令应报错");
        assert!(error.contains("nonsense"), "{error}");
    }
}
