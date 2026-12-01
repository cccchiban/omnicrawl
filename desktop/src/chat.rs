//! 对话模型：事件流在这里沉淀成可渲染的块，界面只读数据，不做翻译。

use std::collections::HashMap;

use serde_json::Value;

/// 一个对话块的种类，决定渲染方式。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    User,
    Assistant,
    Notice,
    Error,
    Tool,
    /// 模型的隐藏推理：与正文分开沉淀，渲染成弱化的斜体块。
    Thinking,
}

/// 一次工具调用的卡片。
pub struct Tool {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub ok: Option<bool>,
    pub output: String,
    /// 是否展开参数与输出。
    pub expanded: bool,
    /// 还在「模型写参数」阶段：卡片先立着，`arguments` 尚未成形。
    pub pending: bool,
    /// 半截 JSON 原文，只用于展示（`arguments` 要等 `tool.started` 才有完整值）。
    pub raw_arguments: String,
}

/// 对话里的一块。
pub struct Block {
    pub id: u64,
    pub kind: Kind,
    pub text: String,
    pub tool: Option<Tool>,
}

/// 对话区状态。
///
/// 布局上不做逐像素滚动：cpui 的滚动容器没有「贴底」接口，所以这里按实测块高从底部
/// 反向取一屏（`range`），`follow` 表示跟随最新，翻上去时由 `page_end` 固定住视窗。
pub struct Chat {
    blocks: Vec<Block>,
    next_id: u64,
    /// 正在流式增长的那块助手消息。
    streaming: Option<u64>,
    /// 正在流式增长的那块思考段。
    reasoning: Option<u64>,
    /// 每块上一帧实测的高度，用来算一屏能放几块。
    heights: HashMap<u64, f32>,
    /// 跟随最新：新内容永远在视野底部。
    pub follow: bool,
    /// 不跟随时，视窗以这个下标为结束（不含）。
    pub page_end: usize,
    /// 对话区上一帧的高度。
    pub pane_h: f32,
}

/// 未测量过的块按这个高度估算，宁大勿小，免得一屏塞太多再回弹。
const DEFAULT_H: f32 = 96.0;
/// 块间距，与渲染时的 `gap` 保持一致。
pub const GAP: f32 = 12.0;
/// 正文列的内边距（上下各一），取一屏时要一起扣掉：只算块高的话，
/// 末尾那块会正好被这圈内边距顶出可视区，尾巴看不见。
pub const BODY_PAD: f32 = 20.0;

impl Chat {
    pub fn new() -> Chat {
        Chat {
            blocks: Vec::new(),
            next_id: 1,
            streaming: None,
            reasoning: None,
            heights: HashMap::new(),
            follow: true,
            page_end: 0,
            pane_h: 600.0,
        }
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// 清空（切换会话、新建会话、归档之后）。
    pub fn clear(&mut self) {
        self.blocks.clear();
        self.heights.clear();
        self.next_id = 1;
        self.streaming = None;
        self.reasoning = None;
        self.follow = true;
        self.page_end = 0;
    }

    /// 补一条完整助手消息（历史回放用，不进流式状态）。
    pub fn push_assistant(&mut self, text: &str) {
        self.push(Kind::Assistant, text);
        self.streaming = None;
        self.follow = true;
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// 记录一块的实测高度。
    pub fn measure(&mut self, id: u64, height: f32) {
        if height > 0.0 {
            self.heights.insert(id, height);
        }
    }

    fn push(&mut self, kind: Kind, text: impl Into<String>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.blocks.push(Block {
            id,
            kind,
            text: text.into(),
            tool: None,
        });
        id
    }

    pub fn push_user(&mut self, text: &str) {
        self.push(Kind::User, text);
        self.follow = true;
    }

    pub fn push_error(&mut self, text: &str) {
        self.push(Kind::Error, text);
        self.follow = true;
    }

    pub fn push_notice(&mut self, text: &str) {
        self.push(Kind::Notice, text);
        self.follow = true;
    }

    /// 新回合开始：上一段流式消息到此结束。
    pub fn begin_run(&mut self) {
        self.streaming = None;
        self.close_reasoning();
    }

    /// 思考段增量：逐字接到当前的思考块后面。
    ///
    /// 与正文分开存的原因有两条：一是渲染权重不同（弱化、等宽），二是收尾后整段要能
    /// 折叠成一行，不能污染助手正文。
    pub fn append_reasoning(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(id) = self.reasoning {
            if let Some(block) = self.blocks.iter_mut().find(|b| b.id == id) {
                block.text.push_str(delta);
                self.follow = true;
                return;
            }
        }
        let id = self.push(Kind::Thinking, delta);
        self.reasoning = Some(id);
        self.follow = true;
    }

    /// 收起思考段：正文或工具开始时调用（空思考块直接丢掉，免得留一行「思考」）。
    pub fn close_reasoning(&mut self) {
        if let Some(id) = self.reasoning.take() {
            if let Some(index) = self.blocks.iter().position(|b| b.id == id) {
                if self.blocks[index].text.trim().is_empty() {
                    self.blocks.remove(index);
                    self.heights.remove(&id);
                }
            }
        }
    }

    /// 助手增量：没有流式块就起一块，有就往后接。
    pub fn append_delta(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.close_reasoning();
        if let Some(id) = self.streaming {
            if let Some(block) = self.blocks.iter_mut().find(|b| b.id == id) {
                block.text.push_str(delta);
                self.follow = true;
                return;
            }
        }
        let id = self.push(Kind::Assistant, delta);
        self.streaming = Some(id);
        self.follow = true;
    }

    /// 工具开跑：卡片立起来，并结束当前助手段落（工具之后模型会另起一段）。
    ///
    /// 已经因为 `tool.call_started` 立过卡片时走「回填」分支：更新参数、摘掉 pending 标记，
    /// 不新建第二张卡。
    pub fn tool_started(&mut self, call_id: &str, name: &str, arguments: Value) {
        self.close_reasoning();
        self.streaming = None;
        if let Some(tool) = self.tool_mut(call_id) {
            tool.name = name.to_string();
            tool.arguments = arguments;
            tool.pending = false;
            self.follow = true;
            return;
        }
        let id = self.push(Kind::Tool, String::new());
        if let Some(block) = self.blocks.iter_mut().find(|b| b.id == id) {
            block.tool = Some(Tool {
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments,
                ok: None,
                output: String::new(),
                expanded: false,
                pending: false,
                raw_arguments: String::new(),
            });
        }
        self.follow = true;
    }

    /// 模型开始吐一个工具调用（参数还在流里）：先把卡片立起来。
    pub fn tool_call_started(&mut self, call_id: &str, name: &str) {
        if self.tool_mut(call_id).is_some() {
            return;
        }
        self.close_reasoning();
        self.streaming = None;
        let id = self.push(Kind::Tool, String::new());
        if let Some(block) = self.blocks.iter_mut().find(|b| b.id == id) {
            block.tool = Some(Tool {
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments: Value::Null,
                ok: None,
                output: String::new(),
                expanded: false,
                pending: true,
                raw_arguments: String::new(),
            });
        }
        self.follow = true;
    }

    /// 参数分片到达：只累加原文，展示用。
    pub fn tool_arguments(&mut self, call_id: &str, delta: &str) {
        if let Some(tool) = self.tool_mut(call_id) {
            tool.raw_arguments.push_str(delta);
            self.follow = true;
        }
    }

    /// 工具输出改写（压缩等）：按 `call_id` 覆盖最新输出。
    pub fn tool_output(&mut self, call_id: &str, ok: Option<bool>, output: &str) {
        if let Some(tool) = self.tool_mut(call_id) {
            if let Some(ok) = ok {
                tool.ok = Some(ok);
            }
            tool.output = output.to_string();
        }
    }

    /// 按 `call_id` 取最近一张同 id 的卡片。
    fn tool_mut(&mut self, call_id: &str) -> Option<&mut Tool> {
        self.blocks
            .iter_mut()
            .rev()
            .filter_map(|block| block.tool.as_mut())
            .find(|tool| tool.call_id == call_id)
    }

    /// 工具收尾：按 call_id 回填。
    pub fn tool_finished(&mut self, call_id: &str, ok: bool, output: &str) {
        if let Some(tool) = self.tool_mut(call_id) {
            tool.ok = Some(ok);
            tool.output = output.to_string();
            tool.pending = false;
        }
    }

    /// 切换某张工具卡片的展开状态。
    pub fn toggle_tool(&mut self, block_id: u64) {
        if let Some(block) = self.blocks.iter_mut().find(|b| b.id == block_id) {
            if let Some(tool) = block.tool.as_mut() {
                tool.expanded = !tool.expanded;
            }
        }
    }

    /// 回合收尾：流式块没有正文时用最终结果补齐，随后锁死流式目标。
    pub fn finish(&mut self, result: &str) {
        self.close_reasoning();
        if let Some(id) = self.streaming.take() {
            if let Some(block) = self.blocks.iter_mut().find(|b| b.id == id) {
                if block.text.is_empty() && !result.is_empty() {
                    block.text = result.to_string();
                }
            }
        } else if !result.is_empty() && self.blocks.last().map(|b| b.kind) != Some(Kind::Assistant)
        {
            self.push(Kind::Assistant, result);
        }
        self.follow = true;
    }

    /// [start, end) 这些块画出来有多高（含块间距）。没测过的按估算值算。
    pub fn used_height(&self, start: usize, end: usize) -> f32 {
        let mut used = 0.0;
        for index in start..end.min(self.blocks.len()) {
            let height = self
                .heights
                .get(&self.blocks[index].id)
                .copied()
                .unwrap_or(DEFAULT_H);
            used += height + GAP;
        }
        used
    }

    /// 一屏可见范围：跟随时从末尾反向累加块高，否则以 `page_end` 为准。
    pub fn range(&self) -> (usize, usize) {        let len = self.blocks.len();
        if len == 0 {
            return (0, 0);
        }
        let end = if self.follow {
            len
        } else {
            self.page_end.clamp(1, len)
        };
        // 预算 = 视窗 - 正文内边距 - 顶部翻页按钮那一行 - 余量。
        let budget = (self.pane_h - 8.0).max(DEFAULT_H);
        let mut used = 0.0;
        let mut start = end;
        for index in (0..end).rev() {
            let height = self
                .heights
                .get(&self.blocks[index].id)
                .copied()
                .unwrap_or(DEFAULT_H);
            // 至少留一块，否则极矮的窗口会渲染成空。
            if used + height > budget && start < end {
                break;
            }
            used += height + GAP;
            start = index;
        }
        (start, end)
    }

    /// 往前翻一页：以当前视窗顶部为新的结束位置。
    pub fn page_up(&mut self) {
        let (start, _) = self.range();
        if start > 0 {
            self.follow = false;
            self.page_end = start;
        }
    }

    /// 回到最新。
    pub fn page_down(&mut self) {
        self.follow = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deltas_grow_one_block_and_split_after_tool() {
        let mut chat = Chat::new();
        chat.append_delta("你");
        chat.append_delta("好");
        assert_eq!(chat.blocks().len(), 1);
        assert_eq!(chat.blocks()[0].text, "你好");

        chat.tool_started("call-1", "read", json!({"path": "a.md"}));
        chat.append_delta("已读");
        // 工具之后是新的一段，不再接在工具卡上。
        assert_eq!(chat.blocks().len(), 3);
        assert_eq!(chat.blocks()[2].text, "已读");
    }

    #[test]
    fn tool_completion_backfills_by_call_id() {
        let mut chat = Chat::new();
        chat.tool_started("call-1", "read", json!({}));
        chat.tool_started("call-2", "write", json!({}));
        chat.tool_finished("call-1", true, "ok");
        let tool = chat.blocks()[0].tool.as_ref().expect("工具卡");
        assert_eq!(tool.ok, Some(true));
        assert_eq!(tool.output, "ok");
        assert!(chat.blocks()[1].tool.as_ref().expect("工具卡").ok.is_none());
    }

    #[test]
    fn reasoning_has_its_own_block_and_closes_when_text_starts() {
        let mut chat = Chat::new();
        chat.append_reasoning("先数一遍");
        chat.append_reasoning("，再核对");
        assert_eq!(chat.blocks().len(), 1);
        assert_eq!(chat.blocks()[0].kind, Kind::Thinking);
        assert_eq!(chat.blocks()[0].text, "先数一遍，再核对");

        chat.append_delta("答案是 27");
        assert_eq!(chat.blocks().len(), 2);
        assert_eq!(chat.blocks()[1].kind, Kind::Assistant);
        // 思考段已收口：后面的增量只进正文。
        chat.append_delta(" 处");
        assert_eq!(chat.blocks()[1].text, "答案是 27 处");
    }

    #[test]
    fn empty_reasoning_block_is_dropped_on_close() {
        let mut chat = Chat::new();
        chat.append_reasoning("   ");
        chat.close_reasoning();
        assert!(chat.blocks().is_empty(), "空思考块不该留一行空壳");
    }

    #[test]
    fn pending_tool_card_is_reused_by_the_started_event() {
        let mut chat = Chat::new();
        chat.tool_call_started("call-9", "write_file");
        chat.tool_arguments("call-9", "{\"path\": \"a.rs\"");
        let pending = chat.blocks()[0].tool.as_ref().expect("先立卡");
        assert!(pending.pending);
        assert_eq!(pending.raw_arguments, "{\"path\": \"a.rs\"");

        chat.tool_started("call-9", "write_file", json!({"path": "a.rs"}));
        assert_eq!(chat.blocks().len(), 1, "同一 call_id 不能立第二张卡");
        let tool = chat.blocks()[0].tool.as_ref().expect("工具卡");
        assert!(!tool.pending);
        assert_eq!(tool.arguments["path"], "a.rs");
    }

    #[test]
    fn finish_fills_empty_stream_block_only() {
        let mut chat = Chat::new();
        chat.append_delta("");
        chat.begin_run();
        chat.finish("最终答案");
        assert_eq!(chat.blocks().len(), 1);
        assert_eq!(chat.blocks()[0].text, "最终答案");
    }

    #[test]
    fn used_height_sums_blocks_and_gaps() {
        let mut chat = Chat::new();
        let a = chat.push(Kind::Assistant, "一块");
        chat.measure(a, 100.0);
        chat.push(Kind::Assistant, "没测过的一块");
        let used = chat.used_height(0, 2);
        // 100 + 估算 96 + 两块间距。
        assert!((used - (196.0 + GAP * 2.0)).abs() < 0.01, "实际 {used}");
        assert_eq!(chat.used_height(0, 0), 0.0);
    }

    #[test]
    fn range_keeps_newest_visible_and_pages_back() {
        let mut chat = Chat::new();
        chat.pane_h = 220.0;
        for index in 0..10 {
            let id = chat.push(Kind::Assistant, format!("第 {index} 块"));
            chat.measure(id, 100.0);
        }
        let (start, end) = chat.range();
        assert_eq!(end, 10);
        assert!(start > 0, "一屏装不下十块");
        chat.page_up();
        assert!(!chat.follow);
        assert_eq!(chat.page_end, start);
        chat.page_down();
        assert!(chat.follow);
    }
}
