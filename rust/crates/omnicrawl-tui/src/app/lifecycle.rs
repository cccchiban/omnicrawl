//! 生命周期与附件：装配期挂载、视口、退出与剪贴板附件。
//!
//! 进程退出、隔离会话收尾与图片粘贴都不属于回合语义，单独放这里。

use super::*;

impl App {
    /// 接管内核 stderr 通道：由 [`Self::drain_kernel_logs`] 把报错转成会话区提示。
    pub fn attach_kernel_logs(&mut self, logs: Receiver<String>) {
        self.kernel_logs = Some(logs);
    }

    /// 接管运行期诊断通道：由 [`Self::drain_diagnostics`] 把每条诊断写进会话流。
    ///
    /// 接收端由 `crate::diagnostics::install` 装在 `omnicrawl_core::diagnostics` 上，
    /// TUI 进程内所有库诊断（含宿主 crate）都从这一个口子进会话区。
    pub fn attach_diagnostics(&mut self, lines: Receiver<(Level, String)>) {
        self.diagnostic_lines = Some(lines);
    }

    /// 挂载主 Agent 隔离区会话：退出收尾时自动 apply + 清理。
    pub fn attach_isolation_session(&mut self, session: IsolationSession) {
        self.isolation = Some(session);
    }

    /// 退出收尾：按 `[agent_workspace]` 的 `apply_on_exit` / `cleanup_on_exit` 处理隔离区，
    /// 再按 auto 策略收尾 SubAgent worktree（只清理无变更的，成果绝不自动 apply）。
    ///
    /// 对映 Python `LocalToolAgent._finalize_attached_isolation`：TUI / API / 连接器
    /// 各入口共用同一收尾路径，摘要打印到 stderr。
    pub(super) fn finalize_isolation(&mut self) {
        let mut summaries: Vec<String> = Vec::new();
        if let Some(session) = self.isolation.take() {
            let config = load_agent_workspace_config(&ConfigEnvironment::from_process(), None)
                .unwrap_or_default();
            let summary = finalize_isolation_session(
                &session,
                config.apply_on_exit,
                &config.cleanup_on_exit,
                None,
                None,
            );
            if !summary.is_empty() {
                summaries.push(summary);
            }
        }
        let sub_summary = finalize_subagent_worktrees(None, "origin");
        if !sub_summary.is_empty() {
            summaries.push(sub_summary);
        }
        if !summaries.is_empty() {
            diagnostics::info(format!("[isolation] {}", summaries.join("；")));
        }
    }

    /// 记录当前终端区域（每帧由事件循环在渲染前更新）。
    pub fn set_viewport(&mut self, area: Rect) {
        self.viewport = area;
        // 小窗/最小化时转场不硬塞：取消后直接按正常最终帧绘制。
        self.state.on_viewport_changed(area);
    }

    /// 重装命令菜单候选表：注册表声明 + 当前工作区发现的 Skill。
    ///
    /// Skill 清单随工作区变化，而候选表是启动时装载一次的，切换工作区后不重装
    /// 就会留下旧工作区的 `/skill:*`。
    pub(super) fn refresh_command_menu(&mut self) {
        let skills = self.prompt.skill_metas();
        self.state
            .composer
            .set_commands(commands::command_options_with_skills(&skills));
    }

    /// 读者滚上去看历史时，正在流出的新行不该把他顶走。
    ///
    /// `scroll_from_bottom` 是「离底部的距离」，尾部一长高窗口就整体下移：不补偏移的话，
    /// 模型每吐几行，屏幕上正在读的那段历史就被往上顶一截，读者只能一路往上补滑。
    /// 这里先把显示缓存同步到最新（拿到这一轮尾部新增的行数），再把偏移一起推高，
    /// 于是同一行留在原来的屏幕位置；贴底（偏移 0）时不动，照旧跟着最新输出走。
    ///
    /// 每帧调用一次，必须排在所有会改动消息流的事情之后、绘制之前。
    pub fn settle_reading_scroll(&mut self) {
        let text = conversation::text_area(ui::layout(self.viewport, &self.state).conversation);
        // `display_line_count` 会触发缓存同步，尾部增长记在缓存里，随后取走。
        let total = conversation::display_line_count(&self.state, text.width);
        let growth = self.state.take_tail_growth();
        self.state
            .hold_reading_position(growth, total, text.height as usize);
    }

    /// 本帧是否需要重画：三个刷新块（会话 / 输入框 / 底部）自上次绘制以来是否变过，
    /// 再加上终端是否换过尺寸，以及启动转场是否推进了一帧。
    ///
    /// 全都没变时返回 `false`，事件循环就整帧跳过 `terminal.draw`——空闲时 TUI
    /// 不再以 20fps 空转（三块的内容也不会被无谓地重建）。
    /// 模态页（设置面板）自己铺满整屏，仍按老规矩每帧重画。
    pub fn needs_redraw(&mut self) -> bool {
        let current = (
            self.state.refresh_versions(),
            self.viewport,
            self.state.startup_transition_revision(),
        );
        if self.settings.is_some() {
            self.drawn = Some(current);
            return true;
        }
        if self.drawn != Some(current) {
            self.drawn = Some(current);
            return true;
        }
        false
    }

    /// 本批实际使用的工具表：隔离批次用临时表，其余用共享表。
    pub(super) fn batch(&self) -> &Arc<ToolRegistry> {
        self.batch_registry.as_ref().unwrap_or(&self.registry)
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// 退出收尾：回收后台进程、收尾隔离工作区后请内核退出。
    pub fn shutdown(&mut self) {
        // 在途的慢命令先收尾：候选子系统得 close，否则 MCP 子进程会成孤儿。
        self.settle_slow_task();
        self.registry.close_monitors();
        self.registry.close_mcp();
        self.finalize_isolation();
        // 容器 profile 必须最后销毁：后台进程与代理都还持有这个容器的 SID。
        if let Some(name) = self.registry.discard_sandbox_container() {
            diagnostics::info(format!("[sandbox] 已销毁容器 {name}"));
        }
        // 临时目录清理线程随进程退出而停：`join` 掉，避免留下悬挂工作。
        if let Some(installation) = self.agent_temp.as_mut() {
            installation.close();
        }
        // 常驻后台：`[background] resident` 开着时托盘进程**不**随工作台退出
        // （这正是该功能的全部意义）；只有用户已经关掉过它才顺手收拾残留。
        self.settle_background_on_exit();
        self.request_shutdown();
    }

    pub(super) fn start_shutdown(&mut self) {
        // 退出前丢开未提交的排队消息（对映 Python `_pending_inputs.clear()`）。
        self.state.clear_pending();
        self.request_shutdown();
        self.quit = true;
    }

    /// 请内核退出；连接已断时什么都不做。
    pub fn request_shutdown(&mut self) {
        if self.kernel.is_closed() {
            return;
        }
        self.send(Command::Shutdown);
    }

    /// 粘贴的图片有没有去处：只有原生视觉能处理**用户消息**里的图片。
    ///
    /// `[vision]` 代理只分析工具产出的带图观察（内核 `apply_observations`），从不处理
    /// `turn.submit` 里的用户图片；把代理算进「有通路」会让看不见图的模型收到 base64，
    /// 上游直接拒掉整个回合。工具图片走哪条路由仍由 [`Self::attach_vision_images`] 决定。
    pub(super) fn vision_route_available(&self) -> bool {
        self.native_vision_enabled()
    }

    /// 把剪贴板里的位图粘进输入框；返回是否真的插入了一张图片。
    ///
    /// 三个前提缺一不可：剪贴板里是位图、设置面板没开着、原生视觉开着。
    /// 没开原生视觉时不插入占位符，只在提示行说明原因（用户要求）——图片插进去也送不出去，
    /// 不如当场说清为什么没插进去。剪贴板里是文本时返回 `false`，让终端自己送来的
    /// 文本粘贴照常处理。
    pub(super) fn paste_clipboard_image(&mut self) -> bool {
        if self.settings.is_some() {
            return false;
        }
        let Some(png) = crate::clipboard::read_image_png() else {
            return false;
        };
        if !self.vision_route_available() {
            self.state
                .show_notice_line("当前未开启原生视觉，粘贴的图片不会被发送。", Instant::now());
            // 已消费这次按键：图片不能进输入框，也不能让 `v` 落进正文。
            return true;
        }
        self.state.composer.insert_clipboard_image("image/png", png);
        self.state.touch_composer();
        true
    }

    /// 把剪贴板里的文档贴进输入框；返回是否真的插入了。
    ///
    /// 只认资源管理器「复制文件」那种 `CF_HDROP`：剪贴板里是纯文本或位图时返回 `false`，
    /// 让 Ctrl+V 的图片通路与文本粘贴照常处理。与图片不同，文档**不需要**视觉通路——
    /// 它不随请求发字节，模型按路径自己读。
    pub(super) fn paste_clipboard_documents(&mut self) -> bool {
        if self.settings.is_some() {
            return false;
        }
        let paths = crate::clipboard::read_file_paths();
        let documents: Vec<String> = paths
            .into_iter()
            .filter_map(|path| {
                crate::document_path::read_pasted_document_path(&path, &self.workspace)
            })
            .collect();
        if documents.is_empty() {
            return false;
        }
        for path in documents {
            self.state.composer.insert_document(&path);
        }
        self.state.touch_composer();
        true
    }

    /// 粘贴内容整段就是一个存在的文档文件路径时，把它转成文档块；返回是否真的插入了。
    pub(super) fn paste_document_path(&mut self, text: &str) -> bool {
        if self.settings.is_some() {
            return false;
        }
        let Some(path) = crate::document_path::read_pasted_document_path(text, &self.workspace)
        else {
            return false;
        };
        self.state.composer.insert_document(&path);
        self.state.touch_composer();
        true
    }

    /// 粘贴内容整段就是一个存在的图片文件路径时，把它转成图片附件；返回是否真的插入了。
    ///
    /// 只认「整段仅路径」：夹了引号、括号说明或别的正文就不转（详见 [`crate::image_path`]），
    /// 避免粘贴代码时把路径片段误当图片。没有视觉通路时保持文本原样、不插入也不提示——
    /// 路径对模型照样可读，正是「不转换」最合理的结果。
    pub(super) fn paste_image_path(&mut self, text: &str) -> bool {
        if self.settings.is_some() {
            return false;
        }
        if !self.vision_route_available() {
            return false;
        }
        let Some(image) = crate::image_path::read_pasted_image_path(text, &self.workspace) else {
            return false;
        };
        self.state
            .composer
            .insert_image(&image.media_type, image.bytes);
        self.state.touch_composer();
        true
    }

    /// Ctrl+V 的抬起事件：图片与文档粘贴都挂在这里。
    ///
    /// Windows Terminal 把 `ctrl+v` 绑成它自己的粘贴动作，**按下被它吃掉**（只把抬起
    /// 透传过来），因此 `Ctrl+V` 的按下事件永远到不了这里——挂在按下上的图片粘贴是死代码。
    /// 抬起也照旧携带 Control，用它当触发点对 conhost 同样成立（那里按下与抬起都会到达）。
    pub(super) fn handle_ctrl_v_release(&mut self) {
        // 文本粘贴由终端自己送来（`Event::Paste` 或按键流识别），所以这里不碰文本：
        // 补一次文本粘贴会让同一条内容粘两遍。
        self.paste_attachments_from_clipboard();
    }

    /// 从剪贴板粘一次内容到插入点；返回是否真的插入了东西。
    ///
    /// 顺序固定为「文档 → 图片 → 文本」：资源管理器里复制文件时剪贴板里只有 `CF_HDROP`，
    /// 位图与文本都读不到，三者不会互相抢；而一段文本若整段就是文档/图片路径，
    /// 也归前两步处理，最终仍以块的形式落在输入框里。
    ///
    /// 用在右键快速粘贴上：那里终端不会自己送 `Event::Paste`，文本也得由这里补。
    pub(super) fn paste_from_clipboard(&mut self) -> bool {
        if self.paste_clipboard_documents() {
            return true;
        }
        if self.paste_clipboard_image() {
            return true;
        }
        let Some(text) = crate::clipboard::read_text() else {
            return false;
        };
        if text.is_empty() {
            return false;
        }
        if self.paste_document_path(&text) || self.paste_image_path(&text) {
            return true;
        }
        self.state.composer.insert_paste(&text);
        true
    }

    /// `Ctrl+V` 的附件通路：文档与位图。文本交给终端自己的粘贴，不在这里补。
    fn paste_attachments_from_clipboard(&mut self) {
        if self.paste_clipboard_documents() {
            return;
        }
        self.paste_clipboard_image();
    }
}
