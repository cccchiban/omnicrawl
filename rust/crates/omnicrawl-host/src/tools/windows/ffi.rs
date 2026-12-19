//! Win32 FFI：只声明桌面工具实际用到的函数与常量，不引入额外绑定 crate。
//!
//! 语义基准是 `omnicrawl/agent/toolkit/windows_desktop.py` 里通过 `ctypes.WinDLL` 装配的那组 API。

#![allow(non_snake_case)]

use std::os::raw::{c_int, c_void};

pub type Hwnd = *mut c_void;
pub type Bool = c_int;
pub type Hglobal = *mut c_void;
pub type Lparam = isize;
pub type Wparam = usize;
pub type Lresult = isize;
pub type Hdc = *mut c_void;
pub type Hbitmap = *mut c_void;
pub type Hgdiobj = *mut c_void;
pub type Handle = *mut c_void;
#[cfg(test)]
pub type Hinstance = *mut c_void;
#[cfg(test)]
pub type Hicon = *mut c_void;
#[cfg(test)]
pub type Hcursor = *mut c_void;
#[cfg(test)]
pub type Hbrush = *mut c_void;
#[cfg(test)]
pub type Hmenu = *mut c_void;

pub const SW_RESTORE: c_int = 9;

/// `SetWindowPos` 的 `hWndInsertAfter` 伪句柄：临时置顶再撤销时用。
///
/// 取值等于 `(HWND)(-1)` / `(HWND)(-2)`，必须按目标字宽展开：写成 64 位字面量会在
/// 32 位目标（i686）上触发 `overflowing_literals` 而编译失败。
pub const HWND_TOPMOST: Hwnd = !0usize as Hwnd;
pub const HWND_NOTOPMOST: Hwnd = (!0usize - 1) as Hwnd;
pub const SWP_NOSIZE: u32 = 0x0001;
pub const SWP_NOMOVE: u32 = 0x0002;
pub const SWP_SHOWWINDOW: u32 = 0x0040;

/// `VK_MENU`（ALT）：模拟一次按键让 Windows 认为本进程刚收到用户输入。
pub const VK_MENU: u16 = 0x12;

pub const CF_UNICODETEXT: u32 = 13;
pub const CF_DIB: u32 = 8;
pub const CF_DIBV5: u32 = 17;
/// `CF_HDROP`：资源管理器里「复制文件」写的就是它，内容是一串文件路径。
pub const CF_HDROP: u32 = 15;
/// `BITMAPINFOHEADER.biCompression` 的位域压缩（掩码紧跟在头之后）。
pub const BI_BITFIELDS: u32 = 3;
pub const GMEM_MOVEABLE: u32 = 0x0002;

pub const INPUT_MOUSE: u32 = 0;
pub const INPUT_KEYBOARD: u32 = 1;

pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
pub const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
pub const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
/// 侧键（前进/后退）的按下与松开：具体是哪个键由 `mouse_data` 的 `XBUTTON*` 决定。
pub const MOUSEEVENTF_XDOWN: u32 = 0x0080;
pub const MOUSEEVENTF_XUP: u32 = 0x0100;
pub const XBUTTON1: u32 = 0x0001;
pub const XBUTTON2: u32 = 0x0002;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;

pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_UNICODE: u32 = 0x0004;

pub const SRCCOPY: u32 = 0x00CC_0020;
pub const CAPTUREBLT: u32 = 0x4000_0000;
pub const HALFTONE: c_int = 4;
pub const BI_RGB: u32 = 0;
pub const DIB_RGB_COLORS: u32 = 0;
/// `GetPixel` 失败时的返回值（`0xFFFFFFFF`）。
pub const CLR_INVALID: u32 = 0xFFFF_FFFF;

pub const SM_XVIRTUALSCREEN: c_int = 76;
pub const SM_YVIRTUALSCREEN: c_int = 77;
pub const SM_CXVIRTUALSCREEN: c_int = 78;
pub const SM_CYVIRTUALSCREEN: c_int = 79;

// ---------------------------------------------------------------------------
// 后台操作：窗口消息、线程焦点、DPI、进程完整性、跨进程租约
// ---------------------------------------------------------------------------

/// `PrintWindow` 的 `PW_RENDERFULLCONTENT`：让 DirectComposition/Chromium 窗口
/// 把完整内容画进 DC，而不是只回一张黑图。
pub const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;

pub const WM_SETFOCUS: u32 = 0x0007;
pub const WM_MOUSEACTIVATE: u32 = 0x0021;
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_CHAR: u32 = 0x0102;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_MBUTTONDOWN: u32 = 0x0207;
pub const WM_MBUTTONUP: u32 = 0x0208;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_XBUTTONDOWN: u32 = 0x020B;
pub const WM_XBUTTONUP: u32 = 0x020C;

/// 只给测试用：`WM_CLOSE` 走完 `DefWindowProc` 不会自己 `PostQuitMessage`，
/// 消息泵会一直等下去；直接投 `WM_QUIT` 才能让 `GetMessage` 返回 0。
#[cfg(test)]
pub const WM_QUIT: u32 = 0x0012;

pub const MK_LBUTTON: usize = 0x0001;
pub const MK_RBUTTON: usize = 0x0002;
pub const MK_MBUTTON: usize = 0x0010;
pub const MK_XBUTTON1: usize = 0x0020;
pub const MK_XBUTTON2: usize = 0x0040;

/// `SendMessageTimeout` 的 `SMTO_ABORTIFHUNG`：目标卡死时立刻返回，不把调用方挂住。
pub const SMTO_ABORTIFHUNG: u32 = 0x0002;

pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
pub const TOKEN_QUERY: u32 = 0x0008;
/// `TOKEN_INFORMATION_CLASS::TokenIntegrityLevel`。
pub const TOKEN_INTEGRITY_LEVEL: u32 = 25;

/// `DWMWINDOWATTRIBUTE::DWMWA_CLOAKED`：UWP 挂起/跨虚拟桌面时窗口被「隐形」。
pub const DWMWA_CLOAKED: u32 = 14;

pub const WAIT_OBJECT_0: u32 = 0;
pub const WAIT_TIMEOUT: u32 = 258;
pub const WAIT_ABANDONED: u32 = 0x0000_0080;

/// `GetAncestor` 的 `GA_ROOT`：取的顶层祖先窗口，消息要发给它才算“点这个窗口”。
pub const HTCLIENT: usize = 1;
/// `MapVirtualKeyW` 的 `MAPVK_VK_TO_VSC`。
pub const MAPVK_VK_TO_VSC: u32 = 0;
/// UIPI 拦截消息时 `GetLastError` 的值。
pub const ERROR_ACCESS_DENIED: u32 = 5;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GuiThreadInfo {
    pub cb_size: u32,
    pub flags: u32,
    pub active: Hwnd,
    pub focus: Hwnd,
    pub capture: Hwnd,
    pub menu_owner: Hwnd,
    pub move_size: Hwnd,
    pub caret: Hwnd,
    pub caret_rect: Rect,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SidAndAttributes {
    pub sid: *mut c_void,
    pub attributes: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenMandatoryLabel {
    pub label: SidAndAttributes,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
#[cfg(test)]
pub struct Msg {
    pub hwnd: Hwnd,
    pub message: u32,
    pub wparam: Wparam,
    pub lparam: Lparam,
    pub time: u32,
    pub point: Point,
    pub private: u32,
}

/// 注册窗口类用的 `WNDCLASSW`。只声明测试用得上的字段。
#[repr(C)]
#[cfg(test)]
pub struct WndClassW {
    pub style: u32,
    pub wnd_proc: Option<unsafe extern "system" fn(Hwnd, u32, Wparam, Lparam) -> Lresult>,
    pub cls_extra: c_int,
    pub wnd_extra: c_int,
    pub instance: Hinstance,
    pub icon: Hicon,
    pub cursor: Hcursor,
    pub background: Hbrush,
    pub menu_name: *const u16,
    pub class_name: *const u16,
}

#[cfg(test)]
pub const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MouseInput {
    pub dx: i32,
    pub dy: i32,
    pub mouse_data: u32,
    pub flags: u32,
    pub time: u32,
    pub extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KeyboardInput {
    pub virtual_key: u16,
    pub scan_code: u16,
    pub flags: u32,
    pub time: u32,
    pub extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct HardwareInput {
    pub message: u32,
    pub param_low: u16,
    pub param_high: u16,
    pub param: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BitmapInfoHeader {
    pub size: u32,
    pub width: i32,
    pub height: i32,
    pub planes: u16,
    pub bit_count: u16,
    pub compression: u32,
    pub size_image: u32,
    pub x_pels_per_meter: i32,
    pub y_pels_per_meter: i32,
    pub clr_used: u32,
    pub clr_important: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BitmapInfo {
    pub header: BitmapInfoHeader,
    pub colors: [u32; 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union InputUnion {
    pub mouse: MouseInput,
    pub keyboard: KeyboardInput,
    pub hardware: HardwareInput,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Input {
    pub kind: u32,
    pub data: InputUnion,
}

#[repr(C)]
#[derive(Default)]
struct MonitorInfo {
    size: u32,
    bounds: Rect,
    work: Rect,
    flags: u32,
}

pub struct DpiGuard(Handle);
impl DpiGuard {
    pub fn enter() -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(-4isize as Handle) })
    }
}
impl Drop for DpiGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

#[link(name = "shcore")]
unsafe extern "system" {
    fn GetDpiForMonitor(monitor: Handle, kind: i32, x: *mut u32, y: *mut u32) -> i32;
}

pub fn monitor_info(hwnd: Hwnd, fallback: u32) -> Option<([i64; 4], u32)> {
    let monitor = unsafe { MonitorFromWindow(hwnd, 2) };
    let mut info = MonitorInfo {
        size: std::mem::size_of::<MonitorInfo>() as u32,
        ..Default::default()
    };
    if monitor.is_null() || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return None;
    }
    let (mut x, mut y) = (0, 0);
    let dpi = if unsafe { GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd)) }
        == 2
    {
        fallback
    } else if unsafe { GetDpiForMonitor(monitor, 0, &mut x, &mut y) } == 0 && x > 0 {
        x
    } else {
        fallback
    };
    let r = info.bounds;
    Some(([r.left, r.top, r.right, r.bottom].map(i64::from), dpi))
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetWindowDpiAwarenessContext(hwnd: Hwnd) -> Handle;
    fn GetAwarenessFromDpiAwarenessContext(context: Handle) -> i32;
    fn SetThreadDpiAwarenessContext(context: Handle) -> Handle;
    fn MonitorFromWindow(hwnd: Hwnd, flags: u32) -> Handle;
    fn GetMonitorInfoW(monitor: Handle, info: *mut MonitorInfo) -> Bool;
    pub fn EnumWindows(
        callback: Option<unsafe extern "system" fn(Hwnd, Lparam) -> Bool>,
        param: Lparam,
    ) -> Bool;
    pub fn IsWindow(hwnd: Hwnd) -> Bool;
    pub fn IsWindowVisible(hwnd: Hwnd) -> Bool;
    pub fn IsIconic(hwnd: Hwnd) -> Bool;
    pub fn IsZoomed(hwnd: Hwnd) -> Bool;
    pub fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> Bool;
    pub fn ClientToScreen(hwnd: Hwnd, point: *mut Point) -> Bool;
    pub fn GetWindowTextLengthW(hwnd: Hwnd) -> c_int;
    pub fn GetWindowTextW(hwnd: Hwnd, buffer: *mut u16, max_count: c_int) -> c_int;
    pub fn GetClassNameW(hwnd: Hwnd, buffer: *mut u16, max_count: c_int) -> c_int;
    pub fn GetWindowThreadProcessId(hwnd: Hwnd, process_id: *mut u32) -> u32;
    pub fn GetForegroundWindow() -> Hwnd;
    /// 只给测试断言用：验证后台脚本全程没动过用户的指针。
    #[cfg(test)]
    pub fn GetCursorPos(point: *mut Point) -> Bool;
    pub fn GetCurrentThreadId() -> u32;
    pub fn AttachThreadInput(attach: u32, attach_to: u32, should_attach: Bool) -> Bool;
    pub fn BringWindowToTop(hwnd: Hwnd) -> Bool;
    pub fn SetWindowPos(
        hwnd: Hwnd,
        insert_after: Hwnd,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        flags: u32,
    ) -> Bool;
    pub fn ShowWindow(hwnd: Hwnd, command: c_int) -> Bool;
    pub fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
    pub fn SendInput(count: u32, inputs: *const Input, size: c_int) -> u32;
    pub fn OpenClipboard(hwnd: Hwnd) -> Bool;
    pub fn CloseClipboard() -> Bool;
    pub fn EmptyClipboard() -> Bool;
    pub fn GetClipboardData(format: u32) -> Hglobal;
    pub fn SetClipboardData(format: u32, data: Hglobal) -> Hglobal;
    pub fn GetSystemMetrics(index: c_int) -> c_int;
    pub fn GetDC(hwnd: Hwnd) -> Hdc;
    pub fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> c_int;
    pub fn GetPixel(hdc: Hdc, x: c_int, y: c_int) -> u32;
    pub fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> Bool;
    pub fn PostMessageW(hwnd: Hwnd, message: u32, wparam: Wparam, lparam: Lparam) -> Bool;
    pub fn SendMessageTimeoutW(
        hwnd: Hwnd,
        message: u32,
        wparam: Wparam,
        lparam: Lparam,
        flags: u32,
        timeout: u32,
        result: *mut usize,
    ) -> Lresult;
    pub fn GetGUIThreadInfo(thread_id: u32, info: *mut GuiThreadInfo) -> Bool;
    pub fn GetDpiForWindow(hwnd: Hwnd) -> u32;
    pub fn PrintWindow(hwnd: Hwnd, hdc: Hdc, flags: u32) -> Bool;
    pub fn IsWindowEnabled(hwnd: Hwnd) -> Bool;
    pub fn IsChild(parent: Hwnd, child: Hwnd) -> Bool;
    pub fn MapVirtualKeyW(code: u32, map_type: u32) -> u32;
    #[cfg(test)]
    pub fn RegisterClassW(class: *const WndClassW) -> u16;
    #[cfg(test)]
    pub fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        parent: Hwnd,
        menu: Hmenu,
        instance: Hinstance,
        param: *mut c_void,
    ) -> Hwnd;
    #[cfg(test)]
    pub fn DefWindowProcW(hwnd: Hwnd, message: u32, wparam: Wparam, lparam: Lparam) -> Lresult;
    #[cfg(test)]
    pub fn DestroyWindow(hwnd: Hwnd) -> Bool;
    #[cfg(test)]
    pub fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> Bool;
    #[cfg(test)]
    pub fn TranslateMessage(msg: *const Msg) -> Bool;
    #[cfg(test)]
    pub fn DispatchMessageW(msg: *const Msg) -> Lresult;
    #[cfg(test)]
    pub fn GetModuleHandleW(name: *const u16) -> Hinstance;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn GlobalAlloc(flags: u32, bytes: usize) -> Hglobal;
    pub fn GlobalLock(handle: Hglobal) -> *mut c_void;
    pub fn GlobalSize(handle: Hglobal) -> usize;
    pub fn GlobalUnlock(handle: Hglobal) -> Bool;
    pub fn GlobalFree(handle: Hglobal) -> Hglobal;
    pub fn OpenProcess(access: u32, inherit: Bool, process_id: u32) -> Handle;
    pub fn CloseHandle(handle: Handle) -> Bool;
    pub fn ProcessIdToSessionId(process_id: u32, session_id: *mut u32) -> Bool;
    /// 读取进程映像路径：把「进程名 → 应用类型」这一步从标题猜测换成真实事实。
    /// `flags` 传 0 时返回 Win32 路径（可能带 `\\?\` 前缀），调用方按文件名取进程名。
    pub fn QueryFullProcessImageNameW(
        process: Handle,
        flags: u32,
        exe_name: *mut u16,
        size: *mut u32,
    ) -> Bool;
    pub fn CreateMutexW(attributes: *mut c_void, owner: Bool, name: *const u16) -> Handle;
    pub fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    pub fn ReleaseMutex(handle: Handle) -> Bool;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    pub fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> Bool;
    pub fn GetTokenInformation(
        token: Handle,
        class: u32,
        information: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> Bool;
    pub fn GetSidSubAuthorityCount(sid: *mut c_void) -> *mut u8;
    pub fn GetSidSubAuthority(sid: *mut c_void, index: u32) -> *mut u32;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    pub fn DwmGetWindowAttribute(hwnd: Hwnd, attribute: u32, value: *mut c_void, size: u32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    pub fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    pub fn CreateCompatibleBitmap(hdc: Hdc, width: c_int, height: c_int) -> Hbitmap;
    pub fn SelectObject(hdc: Hdc, object: Hgdiobj) -> Hgdiobj;
    pub fn BitBlt(
        dest: Hdc,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        source: Hdc,
        source_x: c_int,
        source_y: c_int,
        rop: u32,
    ) -> Bool;
    pub fn StretchBlt(
        dest: Hdc,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        source: Hdc,
        source_x: c_int,
        source_y: c_int,
        source_width: c_int,
        source_height: c_int,
        rop: u32,
    ) -> Bool;
    pub fn SetStretchBltMode(hdc: Hdc, mode: c_int) -> c_int;
    pub fn DeleteObject(object: Hgdiobj) -> Bool;
    pub fn DeleteDC(hdc: Hdc) -> Bool;
    pub fn GetDIBits(
        hdc: Hdc,
        bitmap: Hbitmap,
        start: u32,
        lines: u32,
        bits: *mut c_void,
        info: *mut BitmapInfo,
        usage: u32,
    ) -> c_int;
}
