//! 极简日志：把启动、失败、提交这类事件追加到日志目录下的 `desktop.log`。
//!
//! 只做「出问题时有东西可查」，不做分级与轮转；单文件超过 4MB 就从 0 重写。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: u64 = 4 * 1024 * 1024;

/// 日志目录：`%LOCALAPPDATA%\OmniCrawl\logs`。
///
/// 装到 `Program Files` 之后程序目录对普通用户是只读的，日志写在 exe 旁边会静默失败；
/// 用户级目录既能写，卸载时也不必动用户的记录。拿不到 `LOCALAPPDATA`（非 Windows 或
/// 精简环境）时才退回程序目录，再不行退到系统临时目录。
pub fn dir() -> PathBuf {
    if let Some(base) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        return base.join("OmniCrawl").join("logs");
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))
        .map(|base| base.join("logs"))
        .unwrap_or_else(|| std::env::temp_dir().join("OmniCrawl").join("logs"))
}

/// 日志文件路径。
pub fn path() -> PathBuf {
    dir().join("desktop.log")
}

/// 详情追踪：只在设了 `OMNI_UI_TRACE` 环境变量时才写。
///
/// 用来核对「这个点击到底落到哪个控件上」这类问题（自绘标题栏、窗口按钮），
/// 平时一行日志都不产生。
pub fn trace(text: &str) {
    if std::env::var_os("OMNI_UI_TRACE").is_some() {
        line(text);
    }
}

/// 追加一行。写不进去就算了：日志失败不该影响界面。
pub fn line(text: &str) {
    let path = path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::metadata(&path)
        .map(|meta| meta.len() > LIMIT)
        .unwrap_or(false)
    {
        let _ = fs::File::create(&path);
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{stamp} {text}");
    }
}
