//! 对话区与输入区。
//!
//! 对话区自己管滚动：`Chat::window` 按实测块高挑出盖住视窗的那几块，整列再挪一个
//! `shift`。cpui 的滚动容器没有「贴底」接口，用它会丢掉「新消息永远在最下面」。

use cpui::{CursorIcon, FileDialog, IconName, Key, Place, Side, Style, Ui};

use crate::attach::{self, Attachment, Kind};
use crate::chat::{Chat, FoldAnchor, BODY_PAD, GAP};
use crate::toolcard;
use crate::ui;
use crate::views::{effort_level, EFFORT_LEVELS};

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
pub fn transcript(ui: &mut Ui<'_>, chat: &mut Chat) {
    let _ = live_transcript(ui, chat, &[]);
}

pub fn live_transcript(ui: &mut Ui<'_>, chat: &mut Chat, running_tools: &[String]) -> Option<String> {
    let mut stop = None;
    // 这一帧动没动过滚动位置：滚动条要不要露出来看它（见 [`scrollbar`]）。
    let scroll_before = chat.scroll;
    // 拖动优先。大图打开时滚轮只缩放图片，正文也要停下上一格的余量。
    scrollbar_drag(ui, chat);
    let (left, top, width, height) = chat.pane;
    let input = ui.input();
    let over_pane = input.pointer.is_some_and(|(x, y)| {
        x >= left && x < left + width && y >= top && y < top + height
    });
    let active = over_pane
        && chat.bar_drag.is_none()
        && !crate::lightbox::is_open()
        && !ui.is_dialog_open("models")
        && !ui.is_dialog_open("confirm")
        && !ui.is_dialog_open("question")
        && !ui.is_dialog_open("net");
    let wheel = if active { input.scroll } else { 0.0 };
    let smooth = active && !input.touch_scroll && !input.down && ui.theme().motion > 0.0;
    if chat.wheel_frame(-wheel, ui.elapsed(), smooth) {
        ui.request_repaint();
    }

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
    let mut measured = Vec::with_capacity(end - start);
    // 点了哪一块的标题 / 正文：折叠后靠当前帧的排版把它的屏幕位置钉住。
    let mut toggle: Option<(u64, FoldAnchor)> = None;
    let mut body_box = (0.0f32, 0.0f32);

    let pane = ui.container(pane_style).children_with_response(|ui| {
        // 空对话直接铺满整块：欢迎页要居中，别被下面的贴底算盘挤成 0 高。
        // 内核还在装配时也照常画欢迎页（不换成启动画面），装配进度只放侧栏状态里。
        if chat.is_empty() {
            ui.container(Style::column().fill().items_center().justify_center())
                .children(welcome);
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
                let mut hit: Option<(u64, FoldAnchor)> = None;
                let (_, response) = ui.key(block.id, |ui| {
                    ui.container(style).children_with_response(|ui| {
                        let drawn = toolcard::draw_with_tools(ui, block, visuals, running_tools);
                        hit = drawn.toggle;
                        if drawn.stop.is_some() {
                            stop = drawn.stop;
                        }
                    })
                });
                if let Some(hit) = hit {
                    toggle = Some(hit);
                }
                measured.push((index, block.id, response.rect()));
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
    // 万一锚点 / 块高把整列排到了视窗外，别把空白留在屏幕上：
    // 退到最新位置再画一帧。正常修复后的路径不会走到这里。
    let body_top = body_box.0;
    let body_bottom = body_box.0 + body_box.1;
    if !chat.is_empty()
        && body_box.1 > 1.0
        && (body_top >= rect.y + rect.h - 1.0 || body_bottom <= rect.y + 1.0)
        && (chat.scroll > 0.5 || chat.view_anchor_active())
    {
        crate::log::line(&format!(
            "正文整列落在视窗外（顶 {body_top:.1} 底 {body_bottom:.1}，窗顶 {:.1} 窗底 {:.1}），退回最新位置",
            rect.y,
            rect.y + rect.h
        ));
        chat.jump_to_latest();
        ui.request_repaint();
    }
    // `body_box` 是这一趟排版量出来的；先记窗口签名，再去 `settle` 夹偏移。
    // 顺序反过来的话，`settle` 刚改过 `scroll`，签名就和这份矩形对不上。
    let settled = chat.window_settled(start, end);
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
    let height_before_measure = chat.content_height();
    let used_overscan = chat.overscan_active();
    for (index, id, block_rect) in measured {
        // 只量完整落在视窗里的块。长块展开后块顶可能在视窗上方很远，
        // `response.rect()` 这时只回一段被裁过的高度；拿它覆盖真实高度，
        // 下一帧就会把锚点判失效，正文整段消失。让这种块保持估高。
        let fully_visible = block_rect.y >= rect.y - 0.5
            && block_rect.y + block_rect.h <= rect.y + rect.h + 0.5;
        if fully_visible {
            chat.measure_at(index, id, block_rect.h);
        }
    }
    // 窗口里可能有「太高、只露一截」的块（最典型是会话最后那条长回复）：它不满足
    // 完整可见，量不到实测高度，估高与真实高度的差就全留在会话底部。正文列这一帧的
    // 实际高度已经把窗口内所有块都排过一遍，拿它校正未实测块，底部就不会再空一截。
    // 只在窗口与上一帧完全一致时做：`body_resp` 是上一趟布局的矩形，滚动那一帧
    // 起止块已经换了，两组数字不能相减。
    let reconciled = settled && chat.reconcile_window_height(start, end, body_box.1);
    if reconciled {
        chat.settle();
        ui.request_repaint();
    }
    let height_after_measure = chat.content_height();
    // 预画带这一帧已经用完：先收掉，免得下一帧再画一屏。
    // 如果这一帧确实把一些块从估高量成了实测，再补一帧让可见区域按新高度落位；
    // 不补的话只会差几像素，不会留下整块空白。
    chat.clear_overscan();
    let height_before_toggle = chat.content_height();
    // 宽度以真正排出来的视窗为准，放在 `measure` 之后：这一帧量到的高度是按**旧**宽度
    // 排出来的，先按旧宽度记下来，再交给 `set_layout_width` 按新旧列数比例缩到新宽度。
    // 窄窗里同一段话折得更碎，块高跟着放大，下一帧的位移才不会按旧高度把正文压在一起；
    // 反过来先改宽度再记高度，就会把旧宽度的高度打上新宽度的标签，缩放反而把误差放大。
    chat.set_layout_width(rect.w);
    let toggled = toggle.is_some();
    if let Some((id, anchor)) = toggle {
        // 用这一帧真正排出来的块高算屏幕位置，不用 `Response::rect` 的上一帧缓存：
        // 长块折叠那一帧 `shift` 已经变了，必须按当前排版钉，位置才对得上。
        if let Some(index) = chat.blocks().iter().position(|block| block.id == id) {
            if let Some(top) = chat.block_top_in_view(start, index, shift) {
                chat.toggle_block_at_screen(id, anchor, rect.y + top);
            }
        }
    }
    // 展开 / 收起会让块高和偏移都变，实测值又要下一帧才回来：这里主动再排一帧。
    // 不请求的话，点完那帧如果只画出半屏，就要等人再动鼠标才补上——看起来就是
    // 「展开后折叠，下面几个组件半天加载不出来」。
    let measured_changed = (height_after_measure - height_before_measure).abs() > 0.5;
    let toggled_changed = (chat.content_height() - height_before_toggle).abs() > 0.5;
    if toggled
        || toggled_changed
        || (used_overscan && measured_changed)
        || (chat.view_anchor_active() && measured_changed)
    {
        ui.request_repaint();
    }
    // 滚动条最后画：这一帧的块高、总高、位移都定下来了，拇指的位置和长度才对得上。
    scrollbar(ui, chat, (chat.scroll - scroll_before).abs() > 0.5);
    stop
}

/// 切会话时盖在正文上的等待层：旧正文留着（切失败还要退回来看），但当场告诉人
/// 「正在切」——内核重起要等旧进程退干净，不能让人盯着上一段正文以为按钮没反应。
///
/// 只盖正文区，输入区仍露在外面；半透明底用主题 surface 色，深浅两套都能压住旧正文，
/// 又不会像整页清空那样突兀。
pub fn switch_scrim(ui: &mut Ui<'_>, chat: &Chat, on: bool) {
    if !on {
        return;
    }
    let (x, y, w, h) = chat.pane;
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let theme = ui.theme();
    ui.overlay(Place::At(x, y)).w(w).h(h).children(|ui| {
        ui.container(
            Style::column()
                .w(w)
                .h(h)
                .items_center()
                .justify_center()
                .bg(theme.surface.alpha(0.92)),
        )
        .children(|ui| {
            ui.row().gap(8).items_center().children(|ui| {
                ui.spinner();
                ui.text("正在切换会话…").text_sm().muted();
            });
        });
    });
}

/// 滚动条尺寸与 cpui 自带滚动条一致：6px 宽、离边 2px、最短 24px。
/// 自带条只有 6px 命中区，这里另留 12px 的透明抓取带，鼠标不用压得那么准。
const BAR_W: f32 = 6.0;
const BAR_INSET: f32 = 2.0;
const BAR_MIN: f32 = 24.0;
const BAR_HIT: f32 = 12.0;

/// 滚动条按下 / 拖动：在正文排布之前处理，拖到哪一帧画面就跟到哪，不再慢一帧。
///
/// 命中用上一帧记下的 [`Chat::bar_hot`]（抓取带是否算摸到），与 cpui 的 `hot` 同一套
/// 「上一帧命中」语义：被弹层盖住时带子不是 hot，按下去也不会跑回正文里抢滚动。
fn scrollbar_drag(ui: &Ui<'_>, chat: &mut Chat) {
    // 图片灯箱盖在正文上：底下的条不该再抢按下。
    if crate::lightbox::is_open() {
        chat.bar_drag = None;
        return;
    }
    let (x, y, w, h) = chat.pane;
    let max = chat.max_scroll();
    if !chat.laid_out || max <= 0.5 || h <= 1.0 {
        chat.bar_drag = None;
        return;
    }
    let Some((px, py)) = ui.pointer() else {
        // 指针拖出窗口：松手事件可能根本收不到，先放开，别让它一直挂在条上。
        chat.bar_drag = None;
        return;
    };
    let in_band = px >= x + w - BAR_HIT && px <= x + w && py >= y && py <= y + h;
    if ui.input().pressed && chat.bar_hot && in_band {
        let (top, len) = thumb(h, max, chat.scroll);
        let thumb_top = y + top;
        let on_thumb = py >= thumb_top && py <= thumb_top + len;
        let grab = if on_thumb { py - thumb_top } else { len / 2.0 };
        chat.bar_drag = Some(grab);
        if !on_thumb {
            // 轨道空白处按下：拇指中心立刻对准指针，不用等鼠标先动一下。
            drag_bar(chat, py, grab, y, h, max);
        }
    }
    match chat.bar_drag {
        Some(grab) if ui.input().down => drag_bar(chat, py, grab, y, h, max),
        // 松手（或右 / 中键把按下态断掉）：拖动结束，滚动量已经落在 `chat.scroll` 上。
        Some(_) => chat.bar_drag = None,
        None => {}
    }
}

/// 会话正文右侧的滚动条：视觉与设置页（cpui 的 `ui.scroll()`）同一套——6px 宽、
/// 离边 2px、最短 24px，用主题前景色，常态 0.3、指针压在拇指上或拖动时 0.5；
/// 指针在正文区域里、刚滚过、或正在拖动时淡入，离开后淡出。
///
/// 对话区不是 `ui.scroll()`（自己按偏移画，见 [`transcript`]），所以条要自己铺；
/// 但颜色、尺寸、显隐规则都对齐自带条，两处观感才一致。
///
/// **按住拖动**：视觉上的拇指只有 6px 宽，鼠标根本按不准。所以右边留了一条 12px 的
/// 透明「抓取带」，整条带子都算摸到条：拇指画在带子里当普通子容器（不参与命中），
/// 按下、拖动都交给带子这一层处理。带子每帧都在，条淡出的时候也能一把抓住；它同时
/// 挡住了这一小条上的正文选中，按下不会变成选字。
fn scrollbar(ui: &mut Ui<'_>, chat: &mut Chat, scrolled: bool) {
    let (x, y, w, h) = chat.pane;
    let max = chat.max_scroll();
    // 还没按真实视窗排过、或者内容一屏装得下：没有条可画，把上一轮的状态也清掉。
    if !chat.laid_out || max <= 0.5 || h <= 1.0 {
        chat.bar_hot = false;
        chat.bar_drag = None;
        return;
    }
    let pointer = ui.pointer();
    // 与 cpui 的 `hot_scroll` 一样：指针在正文区域里就露条，而不是只认右侧那 12px。
    let over_pane =
        pointer.is_some_and(|(px, py)| px >= x && px <= x + w && py >= y && py <= y + h);
    let dragging = chat.bar_drag.is_some();
    let want = if over_pane || scrolled || dragging {
        1.0
    } else {
        0.0
    };
    let alpha = ui.animate("chat-scrollbar", want);
    let (top, len) = thumb(h, max, chat.scroll);
    let over_thumb = pointer.is_some_and(|(px, py)| {
        px >= x + w - BAR_W - BAR_INSET
            && px <= x + w - BAR_INSET
            && py >= y + top
            && py <= y + top + len
    });
    let strength = if over_thumb || dragging { 0.5 } else { 0.3 };
    let color = ui.theme().foreground.alpha(strength * alpha);

    // 抓取带：盖住右边 12px，拇指画在里面。子容器不注册成 widget，命中都在带子上。
    let (_, lane) = ui
        .overlay(Place::At(x + w - BAR_HIT, y))
        .w(BAR_HIT)
        .h(h)
        .children_with_response(|ui| {
            if alpha <= 0.01 {
                return;
            }
            let bar = Style::column()
                .w(BAR_W)
                .h(len)
                .offset(BAR_HIT - BAR_W - BAR_INSET, top)
                .bg(color)
                .rounded(BAR_W / 2.0);
            ui.container(bar).children(|_| {});
        });
    // 下一帧的按下判定用这一帧的命中：正文排布早于画条，只能这样把「上一帧命中」
    // 传过去（与 cpui 的 hot 同一套时序）。
    chat.bar_hot = lane.hovered();
    if dragging {
        ui.set_cursor(CursorIcon::Grabbing);
    } else if lane.hovered() {
        ui.set_cursor(CursorIcon::Grab);
    }
}

/// 拖动滚动条：把指针位置反算成「离底部多远」（`chat.scroll` 的语义）。
///
/// 拇指长度只跟视窗与内容总高有关，拖动时不变；可走的行程是 `轨道 - 拇指`，
/// 指针压住的那一点（`grab`）在行程上占多少比例，滚动量就取这个比例的补数。
fn drag_bar(chat: &mut Chat, pointer_y: f32, grab: f32, y: f32, h: f32, max: f32) {
    // 一拖滚动条就离开折叠锚点：用户要的是滚到某个位置，不是继续钉着刚才那块。
    chat.clear_view_anchor();
    let track = (h - BAR_INSET * 2.0).max(1.0);
    let len = thumb(h, max, chat.scroll).1;
    let span = (track - len).max(0.0);
    if span <= 0.0 {
        chat.scroll = 0.0;
        return;
    }
    let top = (pointer_y - grab).clamp(y + BAR_INSET, y + BAR_INSET + span);
    let from_top = (top - (y + BAR_INSET)) / span;
    chat.scroll = ((1.0 - from_top) * max).clamp(0.0, max);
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
            ("Esc", "关闭弹层或返回对话页，在主对话中停止生成"),
        ] {
            ui.row().gap(8).items_center().children(|ui| {
                ui.kbd(key);
                ui.text(hint).text_sm().muted();
            });
        }
    });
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
    pub open_models: bool,
    #[cfg(test)]
    selector_centers: [(f32, f32); 2],
    pub effort: Option<&'static str>,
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
    /// 思考强度菜单占用方向键、回车和 Esc，优先于命令补全与会话快捷键。
    pub effort_open: bool,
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

/// 附件名收短一点：芯片里放不下整条路径。
fn short_name(name: &str, limit: usize) -> String {
    if name.chars().count() <= limit {
        name.to_string()
    } else {
        let head: String = name.chars().take(limit).collect();
        format!("{head}…")
    }
}

/// 附件芯片上的占位文字：`[ #1 图片 ]` / `[ #2 PDF ]`。
fn attach_label(item: &Attachment) -> String {
    format!("[ #{} {} ]", item.index, item.kind.label())
}

/// 输入框里是否已经是这条命令：补全后 `app` 会补一个空格，末尾空白因此不算区别。
fn is_same_command(text: &str, name: &str) -> bool {
    text.trim() == name
}

/// 这一次输入算不算「用户改了字」：只差末尾空白（补全补的那个空格）不算。
fn input_changed(previous: &str, current: &str) -> bool {
    previous.trim_end() != current.trim_end()
}

/// 输入区只读当前设置，选择结果由宿主提交，草稿与附件始终留在编辑区。
#[derive(Default)]
pub struct ComposerSettings<'a> {
    pub model: &'a str,
    pub effort: &'a str,
    pub model_picker: bool,
}

fn composer_selectors(
    ui: &mut Ui<'_>,
    settings: &ComposerSettings<'_>,
    width: f32,
    state: &mut PaletteState,
    action: &mut ComposerAction,
) -> bool {
    let model = settings.model.trim();
    let current = (settings.effort != "—").then(|| effort_level(settings.effort));
    let level = EFFORT_LEVELS
        .iter()
        .find(|(key, _)| Some(*key) == current)
        .map_or("…", |(_, label)| *label);
    // 给附件、思考、发送和宽屏字数预留位置，按全角字符估算模型名上限。
    let model_label = if model.is_empty() || width < 380.0 {
        "模型".to_owned()
    } else {
        let reserved = if width >= 600.0 { 345.0 } else { 270.0 };
        short_name(model, ((width - reserved) / 13.0).min(28.0) as usize)
    };
    let model_button = ui
        .button(&model_label)
        .small()
        .ghost()
        .icon(IconName::Sparkle);
    let model_button = if width < 275.0 {
        model_button.icon_only()
    } else {
        model_button.icon_end(IconName::ChevronDown)
    };
    let model_tip = if model.is_empty() {
        "切换模型".to_owned()
    } else {
        format!("切换模型 · {model}")
    };
    let model_button = model_button.tooltip(model_tip).response();
    action.open_models = model_button.clicked();

    let effort_label = if width < 340.0 {
        level.to_owned()
    } else {
        format!("思考 · {level}")
    };
    let effort_button = ui
        .button(&effort_label)
        .small()
        .ghost()
        .icon(IconName::Lightbulb);
    let effort_button = if width < 225.0 {
        effort_button.icon_only()
    } else {
        effort_button.icon_end(IconName::ChevronDown)
    };
    let effort_button = effort_button
        .tooltip(format!("思考强度 · {level}"))
        .response();
    #[cfg(test)]
    {
        action.selector_centers = [model_button.rect(), effort_button.rect()]
            .map(|rect| (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0));
    }
    let was_open = state.effort_open;
    let mut selected = None;
    let open = ui
        .dropdown_menu(&effort_button)
        .side(Side::Top)
        .children(|ui| {
            ui.menu_label("思考强度");
            for (key, label) in EFFORT_LEVELS {
                // checked() 是可连续勾选的复选项，单选用普通菜单项，选完自动收起。
                let item = ui.menu_item(label).when(current == Some(key), |item| {
                    item.icon(IconName::Check)
                });
                if item.clicked() {
                    selected = Some(key);
                }
            }
        });
    state.effort_open = open.is_some() && selected.is_none();
    action.effort = selected.filter(|key| Some(*key) != current);
    if action.open_models || state.effort_open || was_open {
        state.closed = true;
        ui.take_key(Key::Enter);
    }
    selected.is_some() || (was_open && ui.input().keys.contains(&Key::Escape))
}

/// 编辑区按真实折行在 2–10 行间伸缩，底栏保持单行。
pub fn composer(
    ui: &mut Ui<'_>,
    text: &mut String,
    running: bool,
    queue: &[QueuedLine],
    queue_state: &mut QueueState,
    palette: &[(String, String)],
    attach: &mut Vec<Attachment>,
    palette_state: &mut PaletteState,
    settings: ComposerSettings<'_>,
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
    let was_open = !palette.is_empty()
        && !palette_state.closed
        && !palette_state.effort_open
        && !settings.model_picker;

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
        if keys.contains(&Key::Up) {
            ui.take_key(Key::Up);
        }
        if keys.contains(&Key::Down) {
            ui.take_key(Key::Down);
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
    let menu_open = was_open && !palette_state.closed;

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
                                    ui.text(attach_label(item)).text_size(11.5);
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

            // 焦点由上一趟编辑区的回执提供，描边包住编辑区和工具栏。
            let focused = palette_state.focused;
            let edge = if focused {
                theme.border.mix(theme.accent, 0.7)
            } else {
                theme.border.mix(theme.foreground, 0.06)
            };
            ui.container(
                Style::column()
                    .w_fill()
                    .p(8)
                    .gap(6)
                    .bg(theme.surface)
                    .border(1, edge)
                    .rounded(18.0)
                    .when(focused, |style| style.ring(2.0, theme.accent.alpha(0.18)))
                    .shadow(10.0, 2.0, theme.shadow),
            )
            .children(|ui| {
                ui.stack().w_fill().children(|ui| {
                    // 编辑区：这层裁剪容器用 -6 的内边距把自己四周撑大，textarea 于是比裁剪框
                    // 大一圈，它自带的 1px 描边（画在矩形内侧）、焦点环和 8px 圆角弧全落在裁剪
                    // 边界之外，一起裁掉。`max_h` 是为了让这层按内容量高：裁剪容器默认不参考
                    // 内容高度，不给上限会塌成 0。
                    //
                    // 四角再内缩，防止编辑区的直角背景盖住外框。
                    ui.container(Style::default().w_fill().px(5).py(4).max_h(4000.0))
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
                                            .multiline(COMPOSER_MIN_ROWS)
                                            .max_rows(COMPOSER_MAX_ROWS)
                                            .placeholder(if running { "输入下一条消息…" } else { "输入消息…" })
                                            .response(),
                                    );
                                });
                            });
                        });
                });
                focused_now = editor.as_ref().is_some_and(|editor| editor.focused());
                let (_, footer) = ui
                    .row()
                    .w_fill()
                    .gap(4)
                    .items_center()
                    .px(2)
                    .pb(2)
                    .children_with_response(|ui| {
                        let width = ui.available_width();
                        // 「＋」：Codex composer 底行最左边那一颗，点开系统文件选择器，
                        // 选中的文件挂成附件。拖入、粘贴路径仍在，三条入口共用 `attach::add`。
                        if ui
                            .button("添加附件")
                            .icon(IconName::Plus)
                            .small()
                            .ghost()
                            .icon_only()
                            .tooltip("添加附件")
                            .clicked()
                        {
                            ui.show_file_dialog(
                                ATTACH_DIALOG,
                                FileDialog::open_files().title("选择要附加的文件"),
                            );
                        }
                        refocus |= ui.key("composer-settings", |ui| {
                            composer_selectors(ui, &settings, width, palette_state, &mut action)
                        });
                        ui.spacer();
                        if width >= 600.0 && !text.is_empty() {
                            ui.text(format_args!("{} 字", text.chars().count())).text_sm().muted();
                            ui.container(Style::default().w(4.0));
                        }
                        if ui::send_button(ui, running, !text.trim().is_empty()) {
                            if running {
                                action.cancel = true;
                            } else {
                                action.send = true;
                            }
                        }
                    });
                if footer.clicked() && !palette_state.effort_open && !action.open_models {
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

    #[test]
    fn composer_selectors_preserve_the_draft_and_consume_menu_keys() {
        struct Scene {
            draft: String,
            attachments: Vec<Attachment>,
            state: PaletteState,
            action: ComposerAction,
            enter: bool,
        }

        impl cpui::App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().fill().children(|ui| {
                    ui.spacer();
                    let action = composer(
                        ui,
                        &mut self.draft,
                        false,
                        &[],
                        &mut QueueState::default(),
                        &[],
                        &mut self.attachments,
                        &mut self.state,
                        ComposerSettings {
                            model: "demo",
                            effort: "medium",
                            model_picker: false,
                        },
                    );
                    // 一帧内可能重排多次，点击和按键只交付给第一趟。
                    self.action.selector_centers = action.selector_centers;
                    self.action.open_models |= action.open_models;
                    self.action.effort = action.effort.or(self.action.effort);
                    self.action.send |= action.send;
                    self.action.cancel |= action.cancel;
                    self.enter |= ui.input().keys.contains(&Key::Enter);
                });
            }
        }

        let mut app = Scene {
            draft: "保留这段草稿".into(),
            attachments: vec![Attachment::new(1, "memo.txt".into())],
            state: PaletteState::default(),
            action: ComposerAction::default(),
            enter: false,
        };
        let mut target = cpui::Offscreen::new(760.0, 560.0, 1.0).unwrap();
        let mut context = cpui::Context::new(cpui::Theme::dark());
        for _ in 0..4 {
            context.frame(&mut target, &mut app);
        }
        let [model, effort] = app.action.selector_centers;
        assert!(model.0 > 0.0 && effort.0 > model.0, "{model:?} {effort:?}");
        let mut frame = |app: &mut Scene, at, down: bool, key: Option<Key>| {
            app.action = ComposerAction::default();
            context.input.pointer = Some(at);
            context.input.released = context.input.down && !down;
            context.input.pressed = down;
            context.input.down = down;
            context.input.keys = key.into_iter().collect();
            context.frame(&mut target, app);
            assert!(!app.action.send && !app.action.cancel && !app.enter);
        };
        for down in [false, true, false] {
            frame(&mut app, model, down, None);
        }
        assert!(app.action.open_models, "{model:?} {effort:?}");
        for down in [false, true, false] {
            frame(&mut app, effort, down, None);
        }
        assert!(app.state.effort_open, "{model:?} {effort:?}");
        frame(&mut app, effort, false, Some(Key::Escape));
        assert!(!app.state.effort_open);
        frame(&mut app, effort, false, None);
        assert!(app.state.focused);
        for down in [true, false, false] {
            frame(&mut app, effort, down, None);
        }
        assert!(app.state.effort_open);
        frame(&mut app, effort, false, Some(Key::Down));
        frame(&mut app, effort, false, Some(Key::Enter));
        assert_eq!(app.action.effort, Some("none"));
        assert!(!app.state.effort_open);
        frame(&mut app, effort, false, None);
        assert!(app.state.focused);
        assert_eq!(app.draft, "保留这段草稿");
        assert_eq!(app.attachments[0].name, "memo.txt");
    }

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

    #[test]
    fn transcript_wheel_advances_across_frames_and_yields_to_touch_and_drag() {
        use cpui::{App, Context, Offscreen, Theme};
        use std::time::{Duration, Instant};

        struct Scene(Chat);
        impl App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                transcript(ui, &mut self.0);
            }
        }

        let mut app = Scene(Chat::new());
        app.0.push_assistant(&"足够长的回复\n\n".repeat(80));
        let mut surface = Offscreen::new(760.0, 560.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let epoch = Instant::now();
        let mut frame = |ctx: &mut Context, app: &mut Scene, ms, wheel| {
            ctx.input.time = Some(epoch + Duration::from_millis(ms));
            ctx.input.scroll = wheel;
            ctx.frame(&mut surface, app).repaint
        };
        for n in 0..10 {
            frame(&mut ctx, &mut app, n * 16, 0.0);
        }
        let (x, y, w, h) = app.0.pane;
        ctx.input.pointer = Some((x + w * 0.5, y + h * 0.5));
        assert!(frame(&mut ctx, &mut app, 160, -40.0));
        let first = app.0.scroll;
        assert!(first > 0.0 && first < 40.0);
        frame(&mut ctx, &mut app, 176, 0.0);
        assert!(app.0.scroll > first && app.0.scroll < 40.0);
        frame(&mut ctx, &mut app, 300, 0.0);
        assert!((app.0.scroll - 40.0).abs() < 0.1);
        ctx.input.touch_scroll = true;
        frame(&mut ctx, &mut app, 316, -60.0);
        assert!((app.0.scroll - 100.0).abs() < 0.1);
        frame(&mut ctx, &mut app, 332, -40.0);
        let stopped = app.0.scroll;
        ctx.input.down = true;
        frame(&mut ctx, &mut app, 348, 0.0);
        ctx.input.down = false;
        ctx.input.pointer = Some((x - 1.0, y + 1.0));
        frame(&mut ctx, &mut app, 380, -40.0);
        assert_eq!(app.0.scroll, stopped);
    }

    /// 切会话的等待遮罩要真盖住正文：旧正文不再孤零零挂着，人一眼能看出「在切」。
    #[test]
    fn switching_covers_the_transcript() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};

        struct Scene {
            chat: Chat,
            switching: bool,
        }

        impl App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.container(Style::column().w(600.0).h(400.0))
                    .children(|ui| {
                        transcript(ui, &mut self.chat);
                        switch_scrim(ui, &self.chat, self.switching);
                    });
            }
        }

        let mut chat = Chat::new();
        chat.push_user("上一段会话");
        chat.push_assistant(&"这段正文在切换时要被遮住，切失败还得退回来看。".repeat(8));
        let mut target = Offscreen::new(600.0, 400.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let mut app = Scene {
            chat,
            switching: false,
        };
        for _ in 0..8 {
            ctx.frame(&mut target, &mut app);
        }
        let (px, py, pw, ph) = app.chat.pane;
        assert!(
            pw > 100.0 && ph > 100.0,
            "正文区得先量出来：{px},{py},{pw},{ph}"
        );

        let before = target.snapshot().pixels.clone();
        app.switching = true;
        ctx.frame(&mut target, &mut app);
        let after = target.snapshot().pixels.clone();

        // 遮罩盖住大半屏：正文区里明显变色的像素得占多数。
        let width = target.snapshot().width as usize;
        let mut changed = 0usize;
        for y in py as usize..(py + ph) as usize {
            for x in px as usize..(px + pw) as usize {
                if before[y * width + x] != after[y * width + x] {
                    changed += 1;
                }
            }
        }
        let pane = (pw * ph) as usize;
        assert!(
            changed * 4 > pane * 3,
            "等待层该盖住正文区大半：{changed}/{pane}"
        );
    }

    /// 从正文底部展开一段比视窗高很多倍的思考：块顶会被钉到视窗上方很远，
    /// 但正文仍然必须真的画出来。之前整段会话消失，就是这条路径把绘制区推到了视窗外。
    #[test]
    fn a_tall_thought_expanded_from_its_bottom_still_paints() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::collections::HashSet;

        struct Scene {
            chat: Chat,
        }

        impl App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.container(Style::column().w(760.0).h(560.0))
                    .children(|ui| transcript(ui, &mut self.chat));
            }
        }

        let mut chat = Chat::new();
        chat.push_user("看这段推理");
        // 视窗上面先放一屏多的块：真实长会话里被点的块几乎都不会落在 start=0 的窗口，
        // 锚点必须按窗口局部坐标算，不能拿整篇内容的绝对块顶。
        for round in 0..40 {
            chat.push_assistant(&format!("上方正文 {round}"));
        }
        chat.push_thinking(
            &(1..=431)
                .map(|n| format!("第 {n} 行推理，长度够它折成好几行。"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let thought = chat.blocks().last().expect("思考块").id;
        let mut target = Offscreen::new(760.0, 560.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let mut app = Scene { chat };
        for _ in 0..10 {
            ctx.frame(&mut target, &mut app);
        }
        let (px, py, pw, ph) = app.chat.pane;
        assert!(pw > 100.0 && ph > 100.0, "正文区得先量出来：{px},{py},{pw},{ph}");

        app.chat
            .toggle_block_at_screen(thought, FoldAnchor::Bottom, py + ph - 40.0);
        for _ in 0..4 {
            ctx.frame(&mut target, &mut app);
        }
        let shot = target.snapshot();
        let width = shot.width as usize;
        let bg = shot.pixels[(py as usize + 5) * width + px as usize + 5];
        let mut colors = HashSet::new();
        let mut painted = 0usize;
        for y in py as usize..(py + ph) as usize {
            for x in px as usize..(px + pw) as usize {
                let pixel = shot.pixels[y * width + x];
                colors.insert(pixel);
                if pixel != bg {
                    painted += 1;
                }
            }
        }
        let pane = (pw * ph) as usize;
        assert!(colors.len() > 8, "展开后正文区只剩 {} 种颜色", colors.len());
        assert!(
            painted * 50 > pane,
            "展开后正文区几乎全空：只有 {painted}/{pane} 个像素不是背景"
        );

        // 再点一次收起：长块缩回几行，钉底边会把块顶推到视窗下面；
        // 收起路径必须改钉顶边并让下面的正文补上来，不能再出现整段空白。
        app.chat
            .toggle_block_at_screen(thought, FoldAnchor::Bottom, py + ph - 40.0);
        for _ in 0..4 {
            ctx.frame(&mut target, &mut app);
        }
        let shot = target.snapshot();
        let width = shot.width as usize;
        let bg = shot.pixels[(py as usize + 5) * width + px as usize + 5];
        let mut colors = HashSet::new();
        let mut painted = 0usize;
        for y in py as usize..(py + ph) as usize {
            for x in px as usize..(px + pw) as usize {
                let pixel = shot.pixels[y * width + x];
                colors.insert(pixel);
                if pixel != bg {
                    painted += 1;
                }
            }
        }
        assert!(colors.len() > 8, "收起后正文区只剩 {} 种颜色", colors.len());
        assert!(
            painted * 50 > pane,
            "收起后正文区几乎全空：只有 {painted}/{pane} 个像素不是背景"
        );
    }

    /// 长回复贴底后，往上滚一格只该挪一格的量；再滚回底要能真的到底，
    /// 不能因为按实高校正把总高改小 / 改大而跳走或卡在半路。
    #[test]
    fn a_tall_last_message_scrolls_normally_and_reaches_the_bottom() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};

        struct Scene {
            chat: Chat,
        }

        impl App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.container(Style::column().w(760.0).h(560.0))
                    .children(|ui| transcript(ui, &mut self.chat));
            }
        }

        fn last_painted_row(target: &Offscreen, px: f32, py: f32, pw: f32, ph: f32) -> usize {
            let shot = target.snapshot();
            let width = shot.width as usize;
            let bg = shot.pixels[(py as usize + ph as usize - 3) * width + px as usize + 3];
            let mut last = 0;
            for y in py as usize..(py + ph) as usize {
                for x in px as usize..(px + pw) as usize {
                    if shot.pixels[y * width + x] != bg {
                        last = y;
                    }
                }
            }
            last
        }

        let mut chat = Chat::new();
        for round in 0..30 {
            chat.push_user(&format!("第 {round} 问"));
            chat.push_assistant("短回复。");
        }
        chat.push_assistant(
            &(1..=60)
                .map(|n| format!("第 {n} 段：这是最后一条很长的回复，用来验证滚动和贴底。"))
                .collect::<Vec<_>>()
                .join("\n\n"),
        );
        let mut target = Offscreen::new(760.0, 560.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let mut app = Scene { chat };
        for _ in 0..14 {
            ctx.frame(&mut target, &mut app);
        }
        let (px, py, pw, ph) = app.chat.pane;
        assert!(app.chat.max_scroll() > 800.0, "样张得够长");
        assert!(app.chat.scroll.abs() < 0.5, "打开时应贴底");
        let bottom_gap = (py + ph) as usize - last_painted_row(&target, px, py, pw, ph);
        assert!(bottom_gap <= 70, "贴底后不该留 {}px 空白", bottom_gap);

        // 往上滚一格：只挪这一格的量，不能整段跳到别处。
        ctx.input.pointer = Some((px + pw * 0.5, py + ph * 0.5));
        ctx.input.scroll = -240.0;
        ctx.frame(&mut target, &mut app);
        assert!(
            (200.0..=600.0).contains(&app.chat.scroll),
            "上滚一格跳了 {}px",
            app.chat.scroll
        );

        // 再滚回底：必须回到 0，最后一行重新贴住输入框。
        ctx.input.scroll = 10_000.0;
        for _ in 0..4 {
            ctx.frame(&mut target, &mut app);
        }
        assert!(app.chat.scroll.abs() < 0.5, "滚不回底：{}", app.chat.scroll);
        let bottom_gap = (py + ph) as usize - last_painted_row(&target, px, py, pw, ph);
        assert!(bottom_gap <= 70, "回到最新后仍有 {}px 空白", bottom_gap);
    }

    /// 滚动条整条命：滚一下露出来、指针在正文里就不掉、压在拇指上更实、离开就淡出。
    ///
    /// 显隐规则对齐设置页（cpui 的 `hot_scroll`）：指针只要还在正文区域里，条就一直挂着，
    /// 不再自己数一秒静默；真离开后按主题动效（0.12 秒）淡出。
    #[test]
    fn scrollbar_stays_while_the_pointer_is_in_the_transcript() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::time::{Duration, Instant};

        struct Scene {
            chat: Chat,
        }

        impl App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.container(Style::column().w(600.0).h(400.0))
                    .children(|ui| transcript(ui, &mut self.chat));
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
        assert!(shown > 55, "滚一下就得露出来：{shown}");

        // 松手不动、指针还搁在正文里：条一直显示（设置页的 `hot_scroll` 就是这样）。
        for _ in 0..10 {
            at += 0.05;
            run(&mut ctx, &mut app, &mut target, at);
        }
        let kept = brightest(&target, x0, x1, y0, y1);
        assert!(kept > 55, "指针在正文里时条不该消失：{kept}");

        // 指针压在拇指上：常态 0.3 → 0.5，比平时更实。
        let (top, len) = thumb(ph, app.chat.max_scroll(), app.chat.scroll);
        ctx.input.pointer = Some((px + pw - 5.0, py + top + len * 0.5));
        at += 0.05;
        run(&mut ctx, &mut app, &mut target, at);
        let hovered = brightest(&target, x0, x1, y0, y1);
        assert!(
            hovered > shown + 20,
            "压在拇指上要更实：{hovered} 对 {shown}"
        );

        // 指针离开正文区域（挪到窗口外）：按主题动效淡出，很快收干净。
        ctx.input.pointer = Some((px + pw + 40.0, py + ph + 40.0));
        let mut series = Vec::new();
        for _ in 0..12 {
            at += 0.03;
            run(&mut ctx, &mut app, &mut target, at);
            series.push(brightest(&target, x0, x1, y0, y1));
        }
        assert!(
            *series.last().unwrap() < 40,
            "离开后要收干净：{:?}",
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

    /// 滚动条按住就能拖：按下拇指、往上拖，正文跟着往前翻；松手停在拖到的位置。
    ///
    /// 以前只画了 6px 的视觉条，没有任何按下/拖动处理——滚轮能用，鼠标按住没反应。
    #[test]
    fn dragging_the_bar_scrolls_the_transcript() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::time::{Duration, Instant};

        struct Scene {
            chat: Chat,
        }

        impl App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.container(Style::column().w(600.0).h(400.0))
                    .children(|ui| transcript(ui, &mut self.chat));
            }
        }

        let body = "拖动用例：这段正文够长，内容一定高过视窗。".repeat(40);
        let mut chat = Chat::new();
        for round in 0..8 {
            chat.push_user(&format!("第 {round} 问"));
            chat.push_assistant(&body);
        }

        let mut target = Offscreen::new(600.0, 400.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let epoch = Instant::now();
        let mut app = Scene { chat };
        let mut at = 0.0f32;
        let run = |ctx: &mut Context, app: &mut Scene, target: &mut Offscreen, at: f32| {
            ctx.input.time = Some(epoch + Duration::from_secs_f32(at));
            ctx.frame(target, app);
        };
        // 起帧：视窗高度、块高都要几帧才量准。
        for frame in 0..8 {
            at = frame as f32 / 60.0;
            run(&mut ctx, &mut app, &mut target, at);
        }
        let (px, py, pw, ph) = app.chat.pane;
        let max = app.chat.max_scroll();
        assert!(max > 600.0, "样张得够长才滚得动");
        // 先离开底部：拇指在轨道中间，待会儿按上去。
        app.chat.scroll = max * 0.5;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);

        let (top, len) = thumb(ph, max, app.chat.scroll);
        let lane_x = px + pw - 6.0;
        let thumb_y = py + top + len * 0.5;
        // 先悬停一帧，让命中带成为 hot：下一帧的按下才会落到它身上。
        ctx.input.pointer = Some((lane_x, thumb_y));
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);

        ctx.input.pressed = true;
        ctx.input.down = true;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        assert!(app.chat.bar_drag.is_some(), "按在拇指上要抓住条");
        let grabbed = app.chat.scroll;

        // 按住往上拖 120px：内容跟着往回翻。
        let up = thumb_y - 120.0;
        ctx.input.pointer = Some((lane_x, up));
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        assert!(
            app.chat.scroll > grabbed + 50.0,
            "往上拖要往回翻：{} → {}",
            grabbed,
            app.chat.scroll
        );

        // 松手：拖动结束，滚动量留在原处。
        let landed = app.chat.scroll;
        ctx.input.released = true;
        ctx.input.down = false;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        assert!(app.chat.bar_drag.is_none(), "松手要放开条");
        assert!(
            (app.chat.scroll - landed).abs() < 60.0,
            "松手不该把滚动位置弹回去"
        );
    }

    /// 拖动条要跟手：拖到哪一帧，正文就按新偏移排到哪一帧，不能晚一帧。
    ///
    /// 旧实现把拖动放在画完正文之后，同一帧里正文还是旧位置，要再要一帧才动——
    /// 按住条拖时画面会「追着指针慢半拍」。这里只跑拖动的那一帧：正文区域必须当场变样。
    #[test]
    fn dragging_the_bar_moves_the_transcript_in_the_same_frame() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::time::{Duration, Instant};

        struct Scene {
            chat: Chat,
        }

        impl App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.container(Style::column().w(600.0).h(400.0))
                    .children(|ui| transcript(ui, &mut self.chat));
            }
        }

        let body = "跟手用例：这段正文够长，内容一定高过视窗。".repeat(40);
        let mut chat = Chat::new();
        for round in 0..8 {
            chat.push_user(&format!("第 {round} 问"));
            chat.push_assistant(&body);
        }
        let mut app = Scene { chat };
        let mut target = Offscreen::new(600.0, 400.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let epoch = Instant::now();
        let mut at = 0.0;
        let mut run = |ctx: &mut Context, app: &mut Scene, target: &mut Offscreen, at: f32| {
            ctx.input.time = Some(epoch + Duration::from_secs_f32(at));
            ctx.frame(target, app);
        };
        for frame in 0..8 {
            at = frame as f32 / 60.0;
            run(&mut ctx, &mut app, &mut target, at);
        }
        let (px, py, pw, ph) = app.chat.pane;
        let max = app.chat.max_scroll();
        assert!(max > 600.0, "样张得够长才滚得动");
        app.chat.scroll = max * 0.5;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        let before = target.snapshot();
        let (bw, bh) = (before.width as usize, before.height as usize);
        let before_pixels = before.pixels.to_vec();

        let (top, len) = thumb(ph, max, app.chat.scroll);
        let lane_x = px + pw - 6.0;
        let thumb_y = py + top + len * 0.5;
        // 先悬停一帧，让抓取带成为 hot（按下判定用的是上一帧命中）。
        ctx.input.pointer = Some((lane_x, thumb_y));
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        // 按住拇指。
        ctx.input.pressed = true;
        ctx.input.down = true;
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        assert!(app.chat.bar_drag.is_some(), "按在拇指上要抓住条");

        // 同一帧里往上拖 200px：正文必须当场换到新位置。
        ctx.input.pointer = Some((lane_x, thumb_y - 200.0));
        at += 0.02;
        run(&mut ctx, &mut app, &mut target, at);
        let after = target.snapshot();
        let (aw, ah) = (after.width as usize, after.height as usize);
        let after_pixels = after.pixels.to_vec();
        assert_eq!(bw, aw);
        assert_eq!(bh, ah);
        let width = bw;
        let mut moved = false;
        for y in (py as usize + 20)..((py + ph) as usize - 20) {
            for x in (px as usize + 20)..((px + pw) as usize - 30) {
                if before_pixels[y * width + x] != after_pixels[y * width + x] {
                    moved = true;
                    break;
                }
            }
            if moved {
                break;
            }
        }
        assert!(moved, "拖动的那一帧正文就得动，不能等下一帧");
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
                    ComposerSettings::default(),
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

    /// 输入框按内容长高：真正折行几行就几行（2–10 行），由 `multiline` + `max_rows` 量。
    ///
    /// 这里钉的是「别把框撑到十行」：六行正文的 composer 必须比四千字（封顶十行）的矮。
    #[test]
    fn composer_follows_the_wrapped_rows_instead_of_reserving_ten() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};

        struct Harness {
            text: String,
            queue_state: QueueState,
            attach: Vec<Attachment>,
            palette_state: PaletteState,
            height: f32,
        }

        impl App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let (_, area) = ui
                    .container(Style::column().w(900.0))
                    .children_with_response(|ui| {
                        composer(
                            ui,
                            &mut self.text,
                            false,
                            &[],
                            &mut self.queue_state,
                            &[],
                            &mut self.attach,
                            &mut self.palette_state,
                            ComposerSettings { model: "auto", ..Default::default() },
                        );
                    });
                self.height = area.rect().h;
            }
        }

        let height = |text: String| {
            let mut target = Offscreen::new(900.0, 900.0, 1.0).unwrap();
            let mut ctx = Context::new(Theme::dark());
            let mut app = Harness {
                text,
                queue_state: QueueState::default(),
                attach: Vec::new(),
                palette_state: PaletteState::default(),
                height: 0.0,
            };
            // 头一帧只量宽，第二帧才按真实宽度折行。
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);
            app.height
        };

        // 六行，每行不到编辑区宽度的一半：按真实折行只占六行。
        let six = "这是一行中文，用来量输入框的高度。\n".repeat(6);
        // 四千字：封顶十行。
        let capped = "字".repeat(4000);
        let (short, long) = (height(six), height(capped));
        assert!(
            short + 40.0 < long,
            "六行正文不该按十行留白：short={short} long={long}"
        );
    }
    /// 芯片里的文件名按字符数（不是字节）收短。
    #[test]
    fn attachment_names_are_shortened_by_chars() {
        assert_eq!(short_name("短名字", 4), "短名字");
        assert_eq!(short_name("一二三四五六", 4), "一二三四…");
    }

    /// 附件芯片显示成 `[ #n 类型 ]`：方括号 + 编号 + 类型，与 TUI 的 `[ #1 Image ]` 同形。
    #[test]
    fn attachment_chip_is_a_bracketed_number_and_kind() {
        assert_eq!(attach_label(&Attachment::new(1, "demo.png".into())), "[ #1 图片 ]");
        assert_eq!(attach_label(&Attachment::new(2, "报告.pdf".into())), "[ #2 PDF ]");
        assert_eq!(attach_label(&Attachment::new(3, "memo.txt".into())), "[ #3 文本 ]");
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
                    ComposerSettings::default(),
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
                    ComposerSettings::default(),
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
                    ComposerSettings::default(),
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
                    ComposerSettings::default(),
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
                    transcript(ui, &mut chat);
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
                                ComposerSettings::default(),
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
