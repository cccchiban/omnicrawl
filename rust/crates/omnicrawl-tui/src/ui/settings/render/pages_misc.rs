use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Frame;

use crate::ui::fullscreen::terminal::theme;

use super::draw::{menu_text_style, row_hit};
use super::helpers::{fit, window_offset};
use super::list::render_pane_tail;
use super::pages_decision::decision_window_start_owners;
use super::super::hit::HitAction;
use super::super::state::{SettingsState, SubagentRow};

/// 子任务页每一行（分区标题无归属、设置行归属其下标）在列表里的显示行数。
pub(super) fn subagent_entry_owners(rows: &[SubagentRow]) -> Vec<Option<usize>> {
    let mut owners = Vec::with_capacity(rows.len());
    let mut section = "";
    for (index, row) in rows.iter().enumerate() {
        if row.section != section {
            section = row.section;
            owners.push(None);
        }
        owners.push(Some(index));
    }
    owners
}

/// 子任务页列表区可见高度（底部 4 行留给状态与提示）。
pub(super) fn subagent_list_height(area: Rect) -> usize {
    let reserved = 4u16.min(area.height);
    area.height.saturating_sub(reserved) as usize
}

/// 子任务页的窗口起点：把分区标题计入可见行数，选中行不会因标题挤占而被裁掉。
pub(super) fn subagent_window_start(rows: &[SubagentRow], selected: usize, height: usize) -> usize {
    let owners = subagent_entry_owners(rows);
    decision_window_start_owners(&owners, selected, height)
}

/// 视觉设置页：模型原生视觉行 + 代理开关行 + 故障转移列表 + 状态与提示。
pub(super) fn render_vision(frame: &mut Frame, area: Rect, state: &SettingsState, focused: bool) {
    let mut lines: Vec<Line<'static>> = vec![
        Line::styled(
            fit(&state.vision_native_text(), area.width as usize),
            theme::rich_style(theme::TEXT_PRIMARY),
        ),
        Line::styled(
            fit(&state.vision_enabled_text(), area.width as usize),
            theme::rich_style(theme::ACCENT_AMBER),
        ),
    ];
    // 底部 4 行留给状态与提示，头部固定占 2 行。
    let reserved = 4u16.min(area.height);
    let list_height = area.height.saturating_sub(reserved).saturating_sub(2) as usize;
    let rows = state.vision_rows();
    let offset = window_offset(state.vision_selected(), rows.len(), list_height);
    for (index, text) in rows.iter().enumerate().skip(offset).take(list_height) {
        state.record_hit(
            row_hit(
                Rect {
                    x: area.x + 1,
                    width: area.width.saturating_sub(1),
                    ..area
                },
                lines.len(),
            ),
            HitAction::PaneRow(index),
        );
        let selected = index == state.vision_selected();
        let style = if selected && focused {
            theme::rich_style(theme::ACCENT_AMBER).add_modifier(Modifier::BOLD)
        } else {
            menu_text_style()
        };
        lines.push(Line::styled(fit(text, area.width as usize), style));
    }
    if rows.is_empty() {
        lines.push(Line::styled(
            fit(
                "尚未添加视觉模型，请按 A 从现有渠道选择。",
                area.width as usize,
            ),
            theme::rich_style(theme::TEXT_MUTED),
        ));
    }
    Paragraph::new(lines).render(
        Rect {
            x: area.x + 1,
            width: area.width.saturating_sub(1),
            ..area
        },
        frame.buffer_mut(),
    );

    let tail = Rect {
        y: area.y + area.height.saturating_sub(reserved),
        height: reserved,
        ..area
    };
    render_pane_tail(
        frame,
        tail,
        state.status(),
        state.pane_hint(),
        theme::rich_style(theme::TEXT_MUTED),
    );
}

/// 子任务设置页：分区标题 + 行（`› 标签：值`），选中即改。
pub(super) fn render_subagents(frame: &mut Frame, area: Rect, state: &SettingsState, focused: bool) {
    let rows = state.subagent_rows();
    let selected = state.subagent_selected();
    // 底部 4 行留给状态与提示（与工具开关页同款）。
    let reserved = 4u16.min(area.height);
    let list_height = subagent_list_height(area);
    let start = subagent_window_start(rows, selected, list_height);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut line_index = 0usize;
    let mut section = "";
    for (index, row) in rows.iter().enumerate() {
        if row.section != section {
            section = row.section;
            if line_index >= start && lines.len() < list_height {
                lines.push(Line::styled(
                    fit(&format!(" {section}"), area.width as usize),
                    theme::rich_style(theme::TEXT_MUTED).add_modifier(Modifier::BOLD),
                ));
            }
            line_index += 1;
        }
        if line_index >= start && lines.len() < list_height {
            state.record_hit(row_hit(area, lines.len()), HitAction::PaneRow(index));
            let current = index == selected;
            let style = if current && focused {
                theme::rich_style(theme::ACCENT_AMBER).add_modifier(Modifier::BOLD)
            } else {
                menu_text_style()
            };
            let model = super::super::subagent_model_role(&row.key)
                .and_then(|_| state.channel_rows().iter().find(|channel| channel.key == row.value))
                .map(|channel| channel.subagent_model_label());
            lines.push(Line::styled(
                fit(
                    &format!(
                        "{} {}：{}",
                        if current { "›" } else { " " },
                        row.label,
                        model.as_deref().unwrap_or(&row.value)
                    ),
                    area.width as usize,
                ),
                style,
            ));
        }
        line_index += 1;
    }
    Paragraph::new(lines).render(
        Rect {
            x: area.x + 1,
            width: area.width.saturating_sub(1),
            height: area.height.min(list_height.max(1) as u16),
            ..area
        },
        frame.buffer_mut(),
    );

    let tail = Rect {
        y: area.y + area.height.saturating_sub(reserved),
        height: reserved,
        ..area
    };
    render_pane_tail(
        frame,
        tail,
        state.status(),
        state.pane_hint(),
        theme::rich_style(theme::TEXT_MUTED),
    );
}

/// TTS 页：行（`› 标签：值`）；可执行行以琥珀强调。
pub(super) fn render_tts(frame: &mut Frame, area: Rect, state: &SettingsState, focused: bool) {
    let rows = state.tts_rows();
    let reserved = 4u16.min(area.height);
    let list_height = area.height.saturating_sub(reserved) as usize;
    let mut entries: Vec<(Line<'static>, usize)> = Vec::new();
    for row in rows.iter() {
        let selected = row.focused;
        let marker = if selected { "›" } else { " " };
        let style = if selected && focused {
            theme::rich_style(theme::ACCENT_AMBER).add_modifier(Modifier::BOLD)
        } else if row.action {
            theme::rich_style(theme::ACCENT_WHITE)
        } else {
            menu_text_style()
        };
        let text = if row.value.is_empty() {
            format!("{marker} {}", row.label)
        } else {
            format!("{marker} {}：{}", row.label, row.value)
        };
        entries.push((
            Line::styled(fit(&text, area.width as usize), style),
            row.index,
        ));
    }
    let owners: Vec<Option<usize>> = entries.iter().map(|(_, owner)| Some(*owner)).collect();
    let offset = decision_window_start_owners(&owners, state.tts_focused_index(), list_height);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (line, owner) in entries.into_iter().skip(offset).take(list_height) {
        state.record_hit(row_hit(area, lines.len()), HitAction::PaneRow(owner));
        lines.push(line);
    }
    Paragraph::new(lines).render(
        Rect {
            x: area.x + 1,
            width: area.width.saturating_sub(1),
            height: area.height.min(list_height.max(1) as u16),
            ..area
        },
        frame.buffer_mut(),
    );

    let tail = Rect {
        y: area.y + area.height.saturating_sub(reserved),
        height: reserved,
        ..area
    };
    render_pane_tail(
        frame,
        tail,
        state.status(),
        state.pane_hint(),
        theme::rich_style(theme::TEXT_MUTED),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(section: &'static str, index: usize) -> SubagentRow {
        SubagentRow {
            key: format!("k{index}"),
            label: format!("行{index}"),
            value: "值".to_string(),
            toggle: false,
            active: false,
            section,
        }
    }

    #[test]
    fn subagent_window_counts_section_headers_so_selected_row_stays_visible() {
        // 三个分区共 12 行 + 3 个标题；高度 4 时若只按行号开窗口会把选中行裁掉。
        let mut rows = Vec::new();
        for section in ["一", "二", "三"] {
            for offset in 0..4 {
                rows.push(row(section, rows.len() + offset));
            }
        }
        let owners = subagent_entry_owners(&rows);
        assert_eq!(owners.len(), rows.len() + 3);
        let selected = rows.len() - 1;
        let height = 4usize;
        let start = subagent_window_start(&rows, selected, height);
        let selected_line = owners
            .iter()
            .position(|owner| *owner == Some(selected))
            .expect("选中行有归属");
        assert!(
            selected_line >= start && selected_line < start + height,
            "选中行应落在可见窗口内：line={selected_line}, start={start}"
        );
        let visible_rows = owners[start..owners.len().min(start + height)]
            .iter()
            .filter(|owner| owner.is_some())
            .count();
        assert!(visible_rows > 0, "窗口里至少有设置行");
    }
}
