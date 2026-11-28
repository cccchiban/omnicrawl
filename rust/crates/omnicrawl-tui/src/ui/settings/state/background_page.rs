//! 后台活跃页的键盘处理。
//!
//! 键位与记忆页的配置行同款（这一页全是配置项，没有不可逆操作行）：
//! `↑↓` 选行、`←→`/`Enter`/`空格` 切换、`Esc` 返回。
//!
//! 切换即产出 [`SettingsChange::Background`]：写盘与实际生效（拉起或停止托盘进程、
//! 登记或撤销自启动项）都由宿主执行，界面层不碰进程与注册表。

use super::*;

impl SettingsState {
    pub(super) fn handle_background_key(&mut self, key: KeyCode) -> Option<SettingsEvent> {
        match key {
            KeyCode::Up => {
                self.background.move_selection(-1);
                None
            }
            KeyCode::Down => {
                self.background.move_selection(1);
                None
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Enter | KeyCode::Char(' ') => {
                self.toggle_background_row()
            }
            KeyCode::Esc => {
                self.back_to_list();
                None
            }
            _ => None,
        }
    }

    /// 翻转选中行：本地先翻（界面立刻有反馈），写盘由宿主完成。
    fn toggle_background_row(&mut self) -> Option<SettingsEvent> {
        if !self.background.supported {
            self.background.status =
                "当前平台不支持常驻后台与开机自启动（只有 Windows 支持）。".to_string();
            return None;
        }
        match self.background.selected_row() {
            BackgroundRow::Resident => {
                let enabled = !self.background.resident;
                self.background.resident = enabled;
                self.background.running = enabled;
                self.background.status = if enabled {
                    "正在启动常驻后台……".to_string()
                } else {
                    "正在停止常驻后台……".to_string()
                };
                Some(SettingsEvent::Apply(SettingsChange::Background {
                    key: BackgroundRow::Resident.key().to_string(),
                    enabled,
                }))
            }
            BackgroundRow::Autostart => {
                let enabled = !self.background.autostart;
                self.background.autostart = enabled;
                self.background.status = if enabled {
                    "正在登记开机自启动……".to_string()
                } else {
                    "正在撤销开机自启动……".to_string()
                };
                Some(SettingsEvent::Apply(SettingsChange::Background {
                    key: BackgroundRow::Autostart.key().to_string(),
                    enabled,
                }))
            }
        }
    }
}
