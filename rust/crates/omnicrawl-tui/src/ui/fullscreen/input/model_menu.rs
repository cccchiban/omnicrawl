//! `/model` 的输入框上方可选菜单。
//!
//! 完整输入 `/model` 提交后，不把模型列表追加进对话区，而是在输入框上方展示
//! 已配置的可选项：上下键移动、Enter 确认切换、Esc 取消且不改当前模型。
//! 本模块只负责状态机与渲染；可选模型读取与切换都复用宿主侧现有链路。

use crate::ui::fullscreen::terminal::theme::{ACCENT_AMBER, TEXT_MUTED, TEXT_SECONDARY};
use crate::ui::fullscreen::text::StyledText;

/// 菜单可见候选行数（对齐斜杠命令菜单与会话菜单的可见上限）。
pub const MODEL_MENU_VISIBLE_OPTIONS: usize = 8;

/// 模型菜单里的一条可选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelMenuItem {
    /// 传给现有 `/model <selection>` 解析链路的唯一选择值（渠道 key）。
    pub selection: String,
    /// 主显示名（渠道名称，缺失时由宿主回落到 key）。
    pub label: String,
    /// 弱化展示的区分信息（key 与 profile/model_id），避免同名跨渠道无法辨认。
    pub detail: String,
    pub is_current: bool,
}

/// 模型选择菜单的状态机。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelMenu {
    items: Vec<ModelMenuItem>,
    selection: usize,
}

impl ModelMenu {
    pub fn new() -> Self {
        Self::default()
    }

    /// 菜单是否正在显示。
    pub fn is_open(&self) -> bool {
        !self.items.is_empty()
    }

    pub fn items(&self) -> &[ModelMenuItem] {
        &self.items
    }

    pub fn selection(&self) -> usize {
        self.selection
    }

    /// 打开菜单并展示给定条目，默认定位当前模型项（找不到时定位首项）。
    pub fn open(&mut self, items: Vec<ModelMenuItem>) {
        self.selection = items
            .iter()
            .position(|item| item.is_current)
            .unwrap_or(0);
        self.items = items;
    }

    /// 收起菜单并清空状态。
    pub fn close(&mut self) {
        self.items.clear();
        self.selection = 0;
    }

    /// 可见行数（供输入区高度计算）。
    pub fn visible_rows(&self) -> usize {
        self.items.len().min(MODEL_MENU_VISIBLE_OPTIONS)
    }

    /// 上下键循环移动选中项。
    pub fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let len = self.items.len() as isize;
        self.selection = (self.selection as isize + delta).rem_euclid(len) as usize;
    }

    pub fn selected(&self) -> Option<&ModelMenuItem> {
        self.items.get(self.selection)
    }

    /// 可见窗口 `[start, end)`：选中项始终可见，与命令菜单/会话菜单同一套起点计算。
    pub fn visible_window(&self) -> (usize, usize) {
        let limit = MODEL_MENU_VISIBLE_OPTIONS as isize;
        let len = self.items.len() as isize;
        if len <= limit {
            return (0, self.items.len());
        }
        let start = (self.selection as isize - limit + 1)
            .min(len - limit)
            .max(0) as usize;
        (start, start + MODEL_MENU_VISIBLE_OPTIONS)
    }

    /// 渲染可见候选：选中项 `› ` + 粗体琥珀，当前模型带 `*` 标记，
    /// 渠道/模型区分信息用弱化色。
    pub fn render(&self) -> StyledText {
        let (start, end) = self.visible_window();
        let end = end.min(self.items.len());
        let mut lines = StyledText::new();
        for (offset, item) in self.items[start..end].iter().enumerate() {
            let selected = start + offset == self.selection;
            let style = if selected {
                format!("bold {ACCENT_AMBER}")
            } else {
                TEXT_SECONDARY.to_string()
            };
            let marker = if selected { "› " } else { "  " };
            let current = if item.is_current { "*" } else { " " };
            let label = if item.label.trim().is_empty() {
                item.selection.as_str()
            } else {
                item.label.trim()
            };
            lines.push(&format!("{marker}{current} {label}"), &style);
            if !item.detail.trim().is_empty() {
                lines.push(&format!("  {}", item.detail.trim()), TEXT_MUTED);
            }
            if offset + 1 < end - start {
                lines.push("\n", "");
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(index: usize, current: bool) -> ModelMenuItem {
        ModelMenuItem {
            selection: format!("model-{index}"),
            label: format!("模型 {index}"),
            detail: format!("model-{index} · profile-{index}/model-id-{index}"),
            is_current: current,
        }
    }

    #[test]
    fn open_locates_current_item_and_defaults_to_first() {
        let mut menu = ModelMenu::new();
        menu.open(vec![item(0, false), item(1, true), item(2, false)]);
        assert_eq!(menu.selection(), 1, "默认定位当前模型项");
        assert_eq!(menu.selected().map(|entry| entry.selection.as_str()), Some("model-1"));

        menu.open(vec![item(0, false), item(1, false)]);
        assert_eq!(menu.selection(), 0, "找不到当前项时定位首项");
    }

    #[test]
    fn selection_wraps_and_keeps_current_visible_in_long_list() {
        let mut menu = ModelMenu::new();
        menu.open((0..20).map(|index| item(index, index == 15)).collect());
        assert_eq!(menu.selection(), 15);
        assert_eq!(menu.visible_rows(), MODEL_MENU_VISIBLE_OPTIONS);
        assert_eq!(menu.visible_window(), (8, 16), "当前项在可见窗口内");

        menu.move_selection(1);
        menu.move_selection(1);
        menu.move_selection(1);
        menu.move_selection(1);
        assert_eq!(menu.selection(), 19);
        assert_eq!(menu.visible_window(), (12, 20), "长列表末尾也保持选中项可见");

        menu.move_selection(1);
        assert_eq!(menu.selection(), 0, "向下越界回绕到首项");
        assert_eq!(menu.visible_window(), (0, 8));
        menu.move_selection(-1);
        assert_eq!(menu.selection(), 19, "向上越界回绕到末项");
    }

    #[test]
    fn open_and_close_toggle_state() {
        let mut menu = ModelMenu::new();
        menu.open(vec![item(0, true), item(1, false)]);
        assert!(menu.is_open());
        assert_eq!(menu.visible_rows(), 2);
        menu.close();
        assert!(!menu.is_open());
        assert_eq!(menu.visible_rows(), 0);
        assert!(menu.selected().is_none());
        assert_eq!(menu.visible_window(), (0, 0));

        menu.open(Vec::new());
        assert!(!menu.is_open(), "空列表不显示菜单");
    }

    #[test]
    fn render_marks_selection_and_current_model_with_disambiguating_detail() {
        let mut menu = ModelMenu::new();
        menu.open(vec![
            ModelMenuItem {
                selection: "deepseek-a".to_string(),
                label: "DeepSeek".to_string(),
                detail: "deepseek-a · profile-a/deepseek-chat".to_string(),
                is_current: false,
            },
            ModelMenuItem {
                selection: "deepseek-b".to_string(),
                label: "DeepSeek".to_string(),
                detail: "deepseek-b · profile-b/deepseek-chat".to_string(),
                is_current: true,
            },
        ]);
        let plain = menu.render().plain();
        assert!(plain.contains("› * DeepSeek  deepseek-b · profile-b/deepseek-chat"), "{plain}");
        assert!(plain.contains("    DeepSeek  deepseek-a · profile-a/deepseek-chat"), "{plain}");
    }
}