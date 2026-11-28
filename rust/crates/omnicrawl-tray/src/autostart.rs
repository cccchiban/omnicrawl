//! 开机自启动：登记与撤销用户级 `Run` 项（`HKCU\...\Run`，不需要管理员权限）。
//!
//! 写进去的命令行固定是 `omnicrawl-tray --background`：托盘进程没有窗口，因此开机之后的
//! 表现是「静默、无窗口、后台常驻」，与工作台里的「开机自启动」开关描述一致。
//!
//! 三处边界：
//!
//! * **只写用户级**：`HKLM` 需要管理员权限，也不该由 Agent 悄悄改动；
//! * **登记即真值**：开关状态以登记表为准，而不是以 `[background] autostart` 为准——
//!   用户可能手工删了那条 Run 项，界面上就不该继续显示「已开启」；
//! * **非 Windows 明确不支持**：不静默成功，读与写都回一句可读的原因。

use std::path::{Path, PathBuf};

use omnicrawl_config::core::runtime::ConfigEnvironment;

/// 自启动项的登记表路径（用户级）。
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// 自启动项的名字。
pub const RUN_VALUE_NAME: &str = "OmniCrawl";
/// 静默启动参数：与托盘自己的 `--background` 判定同字面量。
pub const BACKGROUND_FLAG: &str = "--background";

/// 当前平台能不能登记自启动。
pub fn autostart_supported() -> bool {
    cfg!(windows)
}

/// 开机自启动写进登记表的完整命令行。
///
/// 路径带引号：`Run` 项里的命令行由系统直接拼接执行，路径含空格时不加引号会被截断成
/// 前半段（用户目录经常带空格，这不是罕见情形）。
pub fn autostart_command(program: &Path) -> String {
    format!("\"{}\" {BACKGROUND_FLAG}", program.display())
}

/// 托盘程序的位置：与 [`crate::tray_program`] 同一份解析。
///
/// 登记表里必须写**绝对路径**：开机时的工作目录与用户当前目录无关，相对路径拉不起来。
fn absolute_tray_program() -> Result<PathBuf, String> {
    let program = crate::tray_program();
    if program.is_absolute() {
        return Ok(program);
    }
    // 解析到 PATH 上的同名程序也算绝对路径；解析不到就如实报错，不写一条拉不起来的登记。
    which(&program).ok_or_else(|| {
        format!(
            "找不到托盘程序 {}：请确认它与 omnicrawl 安装在同一目录。",
            program.display()
        )
    })
}

/// 在 `PATH` 上找可执行文件（只按文件名匹配，够用于定位安装目录里的同名程序）。
fn which(name: &Path) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// 登记开机自启动；返回写进登记表的命令行。
pub fn enable_autostart() -> Result<String, String> {
    if !autostart_supported() {
        return Err("当前平台不支持开机自启动（只有 Windows 支持）。".to_string());
    }
    let program = absolute_tray_program()?;
    let command = autostart_command(&program);
    imp::set_run_value(&command)?;
    Ok(command)
}

/// 撤销开机自启动；本来就没有时也算成功（幂等）。
pub fn disable_autostart() -> Result<(), String> {
    if !autostart_supported() {
        return Err("当前平台不支持开机自启动（只有 Windows 支持）。".to_string());
    }
    imp::delete_run_value()
}

/// 现在是否登记了自启动：以登记表为准。
pub fn autostart_enabled() -> bool {
    if !autostart_supported() {
        return false;
    }
    imp::run_value().is_some()
}

/// 登记表里那条命令行（诊断与界面显示用）。
pub fn autostart_value() -> Option<String> {
    if !autostart_supported() {
        return None;
    }
    imp::run_value()
}

/// 后台进程的启动参数里有没有静默标记。
///
/// 托盘二进制用它区分「前台跑一次（排障）」与「开机静默拉起」——两种形态的界面表现相同，
/// 差别在于前者写日志行、后者不打扰用户。
pub fn wants_background(argv: &[String]) -> bool {
    argv.iter().any(|arg| arg == BACKGROUND_FLAG)
}

/// 由配置决定的期望状态：`[background] autostart`。
///
/// 只是「用户想要什么」，与登记表里的实际状态分开读——两者不一致时界面要如实显示差异。
pub fn configured_autostart(environment: &ConfigEnvironment) -> bool {
    omnicrawl_config::features::background::load_background_config(environment, None)
        .map(|config| config.autostart)
        .unwrap_or(false)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::ffi;

    /// 打开（并按需创建）`Run` 项。
    fn open_key(sam: u32, create: bool) -> Result<ffi::Hkey, String> {
        let sub_key = ffi::wide(RUN_KEY);
        let mut key: ffi::Hkey = 0;
        let mut disposition: u32 = 0;
        let result = unsafe {
            if create {
                ffi::RegCreateKeyExW(
                    ffi::HKEY_CURRENT_USER,
                    sub_key.as_ptr(),
                    0,
                    std::ptr::null(),
                    0,
                    sam,
                    std::ptr::null(),
                    &mut key,
                    &mut disposition,
                )
            } else {
                ffi::RegOpenKeyExW(ffi::HKEY_CURRENT_USER, sub_key.as_ptr(), 0, sam, &mut key)
            }
        };
        if result != ffi::ERROR_SUCCESS {
            return Err(format!("打开自启动登记项失败（错误码 {result}）。"));
        }
        Ok(key)
    }

    /// 写一条 `REG_SZ` 值。
    pub(super) fn set_run_value(command: &str) -> Result<(), String> {
        let key = open_key(ffi::KEY_SET_VALUE, true)?;
        let name = ffi::wide(RUN_VALUE_NAME);
        // `REG_SZ` 的数据要含结尾 NUL，长度按字节算。
        let data = ffi::wide(command);
        let bytes = (data.len() * std::mem::size_of::<u16>()) as u32;
        let result = unsafe {
            ffi::RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                ffi::REG_SZ,
                data.as_ptr().cast(),
                bytes,
            )
        };
        unsafe {
            ffi::RegCloseKey(key);
        }
        if result != ffi::ERROR_SUCCESS {
            return Err(format!("写入自启动登记项失败（错误码 {result}）。"));
        }
        Ok(())
    }

    /// 删掉那条值；不存在也算成功。
    pub(super) fn delete_run_value() -> Result<(), String> {
        let key = match open_key(ffi::KEY_SET_VALUE, false) {
            Ok(key) => key,
            // 连 `Run` 项都没有（干净的用户配置）：没有可删的东西。
            Err(_) => return Ok(()),
        };
        let name = ffi::wide(RUN_VALUE_NAME);
        let result = unsafe { ffi::RegDeleteValueW(key, name.as_ptr()) };
        unsafe {
            ffi::RegCloseKey(key);
        }
        // `ERROR_FILE_NOT_FOUND`：本来就没登记，幂等成功。
        if result != ffi::ERROR_SUCCESS && result != ffi::ERROR_FILE_NOT_FOUND {
            return Err(format!("删除自启动登记项失败（错误码 {result}）。"));
        }
        Ok(())
    }

    /// 读回那条值；没有登记时返回 `None`。
    pub(super) fn run_value() -> Option<String> {
        let key = open_key(ffi::KEY_QUERY_VALUE, false).ok()?;
        let name = ffi::wide(RUN_VALUE_NAME);
        let mut bytes: u32 = 0;
        let mut kind: u32 = 0;
        let probe = unsafe {
            ffi::RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut bytes,
            )
        };
        if probe != ffi::ERROR_SUCCESS || bytes == 0 {
            unsafe {
                ffi::RegCloseKey(key);
            }
            return None;
        }
        let mut buffer = vec![0u8; bytes as usize];
        let read = unsafe {
            ffi::RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                buffer.as_mut_ptr(),
                &mut bytes,
            )
        };
        unsafe {
            ffi::RegCloseKey(key);
        }
        if read != ffi::ERROR_SUCCESS || kind != ffi::REG_SZ {
            return None;
        }
        let units: Vec<u16> = buffer
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    }
}

#[cfg(not(windows))]
mod imp {
    pub(super) fn set_run_value(_command: &str) -> Result<(), String> {
        Err("当前平台不支持开机自启动（只有 Windows 支持）。".to_string())
    }

    pub(super) fn delete_run_value() -> Result<(), String> {
        Err("当前平台不支持开机自启动（只有 Windows 支持）。".to_string())
    }

    pub(super) fn run_value() -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_registered_command_quotes_the_path_and_asks_for_background() {
        let command =
            autostart_command(Path::new(r"C:\Program Files\OmniCrawl\omnicrawl-tray.exe"));
        assert_eq!(
            command,
            "\"C:\\Program Files\\OmniCrawl\\omnicrawl-tray.exe\" --background"
        );
        assert!(wants_background(&["--background".to_string()]));
        assert_eq!(
            wants_background(&["run".to_string()]),
            false,
            "前台跑一次不该被当成静默启动"
        );
    }

    #[test]
    fn the_value_name_matches_the_documented_one() {
        assert_eq!(RUN_VALUE_NAME, "OmniCrawl");
        assert!(RUN_KEY.ends_with(r"CurrentVersion\Run"));
    }
}
