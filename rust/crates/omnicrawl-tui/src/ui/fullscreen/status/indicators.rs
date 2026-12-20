//! 顶部 HUD 遥测与输入框上方的排队消息预览（对映 `status/indicators.py`）。
//!
//! Python 侧本模块是 Textual `StatusMixin`：读取 App/Agent 状态、装配底部 HUD 的
//! 展示文本、处理排队预览的点击热区（`QueueDelete` / `QueueToggle`）。Rust 侧把
//! 「读状态 + 装配文本」收敛成纯格式化函数与排队预览行构造器，组件
//! 可见性、热区与触发时机由装配层（`ui/fullscreen/app/core`）承接。

use crate::ui::fullscreen::status::hud::{context_summary_text, token_telemetry_text};
use crate::ui::fullscreen::terminal::theme::{
    ACCENT_AMBER, ACCENT_GREEN, ACCENT_PALE_AMBER, ACCENT_RED, TEXT_MUTED, TEXT_PRIMARY,
};
use crate::ui::fullscreen::text::StyledText;

/// 排队预览条折叠时可见的消息条数（对映 `OmniCrawlApp.QUEUE_PREVIEW_MAX_ROWS`）。
pub const QUEUE_PREVIEW_MAX_ROWS: usize = 3;

/// 一条排队消息最多占的物理行数：超长首行按栏宽折行后仍超出时，末行以 `…` 收尾。
///
/// 不设上限会让一条长消息把输入区方框撑到整屏，压掉会话区。
pub const QUEUE_PREVIEW_ITEM_LINES: usize = 3;

/// 底部单行 HUD 的数据源快照。
///
/// 只保留仍会绘制的内容：上下文用量 / 吞吐 / 速率、工作区、版本号与模型检测状态。
/// 模型与各开关已移到欢迎 Logo 下方的会话徽标
/// （见 [`crate::ui::fullscreen::rendering::welcome_logo`]），底部不再轮播留言页。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HudSource {
    pub workspace: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_input_tokens: i64,
    pub context_limit: i64,
    pub tokens_per_second: f64,
    /// 产品版本（`v0.4.6`）。
    pub version: String,
    /// registry 上是否存在更新版本：为真时版本号旁标 ↑。
    pub upgrade_available: bool,
    /// 模型检测状态：0 正常（绿）、1 偏移（黄）、2 降智（红）。
    pub model_health: u8,
}

/// 版本号段：`v0.4.6`，有新版本时前置淡黄色 ↑。
///
/// 单独成函数是因为 ↑ 只挂在版本号旁，且颜色与版本号本身不同（箭头提示、版本号常色）。
fn version_text(version: &str, upgrade_available: bool) -> StyledText {
    let mut rendered = StyledText::new();
    if upgrade_available {
        rendered.push("↑", ACCENT_PALE_AMBER);
    }
    rendered.push(version, TEXT_PRIMARY);
    rendered
}

/// 模型检测状态配色与文案：0 正常（绿）、1 偏移（黄）、2 降智（红）。
///
/// 约定外的取值按正常兜底，不让未知值把底栏显示成告警色。
fn model_health_badge(model_health: u8) -> (&'static str, &'static str) {
    match model_health {
        1 => ("偏移", ACCENT_AMBER),
        2 => ("降智", ACCENT_RED),
        _ => ("正常", ACCENT_GREEN),
    }
}

/// 模型检测状态段：` ● 正常` / ` ● 偏移` / ` ● 降智`，圆点与中文字同色。
fn model_health_text(model_health: u8) -> StyledText {
    let (label, color) = model_health_badge(model_health);
    let mut rendered = StyledText::new();
    rendered.push(" ", TEXT_MUTED);
    rendered.push(&format!("● {label}"), color);
    rendered
}

/// 底栏尾部：版本号（含升级箭头）紧接模型检测状态。
///
/// 单独暴露给渲染层：窄终端放不下整行时，这一段是优先保留的尾部。
pub fn hud_status_text(version: &str, upgrade_available: bool, model_health: u8) -> StyledText {
    let mut rendered = version_text(version, upgrade_available);
    rendered.append_text(&model_health_text(model_health));
    rendered
}

/// 底部单行 HUD 的整行文本：遥测 ⁕ 工作区名 ⁕ 版本号 ● 检测状态。
///
/// 工作区名直接跟在 `⁕` 之后、不加「工作区」字样：它是可点的一段（悬停变淡黄、点击
/// 打开文件夹），前缀会把可点区域撑到不该点的地方。这一段固定用纯白前景着色
/// （`status::hud::WORKSPACE_LINK_COLOR`），渲染层据此认出它并做悬停换色。
pub fn hud_line_text(source: &HudSource) -> StyledText {
    let mut rendered = token_telemetry_text(
        source.input_tokens,
        source.output_tokens,
        source.cached_input_tokens,
        source.context_limit,
        source.tokens_per_second,
    );
    rendered.push("⁕ ", TEXT_MUTED);
    rendered.append_text(&context_summary_text(&source.workspace));
    // `context_summary_text` 段尾自带 1 空格，这里直接接分隔符，不再叠空格。
    rendered.push("⁕ ", TEXT_MUTED);
    rendered.append_text(&hud_status_text(
        &source.version,
        source.upgrade_available,
        source.model_health,
    ));
    rendered
}

/// 排队预览条的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueRow {
    /// 标题行：排队总数。
    Title,
    /// 消息摘要行；`index` 是该消息在队列中的下标（撤回用）。
    ///
    /// 摘要只取消息首行并压缩空白，不按字符数截断：放不下时由渲染层按栏宽折行。
    Item { index: usize, summary: String },
    /// 展开/收起提示行。
    Toggle { label: String },
}

/// 取消息首行并压缩空白的摘要（对映 `update_items` 里的 summary 计算）。
pub fn queue_summary(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or("");
    first_line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 标题行文本：`⏳ N 条消息排队`。
pub fn queue_title(count: usize) -> StyledText {
    StyledText::styled(
        &format!("⏳ {count} 条消息排队"),
        &format!("bold {ACCENT_AMBER}"),
    )
}

/// 消息行的行首前缀：`  1. `（渲染折行时续行按它的列宽缩进）。
pub fn queue_item_prefix(index: usize) -> String {
    format!("  {}. ", index + 1)
}

/// 消息摘要行文本（对映 `Static(f"  {index + 1}. {summary}")`）。
pub fn queue_item_text(index: usize, summary: &str) -> String {
    format!("{}{summary}", queue_item_prefix(index))
}

/// 展开/收起提示行文本。
pub fn queue_toggle_label(count: usize, max_visible: usize, show_all: bool) -> String {
    if show_all {
        "  « 收起".to_string()
    } else {
        format!("  … 还有 {} 条 ›", count.saturating_sub(max_visible))
    }
}

/// 按当前队列内容重建预览行；空队列返回空表（调用方不显示该组件）。
///
/// 这里是逻辑行（一条消息一行）；按栏宽折行、行尾 `[ DELETE ]` 与逐行命中区由
/// [`crate::ui::queue`] 在拿到真实列宽后补上。
pub fn queue_preview_rows(items: &[String], expanded: bool, max_visible: usize) -> Vec<QueueRow> {
    let count = items.len();
    let mut rows: Vec<QueueRow> = Vec::new();
    if count == 0 {
        return rows;
    }
    rows.push(QueueRow::Title);
    let show_all = expanded && count > max_visible;
    let visible = if show_all {
        items
    } else {
        &items[..count.min(max_visible)]
    };
    for (index, text) in visible.iter().enumerate() {
        rows.push(QueueRow::Item {
            index,
            summary: queue_summary(text),
        });
    }
    if count > max_visible {
        rows.push(QueueRow::Toggle {
            label: queue_toggle_label(count, max_visible, show_all),
        });
    }
    rows
}

/// 对映 `_withdraw_pending_input` 的前置守卫：生成期间、索引有效且未在提问。
pub fn can_withdraw_pending(
    is_generating: bool,
    index: usize,
    count: usize,
    ask_user_active: bool,
) -> bool {
    is_generating && index < count && !ask_user_active
}

/// 对映 `_toggle_pending_queue_expanded`：队列不超过可见上限时不动作。
pub fn can_toggle_queue_expanded(count: usize, max_visible: usize) -> bool {
    count > max_visible
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::fullscreen::terminal::theme;
    use ratatui::style::Color;

    fn source() -> HudSource {
        HudSource {
            workspace: "D:/work".to_string(),
            input_tokens: 1_200,
            output_tokens: 300,
            cached_input_tokens: 600,
            context_limit: 128_000,
            tokens_per_second: 12.3,
            version: "v0.4.6".to_string(),
            upgrade_available: false,
            model_health: 0,
        }
    }

    #[test]
    fn hud_line_joins_telemetry_workspace_and_version() {
        let text = hud_line_text(&source());
        assert!(text.plain().contains("t/s"), "{}", text.plain());
        assert!(text.plain().contains("⁕ D:/work"), "{}", text.plain());
        // 不再有「工作区」前缀：工作区名自己就是可点的一段。
        assert!(
            !text.plain().contains("工作区"),
            "工作区前缀已删：{}",
            text.plain()
        );
        // 版本号紧跟在工作区右侧，用 ⁕ 隔开；检测状态紧挨在版本号右侧。
        assert!(
            text.plain().contains("D:/work ⁕ v0.4.6 ● 正常"),
            "{}",
            text.plain()
        );
        // 无更新时版本号前没有箭头。注意不能对整行查 `↑`：遥测段的
        // `↑1.2K` 是上行 token 标记，与本处的升级箭头同字形。
        assert!(
            !text.plain().contains("⁕ ↑v0.4.6"),
            "无更新时版本号前不该有箭头：{}",
            text.plain()
        );
        assert!(
            !text.plain().contains("MAN"),
            "模型与开关已移到欢迎 Logo 的会话徽标：{}",
            text.plain()
        );
    }

    #[test]
    fn upgrade_arrow_precedes_version_in_pale_amber() {
        let mut upgraded = source();
        upgraded.upgrade_available = true;
        let text = hud_line_text(&upgraded);
        assert!(
            text.plain().contains("D:/work ⁕ ↑v0.4.6 ● 正常"),
            "{}",
            text.plain()
        );
        let arrow = text
            .spans()
            .iter()
            .find(|span| span.text == "↑")
            .expect("缺少升级箭头");
        assert_eq!(arrow.style, ACCENT_PALE_AMBER);
        // 箭头是版本号之外的独立一段：版本号本身仍是常色。
        let version = text
            .spans()
            .iter()
            .find(|span| span.text == "v0.4.6")
            .expect("缺少版本号");
        assert_eq!(version.style, TEXT_PRIMARY);
    }

    #[test]
    fn model_health_renders_three_states_with_theme_colors() {
        for (health, badge, color, resolved) in [
            (0u8, "● 正常", ACCENT_GREEN, Color::Green),
            (1, "● 偏移", ACCENT_AMBER, Color::Yellow),
            (2, "● 降智", ACCENT_RED, Color::Red),
        ] {
            let mut state = source();
            state.model_health = health;
            let text = hud_line_text(&state);
            assert!(
                text.plain().ends_with(&format!("v0.4.6 {badge}")),
                "健康值 {health}：{}",
                text.plain()
            );
            let span = text
                .spans()
                .iter()
                .find(|span| span.text == badge)
                .unwrap_or_else(|| panic!("缺少检测状态段 {badge}：{}", text.plain()));
            assert_eq!(span.style, color);
            assert_eq!(theme::rich_style(&span.style).fg, Some(resolved));
        }
    }

    #[test]
    fn health_badge_sits_right_of_the_upgrade_arrow_and_version() {
        let mut upgraded = source();
        upgraded.upgrade_available = true;
        upgraded.model_health = 2;
        let text = hud_line_text(&upgraded);
        assert!(
            text.plain().ends_with("D:/work ⁕ ↑v0.4.6 ● 降智"),
            "{}",
            text.plain()
        );
        // 升级箭头在前、版本号与检测状态依次在后，一段都不少。
        let spans: Vec<&str> = text.spans().iter().map(|span| span.text.as_str()).collect();
        assert!(
            spans.windows(2).any(|pair| pair[0] == "↑" && pair[1] == "v0.4.6"),
            "{spans:?}"
        );
        let last = text.spans().last().expect("末尾检测状态段");
        assert_eq!(last.text, "● 降智");
        assert_eq!(last.style, ACCENT_RED);
    }

    #[test]
    fn unknown_health_value_falls_back_to_normal() {
        let mut state = source();
        state.model_health = 9;
        let text = hud_line_text(&state);
        assert!(text.plain().ends_with("v0.4.6 ● 正常"), "{}", text.plain());
        let badge = text
            .spans()
            .iter()
            .find(|span| span.text == "● 正常")
            .expect("缺少兜底检测状态段");
        assert_eq!(badge.style, ACCENT_GREEN);
    }

    #[test]
    fn queue_summary_collapses_first_line() {
        assert_eq!(
            queue_summary("  第一行   有   空白\n第二行"),
            "第一行 有 空白"
        );
        assert_eq!(queue_summary(""), "");
        // 不按字符数截断：长首行原样保留，折行交渲染层。
        assert_eq!(queue_summary("abcdef"), "abcdef");
    }

    #[test]
    fn queue_preview_rows_fold_and_expand() {
        let items: Vec<String> = (1..=5).map(|index| format!("消息{index}")).collect();
        let folded = queue_preview_rows(&items, false, QUEUE_PREVIEW_MAX_ROWS);
        assert_eq!(folded.len(), 5);
        assert_eq!(folded[0], QueueRow::Title);
        assert_eq!(
            folded[1],
            QueueRow::Item {
                index: 0,
                summary: "消息1".to_string()
            }
        );
        assert_eq!(
            folded[4],
            QueueRow::Toggle {
                label: "  … 还有 2 条 ›".to_string()
            }
        );
        let expanded = queue_preview_rows(&items, true, QUEUE_PREVIEW_MAX_ROWS);
        assert_eq!(expanded.len(), 7);
        assert_eq!(
            expanded[6],
            QueueRow::Toggle {
                label: "  « 收起".to_string()
            }
        );
        assert!(queue_preview_rows(&[], false, QUEUE_PREVIEW_MAX_ROWS).is_empty());
    }

    #[test]
    fn queue_row_texts_match_python_layout() {
        assert_eq!(queue_item_text(0, "消息1"), "  1. 消息1");
        assert_eq!(queue_toggle_label(5, 3, false), "  … 还有 2 条 ›");
        assert_eq!(queue_toggle_label(5, 3, true), "  « 收起");
        assert_eq!(queue_title(3).plain(), "⏳ 3 条消息排队");
        assert_eq!(queue_title(3).spans()[0].style, "bold yellow");
    }

    #[test]
    fn withdraw_and_toggle_guards_match_app_rules() {
        assert!(can_withdraw_pending(true, 0, 2, false));
        assert!(!can_withdraw_pending(false, 0, 2, false));
        assert!(!can_withdraw_pending(true, 2, 2, false));
        assert!(!can_withdraw_pending(true, 0, 2, true));
        assert!(!can_toggle_queue_expanded(3, QUEUE_PREVIEW_MAX_ROWS));
        assert!(can_toggle_queue_expanded(4, QUEUE_PREVIEW_MAX_ROWS));
    }
}
