//! 目标窗口的「操作策略链」：先解析进程，再逐层探测可用通道。
//!
//! 顺序不是拍脑袋：UIA 是通用语义层（大多数 Win32/WPF/UWP/Electron 都有树），
//! Office COM 只在 Excel/WPS 上更深（能直接读写单元格），浏览器 DevTools 只在开了
//! 调试端口时可用；三者都没有时才退回窗口消息，最后才是会抢前台的前台模拟。
//!
//! 这里只负责**探测与排序**，不执行动作。执行由 `windows_control` / `windows_input`
//! 按同一份顺序路由，避免「策略层说能用、执行层却不会」的两张皮。

use serde_json::{json, Value};

use super::target::Target;
use super::{browser, com, control};

/// 一次探测的完整结果。`available=false` 的项也保留，模型才知道为什么走不通。
pub fn describe(target: &Target) -> Value {
    let kind = target.app_kind();

    let uia = match control::probe(target.handle) {
        Ok(detail) => json!({"available": true, "detail": detail}),
        Err(error) => json!({
            "available": false,
            "reason": truncate(&error.message, 300),
        }),
    };

    let office = if (kind == "excel" || kind == "wps") && target.supports_cells() {
        com::probe(kind)
    } else if kind == "wps" {
        json!({
            "available": false,
            "reason": "该 WPS 组件（文字/演示）没有工作簿，不能读写单元格；改用 UIA 操作界面。",
        })
    } else {
        json!({
            "available": false,
            "reason": "目标进程不是 Excel/WPS 表格，没有 Office COM 适配器。",
        })
    };

    let browser = if kind == "browser" {
        let mut value = browser::probe(target);
        // 页面列表只留前 20 个：页签很多时策略探测不该把上下文撑爆。
        if let Some(pages) = value.get_mut("pages").and_then(Value::as_array_mut) {
            pages.truncate(20);
        }
        value
    } else {
        json!({
            "available": false,
            "reason": "目标进程不是浏览器。",
        })
    };

    let capabilities = target.capabilities();
    let message_available = capabilities
        .get("background_input")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = json!({
        "available": message_available,
        "reason": if message_available {
            "同会话、完整性级别允许，可向目标窗口发消息；但消息没有语义，只适合坐标动作。"
        } else {
            "消息通道被阻断：见 blockers。"
        },
        "blockers": capabilities.get("blockers").cloned().unwrap_or(Value::Null),
    });

    let foreground = json!({
        "available": true,
        "disruptive": true,
        "reason": "会切换系统前台并移动光标；只在用户明确同意、且语义/消息通道都失败时使用。",
    });

    let uia_ok = uia["available"].as_bool().unwrap_or(false);
    let office_ok = office["available"].as_bool().unwrap_or(false);
    let browser_ok = browser["available"].as_bool().unwrap_or(false);

    json!({
        "process": target.process_json(),
        "strategies": {
            "uia": uia,
            "office_com": office,
            "browser_devtools": browser,
            "message": message,
            "foreground": foreground,
        },
        "order": order(kind, uia_ok, office_ok, browser_ok, message_available),
        "recommended": recommended(kind, uia_ok, office_ok, browser_ok, message_available),
    })
}

fn order(
    kind: &str,
    uia: bool,
    office: bool,
    browser: bool,
    message: bool,
) -> Value {
    let mut semantic: Vec<&str> = Vec::new();
    if uia {
        semantic.push("uia");
    }
    if message {
        semantic.push("message");
    }
    semantic.push("foreground");

    let mut cell: Vec<&str> = Vec::new();
    if office {
        cell.push("office_com");
    }
    if uia {
        cell.push("uia");
    }
    if message {
        cell.push("message");
    }
    cell.push("foreground");

    let mut browser_order: Vec<&str> = Vec::new();
    if browser {
        browser_order.push("browser_devtools");
    }
    if uia {
        browser_order.push("uia");
    }
    if message {
        browser_order.push("message");
    }
    browser_order.push("foreground");

    let mut coordinate: Vec<&str> = Vec::new();
    if message {
        coordinate.push("message");
    }
    coordinate.push("foreground");

    json!({
        "kind": kind,
        "semantic": semantic,
        "cell": cell,
        "browser": browser_order,
        "coordinate": coordinate,
    })
}

fn recommended(
    kind: &str,
    uia: bool,
    office: bool,
    browser: bool,
    message: bool,
) -> Value {
    let semantic = if uia {
        "uia"
    } else if message {
        "message"
    } else {
        "foreground"
    };
    let cell = if office {
        "office_com"
    } else if uia {
        "uia"
    } else if message {
        "message"
    } else {
        "foreground"
    };
    let browser_best = if browser {
        "browser_devtools"
    } else if uia {
        "uia"
    } else if message {
        "message"
    } else {
        "foreground"
    };
    let coordinate = if message { "message" } else { "foreground" };
    json!({
        "ui": semantic,
        "cell": cell,
        "browser": browser_best,
        "coordinate": coordinate,
        "app_kind": kind,
    })
}

fn truncate(text: &str, maximum: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= maximum {
        return text.to_string();
    }
    let head: String = chars[..maximum.saturating_sub(1)].iter().collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn office_targets_prefer_com_for_cells() {
        let value = order("excel", true, true, false, true);
        assert_eq!(value["cell"][0], "office_com");
        assert_eq!(value["semantic"][0], "uia");
        assert_eq!(value["coordinate"][0], "message");
    }

    #[test]
    fn browser_targets_prefer_devtools_when_available() {
        let value = order("browser", true, false, true, true);
        assert_eq!(value["browser"][0], "browser_devtools");
        assert_eq!(
            recommended("browser", true, false, true, true)["browser"],
            "browser_devtools"
        );
    }

    #[test]
    fn no_semantic_channel_falls_back_to_foreground() {
        let value = recommended("generic", false, false, false, false);
        assert_eq!(value["ui"], "foreground");
        assert_eq!(value["coordinate"], "foreground");
    }
}
