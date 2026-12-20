use super::*;
/// `verify_command`：按工作区检查表跑固定 argv。
///
/// 这是 `verify` 角色唯一的执行入口。argv 全部来自 `verify.rs` 的表，模型只能选
/// 标识与更短超时，不能塞命令文本；cwd 固定在工作区根（Rust 仓库落在 `rust/`）。
pub(crate) fn run_verify_command(
    conn: &Rc<RefCell<Conn>>,
    arguments: &Map<String, Value>,
    workspace_root: Option<&str>,
) -> (bool, String) {
    use omnicrawl_controllers::subagents::verify::parse_verify_arguments_for;
    let runtime = match conn.borrow().subagent_runtime(workspace_root) {
        Ok(runtime) => runtime,
        Err(detail) => {
            return (
                false,
                json_result_text(&top_level_error("SUBAGENT_DISABLED", &detail)),
            )
        }
    };
    let value = Value::Object(arguments.clone());
    let (check, timeout) = match parse_verify_arguments_for(
        runtime.workspace_kind,
        &value,
        "python3",
        runtime.config.verify_command_timeout_seconds,
    ) {
        Ok(parsed) => parsed,
        Err(error) => {
            return (
                false,
                json_result_text(&top_level_error("VERIFY_ARGUMENT_INVALID", error.message())),
            )
        }
    };
    let cwd = runtime.workspace_kind.command_root(&runtime.workspace_root);
    let outcome = match run_fixed_command(&check.argv, &cwd, timeout) {
        Ok(outcome) => outcome,
        Err(detail) => {
            return (
                false,
                json_result_text(&top_level_error("VERIFY_EXEC_FAILED", &detail)),
            )
        }
    };
    let ok = !outcome.timed_out && outcome.exit_code == Some(0);
    let result = json!({
        "ok": ok,
        "check": check.identifier,
        "label": check.label,
        "exit_code": outcome.exit_code,
        "timed_out": outcome.timed_out,
        "stdout": outcome.stdout,
        "stderr": outcome.stderr,
    });
    (ok, json_result_text(&result))
}

pub(super) struct FixedCommandOutcome {
    pub(super) exit_code: Option<i32>,
    pub(super) timed_out: bool,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

/// 跑一条固定 argv：并发收 stdout/stderr，按秒级超时强杀，输出只留尾部。
pub(super) fn run_fixed_command(
    argv: &[String],
    cwd: &std::path::Path,
    timeout_seconds: i64,
) -> Result<FixedCommandOutcome, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let Some((program, args)) = argv.split_first() else {
        return Err("检查表里的命令为空。".to_string());
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 不弹控制台窗口：内核可能以 GUI 形态运行。
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动 {program} 失败：{error}"))?;
    let stdout = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    });
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_seconds.max(1) as u64);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().ok();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(error) => return Err(format!("等待 {program} 失败：{error}")),
        }
    };
    let stdout = stdout
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    let stderr = stderr
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    Ok(FixedCommandOutcome {
        exit_code: status.and_then(|status| status.code()),
        timed_out,
        stdout: tail_chars(&stdout, 4000),
        stderr: tail_chars(&stderr, 4000),
    })
}

/// 只留尾部：失败信息通常在最后，前面几万行对模型没价值。
pub(super) fn tail_chars(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let tail: String = chars[chars.len() - limit..].iter().collect();
    format!("…（前 {} 字符已省略）\n{tail}", chars.len() - limit)
}
