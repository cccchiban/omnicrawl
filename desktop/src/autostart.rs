//! 开机自启：写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`。
//!
//! 用注册表而不是「启动」文件夹里的快捷方式：一条字符串值就够，读写都能立刻回读确认，
//! 卸载/关闭时删掉即可。写进去的命令行带 `--minimized`——自启的实例直接藏进托盘，
//! 不抢用户正在干的活的焦点。
//!
//! 只动当前用户（HKCU），不需要管理员权限，也不影响别的账户。

/// 注册表里的值名：任务管理器「启动」页看到的就是它。
pub const VALUE_NAME: &str = "OmniCrawl Desktop";

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub use stub::*;

/// 要写进注册表的那条命令行。
pub fn command_line() -> String {
    let exe = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "omnicrawl-desktop.exe".to_string());
    // 路径带空格必须加引号，否则 Windows 会把前半截当程序名去找。
    format!("\"{exe}\" --minimized")
}

#[cfg(windows)]
mod imp {
    use std::ptr::null_mut;

    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
    };

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 打开（或创建）`Run` 键；`create` 为假时只读。
    fn open_key(create: bool) -> Result<HKEY, String> {
        let path = wide(RUN_KEY);
        let mut key: HKEY = null_mut();
        let status = unsafe {
            if create {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    std::ptr::null(),
                    0,
                    KEY_QUERY_VALUE | KEY_SET_VALUE,
                    std::ptr::null(),
                    &mut key,
                    null_mut(),
                )
            } else {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    KEY_QUERY_VALUE,
                    &mut key,
                )
            }
        };
        if status != 0 {
            return Err(format!("注册表打不开（错误码 {status}）"));
        }
        Ok(key)
    }

    /// 当前是否已登记开机自启。
    pub fn enabled() -> bool {
        let Ok(key) = open_key(false) else {
            return false;
        };
        let name = wide(super::VALUE_NAME);
        let mut size = 0_u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null(),
                null_mut(),
                null_mut(),
                &mut size,
            )
        };
        unsafe { RegCloseKey(key) };
        status == 0
    }

    /// 注册表里现在存的那条命令行（没登记时给空串）。
    pub fn registered_command() -> String {
        let Ok(key) = open_key(false) else {
            return String::new();
        };
        let name = wide(super::VALUE_NAME);
        let mut size = 0_u32;
        let mut status = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null(),
                null_mut(),
                null_mut(),
                &mut size,
            )
        };
        if status != 0 || size == 0 {
            unsafe { RegCloseKey(key) };
            return String::new();
        }
        let mut buffer = vec![0_u8; size as usize];
        status = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null(),
                null_mut(),
                buffer.as_mut_ptr(),
                &mut size,
            )
        };
        unsafe { RegCloseKey(key) };
        if status != 0 {
            return String::new();
        }
        // REG_SZ 是 UTF-16（尾部带一个 0），按 u16 读回来再去掉结尾的空。
        let units: Vec<u16> = buffer
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16_lossy(&units)
    }

    /// 打开或关闭开机自启；返回写进去（或删掉）之后的状态。
    pub fn set_enabled(flag: bool) -> Result<(), String> {
        let key = open_key(true)?;
        let name = wide(super::VALUE_NAME);
        let status = unsafe {
            if flag {
                let command = super::command_line();
                let data = wide(&command);
                RegSetValueExW(
                    key,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr() as *const u8,
                    (data.len() * 2) as u32,
                )
            } else {
                RegDeleteValueW(key, name.as_ptr())
            }
        };
        unsafe { RegCloseKey(key) };
        // 删除一个本来就不存在的值会返回 ERROR_FILE_NOT_FOUND(2)，那也算成功。
        if status != 0 && !(status == 2 && !flag) {
            return Err(format!("注册表写入失败（错误码 {status}）"));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod stub {
    pub fn enabled() -> bool {
        false
    }
    pub fn registered_command() -> String {
        String::new()
    }
    pub fn set_enabled(_flag: bool) -> Result<(), String> {
        Err("开机自启目前只实现了 Windows".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_quotes_the_exe() {
        let line = command_line();
        assert!(line.starts_with('"'), "路径必须带引号：{line}");
        assert!(line.ends_with("--minimized"));
    }
}
