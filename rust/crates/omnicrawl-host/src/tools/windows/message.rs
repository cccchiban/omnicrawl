//! 后台输入：把鼠标/键盘事件直接投进目标窗口的线程队列。
//!
//! 这一层不碰 `SendInput`，因此：
//! - 系统光标不动（`GetCursorPos` 不变）；
//! - 前台窗口不变（不调用 `SetForegroundWindow`）；
//! - 全局异步键态不变（代价是轮询 `GetAsyncKeyState` 的程序收不到，见 `docs` 的能力边界）。
//!
//! 三个必须做的细节，缺一个就会「消息发出去了但界面没反应」：
//! 1. **窗口内激活握手**：`WM_MOUSEACTIVATE` → `WM_MOUSEMOVE` → `WM_SETFOCUS`。
//!    只 post 一个 `WM_LBUTTONDOWN` 很多框架会直接丢。**`WM_ACTIVATE` 不能发**：
//!    它一旦进 `DefWindowProc`，系统前台会真的切到目标窗口（见 `arm` 的注释）。
//! 2. **键盘发给焦点子窗口**：顶层窗口收到 `WM_KEYDOWN` 不会转给编辑框。
//! 3. **抬起兜底**：任何一步失败都要把按下的键/鼠标补一条 up，否则目标停在按下态。

use std::time::Duration;

use serde_json::{json, Value};

use super::super::error::ToolError;
use super::ffi;
use super::target::Target;

/// 后台输入的坐标系：默认客户区，脚本里写窗口相对坐标时不用自己减原点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordSpace {
    Client,
    Screen,
}

impl CoordSpace {
    pub const VALUES: [&'static str; 2] = ["client", "screen"];

    pub fn parse(value: Option<&Value>) -> Result<Self, ToolError> {
        let raw = match value {
            None | Some(Value::Null) => return Ok(Self::Client),
            Some(Value::String(text)) => text.trim().to_lowercase(),
            Some(other) => {
                return Err(ToolError::new(format!(
                    "coord 必须是字符串，当前为 {}。",
                    super::args::argument_text(Some(other))
                )))
            }
        };
        match raw.as_str() {
            "client" => Ok(Self::Client),
            "screen" => Ok(Self::Screen),
            _ => Err(ToolError::new(format!(
                "coord 不支持：{raw}。可用值：{}。",
                Self::VALUES.join("、")
            ))),
        }
    }
}

/// 输入通道。`Auto` 在给了窗口句柄时等于 `Message`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Auto,
    Message,
    Foreground,
}

impl InputMode {
    pub const VALUES: [&'static str; 3] = ["auto", "message", "foreground"];

    pub fn parse(value: Option<&Value>) -> Result<Self, ToolError> {
        let raw = match value {
            None | Some(Value::Null) => return Ok(Self::Auto),
            Some(Value::String(text)) => text.trim().to_lowercase(),
            Some(other) => {
                return Err(ToolError::new(format!(
                    "mode 必须是字符串，当前为 {}。",
                    super::args::argument_text(Some(other))
                )))
            }
        };
        match raw.as_str() {
            "auto" => Ok(Self::Auto),
            "message" => Ok(Self::Message),
            "foreground" => Ok(Self::Foreground),
            _ => Err(ToolError::new(format!(
                "mode 不支持：{raw}。可用值：{}。",
                Self::VALUES.join("、")
            ))),
        }
    }
}

/// 一次后台输入会话：记住最后位置与按下的键，异常路径统一抬起。
pub struct Session<'a> {
    _dpi: ffi::DpiGuard,
    target: &'a Target,
    space: CoordSpace,
    last_point: Option<(i64, i64)>,
    pressed: Option<String>,
    focus: ffi::Hwnd,
}

impl<'a> Session<'a> {
    pub fn new(target: &'a Target, space: CoordSpace) -> Self {
        // Windows 按接收窗口的 DPI 转换鼠标消息，发送线程保持物理像素。
        let _dpi = ffi::DpiGuard::enter();
        let focus = focus_child(target);
        Self {
            _dpi,
            target,
            space,
            last_point: None,
            pressed: None,
            focus,
        }
    }

    pub(super) fn client_point(&self, x: i64, y: i64) -> Result<(i64, i64), ToolError> {
        let (x, y) = match self.space {
            CoordSpace::Client => (x, y),
            CoordSpace::Screen => self.target.to_client(x, y),
        };
        if x < 0 || y < 0 || x >= self.target.client_width || y >= self.target.client_height {
            return Err(ToolError::new(format!(
                "坐标 ({x}, {y}) 超出目标窗口客户区（{}×{}，原点 {}，{}）：后台输入按客户区定位，screen 坐标系请传 coord=screen。",
                self.target.client_width,
                self.target.client_height,
                self.target.client_left,
                self.target.client_top
            )));
        }
        Ok((x, y))
    }

    /// 窗口内激活握手：只让目标线程认为「有人在点我」，不动系统前台。
    ///
    /// **不发送 `WM_ACTIVATE`**：实测（`handshake_foreground_probe`）只要把它送进
    /// `DefWindowProc`，无论 `wParam` 是 `WA_CLICKACTIVE` 还是 `WA_ACTIVE`，系统前台都会
    /// 真的切到目标窗口——那就等于偷偷抢了用户的焦点，和「后台操作」的承诺相反。
    /// `WM_MOUSEACTIVATE`、`WM_MOUSEMOVE`、`WM_SETFOCUS` 都只影响目标线程内部状态。
    fn arm(&self) -> Result<(), ToolError> {
        let hwnd = self.target.handle as ffi::Hwnd;
        let point = self.last_point.unwrap_or((1, 1));
        let lparam = pack(point.0 as i16, point.1 as i16);
        let _ = send_timeout(
            hwnd,
            ffi::WM_MOUSEACTIVATE,
            hwnd as usize,
            pack(ffi::HTCLIENT as i16, ffi::WM_LBUTTONDOWN as i16),
            120,
        );
        let _ = send_timeout(hwnd, ffi::WM_MOUSEMOVE, 0, lparam, 120);
        let _ = send_timeout(self.focus, ffi::WM_SETFOCUS, self.focus as usize, 0, 120);
        Ok(())
    }

    pub fn move_to(&mut self, x: i64, y: i64) -> Result<Value, ToolError> {
        let (cx, cy) = self.client_point(x, y)?;
        self.arm()?;
        post(
            self.target.handle as ffi::Hwnd,
            ffi::WM_MOUSEMOVE,
            self.button_state(),
            pack(cx as i16, cy as i16),
        )?;
        self.last_point = Some((cx, cy));
        Ok(json!({"action": "move", "x": cx, "y": cy, "coord": "client"}))
    }

    pub fn click(
        &mut self,
        x: i64,
        y: i64,
        button: &str,
        clicks: i64,
        hold_ms: i64,
    ) -> Result<Value, ToolError> {
        let (cx, cy) = self.client_point(x, y)?;
        let (down_message, up_message, down_state, extra) = button_messages(button)?;
        self.arm()?;
        post(
            self.target.handle as ffi::Hwnd,
            ffi::WM_MOUSEMOVE,
            0,
            pack(cx as i16, cy as i16),
        )?;
        self.last_point = Some((cx, cy));
        let hold = hold_ms.max(0) as u64;
        for _ in 0..clicks {
            post(
                self.target.handle as ffi::Hwnd,
                down_message,
                down_state | extra,
                pack(cx as i16, cy as i16),
            )?;
            std::thread::sleep(Duration::from_millis(if hold > 0 { hold } else { 12 }));
            post(
                self.target.handle as ffi::Hwnd,
                up_message,
                extra,
                pack(cx as i16, cy as i16),
            )?;
            if clicks > 1 {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        let mut payload = json!({
            "action": "click",
            "x": cx,
            "y": cy,
            "coord": "client",
            "button": button,
            "clicks": clicks,
            "input": "message",
        });
        if hold_ms > 0 {
            payload["hold_ms"] = Value::from(hold_ms);
        }
        Ok(payload)
    }

    pub fn press(
        &mut self,
        position: Option<(i64, i64)>,
        button: &str,
    ) -> Result<Value, ToolError> {
        self.release()?;
        if let Some((x, y)) = position {
            self.move_to(x, y)?;
        }
        let (cx, cy) = self.last_point.unwrap_or((1, 1));
        let (down_message, _, down_state, extra) = button_messages(button)?;
        self.arm()?;
        post(
            self.target.handle as ffi::Hwnd,
            down_message,
            down_state | extra,
            pack(cx as i16, cy as i16),
        )?;
        self.pressed = Some(button.to_string());
        Ok(json!({
            "action": "press",
            "button": button,
            "x": cx,
            "y": cy,
            "input": "message",
        }))
    }

    pub fn release(&mut self) -> Result<Value, ToolError> {
        let Some(button) = self.pressed.clone() else {
            return Ok(json!({"action": "release", "button": Value::Null, "input": "message"}));
        };
        let (_, up_message, _, extra) = button_messages(&button)?;
        let (cx, cy) = self.last_point.unwrap_or((1, 1));
        post(
            self.target.handle as ffi::Hwnd,
            up_message,
            extra,
            pack(cx as i16, cy as i16),
        )?;
        self.pressed = None;
        Ok(json!({"action": "release", "button": button, "input": "message"}))
    }

    pub fn wheel(&mut self, position: Option<(i64, i64)>, delta: i64) -> Result<Value, ToolError> {
        if let Some((x, y)) = position {
            self.move_to(x, y)?;
        }
        let (cx, cy) = self.last_point.unwrap_or((1, 1));
        // 滚轮的 lParam 用**屏幕**坐标，这是 Win32 里少数几个不按客户区走的鼠标消息。
        let screen_x = self.target.client_left + cx;
        let screen_y = self.target.client_top + cy;
        let wparam = ((delta as i16 as u16 as usize) << 16) | (self.button_state() & 0xFFFF);
        self.arm()?;
        post(
            self.target.handle as ffi::Hwnd,
            ffi::WM_MOUSEWHEEL,
            wparam,
            pack(screen_x as i16, screen_y as i16),
        )?;
        Ok(json!({
            "action": "scroll",
            "wheel_delta": delta,
            "x": cx,
            "y": cy,
            "input": "message",
        }))
    }

    /// 依次按下再逆序抬起：`ctrl+s` 是 ctrl 按下、s 按下/抬起、ctrl 抬起。
    pub fn keys(&mut self, keys: &[String], presses: i64) -> Result<Value, ToolError> {
        self.arm()?;
        for _ in 0..presses {
            for key in keys {
                key_message(self.focus, key, true)?;
                std::thread::sleep(Duration::from_millis(8));
            }
            for key in keys.iter().rev() {
                key_message(self.focus, key, false)?;
                std::thread::sleep(Duration::from_millis(8));
            }
            if presses > 1 {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        Ok(json!({"action": "key", "keys": keys, "presses": presses, "input": "message"}))
    }

    pub fn text(&mut self, text: &str) -> Result<Value, ToolError> {
        self.arm()?;
        let mut sent = 0usize;
        for unit in text.encode_utf16() {
            // WM_CHAR 的 lParam 表示重复次数 1；字符本身在 wParam。
            post(self.focus, ffi::WM_CHAR, unit as usize, pack(1, 0) as isize)?;
            sent += 1;
            // 一次灌太多会把队列塞满、目标来不及处理；每 32 个码元让一下。
            if sent % 32 == 0 {
                std::thread::sleep(Duration::from_millis(6));
            }
        }
        Ok(json!({
            "action": "type_text",
            "text_length": text.chars().count(),
            "input": "message",
        }))
    }

    fn button_state(&self) -> usize {
        match self.pressed.as_deref() {
            Some("left") => ffi::MK_LBUTTON,
            Some("right") => ffi::MK_RBUTTON,
            Some("middle") => ffi::MK_MBUTTON,
            Some("back") => ffi::MK_XBUTTON1,
            Some("forward") => ffi::MK_XBUTTON2,
            _ => 0,
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if self.pressed.is_some() {
            let _ = self.release();
        }
    }
}

fn button_messages(button: &str) -> Result<(u32, u32, usize, usize), ToolError> {
    Ok(match button {
        "left" => (ffi::WM_LBUTTONDOWN, ffi::WM_LBUTTONUP, ffi::MK_LBUTTON, 0),
        "right" => (ffi::WM_RBUTTONDOWN, ffi::WM_RBUTTONUP, ffi::MK_RBUTTON, 0),
        "middle" => (ffi::WM_MBUTTONDOWN, ffi::WM_MBUTTONUP, ffi::MK_MBUTTON, 0),
        // 侧键的键号写在 wParam 的高位，不在 lParam。
        "back" => (
            ffi::WM_XBUTTONDOWN,
            ffi::WM_XBUTTONUP,
            0,
            (ffi::XBUTTON1 << 16) as usize,
        ),
        "forward" => (
            ffi::WM_XBUTTONDOWN,
            ffi::WM_XBUTTONUP,
            0,
            (ffi::XBUTTON2 << 16) as usize,
        ),
        other => {
            return Err(ToolError::new(format!(
                "button 不支持：{other}。可用值：left、right、middle、back、forward。"
            )))
        }
    })
}

/// 焦点子窗口：编辑框、Chromium 的渲染子窗都靠它收键。
fn focus_child(target: &Target) -> ffi::Hwnd {
    let hwnd = target.handle as ffi::Hwnd;
    let thread = unsafe { ffi::GetWindowThreadProcessId(hwnd, std::ptr::null_mut()) };
    if thread != 0 {
        let mut info = ffi::GuiThreadInfo::default();
        info.cb_size = std::mem::size_of::<ffi::GuiThreadInfo>() as u32;
        if unsafe { ffi::GetGUIThreadInfo(thread, &mut info) } != 0
            && !info.focus.is_null()
            && unsafe { ffi::IsChild(hwnd, info.focus) } != 0
        {
            return info.focus;
        }
    }
    hwnd
}

fn key_message(hwnd: ffi::Hwnd, key: &str, down: bool) -> Result<(), ToolError> {
    let name = super::input::validate_key(key)?;
    let Some(code) = super::input::virtual_key_code(&name) else {
        return Err(ToolError::new(format!("未知按键：{name}。")));
    };
    let scan = unsafe { ffi::MapVirtualKeyW(code, ffi::MAPVK_VK_TO_VSC) } as isize;
    let mut lparam: isize = 1 | (scan << 16);
    if is_extended(code) {
        lparam |= 1 << 24;
    }
    if !down {
        lparam |= 1 << 30; // 上一次状态：按下
        lparam |= 0x8000_0000u32 as i32 as isize; // 转换状态：正在抬起（第 31 位）
    }
    let message = if down { ffi::WM_KEYDOWN } else { ffi::WM_KEYUP };
    post(hwnd, message, code as usize, lparam)
}

fn is_extended(code: u32) -> bool {
    matches!(
        code,
        0x21..=0x2E // PageUp/PageDown/End/Home/方向键/Insert/Delete
            | 0x5B..=0x5D // 左 Win / 右 Win / Apps
            | 0x6F // 数字键盘除号
            | 0x90 // NumLock
            | 0xA3 // 右 Ctrl
            | 0xA5 // 右 Alt
    )
}

fn pack(low: i16, high: i16) -> isize {
    ((high as u16 as u32) << 16) as isize | (low as u16 as u32) as isize
}

fn post(hwnd: ffi::Hwnd, message: u32, wparam: usize, lparam: isize) -> Result<(), ToolError> {
    let posted = unsafe { ffi::PostMessageW(hwnd, message, wparam, lparam) };
    if posted != 0 {
        return Ok(());
    }
    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
    if code == ffi::ERROR_ACCESS_DENIED {
        return Err(ToolError::new(
            "目标窗口以更高权限运行，后台消息被 UIPI 拦截：请用同等权限重启 OmniCrawl，或改用前台模式。",
        ));
    }
    Err(ToolError::new(format!(
        "发送窗口消息失败：{}（错误码 {code}）。",
        std::io::Error::from_raw_os_error(code as i32)
            .to_string()
            .replace(&format!(" (os error {code})"), "")
    )))
}

fn send_timeout(
    hwnd: ffi::Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
    milliseconds: u32,
) -> Result<isize, ToolError> {
    let mut result: usize = 0;
    let value = unsafe {
        ffi::SendMessageTimeoutW(
            hwnd,
            message,
            wparam,
            lparam,
            ffi::SMTO_ABORTIFHUNG,
            milliseconds,
            &mut result,
        )
    };
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coord_space_defaults_to_client() {
        assert_eq!(CoordSpace::parse(None).unwrap(), CoordSpace::Client);
    }

    #[test]
    fn coord_space_rejects_unknown_values() {
        let error = CoordSpace::parse(Some(&json!("window"))).unwrap_err();
        assert!(error.message.contains("client、screen"));
    }

    #[test]
    fn input_mode_defaults_to_auto() {
        assert_eq!(InputMode::parse(None).unwrap(), InputMode::Auto);
        assert_eq!(
            InputMode::parse(Some(&json!("message"))).unwrap(),
            InputMode::Message
        );
    }

    #[test]
    fn lparam_packs_client_coordinates() {
        assert_eq!(pack(10, 20), ((20u32 << 16) | 10) as isize);
        // 负数坐标不能串到高位：两个 16 位域各自截断。
        assert_eq!(pack(-1, 0), 0x0000_FFFF);
    }

    #[test]
    fn side_buttons_use_the_high_word() {
        let (down, up, state, extra) = button_messages("back").unwrap();
        assert_eq!(down, ffi::WM_XBUTTONDOWN);
        assert_eq!(up, ffi::WM_XBUTTONUP);
        assert_eq!(state, 0);
        assert_eq!(extra, (ffi::XBUTTON1 << 16) as usize);
    }

    #[test]
    #[ignore = "需要 Windows 消息窗口"]
    fn messages_to_unaware_window_use_its_logical_pixels() {
        let window =
            super::super::test_support::TestWindow::with_dpi("OmniCrawlUnawareMessageTest", false);
        let target = Target::resolve(window.handle).unwrap();
        let mut session = Session::new(&target, CoordSpace::Client);
        let x = target.monitor_dpi as i64;
        session.click(x, x, "left", 1, 0).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        let expected = target.dpi as i16;
        assert!(
            window
                .messages()
                .iter()
                .any(|(msg, point, _)| *msg == ffi::WM_LBUTTONDOWN
                    && *point == pack(expected, expected)),
            "{target:?} {:?}",
            window.messages()
        );
    }

    /// 真实窗口冒烟：手工执行 `cargo test -- --ignored`。
    ///
    /// 自建一个窗口并跑消息循环，然后走 `Session` 投递点击与文本，验证消息真的
    /// 进入了目标线程队列（而不是像 `SendInput` 那样落到前台）。
    #[test]
    #[ignore = "需要真实桌面：创建一个窗口并投递消息"]
    fn messages_reach_a_real_window_queue() {
        let window = super::super::test_support::TestWindow::spawn("OmniCrawlMessageTest");
        let target = Target::resolve(window.handle).expect("解析测试窗口");
        let mut session = Session::new(&target, CoordSpace::Client);
        session.click(10, 20, "left", 1, 0).expect("投递点击");
        session.text("hi").expect("投递文本");
        std::thread::sleep(Duration::from_millis(300));

        let received = window.messages();
        assert!(
            received
                .iter()
                .any(|(message, lparam, _)| *message == ffi::WM_LBUTTONDOWN
                    && *lparam == pack(10, 20)),
            "没有收到按下消息：{received:?}"
        );
        assert!(
            received
                .iter()
                .any(|(message, _, _)| *message == ffi::WM_LBUTTONUP),
            "没有收到抬起消息：{received:?}"
        );
        let chars: Vec<usize> = received
            .iter()
            .filter(|(message, _, _)| *message == ffi::WM_CHAR)
            .map(|(_, _, wparam)| *wparam)
            .collect();
        assert_eq!(
            chars,
            vec!['h' as usize, 'i' as usize],
            "字符消息不对：{received:?}"
        );
    }
}
