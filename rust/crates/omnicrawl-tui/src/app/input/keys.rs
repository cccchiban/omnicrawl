use super::*;
impl App {
    pub(in crate::app) fn handle_key(&mut self, key: KeyEvent) {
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
    pub(in crate::app) fn handle_sessions_menu_key(&mut self, key: KeyEvent) -> bool {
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
    pub(in crate::app) fn handle_command_menu_key(&mut self, key: KeyEvent) -> bool {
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
    pub(in crate::app) fn handle_escape_approval_key(&mut self, key: KeyEvent) -> bool {
        if self.state.escape_approval.is_none() {
            return false;
        }
        if self.state.net_approval.is_some()
            || !key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
        {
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
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('3') | KeyCode::Esc => {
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
    pub(in crate::app) fn handle_net_approval_key(&mut self, key: KeyEvent) -> bool {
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
    pub(in crate::app) fn handle_waiting_key(&mut self, key: KeyEvent, ctrl: bool) -> bool {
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

    pub(in crate::app) fn edit_composer(&mut self, key: KeyEvent, ctrl: bool) {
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
