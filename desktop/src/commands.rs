//! 斜杠命令：与 TUI 的命令表对齐，能接的直接做，接不了的明确报「暂不可用」。
//!
//! TUI 的命令来自 `omnicrawl-commands` 的注册表（20 个）。桌面端先落地与「会话 / 回合 /
//! 设置」有关的那部分，其余保持同样的交互位置，但返回一条明确的提示，而不是让输入
//! 悄悄变成一次模型对话。

/// 命令菜单里的一条候选。
pub struct Item {
    pub name: &'static str,
    pub hint: &'static str,
}

/// 命令候选表：顺序即菜单顺序。
pub const LIST: &[Item] = &[
    Item {
        name: "/new",
        hint: "新建会话",
    },
    Item {
        name: "/sessions",
        hint: "会话列表与切换",
    },
    Item {
        name: "/rename",
        hint: "重命名当前会话：/rename 标题",
    },
    Item {
        name: "/compact",
        hint: "压缩当前上下文",
    },
    Item {
        name: "/undo",
        hint: "回退上一轮",
    },
    Item {
        name: "/archive",
        hint: "归档当前会话",
    },
    Item {
        name: "/approval",
        hint: "审批模式：auto / manual / review",
    },
    Item {
        name: "/effort",
        hint: "推理强度：none / low / medium / high / xhigh / max",
    },
    Item {
        name: "/tasks",
        hint: "子代理与后台任务",
    },
    Item {
        name: "/model",
        hint: "所有渠道的模型：选中即切换",
    },
    Item {
        name: "/settings",
        hint: "设置面板",
    },
    Item {
        name: "/history",
        hint: "最近提交过的消息",
    },
    Item {
        name: "/resume",
        hint: "切到指定会话：/resume <id>",
    },
    Item {
        name: "/review",
        hint: "代码评审：/review [git 范围]",
    },
    Item {
        name: "/sandbox",
        hint: "沙盒设置（开关 / 模式 / 网络策略）",
    },
    Item {
        name: "/plan",
        hint: "进入计划模式（还有 /solve /programming）",
    },
    Item {
        name: "/mode",
        hint: "退出计划模式：/mode off",
    },
    Item {
        name: "/mcp",
        hint: "MCP 状态（设置页）",
    },
    Item {
        name: "/skills",
        hint: "Skills 列表（设置页）",
    },
    Item {
        name: "/clear",
        hint: "清空当前对话视图",
    },
    Item {
        name: "/help",
        hint: "命令表",
    },
    Item {
        name: "/quit",
        hint: "退出",
    },
];

/// 解析结果。
pub enum Action {
    New,
    Sessions,
    Rename(String),
    Compact,
    Undo,
    Archive,
    Approval(String),
    Effort(String),
    Tasks,
    Settings,
    /// `/model`：所有渠道的模型清单，选一条直接切换（对话页弹层，不进设置页）。
    Models,
    /// 直接打开设置页的某一栏（`/mcp`、`/skills`、`/diagnostics`）。
    OpenSettings(crate::views::SettingsTab),
    /// 清理记忆。
    CleanMemory,
    /// 列出最近提交过的消息。
    History,
    /// 进入计划模式（`plan` / `solve` / `programming`）。
    Mode(String),
    /// 退出计划模式。
    ExitMode,
    /// 切到指定会话。
    Resume(String),
    /// `/review [范围]`：派生评审子代理。
    Review(String),
    Clear,
    Help,
    Quit,
    /// 命令存在但桌面端还没接：给出原因，别让它变成一次提问。
    Blocked(String),
    /// 参数不对：带一句用法。
    Usage(&'static str),
}

/// 解析一条以 `/` 开头的输入。
pub fn parse(input: &str) -> Action {
    let trimmed = input.trim();
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();

    match head {
        "/new" => Action::New,
        "/sessions" => Action::Sessions,
        "/rename" => {
            if rest.is_empty() {
                Action::Usage("/rename 新标题")
            } else {
                Action::Rename(rest.to_string())
            }
        }
        "/compact" => Action::Compact,
        "/undo" => Action::Undo,
        "/archive" => Action::Archive,
        "/approval" | "/approval:auto" | "/approval:manual" | "/approval:review" => {
            let mode = if head == "/approval" {
                rest.to_string()
            } else {
                head.trim_start_matches("/approval:").to_string()
            };
            match mode.as_str() {
                "auto" | "manual" | "review" => Action::Approval(mode),
                "" => Action::Usage("/approval auto|manual|review"),
                _ => Action::Usage("/approval auto|manual|review"),
            }
        }
        // 六档与内核 `VALID_REASONING_EFFORTS` 一致。白名单只认规范写法，
        // 输错（`/effort ultra`）就把可选值列出来，别让它变成一条发给模型的提问。
        "/effort" => match rest {
            "none" | "low" | "medium" | "high" | "xhigh" | "max" => {
                Action::Effort(rest.to_string())
            }
            _ => Action::Usage("/effort none|low|medium|high|xhigh|max"),
        },
        "/tasks" => Action::Tasks,
        // 别名收着点：手快打少一个字母（`/seting`、`/setting`）不该变成一条发给模型的提问。
        "/settings" | "/setting" | "/seting" | "/设置" => Action::Settings,
        "/model" | "/models" | "/模型" => Action::Models,
        "/mcp" => Action::OpenSettings(crate::views::SettingsTab::Mcp),
        "/skills" => Action::OpenSettings(crate::views::SettingsTab::Skills),
        "/diagnostics" => Action::OpenSettings(crate::views::SettingsTab::Diagnostics),
        "/memory:clean" => Action::CleanMemory,
        "/history" => Action::History,
        "/plan" | "/solve" | "/programming" => {
            Action::Mode(head.trim_start_matches('/').to_string())
        }
        "/mode" => match rest {
            "" | "off" | "exit" | "none" => Action::ExitMode,
            "plan" | "solve" | "programming" => Action::Mode(rest.to_string()),
            _ => Action::Usage("/mode off"),
        },
        "/resume" => {
            if rest.is_empty() {
                Action::Usage("/resume <会话 id>")
            } else {
                Action::Resume(rest.to_string())
            }
        }
        "/clear" => Action::Clear,
        "/help" => Action::Help,
        "/quit" => Action::Quit,
        // `/sandbox` 在 TUI 是「查状态」：桌面端直接跳到沙盒那一栏，那里既能看也能改。
        "/sandbox" => Action::OpenSettings(crate::views::SettingsTab::Config("sandbox")),
        "/review" => Action::Review(rest.to_string()),
        other => Action::Blocked(format!("未知命令 {other}")),
    }
}

/// 当前输入前缀命中的候选（含命令名与描述）。
pub fn candidates(prefix: &str) -> Vec<&'static Item> {
    let prefix = prefix.trim();
    if !prefix.starts_with('/') || prefix.contains(char::is_whitespace) {
        return Vec::new();
    }
    LIST.iter()
        .filter(|item| item.name.starts_with(prefix))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::SettingsTab;

    #[test]
    fn parses_supported_commands() {
        assert!(matches!(parse("/new"), Action::New));
        assert!(matches!(parse("/approval:manual"), Action::Approval(mode) if mode == "manual"));
        assert!(matches!(parse("/approval review"), Action::Approval(mode) if mode == "review"));
        assert!(matches!(parse("/rename 新标题"), Action::Rename(title) if title == "新标题"));
        assert!(matches!(parse("/rename"), Action::Usage(_)));
        assert!(matches!(parse("/effort high"), Action::Effort(level) if level == "high"));
        // 六档全通：原先只有 low / medium / high，`xhigh` 与 `max` 在命令里也用不了。
        assert!(matches!(parse("/effort none"), Action::Effort(level) if level == "none"));
        assert!(matches!(parse("/effort xhigh"), Action::Effort(level) if level == "xhigh"));
        assert!(matches!(parse("/effort max"), Action::Effort(level) if level == "max"));
        assert!(matches!(parse("/effort ultra"), Action::Usage(_)));
        assert!(matches!(parse("/model"), Action::Models));
        assert!(matches!(parse("/models"), Action::Models));
        // 少打一个字母的 `/settings` 也认，别落到「未知命令」。
        assert!(matches!(parse("/seting"), Action::Settings));
        assert!(matches!(parse("/setting"), Action::Settings));
        assert!(matches!(parse("/settings"), Action::Settings));
    }

    #[test]
    fn unknown_and_blocked_commands_are_explicit() {
        assert!(matches!(parse("/nope"), Action::Blocked(_)));
        // 已经接上的（MCP / Skills / 记忆 / 历史 / 沙盒 / 评审）不再是 Blocked。
        assert!(matches!(parse("/mcp"), Action::OpenSettings(_)));
        assert!(matches!(parse("/skills"), Action::OpenSettings(_)));
        assert!(matches!(parse("/memory:clean"), Action::CleanMemory));
        assert!(matches!(parse("/history"), Action::History));
        assert!(matches!(
            parse("/sandbox"),
            Action::OpenSettings(SettingsTab::Config("sandbox"))
        ));
        assert!(matches!(parse("/review"), Action::Review(scope) if scope.is_empty()));
        assert!(
            matches!(parse("/review HEAD~3..HEAD"), Action::Review(scope) if scope == "HEAD~3..HEAD")
        );
    }

    #[test]
    fn prefix_filters_the_menu() {
        let hits = candidates("/se");
        assert!(hits.iter().any(|item| item.name == "/sessions"));
        assert!(candidates("普通文本").is_empty());
    }
}
