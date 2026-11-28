//! 托盘双击/菜单「打开」：把工作台拉起来。
//!
//! 工作台是终端程序，因此这里只能**开一个新的终端窗口**跑它。Windows 上优先用
//! Windows Terminal（`wt.exe`，现代默认终端），退回 `cmd /c start`。拉不起来时静默返回：
//! 托盘的目的不是替用户开窗口，而是让后台一直在；打不开窗口就继续留守。

use std::path::PathBuf;
use std::process::{Command, Stdio};

/// 托盘程序同目录下的工作台入口（`omnicrawl-host`：它自己决定路由到 TUI）。
///
/// 没有宿主载荷时退回 `omnicrawl-tui`，再退回 PATH 上的 `omnicrawl-host`。与连接器
/// 自动启动同一套「同目录优先」的解析口径。
fn workspace_program() -> PathBuf {
    let suffix = std::env::consts::EXE_SUFFIX;
    let candidates = [
        format!("omnicrawl-host{suffix}"),
        format!("omnicrawl-tui{suffix}"),
    ];
    if let Ok(current) = std::env::current_exe() {
        if let Some(directory) = current.parent() {
            for name in &candidates {
                let sibling = directory.join(name);
                if sibling.is_file() {
                    return sibling;
                }
            }
        }
    }
    PathBuf::from(&candidates[0])
}

/// 在新终端窗口里起一个工作台；成功返回时窗口已交给系统。
pub fn open_workspace_window() -> Result<(), String> {
    let program = workspace_program();
    let mut command = terminal_command(&program)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("打开工作台窗口失败：{error}"))
}

/// 按平台拼出「在新终端里跑 `program`」的命令。
#[cfg(windows)]
fn terminal_command(program: &std::path::Path) -> Result<Command, String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    use std::os::windows::process::CommandExt;

    // 优先 Windows Terminal：`wt.exe` 在 PATH 上就一定有新窗口。
    if which("wt.exe").is_some() {
        let mut command = Command::new("wt.exe");
        command.arg("--").arg(program);
        // 不分配控制台：我们自己没有控制台，让 wt 自己去建窗口。
        command.creation_flags(DETACHED_PROCESS);
        return Ok(command);
    }
    // 退回 `cmd /c start`：`start` 之后的第一个参数是窗口标题（空串占位），再是程序。
    let mut command = Command::new("cmd.exe");
    command
        .args(["/c", "start", ""])
        .arg(program)
        .creation_flags(CREATE_NO_WINDOW);
    Ok(command)
}

#[cfg(not(windows))]
fn terminal_command(program: &std::path::Path) -> Result<Command, String> {
    Err(format!(
        "当前平台没有托盘后台，无法打开工作台窗口（{}）。",
        program.display()
    ))
}

#[cfg(windows)]
fn which(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}
