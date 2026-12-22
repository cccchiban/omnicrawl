//! Win32 FFI：只声明托盘真正用到的函数、常量与结构。
//!
//! 与 `omnicrawl-host` 的桌面工具同一取舍：**不引入额外绑定 crate**，需要的符号写在
//! 这个文件里。结构体按系统头文件逐字段对齐（`NOTIFYICONDATAW` 的形状与
//! `shellapi.h` 的现代版本一致），句柄一律 `isize`，与 `HANDLE` 同宽。

#![allow(non_snake_case)]

use std::os::raw::{c_int, c_uint, c_void};

pub type Hwnd = isize;
pub type Hicon = isize;
pub type Hcursor = isize;
pub type Hinstance = isize;
pub type Hbrush = isize;
pub type Hmenu = isize;
pub type Hkey = isize;
pub type Pcwstr = *const u16;
pub type Lresult = isize;
pub type Wparam = usize;
pub type Lparam = isize;

/// `WNDPROC`：窗口过程。
pub type Wndproc = Option<unsafe extern "system" fn(Hwnd, u32, Wparam, Lparam) -> Lresult>;

/// `HKEY_CURRENT_USER`：`0x80000001` 按目标字宽展开（写成 64 位字面量会在 32 位目标溢出）。
pub const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as Hkey;
pub const KEY_QUERY_VALUE: u32 = 0x0001;
pub const KEY_SET_VALUE: u32 = 0x0002;
pub const REG_SZ: u32 = 1;
pub const ERROR_SUCCESS: c_int = 0;
/// `RegQueryValueExW` 在值不存在时的返回码。
pub const ERROR_FILE_NOT_FOUND: c_int = 2;

pub const CS_HREDRAW: c_uint = 0x0002;
pub const CS_VREDRAW: c_uint = 0x0001;
pub const WS_POPUP: c_uint = 0x8000_0000;

pub const WM_DESTROY: u32 = 0x0002;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_NULL: u32 = 0x0000;
pub const WM_COMMAND: u32 = 0x0111;
pub const WM_TIMER: u32 = 0x0113;
pub const WM_CONTEXTMENU: u32 = 0x007B;
pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
pub const WM_RBUTTONUP: u32 = 0x0205;
/// 托盘回调消息的基址：`WM_APP + 1` 是本进程自定的托盘消息。
pub const WM_APP: u32 = 0x8000;
pub const TRAY_CALLBACK_MESSAGE: u32 = WM_APP + 1;

pub const MF_STRING: u32 = 0x0000;
pub const MF_SEPARATOR: u32 = 0x0800;
pub const TPM_RIGHTBUTTON: u32 = 0x0002;
pub const TPM_RETURNCMD: u32 = 0x0100;
pub const TPM_NONOTIFY: u32 = 0x0080;

pub const NIF_MESSAGE: u32 = 0x0000_0001;
pub const NIF_ICON: u32 = 0x0000_0002;
pub const NIF_TIP: u32 = 0x0000_0004;
pub const NIM_ADD: u32 = 0x0000_0000;
pub const NIM_DELETE: u32 = 0x0000_0002;

/// `SM_CXSMICON`：任务栏/通知区域的实际图标边长（随 DPI 缩放变化）。
pub const SM_CXSMICON: c_int = 49;
/// `CreateIconFromResourceEx` 的 `fIcon`：1 表示建的是图标而不是光标。
pub const ICON_RESOURCE_ICON: c_int = 1;
/// 帧是 DIB（BMP 格式的图标资源）时用的版本号。
pub const ICON_VERSION_DIB: u32 = 0x0002_0000;
/// 帧是 PNG 压缩时用的版本号（Vista 起支持）。
pub const ICON_VERSION_PNG: u32 = 0x0003_0000;

/// `IDI_APPLICATION`（`MAKEINTRESOURCE(32512)`）。
pub const IDI_APPLICATION: Pcwstr = 32512usize as Pcwstr;
/// `IDC_ARROW`（`MAKEINTRESOURCE(32512)`）。
pub const IDC_ARROW: Pcwstr = 32512usize as Pcwstr;

/// `szTip` 的容量（`NOTIFYICONDATAW` 里是 `[u16; 128]`）。
pub const TIP_CHARS: usize = 128;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Msg {
    pub hwnd: Hwnd,
    pub message: u32,
    pub w_param: Wparam,
    pub l_param: Lparam,
    pub time: u32,
    pub pt: Point,
    pub private: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WndClassW {
    pub style: c_uint,
    pub lpfnWndProc: Wndproc,
    pub cbClsExtra: c_int,
    pub cbWndExtra: c_int,
    pub hInstance: Hinstance,
    pub hIcon: Hicon,
    pub hCursor: Hcursor,
    pub hbrBackground: Hbrush,
    pub lpszMenuName: Pcwstr,
    pub lpszClassName: Pcwstr,
}

impl Default for WndClassW {
    fn default() -> Self {
        Self {
            style: 0,
            lpfnWndProc: None,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: 0,
            hIcon: 0,
            hCursor: 0,
            hbrBackground: 0,
            lpszMenuName: std::ptr::null(),
            lpszClassName: std::ptr::null(),
        }
    }
}

/// `NOTIFYICONDATAW` 的超时/版本联合体；只需要知道它与 `u32` 同宽。
#[repr(C)]
#[derive(Clone, Copy)]
pub union NotifyIconDataAnonymous {
    pub uTimeout: u32,
    pub uVersion: u32,
}

/// `GUID`：16 字节、按 4 字节对齐（必须对齐到 `u32`，用 `[u8; 16]` 会把整个结构的
/// 偏移算错——`NOTIFYICONDATAW` 的大小是 shell 校验的，`cbSize` 里写的就是它）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NotifyIconDataW {
    pub cbSize: u32,
    pub hWnd: Hwnd,
    pub uID: u32,
    pub uFlags: u32,
    pub uCallbackMessage: u32,
    pub hIcon: Hicon,
    pub szTip: [u16; TIP_CHARS],
    pub dwState: u32,
    pub dwStateMask: u32,
    pub szInfo: [u16; 256],
    pub Anonymous: NotifyIconDataAnonymous,
    pub szInfoTitle: [u16; 64],
    pub dwInfoFlags: u32,
    pub guidItem: Guid,
    pub hBalloonIcon: Hicon,
}

/// 编译期自证：`NOTIFYICONDATAW` 的 x64 尺寸是 976 字节（Vista+ 版本，`uTimeout` 为 4 字节）。
/// shell 用 `cbSize` 校验这个结构，字段漏一个或对齐算错都会让 `Shell_NotifyIconW` 直接失败
/// 而现象只是「图标没出现」——所以用一条编译期断言把它钉住，不靠运行期试。
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<NotifyIconDataW>() == 976);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<NotifyIconDataW>() == 956);

impl Default for NotifyIconDataW {
    fn default() -> Self {
        Self {
            cbSize: std::mem::size_of::<NotifyIconDataW>() as u32,
            hWnd: 0,
            uID: 0,
            uFlags: 0,
            uCallbackMessage: 0,
            hIcon: 0,
            szTip: [0; TIP_CHARS],
            dwState: 0,
            dwStateMask: 0,
            szInfo: [0; 256],
            Anonymous: NotifyIconDataAnonymous { uTimeout: 0 },
            szInfoTitle: [0; 64],
            dwInfoFlags: 0,
            guidItem: Guid::default(),
            hBalloonIcon: 0,
        }
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    pub fn RegisterClassW(class: *const WndClassW) -> u16;
    pub fn CreateWindowExW(
        ex_style: u32,
        class_name: Pcwstr,
        window_name: Pcwstr,
        style: c_uint,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        parent: Hwnd,
        menu: Hmenu,
        instance: Hinstance,
        param: *mut c_void,
    ) -> Hwnd;
    pub fn DefWindowProcW(hwnd: Hwnd, message: u32, w_param: Wparam, l_param: Lparam) -> Lresult;
    pub fn DestroyWindow(hwnd: Hwnd) -> c_int;
    pub fn ShowWindow(hwnd: Hwnd, command: c_int) -> c_int;
    pub fn SetForegroundWindow(hwnd: Hwnd) -> c_int;
    pub fn GetMessageW(message: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> c_int;
    pub fn TranslateMessage(message: *const Msg) -> c_int;
    pub fn DispatchMessageW(message: *const Msg) -> Lresult;
    pub fn PostQuitMessage(code: c_int);
    pub fn PostMessageW(hwnd: Hwnd, message: u32, w_param: Wparam, l_param: Lparam) -> c_int;
    pub fn LoadIconW(instance: Hinstance, name: Pcwstr) -> Hicon;
    pub fn LoadCursorW(instance: Hinstance, name: Pcwstr) -> Hcursor;
    pub fn GetModuleHandleW(name: Pcwstr) -> Hinstance;
    pub fn CreateIconFromResourceEx(
        bits: *const u8,
        size: u32,
        icon: c_int,
        version: u32,
        width: c_int,
        height: c_int,
        flags: u32,
    ) -> Hicon;
    pub fn DestroyIcon(icon: Hicon) -> c_int;
    pub fn GetSystemMetrics(index: c_int) -> c_int;
    pub fn CreatePopupMenu() -> Hmenu;
    pub fn DestroyMenu(menu: Hmenu) -> c_int;
    pub fn AppendMenuW(menu: Hmenu, flags: u32, id: usize, text: Pcwstr) -> c_int;
    pub fn TrackPopupMenu(
        menu: Hmenu,
        flags: u32,
        x: c_int,
        y: c_int,
        reserved: c_int,
        hwnd: Hwnd,
        rect: *const c_void,
    ) -> c_int;
    pub fn GetCursorPos(point: *mut Point) -> c_int;
    /// 按类名/窗口标题找顶层窗口（隐藏窗口也能找到）；标题传空指针表示不限。
    pub fn FindWindowW(class_name: Pcwstr, window_name: Pcwstr) -> Hwnd;
    /// 取窗口所属进程号；返回线程号（失败为 0）。
    pub fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
    /// 给窗口挂/摘定时器（托盘用它周期检查桌面端是否在运行）。
    pub fn SetTimer(hwnd: Hwnd, id: usize, elapse: u32, func: *const c_void) -> usize;
    pub fn KillTimer(hwnd: Hwnd, id: usize) -> c_int;
}

#[link(name = "shell32")]
unsafe extern "system" {
    pub fn Shell_NotifyIconW(message: u32, data: *const NotifyIconDataW) -> c_int;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    pub fn RegCreateKeyExW(
        key: Hkey,
        sub_key: Pcwstr,
        reserved: u32,
        class: Pcwstr,
        options: u32,
        sam: u32,
        security: *const c_void,
        result: *mut Hkey,
        disposition: *mut u32,
    ) -> c_int;
    pub fn RegOpenKeyExW(
        key: Hkey,
        sub_key: Pcwstr,
        options: u32,
        sam: u32,
        result: *mut Hkey,
    ) -> c_int;
    pub fn RegSetValueExW(
        key: Hkey,
        value_name: Pcwstr,
        reserved: u32,
        kind: u32,
        data: *const u8,
        bytes: u32,
    ) -> c_int;
    pub fn RegQueryValueExW(
        key: Hkey,
        value_name: Pcwstr,
        reserved: *mut u32,
        kind: *mut u32,
        data: *mut u8,
        bytes: *mut u32,
    ) -> c_int;
    pub fn RegDeleteValueW(key: Hkey, value_name: Pcwstr) -> c_int;
    pub fn RegCloseKey(key: Hkey) -> c_int;
}

/// 把一段文本转成以 NUL 结尾的 UTF-16（Win32 的 `LPCWSTR`）。
pub fn wide(text: &str) -> Vec<u16> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    units
}

/// 把文本写进定长 UTF-16 缓冲（截断到 `capacity - 1`，留一个 NUL）。
pub fn write_fixed(buffer: &mut [u16], text: &str) {
    let capacity = buffer.len().saturating_sub(1);
    let mut written = 0usize;
    for unit in text.encode_utf16().take(capacity) {
        buffer[written] = unit;
        written += 1;
    }
    for slot in buffer.iter_mut().skip(written) {
        *slot = 0;
    }
}
