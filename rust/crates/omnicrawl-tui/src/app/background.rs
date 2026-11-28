//! 「后台活跃」页的宿主侧：读初值、写盘并让两个开关立刻生效。
//!
//! 两个开关的生效方式不同，这一层把它们分开处理：
//!
//! * **常驻后台**：写 `[background] resident`，开时拉起托盘进程（已有一份就复用），
//!   关时结束它。工作台自己**不**因此退出——用户先开着后台，再关工作台才是这个功能的本意；
//! * **开机自启动**：写 `[background] autostart`，并把用户级 `Run` 项登记或撤销。
//!   登记失败即设置未完成：配置不该显示一个系统层面并不存在的承诺。
//!
//! 页面还会回读登记表与进程现状：用户手工删了 Run 项或结束了托盘时，界面上的两行要跟着变，
//! 因此 [`App::refresh_background_view`] 在每次按键之后都重读一次。

use super::*;

impl App {
    /// 读后台活跃页的初值：配置里的两个开关，加上登记表与托盘进程的现状。
    ///
    /// 自启动以**登记表**为准：配置里写着 true 而登记项已被手工删掉时，界面显示「已关闭」
    /// 才与实际相符。非 Windows 平台两项都显示「当前平台不支持」。
    pub(super) fn background_values(&self, environment: &ConfigEnvironment) -> BackgroundValues {
        let supported = omnicrawl_tray::tray_supported() && omnicrawl_tray::autostart_supported();
        let config =
            omnicrawl_config::features::background::load_background_config(environment, None)
                .unwrap_or_default();
        BackgroundValues {
            resident: config.resident,
            autostart: omnicrawl_tray::autostart_enabled(),
            running: omnicrawl_tray::is_running(environment),
            supported,
        }
    }

    /// 应用后台活跃页的一次切换：写盘 → 让开关生效 → 回填界面。
    ///
    /// `resident` 与 `autostart` 两个方向各自独立；未来的第三个开关必须在这里显式接上，
    /// 落到 `other` 分支时如实报错而不是假装已生效。
    pub(super) fn apply_background(&mut self, key: &str, enabled: bool) -> Result<String, String> {
        use omnicrawl_config::features::background;
        let environment = ConfigEnvironment::from_process();
        if !omnicrawl_tray::tray_supported() {
            return Err("设置未完成：当前平台没有托盘后台（只有 Windows 支持）。".to_string());
        }
        let path = background::save_background_switch(&environment, key, enabled, None)
            .map_err(|error| format!("设置未完成：{}", error.message()))?;
        let message = if key == background::RESIDENT_KEY {
            let outcome = if enabled {
                omnicrawl_tray::ensure_running(&environment, true)
            } else {
                omnicrawl_tray::stop(&environment)
            };
            if enabled && outcome.state != omnicrawl_tray::TrayState::Running {
                // 写盘成功但进程没起来：把配置改回去，否则界面上「已开启」会长期骗人。
                let _ = background::save_background_switch(
                    &environment,
                    background::RESIDENT_KEY,
                    false,
                    None,
                );
                self.refresh_background_view(omnicrawl_tray::stop(&environment).message);
                return Err(format!("设置未完成：{}", outcome.message));
            }
            outcome.message
        } else if key == background::AUTOSTART_KEY {
            if enabled {
                match omnicrawl_tray::enable_autostart() {
                    Ok(command) => format!("开机自启动已登记：{command}"),
                    Err(error) => {
                        let _ = background::save_background_switch(
                            &environment,
                            background::AUTOSTART_KEY,
                            false,
                            None,
                        );
                        self.refresh_background_view(String::new());
                        return Err(format!("设置未完成：{error}"));
                    }
                }
            } else {
                omnicrawl_tray::disable_autostart()
                    .map_err(|error| format!("设置未完成：{error}"))?;
                "开机自启动已撤销。".to_string()
            }
        } else {
            return Err(format!("设置未完成：后台活跃没有配置项 {key}。"));
        };
        // 回填一次现状：界面上的两行与进程/登记表必须一致。
        self.refresh_background_view(String::new());
        Ok(format!("{message}（已保存到 {}）。", path.display()))
    }

    /// 把托盘进程与登记表的现状回填进设置面板（`message` 非空时同时更新状态行）。
    pub(super) fn refresh_background_view(&mut self, message: String) {
        let environment = ConfigEnvironment::from_process();
        let values = self.background_values(&environment);
        if let Some(settings) = self.settings.as_mut() {
            settings.set_background(values);
            if !message.is_empty() {
                settings.set_background_status(message);
            }
        }
    }

    /// 启动时按 `[background] resident` 拉起常驻后台。
    ///
    /// 放在启动准备里（而非事件循环里）：托盘是本机的常驻进程，工作台一启动就该有它，
    /// 用户随后关掉工作台时后台自然还在。失败只记一行启动日志，不阻断启动。
    pub fn autostart_background(&mut self) {
        let environment = ConfigEnvironment::from_process();
        let Ok(config) =
            omnicrawl_config::features::background::load_background_config(&environment, None)
        else {
            return;
        };
        if !config.resident || !omnicrawl_tray::tray_supported() {
            return;
        }
        let outcome = omnicrawl_tray::ensure_running(&environment, false);
        self.startup_service_lines.push(outcome.message);
    }

    /// 工作台退出时对常驻后台的处理。
    ///
    /// 常驻后台的全部意义就是「工作台关掉它还在」，因此这里**什么都不做**：既不停止托盘、
    /// 也不撤销自启动登记。关掉开关时的停止/撤销由 [`App::apply_background`] 承担——
    /// 配置在多个工作台实例之间并不统一，退出时按本实例读到的配置去杀进程会误伤
    /// 另一个实例的后台。
    pub fn settle_background_on_exit(&mut self) {
        let environment = ConfigEnvironment::from_process();
        if !omnicrawl_tray::is_running(&environment) {
            return;
        }
        let resident =
            omnicrawl_config::features::background::load_background_config(&environment, None)
                .map(|config| config.resident)
                .unwrap_or(false);
        diagnostics::info(if resident {
            "[tray] 常驻后台已开启：工作台退出后托盘继续运行，右键任务栏图标可退出。".to_string()
        } else {
            "[tray] 后台有托盘进程在运行（可能由其它实例开启），本次退出不回收它。".to_string()
        });
    }
}
