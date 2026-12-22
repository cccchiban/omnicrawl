//! 托盘进程的生命周期：PID 记录、复用判定、拉起与停止。
//!
//! 判定口径与决策接口、抓取接口一致：**按 PID 记录认定，不靠连接探测**——这里连端口都没有，
//! 唯一的事实就是「那个进程还在不在」。进程以脱离方式创建（`spawn_shared_service`），
//! 工作台退出时不会被一起带走，这正是「常驻后台」的实现点。

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use omnicrawl_config::core::runtime::{user_config_dir, ConfigEnvironment};
use omnicrawl_workspace::process_control::pid_is_running;

/// PID 文件名（用户配置目录下）。
pub const PID_FILENAME: &str = "tray.pid";
/// 等待托盘就绪的轮询间隔。
pub const READY_POLL_MILLIS: u64 = 100;
/// 等待托盘就绪的默认上限（秒）：托盘只建窗口与图标，启动是毫秒级。
pub const DEFAULT_READY_TIMEOUT_SECONDS: u64 = 10;

/// 托盘进程状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    /// 没有在跑。
    Stopped,
    /// 进程在跑（PID 记录里的进程还活着）。
    Running,
    /// 平台不支持。
    Unsupported,
}

impl TrayState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stopped => "未运行",
            Self::Running => "运行中",
            Self::Unsupported => "当前平台不支持",
        }
    }
}

/// 一次启停动作的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsureOutcome {
    pub state: TrayState,
    pub message: String,
}

/// 托盘可执行文件：`$OMNICRAWL_TRAY_BINARY` > 与当前可执行文件同目录 > PATH。
///
/// 不能直接用 `current_exe()`：调用方是工作台，它的进程名不是托盘——用进程名当命令会拉起
/// 调用方自己（托盘把工作台又拉一遍，或工作台把托盘当终端）。
pub fn tray_program() -> PathBuf {
    const ENV: &str = "OMNICRAWL_TRAY_BINARY";
    if let Ok(value) = std::env::var(ENV) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let name = if cfg!(windows) {
        "omnicrawl-tray.exe"
    } else {
        "omnicrawl-tray"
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

/// PID 文件路径。
pub fn pid_path(environment: &ConfigEnvironment) -> PathBuf {
    user_config_dir(environment).join(PID_FILENAME)
}

/// 记录里的进程还活着时返回它的 PID；已退出则顺手清掉记录。
pub fn live_pid(environment: &ConfigEnvironment) -> Option<u32> {
    let pid = read_pid(environment)?;
    if pid_is_running(pid as i64) {
        Some(pid)
    } else {
        clear_pid(environment);
        None
    }
}

/// 托盘是否已在运行。
pub fn is_running(environment: &ConfigEnvironment) -> bool {
    live_pid(environment).is_some()
}

/// 保证后台有一份托盘：已在跑就复用，否则拉起并（可选）等它就绪。
pub fn ensure_running(environment: &ConfigEnvironment, wait: bool) -> EnsureOutcome {
    let program = tray_program();
    ensure_running_with(environment, &program, &["run"], wait)
}

/// 同 [`ensure_running`]，但显式指定托盘进程的程序与参数。
///
/// 桌面端是单文件分发（安装目录里没有旁边的 `omnicrawl-tray.exe`），拉起时把自己带着
/// 后台守护参数再执行一遍即可：`ensure_running_with(env, &current_exe, &["--tray-daemon"], wait)`。
/// 复用判定仍以 PID 记录为准，因此无论后台是独立托盘二进制还是桌面端拉起的守护进程，
/// 第二份都会直接复用已有实例。
pub fn ensure_running_with(
    environment: &ConfigEnvironment,
    program: &std::path::Path,
    args: &[&str],
    wait: bool,
) -> EnsureOutcome {
    if !crate::tray_supported() {
        return EnsureOutcome {
            state: TrayState::Unsupported,
            message: "当前平台没有托盘后台：常驻后台只在 Windows 上可用。".to_string(),
        };
    }
    if let Some(pid) = live_pid(environment) {
        return EnsureOutcome {
            state: TrayState::Running,
            message: format!("后台已在运行（pid {pid}），本实例直接复用。"),
        };
    }
    match spawn_tray(environment, program, args) {
        Ok(pid) => {
            if wait && !wait_ready(environment, pid) {
                return EnsureOutcome {
                    state: TrayState::Stopped,
                    message: "托盘进程已启动但未就绪，请查看托盘日志。".to_string(),
                };
            }
            EnsureOutcome {
                state: TrayState::Running,
                message: format!("后台已启动（pid {pid}），任务栏已显示图标。"),
            }
        }
        Err(error) => EnsureOutcome {
            state: TrayState::Stopped,
            message: format!("拉起后台失败：{error}"),
        },
    }
}

/// 停止常驻后台并清掉 PID 记录。
pub fn stop(environment: &ConfigEnvironment) -> EnsureOutcome {
    let Some(pid) = live_pid(environment) else {
        return EnsureOutcome {
            state: TrayState::Stopped,
            message: "后台未运行。".to_string(),
        };
    };
    kill_tree(pid);
    clear_pid(environment);
    EnsureOutcome {
        state: TrayState::Stopped,
        message: format!("后台已停止（pid {pid}）。"),
    }
}

/// 回收托盘进程（连同它的后代）。
///
/// 与工作区的同名能力不同，托盘要杀的是**自己拉起的脱离式进程**：按 PID 用
/// `taskkill /T`（Windows）与进程组信号（Unix）回收，不做 Job 绑定——托盘本来就不在
/// 宿主的 Job 里。
fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        use std::os::windows::process::CommandExt;

        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        // SAFETY: 只向本进程记录的 pid 发终止信号；失败由返回值体现，不触碰内存。
        unsafe {
            kill(pid as i32, SIGKILL);
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
    }
}

/// 拉起托盘进程：脱离工作台创建，标准流全部丢弃（开机自启动时也才真正静默）。
fn spawn_tray(
    environment: &ConfigEnvironment,
    program: &std::path::Path,
    args: &[&str],
) -> Result<u32, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(log) = open_log(environment) {
        command
            .stdout(Stdio::from(log.0))
            .stderr(Stdio::from(log.1));
    }
    let child: Child = spawn_detached(&mut command)
        .map_err(|error| format!("拉起托盘进程失败（{}）：{error}", program.display()))?;
    let pid = child.id();
    write_pid(environment, pid);
    Ok(pid)
}

/// 以脱离方式创建子进程：工作台退出（含崩溃）都不会带走托盘。
///
/// Windows 不把子进程纳入宿主的 kill-on-close Job，并脱离宿主所在 Job；`DETACHED_PROCESS`
/// 再让它不随终端窗口关闭一起收到控制台事件（开机自启动时也没有控制台可用）。
/// Unix 让它自成一组（`process_group(0)`），父进程退出不会给它发信号。
fn spawn_detached(command: &mut Command) -> std::io::Result<Child> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;

        command.creation_flags(
            CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB,
        );
        match command.spawn() {
            Ok(child) => Ok(child),
            // 宿主的 Job 未开放 breakaway 时 `CREATE_BREAKAWAY_FROM_JOB` 会被拒绝：
            // 去掉它再试一次（那种情形下托盘仍不随 Job 关闭被回收，因为宿主自己不在
            // kill-on-close 的 Job 里）。
            Err(_) => {
                command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
                command.spawn()
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        command.process_group(0);
        command.spawn()
    }
    #[cfg(not(any(windows, unix)))]
    {
        command.spawn()
    }
}

/// 等托盘写出 PID 记录并拉起窗口。
fn wait_ready(environment: &ConfigEnvironment, pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(DEFAULT_READY_TIMEOUT_SECONDS);
    while Instant::now() < deadline {
        if live_pid(environment) == Some(pid) {
            // 进程还在就足够了：托盘的窗口在 CreateWindowExW 之后才进消息循环，
            // 再往前探需要跨进程握手，收益不抵复杂度。
            std::thread::sleep(Duration::from_millis(READY_POLL_MILLIS));
            return pid_is_running(pid as i64);
        }
        if !pid_is_running(pid as i64) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(READY_POLL_MILLIS));
    }
    false
}

/// 托盘日志（追加）。
pub fn log_path(environment: &ConfigEnvironment) -> PathBuf {
    user_config_dir(environment).join("logs").join("tray.log")
}

fn open_log(environment: &ConfigEnvironment) -> Option<(std::fs::File, std::fs::File)> {
    let path = log_path(environment);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let clone = file.try_clone().ok()?;
    Some((file, clone))
}

/// 记下托盘进程的 PID（由托盘自己写，供其它实例复用判定）。
pub fn write_pid(environment: &ConfigEnvironment, pid: u32) {
    let path = pid_path(environment);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, format!("{pid}\n"));
}

/// 清掉 PID 记录。
pub fn clear_pid(environment: &ConfigEnvironment) {
    let _ = std::fs::remove_file(pid_path(environment));
}

fn read_pid(environment: &ConfigEnvironment) -> Option<u32> {
    let text = std::fs::read_to_string(pid_path(environment)).ok()?;
    text.lines()
        .next()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(tag: &str) -> ConfigEnvironment {
        let root = std::env::temp_dir().join(format!("oc-tray-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(omnicrawl_config::core::runtime::USER_CONFIG_DIRNAME))
            .expect("建立临时配置目录");
        ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32")
    }

    #[test]
    fn stop_without_a_record_is_a_noop() {
        let env = environment("stop");
        let outcome = stop(&env);
        assert_eq!(outcome.state, TrayState::Stopped);
        assert!(outcome.message.contains("未运行"), "{}", outcome.message);
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn a_stale_pid_record_is_dropped() {
        let env = environment("stale");
        // 一个几乎不可能存活的 PID：读出来时必须被判为「不在跑」并清掉记录。
        write_pid(&env, 4_294_967_295);
        assert_eq!(live_pid(&env), None);
        assert!(!pid_path(&env).is_file(), "过期记录应被清理");
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn the_program_name_is_never_the_caller() {
        // 调用方（工作台、宿主）的进程名不是托盘，解析必须落在托盘名上。
        let name = tray_program()
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        assert!(name.starts_with("omnicrawl-tray"), "实际：{name}");
    }
}
