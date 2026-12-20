//! 对话模型：事件流在这里沉淀成可渲染的块，界面只读数据，不做翻译。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::visual::VisualCache;

/// 展开 / 收起时把哪条边钉在屏幕上：点标题钉顶边，点正文下半截或「已折叠」提示钉底边。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FoldAnchor {
    Top,
    Bottom,
}

/// 折叠 / 展开后的视窗锚点：把被点的块钉在屏幕上的原位置。
///
/// 这是「折叠后下方整块空白」的根因修复。原来的取窗口从内容末尾往回累块高，
/// 视窗最终落在哪，取决于**视窗下面那些没露过面的块**的估高。长会话里这些块
/// 从没被量过，估高逐块累加的误差会直接把正文列往上顶，视窗底部就空出一截；
/// 而它们又因为在视窗下面而不被绘制，永远没机会量准——只补一帧预画带只能把
/// 误差缩小，不能消除。
///
/// 锚点把这一段的定位改成「从被点的块往下铺」：视窗位置只由这一块的屏幕位置
/// 决定，视窗下方有多少块、估高差多少都不再影响它。
#[derive(Clone, Copy, Debug)]
struct ViewAnchor {
    id: u64,
    index: usize,
    /// 块的顶边相对对话区顶边的偏移（负数表示块顶在视窗上沿之上）。
    offset_y: f32,
}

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
    /// 卡片刚刚立起来的时刻：渲染层据此做一次从左到右的入场展开。
    ///
    /// `None` 表示不做入场动画（历史回放、示例数据、测试）；只有实时事件流新建的卡片
    /// 才由 `mark_tool_reveal` 盖上这个时间戳。
    pub reveal_at: Option<Instant>,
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
    /// 此次请求之前的块不参与流回滚。
    stream_start: u64,
    /// 正在流式增长的那块助手消息。
    streaming: Option<u64>,
    /// 正在流式增长的那块思考段。
    reasoning: Option<u64>,
    show_thinking: bool,
    pub thinking_collapsed: bool,
    /// 估算校准：实测 ÷ 估算 的移动平均，正文与工具卡分开记。
    ///
    /// 估算是「滚到还没量过的块」时唯一的高度来源，估得偏几成，滚动范围就跟着偏几成，
    /// 表现是滚到一半范围忽然变短、画面一顿。量到一块就顺手把这条偏差记进来，
    /// 第二次见同类块时已经准了。
    text_scale: f32,
    tool_scale: f32,
    /// 按块 id 缓存实测或估算高度，位置索引按显示顺序累加这些高度。
    sizes: HashMap<u64, Cached>,
    heights: HeightIndex,
    /// 正文列这一帧的可用宽度（已被夹到气泡上限内）：估高按它折行。
    ///
    /// 它同时是 `sizes` 的有效宽度——宽度一变，上一帧按旧宽度量到的高度就全作废
    /// （见 [`Chat::set_layout_width`]）。
    layout_w: f32,
    /// 正文列的**实际**宽度（对话区宽减去左右内边距，不夹气泡上限）。
    ///
    /// 工具卡没有按气泡上限收窄（见 `toolcard::draw` 的 `Kind::Tool`），画的时候铺满
    /// 整个正文列；估它折行必须按这个宽度。统一按 `layout_w`（≤760）算的话，宽窗里
    /// 估出来的行数比画出来多，工具每推一段输出、缓存从实测退回估高，整列就抖一下。
    body_w: f32,
    /// 视窗下沿离内容末尾多远（像素）。0 表示贴底。
    pub scroll: f32,
    /// 滚轮尚未走完的相对位移。实测校正和流式追加会改变绝对滚动位置。
    wheel: Option<WheelMotion>,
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
    /// 每块「画成什么样」的缓存（解析好的 Markdown、工具卡正文、思考段折行）。
    visuals: VisualCache,
    /// 上一帧画面的首块下标：量到更高的块时靠它判断「这块在视窗上面还是视窗里」。
    window_start: usize,
    /// 下一帧在视窗下沿之外多画多少像素。
    ///
    /// 未量过的块只有估高，长会话里估高逐块累加会有几像素到几十像素的偏差；按估高
    /// 判断「整块在视窗下面」时，差得多的那几块会被整块跳过，视窗底部就空出一截，
    /// 要等下一次鼠标事件才补。展开/收起或实测总高变化后先多画一屏，既把那几块量准，
    /// 也保证当帧就把空白填上；稳定后清零，不给滚动加常驻开销。
    ///
    /// 这只是辅助手段：真正不能靠它兜底的是「视窗下面还有大量从没量过的块」，
    /// 那种情况由 [`ViewAnchor`] 接管取窗口。
    overscan: f32,
    /// 折叠 / 展开后钉住被点块的屏幕位置；`None` 表示按普通滚动位置取窗口。
    view_anchor: Option<ViewAnchor>,
    /// 上一帧交给「按正文实高校正估高」的窗口签名：`(start, end, scroll, 两级宽度)`。
    ///
    /// `body_resp.rect()` 是**上一趟**布局的矩形。滚动 / 展开那一帧窗口刚变，拿上一趟
    /// 的高度去对这一趟的窗口，等于把两块不相干的高度相减；只在这几项都没变时校正。
    reconcile_key: Option<(usize, usize, u32, u32, u32)>,
    /// 上一帧指针是否压在滚动条的抓取带上（`chatview::scrollbar` 每帧更新）。
    ///
    /// 按下 / 拖动要在正文排布之前处理（否则画面慢一帧），那一帧拿不到 `lane.hovered()`，
    /// 只能沿用上一帧的命中结果；这也和 cpui 的 `hot` 同一套「上一帧命中」语义。
    pub bar_hot: bool,
    /// 按住滚动条拖动时，指针相对拇指顶端的抓点距离；`None` 表示没在拖。
    ///
    /// 拇指只有 6px 宽，鼠标很难对准：右边 12px 的「抓取带」里按下都算抓住，
    /// 压在拇指上从原位置拖，压在空白轨道上先把拇指中心跳到指针处。
    pub bar_drag: Option<f32>,
    /// 测试用：`height_of` 被问过多少次（用来钉住「取窗口只走可见那几块」）。
    #[cfg(test)]
    height_calls: usize,
}

/// 块间距，与渲染时的 `gap` 保持一致。
pub const GAP: f32 = 12.0;
/// 正文列的内边距（上下各一），取一屏时要一起扣掉：只算块高的话，
/// 末尾那块会正好被这圈内边距顶出可视区，尾巴看不见。
pub const BODY_PAD: f32 = 20.0;

struct WheelMotion {
    remaining: f32,
    last_frame: Duration,
}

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
const CHAR_W: f32 = 14.0;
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

/// 树状数组，节点 i（从 1 起）保存以它结尾的 lowbit(i) 块的总高。
/// 改一块高度和按坐标定位都只走 O(log n) 个节点。长会话的累加用双精度，
/// 算完相对视窗的位移再转成排版用的 f32。
#[derive(Default)]
struct HeightIndex {
    sums: Vec<f64>,
}

impl HeightIndex {
    fn prefix(&self, mut end: usize) -> f64 {
        let mut sum = 0.0;
        while end > 0 {
            sum += self.sums[end - 1];
            end &= end - 1;
        }
        sum
    }

    fn push(&mut self, height: f32) {
        let end = self.sums.len() + 1;
        let start = end & (end - 1);
        let mut sum = f64::from(height);
        let mut cursor = end - 1;
        while cursor > start {
            sum += self.sums[cursor - 1];
            cursor &= cursor - 1;
        }
        self.sums.push(sum);
    }

    fn total(&self) -> f64 {
        self.prefix(self.sums.len())
    }

    fn update(&mut self, index: usize, old: f32, new: f32) {
        let delta = f64::from(new) - f64::from(old);
        let mut node = index + 1;
        while node <= self.sums.len() {
            self.sums[node - 1] += delta;
            node += node & node.wrapping_neg();
        }
    }

    /// 第一个累计高度达到 y 的区间终点（开区间），至少保留一块。
    fn end_at(&self, y: f64) -> usize {
        let mut end = 0;
        let mut top = 0.0;
        let mut step = self.sums.len().next_power_of_two();
        while step > 0 {
            let next = end + step;
            if next <= self.sums.len() && top + self.sums[next - 1] < y {
                top += self.sums[next - 1];
                end = next;
            }
            step >>= 1;
        }
        (end + 1).min(self.sums.len())
    }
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
    26.0 * text_scale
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
    // 长正文块永远进不了「完整一屏」，绘制侧的实测高度补不上；这里再乘 1.1
    // 的余量会原样变成最后一条消息下面的空白。行高与字宽已经按实际字号取，
    // 不再额外放大。
    estimate_pad(text_scale) + lines as f32 * BODY_LINE_H * text_scale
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
            stream_start: 1,
            streaming: None,
            reasoning: None,
            show_thinking: true,
            thinking_collapsed: true,
            sizes: HashMap::new(),
            heights: HeightIndex::default(),
            layout_w: TEXT_MAX_W,
            body_w: TEXT_MAX_W,
            text_scale: 1.0,
            tool_scale: 1.0,
            scroll: 0.0,
            wheel: None,
            pane_h: 600.0,
            laid_out: false,
            pane: (0.0, 0.0, 0.0, 0.0),
            visuals: VisualCache::default(),
            window_start: 0,
            overscan: 0.0,
            view_anchor: None,
            reconcile_key: None,
            bar_hot: false,
            bar_drag: None,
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
        self.wheel = None;
        self.blocks.clear();
        self.sizes.clear();
        self.visuals.clear();
        self.heights.sums.clear();
        self.window_start = 0;
        self.overscan = 0.0;
        self.view_anchor = None;
        self.reconcile_key = None;
        self.bar_hot = false;
        self.bar_drag = None;
        self.next_id = 1;
        self.stream_start = 1;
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
        self.show_thinking = other.show_thinking;
        self.thinking_collapsed = other.thinking_collapsed;
        self.pane_h = other.pane_h;
        self.pane = other.pane;
        self.laid_out = other.laid_out;
        self.text_scale = other.text_scale;
        self.tool_scale = other.tool_scale;
        // 预览到货时已经装入历史，要同步修正已有块的宽度和高度。
        self.set_layout_width(other.body_w + BODY_PAD * 2.0);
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
        if !self.show_thinking || text.trim().is_empty() {
            return;
        }
        self.reasoning = None;
        self.push(Kind::Thinking, text);
    }

    pub fn set_thinking(&mut self, show: bool, collapsed: bool) {
        self.show_thinking = show;
        if self.thinking_collapsed == collapsed {
            return;
        }
        self.thinking_collapsed = collapsed;
        for index in 0..self.blocks.len() {
            let block = &mut self.blocks[index];
            if block.kind == Kind::Thinking && block.expanded == collapsed {
                block.expanded = !collapsed;
                block.rev = block.rev.wrapping_add(1);
                self.estimate(index);
            }
        }
        self.settle();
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
        if !height.is_finite() || height <= 0.0 {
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
        // 长块只露一截时，`Response::rect().h` 可能只是被视窗裁过的可见高度。
        // 拿它覆盖真实高度，下一帧的锚点就会算出「正文整段在视窗上面」，
        // 画面直接空掉。超过一屏的块，明显变矮的测量值一律不认。
        if let Some(entry) = cached {
            if entry.height > self.pane_h.max(1.0) * 1.5 && height < entry.height * 0.5 {
                return;
            }
        }
        let width = self.text_width(index);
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
            if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
                crate::log::line(&format!(
                    "块 {id} 首次实测 {height:.0}（估算 {estimate:.0}，系数 {:.2}/{:.2}）",
                    self.text_scale, self.tool_scale
                ));
            }
        } else if let Some(old) = cached {
            // 同一块的高度在滚动中出现大跳变，说明量到的是被裁剪后的矩形——内容底
            // 会随时间越算越短，「滚不到最早」就是这么来的。`OMNI_DEBUG_LAYOUT` 下留痕。
            if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() && (old.height - height).abs() > 1.0
            {
                crate::log::line(&format!("块 {id} 高度 {:.0} → {height:.0}", old.height));
            }
        }
        let previous = cached.map(|entry| entry.height);
        self.store(
            index,
            Cached {
                width,
                height,
                rev,
                measured: true,
            },
        );
        // 视窗上面那块改高度，整列会连着挪一截：把 `scroll` 抵掉同一截，正在看的内容
        // 就钉在原地。贴底时（`scroll == 0`）不动——新内容该往上顶就得往上顶。
        //
        // 预画带里的块是「视窗下面」多画的：它们的高度变化只影响视窗之外，不能拿来
        // 挪 `scroll`。否则刚为了填空白多画的一屏，会反过来把视窗推走，下一帧又空出来。
        if self.overscan <= 0.0 && self.view_anchor.is_none() {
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
    }

    /// 这一帧的窗口是否和上一帧完全一样（起止块、滚动量、估高用的两级宽度）。
    /// 按实高校正依赖上一趟的 `body_resp`，只有窗口没动时那组数字才对得上。
    pub fn window_settled(&mut self, start: usize, end: usize) -> bool {
        let key = (
            start,
            end,
            self.scroll.to_bits(),
            self.layout_w.to_bits(),
            self.body_w.to_bits(),
        );
        let same = self.reconcile_key == Some(key);
        self.reconcile_key = Some(key);
        same
    }

    /// 用这一帧正文列的**实际**高度，把窗口内还没量过的块高修正一次。
    ///
    /// 只量「完整落在视窗里」的块之后，最后一条超长助手消息永远量不到：它的估高
    /// 与真实高度差多少，就会在会话最底下原样留出多少空白。正文列是自然排高的，
    /// `body_resp` 的高度就是窗口内这些块的**真实**高度之和；拿它去对一遍缓存，
    /// 差额全部记到窗口里那些「只有估高」的块上，估高就不再决定屏幕底部的位置。
    ///
    /// 只看未实测的块：已实测的块高度是画出来的真实值，不该被一个总和差拉走。
    /// 差额按各块当前估高比例分摊，只有一块时就是整笔修正。
    pub fn reconcile_window_height(&mut self, start: usize, end: usize, actual_outer: f32) -> bool {
        let end = end.min(self.blocks.len());
        if start >= end || !actual_outer.is_finite() || actual_outer <= 1.0 {
            return false;
        }
        let expected: f32 = (start..end).map(|index| self.height_of(index)).sum::<f32>()
            + 2.0 * BODY_PAD;
        let delta = actual_outer - expected;
        // 小于 1px 的差是布局取整，不值得改缓存；超过两屏量级说明这一帧量到的不是
        // 整列（视窗还没铺开 / 正文列被裁剪），改下去会把整列压塌。正常一屏内的
        // 估高误差（哪怕长块差一倍）都应落在这个范围内。
        if !delta.is_finite()
            || delta.abs() < 1.0
            || delta.abs() > expected.max(self.pane_h).max(1.0) * 2.0
        {
            return false;
        }
        let targets: Vec<usize> = (start..end)
            .filter(|&index| {
                self.sizes
                    .get(&self.blocks[index].id)
                    .is_none_or(|entry| !entry.measured)
            })
            .collect();
        if targets.is_empty() {
            return false;
        }
        let weights: Vec<f32> = targets
            .iter()
            .map(|&index| self.height_of(index).max(1.0))
            .collect();
        let sum: f32 = weights.iter().sum();
        if sum <= 0.0 {
            return false;
        }
        let before_total = self.heights.total();
        let mut changed = false;
        for (&index, &weight) in targets.iter().zip(weights.iter()) {
            let old = self.height_of(index);
            let new = (old + delta * weight / sum).max(1.0);
            if (new - old).abs() < 0.01 {
                continue;
            }
            let block = &self.blocks[index];
            let (id, rev) = (block.id, block.rev);
            let width = self
                .sizes
                .get(&id)
                .map_or_else(|| self.text_width(index), |entry| entry.width);
            self.store(
                index,
                Cached {
                    width,
                    height: new,
                    rev,
                    measured: false,
                },
            );
            changed = true;
        }
        let changed_total = (self.heights.total() - before_total) as f32;
        // 不在底部时，整列高度一变，`scroll` 这个「离内容底多远」的坐标会把视窗
        // 整段推走：总量少了多少，用户正在看的那一行就往上跳多少。校正完把同一截
        // 抵进 `scroll`，视窗上沿钉在原处。贴底（`scroll == 0`）不加：那里本来就该
        // 由新的总高把最后一块重新贴到输入框上。
        if changed_total.abs() > 0.01 && self.scroll > 0.0 && self.view_anchor.is_none() {
            let max = self.max_scroll();
            self.scroll = (self.scroll + changed_total).clamp(0.0, max);
        }
        if changed && std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
            crate::log::line(&format!(
                "窗口 {start}..{end} 按正文实高校正估高：{expected:.1} → {actual_outer:.1}（差 {delta:+.1}）"
            ));
        }
        changed
    }

    fn store(&mut self, index: usize, entry: Cached) {
        let id = self.blocks[index].id;
        if let Some(old) = self.sizes.insert(id, entry) {
            self.heights.update(index, old.height, entry.height);
            if old.rev != entry.rev {
                self.reconcile_key = None;
            }
        } else {
            self.reindex_from(index);
            self.preserve_history(index, entry.height);
        }
    }

    /// 追加通常只写末项。迟到的思考段插到回复前面或被移除时，重建受影响的后缀。
    fn reindex_from(&mut self, index: usize) {
        self.heights.sums.truncate(index);
        for block in &self.blocks[index..] {
            self.heights.push(self.sizes[&block.id].height);
        }
    }

    /// 正文从底部定位。翻看历史时，抵消正在读的块及其下方的增量。
    fn preserve_history(&mut self, index: usize, delta: f32) {
        if self.scroll > 0.0 && self.view_anchor.is_none() && index >= self.window_start {
            self.scroll = (self.scroll + delta).clamp(0.0, self.max_scroll());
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
            expanded: kind == Kind::Thinking && !self.thinking_collapsed,
            rev: id,
        });
        // 新块当场估一次：整列总高必须完整（少算一块，滚动范围就少一截，滚不到最早），
        // 而按需去算的话，没露过面的块永远补不上这一笔。
        let index = self.blocks.len() - 1;
        self.estimate(index);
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
        self.stream_start = self.next_id;
        self.streaming = None;
        self.close_reasoning();
    }

    /// 重试只撤回当前请求的增量，保留已经执行的工具和之前的回复。
    pub fn rollback_stream(&mut self) {
        self.streaming = None;
        self.reasoning = None;
        while let Some(block) = self.blocks.last() {
            let pending = block.tool.as_ref().is_some_and(|tool| tool.pending);
            if block.id < self.stream_start
                || (!pending && !matches!(block.kind, Kind::Assistant | Kind::Thinking))
            {
                break;
            }
            let id = block.id;
            self.blocks.pop();
            self.heights.sums.pop();
            self.visuals.forget(id);
            let removed = self.sizes.remove(&id).expect("每块都有估高");
            if self.view_anchor.is_some_and(|anchor| anchor.id == id) {
                self.clear_view_anchor();
            }
            self.window_start = self.window_start.min(self.blocks.len());
            self.preserve_history(self.blocks.len(), -removed.height);
        }
        self.reconcile_key = None;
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
        if !self.show_thinking || delta.is_empty() {
            return;
        }
        if let Some(id) = self.reasoning {
            if let Some(block) = self.blocks.iter_mut().rev().find(|b| b.id == id) {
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
                    expanded: !self.thinking_collapsed,
                    rev: id,
                },
            );
            self.estimate(index);
            self.reasoning = Some(id);
            return;
        }
        let id = self.push(Kind::Thinking, delta);
        self.reasoning = Some(id);
    }

    /// 收起思考段：正文或工具开始时调用（空思考块直接丢掉，免得留一行「思考」）。
    pub fn close_reasoning(&mut self) {
        if let Some(id) = self.reasoning.take() {
            if let Some(index) = self.blocks.iter().rposition(|b| b.id == id) {
                if self.blocks[index].text.trim().is_empty() {
                    self.blocks.remove(index);
                    let removed = self.sizes.remove(&id).expect("每块都有估高");
                    self.reindex_from(index);
                    self.preserve_history(index, -removed.height);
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
        self.blocks.iter().rposition(|block| block.id == id)
    }

    /// 助手增量：没有流式块就起一块，有就往后接。
    pub fn append_delta(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.close_reasoning();
        if let Some(id) = self.streaming {
            if let Some(block) = self.blocks.iter_mut().rev().find(|b| b.id == id) {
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
    /// 返回是否新建了一张卡片（回填已有的「参数流中」卡片时返回 `false`）。
    pub fn tool_started(&mut self, call_id: &str, name: &str, arguments: Value) -> bool {
        self.begin_run();
        if let Some(tool) = self.tool_mut(call_id) {
            // 回填：历史回放里 `tool_result` 那一半不带名字，空名不能把请求那一半写好的名字盖掉。
            if !name.trim().is_empty() {
                tool.name = name.to_string();
            }
            tool.arguments = arguments;
            tool.pending = false;
            self.touch(call_id);
            return false;
        }
        let name = if name.trim().is_empty() { "tool" } else { name };
        let id = self.push(Kind::Tool, String::new());
        if let Some(block) = self.blocks.last_mut().filter(|b| b.id == id) {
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
                reveal_at: None,
            });
            block.rev = block.rev.wrapping_add(1);
        }
        true
    }

    /// 模型开始吐一个工具调用（参数还在流里）：先把步骤行立起来。
    ///
    /// 返回是否新建了卡片（重复事件忽略并返回 `false`）。
    pub fn tool_call_started(&mut self, call_id: &str, name: &str) -> bool {
        if self.tool_mut(call_id).is_some() {
            return false;
        }
        self.close_reasoning();
        self.streaming = None;
        let id = self.push(Kind::Tool, String::new());
        if let Some(block) = self.blocks.last_mut().filter(|b| b.id == id) {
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
                reveal_at: None,
            });
            block.rev = block.rev.wrapping_add(1);
        }
        true
    }

    /// 给实时新建的工具卡片盖上入场时间戳；之后渲染层做一次从左到右的展开。
    pub fn mark_tool_reveal(&mut self, call_id: &str) {
        if let Some(tool) = self.tool_mut(call_id) {
            tool.reveal_at = Some(Instant::now());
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

    /// 收口还停在「调用中」的工具卡：`tool` 为 `None` 时全部收口，返回收口的张数。
    ///
    /// 内建工具 `update_todos` 成功时不产生 `tool.completed`（清单由 `todo.updated`
    /// 承载），而桌面端开了流式事件（`stream_partials`），`tool.call_started` 就已经
    /// 把卡片立起来了——不收口就会一直转圈（用户报的「工具调用状态不更新」）。
    /// 回合结束/失败/取消时也靠它兜底：那些卡片再也拿不到结果了。
    pub fn settle_tools(&mut self, tool: Option<&str>, ok: bool, note: &str) -> usize {
        let mut settled = 0;
        for block in &mut self.blocks {
            let Some(card) = block.tool.as_mut() else {
                continue;
            };
            // 已经有终态、也不再挂着「等参数」的卡片不动。
            if card.ok.is_some() && !card.pending {
                continue;
            }
            if tool.is_some_and(|name| name != card.name.as_str()) {
                continue;
            }
            card.pending = false;
            card.ok = Some(ok);
            if !ok && card.output.is_empty() {
                card.output = note.to_string();
            }
            block.rev = block.rev.wrapping_add(1);
            settled += 1;
        }
        settled
    }

    /// 回合结束（完成/失败/取消）：还没拿到结果的卡片统一收口为失败。
    ///
    /// 与 TUI 的 `close_running_cards` 同一口径；返回收口的张数。
    pub fn close_running_tools(&mut self, note: &str) -> usize {
        self.settle_tools(None, false, note)
    }

    /// 切换某一块的展开状态：工具翻参数 / 输出，思考段翻整段推理。
    ///
    /// 换状态等于换高度：这块的高度当场改成新状态的估算值，下一帧量到再校正。必须
    /// 「改」而不是「删」——删掉会被 `measure` 当成首次量到，把估高偏差记进校准系数，
    /// 连累别的块。不改的话，展开的第一帧还会拿收起时的高度去算位移，内容被顶出视窗、
    /// 下一帧再弹回来，用户看到的就是整页抽一下。
    pub fn toggle_block(&mut self, block_id: u64) {
        self.toggle_block_at(block_id, FoldAnchor::Top);
    }

    /// 按点击位置决定钉住顶边还是底边，别让展开 / 收起把点击的那一行甩出视窗。
    ///
    /// `scroll` 是「视窗底离内容底多远」：
    /// - 钉顶边：`scroll += new - old`，块顶在屏幕上原地不动；
    /// - 钉底边：`scroll` 不动，块底（点的那行）原地不动。
    ///
    /// 不补这一笔的话，内容一变短，视窗就相对内容往上滑，一收起几百行的思考段，
    /// 人就被甩到会话末尾去了。
    pub fn toggle_block_at(&mut self, block_id: u64, anchor: FoldAnchor) {
        self.toggle_block_inner(block_id, anchor, None);
    }

    /// 带屏幕锚点的折叠：`screen_top` 是点击这一帧被点块的顶边 y（窗口坐标）。
    ///
    /// 绘制侧一定要走这一条。只要有这一块的屏幕位置，视窗下面那些没量过的块
    /// 多高都不影响它；折叠后不会再出现「先空一截、几秒后才补上」。
    pub fn toggle_block_at_screen(&mut self, block_id: u64, anchor: FoldAnchor, screen_top: f32) {
        self.toggle_block_inner(block_id, anchor, Some(screen_top));
    }

    fn toggle_block_inner(
        &mut self,
        block_id: u64,
        anchor: FoldAnchor,
        screen_top: Option<f32>,
    ) {
        let Some(index) = self.blocks.iter().position(|block| block.id == block_id) else {
            return;
        };
        self.wheel = None;
        // 屏幕坐标换成相对对话区顶边的偏移：窗口移动后锚点仍然有效。
        // 坐标必须是有限数：NaN 会一路传进 `shift`，cpui 会把整列都裁掉，
        // 表现就是「点一下整段会话消失」。拿不到可信坐标时宁可不立锚点。
        let old_offset = screen_top
            .filter(|top| top.is_finite())
            .map(|top| top - self.pane.1);
        let old_height = self.height_of(index);
        let old_scroll = self.scroll;
        if let Some(block) = self.blocks.get_mut(index) {
            if let Some(tool) = block.tool.as_mut() {
                tool.expanded = !tool.expanded;
            } else {
                block.expanded = !block.expanded;
            }
            block.rev = block.rev.wrapping_add(1);
        }
        let width = self.text_width(index);
        let height = self.compute_height(index);
        self.store(
            index,
            Cached {
                width,
                height,
                rev: self.blocks[index].rev,
                // 记成「已知」：展开这一帧的估高不该在下一帧被当成首次实测去校准系数。
                measured: true,
            },
        );
        let delta = height - old_height;
        if delta.abs() > 0.01 {
            let target = match anchor {
                FoldAnchor::Top => old_scroll + delta,
                FoldAnchor::Bottom => old_scroll,
            };
            self.scroll = target.clamp(0.0, self.max_scroll());
        }
        if let Some(old_offset) = old_offset {
            // 钉顶边：块顶保持原屏幕位置；钉底边：块底保持原屏幕位置。
            // 后者换算出新的块顶，正好是「点击的那一行不跳」。
            let offset_y = match anchor {
                FoldAnchor::Top => old_offset,
                FoldAnchor::Bottom => old_offset + old_height - height,
            };
            // 无论点在哪一半，都不能把整块钉到视窗外面：顶边最多到视窗顶，
            // 底边最多到视窗底。长度超过一屏的块允许顶部伸到视窗上方，
            // 但至少留一段在视窗里，免得下一帧整段消失。
            let pane_h = self.pane_h.max(1.0);
            let floor = -height.max(1.0);
            let ceiling = match anchor {
                // 钉顶边只要求块顶留在视窗里，长块向下超出没关系。
                FoldAnchor::Top => (pane_h - 1.0).max(floor),
                // 钉底边要求块底留在视窗里，块再长也要有一截可见。
                FoldAnchor::Bottom => (pane_h - height.min(pane_h)).max(floor),
            };
            // 收起时块高变小，钉底边会把块顶往下推到视窗底边甚至更下面：
            // 这时底边已经贴不住（再贴就整块出画），改成钉顶边，让收起后的块
            // 停在视窗上沿，下面的正文自然补上来。展开时仍按底边钉，点在哪行就留哪行。
            let mut offset_y = offset_y;
            if anchor == FoldAnchor::Bottom
                && height < old_height
                && offset_y > pane_h - height
            {
                offset_y = 0.0;
            }
            let offset_y = offset_y.clamp(floor, ceiling);
            if !offset_y.is_finite() {
                self.view_anchor = None;
                crate::log::line("折叠锚点失效：坐标不是有限数，退回普通滚动");
                return;
            }
            self.view_anchor = Some(ViewAnchor {
                id: block_id,
                index,
                offset_y,
            });
            crate::log::line(&format!(
                "折叠锚点：块 {block_id} 顶偏移 {offset_y:.1}（屏顶 {:.1}，旧高 {old_height:.1}，新高 {height:.1}，滚轮 {:.1}）",
                screen_top.unwrap_or(f32::NAN),
                self.scroll
            ));
            // 已经由锚点精确决定位置，预画带不再需要：它会多画一屏，
            // 反而让下一帧的测量范围看起来像在「自己长出来」。
            // 收起例外：长块缩回后下面那几块可能从没量过，锚点窗口会提前收口；
            // 多画一屏把它们量出来，下一帧才能按真实高度补满。
            self.overscan = if anchor == FoldAnchor::Bottom && height < old_height {
                self.pane_h.max(320.0)
            } else {
                0.0
            };
        } else {
            self.view_anchor = None;
            // 换展开态会让下面原本没露过面的块重新参与取窗口。它们的估高可能偏低，
            // 按估高判断会把一整块当成「在视窗下面」跳过，留下空白；下一帧多画一屏，
            // 让这些块当场量准，别等人再动鼠标。
            self.request_overscan();
        }
    }

    /// 用户主动滚动（滚轮 / 滚动条 / 回到最新）后，锚点就该交还给普通滚动位置。
    pub fn clear_view_anchor(&mut self) {
        self.wheel = None;
        self.view_anchor = None;
    }

    /// 兜底回到最新一块：当锚点或块高算出的整列位置离谱到视窗外时，
    /// 至少不要把整段会话留在空白里。正常路径不该走到这里。
    pub fn jump_to_latest(&mut self) {
        self.to_latest();
        self.overscan = self.pane_h.max(320.0);
    }

    /// 当前是否还钉在折叠块的屏幕位置上。
    pub fn view_anchor_active(&self) -> bool {
        self.view_anchor.is_some()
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
        self.stream_start = self.next_id;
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
    /// 缓存命中就是读个数，窗口以外的块继续沿用上次的高度。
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
        let width = self.text_width(index);
        let entry = self.sizes[&id];
        if entry.rev == rev && (entry.width - width).abs() < 0.5 {
            return entry.height;
        }
        let height = self.estimate(index);
        self.preserve_history(index, height - entry.height);
        height
    }

    /// 这块正文按多宽折行：提问气泡自己有宽度上限，其余按正文列宽。
    ///
    /// 工具卡例外：它铺满整个正文列（不夹气泡上限），估高得按 [`Chat::body_w`]。
    fn text_width(&self, index: usize) -> f32 {
        match self.blocks[index].kind {
            Kind::Tool => self.body_w,
            kind => text_width_for(kind, self.layout_w),
        }
    }

    /// 估一块的高度：工具卡与思考段走渲染缓存，和画出来是同一份形态。
    ///
    /// 工具卡与思考段的估高必须和 [`Chat::measure_at`] 记下的实测值同口径：绘制侧
    /// 每块容器都带 `pt(GAP)`（见 `chatview::transcript`），实测高度天然含这一截。
    /// 以前这两类只算正文，正文每长一次（流式输出 / 工具打日志），缓存就从
    /// 「实测（含 12px）」退回「估高（不含 12px）」，下一帧再量回来——一帧矮 12px、
    /// 一帧长 12px，正好是一行，用户看到的就是工具运行时整列上下抽搐。
    ///
    /// 正文块不走这里：`compute_estimate` 的 `estimate_pad` 已经把上间距算进去了。
    fn compute_height(&mut self, index: usize) -> f32 {
        let width = self.text_width(index);
        let block = &self.blocks[index];
        match block.kind {
            Kind::Tool => {
                GAP + match block.tool.as_ref() {
                    Some(tool) => {
                        let card = self.visuals.card(block.id, block.rev, tool);
                        estimate_tool(tool, width, Some(card))
                    }
                    None => crate::toolcard::STEP_ROW_H,
                }
            }
            Kind::Thinking => {
                let thought = self.visuals.thought(block.id, block.rev, block, width);
                GAP + crate::toolcard::STEP_ROW_H + crate::toolcard::thought_height(thought)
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
            index,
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
        let body_w = (pane_w - BODY_PAD * 2.0).max(TEXT_MIN_W);
        let width = body_w.clamp(TEXT_MIN_W, TEXT_MAX_W);
        // 宽度上限夹住之后，宽窗再拉宽 `layout_w` 不变，但工具卡的折行宽度还在变：
        // 这里两个都看，别因为上限没动就跳过。
        if (width - self.layout_w).abs() < 1.0 && (body_w - self.body_w).abs() < 1.0 {
            return;
        }
        let previous = self.layout_w;
        let pad = estimate_pad(self.text_scale);
        self.layout_w = width;
        self.body_w = body_w;
        // 思考段是按宽度折的行，缓存那一批作废（其余几种与宽度无关）。
        self.visuals.drop_thoughts();
        for block in &self.blocks {
            // 工具卡按 `body_w` 折行，宽度标签留旧值：下次露出来时 `height_of`
            // 会发现对不上、按新宽度重估（这里按比例缩会把标题行也缩掉）。
            if block.kind == Kind::Tool {
                continue;
            }
            let before = text_width_for(block.kind, previous);
            let after = text_width_for(block.kind, width);
            let Some(entry) = self.sizes.get_mut(&block.id) else {
                continue;
            };
            // 思考段的折行数也受宽度影响，与工具卡一样留待露出时更新。
            if block.kind == Kind::Thinking || before == after {
                continue;
            }
            entry.width = after;
            // 缩放值只能用于定位。跨屏长回复需要允许正文实高再次校正。
            entry.measured = false;
            // 已折好的行数大致按 1/宽度 走，于是「去掉内边距的那一截」整体乘同一个比例。
            let ratio = (before / after).clamp(0.2, 5.0);
            let body = (entry.height - pad).max(0.0);
            let next = pad + body * ratio;
            entry.height = next;
        }
        self.reindex_from(0);
    }

    /// 整段对话排出来有多高（含上下内边距）。
    pub fn content_height(&self) -> f32 {
        BODY_PAD * 2.0 + self.heights.total() as f32
    }

    /// 最多能往前滚多少：内容比视窗高多少就是多少。
    pub fn max_scroll(&self) -> f32 {
        (self.content_height() - self.pane_h).max(0.0)
    }

    /// 每个滚轮刻度先走一段，余量随时间衰减。每帧可有多趟布局，同一时间只推进一次。
    /// 返回是否需要续帧。小幅触控板输入和触屏拖动直接跟手。
    pub fn wheel_frame(&mut self, dy: f32, now: Duration, smooth: bool) -> bool {
        if !smooth || !dy.is_finite() || (dy != 0.0 && dy.abs() < 32.0) {
            self.wheel = None;
            if dy.is_finite() && dy != 0.0 {
                self.scroll_by(dy);
            }
            return false;
        }
        if self.wheel.is_none() && dy == 0.0 {
            return false;
        }
        let (pending, elapsed) = self
            .wheel
            .take()
            .filter(|motion| motion.remaining * dy >= 0.0)
            .map(|motion| (motion.remaining, now.saturating_sub(motion.last_frame)))
            .unwrap_or_default();
        // 快滚时限制拖尾距离，不给大幅跳转或到边界后的回滚留积压。
        let distance = pending + dy;
        let room = if distance > 0.0 {
            self.max_scroll() - self.scroll
        } else {
            self.scroll
        };
        let decay = (-elapsed.as_secs_f32() / 0.025).exp();
        let mut remaining = (pending * decay + dy * 0.55).clamp(-40.0, 40.0);
        if remaining.abs() < 0.5 || distance.abs() >= room {
            remaining = 0.0;
        }
        if distance != remaining {
            self.scroll_by(distance - remaining);
        }
        if remaining != 0.0 {
            self.wheel = Some(WheelMotion {
                remaining,
                last_frame: now,
            });
        }
        self.wheel.is_some()
    }

    /// 滚轮：`dy` 为正表示内容往下走，也就是往前看更早的。
    ///
    /// 折叠后的锚点还在时，滚轮直接搬这块的屏幕位置，不走「先换算成离底部
    /// 多远、再按未测量块估高反推」那一圈：那圈正是折叠后位置跳动的来源。
    /// 等锚点被搬出视窗附近，再交还给普通滚动。
    pub fn scroll_by(&mut self, dy: f32) {
        let max = self.max_scroll();
        let next = (self.scroll + dy).clamp(0.0, max);
        if let Some(mut anchor) = self.view_anchor {
            anchor.offset_y += next - self.scroll;
            if next > 0.0
                && next < max
                && anchor.offset_y > -self.pane_h
                && anchor.offset_y < self.pane_h * 2.0
            {
                self.view_anchor = Some(anchor);
            } else {
                self.view_anchor = None;
            }
        }
        self.scroll = next;
    }

    /// 回到最新。
    pub fn to_latest(&mut self) {
        self.clear_view_anchor();
        self.scroll = 0.0;
    }

    /// 把偏移夹回可滚范围。
    ///
    /// 内容会变短：估高被实测校准、工具卡收起、会话压缩之后总高都可能缩水。
    /// `scroll` 停在旧值上时滚不动了，但内容其实已经到头。
    pub fn settle(&mut self) {
        self.scroll = self.scroll.clamp(0.0, self.max_scroll());
    }

    /// 视窗下沿之外再画一屏：给未量过的块一次「被量到」的机会，空白不会留在那里等下一次事件。
    pub fn request_overscan(&mut self) {
        self.overscan = self.pane_h.max(320.0);
    }

    /// 版式已经稳定：下一帧不用再带视窗外的那一屏。
    pub fn clear_overscan(&mut self) {
        self.overscan = 0.0;
    }

    /// 这一帧是否带着视窗外的预画带（`measure_at` 据此决定要不要挪 `scroll`）。
    pub fn overscan_active(&self) -> bool {
        self.overscan > 0.0
    }

    /// 某一块在对话区里的顶边（窗口坐标）。`start` 是本帧正文窗口的第一块，
    /// `shift` 是相对这段局部正文的位移。
    ///
    /// 折叠锚点不能拿绘制侧 `Response::rect()` 拼屏幕位置：长块只露出一截时，
    /// 那个矩形可能已经被视窗裁过，拼出来的块顶会差出几千像素。这里按缓存块高
    /// 从窗口第一块累加到目标块，和 `window` 的局部排版用的是同一套高度。
    pub fn block_top_in_view(&mut self, start: usize, index: usize, shift: f32) -> Option<f32> {
        if index < start || index >= self.blocks.len() {
            return None;
        }
        let mut top = BODY_PAD;
        for cursor in start..index {
            top += self.height_of(cursor);
        }
        Some(shift + top)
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
            self.view_anchor = None;
            return (0, 0, 0.0);
        }
        // 滚动偏移只接受有限数；NaN 会让整列偏移变成 NaN，绘制侧把全部块裁掉。
        if !self.scroll.is_finite() {
            self.scroll = 0.0;
        }
        if self
            .view_anchor
            .is_some_and(|anchor| !anchor.offset_y.is_finite())
        {
            self.view_anchor = None;
        }
        // 折叠后从锚点向两边铺，只有在中间增删过块时才按 id 重找下标。
        if let Some(anchor) = self.view_anchor {
            let index = if self
                .blocks
                .get(anchor.index)
                .is_some_and(|b| b.id == anchor.id)
            {
                Some(anchor.index)
            } else {
                self.blocks.iter().position(|block| block.id == anchor.id)
            };
            if let Some(index) = index {
                self.view_anchor = Some(ViewAnchor { index, ..anchor });
                let mut start = index;
                let mut body_top = anchor.offset_y;
                while start > 0 && body_top > 0.0 {
                    start -= 1;
                    body_top -= self.height_of(start);
                }
                let shift = body_top - BODY_PAD;
                // 从锚点块往下铺到盖住下沿，并多铺一块，最后一块按估高可能矮了一点。
                let anchor_height = self.height_of(index);
                let mut body_bottom = anchor.offset_y + anchor_height;
                let mut end = index + 1;
                while end < len && body_bottom < self.pane_h + self.overscan {
                    body_bottom += self.height_of(end);
                    end += 1;
                }
                if end < len {
                    body_bottom += self.height_of(end);
                    end += 1;
                }
                // 锚点窗口已经排到会话末尾，却还够不到视窗下沿：再钉着锚点只会在
                // 底部留一大块空白。直接回到最新，让最后一块贴着输入框。
                if end == len && body_bottom < self.pane_h - BODY_PAD - 0.5 {
                    self.view_anchor = None;
                    self.scroll = 0.0;
                    crate::log::line(&format!(
                        "锚点窗口到末尾仍不满一屏（底 {body_bottom:.1}，视窗 {:.1}），回到最新",
                        self.pane_h
                    ));
                    return self.window();
                }
                let short_content = start == 0 && end == len && body_bottom < self.pane_h - 0.5;
                // 锚点块自己只要还有一截在视窗里，就不能判失效：会话最末尾的块
                // 下面本来就没有内容，硬要求“正文盖满视窗”会把它错误地打回普通滚动。
                let anchor_visible =
                    anchor.offset_y < self.pane_h - 0.5 && anchor.offset_y + anchor_height > 0.5;
                // 正文自己的上下内边距不算「没盖住」：内容从 20px 处开始、
                // 到视窗底上方 20px 结束，页面上只是留了正常的边距。
                let top_ok = body_top <= 0.5 || (start == 0 && body_top <= BODY_PAD + 0.5);
                let bottom_ok = body_bottom >= self.pane_h - 0.5
                    || (end == len && body_bottom >= self.pane_h - BODY_PAD - 0.5);
                // 锚点把这一块钉到了视窗外、或者铺下来的内容盖不住视窗：不能硬画，
                // 否则就是「点一下整段会话都不见了」。退回普通滚动，至少画面还在。
                // 把锚点换回普通滚动坐标，离开锚点时仍落在同一行。
                let tail = self.heights.total() - self.heights.prefix(index);
                self.scroll = (tail as f32 + BODY_PAD + anchor.offset_y - self.pane_h)
                    .clamp(0.0, self.max_scroll());
                if anchor_visible || (top_ok && bottom_ok) || short_content {
                    self.window_start = start;
                    return (start, end, shift);
                }
                // 锚点数据不可信时不硬画。先把普通滚动的落点搬到锚点块附近，
                // 再交给下面按实测 / 估高排窗口；否则旧 `scroll` 一帧就能把人甩到别处。
                // 同时补一屏预画：折叠后下面那些块可能从没量过，估高会让窗口提前收口，
                // 当场多画一屏把它们量出来，才不会留几秒空白等下一次鼠标事件。
                self.overscan = self.pane_h.max(320.0);
                self.view_anchor = None;
                crate::log::line(&format!(
                    "折叠锚点失效：正文顶 {body_top:.1} 底 {body_bottom:.1}，视窗高 {:.1}，退回普通滚动",
                    self.pane_h
                ));
            } else {
                // 块被折叠空删掉了：锚点作废，回到普通滚动。
                self.view_anchor = None;
            }
        }
        let pane = self.pane_h.max(1.0);
        self.settle();
        // 索引只计块高，视窗下沿先扣除离底距离再加回下内边距。
        let total = self.heights.total();
        let bottom = total - f64::from(self.scroll) + f64::from(BODY_PAD + self.overscan);
        let end = self.heights.end_at(bottom);
        let mut start = end;
        let mut below = total - self.heights.prefix(end);
        while start > 0 {
            start -= 1;
            below += f64::from(self.height_of(start));
            // 估高更新可能同时改变滚动位置，使用这一块更新后的偏移。
            if below + f64::from(BODY_PAD) >= f64::from(pane) + f64::from(self.scroll) {
                break;
            }
        }
        let shift = f64::from(pane - BODY_PAD * 2.0) + f64::from(self.scroll) - below;
        self.window_start = start;
        (start, end, shift as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_replaces_partial_output_and_preserves_completed_tools() {
        let mut chat = Chat::new();
        chat.push_user("提问");
        chat.append_delta("准备读取");
        chat.tool_started("done", "read", json!({}));
        chat.tool_finished("done", true, "ok");
        chat.append_reasoning("半截思考");
        chat.append_delta("半截回答");
        chat.tool_call_started("pending", "write");
        chat.rollback_stream();
        chat.append_delta("完整回答");
        chat.finish("完整回答");
        chat.rollback_stream();
        assert_eq!(chat.blocks.len(), 4);
        assert_eq!(chat.blocks[1].text, "准备读取");
        assert_eq!(chat.blocks[2].tool.as_ref().unwrap().ok, Some(true));
        assert_eq!(chat.blocks[3].text, "完整回答");
        assert_eq!(chat.sizes.len(), chat.blocks.len());
        assert_eq!(chat.heights.sums.len(), chat.blocks.len());
    }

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

    /// `update_todos` 成功时内核不发 `tool.completed`（清单走 `todo.updated`）：
    /// 桌面端流式阶段立起来的那张卡要能被就地收口成成功，不能一直停在「调用中」。
    #[test]
    fn todo_cards_settle_when_the_list_updates() {
        let mut chat = Chat::new();
        // 流式阶段：参数还在写，卡片已经立起来了。
        chat.tool_call_started("call-t", "update_todos");
        chat.tool_arguments("call-t", "{\"todos\":[]}");
        // 同一批里还有一张普通工具卡：不能误伤。
        chat.tool_started("call-r", "read", json!({"path": "a.md"}));

        assert_eq!(chat.settle_tools(Some("update_todos"), true, ""), 1);
        let todo = chat.blocks()[0].tool.as_ref().expect("清单卡");
        assert!(!todo.pending, "收口后不能再挂着「等参数」");
        assert_eq!(todo.ok, Some(true), "清单更新成功，卡片要显示成功");
        let read = chat.blocks()[1].tool.as_ref().expect("读文件卡");
        assert!(read.ok.is_none(), "别的工具卡不受影响");
    }

    /// 回合结束时还没拿到结果的卡片统一收口为失败（与 TUI 口径一致），
    /// 否则流被打断、批次被丢弃时会永远转圈。
    #[test]
    fn running_cards_close_as_failed_at_turn_end() {
        let mut chat = Chat::new();
        chat.tool_call_started("call-t", "update_todos");
        chat.tool_started("call-1", "bash", json!({"command": "sleep 30"}));
        chat.tool_finished("call-2", true, "ok");

        assert_eq!(
            chat.close_running_tools("工具调用在回合结束前未收到结果。"),
            2
        );
        for block in chat.blocks() {
            let tool = block.tool.as_ref().expect("工具卡");
            if tool.call_id == "call-2" {
                continue;
            }
            assert_eq!(tool.ok, Some(false));
            assert!(!tool.pending);
            assert_eq!(tool.output, "工具调用在回合结束前未收到结果。");
        }
        // 再收一次没有可收的：不会重复累加。
        assert_eq!(chat.close_running_tools("再来一次"), 0);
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
    fn thinking_preferences_apply_to_history_and_live_blocks() {
        let mut chat = Chat::new();
        chat.set_thinking(false, true);
        chat.push_thinking("历史");
        chat.append_reasoning("实时");
        assert!(chat.is_empty());
        chat.set_thinking(true, false);
        chat.push_thinking("历史");
        chat.append_reasoning("实时");
        assert!(chat.blocks().iter().all(|block| block.expanded));
        chat.set_thinking(true, true);
        assert!(chat.blocks().iter().all(|block| !block.expanded));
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
        // 估高里已经含了块自己的上间距，这里不再另加 `GAP`。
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

    /// 展开 / 收起不能把人甩走：`scroll` 是离内容底的距离，块高变了要补同一笔，
    /// 让这块的顶边在屏幕上原地不动；贴底收起时夹回 0，收起的块底边仍贴着视窗底。
    #[test]
    fn toggling_a_block_keeps_the_view_anchored() {
        let mut chat = Chat::new();
        chat.pane_h = 400.0;
        let output = (1..=12)
            .map(|n| format!("第 {n} 行"))
            .collect::<Vec<_>>()
            .join("\n");
        for round in 0..6 {
            chat.tool_started(&format!("c{round}"), "bash", json!({ "command": "ls" }));
            chat.tool_output(&format!("c{round}"), None, &output);
        }
        let ids: Vec<u64> = chat.blocks().iter().map(|b| b.id).collect();
        for index in 0..ids.len() {
            let height = chat.estimate_for_test(index);
            chat.measure(ids[index], height);
        }
        assert!(chat.max_scroll() > 40.0, "样张得够长才滚得动");

        // 在中间翻看：展开一块，视窗跟着上移同一笔；收起后回到原处。
        chat.scroll = 37.0;
        let before = chat.scroll;
        let collapsed = chat.height_of(3);
        chat.toggle_block(ids[3]);
        let expanded = chat.height_of(3);
        assert!(expanded > collapsed);
        let expected = (before + expanded - collapsed).min(chat.max_scroll());
        assert!(
            (chat.scroll - expected).abs() < 0.51,
            "展开后偏移 {:.0}，该是 {expected:.0}",
            chat.scroll
        );
        chat.toggle_block(ids[3]);
        assert!(
            (chat.scroll - before).abs() < 0.51,
            "收起后偏移 {:.0}，该回到 {before:.0}",
            chat.scroll
        );

        // 贴底收起：不能因为内容变短就跳到会话末尾；块底仍贴着视窗底。
        chat.to_latest();
        chat.toggle_block(ids[3]);
        assert!(chat.scroll > 0.0, "贴底展开后要离开底部，才能看见整块");
        chat.toggle_block(ids[3]);
        assert_eq!(chat.scroll, 0.0);

        // 点正文下半截 / 折叠提示：钉底边，`scroll` 不动，块底留在原处。
        chat.scroll = 37.0;
        chat.toggle_block_at(ids[2], FoldAnchor::Bottom);
        assert_eq!(chat.scroll, 37.0, "钉底边时偏移不该动");
        chat.toggle_block_at(ids[2], FoldAnchor::Bottom);
        assert_eq!(chat.scroll, 37.0);
    }

    /// 展开 / 收起重排后，视窗里不能留出一大片没画东西的空白：`window()` 取的范围
    /// 和 `shift` 必须一直盖住整块视窗（除非整段内容本来就不够一屏）。
    #[test]
    fn toggling_a_long_thought_never_leaves_a_blank_viewport() {
        let mut chat = Chat::new();
        chat.pane_h = 660.0;
        chat.push_user("看这段推理");
        chat.push_thinking(
            &(1..=431)
                .map(|n| format!("第 {n} 行推理，长度够它折成好几行。"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        for round in 0..12 {
            chat.tool_started(&format!("c{round}"), "bash", json!({ "command": "ls" }));
            chat.tool_finished(&format!("c{round}"), true, "ok");
        }
        let ids: Vec<u64> = chat.blocks().iter().map(|block| block.id).collect();
        for index in 0..ids.len() {
            let height = chat.estimate_for_test(index);
            chat.measure(ids[index], height);
        }
        chat.scroll = chat.max_scroll() * 0.45;
        let thought = ids[1];
        for anchor in [FoldAnchor::Top, FoldAnchor::Bottom] {
            chat.toggle_block_at(thought, anchor);
            chat.toggle_block_at(thought, anchor);
            let (start, end, shift) = chat.window();
            let used = chat.used_height(start, end);
            let top = BODY_PAD + shift;
            let bottom = top + used;
            assert!(
                top <= 0.5 && bottom >= chat.pane_h - 0.5,
                "锚点 {anchor:?} 下视窗留白了：顶 {top:.0}，底 {bottom:.0}，视窗 {:.0}",
                chat.pane_h
            );
        }
    }

    /// 折叠后钉的是被点块自己的屏幕位置：视窗下面那些从没露过面的块，
    /// 估高怎么变都不该把这块顶走、也不该在视窗底部留白。
    ///
    /// 这条是「折叠后空白几秒才补上」的根因回归：旧算法从内容末尾往回累，
    /// 视窗位置取决于下面未测量块的总估高；这里故意只量到被折叠的思考段，
    /// 下面的工具卡全保持估高，再一次性把它们改成很高的实测值。
    #[test]
    fn fold_anchor_ignores_unmeasured_blocks_below() {
        let mut chat = Chat::new();
        chat.pane_h = 480.0;
        chat.pane = (0.0, 120.0, 1000.0, 480.0);
        chat.push_user("先看这段推理");
        chat.push_thinking(
            &(1..=100)
                .map(|n| format!("第 {n} 行推理，长度够折几行。"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let thought = chat.blocks().last().expect("思考块").id;
        for round in 0..12 {
            chat.tool_started(&format!("c{round}"), "bash", json!({ "command": "ls" }));
            chat.tool_finished(&format!("c{round}"), true, "ok");
        }
        let thought_index = chat
            .blocks()
            .iter()
            .position(|block| block.id == thought)
            .expect("找得到折叠块");
        chat.scroll = 500.0;
        // 窗口坐标 140 = 对话区顶 120 + 20：折叠后这一块的顶边必须还在 20。
        chat.toggle_block_at_screen(thought, FoldAnchor::Top, 140.0);
        assert!(chat.view_anchor_active(), "带屏幕位置的折叠要立锚点");

        let (start, end, shift) = chat.window();
        let top = shift + BODY_PAD + chat.used_height(start, thought_index);
        let body_top = shift + BODY_PAD;
        let used = chat.used_height(start, end);
        assert!(
            (top - 20.0).abs() < 0.5,
            "折叠块顶边跑到 {top:.1}，该留在 20"
        );
        assert!(
            body_top <= 0.5 && body_top + used >= chat.pane_h - 0.5,
            "锚点取窗口没盖住视窗：顶 {body_top:.1}，底 {:.1}，视窗 {:.0}",
            body_top + used,
            chat.pane_h
        );

        // 视窗下面的块从估高改成很大的实测值：锚点块的顶边不能被它们顶走。
        let ids: Vec<u64> = chat.blocks().iter().map(|block| block.id).collect();
        let before_shift = shift;
        for id in ids.iter().skip(thought_index + 1) {
            chat.measure(*id, 900.0);
        }
        let (start, end, shift) = chat.window();
        let top = shift + BODY_PAD + chat.used_height(start, thought_index);
        let body_top = shift + BODY_PAD;
        assert!(
            (shift - before_shift).abs() < 0.01,
            "下面块的估高变化挪动了锚点：{before_shift:.1} → {shift:.1}"
        );
        assert!(
            (top - 20.0).abs() < 0.5,
            "下面块的估高变化把折叠块顶边挪到 {top:.1}"
        );
        assert!(
            body_top + chat.used_height(start, end) >= chat.pane_h - 0.5,
            "视窗底部又空出来了"
        );
    }

    /// 点击折叠块正文下半截（钉底边）也不能把整段正文推出视窗：
    /// 长块展开 / 收起时，底边钉住会让块顶跑到视窗之外，取窗口必须从块顶
    /// 往上补到视窗上沿，不能只从锚点往下铺。
    #[test]
    fn screen_fold_bottom_anchor_still_covers_the_viewport() {
        let mut chat = Chat::new();
        chat.pane_h = 660.0;
        chat.pane = (0.0, 80.0, 1000.0, 660.0);
        chat.push_user("看这段推理");
        chat.push_thinking(
            &(1..=431)
                .map(|n| format!("第 {n} 行推理，长度够它折成好几行。"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let thought = chat.blocks().last().expect("思考块").id;
        for round in 0..12 {
            chat.tool_started(&format!("c{round}"), "bash", json!({ "command": "ls" }));
            chat.tool_finished(&format!("c{round}"), true, "ok");
        }
        let ids: Vec<u64> = chat.blocks().iter().map(|block| block.id).collect();
        for index in 0..ids.len() {
            let height = chat.estimate_for_test(index);
            chat.measure(ids[index], height);
        }
        chat.scroll = chat.max_scroll() * 0.45;
        // 点在块顶下方 300px 的正文下半截：走 Bottom 锚点。
        let pointer_y = 80.0 + 300.0;
        chat.toggle_block_at_screen(thought, FoldAnchor::Bottom, pointer_y);
        assert!(chat.view_anchor_active(), "带屏幕位置的折叠要立锚点");
        let (start, end, shift) = chat.window();
        let top = shift + BODY_PAD;
        let bottom = top + chat.used_height(start, end);
        assert!(
            top <= 0.5 && bottom >= chat.pane_h - 0.5,
            "钉底边取窗口没盖住视窗：顶 {top:.1}，底 {bottom:.1}，视窗 {:.0}，块 {start}..{end}",
            chat.pane_h
        );

        // 再点一次收起：长块从展开高度缩回几行，钉底边会把块顶推到视窗下面；
        // 这时必须自动退回普通滚动，不能整段会话都消失。
        chat.toggle_block_at_screen(thought, FoldAnchor::Bottom, pointer_y);
        let (start, end, shift) = chat.window();
        let top = shift + BODY_PAD;
        let bottom = top + chat.used_height(start, end);
        assert!(
            top <= BODY_PAD + 0.5 && bottom >= chat.pane_h - 0.5,
            "收起后取窗口没盖住视窗：顶 {top:.1}，底 {bottom:.1}，视窗 {:.0}，块 {start}..{end}",
            chat.pane_h
        );
    }

    /// 从正文底部展开一段比视窗高很多倍的思考：块顶会被钉到视窗上方很远，
    /// 但正文仍然必须真的画出来。之前整段会话消失，就是这条路径把绘制区推到了视窗外。
    #[test]
    fn a_tall_thought_expanded_from_its_bottom_keeps_the_block_visible() {
        let mut chat = Chat::new();
        chat.pane_h = 660.0;
        chat.pane = (0.0, 80.0, 1000.0, 660.0);
        chat.push_user("看这段推理");
        chat.push_thinking(
            &(1..=431)
                .map(|n| format!("第 {n} 行推理，长度够它折成好几行。"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let thought = chat.blocks().last().expect("思考块").id;
        for round in 0..12 {
            chat.tool_started(&format!("c{round}"), "bash", json!({ "command": "ls" }));
            chat.tool_finished(&format!("c{round}"), true, "ok");
        }
        let ids: Vec<u64> = chat.blocks().iter().map(|block| block.id).collect();
        for index in 0..ids.len() {
            let height = chat.estimate_for_test(index);
            chat.measure(ids[index], height);
        }
        chat.scroll = chat.max_scroll() * 0.45;
        let index = chat
            .blocks()
            .iter()
            .position(|block| block.id == thought)
            .expect("思考块下标");
        // 和 chatview 的取法一致：当前帧的块顶 = 对话区顶 + shift + 内边距 + 窗口内前面块高。
        let (start, _, shift) = chat.window();
        let screen_top = chat.pane.1 + shift + BODY_PAD + chat.used_height(start, index);
        chat.toggle_block_at_screen(thought, FoldAnchor::Bottom, screen_top);

        // 展开后的块顶已经跑到视窗上方很远，再从它的真实块顶点击收起。
        let (start, _, shift) = chat.window();
        let screen_top = chat.pane.1 + shift + BODY_PAD + chat.used_height(start, index);
        assert!(
            screen_top < chat.pane.1,
            "展开后长块顶该在视窗上方，实际屏顶 {screen_top:.1}"
        );
        chat.toggle_block_at_screen(thought, FoldAnchor::Bottom, screen_top);
        let (start, end, shift) = chat.window();
        let top = shift + BODY_PAD;
        let bottom = top + chat.used_height(start, end);
        assert!(
            top <= BODY_PAD + 0.5 && bottom >= chat.pane_h - 0.5,
            "收起后没盖住视窗：顶 {top:.1}，底 {bottom:.1}，视窗 {:.0}，块 {start}..{end}",
            chat.pane_h
        );
    }

    /// 视窗从会话中间开始（上面还有几十块）时，折叠锚点必须用窗口内的局部坐标。
    /// 旧实现拿整篇内容的绝对块顶算 `shift`，正文列却只排 `start..end`，
    /// 两者差了一个 `tops[start]`，点展开就会整段跳到底部。
    #[test]
    fn fold_anchor_uses_local_window_when_the_window_starts_above() {
        let mut chat = Chat::new();
        chat.pane_h = 560.0;
        chat.pane = (0.0, 80.0, 900.0, 560.0);
        for index in 0..40 {
            chat.push_assistant(&format!("上方第 {index} 段正文，占住视窗上面的位置。"));
        }
        chat.push_thinking(
            &(1..=431)
                .map(|n| format!("第 {n} 行推理，长度够它折成好几行。"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let thought = chat.blocks().last().expect("思考块").id;
        let thought_index = chat.blocks().len() - 1;
        let ids: Vec<u64> = chat.blocks().iter().map(|block| block.id).collect();
        for index in 0..ids.len() {
            let height = chat.estimate_for_test(index);
            chat.measure(ids[index], height);
        }
        chat.scroll = 0.0;
        let (start, _, shift) = chat.window();
        assert!(start > 0, "测试材料要让窗口从中间开始，实际 start={start}");
        let old_height = chat.used_height(thought_index, thought_index + 1);
        let screen_top =
            chat.pane.1 + shift + BODY_PAD + chat.used_height(start, thought_index);
        let expected_bottom = screen_top + old_height;
        chat.toggle_block_at_screen(thought, FoldAnchor::Bottom, screen_top);

        let (start, _, shift) = chat.window();
        let actual_top = shift + BODY_PAD + chat.used_height(start, thought_index);
        let thought_height = chat.used_height(thought_index, thought_index + 1);
        assert!(
            (chat.pane.1 + actual_top + thought_height - expected_bottom).abs() < 0.5,
            "展开后块底跑到 {:.1}，点击位置在 {expected_bottom:.1}",
            chat.pane.1 + actual_top + thought_height
        );
        assert!(
            actual_top < chat.pane_h && actual_top + thought_height > 0.0,
            "展开后的长块整块落在视窗外：顶 {actual_top:.1}，高 {thought_height:.1}"
        );

        // 再收起：块下方没有足够正文撑满视窗，不能继续钉在旧位置留一大片空白，
        // 应该回到最新，让最后一块贴着视窗底。
        chat.toggle_block_at_screen(
            thought,
            FoldAnchor::Bottom,
            chat.pane.1 + actual_top + thought_height - 8.0,
        );
        let _ = chat.window();
        assert!(!chat.view_anchor_active(), "末尾收起后不该还留着锚点");
        assert!(chat.scroll <= 0.01, "末尾收起后应回到最新，实际滚轮 {:.1}", chat.scroll);
    }

    /// 长块只露一截时，绘制侧量到的 `Response::rect().h` 可能只是被视窗裁过的
    /// 可见高度。把它写回缓存，下一帧的锚点就会把整块正文判到视窗外——所以这种
    /// 明显小于真实高度的测量值必须丢掉。
    #[test]
    fn a_clipped_measurement_does_not_shrink_a_tall_block() {
        let mut chat = Chat::new();
        chat.pane_h = 660.0;
        chat.push_thinking(
            &(1..=431)
                .map(|n| format!("第 {n} 行推理，长度够它折成好几行。"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let thought = chat.blocks().last().expect("思考块").id;
        chat.toggle_block(thought);
        let before = chat.height_of(0);
        assert!(before > chat.pane_h * 3.0, "测试材料该远高于一屏");
        chat.measure_at(0, thought, chat.pane_h * 0.8);
        let after = chat.height_of(0);
        assert!(
            (after - before).abs() < 0.01,
            "被裁过的测量值把长块从 {before:.0} 缩到了 {after:.0}"
        );
    }

    /// 估高与绘制侧实测必须同口径：块容器自己带 `pt(GAP)`，实测高度含这 12px。
    /// 少算这一截时，工具每推一行输出、缓存从「实测（含间距）」退回「估高（不含）」，
    /// 整列就矮一行，下一帧量到又长回来——运行时一帧一行地上下抽，就是它。
    #[test]
    fn estimated_tool_height_includes_the_block_gap() {
        let mut chat = Chat::new();
        chat.tool_started("c1", "bash", json!({ "command": "ls" }));
        chat.tool_output("c1", None, "a\nb\nc");
        let width = chat.text_width(0);
        let body = {
            let tool = chat.blocks()[0].tool.as_ref().unwrap();
            crate::toolcard::card_height(&crate::toolcard::card(tool), width)
        };
        let height = chat.height_of(0);
        assert!(
            (height - (GAP + body)).abs() < 0.01,
            "估高 {height:.0} 该是卡片 {body:.0} 加上块间距 {GAP}"
        );
    }

    /// 工具卡铺满整个正文列，估高折行要按实际宽度算：宽窗里按气泡上限（760）
    /// 估会把长输出多折出几行，工具每推一段输出整列就往上跳。
    #[test]
    fn tool_estimate_wraps_at_the_full_body_width() {
        let mut chat = Chat::new();
        chat.tool_started("c1", "bash", json!({ "command": "ls" }));
        chat.tool_output("c1", None, &"x".repeat(400));
        let narrow = {
            let tool = chat.blocks()[0].tool.as_ref().unwrap();
            crate::toolcard::card_height(&crate::toolcard::card(tool), 760.0)
        };
        let wide = {
            let tool = chat.blocks()[0].tool.as_ref().unwrap();
            crate::toolcard::card_height(&crate::toolcard::card(tool), 1360.0)
        };
        assert!(
            narrow > wide + 1.0,
            "测试材料该在两种宽度下折出不同行数：{narrow:.0} vs {wide:.0}"
        );
        // 默认 760 宽先估一遍，缓存里记的是这个宽度。
        let narrow_height = chat.height_of(0);
        assert!(
            (narrow_height - (GAP + narrow)).abs() < 0.01,
            "窄窗估高 {narrow_height:.0} 该按 760 折行（卡片 {narrow:.0}）"
        );
        // 窗口 1400px：正文列 1360，但气泡上限仍是 760，工具卡得按 1360 重估。
        chat.set_layout_width(1400.0);
        assert_eq!(chat.text_width(0), 1360.0, "工具卡该按整个正文列折行");
        let height = chat.height_of(0);
        assert!(height < narrow_height, "宽窗里同一行输出不该折得更高");
        assert!(
            (height - (GAP + wide)).abs() < 0.01,
            "宽窗估高 {height:.0} 该按 1360 折行（卡片 {wide:.0}）"
        );
    }

    /// 工具运行中每次输出都会换版本：不管这一帧用的是估高还是上一帧的实测高，
    /// 排出来的内容底都要正好落在视窗底。差一截的话，贴底看输出时整列会上下抽。
    #[test]
    fn streaming_tool_output_keeps_the_bottom_anchored() {
        let mut chat = Chat::new();
        chat.pane_h = 360.0;
        let filler = chat.push(Kind::Assistant, "垫底的一段正文");
        chat.measure(filler, 420.0);
        chat.tool_call_started("c1", "bash");
        chat.tool_arguments("c1", "{\"command\":\"seq 1 40\"}");
        chat.tool_started("c1", "bash", json!({ "command": "seq 1 40" }));

        let mut output = String::new();
        for line in 1..=12 {
            output.push_str(&format!("第 {line} 行输出\n"));
            chat.tool_output("c1", None, &output);

            // 这一帧排整列用的位移。工具刚换版本，这里拿到的还是估高。
            let (start, end, shift) = chat.window();
            // 绘制侧：工具卡的实测高度就是卡片高度加上块间距（`toolcard` 的测试保证
            // 估高等于画出来的卡片高），正文块沿用上一步记下的实测。
            let mut drawn = 0.0;
            for index in start..end {
                let width = chat.text_width(index);
                let card = chat.blocks()[index]
                    .tool
                    .as_ref()
                    .map(crate::toolcard::card);
                let height = match card {
                    Some(card) => GAP + crate::toolcard::card_height(&card, width),
                    None => chat.height_of(index),
                };
                let id = chat.blocks()[index].id;
                chat.measure_at(index, id, height);
                drawn += height;
            }
            let bottom = shift + BODY_PAD + drawn + BODY_PAD;
            assert!(
                (bottom - chat.pane_h).abs() < 1.0,
                "第 {line} 行输出时内容底落在 {bottom:.0}，不在视窗底 {:.0}",
                chat.pane_h
            );

            // 没有新输出的一帧：缓存的都是实测高，内容底同样不能动。
            let (start, end, shift) = chat.window();
            let drawn: f32 = (start..end).map(|i| chat.height_of(i)).sum();
            let bottom = shift + BODY_PAD + drawn + BODY_PAD;
            assert!(
                (bottom - chat.pane_h).abs() < 1.0,
                "第 {line} 行输出后静置一帧，内容底落在 {bottom:.0}"
            );
        }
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
        for fraction in [0.0, 0.5, 1.0] {
            chat.scroll = chat.max_scroll() * fraction;
            chat.height_calls = 0;
            let (start, end, _) = chat.window();
            assert_eq!(chat.height_calls, end - start);
            assert!(end - start <= 4, "一屏 240px 只装得下两块：{start}..{end}");
            assert!(
                chat.height_calls <= 8,
                "窗口 {start}..{end} 问了 {} 次块高，该只走可见那几块",
                chat.height_calls
            );
        }
    }

    #[test]
    fn window_keeps_the_last_visible_pixels_above_bottom_padding() {
        let mut chat = Chat::new();
        chat.pane_h = 220.0;
        for _ in 0..10 {
            let id = chat.push(Kind::Assistant, "一段");
            chat.measure(id, 100.0);
        }
        chat.scroll_by(110.0);
        let (start, end, shift) = chat.window();
        assert_eq!(end, 10, "最末一块还有 10px 在视窗内");
        assert_eq!(chat.block_top_in_view(start, 9, shift), Some(210.0));
    }

    #[test]
    fn streaming_keeps_history_in_place_until_the_user_returns_to_latest() {
        let mut chat = Chat::new();
        chat.pane_h = 240.0;
        for _ in 0..100 {
            chat.push_assistant("历史消息");
        }
        chat.scroll_by(1200.0);
        let before = chat.window();
        chat.append_delta("开始回复");
        assert_eq!(chat.window(), before);
        chat.append_reasoning("稍后到达的思考");
        chat.append_delta(&"\n继续".repeat(100));
        assert_eq!(chat.window(), before);
        chat.tool_started("c", "bash", json!({"command":"ls"}));
        chat.tool_finished("c", true, "输出");
        assert_eq!(chat.window(), before);
        chat.push_user("下一条");
        chat.append_delta("新回复");
        assert_eq!(chat.window().1, chat.blocks.len());
        assert_eq!(chat.scroll, 0.0);
    }

    #[test]
    fn adopting_a_wide_layout_preserves_the_tool_column_width() {
        let mut original = Chat::new();
        original.set_layout_width(1240.0);
        let mut preview = Chat::new();
        preview.adopt_layout(&original);
        preview.tool_started("c", "bash", json!({"command":"ls"}));
        assert_eq!(preview.text_width(0), 1240.0 - 2.0 * BODY_PAD);
    }

    #[test]
    fn already_loaded_preview_can_correct_tall_messages_after_resizing() {
        let mut original = Chat::new();
        original.set_layout_width(380.0);
        let mut preview = Chat::new();
        let id = preview.push(Kind::Assistant, "长回复".repeat(200));
        preview.measure(id, 520.0);
        preview.adopt_layout(&original);
        assert!(preview.content_height() > 800.0);
        assert!(preview.reconcile_window_height(0, 1, 830.0));
        assert!((preview.content_height() - 830.0).abs() < 0.1);
    }

    #[test]
    fn wheel_motion_runs_once_per_frame_and_stops_on_reversal_or_jump() {
        let mut chat = Chat::new();
        chat.push_assistant(&"内容\n".repeat(100));
        let at = Duration::from_millis;
        assert!(chat.wheel_frame(40.0, at(0), true));
        let first = chat.scroll;
        assert!(first > 0.0 && first < 40.0);
        assert!(chat.wheel_frame(0.0, at(0), true));
        assert_eq!(chat.scroll, first);
        assert!(chat.wheel_frame(40.0, at(16), true));
        assert!(chat.scroll > first && chat.scroll < 80.0);
        assert!(!chat.wheel_frame(0.0, at(200), true));
        assert!((chat.scroll - 80.0).abs() < 0.01);
        assert!(chat.wheel_frame(40.0, at(210), true));
        let before_reverse = chat.scroll;
        assert!(chat.wheel_frame(-40.0, at(226), true));
        assert!(chat.scroll < before_reverse);
        assert!(!chat.wheel_frame(-2.5, at(230), true));
        assert!((chat.scroll - 77.5).abs() < 0.01);
        assert!(chat.wheel_frame(40.0, at(240), true));
        chat.to_latest();
        assert!(!chat.wheel_frame(0.0, at(260), true));
        assert_eq!(chat.scroll, 0.0);
        assert!(!chat.wheel_frame(40.0, at(270), false));
        assert_eq!(chat.scroll, 40.0);
        assert!(!chat.wheel_frame(-40.0, at(280), true));
        assert_eq!(chat.scroll, 0.0);
    }

    #[test]
    fn indexed_window_covers_the_view_after_height_edits_and_middle_insertion() {
        let mut chat = Chat::new();
        chat.pane_h = 360.0;
        for n in 0..513 {
            let id = chat.push(Kind::Assistant, "历史");
            chat.measure_at(n, id, 46.0 + (n * 31 % 301) as f32);
        }
        chat.append_delta("回复");
        chat.append_reasoning(" ");
        chat.close_reasoning();
        chat.append_reasoning("补发的思考");
        for n in (0..513).step_by(17) {
            chat.measure_at(n, chat.blocks[n].id, 95.5);
        }
        let mut tops = vec![BODY_PAD];
        for n in 0..chat.blocks.len() {
            tops.push(tops[n] + chat.height_of(n));
        }
        let total = tops.last().unwrap() + BODY_PAD;
        assert_eq!(total, chat.content_height());
        for step in 0..=100 {
            chat.scroll = (total - chat.pane_h) * step as f32 / 100.0;
            let (start, end, shift) = chat.window();
            let y = total - chat.scroll - chat.pane_h;
            assert!((shift + BODY_PAD - (tops[start] - y)).abs() < 0.02);
            assert!(start == 0 || tops[start] <= y + 0.02);
            assert!(end == chat.blocks.len() || tops[end] >= y + chat.pane_h - 0.02);
        }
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

    /// 视窗下面多画一屏只该影响「画什么」，不该把可见内容挪走：
    /// 这是折叠后下方空白能当场补上、而不是等下一次鼠标事件的关键。
    #[test]
    fn overscan_covers_blocks_below_without_moving_the_viewport() {
        let mut chat = Chat::new();
        chat.pane_h = 200.0;
        for index in 0..12 {
            let id = chat.push(Kind::Assistant, format!("第 {index} 块"));
            chat.measure(id, 100.0);
        }
        chat.scroll_by(400.0);
        let (start, end, shift) = chat.window();
        assert!(start > 0 && end < 12, "该停在中间：{start}..{end}");

        chat.request_overscan();
        let (next_start, next_end, next_shift) = chat.window();
        assert_eq!(next_start, start, "预画不该改视窗上沿");
        assert!(next_end > end, "预画该把视窗下面那几块加进来");
        assert!(
            (next_shift - shift).abs() < 0.01,
            "预画前后可见内容的位置不该动：{shift} → {next_shift}"
        );
    }

    /// 正文列实际排出来比估高矮：未实测的块高要按实际高度收回来，会话底部才不会
    /// 留一截空白。反过来实际更高时也要补上，不能把最后一段裁掉。
    #[test]
    fn reconcile_pulls_the_window_to_its_real_height() {
        let mut chat = Chat::new();
        chat.pane_h = 240.0;
        for index in 0..4 {
            chat.push(Kind::Assistant, format!("第 {index} 段正文"));
        }
        let all = 0..chat.blocks().len();
        let before = chat.content_height();
        // 真实排版比估高矮 120px：整列总高必须当场跟着回落。
        assert!(chat.reconcile_window_height(0, chat.blocks().len(), before - 120.0));
        assert!(
            (chat.content_height() - (before - 120.0)).abs() < 0.5,
            "总高 {before:.1} 没有按实高收回：{}",
            chat.content_height()
        );

        // 再给一次同样的实际高度：已经对上了，不该反复改缓存（否则每帧都在抖）。
        assert!(!chat.reconcile_window_height(0, chat.blocks().len(), before - 120.0));

        // 实际排出来更高：也要补齐，否则会裁掉底下的正文。
        let taller = chat.content_height() + 80.0;
        assert!(chat.reconcile_window_height(0, chat.blocks().len(), taller));
        assert!((chat.content_height() - taller).abs() < 0.5);
        assert_eq!(all.len(), 4);
    }
}
