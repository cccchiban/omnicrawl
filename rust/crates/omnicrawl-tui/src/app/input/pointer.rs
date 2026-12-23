use super::*;
impl App {
    /// 鼠标事件：滚轮滚动消息区，左键拖选复制、按落点分派到排队预览或消息流。
    pub(in crate::app) fn handle_mouse(&mut self, mouse: MouseEvent) {
        // 提问面板开着时不允许点击展开/撤回：回填内容会被提问模式吞掉
        // （与 Python `_withdraw_pending_input` 的守卫同源）。
        let interactive = self.state.waiting().is_none();
        // 按住 Shift 的拖选留给终端自己做（Windows Terminal 支持），否则会与应用抢选择。
        let shift = mouse.modifiers.contains(KeyModifiers::SHIFT);
        let ripple = mouse.kind == MouseEventKind::Down(MouseButton::Left);
        if !shift
            && (mouse.kind == MouseEventKind::Moved || (ripple && interactive))
            && self.state.logo.illuminate(
                Position::new(mouse.column, mouse.row),
                ripple,
                Instant::now(),
            )
        {
            self.state.touch_conversation_view();
        }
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
    pub(in crate::app) fn paste_at_composer(&mut self, column: u16, row: u16) {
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
    pub(in crate::app) fn conversation_point(
        &self,
        column: u16,
        row: u16,
    ) -> Option<(usize, usize)> {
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
    pub(in crate::app) fn scroll_wheel(&mut self, delta: isize, column: u16, row: u16) {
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
    pub(in crate::app) fn composer_index(&self, column: u16, row: u16) -> Option<usize> {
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
    pub(in crate::app) fn extend_composer_selection(&mut self, column: u16, row: u16) {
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
    pub(in crate::app) fn undo_composer(&mut self) {
        if !self.state.composer.undo() {
            self.state
                .show_notice_line("没有可撤回的输入编辑。", Instant::now());
        }
        self.state.touch_composer();
    }

    /// 复原刚撤回的那一步。
    pub(in crate::app) fn redo_composer(&mut self) {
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
    pub(in crate::app) fn handle_undo_key(&mut self, key: KeyEvent, ctrl: bool) -> bool {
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
    pub(in crate::app) fn finish_composer_selection(&mut self) {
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
    pub(in crate::app) fn finish_selection(&mut self) {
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
    /// （「立即结束」/「[ 停止 ]」），命中则点亮为淡黄色。
    ///
    /// `[ ESC ]` 的位置由渲染路径登记（`AppState::runtime_esc_area`），所以这里不必重算显示行——
    /// 长会话下那是一次不便宜的折行。卡片按钮的列区间随显示行缓存一起算好，
    /// 命中测试只做窗口换算。
    pub(in crate::app) fn update_conversation_hover(&mut self, column: u16, row: u16) {
        self.update_welcome_badge_hover(column, row);
        self.update_hud_workspace_hover(column, row);
        self.update_stop_button_hover(column, row);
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
    pub(in crate::app) fn update_welcome_badge_hover(&mut self, column: u16, row: u16) {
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
    pub(in crate::app) fn update_hud_workspace_hover(&mut self, column: u16, row: u16) {
        let hover = self
            .state
            .hud_workspace_area()
            .is_some_and(|area| area.contains(Position::new(column, row)));
        self.state.set_hud_workspace_hover(hover);
    }

    /// 落点命中的徽标段（点击跳转用）；没命中徽标时为 `None`。
    pub(in crate::app) fn welcome_badge_link_at(
        &self,
        column: u16,
        row: u16,
    ) -> Option<crate::ui::fullscreen::rendering::welcome_logo::BadgeLink> {
        self.state.welcome_badge_link_at(column, row)
    }

    /// 悬停判定：鼠标是否落在某个「重试」按钮上。
    pub(in crate::app) fn update_retry_button_hover(&mut self, column: u16, row: u16) {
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
    pub(in crate::app) fn update_stop_button_hover(&mut self, column: u16, row: u16) {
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
    pub(in crate::app) fn update_continue_button_hover(&mut self, column: u16, row: u16) {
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
    pub(in crate::app) fn on_continue_button(
        &self,
        area: Rect,
        relative: usize,
        column: u16,
    ) -> bool {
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

    /// 屏幕列是否落在该行卡片按钮的格子里。
    pub(in crate::app) fn on_card_button(&self, area: Rect, relative: usize, column: u16) -> bool {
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
    pub(in crate::app) fn handle_settings_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self
                    .settings
                    .as_ref()
                    .is_some_and(|settings| {
                        settings.suggestion_detail_open() || settings.cli_detail_open()
                    }) =>
            {
                let Some(settings) = self.settings.as_mut() else {
                    return;
                };
                let delta = if mouse.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                };
                if settings.suggestion_detail_open() {
                    settings.scroll_suggestion_detail(delta);
                } else {
                    settings.scroll_clis_detail(delta);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if mouse.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                };
                // 一次滚轮刻度只选一项：连发的同方向事件合并成一步，反向立即生效。
                if !self.settings_wheel_step(delta) {
                    return;
                }
                let Some(settings) = self.settings.as_mut() else {
                    return;
                };
                // 滚轮作用在哪一栏由落点决定：落在左栏就滚一级项列表，落在右栏就滚当前页。
                // 焦点随之移过去，后续按键与滚轮就都落在同一栏（与点击的语义一致）。
                if settings.dropdown().is_none() {
                    match settings.hit_at(mouse.column, mouse.row) {
                        Some(crate::ui::settings::HitAction::Row(_)) => settings.back_to_list(),
                        Some(_) => settings.enter_pane(),
                        None => {}
                    }
                }
                settings.scroll(delta);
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

    /// 设置面板滚轮的合并闸门：同方向的连发事件在窗口内只放行一次。
    ///
    /// 一些终端/触控板会把一个滚轮刻度拆成一串紧邻的 `ScrollUp`/`ScrollDown`；
    /// 逐个都吃会让选中项一次跳过好几项（跳跃式选中）。反向滚立刻放行，避免回滚迟滞。
    fn settings_wheel_step(&mut self, delta: isize) -> bool {
        let now = Instant::now();
        if let Some((last_at, last_delta)) = self.settings_wheel {
            if last_delta == delta
                && now.saturating_duration_since(last_at) < SETTINGS_WHEEL_COALESCE
            {
                return false;
            }
        }
        self.settings_wheel = Some((now, delta));
        true
    }

    /// 左键点击：先在排队预览条上找命中，再到消息区找工具卡/思考段命中。
    pub(in crate::app) fn handle_click(&mut self, column: u16, row: u16) {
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
                    if let Some(call_id) = self.monitor_call_id_at(areas.conversation, relative) {
                        self.stop_monitor_poll(&call_id);
                    }
                }
                Some(conversation::CardButtonKind::ToolStop) => {
                    if let Some(call_id) = self.tool_stop_call_id_at(areas.conversation, relative) {
                        self.stop_tool_call(&call_id);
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
}
