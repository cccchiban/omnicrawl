//! 对话区与输入区。
//!
//! 对话区自己管滚动：`Chat::window` 按实测块高挑出盖住视窗的那几块，整列再挪一个
//! `shift`。cpui 的滚动容器没有「贴底」接口，用它会丢掉「新消息永远在最下面」。

use cpui::{IconName, Style, Ui};

use crate::attach::{self, Attachment, Kind};
use crate::chat::{Chat, BODY_PAD, GAP};
use crate::toolcard;
use crate::ui;

/// 子代理标签底部的一行：这页是只读的，发言回到主会话那格去。
///
/// 不画输入区是有意的——子代理的回合不接人手发言，摆一个发不出去的输入框只会误导。
pub fn readonly_footer(ui: &mut Ui<'_>, running: bool) {
    let theme = ui.theme();
    ui.row()
        .w_fill()
        .px(22)
        .py(12)
        .gap(8)
        .items_center()
        .children(|ui| {
            ui.icon(IconName::Terminal)
                .size(13)
                .text_color(theme.muted_foreground);
            ui.text("子代理会话 · 只读")
                .text_sm()
                .text_color(theme.muted_foreground);
            ui.spacer();
            ui.text(if running { "生成中" } else { "已结束" })
                .text_sm()
                .text_color(if running {
                    theme.accent
                } else {
                    theme.muted_foreground
                });
        });
}

/// 对话区：只画盖住视窗的那几块，滚轮改变 `Chat::scroll`。
pub fn transcript(ui: &mut Ui<'_>, chat: &mut Chat, starting: bool) {
    // 滚轮：指针落在对话区里才算数（输入框、侧栏上的滚动不归这里管）。
    let (pane_x, pane_y, pane_w, pane_h) = chat.pane;
    let (wheel, pointer) = {
        let input = ui.input();
        (input.scroll, input.pointer)
    };
    // 指针压在工具卡正文框上时让开：那一格滚轮 cpui 已经交给卡片自己的滚动容器，
    // 这里再滚一次，就成了「滚一下、卡片和对话区一起走」。
    let over_body = pointer.is_some_and(|(x, y)| chat.over_tool_body(x, y));
    if wheel != 0.0
        && !over_body
        && pointer.is_some_and(|(x, y)| {
            x >= pane_x && x <= pane_x + pane_w && y >= pane_y && y <= pane_y + pane_h
        })
    {
        chat.scroll_by(-wheel);
    }
    // 流式输出还在往下长的时候，`scroll` 是「离底部多远」，所以视野会随着新内容往上走一截。
    // 这里不做自动补偿：块高是第一帧量出来的估值，补偿会跟着估值一起抖，
    // 反而不如让用户自己再滚一下稳。

    let (start, end, shift) = chat.window();
    let mut measured: Vec<(u64, f32)> = Vec::new();
    let mut toggle: Option<u64> = None;
    let mut bodies: Vec<(f32, f32, f32, f32)> = Vec::new();
    let mut body_box = (0.0f32, 0.0f32);

    let pane = ui
        .container(Style::column().fill().overflow_hidden())
        .children_with_response(|ui| {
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
            let total = chat.blocks().len();
            let (_, body_resp) = ui.container(body).children_with_response(|ui| {
                // 每一块都要占一个容器，哪怕这帧不画它。
                //
                // cpui 的 id 是「同一父容器里第几个 container」，上一帧的矩形也按 id 记。
                // 只画窗口内的那几块时，滚动一下第一块就从「第 3 块」变成「第 7 块」，
                // 量到的高度于是串到别的块上——内容总高忽长忽短，滚动范围跟着乱跳，
                // 表现就是滚起来一顿一顿、还怎么都滚不到头。空容器把位置钉住，
                // 高度才是这一块自己的。高度为 0 的空壳不参与布局，也不占块间距。
                for index in 0..total {
                    let block = &chat.blocks()[index];
                    if index < start || index >= end {
                        ui.container(Style::column().h(0.0));
                        continue;
                    }
                    // 每块都自己带上间距（不加在窗口第一块之外的父容器 gap 上）：
                    // 间距挂在容器内，块量出来的高度就与它在窗口里排第几个无关，
                    // 滚动时不会再出现「同一块 44 一会 56」这种跳动。
                    let style = Style::column().w_fill().pt(GAP);
                    let (_, response) = ui.container(style).children_with_response(|ui| {
                        let drawn = toolcard::draw(ui, block);
                        if let Some(id) = drawn.toggle {
                            toggle = Some(id);
                        }
                        if let Some(body) = drawn.body {
                            bodies.push(body);
                        }
                    });
                    measured.push((block.id, response.rect().h));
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
    }
    // 内容可能刚变短（估高被实测校准、工具卡收起）：把偏移夹回还能滚的范围。
    chat.settle();
    // 工具卡正文框的位置只在这一帧有效：下一帧靠它判断滚轮该归谁。
    chat.set_tool_bodies(bodies);
    let bottom = body_box.0 + body_box.1;
    if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
        // 只在滚轮/翻窗/位移变化时写一行：滚动时一帧一行，翻回去能对得上账。
        crate::log::line(&format!(
            "对话区 {:.0}px，滚轮 {:.0}（偏移 {:.0} / 最多 {:.0}），可见块 {:?}，位移 {:.0}，正文顶 {:.0} 高 {:.0} 底 {:.0}，窗底 {:.0}，共 {} 块",
            chat.pane_h,
            wheel,
            chat.scroll,
            chat.max_scroll(),
            (start, end),
            shift,
            body_box.0,
            body_box.1,
            bottom,
            rect.y + rect.h,
            chat.blocks().len(),
        ));
    }
    for (id, height) in measured {
        chat.measure(id, height);
    }
    if let Some(id) = toggle {
        chat.toggle_tool(id);
    }
}

/// 空会话的欢迎页：标题 + 三条上手提示。
///
/// 这里不用 ASCII 艺术字：cpui 的等宽字体缺方块字与制表符字形，回退后会被拉歪。
/// 整块用 `empty`（图标瓦片 + 标题 + 说明 + 动作区），键位用 `kbd` 画成键帽。
fn welcome(ui: &mut Ui<'_>) {
    let _ = ui
        .empty("OmniCrawl")
        .icon(IconName::Terminal)
        .description("Desktop Client · 与 TUI 共用内核与工具表，界面独立实现。")
        .children(|ui| {
            ui.column().gap(6).children(|ui| {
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
        });
}

/// 内核还没握手时的启动画面。
fn splash(ui: &mut Ui<'_>) {
    let _ = ui
        .empty("OmniCrawl")
        .icon(IconName::Loader)
        .description("正在连接内核… 依次装配配置、工具表与 MCP，就绪后这里换成欢迎页。");
}

/// 输入区这一帧的动作。命令只回填输入框，不替用户执行。
#[derive(Default)]
pub struct ComposerAction {
    /// 点了发送按钮。
    pub send: bool,
    /// 正在生成时点了圆钮（停止）。
    pub cancel: bool,
    /// 选中的命令名。
    pub picked: Option<String>,
}

/// 输入区：排队 / 附件 / 输入框 / 命令菜单排成一列。
///
/// 外框是自绘的（底色 + 1px 描边 + 半径 22px），`textarea` 只负责编辑：组件自带那圈
/// 6px 圆角的细边与外框重合，多出来的下边框用一条 1px 底色盖掉，看着就是无边框输入区。
/// 底行里左边是键位提示、右边是发送圆钮。
/// 生成中这颗圆钮的图标从纸飞机换成停止（红色）：点它是取消当前回合，会话本身留着。
/// 命令候选菜单的滚动位置。
///
/// 菜单贴着输入框往上长，只能占 6 行，剩下的 15 条以前只能靠继续打字筛出来——
/// 滚轮完全没接。这里跟对话区一样「自己管偏移」：`top` 是当前显示的第一条，
/// `rect` 是上一帧菜单的矩形（滚轮只在指针落在其中时才算数），`query` 记着上一帧的
/// 输入内容，内容一变就回到第一条。
#[derive(Default)]
pub struct PaletteState {
    pub top: usize,
    pub query: String,
    pub rect: (f32, f32, f32, f32),
}

/// 一屏最多摆几条候选。
const PALETTE_ROWS: usize = 6;

pub fn composer(
    ui: &mut Ui<'_>,
    text: &mut String,
    running: bool,
    queue: &[String],
    palette: &[(&'static str, &'static str)],
    attach: &mut Vec<Attachment>,
    palette_state: &mut PaletteState,
) -> ComposerAction {
    let theme = ui.theme();
    let mut action = ComposerAction::default();
    ui.column().w_fill().p(16).gap(8).children(|ui| {
        if !queue.is_empty() {
            ui.text(format_args!("排队 {} 条", queue.len()))
                .text_sm()
                .muted();
            for item in queue.iter().take(3) {
                ui.text(format_args!("· {item}")).text_sm().muted();
            }
            ui.separator();
        }

        // 附件：拖进窗口的文件与「粘贴进来的一整条路径」都落在这里。正文不替用户塞
        // 路径，发出去时统一补 `#n = 路径` 的图例（见 `Desktop::submit`）。
        let mut drop_one: Option<usize> = None;
        for item in attach.iter_mut() {
            let is_image = item.kind == Kind::Image;
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(if is_image {
                    IconName::FileImage
                } else {
                    IconName::FileText
                });
                ui.text(item.chip()).text_sm().mono().truncate();
                ui.spacer();
                // 三个小动作用「只有图标 + 悬停提示」的按钮：文字按钮在附件多的时候
                // 会把文件名挤成省略号，图标按钮宽度固定，提示语挂在 tooltip 上。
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
                    .button("复制路径")
                    .icon(IconName::Copy)
                    .small()
                    .ghost()
                    .icon_only()
                    .tooltip("复制路径")
                    .clicked()
                {
                    // 只有写剪贴板这一条通道：cpui 不提供读回。
                    ui.copy_text(item.path.display().to_string());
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
            if item.open {
                // 文件名/摘要上一行已经列过，这里只画图；尺寸收着点，输入区别被图顶掉。
                attach::preview(ui, &item.path, 360.0, 200.0, false);
            }
        }
        if let Some(index) = drop_one {
            attach.retain(|item| item.index != index);
            // 编号要连号：删中间那条，后面的整体前移。
            for (position, item) in attach.iter_mut().enumerate() {
                item.index = position + 1;
            }
        }
        if !attach.is_empty() {
            ui.separator();
        }

        // 输入区外框自绘：底色、1px 描边、22px 圆角都由这里画，`textarea` 只负责编辑。
        // 外框内边距留 0：组件自带一圈 6px 圆角的细边，正好压在外框上与之重合；
        // 但组件还有一条下边框，会把正文和底行切成两半——用一条 1px 的底色盖掉它，
        // 视觉上就成了无边框输入区（cpui 0.1 没有给单个输入框去掉外框的公开接口）。
        ui.container(
            Style::column()
                .w_fill()
                .p(0)
                .gap(8)
                .bg(theme.surface)
                .border(1, theme.border)
                .rounded(22.0),
        )
        .children(|ui| {
            ui.stack().w_fill().children(|ui| {
                let _ = ui
                    .textarea(text)
                    .multiline(3)
                    .placeholder("问点什么…  拖文件进来或粘贴路径可直接加附件，/ 打开命令");
                // 只有颜色、不接点击：1px 的底条压在组件下边框上，编辑区照常可点。
                ui.container(Style::row().w_fill().h(1.0).bg(theme.surface).self_end());
            });
            // 底行：左边一行淡提示，右边一颗圆钮。
            // 一颗钮管两件事：空闲时是「发送」，生成中换成「停止」，
            // 点了就取消当前回合（会话本身留着，之后还能接着发）。
            ui.row()
                .w_fill()
                .gap(8)
                .px(10)
                .pb(10)
                .items_center()
                .children(|ui| {
                    ui.text(if running {
                        "生成中：Enter 入队 · Shift+Enter 换行 · Esc 取消"
                    } else {
                        "Enter 发送 · Shift+Enter 换行 · Esc 取消 · / 命令"
                    })
                    .text_size(11.0)
                    .muted()
                    .truncate();
                    ui.spacer();
                    if ui::send_button(ui, running) {
                        if running {
                            action.cancel = true;
                        } else {
                            action.send = true;
                        }
                    }
                });
        });

        if !palette.is_empty() {
            // 输入内容变了就回到第一条：翻到第 7 条之后接着打字，候选整批换过，
            // 停在原来的偏移上会从半截里开始显示。
            if palette_state.query != *text {
                palette_state.query = text.clone();
                palette_state.top = 0;
            }
            let max_top = palette.len().saturating_sub(PALETTE_ROWS);
            palette_state.top = palette_state.top.min(max_top);
            // 滚轮：一格翻一条，指针要落在菜单矩形里（在输入框或对话区上滚不归这儿管）。
            {
                let (wheel, pointer) = {
                    let input = ui.input();
                    (input.scroll, input.pointer)
                };
                let (rx, ry, rw, rh) = palette_state.rect;
                if wheel.abs() >= 1.0
                    && pointer
                        .is_some_and(|(x, y)| x >= rx && x <= rx + rw && y >= ry && y <= ry + rh)
                {
                    let steps = (wheel / 40.0).round() as i32;
                    palette_state.top = if steps > 0 {
                        (palette_state.top + steps as usize).min(max_top)
                    } else {
                        palette_state.top.saturating_sub((-steps) as usize)
                    };
                }
            }
            // 候选用 `menu_item`（名字 + 下面一行说明，悬停/方向键由组件管），
            // 不再是一颗按钮加一句旁白；一屏 6 条，滚轮翻页。
            let (_, menu) = ui
                .container(Style::column().w_fill())
                .children_with_response(|ui| {
                    let top = palette_state.top;
                    for (name, hint) in palette.iter().skip(top).take(PALETTE_ROWS) {
                        if ui
                            .menu_item(*name)
                            .description(*hint)
                            .icon(IconName::Terminal)
                            .clicked()
                        {
                            action.picked = Some((*name).to_string());
                        }
                    }
                });
            let rect = menu.rect();
            palette_state.rect = (rect.x, rect.y, rect.w, rect.h);
            if palette.len() > PALETTE_ROWS {
                let first = palette_state.top + 1;
                let last = (palette_state.top + PALETTE_ROWS).min(palette.len());
                ui.text(format_args!(
                    "{first}–{last} / {} 条 · 滚轮翻页",
                    palette.len()
                ))
                .text_sm()
                .muted();
            }
            ui.separator();
        }
    });
    action
}
