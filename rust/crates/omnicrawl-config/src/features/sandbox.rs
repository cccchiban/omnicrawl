//! 沙盒配置（`[sandbox]` 段）。
//!
//! 设计见 `rust/assets/docs/sandbox_windows_design.md`。本模块只负责**读写配置与校验**，
//! 以及把配置折算成 [`SandboxPolicy`]。真正的隔离在 `omnicrawl-host` 的 `sandbox` 模块里。
//!
//! 三档开关（缺一档都会让用户踩坑，见设计文档 §9.2）：
//!
//! - `enabled = false`：与没有沙盒时完全一致，零额外开销；
//! - `enabled = true, mode = "off"`：**dry-run**，只判定"本会拦什么"并记录，不真隔离；
//! - `enabled = true, mode = "appcontainer"`：真隔离。

use std::path::{Path, PathBuf};

use crate::core::runtime::{get_section, load_config_data, save_config_data, ConfigEnvironment};
use crate::error::ConfigError;
use crate::toml::Value;

/// `[sandbox] mode` 允许取值。
pub const SANDBOX_MODES: &str = "off, appcontainer, landlock";

/// `[sandbox.net] policy` 允许取值。
pub const SANDBOX_NET_POLICIES: &str = "offline, ask, allowlist, online";

/// 隔离强度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    /// 只判定并记录，不真隔离（dry-run）。
    Off,
    /// AppContainer + Job Object 真隔离（仅 Windows）。
    AppContainer,
    /// Landlock 真隔离（仅 Linux）。
    Landlock,
}

impl SandboxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::AppContainer => "appcontainer",
            Self::Landlock => "landlock",
        }
    }

    /// 这一档模式是否要求真隔离（与平台无关：平台支持与否由运行期的 gate 判定）。
    pub fn requires_isolation(self) -> bool {
        matches!(self, Self::AppContainer | Self::Landlock)
    }

    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        match value.trim().to_lowercase().as_str() {
            "off" | "dry_run" | "dry-run" => Ok(Self::Off),
            "appcontainer" | "container" => Ok(Self::AppContainer),
            // `bwrap` / `linux` 是便利别名：都指「Linux 上的真隔离」这一档。
            "landlock" | "bwrap" | "linux" => Ok(Self::Landlock),
            other => Err(ConfigError::new(format!(
                "sandbox.mode 仅支持 {SANDBOX_MODES}，当前值：{other}。"
            ))),
        }
    }
}

/// 网络策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetPolicy {
    /// 全拒（回环除外）。
    Offline,
    /// 每个新目标审批一次，会话内记住（默认）。
    Ask,
    /// 仅白名单放行，其余拒绝。
    Allowlist,
    /// 全放行，仅记录。
    Online,
}

impl NetPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Ask => "ask",
            Self::Allowlist => "allowlist",
            Self::Online => "online",
        }
    }

    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        match value.trim().to_lowercase().as_str() {
            "offline" | "none" | "deny" => Ok(Self::Offline),
            "ask" | "confirm" | "approval" => Ok(Self::Ask),
            "allowlist" | "allow_list" | "whitelist" => Ok(Self::Allowlist),
            "online" | "allow" | "all" => Ok(Self::Online),
            other => Err(ConfigError::new(format!(
                "sandbox.net.policy 仅支持 {SANDBOX_NET_POLICIES}，当前值：{other}。"
            ))),
        }
    }
}

/// 资源限额。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxLimits {
    pub max_processes: u32,
    pub max_memory_mb: u64,
    /// 0 表示不设 CPU 速率上限（避免误伤正常编译）。
    pub cpu_rate_percent: u32,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            max_processes: 64,
            max_memory_mb: 4096,
            cpu_rate_percent: 0,
        }
    }
}

/// `[sandbox]` 段的完整取值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    pub enabled: bool,
    pub mode: SandboxMode,
    /// 额外可写路径（相对路径按工作区根；支持 glob）。
    pub writable: Vec<String>,
    /// 额外可读路径（同上）。
    pub readable: Vec<String>,
    /// 显式拒绝（读与写都拒，优先级高于任何放行；支持 glob，相对路径按工作区根）。
    pub deny: Vec<String>,
    /// 只读档：工作区默认可读可执行、不可写；`.omnicrawl/.agent_tmp` 与沙盒临时目录仍可写。
    pub read_only: bool,
    pub net_policy: NetPolicy,
    /// `allowlist` 用的域名；支持 `*.suffix` 后缀匹配。
    pub net_allow: Vec<String>,
    /// 永远拒绝，优先级高于放行。
    pub net_deny: Vec<String>,
    /// 是否允许访问私网/链路本地/回环（默认 false：非回环目标解析到这些地址一律拒绝，
    /// 同时挡住 DNS rebinding 把公网域名指回内网）。
    pub net_allow_private: bool,
    /// 是否同时启动 SOCKS5 代理（默认 true；`offline` 下不适用）。
    pub net_socks5: bool,
    pub net_approval_timeout_seconds: u64,
    pub net_log_all: bool,
    /// Linux 可选加固：seccomp 过滤 `ptrace`/`process_vm_*`、Landlock 信号域（ABI ≥ 6）、
    /// 隐藏 `/proc` 里其它进程的视图。默认 false。
    pub harden: bool,
    pub limits: SandboxLimits,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: SandboxMode::Off,
            writable: Vec::new(),
            readable: Vec::new(),
            deny: Vec::new(),
            read_only: false,
            net_policy: NetPolicy::Ask,
            net_allow: Vec::new(),
            net_deny: Vec::new(),
            net_allow_private: false,
            net_socks5: true,
            net_approval_timeout_seconds: 60,
            net_log_all: true,
            harden: false,
            limits: SandboxLimits::default(),
        }
    }
}

impl SandboxConfig {
    /// 是否真的执行隔离（`enabled` 且 mode 要求隔离）。
    ///
    /// 这里**不判平台**：配置层不知道自己在哪个平台跑，写了 `landlock` 却在 Windows 上跑
    /// 应由 `sandbox::gate` 报出可读错误，而不是在解析配置时就静默降级成"不隔离"。
    pub fn isolates(&self) -> bool {
        self.enabled && self.mode.requires_isolation()
    }

    /// 是否 dry-run：开关打开但只判定不隔离。
    pub fn is_dry_run(&self) -> bool {
        self.enabled && self.mode == SandboxMode::Off
    }

    /// `/sandbox` 里的一行状态摘要。
    pub fn status_line(&self) -> String {
        if !self.enabled {
            return "沙盒：关闭（`[sandbox] enabled = false`）。子进程以宿主身份运行，".to_string()
                + "仅受审批约束。";
        }
        let fs_note = if self.read_only {
            "工作区只读档（工作区可读可执行、不可写；临时目录仍可写）"
        } else {
            "工作区可读写"
        };
        let deny_note = if self.deny.is_empty() {
            String::new()
        } else {
            format!("；显式拒绝 {} 条", self.deny.len())
        };
        if self.is_dry_run() {
            return format!(
                "沙盒：dry-run（`mode = off`）。只判定并记录「本会拦什么」，不真隔离；{}；网络策略 {}{}。",
                fs_note,
                self.net_policy.as_str(),
                deny_note
            );
        }
        match self.mode {
            SandboxMode::AppContainer => format!(
                "沙盒：appcontainer（真隔离，`bash` 不进工具表，`powershell` 自动启用）。             网络策略 {}，{}，进程上限 {}，内存上限 {}MB{}。",
                self.net_policy.as_str(),
                fs_note,
                self.limits.max_processes,
                self.limits.max_memory_mb,
                deny_note
            ),
            SandboxMode::Landlock => string_landlock_status(self),
            // `is_dry_run` 已排除 Off，这里只是让 match 穷尽。
            SandboxMode::Off => String::new(),
        }
    }
}

/// landlock 档的状态行。Linux 侧的限制（同 UID 进程间干扰挡不住）必须写在明面上。
fn string_landlock_status(config: &SandboxConfig) -> String {
    let offline = if config.net_policy == NetPolicy::Offline {
        "offline 下由内核端口规则全禁，是内核级严格边界"
    } else {
        "网络为应用层代理级（仅 offline 是内核级）"
    };
    let fs_note = if config.read_only {
        "工作区只读档"
    } else {
        "工作区可读写"
    };
    let harden = if config.harden {
        "已开启可选加固（seccomp 禁 ptrace/process_vm_*，Landlock 信号域按内核 ABI 生效，/proc 仅暴露自身进程视图）"
    } else {
        "同 UID 的沙盒进程仍可向宿主进程发信号、可读 /proc；要堵可在 `[sandbox]` 设 `harden = true`（seccomp + Landlock 信号域），或使用 user namespace 或 root"
    };
    format!(
        "沙盒：landlock（真隔离，命令经 `sandbox-exec` 施加文件与网络规则）。{}，网络策略 {}（{}）；{}。\
         注意：{}。",
        fs_note,
        config.net_policy.as_str(),
        offline,
        if config.deny.is_empty() {
            String::new()
        } else {
            format!("显式拒绝 {} 条", config.deny.len())
        },
        harden
    )
}

/// 读取 `[sandbox]` 段；缺项回落到默认值（即"关闭"）。
///
/// 任何类型错误都返回可读中文错误，而不是静默用默认值——沙盒配置写错却按"关闭"跑，
/// 是最危险的一种静默失败。
pub fn load_sandbox_config(
    env: &ConfigEnvironment,
    config_path: Option<&Path>,
) -> Result<SandboxConfig, ConfigError> {
    let data = load_config_data(env, config_path)?;
    let section = get_section(&data, "sandbox")?;
    let mut config = SandboxConfig::default();
    if section.is_empty() {
        return Ok(config);
    }

    config.enabled = flag(&section, "enabled", "sandbox.enabled", false)?;
    if let Some(value) = text(&section, "mode", "sandbox.mode")? {
        config.mode = SandboxMode::parse(&value)?;
    }
    // 旧版 `escape_auto_review` 已移除：无论旧配置写的是布尔、字符串还是表，都按未知键
    // 安全忽略，不能因为遗留的废弃字段让整个 `[sandbox]` 段读不出来。

    // `[sandbox.fs]` 在解析后是 `sandbox` 表里的 `fs` 子表，不是顶层 `"sandbox.fs"` 键。
    let fs = nested(&section, "fs")?;
    if let Some(list) = string_list(&fs, "writable", "sandbox.fs.writable")? {
        config.writable = list;
    }
    if let Some(list) = string_list(&fs, "readable", "sandbox.fs.readable")? {
        config.readable = list;
    }
    if let Some(list) = string_list(&fs, "deny", "sandbox.fs.deny")? {
        config.deny = list;
    }
    config.read_only = flag(&fs, "read_only", "sandbox.fs.read_only", false)?;

    let net = nested(&section, "net")?;
    if let Some(value) = text(&net, "policy", "sandbox.net.policy")? {
        config.net_policy = NetPolicy::parse(&value)?;
    }
    if let Some(list) = string_list(&net, "allow", "sandbox.net.allow")? {
        config.net_allow = list;
    }
    if let Some(list) = string_list(&net, "deny", "sandbox.net.deny")? {
        config.net_deny = list;
    }
    if let Some(value) = integer(
        &net,
        "approval_timeout_seconds",
        "sandbox.net.approval_timeout_seconds",
    )? {
        config.net_approval_timeout_seconds = value.max(1) as u64;
    }
    config.net_log_all = flag(&net, "log_all", "sandbox.net.log_all", true)?;
    config.net_allow_private = flag(&net, "allow_private", "sandbox.net.allow_private", false)?;
    config.net_socks5 = flag(&net, "socks5", "sandbox.net.socks5", true)?;
    config.harden = flag(&section, "harden", "sandbox.harden", false)?;

    let limits = nested(&section, "limits")?;
    if let Some(value) = integer(&limits, "max_processes", "sandbox.limits.max_processes")? {
        config.limits.max_processes = value.clamp(1, 4096) as u32;
    }
    if let Some(value) = integer(&limits, "max_memory_mb", "sandbox.limits.max_memory_mb")? {
        config.limits.max_memory_mb = value.clamp(64, 1024 * 1024) as u64;
    }
    if let Some(value) = integer(
        &limits,
        "cpu_rate_percent",
        "sandbox.limits.cpu_rate_percent",
    )? {
        config.limits.cpu_rate_percent = value.clamp(0, 100) as u32;
    }

    validate(&config)?;
    Ok(config)
}

/// 语义校验：跨字段的约束放在这里，单字段的类型错误在上面的读取里就报掉了。
pub fn validate(config: &SandboxConfig) -> Result<(), ConfigError> {
    if config.net_policy == NetPolicy::Allowlist && config.net_allow.is_empty() {
        return Err(ConfigError::new(
            "sandbox.net.policy = \"allowlist\" 但 sandbox.net.allow 为空：\
             这会让沙盒完全无法联网，请补白名单或改用 offline。",
        ));
    }
    if config.isolates() && config.limits.max_processes < 2 {
        return Err(ConfigError::new(
            "sandbox.limits.max_processes 至少为 2：命令本身就要占一个进程，\
             上限 1 会让所有命令立刻被杀。",
        ));
    }
    Ok(())
}

/// 写回 `[sandbox]` 段（先 `validate`，校验不过则一个字都不写）。
///
/// 只覆盖本模块认识的键，其余键与子表按原样保留：手写在 `config.toml` 里的注释会被
/// TOML 读写抹掉，但用户自己加的其它键不会被顺手删除。三层子表（`fs`/`net`/`limits`）
/// 分别合并，不是整段替换——只改网络策略时不该丢掉 `fs.writable`。
pub fn save_sandbox_config(
    env: &ConfigEnvironment,
    config: &SandboxConfig,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    validate(config)?;
    let mut data = load_config_data(env, config_path)?;
    let mut section = match data.get("sandbox") {
        Some(Value::Table(table)) => table.clone(),
        _ => crate::toml::Table::new(),
    };

    section.insert("enabled".to_string(), Value::Boolean(config.enabled));
    section.insert(
        "mode".to_string(),
        Value::String(config.mode.as_str().to_string()),
    );
    // 已移除的废弃开关不再写回；读旧配置时已被安全忽略。
    section.remove("escape_auto_review");

    let mut fs = nested(&section, "fs")?;
    fs.insert("writable".to_string(), string_array(&config.writable));
    fs.insert("readable".to_string(), string_array(&config.readable));
    fs.insert("deny".to_string(), string_array(&config.deny));
    fs.insert("read_only".to_string(), Value::Boolean(config.read_only));
    section.insert("fs".to_string(), Value::Table(fs));

    let mut net = nested(&section, "net")?;
    net.insert(
        "policy".to_string(),
        Value::String(config.net_policy.as_str().to_string()),
    );
    net.insert("allow".to_string(), string_array(&config.net_allow));
    net.insert("deny".to_string(), string_array(&config.net_deny));
    net.insert(
        "approval_timeout_seconds".to_string(),
        Value::Integer(config.net_approval_timeout_seconds as i64),
    );
    net.insert("log_all".to_string(), Value::Boolean(config.net_log_all));
    net.insert(
        "allow_private".to_string(),
        Value::Boolean(config.net_allow_private),
    );
    net.insert("socks5".to_string(), Value::Boolean(config.net_socks5));
    section.insert("net".to_string(), Value::Table(net));
    section.insert("harden".to_string(), Value::Boolean(config.harden));

    let mut limits = nested(&section, "limits")?;
    limits.insert(
        "max_processes".to_string(),
        Value::Integer(config.limits.max_processes as i64),
    );
    limits.insert(
        "max_memory_mb".to_string(),
        Value::Integer(config.limits.max_memory_mb as i64),
    );
    limits.insert(
        "cpu_rate_percent".to_string(),
        Value::Integer(config.limits.cpu_rate_percent as i64),
    );
    section.insert("limits".to_string(), Value::Table(limits));

    data.insert("sandbox".to_string(), Value::Table(section));
    save_config_data(env, &data, config_path)
}

fn string_array(items: &[String]) -> Value {
    Value::Array(items.iter().cloned().map(Value::String).collect())
}

/// `[sandbox.fs]` 这类子表：`get_section` 只认表名，嵌套表要在这里取。
fn nested(section: &crate::toml::Table, key: &str) -> Result<crate::toml::Table, ConfigError> {
    match section.get(key) {
        None => Ok(crate::toml::Table::new()),
        Some(Value::Table(table)) => Ok(table.clone()),
        Some(_) => Err(ConfigError::new(format!(
            "配置项 sandbox.{key} 必须是对象。"
        ))),
    }
}

fn flag(
    section: &crate::toml::Table,
    key: &str,
    path: &str,
    default: bool,
) -> Result<bool, ConfigError> {
    match section.get(key) {
        None => Ok(default),
        Some(Value::Boolean(value)) => Ok(*value),
        Some(_) => Err(ConfigError::new(format!("配置项 {path} 必须是布尔值。"))),
    }
}

fn text(
    section: &crate::toml::Table,
    key: &str,
    path: &str,
) -> Result<Option<String>, ConfigError> {
    match section.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.trim().to_string())),
        Some(_) => Err(ConfigError::new(format!("配置项 {path} 必须是字符串。"))),
    }
}

fn integer(
    section: &crate::toml::Table,
    key: &str,
    path: &str,
) -> Result<Option<i64>, ConfigError> {
    match section.get(key) {
        None => Ok(None),
        Some(Value::Integer(value)) => Ok(Some(*value)),
        Some(_) => Err(ConfigError::new(format!("配置项 {path} 必须是整数。"))),
    }
}

fn string_list(
    section: &crate::toml::Table,
    key: &str,
    path: &str,
) -> Result<Option<Vec<String>>, ConfigError> {
    match section.get(key) {
        None => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(text) => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            out.push(trimmed.to_string());
                        }
                    }
                    _ => {
                        return Err(ConfigError::new(format!(
                            "配置项 {path} 的每一项都必须是字符串。"
                        )));
                    }
                }
            }
            Ok(Some(out))
        }
        // 单个字符串也接受：`allow = "example.com"` 不必写成数组。
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            Ok(Some(if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![trimmed.to_string()]
            }))
        }
        // 空表按空列表读：手写成 `[sandbox.fs]` 下多带一个 `[sandbox.fs.readable]` 表头
        // （或任何一次把该键写成空表）都会解析成「空表」，语义上就是「没有额外路径」。
        // 这曾经让整个 `[sandbox]` 段读不出来，连设置面板都打不开——类型错误不该由
        // 一个没有内容的表头触发。
        Some(Value::Table(table)) if table.is_empty() => Ok(Some(Vec::new())),
        Some(Value::Table(_)) => Err(ConfigError::new(format!(
            "配置项 {path} 必须是字符串数组，当前被写成了子表：请把它改成数组写法，\
             或删掉对应的 `[{path}]` 表头。"
        ))),
        Some(_) => Err(ConfigError::new(format!(
            "配置项 {path} 必须是字符串数组。"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_from(text: &str) -> Result<SandboxConfig, ConfigError> {
        // 目录名必须每次唯一：按进程 ID 命名会让并发跑的用例写同一个文件、互相踩踏。
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "omnicrawl-sandbox-config-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("建目录");
        let path = dir.join("config.toml");
        std::fs::write(&path, text).expect("写配置");
        let env = ConfigEnvironment::new(dir.clone(), std::env::consts::OS);
        let result = load_sandbox_config(&env, Some(&path));
        std::fs::remove_dir_all(&dir).ok();
        result
    }

    /// 在临时目录里跑一次写盘的往返，返回写回后的文本与重新读出的配置。
    fn save_roundtrip(
        text: &str,
        edit: impl FnOnce(&mut SandboxConfig),
    ) -> (String, SandboxConfig) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "omnicrawl-sandbox-save-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("建目录");
        let path = dir.join("config.toml");
        std::fs::write(&path, text).expect("写配置");
        let env = ConfigEnvironment::new(dir.clone(), std::env::consts::OS);
        let mut config = load_sandbox_config(&env, Some(&path)).expect("应可读");
        edit(&mut config);
        save_sandbox_config(&env, &config, Some(&path)).expect("应可写");
        let written = std::fs::read_to_string(&path).expect("应可读回");
        let reloaded = load_sandbox_config(&env, Some(&path)).expect("应可再读");
        std::fs::remove_dir_all(&dir).ok();
        (written, reloaded)
    }

    #[test]
    fn save_roundtrip_keeps_every_field() {
        let (_, config) = save_roundtrip("", |config| {
            config.enabled = true;
            config.mode = SandboxMode::AppContainer;
            config.writable = vec!["D:\\work\\out".to_string()];
            config.readable = vec!["C:\\tools".to_string()];
            config.net_policy = NetPolicy::Allowlist;
            config.net_allow = vec!["*.github.com".to_string()];
            config.net_deny = vec!["example.com".to_string()];
            config.net_approval_timeout_seconds = 30;
            config.net_log_all = false;
            config.limits.max_processes = 8;
            config.limits.max_memory_mb = 2048;
            config.limits.cpu_rate_percent = 50;
        });
        assert!(config.enabled);
        assert_eq!(config.mode, SandboxMode::AppContainer);
        assert_eq!(config.writable, vec!["D:\\work\\out".to_string()]);
        assert_eq!(config.readable, vec!["C:\\tools".to_string()]);
        assert_eq!(config.net_policy, NetPolicy::Allowlist);
        assert_eq!(config.net_allow, vec!["*.github.com".to_string()]);
        assert_eq!(config.net_deny, vec!["example.com".to_string()]);
        assert_eq!(config.net_approval_timeout_seconds, 30);
        assert!(!config.net_log_all);
        assert_eq!(config.limits.max_processes, 8);
        assert_eq!(config.limits.max_memory_mb, 2048);
        assert_eq!(config.limits.cpu_rate_percent, 50);
    }

    #[test]
    fn read_only_deny_and_hardening_fields_roundtrip() {
        let (written, config) = save_roundtrip(
            "[sandbox]\nenabled = true\nmode = \"landlock\"\nharden = true\n\
             [sandbox.fs]\nread_only = true\ndeny = [\"**/*.env\", \"secrets/**\"]\n\
             [sandbox.net]\nallow_private = true\nsocks5 = false\n",
            |config| {
                config.deny.push("~/.ssh".to_string());
            },
        );
        assert!(config.read_only, "只读档应读回");
        assert!(config.harden, "可选加固应读回");
        assert!(config.net_allow_private, "allow_private 应读回");
        assert!(!config.net_socks5, "socks5 应读回");
        assert_eq!(
            config.deny,
            vec!["**/*.env".to_string(), "secrets/**".to_string(), "~/.ssh".to_string()]
        );
        assert!(written.contains("read_only = true"), "{written}");
        assert!(written.contains("allow_private = true"), "{written}");
        assert!(written.contains("harden = true"), "{written}");
        // 默认值：只读档关、私网屏蔽开、SOCKS5 开、加固关。
        let config = load_from("").expect("空配置可用");
        assert!(!config.read_only);
        assert!(!config.net_allow_private);
        assert!(config.net_socks5);
        assert!(!config.harden);
        assert!(config.deny.is_empty());
    }

    #[test]
    fn landlock_status_mentions_read_only_deny_and_harden() {
        let config = load_from(
            "[sandbox]\nenabled = true\nmode = \"landlock\"\nharden = true\n\
             [sandbox.fs]\nread_only = true\ndeny = [\"**/*.env\"]\n",
        )
        .expect("应可读");
        let line = config.status_line();
        assert!(line.contains("只读档"), "{line}");
        assert!(line.contains("显式拒绝 1 条"), "{line}");
        assert!(line.contains("seccomp"), "{line}");
    }

    #[test]
    fn save_merges_subtables_instead_of_replacing_them() {
        // 只改网络策略时，`fs.writable` 必须原样留在文件里。
        let (written, config) =
            save_roundtrip("[sandbox.fs]\nwritable = [\"D:\\\\keep\"]\n", |config| {
                config.net_policy = NetPolicy::Online
            });
        assert_eq!(config.writable, vec!["D:\\keep".to_string()]);
        assert!(written.contains("keep"), "写回后仍应含原有可写路径");
    }

    #[test]
    fn save_preserves_unknown_keys() {
        let (written, _) = save_roundtrip("[sandbox]\nfuture_key = \"x\"\n", |config| {
            config.enabled = true
        });
        assert!(
            written.contains("future_key"),
            "本模块不认识的键不该被写盘顺手删掉：{written}"
        );
    }

    #[test]
    fn save_refuses_invalid_config_without_writing() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "omnicrawl-sandbox-invalid-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("建目录");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[sandbox]\nenabled = false\n").expect("写配置");
        let env = ConfigEnvironment::new(dir.clone(), std::env::consts::OS);
        let mut config = load_sandbox_config(&env, Some(&path)).expect("应可读");
        // allowlist 却没有白名单：校验必须拦住，且文件保持原样。
        config.net_policy = NetPolicy::Allowlist;
        let error = save_sandbox_config(&env, &config, Some(&path)).expect_err("应拒绝写入");
        assert!(error.message().contains("allowlist"));
        let text = std::fs::read_to_string(&path).expect("应可读回");
        assert!(
            !text.contains("allowlist"),
            "校验失败时不应写任何内容：{text}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_section_means_disabled() {
        let config = load_from("").expect("空配置可用");
        assert!(!config.enabled);
        assert!(!config.isolates());
        assert!(!config.is_dry_run());
    }

    #[test]
    fn legacy_escape_auto_review_is_ignored_safely() {
        // 废弃字段无论写成什么类型都不应让 `[sandbox]` 段解析失败。
        for text in [
            "[sandbox]\nenabled = true\nescape_auto_review = true\n",
            "[sandbox]\nescape_auto_review = false\n",
            "[sandbox]\nescape_auto_review = \"yes\"\n",
            "[sandbox]\nescape_auto_review = { bad = 1 }\n",
            "[sandbox]\nescape_auto_review = 42\n",
        ] {
            let config = load_from(text).unwrap_or_else(|error| {
                panic!("旧配置应被安全忽略：{text:?} -> {}", error.message())
            });
            assert!(config.enabled || !text.contains("enabled = true"));
        }
        // 保存时顺手清掉废弃键，其余未知键仍保留。
        let (written, _) = save_roundtrip(
            "[sandbox]\nescape_auto_review = true\nfuture_key = \"x\"\n",
            |config| config.enabled = true,
        );
        assert!(!written.contains("escape_auto_review"), "{written}");
        assert!(written.contains("future_key"), "{written}");
    }

    #[test]
    fn enabled_with_mode_off_is_dry_run() {
        let config = load_from("[sandbox]\nenabled = true\nmode = \"off\"\n").expect("应可读");
        assert!(config.enabled);
        assert!(config.is_dry_run());
        assert!(!config.isolates());
        assert!(config.status_line().contains("dry-run"));
    }

    #[test]
    fn enabled_with_appcontainer_isolates() {
        let config =
            load_from("[sandbox]\nenabled = true\nmode = \"appcontainer\"\n").expect("应可读");
        assert!(config.isolates());
        assert!(!config.is_dry_run());
    }

    #[test]
    fn enabled_with_landlock_isolates() {
        let config = load_from("[sandbox]\nenabled = true\nmode = \"landlock\"\n").expect("应可读");
        assert!(config.isolates());
        assert!(!config.is_dry_run());
        // 配置层不判平台：在 Windows 上解析出 landlock 也必须仍算"要求隔离"，
        // 由 gate 报"仅 Linux"，而不是静默降级成不隔离。
        assert!(config.mode.requires_isolation());
        let line = config.status_line();
        assert!(line.contains("landlock"), "{line}");
        assert!(line.contains("user namespace"), "必须如实写明限制：{line}");
    }

    #[test]
    fn landlock_aliases_resolve() {
        for alias in ["landlock", "bwrap", "linux", "Landlock"] {
            assert_eq!(
                SandboxMode::parse(alias).expect("别名"),
                SandboxMode::Landlock,
                "{alias}"
            );
        }
        assert_eq!(SandboxMode::Landlock.as_str(), "landlock");
    }

    #[test]
    fn isolation_is_required_by_both_real_modes_only() {
        assert!(!SandboxMode::Off.requires_isolation());
        assert!(SandboxMode::AppContainer.requires_isolation());
        assert!(SandboxMode::Landlock.requires_isolation());
    }

    #[test]
    fn disabled_overrides_mode() {
        // enabled=false 时即使写了 appcontainer 也不隔离：开关优先。
        let config =
            load_from("[sandbox]\nenabled = false\nmode = \"appcontainer\"\n").expect("应可读");
        assert!(!config.isolates());
        assert!(!config.is_dry_run());
        assert!(config.status_line().contains("关闭"));
    }

    #[test]
    fn nested_tables_are_read() {
        let config = load_from(
            r#"
[sandbox]
enabled = true
mode = "appcontainer"

[sandbox.fs]
writable = ["输出", "D:/data"]
readable = ["C:/tools"]

[sandbox.net]
policy = "allowlist"
allow = ["registry.npmjs.org", "*.githubusercontent.com"]
deny = ["evil.example.com"]
approval_timeout_seconds = 30
log_all = false

[sandbox.limits]
max_processes = 16
max_memory_mb = 2048
cpu_rate_percent = 50
"#,
        )
        .expect("应可读");
        assert_eq!(config.writable, vec!["输出", "D:/data"]);
        assert_eq!(config.readable, vec!["C:/tools"]);
        assert_eq!(config.net_policy, NetPolicy::Allowlist);
        assert_eq!(config.net_allow.len(), 2);
        assert_eq!(config.net_deny, vec!["evil.example.com"]);
        assert_eq!(config.net_approval_timeout_seconds, 30);
        assert!(!config.net_log_all);
        assert_eq!(config.limits.max_processes, 16);
        assert_eq!(config.limits.max_memory_mb, 2048);
        assert_eq!(config.limits.cpu_rate_percent, 50);
    }

    #[test]
    fn inline_subtables_are_read() {
        // TOML 允许写 `net = { policy = "offline" }`，不应被当成错误。
        let config = load_from(
            "[sandbox]\nenabled = true\nmode = \"off\"\nnet = { policy = \"offline\" }\n",
        )
        .expect("内联子表应可读");
        assert_eq!(config.net_policy, NetPolicy::Offline);
    }

    #[test]
    fn a_single_string_is_accepted_for_lists() {
        let config = load_from("[sandbox.net]\npolicy = \"allowlist\"\nallow = \"example.com\"\n")
            .expect("单字符串也接受");
        assert_eq!(config.net_allow, vec!["example.com"]);
    }

    /// 空表头按空列表读：`[sandbox.fs.readable]` 这种写法曾经让整个段读不出来，
    /// 于是设置面板一打开就报「配置项 sandbox.fs.readable 必须是字符串数组」。
    #[test]
    fn an_empty_table_header_reads_as_an_empty_list() {
        let config = load_from(
            r#"
[sandbox]
enabled = true
mode = "appcontainer"

[sandbox.fs]
writable = []

[sandbox.fs.readable]

[sandbox.net]
policy = "ask"
allow = []
deny = []

[sandbox.limits]
max_processes = 64
max_memory_mb = 4096
cpu_rate_percent = 0
"#,
        )
        .expect("空表头应被当成空列表");
        assert!(config.readable.is_empty());
        assert!(config.writable.is_empty());
    }

    /// 带内容的子表仍是类型错误，但错误文案要说清怎么改。
    #[test]
    fn a_non_empty_table_for_a_list_says_how_to_fix_it() {
        let error = load_from("[sandbox.fs.readable]\nC = \"tools\"\n").expect_err("应报错");
        let message = error.message();
        assert!(message.contains("sandbox.fs.readable"), "{message}");
        assert!(message.contains("表头"), "应给出修法：{message}");
    }

    #[test]
    fn allowlist_without_entries_is_rejected() {
        let error = load_from("[sandbox.net]\npolicy = \"allowlist\"\n").expect_err("应报错");
        assert!(error.message().contains("allow"), "{}", error.message());
    }

    #[test]
    fn wrong_types_are_reported_not_ignored() {
        // 关键：配置写错不能静默按"关闭"跑。
        let error = load_from("[sandbox]\nenabled = \"yes\"\n").expect_err("应报错");
        assert!(error.message().contains("布尔"), "{}", error.message());

        let error = load_from("[sandbox]\nmode = \"vm\"\n").expect_err("应报错");
        assert!(
            error.message().contains("landlock"),
            "{}",
            error.message()
        );

        let error = load_from("[sandbox.net]\npolicy = \"maybe\"\n").expect_err("应报错");
        assert!(error.message().contains("offline"), "{}", error.message());
    }

    #[test]
    fn limits_are_clamped_into_a_sane_range() {
        let config = load_from(
            "[sandbox]\nenabled = true\nmode=\"appcontainer\"\n[sandbox.limits]\nmax_processes = 99999\nmax_memory_mb = 1\n",
        )
        .expect("应可读");
        assert_eq!(config.limits.max_processes, 4096);
        assert_eq!(config.limits.max_memory_mb, 64);
    }

    #[test]
    fn mode_and_policy_aliases_resolve() {
        assert_eq!(
            SandboxMode::parse("dry_run").expect("别名"),
            SandboxMode::Off
        );
        assert_eq!(
            SandboxMode::parse("AppContainer").expect("大小写不敏感"),
            SandboxMode::AppContainer
        );
        assert_eq!(
            NetPolicy::parse("whitelist").expect("别名"),
            NetPolicy::Allowlist
        );
        assert_eq!(NetPolicy::parse("ALL").expect("别名"), NetPolicy::Online);
        assert_eq!(NetPolicy::parse("deny").expect("别名"), NetPolicy::Offline);
    }

    #[test]
    fn status_line_matches_the_three_states() {
        let mut config = SandboxConfig::default();
        assert!(config.status_line().contains("关闭"));
        config.enabled = true;
        assert!(config.status_line().contains("dry-run"));
        config.mode = SandboxMode::AppContainer;
        let line = config.status_line();
        assert!(line.contains("appcontainer"), "{line}");
        assert!(line.contains("4096MB"), "{line}");
    }

    #[test]
    fn a_single_process_limit_is_rejected_when_isolating() {
        let error = load_from(
            "[sandbox]\nenabled=true\nmode=\"appcontainer\"\n[sandbox.limits]\nmax_processes=1\n",
        )
        .expect_err("应报错");
        assert!(error.message().contains("至少为 2"), "{}", error.message());
        // 不隔离时同样的配置不报错：只有真隔离才需要这个约束。
        assert!(load_from(
            "[sandbox]\nenabled=true\nmode=\"off\"\n[sandbox.limits]\nmax_processes=1\n"
        )
        .is_ok());
    }
}
