use omnicrawl_controllers::subagents::forum::parse_forum_event;

use super::forum::{apply_forum_event, notify_notice, structural_facts};
use super::*;
/// 一个子任务从隔离区到公开结果的全过程：建工作树 → 跑子回合 → 收集产物 → 发事件。
///
/// `keep_full_text` 为真时把子 Agent 的收尾文本原样挂进结果的 `full_text`：
/// `/review` 这类宿主入口要自己解析结构化 JSON 报告，而公开的 `summary` 会按
/// `result_summary_chars` 截断，截断会直接把 JSON 打碎（与 Python `keep_full_text=True` 同义）。
///
/// `stream_conversation` 为真时子回合的过程文本与工具调用另发 `subagent.turn.text` /
/// `subagent.tool.*` 事件：宿主的子代理窗口靠这条流渲染，与「要不要完整结果」无关。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_task_in_isolation(
    runtime: &SubAgentRuntime,
    model_config: &KernelModelConfig,
    task: &PreparedTask,
    fork_messages: &[Value],
    conn: &Rc<RefCell<Conn>>,
    cancel: &CancelToken,
    workspace: &std::path::Path,
    keep_full_text: bool,
    stream_conversation: bool,
) -> Value {
    let view = task.view();
    if cancel.is_set() {
        return omnicrawl_controllers::subagents::coordinator::cancelled_payload(
            &view,
            "子任务已取消。",
        );
    }
    let session = if task.definition.isolation == "worktree" {
        match crate::worktree::create_session(workspace, &task.task_id, "HEAD", None) {
            Ok(session) => Some(session),
            Err(error) => {
                let result =
                    failure_payload(&view, "SUBAGENT_WORKTREE_ERROR", error.message(), None);
                return result;
            }
        }
    } else {
        None
    };
    let root = session
        .as_ref()
        .map(|session| session.worktree_path.to_string_lossy().to_string())
        .unwrap_or_else(|| workspace.to_string_lossy().to_string());
    let outcome = run_background_task(
        runtime,
        model_config,
        task,
        fork_messages,
        conn,
        cancel,
        Some(&root),
        stream_conversation,
    );
    // 产物先收：层级一要用 worktree 的真实改动清单，晚收就只能退回归属核对。
    let artifacts = session.as_ref().map(crate::worktree::collect_artifacts);
    let result = match outcome {
        Ok(execution) => {
            // 收尾尾块：先剥离再当结果正文，事件落到论坛上。解析失败只告警，
            // 「子代理没按格式交付」是质量问题，不是任务失败。
            let original = execution.final_text.clone();
            let (text, event) = parse_forum_event(&original);
            if event.is_none() && text.len() != original.len() {
                notify_notice(
                    conn,
                    "子代理的 <forum_event> 已剥离但内容无效（JSON 不合法、缺 evidence 或超限），按纯文本结果处理。",
                );
            }
            if let Some(event) = &event {
                let facts = structural_facts(conn, task, &artifacts, workspace);
                apply_forum_event(conn, task, event, &facts);
            }
            let execution = SubAgentExecution {
                final_text: text,
                ..execution
            };
            let mut result = runtime.completed_result(task, &execution);
            if keep_full_text {
                if let Some(object) = result.as_object_mut() {
                    object.insert("full_text".to_string(), Value::String(execution.final_text));
                }
            }
            result
        }
        Err((code, message)) if code == "SUBAGENT_CANCELLED" => {
            omnicrawl_controllers::subagents::coordinator::cancelled_payload(&view, &message)
        }
        Err((code, message)) => failure_payload(&view, &code, &message, None),
    };
    let result = match artifacts {
        Some(Ok(artifacts)) => attach_worktree_artifacts(result, &artifacts),
        Some(Err(error)) => attach_worktree_note(
            result,
            &format!("worktree 产物收集失败：{}", error.message()),
        ),
        None => result,
    };
    result
}

/// 把 worktree 产物摘要挂到子任务结果的 `artifacts` 上（与 Python 的 `[worktree]` 标记同义）。
fn attach_worktree_artifacts(mut result: Value, artifacts: &WorktreeArtifacts) -> Value {
    let lines = artifact_lines(Some(artifacts));
    if lines.is_empty() {
        return result;
    }
    if let Some(object) = result.as_object_mut() {
        let entry = json!({"type": "worktree", "content": lines.join("\n")});
        match object.get_mut("artifacts").and_then(Value::as_array_mut) {
            Some(items) => items.push(entry),
            None => {
                object.insert("artifacts".to_string(), Value::Array(vec![entry]));
            }
        }
    }
    result
}

/// 产物收集失败时留下可诊断的说明，不改动任务状态。
fn attach_worktree_note(mut result: Value, note: &str) -> Value {
    if let Some(object) = result.as_object_mut() {
        object.insert("worktree_note".to_string(), Value::String(note.to_string()));
    }
    result
}

/// `subagent_apply_worktree` / `subagent_discard_worktree`：把隔离改动写回主工作区或丢弃。
pub(crate) fn run_worktree_control(
    tool_name: &str,
    arguments: &Map<String, Value>,
) -> (bool, String) {
    let request = match worktree_control_request(tool_name, &Value::Object(arguments.clone())) {
        Ok(request) => request,
        Err((code, message)) => {
            return (false, json_result_text(&top_level_error(&code, &message)))
        }
    };
    match request {
        WorktreeControlRequest::Apply {
            key,
            strategy,
            cleanup,
        } => {
            let Some(session) = crate::worktree::find_session(&key, None) else {
                return (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_NOT_FOUND",
                        &format!("未找到 SubAgent worktree 会话：{key}"),
                    )),
                );
            };
            match crate::worktree::apply_to_main(&session, &strategy) {
                Ok(message) => {
                    if cleanup {
                        let _ = crate::worktree::cleanup_session(&session, true);
                    }
                    (
                        true,
                        json_result_text(&json!({
                            "applied": true,
                            "key": key,
                            "strategy": strategy,
                            "cleanup": cleanup,
                            "message": message,
                        })),
                    )
                }
                Err(error) => (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_MODEL_ERROR",
                        &format!("应用 worktree 失败：{}", error.message()),
                    )),
                ),
            }
        }
        WorktreeControlRequest::Discard {
            key,
            remove_branch,
            force,
        } => {
            let Some(session) = crate::worktree::find_session(&key, None) else {
                return (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_NOT_FOUND",
                        &format!("未找到 SubAgent worktree 会话：{key}"),
                    )),
                );
            };
            if !force {
                match crate::worktree::summarize_changes(&session) {
                    Ok(Some(changes)) => {
                        if let Some(reason) = discard_guard(changes) {
                            return (
                                false,
                                json_result_text(&top_level_error(
                                    "SUBAGENT_PERMISSION_DENIED",
                                    &reason,
                                )),
                            );
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        return (
                            false,
                            json_result_text(&top_level_error(
                                "SUBAGENT_MODEL_ERROR",
                                &format!(
                                    "worktree 变更检查失败（可传 force=true 强制丢弃）：{}",
                                    error.message()
                                ),
                            )),
                        )
                    }
                }
            }
            match crate::worktree::cleanup_session(&session, remove_branch) {
                Ok(()) => (
                    true,
                    json_result_text(&json!({
                        "discarded": true,
                        "key": key,
                        "remove_branch": remove_branch,
                        "force": force,
                        "message": format!("已清理 worktree 会话：{}", session.branch_name),
                    })),
                ),
                Err(error) => (
                    false,
                    json_result_text(&top_level_error(
                        "SUBAGENT_MODEL_ERROR",
                        &format!("清理 worktree 失败：{}", error.message()),
                    )),
                ),
            }
        }
    }
}
