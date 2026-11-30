//! 对话区与输入区。
//!
//! 对话区不做逐像素滚动：按上一帧实测的块高从底部反向取一屏（`Chat::range`），
//! 翻页按钮固定在视窗顶部——cpui 的滚动容器没有 offset 接口，这是等价做法。

use cpui::{IconName, Style, Ui};

use crate::chat::{Chat, GAP};
use crate::toolcard;

/// 对话区：按实测块高从底部取一屏。
pub fn transcript(ui: &mut Ui<'_>, chat: &mut Chat) {
    let (start, end) = chat.range();
    let mut measured: Vec<(u64, f32)> = Vec::new();
    let mut toggle: Option<u64> = None;
    let mut page_up = false;
    let mut page_down = false;

    let pane = ui
        .container(Style::column().fill().overflow_hidden())
        .children_with_response(|ui| {
            // 全部装得下才贴底（新消息紧挨输入框）；翻上去看历史时改成顶对齐，
            // 否则上面被切掉的部分会变成一大片空白。
            let used = chat.used_height(start, end) + 40.0;
            let pad = if start == 0 {
                (chat.pane_h - used).max(0.0)
            } else {
                0.0
            };
            let body = Style::column().w_fill().p(20).gap(GAP);
            ui.container(body).children(|ui| {
                if pad > 1.0 {
                    ui.container(Style::column().h(pad));
                }
                if !chat.follow {
                    ui.row().w_fill().justify_center().children(|ui| {
                        if ui.button("↓ 回到最新").small().primary().clicked() {
                            page_down = true;
                        }
                    });
                } else if start > 0 {
                    ui.row().w_fill().justify_center().children(|ui| {
                        if ui
                            .button(format_args!("↑ 更早的 {start} 块"))
                            .small()
                            .clicked()
                        {
                            page_up = true;
                        }
                    });
                }

                if chat.is_empty() {
                    ui.container(Style::column().fill().items_center().justify_center())
                        .children(|ui| {
                            ui.empty("还没有对话").icon(IconName::MessageSquare);
                            ui.text("输入第一条消息，Ctrl+Enter 发送，/ 打开命令。")
                                .text_sm()
                                .muted();
                        });
                }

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
        });

    chat.pane_h = pane.1.rect().h;
    if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
        eprintln!(
            "对话区 {:.0}px，可见块 {:?}，实测 {:?}",
            chat.pane_h,
            (start, end),
            measured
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

/// 输入区：排队 / 命令菜单 / 输入框共用一个方框。
///
/// 返回 `(是否点发送, 选中的命令)`；命令只回填输入框，不替用户执行。
pub fn composer(
    ui: &mut Ui<'_>,
    text: &mut String,
    running: bool,
    queue: &[String],
    palette: &[(&'static str, &'static str)],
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

            let _ = ui
                .textarea(text)
                .multiline(3)
                .placeholder("问点什么…  / 打开命令，Ctrl+Enter 发送");

            if !palette.is_empty() {
                // 菜单最多占 6 行：再多就把对话区挤没了，剩下的靠继续输入筛选。
                for (name, hint) in palette.iter().take(6) {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if ui.button(*name).small().clicked() {
                            picked = Some((*name).to_string());
                        }
                        ui.text(*hint).text_sm().muted();
                    });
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
