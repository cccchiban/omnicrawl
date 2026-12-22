//! 后台常驻期间的连接器托管：托盘进程运行期间拉起并保持 Telegram / 飞书 / QQ 等连接器。
//!
//! 连接器与托盘分属独立进程：连接器需要完整 Agent 栈（工具表、会话、网络客户端），不能塞进
//! 托盘；托盘只负责按平台单例锁把「宿主程序 + `connector <平台>`」拉起来，并周期巡检：
//!
//! * 首次启动时拉起配置齐全的平台（与 TUI 自动启动共用同一套 [`ConnectorProcessManager`]）；
//! * 之后每 [`CONNECTOR_RECONCILE_SECONDS`] 秒巡检一次：连接器意外退出后重新拉起；单例锁
//!   暂时被工作台等其它宿主占用时静默跳过，等对方退出后自动接管——这正是「工作台关掉、
//!   连接器继续在后台跑」的实现点；
//! * 托盘退出（菜单「退出 OmniCrawl」或 `omnicrawl-tray stop`）时 [`ConnectorGuard`] 的
//!   `Drop` 终止全部连接器子进程并释放平台单例锁。
//!
//! 子进程 stdout/stderr 落盘到用户配置目录的 `logs/<平台>.log`，与 TUI 自动启动时一致；
//! 托盘本身的告警写进 `logs/tray.log`。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_connectors::autostart::{
    default_connector_specs, ConnectorManagerOptions, ConnectorProcessManager, ConnectorSpec,
    MQTT_PLATFORM,
};

use crate::dream::dream_workspace;

/// 连接器巡检间隔（秒）：连接器退出或占着锁的外部宿主退出后，最迟这么久补起。
pub const CONNECTOR_RECONCILE_SECONDS: u64 = 2;
/// 巡检线程逐段休眠的粒度：托盘退出时最多这么久就能收手。
const SLEEP_STEP_MILLIS: u64 = 200;

/// 托盘可执行文件同目录下的连接器规格。
pub fn connector_specs() -> Vec<ConnectorSpec> {
    let directory = std::env::current_exe()
        .ok()
        .and_then(|current| current.parent().map(Path::to_path_buf));
    connector_specs_for(directory.as_deref())
}

/// 指定目录下的连接器规格（与入口 `startup::connector_specs` 同一口径）：
///
/// 1. 有 `omnicrawl-host`：走宿主承载（`connector <平台>`，真实工具表与会话，含 MQTT）；
/// 2. 只有内核 `omnicrawl`：退回 `--connector <平台>`（内核不支持 MQTT，去掉 MQTT 规格）；
/// 3. 目录为空或不存在：退回 PATH 上的 `omnicrawl-host`，让拉起失败以诊断形式落进托盘日志。
pub fn connector_specs_for(directory: Option<&Path>) -> Vec<ConnectorSpec> {
    let suffix = std::env::consts::EXE_SUFFIX;
    let host_name = format!("omnicrawl-host{suffix}");
    if let Some(directory) = directory {
        let host = directory.join(&host_name);
        if host.is_file() {
            return default_connector_specs(host);
        }
        let kernel = directory.join(format!("omnicrawl{suffix}"));
        if kernel.is_file() {
            let mut specs = default_connector_specs(kernel);
            specs.retain(|spec| spec.name != MQTT_PLATFORM);
            for spec in specs.iter_mut() {
                for argument in spec.args.iter_mut() {
                    if argument == "connector" {
                        *argument = "--connector".to_string();
                    }
                }
            }
            return specs;
        }
    }
    default_connector_specs(PathBuf::from(host_name))
}

/// 托盘持有的连接器托管器：托盘运行期间它一直存活，退出时 `Drop` 回收全部连接器。
pub struct ConnectorGuard {
    manager: Arc<ConnectorProcessManager>,
    alive: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ConnectorGuard {
    /// 底层监督器（诊断与测试用）。
    pub fn manager(&self) -> &Arc<ConnectorProcessManager> {
        &self.manager
    }

    /// 当前仍存活的连接器平台名称。
    pub fn live_connectors(&self) -> Vec<String> {
        self.manager.live_connectors()
    }
}

impl Drop for ConnectorGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        // 先关监督器（终止子进程树、释放平台单例锁），再等巡检线程收手：巡检线程若迎面
        // 撞上关闭流程，下一次访问监督器会看到 closed 并当场返回。
        self.manager.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// 随托盘启动连接器托管：立即拉起已配置的平台，随后周期巡检保持后台存活。
pub fn start_connector_worker(environment: &ConfigEnvironment) -> ConnectorGuard {
    let workspace = dream_workspace(environment);
    let options = ConnectorManagerOptions::new(environment.clone())
        .with_specs(connector_specs())
        .with_capture_logs(true);
    let manager = Arc::new(ConnectorProcessManager::new(workspace, options));
    let initial = manager.start();
    if !initial.is_empty() {
        eprintln!("[tray] 连接器已随后台启动：{}", initial.join("、"));
    }
    let mut last = String::new();
    log_diagnostics(manager.take_diagnostics(), &mut last);

    let alive = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&alive);
    let loop_manager = Arc::clone(&manager);
    let spawned = thread::Builder::new()
        .name("tray-connectors".to_string())
        .spawn(move || {
            let mut last = last;
            loop {
                for _ in 0..(CONNECTOR_RECONCILE_SECONDS * 1000 / SLEEP_STEP_MILLIS) {
                    if !flag.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(SLEEP_STEP_MILLIS));
                }
                if !flag.load(Ordering::SeqCst) {
                    return;
                }
                let report = loop_manager.reconcile();
                if !report.started.is_empty() {
                    eprintln!("[tray] 连接器已拉起：{}", report.started.join("、"));
                }
                log_diagnostics(loop_manager.take_diagnostics(), &mut last);
            }
        });
    let worker = match spawned {
        Ok(worker) => Some(worker),
        Err(error) => {
            eprintln!("[tray] 启动连接器巡检线程失败：{error}");
            None
        }
    };
    ConnectorGuard {
        manager,
        alive,
        worker,
    }
}

/// 把监督器新增的诊断写进托盘日志；连续相同的文案只写一次，避免巡检每轮刷屏。
fn log_diagnostics(lines: Vec<String>, last: &mut String) {
    for line in lines {
        if line == *last {
            continue;
        }
        eprintln!("[tray] {line}");
        *last = line;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "oc-tray-connectors-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("创建临时目录");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn host_binary_beside_tray_is_preferred() {
        let dir = TempDir::new("host");
        let host = dir.path.join(format!("omnicrawl-host{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&host, b"").expect("写宿主占位");
        let specs = connector_specs_for(Some(&dir.path));
        let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
        assert!(
            names.contains(&"Telegram") && names.contains(&"飞书") && names.contains(&"QQ"),
            "三个聊天连接器都应包含：{names:?}"
        );
        for spec in &specs {
            assert_eq!(spec.program, host, "应使用同目录宿主承载：{}", spec.name);
            assert_eq!(spec.args.first().map(String::as_str), Some("connector"));
        }
    }

    #[test]
    fn kernel_fallback_uses_connector_flag_without_mqtt() {
        let dir = TempDir::new("kernel");
        let kernel = dir.path.join(format!("omnicrawl{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&kernel, b"").expect("写内核占位");
        let specs = connector_specs_for(Some(&dir.path));
        assert!(
            specs.iter().all(|spec| spec.name != MQTT_PLATFORM),
            "内核不支持 MQTT，这条路径必须去掉它"
        );
        let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
        assert_eq!(names, vec!["Telegram", "飞书", "QQ"]);
        for spec in &specs {
            assert_eq!(spec.program, kernel);
            assert_eq!(spec.args.first().map(String::as_str), Some("--connector"));
        }
    }

    #[test]
    fn missing_payload_falls_back_to_host_name() {
        let dir = TempDir::new("empty");
        let specs = connector_specs_for(Some(&dir.path));
        let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
        assert_eq!(names, vec!["Telegram", "飞书", "QQ", "MQTT"]);
        let program = specs[0].program.to_string_lossy().to_string();
        assert!(program.starts_with("omnicrawl-host"), "{program}");
    }
}