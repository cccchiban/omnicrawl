//! `/review`：派生评审子 Agent、把报告落到运行事件流，再注入内核上下文。
//!
//! 与 TUI 的两段式同源：先 `subagent.run`（等它跑完，返回未截断的收尾文本），再用
//! `session.append` 以 assistant 身份把渲染后的报告写回会话，下一轮请求可见。
//!
//! 这里是少数「回合外的内核往返」：`request_value` 在等响应期间照常把子 Agent 的
//! `tool.batch` 请求服务掉，因此不能与回合线程抢同一把锁——调用方自己在独立线程里跑，
//! 主线程的 `start_run` 会因 `runner` 被占而正常排队。

use super::*;
use omnicrawl_commands::slash::{
    build_review_task_prompt, format_review_report, REVIEW_TASK_DESCRIPTION,
};
use std::process::Command as ProcessCommand;

impl AgentService {
    /// 评审前置检查：返回阻止评审的原因，可评审时返回 `None`。
    ///
    /// 界面在执行前先问一次，能立刻回一句「工作区没有未提交改动，无需评审」，
    /// 而不是起一个后台回合再失败。
    pub fn review_precheck(&self, scope: &str) -> Option<String> {
        review_precondition(&self.workspace_root(), scope.trim())
    }

    /// 受理一次代码评审：立刻返回待办视图，评审在后台线程里跑。
    pub fn start_review(self: &Arc<Self>, scope: &str) -> Result<RunRecord, ApiError> {
        self.ensure_mutation_allowed()?;
        let scope = scope.trim().to_string();
        if let Some(message) = review_precondition(&self.workspace_root(), &scope) {
            return Err(ApiError::bad_request("REVIEW_UNAVAILABLE", message));
        }
        let prompt = if scope.is_empty() {
            "/review".to_string()
        } else {
            format!("/review {scope}")
        };
        let record = self
            .store
            .create(&random_id(), &prompt, &self.current_session_id())
            .map_err(|error| error.to_api_error())?;
        let run_id = record.run_id.clone();
        let service = Arc::clone(self);
        thread::spawn(move || service.execute_review(&run_id, &scope));
        Ok(record)
    }

    fn execute_review(self: Arc<Self>, run_id: &str, scope: &str) {
        let _ = self.store.set_status(run_id, RunStatus::Running);
        let _ = self.store.append_event(
            run_id,
            "run.started",
            json!({"run_id": run_id, "session_id": self.current_session_id()}),
        );
        let outcome = {
            let mut guard = match self.runner.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            match guard.as_mut() {
                Some(runner) => {
                    let mut sink = |event: HostEvent| self.publish(run_id, event);
                    match runner.request_value(
                        Command::SubagentRun(SubagentRunParams {
                            agent_type: "review".to_string(),
                            description: REVIEW_TASK_DESCRIPTION.to_string(),
                            prompt: build_review_task_prompt(scope),
                        }),
                        "评审",
                        &mut sink,
                    ) {
                        Ok(value) => {
                            let raw = value
                                .get("output")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let report = format_review_report(raw);
                            // 报告先注入上下文，再把同一份文本交回运行事件流：
                            // 注入失败不影响用户看到评审结论。
                            let injected = runner.request_value(
                                Command::SessionAppend(SessionAppendParams {
                                    role: "assistant".to_string(),
                                    content: report.clone(),
                                }),
                                "评审报告注入",
                                &mut sink,
                            );
                            Ok((report, injected.ok()))
                        }
                        Err(message) => Err(message),
                    }
                }
                None => Err("内核未就绪，无法启动评审。".to_string()),
            }
        };

        match outcome {
            Ok((report, injected)) => {
                let _ = self.store.append_event(
                    run_id,
                    "assistant.delta",
                    json!({"delta": report}),
                );
                let note = match injected {
                    Some(value)
                        if value
                            .get("appended")
                            .and_then(Value::as_bool)
                            .unwrap_or(false) =>
                    {
                        "已把评审报告注入上下文，下一轮请求可见。"
                    }
                    _ => "评审报告未注入上下文（内容为空或写入失败）。",
                };
                let _ = self.store.append_event(
                    run_id,
                    "status.changed",
                    json!({"message": note}),
                );
                let _ = self.store.finish(run_id, RunStatus::Completed, &report, "");
                let _ = self.store.append_event(
                    run_id,
                    "run.completed",
                    json!({"run_id": run_id, "result": report}),
                );
            }
            Err(error) => {
                eprintln!("[api] review {run_id} 失败：{error}");
                let message = format!("评审失败：{error}");
                let _ = self.store.finish(run_id, RunStatus::Failed, "", &message);
                let _ = self.store.append_event(
                    run_id,
                    "run.failed",
                    json!({"run_id": run_id, "message": message}),
                );
            }
        }
    }
}

/// 评审前置检查：与 `omnicrawl_commands::slash::review::check_review_preconditions` 同口径。
///
/// 那里要一个 `CommandAgent`，API 侧没有那层抽象，直接用 `git` 走同样的两条判定。
fn review_precondition(workspace: &Path, scope: &str) -> Option<String> {
    let run_git = |args: &[&str]| -> Option<(i32, String)> {
        #[cfg(windows)]
        let mut command = {
            use std::os::windows::process::CommandExt;
            /// `git` 是控制台程序；宿主由托盘/桌面拉起时没有控制台，不加标志会弹黑框。
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut command = ProcessCommand::new("git");
            command.creation_flags(CREATE_NO_WINDOW);
            command
        };
        #[cfg(not(windows))]
        let mut command = ProcessCommand::new("git");
        let output = command
            .args(args)
            .current_dir(workspace)
            .output()
            .ok()?;
        Some((
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).to_string(),
        ))
    };
    let Some((code, stdout)) = run_git(&["rev-parse", "--is-inside-work-tree"]) else {
        return Some("未找到 git 可执行文件，请确认 Git 已安装。".to_string());
    };
    if code != 0 || stdout.trim() != "true" {
        return Some("当前工作区不是 git 仓库，无法评审。".to_string());
    }
    if !scope.is_empty() {
        let Some((code, _)) = run_git(&["rev-parse", "--verify", "HEAD"]) else {
            return Some("未找到 git 可执行文件，请确认 Git 已安装。".to_string());
        };
        return (code != 0).then(|| "当前仓库还没有任何提交，无法按指定范围评审。".to_string());
    }
    let Some((code, stdout)) = run_git(&["status", "--porcelain"]) else {
        return Some("未找到 git 可执行文件，请确认 Git 已安装。".to_string());
    };
    if code != 0 {
        return Some("无法读取 git 工作区状态，无法评审。".to_string());
    }
    stdout
        .trim()
        .is_empty()
        .then(|| "工作区没有未提交改动，无需评审。".to_string())
}
