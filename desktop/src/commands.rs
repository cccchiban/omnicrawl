//! 斜杠命令：与 TUI 的 `omnicrawl-commands` 统一注册表对齐，能接的直接做，接不了的
//! 明确报「暂不可用」。
//!
//! 桌面端落地与「会话 / 回合 / 工作区 / 设置」有关的部分；其余保持同样的交互位置，
//! 但返回一条明确的提示，而不是让输入悄悄变成一次模型对话。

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
        name: "/reasoning",
        hint: "查看或切换推理强度",
    },
    Item {
        name: "/think",
        hint: "切换思考强度",
    },
    Item {
        name: "/thinking_collapsed",
        hint: "折叠思考段",
    },
    Item {
        name: "/archives",
        hint: "归档会话列表",
    },
    Item {
        name: "/speaking-style",
        hint: "简洁回复模式",
    },
    Item {
        name: "/tasks",
        hint: "子代理与后台任务",
    },
    Item {
        name: "/task",
        hint: "子代理与后台任务",
    },
    Item {
        name: "/model",
        hint: "模型列表与切换：/model [模型或 key]",
    },
    Item {
        name: "/settings",
        hint: "设置面板",
    },
    Item {
        name: "/history",
        hint: "查看或筛选最近提交过的消息：/history [关键词]",
    },
    Item {
        name: "/resume",
        hint: "切到指定会话：/resume <id>",
    },
    Item {
        name: "/workspace",
        hint: "查看或切换工作区：/workspace [路径]",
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
        hint: "进入计划模式（还有 /solve /programming /deepsearch）",
    },
    Item {
        name: "/deepsearch",
        hint: "深度搜索，可附搜索目标",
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
        name: "/clis",
        hint: "CLI 设置（设置页）",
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
    Archives,
    DeepSearch(String),
    SpeakingStyle(Option<bool>),
    CollapseThinking(Option<bool>),
    ShowEffort,
    ShowApproval,
    Approval(String),
    Effort(String),
    Tasks,
    Settings,
    /// `/model` 无参：所有渠道的模型清单，选一条直接切换（对话页弹层，不进设置页）。
    Models,
    /// `/model <id>`：按模型 key、`profile/model_id` 或裸 `model_id` 直接切换。
    SwitchModel(String),
    /// 直接打开设置页的某一栏（`/mcp`、`/skills`、`/sandbox`、`/diagnostics`）。
    OpenSettings(crate::views::SettingsTab),
    /// 清理记忆。
    CleanMemory,
    /// 查看或按关键词筛选最近提交过的消息。
    History(String),
    /// 进入主 Agent 模式（`plan` / `solve` / `programming` / `deepsearch`）。
    Mode(String),
    /// 退出当前主 Agent 模式。
    ExitMode,
    /// 切到指定会话。
    Resume(String),
    /// 查看或切换当前工作区，带参时为切换。
    Workspace(String),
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

/// 解析一条命令输入（斜杠命令，以及 TUI 接受的无斜杠整词退出别名）。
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
        "/archives" => Action::Archives,
        "/approval" if rest.is_empty() => Action::ShowApproval,
        "/think" | "/reasoning" | "/effort" if rest.is_empty() => Action::ShowEffort,
        "/think" => match rest {
            "on" | "开" | "开启" => Action::Effort("medium".into()),
            "off" | "关" | "关闭" => Action::Effort("disabled".into()),
            level => match omnicrawl_config::models::llm::normalize_reasoning_effort(level) {
                Ok(value) => Action::Effort(value.into()),
                Err(_) => Action::Usage("/think on|off|none|low|medium|high|xhigh|max"),
            },
        },
        "/speaking-style" | "/thinking_collapsed" => {
            let flag = match rest {
                "" => None,
                "on" | "1" | "true" | "yes" | "开" | "开启" => Some(true),
                "off" | "0" | "false" | "no" | "关" | "关闭" => Some(false),
                _ if head == "/speaking-style" => return Action::Usage("/speaking-style on|off"),
                _ => return Action::Usage("/thinking_collapsed on|off"),
            };
            if head == "/speaking-style" { Action::SpeakingStyle(flag) } else { Action::CollapseThinking(flag) }
        }
        "/approval" | "/approval:auto" | "/approval:manual" | "/approval:review" => {
            let mode = if head == "/approval" {
                rest.to_string()
            } else {
                head.trim_start_matches("/approval:").to_string()
            };
            match mode.as_str() {
                "auto" | "manual" | "review" => Action::Approval(mode),
                _ => Action::Usage("/approval auto|manual|review"),
            }
        }
        // 注册表里的审批同义命令，直接落到同一个运行时动作。
        "/auto-approve:on" => Action::Approval("auto".to_string()),
        "/auto-approve:off" => Action::Approval("manual".to_string()),
        "/auto-review:on" => Action::Approval("review".to_string()),
        // 六档与内核 `VALID_REASONING_EFFORTS` 一致。白名单只认规范写法，
        // 输错（`/effort ultra`）就把可选值列出来，别让它变成一条发给模型的提问。
        "/effort" | "/reasoning" => {
            let usage = if head == "/reasoning" {
                "/reasoning none|low|medium|high|xhigh|max"
            } else {
                "/effort none|low|medium|high|xhigh|max"
            };
            match rest {
                "none" | "low" | "medium" | "high" | "xhigh" | "max" => {
                    Action::Effort(rest.to_string())
                }
                _ => Action::Usage(usage),
            }
        }
        "/tasks" | "/task" => Action::Tasks,
        // 别名收着点：手快打少一个字母（`/seting`、`/setting`）不该变成一条发给模型的提问。
        "/settings" | "/setting" | "/seting" | "/设置" => Action::Settings,
        "/model" => {
            if rest.is_empty() {
                Action::Models
            } else {
                Action::SwitchModel(rest.to_string())
            }
        }
        "/models" | "/模型" => Action::Models,
        "/mcp" => Action::OpenSettings(crate::views::SettingsTab::Mcp),
        "/skills" => Action::OpenSettings(crate::views::SettingsTab::Skills),
        "/clis" | "/cli" => Action::OpenSettings(crate::views::SettingsTab::Clis),
        "/diagnostics" => Action::OpenSettings(crate::views::SettingsTab::Diagnostics),
        "/memory:clean" => Action::CleanMemory,
        "/history" => Action::History(rest.to_string()),
        "/plan" | "/solve" | "/programming" => {
            Action::Mode(head.trim_start_matches('/').to_string())
        }
        "/deepsearch" => {
            if rest.is_empty() {
                Action::Mode("deepsearch".to_string())
            } else {
                Action::DeepSearch(rest.into())
            }
        }
        "/mode" => match rest {
            "" | "off" | "exit" | "none" => Action::ExitMode,
            "plan" | "solve" | "programming" | "deepsearch" => Action::Mode(rest.to_string()),
            _ => Action::Usage("/mode off"),
        },
        "/resume" => {
            if rest.is_empty() {
                Action::Usage("/resume <会话 id>")
            } else {
                Action::Resume(rest.to_string())
            }
        }
        "/workspace" => Action::Workspace(rest.to_string()),
        "/clear" => Action::Clear,
        "/help" => Action::Help,
        // 与 TUI 注册表一致：/quit（及其 /exit 别名）同时认斜杠别名与整词别名。
        "/quit" | "/exit" | "/退出" | "/结束" | "/再见" | "退出" | "结束" | "再见" => Action::Quit,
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

/// 菜单里的一行：命令名 + 一行说明。
///
/// 注册表命令是 `&'static str`，运行期 Skill 的名字来自工作区扫描，长度与内容都到运行时
/// 才知道，因此统一成 `String`。
pub type Row = (String, String);

/// 菜单候选：注册表命令在前，运行期 Skill（`/skill:<名>`）在后。
///
/// 与 TUI 的 `command_options_with_skills` 同形：桌面端自己按工作区发现 Skill（设置页
/// 的「Skills」栏读的就是同一份），菜单里能打的命令与内核真正能跑的 `/skill:` 是同一份清单。
pub fn palette(prefix: &str, skills: &[(String, String)]) -> Vec<Row> {
    let mut rows: Vec<Row> = candidates(prefix)
        .into_iter()
        .map(|item| (item.name.to_string(), item.hint.to_string()))
        .collect();
    rows.extend(skill_candidates(prefix, skills));
    rows
}

/// 运行期 Skill 的候选（`/skill:<名>`）。
///
/// 两种前缀都认：补全出来的全名 `/skill:bili`，以及直接打 Skill 名的 `/bili`（TUI 的
/// 搜索文本里也带着 `/{名}` 这一份）。
fn skill_candidates(prefix: &str, skills: &[(String, String)]) -> Vec<Row> {
    let prefix = prefix.trim();
    if !prefix.starts_with('/') || prefix.contains(char::is_whitespace) {
        return Vec::new();
    }
    let lowered = prefix.to_lowercase();
    skills
        .iter()
        .filter_map(|(name, description)| {
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            let full = format!("/skill:{name}");
            let short = format!("/{name}");
            if full.to_lowercase().starts_with(&lowered)
                || short.to_lowercase().starts_with(&lowered)
            {
                Some((full, brief(description)))
            } else {
                None
            }
        })
        .collect()
}

/// 候选行只有一行高度：描述取首行并截到 52 字，别让半句话撑满整行。
fn brief(description: &str) -> String {
    let line = description.lines().next().unwrap_or("").trim();
    if line.chars().count() <= 52 {
        return line.to_string();
    }
    let mut short: String = line.chars().take(52).collect();
    short.push('…');
    short
}

/// 是否是运行期命令 `/skill:<名> [任务]`。
///
/// 它不在注册表里（`parse` 认不出），真正加载技能的是内核那套「活动 Skill 上下文」
/// （`omnicrawl-host` 的 `TurnRunner` 在提交前拦截）。所以这类输入要当一轮对话发出去，
/// 而不是走 `run_command` 变成一句「未知命令」。
pub fn is_skill_command(text: &str) -> bool {
    let trimmed = text.trim_start();
    match trimmed.strip_prefix("/skill:") {
        Some(rest) => {
            let rest = rest.trim_start();
            !rest.is_empty() && !rest.starts_with(char::is_whitespace)
        }
        None => false,
    }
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
        assert!(matches!(parse("/model   "), Action::Models));
        assert!(matches!(parse("/models"), Action::Models));
        assert!(
            matches!(parse("/model gpt-5"), Action::SwitchModel(choice) if choice == "gpt-5")
        );
        // 少打一个字母的 `/settings` 也认，别落到「未知命令」。
        assert!(matches!(parse("/seting"), Action::Settings));
        assert!(matches!(parse("/setting"), Action::Settings));
        assert!(matches!(parse("/settings"), Action::Settings));
    }

    #[test]
    fn parses_extended_tui_commands() {
        assert!(matches!(
            parse("/model profile/model-x"),
            Action::SwitchModel(choice) if choice == "profile/model-x"
        ));
        assert!(matches!(parse("/history"), Action::History(keyword) if keyword.is_empty()));
        assert!(matches!(
            parse("/history 编译 报错"),
            Action::History(keyword) if keyword == "编译 报错"
        ));
        assert!(matches!(parse("/task"), Action::Tasks));
        assert!(matches!(parse("/task task-1"), Action::Tasks));
        assert!(matches!(parse("/workspace"), Action::Workspace(path) if path.is_empty()));
        assert!(
            matches!(parse("/workspace D:\\proj"), Action::Workspace(path) if path == "D:\\proj")
        );
        assert!(matches!(parse("/reasoning max"), Action::Effort(level) if level == "max"));
        assert!(matches!(parse("/reasoning ultra"), Action::Usage(_)));
        assert!(matches!(parse("/auto-approve:on"), Action::Approval(mode) if mode == "auto"));
        assert!(matches!(parse("/auto-approve:off"), Action::Approval(mode) if mode == "manual"));
        assert!(matches!(parse("/auto-review:on"), Action::Approval(mode) if mode == "review"));
        assert!(matches!(parse("/deepsearch"), Action::Mode(mode) if mode == "deepsearch"));
        assert!(matches!(parse("/mode deepsearch"), Action::Mode(mode) if mode == "deepsearch"));
        assert!(matches!(parse("/deepsearch 量子计算"), Action::DeepSearch(target) if target == "量子计算"));
        assert!(matches!(parse("/think off"), Action::Effort(level) if level == "disabled"));
        assert!(matches!(parse("/think on"), Action::Effort(level) if level == "medium"));
        assert!(matches!(parse("/archives"), Action::Archives));
        assert!(matches!(parse("/thinking_collapsed off"), Action::CollapseThinking(Some(false))));
        assert!(matches!(parse("/speaking-style"), Action::SpeakingStyle(None)));
        for alias in ["/exit", "/退出", "/结束", "/再见", "退出", "结束", "再见"] {
            assert!(matches!(parse(alias), Action::Quit), "别名应退出：{alias}");
        }
    }

    #[test]
    fn unknown_and_blocked_commands_are_explicit() {
        assert!(matches!(parse("/nope"), Action::Blocked(_)));
        // 已经接上的（MCP / Skills / 记忆 / 历史 / 沙盒 / 评审）不再是 Blocked。
        assert!(matches!(parse("/mcp"), Action::OpenSettings(_)));
        assert!(matches!(parse("/skills"), Action::OpenSettings(_)));
        assert!(matches!(parse("/memory:clean"), Action::CleanMemory));
        assert!(matches!(parse("/history"), Action::History(keyword) if keyword.is_empty()));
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
        assert!(candidates("/wo").iter().any(|item| item.name == "/workspace"));
        assert!(candidates("/tas").iter().any(|item| item.name == "/task"));
        assert!(candidates("/rea").iter().any(|item| item.name == "/reasoning"));
        assert!(candidates("/deep").iter().any(|item| item.name == "/deepsearch"));
        assert!(candidates("普通文本").is_empty());

        let mut names: Vec<_> = LIST.iter().map(|item| item.name).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "命令候选不应重复");
    }

    /// 工作区里装着的 Skill 也要出现在菜单里：`/skill:` 与直接打 Skill 名两种前缀都命中。
    #[test]
    fn palette_appends_skills_from_the_workspace() {
        let skills = vec![
            ("bili-note".to_string(), "提取 B 站内容".to_string()),
            ("doubao-doc".to_string(), "写飞书文档".to_string()),
        ];
        let all = palette("/", &skills);
        assert!(all.iter().any(|(name, _)| name == "/new"));
        let skill_row = all
            .iter()
            .find(|(name, _)| name == "/skill:bili-note")
            .expect("Skill 候选应出现在菜单里");
        assert_eq!(skill_row.1, "提取 B 站内容");

        // 打出全名的一部分：只剩这一条。
        let hits = palette("/skill:bili", &skills);
        assert!(hits.iter().any(|(name, _)| name == "/skill:bili-note"));
        assert!(!hits.iter().any(|(name, _)| name == "/skill:doubao-doc"));
        // 直接打 Skill 名也认。
        let hits = palette("/dou", &skills);
        assert_eq!(
            hits,
            vec![("/skill:doubao-doc".to_string(), "写飞书文档".to_string())]
        );
        // 没有 Skill 时装不装都不该多出空行。
        assert!(palette("/zzz", &skills).is_empty());
        assert!(palette("/", &[])
            .iter()
            .all(|(name, _)| !name.starts_with("/skill:")));
    }

    /// 描述只占一行：长描述截到 52 字，免得候选行被半句话撑开。
    #[test]
    fn skill_hint_keeps_one_short_line() {
        let long = "第一行说明\n第二行不该出现".to_string();
        let padded = "很长的描述".repeat(20);
        let skills = vec![
            ("multi-line".to_string(), long),
            ("padded".to_string(), padded),
        ];
        let rows = palette("/skill:", &skills);
        assert_eq!(rows[0].1, "第一行说明");
        assert_eq!(rows[1].1.chars().count(), 53, "52 字 + 省略号");
        assert!(rows[1].1.ends_with('…'));
    }

    /// `/skill:<名> [任务]` 不进命令表：它是一轮对话，交给内核加载活动技能。
    #[test]
    fn skill_commands_are_not_registry_commands() {
        assert!(is_skill_command("/skill:bili-note"));
        assert!(is_skill_command("/skill:bili-note 总结这期视频"));
        assert!(is_skill_command("  /skill:bili-note 总结"));
        assert!(!is_skill_command("/skill:"));
        assert!(!is_skill_command("/skills"));
        assert!(!is_skill_command("普通文本"));
        // 注册表确实不认识它，所以 `submit` 必须绕开 `run_command`。
        assert!(matches!(parse("/skill:bili-note"), Action::Blocked(_)));
    }
}
