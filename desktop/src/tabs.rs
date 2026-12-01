//! 顶部标签栏：一个窗口里多开会话（主会话与子代理会话并列）。
//!
//! 形状按浏览器的标签走：一排可点的标签 + 末尾一枚「新建」。两类标签的代价不一样——
//! 切到另一个主会话要请内核重起一次（内核同一时刻只有一个会话在跑），切到子代理标签
//! 只是换一份只读正文，不碰内核。
//!
//! 这里只管画与回动作，不持有状态：标签表由 `app` 给，点出来的结果原样交回去。

use cpui::{CursorIcon, IconName, Style, Ui};

/// 一屏最多摆几个标签：再多就把当前那个以外的挤出去，别把末尾的「新建」顶到窗口外。
const VISIBLE_TABS: usize = 6;

/// 标签指向什么。
#[derive(Clone, PartialEq, Eq)]
pub enum TabTarget {
    /// 内核里的一个会话；空串表示「刚新建、id 还没报回来」。
    Session(String),
    /// 子代理任务：正文来自 `subagent.*` 事件，只读。
    Subagent { task: String, batch: String },
}

/// 一个标签。
pub struct Tab {
    pub target: TabTarget,
    pub title: String,
    /// 子代理还在跑：标题后面挂一枚转动的小图标。
    pub running: bool,
    /// 后台有动静但没被点开过（子代理标签用）。
    pub unread: bool,
}

impl Tab {
    pub fn session(id: impl Into<String>, title: impl Into<String>) -> Tab {
        Tab {
            target: TabTarget::Session(id.into()),
            title: title.into(),
            running: false,
            unread: false,
        }
    }

    pub fn subagent(
        task: impl Into<String>,
        batch: impl Into<String>,
        title: impl Into<String>,
    ) -> Tab {
        Tab {
            target: TabTarget::Subagent {
                task: task.into(),
                batch: batch.into(),
            },
            title: title.into(),
            running: true,
            unread: false,
        }
    }
}

/// 标签栏点出来的动作。
pub enum Action {
    None,
    Select(usize),
    Close(usize),
    New,
    /// 末尾的 Git 按钮：开/关右侧的变更面板。
    ToggleGit,
}

/// 标签栏：一行标签 + 末尾「新建」。返回这一帧被点的那一项。
///
/// 标签数量超过 `VISIBLE_TABS` 时，只摆「当前标签收尾的那几格」：选中的那个一定在
/// 视野里，其余旧标签仍活着，去会话页能重新点回来。
///
/// `git_open` 只用来给末尾的 Git 按钮上强调色：面板收起来时它得看起来是「可点的」，
/// 打开时看出来是「已经开了」。
pub fn bar(ui: &mut Ui<'_>, tabs: &[Tab], active: usize, git_open: bool) -> Action {
    let theme = ui.theme();
    let mut action = Action::None;
    let first = if tabs.len() > VISIBLE_TABS {
        active.saturating_sub(VISIBLE_TABS - 1)
    } else {
        0
    };
    let end = (first + VISIBLE_TABS).min(tabs.len());
    ui.row()
        .w_fill()
        .h(38.0)
        .px(8)
        .gap(2)
        .items_center()
        .children(|ui| {
            for (offset, tab) in tabs[first..end].iter().enumerate() {
                let index = first + offset;
                let on = index == active;
                // 选中的那格用页面的底色，其余贴近窗口底色：和浏览器一样「凸起来的是当前」。
                // 选中的那格铺一层浅底、正文用实色；其余贴近窗口底色，悬停才浮起来。
                // 只把底色设成 `surface` 在浅色主题里等于没变（`surface` 与 `background` 几乎同色），
                // 一眼看不出停在哪一格，所以这里用 `muted`。
                let base = if on { theme.muted } else { theme.background };
                let hover = if on { theme.muted } else { theme.surface };
                let (_, hit) = ui
                    .container(
                        Style::row()
                            .h(30.0)
                            .px(8)
                            .gap(6)
                            .items_center()
                            .rounded(theme.radius_sm)
                            .bg(base),
                    )
                    .hover(move |style| style.bg(hover))
                    .children_with_response(|ui| {
                        // 选中那格的图标记成主色，扫一眼就知道停在哪。
                        let ink = if on {
                            theme.foreground
                        } else {
                            theme.muted_foreground
                        };
                        ui.icon(match tab.target {
                            TabTarget::Session(_) => IconName::MessageSquare,
                            TabTarget::Subagent { .. } => IconName::Terminal,
                        })
                        .size(12)
                        .text_color(if on { theme.accent } else { ink });
                        // 标题定宽再截断：长标题会把整条标签栏撑宽，末尾的「新建」被顶出窗口。
                        // 定宽也让各格等宽，一排看过去是齐的（浏览器那种长短不齐留给多行标签再说）。
                        ui.text(tab.title.as_str())
                            .w(148.0)
                            .truncate()
                            .text_sm()
                            .text_color(ink)
                            .tooltip(tab.title.as_str());
                        if tab.running {
                            ui.icon(IconName::Loader).size(12).text_color(theme.accent);
                        } else if tab.unread {
                            ui.icon(IconName::Circle).size(7).text_color(theme.accent);
                        }
                        // 只剩一个标签时不给关：关掉就没有页面了，留着比让人面对空白强。
                        if tabs.len() > 1
                            && ui
                                .button("")
                                .icon(IconName::Close)
                                .icon_only()
                                .ghost()
                                .small()
                                .tooltip("关闭标签")
                                .clicked()
                        {
                            action = Action::Close(index);
                        }
                    });
                // 关掉的那一下已经落到「×」上了：别再被整格的点击盖成「切换」。
                if hit.clicked() && !matches!(action, Action::Close(_)) {
                    action = Action::Select(index);
                }
                if hit.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
            }
            ui.spacer();
            // Git 按钮紧挨「新建」：两个都是「给这一屏加点东西」，放一起不打乱标签的扫读。
            // 面板已经开着时图标走主色，收起来时是普通前景——一眼能看出当前状态。
            let hover_bg = theme.muted;
            let (_, git_hit) = ui
                .container(
                    Style::row()
                        .h(26.0)
                        .px(6)
                        .items_center()
                        .rounded(theme.radius_sm)
                        .bg(if git_open {
                            theme.muted
                        } else {
                            theme.background
                        }),
                )
                .hover(move |style| style.bg(hover_bg))
                .children_with_response(|ui| {
                    ui.icon(IconName::GitBranch)
                        .size(14)
                        .text_color(if git_open {
                            theme.accent
                        } else {
                            theme.muted_foreground
                        });
                });
            if git_hit.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            if git_hit.clicked() {
                action = Action::ToggleGit;
            }
            if ui
                .button("")
                .icon(IconName::Plus)
                .icon_only()
                .ghost()
                .small()
                .tooltip("新建会话")
                .clicked()
            {
                action = Action::New;
            }
        });
    action
}
