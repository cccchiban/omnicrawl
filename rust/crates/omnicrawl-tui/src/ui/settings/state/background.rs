//! 后台活跃页：常驻后台与开机自启动两个开关。
//!
//! 两行都是配置项（`[background] resident` / `autostart`），选中即写盘；但它们的生效方式不同，
//! 因此界面要如实区分：
//!
//! - **常驻后台**写盘之后立刻拉起托盘进程（工作台退出后它继续留守），关掉时结束它；
//! - **开机自启动**在 Windows 上登记用户级 `Run` 项；登记失败即视为设置未完成。
//!
//! 页面还显示托盘进程的当前状态：用户可能手工结束了后台，那一行必须跟着变，否则界面上
//! 「已开启」与实际不符。

/// 页面里的一行（顺序即界面顺序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundRow {
    /// 常驻后台。
    Resident,
    /// 开机自启动。
    Autostart,
}

impl BackgroundRow {
    /// 行序。
    pub const ORDER: [BackgroundRow; 2] = [BackgroundRow::Resident, BackgroundRow::Autostart];

    pub fn label(self) -> &'static str {
        match self {
            Self::Resident => "常驻后台",
            Self::Autostart => "开机自启动",
        }
    }

    /// 配置键（与 `omnicrawl_config::features::background` 的键同名）。
    pub fn key(self) -> &'static str {
        match self {
            Self::Resident => omnicrawl_config::features::background::RESIDENT_KEY,
            Self::Autostart => omnicrawl_config::features::background::AUTOSTART_KEY,
        }
    }

    pub fn from_index(index: usize) -> BackgroundRow {
        Self::ORDER[index.min(Self::ORDER.len() - 1)]
    }
}

#[derive(Debug, Default)]
pub struct BackgroundState {
    /// 常驻后台是否开启（`[background] resident`）。
    pub(crate) resident: bool,
    /// 开机自启动是否开启（`[background] autostart`，以登记表为准）。
    pub(crate) autostart: bool,
    /// 托盘进程当前是否在跑。
    pub(crate) running: bool,
    /// 当前平台是否支持这两项（非 Windows 只读展示为「不支持」）。
    pub(crate) supported: bool,
    /// 当前选中的行。
    pub(crate) selected: usize,
    /// 最近一次操作的结果文案。
    pub status: String,
}

impl BackgroundState {
    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn selected_row(&self) -> BackgroundRow {
        BackgroundRow::from_index(self.selected)
    }

    /// 从配置与登记表现状回填（打开页面时调用）。
    pub fn sync(&mut self, resident: bool, autostart: bool, running: bool, supported: bool) {
        self.resident = resident;
        self.autostart = autostart;
        self.running = running;
        self.supported = supported;
    }

    /// 上下移动（在两端夹住，不循环：只有两行，循环会让同一行的状态看起来在跳）。
    pub fn move_selection(&mut self, delta: isize) {
        let count = BackgroundRow::ORDER.len() as isize;
        let next = (self.selected as isize + delta).clamp(0, count - 1);
        self.selected = next as usize;
    }

    /// 该行的展示值。
    ///
    /// 常驻后台把「配置开着」与「进程真的在跑」分开显示：两者不一致时（用户手工结束了后台）
    /// 只写「已开启」会让人以为后台还在。
    pub fn row_value(&self, row: BackgroundRow) -> String {
        if !self.supported {
            return "当前平台不支持".to_string();
        }
        match row {
            BackgroundRow::Resident => match (self.resident, self.running) {
                (true, true) => "已开启（后台运行中）".to_string(),
                (true, false) => "已开启（后台未运行）".to_string(),
                (false, _) => "已关闭".to_string(),
            },
            BackgroundRow::Autostart => {
                if self.autostart {
                    "已开启".to_string()
                } else {
                    "已关闭".to_string()
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_lists_two_rows_in_order() {
        let labels: Vec<&str> = BackgroundRow::ORDER.iter().map(|row| row.label()).collect();
        assert_eq!(labels, vec!["常驻后台", "开机自启动"]);
    }

    #[test]
    fn the_config_keys_match_the_config_section() {
        assert_eq!(BackgroundRow::Resident.key(), "resident");
        assert_eq!(BackgroundRow::Autostart.key(), "autostart");
    }

    #[test]
    fn selection_clamps_at_both_ends() {
        let mut state = BackgroundState::default();
        state.move_selection(-1);
        assert_eq!(state.selected(), 0);
        state.move_selection(1);
        state.move_selection(1);
        assert_eq!(state.selected(), BackgroundRow::ORDER.len() - 1);
    }

    #[test]
    fn the_resident_row_separates_the_switch_from_the_process() {
        let mut state = BackgroundState::default();
        state.sync(true, false, true, true);
        assert_eq!(
            state.row_value(BackgroundRow::Resident),
            "已开启（后台运行中）"
        );
        state.sync(true, false, false, true);
        assert_eq!(
            state.row_value(BackgroundRow::Resident),
            "已开启（后台未运行）",
            "配置开着但进程不在时必须如实说明"
        );
        state.sync(false, false, false, true);
        assert_eq!(state.row_value(BackgroundRow::Resident), "已关闭");
    }

    #[test]
    fn unsupported_platforms_say_so_instead_of_pretending() {
        let mut state = BackgroundState::default();
        state.sync(false, false, false, false);
        for row in BackgroundRow::ORDER {
            assert_eq!(state.row_value(row), "当前平台不支持");
        }
    }
}
