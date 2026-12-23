//! 只读视图：渲染层要读的行、状态文本与表单快照。
//!
//! 渲染只读这一层，改版式不需要碰键位与写盘。

use super::*;

impl SettingsState {
    // ---------- 只读访问（渲染层用） ----------

    pub fn rows(&self) -> [&'static str; ROW_ORDER.len()] {
        ROW_ORDER
    }

    pub fn dropdown(&self) -> Option<Dropdown> {
        self.dropdown
    }

    pub fn tool_rows(&self) -> &[ToolSwitchRow] {
        &self.tools.rows
    }

    pub fn tool_selected(&self) -> usize {
        self.tools.selected
    }

    /// 工具页首行的审查模式显示文案（`工具调用审查：自动审查`）。
    pub fn tool_approval_value(&self) -> String {
        approval_mode_label(&self.tools.approval)
    }

    /// 工具页的可选行数：审查模式 + 逐工具开关。
    pub fn tool_row_count(&self) -> usize {
        self.tools.rows.len() + TOOLS_SWITCH_ROW_OFFSET
    }

    pub fn subagent_rows(&self) -> &[SubagentRow] {
        &self.subagents.rows
    }

    /// 提问建议页的开关当前是否开启。
    pub fn suggestion_enabled(&self) -> bool {
        self.suggestion.enabled
    }

    /// 提问建议页下方列表里的 Skill（渲染层用）。
    pub fn suggestion_skills(&self) -> &[SuggestionSkillRow] {
        &self.suggestion.skills
    }

    /// 常驻 Skill 名称（渲染层用；空表示不常驻）。
    pub fn resident_skill_names(&self) -> &[String] {
        &self.suggestion.resident_skills
    }

    /// 某一项是否已勾选为常驻（下拉候选的高亮与勾选标记用）。
    pub fn is_resident_skill(&self, name: &str) -> bool {
        self.suggestion.resident_skills.iter().any(|item| item == name)
    }

    pub fn suggestion_selected(&self) -> usize {
        self.suggestion.selected
    }

    /// 详情态下是否正显示某个 Skill 的描述。
    pub fn suggestion_detail_open(&self) -> bool {
        self.suggestion.detail.is_some()
    }

    pub fn subagent_selected(&self) -> usize {
        self.subagents.selected
    }

    /// MCP 全局设置行（渲染层用）。
    pub fn mcp_rows(&self) -> Vec<McpRowView> {
        let values = self.mcp.global_values();
        MCP_ROW_LABELS
            .iter()
            .enumerate()
            .map(|(index, label)| McpRowView {
                label,
                value: values[index].clone(),
                selected: !self.mcp.servers_view
                    && self.mcp.editor.is_none()
                    && index == self.mcp.selected,
            })
            .collect()
    }

    /// MCP 面板当前是否停在 Server 列表。
    pub fn mcp_servers_view(&self) -> bool {
        self.mcp.servers_view
    }

    /// MCP Server 列表（渲染层用）。
    pub fn mcp_server_rows(&self) -> &[McpServerRow] {
        &self.mcp.servers
    }

    pub fn mcp_server_selected(&self) -> usize {
        self.mcp.server_selected
    }

    /// 正在编辑的 Server 标题；不在编辑器时为 `None`。
    pub fn mcp_editor_title(&self) -> Option<String> {
        self.mcp.editor.as_ref().map(|editor| {
            if editor.is_new {
                "添加 MCP Server".to_string()
            } else {
                "编辑 MCP Server".to_string()
            }
        })
    }

    /// Server 编辑器的字段行；不在编辑器时为空。
    pub fn mcp_editor_rows(&self) -> Vec<McpEditorRowView> {
        let Some(editor) = self.mcp.editor.as_ref() else {
            return Vec::new();
        };
        let draft = &editor.draft;
        let values: [String; MCP_EDITOR_FIELD_COUNT] = [
            draft.name.clone(),
            draft.transport.clone(),
            draft.command.clone(),
            draft.args.clone(),
            draft.url.clone(),
            draft.timeout_seconds.to_string(),
            draft.risk_level.clone(),
            draft.env.clone(),
            draft.headers.clone(),
        ];
        MCP_EDITOR_LABELS
            .iter()
            .enumerate()
            .map(|(index, label)| {
                let focused = index == editor.focused;
                let editing = focused && editor.input.is_some();
                let shown = if editing {
                    editor
                        .input
                        .as_ref()
                        .map(|composer| composer.line_with_caret(FORM_INPUT_WIDTH))
                        .unwrap_or_default()
                } else {
                    values[index].clone()
                };
                McpEditorRowView {
                    label,
                    value: shown,
                    editing,
                    focused,
                    has_menu: index == MCP_EDITOR_TRANSPORT || index == MCP_EDITOR_RISK,
                }
            })
            .collect()
    }

    /// 聚焦字段在**可见行**里的序号（渲染层按它滚动窗口）。
    pub fn form_focus_position(&self) -> usize {
        self.form()
            .map(|form| {
                form.visible_indices()
                    .iter()
                    .position(|index| *index == form.focused())
                    .unwrap_or(0)
            })
            .unwrap_or(0)
    }

    /// 表单页当前显示的字段个数（隐藏字段不计入滚动窗口）。
    pub fn form_field_count(&self) -> usize {
        self.form()
            .map(|form| form.visible_indices().len())
            .unwrap_or(0)
    }

    /// 表单页的字段行（渲染层用）；不在表单页时为空。隐藏字段不出现在这份清单里。
    pub fn form_rows(&self) -> Vec<FormFieldView> {
        let Pane::Form(_) = self.pane else {
            return Vec::new();
        };
        let Some(form) = self.form() else {
            return Vec::new();
        };
        form.visible_indices()
            .into_iter()
            .filter_map(|index| {
                let spec = form.field(index)?;
                Some(FormFieldView {
                    label: spec.label,
                    value: self.form_field_value(form, index, spec),
                    has_menu: matches!(
                        spec.kind,
                        FieldKind::Enum(_) | FieldKind::ModelChannel | FieldKind::ModelId
                    ),
                    editing: index == form.focused() && form.input().is_some(),
                    focused: index == form.focused(),
                })
            })
            .collect()
    }

    /// 表单字段的显示文本：开关用两态文案，候选与模型项换成界面文案，输入态带光标块。
    pub(super) fn form_field_value(
        &self,
        form: &FormState,
        index: usize,
        spec: FieldSpec,
    ) -> String {
        if index == form.focused() {
            if let Some(composer) = form.input() {
                // 编辑态显示回填后的当前值（含光标），方便直接修改或删空；非编辑态只见掩码。
                return composer.line_with_caret(FORM_INPUT_WIDTH);
            }
        }
        let raw = form.value(index).map(|value| value.text()).unwrap_or("");
        match spec.kind {
            FieldKind::Flag => {
                let (off, on) = spec.flag_labels;
                if form.value(index).map(|value| value.flag()).unwrap_or(false) {
                    on.to_string()
                } else {
                    off.to_string()
                }
            }
            FieldKind::Enum(options) => options
                .iter()
                .find(|(_, option)| *option == raw)
                .map(|(label, _)| (*label).to_string())
                .unwrap_or_else(|| raw.to_string()),
            FieldKind::ModelChannel | FieldKind::ModelId => self.model_select_value(spec, raw),
            // 凭据从不回显：已配置显示掩码，未配置显示明确文案（草稿里存的是掩码或新值）。
            FieldKind::Secret => {
                if raw.trim().is_empty() {
                    "（未配置）".to_string()
                } else {
                    MASKED_SECRET.to_string()
                }
            }
            FieldKind::Int | FieldKind::Float | FieldKind::Text => raw.to_string(),
        }
    }

    /// 模型选择字段的显示文本：渠道列显示渠道名，模型列显示模型 ID（或「渠道默认」）。
    ///
    /// 草稿里存的是原始值（渠道 key 与模型 ID），这里换成界面文案。
    pub(super) fn model_select_value(&self, field: FieldSpec, raw: &str) -> String {
        match field.kind {
            FieldKind::ModelChannel => self
                .model_management
                .rows
                .iter()
                .find(|row| row.key == raw)
                .map(|row| {
                    if row.name.trim().is_empty() {
                        row.key.clone()
                    } else {
                        row.name.clone()
                    }
                })
                .unwrap_or_else(|| {
                    if raw.trim().is_empty() {
                        "（未选择）".to_string()
                    } else {
                        raw.to_string()
                    }
                }),
            FieldKind::ModelId => {
                if raw.trim().is_empty() {
                    "（渠道默认）".to_string()
                } else {
                    raw.to_string()
                }
            }
            _ => raw.to_string(),
        }
    }

    /// 当前面板底部的一行状态文本；没有状态文本的面板返回空串。
    pub fn status(&self) -> &str {
        match self.pane {
            Pane::Tools => &self.tools.status,
            Pane::Mcp => &self.mcp.status,
            Pane::Subagents => &self.subagents.status,
            Pane::Suggestion => &self.suggestion.status,
            Pane::Clis => &self.clis.status,
            Pane::Vision => &self.vision.status,
            Pane::ModelManagement => &self.model_management.status,
            Pane::DecisionModels => &self.decision_models.status,
            Pane::EmbeddingModels => &self.embedding_models.status,
            Pane::Form(_) => self.form().map(|form| form.status()).unwrap_or(""),
            Pane::Tts => &self.tts.status,
            Pane::Sessions => &self.sessions.status,
            Pane::Memory => &self.memory.status,
            Pane::Worklog => &self.worklog.status,
            Pane::Background => &self.background.status,
            Pane::Pending => "",
        }
    }

    /// 面板内的操作提示行。
    pub fn pane_hint(&self) -> &'static str {
        match self.pane {
            Pane::Tools => TOOLS_HINT,
            Pane::Mcp => {
                if self.mcp.editor.is_some() {
                    MCP_EDITOR_HINT
                } else if self.mcp.servers_view {
                    MCP_SERVERS_HINT
                } else {
                    MCP_HINT
                }
            }
            Pane::Subagents => SUBAGENTS_HINT,
            Pane::Suggestion => {
                if self.suggestion.detail.is_some() {
                    SUGGESTION_DETAIL_HINT
                } else {
                    SUGGESTION_HINT
                }
            }
            Pane::Clis => {
                if self.clis.detail.is_some() {
                    CLIS_DETAIL_HINT
                } else {
                    CLIS_HINT
                }
            }
            Pane::Vision => VISION_HINT,
            Pane::ModelManagement => {
                if self.model_management.form.is_some() {
                    MODEL_FORM_HINT
                } else {
                    MODEL_LIST_HINT
                }
            }
            Pane::DecisionModels => {
                if self.decision_models.form.is_some() {
                    DECISION_FORM_HINT
                } else {
                    DECISION_LIST_HINT
                }
            }
            Pane::EmbeddingModels => {
                if self.embedding_models.form.is_some() {
                    EMBEDDING_FORM_HINT
                } else {
                    EMBEDDING_LIST_HINT
                }
            }
            Pane::Form(FormKind::ToolOutputCompression) => COMPRESSION_HINT,
            Pane::Form(FormKind::WebSearch) => WEB_SEARCH_HINT,
            Pane::Form(FormKind::Sandbox) => SANDBOX_HINT,
            Pane::Form(_) => FORM_HINT,
            Pane::Tts => TTS_HINT,
            Pane::Sessions => SESSIONS_HINT,
            Pane::Memory => MEMORY_HINT,
            Pane::Worklog => WORKLOG_HINT,
            Pane::Background => BACKGROUND_HINT,
            Pane::Pending => "",
        }
    }

    /// 当前表单页的草稿；不在表单页时为 `None`。
    pub(super) fn form(&self) -> Option<&FormState> {
        match self.pane {
            Pane::Form(kind) => self.forms.get(kind.index()),
            _ => None,
        }
    }

    pub(super) fn form_mut(&mut self) -> Option<&mut FormState> {
        match self.pane {
            Pane::Form(kind) => self.forms.get_mut(kind.index()),
            _ => None,
        }
    }

    /// TTS 页的行视图（渲染层用；顺序即当前可见行，索引即屏幕行号）。
    pub fn tts_rows(&self) -> Vec<TtsRowView> {
        self.tts.rows()
    }

    /// TTS 页某一行号在可见行里的下标（不可见时返回 `None`）。
    pub fn tts_row_index(&self, row: usize) -> Option<usize> {
        self.tts.visible_rows().iter().position(|item| *item == row)
    }

    pub fn tts_focused(&self) -> usize {
        self.tts.focused
    }

    /// TTS 页选中行在可见行里的下标（渲染层用它比屏幕行号）。
    pub fn tts_focused_index(&self) -> usize {
        self.tts
            .visible_rows()
            .iter()
            .position(|row| *row == self.tts.focused)
            .unwrap_or(0)
    }
}

/// 会话管理页的对外读写口（渲染层与宿主各用一半）。
impl SettingsState {
    /// 右侧当前是否挂在会话管理页（宿主据此决定要不要读列表）。
    pub fn is_sessions_pane(&self) -> bool {
        matches!(self.pane, Pane::Sessions)
    }

    /// 记忆页当前选中的行（渲染与宿主回填用）。
    pub fn memory_selected(&self) -> usize {
        self.memory.selected()
    }

    /// 记忆页某一行的展示值。
    pub fn memory_row_value(&self, row: MemoryRow) -> String {
        self.memory.row_value(row)
    }

    /// 记忆页是否处于「消除所有记忆」的待确认态。
    pub fn memory_confirming_clear(&self) -> bool {
        self.memory.confirming_clear()
    }

    /// 宿主回填：记忆开关的最新值（写盘成功后调用）。
    pub fn set_memory_enabled(&mut self, enabled: bool) {
        let (days, dream) = (self.memory.forget_after_days(), self.memory.dream());
        self.memory.sync(enabled, days, dream);
    }

    /// 宿主回填：遗忘时间的最新值（写盘成功后调用）。
    pub fn set_memory_forget_after(&mut self, days: i64) {
        let (enabled, dream) = (self.memory.enabled(), self.memory.dream());
        self.memory.sync(enabled, days, dream);
    }

    /// 宿主回填：做梦开关的最新值（写盘成功后调用）。
    pub fn set_memory_dream(&mut self, enabled: bool) {
        let (parent, days) = (self.memory.enabled(), self.memory.forget_after_days());
        self.memory.sync(parent, days, enabled);
    }

    /// 工作日志页当前选中的行（渲染与宿主回填用）。
    pub fn worklog_selected(&self) -> usize {
        self.worklog.selected()
    }

    /// 工作日志页某一行的展示值。
    pub fn worklog_row_value(&self, row: WorklogRow) -> String {
        self.worklog.row_value(row)
    }

    /// 工作日志页是否处于「清除所有工作日志」的待确认态。
    pub fn worklog_confirming_clear(&self) -> bool {
        self.worklog.confirming_clear()
    }

    /// 宿主回填：工作日志开关的最新值（写盘成功后调用）。
    pub fn set_worklog_enabled(&mut self, enabled: bool) {
        self.worklog.sync(enabled);
    }

    /// 后台活跃页当前选中的行（渲染与宿主回填用）。
    pub fn background_selected(&self) -> usize {
        self.background.selected()
    }

    /// 后台活跃页某一行的展示值。
    pub fn background_row_value(&self, row: BackgroundRow) -> String {
        self.background.row_value(row)
    }

    /// 宿主回填：后台活跃的两个开关与托盘进程现状（写盘与起停之后调用）。
    pub fn set_background(&mut self, values: BackgroundValues) {
        self.background.sync(
            values.resident,
            values.autostart,
            values.running,
            values.supported,
        );
    }

    /// 直接写后台活跃页的状态行（宿主回填现状时用，不带「失败」语义）。
    pub fn set_background_status(&mut self, message: String) {
        self.background.status = message;
    }

    /// 当前列表（宿主注入、渲染读取）。
    pub fn session_rows(&self) -> &[SessionRow] {
        self.sessions.rows()
    }

    pub fn session_selected(&self) -> usize {
        self.sessions.selected()
    }

    pub fn session_confirming(&self) -> Option<&PendingDelete> {
        self.sessions.confirming()
    }

    /// 宿主回填会话列表：`items` 是内核返回的索引条目，当前会话会被标出来。
    pub fn set_sessions(&mut self, items: Vec<SessionRow>) {
        self.sessions.set_rows(items);
    }

    /// 删除成功后的就地更新：把那一行摘掉，并清掉待确认状态。
    ///
    /// 不直接重读列表：删除的回执已经确认过目标 id，就地摘行能立刻反映结果；
    /// 用户想对齐磁盘现状可以按 `R`。
    pub fn remove_session_row(&mut self, session_id: &str) {
        let rows: Vec<SessionRow> = self
            .sessions
            .rows()
            .iter()
            .filter(|row| row.session_id != session_id)
            .cloned()
            .collect();
        self.sessions.set_rows(rows);
        self.sessions.status = "已删除该会话。".to_string();
    }

    /// 进入会话管理页时由宿主记录一次读取失败的原因。
    pub fn set_sessions_status(&mut self, message: &str) {
        self.sessions.status = message.to_string();
    }
}
