use serde_json::{json, Value};

use super::model::looks_like_task_id;
use super::store::{clean_text, prepare_title};
use super::*;
// ===== 工具入口契约 =====
//
// 论坛有三层闸：`validate_forum_op`（动作白名单 + 字段形状，工具入口前）、`Forum::post` /
// `open_issue`（作者资格 + 上限 + 脱敏）、`Forum::transition`（R1–R4）。这里只做第一层，
// 不做任何写入；写入一律走第二、三层，避免「校验过了就先落库」的半成品。

/// 论坛动作；名字与工具参数里的 `action` 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForumOp {
    OpenThread,
    Dispatch,
    Finding,
    Fix,
    Review,
    Reject,
    Close,
    Assign,
    CloseThread,
    Read,
    RequestClose,
}

impl ForumOp {
    pub fn name(&self) -> &'static str {
        match self {
            Self::OpenThread => "open_thread",
            Self::Dispatch => "dispatch",
            Self::Finding => "finding",
            Self::Fix => "fix",
            Self::Review => "review",
            Self::Reject => "reject",
            Self::Close => "close",
            Self::Assign => "assign",
            Self::CloseThread => "close_thread",
            Self::Read => "read",
            Self::RequestClose => "request_close",
        }
    }

    /// 工具 `action` 到动作的映射；不认的字符串返回 `None`，由调用方报参数错。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "open_thread" => Some(Self::OpenThread),
            "dispatch" => Some(Self::Dispatch),
            "finding" => Some(Self::Finding),
            "fix" => Some(Self::Fix),
            "review" => Some(Self::Review),
            "reject" => Some(Self::Reject),
            "close" => Some(Self::Close),
            "assign" => Some(Self::Assign),
            "close_thread" => Some(Self::CloseThread),
            "read" => Some(Self::Read),
            "request_close" => Some(Self::RequestClose),
            _ => None,
        }
    }

    /// 每个动作允许的字段；多一个都拒，与 `subagent_run` 的参数风格一致。
    fn allowed_fields(&self) -> &'static [&'static str] {
        match self {
            Self::OpenThread => &["title"],
            Self::Dispatch => &["thread_id", "assignee", "reason", "issue_ids", "baseline"],
            Self::Finding => &["thread_id", "title", "body", "severity", "evidence"],
            Self::Fix => &["thread_id", "issue_id", "files", "verify"],
            Self::Review => &["issue_id", "verdict", "checked", "evidence"],
            Self::Reject => &["issue_id", "resolution"],
            Self::Close => &["issue_id", "resolution"],
            Self::Assign => &["issue_id", "assignee"],
            Self::CloseThread => &["thread_id", "status"],
            Self::Read => &["thread_id", "issue_id", "limit"],
            Self::RequestClose => &["issue_id", "verify"],
        }
    }

    fn moderator_only(&self) -> bool {
        matches!(
            self,
            Self::OpenThread
                | Self::Dispatch
                | Self::Review
                | Self::Reject
                | Self::Close
                | Self::Assign
                | Self::CloseThread
        )
    }

    fn executor_only(&self) -> bool {
        matches!(self, Self::Fix | Self::RequestClose)
    }
}

/// 工具入口前的纯校验：`None` 通过，否则稳定的 `(code, message)`。
pub fn validate_forum_op(op: &ForumOp, actor: &Actor, payload: &Value) -> Option<(String, String)> {
    match check_forum_op(op, actor, payload) {
        Ok(()) => None,
        Err(error) => Some(error.into_pair()),
    }
}

fn check_forum_op(op: &ForumOp, actor: &Actor, payload: &Value) -> Result<(), ForumError> {
    let Some(object) = payload.as_object() else {
        return Err(ForumError::argument(format!(
            "{} 的参数必须是对象。",
            op.name()
        )));
    };
    let mut unknown: Vec<String> = object
        .keys()
        .filter(|key| !op.allowed_fields().contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(ForumError::new(
            codes::PERMISSION_DENIED,
            format!("{} 不允许参数：{}。", op.name(), unknown.join(", ")),
        ));
    }
    if op.moderator_only() && !actor.is_moderator() {
        return Err(ForumError::not_moderator(op.name()));
    }
    if op.executor_only() && actor.is_moderator() {
        return Err(ForumError::new(
            codes::PERMISSION_DENIED,
            format!("{} 只能由执行方（子代理任务）调用。", op.name()),
        ));
    }

    match op {
        ForumOp::OpenThread => {
            prepare_title(&text_field(object, "title", "标题")?, false)?;
        }
        ForumOp::Dispatch => {
            text_field(object, "thread_id", "thread_id")?;
            let assignee = text_field(object, "assignee", "assignee")?;
            if !looks_like_task_id(&assignee) {
                return Err(ForumError::argument(format!(
                    "assignee 必须是任务号（task- + 12 位小写十六进制），收到：{assignee}。"
                )));
            }
            text_field(object, "reason", "reason（为什么是它、为什么不复用）")?;
            if optional_string_array(object, "issue_ids")?.is_empty() {
                return Err(ForumError::argument(
                    "dispatch 必须带 issue_ids（至少一张单），空派发没有意义。",
                ));
            }
            if let Some(baseline) = object.get("baseline") {
                if !baseline.is_null() {
                    Baseline::parse(baseline)?;
                }
            }
        }
        ForumOp::Finding => {
            text_field(object, "thread_id", "thread_id")?;
            prepare_title(&text_field(object, "title", "Issue 标题")?, true)?;
            text_field(object, "body", "Issue 正文")?;
            severity_field(object)?;
            evidence_field(object)?;
        }
        ForumOp::Fix => {
            text_field(object, "thread_id", "thread_id")?;
            text_field(object, "issue_id", "issue_id")?;
            string_array(object, "files", "files（改了哪些文件）")?;
            text_field(object, "verify", "verify（怎么验证的）")?;
        }
        ForumOp::Review => {
            let issue_id = text_field(object, "issue_id", "issue_id")?;
            let verdict_text = text_field(object, "verdict", "verdict")?;
            let verdict = Verdict::parse(&verdict_text)
                .ok_or_else(|| ForumError::argument("verdict 只能是 pass 或 reject。"))?;
            let checked = optional_string_array(object, "checked")?;
            let evidence = optional_string_array(object, "evidence")?;
            ReviewPayload {
                verdict,
                issue_id,
                checked,
                evidence,
            }
            .validate(1)?;
        }
        ForumOp::Reject => {
            text_field(object, "issue_id", "issue_id")?;
            text_field(object, "resolution", "resolution（拒单依据）")?;
        }
        ForumOp::Close => {
            text_field(object, "issue_id", "issue_id")?;
            text_field(object, "resolution", "resolution（关单依据）")?;
        }
        ForumOp::Assign => {
            text_field(object, "issue_id", "issue_id")?;
            let assignee = text_field(object, "assignee", "assignee")?;
            if !looks_like_task_id(&assignee) {
                return Err(ForumError::argument(format!(
                    "assignee 必须是任务号（task- + 12 位小写十六进制），收到：{assignee}。"
                )));
            }
        }
        ForumOp::CloseThread => {
            text_field(object, "thread_id", "thread_id")?;
            let status = text_field(object, "status", "status")?;
            let status = ThreadStatus::parse(&status)
                .ok_or_else(|| ForumError::argument("status 只能是 resolved 或 abandoned。"))?;
            if !status.is_closed() {
                return Err(ForumError::argument(
                    "status 只能是 resolved 或 abandoned。",
                ));
            }
        }
        ForumOp::Read => {
            let has_thread = object
                .get("thread_id")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty());
            let has_issue = object
                .get("issue_id")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty());
            if has_thread == has_issue {
                return Err(ForumError::argument(
                    "read 必须且只能给 thread_id 或 issue_id 之一。",
                ));
            }
            if let Some(limit) = object.get("limit") {
                let Some(limit) = limit.as_u64() else {
                    return Err(ForumError::argument("limit 必须是整数。"));
                };
                if !(1..=100).contains(&limit) {
                    return Err(ForumError::argument("limit 必须在 1..100。"));
                }
            }
        }
        ForumOp::RequestClose => {
            text_field(object, "issue_id", "issue_id")?;
            if object.contains_key("verify") {
                text_field(object, "verify", "verify（怎么验证的）")?;
            }
        }
    }
    Ok(())
}

fn text_field(
    object: &serde_json::Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<String, ForumError> {
    let text = object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if text.is_empty() {
        return Err(ForumError::argument(format!("{label} 不能为空。")));
    }
    Ok(text.to_string())
}

fn string_array(
    object: &serde_json::Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<Vec<String>, ForumError> {
    let value = object
        .get(key)
        .ok_or_else(|| ForumError::argument(format!("缺少 {label}。")))?;
    let items = value
        .as_array()
        .ok_or_else(|| ForumError::argument(format!("{label} 必须是数组。")))?;
    let mut out = Vec::new();
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| ForumError::argument(format!("{label} 的每一项都必须是字符串。")))?;
        let text = text.trim();
        if text.is_empty() {
            return Err(ForumError::argument(format!("{label} 里不能有空项。")));
        }
        out.push(text.to_string());
    }
    if out.is_empty() {
        return Err(ForumError::argument(format!("{label} 不能为空。")));
    }
    Ok(out)
}

fn optional_string_array(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, ForumError> {
    let Some(value) = object.get(key) else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let items = value
        .as_array()
        .ok_or_else(|| ForumError::argument(format!("{key} 必须是数组。")))?;
    let mut out = Vec::new();
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| ForumError::argument(format!("{key} 的每一项都必须是字符串。")))?;
        let text = text.trim();
        if text.is_empty() {
            return Err(ForumError::argument(format!("{key} 里不能有空项。")));
        }
        out.push(text.to_string());
    }
    Ok(out)
}

fn severity_field(object: &serde_json::Map<String, Value>) -> Result<u8, ForumError> {
    let Some(value) = object.get("severity") else {
        return Ok(2);
    };
    let Some(number) = value.as_u64() else {
        return Err(ForumError::argument("severity 必须是 0..3 的整数。"));
    };
    if number > 3 {
        return Err(ForumError::argument(format!(
            "severity 必须是 0..3，收到 {number}。"
        )));
    }
    Ok(number as u8)
}

pub(super) fn evidence_field(
    object: &serde_json::Map<String, Value>,
) -> Result<Evidence, ForumError> {
    let value = object
        .get("evidence")
        .ok_or_else(ForumError::evidence_required)?;
    let evidence = value
        .as_object()
        .ok_or_else(|| ForumError::argument("evidence 必须是对象。"))?;
    let mut unknown: Vec<String> = evidence
        .keys()
        .filter(|key| !["code_location", "command", "detail"].contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(ForumError::argument(format!(
            "evidence 不允许字段：{}。",
            unknown.join(", ")
        )));
    }
    let parsed = Evidence {
        code_location: evidence
            .get("code_location")
            .and_then(Value::as_str)
            .map(|text| clean_text(text, 200))
            .filter(|text| !text.is_empty()),
        command: evidence
            .get("command")
            .and_then(Value::as_str)
            .map(|text| clean_text(text, 400))
            .filter(|text| !text.is_empty()),
        detail: evidence
            .get("detail")
            .and_then(Value::as_str)
            .map(|text| clean_text(text, 400))
            .filter(|text| !text.is_empty()),
    };
    if !parsed.is_actionable() {
        return Err(ForumError::evidence_required());
    }
    Ok(parsed)
}

// ===== 动作执行 =====
//
// 工具层只做两件事：把 `action` 映射成 `ForumOp`，再 `validate_forum_op` + `apply`。
// 语义全留在这里，宿主不重复判权限、不自己拼 JSON。

pub(super) fn required_str(payload: &Value, key: &str) -> Result<String, ForumError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ForumError::argument(format!("缺少 {key}。")))
}

/// 可选字符串数组：缺失、null 或非数组都当空，交给下游按业务判必填。
pub(super) fn str_list(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

impl Forum {
    /// 执行一个已通过 `validate_forum_op` 的动作。
    ///
    /// `owner_agent` 只用于 `open_thread` 记发起方；其余动作从 Issue 反查 Thread。
    pub fn apply(
        &self,
        actor: &Actor,
        op: ForumOp,
        payload: &Value,
        owner_agent: &str,
    ) -> Result<Value, ForumError> {
        self.apply_with_baseline_policy(actor, op, payload, owner_agent, BaselinePolicy::Optional)
    }

    /// 同 `apply`，但 dispatch 的基线要求由调用方按工作区模式决定：
    /// shared 必须带 baseline，worktree 可以空（隔离树本身就是基线）。
    pub fn apply_with_baseline_policy(
        &self,
        actor: &Actor,
        op: ForumOp,
        payload: &Value,
        owner_agent: &str,
        baseline_policy: BaselinePolicy,
    ) -> Result<Value, ForumError> {
        match op {
            ForumOp::OpenThread => {
                let title = required_str(payload, "title")?;
                let thread_id = self.open_thread(actor, &title, owner_agent)?;
                Ok(json!({"ok": true, "thread_id": thread_id}))
            }
            ForumOp::Dispatch => {
                let thread_id = required_str(payload, "thread_id")?;
                let dispatch = DispatchPayload::parse(payload)?;
                if dispatch.baseline.is_none() && baseline_policy == BaselinePolicy::Required {
                    return Err(ForumError::new(
                        codes::BASELINE_REQUIRED,
                        "shared 工作区派发必须带 baseline（head + dirty）：没有基线，事后无法判断是谁改的。",
                    ));
                }
                let issue_ids = dispatch.issue_ids.clone();
                // 先验完再落 dispatch 帖：跨 Thread、幽灵单、终态单都不该留下一条
                // 「看起来派出去了」的时间线。已指派/已修复的单仍按重复派发跳过。
                let thread = self
                    .thread(&thread_id)
                    .ok_or_else(|| ForumError::thread_not_found(&thread_id))?;
                for issue_id in &issue_ids {
                    let issue = self
                        .issue(issue_id)
                        .ok_or_else(|| ForumError::issue_not_found(issue_id))?;
                    if issue.thread_id != thread.id {
                        return Err(ForumError::new(
                            codes::THREAD_MISMATCH,
                            format!(
                                "{} 属于 {}，不能在 {} 的 dispatch 里指派；跨 Thread 请先转帖。",
                                issue_id, issue.thread_id, thread.id
                            ),
                        ));
                    }
                    if issue.status.is_terminal() {
                        return Err(ForumError::new(
                            codes::ISSUE_TERMINAL,
                            format!(
                                "{} 已经是 {}，不能再派发。",
                                issue_id,
                                issue.status.as_str()
                            ),
                        ));
                    }
                }
                let post_id = self.post_dispatch(actor, &thread_id, &dispatch)?;
                let mut assigned = Vec::new();
                for issue_id in &issue_ids {
                    let open = self
                        .issue(issue_id)
                        .is_some_and(|issue| issue.status == IssueStatus::Open);
                    if !open {
                        continue;
                    }
                    self.transition(
                        actor,
                        issue_id,
                        Transition::new(IssueStatus::Assigned).assignee(&dispatch.assignee),
                    )?;
                    assigned.push(issue_id.clone());
                }
                Ok(json!({
                    "ok": true,
                    "post_id": post_id,
                    "assigned": assigned,
                }))
            }
            ForumOp::Finding => {
                let thread_id = required_str(payload, "thread_id")?;
                let title = required_str(payload, "title")?;
                let body = required_str(payload, "body")?;
                let severity = payload
                    .get("severity")
                    .and_then(Value::as_u64)
                    .unwrap_or(2)
                    .min(3) as u8;
                let evidence = evidence_field(
                    payload
                        .as_object()
                        .ok_or_else(|| ForumError::argument("参数必须是对象。"))?,
                )?;
                let issue_id = self.open_issue(
                    actor,
                    &thread_id,
                    NewIssue {
                        title: &title,
                        body: &body,
                        severity,
                        evidence,
                        required_checks: None,
                    },
                )?;
                // Issue 是事实，finding 帖只是时间线：写失败不回滚开单，但要把错误交出去。
                self.post(
                    actor,
                    &thread_id,
                    PostKind::Finding,
                    &body,
                    std::slice::from_ref(&issue_id),
                )?;
                Ok(json!({"ok": true, "issue_id": issue_id}))
            }
            ForumOp::Review => {
                let issue_id = required_str(payload, "issue_id")?;
                let verdict = required_str(payload, "verdict")?;
                let checked = str_list(payload, "checked");
                let evidence = str_list(payload, "evidence");
                let issue = self
                    .issue(&issue_id)
                    .ok_or_else(|| ForumError::issue_not_found(&issue_id))?;
                // review 只审「已交修复、等核」的单；别的状态先推进到待审再审，避免
                // 一条 pass 帖被用来给还没修的单背书。
                if issue.status != IssueStatus::FixedPendingReview {
                    return Err(ForumError::new(
                        codes::REVIEW_STATE_INVALID,
                        format!(
                            "{} 当前是 {}，只有 fixed_pending_review 才能发 review。",
                            issue_id,
                            issue.status.as_str()
                        ),
                    ));
                }
                let body_value = json!({
                    "verdict": verdict,
                    "issue_id": issue_id,
                    "checked": checked,
                    "evidence": evidence,
                });
                // 坏 review 帖不应先落库再在关单时才炸：入口就按 Issue 的要求校验。
                let review = validate_review_post(&body_value, issue.required_checks)?;
                let body = body_value.to_string();
                let post_id = self.post(
                    actor,
                    &issue.thread_id,
                    PostKind::Review,
                    &body,
                    std::slice::from_ref(&issue_id),
                )?;
                // reject 必须把单退回 fixing，否则它永远停在待审，主代理只能「放水」
                // 给 pass 或把它挂死；这是审核闭环的出口。
                let status = if review.verdict == Verdict::Reject {
                    self.transition(actor, &issue_id, Transition::new(IssueStatus::Fixing))?
                } else {
                    issue.status
                };
                Ok(json!({
                    "ok": true,
                    "post_id": post_id,
                    "issue_id": issue_id,
                    "status": status.as_str()
                }))
            }
            ForumOp::Reject => {
                let issue_id = required_str(payload, "issue_id")?;
                let resolution = required_str(payload, "resolution")?;
                let status = self.transition(
                    actor,
                    &issue_id,
                    Transition::new(IssueStatus::Rejected).note(&resolution),
                )?;
                Ok(json!({"ok": true, "issue_id": issue_id, "status": status.as_str()}))
            }
            ForumOp::Close => {
                let issue_id = required_str(payload, "issue_id")?;
                let resolution = required_str(payload, "resolution")?;
                // 关单前至少确认 fix 帖存在且归属正确；范围与定位在 fix 入口已经卡过。
                if let Some((_code, detail)) =
                    self.structural_violation(&issue_id, &DiffFacts::unknown())
                {
                    return Err(ForumError::new(codes::FIX_POST_REQUIRED, detail));
                }
                let status = self.transition(
                    actor,
                    &issue_id,
                    Transition::new(IssueStatus::Closed).note(&resolution),
                )?;
                Ok(json!({"ok": true, "issue_id": issue_id, "status": status.as_str()}))
            }
            ForumOp::Assign => {
                let issue_id = required_str(payload, "issue_id")?;
                let assignee = required_str(payload, "assignee")?;
                let status = self.transition(
                    actor,
                    &issue_id,
                    Transition::new(IssueStatus::Assigned).assignee(&assignee),
                )?;
                Ok(json!({"ok": true, "issue_id": issue_id, "status": status.as_str()}))
            }
            ForumOp::CloseThread => {
                let thread_id = required_str(payload, "thread_id")?;
                let status_text = required_str(payload, "status")?;
                let status = ThreadStatus::parse(&status_text)
                    .ok_or_else(|| ForumError::argument("status 只能是 resolved 或 abandoned。"))?;
                self.close_thread(actor, &thread_id, status)?;
                Ok(json!({
                    "ok": true,
                    "thread_id": thread_id,
                    "status": status.as_str()
                }))
            }
            ForumOp::Read => {
                let limit = payload
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(20)
                    .clamp(1, 100) as usize;
                if let Some(thread_id) = payload
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    let detail = self
                        .thread_detail(thread_id, limit)
                        .ok_or_else(|| ForumError::thread_not_found(thread_id))?;
                    Ok(json!({"ok": true, "thread": detail}))
                } else {
                    let issue_id = required_str(payload, "issue_id")?;
                    let detail = self
                        .issue_detail(&issue_id)
                        .ok_or_else(|| ForumError::issue_not_found(&issue_id))?;
                    Ok(json!({"ok": true, "issue": detail}))
                }
            }
            ForumOp::Fix | ForumOp::RequestClose => Err(ForumError::new(
                codes::PERMISSION_DENIED,
                "fix / request_close 只能由子代理在收尾的 forum_event 里提交，不能经工具直写。",
            )),
        }
    }
}
