//! 由 `state.rs` 按职责拆出，语义未变。

use super::*;

impl AppState {
        // ---- 三块刷新：版本号与缓存失效 -----------------------------------------------

        /// 当前的三块刷新版本号。
        pub fn refresh_versions(&self) -> RefreshVersions {
            self.refresh
        }

        /// 输入块置脏（键盘鼠标输入、清单/队列/面板/状态行变化）。
        pub fn touch_composer(&mut self) {
            self.refresh.bump_composer();
        }

        /// 写运行状态行（画在输入区方框的上边框上）。
        ///
        /// 状态行属于输入块，写入时必须置脏；`status` 字段直接赋值仍可用，但会漏掉重画。
        pub fn set_status(&mut self, status: Option<String>) {
            self.status = status;
            self.touch_composer();
        }

        /// 内核的「进行中」提示让位（`Status` / `RetryStatus` / `ProtocolWait` 写入的那条）。
        ///
        /// 这类提示说的是「此刻在等什么」（正在重试第 N 次、等待协议、网关降级…），回合一旦
        /// 重新往前走就不再成立，状态行该回到运行态的默认文案。不清理它会一直停在那句话上，
        /// 直到回合结束（对映 Python 每片增量都重设「正在思考 / 正在回复」）。
        ///
        /// 只在回合进行中让位：慢命令（`/review` 等）在空闲时把状态行写成「正在评审」，
        /// 不能被子代理的流式增量顶掉。
        pub(super) fn settle_transient_status(&mut self) {
            if self.turn.is_running() && self.status.is_some() {
                self.set_status(None);
            }
        }

        /// 底部块置脏（遥测刷新）。
        pub fn touch_bottom(&mut self) {
            self.refresh.bump_bottom();
        }

        /// 会话块整块失效：记录被清空/重放、展开态或思考显示变化时用。
        ///
        /// 下次渲染会从第一条记录起重建显示行（缓存的水位归零）。
        pub fn touch_conversation(&mut self) {
            self.refresh.bump_conversation();
            self.conversation_cache.get_mut().mark_all_dirty();
        }

        /// 会话区需要重画，但**显示行缓存仍然有效**（滚动、拖选高亮这类只影响「怎么画」）。
        pub fn touch_conversation_view(&mut self) {
            self.refresh.bump_conversation();
        }

        /// 只让会话最上方的欢迎块失效：徽标悬停/复位不牵动下方记录块。
        pub fn touch_welcome(&mut self) {
            self.refresh.bump_conversation();
            self.conversation_cache.get_mut().mark_welcome_dirty();
        }

        /// 清空会话视图（`Ctrl+L` 一类命令）：记录、图片预览与计划清单一起丢掉。
        ///
        /// 预览必须同步清掉：记录没了以后没有任何记录引用那些锚点，留着只占内存。
        /// 计划清单同理：它画在输入框上方、属于这一屏的会话现场，视图空了还留着上一段的步骤
        /// 就是自相矛盾（`/new` 之后仍显示旧计划即此）。
        pub fn clear_conversation(&mut self) {
            self.cancel_startup_transition();
            self.records.clear();
            self.image_previews.get_mut().clear();
            self.todos.clear();
            self.clear_interrupt_continuation();
            self.touch_conversation();
            self.touch_composer();
        }

        /// 会话区尾部追加了一条记录：显示行只需补算新记录，但界面要重画。
        pub(super) fn touch_appended(&mut self) {
            self.refresh.bump_conversation();
        }

        /// 第 `index` 条记录的内容变了：从它开始重算显示行（增量），并标记会话块要重画。
        pub(super) fn touch_record(&mut self, index: usize) {
            self.refresh.bump_conversation();
            self.conversation_cache.get_mut().mark_record_dirty(index);
        }

        // ---- 思考段平滑显现 ---------------------------------------------------------

        /// 推进一帧思考段显现；返回 `true` 表示还没铺完（事件循环据此继续按帧重画）。
        ///
        /// 步长按 `now` 与上次推进的间隔折算（见 [`ReasoningReveal::advance`]）：帧率高低
        /// 不影响铺开速度，一次卡顿也不会让思考停住再整段补上。
        pub fn tick_reasoning_reveal(&mut self, now: Instant) -> bool {
            // 记录被清空/回滚后游标可能指向已经不存在的记录：那种情况下直接退出显现态，
            // 否则「还没铺完」会永远为真，事件循环就按活动帧率空转。
            let stale = self
                .reasoning_reveal
                .borrow()
                .index
                .is_some_and(|index| index >= self.records.len());
            if stale {
                self.reasoning_reveal.get_mut().reset();
                return false;
            }
            let before = {
                let reveal = self.reasoning_reveal.borrow();
                (reveal.index, reveal.revealed)
            };
            let more = self.reasoning_reveal.get_mut().advance(now);
            let after = {
                let reveal = self.reasoning_reveal.borrow();
                (reveal.index, reveal.revealed)
            };
            // 显现量变了就是这一条记录的内容变了：必须让它重算显示行，只重画是不够的。
            if before != after {
                if let Some(index) = after.0 {
                    self.touch_record(index);
                }
            }
            more
        }

        /// 把还没铺完的思考当场补到最新（回合收口、回滚后目标长度变短时用）。
        ///
        /// 与 `settle` 的区别是**继续跟踪**：收口之后仍有增量（例如工具批次后接着生成）
        /// 时，新内容照常按显现节奏铺开，不会再被一次性甩到屏幕上。
        pub fn catch_up_reasoning_reveal(&mut self) {
            self.reasoning_reveal.get_mut().catch_up();
            let index = self.reasoning_reveal.borrow().index;
            if let Some(index) = index {
                self.touch_record(index);
            }
        }

        /// 略过逐帧显现、立刻铺完全部思考（展开/收起、回放、显示开关变化时用）。
        ///
        /// 只关掉「逐帧揭示」，**保留**当前下标：这段思考如果还在流式到达，后续增量仍会认成
        /// 同一条，按全文追加。清掉下标会让下一片被当成首片、从头重铺（展开/折叠后整段重放）。
        pub fn settle_reasoning_reveal(&mut self) {
            self.reasoning_reveal.get_mut().settle();
        }

        /// 该记录本次渲染应显示的字符数（只有正在显现的那条会被截断）。
        pub fn reasoning_visible_chars(&self, index: usize, total: usize) -> usize {
            self.reasoning_reveal.borrow().visible_chars(index, total)
        }

        /// 是否有思考段正在逐帧铺开。
        pub fn is_reasoning_revealing(&self) -> bool {
            let reveal = self.reasoning_reveal.borrow();
            reveal.tracking && reveal.index.is_some() && reveal.revealed < reveal.target
        }

        /// 每帧的活动计时：回合在跑时状态行 spinner（每 80ms 换帧）与工具卡耗时在变。
        ///
        /// 空闲时什么都不做，三块版本号不变，事件循环因此可以整帧跳过绘制。
        pub fn tick_activity(&mut self) {
            if !self.turn.is_running() {
                return;
            }
            self.touch_composer();
            self.touch_running_tools();
        }

        /// 是否存在需要按帧推进的活动（运行中的工具卡 / 回合状态行）。
        ///
        /// 事件循环用它决定等待上限：没有活动就不必按活动帧率唤醒。子代理的耗时由
        /// 独立窗口自己推进，主会话这边没有需要刷新的东西。
        pub fn has_running_activity(&self) -> bool {
            self.turn.is_running()
                || self.records.iter().any(
                    |record| matches!(record, Record::Tool(card) if card.status == ToolStatus::Running),
                )
        }

        /// 重置光标闪烁相位为可见：每次输入或移光标都重新起算。
        pub fn reset_caret_blink(&mut self) {
            self.caret_blink_epoch = Instant::now();
            self.caret_blink_visible = true;
            self.touch_composer();
        }

        /// 启动转场、输入光标和底栏取最近的下一帧。
        pub fn next_animation_frame(&self, now: Instant) -> Option<Duration> {
            let transition = self.startup_transition.next_frame_delay(now);
            let caret = self.caret_blink_due(now);
            let mut next = transition.map_or(caret, |transition| transition.min(caret));
            if self.hud_progress_active() {
                let frame = Duration::from_millis(crate::ui::hud::PROGRESS_FRAME_MS);
                let elapsed = now.saturating_duration_since(self.hud_progress_epoch);
                let phase = elapsed.as_nanos() % frame.as_nanos();
                next = next.min(Duration::from_nanos((frame.as_nanos() - phase) as u64));
            }
            Some(next)
        }

        fn hud_progress_active(&self) -> bool {
            self.telemetry.context_window.is_some_and(|limit| self.telemetry.input_tokens < limit)
        }

        pub(super) fn tick_hud_progress(&mut self, now: Instant) -> bool {
            if !self.hud_progress_active() {
                return false;
            }
            let frame = now.saturating_duration_since(self.hud_progress_epoch).as_millis() as u64
                / crate::ui::hud::PROGRESS_FRAME_MS;
            if frame == self.hud_progress_frame {
                return false;
            }
            self.hud_progress_frame = frame;
            self.touch_bottom();
            true
        }

        /// 底部单行 HUD 的数据源快照（遥测 + 模型检测状态 + 工作区 + 版本号）。
        pub(super) fn hud_source(&self) -> HudSource {
            HudSource {
                workspace: self.project.clone(),
                input_tokens: self.telemetry.input_tokens as i64,
                output_tokens: self.telemetry.output_tokens as i64,
                cached_input_tokens: self.telemetry.cached_input_tokens as i64,
                // 总量未知时传 0：对映层与 Python 一样按 max(1) 兜底，不编造分母。
                context_limit: self.telemetry.context_window.unwrap_or(0) as i64,
                tokens_per_second: self.telemetry.rate.value().unwrap_or(0.0),
                version: self.version.clone(),
                upgrade_available: self.upgrade_available,
                model_health: self.telemetry.model_health,
            }
        }

        /// 记下「registry 上有更新版本」：底栏版本号旁随即出现 ↑。
        ///
        /// 只改这一个标记并重建底栏；检测失败时调用方不调它，底栏就保持无箭头。
        pub fn set_upgrade_available(&mut self, available: bool) {
            if self.upgrade_available == available {
                return;
            }
            self.upgrade_available = available;
            self.refresh_hud();
        }

        /// 遥测文字和星点动画独立触发底栏重绘。
        pub fn refresh_hud(&mut self) {
            let text = hud_line_text(&self.hud_source());
            if self.hud_text != text {
                self.hud_text = text;
                self.touch_bottom();
            }
            self.tick_hud_progress(Instant::now());
        }

        /// 换到一份空会话时清掉遥测：上下文占用、↑/↓/†与速率都是上一个会话的度量。
        ///
        /// 新建/归档出来的会话没有上下文也没有回合，沿用旧值就是底部拦在报旧账
        /// （`/new` 之后仍显示上一会话的用量即此）。`context_window` 是模型窗口大小、
        /// 按配置口径算出来的，与哪份会话无关，因此保留下来继续当分母。
        pub fn reset_telemetry(&mut self) {
            let context_window = self.telemetry.context_window;
            self.telemetry = Telemetry {
                context_window,
                ..Telemetry::default()
            };
            self.refresh_hud();
        }

        /// 工作区名是否被鼠标悬停（悬停时那段在渲染层染成淡黄色）。
        pub fn hud_workspace_hover(&self) -> bool {
            self.hud_workspace_hover
        }

        /// 记下工作区名的悬停态：只影响渲染，文本不变，因此只标脏底部块。
        pub fn set_hud_workspace_hover(&mut self, hovered: bool) {
            if self.hud_workspace_hover == hovered {
                return;
            }
            self.hud_workspace_hover = hovered;
            self.touch_bottom();
        }

        /// 底栏工作区名（可点段）的屏幕矩形（上一帧渲染登记的，不显示底栏时为 `None`）。
        pub fn hud_workspace_area(&self) -> Option<ratatui::layout::Rect> {
            self.hud_workspace_area.get()
        }

        /// 渲染路径登记工作区名的屏幕矩形（同 [`Self::set_runtime_esc_area`]，`Cell` 写入）。
        pub fn set_hud_workspace_area(&self, area: Option<ratatui::layout::Rect>) {
            self.hud_workspace_area.set(area);
        }

        /// 追加一条系统消息；不改动回合状态。
        pub fn notice(&mut self, message: String) {
            self.records.push(Record::Notice(message));
            self.touch_appended();
        }

        /// 让第 `index` 条思考记录从当前长度起继续逐帧铺开 `appended` 个字符。
        pub(super) fn start_reasoning_reveal(&mut self, index: usize, appended: usize) {
            let reveal = self.reasoning_reveal.get_mut();
            if reveal.index != Some(index) {
                reveal.start(index, appended);
            } else {
                reveal.extend(index, appended);
            }
            self.touch_record(index);
        }

        /// 是否在消息流里显示思考段（`ui.show_thinking`）。
        ///
        /// 这是个纯界面开关，但会改变会话区的显示行（思考段整段出现/消失），
        /// 因此必须走 setter 让缓存整块失效。
        pub fn set_show_thinking(&mut self, enabled: bool) {
            if self.show_thinking == enabled {
                return;
            }
            self.show_thinking = enabled;
            // 开关变化后整块重排：思考段不再逐帧铺开，避免显示到一半的半句停在屏幕上。
            self.settle_reasoning_reveal();
            self.touch_conversation();
        }

        /// 是否默认折叠思考段（`ui.thinking_collapsed`）。
        ///
        /// 折叠只改变每段思考的初始形态（显示最新几行），点击仍可单独展开；
        /// 因此这里同样要整块失效缓存，让已在屏幕上的段一起换成新形态。
        pub fn set_thinking_collapsed(&mut self, collapsed: bool) {
            if self.thinking_collapsed == collapsed {
                return;
            }
            self.thinking_collapsed = collapsed;
            self.settle_reasoning_reveal();
            self.touch_conversation();
        }

        pub fn scroll_by(&mut self, delta: isize) {
            if delta < 0 {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(delta.unsigned_abs());
            } else {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(delta as usize);
            }
            // 滚动只换窗口、不动显示行：缓存不用重算，但画面要重画。
            self.touch_conversation_view();
        }

        /// 直接设定滚动偏移（0 = 贴底，`max_offset` = 最早）；拖动滚动条与跳顶共用。
        pub(crate) fn set_scroll_from_bottom(&mut self, offset: usize) {
            if self.scroll_from_bottom != offset {
                self.scroll_from_bottom = offset;
                self.touch_conversation_view();
            }
        }

        pub fn scroll_to_bottom(&mut self) {
            self.scroll_from_bottom = 0;
            self.touch_conversation_view();
        }

        /// 取走「上次结算以来尾部新增的显示行数」。
        pub fn take_tail_growth(&mut self) -> usize {
            self.conversation_cache.get_mut().take_tail_growth()
        }

        /// 读者滚上去看历史时，把尾部新增的行补进滚动偏移——画面上的同一行留在原处。
        ///
        /// `scroll_from_bottom` 是「离底部的距离」：尾部一长高，窗口就整体下移，正在流出的
        /// 正文会把读者正在读的历史一行行往上顶，他只能一路往上补滑。贴底（偏移为 0）时
        /// 不动，继续跟着最新输出走。
        ///
        /// `total` / `height` 与渲染同一口径（`display_line_count` 与文本区高度），
        /// 偏移上界对齐「贴到最顶」：留着超出的部分会让之后的向下滚动先空走几格。
        pub fn hold_reading_position(&mut self, growth: usize, total: usize, height: usize) {
            if growth == 0 || self.scroll_from_bottom == 0 {
                return;
            }
            let limit = total.saturating_sub(height);
            let next = self.scroll_from_bottom.saturating_add(growth).min(limit);
            if next == self.scroll_from_bottom {
                return;
            }
            self.scroll_from_bottom = next;
            self.touch_conversation_view();
        }

        /// 在输入框上方那一行显示一条瞬时提示（拖选复制等）。
        pub fn show_notice_line(&mut self, text: impl Into<String>, now: Instant) {
            self.notice_line = Some((text.into(), now));
            self.touch_composer();
        }

        /// 当前该显示的提示行文本；超过存活时间返回 `None`。
        pub fn notice_line_text(&self, now: Instant) -> Option<&str> {
            let (text, at) = self.notice_line.as_ref()?;
            if now.saturating_duration_since(*at) > NOTICE_LINE_LINGER {
                return None;
            }
            Some(text.as_str())
        }

        pub fn tick_notice_line(&mut self, now: Instant) {
            if self.notice_line.is_some() && self.notice_line_text(now).is_none() {
                self.notice_line = None;
                // 提示行淡出后输入区组高会少一行：布局要重算。
                self.touch_composer();
            }
        }

}
