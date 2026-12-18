//! 由 `state.rs` 按职责拆出，语义未变。

use super::*;

impl AppState {
    pub fn waiting(&self) -> Option<&Waiting> {
        self.batch.as_ref().and_then(|batch| batch.waiting())
    }

    /// 开始一个回合：用户消息落进消息流，输入框清空，滚动回到底部。
    pub fn begin_turn(
        &mut self,
        turn_id: String,
        text: String,
        images: Vec<TurnImageAttachment>,
        documents: Vec<String>,
    ) {
        self.push_user_message(text, images, documents);
        self.start_turn(turn_id);
    }

    /// 重试上一回合：那条用户消息已经在消息流里，这里只把状态切回运行态。
    ///
    /// 再推一条用户记录就等于把同一句话显示两遍——重试是接着失败那次跑，
    /// 不是一次新的提问。
    pub fn begin_retry_turn(&mut self, turn_id: String) {
        self.start_turn(turn_id);
    }

    /// 从中断处续跑：内核按转录重入循环，没有新的用户消息，界面只把状态切回运行态。
    ///
    /// 与重试同理，不能推用户记录——续跑既不是新提问，也不发送任何合成提示词。
    pub fn begin_resumed_turn(&mut self, turn_id: String) {
        self.start_turn(turn_id);
    }

    /// 后台任务完成后的自动回合：不推用户消息，只把状态切回运行态。
    ///
    /// 模型看到的是内核里的隐藏触发消息；界面只等它调用 `notify_user`。
    pub fn begin_background_turn(&mut self, turn_id: String) {
        // 顺序要紧：`start_turn` 会把标记清成「普通回合」，后台标记必须在它之后立起来。
        self.start_turn(turn_id);
        self.background_turn = true;
        self.turn_background = true;
        self.status = Some("后台任务完成，主代理处理中…".to_string());
    }

    /// 把 `notify_user` 的消息落成一条助手消息：这是后台回合唯一允许出现在前台的正文。
    pub fn push_user_notification(&mut self, message: String) {
        let message = message.trim();
        if message.is_empty() {
            return;
        }
        self.records.push(Record::Assistant(message.to_string()));
        self.touch_appended();
    }

    fn start_turn(&mut self, turn_id: String) {
        // 每个新回合都从「普通回合」起算：后台标记只能由 `begin_background_turn` 立，
        // 任何异常收尾（取消、内核丢失、失败）都不能把它带进下一次提问。
        self.background_turn = false;
        self.turn_background = false;
        // 新回合一旦开始，上一轮前台取消留下的「继续」入口立即作废。
        self.clear_interrupt_continuation();
        self.turn = TurnState::Running { turn_id };
        let now = Instant::now();
        self.turn_started = Some(now);
        // 请求即将发出：从这一刻到第一个增量是首字响应时间，必须算进输出时长，
        // 否则首字等得越久，速率反而显得越高。
        self.telemetry.rate.begin_request(now);
        self.status = None;
        self.paused = false;
        self.scroll_from_bottom = 0;
        // 状态行（方框上边框）与排队预览都跟着回合状态变。
        self.touch_composer();
    }

    /// 把一条用户消息推进记录流，并给它挂上图片预览与随行文档。
    ///
    /// 图片在这里就交给后台解码（与工具附件同一入口）：记录按**最终行数**占出图片区，
    /// 解码期间先显示一行提示，不会出现「先排一次短的再被图片撑开」的跳变。
    pub fn push_user_message(
        &mut self,
        text: String,
        images: Vec<TurnImageAttachment>,
        documents: Vec<String>,
    ) {
        let image_key = if images.is_empty() {
            String::new()
        } else {
            self.next_user_image_key()
        };
        if !image_key.is_empty() {
            // 附件只在解码期间需要：这里用所有权转移构造，避免在构造阶段再克隆；
            // `register` 把 Base64 交给后台线程后，这份附件随即释放。
            let attachments: Vec<ToolImageAttachment> = images
                .into_iter()
                .map(|image| ToolImageAttachment {
                    media_type: image.media_type,
                    data_base64: image.data_base64,
                    filename: String::new(),
                    detail: image.detail,
                })
                .collect();
            self.image_previews
                .borrow_mut()
                .register(&image_key, &attachments);
        }
        // 记录只留锚点：原图 Base64 已在 `register` 之后释放，避免随历史常驻。
        self.records.push(Record::User(UserRecord {
            text,
            image_key,
            documents,
        }));
        self.touch_appended();
    }

    /// 用户消息图片块的锚点：进程内自增，不与工具调用的 `call_id` 撞车。
    pub(super) fn next_user_image_key(&mut self) -> String {
        self.user_image_sequence += 1;
        format!("user-image-{}", self.user_image_sequence)
    }

    /// 提交输入框内容；空输入返回 `None`。
    ///
    /// 文本与图片、文档一起取走：图片占位符留在文本里（`[ #1 Image ]`），附件单独返回；
    /// 文档占位符已在文本里展开成文件名，路径随 `documents` 返回。三者必须同时清空，
    /// 否则会漏发或残留。
    pub fn submit(&mut self) -> Option<PendingSubmission> {
        if self.composer.is_empty() {
            return None;
        }
        // 顺序不能换：`take()` 展开文档占位符时要查文档表（占位符 → 文件名），
        // 先把表取走就只能拿到原样的 `[ #1 .pdf ]`。
        let text = self.composer.take();
        let images = self.composer.take_images();
        let documents = self.composer.take_documents();
        self.touch_composer();
        Some(PendingSubmission {
            text,
            images,
            documents,
        })
    }

    /// 生成期间按 Enter：把输入排进 FIFO 队列（对映 Python `_pending_inputs.append`）。
    ///
    /// 图片与文档跟着一起排队：生成期间粘贴的附件若只留在输入框状态里，回合结束时那条
    /// 消息会悄悄丢掉它们。
    pub fn queue_pending(
        &mut self,
        text: String,
        images: Vec<PendingImage>,
        documents: Vec<PendingDocument>,
    ) {
        self.pending_inputs.push_back(PendingSubmission {
            text,
            images,
            documents,
        });
        self.sync_queue_expanded();
        self.touch_composer();
    }

    /// 撤回第 `index` 条排队消息并回填输入框；返回是否真的撤回。
    ///
    /// 守卫与 Python `_withdraw_pending_input` 一致：只在回合进行中、索引有效、
    /// 且当前没有待回答的提问（question / 确认）时执行——否则回填的内容会被
    /// 提问模式吞掉。撤回只回填、不自动发送，用户改完再按 Enter。
    pub fn withdraw_pending(&mut self, index: usize) -> bool {
        if !self.turn.is_running() || index >= self.pending_inputs.len() {
            return false;
        }
        if self.waiting().is_some() {
            return false;
        }
        let Some(submission) = self.pending_inputs.remove(index) else {
            return false;
        };
        self.composer.set_text(&submission.text);
        self.composer.restore_images(submission.images);
        self.composer.restore_documents(submission.documents);
        self.sync_queue_expanded();
        self.touch_composer();
        true
    }

    /// 展开/收起排队预览中被折叠的条目；不超过可见上限时不动作。
    pub fn toggle_queue_expanded(&mut self) {
        if !queue::can_toggle_queue_expanded(self.pending_inputs.len(), QUEUE_PREVIEW_MAX_ROWS) {
            return;
        }
        self.pending_queue_expanded = !self.pending_queue_expanded;
        self.touch_composer();
    }

    /// 队列缩回可见上限内时退出展开态，避免残留无效的展开/收起行。
    pub(super) fn sync_queue_expanded(&mut self) {
        if self.pending_inputs.len() <= QUEUE_PREVIEW_MAX_ROWS {
            self.pending_queue_expanded = false;
        }
    }

    /// 当前排队条数：排空循环用它界定本轮最多能派发几条。
    pub fn pending_len(&self) -> usize {
        self.pending_inputs.len()
    }

    /// 取队首消息准备提交；回合进行中时不取（对映 Python 的排空循环守卫）。
    ///
    /// 模态页（设置面板）是否放行由调用方判断，与 Python 的
    /// `len(self.screen_stack) == 1` 守卫同义。
    pub fn take_next_pending(&mut self) -> Option<PendingSubmission> {
        if self.turn.is_running() {
            return None;
        }
        let submission = self.pending_inputs.pop_front()?;
        self.sync_queue_expanded();
        self.touch_composer();
        Some(submission)
    }

    /// 丢开全部排队消息（退出前收尾，对映 Python `_pending_inputs.clear()`）。
    pub fn clear_pending(&mut self) {
        self.pending_inputs.clear();
        self.pending_queue_expanded = false;
        self.touch_composer();
    }
}
