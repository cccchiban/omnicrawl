//! Skills 管理页：建议开关、常驻选择与 Skill 描述列表。
//!
//! 开关选中即写盘；Skill 列表只是给用户看「本机装了哪些 Skill、各自能做什么」，
//! 详情把描述按面板宽度折行铺开，一次显示 [`SUGGESTION_DETAIL_ROWS`] 行，其余靠 ↑↓/滚轮翻。

use super::*;
use omnicrawl_config::features::suggestion::{SuggestionConfig, SuggestionModelSelection};

/// 开关行在整页行序里的下标（Skill 行从它之后开始）。
const SWITCH_ROW: usize = 0;
/// 建议模型行。
pub(super) const SUGGESTION_MODEL_ROW: usize = 1;
/// 常驻 Skill 行。
pub(super) const RESIDENT_SKILL_ROW: usize = 2;
/// 下方 Skill 列表的起始行。
pub(super) const SKILL_ROWS_START: usize = 3;

impl SettingsState {
    /// `↑`/`↓` 选行；开关行上 `←`/`→`/`Enter`/空格 切换；建议模型/常驻行展开候选；
    /// Skill 行上 `Enter` 看详情；`Esc` 返回。
    pub(super) fn handle_suggestion_key(&mut self, key: KeyCode) -> Option<SettingsEvent> {
        if self.suggestion.detail.is_some() {
            return self.handle_suggestion_detail_key(key);
        }
        match key {
            KeyCode::Up => {
                self.move_suggestion(-1);
                None
            }
            KeyCode::Down => {
                self.move_suggestion(1);
                None
            }
            KeyCode::Left | KeyCode::Right if self.suggestion_on_switch() => {
                self.toggle_suggestion()
            }
            KeyCode::Char(' ') if self.suggestion_on_switch() => self.toggle_suggestion(),
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.suggestion.selected == SUGGESTION_MODEL_ROW
                    || self.suggestion.selected == RESIDENT_SKILL_ROW =>
            {
                self.open_dropdown();
                None
            }
            KeyCode::Enter => {
                if self.suggestion_on_switch() {
                    return self.toggle_suggestion();
                }
                if self.suggestion.selected == SUGGESTION_MODEL_ROW
                    || self.suggestion.selected == RESIDENT_SKILL_ROW
                {
                    self.open_dropdown();
                    return None;
                }
                self.open_suggestion_detail();
                None
            }
            KeyCode::Esc => {
                self.back_to_list();
                None
            }
            _ => None,
        }
    }

    /// 当前建议模型选择：统一交给配置层的解析规则（含别名与空 key 回落 main），
    /// 避免界面再维护一份平行的类型判断。
    fn suggestion_selection(&self) -> SuggestionModelSelection {
        SuggestionConfig {
            skills: self.suggestion.enabled,
            model_kind: self.suggestion.model_kind.clone(),
            model_key: self.suggestion.model_key.clone(),
        }
        .selection()
    }

    /// 建议模型下拉当前取值：`main` / `model:<key>` / `decision:<key>`。
    pub(super) fn suggestion_model_value(&self) -> String {
        match self.suggestion_selection() {
            SuggestionModelSelection::Model(key) => format!("model:{key}"),
            SuggestionModelSelection::DecisionModel(key) => format!("decision:{key}"),
            SuggestionModelSelection::Main => "main".to_string(),
        }
    }

    /// 建议模型行的显示文案（当前选中的模型名，找不到时保留 key 以便用户看到失效配置）。
    pub fn suggestion_model_label(&self) -> String {
        match self.suggestion_selection() {
            SuggestionModelSelection::Model(key) => self
                .model_management
                .rows
                .iter()
                .find(|row| row.key == key && row.enabled)
                .map(|row| {
                    let label = if row.name.trim().is_empty() {
                        row.key.clone()
                    } else {
                        row.name.clone()
                    };
                    format!("模型 · {label} · {}", row.model_id)
                })
                .unwrap_or_else(|| format!("模型 · {key} · 不可用")),
            SuggestionModelSelection::DecisionModel(key) => self
                .decision_models
                .rows
                .iter()
                .find(|row| row.key == key && row.enabled)
                .map(|row| {
                    let label = if row.name.trim().is_empty() {
                        row.key.clone()
                    } else {
                        row.name.clone()
                    };
                    format!("决策模型 · {label} · {}", row.key)
                })
                .unwrap_or_else(|| format!("决策模型 · {key} · 不可用")),
            SuggestionModelSelection::Main => {
                omnicrawl_config::features::suggestion::SUGGESTION_MODEL_MAIN_LABEL.to_string()
            }
        }
    }

    /// 详情态：`↑`/`↓` 滚动描述，`Esc` 回列表。
    fn handle_suggestion_detail_key(&mut self, key: KeyCode) -> Option<SettingsEvent> {
        match key {
            KeyCode::Up => self.scroll_suggestion_detail(-1),
            KeyCode::Down => self.scroll_suggestion_detail(1),
            KeyCode::Esc | KeyCode::Left => self.close_suggestion_detail(),
            _ => {}
        }
        None
    }

    pub(super) fn move_suggestion(&mut self, delta: isize) {
        let count = self.suggestion_row_count() as isize;
        if count == 0 {
            return;
        }
        self.suggestion.selected =
            ((self.suggestion.selected as isize + delta).rem_euclid(count)) as usize;
    }

    /// 选中行是不是开关行。
    pub(super) fn suggestion_on_switch(&self) -> bool {
        self.suggestion.selected == SWITCH_ROW
    }

    /// 整页行数：建议开关、建议模型、常驻选择与 Skill 列表。
    pub fn suggestion_row_count(&self) -> usize {
        SKILL_ROWS_START + self.suggestion.skills.len()
    }

    /// 翻转开关：产出的是**目标状态**而不是「翻转」，宿主拿到就能直接写盘。
    pub(super) fn toggle_suggestion(&mut self) -> Option<SettingsEvent> {
        Some(SettingsEvent::Apply(SettingsChange::SuggestionSwitch {
            enabled: !self.suggestion.enabled,
        }))
    }

    /// 打开选中 Skill 的详情（滚动位置归零）。
    pub(super) fn open_suggestion_detail(&mut self) {
        let Some(index) = self.suggestion.selected.checked_sub(SKILL_ROWS_START) else {
            return;
        };
        if index >= self.suggestion.skills.len() {
            return;
        }
        self.suggestion.detail = Some((index, 0));
    }

    pub(super) fn close_suggestion_detail(&mut self) {
        self.suggestion.detail = None;
    }

    /// 详情滚动：按最后渲染出的总行数夹住，滚到末行就停。
    pub fn scroll_suggestion_detail(&mut self, delta: isize) {
        let total = self.suggestion_detail_total.get();
        let limit = total.saturating_sub(SUGGESTION_DETAIL_ROWS);
        let Some((_, scroll)) = self.suggestion.detail.as_mut() else {
            return;
        };
        *scroll = (*scroll as isize + delta).clamp(0, limit as isize) as usize;
    }

    /// 已打开的详情对应哪个 Skill。
    pub fn suggestion_detail_skill(&self) -> Option<&SuggestionSkillRow> {
        let (index, _) = self.suggestion.detail?;
        self.suggestion.skills.get(index)
    }

    /// 详情当前的滚动起点。
    pub fn suggestion_detail_scroll(&self) -> usize {
        self.suggestion
            .detail
            .map(|(_, scroll)| scroll)
            .unwrap_or(0)
    }

    /// 渲染层回报本次详情正文折行后的总行数（决定滚到底停在哪一行）。
    pub fn set_suggestion_detail_total(&self, total: usize) {
        self.suggestion_detail_total.set(total);
    }
}
