//! `omnicrawl-tray`：后台常驻的托盘进程。
//!
//! 工作台（TUI）关掉之后，「常驻后台」的保证落在这里：本进程没有终端、没有主窗口，
//! 只在任务栏留一个图标，右键菜单里的「退出 OmniCrawl」结束它。
//!
//! 三个入口：
//!
//! * `omnicrawl-tray run`——前台方式起一个托盘进程（排障用，会复用已有的那一个）；
//! * `omnicrawl-tray --background`——静默方式，与开机自启动写进 Run 项的命令行一致；
//! * `omnicrawl-tray stop` / `status`——按 PID 文件停止与查询。
//!
//! 边界：
//!
//! * **单例**：托盘是整个用户一份的，重复拉起只是复用，不会出现两个图标；
//! * **托管连接器**：托盘运行期间按配置拉起并巡检 Telegram / 飞书 / QQ 等连接器，工作台
//!   关闭后连接器继续在后台运行；托盘退出时一并回收（见 [`connectors`]）。平台单例锁
//!   保证与工作台同时运行时同一平台只有一个活动连接器；
//! * **自启动只写用户级 Run 项**：不碰 HKLM，不需要管理员权限。

pub mod autostart;
pub mod connectors;
pub mod dream;
// Win32 符号只在 Windows 编译：其它平台没有这些库可链接。
#[cfg(windows)]
pub mod ffi;
#[cfg(windows)]
pub mod icon;
pub mod resident;
pub mod tray;
pub mod workspace_window;

pub use autostart::{
    autostart_command, autostart_enabled, autostart_supported, autostart_value,
    configured_autostart, disable_autostart, enable_autostart, wants_background, RUN_VALUE_NAME,
};
pub use connectors::{
    connector_specs, connector_specs_for, start_connector_worker, ConnectorGuard,
    CONNECTOR_RECONCILE_SECONDS,
};
pub use dream::{
    dream_once, dream_once_with, dream_program, dream_workspace, start_dream_worker,
    DREAM_POLL_SECONDS,
};
pub use resident::{
    clear_pid, ensure_running, ensure_running_with, is_running, live_pid, log_path, pid_path,
    stop, tray_program, write_pid, EnsureOutcome, TrayState, PID_FILENAME,
};
pub use tray::{run_tray, tray_supported};
pub use workspace_window::open_workspace_window;
