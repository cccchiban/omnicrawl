//! 设置页「MCP」栏：全局开关与策略、Server 清单（增删改、启用开关）与单个 Server 的编辑表单。
//!
//! 对映 TUI 设置页的 MCP 面板：TUI 有「全局行 → Server 列表 → 编辑器」三个子模式，
//! 桌面端一屏铺开——全局开关在上、编辑表单（打开时）居中、Server 逐条在下、连接状态在最后。
//! 布局沿用 `agentview`：不用卡片，行与行之间用分隔线，保持高信息密度。
//!
//! 写盘、回读校验、失败按字节回滚与热重连都在后端（`backend::apply_mcp_change`），
//! 这里只读数据、只回动作，不碰配置。

use cpui::{IconName, Style, Ui};

/// 一台 MCP Server 的完整配置（从 `config.toml` 的 `[mcp]` 段读出）。
#[derive(Clone)]
pub struct McpServer {
    pub name: String,
    pub enabled: bool,
    pub transport: String,
    pub risk_level: String,
    pub command: String,
    pub args: Vec<String>,
    pub url: String,
    pub timeout_seconds: i64,
    pub env: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
}

impl McpServer {
    /// 一行配置摘要：传输、风险等级、超时与连接目标（命令或地址）。
    pub fn summary(&self) -> String {
        let target = if self.transport == "streamable_http" {
            if self.url.trim().is_empty() {
                "（未填地址）".to_string()
            } else {
                self.url.trim().to_string()
            }
        } else {
            let mut parts = vec![self.command.trim().to_string()];
            parts.extend(self.args.iter().cloned());
            let text = parts.join(" ");
            if text.trim().is_empty() {
                "（未填命令）".to_string()
            } else {
                text.trim().to_string()
            }
        };
        let extras = match (self.env.len(), self.headers.len()) {
            (0, 0) => String::new(),
            (env, 0) => format!(" · 环境变量 {env} 项"),
            (0, headers) => format!(" · 请求头 {headers} 项"),
            (env, headers) => format!(" · 环境变量 {env} 项 · 请求头 {headers} 项"),
        };
        format!(
            "{} · {} · {} 秒 · {target}{extras}",
            self.transport, self.risk_level, self.timeout_seconds
        )
    }
}

/// MCP 全局设置 + 全部 Server（设置页这一栏的数据快照）。
#[derive(Clone)]
pub struct McpSettings {
    pub enabled: bool,
    pub allow_external_network_tools: bool,
    pub require_confirmation_for_write: bool,
    pub require_confirmation_for_command: bool,
    pub audit_log_enabled: bool,
    pub default_timeout_seconds: i64,
    pub servers: Vec<McpServer>,
}

/// 全局开关 / 策略 / 默认超时的一组取值（改任意一项就整组回传给后端）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct McpGlobals {
    pub enabled: bool,
    pub allow_external_network_tools: bool,
    pub require_confirmation_for_write: bool,
    pub require_confirmation_for_command: bool,
    pub audit_log_enabled: bool,
    pub default_timeout_seconds: i64,
}

impl McpGlobals {
    pub fn of(settings: &McpSettings) -> McpGlobals {
        McpGlobals {
            enabled: settings.enabled,
            allow_external_network_tools: settings.allow_external_network_tools,
            require_confirmation_for_write: settings.require_confirmation_for_write,
            require_confirmation_for_command: settings.require_confirmation_for_command,
            audit_log_enabled: settings.audit_log_enabled,
            default_timeout_seconds: settings.default_timeout_seconds,
        }
    }
}

/// 一个 MCP Server 的编辑草稿（新增或修改）。
///
/// `env` / `headers` 在界面上是 `KEY=VALUE;KEY2=VALUE2` 文本，与 TUI 编辑器同一写法；
/// `original_name` 非空表示这是对已有条目的修改（改名时按它找到旧条目再替换）。
#[derive(Clone)]
pub struct Draft {
    pub original_name: Option<String>,
    pub name: String,
    pub enabled: bool,
    pub transport: String,
    pub command: String,
    pub args: String,
    pub url: String,
    pub timeout_seconds: i64,
    pub risk_level: String,
    pub env: String,
    pub headers: String,
}

impl Draft {
    /// 新建一台 Server 的默认草稿：stdio、受限、启用，超时沿用全局默认值。
    pub fn blank(default_timeout_seconds: i64) -> Draft {
        Draft {
            original_name: None,
            name: String::new(),
            enabled: true,
            transport: "stdio".to_string(),
            command: String::new(),
            args: String::new(),
            url: String::new(),
            timeout_seconds: default_timeout_seconds.clamp(1, 360),
            risk_level: "restricted".to_string(),
            env: String::new(),
            headers: String::new(),
        }
    }

    /// 点「改」之后表单里填的内容：把磁盘上的那份配置原样铺开。
    pub fn of(server: &McpServer) -> Draft {
        Draft {
            original_name: Some(server.name.clone()),
            name: server.name.clone(),
            enabled: server.enabled,
            transport: if server.transport.trim().is_empty() {
                "stdio".to_string()
            } else {
                server.transport.clone()
            },
            command: server.command.clone(),
            args: args_text(&server.args),
            url: server.url.clone(),
            timeout_seconds: server.timeout_seconds.clamp(1, 360),
            risk_level: if server.risk_level.trim().is_empty() {
                "restricted".to_string()
            } else {
                server.risk_level.clone()
            },
            env: pairs_text(&server.env),
            headers: pairs_text(&server.headers),
        }
    }
}

/// 参数列表 → 编辑器里的命令行：含空白 / 引号 / 反斜杠的项用双引号包起来，
/// 与后端保存侧的 `shlex_split(posix=true)` 口径互逆（与 TUI 的 `mcp_args_text` 同规则）。
pub fn args_text(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            let needs_quote = arg.is_empty()
                || arg
                    .chars()
                    .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\'));
            if needs_quote {
                format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 键值表 → 编辑器里的 `KEY=VALUE;KEY=VALUE` 文本（保存侧按同一格式解析）。
pub fn pairs_text(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(";")
}

/// 一栏里点出来的动作。
pub enum Action {
    None,
    /// 重新读一遍 MCP 配置与连接状态。
    Refresh,
    /// 全局开关 / 策略 / 默认超时改了：整组写盘并重连。
    SetGlobals(McpGlobals),
    /// 新开一张 Server 表单。
    New,
    /// 改某一台 Server（把它的配置填进表单）。
    Edit(String),
    /// 提交表单。
    Save,
    /// 丢弃表单。
    Cancel,
    /// 翻某一台的启用开关（即时保存并重连）。
    ToggleServer { name: String, enabled: bool },
    /// 第一次点「删」：先变成「确认删除」，再点才真删。
    ArmDelete(String),
    /// 删某一台 Server。
    Delete(String),
}

/// 一次要落盘的 MCP 改动（界面动作转成后端命令；后端负责写盘、回读校验与热重连）。
pub enum Change {
    Globals(McpGlobals),
    SaveServer(Box<Draft>),
    SetServerEnabled { name: String, enabled: bool },
    DeleteServer { name: String },
}

impl Change {
    /// 保存成功后是否该把编辑表单收起来：只有「保存 Server」这一项是。
    ///
    /// 改全局开关时表单可能正开着（草稿里有未保存的内容），不能顺手把它关掉。
    pub fn closes_form(&self) -> bool {
        matches!(self, Change::SaveServer(_))
    }
}

/// 这一栏的只读数据（表单草稿单独可变借入）。
pub struct PaneData<'a> {
    pub settings: Option<&'a McpSettings>,
    /// 配置读取失败的原因（空串表示没问题）。
    pub load_error: &'a str,
    /// 上一次保存成功的一句话回执。
    pub notice: &'a str,
    /// 上一次保存失败的原因。
    pub error: &'a str,
    /// 有写入在途（按钮转圈并挡连点）。
    pub busy: bool,
    /// 已经点过一次「删」、等第二次确认的那台 Server。
    pub pending_delete: Option<&'a str>,
}

/// 画一栏。`draft` 为 `Some` 时在清单上方铺开编辑表单。
pub fn pane(ui: &mut Ui<'_>, data: &PaneData<'_>, draft: Option<&mut Draft>) -> Action {
    let theme = ui.theme();
    let mut action = Action::None;

    ui.row().w_fill().items_center().gap(8).children(|ui| {
        ui.text("MCP 设置").text_sm().font_bold();
        if let Some(settings) = data.settings {
            ui.text(format_args!("{} 台 Server", settings.servers.len()))
                .text_sm()
                .muted();
        }
        ui.spacer();
        if ui
            .button("新增 Server")
            .small()
            .primary()
            .icon(IconName::Plus)
            .clicked()
        {
            action = Action::New;
        }
        if ui
            .button("重新读取")
            .small()
            .icon(IconName::Refresh)
            .clicked()
        {
            action = Action::Refresh;
        }
    });
    ui.text("全局开关、策略与 Server 单条改动都直接写回 config.toml 并即时重连；Server 的环境变量与请求头也在编辑表单里维护。")
        .text_sm()
        .muted();

    if !data.notice.is_empty() {
        ui.text(data.notice).text_sm().text_color(theme.accent);
    }
    if !data.error.is_empty() {
        ui.alert(data.error).danger().title("MCP 设置没有保存");
    }
    if !data.load_error.is_empty() {
        ui.alert(data.load_error)
            .danger()
            .title("MCP 配置读不出来");
    }

    // 表单摆在清单上方：清单长起来时不用先滚过全部 Server 才够得着。
    let mut editing: Option<String> = None;
    if let Some(draft) = draft {
        editing = draft.original_name.clone();
        let inner = draw_form(ui, draft, data.busy);
        if !matches!(inner, Action::None) {
            action = inner;
        }
    }

    let Some(settings) = data.settings else {
        if data.load_error.is_empty() {
            ui.text("还没有读到 MCP 配置").text_sm().muted();
        }
        return action;
    };

    ui.separator();
    draw_globals(ui, settings, &mut action);
    ui.separator();

    ui.row().w_fill().items_center().gap(8).children(|ui| {
        ui.text("Server").text_sm().font_bold();
        ui.text(format_args!("{} 台", settings.servers.len()))
            .text_sm()
            .muted();
        ui.text("开关即时生效；「删」需点两下确认。")
            .text_sm()
            .muted();
    });

    if settings.servers.is_empty() {
        ui.empty("还没有配置 MCP Server")
            .description("点「新增 Server」添加一台：本地进程填命令与参数，HTTP 服务填地址。")
            .icon(IconName::Settings);
        return action;
    }

    for server in &settings.servers {
        let arming = data.pending_delete == Some(server.name.as_str());
        ui.container(Style::column().w_fill().py(8).gap(3)).children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.text(server.name.as_str())
                    .text_sm()
                    .font_bold()
                    .truncate()
                    .tooltip(server.name.as_str());
                ui.text(if server.enabled { "启用" } else { "禁用" })
                    .text_sm()
                    .text_color(if server.enabled {
                        theme.accent
                    } else {
                        theme.muted_foreground
                    });
                ui.spacer();
                let mut enabled = server.enabled;
                if ui.switch(&mut enabled, "").changed() {
                    action = Action::ToggleServer {
                        name: server.name.clone(),
                        enabled,
                    };
                }
                if ui.button("改").small().clicked() {
                    action = Action::Edit(server.name.clone());
                }
                let mut button = ui
                    .button(if arming { "确认删除" } else { "删" })
                    .small()
                    .danger()
                    .icon(IconName::Trash);
                if !arming {
                    button = button.outline();
                }
                if button.clicked() {
                    action = if arming {
                        Action::Delete(server.name.clone())
                    } else {
                        Action::ArmDelete(server.name.clone())
                    };
                }
            });
            ui.text(server.summary())
                .text_sm()
                .muted()
                .truncate()
                .tooltip(server.summary());
            if editing.as_deref() == Some(server.name.as_str()) {
                ui.text("正在改这一条：表单在上面。")
                    .text_sm()
                    .text_color(theme.accent);
            }
        });
        ui.separator();
    }
    action
}

/// 全局开关与默认超时：拨一下就是一次写盘 + 重连。
fn draw_globals(ui: &mut Ui<'_>, settings: &McpSettings, action: &mut Action) {
    let mut globals = McpGlobals::of(settings);
    ui.text("全局").text_sm().font_bold();
    ui.form().children(|ui| {
        let switches: [(&str, &str, bool); 5] = [
            ("启用 MCP", "总开关；关掉后所有 Server 都不连接。", settings.enabled),
            (
                "允许外部网络工具",
                "MCP Tool 需要访问外部网络时是否放行。",
                settings.allow_external_network_tools,
            ),
            (
                "写操作需确认",
                "MCP Tool 声明为写入类时，调用前先走审批。",
                settings.require_confirmation_for_write,
            ),
            (
                "命令操作需确认",
                "MCP Tool 声明为执行命令时，调用前先走审批。",
                settings.require_confirmation_for_command,
            ),
            ("记录审计日志", "每次 MCP Tool 调用落一条审计记录。", settings.audit_log_enabled),
        ];
        for (label, hint, value) in switches {
            ui.field(label).description(hint).children(|ui| {
                let mut on = value;
                if ui.switch(&mut on, "").changed() {
                    match label {
                        "启用 MCP" => globals.enabled = on,
                        "允许外部网络工具" => globals.allow_external_network_tools = on,
                        "写操作需确认" => globals.require_confirmation_for_write = on,
                        "命令操作需确认" => globals.require_confirmation_for_command = on,
                        _ => globals.audit_log_enabled = on,
                    }
                    *action = Action::SetGlobals(globals);
                }
            });
        }
        ui.field("默认超时")
            .description("单个 Server 没单独设超时时用它；上限 360 秒。")
            .children(|ui| {
                let mut seconds = settings.default_timeout_seconds;
                ui.row().items_center().gap(6).children(|ui| {
                    if ui
                        .number_input(&mut seconds, 1..=360)
                        .step(5)
                        .small()
                        .w(140.0)
                        .changed()
                    {
                        globals.default_timeout_seconds = seconds;
                        *action = Action::SetGlobals(globals);
                    }
                    ui.text("秒").text_sm().muted();
                });
            });
    });
}

/// 编辑表单：名称、启用、传输、命令、参数、地址、超时、风险等级、环境变量、请求头。
fn draw_form(ui: &mut Ui<'_>, draft: &mut Draft, busy: bool) -> Action {
    let mut result = Action::None;
    let title = match &draft.original_name {
        Some(name) => format!("改 Server：{name}"),
        None => "新建 Server".to_string(),
    };

    ui.row().w_fill().items_center().gap(8).children(|ui| {
        ui.text(title.as_str()).text_sm().font_bold();
        if draft.original_name.is_some() {
            ui.text("（可改名，按旧名替换原条目）").text_sm().muted();
        }
        ui.spacer();
        if ui
            .button(if busy { "保存中…" } else { "保存" })
            .small()
            .primary()
            .loading(busy)
            .clicked()
            && !busy
        {
            result = Action::Save;
        }
        if ui.button("取消").small().clicked() {
            result = Action::Cancel;
        }
    });

    ui.form().children(|ui| {
        ui.field("名称")
            .description("小写字母、数字、下划线与连字符；它就是 config.toml 里 servers 下的键。")
            .children(|ui| {
                let _ = ui
                    .text_input(&mut draft.name)
                    .small()
                    .placeholder("aoci");
            });
        ui.field("启用")
            .description("禁用的 Server 保留配置，但不连接。")
            .children(|ui| {
                let _ = ui.switch(&mut draft.enabled, "");
            });
        ui.field("传输方式")
            .description("stdio = 拉起本地子进程；streamable_http = 连接 HTTP 服务。")
            .children(|ui| {
                let options = [
                    ("stdio", "stdio（本地进程）"),
                    ("streamable_http", "streamable_http（HTTP 服务）"),
                ]
                .iter()
                .map(|(value, label)| (value.to_string(), label.to_string()))
                .collect::<Vec<_>>();
                let _ = ui.select(&mut draft.transport, &options).small().w(260.0);
            });
        ui.field("启动命令")
            .description("stdio 用；可执行文件路径或 PATH 里的名字。")
            .children(|ui| {
                let _ = ui
                    .text_input(&mut draft.command)
                    .small()
                    .placeholder("uvx");
            });
        ui.field("启动参数")
            .description("stdio 用；带空格 / 引号的参数用双引号包起来。")
            .children(|ui| {
                let _ = ui
                    .text_input(&mut draft.args)
                    .small()
                    .placeholder("aoci-mcp --stdio");
            });
        ui.field("服务地址")
            .description("HTTP 用；明文 http 只允许 localhost / 127.0.0.1。")
            .children(|ui| {
                let _ = ui
                    .text_input(&mut draft.url)
                    .small()
                    .placeholder("http://127.0.0.1:3000/mcp");
            });
        ui.field("超时（秒）")
            .description("单次 MCP 调用的等待上限，1–360 秒。")
            .children(|ui| {
                ui.row().items_center().gap(6).children(|ui| {
                    let _ = ui
                        .number_input(&mut draft.timeout_seconds, 1..=360)
                        .step(5)
                        .small()
                        .w(140.0);
                    ui.text("秒").text_sm().muted();
                });
            });
        ui.field("风险等级")
            .description("trusted 只表示来源可信，不等于免审批。")
            .children(|ui| {
                let options = [
                    ("trusted", "trusted（受信任）"),
                    ("restricted", "restricted（按策略确认）"),
                    ("external", "external（外部来源）"),
                ]
                .iter()
                .map(|(value, label)| (value.to_string(), label.to_string()))
                .collect::<Vec<_>>();
                let _ = ui.select(&mut draft.risk_level, &options).small().w(260.0);
            });
        ui.field("环境变量")
            .description("KEY=VALUE，多条用分号隔开；留空表示保持磁盘原值。")
            .children(|ui| {
                let _ = ui
                    .text_input(&mut draft.env)
                    .small()
                    .placeholder("KEY=VALUE;KEY2=VALUE2");
            });
        ui.field("请求头")
            .description("KEY=VALUE，多条用分号隔开；仅 streamable_http 下发。留空保持原值。")
            .children(|ui| {
                let _ = ui
                    .text_input(&mut draft.headers)
                    .small()
                    .placeholder("Authorization=Bearer ...");
            });
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_text_quotes_only_when_needed() {
        let args = vec![
            "aoci-mcp".to_string(),
            "--stdio".to_string(),
            "hello world".to_string(),
            String::new(),
            "say \"hi\"".to_string(),
            "C:\\data".to_string(),
        ];
        let text = args_text(&args);
        assert_eq!(
            text,
            "aoci-mcp --stdio \"hello world\" \"\" \"say \\\"hi\\\"\" \"C:\\\\data\""
        );
        // 与保存侧 shlex_split(posix=true) 互逆：切回来还是原来那几项。
        let parsed = omnicrawl_controllers::subagents::shlex_split(&text, true).unwrap();
        assert_eq!(parsed, args);
    }

    #[test]
    fn pairs_text_joins_with_semicolon() {
        let pairs = vec![
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "x=y".to_string()),
        ];
        assert_eq!(pairs_text(&pairs), "A=1;B=x=y");
        assert_eq!(pairs_text(&[]), "");
    }

    #[test]
    fn draft_of_round_trips_server_fields() {
        let server = McpServer {
            name: "aoci".to_string(),
            enabled: true,
            transport: "stdio".to_string(),
            risk_level: "trusted".to_string(),
            command: "uvx".to_string(),
            args: vec!["aoci-mcp".to_string(), "--stdio".to_string()],
            url: String::new(),
            timeout_seconds: 60,
            env: vec![("TOKEN".to_string(), "s3cret".to_string())],
            headers: vec![],
        };
        let draft = Draft::of(&server);
        assert_eq!(draft.original_name.as_deref(), Some("aoci"));
        assert_eq!(draft.args, "aoci-mcp --stdio");
        assert_eq!(draft.env, "TOKEN=s3cret");
        assert_eq!(draft.headers, "");
        assert_eq!(draft.timeout_seconds, 60);
        let blank = Draft::blank(90);
        assert!(blank.original_name.is_none());
        assert_eq!(blank.transport, "stdio");
        assert_eq!(blank.risk_level, "restricted");
        assert_eq!(blank.timeout_seconds, 90);
    }

    #[test]
    fn server_summary_prefers_url_for_http_and_command_for_stdio() {
        let mut server = McpServer {
            name: "s".to_string(),
            enabled: true,
            transport: "stdio".to_string(),
            risk_level: "restricted".to_string(),
            command: "uvx".to_string(),
            args: vec!["demo".to_string()],
            url: String::new(),
            timeout_seconds: 30,
            env: vec![("A".to_string(), "1".to_string())],
            headers: vec![],
        };
        assert!(server.summary().contains("uvx demo"));
        assert!(server.summary().contains("环境变量 1 项"));
        server.transport = "streamable_http".to_string();
        server.url = "http://127.0.0.1:3000/mcp".to_string();
        assert!(server.summary().contains("http://127.0.0.1:3000/mcp"));
    }
}