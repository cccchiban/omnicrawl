//! 外壳：侧栏、顶栏、底部一行。
//!
//! 这里不持有状态，也不发命令：数据由 `app` 传入，用户动作以返回值交回去。

use cpui::{IconName, Rect, TreeUi, Ui};

use crate::app::{Meta, Usage};
use crate::chrome::TitleAction;
use crate::git::{Change, Job, Panel as GitPanel};
use crate::views::View;

/// 自绘标题栏的高度：按钮按它居中，拖动区按它算上下边界。
pub const TITLEBAR_HEIGHT: f32 = 38.0;

/// 右侧三个窗口按钮占的宽度，左边的空白才用来拖动。
const WINDOW_BUTTONS_WIDTH: f32 = 132.0;

/// 标题栏：左边（仅在侧栏收起时）展开侧栏，右边最小化 / 最大化 / 关闭。
///
/// 系统标题栏已经在 `chrome::adopt` 里摘掉了，这一行就是唯一的一条「窗框」。
/// 左边平时不放东西（品牌在侧栏，只出现一次），侧栏收起后才在这里露出展开按钮——
/// 不然侧栏一收，界面上就没有把它叫回来的入口了。
/// 空白处按下直接把窗口交给系统拖动（双击最大化也由系统处理），
/// 按钮本身是 cpui 的 `button`：`icon_only` + `ghost`，悬停底纹由组件自己画。
pub fn titlebar(ui: &mut Ui<'_>, sidebar_collapsed: bool) -> TitleAction {
    // winit 应用窗口属性时可能把系统标题栏贴回来：每帧核一次（已摘掉时只读一次样式位）。
    crate::chrome::sync();
    let theme = ui.theme();
    let mut action = TitleAction::None;
    ui.container(
        cpui::Style::row()
            .w_fill()
            .h(TITLEBAR_HEIGHT)
            .px(12)
            .items_center()
            .bg(theme.background),
    )
    .children(|ui| {
        // 侧栏收起后，把它叫回来的按钮放这里：标题栏左边本来就是空的，也不挤拖动区。
        if sidebar_collapsed
            && ui
                .button("")
                .icon(IconName::Sidebar)
                .icon_only()
                .ghost()
                .small()
                .tooltip("展开侧边栏")
                .clicked()
        {
            action = TitleAction::ToggleSidebar;
        }
        ui.spacer();
        ui.row().gap(2).items_center().children(|ui| {
            if ui
                .button("")
                .icon(IconName::Minus)
                .icon_only()
                .ghost()
                .small()
                .tooltip("最小化")
                .clicked()
            {
                action = TitleAction::Minimize;
            }
            // 最大化与「还原」用两个不同的图形：只剩一个方框时看不出当前状态。
            let maximized = crate::chrome::is_maximized();
            let toggle = if maximized {
                IconName::WindowRestore
            } else {
                IconName::WindowMaximize
            };
            if ui
                .button("")
                .icon(toggle)
                .icon_only()
                .ghost()
                .small()
                .tooltip(if maximized { "还原" } else { "最大化" })
                .clicked()
            {
                action = TitleAction::ToggleMaximize;
            }
            if ui
                .button("")
                .icon(IconName::Close)
                .icon_only()
                .ghost()
                .small()
                .tooltip("关闭")
                .clicked()
            {
                action = TitleAction::Close;
            }
        });
    });
    // 标题区与正文用同一块背景色，中间不再画分隔线：留一条线反而像多出一层边框。
    action
}

/// 标题栏空白处的按下是否该交给系统拖动。
///
/// `pressed` 只在这一帧为真，所以这里既是「开始拖动」的判定，也是双双击的取样点：
/// 返回值里的 `bool` 表示这一次按下落在右键（按钮区）之外，`app` 用它照顾双击最大化。
pub fn titlebar_press(ui: &Ui<'_>) -> Option<(f32, f32)> {
    let input = ui.input();
    if !input.pressed {
        return None;
    }
    let (x, y) = input.pointer?;
    if y > TITLEBAR_HEIGHT {
        return None;
    }
    let (width, _) = ui.window_size();
    // 右边那排按钮有自己的点击处理，别在这里抢。
    if x > width - WINDOW_BUTTONS_WIDTH {
        return None;
    }
    Some((x, y))
}

/// 侧栏交回来的动作：换一页、把自己收起来，或者挑一个新的工作区目录。
///
/// 原来只返回 `Option<View>`，收起按钮进来以后就有了两种语义，
/// 用一个枚举明说，免得在 `Option<View>` 里塞一个假的「页面」。
/// 「挑目录」也只登记意图：真正拉起系统文件夹选择器、以及换根，都在 `app` 那边。
pub enum SidebarAction {
    /// 点了导航项。
    Go(View),
    /// 点了品牌行右边的收起按钮。
    Collapse,
    /// 点了「工作区」标题右边的打开文件夹按钮。
    OpenWorkspace,
}

/// 侧栏展开时的宽度。收起时宽度收到 0，正文随之铺满整窗。
///
/// 动画在 `app` 那边做：这里只给一个固定宽度，收展过程由外层裁剪容器按缓动值伸缩，
/// 侧栏内容保持原排版整体左移，不会因为宽度变小而重新折行、挤按钮。
pub const SIDEBAR_WIDTH: f32 = 250.0;

/// 侧栏分组标题里的「图标 + 粗体小标题」。
///
/// 图标跟最上面品牌行同一档（`font_size_heading + 2`，Windows 上是 20）：
/// 分组标题是扫读的锚点，图标得跟品牌行一样立得住，不能比下面的条目标还小。
/// 间距 4 是算过的：图标 20 + 4 = 40，标题文字仍然落在原来那条竖线上，
/// 换尺寸也不会把标题推出对齐——外层那行的 gap 留给「标题块」和右边按钮/计数。
/// 图标按 24 格网格画、四周还留白，方框给 13px 时实际只有 8px 高的一团，那才显小。
fn group_heading(ui: &mut Ui<'_>, icon: IconName, text: &str) {
    let theme = ui.theme();
    ui.row().gap(4).items_center().children(|ui| {
        ui.icon(icon)
            .size(theme.font_size_heading + 2.0)
            .text_color(theme.muted_foreground);
        ui.text(text).text_sm().muted().font_bold().truncate();
    });
}

/// 侧栏：品牌、四个入口、工作区（带打开文件夹）/ 模型 / 会话、用量。
///
/// 分三段：品牌行，以及「运行状态 + 空闲 / 版本」那一块，钉在上下两头；中间（导航、
/// 工作区、用量、任务清单）放进滚动容器。窗口一矮，以前是整列继续往下排、最后一行落到
/// 窗口外面，看着就像「下面被遮住」；现在中间自己滚，两头永远留在窗口里。
pub fn sidebar(
    ui: &mut Ui<'_>,
    meta: &Meta,
    usage: &Usage,
    todo: &[(String, bool)],
    status: &str,
    approval: &str,
    running: bool,
    view: View,
) -> Option<SidebarAction> {
    let theme = ui.theme();
    let mut collapse = false;
    let mut open_workspace = false;
    let mut picked = None;
    // 中间滚动区的上限 = 侧栏这一列从顶上算起还剩多少，再减掉上下两段。几个数都不能写死
    // （标题栏、提示条、字号、任务清单条数都会动它），按上一帧量到的算；不设上限的话，
    // 窗口一矮滚动区不会把位置让出来（cpui 的生长项不会低于上一帧的高度），
    // 整列继续往下长，底下那一段就跑到窗口外面去了。
    //
    // 注意不能用列自己的高度当基数：这一列的高度是被内容撑出来的（内容越长它越高），
    // 拿它算上限等于没有上限。用「窗口底 − 列的顶」才是外部给的那块地方。
    let (col_y, head_h, foot_h) = ui.local("sidebar-fixed", || (0.0f32, 0.0f32, 0.0f32));
    // 第一帧还没量到列的顶：先按标题栏高度估一个，下一帧就换成真实值。
    let col_y = if col_y > 0.0 { col_y } else { TITLEBAR_HEIGHT };
    let budget = (ui.window_size().1 - col_y - head_h - foot_h).max(120.0);
    let mut measured = (head_h, foot_h);
    let (_, column) = ui
        .column()
        .w(SIDEBAR_WIDTH)
        .h_fill()
        .bg(theme.surface)
        .children_with_response(|ui| {
            // 顶部：品牌与版本。收起按钮在这里，窗口再矮也得点得到。
            let (_, head) = ui
                .container(
                    cpui::Style::column()
                        .w_fill()
                        .px(16)
                        .pt(16)
                        .pb(2)
                        .gap(10),
                )
                .children_with_response(|ui| {
                    // 品牌行右侧放收起按钮：侧栏自己的开关留在自己头上，跟浏览器/编辑器的习惯一致。
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.icon(IconName::Terminal);
                        ui.heading("OmniCrawl");
                        ui.spacer();
                        if ui
                            .button("")
                            .icon(IconName::Sidebar)
                            .icon_only()
                            .ghost()
                            .tooltip("收起侧边栏")
                            .clicked()
                        {
                            collapse = true;
                        }
                    });
                    ui.text(format_args!("Desktop {}", env!("CARGO_PKG_VERSION")))
                        .text_sm()
                        .muted();
                });
            measured.0 = head.rect().h;
            // 中部：放不下时在这里滚。滚动条只在悬停/拖动时浮出来，不占常驻宽度。
            ui.scroll()
                .w_fill()
                .h_fill()
                .max_h(budget)
                .px(16)
                .pt(8)
                .pb(6)
                .gap(10)
                .children(|ui| {
                    picked = sidebar_sections(ui, meta, usage, todo, view, &mut open_workspace);
                });
            // 底部：运行状态、回合状态与版本。不参与滚动，窗口再矮也留在最下面。
            let (_, foot) = ui
                .container(cpui::Style::column().w_fill().px(16).pt(6).pb(16))
                .children_with_response(|ui| {
                    ui.separator();
                    // 和「工作区」标题同一条竖线：图标贴内容左边缘，标题紧跟其后。
                    ui.row()
                        .w_fill()
                        .pt(8)
                        .pb(4)
                        .gap(8)
                        .items_center()
                        .children(|ui| {
                            group_heading(ui, IconName::Info, "运行状态");
                        });
                    telemetry(ui, meta, usage, status, approval);
                    ui.row().w_fill().pt(8).items_center().children(|ui| {
                        ui.text(if running { "回合进行中" } else { "空闲" })
                            .text_sm()
                            .text_color(if running {
                                theme.accent
                            } else {
                                theme.muted_foreground
                            });
                        ui.spacer();
                        ui.text(format_args!("v{}", env!("CARGO_PKG_VERSION")))
                            .text_size(11.0)
                            .text_color(theme.muted_foreground);
                    });
                });
            measured.1 = foot.rect().h;
            if std::env::var_os("OMNI_DEBUG_LAYOUT").is_some() {
                let f = foot.rect();
                crate::log::line(&format!(
                    "侧栏 列顶 {:.0} 头 {:.0} 脚 {:.0} 上限 {budget:.0} 脚顶 {:.0} 脚底 {:.0}",
                    col_y,
                    measured.0,
                    measured.1,
                    f.y,
                    f.y + f.h
                ));
            }
        });
    ui.local_mut("sidebar-fixed", || (0.0f32, 0.0f32, 0.0f32), |v| {
        *v = (column.rect().y, measured.0, measured.1);
    });
    // 收起优先于换页与挑目录：这一帧都没点的话三个标记仍是初始值。
    if collapse {
        return Some(SidebarAction::Collapse);
    }
    if open_workspace {
        return Some(SidebarAction::OpenWorkspace);
    }
    picked.map(SidebarAction::Go)
}

/// 侧栏中段：导航、工作区、本轮用量、任务清单。返回这一帧点到的页面。
///
/// 单独拆出来是为了让 [`sidebar`] 把整段塞进滚动容器：`children` 闭包里再套一层，
/// 这一百多行会多出四级缩进，读起来就没法看了。
fn sidebar_sections(
    ui: &mut Ui<'_>,
    meta: &Meta,
    usage: &Usage,
    todo: &[(String, bool)],
    view: View,
    open_workspace: &mut bool,
) -> Option<View> {
    let theme = ui.theme();
    let mut next = None;
    ui.separator();
    // 导航用 cpui 的 `sidebar_item`（悬停/选中底纹由组件自己画，键盘也有焦点环），
    // 不再拿 `button().primary()` 顶：主按钮是「做一件事」，导航是「换个页面」。
    let mut current = view;
    ui.column().w_fill().gap(2).children(|ui| {
        // 分组标题一律用同一套「图标 + 粗体小标题」，都从内容左边缘起笔；
        // 不能有的用 `sidebar_label`（自带 8px 左内边距）、有的用图标行，
        // 否则几个标题会落在 16 / 24 / 48 三条竖线上，看着就是没对齐。
        ui.row()
            .w_fill()
            .pt(8)
            .pb(4)
            .gap(8)
            .items_center()
            .children(|ui| {
                group_heading(ui, IconName::Compass, "导航");
            });
        ui.sidebar_item(&mut current, View::Chat, "对话")
            .icon(IconName::MessageSquare);
        ui.sidebar_item(&mut current, View::Sessions, "会话")
            .icon(IconName::FileText);
        ui.sidebar_item(&mut current, View::Settings, "设置")
            .icon(IconName::Settings);
        ui.sidebar_item(&mut current, View::Tasks, "任务")
            .icon(IconName::PanelRight);
    });
    if current != view {
        next = Some(current);
    }

    ui.separator();
    // 分组标题带内置图标：和导航项同一套字形，扫读时不用先读字。
    // 标题整块贴着内容左边缘起笔（图标在最左、文字紧跟），下面那几行
    // 路径 / 模型 / 会话也在这条线上，标题和内容才不会一左一右错开。
    // 上下留白留在整行上（不是留在标题里），图标才不会相对文字浮高一截。
    // 标题右边留一颗打开文件夹的钮：换工作区的入口就摆在工作区自己头上，
    // 不必先翻到设置页再从登记过的项目里挑。
    ui.row()
        .w_fill()
        .pt(8)
        .pb(4)
        .gap(8)
        .items_center()
        .children(|ui| {
            group_heading(ui, IconName::Folders, "工作区");
            ui.spacer();
            if ui
                .button("")
                .icon(IconName::FolderOpen)
                .icon_only()
                .ghost()
                // 小号：默认按钮 32 高，会把这一行撑得比其他分组标题高出半行。
                .small()
                .tooltip("打开工作区文件夹")
                .clicked()
            {
                *open_workspace = true;
            }
        });
    ui.text(meta.workspace.as_str()).text_sm().truncate();
    ui.text("模型").text_sm().muted();
    ui.text(meta.model.as_str()).text_sm();
    ui.text("会话").text_sm().muted();
    ui.text(if meta.session.is_empty() {
        "（内核未返回会话 ID）"
    } else {
        meta.session.as_str()
    })
    .text_sm()
    .mono();

    ui.separator();
    // 和「工作区」标题同一条竖线：图标贴内容左边缘，标题紧跟其后。
    ui.row()
        .w_fill()
        .pt(8)
        .pb(4)
        .gap(8)
        .items_center()
        .children(|ui| {
            group_heading(ui, IconName::Timer, "本轮用量");
        });
    ui.text(usage.token_line()).text_sm();
    ui.text(usage.rate_line()).text_sm().muted();

    // 任务清单放侧栏（TUI 也是侧面板），免得把输入区顶高。
    if !todo.is_empty() {
        let done = todo.iter().filter(|(_, ok)| *ok).count();
        ui.separator();
        // 标题也用同一套「图标 + 粗体小标题」，否则它比别的分组标题左出一截。
        ui.row()
            .w_fill()
            .pt(8)
            .pb(4)
            .gap(8)
            .items_center()
            .children(|ui| {
                group_heading(ui, IconName::ClipboardCheck, "任务清单");
                ui.text(format_args!("{done}/{}", todo.len()))
                    .text_sm()
                    .muted();
            });
        // 勾用图标，不手打 `▣/▢`：图标是 cpui 组件，字距与基线由它自己算。
        // 条目比标题再缩进 8：和导航项（`sidebar_item` 自带 8px 内边距）同一个层级，
        // 侧栏里两张清单才不会一张贴边、一张缩进。
        let done_color = crate::ink::on(&theme, theme.surface, theme.success);
        for (step, completed) in todo.iter().take(6) {
            ui.row()
                .w_fill()
                .px(8)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.icon(if *completed {
                        IconName::SquareCheck
                    } else {
                        IconName::Circle
                    })
                    .text_color(if *completed {
                        // 侧栏底色是 surface：浅色主题的原样绿只有 3 左右，压一下才够读。
                        done_color
                    } else {
                        theme.muted_foreground
                    });
                    ui.text(step.as_str()).text_sm().truncate();
                });
        }
        if todo.len() > 6 {
            ui.text(format_args!("… 还有 {} 条", todo.len() - 6))
                .text_sm()
                .muted();
        }
    }

    // 遥测块不在这里：它是「随时要看一眼」的状态，跟着底部的回合行一起钉住
    // （见 `sidebar`），窗口矮的时候不至于被滚出去。
    next
}

/// 发送 / 停止：同一颗圆钮，图标跟着回合状态换。
///
/// 外形照 Codex 客户端 composer 右下角那颗：直径 30 的实心圆形、中间一支上箭头
/// （`IconName::ArrowUp`）。三态只用颜色区分，位置、大小、命中区都不动：
///
/// - 有字（`armed`）：填充前景色——浅色主题下是黑底白箭，深色主题下是白底黑箭，
///   和 Codex 的「可发送」态一致，是整块输入区最重的一笔；
/// - 空着：同一颗圆，填充压到前景色 8%，箭头退成 muted，像 Codex 的禁用态；
/// - 回合进行中：红底方块（`IconName::Stop`），点一下中断。
///
/// 以前这一段画的是用户给的那张黄色循环箭头：图标按几何现算成位图（距离场求覆盖率），
/// 点一下还要它转一整圈。现在图标直接交给框架的画笔（`painter.icon`）：矢量绘制，
/// 深浅两套主题都对得上；悬停与按下的淡底也画在同一层 `canvas` 里——它自己就是命中区。
pub fn send_button(ui: &mut Ui<'_>, running: bool, armed: bool) -> bool {
    // 发送与停止共用位置。按下和松开跨过状态切换时，旧点击不能触发新动作。
    ui.key(("send-button", running), |ui| {
        draw_send_button(ui, running, armed)
    })
}

fn draw_send_button(ui: &mut Ui<'_>, running: bool, armed: bool) -> bool {
    let theme = ui.theme();
    let side = 30.0;
    // 正圆：半径吃满边长的一半。
    let radius = side / 2.0;
    // 圆钮里图标是方的，四周留白要比方钮多一点才不显挤。
    let inset = 8.0;
    let (icon, fill, ink, label) = if running {
        (
            IconName::Stop,
            theme.danger,
            theme.danger_foreground,
            "停止生成",
        )
    } else if armed {
        (
            IconName::ArrowUp,
            theme.foreground,
            theme.background,
            "发送",
        )
    } else {
        // 空输入：同一颗圆压到几乎透明，箭头退成灰，只留个位置。
        (
            IconName::ArrowUp,
            theme.foreground.alpha(0.08),
            theme.muted_foreground,
            "发送",
        )
    };
    ui.canvas(side, side)
        .rounded(radius)
        .aria_label(label)
        .paint(|painter| {
            let (w, h) = painter.size();
            let square = Rect::new(0.0, 0.0, w, h);
            // 实心方钮：悬停 / 按下再压一层很淡的提亮。
            painter.rounded(square, radius, fill);
            painter.icon(
                icon,
                Rect::new(inset, inset, w - inset * 2.0, h - inset * 2.0),
                ink,
            );
            let response = painter.response();
            let tint = if response.pressed() {
                0.18
            } else if response.hovered() {
                0.10
            } else {
                return;
            };
            painter.rounded(square, radius, theme.foreground.alpha(tint));
        })
        .clicked()
}

/// 底部一行（遥测）：模型、状态、审批、模式、速率、工作区、版本。
///
/// 以前这些都挂在对话区顶上，占了首屏最值钱的一行；现在统一收在窗口最下面。
/// 遥测块：模型 / 状态 / 审批 / 速率 / 版本。
///
/// 原先它是横贯窗口底部的一条（`footer`），把输入区整体顶上去一截。挪进侧栏之后
/// 宽度只有 218px，字号必须跟着降一档（11px），一行放不下就拆成几行：模型名最长，
/// 单独一行；其余几项合并在第二行，超出部分截断而不是换行，免得把这个块撑高。
pub fn telemetry(ui: &mut Ui<'_>, meta: &Meta, usage: &Usage, status: &str, approval: &str) {
    let theme = ui.theme();
    ui.column().w_fill().gap(3).children(|ui| {
        ui.text(if meta.model.is_empty() {
            "未配置模型"
        } else {
            meta.model.as_str()
        })
        .text_size(11.5)
        .truncate();
        ui.text(format_args!("{status} · 审批 {approval}"))
            .text_size(11.0)
            .muted()
            .truncate();
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.text(usage.rate_line()).text_size(11.0).muted();
            if !meta.mode.is_empty() {
                ui.text(format_args!("· {} 模式", meta.mode))
                    .text_size(11.0)
                    .text_color(theme.accent)
                    .truncate();
            }
        });
    });
}

/// Git 面板点出来的动作。
pub enum GitAction {
    None,
    Close,
    Refresh,
    /// 要跑一条写命令（暂存 / 提交 / 切分支…）。
    Run(Job),
}

/// Git 面板每块最多列这么多行：没被忽略的构建目录能列到几千行，把面板拖死没必要。
const GIT_ROWS: usize = 200;

/// 右侧 Git 面板的宽度。收放动画、正文宽度预算都以它为准，别在两处各写一个 300。
pub const GIT_PANEL_WIDTH: f32 = 300.0;

/// 右侧 Git 面板：分支与同步按钮一行、文件清单、底部提交框。
///
/// 宽度固定 [`GIT_PANEL_WIDTH`]：这一列只解决「看改了什么、随手提一次」，不跟对话区抢主要空间。
/// 写操作一律以 `Job` 交回去，由 `app` 丢进后台线程——界面这一帧不等 git。
pub fn git_panel(ui: &mut Ui<'_>, panel: &mut GitPanel) -> GitAction {
    let theme = ui.theme();
    let hover = theme.muted;
    let mut action = GitAction::None;
    let busy = panel.busy();
    ui.column()
        .w(GIT_PANEL_WIDTH)
        .h_fill()
        .bg(theme.surface)
        .children(|ui| {
            ui.row()
                .w_fill()
                .h(38.0)
                .px(10)
                .gap(2)
                .items_center()
                .children(|ui| {
                    // 分支名兼切换入口：点开就是本地分支表。
                    let branch = panel
                        .status()
                        .map(|status| status.branch.clone())
                        .unwrap_or_else(|| "—".to_string());
                    // 名字按字数给宽：短分支名不该拖出一大截空白，长名字截断了事。
                    let name_w = (branch.chars().count() as f32 * 7.5).clamp(24.0, 96.0);
                    let (_, branch_hit) = ui
                        .container(
                            cpui::Style::row()
                                .h(26.0)
                                .px(6)
                                .gap(4)
                                .items_center()
                                .rounded(theme.radius_sm),
                        )
                        .hover(move |style| style.bg(hover))
                        .children_with_response(|ui| {
                            ui.icon(IconName::GitBranch)
                                .size(13)
                                .text_color(theme.muted_foreground);
                            ui.text(branch.as_str()).text_sm().truncate().w(name_w);
                            ui.icon(IconName::ChevronDown)
                                .size(10)
                                .text_color(theme.muted_foreground);
                        });
                    ui.dropdown_menu(&branch_hit).children(|ui| {
                        let (current, branches) = match panel.status() {
                            Some(status) => (status.branch.clone(), status.branches.clone()),
                            None => (String::new(), Vec::new()),
                        };
                        if branches.is_empty() {
                            ui.menu_label("还没有本地分支");
                        }
                        for name in branches {
                            let on = name == current;
                            if ui.menu_item(name.as_str()).checked(on).clicked() && !on {
                                action = GitAction::Run(Job::Checkout(name.clone()));
                            }
                        }
                    });
                    // 领先 / 落后本地分支多少个提交：只用箭头 + 数字，和 git 自己的口味一致。
                    if let Some(status) = panel.status() {
                        if status.ahead > 0 {
                            ui.text(format_args!("↑{}", status.ahead))
                                .text_size(11.0)
                                .text_color(theme.muted_foreground);
                        }
                        if status.behind > 0 {
                            ui.text(format_args!("↓{}", status.behind))
                                .text_size(11.0)
                                .text_color(theme.muted_foreground);
                        }
                    }
                    ui.spacer();
                    // 拉取 / 推送放在最显眼的位置：这两件事一天要做很多次。
                    if ui
                        .button("")
                        .icon(IconName::ArrowDown)
                        .icon_only()
                        .ghost()
                        .small()
                        .tooltip("拉取")
                        .disabled(busy)
                        .clicked()
                    {
                        action = GitAction::Run(Job::Pull);
                    }
                    if ui
                        .button("")
                        .icon(IconName::ArrowUp)
                        .icon_only()
                        .ghost()
                        .small()
                        .tooltip("推送")
                        .disabled(busy)
                        .clicked()
                    {
                        action = GitAction::Run(Job::Push);
                    }
                    // 低频动作收进「⋯」，和图里那个菜单一个思路。
                    let more = ui
                        .button("")
                        .icon(IconName::More)
                        .icon_only()
                        .ghost()
                        .small()
                        .tooltip("更多")
                        .response();
                    ui.dropdown_menu(&more).children(|ui| {
                        if ui.menu_item("获取（fetch）").clicked() {
                            action = GitAction::Run(Job::Fetch);
                        }
                        if ui.menu_item("储藏更改").clicked() {
                            action = GitAction::Run(Job::Stash);
                        }
                        ui.menu_separator();
                        if ui.menu_item("暂存全部更改").clicked() {
                            action = GitAction::Run(Job::StageAll);
                        }
                        if ui.menu_item("取消全部暂存").clicked() {
                            action = GitAction::Run(Job::UnstageAll);
                        }
                        ui.menu_separator();
                        if ui.menu_item("刷新").clicked() {
                            action = GitAction::Refresh;
                        }
                    });
                    if ui
                        .button("")
                        .icon(IconName::Close)
                        .icon_only()
                        .ghost()
                        .small()
                        .tooltip("关闭 Git 面板")
                        .clicked()
                    {
                        action = GitAction::Close;
                    }
                });
            ui.separator();
            ui.scroll()
                .w_fill()
                .h_fill()
                .px(10)
                .py(8)
                .gap(2)
                .children(|ui| {
                    let (error, status, selected) = panel.view();
                    match (error, status) {
                        (Some(err), _) => {
                            ui.text(err).text_sm().text_color(theme.danger);
                        }
                        (None, None) => {
                            ui.text("正在读取 git 状态…").text_sm().muted();
                        }
                        (None, Some(status)) => {
                            if status.total() == 0 {
                                ui.text("工作区干净，没有待提交的改动").text_sm().muted();
                                return;
                            }
                            // 已暂存 / 更改 / 未跟踪：三组各自一棵目录树。分组不是为了好看——
                            // 树的行里放不下勾选框，「进没进索引」只能靠文件落在哪一组来说。
                            let staged: Vec<&Change> = status
                                .changes
                                .iter()
                                .filter(|change| change.staged)
                                .collect();
                            let unstaged: Vec<&Change> = status
                                .changes
                                .iter()
                                .filter(|change| !change.staged)
                                .collect();
                            let untracked: Vec<&Change> = status.untracked.iter().collect();
                            let mut budget = GIT_ROWS;
                            // `+N −M` 是整份已跟踪改动（`diff HEAD`）的合计：写在最上面那组的
                            // 标题上，前面标个「共」——两组各写一个同样的数，反而看不出哪个是哪个。
                            let mut diff = Some((status.insertions, status.deletions));
                            if !staged.is_empty() {
                                let one = change_section(
                                    ui,
                                    format_args!("已暂存的更改 {}", staged.len()),
                                    diff.take(),
                                    &staged,
                                    false,
                                    selected,
                                    busy,
                                    &mut budget,
                                );
                                if let Some(job) = one {
                                    action = GitAction::Run(job);
                                }
                            }
                            if !unstaged.is_empty() {
                                if !staged.is_empty() {
                                    ui.separator();
                                }
                                let one = change_section(
                                    ui,
                                    format_args!("更改 {}", unstaged.len()),
                                    diff.take(),
                                    &unstaged,
                                    true,
                                    selected,
                                    busy,
                                    &mut budget,
                                );
                                if let Some(job) = one {
                                    action = GitAction::Run(job);
                                }
                            }
                            if !untracked.is_empty() {
                                if !staged.is_empty() || !unstaged.is_empty() {
                                    ui.separator();
                                }
                                let one = change_section(
                                    ui,
                                    format_args!("未跟踪的文件 {}", untracked.len()),
                                    None,
                                    &untracked,
                                    true,
                                    selected,
                                    busy,
                                    &mut budget,
                                );
                                if let Some(job) = one {
                                    action = GitAction::Run(job);
                                }
                            }
                        }
                    }
                });
            // 提交框固定在底部：清单再长也不该把它挤下去，这是这一列唯一的出口。
            ui.separator();
            ui.container(cpui::Style::column().w_fill().px(10).py(8).gap(6))
                .children(|ui| {
                    if let Some((ok, text)) = panel.notice() {
                        let ink = if ok {
                            crate::ink::on(&theme, theme.surface, theme.success)
                        } else {
                            theme.danger
                        };
                        ui.text(text).text_size(11.0).text_color(ink).truncate();
                    }
                    if busy {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Loader).size(12).text_color(theme.accent);
                            ui.text("正在执行…").text_size(11.0).muted();
                        });
                    }
                    let (staged, total) = match panel.status() {
                        Some(status) => (status.staged(), status.total()),
                        None => (0, 0),
                    };
                    // 手上没有暂存的改动就整包提交：和 VS Code 的默认一致（先全 add 再 commit）。
                    let stage_all = staged == 0;
                    let count = if stage_all { total } else { staged };
                    let empty = panel.message().trim().is_empty();
                    let _ = ui
                        .textarea(panel.message_mut())
                        .multiline(3)
                        .w_fill()
                        .placeholder("提交信息");
                    // 输入框这一帧刚写进去的字也在里面，所以取在画完之后。
                    let message = panel.message().to_string();
                    ui.row().w_fill().gap(4).items_center().children(|ui| {
                        let label = if stage_all {
                            format!("提交全部 {count} 个文件")
                        } else {
                            format!("提交 {count} 个文件")
                        };
                        if ui
                            .button(label)
                            .primary()
                            .w_fill()
                            .disabled(busy || empty || total == 0)
                            .clicked()
                        {
                            action = GitAction::Run(Job::Commit {
                                message: message.clone(),
                                push: false,
                                stage_all,
                            });
                        }
                        let chevron = ui
                            .button("")
                            .icon(IconName::ChevronDown)
                            .icon_only()
                            .ghost()
                            .small()
                            .tooltip("提交并推送")
                            .disabled(busy || empty || total == 0)
                            .response();
                        ui.dropdown_menu(&chevron).children(|ui| {
                            if ui.menu_item("提交并推送").clicked() {
                                action = GitAction::Run(Job::Commit {
                                    message: message.clone(),
                                    push: true,
                                    stage_all,
                                });
                            }
                        });
                    });
                });
        });
    action
}

/// 分组标题：左边整组勾选框（全选/全不选）+ 名字，右边这组的增删行数。
///
/// 三态：整组都进索引 = 勾上，只进了一部分 = 半勾（短横），一个都没进 = 空。点一下把
/// 整组推到相反的状态——一行行点勾选框时，每点一次都要等一条 git 命令跑完（期间整列
/// 都按在 `disabled` 上），改动一多就没法把整组选上。
///
/// 返回要点的那一下：`Some(true)` 整组暂存，`Some(false)` 整组取消暂存。
fn group_header(
    ui: &mut Ui<'_>,
    title: impl std::fmt::Display,
    diff: Option<(u32, u32)>,
    changes: &[&Change],
    busy: bool,
) -> Option<bool> {
    let theme = ui.theme();
    let mut toggle = None;
    let staged = changes.iter().filter(|change| change.staged).count();
    let all = !changes.is_empty() && staged == changes.len();
    // 未跟踪的那一组永远是「还没进索引」，半勾对它们没有意义。
    let partial = staged > 0 && !all;
    let mut checked = all;
    ui.row()
        .w_fill()
        .h(26.0)
        .gap(6)
        .items_center()
        .children(|ui| {
            if ui
                .checkbox(&mut checked, "")
                .indeterminate(partial)
                .disabled(busy || changes.is_empty())
                .tooltip(if all {
                    format!("取消暂存这 {} 个文件", changes.len())
                } else {
                    format!("暂存这 {} 个文件", changes.len())
                })
                .changed()
            {
                toggle = Some(!all);
            }
            ui.text(title).text_sm().muted();
            ui.spacer();
            if let Some((insertions, deletions)) = diff {
                let plus = crate::ink::on(&theme, theme.surface, theme.success);
                let minus = crate::ink::on(&theme, theme.surface, theme.danger);
                // 「共」：这份增删是整份已跟踪改动的合计（`diff HEAD`），不是这一组的。
                ui.text("共")
                    .text_size(11.0)
                    .text_color(theme.muted_foreground);
                if insertions > 0 {
                    ui.text(format_args!("+{insertions}"))
                        .text_size(11.0)
                        .text_color(plus);
                }
                if deletions > 0 {
                    ui.text(format_args!("-{deletions}"))
                        .text_size(11.0)
                        .text_color(minus);
                }
            }
        });
    toggle
}

/// 一整组要跑的那一条：暂存 / 取消暂存合并成一次 `git add --`，不逐个发。
///
/// 逐个发会被 `Panel::start` 的「上一件没做完就忽略」挡掉大半——那正是「怎么点都选不全」
/// 的来源。一次带上全部路径，git 自己会跑完。
fn group_job(changes: &[&Change], stage: bool) -> Job {
    let paths = changes
        .iter()
        .map(|change| change.path.clone())
        .collect::<Vec<_>>();
    if stage {
        Job::Stage(paths)
    } else {
        Job::Unstage(paths)
    }
}

/// 一组改动：标题行（整组勾选框 + 名字 + 行数）+ 一棵目录树。
///
/// `stage` 是这一组「点一下」的方向：已暂存的那组点一下是取消暂存，其余两组是暂存。
/// 返回这一帧要点的那一条命令（一帧里最多点中一处，谁先中就用谁）。
fn change_section<'c>(
    ui: &mut Ui<'_>,
    title: impl std::fmt::Display,
    diff: Option<(u32, u32)>,
    changes: &[&'c Change],
    stage: bool,
    selected: &mut Option<String>,
    busy: bool,
    budget: &mut usize,
) -> Option<Job> {
    let mut job = None;
    if let Some(stage_all) = group_header(ui, title, diff, changes, busy) {
        job = Some(group_job(changes, stage_all));
    }
    // 树只画放得下的那些：没被忽略的构建目录能列到几千行，把面板拖死没必要。
    let shown = changes.len().min(*budget);
    *budget -= shown;
    if shown > 0 {
        let root = tree_of(&changes[..shown]);
        ui.tree(selected).children(|tree| {
            for dir in &root.dirs {
                if let Some(one) = dir_rows(tree, dir, stage, busy) {
                    job = Some(one);
                }
            }
            for change in &root.files {
                if let Some(one) = file_row(tree, change, stage, busy) {
                    job = Some(one);
                }
            }
        });
    }
    if shown < changes.len() {
        ui.text(format_args!("… 还有 {} 条", changes.len() - shown))
            .text_sm()
            .muted();
    }
    job
}

/// 目录树上的一个目录。字段都是路径的切片，不另存一份字符串。
struct Dir<'a> {
    /// 这一段的名字，就是树上那一行显示的字。
    name: &'a str,
    /// 仓库内相对路径（根是空串）：树的 key 用它，右键菜单也靠它报数。
    path: &'a str,
    dirs: Vec<Dir<'a>>,
    files: Vec<&'a Change>,
}

impl Dir<'_> {
    /// 这个目录（含子目录）下一共有几条改动。
    fn count(&self) -> usize {
        self.files.len() + self.dirs.iter().map(Dir::count).sum::<usize>()
    }

    /// 整目录的路径清单：右键「暂存此目录」要一次性交给 git，不逐个发。
    fn paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self
            .files
            .iter()
            .map(|change| change.path.clone())
            .collect();
        for dir in &self.dirs {
            paths.extend(dir.paths());
        }
        paths
    }
}

/// 树上的 key：目录与文件各加一个前缀，免得「`a/b` 既是文件又是目录」时撞成同一个 id。
fn dir_key(path: &str) -> String {
    format!("d:{path}")
}

fn file_key(path: &str) -> String {
    format!("f:{path}")
}

/// 把一列改动排成目录树，返回一个不显示的根：顶层的目录和文件都挂在它下面。
///
/// 每帧现排一次：几百个路径做个前缀比较，比缓存住再判断什么时候失效省事——`Status`
/// 每两秒就换一份新的，缓存多半也是白存。
fn tree_of<'c>(changes: &[&'c Change]) -> Dir<'c> {
    let mut root = Dir {
        name: "",
        path: "",
        dirs: Vec::new(),
        files: Vec::new(),
    };
    for &change in changes {
        let mut here = &mut root;
        let mut rest = change.path.as_str();
        // 路径本身就是树的地图：一段段往下走，没有的目录当场建一个。
        while let Some((head, tail)) = rest.split_once('/') {
            let at = match here.dirs.iter().position(|dir| dir.name == head) {
                Some(at) => at,
                None => {
                    // 目录的路径是文件路径去掉后面几段：切片借的还是同一份字符串。
                    let path = &change.path[..change.path.len() - tail.len() - 1];
                    here.dirs.push(Dir {
                        name: head,
                        path,
                        dirs: Vec::new(),
                        files: Vec::new(),
                    });
                    here.dirs.len() - 1
                }
            };
            let next = &mut here.dirs[at];
            here = next;
            rest = tail;
        }
        here.files.push(change);
    }
    sort_tree(&mut root);
    root
}

/// 目录在前、文件在后，各自按名字排（字节序，和 `git status` 列清单的顺序一致）。
fn sort_tree(dir: &mut Dir<'_>) {
    dir.dirs.sort_by(|a, b| a.name.cmp(b.name));
    dir.files
        .sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
    for child in &mut dir.dirs {
        sort_tree(child);
    }
}

/// 一个目录节点：可展开的一组子目录与文件。
///
/// 默认展开——面板本来就不高，一进来先看见「改了哪几个文件」才是这张表的本分；想收
/// 的时候点箭头，展开状态由 cpui 的树按 id 自己记着。
fn dir_rows(
    tree: &mut TreeUi<'_, '_, String>,
    dir: &Dir<'_>,
    stage: bool,
    busy: bool,
) -> Option<Job> {
    let mut job = None;
    let response = tree
        .item(dir_key(dir.path), dir.name)
        .icon(IconName::Folder)
        .default_open(true)
        .children(|tree| {
            for child in &dir.dirs {
                if let Some(one) = dir_rows(tree, child, stage, busy) {
                    job = Some(one);
                }
            }
            for change in &dir.files {
                if let Some(one) = file_row(tree, change, stage, busy) {
                    job = Some(one);
                }
            }
        });
    // 右键整目录：改动散在几十个子目录里时，一个个点文件太慢。
    let count = dir.count();
    let label = if stage {
        "暂存此目录"
    } else {
        "取消暂存此目录"
    };
    tree.ui().context_menu(&response).children(|ui| {
        if !busy
            && ui
                .menu_item(format_args!("{label}（{count} 个文件）"))
                .clicked()
        {
            job = Some(paths_job(dir.paths(), stage));
        }
    });
    job
}

/// 一个文件节点：一行 `M app.rs`，前面的字母就是状态（和面板上半段的记号一致）。
///
/// 树的行里放不下勾选框，「进没进索引」交给所在的那一组去说（已暂存 / 更改）；单文件
/// 的暂存改成双击，右键菜单里也有一份同样的——和目录那边是同一套操作。
fn file_row(
    tree: &mut TreeUi<'_, '_, String>,
    change: &Change,
    stage: bool,
    busy: bool,
) -> Option<Job> {
    let response = tree
        .item(
            file_key(&change.path),
            format_args!("{} {}", change.mark.letter(), change.name),
        )
        .icon(IconName::File)
        .show();
    let mut job = None;
    if !busy && response.submitted() {
        job = Some(paths_job(vec![change.path.clone()], stage));
    }
    let label = if stage {
        "暂存这个文件"
    } else {
        "取消暂存这个文件"
    };
    tree.ui().context_menu(&response).children(|ui| {
        if !busy && ui.menu_item(label).clicked() {
            job = Some(paths_job(vec![change.path.clone()], stage));
        }
    });
    job
}

/// 暂存 / 取消暂存这几个路径：`stage` 决定方向。
fn paths_job(paths: Vec<String>, stage: bool) -> Job {
    if stage {
        Job::Stage(paths)
    } else {
        Job::Unstage(paths)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Mark;

    /// 整组勾选要并成**一条**命令：逐个发会被「上一件没做完就忽略」挡掉大半，
    /// 表现就是「怎么点都选不全」。
    #[test]
    fn group_toggle_folds_the_whole_group_into_one_job() {
        let changes = vec![
            Change {
                mark: Mark::Modified,
                name: "app.rs".to_string(),
                path: "desktop/src/app.rs".to_string(),
                staged: false,
            },
            Change {
                mark: Mark::Modified,
                name: "my file.rs".to_string(),
                path: "desktop/src/my file.rs".to_string(),
                staged: false,
            },
        ];
        let refs: Vec<&Change> = changes.iter().collect();
        match group_job(&refs, true) {
            Job::Stage(paths) => {
                assert_eq!(paths, vec!["desktop/src/app.rs", "desktop/src/my file.rs"]);
            }
            other => panic!("整组暂存该走 Stage，实际 {:?}", job_kind(&other)),
        }
        match group_job(&refs, false) {
            Job::Unstage(paths) => assert_eq!(paths.len(), 2),
            other => panic!("整组取消暂存该走 Unstage，实际 {:?}", job_kind(&other)),
        }
    }

    fn job_kind(job: &Job) -> &'static str {
        match job {
            Job::Stage(_) => "Stage",
            Job::Unstage(_) => "Unstage",
            Job::StageAll => "StageAll",
            Job::UnstageAll => "UnstageAll",
            Job::Commit { .. } => "Commit",
            Job::Stash => "Stash",
            Job::Pull => "Pull",
            Job::Push => "Push",
            Job::Fetch => "Fetch",
            Job::Checkout(_) => "Checkout",
        }
    }

    /// 分组标题那个勾选框要真能点：三态（空 / 半勾 / 勾上）+ 点一下整组翻面。
    #[test]
    fn group_checkbox_is_clickable_and_reports_the_flip() {
        use cpui::{App, Context, Offscreen, Theme, Ui};

        struct Probe {
            changes: Vec<Change>,
            busy: bool,
            toggled: Option<bool>,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w_fill().p(8).children(|ui| {
                    let refs: Vec<&Change> = self.changes.iter().collect();
                    if let Some(stage) = group_header(
                        ui,
                        format_args!("更改 {}", refs.len()),
                        Some((3, 1)),
                        &refs,
                        self.busy,
                    ) {
                        self.toggled = Some(stage);
                    }
                });
            }
        }

        fn change(staged: bool) -> Change {
            Change {
                mark: Mark::Modified,
                name: "app.rs".to_string(),
                path: "desktop/src/app.rs".to_string(),
                staged,
            }
        }

        /// 跑两帧让布局稳定，再在 (14, 21) 点一下——标题行 26px 高、勾选框在最左。
        fn click(probe: &mut Probe) -> Option<bool> {
            let mut target = Offscreen::new(300.0, 120.0, 1.0).unwrap();
            let mut ctx = Context::new(Theme::dark());
            ctx.frame(&mut target, probe);
            ctx.frame(&mut target, probe);
            ctx.input.pointer = Some((14.0, 21.0));
            ctx.input.pressed = true;
            ctx.frame(&mut target, probe);
            ctx.input.released = true;
            ctx.frame(&mut target, probe);
            probe.toggled
        }

        // 一个都没暂存：点一下整组暂存。
        let mut probe = Probe {
            changes: vec![change(false), change(false)],
            busy: false,
            toggled: None,
        };
        assert_eq!(click(&mut probe), Some(true), "空 → 整组暂存");

        // 只有一部分暂存：半勾，点一下也整组暂存（补齐）。
        let mut probe = Probe {
            changes: vec![change(true), change(false)],
            busy: false,
            toggled: None,
        };
        assert_eq!(click(&mut probe), Some(true), "半勾 → 补齐整组");

        // 整组都暂存了：点一下整组取消。
        let mut probe = Probe {
            changes: vec![change(true), change(true)],
            busy: false,
            toggled: None,
        };
        assert_eq!(click(&mut probe), Some(false), "勾上 → 整组取消");

        // 忙的时候按不动：这时发命令会被 `Panel::start` 丢掉。
        let mut probe = Probe {
            changes: vec![change(false), change(false)],
            busy: true,
            toggled: None,
        };
        assert_eq!(click(&mut probe), None, "忙时不该接受点击");
    }

    /// 目录树是按路径的 `/` 挂的：目录在前、文件在后，各层都排好序。
    #[test]
    fn tree_hangs_changes_under_their_directories() {
        fn change(path: &str) -> Change {
            Change {
                mark: Mark::Modified,
                name: path.rsplit('/').next().unwrap_or(path).to_string(),
                path: path.to_string(),
                staged: false,
            }
        }

        let changes = vec![
            change("desktop/src/ui.rs"),
            change("desktop/src/app.rs"),
            change("Cargo.toml"),
            change("desktop/assets/icon.ico"),
            change("desktop/src/git/mod.rs"),
        ];
        let refs: Vec<&Change> = changes.iter().collect();
        let root = tree_of(&refs);
        fn names<'d, 'c>(dirs: &'d [Dir<'c>]) -> Vec<&'c str> {
            dirs.iter().map(|dir| dir.name).collect()
        }

        fn files<'d, 'c>(files: &'d [&'c Change]) -> Vec<&'c str> {
            files.iter().map(|change| change.name.as_str()).collect()
        }

        // 顶层的文件直接挂在根上；目录排在它们前面。
        assert_eq!(files(&root.files), vec!["Cargo.toml"]);
        assert_eq!(names(&root.dirs), vec!["desktop"]);
        let desktop = &root.dirs[0];
        assert_eq!(names(&desktop.dirs), vec!["assets", "src"]);
        // 整目录报数：含子目录里的文件。
        assert_eq!(desktop.count(), 4);
        let src = &desktop.dirs[1];
        assert_eq!(files(&src.files), vec!["app.rs", "ui.rs"]);
        assert_eq!(names(&src.dirs), vec!["git"]);
        assert_eq!(src.count(), 3);
        // 右键「暂存此目录」：一次把三层里的路径都收齐。
        assert_eq!(
            src.paths(),
            vec![
                "desktop/src/app.rs",
                "desktop/src/ui.rs",
                "desktop/src/git/mod.rs"
            ]
        );
    }

    /// 面板画得出来：三组（已暂存 / 更改 / 未跟踪）各是一棵树，连画几帧不该炸，
    /// 选中项也得跟着 key 走——刷新之后还是那一行。
    #[test]
    fn git_panel_draws_a_tree_per_group() {
        use cpui::{App, Context, Offscreen, Theme, Ui};

        struct Probe {
            panel: GitPanel,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let _ = git_panel(ui, &mut self.panel);
            }
        }

        fn change(mark: Mark, path: &str, staged: bool) -> Change {
            Change {
                mark,
                name: path.rsplit('/').next().unwrap_or(path).to_string(),
                path: path.to_string(),
                staged,
            }
        }

        let status = crate::git::Status {
            branch: "main".to_string(),
            ahead: 1,
            behind: 0,
            changes: vec![
                change(Mark::Modified, "desktop/src/app.rs", true),
                change(Mark::Modified, "desktop/src/ui.rs", false),
                change(Mark::Added, "desktop/src/git.rs", true),
            ],
            untracked: vec![change(Mark::Untracked, "desktop/assets/icon.ico", false)],
            insertions: 12,
            deletions: 3,
            branches: vec!["main".to_string()],
        };

        let mut target = Offscreen::new(300.0, 600.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let mut probe = Probe {
            panel: GitPanel::preview(status),
        };
        for _ in 0..3 {
            ctx.frame(&mut target, &mut probe);
        }
        // 树没有 state 之外的东西：选中项在面板里存着，刷新（下一份 Status）不清它。
        *probe.panel.view().2 = Some("f:desktop/src/ui.rs".to_string());
        ctx.frame(&mut target, &mut probe);
        let (_, _, selected) = probe.panel.view();
        assert_eq!(selected.as_deref(), Some("f:desktop/src/ui.rs"));
    }

    /// 空闲时点发送、生成中点停止：同一颗钮，两态都得收得到点击。
    #[test]
    fn send_button_takes_a_click_in_both_states() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};

        struct Probe {
            running: bool,
            clicks: u32,
        }

        impl App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                // 摆在正中：离屏 400×300，30px 的钮中心就是 (200,150)，不用猜。
                ui.container(
                    Style::row()
                        .w_fill()
                        .h_fill()
                        .items_center()
                        .justify_center(),
                )
                .children(|ui| {
                    if send_button(ui, self.running, true) {
                        self.clicks += 1;
                    }
                });
            }
        }

        for running in [false, true] {
            let mut target = Offscreen::new(400.0, 300.0, 1.0).unwrap();
            let mut ctx = Context::new(Theme::dark());
            let mut app = Probe { running, clicks: 0 };
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);

            // 图标与命中区是同一层 canvas：按下、抬起都落在钮的正中。
            let at = (200.0, 150.0);
            ctx.input.pointer = Some(at);
            ctx.input.pressed = true;
            ctx.frame(&mut target, &mut app);
            ctx.input.pointer = Some(at);
            ctx.input.released = true;
            ctx.frame(&mut target, &mut app);

            assert_eq!(app.clicks, 1, "running={running} 时点方钮要能被接住");

            ctx.input.pointer = Some(at);
            ctx.input.pressed = true;
            ctx.frame(&mut target, &mut app);
            app.running = !running;
            ctx.input.pointer = Some(at);
            ctx.input.released = true;
            ctx.frame(&mut target, &mut app);
            assert_eq!(app.clicks, 1, "状态切换前的按下不能触发新动作");
        }
    }
}
