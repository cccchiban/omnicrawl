//! 后台做梦的定时拉起。
//!
//! 「做梦」的判定与执行都在 `omnicrawl-dream` 里，托盘只负责**按时敲一下门**：工作台关掉
//! 之后，托盘是唯一还在运行的那一方，也就只有它能观察到「用户已经离开」这个时刻。
//!
//! 为什么不把判定搬进托盘：判定要用记忆根、变更水位与会话存储（`omnicrawl-session`），
//! 而执行要用整条 Agent 栈（`omnicrawl-api` 的 axum/tokio）。把判定留下就得让托盘链接这些
//! 东西，托盘二进制会从几百 KB 涨到几十 MB；把判定也交给 `omnicrawl-dream run`，托盘就只
//! 需要「到点了拉起它」这一件事，判定与执行只有一份实现。
//!
//! 代价是每个轮询周期起一个进程：没有可整理内容时它只读两个小 JSON 就退出，
//! 与常驻一个内核相比可以忽略。拉起后**等它结束**再计时下一轮，因此不会有两个整理并发。

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_config::core::workspace::load_workspace_root;

/// 轮询间隔（秒）。
///
/// 十分钟：托盘看到「工作台已关闭」之后，最迟十分钟内就会安排整理；再密一点只是多起几个
/// 空转进程，再疏一点则用户关机太快时容易错过窗口。
pub const DREAM_POLL_SECONDS: u64 = 600;

/// `--background` 之外的静默子命令：做一次整理（没有可整理内容就什么也不做）。
const DREAM_COMMAND: &str = "run";

/// 整理程序：`$OMNICRAWL_DREAM_BINARY` > 与当前可执行文件同目录 > PATH。
///
/// 与托盘自己的解析同口径：安装后它与托盘、宿主一起放在载荷目录里。
pub fn dream_program() -> PathBuf {
    const ENV: &str = "OMNICRAWL_DREAM_BINARY";
    if let Ok(value) = std::env::var(ENV) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let name = if cfg!(windows) {
        "omnicrawl-dream.exe"
    } else {
        "omnicrawl-dream"
    };
    if let Ok(current) = std::env::current_exe() {
        if let Some(directory) = current.parent() {
            let sibling = directory.join(name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from(name)
}

/// 工作区：跨进程同步的唯一通道是 `[workspace] root`；没配置时用托盘自身的启动目录。
pub fn dream_workspace(environment: &ConfigEnvironment) -> PathBuf {
    if let Ok(Some(root)) = load_workspace_root(environment, None) {
        let path = PathBuf::from(root);
        if path.is_dir() {
            return path;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// 起一次整理并等它结束；返回 (成功与否, 说明)。
///
/// 失败不抛出：托盘是无人值守的后台进程，一次整理失败只该写进日志。
pub fn dream_once(environment: &ConfigEnvironment) -> (bool, String) {
    dream_once_with(environment, &dream_program())
}

/// 可注入程序的版本：测试用它验证「程序不存在时报可读说明」。
pub fn dream_once_with(environment: &ConfigEnvironment, program: &std::path::Path) -> (bool, String) {
    let workspace = dream_workspace(environment);
    let mut command = Command::new(program);
    command
        .arg(DREAM_COMMAND)
        .arg("--workspace")
        .arg(&workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // stderr 继承托盘自己的：托盘的标准流已经指向 `logs/tray.log`，整理的失败原因
        // 因此与托盘日志在同一处，不必再开一份。
        .stderr(Stdio::inherit());
    hide_console(&mut command);
    match command.status() {
        Ok(status) if status.success() => (true, String::new()),
        Ok(status) => (
            false,
            format!(
                "整理进程退出码 {}（{}）",
                status.code().unwrap_or(-1),
                program.display()
            ),
        ),
        Err(error) => (false, format!("拉起整理进程失败（{}）：{error}", program.display())),
    }
}

/// 让子进程不弹控制台窗口。
///
/// 托盘自己是被 `DETACHED_PROCESS` 拉起的、没有控制台，而整理程序是控制台子系统程序：
/// 默认标志下 Windows 会给它新建一个控制台窗口，每轮轮询都会在屏幕上闪一下。
#[cfg(windows)]
fn hide_console(command: &mut Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// 起后台轮询线程：先做一次（开机时可能已经有待整理的变更），之后按间隔重复。
///
/// 进程退出即线程消失，不需要显式的停止协议；`alive` 只用于测试与排障时提前结束。
pub fn start_dream_worker(environment: &ConfigEnvironment) -> Arc<AtomicBool> {
    let alive = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&alive);
    let environment = environment.clone();
    let spawned = thread::Builder::new()
        .name("tray-dream".to_string())
        .spawn(move || {
            loop {
                let (ok, note) = dream_once(&environment);
                if !ok {
                    eprintln!("[tray] 后台整理未完成：{note}");
                }
                // 逐段睡，好让 alive 置假后能及时收手。
                for _ in 0..(DREAM_POLL_SECONDS / 5) {
                    if !flag.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_secs(5));
                }
                if !flag.load(Ordering::SeqCst) {
                    return;
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("[tray] 启动后台整理轮询失败：{error}");
    }
    alive
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(tag: &str) -> ConfigEnvironment {
        let root = std::env::temp_dir().join(format!("oc-tray-dream-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(omnicrawl_config::core::runtime::USER_CONFIG_DIRNAME))
            .expect("建立临时配置目录");
        ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32")
    }

    #[test]
    fn the_program_name_is_the_dream_binary() {
        let name = dream_program()
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        assert!(name.starts_with("omnicrawl-dream"), "实际：{name}");
    }

    #[test]
    fn the_workspace_falls_back_to_the_start_directory() {
        let env = environment("workspace");
        let workspace = dream_workspace(&env);
        assert!(workspace.is_dir(), "退回启动目录而不是一个不存在的路径");
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn a_missing_program_is_reported_not_panicked() {
        // 把程序路径指到一个不存在的文件：拉起失败必须变成一条可读说明。
        let missing = std::env::temp_dir().join("oc-dream-does-not-exist");
        let env = environment("missing");
        let (ok, note) = dream_once_with(&env, &missing);
        assert!(!ok);
        assert!(note.contains("拉起整理进程失败"), "{note}");
        let _ = std::fs::remove_dir_all(env.home());
    }

    /// 整理程序是控制台子系统程序，托盘又没有控制台：不设 `CREATE_NO_WINDOW` 时
    /// Windows 会给子进程新建控制台窗口，每轮轮询都在屏幕上闪一下。
    ///
    /// 用子进程自己回报「有没有控制台」来验证：带该标志时 `GetConsoleWindow` 为空句柄。
    #[test]
    #[cfg(windows)]
    fn the_dream_process_gets_no_console_window() {
        use std::process::Command;

        let script = r#"Add-Type -Name W -Namespace P -MemberDefinition '[DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();'; if ([P.W]::GetConsoleWindow() -eq [IntPtr]::Zero) { 'NOCONSOLE' } else { 'CONSOLE' }"#;

        let mut probe = Command::new("powershell");
        probe
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        hide_console(&mut probe);

        let output = probe.output().expect("拉起探测子进程");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("NOCONSOLE"),
            "子进程仍拿到控制台，实际输出：{text}"
        );
    }
}