//! CLI 设置页：查看模型登记过的 CLI 注册表条目，并可按两次 `D` 删除其中一条。
//!
//! 注册表文件是 `~/.OmniCrawl/cli_registry.toml`（`[clis.<名称>] description = "..."`），
//! 由模型通过 `config_edit` 维护；这一页只读展示并删除，不改写介绍。

use super::*;

/// 一条可展示的 CLI 登记：名称即命令名，介绍说明用途。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliRow {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClisState {
    pub rows: Vec<CliRow>,
    pub selected: usize,
    /// 详情态：`(行下标, 滚动起点)`。
    pub detail: Option<(usize, usize)>,
    /// 已按过一次 `D`、等待第二次确认删除的名称。
    pub pending_delete: Option<String>,
    pub status: String,
}

impl SettingsState {
    /// 列表态：`↑`/`↓` 选行、`Enter` 看详情、`D` 连按两次删除、`Esc` 返回。
    pub(super) fn handle_clis_key(&mut self, key: KeyCode) -> Option<SettingsEvent> {
        if self.clis.detail.is_some() {
            return self.handle_clis_detail_key(key);
        }
        match key {
            KeyCode::Up => {
                self.move_clis(-1);
                None
            }
            KeyCode::Down => {
                self.move_clis(1);
                None
            }
            KeyCode::Enter => {
                self.open_clis_detail();
                None
            }
            KeyCode::Char('d') | KeyCode::Char('D') => self.request_cli_delete(),
            KeyCode::Esc => {
                if self.clis.pending_delete.take().is_some() {
                    self.clis.status.clear();
                    return None;
                }
                self.back_to_list();
                None
            }
            KeyCode::Left => {
                self.clis.pending_delete = None;
                self.back_to_list();
                None
            }
            _ => None,
        }
    }

    fn handle_clis_detail_key(&mut self, key: KeyCode) -> Option<SettingsEvent> {
        match key {
            KeyCode::Up => self.scroll_clis_detail(-1),
            KeyCode::Down => self.scroll_clis_detail(1),
            KeyCode::Esc | KeyCode::Left => self.close_clis_detail(),
            _ => {}
        }
        None
    }

    fn move_clis(&mut self, delta: isize) {
        let count = self.clis.rows.len() as isize;
        if count == 0 {
            return;
        }
        self.clis.pending_delete = None;
        self.clis.selected = ((self.clis.selected as isize + delta).rem_euclid(count)) as usize;
    }

    fn open_clis_detail(&mut self) {
        if self.clis.rows.is_empty() {
            return;
        }
        self.clis.pending_delete = None;
        let index = self.clis.selected.min(self.clis.rows.len() - 1);
        self.clis.detail = Some((index, 0));
    }

    fn close_clis_detail(&mut self) {
        self.clis.detail = None;
    }

    /// 详情滚动：按最后渲染出的总行数夹住，滚到末行就停。
    pub fn scroll_clis_detail(&mut self, delta: isize) {
        let total = self.cli_detail_total.get();
        let limit = total.saturating_sub(SUGGESTION_DETAIL_ROWS);
        let Some((_, scroll)) = self.clis.detail.as_mut() else {
            return;
        };
        *scroll = (*scroll as isize + delta).clamp(0, limit as isize) as usize;
    }

    /// 详情是否展开（滚轮与键位据此决定滚正文还是换选中项）。
    pub fn cli_detail_open(&self) -> bool {
        self.clis.detail.is_some()
    }

    /// 已打开的详情对应哪个 CLI。
    pub fn cli_detail_row(&self) -> Option<&CliRow> {
        let (index, _) = self.clis.detail?;
        self.clis.rows.get(index)
    }

    /// 详情当前的滚动起点。
    pub fn cli_detail_scroll(&self) -> usize {
        self.clis.detail.map(|(_, scroll)| scroll).unwrap_or(0)
    }

    /// 渲染层回报本次详情正文折行后的总行数。
    pub fn set_cli_detail_total(&self, total: usize) {
        self.cli_detail_total.set(total);
    }

    /// 删除键：第一次按只进入待确认态，再按一次才产出变更。
    fn request_cli_delete(&mut self) -> Option<SettingsEvent> {
        let row = self.clis.rows.get(self.clis.selected)?;
        let name = row.name.clone();
        if self.clis.pending_delete.as_deref() == Some(name.as_str()) {
            self.clis.pending_delete = None;
            return Some(SettingsEvent::Apply(SettingsChange::CliDelete { name }));
        }
        self.clis.status = format!("再按一次 D 确认删除「{name}」；Esc 取消。");
        self.clis.pending_delete = Some(name);
        None
    }

    /// 宿主删除成功后的回填：移除这一行并修正选中项。
    pub(super) fn remove_cli_row(&mut self, name: &str, message: String) {
        self.clis.rows.retain(|row| row.name != name);
        self.clis.selected = self
            .clis
            .selected
            .min(self.clis.rows.len().saturating_sub(1));
        if self.clis.pending_delete.as_deref() == Some(name) {
            self.clis.pending_delete = None;
        }
        if self
            .clis
            .detail
            .is_some_and(|(index, _)| index >= self.clis.rows.len())
        {
            self.clis.detail = None;
        }
        self.clis.status = message;
    }

    /// CLI 设置页当前展示的全部登记。
    pub fn cli_rows(&self) -> &[CliRow] {
        &self.clis.rows
    }

    /// 当前选中行下标（渲染层用）。
    pub fn cli_selected(&self) -> usize {
        self.clis.selected
    }

    /// 当前待确认删除的名称（渲染层用来提示「再按一次」）。
    pub fn cli_pending_delete(&self) -> Option<&str> {
        self.clis.pending_delete.as_deref()
    }

    /// 当前选中的 CLI 名称（测试与渲染用）。
    pub fn selected_cli_name(&self) -> Option<&str> {
        self.clis
            .rows
            .get(self.clis.selected)
            .map(|row| row.name.as_str())
    }
}