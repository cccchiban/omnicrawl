//! 对话区与输入区。
//!
//! 对话区不做逐像素滚动：按上一帧实测的块高从底部反向取一屏（`Chat::range`），
//! 翻页按钮固定在视窗顶部——cpui 的滚动容器没有 offset 接口，这是等价做法。

use cpui::{IconName, Style, Ui};

use crate::attach::{self, Attachment, Kind};
use crate::chat::{BODY_PAD, Chat, GAP};
use crate::toolcard;

/// 对话区：按实测块高从底部取一屏。`starting` 为真时画启动画面而不是欢迎页。
pub fn transcript(ui: &mut Ui<'_>, chat: &mut Chat, starting: bool) {
    let (start, end) = chat.range();
    let mut measured: Vec<(u64, f32)> = Vec::new();
    let mut toggle: Option<u64> = None;
    let mut page_up = false;
    let mut page_down = false;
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
            // 翻页按钮固定在视窗顶部，不跟着正文滚：正文贴底后超出的部分会被切在
            // 上沿，按钮要是也在正文里就会被一起切掉，翻不回去。
            if !chat.follow {
                ui.row().w_fill().justify_center().children(|ui| {
                    if ui
                        .button("回到最新")
                        .icon(IconName::ChevronDown)
                        .small()
                        .primary()
                        .clicked()
                    {
                        page_down = true;
                    }
                });
            } else if start > 0 {
                ui.row().w_fill().justify_center().children(|ui| {
                    if ui
                        .button(format_args!("更早的 {start} 块"))
                        .icon(IconName::ChevronUp)
                        .small()
                        .clicked()
                    {
                        page_up = true;
                    }
                });
            }
            // 跟随时把整列内容压到底（`justify_end`）：块是按整块取的，取不满时留白落在
            // 上面；万一块高估算偏小，被切掉的也是最上面那块的头，末尾那块永远完整。
            // 翻上去看历史时改成顶对齐。
            let body = Style::column()
                .w_fill()
                .fill()
                .p(BODY_PAD)
                .gap(GAP)
                .justify_end();
            let body = if chat.follow { body } else { body.justify_start() };
            let (_, body_resp) = ui.container(body).children_with_response(|ui| {
                for block in &chat.blocks()[start..end] {
                    let (_, response) = ui
                        .container(Style::column().w_fill())
                        .children_with_response(|ui| {
                            if let Some(id) = toolcard::draw(ui, block) {
                                toggle = Some(id);
                            }
                        });
                    measured.push((block.id, response.rect().h));
                }
            });
            let rect = body_resp.rect();
            body_box = (rect.y, rect.h);
        });

    // 视窗高度按外层容器算：正文列是 `.fill()` 的，拿它自己的高度当预算会互相追着涨。
    chat.pane_h = pane.1.rect().h;
    let bottom = body_box.0 + body_box.1;
    if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
        eprintln!(
            "对话区 {:.0}px，预算 {:.0}，可见块 {:?}，估算 {:.0}，实测 {:?}，正文顶 {:.0} 高 {:.0} 底 {:.0}，窗底 {:.0}",
            chat.pane_h,
            chat.pane_h - 8.0,
            (start, end),
            chat.used_height(start, end),
            measured,
            body_box.0,
            body_box.1,
            body_box.0 + body_box.1,
            bottom,
        );
    }
    for (id, height) in measured {
        chat.measure(id, height);
    }
    if page_up {
        chat.page_up();
    }
    if page_down {
        chat.page_down();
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
                    ("Ctrl+Enter", "发送，过程中继续输入会排队"),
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

/// 输入区：排队 / 命令菜单 / 输入框共用一个方框。
///
/// 返回 `(是否点发送, 选中的命令)`；命令只回填输入框，不替用户执行。
pub fn composer(
    ui: &mut Ui<'_>,
    text: &mut String,
    running: bool,
    queue: &[String],
    palette: &[(&'static str, &'static str)],
    attach: &mut Vec<Attachment>,
) -> (bool, Option<String>) {
    let theme = ui.theme();
    let mut send = false;
    let mut picked: Option<String> = None;
    ui.column().w_fill().p(16).gap(8).children(|ui| {
        ui.container(
            Style::column()
                .w_fill()
                .p(10)
                .gap(8)
                .bg(theme.surface)
                .border(1, theme.border)
                .rounded(theme.radius_lg),
        )
        .children(|ui| {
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

            let _ = ui
                .textarea(text)
                .multiline(3)
                .placeholder("问点什么…  拖文件进来或粘贴路径可直接加附件，/ 打开命令");

            if !palette.is_empty() {
                // 菜单最多占 6 行：再多就把对话区挤没了，剩下的靠继续输入筛选。
                // 候选用 `menu_item`（名字 + 下面一行说明，悬停/方向键由组件管），
                // 不再是一颗按钮加一句旁白。
                for (name, hint) in palette.iter().take(6) {
                    if ui
                        .menu_item(*name)
                        .description(*hint)
                        .icon(IconName::Terminal)
                        .clicked()
                    {
                        picked = Some((*name).to_string());
                    }
                }
                if palette.len() > 6 {
                    ui.text(format_args!(
                        "… 还有 {} 条，继续输入可筛选",
                        palette.len() - 6
                    ))
                    .text_sm()
                    .muted();
                }
                ui.separator();
            }

            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text(if running {
                    "生成中：Ctrl+Enter 入队，Esc 取消"
                } else {
                    "Ctrl+Enter 发送 · Esc 取消 · / 命令"
                })
                .text_sm()
                .muted();
                ui.spacer();
                if ui.button("发送").primary().icon(IconName::Send).clicked() {
                    send = true;
                }
            });
        });
    });
    (send, picked)
}
