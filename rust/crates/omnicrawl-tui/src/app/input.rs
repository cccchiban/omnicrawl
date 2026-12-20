//! 终端输入编排：键盘、鼠标、拖选、滚动条、命令菜单与排队输入的按键派发。
//!
//! 只做「把事件翻译成 `AppState` 与内核命令」，业务语义在各 `apply_*` 与命令层。
//! 拆成独立 `impl App` 块，避免与内核编排、设置应用混在一个文件里。

use super::*;
mod keys;
mod pointer;
mod turn_actions;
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
                Event::Key(key)
                    if key.kind == KeyEventKind::Release && !is_ctrl_v_release(*key) => {}
                Event::Key(_) | Event::Paste(_) => {
                    self.state.skip_startup_transition();
                }
                _ => {}
            }
        }
        if let Event::Mouse(mouse) = &event {
            if self.settings.is_none()
                && self
                    .scrollbar_drag
                    .handle(&mut self.state, self.viewport, mouse)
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
}
