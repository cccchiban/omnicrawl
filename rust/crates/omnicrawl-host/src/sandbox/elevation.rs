//! Windows 真隔离的自动提权。
//!
//! AppContainer 沙盒在准备阶段要做两件需要管理员权限的事：给工作区、沙盒临时目录与
//! 配置里声明的路径写 DACL（`SetNamedSecurityInfoW` 需要 `WRITE_DAC`），以及用
//! `CheckNetIsolation` 登记回环豁免。UAC 过滤令牌下这两件事会失败，症状是
//! 「沙盒无法启用，命令未执行：无法给 … 授予沙盒访问权：写入 … 的 ACL失败（错误码 5）：
//! 拒绝访问」——即使账户本身属于 Administrators（过滤令牌里该组只作「拒绝」用）。
//!
//! 因此在 Windows 真隔离（`enabled = true` 且 `mode = "appcontainer"`）启用、而当前
//! 进程又未被提权时，这里用 UAC（`runas`）以管理员身份重新拉起同一个可执行文件与同一组
//! 参数。用户拒绝 UAC 时返回失败原因，调用方按普通权限继续——沙盒准备失败仍然是
//! 「失败即关闭」，不会退化成以宿主身份执行命令。
//!
//! 两种处理方式，按调用方形态选择：
//! - 终端工作台（TUI）用**隐藏的提权辅助进程**（[`start_broker`]）：TUI 本身保持普通权限、
//!   留在当前终端窗口里（不换令牌、不换控制台、不另开窗口），只把需要管理员的两次操作——
//!   写目录 DACL 与登记回环豁免——通过命名管道交给 `runas` 拉起的隐藏辅助进程执行
//!   （`ShellExecuteExW("runas", SW_HIDE)` + `--sandbox-broker=…`，实现见
//!   `sandbox::windows::broker`）。为什么不用「同窗口重新拉起管理员实例 + AttachConsole」：
//!   UAC 不能原地提权，重新拉起的控制台程序会新开窗口；而 `AttachConsole(parent_pid)` 把
//!   提权实例挂回父进程控制台在 ConPTY（Windows Terminal 等）下会以
//!   `ERROR_INVALID_HANDLE` 失败，挂不回去就仍会多出一个窗口。
//! - 桌面端（GUI）用 [`relaunch_elevated`]：进程本身就是窗口，整个 GUI 进程以管理员身份
//!   重新拉起即可，不需要辅助进程。

use omnicrawl_config::core::runtime::ConfigEnvironment;

/// 一次提权尝试的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Elevation {
    /// 不需要提权：非 Windows、沙盒未启用真隔离，或当前已经是管理员令牌。
    NotNeeded,
    /// 已用 UAC 拉起管理员实例；调用方应立刻结束当前进程。
    Relaunched,
    /// 提权没有完成（例如用户取消了 UAC），附可读原因；调用方按普通权限继续。
    Failed(String),
}

/// 同窗口提权（TUI）：辅助进程入口分流与启动入口，Windows 上由
/// `sandbox::windows::broker` 实现，这里只做跨平台转发。
#[cfg(windows)]
pub use crate::sandbox::windows::{
    dispatch_broker, request_deny, request_grant, request_loopback, request_revoke, start_broker,
};

/// 非 Windows 平台没有提权辅助进程：不是辅助进程。
#[cfg(not(windows))]
pub fn dispatch_broker(_args: &[String]) -> Option<i32> {
    None
}

/// 非 Windows 平台没有提权辅助进程（`sandbox_needs_elevation` 恒为假，不会被调用）。
#[cfg(not(windows))]
pub fn start_broker() -> Result<(), String> {
    Ok(())
}

/// 配置是否要求 Windows 真隔离（`enabled = true` 且 `mode = "appcontainer"`）。
///
/// 配置读不出来时宿主侧会按「关闭」处理，这里同样不弹 UAC，免得为一个起不来的沙盒打扰用户。
#[cfg(windows)]
fn config_requires_admin(environment: &ConfigEnvironment) -> bool {
    use omnicrawl_config::features::sandbox::SandboxMode;
    match omnicrawl_config::features::sandbox::load_sandbox_config(environment, None) {
        Ok(config) => config.enabled && config.mode == SandboxMode::AppContainer,
        Err(_) => false,
    }
}

/// 当前进程是否运行在提权后的管理员令牌下。
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = 0;
    // SAFETY: 输出指针指向本地变量；失败时 token 保持 0，不会关闭非法句柄。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned: u32 = 0;
    // SAFETY: token 有效；缓冲区按结构体实际大小给出。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut TOKEN_ELEVATION as *mut c_void,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    // SAFETY: token 由 OpenProcessToken 输出，这里归还一次。
    unsafe { CloseHandle(token) };
    ok != 0 && elevation.TokenIsElevated != 0
}

/// 是否还需要为沙盒提权：Windows 真隔离启用且当前进程未被提权。
///
/// 只判断、不弹 UAC，供调用方决定是否需要拉起提权辅助进程。
pub fn sandbox_needs_elevation(environment: &ConfigEnvironment) -> bool {
    #[cfg(windows)]
    {
        config_requires_admin(environment) && !is_elevated()
    }
    #[cfg(not(windows))]
    {
        let _ = environment;
        false
    }
}

/// 以管理员身份重新拉起当前可执行文件与同一组参数（`ShellExecuteExW` + `runas`）。
#[cfg(windows)]
pub fn relaunch_elevated() -> Elevation {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };

    /// `SW_SHOWNORMAL`：新实例按常规窗口展示（终端程序会新开一个控制台窗口）。
    const SW_SHOWNORMAL: i32 = 1;
    /// `ERROR_CANCELLED`：用户在 UAC 提示框上点了「否」。
    const ERROR_CANCELLED: u32 = 1223;

    let Ok(executable) = std::env::current_exe() else {
        return Elevation::Failed("无法取得当前可执行文件路径".to_string());
    };
    let executable_wide = wide(&executable.to_string_lossy());
    let verb_wide = wide("runas");
    let parameters = std::env::args_os()
        .skip(1)
        .map(|argument| quote_argument(&argument))
        .collect::<Vec<_>>()
        .join(" ");
    // 没有参数时传空指针：`lpParameters = null` 与空串等价，更干净。
    let parameters_wide = (!parameters.is_empty()).then(|| wide(&parameters));
    // 新实例沿用同一个工作目录，否则工作区识别会漂移。
    let directory_wide = std::env::current_dir()
        .ok()
        .map(|directory| wide(&directory.to_string_lossy()));

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    // 只要进程句柄就够：拿到后关闭，避免泄漏。
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb_wide.as_ptr();
    info.lpFile = executable_wide.as_ptr();
    info.lpParameters = parameters_wide
        .as_ref()
        .map_or(std::ptr::null(), |wide| wide.as_ptr());
    info.lpDirectory = directory_wide
        .as_ref()
        .map_or(std::ptr::null(), |wide| wide.as_ptr());
    info.nShow = SW_SHOWNORMAL;
    // SAFETY: 所有指针指向本函数持有的、以 NUL 结尾的 UTF-16 缓冲，调用期间有效。
    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
        if code == ERROR_CANCELLED {
            return Elevation::Failed("用户取消了 UAC 提权请求".to_string());
        }
        return Elevation::Failed(format!(
            "请求 UAC 提权失败（错误码 {code}）：{}",
            std::io::Error::from_raw_os_error(code as i32)
        ));
    }
    if info.hProcess != 0 {
        // SAFETY: 上面刚由 ShellExecuteExW 交出的进程句柄，这里归还一次。
        unsafe { CloseHandle(info.hProcess) };
    }
    Elevation::Relaunched
}

#[cfg(not(windows))]
pub fn relaunch_elevated() -> Elevation {
    Elevation::NotNeeded
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 按 Windows 命令行的解析规则给单个参数加引号（`CommandLineToArgvW` 的逆过程）。
///
/// 规则：空串、含空格/制表/引号的参数用双引号包住；参数里的 `"` 前面补一个反斜杠，
/// 而紧挨着引号或结尾的 `\` 要成对写出，否则会被解析成「转义引号」或吞掉闭合引号。
#[cfg(windows)]
fn quote_argument(argument: &std::ffi::OsStr) -> String {
    use std::os::windows::ffi::OsStrExt;

    let text = String::from_utf16_lossy(&argument.encode_wide().collect::<Vec<u16>>());
    if !text.is_empty() && !text.contains([' ', '\t', '"']) {
        return text;
    }
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for character in text.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat('\\').take(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            other => {
                quoted.extend(std::iter::repeat('\\').take(backslashes));
                quoted.push(other);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat('\\').take(backslashes * 2));
    quoted.push('"');
    quoted
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn plain_argument_needs_no_quotes() {
        assert_eq!(quote_argument(OsStr::new("--minimized")), "--minimized");
        assert_eq!(quote_argument(OsStr::new(r"D:\work")), r"D:\work");
    }

    #[test]
    fn argument_with_space_is_quoted() {
        assert_eq!(quote_argument(OsStr::new("a b")), "\"a b\"");
        assert_eq!(quote_argument(OsStr::new("")), "\"\"");
    }

    #[test]
    fn quotes_and_trailing_backslashes_are_escaped() {
        assert_eq!(quote_argument(OsStr::new("say \"hi\"")), r#""say \"hi\"""#);
        assert_eq!(quote_argument(OsStr::new(r"C:\a b\")), r#""C:\a b\\""#);
    }
}
