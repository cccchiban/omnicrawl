//! 连接器子进程规格与启动器：平台常量、命令行规格、输出目标与真实子进程实现。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use omnicrawl_workspace::process_control::ManagedProcess;

/// 默认自动启动；设置为 0/false/no/off 可在需要单独运行连接器或排障时关闭。
pub const AUTO_START_ENV: &str = "OMNICRAWL_AUTO_START_CONNECTORS";
/// 关闭自动启动的取值（大小写不敏感，去首尾空白）。
pub const DISABLED_VALUES: [&str; 5] = ["0", "false", "no", "off", "disabled"];
/// 显式开启自动启动的取值。
pub const ENABLED_VALUES: [&str; 5] = ["1", "true", "yes", "on", "enabled"];
/// 子进程已被要求自行退出时，等待其监督线程收尾的上限（秒）。
pub const WATCHER_JOIN_TIMEOUT_SECONDS: f64 = 5.0;
/// 连接器子进程运行日志目录名（用户配置目录下，跨工作区共享）。
pub const CONNECTOR_LOG_DIRNAME: &str = "logs";
/// Telegram 平台的显示名（与 Python 一致，同时是单例锁与日志文件名的一部分）。
pub const TELEGRAM_PLATFORM: &str = "Telegram";
/// 飞书平台的显示名。
pub const FEISHU_PLATFORM: &str = "飞书";
/// QQ 机器人平台的显示名。
pub const QQ_PLATFORM: &str = "QQ";
/// MQTT 自动化回路的显示名（不是聊天平台：遥测进、动作出）。
pub const MQTT_PLATFORM: &str = "MQTT";
/// 缺省子命令：`<当前可执行文件> connector telegram|feishu`。
pub const CONNECTOR_SUBCOMMAND: &str = "connector";
/// 监督线程观察子进程退出的轮询间隔（秒）。
pub const WATCH_POLL_SECONDS: f64 = 0.05;

/// 一个可由子进程启动的消息平台连接器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorSpec {
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl ConnectorSpec {
    pub fn new(name: impl Into<String>, program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            name: name.into(),
            program: program.into(),
            args,
        }
    }

    /// 完整命令行（程序名 + 参数），供诊断与对照数据集使用。
    pub fn command_line(&self) -> Vec<String> {
        let mut parts = vec![self.program.to_string_lossy().to_string()];
        parts.extend(self.args.iter().cloned());
        parts
    }
}

/// 缺省的四个平台：Telegram、飞书、QQ 与 MQTT，都走「当前可执行文件 + `connector <平台>`」。
///
/// MQTT 是唯一非聊天平台：它的「已配置」判定看 `[mqtt]` 是否自洽（broker、主题、动作表、规则），
/// 而不是看有没有平台凭据。
pub fn default_connector_specs(program: impl Into<PathBuf>) -> Vec<ConnectorSpec> {
    let program = program.into();
    vec![
        ConnectorSpec::new(
            TELEGRAM_PLATFORM,
            program.clone(),
            vec![CONNECTOR_SUBCOMMAND.to_string(), "telegram".to_string()],
        ),
        ConnectorSpec::new(
            FEISHU_PLATFORM,
            program.clone(),
            vec![CONNECTOR_SUBCOMMAND.to_string(), "feishu".to_string()],
        ),
        ConnectorSpec::new(
            QQ_PLATFORM,
            program.clone(),
            vec![CONNECTOR_SUBCOMMAND.to_string(), "qqbot".to_string()],
        ),
        ConnectorSpec::new(
            MQTT_PLATFORM,
            program,
            vec![CONNECTOR_SUBCOMMAND.to_string(), "mqtt".to_string()],
        ),
    ]
}

/// 子进程输出目标（对映 Python 的 `DEVNULL` / 追加文件 / `subprocess.STDOUT`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    /// 丢弃（`DEVNULL`）。
    Null,
    /// 追加到日志文件（`open(path, "ab")`）。
    Append(PathBuf),
    /// 并入子进程的 stdout（`subprocess.STDOUT`）。
    MergeIntoStdout,
}

/// 一次子进程启动请求：把 Python 传给 `Popen` 的实参摊平成可对照的数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub stdin_null: bool,
    pub stdout: OutputTarget,
    pub stderr: OutputTarget,
    /// Windows 的 `CREATE_NEW_PROCESS_GROUP`；Unix 用独立进程组（`start_new_session`）。
    pub new_process_group: bool,
    /// 日志文件路径（`capture_logs` 时有值），便于诊断与对照。
    pub log_path: Option<PathBuf>,
}

impl SpawnRequest {
    pub fn command_line(&self) -> Vec<String> {
        let mut parts = vec![self.program.to_string_lossy().to_string()];
        parts.extend(self.args.iter().cloned());
        parts
    }

    pub fn env_value(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// 子进程启动器：真实实现走 `std::process`，测试替身记录请求而不真的起进程。
pub trait ProcessSpawner: Send + Sync {
    fn spawn(&self, request: &SpawnRequest) -> std::io::Result<Box<dyn ManagedProcess>>;
}

/// 真实的子进程启动器。
pub struct StdProcessSpawner;

impl ProcessSpawner for StdProcessSpawner {
    fn spawn(&self, request: &SpawnRequest) -> std::io::Result<Box<dyn ManagedProcess>> {
        let mut command = Command::new(&request.program);
        command
            .args(&request.args)
            .current_dir(&request.cwd)
            // Python 传的是完整环境副本，因此这里清空再灌入请求里的那份。
            .env_clear()
            .envs(request.env.iter().cloned());
        command.stdin(if request.stdin_null {
            Stdio::null()
        } else {
            Stdio::inherit()
        });
        let (stdout, stderr) = stdio_pair(&request.stdout, &request.stderr)?;
        command.stdout(stdout);
        command.stderr(stderr);
        if request.new_process_group {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;

                // Windows 没有 Unix 的 session / process group 语义；Job Object 负责递归回收，
                // CREATE_NEW_PROCESS_GROUP 作为兼容性兜底。
                // CREATE_NO_WINDOW 不可省：托盘是 DETACHED_PROCESS 起来的、没有控制台，
                // 连接器（host / api / 内核）又是控制台子系统程序，不加这个标志每个子进程
                // 都会弹出一个可见黑框。连接器的 stdio 本来就重定向到日志或空设备，不需要窗口。
                const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;

                // 让 Unix 的 killpg 只作用于当前连接器及其后代，不误伤宿主。
                command.process_group(0);
            }
        }
        let child = command.spawn()?;
        Ok(Box::new(child) as Box<dyn ManagedProcess>)
    }
}

/// 打开（必要时创建）追加写的日志文件。
fn open_append(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// 把一对输出目标摊成 `Stdio`。
///
/// `MergeIntoStdout` 对映 Python 的 `subprocess.STDOUT`：并入**子进程自己的 stdout**，因此
/// stderr 复用 stdout 已经打开的那个日志文件（复制一个句柄），而不是继承父进程的 stderr。
fn stdio_pair(stdout: &OutputTarget, stderr: &OutputTarget) -> std::io::Result<(Stdio, Stdio)> {
    let (out, out_file) = match stdout {
        OutputTarget::Null => (Stdio::null(), None),
        OutputTarget::Append(path) => {
            let file = open_append(path)?;
            (Stdio::from(file.try_clone()?), Some(file))
        }
        OutputTarget::MergeIntoStdout => (Stdio::inherit(), None),
    };
    let err = match stderr {
        OutputTarget::Null => Stdio::null(),
        OutputTarget::Append(path) => Stdio::from(open_append(path)?),
        OutputTarget::MergeIntoStdout => match out_file {
            Some(file) => Stdio::from(file),
            None => match stdout {
                OutputTarget::Null => Stdio::null(),
                _ => Stdio::inherit(),
            },
        },
    };
    Ok((out, err))
}
