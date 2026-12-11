//! 对话模型：事件流在这里沉淀成可渲染的块，界面只读数据，不做翻译。

use std::collections::HashMap;

use serde_json::Value;

use crate::visual::VisualCache;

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
    /// 是否展开正文（与 TUI 一样默认收起：只是标题 + 首尾几行，点开才铺全文）。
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
    /// 非工具块（目前只有思考段）的展开状态：会话流里思考默认收起，只露最新五行，
    /// 点一下才铺全文。
    ///
    /// 工具的展开状态在 `Tool::expanded` 上——那块还要管「参数 / 输出」的正文，
    /// 两种块各自翻自己的开关，互不牵连。
    pub expanded: bool,
    /// 内容版本：字、工具状态、展开态任何一样变了就换一个数。
    ///
    /// 渲染缓存（`visual`）按 `(id, rev)` 认条目：版本没变就直接拿上次解析好的结果画，
    /// 变了才重算。没有它就只能靠「比一遍全文」判断，那和重新解析一样贵。
    pub rev: u64,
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
    /// 每块上一帧的高度（实测或估算），外加算它时的正文列宽。
    ///
    /// 缓存是长会话能滚得动的关键：一列几百块时，每帧都要按块高累一遍滚动范围，
    /// 若每次都拿全文重新折行估高，滚轮每动一格就要把整段对话的正文过一遍，
    /// 越大越卡。算过一次就存下来，之后每帧只是读个数。
    sizes: HashMap<u64, Cached>,
    /// 正文列这一帧的可用宽度（已被夹到气泡上限内）：估高按它折行。
    ///
    /// 它同时是 `sizes` 的有效宽度——宽度一变，上一帧按旧宽度量到的高度就全作废
    /// （见 [`Chat::set_layout_width`]）。
    layout_w: f32,
    /// 视窗下沿离内容末尾多远（像素）。0 表示贴底。
    pub scroll: f32,
    /// 对话区上一帧的高度。
    pub pane_h: f32,
    /// 视窗是否已经按真实高度排过一帧。
    ///
    /// 第一次排到这一格时还没有视窗高度（`pane_h` 只能拿默认值），这一帧先不画正文，
    /// 等量到真实高度再画：否则会先按 600 排一屏、下一帧再挪到真实高度，窗口越矮
    /// 这一下跳得越明显。
    pub laid_out: bool,
    /// 对话区上一帧的矩形 `(x, y, w, h)`：滚轮只在指针位于其中时才动手。
    pub pane: (f32, f32, f32, f32),
    /// 整列块高之和（不含上下内边距）。
    ///
    /// `content_height` → `max_scroll` 每帧都要问好几次（取窗口前夹 `scroll`、`settle`、
    /// 滚轮）。以前每次都把整列重算一遍，块一多就是「滚轮每动一格扫一次全表」。
    /// 现在只有块高真的变了才加减这一笔。
    total: f32,
    /// 每块「画成什么样」的缓存（解析好的 Markdown、工具卡正文、思考段折行）。
    visuals: VisualCache,
    /// 上一帧画面的首块下标：量到更高的块时靠它判断「这块在视窗上面还是视窗里」。
    window_start: usize,
    /// 滚动条最后一次「该露出来」的时刻（`Ui::elapsed` 的秒数）与为它排的那次唤醒。
    ///
    /// 纯界面计时，和对话内容无关：滚一下、或者指针扫到视窗右边缘就记下时刻，静默一秒后
    /// 在后台把自己叫醒一次，把条淡出（见 `chatview::scrollbar`）。
    pub bar_seen: Option<f32>,
    pub bar_wake: Option<f32>,
    /// 测试用：`height_of` 被问过多少次（用来钉住「取窗口只走可见那几块」）。
    #[cfg(test)]
    height_calls: usize,
}

/// 块间距，与渲染时的 `gap` 保持一致。
pub const GAP: f32 = 12.0;
/// 正文列的内边距（上下各一），取一屏时要一起扣掉：只算块高的话，
/// 末尾那块会正好被这圈内边距顶出可视区，尾巴看不见。
pub const BODY_PAD: f32 = 20.0;

/// 正文列最宽：助手消息与工具卡都收在这个气泡宽度内（与 `toolcard::BUBBLE_MAX_W` 同一个数）。
const TEXT_MAX_W: f32 = crate::toolcard::BUBBLE_MAX_W;
/// 正文列再窄也不按它估：窄到几十像素时估出来的行数是假的，不如留个下限。
const TEXT_MIN_W: f32 = 160.0;
/// 提问气泡自己的宽度上限（`toolcard::draw` 里用户气泡的 `max_w`）。
const USER_MAX_W: f32 = 620.0;
/// 估算用：一个汉字在正文列里占的宽度。
///
/// 760px 的气泡扣掉两圈内边距，落到实处差不多排五十二字，760 / 52 ≈ 14.6。
/// 估高只关心「折成几行」，按同一个字宽随窗口宽度算列数就够了——窗口越窄列越少、
/// 同一段话估得越高，滚动范围才不会缩水。
const CHAR_W: f32 = 14.6;
/// 正文行高。
const BODY_LINE_H: f32 = 22.0;

/// 一块的高度缓存。
///
/// `width` 是这条高度对应的正文列宽：窗口宽度一变，[`Chat::set_layout_width`] 会按列数
/// 比例把它缩到新宽度并改写这里的 `width`，所以正常情况下 `height_of` 不会撞上过时条目
/// （真撞上就重算一次，兜底）。
/// `rev` 是算这条高度时块的内容版本：正文长大 / 工具状态翻新之后版本对不上，
/// 这条高度就作废重估——比「删掉条目」稳，整列总高不会凭空少一块。
/// `measured` 表示这个数是真量出来的，还是估的——估的值被 `measure` 第一次校正时，
/// 要把偏差记进校准系数；展开/收起时当场写进去的估高则不该再记一遍。
#[derive(Clone, Copy)]
struct Cached {
    width: f32,
    height: f32,
    rev: u64,
    measured: bool,
}

/// 一列正文按 `width` 折行能排下多少「汉字宽」。
fn text_cols(width: f32) -> f32 {
    (width / CHAR_W).max(8.0)
}

/// 这块正文按多宽折行：提问气泡有自己的宽度上限与内边距，其余按正文列宽。
fn text_width_for(kind: Kind, layout_w: f32) -> f32 {
    match kind {
        Kind::User => (layout_w.min(USER_MAX_W) - 24.0).max(80.0),
        _ => layout_w,
    }
}

/// 估高模型里「与行数无关」的那一截：上内边距与标题 / 代码块的余量。
///
/// [`Chat::set_layout_width`] 按宽度缩放块高时要把它单独拎出来——只有「行」那一截
/// 会随宽度（列数）变。
fn estimate_pad(text_scale: f32) -> f32 {
    26.0 * 1.1 * text_scale
}

/// 没量过的正文块估多高（按 `width` 折行）。
///
/// 只见过「固定 96」的下场：一条七百字的回复实际七八百像素，估成 96，
/// 一百二十块的对话总高少算了两万多像素，滚到一半就顶住不动了。
/// 现在按内容摊行：正文行高 22。
///
/// 工具卡与思考段不走这里：它们的形态在 `toolcard` 的缓存里，估高与绘制共用同一份
/// （见 [`Chat::compute_height`]），两边才不会各算各的。
fn compute_estimate(block: &Block, width: f32, text_scale: f32) -> f32 {
    let lines = wrap_lines(&block.text, text_cols(width));
    // 标题、列表、代码块的内边距都比纯文本高，留一点余量（宁大勿小，免得一屏塞太多再回弹）。
    estimate_pad(text_scale) + lines as f32 * BODY_LINE_H * 1.1 * text_scale
}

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

/// 工具步骤估高：标题行 + 当前展开状态下的正文与图片预览。
///
/// 高度直接问 `toolcard` 的缓存形态：它按展开状态算的就是要画的那一块，估算与实际对得上，
/// 展开的那一帧才不会先按收起的高度排一遍、下一帧再改。
fn estimate_tool(tool: &Tool, width: f32, card: Option<&crate::toolcard::Card>) -> f32 {
    if tool.pending {
        // 参数原文的尾巴就在标题摘要里，不再多占一行。
        return crate::toolcard::STEP_ROW_H;
    }
    match card {
        Some(card) => crate::toolcard::card_height(card, width),
        None => {
            let card = crate::toolcard::card(tool);
            crate::toolcard::card_height(&card, width)
        }
    }
}

impl Chat {
    pub fn new() -> Chat {
        Chat {
            blocks: Vec::new(),
            next_id: 1,
            streaming: None,
            reasoning: None,
            sizes: HashMap::new(),
            layout_w: TEXT_MAX_W,
            text_scale: 1.0,
            tool_scale: 1.0,
            scroll: 0.0,
            pane_h: 600.0,
            laid_out: false,
            pane: (0.0, 0.0, 0.0, 0.0),
            total: 0.0,
            visuals: VisualCache::default(),
            window_start: 0,
            bar_seen: None,
            bar_wake: None,
            #[cfg(test)]
            height_calls: 0,
        }
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// 绘制用：块表与渲染缓存同时借出（两者是不同字段，画的时候要一起拿到）。
    pub fn blocks_and_visuals(&mut self) -> (&[Block], &mut VisualCache) {
        (&self.blocks, &mut self.visuals)
    }

    /// 测试用：扔掉全部渲染缓存，下一帧按「没有缓存」重算（性能对照用）。
    #[cfg(test)]
    pub fn clear_visuals(&mut self) {
        self.visuals.clear();
    }

    /// 测试用：第 `index` 块的估高（与渲染时排整列用的是同一个数）。
    #[cfg(test)]
    pub fn estimate_for_test(&mut self, index: usize) -> f32 {
        self.estimate(index)
    }

    /// 清空（切换会话、新建会话、归档之后）。
    pub fn clear(&mut self) {
        self.blocks.clear();
        self.sizes.clear();
        self.visuals.clear();
        self.total = 0.0;
        self.window_start = 0;
        self.bar_seen = None;
        self.bar_wake = None;
        self.next_id = 1;
        self.streaming = None;
        self.reasoning = None;
        self.scroll = 0.0;
    }

    /// 接手另一份 `Chat` 的版式状态（视窗高、宽度、是否已排过）。
    ///
    /// 预览 / 切换会话时正文是新建一份填进去的：新的一份只知道默认的 600px 视窗，
    /// 不接手的话第一帧先按默认高度排、下一帧再按真实高度重排——那就是切换时看到的
    /// 「空一帧再跳一下」。高度和宽度本来就跟正文无关，接过来即可。
    pub fn adopt_layout(&mut self, other: &Chat) {
        self.pane_h = other.pane_h;
        self.pane = other.pane;
        self.laid_out = other.laid_out;
        self.layout_w = other.layout_w;
        self.text_scale = other.text_scale;
        self.tool_scale = other.tool_scale;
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

    /// 记录一块的实测高度（按 id 找块，只给测试用；绘制那边走 [`Chat::measure_at`]）。
    ///
    /// 记的是「按当前正文列宽量出来的高度」：`width` 存进同一条缓存，宽度一变
    /// （[`Chat::set_layout_width`] 会清空整张表），旧值不会被下一帧当成本宽度下的真值。
    #[cfg(test)]
    pub fn measure(&mut self, id: u64, height: f32) {
        let Some(index) = self.blocks.iter().position(|block| block.id == id) else {
            return;
        };
        self.measure_at(index, id, height);
    }

    /// 记录一块的实测高度——绘制那一侧本来就拿着下标，省掉一次全表查找。
    ///
    /// 每帧要对可见的每一块记一次，按 id 从头找到尾，块一多就是「一屏十几块 × 几千块」
    /// 的比较量，白白压在滚动的这条路上。
    pub fn measure_at(&mut self, index: usize, id: u64, height: f32) {
        if height <= 0.0 {
            return;
        }
        // 块表刚动过（折叠空思考段会删块）、下标对不上：退回按 id 找。
        if !matches!(self.blocks.get(index), Some(block) if block.id == id) {
            if self.blocks.iter().any(|block| block.id == id) {
                let Some(index) = self.blocks.iter().position(|block| block.id == id) else {
                    return;
                };
                return self.measure_at(index, id, height);
            }
            return;
        }
        let cached = self.sizes.get(&id).copied();
        let width = cached.map_or(self.layout_w, |entry| entry.width);
        let rev = self.blocks[index].rev;
        // 高度没变就别写：每帧都覆盖一遍会让「内容没变」这件事消失，整列总高跟着抖，
        // 滚动范围也跟着抖（滚轮一停就看到内容在脚下微动）。
        if let Some(entry) = cached {
            if entry.measured && entry.rev == rev && (entry.height - height).abs() < 0.01 {
                return;
            }
        }
        // 第一次量到这块（之前只有估高，或者压根没算过）：把 实测÷估算 的偏差记进
        // 校准系数，同类的下一块就准了。展开/收起时直接写进去的估高不算「首次」。
        let first = cached.is_none_or(|entry| !entry.measured);
        if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
            if first {
                let estimate = match cached {
                    Some(entry) => entry.height,
                    None => self.estimate(index),
                };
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
                crate::log::line(&format!(
                    "块 {id} 首次实测 {height:.0}（估算 {estimate:.0}，系数 {:.2}/{:.2}）",
                    self.text_scale, self.tool_scale
                ));
            } else if let Some(old) = cached {
                // 同一块的高度在滚动中出现大跳变，说明量到的是被裁剪后的矩形——内容底
                // 会随时间越算越短，「滚不到最早」就是这么来的。`OMNI_DEBUG_LAYOUT` 下留痕。
                if (old.height - height).abs() > 1.0 {
                    crate::log::line(&format!("块 {id} 高度 {:.0} → {height:.0}", old.height));
                }
            }
        }
        let previous = cached.map(|entry| entry.height);
        self.store(
            id,
            Cached {
                width,
                height,
                rev,
                measured: true,
            },
        );
        // 视窗上面那块改高度，整列会连着挪一截：把 `scroll` 抵掉同一截，正在看的内容
        // 就钉在原地。贴底时（`scroll == 0`）不动——新内容该往上顶就得往上顶。
        if let Some(previous) = previous {
            if index > self.window_start && self.scroll > 0.0 {
                let delta = height - previous;
                if delta.abs() > 0.01 {
                    let max = self.max_scroll();
                    self.scroll = (self.scroll + delta).clamp(0.0, max);
                }
            }
        }
    }

    /// 写一块的高度缓存并维护整列总高（`content_height` 每帧都要用）。
    fn store(&mut self, id: u64, entry: Cached) {
        match self.sizes.insert(id, entry) {
            Some(old) => self.total += entry.height - old.height,
            None => self.total += entry.height,
        }
    }

    /// 丢掉一块的高度缓存（正文变了：估高作废），总高同步扣掉。
    fn forget(&mut self, id: u64) {
        if let Some(old) = self.sizes.remove(&id) {
            self.total -= old.height;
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
            // 思考段默认收起，只露最新五行（见 `toolcard::thinking_row`）；工具卡的展开
            // 状态在 `Tool::expanded` 上，同样默认收起。
            expanded: false,
            rev: id,
        });
        // 新块当场估一次：整列总高必须完整（少算一块，滚动范围就少一截，滚不到最早），
        // 而按需去算的话，没露过面的块永远补不上这一笔。
        let index = self.blocks.len() - 1;
        let height = self.compute_height(index);
        let width = self.text_width(index);
        self.store(
            id,
            Cached {
                width,
                height,
                rev: id,
                measured: false,
            },
        );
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
    ///
    /// **位置不能只看到达顺序**：有的网关会把 `content` 与 `reasoning_content` 塞进同一批
    /// 增量，内核按「先正文、后思考」的顺序外发（Python 侧同序，见 `handle_payload`），
    /// 于是思考会晚于正文到。这时若照「追加到末尾」画，界面上就成了「答案在上、思考在下」。
    /// 思考永远属于它右边那块正文：正文正在流式增长时，思考插到它**前面**，已经是它前面
    /// 紧挨着的那块思考就接着写，别把一段思考拆成好几块。
    pub fn append_reasoning(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(id) = self.reasoning {
            if let Some(block) = self.blocks.iter_mut().find(|b| b.id == id) {
                block.text.push_str(delta);
                block.rev = block.rev.wrapping_add(1);
                return;
            }
        }
        // 正有一块助手正文在流式增长：思考落到它上面，而不是接着往下排。
        if let Some(index) = self.streaming_index() {
            if index > 0 && self.blocks[index - 1].kind == Kind::Thinking {
                let block = &mut self.blocks[index - 1];
                block.text.push_str(delta);
                block.rev = block.rev.wrapping_add(1);
                let id = block.id;
                self.reasoning = Some(id);
                return;
            }
            let id = self.next_id;
            self.next_id += 1;
            self.blocks.insert(
                index,
                Block {
                    id,
                    kind: Kind::Thinking,
                    text: delta.to_string(),
                    tool: None,
                    expanded: false,
                    rev: id,
                },
            );
            // 插在中间：这块在总高里也得算一笔。
            let height = self.compute_height(index);
            let width = self.text_width(index);
            self.store(
                id,
                Cached {
                    width,
                    height,
                    rev: id,
                    measured: false,
                },
            );
            self.reasoning = Some(id);
            return;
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
                    self.forget(id);
                    self.visuals.forget(id);
                    if self.window_start > index {
                        self.window_start -= 1;
                    }
                }
            }
        }
    }

    /// 正在流式增长的那块助手正文在块表里的位置（没了就当没有）。
    fn streaming_index(&self) -> Option<usize> {
        let id = self.streaming?;
        self.blocks.iter().position(|block| block.id == id)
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
                // 版本一变，旧的估高与解析结果一起作废，下一帧重算。
                block.rev = block.rev.wrapping_add(1);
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
            self.touch(call_id);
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
                // 默认收起（与 TUI 一致）：正文只露首尾几行，点开才铺全文。
                // 文件变更工具的 diff 不折叠，收起态也能把整段改动看全。
                expanded: false,
                pending: false,
                raw_arguments: String::new(),
            });
            block.rev = block.rev.wrapping_add(1);
        }
    }

    /// 模型开始吐一个工具调用（参数还在流里）：先把步骤行立起来。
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
                // 参数还在流里就已经收起：参数一到手，标题摘要跟着更新。
                expanded: false,
                pending: true,
                raw_arguments: String::new(),
            });
            block.rev = block.rev.wrapping_add(1);
        }
    }

    /// 参数分片到达：只累加原文，展示用。
    pub fn tool_arguments(&mut self, call_id: &str, delta: &str) {
        if let Some(tool) = self.tool_mut(call_id) {
            tool.raw_arguments.push_str(delta);
        }
        self.touch(call_id);
    }

    /// 工具输出改写（压缩等）：按 `call_id` 覆盖最新输出。
    pub fn tool_output(&mut self, call_id: &str, ok: Option<bool>, output: &str) {
        if let Some(tool) = self.tool_mut(call_id) {
            if let Some(ok) = ok {
                tool.ok = Some(ok);
            }
            tool.output = output.to_string();
        }
        self.touch(call_id);
    }

    /// 按 `call_id` 取最近一张同 id 的卡片。
    fn tool_mut(&mut self, call_id: &str) -> Option<&mut Tool> {
        self.blocks
            .iter_mut()
            .rev()
            .filter_map(|block| block.tool.as_mut())
            .find(|tool| tool.call_id == call_id)
    }

    /// 工具卡内容变了：把它所在块的版本号往前推一格。
    ///
    /// 渲染缓存（正文行、diff、图片路径）与估高都挂在版本上，推一格两边一起作废，
    /// 下一帧按新状态重算；旧的估高留在整列总高里，不会凭空少一块。
    fn touch(&mut self, call_id: &str) {
        if let Some(block) = self.blocks.iter_mut().rev().find(|block| {
            block
                .tool
                .as_ref()
                .is_some_and(|tool| tool.call_id == call_id)
        }) {
            block.rev = block.rev.wrapping_add(1);
        }
    }

    /// 工具收尾：按 call_id 回填。
    pub fn tool_finished(&mut self, call_id: &str, ok: bool, output: &str) {
        if let Some(tool) = self.tool_mut(call_id) {
            tool.ok = Some(ok);
            tool.output = output.to_string();
            tool.pending = false;
        }
        self.touch(call_id);
    }

    /// 切换某一块的展开状态：工具翻参数 / 输出，思考段翻整段推理。
    ///
    /// 换状态等于换高度：这块的高度当场改成新状态的估算值，下一帧量到再校正。必须
    /// 「改」而不是「删」——删掉会被 `measure` 当成首次量到，把估高偏差记进校准系数，
    /// 连累别的块。不改的话，展开的第一帧还会拿收起时的高度去算位移，内容被顶出视窗、
    /// 下一帧再弹回来，用户看到的就是整页抽一下。
    pub fn toggle_block(&mut self, block_id: u64) {
        if let Some(block) = self.blocks.iter_mut().find(|b| b.id == block_id) {
            if let Some(tool) = block.tool.as_mut() {
                tool.expanded = !tool.expanded;
            } else {
                block.expanded = !block.expanded;
            }
            block.rev = block.rev.wrapping_add(1);
        }
        let Some(index) = self.blocks.iter().position(|block| block.id == block_id) else {
            return;
        };
        let width = self.text_width(index);
        let height = self.compute_height(index);
        self.store(
            block_id,
            Cached {
                width,
                height,
                rev: self.blocks[index].rev,
                // 记成「已知」：展开这一帧的估高不该在下一帧被当成首次实测去校准系数。
                measured: true,
            },
        );
    }

    /// 回合收尾：流式块没有正文时用最终结果补齐，随后锁死流式目标。
    pub fn finish(&mut self, result: &str) {
        self.close_reasoning();
        if let Some(id) = self.streaming.take() {
            if let Some(block) = self.blocks.iter_mut().find(|b| b.id == id) {
                if block.text.is_empty() && !result.is_empty() {
                    block.text = result.to_string();
                    block.rev = block.rev.wrapping_add(1);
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
    #[cfg(test)]
    pub fn used_height(&mut self, start: usize, end: usize) -> f32 {
        let mut used = 0.0;
        for index in start..end.min(self.blocks.len()) {
            used += self.height_of(index);
        }
        used
    }

    /// 第 index 块的高度：没量过的按内容估（估得太小会让「最多能滚多远」严重偏低，
    /// 表现就是怎么滚也到不了最早那一块）。
    ///
    /// 缓存命中就是读个数：长会话每帧都要把整列累一遍，重算折行会把滚轮拖垮。
    /// 版本对不上（正文刚长过 / 工具状态刚翻过）就当没算过——不删条目是为了让整列总高
    /// 一直有这一块的分量，遇到再重估。
    fn height_of(&mut self, index: usize) -> f32 {
        #[cfg(test)]
        {
            self.height_calls += 1;
        }
        let block = &self.blocks[index];
        let id = block.id;
        let rev = block.rev;
        let width = text_width_for(block.kind, self.layout_w);
        if let Some(entry) = self.sizes.get(&id) {
            if entry.rev == rev && (entry.width - width).abs() < 0.5 {
                return entry.height;
            }
        }
        self.estimate(index)
    }

    /// 这块正文按多宽折行：提问气泡自己有宽度上限，其余按正文列宽。
    fn text_width(&self, index: usize) -> f32 {
        text_width_for(self.blocks[index].kind, self.layout_w)
    }

    /// 估一块的高度：工具卡与思考段走渲染缓存，和画出来是同一份形态。
    fn compute_height(&mut self, index: usize) -> f32 {
        let width = self.text_width(index);
        let block = &self.blocks[index];
        match block.kind {
            Kind::Tool => match block.tool.as_ref() {
                Some(tool) => {
                    let card = self.visuals.card(block.id, block.rev, tool);
                    estimate_tool(tool, width, Some(card))
                }
                None => crate::toolcard::STEP_ROW_H,
            },
            Kind::Thinking => {
                let thought = self.visuals.thought(block.id, block.rev, block, width);
                crate::toolcard::STEP_ROW_H + crate::toolcard::thought_height(thought)
            }
            _ => compute_estimate(block, width, self.text_scale),
        }
    }

    /// 按当前宽度估一块的高度，顺手存进缓存（同一帧里再问就是读缓存）。
    fn estimate(&mut self, index: usize) -> f32 {
        let width = self.text_width(index);
        let height = self.compute_height(index);
        let rev = self.blocks[index].rev;
        self.store(
            self.blocks[index].id,
            Cached {
                width,
                height,
                rev,
                measured: false,
            },
        );
        height
    }

    /// 记下这一帧正文列的可用宽度（对话区宽度减去正文列左右内边距，再夹到气泡上限）。
    ///
    /// 宽度一变，块高就得跟着换：同一段话在窄窗里折得更碎、占得更高。这里**不重算折行**，
    /// 而是按「行数 ≈ 正文宽度倒数」把已有高度成比例放大／缩小——两点考虑：
    ///
    /// - 重算要把整段对话的正文过一遍，长会话缩一下窗口就卡一下；
    /// - 重算出来的数只是估价，而已经量到的高度是实测：留着按比例缩，比丢掉换成估价
    ///   更接近真实。整列位移靠的是「视窗下面那几百块」的高度和，估价偏几成、
    ///   块一多就是几十万像素的偏差，缩窗那一帧整屏会跑到看不见的地方去。
    ///
    /// 缩放后的块高会在它重新露出来那一帧被实测校正（`measure`），所以误差不会累积。
    pub fn set_layout_width(&mut self, pane_w: f32) {
        // 布局收敛的中途会量到 0/1px，也有拿不到宽度的时候（NaN）：这些都不是真宽度，
        // 拿它们去缩放只会白折腾一遍。
        if !pane_w.is_finite() || pane_w <= 1.0 {
            return;
        }
        let width = (pane_w - BODY_PAD * 2.0).clamp(TEXT_MIN_W, TEXT_MAX_W);
        if (width - self.layout_w).abs() < 1.0 {
            return;
        }
        let previous = self.layout_w;
        let pad = estimate_pad(self.text_scale);
        self.layout_w = width;
        // 思考段是按宽度折的行，缓存那一批作废（其余几种与宽度无关）。
        self.visuals.drop_thoughts();
        let mut delta = 0.0;
        for block in &self.blocks {
            let before = text_width_for(block.kind, previous);
            let after = text_width_for(block.kind, width);
            let Some(entry) = self.sizes.get_mut(&block.id) else {
                continue;
            };
            entry.width = after;
            // 工具步骤行、思考段（只露固定几行、高度封顶）都不随宽度变。
            if matches!(block.kind, Kind::Tool | Kind::Thinking) || before <= 0.0 {
                continue;
            }
            // 已折好的行数大致按 1/宽度 走，于是「去掉内边距的那一截」整体乘同一个比例。
            let ratio = (before / after).clamp(0.2, 5.0);
            let body = (entry.height - pad).max(0.0);
            let next = pad + body * ratio;
            delta += next - entry.height;
            entry.height = next;
        }
        self.total += delta;
    }

    /// 整段对话排出来有多高（含上下内边距）。
    ///
    /// 直接读 [`Chat::total`]：这是每帧都要问好几次的数（取窗口前夹 `scroll`、`settle`、
    /// 滚轮），按块现累一遍在长会话里就是一笔固定开销。
    pub fn content_height(&mut self) -> f32 {
        BODY_PAD * 2.0 + self.total
    }

    /// 最多能往前滚多少：内容比视窗高多少就是多少。
    pub fn max_scroll(&mut self) -> f32 {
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

    /// 这一帧要画哪几块、整列往下挪多少像素。
    ///
    /// 块按「离内容底部的距离」排队：视窗底边落在 `scroll` 处，所以整块都在它下面的
    /// 不画（`end`），再往上累到盖住视窗上沿（`start`）。剩下的块整列挪 `shift`，
    /// 贴底那条边就落回 `scroll` 该在的位置——不用滚动容器，也能连续滚。
    ///
    /// `shift` 是按「这段内容自己排下来有多高」倒算的：cpui 的 `justify_end` 在内容
    /// 高过容器时是往**下**溢出，跟 CSS 相反，光靠它贴不住底，所以这里自己算偏移，
    /// 把第 `end - 1` 块的底边摆到「视窗底 + `scroll`」减掉它后面那截内容的位置。
    pub fn window(&mut self) -> (usize, usize, f32) {
        let len = self.blocks.len();
        if len == 0 {
            self.window_start = 0;
            return (0, 0, 0.0);
        }
        let pane = self.pane_h.max(1.0);
        let scroll = self.scroll.clamp(0.0, self.max_scroll());
        let top = scroll + pane;
        // 从末尾往回量，只走盖住视窗的那几块。以前是先给整列算一遍底边位置再二分，
        // 长会话里块数以千计，滚轮每动一格就把全表扫一遍——这也是上下滑动发涩的主因之一。
        //
        // 不补 `GAP`：块高里已经含了自己那条上间距，多补一次就会把窗口里、
        // 窗口下每一块都算高一截，偏移跟着整列往上飘。
        let mut running = 0.0; // 已经在手里的块（`cursor+1..`）的总高 = 第 cursor 块底边离内容底的距离
        let mut cursor = len;
        let mut end = len;
        let mut seen_end = false;
        // 第 `end - 1` 块底边离内容底的距离（`offsets[end-1]`）。
        let mut offsets_end = 0.0;
        // 窗口里这些块自己的总高。
        let mut used = 0.0;
        let mut start = len;
        while cursor > 0 {
            cursor -= 1;
            let height = self.height_of(cursor);
            if !seen_end {
                // 整块都掉到视窗下沿以下的，不画（第一块例外：极矮的窗口也得画点东西）。
                if cursor > 0 && running + height < scroll {
                    running += height;
                    continue;
                }
                end = cursor + 1;
                offsets_end = running;
                seen_end = true;
            }
            used += height;
            start = cursor;
            // 再往上一块（如果存在）的底边已经越过视窗上沿：到此为止。
            if running + height > top {
                break;
            }
            running += height;
        }
        let end = end.max(start + 1).min(len);
        // 第 `end - 1` 块的底边该落在哪：内容底在「视窗底 + scroll」，再退掉它后面的内容与下内边距。
        let last_bottom = pane + scroll - (offsets_end + BODY_PAD);
        let shift = last_bottom - (BODY_PAD + used);
        self.window_start = start;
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
    fn steps_start_collapsed_and_toggle_by_block() {
        let mut chat = Chat::new();
        chat.tool_started("call-1", "read", json!({ "path": "a.md" }));
        let tool_id = chat.blocks()[0].id;
        assert!(
            !chat.blocks()[0].tool.as_ref().expect("工具").expanded,
            "工具卡默认收起（与 TUI 一致，正文只露首尾几行）"
        );
        chat.toggle_block(tool_id);
        assert!(chat.blocks()[0].tool.as_ref().expect("工具").expanded);

        chat.push_thinking("先数一遍再核对");
        let think_id = chat.blocks()[1].id;
        assert!(!chat.blocks()[1].expanded, "思考默认收起（只露最新五行）");
        chat.toggle_block(think_id);
        assert!(chat.blocks()[1].expanded, "点一下铺开全文");
        chat.toggle_block(think_id);
        assert!(!chat.blocks()[1].expanded);
        // 两块的开关互不牵连。
        assert!(chat.blocks()[0].tool.as_ref().expect("工具").expanded);
    }

    /// 思考段收起态高度封顶在五行 + 提示行：流式推进时高度不再长，整列不会跳。
    #[test]
    fn reasoning_body_caps_at_five_rows() {
        let text = (1..=20)
            .map(|n| format!("第 {n} 行"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut block = Block {
            id: 1,
            kind: Kind::Thinking,
            text,
            tool: None,
            expanded: false,
            rev: 1,
        };
        let folded = crate::toolcard::thinking_height(&block, 760.0);
        block.expanded = true;
        let opened = crate::toolcard::thinking_height(&block, 760.0);
        assert!(opened > folded, "展开后该铺全文：{folded} → {opened}");
        // 上下内边距 4 + 正文五行（首行 16 + 折行 4 行 × 18）+ 行距 4 + 提示行 16。
        let expected = 4.0 + 16.0 + 18.0 * 4.0 + 4.0 + 16.0;
        assert!(
            (folded - expected).abs() < 0.01,
            "收起态只占五行 + 一行提示：{folded}，应为 {expected}"
        );
    }

    /// 流式追加时，思考段的高度先长到五行封顶、之后不再变——否则每来一段推理，
    /// 对话区都要重算滚动范围，整列跟着跳。
    #[test]
    fn streaming_reasoning_height_caps_at_five_rows() {
        let mut chat = Chat::new();
        chat.append_reasoning("第一行");
        let mut last = 0.0f32;
        for step in 2..=12 {
            chat.append_reasoning(&format!("\n第 {step} 行"));
            let line = chat.blocks()[0]
                .text
                .lines()
                .last()
                .unwrap_or_default()
                .to_string();
            assert_eq!(line, format!("第 {step} 行"), "增量要接进同一块");
            let height = chat.estimate_for_test(0);
            if step > 6 {
                assert!(
                    (height - last).abs() < 0.01,
                    "第 {step} 行之后高度该封顶：{last} → {height}"
                );
            }
            last = height;
        }
        assert!(last > 0.0);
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

    /// 思考晚于正文到达（网关把 content 与 reasoning_content 塞进同一批增量、内核先发
    /// 正文）：思考要落在这块正文**上面**，不能接着往下排成「答案在上、思考在下」。
    #[test]
    fn late_reasoning_lands_above_its_answer() {
        let mut chat = Chat::new();
        chat.append_delta("先看结论：");
        chat.append_delta("没有加载到 MCP。");
        chat.append_reasoning("先查工具表，再核对配置。");

        assert_eq!(chat.blocks().len(), 2);
        assert_eq!(chat.blocks()[0].kind, Kind::Thinking);
        assert_eq!(chat.blocks()[1].kind, Kind::Assistant);
        assert_eq!(chat.blocks()[0].text, "先查工具表，再核对配置。");
        assert_eq!(chat.blocks()[1].text, "先看结论：没有加载到 MCP。");

        // 后续正文继续接在同一块上，思考也跟着接在它上面那块，不新起一段。
        chat.append_delta("建议重启会话。");
        chat.append_reasoning("重启后握手会重新装配工具表。");
        assert_eq!(chat.blocks().len(), 2);
        assert_eq!(
            chat.blocks()[0].text,
            "先查工具表，再核对配置。重启后握手会重新装配工具表。"
        );
        assert_eq!(
            chat.blocks()[1].text,
            "先看结论：没有加载到 MCP。建议重启会话。"
        );
    }

    /// 工具之后的新一次模型调用：思考在工具卡下面另起一块，不能被并回上一段的思考。
    #[test]
    fn reasoning_after_a_tool_stays_below_the_card() {
        let mut chat = Chat::new();
        chat.append_reasoning("先列目录");
        chat.append_delta("我先看看工作区。");
        chat.tool_started("call-1", "glob", json!({"pattern": "**/*.json"}));
        chat.tool_finished("call-1", true, "a.json");
        chat.append_reasoning("找到了配置文件，接着读。");
        chat.append_delta("配置里没有 aoci。");

        let kinds: Vec<Kind> = chat.blocks().iter().map(|block| block.kind).collect();
        assert_eq!(
            kinds,
            [
                Kind::Thinking,
                Kind::Assistant,
                Kind::Tool,
                Kind::Thinking,
                Kind::Assistant
            ]
        );
        assert_eq!(chat.blocks()[3].text, "找到了配置文件，接着读。");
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
        let used = |chat: &mut Chat, start: usize, end: usize| {
            let sum: f32 = (start..end).map(|i| chat.height_of(i)).sum();
            sum
        };
        // 末尾那些块（end 之后）离内容底有多远。
        let tail =
            |chat: &mut Chat, end: usize| -> f32 { (end..10).map(|i| chat.height_of(i)).sum() };

        // 贴底：画到最新一块，内容底（最后一块底 + 下内边距）正好落在视窗底边。
        let (start, end, shift) = chat.window();
        assert_eq!(end, 10);
        assert!(start > 0, "一屏装不下十块");
        let bottom = shift + BODY_PAD + used(&mut chat, start, end) + BODY_PAD;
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
        let bottom =
            shift + BODY_PAD + used(&mut chat, start, end) + tail(&mut chat, end) + BODY_PAD;
        assert!((bottom - (220.0 + 150.0)).abs() < 0.01, "实际 {bottom}");
        assert!(start < end);

        // 滚过头要夹在内容高度以内，回到底部偏移归零。
        chat.scroll_by(10_000.0);
        let max = chat.max_scroll();
        assert!((chat.scroll - max).abs() < 0.01);
        chat.to_latest();
        assert_eq!(chat.scroll, 0.0);
        let (_, end, _) = chat.window();
        assert_eq!(end, 10);
    }

    /// 展开 / 收起之后，下一帧的排布必须已经是最终排布：不能先按旧高度排一帧、
    /// 等量到新高度再挪一次，那一下就是用户看到的「页面抽一下」。
    #[test]
    fn toggle_reaches_final_layout_in_one_frame() {
        let mut chat = Chat::new();
        chat.pane_h = 400.0;
        // 正文要够长才会折叠：收起露 5 行、展开铺 12 行，两者差得出来。
        let output = (1..=12)
            .map(|n| format!("第 {n} 行"))
            .collect::<Vec<_>>()
            .join("\n");
        for round in 0..6 {
            chat.tool_started(&format!("c{round}"), "bash", json!({ "command": "ls" }));
            chat.tool_output(&format!("c{round}"), None, &output);
        }
        let ids: Vec<u64> = chat.blocks().iter().map(|b| b.id).collect();
        // 工具卡默认收起：先按收起后的实测高度记一遍。
        let collapsed: Vec<f32> = (0..ids.len()).map(|i| chat.estimate_for_test(i)).collect();
        for (id, height) in ids.iter().zip(collapsed.iter()) {
            chat.measure(*id, *height);
        }
        let before = chat.content_height();

        // 展开中间那块：这一帧的总高就得涨到「展开 − 收起」——不能等下一帧量到再改，
        // 那是用户看到的「整页抽一下」。
        let target = ids[3];
        chat.toggle_block(target);
        let expanded = chat.estimate_for_test(3);
        assert!(
            expanded > collapsed[3],
            "展开后该更高：{} → {expanded}",
            collapsed[3]
        );
        let grown = chat.content_height() - before;
        let freed = expanded - collapsed[3];
        assert!(
            (grown - freed).abs() < 0.51,
            "展开一块该多占 {freed:.0}px，实际 {grown:.0}px"
        );

        // 下一帧量到的就是展开后的高度（`toolcard` 的测试保证估高等于实测）：总高不该再变。
        chat.measure(target, expanded);
        let settled = chat.content_height();
        assert!(
            (settled - (before + freed)).abs() < 0.51,
            "实测与估高差了 {:.0}px",
            settled - (before + freed)
        );

        // 再收起：同样是一帧到位。
        chat.toggle_block(target);
        let again = chat.content_height();
        assert!(
            (again - before).abs() < 0.51,
            "收起后总高 {again:.0} 没回到 {before:.0}"
        );
    }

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

    /// 窗口变窄，同一段正文要折得更碎：估高必须跟着正文列宽走，否则缩窗后
    /// 一整段话还按宽窗的行数算，滚动范围凭空缩水、一滚就顶住。
    #[test]
    fn narrowing_the_window_estimates_taller_text() {
        let mut chat = Chat::new();
        chat.push(Kind::Assistant, "这是一段用来折行的中文正文。".repeat(40));
        chat.set_layout_width(760.0 + BODY_PAD * 2.0);
        let wide = chat.height_of(0);
        chat.set_layout_width(360.0 + BODY_PAD * 2.0);
        let narrow = chat.height_of(0);
        assert!(
            narrow > wide * 1.5,
            "缩窗后正文该折得更高：{wide:.0} → {narrow:.0}"
        );
    }

    /// 宽度一换，已量到的高度要按「行数 ≈ 1/宽度」一起缩，不能原样留用（那样缩窗后
    /// 正文会互相压在一起），也不能整表丢掉换估价（估价偏几成，整列位移全靠这一列
    /// 高度，块一多就偏出几十万像素，缩窗那一帧整屏跑飞）。缩完再折回去，量级要能还原。
    #[test]
    fn measured_heights_scale_with_the_width() {
        let mut chat = Chat::new();
        let id = chat.push(Kind::Assistant, "一段会折行的正文。".repeat(30));
        chat.measure(id, 400.0);
        assert_eq!(chat.height_of(0), 400.0, "同宽度下直接用实测值");

        // 760 → 400 的正文列：列数少一半多，高度要跟着长上去。
        chat.set_layout_width(400.0 + BODY_PAD * 2.0);
        let narrow = chat.height_of(0);
        assert!(narrow > 400.0 * 1.5, "缩窗后没长高：{narrow:.0}");
        assert_ne!(narrow, 400.0, "旧宽度的高度不能原样留用");

        // 折回原宽度：比例是可逆的，量级要回到 400 附近（差的是行数取整那些零头）。
        chat.set_layout_width(760.0 + BODY_PAD * 2.0);
        let back = chat.height_of(0);
        assert!(
            (back - 400.0).abs() < 40.0,
            "缩回去没还原：{back:.0} vs 400"
        );
    }

    /// 缩窗时贴底不能被打破：偏移为 0 时，无论正文列多窄，内容底都该落在视窗底边。
    ///
    /// 先按宽窗排一屏、把露出来的那几块「量」一遍（实测比估高矮两成，真机上估价普遍
    /// 偏大），再逐档缩窗——整列位移靠的就是这些块高，缩放要是把它们丢了或搞反了，
    /// 内容底立刻离开视窗底。
    #[test]
    fn resizing_keeps_the_bottom_anchored() {
        let mut chat = Chat::new();
        chat.pane_h = 300.0;
        for _ in 0..20 {
            chat.push(
                Kind::Assistant,
                "一段会被折行的中文正文，用来把内容撑高。".repeat(6),
            );
        }
        chat.set_layout_width(760.0 + BODY_PAD * 2.0);
        let (first, last, _) = chat.window();
        for index in first..last {
            let id = chat.blocks()[index].id;
            let measured = chat.height_of(index) * 0.8;
            chat.measure(id, measured);
        }
        for width in [760.0f32, 520.0, 300.0] {
            chat.set_layout_width(width + BODY_PAD * 2.0);
            let (start, end, shift) = chat.window();
            assert_eq!(end, 20, "宽度 {width} 时贴底视角该画到最新一块");
            let mut used = 0.0;
            for index in start..end {
                used += chat.height_of(index);
            }
            let bottom = shift + BODY_PAD + used + BODY_PAD;
            assert!(
                (bottom - 300.0).abs() < 0.01,
                "宽度 {width} 时内容底 {bottom:.1} 没落在视窗底"
            );
        }
    }

    /// 取窗口只量盖住视窗的那几块：长会话里块数以千计，每帧把整列高度再累一遍
    /// （滚轮每动一格都要过一遍全表）就是上下滑动发涩的主因。
    #[test]
    fn window_only_measures_what_fits_on_screen() {
        let mut chat = Chat::new();
        chat.pane_h = 240.0;
        for index in 0..400 {
            let id = chat.push(Kind::Assistant, format!("第 {index} 块"));
            chat.measure(id, 120.0);
        }
        chat.height_calls = 0;
        let (start, end, _) = chat.window();
        assert!(end - start <= 4, "一屏 240px 只装得下两块：{start}..{end}");
        assert!(
            chat.height_calls <= 8,
            "取窗口问了 {} 次块高，该只走可见那几块",
            chat.height_calls
        );
    }

    /// 整列总高必须始终等于各块高度之和：它是滚动范围的分母，少一块就滚不到最早，
    /// 多一块则底部空出一屏。
    #[test]
    fn total_height_tracks_every_mutation() {
        let mut chat = Chat::new();
        chat.pane_h = 240.0;
        chat.push_user("你好");
        chat.append_delta("先说一段");
        chat.append_reasoning("先想想");
        chat.append_delta("，再接着说。");
        chat.tool_call_started("c1", "bash");
        chat.tool_arguments("c1", "{\"command\": \"ls\"}");
        chat.tool_started("c1", "bash", json!({ "command": "ls" }));
        chat.tool_output("c1", Some(true), "a\nb\nc");
        chat.tool_finished("c1", true, "a\nb\nc");
        let id = chat.blocks()[2].id;
        chat.toggle_block(id);
        chat.toggle_block(id);

        let sum: f32 = (0..chat.blocks().len()).map(|i| chat.height_of(i)).sum();
        let total = chat.content_height() - BODY_PAD * 2.0;
        assert!(
            (total - sum).abs() < 0.5,
            "总高 {total:.1} 与逐块累加 {sum:.1} 对不上"
        );

        // 清空之后回到只剩上下内边距。
        chat.clear();
        assert_eq!(chat.content_height(), BODY_PAD * 2.0);
    }

    /// 滚动中把视窗下面那几块量准，画面不该跟着挪：`scroll` 抵掉高度差，
    /// 正在看的那一块钉在原地。
    #[test]
    fn measuring_keeps_the_viewport_anchored() {
        let mut chat = Chat::new();
        chat.pane_h = 220.0;
        for index in 0..30 {
            let id = chat.push(Kind::Assistant, format!("第 {index} 块"));
            chat.measure(id, 100.0);
        }
        chat.scroll_by(600.0);
        let (start, end, _) = chat.window();
        assert!(start > 0 && end < 30, "该停在中间：{start}..{end}");

        // 视窗里的一块变高了 40px：偏移跟着补 40，首块在屏幕上的位置不变。
        let inside = chat.blocks()[start + 1].id;
        chat.measure(inside, 140.0);
        assert!(
            (chat.scroll - 640.0).abs() < 0.01,
            "偏移该补到 640，实际 {}",
            chat.scroll
        );

        // 视窗上面（更早）的块变高，视窗里的内容不受影响，偏移不动。
        let above = chat.blocks()[start.saturating_sub(1)].id;
        chat.measure(above, 180.0);
        assert!(
            (chat.scroll - 640.0).abs() < 0.01,
            "上面那块不该动偏移，实际 {}",
            chat.scroll
        );
    }
}
