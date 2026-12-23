//! Windows 沙盒提权辅助进程（broker）：TUI 保持普通权限留在当前终端，只有需要
//! 管理员权限的两件事（写目录 DACL、登记回环豁免）交给一个**隐藏**的高权限子进程完成。
//!
//! 为什么不直接把 TUI 本身提权：UAC 无法原地提升一个已有进程的令牌，`ShellExecuteExW("runas")`
//! 只能新建进程；控制台子系统的程序会因此新开一个控制台窗口，而 `AttachConsole(parent_pid)`
//! 把提权实例挂回父进程控制台在 ConPTY（Windows Terminal 等）下会以
//! `ERROR_INVALID_HANDLE` 失败。辅助进程方案与终端类型无关：TUI 进程不换令牌、不换控制台，
//! 画面、输入、窗口全程不变，用户只会在启动时看到一次 UAC 确认框。
//!
//! 生命周期与协议：
//! - 发起侧（TUI）先建一个单实例命名管道（`\\.\pipe\omnicrawl-sandbox-broker-<pid>-<随机串>`），
//!   再用 `ShellExecuteExW("runas", SW_HIDE)` 拉起同一可执行文件并带
//!   `--sandbox-broker=<发起进程号>:<管道名>`；辅助进程是隐藏控制台、不进入 TUI 主流程。
//! - 辅助进程只服务**创建管道的那一个进程**：连接后用 `GetNamedPipeServerProcessId`
//!   核对管道服务端进程号是否等于命令行里的发起进程号，不符立刻退出——别的进程即使猜到
//!   管道名也无法借用这个高权限通道。
//! - 管道关闭（发起进程退出）即 EOF，辅助进程随之退出，不留常驻进程。
//! - 协议是按行文本的请求/响应：请求 `GRANT` / `DENY` / `REVOKE` / `LOOPBACK`，响应 `OK` 或
//!   `ERR\t<原因>`（原因里的换行会被压成空格）。

use std::ffi::c_void;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, OPEN_EXISTING};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, WaitForSingleObject,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use super::base::wide;

/// 辅助进程命令行开关前缀；值是 `<发起进程号>:<管道名>`。
const BROKER_ARG_PREFIX: &str = "--sandbox-broker=";
/// `ERROR_IO_PENDING`：异步操作已排队，等待事件即可。
const ERROR_IO_PENDING: u32 = 997;
/// `ERROR_PIPE_CONNECTED`：`ConnectNamedPipe` 调用前客户端已经连上。
const ERROR_PIPE_CONNECTED: u32 = 535;
/// `ERROR_CANCELLED`：用户在 UAC 提示框上点了「否」。
const ERROR_CANCELLED: u32 = 1223;
/// `WaitForSingleObject` 的成功返回值。
const WAIT_OBJECT_0: u32 = 0;
/// `WAIT_TIMEOUT`。
const WAIT_TIMEOUT: u32 = 0x102;
/// 等待辅助进程连接/响应的上限：正常情况下 UAC 通过后毫秒级就会连上。
const IO_TIMEOUT_MS: u32 = 60_000;

// 命名管道的打开模式/管道模式常量直接用数值：windows-sys 0.52 把它们放在不同子模块里，
// 这里固定按 Win32 SDK 的取值写，避免跨特性导入的耦合。
/// `PIPE_ACCESS_DUPLEX`：双向管道。
const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
/// `FILE_FLAG_FIRST_PIPE_INSTANCE`：只允许本进程创建第一个实例，防止被抢占同名管道。
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
/// `FILE_FLAG_OVERLAPPED`：允许用 OVERLAPPED 做带超时的连接等待。
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
/// `PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS`。
const PIPE_MODE_BYTE: u32 = 0x0000_0000 | 0x0000_0000 | 0x0000_0000 | 0x0000_0008;
/// `GENERIC_READ`：连接辅助进程管道时的读权限。
const GENERIC_READ: u32 = 0x8000_0000;
/// `GENERIC_WRITE`：连接辅助进程管道时的写权限。
const GENERIC_WRITE: u32 = 0x4000_0000;

/// 发起侧持有的管道连接（命名管道的服务端实例）。
struct PipeClient {
    pipe: HANDLE,
    event: HANDLE,
    connected: bool,
    /// 已从管道读到、但还没凑够一整行的字节。
    pending: Vec<u8>,
    /// 通道一旦超时或出错就作废：挂着未完成的请求时继续复用同一条管道，响应会错位
    /// （上一次请求的迟到回复被当成下一次请求的结果），所以这里记住原因、后续直接失败。
    failed: Option<String>,
}

impl Drop for PipeClient {
    fn drop(&mut self) {
        // SAFETY: 两个句柄都由本结构体独占，各自只关闭一次。
        unsafe {
            if self.pipe != 0 && self.pipe != INVALID_HANDLE_VALUE {
                CloseHandle(self.pipe);
            }
            if self.event != 0 {
                CloseHandle(self.event);
            }
        }
    }
}

/// 发起侧的全局状态：要么有一个可用的管道客户端，要么记录着启动失败的原因。
struct ClientSlot {
    client: Option<PipeClient>,
    launch_error: Option<String>,
}

// Mutex::new(None) 是 const 的；静态量不需要 Drop，句柄随进程退出由系统回收。
static CLIENT: Mutex<Option<ClientSlot>> = Mutex::new(None);

fn lock_client() -> std::sync::MutexGuard<'static, Option<ClientSlot>> {
    CLIENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 启动沙盒提权辅助进程（未提权的 TUI 在启动时调用一次）。
///
/// 只负责建管道、发 UAC 拉起隐藏的辅助进程；不在这里等它连上——第一次真正需要
/// 管理员操作时再建立连接，因此启动画面不会被提权通信阻塞。重复调用是幂等的；
/// 失败（例如用户取消 UAC）会记住原因并原样返回，后续请求直接得到同一原因。
pub fn start_broker() -> Result<(), String> {
    let mut guard = lock_client();
    if let Some(slot) = guard.as_ref() {
        return match &slot.launch_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        };
    }
    match launch() {
        Ok(client) => {
            *guard = Some(ClientSlot {
                client: Some(client),
                launch_error: None,
            });
            Ok(())
        }
        Err(error) => {
            *guard = Some(ClientSlot {
                client: None,
                launch_error: Some(error.clone()),
            });
            Err(error)
        }
    }
}

/// 建管道服务端 + 用 UAC 拉起隐藏的辅助进程。
fn launch() -> Result<PipeClient, String> {
    // SAFETY: 无参数、只读当前进程号。
    let pid = unsafe { GetCurrentProcessId() };
    let nonce = nonce();
    let pipe_name = format!("\\\\.\\pipe\\omnicrawl-sandbox-broker-{pid}-{nonce:016x}");
    let pipe = create_pipe_server(&pipe_name)?;
    // SAFETY: 参数都是空指针/常量；自动复位事件配合 OVERLAPPED 使用。
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if event == 0 {
        // SAFETY: pipe 刚创建成功，这里失败退出前归还一次。
        unsafe { CloseHandle(pipe) };
        return Err("创建沙盒提权通信事件失败".to_string());
    }
    let argument = format!("{BROKER_ARG_PREFIX}{pid}:{pipe_name}");
    if let Err(error) = spawn_broker_process(&argument) {
        // SAFETY: 两个句柄都还没交给别的所有者，这里各关闭一次。
        unsafe {
            CloseHandle(pipe);
            CloseHandle(event);
        }
        return Err(error);
    }
    Ok(PipeClient {
        pipe,
        event,
        connected: false,
        pending: Vec::new(),
        failed: None,
    })
}

/// 一次性的管道名随机串：只用于让同名管道不可预测（还有服务端进程号核对兜底）。
fn nonce() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let stack_probe = 0u8;
    let address = std::ptr::addr_of!(stack_probe) as usize as u64;
    nanos.rotate_left(17) ^ address.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// 建一个单实例、双向、带 OVERLAPPED 的命名管道服务端。
fn create_pipe_server(pipe_name: &str) -> Result<HANDLE, String> {
    let wide_name = wide(pipe_name);
    // SAFETY: wide_name 以 NUL 结尾且在本调用期间存活；安全描述符为空使用默认 DACL
    // （创建者、SYSTEM、Administrators 可访问——同账户提权后的辅助进程因此可以连接，
    // 其他普通用户不行）；单实例 + FIRST_PIPE_INSTANCE 防止被抢占。
    let pipe = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_MODE_BYTE,
            1,
            4096,
            4096,
            0,
            std::ptr::null(),
        )
    };
    if pipe == 0 || pipe == INVALID_HANDLE_VALUE {
        let code = unsafe { GetLastError() };
        return Err(format!(
            "创建沙盒提权通信管道失败（错误码 {code}）：{}",
            std::io::Error::from_raw_os_error(code as i32)
        ));
    }
    Ok(pipe)
}

/// 以管理员身份拉起隐藏的辅助进程（`runas` + `SW_HIDE`）。
fn spawn_broker_process(argument: &str) -> Result<(), String> {
    // 测试钩子（仅调试构建）：不弹 UAC，直接以当前身份拉起辅助进程，用于自动化验证
    // 管道协议与请求处理；release 构建里这段代码不存在。
    #[cfg(debug_assertions)]
    if std::env::var_os("OMNICRAWL_SANDBOX_BROKER_DIRECT").is_some() {
        let executable = std::env::current_exe()
            .map_err(|error| format!("无法取得当前可执行文件路径：{error}"))?;
        std::process::Command::new(executable)
            .arg(argument)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| format!("无法启动沙盒提权辅助进程（直启模式）：{error}"))?;
        return Ok(());
    }

    use std::mem::size_of;
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };

    /// `SW_HIDE`：辅助进程的控制台窗口隐藏，桌面上看不到第二个窗口。
    const SW_HIDE: i32 = 0;

    let executable =
        std::env::current_exe().map_err(|error| format!("无法取得当前可执行文件路径：{error}"))?;
    let executable_wide = wide(&executable.to_string_lossy());
    let verb_wide = wide("runas");
    let parameters_wide = wide(argument);

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb_wide.as_ptr();
    info.lpFile = executable_wide.as_ptr();
    info.lpParameters = parameters_wide.as_ptr();
    info.nShow = SW_HIDE;
    // SAFETY: 所有指针指向本函数持有的、以 NUL 结尾的 UTF-16 缓冲，调用期间有效。
    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        if code == ERROR_CANCELLED {
            return Err("用户取消了 UAC 提权请求".to_string());
        }
        return Err(format!(
            "请求 UAC 提权失败（错误码 {code}）：{}",
            std::io::Error::from_raw_os_error(code as i32)
        ));
    }
    if info.hProcess != 0 {
        // SAFETY: 进程句柄只用来确保辅助进程被创建，不需要等待它；这里归还一次。
        unsafe { CloseHandle(info.hProcess) };
    }
    Ok(())
}

impl PipeClient {
    /// 第一次发请求前完成 `ConnectNamedPipe`（带超时，避免辅助进程异常退出时永久阻塞）。
    fn ensure_connected(&mut self) -> Result<(), String> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        if self.connected {
            return Ok(());
        }
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = self.event;
        // SAFETY: pipe 有效，overlapped 在本次调用期间存活。
        let connected = unsafe { ConnectNamedPipe(self.pipe, &mut overlapped) };
        if connected != 0 {
            self.connected = true;
            return Ok(());
        }
        let code = unsafe { GetLastError() };
        if code == ERROR_PIPE_CONNECTED {
            self.connected = true;
            return Ok(());
        }
        if code != ERROR_IO_PENDING {
            let message = format!(
                "连接沙盒提权辅助进程失败（错误码 {code}）：{}",
                std::io::Error::from_raw_os_error(code as i32)
            );
            return Err(self.fail(message));
        }
        // SAFETY: event 由 CreateEventW 创建且有效。
        let wait = unsafe { WaitForSingleObject(self.event, IO_TIMEOUT_MS) };
        if wait != WAIT_OBJECT_0 {
            // 超时/失败时必须先取消并等这次重叠连接结束，不能让 overlapped 随栈帧消失。
            cancel_pending_io(self.pipe, &overlapped);
            let message = if wait == WAIT_TIMEOUT {
                "等待沙盒提权辅助进程连接超时（UAC 确认后未收到辅助进程连接）；提权通道已作废，请重启 OmniCrawl 后重试".to_string()
            } else {
                format!("等待沙盒提权辅助进程连接失败（等待结果 {wait}）")
            };
            return Err(self.fail(message));
        }
        let mut transferred = 0u32;
        // SAFETY: overlapped 的 hEvent 已触发，取其完成结果。
        let done = unsafe { GetOverlappedResult(self.pipe, &overlapped, &mut transferred, 0) };
        if done == 0 {
            let code = unsafe { GetLastError() };
            let message = format!(
                "沙盒提权辅助进程连接未建立（错误码 {code}）：{}",
                std::io::Error::from_raw_os_error(code as i32)
            );
            return Err(self.fail(message));
        }
        self.connected = true;
        Ok(())
    }

    /// 把通道标记为作废并返回同一条错误，后续请求直接失败而不是复用错位的管道。
    fn fail(&mut self, message: String) -> String {
        self.failed = Some(message.clone());
        message
    }

    /// 一次同步语义的管道读写（底层 OVERLAPPED + 事件等待，带超时）。
    ///
    /// `write` 为真时从 `buffer` 写，否则读入 `buffer`；返回实际传输的字节数。
    ///
    /// 超时路径必须「取消并等待」挂起的 I/O 真正结束后才能返回：OVERLAPPED 结构体与
    /// `buffer` 都由调用方栈帧提供，提前返回会让内核在操作完成时写入已失效（甚至已被
    /// 复用）的栈内存。实测这就是沙盒准备卡在卷根 GRANT 230 秒时宿主进程无声退出的原因。
    fn io(&mut self, write: bool, buffer: *mut u8, length: usize) -> Result<u32, String> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = self.event;
        let mut transferred = 0u32;
        // SAFETY: buffer/length 由调用方保证有效；overlapped 在调用期间存活。
        let started = unsafe {
            if write {
                WriteFile(
                    self.pipe,
                    buffer as *const u8,
                    length as u32,
                    &mut transferred,
                    &mut overlapped,
                )
            } else {
                ReadFile(
                    self.pipe,
                    buffer,
                    length as u32,
                    &mut transferred,
                    &mut overlapped,
                )
            }
        };
        if started != 0 {
            return Ok(transferred);
        }
        let code = unsafe { GetLastError() };
        if code != ERROR_IO_PENDING {
            let message = format!(
                "与沙盒提权辅助进程通信失败（错误码 {code}）：{}",
                std::io::Error::from_raw_os_error(code as i32)
            );
            return Err(self.fail(message));
        }
        // SAFETY: event 有效。
        let wait = unsafe { WaitForSingleObject(self.event, IO_TIMEOUT_MS) };
        if wait != WAIT_OBJECT_0 {
            cancel_pending_io(self.pipe, &overlapped);
            let message = if wait == WAIT_TIMEOUT {
                "等待沙盒提权辅助进程响应超时；提权通道已作废，请重启 OmniCrawl 后重试".to_string()
            } else {
                format!("等待沙盒提权辅助进程响应失败（等待结果 {wait}）")
            };
            return Err(self.fail(message));
        }
        // SAFETY: overlapped 已触发，取完成结果与传输字节数。
        let done = unsafe { GetOverlappedResult(self.pipe, &overlapped, &mut transferred, 0) };
        if done == 0 {
            let code = unsafe { GetLastError() };
            let message = format!(
                "与沙盒提权辅助进程通信失败（错误码 {code}）：{}",
                std::io::Error::from_raw_os_error(code as i32)
            );
            return Err(self.fail(message));
        }
        Ok(transferred)
    }

    fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        let mut offset = 0usize;
        while offset < data.len() {
            let written = self.io(
                true,
                data[offset..].as_ptr() as *mut u8,
                data.len() - offset,
            )?;
            if written == 0 {
                return Err("沙盒提权辅助进程已关闭通信管道".to_string());
            }
            offset += written as usize;
        }
        Ok(())
    }

    /// 读一行响应（去掉行尾 `\r\n`）。
    fn read_line(&mut self) -> Result<String, String> {
        loop {
            if let Some(position) = self.pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=position).collect();
                let text = String::from_utf8_lossy(&line[..line.len() - 1]);
                return Ok(text.trim_end_matches('\r').to_string());
            }
            let mut chunk = [0u8; 4096];
            let read = self.io(false, chunk.as_mut_ptr(), chunk.len())?;
            if read == 0 {
                return Err("沙盒提权辅助进程已退出".to_string());
            }
            self.pending.extend_from_slice(&chunk[..read as usize]);
        }
    }
}

/// 取消一个仍挂在该管道上的重叠操作，并等到它真正结束。
///
/// 返回前保证内核不再引用 `overlapped` 及与之绑定的缓冲区：`CancelIoEx` 之后必须用
/// `GetOverlappedResult(..., wait = TRUE)` 收尾。若操作在取消前恰好已经完成，`CancelIoEx`
/// 会失败，而随后的等待会立即返回——两种情况都安全。
fn cancel_pending_io(pipe: HANDLE, overlapped: &OVERLAPPED) {
    // SAFETY: pipe 与 overlapped 均有效，且调用方在返回前不会释放/复用它们。
    unsafe {
        CancelIoEx(pipe, overlapped);
    }
    let mut transferred = 0u32;
    // SAFETY: 等待该操作以完成或已取消（ERROR_OPERATION_ABORTED）状态收束。
    unsafe {
        GetOverlappedResult(pipe, overlapped, &mut transferred, 1);
    }
}

/// 向辅助进程发一条请求并等待结果；`OK` 视为成功，`ERR\t原因` 作为错误返回。
fn request(line: &str) -> Result<(), String> {
    let mut guard = lock_client();
    let Some(slot) = guard.as_mut() else {
        return Err(
            "沙盒提权辅助进程尚未启动：请从终端正常启动 OmniCrawl 并在 UAC 提示时选择「是」"
                .to_string(),
        );
    };
    if let Some(error) = &slot.launch_error {
        return Err(error.clone());
    }
    let Some(client) = slot.client.as_mut() else {
        return Err("沙盒提权辅助进程尚未启动".to_string());
    };
    client.ensure_connected()?;
    let mut payload = line.as_bytes().to_vec();
    payload.push(b'\n');
    client.write_all(&payload)?;
    let response = client.read_line()?;
    if response == "OK" {
        Ok(())
    } else if let Some(reason) = response.strip_prefix("ERR\t") {
        Err(reason.to_string())
    } else {
        Err(format!("沙盒提权辅助进程返回了无法识别的响应：{response}"))
    }
}

/// 请求辅助进程给 `path` 加一条针对容器 SID 的 ACE（`sid` 是 `S-1-15-2-…` 文本形式）。
pub fn request_grant(sid: &str, path: &Path, access: u32, inherit: bool) -> Result<(), String> {
    let path_text = path_text(path)?;
    request(&format!(
        "GRANT\t{}\t{access}\t{sid}\t{path_text}",
        u8::from(inherit)
    ))
}

/// 请求辅助进程给 `path` 加一条针对容器 SID 的**拒绝** ACE（`[sandbox.fs] deny`）。
pub fn request_deny(sid: &str, path: &Path, access: u32, inherit: bool) -> Result<(), String> {
    let path_text = path_text(path)?;
    request(&format!(
        "DENY\t{}\t{access}\t{sid}\t{path_text}",
        u8::from(inherit)
    ))
}

/// 请求辅助进程撤掉 `path` 上针对容器 SID 的 ACE。
pub fn request_revoke(sid: &str, path: &Path) -> Result<(), String> {
    let path_text = path_text(path)?;
    request(&format!("REVOKE\t{sid}\t{path_text}"))
}

/// 请求辅助进程执行 `CheckNetIsolation LoopbackExempt <action> -p=<sid>`。
pub fn request_loopback(action: &str, sid: &str) -> Result<(), String> {
    if action.contains(['\t', '\n', '\r']) || sid.contains(['\t', '\n', '\r']) {
        return Err("回环豁免参数包含无法通过提权通道传递的字符".to_string());
    }
    request(&format!("LOOPBACK\t{action}\t{sid}"))
}

/// 路径转成单行文本；含制表符/换行的路径无法走行协议（实际不会出现），直接报错。
fn path_text(path: &Path) -> Result<String, String> {
    let text = path.to_string_lossy().into_owned();
    if text.contains(['\t', '\n', '\r']) {
        return Err(format!(
            "路径包含无法通过提权通道传递的字符：{}",
            path.display()
        ));
    }
    Ok(text)
}

/// 辅助进程入口：参数里有 `--sandbox-broker=<发起进程号>:<管道名>` 时返回退出码。
///
/// 必须在 TUI 任何终端输出之前调用；普通启动（无该开关）返回 `None`。
pub fn dispatch_broker(args: &[String]) -> Option<i32> {
    let argument = args
        .iter()
        .find(|argument| argument.starts_with(BROKER_ARG_PREFIX))?;
    let Some((expected_pid, pipe_name)) = split_broker_spec(&argument[BROKER_ARG_PREFIX.len()..])
    else {
        return Some(2);
    };
    Some(serve(&pipe_name, expected_pid))
}

/// 解析 `<发起进程号>:<管道名>`（只按第一个冒号切分）。
fn split_broker_spec(spec: &str) -> Option<(u32, String)> {
    let (pid_text, pipe_name) = spec.split_once(':')?;
    let expected_pid = pid_text.parse::<u32>().ok()?;
    if pipe_name.is_empty() {
        return None;
    }
    Some((expected_pid, pipe_name.to_string()))
}

/// 辅助进程主循环：连接发起进程的管道、核对发起进程号、逐行处理请求直到管道关闭。
fn serve(pipe_name: &str, expected_pid: u32) -> i32 {
    let wide_name = wide(pipe_name);
    // SAFETY: wide_name 以 NUL 结尾且在本调用期间存活。
    let raw = unsafe {
        CreateFileW(
            wide_name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        )
    };
    if raw == 0 || raw == INVALID_HANDLE_VALUE {
        return 1;
    }
    // 只服务创建这条管道的那一个进程：管道名虽然不好猜，仍以服务端进程号核实身份。
    let mut server_pid = 0u32;
    // SAFETY: raw 有效；server_pid 是本地变量。
    let queried = unsafe { GetNamedPipeServerProcessId(raw, &mut server_pid) };
    if queried == 0 || server_pid != expected_pid {
        // SAFETY: raw 还未交给别的所有者，归还一次。
        unsafe { CloseHandle(raw) };
        return 1;
    }
    // SAFETY: raw 是 CreateFileW 交出的有效句柄，所有权转交 File，随 File 关闭。
    let file = unsafe { std::fs::File::from_raw_handle(raw as *mut c_void) };
    let Ok(read_file) = file.try_clone() else {
        return 1;
    };
    let mut writer = file;
    let mut reader = BufReader::new(read_file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let response = match execute_request(trimmed) {
            Ok(()) => "OK\n".to_string(),
            Err(error) => format!("ERR\t{}\n", error.replace(['\r', '\n'], " ")),
        };
        if writer.write_all(response.as_bytes()).is_err() || writer.flush().is_err() {
            break;
        }
    }
    0
}

/// 在辅助进程（管理员令牌）里执行一条请求。
fn execute_request(line: &str) -> Result<(), String> {
    let (command, rest) = line.split_once('\t').unwrap_or((line, ""));
    match command {
        "GRANT" | "DENY" => {
            let is_deny = command == "DENY";
            let mut fields = rest.splitn(4, '\t');
            let inherit_text = fields
                .next()
                .ok_or(if is_deny { "DENY 缺少继承标志" } else { "GRANT 缺少继承标志" })?;
            let access_text = fields
                .next()
                .ok_or(if is_deny { "DENY 缺少访问掩码" } else { "GRANT 缺少访问掩码" })?;
            let sid_text = fields
                .next()
                .ok_or(if is_deny { "DENY 缺少 SID" } else { "GRANT 缺少 SID" })?;
            let path = fields
                .next()
                .ok_or(if is_deny { "DENY 缺少路径" } else { "GRANT 缺少路径" })?;
            let inherit = match inherit_text {
                "0" => false,
                "1" => true,
                _ => return Err(format!("{command} 的继承标志无效：{inherit_text:?}")),
            };
            let access: u32 = access_text
                .parse()
                .map_err(|_| format!("{command} 的访问掩码无效：{access_text:?}"))?;
            with_sid(sid_text, |sid| {
                if is_deny {
                    super::acl::apply_deny(Path::new(path), sid, access, inherit)
                } else {
                    super::acl::apply_grant(Path::new(path), sid, access, inherit)
                }
            })
        }
        "REVOKE" => {
            let mut fields = rest.splitn(2, '\t');
            let sid_text = fields.next().ok_or("REVOKE 缺少 SID")?;
            let path = fields.next().ok_or("REVOKE 缺少路径")?;
            with_sid(sid_text, |sid| {
                super::acl::apply_revoke(Path::new(path), sid)
            })
        }
        "LOOPBACK" => {
            let mut fields = rest.splitn(2, '\t');
            let action = fields.next().ok_or("LOOPBACK 缺少动作")?;
            let sid = fields.next().ok_or("LOOPBACK 缺少 SID")?;
            super::network::run_checknetisolation_local(action, sid)
        }
        other => Err(format!("未知的辅助进程请求：{other:?}")),
    }
}

/// 把 SID 文本转成二进制 SID，执行 `action`，随后释放 SID 内存。
fn with_sid<T>(
    sid_text: &str,
    action: impl FnOnce(*mut c_void) -> Result<T, String>,
) -> Result<T, String> {
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;

    let wide_sid = wide(sid_text);
    let mut sid: *mut c_void = std::ptr::null_mut();
    // SAFETY: wide_sid 以 NUL 结尾并存活到调用结束；sid 是本地输出变量。
    let ok = unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut sid) };
    if ok == 0 || sid.is_null() {
        return Err(format!("无法解析 SID：{sid_text:?}"));
    }
    let result = action(sid);
    // SAFETY: sid 由 ConvertStringSidToSidW 分配，LocalFree 是配对的释放方式。
    unsafe { LocalFree(sid) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_spec_is_split_on_first_colon() {
        assert_eq!(
            split_broker_spec("1234:\\\\.\\pipe\\omnicrawl-sandbox-broker-1234-abcd"),
            Some((
                1234,
                "\\\\.\\pipe\\omnicrawl-sandbox-broker-1234-abcd".to_string()
            ))
        );
        assert_eq!(split_broker_spec(":pipe"), None);
        assert_eq!(split_broker_spec("1234:"), None);
        assert_eq!(split_broker_spec("not-a-pid:pipe"), None);
    }

    #[test]
    fn dispatch_broker_is_none_without_the_switch() {
        assert_eq!(
            dispatch_broker(&["--resume".to_string(), "session-1".to_string()]),
            None
        );
    }

    #[test]
    fn path_with_control_characters_is_rejected() {
        assert!(path_text(Path::new("C:\\a\tb")).is_err());
        assert!(path_text(Path::new("C:\\a\nb")).is_err());
        assert_eq!(
            path_text(Path::new("C:\\work\\a b")).unwrap(),
            "C:\\work\\a b"
        );
    }

    #[test]
    fn unknown_request_is_reported_as_error() {
        let error = execute_request("BOGUS\t1").unwrap_err();
        assert!(error.contains("未知的辅助进程请求"));
    }
}
