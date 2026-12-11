//! 对话区与输入区。
//!
//! 对话区自己管滚动：`Chat::window` 按实测块高挑出盖住视窗的那几块，整列再挪一个
//! `shift`。cpui 的滚动容器没有「贴底」接口，用它会丢掉「新消息永远在最下面」。

use cpui::{Color, FileDialog, IconName, Key, Place, Style, Ui};

use crate::attach::{self, Attachment, Kind};
use crate::chat::{Chat, BODY_PAD, GAP};
use crate::toolcard;
use crate::ui;

/// 子代理标签底部的一行：这页是只读的，发言回到主会话那格去。
///
/// 返回这一行实际占的高度：和输入区一样，对话区要靠它留位置（见 [`transcript`]）。
///
/// 不画输入区是有意的——子代理的回合不接人手发言，摆一个发不出去的输入框只会误导。
pub fn readonly_footer(ui: &mut Ui<'_>, running: bool) -> f32 {
    footer(
        ui,
        IconName::Terminal,
        "子代理会话 · 只读",
        if running { "生成中" } else { "已结束" },
        running,
    )
}

/// 生成中翻看别的会话时底部那一行：这一页是磁盘快照，回合结束后才真切过去。
///
/// 同样不画输入区：内核还在跑另一条会话的回合，这里发出去的话会落到它身上去。
pub fn preview_footer(ui: &mut Ui<'_>, title: &str) -> f32 {
    footer(
        ui,
        IconName::MessageCircle,
        &format!("{title} · 只读预览"),
        "回合结束后切过去",
        false,
    )
}

/// 只读页底部那一行：图标 + 说明 + 右侧状态（`accent` 为真时右边那截上强调色）。
fn footer(ui: &mut Ui<'_>, icon: IconName, label: &str, note: &str, accent: bool) -> f32 {
    let theme = ui.theme();
    let (_, row) = ui
        .row()
        .w_fill()
        .px(22)
        .py(12)
        .gap(8)
        .items_center()
        .children_with_response(|ui| {
            ui.icon(icon).size(13).text_color(theme.muted_foreground);
            ui.text(label).text_sm().text_color(theme.muted_foreground);
            ui.spacer();
            ui.text(note).text_sm().text_color(if accent {
                theme.accent
            } else {
                theme.muted_foreground
            });
        });
    row.rect().h
}

/// 对话区：只画盖住视窗的那几块，滚轮改变 `Chat::scroll`。
pub fn transcript(ui: &mut Ui<'_>, chat: &mut Chat, starting: bool) {
    // 这一帧动没动过滚动位置：滚动条要不要露出来看它（见 [`scrollbar`]）。
    let scroll_before = chat.scroll;
    // 滚轮：指针落在对话区里才算数（输入框、侧栏上的滚动不归这里管）。
    let (pane_x, pane_y, pane_w, pane_h) = chat.pane;
    let (wheel, pointer) = {
        let input = ui.input();
        (input.scroll, input.pointer)
    };
    // 工具卡与思考段的正文都铺在消息流里，没有自己的滚动框了：滚轮落在对话区里
    // 就只滚对话区，不会再出现「框吃一格、对话区吃一格」的双跳。
    if wheel != 0.0
        && pointer.is_some_and(|(x, y)| {
            x >= pane_x && x <= pane_x + pane_w && y >= pane_y && y <= pane_y + pane_h
        })
    {
        chat.scroll_by(-wheel);
    }
    // 流式输出还在往下长的时候，`scroll` 是「离底部多远」，所以视野会随着新内容往上走一截。
    // 这里不做自动补偿：块高是第一帧量出来的估值，补偿会跟着估值一起抖，
    // 反而不如让用户自己再滚一下稳。

    // 对话区拿这一列剩下的全部空间：`fill()` 在同一趟布局里就把高度定下来，
    // 输入区（本轮才量出来的）立刻从里面被扣掉，两者加起来永远正好一屏。
    //
    // 不能反过来按「上一帧的输入区高度」算一个 `max_h`：那样这个上限是上一帧的数，
    // 输入区这一帧一变高（候选菜单摊开、行数变化、附件预览展开）就先溢出窗口，
    // 下一帧才收回——一来一回就是输入区上下抽动。而且 `.fill()` 的纵向下限取的是
    // 子项上一帧的高度，配 `max_h` 会变成「只增不减」，让位永远慢一帧。
    //
    // 下限留着：窗口矮到装不下时，正文先保住几行，输入区仍在窗口里（整列会被撑出点
    // 溢出，但那是 `fill` 的既定行为，不叠抖动）。
    let pane_style = Style::column().fill().min_h(MIN_PANE_H).overflow_hidden();
    let (start, end, shift) = chat.window();
    let mut measured: Vec<(usize, u64, f32)> = Vec::new();
    let mut toggle: Option<u64> = None;
    let mut body_box = (0.0f32, 0.0f32);

    let pane = ui.container(pane_style).children_with_response(|ui| {
        // 空对话直接铺满整块：欢迎页/启动画面要居中，别被下面的贴底算盘挤成 0 高。
        if chat.is_empty() {
            ui.container(Style::column().fill().items_center().justify_center())
                .children(|ui| {
                    if starting {
                        splash(ui);
                    } else {
                        welcome(ui);
                    }
                });
            return;
        }
        // 视窗高度还没量到过（这一格第一次排）：这一帧只让外层容器量出高度，正文留到
        // 下一帧再画。否则先按默认的 600 排一屏、下一帧再挪到真实高度，就是开窗时
        // （窗口越矮越明显）那一下跳动。
        if !chat.laid_out {
            ui.request_repaint();
            return;
        }
        // 「回到最新」不画了：用户在自己的对话区里翻上去看一眼，往下滚到底就行；
        // 顶上那枚浮球反而一直挡着正文。发新消息会自己贴底（`Chat::push_user`）。
        //
        // 整列按 `shift` 挪：内容比视窗高时 `shift` 是负的，最新那块正好停在视窗底边；
        // 内容比视窗矮时是正的，整段贴着底部往下排（新消息永远在最下面）。
        //
        // 这里不能用 `fill()` + `justify_end()` 贴底：cpui 的 `fill()` 只是「至少撑满」，
        // 内容一多列就跟着长，列底跑到窗口下面去；`justify_end` 溢出时又是往下顶，
        // 反而把最新那块推得更远——「滑不到底」就是这么来的。
        let body = Style::column()
            .w_fill()
            .p(BODY_PAD)
            .offset(0.0, shift)
            // 视窗是裁剪容器，它会把子容器的高度压回自己的高度（clip 在主轴上忽略
            // 内容尺寸）。给一个天文数字的 max_h 顶住，正文列才按内容自然排高，
            // 量到的高度也才是真实的。
            .max_h(100_000.0);
        let (_, body_resp) = ui.container(body).children_with_response(|ui| {
            // 只画盖住视窗的那几块，靠 `ui.key(块 id)` 把 id 钉住。
            //
            // cpui 的 id 是「同一父容器里第几个 container」，上一帧的矩形也按 id 记：
            // 只画窗口内的那几块时，滚动一下第一块就从「第 3 块」变成「第 7 块」，
            // 量到的高度会串到别的块上，内容总高忽长忽短、滚动范围跟着乱跳。
            //
            // 以前是给每个不画的块塞一个 0 高空容器钉位置——块数一多，每帧都要把
            // 上千个节点重新建一遍，长会话滚起来就卡。`ui.key` 只换 id 的作用域、
            // 不建节点，id 由块自己的 id 派生，于是空壳可以全部省掉，每帧的节点数
            // 只跟视窗里那几块有关。
            //
            // 块表与渲染缓存一起借出：解析 / diff / 折行的结果按块版本缓存在 `chat` 里，
            // 滚动时同一块反复露出来也不用重算。
            let (blocks, visuals) = chat.blocks_and_visuals();
            for index in start..end {
                let block = &blocks[index];
                // 每块都自己带上间距（不加在窗口第一块之外的父容器 gap 上）：
                // 间距挂在容器内，块量出来的高度就与它在窗口里排第几个无关，
                // 滚动时不会再出现「同一块 44 一会 56」这种跳动。
                let style = Style::column().w_fill().pt(GAP);
                let (_, response) = ui.key(block.id, |ui| {
                    ui.container(style).children_with_response(|ui| {
                        let drawn = toolcard::draw(ui, block, visuals);
                        if let Some(id) = drawn.toggle {
                            toggle = Some(id);
                        }
                    })
                });
                measured.push((index, block.id, response.rect().h));
            }
        });
        let rect = body_resp.rect();
        body_box = (rect.y, rect.h);
    });

    // 视窗高度按外层容器算：正文列是自排高度的，拿它自己的高度当预算会互相追着涨。
    let rect = pane.1.rect();
    chat.pane = (rect.x, rect.y, rect.w, rect.h);
    // 布局收敛的中途会量到 0/1px 的瞬时高度，别拿它把视窗压塌（下一帧就恢复正常）。
    if rect.h > 1.0 {
        chat.pane_h = rect.h;
        chat.laid_out = true;
    }
    // 内容可能刚变短（估高被实测校准、工具卡收起）：把偏移夹回还能滚的范围。
    chat.settle();
    let bottom = body_box.0 + body_box.1;
    if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
        let most = chat.max_scroll();
        // 只在滚轮/翻窗/位移变化时写一行：滚动时一帧一行，翻回去能对得上账。
        crate::log::line(&format!(
            "对话区 {:.0}px，滚轮 {:.0}（偏移 {:.0} / 最多 {:.0}），可见块 {:?}，位移 {:.0}，正文顶 {:.0} 高 {:.0} 底 {:.0}，窗底 {:.0}，共 {} 块",
            chat.pane_h,
            wheel,
            chat.scroll,
            most,
            (start, end),
            shift,
            body_box.0,
            body_box.1,
            bottom,
            rect.y + rect.h,
            chat.blocks().len(),
        ));
    }
    for (index, id, height) in measured {
        chat.measure_at(index, id, height);
    }
    // 宽度以真正排出来的视窗为准，放在 `measure` 之后：这一帧量到的高度是按**旧**宽度
    // 排出来的，先按旧宽度记下来，再交给 `set_layout_width` 按新旧列数比例缩到新宽度。
    // 窄窗里同一段话折得更碎，块高跟着放大，下一帧的位移才不会按旧高度把正文压在一起；
    // 反过来先改宽度再记高度，就会把旧宽度的高度打上新宽度的标签，缩放反而把误差放大。
    chat.set_layout_width(rect.w);
    if let Some(id) = toggle {
        chat.toggle_block(id);
    }
    // 滚动条最后画：这一帧的块高、总高、位移都定下来了，拇指的位置和长度才对得上。
    scrollbar(ui, chat, (chat.scroll - scroll_before).abs() > 0.5);
}

/// 滚动条的宽度、离边距离、最短长度与「算摸到」的宽度（逻辑像素）。
const BAR_W: f32 = 6.0;
const BAR_INSET: f32 = 3.0;
const BAR_MIN: f32 = 28.0;
/// 条本身只有 6px，指针不用压得那么准。
const BAR_HIT: f32 = 12.0;
/// 滚动停下、指针离开之后，条还留多久再开始收。
const BAR_LINGER: f32 = 1.0;

/// 会话正文右侧的白色滚动条：滚一下就出现、指针搁在上面就一直显示，静默一秒后淡出。
///
/// cpui 自带的滚动条长在 `ui.scroll()` 里，而对话区是自己按偏移画的（见 [`transcript`]），
/// 所以这条得自己铺：`overlay` 画在正文之上，位置按视窗矩形推。淡入淡出交给 `ui.animate`，
/// 它按主题的动效时长缓动，过渡没走完自己会继续要帧。
///
/// 静默那一秒里没有别的帧进来，条就会一直挂着：所以「等到点」要单独在后台叫自己一次
/// （一段静默只排一次，见 `Chat::bar_wake`）。
fn scrollbar(ui: &mut Ui<'_>, chat: &mut Chat, scrolled: bool) {
    let (x, y, w, h) = chat.pane;
    let max = chat.max_scroll();
    // 还没按真实视窗排过、或者内容一屏装得下：没有条可画，把上一轮的账也清掉。
    if !chat.laid_out || max <= 0.5 || h <= 1.0 {
        chat.bar_seen = None;
        chat.bar_wake = None;
        return;
    }
    let now = ui.elapsed().as_secs_f32();
    let hovered = ui
        .pointer()
        .is_some_and(|(px, py)| px >= x + w - BAR_HIT && px <= x + w && py >= y && py <= y + h);
    if hovered || scrolled {
        chat.bar_seen = Some(now);
        // 重新露面了：上回排的那次唤醒不用再管。
        chat.bar_wake = None;
    }
    let lingering = chat.bar_seen.is_some_and(|at| now - at < BAR_LINGER);
    if lingering && !hovered && !scrolled {
        if chat.bar_wake.is_none() {
            let left = (BAR_LINGER - (now - chat.bar_seen.unwrap_or(now))).max(0.0);
            let waker = ui.waker();
            chat.bar_wake = Some(now + left);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs_f32(left));
                waker.wake();
            });
        }
    } else if chat.bar_wake.is_some_and(|at| now >= at) {
        chat.bar_wake = None;
    }
    let want = if hovered || scrolled || lingering {
        1.0
    } else {
        0.0
    };
    let alpha = ui.animate("chat-scrollbar", want);
    if alpha <= 0.01 {
        return;
    }
    let (top, len) = thumb(h, max, chat.scroll);
    let strength = if hovered { 0.9 } else { 0.65 };
    ui.overlay(Place::At(x + w - BAR_W - BAR_INSET, y + top))
        .w(BAR_W)
        .h(len)
        .bg(Color::hex(0xffffff).alpha(strength * alpha))
        .rounded(BAR_W / 2.0);
}

/// 拇指的上下位置与长度：视窗高 `h`、最多能滚 `max`、当前离底部 `scroll`。
///
/// 长度按「视窗 ÷ 内容」缩，最短留 [`BAR_MIN`]，不然几百屏的会话里会缩成一条缝。
fn thumb(h: f32, max: f32, scroll: f32) -> (f32, f32) {
    let track = (h - BAR_INSET * 2.0).max(1.0);
    let len = (track * h / (h + max)).clamp(BAR_MIN.min(track), track);
    // `scroll` 是「离底部多远」，拇指位置要从顶上算。
    let top = (track - len) * ((max - scroll) / max).clamp(0.0, 1.0);
    (BAR_INSET + top, len)
}

/// 空会话的欢迎页：块字 Logo + 四条上手提示。
///
/// Logo 与 TUI 逐字一致（字面量与摆法见 [`crate::logo`]），原来那枚图标瓦片加标题
/// 换成块字。块字整块居中、行内左对齐：外面的父容器是 `items_center`，块字内部的列
/// 自己管行首缩进，两者不能反。
fn welcome(ui: &mut Ui<'_>) {
    let theme = ui.theme();
    crate::logo::draw(ui, crate::logo::LOGO_SIZE);
    // Logo 与键位提示之间留一段：原来中间还有一句「Desktop Client · …」的自述，
    // 已经去掉，两个间隔并成一个。
    ui.container(Style::default().h(theme.spacing * 2.0));
    ui.column().gap(6).items_start().children(|ui| {
        for (key, hint) in [
            ("Enter", "发送，过程中继续输入会排队"),
            ("Shift+Enter", "换行（Ctrl+Enter 也行）"),
            ("/", "出命令候选：会话、审批、任务、设置都在里面"),
            ("Esc", "关弹层 → 取消当前回合 → 回对话页"),
        ] {
            ui.row().gap(8).items_center().children(|ui| {
                ui.kbd(key);
                ui.text(hint).text_sm().muted();
            });
        }
    });
}

/// 内核还没握手时的启动画面。
///
/// 块字与欢迎页同一份：握手通常只有一两帧，但从标题换成块字会闪一下「换了张脸」，
/// 索性两个状态都用块字，就绪后只是下面那行说明换成欢迎文案。
fn splash(ui: &mut Ui<'_>) {
    let theme = ui.theme();
    crate::logo::draw(ui, crate::logo::LOGO_SIZE);
    ui.container(Style::default().h(theme.spacing * 2.0));
    ui.text("正在连接内核… 依次装配配置、工具表与 MCP，就绪后这里换成欢迎页。")
        .text_sm()
        .muted();
}

/// 排队里的一条消息：正文一份（已展开粘贴占位符）+ 随它走的图片张数。
///
/// 图片本体是 base64，界面不重复持有；撤回时按张数提示，正文原样回到输入框。
pub struct QueuedLine {
    pub text: String,
    pub images: usize,
}

/// 排队预览条的一行摘要：首行、空白压成一个空格，图片张数缀在后面。
fn queue_line(item: &QueuedLine) -> String {
    let first = item.text.lines().next().unwrap_or("");
    let summary = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if item.images == 0 {
        summary
    } else {
        format!("{summary}（{} 张图）", item.images)
    }
}

/// 排队列表这一帧的展开状态：存在界面状态里，跨帧保持。
#[derive(Default)]
pub struct QueueState {
    /// 展开显示全部排队消息（超过一屏时才有意义）。
    pub expanded: bool,
    /// 下一帧把焦点交回编辑区。
    ///
    /// 撤回一条排队消息时置上：那时正文刚写回输入框、编辑区也换了 id（光标要落在末尾），
    /// 不主动要一次焦点，用户还得再点一下输入框才能接着改。
    pub refocus: bool,
}

/// 输入区这一帧的动作。命令只回填输入框，不替用户执行。
#[derive(Default)]
pub struct ComposerAction {
    /// 点了发送按钮。
    pub send: bool,
    /// 正在生成时点了圆钮（停止）。
    pub cancel: bool,
    /// 这一帧补全的命令名（只用于日志，输入框里已经写好了）。
    pub picked: Option<String>,
    /// 撤回第几条排队消息（下标）：调用方把它移出队列、内容回填进输入框。
    pub withdraw: Option<usize>,
    /// 排队列表点了「展开 / 收起」。
    pub toggle_queue: bool,
}

/// 命令候选菜单的状态。
///
/// 照 Codex 的 `CommandPopup` 做：`sel` 是键盘高亮的那一条，`closed` 记着「刚补全过
/// 或按过 Esc」——补全成 `/new` 之后候选还会命中，不压住就会立刻又摊开。
#[derive(Default)]
pub struct PaletteState {
    /// 当前显示的第一条。
    pub top: usize,
    /// 键盘高亮的那一条。
    pub sel: usize,
    /// 上一帧的输入内容，用来判断「输入变了」。
    pub query: String,
    /// 上一帧菜单的矩形（滚轮只在指针落进来时算数）。
    pub rect: (f32, f32, f32, f32),
    /// 用户刚选过或按 Esc 关掉：输入再变才重新弹。
    pub closed: bool,
    /// 这一帧 Enter 被菜单拿去补全了，`app::enter_submit` 看到就跳过发送。
    pub ate_enter: bool,
    /// 上一帧编辑区有没有焦点：输入框外框照它决定描边色与焦点光晕。外框的样式要在
    /// 画编辑区之前定下来，所以只能读上一帧的（差一帧看不出来）。
    pub focused: bool,
    /// 补全过一次就加一，编辑区的 id 跟着它走（见 `composer`）：cpui 没有「把光标挪到
    /// 行尾」的接口，光标按 id 记，换一个 id 就等于换一个光标——补全之后光标自然落到
    /// 新写进去的命令末尾，接着打参数不会插到命令中间去。
    pub caret_anchor: u64,
}

/// 一屏最多摆几条候选。
const PALETTE_ROWS: usize = 6;
/// 折叠时最多列几条排队消息（再多就点展开）。
const QUEUE_PREVIEW_ROWS: usize = 3;
/// 底行「＋」开的那个文件选择器：结果要等系统对话框关掉之后才回来，每帧按这个键问一次。
const ATTACH_DIALOG: &str = "composer-attach";
/// 对话区至少留这么高：窗口再矮也不能把输入区挤没，但正文也得留出几行的视野。
const MIN_PANE_H: f32 = 120.0;
/// 输入框最少 / 最多几行：内容多了往上长，到 10 行封顶。
const COMPOSER_MIN_ROWS: u32 = 2;
const COMPOSER_MAX_ROWS: u32 = 10;
/// 估折行用：一行大概放得下多少个半角字符。
const WRAP_COLS: usize = 78;

/// 显示宽度：中文按 2 格算，和 `render_md` 里的口径一致。
fn display_cols(line: &str) -> usize {
    line.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

/// 输入框这一帧该有几行：显式换行 + 按宽度估出来的折行，夹在 2–10 行。
fn composer_rows(text: &str) -> u32 {
    let mut rows = 0usize;
    for line in text.split('\n') {
        rows += 1 + display_cols(line).saturating_sub(1) / WRAP_COLS;
    }
    (rows as u32).clamp(COMPOSER_MIN_ROWS, COMPOSER_MAX_ROWS)
}

/// 附件名收短一点：芯片里放不下整条路径。
fn short_name(name: &str, limit: usize) -> String {
    if name.chars().count() <= limit {
        name.to_string()
    } else {
        let head: String = name.chars().take(limit).collect();
        format!("{head}…")
    }
}

/// 输入框里是否已经是这条命令：补全后 `app` 会补一个空格，末尾空白因此不算区别。
fn is_same_command(text: &str, name: &str) -> bool {
    text.trim() == name
}

/// 这一次输入算不算「用户改了字」：只差末尾空白（补全补的那个空格）不算。
fn input_changed(previous: &str, current: &str) -> bool {
    previous.trim_end() != current.trim_end()
}

/// 输入区：候选菜单 / 排队 / 附件芯片 / 输入框排成一列。
///
/// 版式照 Codex 客户端（桌面版 composer）抄：候选 popup 贴在输入框上沿，输入框是一张
/// 24px 圆角的浮起卡片（1px 描边 + 极淡投影），里面分两层——上面是正文编辑区，下面
/// 一条底行：左侧键位提示，右侧模型名、字数与发送键，发送键是一颗实心圆形上箭头，
/// 落在框内的右下角。输入框随内容长高（2–10 行），附件做成芯片排在框上方，
/// 不再一条一行地占掉半屏。
pub fn composer(
    ui: &mut Ui<'_>,
    text: &mut String,
    running: bool,
    queue: &[QueuedLine],
    queue_state: &mut QueueState,
    palette: &[(String, String)],
    attach: &mut Vec<Attachment>,
    palette_state: &mut PaletteState,
    model: &str,
) -> ComposerAction {
    let theme = ui.theme();
    let mut action = ComposerAction::default();
    palette_state.ate_enter = false;
    // 这一帧补全过一次（编辑区换了 id）：补完要把焦点交回编辑区。
    let mut refocus = false;

    // 底行「＋」选回来的文件：对话框是异步的，关掉之后某一帧才把路径交回来，
    // 所以每帧都要问一次（没开过就是空的），问到了按附件挂上、编号连号。
    for path in ui.file_dialog_result(ATTACH_DIALOG).unwrap_or(&[]).to_vec() {
        if attach::add(attach, path.clone()) {
            crate::log::line(&format!("附加文件：{}", path.display()));
        }
    }

    // 输入变了：候选回到第一条、重新摊开。
    //
    // 末尾空格的增删不算「变了」：补全之后 `app` 会补一个空格（`/rename ` 好接着打参数），
    // 那是补全的一部分，不是用户又敲了字。算成新输入的话，候选会立刻又摊开，下一次
    // Enter 又被当成补全吃掉——命令就永远发不出去。
    if input_changed(&palette_state.query, text) {
        palette_state.query = text.clone();
        palette_state.top = 0;
        palette_state.sel = 0;
        palette_state.closed = false;
    }
    let was_open = !palette.is_empty() && !palette_state.closed;

    // 键盘先给菜单。Codex 里 popup 也是先于输入框吃键；Esc 在 `app::shortcuts`
    // 里就处理掉了，这里只接 ↑↓ 和 Enter。
    if was_open {
        let (keys, shift) = {
            let input = ui.input();
            (input.keys.clone(), input.shift)
        };
        let last = palette.len() - 1;
        if keys.contains(&Key::Down) {
            palette_state.sel = (palette_state.sel + 1).min(last);
        }
        if keys.contains(&Key::Up) {
            palette_state.sel = palette_state.sel.saturating_sub(1);
        }
        // 上下键已经归菜单了，得从这一帧的输入里摘掉：多行 textarea 直接读 `input.keys`
        // 挪光标（↑↓ 是上一行 / 下一行），只把候选高亮挪了、光标照样会跳。
        if keys.contains(&Key::Up) || keys.contains(&Key::Down) {
            ui.take_keys(&[Key::Up, Key::Down]);
        }
        if keys.contains(&Key::Enter) && !shift {
            let name = palette[palette_state.sel.min(last)].0.as_str();
            // 输入框里已经是这条命令（补全后还带着那个空格）：这一下 Enter 是「发送 /
            // 执行」，不能拿去做一次没有变化的补全——那样只是把 Enter 吃掉，用户得按
            // 第二次才发得出去。放行给 `app::enter_submit`。
            if !is_same_command(text, name) {
                *text = name.to_string();
                palette_state.closed = true;
                palette_state.query = text.clone();
                palette_state.ate_enter = true;
                palette_state.caret_anchor += 1;
                action.picked = Some(name.to_string());
                // 换 id 就等于换光标，焦点也跟着掉：补完立刻交回编辑区。
                refocus = true;
            }
        }
    }
    // 补全这一帧就把菜单收掉：输入框里已经是完整命令，再摊着会显得没反应。
    let menu_open = !palette.is_empty() && !palette_state.closed;

    if menu_open {
        let last = palette.len() - 1;
        palette_state.sel = palette_state.sel.min(last);
        let max_top = palette.len().saturating_sub(PALETTE_ROWS);
        // 高亮跟着键盘走，滚出可视区就带着 `top` 一起挪。
        if palette_state.sel < palette_state.top {
            palette_state.top = palette_state.sel;
        }
        if palette_state.sel >= palette_state.top + PALETTE_ROWS {
            palette_state.top = palette_state.sel + 1 - PALETTE_ROWS;
        }
        palette_state.top = palette_state.top.min(max_top);
        // 滚轮：一格翻一条，指针要落在菜单矩形里（在输入框或对话区上滚不归这儿管）。
        {
            let (wheel, pointer) = {
                let input = ui.input();
                (input.scroll, input.pointer)
            };
            let (rx, ry, rw, rh) = palette_state.rect;
            if wheel.abs() >= 1.0
                && pointer.is_some_and(|(x, y)| x >= rx && x <= rx + rw && y >= ry && y <= ry + rh)
            {
                let steps = (wheel / 40.0).round() as i32;
                palette_state.top = if steps > 0 {
                    (palette_state.top + steps as usize).min(max_top)
                } else {
                    palette_state.top.saturating_sub((-steps) as usize)
                };
            }
        }
    }

    let mut drop_one: Option<usize> = None;
    // 编辑区的回执留着：底行被点一下也要把焦点交回输入框，不然框底下那一条
    // 点上去没反应（以前整块都是编辑区，现在底下多了一条）。
    let mut editor: Option<cpui::Response> = None;
    // 编辑区这一帧有没有焦点：卡片下一帧据此决定描边色与光晕。
    let mut focused_now = false;

    // 这一列里贴着输入卡片的都是**按需出现**的兄弟：候选菜单、排队提示、附件芯片。
    // cpui 的 id 是「同一父容器里第几个」，多出一个兄弟，后面所有控件的 id 就整体挪一格，
    // 焦点还挂在旧 id 上——打出 `/` 菜单一摊开，输入框立刻失焦，后面每个键都掉在地上。
    // 所以每个带条件的兄弟都套一层 `ui.key`：id 只由键算，与它在不在、排第几无关。
    ui.column()
        .w_fill()
        .p(16)
        .gap(8)
        .children_with_response(|ui| {
            // 候选菜单：贴着输入框上沿往上长，Codex 的 popup 也是压在 composer 上面。
            if menu_open {
                let (_, menu) = ui.key("palette", |ui| {
                    ui.container(
                        Style::column()
                            .w_fill()
                            .p(4)
                            .gap(2)
                            .bg(theme.surface)
                            .border(1, theme.border)
                            .rounded(14.0)
                            .shadow(16.0, 4.0, theme.foreground.alpha(0.10)),
                    )
                    .children_with_response(|ui| {
                        let top = palette_state.top;
                        for (offset, (name, hint)) in
                            palette.iter().skip(top).take(PALETTE_ROWS).enumerate()
                        {
                            let index = top + offset;
                            let selected = index == palette_state.sel;
                            let (_, row) = ui
                                .container(
                                    Style::row()
                                        .w_fill()
                                        .gap(10)
                                        .items_center()
                                        .px(10)
                                        .py(6)
                                        .rounded(9.0)
                                        .when(selected, |style| style.bg(theme.accent.alpha(0.14))),
                                )
                                .hover(|style| style.bg(theme.muted))
                                .children_with_response(|ui| {
                                    ui.icon(IconName::Terminal)
                                        .size(13)
                                        .text_color(if selected {
                                            theme.accent
                                        } else {
                                            theme.muted_foreground
                                        });
                                    ui.text(name.as_str()).text_size(12.5).text_color(
                                        if selected {
                                            theme.accent
                                        } else {
                                            theme.foreground
                                        },
                                    );
                                    ui.spacer();
                                    ui.text(hint.as_str()).text_size(11.0).muted().truncate();
                                });
                            if row.clicked() {
                                *text = name.clone();
                                palette_state.closed = true;
                                palette_state.query = text.clone();
                                palette_state.caret_anchor += 1;
                                action.picked = Some((*name).to_string());
                                // 鼠标点选也会把焦点落到菜单上：补完之后回车到输入框，
                                // 否则接着打参数时一个字都进不去。
                                refocus = true;
                            }
                        }
                        // 条数页脚放进菜单里：候选滚到头时这行还在，外面就不知道列表还有多长。
                        if palette.len() > PALETTE_ROWS {
                            ui.separator();
                            let first = palette_state.top + 1;
                            let last = (palette_state.top + PALETTE_ROWS).min(palette.len());
                            ui.container(Style::row().w_fill().px(10).py(4))
                                .children(|ui| {
                                    ui.text(format_args!(
                                        "{first}–{last} / {} 条 · 滚轮翻页",
                                        palette.len()
                                    ))
                                    .text_size(11.0)
                                    .muted();
                                });
                        }
                    })
                });
                let rect = menu.rect();
                palette_state.rect = (rect.x, rect.y, rect.w, rect.h);
            }

            // 排队：生成期间按 Enter 排下的消息，贴在输入框上方列出来。
            //
            // 只给一行摘要不够用——排了三条就只看得见第一条的开头，想改哪条都无从下手。
            // 这里照 TUI 的排队预览条：标题行给条数与展开/收起，每条一行摘要 + 行尾撤回键，
            // 撤回把消息连图片一起送回输入框重新编辑。折叠时只露前几条，再多就点开看。
            if !queue.is_empty() {
                ui.key("queue", |ui| {
                    ui.container(
                        Style::column()
                            .w_fill()
                            .gap(2)
                            .p(6)
                            .bg(theme.muted)
                            .rounded(10.0),
                    )
                    .children(|ui| {
                        let folded = !queue_state.expanded;
                        let shown = if folded {
                            queue.len().min(QUEUE_PREVIEW_ROWS)
                        } else {
                            queue.len()
                        };
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Timer)
                                .size(12)
                                .text_color(theme.muted_foreground);
                            ui.text(format_args!("{} 条排队", queue.len()))
                                .text_size(11.0)
                                .muted();
                            ui.spacer();
                            // 条数超过一屏才给展开/收起：两条的时候那个箭头没有意义。
                            if queue.len() > QUEUE_PREVIEW_ROWS {
                                let (icon, tip) = if folded {
                                    (IconName::ChevronDown, "展开全部排队消息")
                                } else {
                                    (IconName::ChevronUp, "收起排队消息")
                                };
                                if ui
                                    .button(tip)
                                    .icon(icon)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .tooltip(tip)
                                    .clicked()
                                {
                                    action.toggle_queue = true;
                                }
                            }
                        });
                        for (index, item) in queue.iter().enumerate().take(shown) {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.text(format_args!("{}.", index + 1))
                                    .text_size(11.0)
                                    .muted()
                                    .w(18.0);
                                ui.text(queue_line(item))
                                    .text_size(11.5)
                                    .truncate()
                                    .w_fill();
                                if ui
                                    .button("撤回这条排队消息")
                                    .icon(IconName::Edit)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .tooltip("撤回并重新编辑")
                                    .clicked()
                                {
                                    action.withdraw = Some(index);
                                }
                            });
                        }
                    });
                });
            }

            // 附件芯片：Codex 把附件做成输入框里的原子元素，这里排成一行行小芯片贴在框上方。
            if !attach.is_empty() {
                ui.key("attach", |ui| {
                    ui.flow().w_fill().gap(6).children(|ui| {
                        for item in attach.iter_mut() {
                            let is_image = item.kind == Kind::Image;
                            ui.row()
                                .gap(4)
                                .items_center()
                                .pl(8)
                                .pr(2)
                                .py(3)
                                .rounded(10.0)
                                .bg(theme.muted)
                                .children(|ui| {
                                    ui.icon(if is_image {
                                        IconName::FileImage
                                    } else {
                                        IconName::FileText
                                    })
                                    .size(12)
                                    .text_color(theme.muted_foreground);
                                    ui.text(format_args!(
                                        "#{} {}",
                                        item.index,
                                        short_name(&item.name, 18)
                                    ))
                                    .text_size(11.5);
                                    if is_image {
                                        let (icon, tip) = if item.open {
                                            (IconName::EyeOff, "收起预览")
                                        } else {
                                            (IconName::Eye, "预览图片")
                                        };
                                        if ui
                                            .button(tip)
                                            .icon(icon)
                                            .small()
                                            .ghost()
                                            .icon_only()
                                            .tooltip(tip)
                                            .clicked()
                                        {
                                            item.open = !item.open;
                                        }
                                    }
                                    if ui
                                        .button("移除")
                                        .icon(IconName::Close)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .tooltip("移除附件")
                                        .clicked()
                                    {
                                        drop_one = Some(item.index);
                                    }
                                });
                        }
                    });
                    if let Some(index) = drop_one {
                        attach.retain(|item| item.index != index);
                        // 编号要连号：删中间那条，后面的整体前移。
                        for (position, item) in attach.iter_mut().enumerate() {
                            item.index = position + 1;
                        }
                    }
                    // 预览放芯片下面：宽度还是整条输入区，尺寸收着点。
                    for item in attach.iter() {
                        if item.open {
                            attach::preview(ui, &item.path, 360.0, 200.0, false);
                        }
                    }
                });
            }

            // 输入框外框只有一张：24px 圆角的卡片自己画底色、1px 描边、焦点光晕与极淡投影，
            // `textarea` 只负责编辑。
            //
            // 以前这里让 textarea 自带的那圈框露出来（`theme.radius` 的小圆角 + 框外一圈焦点环），
            // 再拿色块去补它的下边框和两个圆角：结果上沿两角是小圆角的方肩，焦点光晕也只圈住
            // 上半截编辑区（框中间还横着一道线），和卡片 24px 圆角的下沿对不上。
            //
            // cpui 0.1 没有公开的「去掉输入框外框」接口，这里换个办法：把 textarea 装进一层
            // 「四周往外撑 1px 的裁剪容器」。它自己那圈 1px 描边和框外的焦点环都落在裁剪框之外，
            // 直接裁掉看不见了；卡片只在内侧留 1px，子元素铺不满边缘，描边不会被盖掉。
            // 圆角与光晕就只剩卡片这一层（`.rounded(24)` + `.focus_ring`）。
            let count = text.chars().count();
            // 空闲时不写提示：输入框里的占位文字已经把「/ 命令、拖文件」说完了，
            // 底行再铺一句只是重复。生成中与菜单打开时才需要键位说明。
            let hint = if menu_open {
                "↑↓ 选择 · Enter 补全 · Esc 关闭"
            } else if running {
                "Enter 入队 · Shift+Enter 换行 · Esc 中断"
            } else {
                ""
            };
            // 焦点要上一帧才知道：卡片（描边色、光晕）得在画编辑区之前就把样式定下来，
            // 差一帧看不出来。
            let focused = palette_state.focused;
            // 发送框的聚焦色单独一份：全局 accent 是蓝的（链接、主按钮、代码关键字都在用它），
            // 这里只把这张卡片的描边和光晕换成淡黄，主题不动，其它地方该蓝的还是蓝。
            let glow = Color::hex(0xf0dc9a);
            let edge = if running {
                // 生成中也用这套暖色，只压淡一些：描边仍归“这张卡片”自己的色系，
                // 不然聚焦时会出现黄光晕套一圈蓝描边。
                glow.alpha(0.55)
            } else if focused {
                glow
            } else {
                theme.border
            };
            ui.container(
                Style::default()
                    .w_fill()
                    // 6px 是卡片的内边距；编辑区那层裁剪框还要再往里让 3px（见下面），
                    // 才能躲开 24px 圆弧、不把描边啃出缺口。
                    .p(6)
                    .bg(theme.surface)
                    .border(1, edge)
                    .rounded(24.0)
                    // 焦点光晕跟着卡片的外形走：整块输入区一圈，而不是只圈住编辑区。
                    // 宽度照 `focus_ring` 的 3px、跟随 24px 圆角，透明度自己定：主题那档是
                    // accent 的 40%，同样的比例用在淡黄上叠着近黑底会发灰发闷，看不出是黄的。
                    .when(focused, |style| style.ring(3.0, glow.alpha(0.72)))
                    // 卡片的那层浮起：模糊 14、下移 2，颜色直接吃主题里的 shadow
                    // （浅色下是 7% 黑，深色下更淡），只把描边从背景里托出来。
                    .shadow(14.0, 2.0, theme.shadow),
            )
            .children(|ui| {
                // 行数得在借出 `text` 之前算好：`textarea` 拿着 `&mut String`，链上再借一次会撞车。
                let rows = composer_rows(text);
                ui.stack().w_fill().children(|ui| {
                    // 编辑区：这层裁剪容器用 -6 的内边距把自己四周撑大，textarea 于是比裁剪框
                    // 大一圈，它自带的 1px 描边（画在矩形内侧）、焦点环和 8px 圆角弧全落在裁剪
                    // 边界之外，一起裁掉。`max_h` 是为了让这层按内容量高：裁剪容器默认不参考
                    // 内容高度，不给上限会塌成 0。
                    //
                    // 外面再套一层 3px：裁剪框的四个角是直角，贴着卡片 6px 内缩时 (6,6) 这一点
                    // 还落在 24px 弧线外侧，编辑区的底色就会把描边的左上弧啃出一个缺口，看上去
                    // 像圆角上鼓起一块。往里推到 9px 后整块都在弧线以内、碰不到描边；里层的 -6
                    // 再把 textarea 拉回原来的位置，字形与底行都不挪。
                    ui.container(Style::default().w_fill().p(3).max_h(4000.0))
                        .children(|ui| {
                            ui.container(
                                Style::column()
                                    .w_fill()
                                    .p(-6.0)
                                    .max_h(4000.0)
                                    .overflow_hidden(),
                            )
                            .children(|ui| {
                                // 编辑区挂在一个按 `caret_anchor` 变的键下：cpui 把光标按
                                // id 记，补全换了 id 就等于换了个全新的光标，落在文末。
                                let anchor = palette_state.caret_anchor;
                                ui.key(("editor", anchor), |ui| {
                                    editor = Some(
                                        ui.textarea(text)
                                            .multiline(rows)
                                            .placeholder(
                                                "问点什么…  / 命令 · 拖入文件或粘贴路径加附件",
                                            )
                                            .response(),
                                    );
                                });
                            });
                        });
                });
                focused_now = editor.as_ref().is_some_and(|editor| editor.focused());
                // 框内底行：左提示（有才画），右侧依次是模型名、字数与发送键。
                // 内边距照 Codex 收：左右 12/10、底 10，正好给 30px 的圆钮留出与卡片
                // 圆角相切的呼吸位，钮不会顶到描边上。
                let (_, footer) = ui
                    .row()
                    .w_fill()
                    .gap(8)
                    .items_center()
                    .pl(12)
                    .pr(10)
                    .pb(10)
                    .pt(2)
                    .children_with_response(|ui| {
                        // 「＋」：Codex composer 底行最左边那一颗，点开系统文件选择器，
                        // 选中的文件挂成附件。拖入、粘贴路径仍在，三条入口共用 `attach::add`。
                        if ui
                            .button("添加附件")
                            .icon(IconName::Plus)
                            .ghost()
                            .icon_only()
                            .tooltip("添加附件（也可拖入文件或粘贴路径）")
                            .clicked()
                        {
                            ui.show_file_dialog(
                                ATTACH_DIALOG,
                                FileDialog::open_files().title("选择要附加的文件"),
                            );
                        }
                        if !hint.is_empty() {
                            ui.text(hint).text_size(11.0).muted().truncate();
                        }
                        ui.spacer();
                        // 模型名放这里，是 Codex composer 底行右侧那一枚的等价物：
                        // 灰、小、不抢字，但一眼知道这条会发给谁。名字长了截断，
                        // 不能把右边的发送键挤出框外。
                        if !model.is_empty() {
                            ui.text(short_name(model, 24))
                                .text_size(11.0)
                                .muted()
                                .truncate();
                        }
                        if count > 0 {
                            ui.text(format_args!("{count} 字")).text_size(11.0).muted();
                        }
                        if ui::send_button(ui, running, !text.trim().is_empty()) {
                            if running {
                                action.cancel = true;
                            } else {
                                action.send = true;
                            }
                        }
                    });
                if footer.clicked() {
                    if let Some(editor) = editor.as_ref() {
                        ui.focus(editor);
                    }
                }
                // 记下编辑区这一帧有没有焦点：下一帧卡片照它决定描边色与光晕（`focused`）。
                palette_state.focused = focused_now;
            });
        });

    // 撤回过一条排队消息：正文刚写回输入框、编辑区也换了 id，把焦点交回去。
    if queue_state.refocus {
        queue_state.refocus = false;
        refocus = true;
    }

    // 临时：快照里要看焦点态（`OMNI_FOCUS_COMPOSER=1`），正式路径不看这个变量。
    if refocus || std::env::var_os("OMNI_FOCUS_COMPOSER").is_some() {
        if let Some(editor) = editor.as_ref() {
            ui.focus(editor);
        }
    }

    // 补全的那一下 Enter 会被 textarea 当换行写进正文；这里把尾巴上多出来的换行削掉，
    // 免得输入框里留一个空行（发送时虽会 trim，但看着像没补全干净）。
    if palette_state.ate_enter {
        while text.ends_with('\n') {
            text.pop();
        }
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 贴底时（`scroll == 0`）拇指要落在轨道最下面，翻到最早时要顶到轨道最上面。
    #[test]
    fn thumb_sits_at_the_bottom_when_pinned_to_the_end() {
        let (h, max) = (600.0, 2400.0);
        let (top, len) = thumb(h, max, 0.0);
        let track = h - BAR_INSET * 2.0;
        assert!(len >= BAR_MIN && len < track, "拇指该按比例缩短：{len}");
        let bottom = h - BAR_INSET;
        assert!(
            (top + len - bottom).abs() < 0.01,
            "贴底时拇指下沿要落在轨道底：{}",
            top + len
        );
    }

    #[test]
    fn thumb_reaches_the_top_when_scrolled_all_the_way_back() {
        let (h, max) = (600.0, 2400.0);
        let (top, _) = thumb(h, max, max);
        assert!((top - BAR_INSET).abs() < 0.01, "翻到最早时拇指要贴轨道顶");
    }

    /// 几百屏的会话里，拇指按比例缩下去就只有一两个像素了：留一个够抓的下限。
    #[test]
    fn thumb_keeps_a_handle_even_for_very_long_sessions() {
        let (_, len) = thumb(600.0, 600.0 * 400.0, 0.0);
        assert_eq!(len, BAR_MIN, "几百屏的会话里拇指也不该缩没");
    }

    /// 滚动条整条命：滚一下露出来、指针搁在上面不掉、离开静默一秒后淡出到看不见。
    ///
    /// 离屏跑帧，帧时间钉在 `input.time` 上（`ui.elapsed` 就是从它算的），所以这里的
    /// 「一秒」是算出来的，测试不用真睡。亮度量的是视窗右侧那条 6px 竖带。
    #[test]
    fn scrollbar_appears_on_wheel_and_fades_a_second_after_leaving() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::time::{Duration, Instant};

        struct Scene {
            chat: Chat,
        }

        impl App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.container(Style::column().w(600.0).h(400.0))
                    .children(|ui| transcript(ui, &mut self.chat, false));
            }
        }

        /// 竖带里最亮的那个像素（0–255）：白条压在深色底上，出现与否一量就知道。
        fn brightest(target: &Offscreen, x0: usize, x1: usize, y0: usize, y1: usize) -> u8 {
            let shot = target.snapshot();
            let width = shot.width as usize;
            let mut best = 0u32;
            for y in y0..y1 {
                for x in x0..x1 {
                    let pixel = shot.pixels[y * width + x];
                    let (r, g, b) = ((pixel >> 16) & 0xff, (pixel >> 8) & 0xff, pixel & 0xff);
                    best = best.max((r * 299 + g * 587 + b * 114) / 1000);
                }
            }
            best.min(255) as u8
        }

        let body = "滚动条要点亮的那一屏：这段正文够长，内容一定高过视窗。".repeat(40);
        let mut chat = Chat::new();
        for round in 0..8 {
            chat.push_user(&format!("第 {round} 问"));
            chat.push_assistant(&body);
        }

        let mut target = Offscreen::new(600.0, 400.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let epoch = Instant::now();
        let mut app = Scene { chat };
        // 每帧的「开机第几秒」自己定：动效与静默期都按这个走。
        let run = |ctx: &mut Context, app: &mut Scene, target: &mut Offscreen, at: f32| {
            ctx.input.time = Some(epoch + Duration::from_secs_f32(at));
            ctx.frame(target, app);
        };

        // 起帧：视窗高度和块高都要几帧才量准。
        for frame in 0..8 {
            run(&mut ctx, &mut app, &mut target, frame as f32 / 60.0);
        }
        let (px, py, pw, ph) = app.chat.pane;
        assert!(app.chat.max_scroll() > 500.0, "样张得够长才滚得动");
        let (x0, x1) = ((px + pw - 8.0) as usize, (px + pw) as usize);
        let (y0, y1) = (py as usize + 1, (py + ph) as usize - 1);

        let rest = brightest(&target, x0, x1, y0, y1);
        assert!(rest < 40, "不滚的时候不该有条：{rest}");

        // 滚一格（指针落在正文中间，往上翻）。
        let mut at = 8.0 / 60.0;
        ctx.input.pointer = Some((px + pw * 0.5, py + ph * 0.5));
        ctx.input.scroll = -240.0;
        run(&mut ctx, &mut app, &mut target, at);
        // 出来是淡入（主题动效 0.12 秒），走完再量满值。
        for _ in 0..4 {
            at += 0.03;
            run(&mut ctx, &mut app, &mut target, at);
        }
        let shown = brightest(&target, x0, x1, y0, y1);
        assert!(shown > 120, "滚一下就得露出来：{shown}");

        // 松手不动：静默一秒之内还挂着（指针也没压在条上）。
        for _ in 0..10 {
            at += 0.05;
            run(&mut ctx, &mut app, &mut target, at);
        }
        let kept = brightest(&target, x0, x1, y0, y1);
        assert!(kept > 120, "静默一秒内条不该消失：{kept}");

        // 指针挪到条上：不滚也一直显示，而且比平时更实（0.9 对 0.65）。
        ctx.input.pointer = Some((px + pw - 4.0, py + ph * 0.5));
        at += 0.05;
        run(&mut ctx, &mut app, &mut target, at);
        let hovered = brightest(&target, x0, x1, y0, y1);
        assert!(hovered > shown + 20, "压在条上要更实：{hovered} 对 {shown}");

        // 指针离开正文区域，一秒之后开始淡出。
        ctx.input.pointer = Some((10.0, 10.0));
        let mut series = Vec::new();
        for _ in 0..40 {
            at += 0.05;
            run(&mut ctx, &mut app, &mut target, at);
            series.push(brightest(&target, x0, x1, y0, y1));
        }
        assert!(
            series[17] > 120,
            "离开后快到一秒时还该在：{:?}",
            &series[..20]
        );
        assert!(
            *series.last().unwrap() < 40,
            "一秒之后要收干净：{:?}",
            &series[..]
        );
        assert!(
            series.windows(2).all(|pair| pair[1] <= pair[0] + 6),
            "淡出要是往下降，不能又亮回去：{series:?}"
        );
        let fading = series.iter().filter(|&&v| (40..120).contains(&v)).count();
        assert!(
            fading > 0,
            "要有中间那几帧，说明是淡出而不是一下子没：{series:?}"
        );
    }

    /// 排队摘要：只取首行、空白压成一个空格，带图的缀上张数。
    #[test]
    fn queue_summary_is_the_first_line_with_image_count() {
        let plain = QueuedLine {
            text: "把桌面端的排队列表理一遍\n第二行不显示".to_string(),
            images: 0,
        };
        assert_eq!(queue_line(&plain), "把桌面端的排队列表理一遍");

        let with_images = QueuedLine {
            text: "  中间   多空格  ".to_string(),
            images: 2,
        };
        assert_eq!(queue_line(&with_images), "中间 多空格（2 张图）");
    }

    /// 撤回过一条排队消息之后，编辑区要自己把焦点收回来、光标落在末尾。
    ///
    /// 撤回只把正文写回输入框；编辑区换了 id（光标跟着换到末尾），不主动要一次焦点，
    /// 用户还得再点一下输入框才能接着改——那正是「撤回了却改不动」的样子。
    #[test]
    fn withdrawing_a_queued_message_hands_the_focus_back() {
        struct Harness {
            text: String,
            palette: PaletteState,
            queue_state: QueueState,
        }

        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
                let queue = vec![QueuedLine {
                    text: "撤回我".to_string(),
                    images: 0,
                }];
                let mut attach = Vec::new();
                composer(
                    ui,
                    &mut self.text,
                    true,
                    &queue,
                    &mut self.queue_state,
                    &[],
                    &mut attach,
                    &mut self.palette,
                    "",
                );
            }
        }

        let mut target = cpui::Offscreen::new(700.0, 400.0, 1.0).unwrap();
        let mut context = cpui::Context::new(cpui::Theme::dark());
        let mut app = Harness {
            text: String::new(),
            palette: PaletteState::default(),
            queue_state: QueueState::default(),
        };
        context.frame(&mut target, &mut app);
        // 撤回：正文写回、编辑区换代、下一帧要焦点。
        app.text = "撤回我".to_string();
        app.palette.caret_anchor += 1;
        app.queue_state.refocus = true;
        context.frame(&mut target, &mut app);
        context.frame(&mut target, &mut app);
        assert!(!app.queue_state.refocus, "请求要在用掉之后清掉");

        // 焦点落在编辑区：接着打字应该接在末尾，而不是一个字都进不去。
        context.input.text = "！".to_string();
        context.frame(&mut target, &mut app);
        assert_eq!(app.text, "撤回我！", "撤回之后接着打，字要接在末尾");
    }

    /// 输入框按内容长高：空着两行，折行按显示宽度算，最多十行。
    #[test]
    fn composer_grows_with_wraps_and_stops_at_ten() {
        assert_eq!(composer_rows(""), COMPOSER_MIN_ROWS);
        assert_eq!(composer_rows("一行"), COMPOSER_MIN_ROWS);
        // 80 个汉字 = 160 格，按 78 格一行折成三行。
        assert_eq!(composer_rows(&"字".repeat(80)), 3);
        // 显式换行也算一行。
        assert_eq!(composer_rows("a\nb"), 2);
        // 再长也只到十行，剩下的交给输入框自己滚。
        assert_eq!(composer_rows(&"字".repeat(4000)), COMPOSER_MAX_ROWS);
    }

    /// 芯片里的文件名按字符数（不是字节）收短。
    #[test]
    fn attachment_names_are_shortened_by_chars() {
        assert_eq!(short_name("短名字", 4), "短名字");
        assert_eq!(short_name("一二三四五六", 4), "一二三四…");
    }

    /// 补全后补的那个空格不算「用户改了字」：否则候选立刻再摊开，第二次 Enter 又被
    /// 当成补全吃掉，斜杠命令要按两次才发得出去。
    #[test]
    fn the_space_added_after_completion_is_not_a_new_input() {
        assert!(!input_changed("/new", "/new "));
        assert!(!input_changed("/new ", "/new"));
        // 真的改了字就算。
        assert!(input_changed("/ne", "/new"));
        assert!(input_changed("/new", "/new t"));
    }

    /// 打出「/」把候选菜单摊开之后，输入框还能继续吃字。
    ///
    /// 菜单是输入卡片**前面**的一个兄弟容器：cpui 的 id 按「同一父容器里第几个」编，
    /// 卡片一挪位，里面的 textarea 就换了 id，焦点还挂在旧 id 上，后面每个键都掉在地上。
    #[test]
    fn typing_keeps_working_after_the_palette_opens() {
        struct Harness {
            text: String,
            palette: PaletteState,
        }

        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
                let palette = crate::commands::palette(&self.text, &[]);
                let mut attach: Vec<Attachment> = Vec::new();
                composer(
                    ui,
                    &mut self.text,
                    false,
                    &[],
                    &mut QueueState::default(),
                    &palette,
                    &mut attach,
                    &mut self.palette,
                    "",
                );
            }
        }

        let mut target = cpui::Offscreen::new(700.0, 320.0, 1.0).unwrap();
        let mut context = cpui::Context::new(cpui::Theme::dark());
        let mut app = Harness {
            text: String::new(),
            palette: PaletteState::default(),
        };
        // 点进输入框：位置取卡片正文那一行的中间。hot 按上一帧的矩形算，所以先空点一帧、
        // 再抬一帧，第三帧按下才落在 textarea 上。
        for press in [false, false, true] {
            context.input.pointer = Some((80.0, 45.0));
            context.input.pressed = press;
            context.input.down = press;
            context.frame(&mut target, &mut app);
        }
        context.input.pressed = false;
        context.input.down = false;
        context.frame(&mut target, &mut app);

        // 先打「/」，下一帧菜单才会摊开（候选是按上一帧的输入算的）。
        for typed in ["/", "n", "e", "w"] {
            context.input.text = typed.to_string();
            context.frame(&mut target, &mut app);
        }
        assert_eq!(app.text, "/new");
    }

    /// 菜单开着时 ↑↓ 归菜单：这一帧的输入里要摘掉，否则多行 textarea 也会拿它们挪光标
    /// ——候选在跳、光标也跟着跳到行首 / 行尾，看着就是「选一条、光标跑一下」。
    #[test]
    fn the_palette_takes_the_arrow_keys_from_the_editor() {
        struct Harness {
            text: String,
            palette: PaletteState,
            /// `composer` 跑完之后，这一帧还剩哪些键没被吃掉。
            left: Vec<cpui::Key>,
            before: Vec<cpui::Key>,
        }

        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
                // cpui 一帧可能重排多趟，第二趟起按键已经被 `end_frame` 清掉；只记「有键的那一趟」，
                // 否则记到的永远是空表。
                let had = ui.input().keys.clone();
                let palette = crate::commands::palette(&self.text, &[]);
                let mut attach: Vec<Attachment> = Vec::new();
                composer(
                    ui,
                    &mut self.text,
                    false,
                    &[],
                    &mut QueueState::default(),
                    &palette,
                    &mut attach,
                    &mut self.palette,
                    "",
                );
                if !had.is_empty() {
                    self.before = had;
                    self.left = ui.input().keys.clone();
                }
            }
        }

        let mut target = cpui::Offscreen::new(700.0, 320.0, 1.0).unwrap();
        let mut context = cpui::Context::new(cpui::Theme::dark());
        let mut app = Harness {
            text: "/".to_string(),
            palette: PaletteState::default(),
            left: Vec::new(),
            before: Vec::new(),
        };
        // 先跑一帧让菜单按「/」摊开、输入框拿到焦点。
        context.frame(&mut target, &mut app);
        assert!(!crate::commands::palette(&app.text, &[]).is_empty());

        // 菜单开着：↓ 只挪高亮，并从输入里摘掉。
        context.input.keys = vec![cpui::Key::Down];
        context.frame(&mut target, &mut app);
        assert_eq!(app.palette.sel, 1, "↓ 应把高亮挪到下一条");
        assert!(
            app.left.is_empty(),
            "菜单没把 ↓ 从这一帧的输入里摘掉：{:?}",
            app.left
        );

        // 菜单关掉之后 ↑↓ 仍归输入框（正常挪光标），不能被一直吞着。
        context.input.keys.clear();
        context.frame(&mut target, &mut app);
        app.palette.closed = true;
        context.input.keys = vec![cpui::Key::Down];
        context.frame(&mut target, &mut app);
        assert!(
            app.left.contains(&cpui::Key::Down),
            "菜单关着时 ↓ 该留给输入框（text={:?}, closed={}, before={:?}, left={:?}）",
            app.text,
            app.palette.closed,
            app.before,
            app.left
        );
    }

    /// 鼠标点一条候选补全之后，焦点要跟着回到输入框：接着打参数才写得进去。
    #[test]
    fn clicking_a_candidate_hands_the_focus_back() {
        struct Harness {
            text: String,
            palette: PaletteState,
        }

        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
                let palette = crate::commands::palette(&self.text, &[]);
                let mut attach: Vec<Attachment> = Vec::new();
                composer(
                    ui,
                    &mut self.text,
                    false,
                    &[],
                    &mut QueueState::default(),
                    &palette,
                    &mut attach,
                    &mut self.palette,
                    "",
                );
            }
        }

        let mut target = cpui::Offscreen::new(700.0, 320.0, 1.0).unwrap();
        let mut context = cpui::Context::new(cpui::Theme::dark());
        let mut app = Harness {
            text: String::new(),
            palette: PaletteState::default(),
        };
        for press in [false, false, true] {
            context.input.pointer = Some((80.0, 45.0));
            context.input.pressed = press;
            context.input.down = press;
            context.frame(&mut target, &mut app);
        }
        context.input.pressed = false;
        context.input.down = false;
        context.frame(&mut target, &mut app);
        // `/re` 只剩 `/rename` 一条，菜单第一行的位置也就是它。
        context.input.text = "/re".to_string();
        context.frame(&mut target, &mut app);
        let (x, y, _, _) = app.palette.rect;
        assert!(y > 0.0, "菜单没摊开");
        // 点第一行：坐标按上一帧的矩形算；按下与抬起各一帧才算一次点击。
        context.input.pointer = Some((x + 30.0, y + 15.0));
        context.input.pressed = true;
        context.input.down = true;
        context.frame(&mut target, &mut app);
        context.input.pressed = false;
        context.input.down = false;
        context.input.released = true;
        context.frame(&mut target, &mut app);
        context.input.released = false;
        assert_eq!(app.text, "/rename");
        // 补完之后接着打参数：焦点没回来就一个字都进不去。
        context.input.text = "标题".to_string();
        context.frame(&mut target, &mut app);
        assert_eq!(app.text, "/rename标题");
    }

    /// 键盘补全之后，光标落在命令末尾，接着打的参数接在后面而不是插进命令中间。
    #[test]
    fn keyboard_completion_leaves_the_caret_after_the_command() {
        struct Harness {
            text: String,
            palette: PaletteState,
        }

        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
                let palette = crate::commands::palette(&self.text, &[]);
                let mut attach: Vec<Attachment> = Vec::new();
                composer(
                    ui,
                    &mut self.text,
                    false,
                    &[],
                    &mut QueueState::default(),
                    &palette,
                    &mut attach,
                    &mut self.palette,
                    "",
                );
            }
        }

        let mut target = cpui::Offscreen::new(700.0, 320.0, 1.0).unwrap();
        let mut context = cpui::Context::new(cpui::Theme::dark());
        let mut app = Harness {
            text: String::new(),
            palette: PaletteState::default(),
        };
        for press in [false, false, true] {
            context.input.pointer = Some((80.0, 45.0));
            context.input.pressed = press;
            context.input.down = press;
            context.frame(&mut target, &mut app);
        }
        context.input.pressed = false;
        context.input.down = false;
        context.frame(&mut target, &mut app);
        context.input.text = "/re".to_string();
        context.frame(&mut target, &mut app);
        // Enter 交给菜单补全（`/re` 只剩 `/rename` 一条）。
        context.input.keys = vec![cpui::Key::Enter];
        context.frame(&mut target, &mut app);
        context.input.keys.clear();
        assert_eq!(app.text.trim_end(), "/rename");
        // 补完之后接着打参数。
        context.input.text = "标题".to_string();
        context.frame(&mut target, &mut app);
        assert_eq!(app.text.trim_end(), "/rename标题");
    }

    /// 输入框里已经是选中那条命令时，Enter 交给发送，不再做一次同名补全。
    #[test]
    fn enter_sends_when_the_input_already_is_the_command() {
        assert!(is_same_command("/new", "/new"));
        assert!(is_same_command("/new ", "/new"));
        assert!(is_same_command("  /rename  ", "/rename"));
        assert!(!is_same_command("/ne", "/new"));
    }

    /// 打命令的过程中输入区不许上下抽动：它得一直贴着窗口底边。
    ///
    /// 候选菜单排在输入卡片上面，条数一变（打出 `/` 摊开六条、输到 `/session` 只剩
    /// 一条）整张卡片的高度就跟着变。对话区若按「上一帧的输入区高度」留位置，这一帧
    /// 就先溢出窗口、下一帧才收回——一来一回正是抽搐。这里逐字符输入，每一帧都量
    /// 输入区的底边，它必须一直等于窗口高。
    #[test]
    fn composer_stays_pinned_to_the_bottom_while_typing_a_command() {
        struct Harness {
            text: String,
            palette: PaletteState,
            queue_state: QueueState,
            /// 每帧记一次输入区的底边。
            bottoms: Vec<f32>,
        }

        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
                let palette = crate::commands::palette(&self.text, &[]);
                let mut attach: Vec<Attachment> = Vec::new();
                let mut bottom = 0.0;
                ui.column().fill().children(|ui| {
                    // 长对话：正文比视窗高，对话区必须把位置让出来。
                    let mut chat = Chat::new();
                    chat.push_user("先前的一条消息");
                    chat.push_assistant(&"前面有一段很长的回复。".repeat(40));
                    transcript(ui, &mut chat, false);
                    let (_, block) = ui
                        .container(Style::column().w_fill())
                        .children_with_response(|ui| {
                            composer(
                                ui,
                                &mut self.text,
                                false,
                                &[],
                                &mut self.queue_state,
                                &palette,
                                &mut attach,
                                &mut self.palette,
                                "",
                            );
                        });
                    bottom = block.rect().y + block.rect().h;
                });
                self.bottoms.push(bottom);
            }
        }

        let (width, height) = (760.0, 560.0);
        let mut target = cpui::Offscreen::new(width, height, 1.0).unwrap();
        let mut context = cpui::Context::new(cpui::Theme::dark());
        let mut app = Harness {
            text: String::new(),
            palette: PaletteState::default(),
            queue_state: QueueState::default(),
            bottoms: Vec::new(),
        };
        // 先跑几帧让布局收敛。
        for _ in 0..6 {
            context.frame(&mut target, &mut app);
        }
        app.bottoms.clear();
        // 逐字符打一条命令：菜单从六条收到一条，输入区高度来回变。
        for typed in ["/", "s", "e", "s", "s", "i", "o", "n"] {
            app.text.push_str(typed);
            for _ in 0..3 {
                context.frame(&mut target, &mut app);
            }
        }
        let drift: Vec<String> = app
            .bottoms
            .iter()
            .enumerate()
            .filter(|(_, bottom)| (**bottom - height).abs() > 1.5)
            .map(|(frame, bottom)| format!("第 {frame} 帧 {bottom:.0}"))
            .collect();
        assert!(
            drift.is_empty(),
            "输入区没有一直贴着窗口底 {height:.0}：{}",
            drift.join("、")
        );
    }
}
