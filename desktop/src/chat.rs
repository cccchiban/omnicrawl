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
/// 布局上不把整段对话塞进一个滚动容器（cpui 的滚动容器没有「贴底」接口，新消息来了
/// 会停在原地），改成自己管一个像素偏移：`scroll` 是「视窗下沿离内容末尾多远」，
/// 0 就是贴着最新。渲染时只取盖住视窗的那几块（`window`），再把整列往下挪 `shift`，
/// 于是滚轮能连续滚，而块数多时也只用排一屏出头。
pub struct Chat {
    blocks: Vec<Block>,
    next_id: u64,
    /// 正在流式增长的那块助手消息。
    streaming: Option<u64>,
    /// 正在流式增长的那块思考段。
    reasoning: Option<u64>,
    /// 估算校准：实测 ÷ 估算 的移动平均，正文与工具卡分开记。
    ///
    /// 估算是「滚到还没量过的块」时唯一的高度来源，估得偏几成，滚动范围就跟着偏几成，
    /// 表现是滚到一半范围忽然变短、画面一顿。量到一块就顺手把这条偏差记进来，
    /// 第二次见同类块时已经准了。
    text_scale: f32,
    tool_scale: f32,
    /// 每块上一帧实测的高度，用来算一屏能放几块。
    heights: HashMap<u64, f32>,
    /// 视窗下沿离内容末尾多远（像素）。0 表示贴底。
    pub scroll: f32,
    /// 对话区上一帧的高度。
    pub pane_h: f32,
    /// 对话区上一帧的矩形 `(x, y, w, h)`：滚轮只在指针位于其中时才动手。
    pub pane: (f32, f32, f32, f32),
    /// 上一帧各工具卡正文滚动框的矩形：滚轮落在框里就归卡片，对话区让开。
    tool_bodies: Vec<(f32, f32, f32, f32)>,
}

/// 块间距，与渲染时的 `gap` 保持一致。
pub const GAP: f32 = 12.0;
/// 正文列的内边距（上下各一），取一屏时要一起扣掉：只算块高的话，
/// 末尾那块会正好被这圈内边距顶出可视区，尾巴看不见。
pub const BODY_PAD: f32 = 20.0;

/// 估算用：正文一行能排下多少「汉字宽」。助手消息与工具卡现在收在 760px 的气泡宽度内
/// （见 `toolcard::BUBBLE_MAX_W`），扣掉正文列与卡片的内边距，落到实处差不多是五十二字。
const TEXT_COLS: f32 = 52.0;
/// 正文行高。
const BODY_LINE_H: f32 = 22.0;

/// 按「一行折成多少汉字宽」估行数：中文一个字算一，西文按半字。
fn wrap_lines(text: &str, cols: f32) -> usize {
    let mut lines = 0usize;
    for paragraph in text.split('\n') {
        let mut width = 0.0f32;
        let mut any = false;
        for ch in paragraph.chars() {
            let unit = if is_wide(ch) { 1.0 } else { 0.55 };
            if any && width + unit > cols {
                lines += 1;
                width = 0.0;
            }
            width += unit;
            any = true;
        }
        lines += 1;
    }
    lines.max(1)
}

/// 全角字（CJK、假名、全角标点）按一个字宽算。
fn is_wide(ch: char) -> bool {
    matches!(ch as u32,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6)
}

/// 工具卡估高：状态行 + （展开时的）五行正文框。
///
/// 这里不调 `diff::for_tool`：它是渲染阶段才算的东西，估算每帧都要跑。展开后正文是
/// 定高滚动框，所以不需要按参数 / 输出的行数摊——估高与实际高度基本重合。
fn estimate_tool(block: &Block) -> f32 {
    let Some(tool) = block.tool.as_ref() else {
        return 96.0;
    };
    // 卡片内边距 + 状态行 + 「收起 / 详情」按钮一行。
    let mut height = 56.0;
    if tool.pending {
        // 只多一行「正在写的参数」原文。
        return height + 46.0;
    }
    if tool.expanded {
        // 六是卡片里的 `gap`，正文框自己带内边距。
        height += crate::toolcard::TOOL_BODY_H + 6.0;
    }
    height
}

impl Chat {
    pub fn new() -> Chat {
        Chat {
            blocks: Vec::new(),
            next_id: 1,
            streaming: None,
            reasoning: None,
            heights: HashMap::new(),
            text_scale: 1.0,
            tool_scale: 1.0,
            scroll: 0.0,
            pane_h: 600.0,
            pane: (0.0, 0.0, 0.0, 0.0),
            tool_bodies: Vec::new(),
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
        self.scroll = 0.0;
        self.tool_bodies.clear();
    }

    /// 补一条完整助手消息（历史回放用，不进流式状态）。
    pub fn push_assistant(&mut self, text: &str) {
        self.push(Kind::Assistant, text);
        self.streaming = None;
    }

    /// 补一段完整思考（历史回放用，不进流式状态）。
    ///
    /// 与 `append_reasoning` 的区别：这里收的是一整段落盘过的思考，不挂成「正在增长的
    /// 那一块」——否则切回会话后新回合的推理增量会接进旧块里。
    pub fn push_thinking(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.reasoning = None;
        self.push(Kind::Thinking, text);
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// 记录一块的实测高度。
    pub fn measure(&mut self, id: u64, height: f32) {
        if height > 0.0 {
            let previous = self.heights.insert(id, height);
            // 同一块的高度在滚动中出现大跳变，说明量到的是被裁剪后的矩形——内容底
            // 会随时间越算越短，「滚不到最早」就是这么来的。`OMNI_DEBUG_LAYOUT` 下留痕。
            if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
                match previous {
                    Some(old) if (old - height).abs() > 1.0 => {
                        crate::log::line(&format!("块 {id} 高度 {old:.0} → {height:.0}"));
                    }
                    None => {
                        // 首次量到：把 实测÷估算 的偏差记进校准系数，同类的下一块就准了。
                        if let Some(index) = self.blocks.iter().position(|block| block.id == id) {
                            let estimate = self.estimate(index);
                            let tool = self.blocks[index].kind == Kind::Tool;
                            if estimate > 4.0 && height > 4.0 {
                                let ratio = (height / estimate).clamp(0.1, 10.0);
                                let scale = if tool {
                                    &mut self.tool_scale
                                } else {
                                    &mut self.text_scale
                                };
                                *scale = *scale * 0.75 + ratio * 0.25;
                            }
                            if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
                                crate::log::line(&format!(
                                    "块 {id} 首次实测 {height:.0}（估算 {estimate:.0}，系数 {:.2}/{:.2}）",
                                    self.text_scale, self.tool_scale
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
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
        // 发新消息一定回到最底部：界面上没有「回到最新」按钮了，用户翻上去之后
        // 至少得能看见自己刚发出去的那条。
        self.to_latest();
    }

    pub fn push_error(&mut self, text: &str) {
        self.push(Kind::Error, text);
    }

    pub fn push_notice(&mut self, text: &str) {
        self.push(Kind::Notice, text);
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
                return;
            }
        }
        let id = self.push(Kind::Thinking, delta);
        self.reasoning = Some(id);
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
                return;
            }
        }
        let id = self.push(Kind::Assistant, delta);
        self.streaming = Some(id);
    }

    /// 工具开跑：卡片立起来，并结束当前助手段落（工具之后模型会另起一段）。
    ///
    /// 已经因为 `tool.call_started` 立过卡片时走「回填」分支：更新参数、摘掉 pending 标记，
    /// 不新建第二张卡。
    pub fn tool_started(&mut self, call_id: &str, name: &str, arguments: Value) {
        self.close_reasoning();
        self.streaming = None;
        if let Some(tool) = self.tool_mut(call_id) {
            // 回填：历史回放里 `tool_result` 那一半不带名字，空名不能把请求那一半写好的名字盖掉。
            if !name.trim().is_empty() {
                tool.name = name.to_string();
            }
            tool.arguments = arguments;
            tool.pending = false;
            return;
        }
        let name = if name.trim().is_empty() { "tool" } else { name };
        let id = self.push(Kind::Tool, String::new());
        if let Some(block) = self.blocks.iter_mut().find(|b| b.id == id) {
            block.tool = Some(Tool {
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments,
                ok: None,
                output: String::new(),
                // 默认展开：正文是定高五行滚动框（见 `toolcard::tool_card`），
                // 展开不再意味着「铺满整条输出」，所以不必再让用户先点一下才看得见。
                expanded: true,
                pending: false,
                raw_arguments: String::new(),
            });
        }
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
                expanded: true,
                pending: true,
                raw_arguments: String::new(),
            });
        }
    }

    /// 参数分片到达：只累加原文，展示用。
    pub fn tool_arguments(&mut self, call_id: &str, delta: &str) {
        if let Some(tool) = self.tool_mut(call_id) {
            tool.raw_arguments.push_str(delta);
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
    }

    /// [start, end) 这些块画出来有多高。没测过的按估算值算。
    ///
    /// 块间距不在外面补：渲染时每个块容器自己带 `pt(GAP)`，间距已经量进块高里了
    /// （见 `chatview::transcript`）。这里再加一次就是每块多算 12px，窗口里几块就
    /// 多算几十像素——整列被抬上去，底部留出一条与块数成正比的空白。
    pub fn used_height(&self, start: usize, end: usize) -> f32 {
        let mut used = 0.0;
        for index in start..end.min(self.blocks.len()) {
            used += self.height_of(index);
        }
        used
    }

    /// 第 index 块的高度：没量过的按内容估（估得太小会让「最多能滚多远」严重偏低，
    /// 表现就是怎么滚也到不了最早那一块）。
    fn height_of(&self, index: usize) -> f32 {
        self.heights
            .get(&self.blocks[index].id)
            .copied()
            .unwrap_or_else(|| self.estimate(index))
    }

    /// 没量过的块估多高。
    ///
    /// 只见过「固定 96」的下场：一条七百字的回复实际七八百像素，估成 96，
    /// 一百二十块的对话总高少算了两万多像素，滚到一半就顶住不动了。
    /// 现在按内容摊行：正文行高 22；工具卡按状态行 + 五行正文框算（展开也是定高）。
    fn estimate(&self, index: usize) -> f32 {
        let block = &self.blocks[index];
        if block.kind == Kind::Tool {
            return estimate_tool(block);
        }
        let lines = wrap_lines(&block.text, TEXT_COLS);
        // 标题、列表、代码块的内边距都比纯文本高，留一点余量（宁大勿小，免得一屏塞太多再回弹）。
        (26.0 + lines as f32 * BODY_LINE_H) * 1.1 * self.text_scale
    }

    /// 整段对话排出来有多高（含上下内边距）。
    pub fn content_height(&self) -> f32 {
        BODY_PAD * 2.0 + self.used_height(0, self.blocks.len())
    }

    /// 最多能往前滚多少：内容比视窗高多少就是多少。
    pub fn max_scroll(&self) -> f32 {
        (self.content_height() - self.pane_h).max(0.0)
    }

    /// 滚轮：`dy` 为正表示内容往下走，也就是往前看更早的。
    pub fn scroll_by(&mut self, dy: f32) {
        self.scroll = (self.scroll + dy).clamp(0.0, self.max_scroll());
    }

    /// 回到最新。
    pub fn to_latest(&mut self) {
        self.scroll = 0.0;
    }

    /// 把偏移夹回可滚范围。
    ///
    /// 内容会变短：估高被实测校准、工具卡收起、会话压缩之后总高都可能缩水。
    /// `scroll` 停在旧值上时滚不动了，但内容其实已经到头。
    pub fn settle(&mut self) {
        self.scroll = self.scroll.clamp(0.0, self.max_scroll());
    }

    /// 记下这一帧工具卡正文区的矩形（下一帧判断滚轮归属用）。
    pub fn set_tool_bodies(&mut self, bodies: Vec<(f32, f32, f32, f32)>) {
        self.tool_bodies = bodies;
    }

    /// 指针是否落在某张工具卡的正文滚动框里。
    ///
    /// 落在里面时滚轮归卡片自己：cpui 已经把这一格滚轮给了内层滚动容器，
    /// 对话区再跟着滚一次就成了「滚一下、两处一起动」。
    pub fn over_tool_body(&self, x: f32, y: f32) -> bool {
        self.tool_bodies
            .iter()
            .any(|&(bx, by, bw, bh)| x >= bx && x <= bx + bw && y >= by && y <= by + bh)
    }

    /// 这一帧要画哪几块、整列往下挪多少像素。
    ///
    /// 块按「离内容底部的距离」排队：视窗底边落在 `scroll` 处，所以整块都在它下面的
    /// 不画（`end`），再往上累到盖住视窗上沿（`start`）。剩下的块整列挪 `shift`，
    /// 贴底那条边就落回 `scroll` 该在的位置——不用滚动容器，也能连续滚。
    ///
    /// `shift` 是按「这段内容自己排下来有多高」倒算的：cpui 的 `justify_end` 在内容
    /// 高过容器时是往**下**溢出，跟 CSS 相反，光靠它贴不住底，所以这里自己算偏移，
    /// 把第 `end - 1` 块的底边摆到「视窗底 + `scroll`」减掉它后面那截内容的位置。
    pub fn window(&self) -> (usize, usize, f32) {
        let len = self.blocks.len();
        if len == 0 {
            return (0, 0, 0.0);
        }
        let pane = self.pane_h.max(1.0);
        let scroll = self.scroll.clamp(0.0, self.max_scroll());
        // 每块底边离内容底部的距离，从末尾往前累一次，省得每块都重算。
        // 同样不补 `GAP`：块高里已经含了自己那条上间距，多补一次就会把窗口里、
        // 窗口下每一块都算高一截，偏移跟着整列往上飘。
        let mut offsets = vec![0.0f32; len];
        let mut running = 0.0;
        for index in (0..len).rev() {
            offsets[index] = running;
            running += self.height_of(index);
        }
        // 整块都掉到视窗下沿以下的，不画。
        let mut end = len;
        while end > 0 && offsets[end - 1] + self.height_of(end - 1) < scroll {
            end -= 1;
        }
        // 往上累到盖住视窗上沿（至少留一块，极矮的窗口才不会画成空白）。
        let top = scroll + pane;
        let mut start = end;
        while start > 0 && offsets[start - 1] <= top {
            start -= 1;
        }
        let end = end.max(start + 1).min(len);
        // 这段内容自己排下来多高：块高里已含各自的 `pt(GAP)`，直接累加，别再补间距。
        let mut used = 0.0;
        for index in start..end {
            used += self.height_of(index);
        }
        // 第 `end - 1` 块的底边该落在哪：内容底在「视窗底 + scroll」，再退掉它后面的内容与下内边距。
        let last_bottom = pane + scroll - (offsets[end - 1] + BODY_PAD);
        let shift = last_bottom - (BODY_PAD + used);
        (start, end, shift)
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
    fn used_height_sums_blocks_without_extra_gap() {
        let mut chat = Chat::new();
        let a = chat.push(Kind::Assistant, "一块");
        chat.measure(a, 100.0);
        chat.push(Kind::Assistant, "没测过的一块");
        let used = chat.used_height(0, 2);
        let guess = chat.height_of(1);
        // 没量过的按文本估：得落在一个说得过去的区间里，不能是死板的常数。
        assert!((20.0..400.0).contains(&guess), "估算值 {guess} 不合理");
        // 块高里已经含了自己的上间距，这里不再另加 `GAP`。
        assert!((used - (100.0 + guess)).abs() < 0.01, "实际 {used}");
        assert_eq!(chat.used_height(0, 0), 0.0);
    }

    #[test]
    fn longer_text_estimates_taller() {
        let mut chat = Chat::new();
        chat.push(Kind::Assistant, "一句话");
        chat.push(Kind::Assistant, "很长的一段。".repeat(60));
        let short = chat.height_of(0);
        let long = chat.height_of(1);
        assert!(long > short * 3.0, "长文本估得不够高：{long} vs {short}");
    }

    #[test]
    fn window_keeps_newest_visible_and_scrolls_back() {
        let mut chat = Chat::new();
        chat.pane_h = 220.0;
        for index in 0..10 {
            let id = chat.push(Kind::Assistant, format!("第 {index} 块"));
            chat.measure(id, 100.0);
        }
        // 这段内容自然排下来多高：每块都带自己那圈上间距（已量进块高）。
        let used = |chat: &Chat, start: usize, end: usize| {
            let sum: f32 = (start..end).map(|i| chat.height_of(i)).sum();
            sum
        };
        // 末尾那些块（end 之后）离内容底有多远。
        let tail = |chat: &Chat, end: usize| -> f32 { (end..10).map(|i| chat.height_of(i)).sum() };

        // 贴底：画到最新一块，内容底（最后一块底 + 下内边距）正好落在视窗底边。
        let (start, end, shift) = chat.window();
        assert_eq!(end, 10);
        assert!(start > 0, "一屏装不下十块");
        let bottom = shift + BODY_PAD + used(&chat, start, end) + BODY_PAD;
        assert!(
            (bottom - 220.0).abs() < 0.01,
            "贴底时内容底应在视窗底：{bottom}"
        );
        assert_eq!(chat.scroll, 0.0, "初始就贴底");

        // 往上滚 150px：最下面那块整体滚出视窗，内容底落到视窗底下方 150 处。
        chat.scroll_by(150.0);
        let (start, end, shift) = chat.window();
        assert!((chat.scroll - 150.0).abs() < 0.01, "实际 {}", chat.scroll);
        assert_eq!(end, 9, "滚上去以后最下面那块不该再画");
        let bottom = shift + BODY_PAD + used(&chat, start, end) + tail(&chat, end) + BODY_PAD;
        assert!((bottom - (220.0 + 150.0)).abs() < 0.01, "实际 {bottom}");
        assert!(start < end);

        // 滚过头要夹在内容高度以内，回到底部偏移归零。
        chat.scroll_by(10_000.0);
        assert!((chat.scroll - chat.max_scroll()).abs() < 0.01);
        chat.to_latest();
        assert_eq!(chat.scroll, 0.0);
        let (_, end, _) = chat.window();
        assert_eq!(end, 10);
    }

    /// 滚到最顶要能看见第 0 块：估得太小会让「最多能滚多远」不够，怎么滚都到不了开头。
    #[test]
    fn scrolling_all_the_way_up_reaches_the_first_block() {
        let mut chat = Chat::new();
        chat.pane_h = 220.0;
        for index in 0..40 {
            // 只有最后几块量过，前面全按文本估——真机上就是这种状态。
            let id = chat.push(Kind::Assistant, "很长的一段回复。".repeat(30));
            if index >= 36 {
                chat.measure(id, 700.0);
            }
        }
        chat.scroll_by(1_000_000.0);
        let (start, _, _) = chat.window();
        assert_eq!(start, 0, "滚到顶要能画到第一块");
    }
}
