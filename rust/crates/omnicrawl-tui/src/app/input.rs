//! 终端输入编排：键盘、鼠标、拖选、滚动条、命令菜单与排队输入的按键派发。
//!
//! 只做「把事件翻译成 `AppState` 与内核命令」，业务语义在各 `apply_*` 与命令层。
//! 拆成独立 `impl App` 块，避免与内核编排、设置应用混在一个文件里。

use super::*;

impl App {
    /// 处理一个终端事件。
    pub fn handle_event(&mut self, event: Event) {
        if self.state.startup_transition_active() {
            match &event {
                Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved => return,
                Event::Mouse(_) => {
                    self.state.skip_startup_transition();
                    return;
                }
                Event::Key(key) if key.kind == KeyEventKind::Release && !is_ctrl_v_release(*key) => {}
                Event::Key(_) | Event::Paste(_) => {
                    self.state.skip_startup_transition();
                }
                _ => {}
            }
        }
        if let Event::Mouse(mouse) = &event {
            if self.settings.is_none()
                && self.scrollbar_drag.handle(&mut self.state, self.viewport, mouse)
            {
                return;
            }
        }
        // 其他输入可能改变输入框、命令菜单、排队预览、悬停态或拖选。
        if matches!(
            event,
            Event::Key(_) | Event::Mouse(_) | Event::Paste(_) | Event::Resize(..)
        ) {
            self.state.touch_composer();
        }
        // 键盘与粘贴打断闪烁：相位重新起算为可见，光标跟着输入立刻出现。
        // 鼠标移动不算（悬停探针一直在动，会把光标钉成常亮）。
        if matches!(event, Event::Key(_) | Event::Paste(_)) {
            self.state.reset_caret_blink();
        }
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                // 设置面板是模态页：它开着时按键都归它（与 Python 的 `SettingsScreen` 一致）；
                // 鼠标同理——面板铺满整屏，落点只能按面板自己的命中区判。
                if self.settings.is_some() {
                    self.handle_settings_key(key);
                    return;
                }
                self.handle_key(key);
            }
            // Ctrl+V 的**抬起**：Windows Terminal 把 `ctrl+v` 绑成自家粘贴动作，按下被它吃掉，
            // 只有抬起透传；图片粘贴挂在这里才对（详见 `handle_ctrl_v_release`）。
            // 抬起也可能来自文本粘贴，此时 `paste_clipboard_image` 自己返回 `false`，不干扰正文。
            Event::Key(key) if is_ctrl_v_release(key) => self.handle_ctrl_v_release(),
            Event::Mouse(mouse) if self.settings.is_some() => self.handle_settings_mouse(mouse),
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            // 设置面板是模态页：粘贴落进当前字段的输入态（对映 Textual `Input::_on_paste`），
            // 没有正在编辑的字段时丢弃，不落到主输入框。
            Event::Paste(text) if self.settings.is_some() => {
                if let Some(settings) = self.settings.as_mut() {
                    settings.paste(&text);
                }
            }
            Event::Paste(text) if !self.kernel_lost => {
                self.state.model_menu.close();
                // 整段就是一个存在的文档/图片路径 → 转成对应块；否则按文本折叠
                // （多行折成 `[粘贴 #n +N 行]`，提交时还原）。
                if !self.paste_document_path(&text) && !self.paste_image_path(&text) {
                    self.state.composer.insert_paste(&text);
                }
            }
            Event::Resize(..) => {}
            _ => {}
        }
    }

    /// 鼠标事件：滚轮滚动消息区，左键拖选复制、按落点分派到排队预览或消息流。
    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) {
        // 提问面板开着时不允许点击展开/撤回：回填内容会被提问模式吞掉
        // （与 Python `_withdraw_pending_input` 的守卫同源）。
        let interactive = self.state.waiting().is_none();
        // 按住 Shift 的拖选留给终端自己做（Windows Terminal 支持），否则会与应用抢选择。
        let shift = mouse.modifiers.contains(KeyModifiers::SHIFT);
        // 点输入区边框上的 `[ ESC ]` 等同于按键盘 Esc（取消回合）——不受「等审批」限制。
        let on_esc = self
            .state
            .runtime_esc_area()
            .is_some_and(|area| area.contains(Position::new(mouse.column, mouse.row)));
        // 欢迎页徽标的可点段（模型名 / 推理档 / 审批模式 / MCP 数量）：按下即跳设置页。
        let badge_link = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.welcome_badge_link_at(mouse.column, mouse.row)
            }
            _ => None,
        };
        // 底栏工作区名：点一下打开仓库文件夹。
        let on_workspace = self
            .state
            .hud_workspace_area()
            .is_some_and(|area| area.contains(Position::new(mouse.column, mouse.row)));
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if on_workspace => {
                self.state.clear_selection();
                self.open_workspace_folder();
            }
            MouseEventKind::Down(MouseButton::Left) if on_esc => {
                if self.state.selection().is_some() {
                    self.state.clear_selection();
                } else if self.state.turn.is_running() {
                    self.cancel_turn();
                }
            }
            MouseEventKind::Down(MouseButton::Left) if badge_link.is_some() => {
                self.state.clear_selection();
                if let Some(link) = badge_link {
                    self.open_settings_at(link.settings_key());
                }
            }
            MouseEventKind::Moved => self.update_conversation_hover(mouse.column, mouse.row),
            MouseEventKind::ScrollUp => self.scroll_wheel(-WHEEL_STEP, mouse.column, mouse.row),
            MouseEventKind::ScrollDown => self.scroll_wheel(WHEEL_STEP, mouse.column, mouse.row),
            MouseEventKind::Down(MouseButton::Left) if interactive => {
                // 点输入框：把插入点挪到点中的那一格（用户要求鼠标能定插入位置），
                // 同时起选区锚点：接着拖就是选取输入框里的文字。
                if let Some(index) = self.composer_index(mouse.column, mouse.row) {
                    self.state.clear_selection();
                    self.composer_drag = true;
                    self.state.composer.begin_selection(index);
                } else if let Some(point) = self.conversation_point(mouse.column, mouse.row) {
                    if !shift {
                        // 两处选区不同时亮着：否则松手时分不清该复制哪一个。
                        self.composer_drag = false;
                        self.state.composer.clear_selection();
                        self.state.begin_selection(point.0, point.1);
                    }
                }
                self.handle_click(mouse.column, mouse.row);
            }
            MouseEventKind::Drag(MouseButton::Left) if interactive && !shift => {
                if self.composer_drag {
                    self.extend_composer_selection(mouse.column, mouse.row);
                } else if let Some(point) = self.conversation_point(mouse.column, mouse.row) {
                    self.state.extend_selection(point.0, point.1);
                }
            }
            MouseEventKind::Up(MouseButton::Left) if interactive => {
                if std::mem::take(&mut self.composer_drag) {
                    self.finish_composer_selection();
                } else {
                    self.finish_selection();
                }
            }
            // 右键落在输入区方框上：把剪贴板内容贴到插入点（文档 / 图片 / 文本同一套先后）。
            MouseEventKind::Down(MouseButton::Right) => {
                self.paste_at_composer(mouse.column, mouse.row)
            }
            _ => {}
        }
    }

    /// 右键点输入区方框：把剪贴板内容贴到插入点（用户要求的快速粘贴）。
    ///
    /// 与 `Ctrl+V` 同一条通路、同一套优先级：先认资源管理器复制的文件（`CF_HDROP`），
    /// 再认位图，最后才当文本粘。落在方框之外（会话流、HUD）时什么都不做——
    /// 那儿的右键交给终端自己。
    ///
    /// 落点在正文上时先把插入点挪过去再粘：右键一处就贴一处，不必先左键定位再右键。
    pub(super) fn paste_at_composer(&mut self, column: u16, row: u16) {
        // 内核已退出时输入框不再收内容（与按键路径同一道守卫），粘进来也发不出去。
        if self.kernel_lost || self.settings.is_some() {
            return;
        }
        let box_area = ui::layout(self.viewport, &self.state).composer_box;
        if !box_area.contains(Position::new(column, row)) {
            return;
        }
        if self.state.composer.selection().is_some() {
            self.state.composer.clear_selection();
        }
        if let Some(index) = self.composer_index(column, row) {
            self.state.composer.begin_selection(index);
        }
        if !self.paste_from_clipboard() {
            self.state
                .show_notice_line("剪贴板里没有可粘贴的内容。", Instant::now());
        }
        self.state.touch_composer();
    }

    /// 屏幕坐标 → 会话流的（显示行下标, 行内显示列）；不在会话文本区时返回 `None`。
    ///
    /// 与渲染、命中测试共用[`ui::layout`]与会话区换算，滚动/折行/宽字符都不会错位。
    pub(super) fn conversation_point(&self, column: u16, row: u16) -> Option<(usize, usize)> {
        let areas = ui::layout(self.viewport, &self.state);
        let area = areas.conversation;
        if !area.contains(Position::new(column, row)) {
            return None;
        }
        let relative = (row - area.y) as usize;
        let line =
            conversation::line_index(&self.state, area, self.state.scroll_from_bottom, relative)?;
        let text = conversation::text_area(area);
        Some((line, usize::from(column.saturating_sub(text.x))))
    }

    /// 输入框正文区的屏幕矩形（鼠标命中用）。
    ///
    /// 公开可见是为了让集成测试用同一套换算喂鼠标坐标——测试自己重算一遍布局，
    /// 测的就不再是真正在敲的那个区域了。
    pub fn composer_text_rect(&self) -> Rect {
        ui::composer::text_rect(ui::layout(self.viewport, &self.state).composer)
    }

    /// 滚轮：落点在输入框正文区且那里有可翻的内容时滚输入框，否则滚消息区。
    ///
    /// 与点选共用 [`ui::composer::text_rect`]：落在框内正文上就算「滚输入框」，
    /// 落在边框、占位区或会话区照旧滚消息区。`delta` 为负是向上（看更早的行）。
    pub(super) fn scroll_wheel(&mut self, delta: isize, column: u16, row: u16) {
        let area = self.composer_text_rect();
        if area.contains(Position::new(column, row))
            && self.state.composer.scroll_rows(delta, area.width)
        {
            return;
        }
        self.state.scroll_by(delta);
    }

    /// 屏幕坐标 → 输入框里的字符下标；不在输入框正文区时返回 `None`。
    ///
    /// 与渲染共用 [`ui::composer::text_rect`] 和 [`crate::state::Composer::char_index_at`]，
    /// 软折行、宽字符、内容超上限后的窗口滚动都不会错位。
    pub(super) fn composer_index(&self, column: u16, row: u16) -> Option<usize> {
        let area = self.composer_text_rect();
        if !area.contains(Position::new(column, row)) {
            return None;
        }
        Some(self.state.composer.char_index_at(
            area.width,
            usize::from(row - area.y),
            usize::from(column - area.x),
        ))
    }

    /// 拖选输入框：把拖动端挪到鼠标位置。
    ///
    /// 拖出正文区时不跨到会话流（那是另一条选区），而是贴到最近的一行：右侧越界自然成了
    /// 「到行尾」（列值大于行宽），下方越界贴到最后一行（输入框最多 5 行）。
    pub(super) fn extend_composer_selection(&mut self, column: u16, row: u16) {
        let area = self.composer_text_rect();
        // 只在正文区里算行号：越下越界贴到最后一行，越上贴到第一行（不会跨到会话流）。
        // 零高区域收不到按下事件，但拖选仍可能被叫到，所以先按 `max(1)` 挡一道除零。
        let height = usize::from(area.height.max(1));
        let row_in = usize::from(row.saturating_sub(area.y)).min(height - 1);
        let index = self.state.composer.char_index_at(
            area.width,
            row_in,
            usize::from(column.saturating_sub(area.x)),
        );
        self.state.composer.extend_selection(index);
    }

    /// 撤回输入框的上一步；没有可撤回的内容时给一行提示，别让人以为按键失灵。
    pub(super) fn undo_composer(&mut self) {
        if !self.state.composer.undo() {
            self.state
                .show_notice_line("没有可撤回的输入编辑。", Instant::now());
        }
        self.state.touch_composer();
    }

    /// 复原刚撤回的那一步。
    pub(super) fn redo_composer(&mut self) {
        if !self.state.composer.redo() {
            self.state
                .show_notice_line("没有可复原的输入编辑。", Instant::now());
        }
        self.state.touch_composer();
    }

    /// 撤回 / 复原键：`Ctrl+Z` 退一步，`Ctrl+Y` 或 `Ctrl+Shift+Z` 进一步。
    ///
    /// 大小写都收：Windows 上 `KeyCode` 由 `ToUnicodeEx` 反推，大写锁打开时 `z` 会被折成 `'Z'`，
    /// 只认小写的话 `Ctrl+Z` 会在大写锁下失灵。`Ctrl+Shift+Z` 与 `Ctrl+Y` 同义（编辑器惯例）。
    pub(super) fn handle_undo_key(&mut self, key: KeyEvent, ctrl: bool) -> bool {
        if !ctrl {
            return false;
        }
        match key.code {
            KeyCode::Char('z' | 'Z') => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.redo_composer();
                } else {
                    self.undo_composer();
                }
                true
            }
            KeyCode::Char('y' | 'Y') => {
                self.redo_composer();
                true
            }
            _ => false,
        }
    }

    /// 松左键：输入框里有选区就写剪切板（与会话区拖选同一套：复制完清掉高亮）。
    ///
    /// 只点一下（空选区）不算：那次点击的作用是定位插入点，光标已经落好了，
    /// 不该往剪切板里塞一个空字符串。
    pub(super) fn finish_composer_selection(&mut self) {
        let Some(text) = self.state.composer.selected_text() else {
            self.state.composer.clear_selection();
            return;
        };
        let characters = text.chars().count();
        let rows = text.lines().count();
        match crate::clipboard::copy_text(&text) {
            Ok(()) => {
                self.state.composer.clear_selection();
                let message = if rows > 1 {
                    format!("已复制输入框里选中的 {rows} 行到剪切板。")
                } else {
                    format!("已复制输入框里选中的 {characters} 个字符到剪切板。")
                };
                self.state.show_notice_line(message, Instant::now());
            }
            Err(error) => self.state.show_notice_line(
                format!("复制失败：{error}（可按住 Shift 拖选，用终端自带的复制）"),
                Instant::now(),
            ),
        }
    }

    /// 松左键：有选区就写剪切板并清掉高亮；没拖动（空选区）就当普通点击。
    pub(super) fn finish_selection(&mut self) {
        let Some(selection) = self.state.selection() else {
            return;
        };
        if selection.is_empty() {
            self.state.clear_selection();
            return;
        }
        let width =
            conversation::text_area(ui::layout(self.viewport, &self.state).conversation).width;
        let Some(text) = conversation::selection_text(&self.state, width) else {
            self.state.clear_selection();
            return;
        };
        let rows = text.lines().count();
        match crate::clipboard::copy_text(&text) {
            Ok(()) => {
                self.state.clear_selection();
                self.state
                    .show_notice_line(format!("已复制 {rows} 行到剪切板。"), Instant::now());
            }
            Err(error) => self.state.show_notice_line(
                format!("复制失败：{error}（可按住 Shift 拖选，用终端自带的复制）"),
                Instant::now(),
            ),
        }
    }

    /// 鼠标移动：关心输入区方框上边框里的 `[ ESC ]` 与工具卡标题行上的行内按钮
    /// （「立即结束」/「查看会话」），命中则点亮为淡黄色。
    ///
    /// `[ ESC ]` 的位置由渲染路径登记（`AppState::runtime_esc_area`），所以这里不必重算显示行——
    /// 长会话下那是一次不便宜的折行。卡片按钮的列区间随显示行缓存一起算好，
    /// 命中测试只做窗口换算。
    pub(super) fn update_conversation_hover(&mut self, column: u16, row: u16) {
        self.update_welcome_badge_hover(column, row);
        self.update_hud_workspace_hover(column, row);
        self.update_stop_button_hover(column, row);
        self.update_subagent_view_hover(column, row);
        self.update_continue_button_hover(column, row);
        self.update_retry_button_hover(column, row);
        if !self.state.turn.is_running() {
            self.state.runtime_esc_hover = false;
            return;
        }
        let hover = self
            .state
            .runtime_esc_area()
            .is_some_and(|area| area.contains(Position::new(column, row)));
        self.state.runtime_esc_hover = hover;
    }

    /// 悬停判定：鼠标是否落在欢迎页徽标某个可点段上（模型名 / 推理档 / 审批模式 / MCP 数）。
    ///
    /// 各段的屏幕矩形由渲染路径登记，这里只做落点比较；移开时立刻褪色。
    pub(super) fn update_welcome_badge_hover(&mut self, column: u16, row: u16) {
        let point = Position::new(column, row);
        let hover = self
            .state
            .welcome_badge_areas()
            .iter()
            .position(|area| area.is_some_and(|area| area.contains(point)));
        self.state.set_welcome_badge_hover(hover);
    }

    /// 悬停判定：鼠标是否落在底栏工作区名上（悬停时那段染成淡黄色）。
    ///
    /// 工作区名在底部 HUD 里，与消息流无关，命中只用渲染路径登记的矩形。
    pub(super) fn update_hud_workspace_hover(&mut self, column: u16, row: u16) {
        let hover = self
            .state
            .hud_workspace_area()
            .is_some_and(|area| area.contains(Position::new(column, row)));
        self.state.set_hud_workspace_hover(hover);
    }

    /// 落点命中的徽标段（点击跳转用）；没命中徽标时为 `None`。
    pub(super) fn welcome_badge_link_at(
        &self,
        column: u16,
        row: u16,
    ) -> Option<crate::ui::fullscreen::rendering::welcome_logo::BadgeLink> {
        self.state.welcome_badge_link_at(column, row)
    }

    /// 悬停判定：鼠标是否落在某个「重试」按钮上。
    pub(super) fn update_retry_button_hover(&mut self, column: u16, row: u16) {
        let area = ui::layout(self.viewport, &self.state).conversation;
        if !area.contains(Position::new(column, row)) {
            self.state.set_retry_button_hover(None);
            return;
        }
        let relative = usize::from(row - area.y);
        // 卡片按钮压在标题行右缘，命中它时不算重试按钮的悬停。
        let hovered = if self.on_card_button(area, relative, column) {
            None
        } else {
            match conversation::hit_test(&self.state, area, self.state.scroll_from_bottom, relative)
            {
                Some(LineHit::RetryTurn { index }) => Some(index),
                _ => None,
            }
        };
        self.state.set_retry_button_hover(hovered);
    }

    /// 悬停判定：鼠标是否落在某个卡片「停止」类按钮上（monitor 的「立即结束」或
    /// 运行中工具的「[ 停止 ]」）。
    pub(super) fn update_stop_button_hover(&mut self, column: u16, row: u16) {
        let area = ui::layout(self.viewport, &self.state).conversation;
        if !area.contains(Position::new(column, row)) {
            self.state.set_stop_button_hover(None);
            return;
        }
        let relative = usize::from(row - area.y);
        let hovered = if self.on_card_button(area, relative, column) {
            match conversation::card_button_kind(
                &self.state,
                area,
                self.state.scroll_from_bottom,
                relative,
            ) {
                Some(conversation::CardButtonKind::MonitorStop) => {
                    self.monitor_call_id_at(area, relative)
                }
                Some(conversation::CardButtonKind::ToolStop) => {
                    self.tool_stop_call_id_at(area, relative)
                }
                _ => None,
            }
        } else {
            None
        };
        self.state.set_stop_button_hover(hovered);
    }

    /// 悬停判定：鼠标是否落在某个「[ 继续 ]」按钮上（只认仍处于可点状态的那一个）。
    pub(super) fn update_continue_button_hover(&mut self, column: u16, row: u16) {
        let area = ui::layout(self.viewport, &self.state).conversation;
        if !area.contains(Position::new(column, row)) {
            self.state.set_continue_button_hover(false);
            return;
        }
        let relative = usize::from(row - area.y);
        let hovered = !self.on_card_button(area, relative, column)
            && self.on_continue_button(area, relative, column)
            && matches!(
                conversation::hit_test(
                    &self.state,
                    area,
                    self.state.scroll_from_bottom,
                    relative
                ),
                Some(LineHit::ContinueTurn { index })
                    if self.state.continue_button_state(index)
                        == crate::state::ContinueTurnState::Ready
            );
        self.state.set_continue_button_hover(hovered);
    }

    /// 屏幕列是否落在该行 `[ 继续 ]` 按钮的实际字符列上。
    pub(super) fn on_continue_button(&self, area: Rect, relative: usize, column: u16) -> bool {
        let text = conversation::text_area(area);
        conversation::continue_button_columns(
            &self.state,
            area,
            self.state.scroll_from_bottom,
            relative,
        )
        .is_some_and(|(start, width)| {
            let column = usize::from(column.saturating_sub(text.x));
            column >= usize::from(start) && column < usize::from(start) + usize::from(width)
        })
    }

    /// 悬停判定：鼠标是否落在某个「查看会话」按钮上。
    pub(super) fn update_subagent_view_hover(&mut self, column: u16, row: u16) {
        let area = ui::layout(self.viewport, &self.state).conversation;
        if !area.contains(Position::new(column, row)) {
            self.state.set_subagent_view_hover(None);
            return;
        }
        let relative = usize::from(row - area.y);
        let hovered = if self.on_card_button(area, relative, column)
            && conversation::card_button_kind(
                &self.state,
                area,
                self.state.scroll_from_bottom,
                relative,
            ) == Some(conversation::CardButtonKind::ViewSession)
        {
            self.subagent_view_call_id_at(area, relative)
        } else {
            None
        };
        self.state.set_subagent_view_hover(hovered);
    }

    /// 屏幕列是否落在该行卡片按钮的格子里。
    pub(super) fn on_card_button(&self, area: Rect, relative: usize, column: u16) -> bool {
        let text = conversation::text_area(area);
        conversation::card_button_columns(
            &self.state,
            area,
            self.state.scroll_from_bottom,
            relative,
        )
        .is_some_and(|(start, width)| {
            let column = usize::from(column.saturating_sub(text.x));
            column >= usize::from(start) && column < usize::from(start) + usize::from(width)
        })
    }

    /// 设置面板的鼠标事件：悬停只记录行（加亮交给渲染层），左键按命中区分派，
    /// 滚轮等价于按 `↑` / `↓`。
    ///
    /// 面板是整屏模态页，各页的滚动都跟着选中项走；唯一例外是提问建议页的 Skill 详情：
    /// 那段描述本身比窗口长，滚轮直接滚它。
    pub(super) fn handle_settings_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self
                    .settings
                    .as_ref()
                    .is_some_and(|settings| settings.suggestion_detail_open()) =>
            {
                let Some(settings) = self.settings.as_mut() else {
                    return;
                };
                settings.scroll_suggestion_detail(if mouse.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                });
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let Some(settings) = self.settings.as_mut() else {
                    return;
                };
                // 滚轮作用在哪一栏由落点决定：落在左栏就滚一级项列表，落在右栏就滚当前页。
                // 焦点随之移过去，后续按键与滚轮就都落在同一栏（与点击的语义一致）。
                match settings.hit_at(mouse.column, mouse.row) {
                    Some(crate::ui::settings::HitAction::Row(_)) => settings.back_to_list(),
                    Some(_) => settings.enter_pane(),
                    None => {}
                }
                settings.scroll(if mouse.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                });
            }
            MouseEventKind::Moved => {
                if let Some(settings) = self.settings.as_mut() {
                    let hover = settings.hit_at(mouse.column, mouse.row);
                    settings.set_hover(hover);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // 先取出事件再分派：`click` 要可变借用面板，而事件处理要可变借用 `App`。
                let event = {
                    let Some(settings) = self.settings.as_mut() else {
                        return;
                    };
                    let Some(action) = settings.hit_at(mouse.column, mouse.row) else {
                        return;
                    };
                    settings.click(action)
                };
                self.dispatch_settings_event(event);
            }
            _ => {}
        }
    }

    /// 左键点击：先在排队预览条上找命中，再到消息区找工具卡/思考段命中。
    pub(super) fn handle_click(&mut self, column: u16, row: u16) {
        let areas = ui::layout(self.viewport, &self.state);
        let point = Position::new(column, row);

        if areas.queue.contains(point) {
            let index = (row - areas.queue.y) as usize;
            match queue::hit(&self.state, areas.queue.width, index) {
                Some(QueueHit::Withdraw(index)) => {
                    if !self.state.withdraw_pending(index) {
                        return;
                    }
                }
                Some(QueueHit::Toggle) => self.state.toggle_queue_expanded(),
                None => {}
            }
            return;
        }

        if !areas.conversation.contains(point) {
            return;
        }
        let relative = (row - areas.conversation.y) as usize;
        // 卡片按钮优先：先于卡片的收起/展开判定，也先于选区。
        if self.on_card_button(areas.conversation, relative, column) {
            let kind = conversation::card_button_kind(
                &self.state,
                areas.conversation,
                self.state.scroll_from_bottom,
                relative,
            );
            match kind {
                Some(conversation::CardButtonKind::MonitorStop) => {
                    if let Some(call_id) =
                        self.monitor_call_id_at(areas.conversation, relative)
                    {
                        self.stop_monitor_poll(&call_id);
                    }
                }
                Some(conversation::CardButtonKind::ToolStop) => {
                    if let Some(call_id) =
                        self.tool_stop_call_id_at(areas.conversation, relative)
                    {
                        self.stop_tool_call(&call_id);
                    }
                }
                Some(conversation::CardButtonKind::ViewSession) => {
                    if let Some(call_id) =
                        self.subagent_view_call_id_at(areas.conversation, relative)
                    {
                        self.state.open_subagent_window(&call_id);
                    }
                }
                // 按钮格子命中但已没有对应按钮（缓存过期等）：直接返回，不误触发折叠/展开。
                None => {}
            }
            return;
        }
        let hit = conversation::hit_test(
            &self.state,
            areas.conversation,
            self.state.scroll_from_bottom,
            relative,
        );
        match hit {
            Some(LineHit::ToolHint { call_id }) => self.state.expand_tool(&call_id),
            Some(LineHit::ToolStop { call_id }) => self.stop_monitor_poll(&call_id),
            Some(LineHit::RetryTurn { index }) => self.retry_turn(index),
            Some(LineHit::ContinueTurn { index }) => {
                if self.on_continue_button(areas.conversation, relative, column) {
                    self.continue_turn_at(index);
                }
            }
            Some(LineHit::ToolCard { call_id }) => {
                // 对映 Python：缩略态点卡片无效，展开态点卡片才是收起。
                self.state.collapse_tool(&call_id);
            }
            // 图片块独占自己的点击：终端里只有缩略图，点它要的是原图（由系统默认应用打开）。
            Some(LineHit::OpenImage { key }) => self.open_image_in_default_app(&key),
            Some(LineHit::Reasoning { index }) => {
                self.state.toggle_reasoning_expanded(index);
            }
            None => {}
        }
    }

    /// `turn.submit` 的失败响应：把回合收口成可重试的失败提示。
    ///
    /// 内核在重试耗尽后返回的是回合终止错误（`turn_error`），这时本回合不会再有
    /// `turn.finished`，必须在这里自己复位状态行与在途卡片。
    pub(super) fn fail_submitted_turn(&mut self, message: &str) {
        // 回合已经收口（用户按 Esc 提前 fail_turn、或失败前已收到 `turn.finished`）：
        // 再落一条失败提示就是重复上报，直接跳过。
        if !self.state.turn.is_running() {
            return;
        }
        // 取消是用户自己的动作（Esc），不提供重试按钮——再发一次等于撤销用户意图。
        if message.contains("已取消") || message.contains("回合已取消") {
            self.state.fail_turn(message.to_string());
            return;
        }
        let retryable = is_retryable_failure(message);
        self.state.fail_turn_with(message.to_string(), retryable);
    }

    /// 「重试」按钮：用原样的用户消息再提交一次，重新进入自动重试循环。
    pub(super) fn retry_turn(&mut self, index: usize) {
        if self.state.turn.is_running() {
            self.state
                .show_notice_line("当前回合还在执行，等它结束再重试。", Instant::now());
            return;
        }
        let Some(text) = self.state.retry_failure(index) else {
            return;
        };
        // 只重发文本：失败的那一轮已经交过一次图，重放图片会让同一张图在上下文里出现两遍。
        self.retry_to_kernel(text);
    }

    /// 某一行所属的后台任务卡 `call_id`（只有 monitor 卡才算）。
    pub(super) fn monitor_call_id_at(&self, area: Rect, relative: usize) -> Option<String> {
        match conversation::hit_test(&self.state, area, self.state.scroll_from_bottom, relative) {
            Some(LineHit::ToolCard { call_id }) | Some(LineHit::ToolStop { call_id }) => self
                .state
                .monitor_task_id(&call_id)
                .is_some()
                .then_some(call_id),
            _ => None,
        }
    }

    /// 某一行所属的可停止工具卡 `call_id`（正在执行、可点 `[ 停止 ]` 的调用）。
    pub(super) fn tool_stop_call_id_at(&self, area: Rect, relative: usize) -> Option<String> {
        match conversation::hit_test(&self.state, area, self.state.scroll_from_bottom, relative) {
            Some(LineHit::ToolCard { call_id }) if self.state.is_tool_stoppable(&call_id) => {
                Some(call_id)
            }
            _ => None,
        }
    }

    /// 点击 `[ 继续 ]`：只认当前仍处于可点状态的那条失败记录（过期行不触发）。
    pub(super) fn continue_turn_at(&mut self, index: usize) {
        if self.state.continue_button_state(index) == crate::state::ContinueTurnState::Ready {
            self.continue_interrupted_turn();
        }
    }

    /// 点击运行中工具卡的 `[ 停止 ]`：按 call_id 只打断这一条调用。
    pub(super) fn stop_tool_call(&mut self, call_id: &str) {
        if !self.state.is_tool_stoppable(call_id) {
            self.state.show_notice_line(
                "该工具调用已结束或当前不可停止。",
                Instant::now(),
            );
            return;
        }
        let stopped = self.interrupt_tool_by_id(call_id);
        let message = if stopped {
            format!("已请求停止工具调用 {call_id}。")
        } else {
            format!("工具调用 {call_id} 当前无法停止（可能已结束）。")
        };
        self.state.show_notice_line(message, Instant::now());
    }

    /// F8：停止最早开始的正在执行工具（接线层实现 `interrupt_tool`）。
    ///
    /// 审批/提问面板开着时不抢键，避免误触；没有可停止工具时只给一行提示。
    pub(super) fn interrupt_running_tool(&mut self) {
        if self.kernel_lost || self.settings.is_some() {
            return;
        }
        if self.state.waiting().is_some()
            || self.state.net_approval.is_some()
            || self.state.escape_approval.is_some()
        {
            return;
        }
        if !self.state.has_stoppable_tools() {
            self.state
                .show_notice_line("当前没有正在执行且可停止的工具。", Instant::now());
            return;
        }
        let stopped = self.interrupt_tool();
        let message = if stopped {
            "已请求停止最早开始的工具调用。".to_string()
        } else {
            "当前没有可停止的工具调用（可能已结束）。".to_string()
        };
        self.state.show_notice_line(message, Instant::now());
    }

    /// 某一行所属的子代理调用卡 `call_id`（只有派发过批次的卡才算）。
    pub(super) fn subagent_view_call_id_at(&self, area: Rect, relative: usize) -> Option<String> {
        match conversation::hit_test(&self.state, area, self.state.scroll_from_bottom, relative) {
            Some(LineHit::ToolCard { call_id })
                if self.state.subagent_view_batch(&call_id).is_some() =>
            {
                Some(call_id)
            }
            _ => None,
        }
    }

    /// 「立即结束」：打断该后台任务上正在跑的长轮询，让这一轮 poll 立刻带着当前结果返回。
    ///
    /// 只提前收口等待，不停任务、不动进程——`monitor` 任务的生死由模型侧的
    /// `action=stop` 决定，界面按钮不该替它做决定。
    pub(super) fn stop_monitor_poll(&mut self, call_id: &str) {
        let Some(monitor_id) = self.state.monitor_task_id(call_id) else {
            return;
        };
        let interrupted = self.registry.monitors().interrupt_wait(&monitor_id);
        let message = if interrupted {
            format!("已结束 {monitor_id} 的等待，本轮轮询立即返回。")
        } else {
            format!("{monitor_id} 当前没有正在等待的轮询，无事可做。")
        };
        self.state.show_notice_line(message, Instant::now());
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => {
                // 有选区时 Ctrl+C 复制（终端惯例）；**输入框里的选区优先**——选中了文字
                // 再按 Ctrl+C 却把整个输入框清空，等于一手毁掉草稿；两处都没有才保持原行为。
                if self.state.composer.selected_text().is_some() {
                    self.finish_composer_selection();
                } else if self.state.selection().is_some() {
                    self.finish_selection();
                } else {
                    self.state.composer.clear();
                }
                return;
            }
            KeyCode::Char('q') if ctrl => {
                self.start_shutdown();
                return;
            }
            _ => {}
        }

        if self.kernel_lost {
            // 内核已退出：只剩「看现场」与「退出」两件事。Enter / Esc 与 Ctrl+Q 同义，
            // 上下翻页照旧滚动（好读清报错），其余按键吞掉——输入框不再接受文本，
            // 免得用户以为消息还能发出去、或误按 Enter 以为是在提交。
            match key.code {
                KeyCode::Enter | KeyCode::Esc => {
                    self.start_shutdown();
                    return;
                }
                KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {}
                _ => return,
            }
        }

        // 与渲染顺序一致：先网络审批，再跳出沙盒授权，最后才轮到工具审批面板。
        if self.handle_net_approval_key(key) {
            return;
        }

        if self.handle_escape_approval_key(key) {
            return;
        }

        if self.handle_waiting_key(key, ctrl) {
            return;
        }

        // `/model` 模型菜单开着时优先吃上下键 / Enter / Esc。
        if self.handle_model_menu_key(key) {
            return;
        }

        // `/sessions` 菜单开着时优先吃上下键 / Enter / Esc。
        if self.handle_sessions_menu_key(key) {
            return;
        }

        // 命令菜单开着时先吃选择键（对映 `_handle_composer_command_key`）：
        // 上下键在候选间移动，Enter/Tab 只补全；输入已是完整命令时 Enter 放行提交。
        if self.handle_command_menu_key(key) {
            return;
        }

        if self.handle_undo_key(key, ctrl) {
            return;
        }

        match key.code {
            // 生成期间按 Enter 排队（FIFO），空闲时直接提交：与 Python
            // `_submit_composer_text` 的分叉一致。
            KeyCode::Enter => self.submit_or_queue(),
            // 前台取消后的快捷恢复：仅最近一次有效前台取消、且当前没有活动回合时生效。
            KeyCode::F(6) => self.continue_interrupted_turn(),
            // F8：停止最早开始的正在执行工具（审批/提问面板会先吃掉按键）。
            KeyCode::F(8) => self.interrupt_running_tool(),
            KeyCode::Char('j') if ctrl => self.state.composer.newline(),
            KeyCode::Char('l') if ctrl => {
                self.state.clear_conversation();
            }
            KeyCode::Esc => {
                // 先清选区（有选区时 Esc 不该顺手取消回合）。
                if self.state.selection().is_some() {
                    self.state.clear_selection();
                } else if self.state.turn.is_running() {
                    self.cancel_turn();
                } else {
                    self.state.composer.clear();
                    self.state.scroll_to_bottom();
                }
            }
            KeyCode::Char(character) if !ctrl => self.state.composer.insert(&character.to_string()),
            KeyCode::Backspace => self.state.composer.backspace(),
            KeyCode::Delete => self.state.composer.delete(),
            KeyCode::Left => self.state.composer.move_left(),
            KeyCode::Right => self.state.composer.move_right(),
            KeyCode::Home => self.state.composer.move_home(),
            KeyCode::End => self.state.composer.move_end(),
            // 上下键最后才轮到输入框的历史回看：待决面板、`/sessions` 菜单与命令候选
            // 都已在上方吃掉它们，这里只服务「输入框」——没有历史（或下键时未在浏览）
            // 就退回原来的会话滚动（对映 Python `Composer.on_key` 的 `navigate_history`
            // 失败回退分支）。
            KeyCode::Up if !self.state.composer.navigate_history(-1) => {
                self.state.scroll_by(-SCROLL_STEP)
            }
            KeyCode::Down if !self.state.composer.navigate_history(1) => {
                self.state.scroll_by(SCROLL_STEP)
            }
            KeyCode::PageUp => self.state.scroll_by(-PAGE_STEP),
            KeyCode::PageDown => self.state.scroll_by(PAGE_STEP),
            _ => {}
        }
    }

    fn handle_model_menu_key(&mut self, key: KeyEvent) -> bool {
        if !self.state.model_menu.is_open() {
            return false;
        }
        match key.code {
            KeyCode::Up => {
                self.state.model_menu.move_selection(-1);
                true
            }
            KeyCode::Down => {
                self.state.model_menu.move_selection(1);
                true
            }
            KeyCode::Enter => {
                let selection = self
                    .state
                    .model_menu
                    .selected()
                    .map(|item| item.selection.clone());
                self.state.model_menu.close();
                if let Some(selection) = selection {
                    self.state.composer.set_text(&format!("/model {selection}"));
                    self.submit_or_queue();
                }
                true
            }
            KeyCode::Esc => {
                self.state.model_menu.close();
                true
            }
            // 其余键收起菜单，但不等同消费：让输入继续落到输入框。
            _ => {
                self.state.model_menu.close();
                false
            }
        }
    }

    /// `/sessions` 会话菜单的选择键；返回 `true` 表示事件已被菜单消费。
    ///
    /// 上下键循环移动，Enter 把 `/resume <session_id>` 填回输入框（不直接执行，
    /// 对映 Python `_handle_sessions_menu_key`），Esc 或其余按键收起菜单。
    pub(super) fn handle_sessions_menu_key(&mut self, key: KeyEvent) -> bool {
        if !self.state.sessions_menu.is_open() {
            return false;
        }
        match key.code {
            KeyCode::Up => {
                self.state.sessions_menu.move_selection(-1);
                true
            }
            KeyCode::Down => {
                self.state.sessions_menu.move_selection(1);
                true
            }
            KeyCode::Enter => {
                if let Some(item) = self.state.sessions_menu.selected() {
                    let command = format!("/resume {}", item.session_id);
                    self.state.sessions_menu.close();
                    self.state.composer.set_text(&command);
                }
                true
            }
            KeyCode::Esc => {
                self.state.sessions_menu.close();
                true
            }
            // 其余键收起菜单，但不等同消费：让输入继续落到输入框。
            _ => {
                self.state.sessions_menu.close();
                false
            }
        }
    }

    /// 按钮命令菜单的选择键；返回 `true` 表示事件已被菜单消费。
    ///
    /// 菜单只在打开时吃键：其余按键继续交给输入框编辑。补全写入的文本会再走一次
    /// 菜单刷新（`Composer::set_text`），因此补全后的候选与光标位置总是一致的。
    pub(super) fn handle_command_menu_key(&mut self, key: KeyEvent) -> bool {
        let menu_key = match key.code {
            KeyCode::Up => MenuKey::Up,
            KeyCode::Down => MenuKey::Down,
            KeyCode::Enter => MenuKey::Enter,
            KeyCode::Tab => MenuKey::Tab,
            _ => return false,
        };
        match self.state.composer.menu_handle_key(menu_key) {
            // 输入已是完整命令：放行给提交流程（否则 `/settings` 这类命令永远打不开）。
            MenuAction::Passthrough => false,
            MenuAction::Complete { insert } => {
                self.state.composer.set_text(&insert);
                true
            }
            MenuAction::Redraw | MenuAction::Hidden => true,
        }
    }

    /// 待决的跳出沙盒授权优先吃 Y/A/N：工具线程正卡在等这一句回答，越早回答越好。
    /// 与网络审批相同，只认明确按键，其余按键放行给输入框。
    pub(super) fn handle_escape_approval_key(&mut self, key: KeyEvent) -> bool {
        if self.state.escape_approval.is_none() {
            return false;
        }
        if self.state.net_approval.is_some() || !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return true;
        }
        match key.code {
            KeyCode::Up | KeyCode::Down | KeyCode::Home => {
                self.state.escape_scroll = match key.code {
                    KeyCode::Up => self.state.escape_scroll.saturating_sub(1),
                    KeyCode::Down => self.state.escape_scroll.saturating_add(1),
                    _ => 0,
                };
                self.state.touch_conversation();
                true
            }
            // 面板既然挂着，这些键一律消费：站点未接受（过期/已撤销）也不能落进输入框。
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Char('1') => {
                self.answer_escape_approval_decision(
                    omnicrawl_host::sandbox::escape::EscapeDecision::AllowOnce,
                );
                true
            }
            KeyCode::Char('a') | KeyCode::Char('A') | KeyCode::Char('2') => {
                self.answer_escape_approval_decision(
                    omnicrawl_host::sandbox::escape::EscapeDecision::AlwaysAllow,
                );
                true
            }
            KeyCode::Char('n')
            | KeyCode::Char('N')
            | KeyCode::Char('3')
            | KeyCode::Esc => {
                self.answer_escape_approval_decision(
                    omnicrawl_host::sandbox::escape::EscapeDecision::Deny,
                );
                true
            }
            _ => false,
        }
    }

    /// 待决的网络审批优先吃 Y/N：它挡着一条正在连接的沙盒命令，越早回答越好。
    ///
    /// 只认明确的三键（`y`/`n`/`Esc`），其余按键一律放行给输入框——
    /// 网络审批不该像工具审批那样把所有输入都吞掉，用户可能正在打字。
    pub(super) fn handle_net_approval_key(&mut self, key: KeyEvent) -> bool {
        if self.state.net_approval.is_none() {
            return false;
        }
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => self.answer_net_approval(true),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.answer_net_approval(false)
            }
            _ => false,
        }
    }

    /// 待决面板优先吃按键；返回 `true` 表示事件已被消费。
    pub(super) fn handle_waiting_key(&mut self, key: KeyEvent, ctrl: bool) -> bool {
        let Some(batch_id) = self.state.batch_request_id() else {
            return false;
        };
        match self.state.waiting() {
            Some(Waiting::Approval(panel)) => {
                let selected = panel.selected;
                self.handle_approval_key(selected, key)
            }
            Some(Waiting::Question(panel)) => {
                let is_select = panel.is_select();
                match key.code {
                    KeyCode::Up if is_select => {
                        self.state.select_question(-1);
                        true
                    }
                    KeyCode::Down if is_select => {
                        self.state.select_question(1);
                        true
                    }
                    KeyCode::Enter if is_select => {
                        let custom = match self.state.waiting() {
                            Some(Waiting::Question(panel)) => panel.is_custom(),
                            _ => false,
                        };
                        // 选中「我有自己的想法...」就是自己作答：答案取输入框，不能用空选项提交。
                        let answer = if custom {
                            if self.state.composer.is_empty() {
                                return true;
                            }
                            self.state.composer.take()
                        } else {
                            match self.state.waiting() {
                                Some(Waiting::Question(panel)) => panel.answer(),
                                _ => String::new(),
                            }
                        };
                        if let Some(step) = self.answer_pending_question(answer) {
                            self.handle_batch_step(batch_id, step);
                        }
                        true
                    }
                    KeyCode::Enter => {
                        if !self.state.composer.is_empty() {
                            let answer = self.state.composer.take();
                            if let Some(step) = self.answer_pending_question(answer) {
                                self.handle_batch_step(batch_id, step);
                            }
                        }
                        true
                    }
                    KeyCode::Esc => {
                        if let Some(step) = self.answer_pending_question(String::new()) {
                            self.handle_batch_step(batch_id, step);
                        }
                        true
                    }
                    // 没有选项可服务（自由输入型提问）时，上下键轮到输入框的历史回看：
                    // 提问作答复用同一个输入框，回看规则与常态一致（对映 Python
                    // `Composer.on_key` 在 `option_navigation` 为假时继续走 `navigate_history`）。
                    KeyCode::Up if self.state.composer.navigate_history(-1) => true,
                    KeyCode::Down if self.state.composer.navigate_history(1) => true,
                    _ => {
                        // 自由输入型提问复用输入框，其余按键继续交给它编辑。
                        self.edit_composer(key, ctrl);
                        true
                    }
                }
            }
            None => false,
        }
    }

    pub(super) fn edit_composer(&mut self, key: KeyEvent, ctrl: bool) {
        if self.handle_undo_key(key, ctrl) {
            return;
        }
        match key.code {
            KeyCode::Char(character) if !ctrl => self.state.composer.insert(&character.to_string()),
            KeyCode::Backspace => self.state.composer.backspace(),
            KeyCode::Delete => self.state.composer.delete(),
            KeyCode::Left => self.state.composer.move_left(),
            KeyCode::Right => self.state.composer.move_right(),
            KeyCode::Home => self.state.composer.move_home(),
            KeyCode::End => self.state.composer.move_end(),
            _ => {}
        }
    }
}
