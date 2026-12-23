//! 沙盒策略运行期：配置折算、判定、以及真隔离环境与网络通道的持有点。
//!
//! 设计见 `rust/assets/docs/sandbox_windows_design.md`。本模块承担四件事：
//!
//! 1. 把 `[sandbox]` 配置折算成可查询的策略（[`Sandbox`]）；
//! 2. 判定「某个路径 / 某个网络目标**会不会**被拦」（[`Sandbox::check_path`] /
//!    [`Sandbox::check_target`]）；
//! 3. 在 dry-run（`mode = "off"`）下把判定结果记进[`Sandbox::decisions`]，供 `/sandbox`
//!    展示「本会拦什么」；
//! 4. 真隔离（`mode = "appcontainer"`）下持有容器身份与网络通道，由 [`gate`] 取用。
//!
//! 关闭时一切是空操作：判定恒为放行、不记录、不建容器、不起代理。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use omnicrawl_config::features::sandbox::{NetPolicy, SandboxConfig, SandboxMode};

pub mod elevation;
pub mod escape;
pub mod gate;
pub(crate) mod glob;
pub mod net_approval;
pub mod proxy;
pub mod runtime;

#[cfg(windows)]
pub mod windows;

#[cfg(windows)]
pub use windows::{Isolation, SandboxChild, Spawned, Streamed, Terminator};

mod command;
#[cfg(target_os = "linux")]
pub mod linux;
mod network;
mod path_rules;
mod policy;
/// 一次判定的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// 在允许范围内。
    Allow,
    /// 会被拦下。
    Deny(String),
    /// 需要审批（网络 `ask` 策略下）。
    Ask(String),
}

impl Verdict {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }

    /// `/sandbox` 与日志里的一行展示。
    pub fn label(&self) -> String {
        match self {
            Self::Allow => "放行".to_string(),
            Self::Deny(reason) => format!("拦截（{reason}）"),
            Self::Ask(reason) => format!("待审批（{reason}）"),
        }
    }
}

/// 路径的访问档：`None`（拒绝读也拒绝写）/ `Read`（只读）/ `Write`（可读写）。
///
/// 判定顺序固定：**`[sandbox.fs] deny` 最高**，其次临时目录（永远可写）、工作区
/// （由 `read_only` 决定只读或可写）、显式 `writable`、显式 `readable`，都不命中即拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccess {
    None,
    Read,
    Write,
}

/// 判定类别，用于 `/sandbox` 分组与日志前缀。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
    Net,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "读",
            Self::Write => "写",
            Self::Net => "网络",
        }
    }
}

/// 一条 dry-run 记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub kind: Kind,
    /// 被检查的对象：路径或 `host:port`。
    pub subject: String,
    pub verdict: Verdict,
}

/// 沙盒策略的运行期句柄。
///
/// 默认（配置缺省或 `enabled = false`）是**空操作**：所有判定都返回 `Allow`，
/// 不记录任何东西——这样关闭沙盒时对现有行为与性能零影响。
#[derive(Debug)]
pub struct Sandbox {
    config: SandboxConfig,
    root: PathBuf,
    temp_dir: PathBuf,
    decisions: Mutex<Vec<Decision>>,
    /// 记录条数上限：dry-run 可能跑一整天，不能无限涨。
    max_decisions: usize,
    /// 真隔离环境（容器 + ACL），首次使用时准备并复用。
    #[cfg(windows)]
    isolation: IsolationCache,
    /// Linux 侧的能力探测结果，首次使用时问一次内核并复用。
    #[cfg(target_os = "linux")]
    capability: LinuxCapabilityCache,
    /// 网络通道（代理 + 回环豁免）。首次真正需要时才拉起，失败即降级为断网。
    net: Mutex<NetState>,
    /// 网络审批站：把代理线程的"要不要放行"接到界面上。无界面时按拒绝处理。
    approvals: std::sync::Arc<net_approval::ApprovalStation>,
    /// 跳出沙盒授权站：代码识别到可能需要边界外资源的命令时在这里等用户决定是否宿主执行。
    escape: std::sync::Arc<escape::EscapeStation>,
    /// 最近一次折算出的资源限额摘要（`/sandbox` 展示"实际设了几项"）。
    ///
    /// 限额只在 `Isolation::prepare` 里建，那条路径只在真正要跑命令时才走；
    /// `/sandbox` 不该为此建一个 cgroup，因此这里只缓存已经得到的结果。
    #[cfg(target_os = "linux")]
    limits: std::sync::Mutex<Option<String>>,
}

/// 网络通道的惰性状态。
#[derive(Default)]
pub struct NetState {
    /// 已拉起的代理与回环豁免；`None` 表示尚未尝试。
    running: Option<NetRuntime>,
    /// 拉起失败的原因（`/sandbox` 如实展示）。
    failure: Option<String>,
}

impl std::fmt::Debug for NetState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NetState")
            .field("running", &self.running.is_some())
            .field("failure", &self.failure)
            .finish()
    }
}

/// 一次成功拉起的网络通道。
pub struct NetRuntime {
    proxy: proxy::Proxy,
    /// 回环豁免守卫：析构时撤销。
    #[cfg(windows)]
    _exemption: windows::LoopbackExemption,
}

impl std::fmt::Debug for NetRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NetRuntime")
            .field("port", &self.proxy.port())
            .finish()
    }
}

/// 网络通道的实际形态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetStatus {
    /// 沙盒关着。
    Disabled,
    /// 不需要或不允许出网（`offline` 策略、dry-run）。
    Offline,
    /// 代理已就绪，容器通过它出网（端口是宿主回环代理端口）。
    Proxy(u16),
    /// 拉起失败，已降级为断网。原因如实带出。
    Failed(String),
}

impl NetStatus {
    /// 一句话描述，供 `/sandbox` 与消息展示。
    pub fn describe(&self) -> String {
        match self {
            Self::Disabled => "沙盒未启用".to_string(),
            Self::Offline => "沙盒内不能出网".to_string(),
            Self::Proxy(port) => format!("沙盒内只能经宿主代理 127.0.0.1:{port} 出网"),
            Self::Failed(reason) => format!("网络通道拉起失败，已断网：{reason}"),
        }
    }
}

/// 容器身份与 ACL 授予的缓存。
///
/// 每条命令都重建容器、重算一遍祖先链 ACE 是纯浪费：容器名由工作区派生、ACE 是幂等
/// 授予，同一进程内复用一份即可。`Err` 也缓存——环境不支持时不必每条命令再撞一次墙。
#[cfg(windows)]
#[derive(Default)]
pub struct IsolationCache(
    std::sync::Mutex<Option<Result<std::sync::Arc<windows::Isolation>, String>>>,
);

#[cfg(windows)]
impl std::fmt::Debug for IsolationCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("IsolationCache")
    }
}

#[cfg(windows)]
impl IsolationCache {
    /// 取或准备隔离环境。失败结果同样缓存。
    pub fn get(&self, sandbox: &Sandbox) -> Result<std::sync::Arc<windows::Isolation>, String> {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
        let prepared = windows::Isolation::prepare(sandbox);
        *guard = Some(prepared.clone());
        prepared
    }

    /// 取出已准备好的隔离环境（清空缓存）；从未准备过时返回 `None`。
    ///
    /// 退出清理用：只有真的建过容器才需要销毁，没进过隔离的会话不该去动
    /// 磁盘上的既存 profile（那可能是别的实例正在用的）。
    fn take(&self) -> Option<std::sync::Arc<windows::Isolation>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .and_then(Result::ok)
    }
}

/// dry-run 记录条数上限。超出后只保留前 N 条并标记"已截断"。
pub const MAX_DECISIONS: usize = 512;

/// Linux 能力探测的缓存。
///
/// 探测是一次只读系统调用，开销很小，但每条命令都问一遍没有意义；更重要的是
/// `/sandbox` 与诊断要看到**同一份**结论，缓存能保证一次会话内不会前后不一致。
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct LinuxCapabilityCache(std::sync::Mutex<Option<linux::Capability>>);

#[cfg(target_os = "linux")]
impl std::fmt::Debug for LinuxCapabilityCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LinuxCapabilityCache")
    }
}

#[cfg(target_os = "linux")]
impl LinuxCapabilityCache {
    /// 取或探测一次。
    pub fn get(&self) -> linux::Capability {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get_or_insert_with(linux::capability).clone()
    }
}
#[cfg(test)]
use command::{looks_like_path, target_of_url};
#[cfg(test)]
use path_rules::split_target;
#[cfg(test)]
mod tests {
    use super::*;
    use omnicrawl_config::features::sandbox::SandboxMode;

    fn enabled(mode: SandboxMode) -> SandboxConfig {
        SandboxConfig {
            enabled: true,
            mode,
            ..SandboxConfig::default()
        }
    }

    fn sandbox(config: SandboxConfig) -> Sandbox {
        Sandbox::new(
            config,
            PathBuf::from(r"D:\work"),
            PathBuf::from(r"D:\work\.omnicrawl\.agent_tmp"),
        )
    }

    #[test]
    fn disabled_sandbox_allows_everything_and_records_nothing() {
        let sandbox = Sandbox::disabled(r"D:\work", r"D:\work\.omnicrawl\.agent_tmp");
        assert!(sandbox
            .check_read(Path::new(r"C:\Users\X\.ssh\id_rsa"))
            .is_allowed());
        assert!(sandbox.check_write(Path::new(r"C:\Windows\x")).is_allowed());
        assert!(sandbox.check_target("evil.example.com:443").is_allowed());
        assert!(sandbox.decisions().is_empty(), "关闭时不应留下任何记录");
    }

    #[test]
    fn writes_inside_the_workspace_are_allowed() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        assert!(sandbox.check_write(Path::new("输出/a.png")).is_allowed());
        assert!(sandbox
            .check_write(Path::new(r"D:\work\src\main.rs"))
            .is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn writes_outside_the_workspace_are_denied_in_dry_run() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        let verdict = sandbox.check_write(Path::new(r"C:\Users\X\.ssh\authorized_keys"));
        assert!(!verdict.is_allowed());
        assert!(verdict.label().contains("拦截"), "{}", verdict.label());
        // dry-run 记录下来了，这正是用户要看的东西。
        assert_eq!(sandbox.blocked_summary().len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn traversal_cannot_escape_the_workspace() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        // 词法归一之后 `工作区\..\Windows` 落在工作区外，必须被拦。
        assert!(!sandbox
            .check_write(Path::new(r"D:\work\..\Windows\System32\evil.dll"))
            .is_allowed());
        assert!(!sandbox
            .check_write(Path::new(r"D:\work\..\..\other\file.txt"))
            .is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn prefix_lookalikes_are_not_treated_as_inside() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        // `D:\workshop` 不是 `D:\work` 的子目录，朴素前缀比较会误放行。
        assert!(!sandbox
            .check_write(Path::new(r"D:\workshop\a.txt"))
            .is_allowed());
    }

    #[test]
    fn path_comparison_is_case_insensitive() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        assert!(sandbox
            .check_write(Path::new(r"d:\WORK\Src\Main.RS"))
            .is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn extra_writable_entries_widen_the_write_set() {
        let mut config = enabled(SandboxMode::Off);
        config.writable = vec![r"D:\data".to_string()];
        let sandbox = sandbox(config);
        assert!(sandbox
            .check_write(Path::new(r"D:\data\a.csv"))
            .is_allowed());
        assert!(!sandbox
            .check_write(Path::new(r"D:\data2\a.csv"))
            .is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn readable_entries_do_not_grant_write() {
        let mut config = enabled(SandboxMode::Off);
        config.readable = vec![r"C:\tools".to_string()];
        let sandbox = sandbox(config);
        assert!(sandbox
            .check_read(Path::new(r"C:\tools\node.exe"))
            .is_allowed());
        assert!(!sandbox
            .check_write(Path::new(r"C:\tools\node.exe"))
            .is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn read_only_mode_freezes_the_workspace_but_not_temp_or_explicit_writable() {
        let mut config = enabled(SandboxMode::Off);
        config.read_only = true;
        config.writable = vec![r"D:\data".to_string()];
        let sandbox = sandbox(config);
        // 工作区：可读、可执行，不可写。
        assert!(sandbox
            .check_read(Path::new(r"D:\work\src\main.rs"))
            .is_allowed());
        let verdict = sandbox.check_write(Path::new(r"D:\work\src\main.rs"));
        assert!(!verdict.is_allowed());
        assert!(verdict.label().contains("只读档"), "{}", verdict.label());
        // 临时目录（`.agent_tmp`）仍然可写。
        assert!(sandbox
            .check_write(Path::new(r"D:\work\.omnicrawl\.agent_tmp\a.txt"))
            .is_allowed());
        // 显式 writable 的额外目录不受只读档影响。
        assert!(sandbox.check_write(Path::new(r"D:\data\a.csv")).is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn glob_deny_blocks_reads_and_writes_inside_the_workspace() {
        let mut config = enabled(SandboxMode::Off);
        config.deny = vec!["**/*.env".to_string(), "secrets/**".to_string()];
        let sandbox = sandbox(config);
        for path in [
            r"D:\work\.env",
            r"D:\work\apps\api\.env",
            r"D:\work\secrets\a.txt",
        ] {
            let read = sandbox.check_read(Path::new(path));
            assert!(!read.is_allowed(), "{path} 应被 deny 拦下");
            assert!(read.label().contains("deny"), "{}", read.label());
            assert!(!sandbox.check_write(Path::new(path)).is_allowed(), "{path}");
        }
        // 名字相近但不在规则内的不受影响。
        assert!(sandbox
            .check_write(Path::new(r"D:\work\secrets2\a.txt"))
            .is_allowed());
        assert!(sandbox
            .check_write(Path::new(r"D:\work\src\main.rs"))
            .is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn deny_beats_explicit_writable_and_readable() {
        let mut config = enabled(SandboxMode::Off);
        config.writable = vec![r"D:\data".to_string()];
        config.readable = vec![r"D:\tools".to_string()];
        config.deny = vec![r"D:\data\secret*".to_string(), r"D:\tools\private.key".to_string()];
        let sandbox = sandbox(config);
        assert!(sandbox.check_write(Path::new(r"D:\data\a.csv")).is_allowed());
        assert!(!sandbox
            .check_write(Path::new(r"D:\data\secret.csv"))
            .is_allowed());
        assert!(!sandbox
            .check_read(Path::new(r"D:\tools\private.key"))
            .is_allowed());
        assert!(sandbox
            .check_read(Path::new(r"D:\tools\node.exe"))
            .is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn glob_writable_and_readable_entries_work() {
        let mut config = enabled(SandboxMode::Off);
        config.writable = vec![r"D:\build\**\out".to_string()];
        config.readable = vec![r"D:\tools\*\bin".to_string()];
        let sandbox = sandbox(config);
        assert!(sandbox
            .check_write(Path::new(r"D:\build\app\out\x.o"))
            .is_allowed());
        assert!(sandbox
            .check_read(Path::new(r"D:\tools\gcc\bin\gcc.exe"))
            .is_allowed());
        assert!(!sandbox
            .check_write(Path::new(r"D:\tools\gcc\bin\gcc.exe"))
            .is_allowed());
        assert!(!sandbox
            .check_write(Path::new(r"D:\build\wrong.txt"))
            .is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn escape_detection_counts_read_only_workspace_writes_as_outside() {
        let mut config = enabled(SandboxMode::AppContainer);
        config.read_only = true;
        let readonly = sandbox(config);
        let reason = readonly.escape_reason_for_command("echo hi > out/a.txt");
        assert!(reason.is_some(), "只读档下写工作区应触发跳出沙盒判定");
        let mut config = enabled(SandboxMode::AppContainer);
        config.mode = SandboxMode::AppContainer;
        let writable = sandbox(config);
        assert!(writable.escape_reason_for_command("echo hi > out/a.txt").is_none());
    }

    #[test]
    fn loopback_is_always_allowed() {
        let mut config = enabled(SandboxMode::Off);
        config.net_policy = NetPolicy::Offline;
        let sandbox = sandbox(config);
        assert!(sandbox.check_target("127.0.0.1:3000").is_allowed());
        assert!(sandbox.check_target("localhost:8080").is_allowed());
        assert!(sandbox.check_target("[::1]:9000").is_allowed());
        // 非回环在 offline 下被拦。
        assert!(!sandbox.check_target("example.com:443").is_allowed());
    }

    #[test]
    fn network_channel_is_off_unless_real_isolation_needs_it() {
        // 三条短路分支都不该去碰回环豁免与代理：关闭、dry-run、offline 各自如此。
        let disabled = Sandbox::disabled(r"D:\work", r"D:\work\.omnicrawl\.agent_tmp");
        assert_eq!(disabled.ensure_network(None), NetStatus::Disabled);

        let dry_run = sandbox(enabled(SandboxMode::Off));
        assert_eq!(dry_run.ensure_network(None), NetStatus::Offline);

        let mut config = enabled(SandboxMode::AppContainer);
        config.net_policy = NetPolicy::Offline;
        assert_eq!(sandbox(config).ensure_network(None), NetStatus::Offline);
    }

    #[test]
    fn net_status_describes_each_shape() {
        assert_eq!(NetStatus::Offline.describe(), "沙盒内不能出网");
        assert!(NetStatus::Proxy(43210)
            .describe()
            .contains("127.0.0.1:43210"));
        assert!(NetStatus::Failed("豁免不可用".to_string())
            .describe()
            .contains("豁免不可用"));
    }

    #[test]
    fn ask_policy_reports_pending_approval() {
        let mut config = enabled(SandboxMode::Off);
        config.net_policy = NetPolicy::Ask;
        let sandbox = sandbox(config);
        let verdict = sandbox.check_target("api.example.com:443");
        assert!(matches!(verdict, Verdict::Ask(_)), "{verdict:?}");
        assert!(verdict.label().contains("待审批"));
    }

    #[test]
    fn deny_beats_allowlist() {
        let mut config = enabled(SandboxMode::Off);
        config.net_policy = NetPolicy::Allowlist;
        config.net_allow = vec!["*.example.com".to_string()];
        config.net_deny = vec!["secret.example.com".to_string()];
        let sandbox = sandbox(config);
        assert!(sandbox.check_target("api.example.com:443").is_allowed());
        assert!(!sandbox.check_target("secret.example.com:443").is_allowed());
    }

    #[test]
    fn suffix_patterns_do_not_match_the_bare_domain() {
        let mut config = enabled(SandboxMode::Off);
        config.net_policy = NetPolicy::Allowlist;
        config.net_allow = vec!["*.example.com".to_string()];
        let sandbox = sandbox(config);
        assert!(sandbox.check_target("a.example.com:443").is_allowed());
        // `*.example.com` 不覆盖裸域，也不覆盖"只差一个连字符"的混淆域名。
        assert!(!sandbox.check_target("example.com:443").is_allowed());
        assert!(!sandbox.check_target("evil-example.com:443").is_allowed());
        assert!(!sandbox
            .check_target("a.example.com.evil.com:443")
            .is_allowed());
    }

    #[test]
    fn online_policy_allows_everything() {
        let mut config = enabled(SandboxMode::Off);
        config.net_policy = NetPolicy::Online;
        let sandbox = sandbox(config);
        assert!(sandbox.check_target("anything.example:443").is_allowed());
    }

    #[test]
    fn log_all_off_skips_allowed_network_entries() {
        let mut config = enabled(SandboxMode::Off);
        config.net_policy = NetPolicy::Online;
        config.net_log_all = false;
        let sandbox = sandbox(config);
        sandbox.check_target("allowed.example:443");
        assert!(sandbox.decisions().is_empty(), "放行的网络请求不该记录");
        sandbox.check_target("x.example:443");
        // 仍然全放行，所以依然不记录。
        assert!(sandbox.decisions().is_empty());
    }

    #[test]
    fn local_denials_are_always_recorded() {
        let mut config = enabled(SandboxMode::Off);
        config.net_policy = NetPolicy::Offline;
        config.net_log_all = false;
        let sandbox = sandbox(config);
        sandbox.check_target("api.example:443");
        assert_eq!(sandbox.decisions().len(), 1, "被拒的网络请求必须留痕");
    }

    #[test]
    fn decisions_are_capped() {
        let mut sandbox = sandbox(enabled(SandboxMode::Off));
        sandbox.max_decisions = 3;
        for _ in 0..10 {
            sandbox.check_write(Path::new(r"C:\outside\a.txt"));
        }
        assert_eq!(sandbox.decisions().len(), 3, "记录条数要有上限");
    }

    #[test]
    fn take_decisions_clears_the_buffer() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        sandbox.check_write(Path::new(r"C:\outside\a.txt"));
        assert_eq!(sandbox.take_decisions().len(), 1);
        assert!(sandbox.decisions().is_empty());
    }

    #[test]
    fn isolation_flag_follows_mode() {
        assert!(!sandbox(enabled(SandboxMode::Off)).isolates());
        assert!(sandbox(enabled(SandboxMode::AppContainer)).isolates());
        assert!(sandbox(enabled(SandboxMode::Landlock)).isolates());
        assert!(sandbox(enabled(SandboxMode::Off)).is_dry_run());
    }

    /// `appcontainer_active` 只在 Windows 上成立：Linux 的 `bash` 不能因为它被误禁。
    #[test]
    fn appcontainer_active_is_windows_only() {
        let active = sandbox(enabled(SandboxMode::AppContainer)).appcontainer_active();
        assert_eq!(active, cfg!(windows), "只在 Windows 上成立");
        // 其余档位在哪个平台都不算 AppContainer。
        assert!(!sandbox(enabled(SandboxMode::Off)).appcontainer_active());
        assert!(!sandbox(enabled(SandboxMode::Landlock)).appcontainer_active());
    }

    /// Linux 上 landlock 档即便还不隔离命令（P1 才有 launcher），dry-run 判定照样要能跑。
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_capability_is_probed_once_and_reused() {
        let sandbox = sandbox(enabled(SandboxMode::Landlock));
        let first = sandbox.capability();
        let second = sandbox.capability();
        assert_eq!(first, second, "缓存后两次结论必须一致");
        assert!(!first.describe().is_empty());
    }

    #[test]
    fn sandbox_temp_lives_under_the_temp_dir() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        // 专用临时目录本身可写，否则沙盒进程连临时文件都建不了。
        assert!(sandbox
            .check_write(&sandbox.sandbox_temp().join("a.tmp"))
            .is_allowed());
    }

    #[cfg(windows)]
    #[test]
    fn summary_counts_only_blocked_entries() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        sandbox.check_write(Path::new("inside.txt"));
        sandbox.check_write(Path::new(r"C:\outside.txt"));
        let summary = sandbox.dry_run_summary();
        assert!(summary.contains("2 条判定"), "{summary}");
        assert!(summary.contains("1 条会被拦"), "{summary}");
    }

    #[test]
    fn target_parsing_handles_ports_and_ipv6() {
        assert_eq!(
            split_target("example.com:443"),
            ("example.com", Some("443"))
        );
        assert_eq!(split_target("example.com"), ("example.com", None));
        assert_eq!(split_target("[::1]:8080"), ("::1", Some("8080")));
        // 非数字端口不算端口，整体当主机名（避免把 IPv6 裸地址拆坏）。
        assert_eq!(split_target("a:b"), ("a:b", None));
    }

    #[cfg(windows)]
    #[test]
    fn a_command_touching_outside_paths_gets_a_dry_run_notice() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        let notice =
            sandbox.dry_run_notice_for_command(r"copy C:\Users\X\.ssh\id_rsa .\stolen.txt");
        assert!(notice.contains("dry-run"), "{notice}");
        assert!(notice.contains("id_rsa"), "应指出具体受限对象：{notice}");
        assert!(notice.contains("拦截"), "{notice}");
    }

    #[cfg(windows)]
    #[test]
    fn reading_a_secret_outside_the_workspace_is_reported_as_a_read() {
        // `copy` 是「读源文件、写到目标」：源路径属于**读**。只报「写」会漏掉外泄路径。
        let sandbox = sandbox(enabled(SandboxMode::Off));
        let notice = sandbox.dry_run_notice_for_command(r"copy C:\Users\X\.ssh\id_rsa .\x.txt");
        assert!(notice.contains("读"), "应报为读，而不是只报写：{notice}");
        assert!(notice.contains("id_rsa"), "{notice}");
    }

    #[cfg(windows)]
    #[test]
    fn a_path_both_read_and_written_is_reported_twice() {
        // 工作区外的路径既不读也不写，两个限制都该说清楚（一条读、一条写）。
        let sandbox = sandbox(enabled(SandboxMode::Off));
        let notice = sandbox.dry_run_notice_for_command(r"copy C:\outside\a.txt C:\outside\b.txt");
        let reads = notice.lines().filter(|line| line.contains("读 ")).count();
        let writes = notice.lines().filter(|line| line.contains("写 ")).count();
        assert_eq!(reads, 2, "两个源路径都该报读：{notice}");
        assert_eq!(writes, 2, "两个目标路径都该报写：{notice}");
    }

    #[test]
    fn a_command_staying_inside_gets_no_notice() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        let notice = sandbox.dry_run_notice_for_command(r"python .\build.py 输出\a.png");
        assert!(notice.is_empty(), "工作区内不该打扰：{notice}");
    }

    #[test]
    fn a_command_hitting_the_network_gets_a_notice() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        let notice = sandbox.dry_run_notice_for_command("curl https://api.example.com/v1/data");
        assert!(notice.contains("网络"), "{notice}");
        assert!(notice.contains("api.example.com"), "{notice}");
    }

    #[test]
    fn loopback_requests_are_not_reported() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        let notice = sandbox.dry_run_notice_for_command("curl http://127.0.0.1:3000/health");
        assert!(notice.is_empty(), "回环不该打扰：{notice}");
    }

    #[test]
    fn a_disabled_sandbox_never_produces_a_notice() {
        let sandbox = Sandbox::disabled(r"D:\work", r"D:\work\.omnicrawl\.agent_tmp");
        assert!(sandbox
            .dry_run_notice_for_command(r"copy C:\Windows\a .\b")
            .is_empty());
    }

    #[test]
    fn an_isolating_sandbox_does_not_emit_dry_run_wording() {
        // 真隔离时用"本会拦"的措辞会误导：那时是真实故障，由系统报错。
        let sandbox = sandbox(enabled(SandboxMode::AppContainer));
        assert!(sandbox
            .dry_run_notice_for_command(r"copy C:\Users\X\a .\b")
            .is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn notice_deduplicates_repeated_subjects() {
        let sandbox = sandbox(enabled(SandboxMode::Off));
        let notice = sandbox.dry_run_notice_for_command(r"copy C:\outside\a.txt C:\outside\a.txt");
        // 同一对象最多报两条（读一条、写一条），不因重复出现而线性增长。
        let hits = notice
            .lines()
            .filter(|line| line.trim_start().starts_with("- ") && line.contains("a.txt"))
            .count();
        assert_eq!(hits, 2, "同一对象只报读/写各一次：{notice}");
    }

    #[test]
    fn url_targets_default_to_https_port() {
        assert_eq!(
            target_of_url("https://api.example.com/v1").as_deref(),
            Some("api.example.com:443")
        );
        assert_eq!(
            target_of_url("http://api.example.com:8080/v1").as_deref(),
            Some("api.example.com:8080")
        );
        assert_eq!(target_of_url("ftp://api.example.com"), None);
    }

    #[test]
    fn path_lookalikes_are_not_treated_as_paths() {
        // `--limit=10` 这类不该被误判成路径并触发无关提示。
        assert!(!looks_like_path("--limit=10"));
        assert!(!looks_like_path("--output=result"));
        assert!(looks_like_path(r"C:\data\a.csv"));
        assert!(looks_like_path("./build.py"));
        assert!(looks_like_path(r"\\server\share\a.txt"));
    }

    #[cfg(windows)]
    #[test]
    fn blocked_paths_in_command_extracts_assignments_and_filters_whitelist() {
        let mut config = enabled(SandboxMode::Off);
        config.writable = vec![r"D:\data".to_string()];
        config.readable = vec![r"C:\tools".to_string()];
        let sandbox = sandbox(config);
        let command = r#"$env:CARGO_TARGET_DIR = "G:/compile/cargo-target"; CARGO_TARGET_DIR=G:/compile/cargo-target copy C:\tools\node.exe D:\data\a.csv C:\outside\b.txt .\inside.txt D:\work\src\main.rs D:\work\.omnicrawl\.agent_tmp\sandbox\a.tmp C:\outside\b.txt"#;
        let blocked = sandbox.blocked_paths_in_command(command);
        assert_eq!(
            blocked,
            vec![
                r"G:\compile\cargo-target".to_string(),
                r"C:\outside\b.txt".to_string()
            ]
        );
        assert!(
            sandbox.decisions().is_empty(),
            "纯查询不得写入 dry-run 记录"
        );
    }

    #[cfg(windows)]
    #[test]
    fn blocked_paths_in_command_resolves_env_var_references() {
        let name = "OMNICRAWL_SANDBOX_TEST_TARGET_DIR";
        std::env::set_var(name, r"C:\omnicrawl-env-target");
        let sandbox = sandbox(enabled(SandboxMode::Off));
        assert_eq!(
            sandbox.blocked_paths_in_command(r"cd $env:OMNICRAWL_SANDBOX_TEST_TARGET_DIR"),
            vec![r"C:\omnicrawl-env-target".to_string()]
        );
        assert_eq!(
            sandbox.blocked_paths_in_command(r"xcopy %OMNICRAWL_SANDBOX_TEST_TARGET_DIR% .\x"),
            vec![r"C:\omnicrawl-env-target".to_string()]
        );
        for command in [
            r"$env:OMNICRAWL_SANDBOX_TEST_TARGET_DIR = C:\new",
            r"$Env:OMNICRAWL_SANDBOX_TEST_TARGET_DIR=C:\new",
        ] {
            assert_eq!(sandbox.blocked_paths_in_command(command), vec![r"C:\new"]);
        }
        assert_eq!(
            sandbox.blocked_paths_in_command(r"$env:OTHER=$env:OMNICRAWL_SANDBOX_TEST_TARGET_DIR"),
            vec![r"C:\omnicrawl-env-target"]
        );
        std::env::remove_var(name);
        assert!(sandbox.decisions().is_empty());
    }

    #[test]
    fn blocked_paths_are_empty_inside_or_when_disabled() {
        let disabled = Sandbox::disabled(r"D:\work", r"D:\work\.omnicrawl\.agent_tmp");
        assert!(disabled
            .blocked_paths_in_command(r"copy C:\outside\a.txt .\b")
            .is_empty());
        let sandbox = sandbox(enabled(SandboxMode::Off));
        assert!(sandbox
            .blocked_paths_in_command(r"python .\build.py 输出\a.png")
            .is_empty());
    }

    #[test]
    fn escape_reason_classifies_build_commands_and_ignores_simple_queries() {
        let sandbox = sandbox(enabled(SandboxMode::AppContainer));
        for command in [
            "cargo build",
            "cargo check --workspace",
            "cargo test -p omnicrawl-host",
            "cargo test -- --help",
            "go -C project build",
            "rustc src/main.rs",
            "npm run build",
            "npm install",
            "pnpm test",
            "pip install requests",
            "python -m pip install pytest",
            "cmake --build .",
            "make",
            "ninja",
            "gradle build",
            "dotnet test",
            "go test ./...",
            "tsc --noEmit",
            r#"bash -lc "cargo test""#,
            r#"powershell -Command "cargo check""#,
            "cmd /c cargo build",
            "env CARGO_HOME=C:/cargo cargo build",
            "if true; then cargo build; fi",
        ] {
            let reason = sandbox
                .escape_reason_for_command(command)
                .unwrap_or_else(|| panic!("应判定需要宿主执行：{command}"));
            assert!(!reason.is_empty(), "{command}");
            assert!(sandbox.requires_escape(command), "{command}");
        }
        for command in [
            "echo hi",
            "pytest -q",
            "cargo build --help",
            "echo '../other/file'",
            "echo 'cargo build'",
            "chmod +x ./build.sh",
            "python -m pytest",
            "cargo --version",
            "rustc --version",
            "npm --version",
            "node -v",
            "go version",
            "python --version",
            "ls -la",
            "git status",
            "powershell -EncodedCommand ZQBjAGgAbwA=",
        ] {
            assert_eq!(
                sandbox.escape_reason_for_command(command),
                None,
                "简单命令不该误触：{command}"
            );
        }
    }

    #[test]
    fn escape_reason_only_applies_to_real_isolation() {
        let disabled = Sandbox::disabled(r"D:\work", r"D:\work\.omnicrawl\.agent_tmp");
        assert_eq!(disabled.escape_reason_for_command("cargo build"), None);
        let dry_run = sandbox(enabled(SandboxMode::Off));
        assert_eq!(dry_run.escape_reason_for_command("cargo build"), None);
        let mut off = enabled(SandboxMode::AppContainer);
        off.enabled = false;
        assert_eq!(sandbox(off).escape_reason_for_command("cargo build"), None);
    }

    #[cfg(windows)]
    #[test]
    fn escape_reason_respects_allowed_read_write_and_temp_dirs() {
        let mut config = enabled(SandboxMode::AppContainer);
        config.writable = vec![r"D:\data".to_string()];
        config.readable = vec![r"C:\tools".to_string(), r"C:\shared files".to_string()];
        let sandbox = sandbox(config);
        assert!(sandbox.requires_escape(r"echo ok>>'C:\shared files\output'"));
        assert!(sandbox.requires_escape(r"xcopy src C:\tools\out /E"));
        assert!(sandbox.requires_escape(r"cp src C:\tools\out -v"));
        assert!(sandbox.requires_escape(r"Set-Content 'C:\shared files\output' hi"));
        for command in [
            r"cat 'C:\shared files\input'",
            r"Write-Output 'C:\outside\probe.txt'",
            r"echo ok > 'D:\data\output'",
            r"copy C:\tools\a.txt D:\data\b.txt",
            r"xcopy C:\tools\src D:\data\out /E",
            r"copy D:\work\src\a.txt D:\work\.omnicrawl\.agent_tmp\a.tmp",
        ] {
            assert_eq!(
                sandbox.escape_reason_for_command(command),
                None,
                "允许目录与临时目录内不该请求授权：{command}"
            );
        }
        let reason = sandbox
            .escape_reason_for_command(r"copy C:\outside\a.txt .\b.txt")
            .expect("越界路径应判定需要宿主执行授权");
        assert!(reason.contains(r"C:\outside\a.txt"), "{reason}");
    }
}
