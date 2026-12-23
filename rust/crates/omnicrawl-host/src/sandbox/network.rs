use super::path_rules::path_text;
use super::*;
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
        #[cfg(windows)]
        let socks = proxy.socks_url();

        // 把代理地址接到隔离环境上：下一次 `spawn` 就会注入 `HTTP_PROXY`。
        // 用共享引用改而不是 `Arc::get_mut`——隔离环境是 `Arc` 且可能已被工具调用共享，
        // 内部用互斥量保存代理地址，正是为了绕开这个限制。
        #[cfg(windows)]
        {
            let isolation = self.isolation()?;
            isolation.set_proxy(Some(url));
            isolation.set_socks(socks);
        }

        Ok(NetRuntime {
            proxy,
            #[cfg(windows)]
            _exemption: exemption,
        })
    }

    /// 本次会话网络通道的两个端口：`(HTTP 代理端口, SOCKS5 端口)`。
    ///
    /// `runtime` 没起来（offline / dry-run / 失败）时返回 `None`。
    pub fn network_ports(&self) -> Option<(u16, Option<u16>)> {
        let guard = self
            .net
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .running
            .as_ref()
            .map(|runtime| (runtime.proxy.port(), runtime.proxy.socks_port()))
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
}
