//! 后台活跃配置（`config.toml` 的 `[background]` 段）。
//!
//! 两个开关都描述「工作台关掉之后仍然成立的事」，因此不进工具开关那套运行期表：
//!
//! - `resident`：常驻后台。工作台退出后托盘进程继续驻留，任务栏留一个可关闭的图标；
//! - `autostart`：开机自启动。登录时静默拉起同一个托盘进程（用户级 Run 项），没有窗口。
//!
//! 本模块只读写配置本身。拉起或停止托盘进程、登记或撤销自启动项都是本机副作用，由
//! `omnicrawl-tray` 承担——配置层不碰进程与注册表，与其它功能段同一条边界。

use std::path::{Path, PathBuf};

use crate::core::runtime::{get_section, load_config_data, save_config_data, ConfigEnvironment};
use crate::error::ConfigError;
use crate::toml::{Table, Value};

/// 配置段名。
pub const BACKGROUND_SECTION: &str = "background";

/// 常驻后台的配置键。
pub const RESIDENT_KEY: &str = "resident";

/// 开机自启动的配置键。
pub const AUTOSTART_KEY: &str = "autostart";

/// 后台活跃的两个开关。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackgroundConfig {
    pub resident: bool,
    pub autostart: bool,
}

/// 读取 `[background]`；缺段缺键都按关闭处理，类型不对返回中文错误。
///
/// 缺省关闭是刻意的：这两项都会在本机留下进程与自启动项，不该由升级悄悄打开。
pub fn load_background_config(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
) -> Result<BackgroundConfig, ConfigError> {
    let data = load_config_data(env, config_path)?;
    let section = get_section(&data, BACKGROUND_SECTION)?;
    Ok(BackgroundConfig {
        resident: flag(&section, RESIDENT_KEY)?,
        autostart: flag(&section, AUTOSTART_KEY)?,
    })
}

/// 整段写回：保留其它段与未知键，只覆盖这两个键。
pub fn save_background_config(
    env: &ConfigEnvironment,
    config: &BackgroundConfig,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let mut data = load_config_data(env, config_path)?;
    let mut section = get_section(&data, BACKGROUND_SECTION)?;
    section.insert(RESIDENT_KEY.to_string(), Value::Boolean(config.resident));
    section.insert(AUTOSTART_KEY.to_string(), Value::Boolean(config.autostart));
    data.insert(BACKGROUND_SECTION.to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

/// 只写一个开关：界面上一次只改一行，另一行的磁盘取值必须原样保留。
pub fn save_background_switch(
    env: &ConfigEnvironment,
    key: &str,
    enabled: bool,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    if key != RESIDENT_KEY && key != AUTOSTART_KEY {
        return Err(ConfigError::new(format!(
            "后台活跃没有配置项 {key}（只有 {RESIDENT_KEY} 与 {AUTOSTART_KEY}）。"
        )));
    }
    let mut data = load_config_data(env, config_path)?;
    let mut section = get_section(&data, BACKGROUND_SECTION)?;
    section.insert(key.to_string(), Value::Boolean(enabled));
    data.insert(BACKGROUND_SECTION.to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

fn flag(section: &Table, key: &str) -> Result<bool, ConfigError> {
    match section.get(key) {
        None => Ok(false),
        Some(Value::Boolean(value)) => Ok(*value),
        Some(_) => Err(ConfigError::new(format!(
            "配置项 background.{key} 必须是布尔值。"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(tag: &str) -> ConfigEnvironment {
        let root = std::env::temp_dir().join(format!("oc-background-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(crate::core::runtime::USER_CONFIG_DIRNAME))
            .expect("建立临时配置目录");
        ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32")
    }

    #[test]
    fn a_missing_section_means_both_switches_are_off() {
        let env = environment("missing");
        let config = load_background_config(&env, None).expect("缺段按关闭读");
        assert!(!config.resident, "常驻后台默认关闭");
        assert!(!config.autostart, "开机自启动默认关闭");
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn both_switches_round_trip_and_a_single_key_write_keeps_the_other() {
        let env = environment("roundtrip");
        let path = save_background_config(
            &env,
            &BackgroundConfig {
                resident: true,
                autostart: false,
            },
            None,
        )
        .expect("写回整段");

        let text = std::fs::read_to_string(&path).expect("读配置");
        assert!(text.contains("[background]"), "段名应落地：{text}");
        assert!(text.contains("resident = true"), "{text}");
        assert!(text.contains("autostart = false"), "{text}");

        save_background_switch(&env, RESIDENT_KEY, false, None).expect("只改一个键");
        let config = load_background_config(&env, None).expect("读回");
        assert!(!config.resident);
        assert!(!config.autostart, "另一行的取值必须原样保留");
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn a_non_boolean_value_is_rejected() {
        let env = environment("type");
        let path =
            save_background_config(&env, &BackgroundConfig::default(), None).expect("先写出一份");
        let mut text = std::fs::read_to_string(&path).expect("读配置");
        text = text.replace("resident = false", "resident = \"yes\"");
        std::fs::write(&path, text).expect("写坏值");
        let error = load_background_config(&env, None).expect_err("非布尔值应报错");
        assert!(
            error.message().contains("background.resident"),
            "{}",
            error.message()
        );
        let _ = std::fs::remove_dir_all(env.home());
    }

    #[test]
    fn an_unknown_key_is_refused_rather_than_written() {
        let env = environment("unknown");
        let error = save_background_switch(&env, "detached", true, None).expect_err("未知键应被拒");
        assert!(error.message().contains("detached"), "{}", error.message());
        let _ = std::fs::remove_dir_all(env.home());
    }
}
