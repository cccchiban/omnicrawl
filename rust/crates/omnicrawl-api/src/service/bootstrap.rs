//! 启动期把「外部服务」准备好：结构化决策接口、抓取接口、OneJev 自部署决策服务。
//!
//! 这三条都不经界面：读配置 → 端口上已就绪就复用 → 否则按规格拉起。口径与 TUI 的
//! `autostart_*` 完全一致，差别只是这里给「任何前端」用（桌面端启动、HTTP 服务端启动）。
//!
//! 三条的共同前提是**多实例共用一份服务**：判定看端口与 PID 记录，不看本实例的句柄，
//! 因此实例退出不回收，下一个实例直接复用。默认全关的项（决策接口、抓取接口）在
//! 「配了一半」（启用但缺令牌/渠道）时才值得给一行提示，否则静默跳过。

use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_config::features::decision_model::{
    load_decision_model_configuration, load_local_deployment,
};

use super::AgentService;

impl AgentService {
    /// 按当前配置把三条外部服务各准备一次（决策接口、抓取接口、OneJev 自部署）。
    ///
    /// 幂等：已在跑的服务只复用，不会起第二份；不在调用线程上等就绪。
    pub fn autostart_services(&self) -> Vec<BootLine> {
        autostart_services()
    }

    /// 自部署现状一行（跑着哪一档、环境与权重齐不齐），给界面显示用。
    pub fn onejev_status(&self) -> String {
        onejev_status()
    }

    /// 下载当前配置那一档的 OneJev 权重（分钟级动作，调用方自己放后台线程）。
    ///
    /// `progress` 由调用方持有并轮询，界面据此画进度；返回值是给人看的一句话。
    pub fn download_onejev_model(
        &self,
        progress: &omnicrawl_onejev::ProgressHandle,
    ) -> Result<String, String> {
        fetch_onejev_model(progress)
    }
}

/// 一条启动日志：`service` 是服务名，`message` 是内核/服务自己写的那句话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootLine {
    pub service: &'static str,
    pub message: String,
}

impl BootLine {
    fn new(service: &'static str, message: impl Into<String>) -> BootLine {
        BootLine {
            service,
            message: message.into(),
        }
    }

    /// 界面上那一行：`决策接口：已就绪 …`。
    pub fn text(&self) -> String {
        format!("{}：{}", self.service, self.message)
    }
}

/// 按当前配置把三条外部服务各准备一次，返回发生了什么的日志。
///
/// 全部非阻塞：`ensure_running(.., false)` 只负责把进程拉起来，就绪与否交给下一次调用判定；
/// OneJev 的权重加载是分钟级动作，同样不在调用线程上等。所以要「看到就绪」得再问一次
/// [`onejev_status`]——它读的是磁盘与端口现状，不是本实例的记忆。
pub fn autostart_services() -> Vec<BootLine> {
    let mut lines = Vec::new();
    let environment = ConfigEnvironment::from_process();
    lines.extend(autostart_decision_api(&environment));
    lines.extend(autostart_fetch_api(&environment));
    lines.extend(autostart_onejev_local(&environment));
    lines
}

/// 结构化决策 REST 接口（`decision_models.toml` 的 `[api]` 段）。
fn autostart_decision_api(environment: &ConfigEnvironment) -> Vec<BootLine> {
    let settings = omnicrawl_decision::load_settings(environment);
    if let Some(reason) = settings.unavailable_reason() {
        // 未启用是常态（默认关），只有「启用了但缺令牌/渠道」才值得说一句。
        return if settings.api.enabled {
            vec![BootLine::new("决策接口", format!("未启动：{reason}"))]
        } else {
            Vec::new()
        };
    }
    let outcome = omnicrawl_decision::ensure_running(environment, &settings, false);
    vec![BootLine::new("决策接口", outcome.message)]
}

/// 抓取接口（`config.toml` 的 `[fetch_api]` 段）。
fn autostart_fetch_api(environment: &ConfigEnvironment) -> Vec<BootLine> {
    let settings = omnicrawl_fetch::load_settings(environment);
    if settings.unavailable_reason().is_some() {
        return Vec::new();
    }
    let outcome = omnicrawl_fetch::ensure_running(environment, &settings, false);
    vec![BootLine::new("抓取接口", outcome.message)]
}

/// OneJev 自部署决策服务：默认渠道落在本机回环上、且 `[local] auto_start = true` 才拉。
fn autostart_onejev_local(environment: &ConfigEnvironment) -> Vec<BootLine> {
    let Ok(configuration) = load_decision_model_configuration(environment, None) else {
        return Vec::new();
    };
    let Some(channel) = configuration.active_channel() else {
        return Vec::new();
    };
    // 云端网关也走 `onejev` 协议形状，`is_local_service` 会同时确认地址落在回环上。
    if !channel.is_local_service() {
        return Vec::new();
    }
    let local = load_local_deployment(environment, None);
    if !local.auto_start {
        return vec![BootLine::new(
            "本地决策服务",
            "默认渠道是自部署，但 [local] auto_start = false，未启动。",
        )];
    }
    let Some(target) = omnicrawl_onejev::find_size(&local.size) else {
        return vec![BootLine::new(
            "本地决策服务",
            format!("未知的自部署尺寸 {}，未启动。", local.size),
        )];
    };
    let root = omnicrawl_onejev::resolve_root(&environment, &local.model_dir);
    let spec = omnicrawl_onejev::LaunchSpec::new(&root, &target, &local.device);

    // 本机已有服务在跑（含别的实例起的）：复用，不再起第二个进程。
    let mut server = omnicrawl_onejev::OneJevServer::new();
    if omnicrawl_onejev::service_ready(&root) {
        let outcome = server.start_with_progress(spec, false, 1, &mut |_| {});
        return vec![BootLine::new("本地决策服务", outcome.message)];
    }

    // 环境与权重是前提：缺了就让用户去设置页准备，不在启动期起一个注定失败的进程。
    if omnicrawl_onejev::environment_state(&root) != omnicrawl_onejev::EnvironmentState::Ready {
        return vec![BootLine::new(
            "本地决策服务",
            "运行环境未就绪，未自动启动（可在「结构化决策模型」页准备运行环境）。",
        )];
    }
    if !omnicrawl_onejev::model_ready(&root, &target) {
        return vec![BootLine::new(
            "本地决策服务",
            format!(
                "OneJev {} 的权重未下载，未自动启动（可先下载权重）。",
                target.key
            ),
        )];
    }
    // 权重加载 + CUDA 图捕获是分钟级动作：只把进程拉起来，不在这里等它就绪。
    let outcome = server.start_with_progress(spec, false, 1, &mut |_| {});
    vec![BootLine::new("本地决策服务", outcome.message)]
}

/// 下载当前配置那一档的 OneJev 权重。
///
/// 只做「按配置取目标 + 交给 onejev 的下载器」这一件事：重试、断点续传、
/// 「已就绪就直接返回」都在下载器里（它按文件大小跳过已完整的部分）。
pub fn fetch_onejev_model(progress: &omnicrawl_onejev::ProgressHandle) -> Result<String, String> {
    let environment = ConfigEnvironment::from_process();
    let local = load_local_deployment(&environment, None);
    let target = omnicrawl_onejev::find_size(&local.size)
        .ok_or_else(|| format!("未知的自部署尺寸 {}，先到设置里选一档。", local.size))?;
    let root = omnicrawl_onejev::resolve_root(&environment, &local.model_dir);
    progress.stage(format!("准备下载 {} 权重", target.key));
    let mut sink = progress.bytes_sink();
    let callback: &mut dyn FnMut(u64, u64) = &mut sink;
    let outcome = omnicrawl_onejev::download_model(&environment, &root, &target, Some(callback))?;
    Ok(format!(
        "{} 权重就绪（{} · {}）",
        target.key,
        omnicrawl_onejev::human_bytes(outcome.total_bytes),
        outcome.dir.display()
    ))
}

/// 自部署现状一行：跑着哪一档、环境与权重齐不齐。读磁盘与端口，不读本实例状态。
pub fn onejev_status() -> String {
    let environment = ConfigEnvironment::from_process();
    let local = load_local_deployment(&environment, None);
    let root = omnicrawl_onejev::resolve_root(&environment, &local.model_dir);
    let env_label = match omnicrawl_onejev::environment_state(&root) {
        omnicrawl_onejev::EnvironmentState::Ready => "运行环境就绪",
        omnicrawl_onejev::EnvironmentState::Missing => "运行环境未准备",
        omnicrawl_onejev::EnvironmentState::NoPython => "系统里找不到可用的 Python",
    };
    let model = match omnicrawl_onejev::running_model(&root) {
        Some(model) => format!("服务在跑：{model}"),
        None => match omnicrawl_onejev::find_size(&local.size) {
            Some(target) if omnicrawl_onejev::model_ready(&root, &target) => {
                format!("服务未运行，{} 权重已就绪", target.key)
            }
            Some(target) => format!("服务未运行，{} 权重未下载", target.key),
            None => "服务未运行".to_string(),
        },
    };
    format!("{env_label} · {model} · {}", root.display())
}
