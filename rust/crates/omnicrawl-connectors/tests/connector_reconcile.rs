//! 连接器监督器的周期巡检（`reconcile`）测试：
//!
//! 1. 重复巡检不会重复拉起仍在运行的连接器；
//! 2. 连接器意外退出后会被清理记录并重新拉起；
//! 3. 单例锁被其它宿主占用时静默跳过（不写诊断），对方释放后下一轮巡检自动接管；
//! 4. 关闭后的监督器不再拉起任何东西。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_connectors::autostart::{
    default_connector_specs, ConnectorManagerOptions, ConnectorProcessManager, ProcessSpawner,
    SpawnRequest, TELEGRAM_PLATFORM,
};
use omnicrawl_workspace::process_control::{ManagedProcess, ProcessState};

const FAKE_PID: u32 = 4_294_967_275;

/// 可外部改写状态的假子进程：用来模拟连接器崩溃退出。
struct ControlledProcess {
    state: Arc<Mutex<ProcessState>>,
}

impl ManagedProcess for ControlledProcess {
    fn process_id(&self) -> u32 {
        FAKE_PID
    }

    fn state(&mut self) -> ProcessState {
        *self.state.lock().unwrap_or_else(|item| item.into_inner())
    }

    fn terminate(&mut self) {
        *self.state.lock().unwrap_or_else(|item| item.into_inner()) = ProcessState::Exited(0);
    }

    fn kill(&mut self) {
        self.terminate();
    }

    fn raw_process_handle(&self) -> Option<isize> {
        None
    }
}

#[derive(Default)]
struct RecordingSpawner {
    requests: Mutex<Vec<SpawnRequest>>,
    processes: Mutex<Vec<Arc<Mutex<ProcessState>>>>,
}

impl RecordingSpawner {
    fn spawn_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|item| item.into_inner())
            .len()
    }

    fn last_state(&self) -> Arc<Mutex<ProcessState>> {
        self.processes
            .lock()
            .unwrap_or_else(|item| item.into_inner())
            .last()
            .cloned()
            .expect("至少应拉起过一次子进程")
    }
}

impl ProcessSpawner for RecordingSpawner {
    fn spawn(&self, request: &SpawnRequest) -> io::Result<Box<dyn ManagedProcess>> {
        self.requests
            .lock()
            .unwrap_or_else(|item| item.into_inner())
            .push(request.clone());
        let state = Arc::new(Mutex::new(ProcessState::Running));
        self.processes
            .lock()
            .unwrap_or_else(|item| item.into_inner())
            .push(Arc::clone(&state));
        Ok(Box::new(ControlledProcess { state }))
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "oc-connector-reconcile-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("创建临时目录");
        Self {
            path: omnicrawl_workspace::resolve_path(&path),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

const TELEGRAM_CONFIG: &str = "[telegram]\nbot_token = \"123:abc\"\nallowed_user_ids = [1]\n";

fn manager(
    root: &TempDir,
    tag: &str,
    spawner: Arc<RecordingSpawner>,
) -> ConnectorProcessManager {
    let workspace = root.path().join(format!("workspace-{tag}"));
    std::fs::create_dir_all(&workspace).expect("创建工作区");
    let config_path = root.path().join("config.toml");
    if !config_path.is_file() {
        std::fs::write(&config_path, TELEGRAM_CONFIG).expect("写配置");
    }
    let env = ConfigEnvironment::new(root.path(), std::env::consts::OS);
    let options = ConnectorManagerOptions::new(env)
        .with_specs(default_connector_specs(
            root.path().join("fake-connector-program"),
        ))
        .with_spawner(spawner as Arc<dyn ProcessSpawner>)
        .with_capture_logs(false)
        .with_config_path(Some(config_path));
    ConnectorProcessManager::new(workspace.as_path(), options)
}

#[test]
fn reconcile_keeps_live_connectors_and_restarts_exited_ones() {
    let root = TempDir::new("restart");
    let spawner = Arc::new(RecordingSpawner::default());
    let manager = manager(&root, "restart", Arc::clone(&spawner));

    assert_eq!(manager.start(), vec![TELEGRAM_PLATFORM.to_string()]);
    assert_eq!(spawner.spawn_count(), 1);
    assert_eq!(manager.live_connectors(), vec![TELEGRAM_PLATFORM.to_string()]);

    // 仍在运行：巡检不应重复拉起。
    let report = manager.reconcile();
    assert!(report.started.is_empty(), "{report:?}");
    assert!(report.skipped.is_empty(), "{report:?}");
    assert_eq!(spawner.spawn_count(), 1, "存活的连接器不应被重复拉起");

    // 模拟连接器意外退出：下一轮巡检应重新拉起。
    *spawner.last_state().lock().expect("状态锁") = ProcessState::Exited(1);
    let report = manager.reconcile();
    assert_eq!(report.started, vec![TELEGRAM_PLATFORM.to_string()], "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(spawner.spawn_count(), 2, "退出后的连接器应被重新拉起");
    assert_eq!(manager.live_connectors(), vec![TELEGRAM_PLATFORM.to_string()]);
    assert_eq!(
        manager.started_connectors(),
        vec![TELEGRAM_PLATFORM.to_string()],
        "退出记录应被清理，不应留下重复条目"
    );

    // 无人退出时再次巡检仍然不重复拉起。
    let report = manager.reconcile();
    assert!(report.started.is_empty(), "{report:?}");
    assert_eq!(spawner.spawn_count(), 2);

    manager.close();
    assert!(manager.live_connectors().is_empty());
}

#[test]
fn reconcile_skips_while_another_host_owns_the_lock_and_takes_over_after_it_exits() {
    let root = TempDir::new("busy");
    let first_spawner = Arc::new(RecordingSpawner::default());
    let second_spawner = Arc::new(RecordingSpawner::default());
    let first = manager(&root, "first", Arc::clone(&first_spawner));
    let second = manager(&root, "second", Arc::clone(&second_spawner));

    assert_eq!(first.start(), vec![TELEGRAM_PLATFORM.to_string()]);

    // 另一宿主（TUI）持有平台单例：托盘巡检应静默跳过，且不写诊断。
    let report = second.reconcile();
    assert!(report.started.is_empty(), "{report:?}");
    assert_eq!(report.skipped, vec![TELEGRAM_PLATFORM.to_string()], "{report:?}");
    assert_eq!(second_spawner.spawn_count(), 0);
    assert!(
        second.diagnostics().is_empty(),
        "外部宿主占用时的巡检跳过不应刷诊断：{:?}",
        second.diagnostics()
    );

    // 对方退出（释放单例锁）后，下一轮巡检自动接管。
    first.close();
    let report = second.reconcile();
    assert_eq!(report.started, vec![TELEGRAM_PLATFORM.to_string()], "{report:?}");
    assert_eq!(second_spawner.spawn_count(), 1);
    assert_eq!(second.live_connectors(), vec![TELEGRAM_PLATFORM.to_string()]);

    second.close();
    // 关闭后的监督器不再拉起任何连接器。
    let report = second.reconcile();
    assert!(report.started.is_empty() && report.skipped.is_empty(), "{report:?}");
    assert_eq!(second_spawner.spawn_count(), 1);
}