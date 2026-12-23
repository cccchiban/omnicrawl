//! 下拉候选项：展开、移项与确认。
//!
//! 枚举型字段的候选项来源与确认后的写回集中在一处。

use super::*;

impl SettingsState {
    /// 当前面板正在编辑的字段；没有可展开字段（工具页/配置对话入口页，以及表单页
    /// 的开关与整数项）时为 `None`。
    pub(super) fn active_field(&self) -> Option<DropdownField> {
        match self.pane {
            Pane::ModelManagement if self.model_management.form.is_none() => self
                .model_management
                .param_selected()
                .filter(|row| *row != ModelParamRow::CodexAutoReview)
                .map(DropdownField::ModelParam),
            Pane::Suggestion if self.suggestion.selected == suggestion::SUGGESTION_MODEL_ROW => {
                Some(DropdownField::SuggestionModel)
            }
            Pane::Suggestion if self.suggestion.selected == suggestion::RESIDENT_SKILL_ROW => {
                Some(DropdownField::ResidentSkill)
            }
            Pane::Form(_) => match self.focused_form_field()?.1.kind {
                FieldKind::Enum(_) | FieldKind::ModelChannel | FieldKind::ModelId => {
                    Some(DropdownField::Form(self.form()?.focused()))
                }
                _ => None,
            },
            // 子任务页只有子代理模型行能展开候选；开关与高级参数行仍按各自语义生效。
            Pane::Subagents => self
                .subagents
                .rows
                .get(self.subagents.selected)
                .filter(|row| row.key.starts_with(SUBAGENT_MODEL_KEY_PREFIX))
                .map(|_| DropdownField::SubagentModel),
            Pane::Tools
            | Pane::Mcp
            | Pane::Suggestion
            | Pane::ModelManagement
            | Pane::DecisionModels
            | Pane::EmbeddingModels
            | Pane::Vision
            | Pane::Tts
            | Pane::Sessions
            | Pane::Memory
            | Pane::Worklog
            | Pane::Background
            | Pane::Clis
            | Pane::Pending => None,
        }
    }

    pub(super) fn open_dropdown(&mut self) {
        let Some(field) = self.active_field() else {
            return;
        };
        let current = match field {
            DropdownField::ModelParam(ModelParamRow::Channel) => {
                OptionValue::Model(self.model_management.model_key.clone())
            }
            DropdownField::ModelParam(ModelParamRow::Window) => {
                OptionValue::Int(self.model_management.window_tokens)
            }
            DropdownField::ModelParam(ModelParamRow::Compaction) => {
                OptionValue::Int(self.model_management.percent)
            }
            DropdownField::ModelParam(ModelParamRow::NativeCompaction) => {
                OptionValue::Int(i64::from(self.model_management.native_gpt))
            }
            DropdownField::ModelParam(ModelParamRow::Reasoning) => {
                OptionValue::Text(self.model_management.reasoning.clone())
            }
            DropdownField::ModelParam(ModelParamRow::CodexAutoReview) => return,
            // 视觉页的候选没有「当前值」：游标停在第一项。
            DropdownField::VisionAdd => OptionValue::Text(String::new()),
            // 常驻候选是多选：光标停在第一个已勾选的项上，没勾时停在「全部取消」。
            DropdownField::ResidentSkill => OptionValue::Text(
                self.suggestion
                    .resident_skills
                    .first()
                    .cloned()
                    .unwrap_or_default(),
            ),
            DropdownField::SuggestionModel => {
                OptionValue::Text(self.suggestion_model_value())
            }
            // 子代理模型行：游标停在当前覆盖的模型；继承时停在首项「继承主模型」。
            DropdownField::SubagentModel => OptionValue::Text(self.selected_subagent_model()),
            // 表单页的模型项与文本项都按字段值定位游标。
            DropdownField::Form(index) => {
                let Some(form) = self.form() else {
                    return;
                };
                let Some(spec) = form.field(index) else {
                    return;
                };
                let raw = form.value(index).map(|value| value.text()).unwrap_or("");
                match spec.kind {
                    FieldKind::ModelChannel => OptionValue::Model(raw.to_string()),
                    _ => OptionValue::Text(raw.to_string()),
                }
            }
        };
        let selected = self
            .options_for(field)
            .iter()
            .position(|(_, option)| *option == current)
            .unwrap_or(0);
        self.dropdown = Some(Dropdown { field, selected });
    }

    pub(super) fn move_candidate(&mut self, delta: isize) {
        // 先算出候选数量再改动游标：`options_for` 借整个 `self`，不能与游标的可变借用重叠。
        let Some(field) = self.dropdown.map(|dropdown| dropdown.field) else {
            return;
        };
        let count = self.options_for(field).len() as isize;
        if count == 0 {
            return;
        }
        let Some(dropdown) = self.dropdown.as_mut() else {
            return;
        };
        dropdown.selected = ((dropdown.selected as isize + delta).rem_euclid(count)) as usize;
    }

    /// 某个字段的候选：模型与渠道项随配置变化，表单页的候选取自字段表，其余是静态表。
    pub(super) fn options_for(&self, field: DropdownField) -> Vec<(String, OptionValue)> {
        match field {
            DropdownField::ModelParam(row) => self.model_param_options(row),
            DropdownField::SuggestionModel => self.suggestion_model_options(),
            DropdownField::ResidentSkill => {
                // 多选：第一行是「全部取消」（取值空串），其余每项带勾选标记。
                let mut options = vec![("全部取消".to_string(), OptionValue::Text(String::new()))];
                options.extend(self.suggestion.skills.iter().map(|skill| {
                    let mark = if self.is_resident_skill(&skill.name) {
                        "[x]"
                    } else {
                        "[ ]"
                    };
                    (
                        format!("{mark} {}", skill.name),
                        OptionValue::Text(skill.name.clone()),
                    )
                }));
                options
            }
            // 视觉页的候选是渠道列表，与「A 添加」的语义一致。
            DropdownField::VisionAdd => self.channel_options(),
            DropdownField::SubagentModel => self.subagent_model_options(),
            DropdownField::Form(index) => match self.form().and_then(|form| form.field(index)) {
                Some(FieldSpec {
                    kind: FieldKind::Enum(options),
                    ..
                }) => options
                    .iter()
                    .map(|(label, value)| {
                        (
                            (*label).to_string(),
                            OptionValue::Text((*value).to_string()),
                        )
                    })
                    .collect(),
                Some(FieldSpec {
                    kind: FieldKind::ModelChannel,
                    ..
                }) => self.channel_options(),
                Some(FieldSpec {
                    kind: FieldKind::ModelId,
                    ..
                }) => {
                    let kind = self.form().map(|form| form.kind());
                    match kind {
                        Some(kind) => self
                            .model_candidates_for(kind)
                            .into_iter()
                            .map(|model| (model.clone(), OptionValue::Text(model)))
                            .collect(),
                        None => Vec::new(),
                    }
                }
                _ => Vec::new(),
            }
        }
    }

    /// 渠道候选（文案 = 渠道名，取值 = 渠道 key）。
    pub(super) fn channel_options(&self) -> Vec<(String, OptionValue)> {
        self.model_management
            .rows
            .iter()
            .map(|row| {
                let label = if row.name.trim().is_empty() {
                    row.key.clone()
                } else {
                    row.name.clone()
                };
                (label, OptionValue::Model(row.key.clone()))
            })
            .collect()
    }

    /// 建议模型候选：主模型（内置关键词检索）+ 模型管理里已启用的渠道 + 决策模型页已启用的渠道。
    pub(super) fn suggestion_model_options(&self) -> Vec<(String, OptionValue)> {
        use omnicrawl_config::features::suggestion::SUGGESTION_MODEL_MAIN_LABEL;
        let current = self.suggestion_model_value();
        let mut options = vec![(
            SUGGESTION_MODEL_MAIN_LABEL.to_string(),
            OptionValue::Text("main".to_string()),
        )];
        let mut found = current == "main";
        for row in &self.model_management.rows {
            if !row.enabled || row.key.trim().is_empty() || row.model_id.trim().is_empty() {
                continue;
            }
            let value = format!("model:{}", row.key);
            found |= value == current;
            let label = if row.name.trim().is_empty() {
                row.key.clone()
            } else {
                row.name.clone()
            };
            options.push((
                format!("模型：{label} · {}", row.model_id),
                OptionValue::Text(value),
            ));
        }
        for row in &self.decision_models.rows {
            if !row.enabled || row.key.trim().is_empty() {
                continue;
            }
            let value = format!("decision:{}", row.key);
            found |= value == current;
            let label = if row.name.trim().is_empty() {
                row.key.clone()
            } else {
                row.name.clone()
            };
            options.push((
                format!("决策模型：{label} · {}", row.key),
                OptionValue::Text(value),
            ));
        }
        // 配置里选了但当前列表没有（被禁用/删除）：仍显示当前项，便于用户看见并改回去。
        if !found {
            options.push((
                self.suggestion_model_label(),
                OptionValue::Text(current),
            ));
        }
        options
    }

    /// 当前选中的子代理模型行对应的模型覆盖；非模型行或继承时为空串。
    pub(super) fn selected_subagent_model(&self) -> String {
        self.subagents
            .rows
            .get(self.subagents.selected)
            .filter(|row| row.key.starts_with(SUBAGENT_MODEL_KEY_PREFIX))
            .map(subagent_row_model_value)
            .unwrap_or_default()
    }

    pub(super) fn subagent_model_options(&self) -> Vec<(String, OptionValue)> {
        let mut options = vec![(
            SUBAGENT_MODEL_INHERIT.to_string(),
            OptionValue::Text(String::new()),
        )];
        let current = self.selected_subagent_model();
        let mut found = current.is_empty();
        for row in &self.model_management.rows {
            if !row.enabled
                || row.key.trim().is_empty()
                || row.model_id.trim().is_empty()
                || row.key.eq_ignore_ascii_case("inherit")
            {
                continue;
            }
            found |= row.key == current;
            options.push((row.subagent_model_label(), OptionValue::Text(row.key.clone())));
        }
        if !found {
            options.push((current.clone(), OptionValue::Text(current)));
        }
        options
    }

    /// 模型管理页参数行的候选。
    pub(super) fn model_param_options(&self, row: ModelParamRow) -> Vec<(String, OptionValue)> {
        match row {
            ModelParamRow::Channel => self.channel_options(),
            ModelParamRow::Window => context_window_options()
                .into_iter()
                .map(|(label, value)| (label, OptionValue::Int(value)))
                .collect(),
            ModelParamRow::Compaction => context_compaction_options()
                .into_iter()
                .map(|(label, value)| (label, OptionValue::Int(value)))
                .collect(),
            ModelParamRow::NativeCompaction => vec![
                ("开启".to_string(), OptionValue::Int(1)),
                ("关闭".to_string(), OptionValue::Int(0)),
            ],
            ModelParamRow::Reasoning => REASONING_OPTIONS
                .iter()
                .map(|(option, label)| {
                    (
                        (*label).to_string(),
                        OptionValue::Text((*option).to_string()),
                    )
                })
                .collect(),
            ModelParamRow::CodexAutoReview => Vec::new(),
        }
    }

    /// 当前展开的下拉的候选；没有展开时为空（渲染层用）。
    pub fn dropdown_options(&self) -> Vec<(String, OptionValue)> {
        match self.dropdown {
            Some(dropdown) => self.options_for(dropdown.field),
            None => Vec::new(),
        }
    }

    /// 常驻候选浮层里按空格：勾上 / 取消当前项，「全部取消」清空整份列表。
    ///
    /// 浮层不收起：常驻本来就是复选，勾完这一条接着勾下一条是常态。
    pub(super) fn toggle_resident_candidate(&mut self) -> Option<SettingsEvent> {
        let dropdown = self.dropdown?;
        if dropdown.field != DropdownField::ResidentSkill {
            return None;
        }
        let (_, option) = self.options_for(dropdown.field).get(dropdown.selected)?.clone();
        let OptionValue::Text(value) = option else {
            return None;
        };
        let mut names = self.suggestion.resident_skills.clone();
        if value.is_empty() {
            if names.is_empty() {
                return None;
            }
            names.clear();
        } else if let Some(index) = names.iter().position(|name| *name == value) {
            names.remove(index);
        } else {
            names.push(value);
        }
        Some(SettingsEvent::Apply(SettingsChange::ResidentSkills { names }))
    }

    /// 确认候选：值未变则不动作（Textual `Select` 只在值真正变化时触发保存）。
    ///
    /// 常驻候选例外：它是多选，勾选由空格逐条生效，`Enter` 只负责收起浮层。
    pub(super) fn confirm_dropdown(&mut self) -> Option<SettingsEvent> {
        let dropdown = self.dropdown.take()?;
        if dropdown.field == DropdownField::ResidentSkill {
            return None;
        }
        let options = self.options_for(dropdown.field);
        let (_, value) = options.get(dropdown.selected)?.clone();
        match (dropdown.field, value) {
            // 建议模型行：选中即保存；`main` / `model:<key>` / `decision:<key>` 写回配置。
            (DropdownField::SuggestionModel, OptionValue::Text(selection))
            | (DropdownField::SuggestionModel, OptionValue::Model(selection)) => {
                if selection == self.suggestion_model_value() {
                    return None;
                }
                let (kind, key) = parse_suggestion_model_selection(&selection);
                Some(SettingsEvent::Apply(SettingsChange::SuggestionModel {
                    kind: kind.to_string(),
                    key: key.to_string(),
                }))
            }
            // 模型管理页的参数行：选中即保存。
            (DropdownField::ModelParam(ModelParamRow::Channel), OptionValue::Model(key)) => {
                if key == self.model_management.model_key {
                    return None;
                }
                Some(SettingsEvent::Apply(SettingsChange::Model { key }))
            }
            (DropdownField::ModelParam(ModelParamRow::Window), OptionValue::Int(tokens)) => {
                if tokens == self.model_management.window_tokens {
                    return None;
                }
                Some(SettingsEvent::Apply(SettingsChange::ContextWindow {
                    tokens,
                }))
            }
            (DropdownField::ModelParam(ModelParamRow::Compaction), OptionValue::Int(percent)) => {
                if percent == self.model_management.percent {
                    return None;
                }
                Some(SettingsEvent::Apply(SettingsChange::CompactionPercent {
                    percent,
                }))
            }
            (DropdownField::ModelParam(ModelParamRow::NativeCompaction), OptionValue::Int(value)) => {
                let enabled = value == 1;
                if enabled == self.model_management.native_gpt { return None; }
                Some(SettingsEvent::Apply(SettingsChange::NativeCompaction { enabled }))
            }
            (DropdownField::ModelParam(ModelParamRow::Reasoning), OptionValue::Text(effort)) => {
                if effort == self.model_management.reasoning {
                    return None;
                }
                Some(SettingsEvent::Apply(SettingsChange::Reasoning { effort }))
            }
            // 表单页的候选只落进草稿，不即时保存（等 `Ctrl+S`）。
            (DropdownField::Form(index), value) => {
                let text = match value {
                    OptionValue::Text(text) | OptionValue::Model(text) => text,
                    _ => return None,
                };
                let kind = self.form().map(|form| form.kind())?;
                let is_channel = matches!(
                    self.form()
                        .and_then(|form| form.field(index))
                        .map(|spec| spec.kind),
                    Some(FieldKind::ModelChannel)
                );
                if let Some(form) = self.forms.get_mut(kind.index()) {
                    form.set_value(index, FieldValue::Text(text.clone()));
                    form.set_status(format!("已选择：{text}；按 Ctrl+S 保存。"));
                }
                // 图像生成页换服务商：另一条通道的行藏起来（取值留在草稿里）。
                if kind == FormKind::ImageGen && index == IMAGE_GEN_PROVIDER_INDEX {
                    if let Some(form) = self.forms.get_mut(kind.index()) {
                        let gemini = text.trim().eq_ignore_ascii_case("gemini");
                        form.set_gemini(gemini);
                    }
                }
                // 换渠道后模型列清空，并让下一次进模型列重新发现。
                if is_channel {
                    self.reset_model_for_channel(kind, &text);
                }
                None
            }
            // 视觉页的「A 添加」：把选中的渠道作为一条 custom 引用加进列表。
            (DropdownField::VisionAdd, OptionValue::Model(key)) => {
                self.add_vision_model(&key);
                None
            }
            // 子任务页的子代理模型行：选中即保存；空串表示恢复继承主模型。
            (
                DropdownField::SubagentModel,
                OptionValue::Model(selection) | OptionValue::Text(selection),
            ) => {
                let row = self.subagents.rows.get(self.subagents.selected)?;
                let role = subagent_model_role(&row.key)?.to_string();
                let current = subagent_row_model_value(row);
                let next = selection.trim().to_string();
                if next == current {
                    return None;
                }
                let model = (!next.is_empty()).then_some(next);
                Some(SettingsEvent::Apply(SettingsChange::Subagent(
                    SubagentChange::Model { role, model },
                )))
            }
            _ => None,
        }
    }
}

/// 解析建议模型下拉取值：`main` / `model:<key>` / `decision:<key>`。
fn parse_suggestion_model_selection(value: &str) -> (&'static str, &str) {
    use omnicrawl_config::features::suggestion::{
        SUGGESTION_MODEL_KIND_DECISION, SUGGESTION_MODEL_KIND_MAIN,
        SUGGESTION_MODEL_KIND_MODEL,
    };
    let value = value.trim();
    if let Some(key) = value.strip_prefix("model:") {
        (SUGGESTION_MODEL_KIND_MODEL, key)
    } else if let Some(key) = value.strip_prefix("decision:") {
        (SUGGESTION_MODEL_KIND_DECISION, key)
    } else {
        (SUGGESTION_MODEL_KIND_MAIN, "")
    }
}
