//! 工作日志页的键盘处理。
//!
//! 键位与记忆页一致：`↑↓` 选行、`←→`/`Enter`/`空格` 切换、`D` 清除（连按两次确认）、
//! `O` 打开目录、`Esc` 返回。
//!
//! 两类行为分开：配置行产出 [`SettingsChange`]（宿主写盘），操作行产出
//! [`SettingsEvent`]（宿主执行不可逆动作）。清除要按两次才真正发出。

use super::*;

impl SettingsState {
    /// 工作日志页：开关与两个操作行。
    pub(super) fn handle_worklog_key(&mut self, key: KeyCode) -> Option<SettingsEvent> {
        match key {
            KeyCode::Up => {
                self.worklog.move_selection(-1);
                None
            }
            KeyCode::Down => {
                self.worklog.move_selection(1);
                None
            }
            KeyCode::Esc | KeyCode::Left => {
                // 待确认态下 `Esc` 先取消确认，不直接退出页面（避免手滑连带退出）。
                if self.worklog.confirming_clear() {
                    self.worklog.confirming_clear = false;
                    self.worklog.status = "已取消清除。".to_string();
                    return None;
                }
                self.back_to_list();
                None
            }
            KeyCode::Right => {
                self.toggle_worklog_row();
                None
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.activate_worklog_row(),
            KeyCode::Char('d') | KeyCode::Char('D') => self.request_clear_worklog(),
            KeyCode::Char('o') | KeyCode::Char('O') => Some(SettingsEvent::OpenWorklogFolder),
            _ => None,
        }
    }

    /// `←→`：开关翻面；操作行不响应。
    fn toggle_worklog_row(&mut self) {
        if self.worklog.selected_row() == WorklogRow::Enabled {
            let enabled = !self.worklog.enabled;
            self.worklog.enabled = enabled;
            self.worklog.status = if enabled {
                "工作日志已开启。".to_string()
            } else {
                "工作日志已关闭。".to_string()
            };
        }
    }

    /// `Enter`/`空格`：开关交给宿主写盘，操作行触发或进入确认。
    fn activate_worklog_row(&mut self) -> Option<SettingsEvent> {
        match self.worklog.selected_row() {
            WorklogRow::Enabled => {
                let enabled = !self.worklog.enabled;
                self.worklog.enabled = enabled;
                Some(SettingsEvent::Apply(SettingsChange::Feature {
                    key: "worklog".to_string(),
                    enabled,
                }))
            }
            WorklogRow::ClearAll => self.request_clear_worklog(),
            WorklogRow::OpenFolder => Some(SettingsEvent::OpenWorklogFolder),
        }
    }

    /// 清除的二次确认：第一次只转确认态，第二次才真的发出。
    fn request_clear_worklog(&mut self) -> Option<SettingsEvent> {
        if !self.worklog.confirming_clear() {
            self.worklog.confirming_clear = true;
            self.worklog.status = "清除所有工作日志不可撤销：再按 Enter 或 D 确认。".to_string();
            return None;
        }
        self.worklog.confirming_clear = false;
        Some(SettingsEvent::ClearAllWorklog)
    }
}
