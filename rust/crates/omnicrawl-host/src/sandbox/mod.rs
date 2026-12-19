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

use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use omnicrawl_config::features::sandbox::{NetPolicy, SandboxConfig, SandboxMode};

pub mod elevation;
pub mod escape;
pub mod gate;
pub mod net_approval;
pub mod proxy;
pub mod runtime;

#[cfg(windows)]
pub mod windows;

#[cfg(windows)]
pub use windows::{Isolation, SandboxChild, Spawned, Streamed, Terminator};

#[cfg(target_os = "linux")]
pub mod linux;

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

impl Sandbox {
    /// 关闭状态：不判定、不记录。
    pub fn disabled(root: impl Into<PathBuf>, temp_dir: impl Into<PathBuf>) -> Self {
        Self {
            config: SandboxConfig::default(),
            root: root.into(),
            temp_dir: temp_dir.into(),
            decisions: Mutex::new(Vec::new()),
            max_decisions: MAX_DECISIONS,
            #[cfg(windows)]
            isolation: IsolationCache::default(),
            #[cfg(target_os = "linux")]
            capability: LinuxCapabilityCache::default(),
            net: Mutex::new(NetState::default()),
            approvals: std::sync::Arc::new(net_approval::ApprovalStation::new()),
            escape: std::sync::Arc::new(escape::EscapeStation::new()),
            #[cfg(target_os = "linux")]
            limits: std::sync::Mutex::new(None),
        }
    }

    /// 按配置构造。`root` 是工作区根（不是进程当前目录）。
    pub fn new(
        config: SandboxConfig,
        root: impl Into<PathBuf>,
        temp_dir: impl Into<PathBuf>,
    ) -> Self {
        let root = root.into();
        let workspace = path_text(&root);
        Self {
            config,
            root,
            temp_dir: temp_dir.into(),
            decisions: Mutex::new(Vec::new()),
            max_decisions: MAX_DECISIONS,
            #[cfg(windows)]
            isolation: IsolationCache::default(),
            #[cfg(target_os = "linux")]
            capability: LinuxCapabilityCache::default(),
            net: Mutex::new(NetState::default()),
            approvals: std::sync::Arc::new(net_approval::ApprovalStation::new()),
            escape: std::sync::Arc::new(escape::EscapeStation::with_workspace(workspace)),
            #[cfg(target_os = "linux")]
            limits: std::sync::Mutex::new(None),
        }
    }

    pub fn config(&self) -> &SandboxConfig {
        &self.config
    }

    /// 网络审批站。界面启动时用它打开交互，并在每帧取待决请求。
    pub fn approvals(&self) -> std::sync::Arc<net_approval::ApprovalStation> {
        std::sync::Arc::clone(&self.approvals)
    }

    /// 跳出沙盒授权站。界面启动时用它打开交互，并在每帧取待决请求。
    pub fn escape(&self) -> std::sync::Arc<escape::EscapeStation> {
        std::sync::Arc::clone(&self.escape)
    }

    /// 记录最近一次折算出的资源限额摘要。
    #[cfg(target_os = "linux")]
    pub fn record_limits(&self, summary: String) {
        if let Ok(mut slot) = self.limits.lock() {
            *slot = Some(summary);
        }
    }

    /// 最近一次的资源限额摘要；还没跑过命令时为 `None`（不为此专门建 cgroup）。
    #[cfg(target_os = "linux")]
    pub fn limits_summary(&self) -> Option<String> {
        self.limits.lock().ok().and_then(|guard| guard.clone())
    }

    /// 是否开着（dry-run 或真隔离都算开）。
    pub fn is_on(&self) -> bool {
        self.config.enabled
    }

    /// 是否真隔离。
    pub fn isolates(&self) -> bool {
        self.config.isolates()
    }

    /// 是否**在 Windows 上**真隔离（`mode = appcontainer` 且平台相符）。
    ///
    /// 用于 AppContainer 特有的取舍：`bash` 在容器里必然失败、`powershell` 是唯一解释器。
    /// 这些结论在 Linux 上一条都不成立，因此不能直接用 [`Sandbox::isolates`]。
    pub fn appcontainer_active(&self) -> bool {
        cfg!(windows) && self.config.enabled && self.config.mode == SandboxMode::AppContainer
    }

    /// 取（或首次准备）真隔离环境。只在 `mode = appcontainer` 时有意义。
    #[cfg(windows)]
    pub fn isolation(&self) -> Result<std::sync::Arc<windows::Isolation>, String> {
        self.isolation.get(self)
    }

    /// Linux 侧的能力探测（首次问内核，之后复用）。
    ///
    /// 与 `isolation()` 的差别在于它是**纯探测、无副作用**：不会改本进程权限，
    /// 也不会建任何内核对象，因此可以在 dry-run 下安全调用并展示给用户。
    #[cfg(target_os = "linux")]
    pub fn capability(&self) -> linux::Capability {
        self.capability.get()
    }

    /// 退出清理：销毁本会话真正建过的容器 profile。
    ///
    /// 只在**本次会话准备过**隔离环境时才动手。没进过隔离却去删同名的既存 profile，
    /// 会误伤另一个正在用的实例（容器名按「用户 + 工作区」派生，同工作区的两个实例同名）。
    ///
    /// 返回被销毁的容器名，供日志如实报告。删除前先撤掉网络通道：回环豁免与代理
    /// 都持有这个容器的 SID，留着它们指向一个已删除的 profile 没有意义。
    #[cfg(windows)]
    pub fn discard_container(&self) -> Option<String> {
        let isolation = self.isolation.take()?;
        let name = isolation.container_name().to_string();
        drop(isolation);
        let removed = windows::Isolation::destroy_container_named(&name);
        removed.then_some(name)
    }

    /// 非 Windows 平台没有容器可清理。
    #[cfg(not(windows))]
    pub fn discard_container(&self) -> Option<String> {
        None
    }

    /// 是否 dry-run。
    pub fn is_dry_run(&self) -> bool {
        self.config.is_dry_run()
    }

    /// 拉起网络通道（宿主回环代理 + 回环豁免），并按需接到隔离环境上。
    ///
    /// 三条纪律来自设计文档 §7.6，都有实测依据：
    ///
    /// 1. **豁免加不上就断网**：`offline` 策略或豁免失败时不注入代理变量，
    ///    容器既无网络能力也无代理通路——失败方向必须是关闭。
    /// 2. **代理不通不是故障，是边界**：容器没有 `internetClient`，裸 `socket()`
    ///    直接失败（内核层拒绝），不会悄悄绕过代理。
    /// 3. **只有需要出网才拉起**：`offline` 下连代理都不起，省掉豁免这步最脆的操作。
    ///
    /// 边界要如实说清（设计文档 §20）：这是**应用层代理级**。直连 WinINET 用户代理设置
    /// 的 .NET 客户端（如 PowerShell 的 `Invoke-WebRequest`）能绕开本判定，因此
    /// 「沙盒内不能联网」严格成立只在 `offline` 策略下。
    ///
    /// 返回本次实际生效的网络形态，供诊断展示。
    pub fn ensure_network(&self, approver: Option<proxy::Approver>) -> NetStatus {
        if !self.config.enabled {
            return NetStatus::Disabled;
        }
        // `offline` 与 dry-run 都不需要代理：前者全拒，后者不真隔离。
        if !self.isolates() || matches!(self.config.net_policy, NetPolicy::Offline) {
            return NetStatus::Offline;
        }

        let mut guard = self
            .net
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(runtime) = guard.running.as_ref() {
            return NetStatus::Proxy(runtime.proxy.port());
        }
        if let Some(reason) = guard.failure.as_ref() {
            return NetStatus::Failed(reason.clone());
        }

        let outcome = self.start_network(approver);
        match outcome {
            Ok(runtime) => {
                let port = runtime.proxy.port();
                guard.running = Some(runtime);
                NetStatus::Proxy(port)
            }
            Err(reason) => {
                guard.failure = Some(reason.clone());
                NetStatus::Failed(reason)
            }
        }
    }

    /// 真正拉起代理与豁免；任何一步失败都返回原因（调用方据此断网）。
    fn start_network(&self, approver: Option<proxy::Approver>) -> Result<NetRuntime, String> {
        #[cfg(windows)]
        let exemption = {
            let isolation = self.isolation()?;
            // 先拿豁免再起代理：豁免失败就没必要开代理，直接断网。
            isolation.exempt_loopback()?
        };

        // 代理自己持有 `Arc<Sandbox>`，判定时回问本实例，因此策略改动无需重启代理。
        // 这里用一个不含网络通道的视图，避免代理线程再进 `ensure_network` 形成递归锁。
        let sandbox = std::sync::Arc::new(self.without_network());
        // 没有显式给出审批通道时接上本沙盒的审批站：它有超时、有界面接管开关，
        // 且**没有界面时立即拒绝**——`ask` 因此不会因为"没人接"而拖住命令一整个超时，
        // 也不会变成静默放行（失败方向仍是关闭）。
        let approver = Some(approver.unwrap_or_else(|| {
            self.approvals.approver(std::time::Duration::from_secs(
                self.config.net_approval_timeout_seconds.max(1),
            ))
        }));
        let proxy = proxy::Proxy::start(sandbox, approver)?;
        #[cfg(windows)]
        let url = proxy.proxy_url();

        // 把代理地址接到隔离环境上：下一次 `spawn` 就会注入 `HTTP_PROXY`。
        // 用共享引用改而不是 `Arc::get_mut`——隔离环境是 `Arc` 且可能已被工具调用共享，
        // 内部用互斥量保存代理地址，正是为了绕开这个限制。
        #[cfg(windows)]
        {
            let isolation = self.isolation()?;
            isolation.set_proxy(Some(url));
        }

        Ok(NetRuntime {
            proxy,
            #[cfg(windows)]
            _exemption: exemption,
        })
    }

    /// 复制一份策略，但不共享网络通道：给代理线程判定用，避免自己锁自己。
    fn without_network(&self) -> Self {
        Self {
            config: self.config.clone(),
            root: self.root.clone(),
            temp_dir: self.temp_dir.clone(),
            decisions: Mutex::new(Vec::new()),
            max_decisions: self.max_decisions,
            #[cfg(windows)]
            isolation: IsolationCache::default(),
            #[cfg(target_os = "linux")]
            capability: LinuxCapabilityCache::default(),
            net: Mutex::new(NetState::default()),
            // 代理线程问的必须是界面接管的那一个，因此这里克隆同一个站。
            approvals: std::sync::Arc::clone(&self.approvals),
            escape: std::sync::Arc::clone(&self.escape),
            #[cfg(target_os = "linux")]
            limits: std::sync::Mutex::new(None),
        }
    }

    /// 本次会话的网络诊断（拒绝记录与已批准目标），供诊断输出使用。
    pub fn network_diagnostics(&self) -> (Vec<String>, Vec<(String, String)>) {
        let guard = self
            .net
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.running.as_ref() {
            Some(runtime) => (runtime.proxy.approved_targets(), runtime.proxy.refusals()),
            None => (Vec::new(), Vec::new()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 工作区内的专用临时目录（沙盒进程的 `TEMP` 指这里）。
    pub fn sandbox_temp(&self) -> PathBuf {
        self.temp_dir.join("sandbox")
    }

    // ── 判定 ─────────────────────────────────────────────────

    /// 判定一个路径能不能读。
    pub fn check_read(&self, path: &Path) -> Verdict {
        let verdict = if !self.is_on()
            || self.is_inside_allowed(
                path,
                self.config
                    .writable
                    .iter()
                    .chain(self.config.readable.iter()),
            ) {
            Verdict::Allow
        } else {
            Verdict::Deny(format!(
                "{} 不在沙盒可读范围（工作区与 `[sandbox.fs]` 之外）",
                path.display()
            ))
        };
        self.record(Kind::Read, path_text(path), &verdict);
        verdict
    }

    /// 判定一个路径能不能写。
    ///
    /// 注意 P0 里这是**软**判定：真正拦住写入的是 P1/P2 的 ACL。这里只负责"本会拦"。
    pub fn check_write(&self, path: &Path) -> Verdict {
        let verdict = if !self.is_on() || self.is_inside_allowed(path, self.config.writable.iter())
        {
            Verdict::Allow
        } else {
            Verdict::Deny(format!(
                "{} 不在沙盒可写范围（工作区与 `[sandbox.fs] writable` 之外）",
                path.display()
            ))
        };
        self.record(Kind::Write, path_text(path), &verdict);
        verdict
    }

    /// 判定一个网络目标（`host:port`）。
    pub fn check_target(&self, target: &str) -> Verdict {
        let verdict = self.target_verdict(target);
        self.record(Kind::Net, target.to_string(), &verdict);
        verdict
    }

    fn target_verdict(&self, target: &str) -> Verdict {
        if !self.is_on() {
            return Verdict::Allow;
        }
        let (host, _port) = split_target(target);
        // 回环永远放行：本地 dev server、沙盒代理本身都在回环上。
        if is_loopback(host) {
            return Verdict::Allow;
        }
        // deny 优先于任何放行规则。
        if matches_any(host, &self.config.net_deny) {
            return Verdict::Deny(format!("命中 `[sandbox.net] deny`：{host}"));
        }
        match self.config.net_policy {
            NetPolicy::Offline => Verdict::Deny("网络策略 offline".to_string()),
            NetPolicy::Online => Verdict::Allow,
            NetPolicy::Allowlist => {
                if matches_any(host, &self.config.net_allow) {
                    Verdict::Allow
                } else {
                    Verdict::Deny(format!("不在 `[sandbox.net] allow` 白名单：{host}"))
                }
            }
            NetPolicy::Ask => Verdict::Ask(format!("网络策略 ask：{target}")),
        }
    }

    /// 路径是否落在允许集合内。相对路径按工作区根解析——**不是**进程当前目录。
    fn is_inside_allowed<'a>(&self, path: &Path, extra: impl Iterator<Item = &'a String>) -> bool {
        let resolved = self.resolve(path);
        if is_within(&resolved, &self.root)
            || is_within(&resolved, &self.temp_dir)
            || is_within(&resolved, &self.sandbox_temp())
        {
            return true;
        }
        extra
            .map(|entry| self.resolve(Path::new(entry)))
            .any(|allowed| is_within(&resolved, &allowed))
    }

    /// 相对路径按工作区根展开；`..` 在这里就被折掉，避免 `..\..\etc` 绕过前缀比较。
    fn resolve(&self, path: &Path) -> PathBuf {
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        normalize(&joined)
    }

    // ── dry-run 记录 ─────────────────────────────────────────

    fn record(&self, kind: Kind, subject: String, verdict: &Verdict) {
        // 关闭状态下不记录：保持"开关关了就零影响"。
        if !self.is_on() {
            return;
        }
        if verdict.is_allowed() && !self.config.net_log_all && kind == Kind::Net {
            return;
        }
        let Ok(mut decisions) = self.decisions.lock() else {
            return;
        };
        if decisions.len() >= self.max_decisions {
            return;
        }
        decisions.push(Decision {
            kind,
            subject,
            verdict: verdict.clone(),
        });
    }

    /// 取出并清空 dry-run 记录（`/sandbox` 与日志用）。
    pub fn take_decisions(&self) -> Vec<Decision> {
        self.decisions
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    /// 只看不取。
    pub fn decisions(&self) -> Vec<Decision> {
        self.decisions
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 只保留会被拦/待审批的条目——这是用户真正关心的"本会拦什么"。
    pub fn blocked_summary(&self) -> Vec<Decision> {
        self.decisions()
            .into_iter()
            .filter(|decision| !decision.verdict.is_allowed())
            .collect()
    }

    /// 一句话统计，`/sandbox` 用。
    pub fn dry_run_summary(&self) -> String {
        let decisions = self.decisions();
        if decisions.is_empty() {
            return "dry-run 暂无判定记录。".to_string();
        }
        let blocked = decisions
            .iter()
            .filter(|decision| !decision.verdict.is_allowed())
            .count();
        format!(
            "dry-run 已记录 {} 条判定，其中 {} 条会被拦或待审批。",
            decisions.len(),
            blocked
        )
    }

    // ── 命令级判定（P0 的对外入口）────────────────────────────

    /// 命令里涉及、且不在沙盒允许范围内的路径（去重并保持出现顺序）。
    ///
    /// 纯查询，无副作用：不写入 dry-run 的 `decisions`。
    pub fn blocked_paths_in_command(&self, command: &str) -> Vec<String> {
        if !self.is_on() {
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        for candidate in command_paths(command) {
            let path = Path::new(&candidate);
            if self.is_inside_allowed(
                path,
                self.config
                    .writable
                    .iter()
                    .chain(self.config.readable.iter()),
            ) {
                continue;
            }
            let resolved = path_text(&self.resolve(path));
            if !out.contains(&resolved) {
                out.push(resolved);
            }
        }
        out
    }

    fn outside_paths(&self, tokens: &[String], blocked: &mut Vec<String>) {
        let Some(program) = tokens.first() else {
            return;
        };
        let stem = command_stem(program);
        let output_only = matches!(
            stem.as_str(),
            "echo" | "printf" | "write-output" | "write-host"
        );
        let writes = matches!(
            stem.as_str(),
            "set-content"
                | "add-content"
                | "out-file"
                | "new-item"
                | "remove-item"
                | "clear-content"
                | "rm"
                | "del"
                | "mkdir"
                | "touch"
                | "tee"
                | "chmod"
                | "chown"
                | "mv"
                | "move-item"
        );
        let copy = matches!(stem.as_str(), "cp" | "copy" | "copy-item" | "xcopy");
        let copy_switch = |arg: &str| {
            matches!(stem.as_str(), "copy" | "xcopy")
                && arg.starts_with('/')
                && arg.len() == 2
                && arg.as_bytes()[1].is_ascii_alphabetic()
        };
        let destination = if copy {
            tokens.iter().rposition(|arg| !arg.starts_with('-') && !copy_switch(arg))
        } else {
            None
        };
        let mut redirect = false;
        for (index, token) in tokens.iter().enumerate() {
            if token == ">" {
                redirect = true;
                continue;
            }
            if !redirect && copy_switch(token) {
                continue;
            }
            let write = redirect || (index > 0 && (writes || destination == Some(index)));
            if output_only && index > 0 && !redirect {
                continue;
            }
            redirect = false;
            let value = token
                .split_once('=')
                .map_or(token.as_str(), |(_, value)| value);
            if value.contains("://") || value == "/dev/null" || value.starts_with("/dev/fd/") {
                continue;
            }
            let mut candidates = Vec::new();
            if tokens.get(index + 1).is_some_and(|next| next == "=") {
                continue;
            }
            collect_env_paths(value, &mut candidates);
            if looks_like_path(value) || value == ".." {
                candidates.push(value.to_owned());
            }
            for candidate in candidates {
                let path = Path::new(&candidate);
                let readable = self.config.readable.iter().filter(|_| !write);
                if !self.is_inside_allowed(path, self.config.writable.iter().chain(readable)) {
                    let resolved = path_text(&self.resolve(path));
                    if !blocked.contains(&resolved) {
                        blocked.push(resolved);
                    }
                }
            }
        }
    }

    /// 只预测执行前可识别的访问。未命中时仍由操作系统隔离。
    pub fn escape_reason_for_command(&self, command: &str) -> Option<String> {
        if !self.isolates() || command.trim().is_empty() {
            return None;
        }
        let mut reasons: Vec<String> = Vec::new();
        let mut blocked = Vec::new();
        for segment in split_shell_segments(command) {
            self.outside_paths(&command_tokens(&segment), &mut blocked);
        }
        if !blocked.is_empty() {
            reasons.push(format!(
                "命令涉及沙盒允许范围外的路径：{}",
                blocked.join("、")
            ));
        }
        for reason in external_toolchain_reasons(command) {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        if reasons.is_empty() {
            None
        } else {
            Some(reasons.join("；"))
        }
    }

    /// 是否判定需要宿主执行授权（[`Self::escape_reason_for_command`] 的布尔形式）。
    pub fn requires_escape(&self, command: &str) -> bool {
        self.escape_reason_for_command(command).is_some()
    }

    /// 对一条 shell 命令做 dry-run 判定，返回要附在输出里的提示。
    ///
    /// 沙盒关闭或真隔离模式下都返回空串：关闭时无事可报，真隔离时拦截图件本身就够
    /// （P1 之后错误的措辞会是真实故障，而不是"本会拦"）。
    pub fn dry_run_notice_for_command(&self, command: &str) -> String {
        if !self.is_dry_run() {
            return String::new();
        }
        let mut found: Vec<Decision> = Vec::new();
        for path in command_paths(command) {
            // 命令里的路径既可能被读、也可能被写。两者都判一遍：
            // 只报"写"会漏掉「读走 ~/.ssh」这类外泄路径，而那恰恰最要紧。
            for (kind, verdict) in [
                (Kind::Read, self.check_read(Path::new(&path))),
                (Kind::Write, self.check_write(Path::new(&path))),
            ] {
                if !verdict.is_allowed() {
                    found.push(Decision {
                        kind,
                        subject: path.clone(),
                        verdict,
                    });
                }
            }
        }
        for target in command_targets(command) {
            let verdict = self.check_target(&target);
            if !verdict.is_allowed() {
                found.push(Decision {
                    kind: Kind::Net,
                    subject: target,
                    verdict,
                });
            }
        }
        if found.is_empty() {
            return String::new();
        }
        // 去重：同一条命令里重复出现的路径不必重复提示。
        let mut lines: Vec<String> = Vec::new();
        for decision in found {
            let entry = format!(
                "  - {} {}：{}",
                decision.kind.as_str(),
                decision.subject,
                decision.verdict.label()
            );
            if !lines.contains(&entry) {
                lines.push(entry);
            }
        }
        format!(
            "\n\n[sandbox dry-run] 若开启 appcontainer 隔离，本命令会涉及以下受限对象：\n{}",
            lines.join("\n")
        )
    }
}

/// 从命令文本里识别需要宿主工具链/缓存或系统管理权限的常见命令。
///
/// 只覆盖能够明确判断的情况；未知命令返回空（保持隔离）。解析是启发式的：按 shell
/// 分隔符切成多条命令、处理引号与常见 shell 包装器（`bash -c` / `powershell -Command` /
/// `cmd /c` / `env`），但不会把普通命令的字符串参数误当成新的可执行命令。
fn external_toolchain_reasons(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    classify_external_command(command, 0, &mut out);
    out
}

fn classify_external_command(command: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    for segment in split_shell_segments(command) {
        let tokens = command_tokens(&segment);
        classify_command_tokens(&tokens, depth, out);
    }
}

fn split_shell_segments(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            current.push(c);
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                current.push(c);
            }
            ';' | '|' | '&' | '\n' | '\r' | '(' | ')' | '{' | '}' => {
                if !current.trim().is_empty() {
                    segments.push(current.trim().to_string());
                }
                current.clear();
            }
            _ => current.push(c),
        }
        i += 1;
    }
    if !current.trim().is_empty() {
        segments.push(current.trim().to_string());
    }
    segments
}

fn command_tokens(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for c in segment.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                current.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            c if c.is_whitespace() || c == '>' => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                if c == '>' {
                    tokens.push(c.to_string());
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn is_assignment_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("$env:") || lower.starts_with('$') {
        return token.contains('=');
    }
    if let Some((name, _)) = token.split_once('=') {
        let mut chars = name.chars();
        return matches!(chars.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
            && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    }
    false
}

fn command_stem(token: &str) -> String {
    let trimmed = token.trim_matches(|c| matches!(c, '"' | '\''));
    let file = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com", ".ps1"] {
        if let Some(stripped) = file.strip_suffix(ext) {
            return stripped.to_string();
        }
    }
    file
}

fn is_shell_wrapper(stem: &str) -> bool {
    matches!(
        stem,
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "fish" | "powershell" | "pwsh" | "cmd"
    )
}

fn extract_wrapped_command(stem: &str, args: &[String]) -> Option<String> {
    if stem == "cmd" {
        let mut i = 0;
        while i < args.len() {
            let lower = args[i].to_ascii_lowercase();
            if lower == "/c" || lower == "/k" {
                let inner = args[i + 1..].join(" ");
                return if inner.trim().is_empty() {
                    None
                } else {
                    Some(inner)
                };
            }
            i += 1;
        }
        return None;
    }
    if stem == "powershell" || stem == "pwsh" {
        let mut i = 0;
        while i < args.len() {
            let lower = args[i].to_ascii_lowercase();
            if lower == "-command" || lower == "-c" || lower == "/command" || lower == "/c" {
                let inner = args[i + 1..].join(" ");
                return if inner.trim().is_empty() {
                    None
                } else {
                    Some(inner)
                };
            }
            // 编码命令无法静态判断，不触发宿主执行。
            if lower == "-encodedcommand" || lower == "-e" || lower == "-ec" {
                return None;
            }
            i += 1;
        }
        return None;
    }
    let mut i = 0;
    while i < args.len() {
        let lower = args[i].to_ascii_lowercase();
        let is_command_flag = lower == "-c"
            || lower == "--command"
            || (lower.starts_with('-')
                && !lower.starts_with("--")
                && lower.len() > 1
                && lower[1..].contains('c'));
        if is_command_flag {
            let inner = args[i + 1..].join(" ");
            return if inner.trim().is_empty() {
                None
            } else {
                Some(inner)
            };
        }
        i += 1;
    }
    None
}

fn is_version_or_help_query(stem: &str, args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    let has_nonflag = args
        .iter()
        .any(|arg| !arg.starts_with('-') && !arg.starts_with('/'));
    if has_nonflag {
        return false;
    }
    args.iter().any(|arg| {
        let lower = arg.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "--version"
                | "-version"
                | "-v"
                | "-V"
                | "--help"
                | "-help"
                | "-h"
                | "-?"
                | "/?"
                | "--info"
                | "--list-sdks"
                | "--list-runtimes"
        ) || (stem == "go" && lower == "version")
    })
}

fn first_subcommand(args: &[String], value_flags: &[&str]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg.starts_with('+') {
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            let takes_value = !arg.contains('=')
                && value_flags.iter().any(|flag| arg.eq_ignore_ascii_case(flag));
            i += if takes_value { 2 } else { 1 };
            continue;
        }
        if arg.starts_with('/') {
            i += 1;
            continue;
        }
        return Some(arg.to_ascii_lowercase());
    }
    None
}

fn classify_command_tokens(tokens: &[String], depth: usize, out: &mut Vec<String>) {
    let mut index = 0;
    loop {
        if index >= tokens.len() {
            return;
        }
        let token = &tokens[index];
        let lower = token.to_ascii_lowercase();
        if token.is_empty()
            || token == "&"
            || token == "!"
            || token == "@"
            || is_assignment_token(token)
            || matches!(
                lower.as_str(),
                "if" | "then"
                    | "else"
                    | "elif"
                    | "do"
                    | "while"
                    | "until"
                    | "for"
                    | "foreach"
                    | "try"
                    | "catch"
                    | "finally"
                    | "time"
                    | "nohup"
                    | "command"
                    | "builtin"
                    | "exec"
                    | "export"
                    | "local"
                    | "declare"
                    | "typeset"
            )
        {
            index += 1;
            continue;
        }
        if lower == "env" {
            index += 1;
            while index < tokens.len()
                && (tokens[index].starts_with('-') || is_assignment_token(&tokens[index]))
            {
                index += 1;
            }
            continue;
        }
        break;
    }
    let raw = &tokens[index];
    let stem = command_stem(raw);
    if stem.is_empty() {
        return;
    }
    let args = &tokens[index + 1..];

    if args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| matches!(arg.as_str(), "--help" | "--version" | "-h"))
    {
        return;
    }
    if is_shell_wrapper(&stem) {
        if let Some(inner) = extract_wrapped_command(&stem, args) {
            classify_external_command(&inner, depth + 1, out);
        }
        return;
    }

    let mut push_reason = |reason: String| {
        if !out.contains(&reason) {
            out.push(reason);
        }
    };

    if matches!(
        stem.as_str(),
        "sudo"
            | "su"
            | "doas"
            | "runas"
            | "systemctl"
            | "service"
            | "launchctl"
            | "sc"
            | "net"
            | "schtasks"
            | "reg"
            | "diskpart"
            | "wmic"
            | "icacls"
            | "takeown"
            | "mount"
            | "umount"
            | "shutdown"
            | "reboot"
            | "poweroff"
            | "setx"
    ) {
        if !is_version_or_help_query(&stem, args) {
            push_reason(format!("命令 {stem} 属于系统管理操作，需要以宿主身份执行"));
        }
        return;
    }

    if matches!(
        stem.as_str(),
        "apt"
            | "apt-get"
            | "yum"
            | "dnf"
            | "pacman"
            | "apk"
            | "brew"
            | "choco"
            | "winget"
            | "scoop"
            | "port"
    ) {
        if !is_version_or_help_query(&stem, args) {
            push_reason(format!("命令 {stem} 需要宿主软件包环境与系统目录"));
        }
        return;
    }

    let build_reason = |display: &str| format!("命令 {display} 需要访问沙盒外的工具链或缓存目录");

    match stem.as_str() {
        "cargo" => {
            if let Some(sub) = first_subcommand(
                args,
                &[
                    "--config",
                    "-z",
                    "--color",
                    "--manifest-path",
                    "--target-dir",
                    "-c",
                ],
            ) {
                if matches!(
                    sub.as_str(),
                    "build"
                        | "check"
                        | "test"
                        | "run"
                        | "bench"
                        | "doc"
                        | "clippy"
                        | "install"
                        | "update"
                        | "fetch"
                        | "publish"
                        | "package"
                        | "clean"
                        | "vendor"
                        | "fix"
                        | "fmt"
                        | "rustc"
                        | "rustdoc"
                ) {
                    push_reason(build_reason(&format!("cargo {sub}")));
                }
            }
        }
        "rustc" => {
            if !is_version_or_help_query(&stem, args)
                && !args.is_empty()
                && !args.iter().any(|arg| {
                    let lower = arg.to_ascii_lowercase();
                    lower == "--print" || lower == "--explain"
                })
            {
                push_reason(build_reason("rustc"));
            }
        }
        "rustup" => {
            if let Some(sub) = first_subcommand(args, &["--toolchain"]) {
                if matches!(
                    sub.as_str(),
                    "run"
                        | "install"
                        | "update"
                        | "toolchain"
                        | "target"
                        | "component"
                        | "default"
                        | "override"
                        | "self"
                        | "which"
                ) {
                    push_reason(build_reason(&format!("rustup {sub}")));
                }
            }
        }
        "npm" | "pnpm" | "yarn" | "bun" => {
            if let Some(sub) = first_subcommand(
                args,
                &["--prefix", "--cache", "--registry", "--cwd", "--filter"],
            ) {
                if matches!(
                    sub.as_str(),
                    "install"
                        | "i"
                        | "ci"
                        | "add"
                        | "remove"
                        | "rm"
                        | "uninstall"
                        | "rebuild"
                        | "run"
                        | "run-script"
                        | "test"
                        | "t"
                        | "start"
                        | "stop"
                        | "restart"
                        | "build"
                        | "pack"
                        | "publish"
                        | "update"
                        | "upgrade"
                        | "up"
                        | "dedupe"
                        | "prune"
                        | "exec"
                        | "dlx"
                        | "link"
                        | "create"
                        | "init"
                        | "x"
                ) {
                    push_reason(build_reason(&format!("{stem} {sub}")));
                }
            }
        }
        "npx" | "bunx" => {
            if !is_version_or_help_query(&stem, args) && !args.is_empty() {
                push_reason(build_reason(&stem));
            }
        }
        "pip" | "pip3" => {
            if let Some(sub) =
                first_subcommand(args, &["--cache-dir", "--target", "-r", "--python"])
            {
                if matches!(sub.as_str(), "install" | "uninstall" | "download" | "wheel") {
                    push_reason(build_reason(&format!("pip {sub}")));
                }
            }
        }
        "python" | "python3" | "py" => {
            if let Some(module_at) = args.iter().position(|arg| arg == "-m") {
                if let Some(module) = args.get(module_at + 1) {
                    let module = module.to_ascii_lowercase();
                    let rest = &args[module_at + 2..];
                    match module.as_str() {
                        "pip" => {
                            if let Some(sub) = first_subcommand(rest, &["--cache-dir", "--target"])
                            {
                                if matches!(
                                    sub.as_str(),
                                    "install" | "uninstall" | "download" | "wheel"
                                ) {
                                    push_reason(build_reason(&format!("python -m pip {sub}")));
                                }
                            }
                        }
                        "build" | "tox" | "nox" | "hatch" => {
                            push_reason(build_reason(&format!("python -m {module}")));
                        }
                        _ => {}
                    }
                }
            } else if args
                .first()
                .is_some_and(|arg| arg.eq_ignore_ascii_case("setup.py"))
            {
                push_reason(build_reason("python setup.py"));
            }
        }
        "uv" | "poetry" | "pipenv" | "hatch" | "tox" | "nox" | "maturin" => {
            if !is_version_or_help_query(&stem, args) {
                if let Some(sub) = first_subcommand(args, &["--directory", "-C", "--project"]) {
                    if matches!(
                        sub.as_str(),
                        "install"
                            | "sync"
                            | "add"
                            | "remove"
                            | "update"
                            | "lock"
                            | "export"
                            | "build"
                            | "run"
                            | "test"
                            | "venv"
                            | "shell"
                            | "env"
                            | "uninstall"
                            | "develop"
                    ) {
                        push_reason(build_reason(&format!("{stem} {sub}")));
                    }
                } else if matches!(stem.as_str(), "hatch" | "tox" | "nox" | "maturin") {
                    push_reason(build_reason(&stem));
                }
            }
        }
        "gradle" | "gradlew" | "mvn" | "mvnw" | "sbt" | "mill" | "lein" => {
            if !is_version_or_help_query(&stem, args) {
                push_reason(build_reason(&stem));
            }
        }
        "dotnet" => {
            if let Some(sub) = first_subcommand(args, &["--project", "--solution", "-p"]) {
                if matches!(
                    sub.as_str(),
                    "build"
                        | "test"
                        | "run"
                        | "restore"
                        | "publish"
                        | "pack"
                        | "clean"
                        | "msbuild"
                        | "vstest"
                        | "workload"
                        | "tool"
                        | "new"
                        | "add"
                ) {
                    push_reason(build_reason(&format!("dotnet {sub}")));
                }
            }
        }
        "go" => {
            if let Some(sub) = first_subcommand(args, &["-C", "-o", "-ldflags"]) {
                if matches!(
                    sub.as_str(),
                    "build"
                        | "test"
                        | "run"
                        | "install"
                        | "mod"
                        | "get"
                        | "generate"
                        | "bench"
                        | "vet"
                        | "fmt"
                ) {
                    push_reason(build_reason(&format!("go {sub}")));
                }
            }
        }
        "make" | "gmake" | "nmake" | "mingw32-make" | "cmake" | "ninja" | "meson" | "bazel"
        | "bazelisk" | "buck" | "buck2" | "pants" | "msbuild" | "xcodebuild" | "scons" | "ant"
        | "gradletool" => {
            if !is_version_or_help_query(&stem, args) {
                push_reason(build_reason(&stem));
            }
        }
        "zig" => {
            if let Some(sub) = first_subcommand(args, &["--prefix", "-p", "--cache-dir"]) {
                if matches!(
                    sub.as_str(),
                    "build" | "test" | "cc" | "c++" | "run" | "fetch" | "init"
                ) {
                    push_reason(build_reason(&format!("zig {sub}")));
                }
            }
        }
        "swift" => {
            if let Some(sub) = first_subcommand(args, &["--package-path", "-C"]) {
                if matches!(sub.as_str(), "build" | "test" | "run" | "package") {
                    push_reason(build_reason(&format!("swift {sub}")));
                }
            }
        }
        "javac" | "kotlinc" | "scalac" | "clang" | "clang++" | "gcc" | "g++" | "cc" | "c++"
        | "cl" | "ld" | "gfortran" | "ghc" | "ocamlc" | "ocamlopt" | "dune" | "mix" | "crystal"
        | "dub" => {
            if !is_version_or_help_query(&stem, args) && !args.is_empty() {
                push_reason(build_reason(&stem));
            }
        }
        "tsc" | "vite" | "webpack" | "rollup" | "esbuild" | "parcel" | "next" | "nuxt"
        | "turbo" | "nx" => {
            if !is_version_or_help_query(&stem, args) {
                push_reason(build_reason(&stem));
            }
        }
        _ => {}
    }
}

/// 从命令文本里粗取"看起来像路径"的片段。
///
/// 这是**启发式**，不解析 shell 语法：dry-run 的目的是让用户提前看到"大概会拦什么"，
/// 漏报一些、多报一些都能接受（不漏报关键路径即可）。P1 之后真正的边界由 ACL 保证，
/// 不依赖这里的准确性。
fn command_paths(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let separator = |value: char| {
        value.is_whitespace()
            || matches!(
                value,
                '"' | '\'' | '|' | '&' | ';' | '(' | ')' | '<' | '>' | ','
            )
    };
    let mut rest = command.trim_start_matches(separator);
    while !rest.is_empty() {
        let (token, tail) = rest.split_at(rest.find(separator).unwrap_or(rest.len()));
        rest = tail.trim_start_matches(separator);
        let env_name = |text: &str| {
            text.get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("$env:"))
                && is_env_name(&text[5..])
        };
        // 赋值左侧不读取宿主旧值，右侧的变量引用仍需解析。
        if env_name(token) && tail.trim_start().starts_with('=') {
            continue;
        }
        if let Some((name, value)) = token.split_once('=') {
            if env_name(name) || is_env_name(name) {
                collect_env_paths(value, &mut out);
                if looks_like_path(value) {
                    out.push(value.to_string());
                }
                continue;
            }
        }
        collect_env_paths(token, &mut out);
        if token.len() < 3 {
            continue;
        }
        if !looks_like_path(token) {
            continue;
        }
        out.push(token.to_string());
    }
    out
}

/// 从 token 中抽取 `$env:NAME` 与 `%NAME%` 引用；宿主环境变量值是绝对路径时一并列出。
fn collect_env_paths(token: &str, out: &mut Vec<String>) {
    let lower = token.to_ascii_lowercase();
    let mut search = 0;
    while let Some(offset) = lower[search..].find("$env:") {
        let start = search + offset + 5;
        let name: String = token[start..]
            .chars()
            .take_while(|value| value.is_ascii_alphanumeric() || *value == '_')
            .collect();
        if is_env_name(&name) {
            push_env_path(&name, out);
        }
        search = start;
        if search >= token.len() {
            break;
        }
    }
    let mut rest = token;
    while let Some(open) = rest.find('%') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('%') else {
            break;
        };
        let name = &after[..close];
        if is_env_name(name) {
            push_env_path(name, out);
        }
        rest = &after[close + 1..];
    }
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
        && chars.all(|value| value.is_ascii_alphanumeric() || value == '_')
}

fn push_env_path(name: &str, out: &mut Vec<String>) {
    let Ok(value) = std::env::var(name) else {
        return;
    };
    let value = value.trim().trim_matches('"');
    // 形如 PATH 的多条目值不是单个路径，不做猜测。
    if value.is_empty() || value.contains(';') || value.contains('\n') {
        return;
    }
    if Path::new(value).is_absolute() {
        out.push(value.to_string());
    }
}

/// 是否像一个文件路径（绝对路径、盘符、或带分隔符的相对路径）。
fn looks_like_path(token: &str) -> bool {
    let bytes = token.as_bytes();
    // 盘符式：`C:\...`、`D:/...`
    if bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
        let letter = bytes[0];
        if letter.is_ascii_alphabetic() {
            return true;
        }
    }
    // UNC：`\\server\share`
    if token.starts_with(r"\\") {
        return true;
    }
    // 其余只在明显带分隔符时才算路径，避免把 `--flag=value` 之类全当路径。
    token.contains('\\') || token.contains('/')
}

/// 从命令文本里粗取网络目标（`host:port` 或裸域名形式的 URL）。
fn command_targets(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in command.split_whitespace() {
        let token =
            token.trim_matches(|value: char| matches!(value, '"' | '\'' | '(' | ')' | ',' | ';'));
        if token.is_empty() {
            continue;
        }
        if let Some(target) = target_of_url(token) {
            out.push(target);
            continue;
        }
        // 形如 `host:port`（带数字端口）也当成网络目标。
        let (host, port) = split_target(token);
        if port.is_some() && !host.is_empty() && !looks_like_path(token) {
            out.push(token.to_string());
        }
    }
    out
}

/// 从 URL 取 `host:port`；非 http(s)/ws(s) 一律 `None`。
fn target_of_url(token: &str) -> Option<String> {
    let rest = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .find_map(|prefix| token.strip_prefix(prefix))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.is_empty() {
        return None;
    }
    let has_port = split_target(authority).1.is_some();
    Some(if has_port {
        authority.to_string()
    } else {
        format!("{authority}:443")
    })
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

/// 折掉 `.` 与 `..`（不访问文件系统，纯词法）。
///
/// 前缀比较必须在词法归一之后做，否则 `工作区\..\Windows` 会被误判为"在工作区内"。
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // 根之后无处可退时保留，交给后续比较去判断（不会变成"在内部"）。
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` 是否等于 `base` 或在其之下（大小写不敏感，Windows 语义）。
fn is_within(path: &Path, base: &Path) -> bool {
    let path = normalize(path);
    let base = normalize(base);
    let mut path_components = path.components();
    let mut base_components = base.components();
    loop {
        match (base_components.next(), path_components.next()) {
            (None, _) => return true,
            (Some(expected), Some(actual)) => {
                let expected = expected.as_os_str().to_string_lossy().to_lowercase();
                let actual = actual.as_os_str().to_string_lossy().to_lowercase();
                if expected != actual {
                    return false;
                }
            }
            (Some(_), None) => return false,
        }
    }
}

/// 拆 `host:port`；IPv6 字面量按 `[::1]:8080` 处理。
fn split_target(target: &str) -> (&str, Option<&str>) {
    if let Some(rest) = target.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = &rest[..end];
            let port = rest[end + 1..].strip_prefix(':');
            return (host, port);
        }
    }
    match target.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|value| value.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (target, None),
    }
}

fn is_loopback(host: &str) -> bool {
    let host = host.trim().to_lowercase();
    host == "localhost" || host == "::1" || host == "0.0.0.0" || host.starts_with("127.")
}

/// 域名匹配：精确相等，或 `*.suffix` 的后缀匹配。
///
/// `*.example.com` **不**匹配裸 `example.com`，避免 `evil-example.com` 这类混淆
/// （它与 `example.com` 只差一个连字符，后缀匹配会误放行）。
fn matches_any(host: &str, patterns: &[String]) -> bool {
    let host = host.trim().to_lowercase();
    patterns.iter().any(|pattern| {
        let pattern = pattern.trim().to_lowercase();
        if let Some(suffix) = pattern.strip_prefix("*.") {
            host.ends_with(&format!(".{suffix}")) && host.len() > suffix.len() + 1
        } else {
            host == pattern
        }
    })
}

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
