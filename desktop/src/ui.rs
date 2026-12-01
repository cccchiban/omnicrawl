//! 外壳：侧栏、顶栏、底部一行。
//!
//! 这里不持有状态，也不发命令：数据由 `app` 传入，用户动作以返回值交回去。

use cpui::{Color, IconName, Rect, Theme, Ui};

use crate::app::{Meta, Usage};
use crate::chrome::TitleAction;
use crate::git::{Change, Job, Mark, Panel as GitPanel};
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
    let mut next = None;
    let mut collapse = false;
    let mut open_workspace = false;
    ui.column()
        .w(SIDEBAR_WIDTH)
        .h_fill()
        .p(16)
        .gap(10)
        .bg(theme.surface)
        .children(|ui| {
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
                next = Some(SidebarAction::Go(current));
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
                        open_workspace = true;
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
            ui.text(format_args!("输入 {} · 输出 {}", usage.input, usage.output))
                .text_sm();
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

            // 遥测块：从窗口底部那条挪到侧栏这块空白里（底栏占的那一条还给对话区）。
            // 侧栏只有 218px 可用宽度，所以这里用的是 11px 的小字、分行摆放。
            ui.separator();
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

            ui.spacer();
            ui.row().w_fill().items_center().children(|ui| {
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
    // 收起优先于换页与挑目录：这一帧都没点的话三个标记仍是初始值。
    if collapse {
        return Some(SidebarAction::Collapse);
    }
    if open_workspace {
        return Some(SidebarAction::OpenWorkspace);
    }
    next
}

/// 发送 / 停止：同一颗圆钮，图标跟着回合状态换。
///
/// 空闲时画框架自带的 `IconName::Send`（纸飞机，强调色），回合进行中换成
/// `IconName::Stop`（方块，危险色）——位置、大小、命中区都不动，只有图形与颜色变，
/// 所以看着就是「发送键变成了停止键」，回合结束再自己变回来。点下去表示发送还是取消，
/// 由调用方按 `running` 决定。
///
/// 以前这一段画的是用户给的那张黄色循环箭头：图标按几何现算成位图（距离场求覆盖率），
/// 点一下还要它转一整圈。现在图标直接交给框架的画笔（`painter.icon`）：矢量绘制，
/// 深浅两套主题都对得上；悬停与按下的淡底也画在同一层 `canvas` 里——它自己就是命中区。
pub fn send_button(ui: &mut Ui<'_>, running: bool) -> bool {
    let theme = ui.theme();
    let diameter = 36.0;
    // 图标不铺满整颗钮：纸飞机的机头是尖的，方块贴边也显得挤。
    let inset = 9.0;
    let (icon, ink, label) = if running {
        (IconName::Stop, theme.danger, "停止生成")
    } else {
        (IconName::Send, theme.accent, "发送")
    };
    ui.canvas(diameter, diameter)
        .rounded(diameter / 2.0)
        .aria_label(label)
        .paint(|painter| {
            let (w, h) = painter.size();
            painter.icon(
                icon,
                Rect::new(inset, inset, w - inset * 2.0, h - inset * 2.0),
                ink,
            );
            // 悬停 / 按下的反馈：一层很淡的底，压在图标上也不碍事。
            let response = painter.response();
            let tint = if response.pressed() {
                theme.foreground.alpha(0.16)
            } else if response.hovered() {
                theme.foreground.alpha(0.09)
            } else {
                return;
            };
            painter.rounded(Rect::new(0.0, 0.0, w, h), w / 2.0, tint);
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

/// 右侧 Git 面板：分支与同步按钮一行、文件清单、底部提交框。
///
/// 宽度固定 300：这一列只解决「看改了什么、随手提一次」，不跟对话区抢主要空间。
/// 写操作一律以 `Job` 交回去，由 `app` 丢进后台线程——界面这一帧不等 git。
pub fn git_panel(ui: &mut Ui<'_>, panel: &mut GitPanel) -> GitAction {
    let theme = ui.theme();
    let hover = theme.muted;
    let mut action = GitAction::None;
    let busy = panel.busy();
    ui.column()
        .w(300)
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
                .children(|ui| match (panel.error(), panel.status()) {
                    (Some(err), _) => {
                        ui.text(err).text_sm().text_color(theme.danger);
                    }
                    (None, None) => {
                        ui.text("正在读取 git 状态…").text_sm().muted();
                    }
                    (None, Some(status)) => {
                        if status.total() == 0 {
                            ui.text("工作区干净，没有待提交的改动").text_sm().muted();
                        } else {
                            if !status.changes.is_empty() {
                                group_header(
                                    ui,
                                    format_args!("更改 {}", status.changes.len()),
                                    Some((status.insertions, status.deletions)),
                                );
                                for change in status.changes.iter().take(GIT_ROWS) {
                                    if let Some(job) = file_row(ui, change, busy) {
                                        action = GitAction::Run(job);
                                    }
                                }
                                if status.changes.len() > GIT_ROWS {
                                    ui.text(format_args!(
                                        "… 还有 {} 条",
                                        status.changes.len() - GIT_ROWS
                                    ))
                                    .text_sm()
                                    .muted();
                                }
                            }
                            if !status.untracked.is_empty() {
                                if !status.changes.is_empty() {
                                    ui.separator();
                                }
                                group_header(
                                    ui,
                                    format_args!("未跟踪的文件 {}", status.untracked.len()),
                                    None,
                                );
                                for change in status.untracked.iter().take(GIT_ROWS) {
                                    if let Some(job) = file_row(ui, change, busy) {
                                        action = GitAction::Run(job);
                                    }
                                }
                                if status.untracked.len() > GIT_ROWS {
                                    ui.text(format_args!(
                                        "… 还有 {} 条",
                                        status.untracked.len() - GIT_ROWS
                                    ))
                                    .text_sm()
                                    .muted();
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

/// 分组标题：左边名字，右边这组的增删行数（未跟踪的那组没有行数，传 `None`）。
fn group_header(ui: &mut Ui<'_>, title: impl std::fmt::Display, diff: Option<(u32, u32)>) {
    let theme = ui.theme();
    ui.row()
        .w_fill()
        .h(26.0)
        .gap(6)
        .items_center()
        .children(|ui| {
            ui.text(title).text_sm().muted();
            ui.spacer();
            if let Some((insertions, deletions)) = diff {
                let plus = crate::ink::on(&theme, theme.surface, theme.success);
                let minus = crate::ink::on(&theme, theme.surface, theme.danger);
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
}

/// 一行文件：勾选框（暂存）+ 状态字母 + 文件名 + 右侧浮灰的目录。
///
/// 返回要跑的动作：勾上就 `add`，取消就 `restore --staged`。
fn file_row(ui: &mut Ui<'_>, change: &Change, busy: bool) -> Option<Job> {
    let theme = ui.theme();
    let mut job = None;
    let mut checked = change.staged;
    ui.row()
        .w_fill()
        .h(22.0)
        .gap(6)
        .items_center()
        .children(|ui| {
            if ui.checkbox(&mut checked, "").disabled(busy).changed() {
                job = Some(if checked {
                    Job::Stage(vec![change.path.clone()])
                } else {
                    Job::Unstage(vec![change.path.clone()])
                });
            }
            ui.text(change.mark.letter())
                .text_size(11.0)
                .w(11.0)
                .text_color(mark_ink(&theme, change.mark));
            ui.text(change.name.as_str()).text_sm().truncate();
            ui.spacer();
            if !change.dir.is_empty() {
                ui.text(change.dir.as_str())
                    .text_size(11.0)
                    .text_color(theme.muted_foreground)
                    .truncate();
            }
        });
    job
}

/// 状态字母的颜色：绿=新增/未跟踪，红=删除/冲突，橙=修改，蓝=改名。
///
/// 这些色是给按钮底用的，直接当 11px 小字写在 `surface` 上会发飘，先过一遍 `ink::on`。
fn mark_ink(theme: &Theme, mark: Mark) -> Color {
    let raw = match mark {
        Mark::Modified => theme.warning,
        Mark::Added | Mark::Untracked => theme.success,
        Mark::Deleted | Mark::Conflict => theme.danger,
        Mark::Renamed => theme.accent,
    };
    crate::ink::on(theme, theme.surface, raw)
}
#[cfg(test)]
mod tests {
    use super::*;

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
                // 摆在正中：离屏 400×300，36px 的钮中心就是 (200,150)，不用猜。
                ui.container(
                    Style::row()
                        .w_fill()
                        .h_fill()
                        .items_center()
                        .justify_center(),
                )
                .children(|ui| {
                    if send_button(ui, self.running) {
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

            assert_eq!(app.clicks, 1, "running={running} 时点圆钮要能被接住");
        }
    }
}
