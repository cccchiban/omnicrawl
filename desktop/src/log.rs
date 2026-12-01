//! 极简日志：把启动、失败、提交这类事件追加到程序目录下的 `logs/desktop.log`。
//!
//! 只做「出问题时有东西可查」，不做分级与轮转；单文件超过 4MB 就从 0 重写。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: u64 = 4 * 1024 * 1024;

/// 日志路径：程序目录下 `logs/desktop.log`；拿不到程序目录时退到系统临时目录。
fn path() -> PathBuf {
    let base = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    base.join("logs").join("desktop.log")
}

/// 追加一行。写不进去就算了：日志失败不该影响界面。
pub fn line(text: &str) {
    let path = path();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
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
