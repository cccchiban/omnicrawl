use serde_json::Value;

use super::ops::evidence_field;
use super::store::clamp_chars;
use super::*;
// ===== 收尾尾块：`<forum_event>` =====
//
// 子代理没有回主代理的通道，收尾只能回文本。结构化交付因此挂在正文末尾的一个块里，
// 由宿主解析后剥离：任务结果正文保持干净，论坛拿到该拿的写入。
//
// 三个硬约束：只认 `<forum_event>` 包裹块（review 角色本身就输出裸 JSON）；块必须在
// 正文末尾（否则可能是引用）；条数封顶（findings ≤ 4、fix ≤ 1、request_close ≤ 4）。

/// 一条发现：与 `open_issue` 的入参同形，但全为拥有型字段，便于跨线程传递。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForumFinding {
    pub title: String,
    pub body: String,
    pub severity: u8,
    pub evidence: Evidence,
}

/// 一次修复交付：改了什么文件、怎么验证的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForumFix {
    pub issue_id: String,
    pub files: Vec<String>,
    pub verify: String,
}

/// 执行方对某张单提出「不修」：必须有原因，主代理可复核后重新开单。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForumWontfix {
    pub issue_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForumEvent {
    pub findings: Vec<ForumFinding>,
    pub fix: Option<ForumFix>,
    /// 执行方说明「不可复现/越界」，对应状态图的 assigned → wontfix。
    pub wontfix: Option<ForumWontfix>,
    pub request_close: Vec<String>,
}

/// 上限；超限整块丢弃，不做部分采纳。
pub const MAX_EVENT_FINDINGS: usize = 4;
pub const MAX_EVENT_CLOSE_REQUESTS: usize = 4;

/// 解析正文末尾的 `<forum_event>`：返回（剥离后的正文，事件）。
///
/// 只要块结构成立就剥离，哪怕 JSON 不合法——留着让主代理读到一段坏 JSON 没有意义。
/// 结构不成立（没有闭合、块不在末尾）时原样返回，调用方按纯文本处理。
pub fn parse_forum_event(text: &str) -> (String, Option<ForumEvent>) {
    let Some(start) = text.rfind("<forum_event>") else {
        return (text.to_string(), None);
    };
    let Some(close_rel) = text[start..].find("</forum_event>") else {
        return (text.to_string(), None);
    };
    let close = start + close_rel + "</forum_event>".len();
    if !text[close..].trim().is_empty() {
        return (text.to_string(), None);
    }
    let body = &text[start + "<forum_event>".len()..start + close_rel];
    let stripped = text[..start].trim_end().to_string();
    let Ok(value) = serde_json::from_str::<Value>(body.trim()) else {
        return (stripped, None);
    };
    (stripped, event_from_value(&value))
}

fn event_from_value(value: &Value) -> Option<ForumEvent> {
    let object = value.as_object()?;
    let mut event = ForumEvent::default();
    if let Some(items) = object.get("findings").and_then(Value::as_array) {
        if items.len() > MAX_EVENT_FINDINGS {
            return None;
        }
        for item in items {
            let finding = item.as_object()?;
            let title = finding.get("title")?.as_str()?.trim().to_string();
            let body = finding.get("body")?.as_str()?.trim().to_string();
            if title.is_empty() || body.is_empty() {
                return None;
            }
            let severity = finding
                .get("severity")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .min(3) as u8;
            let evidence = evidence_field(finding.get("evidence")?.as_object()?).ok()?;
            event.findings.push(ForumFinding {
                title,
                body,
                severity,
                evidence,
            });
        }
    }
    if let Some(fix) = object.get("fix") {
        let fix = fix.as_object()?;
        let issue_id = fix.get("issue_id")?.as_str()?.trim().to_string();
        if issue_id.is_empty() {
            return None;
        }
        let verify = fix
            .get("verify")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let files = fix
            .get("files")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|item| clamp_chars(item.trim(), 200))
                    .filter(|item| !item.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        event.fix = Some(ForumFix {
            issue_id,
            files,
            verify,
        });
    }
    if let Some(wontfix) = object.get("wontfix") {
        let wontfix = wontfix.as_object()?;
        let issue_id = wontfix.get("issue_id")?.as_str()?.trim().to_string();
        let reason = wontfix
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if issue_id.is_empty() || reason.is_empty() {
            return None;
        }
        event.wontfix = Some(ForumWontfix { issue_id, reason });
    }
    if let Some(items) = object.get("request_close").and_then(Value::as_array) {
        if items.len() > MAX_EVENT_CLOSE_REQUESTS {
            return None;
        }
        for item in items {
            let issue_id = item.as_str()?.trim().to_string();
            if issue_id.is_empty() {
                return None;
            }
            event.request_close.push(issue_id);
        }
    }
    if event.findings.is_empty()
        && event.fix.is_none()
        && event.wontfix.is_none()
        && event.request_close.is_empty()
    {
        return None;
    }
    Some(event)
}

impl Forum {
    /// 把一个收尾事件落到论坛上；逐条收集结果说明，单条失败不影响其余条目。
    ///
    /// 这里不做权限判断——`post` / `open_issue` / `transition` 各层自己会挡，
    /// 挡下来的原因原样进 `notes`，由宿主转成事件让主代理看见。
    ///
    /// 没有 diff 事实时只核对 fix 帖归属（兼容旧调用点）；宿主应优先调用
    /// [`Forum::apply_event_with_facts`]，否则范围与定位两层不会被检查。
    pub fn apply_event(&self, actor: &Actor, thread_id: &str, event: &ForumEvent) -> Vec<String> {
        self.apply_event_with_facts(actor, thread_id, event, &DiffFacts::unknown())
    }

    /// 带 diff 事实的收尾事件：fix / request_close 先过层级一，再进待审。
    ///
    /// 结构核对不过时保留 fix 帖与 `fixing` 状态，只把违规码写进说明：
    /// 帖子本身是证据，不能因为不合规就丢掉；主代理看到说明后决定退回还是补派。
    pub fn apply_event_with_facts(
        &self,
        actor: &Actor,
        thread_id: &str,
        event: &ForumEvent,
        facts: &DiffFacts,
    ) -> Vec<String> {
        let mut notes = Vec::new();
        for finding in &event.findings {
            let new = NewIssue {
                title: &finding.title,
                body: &finding.body,
                severity: finding.severity,
                evidence: finding.evidence.clone(),
                required_checks: None,
            };
            match self.open_issue(actor, thread_id, new) {
                Ok(issue_id) => notes.push(format!("开单 {issue_id}：{}", finding.title)),
                Err(error) => {
                    notes.push(format!("开单失败（{}）：{}", error.code(), error.message()))
                }
            }
        }
        if let Some(fix) = &event.fix {
            let mut body = String::new();
            if !fix.files.is_empty() {
                body.push_str(&format!("改动文件：{}\n", fix.files.join(", ")));
            }
            body.push_str(if fix.verify.is_empty() {
                "（未声明验证方式）"
            } else {
                &fix.verify
            });
            match self.post_with_files(
                actor,
                thread_id,
                PostKind::Fix,
                &body,
                std::slice::from_ref(&fix.issue_id),
                &fix.files,
            ) {
                Ok(post_id) => {
                    notes.push(format!("修复帖 {post_id}（{}）", fix.issue_id));
                    // 指派后还没动手的单要先进入 fixing，才有资格请求关闭（R2）。
                    let _ =
                        self.transition(actor, &fix.issue_id, Transition::new(IssueStatus::Fixing));
                    if let Some((code, detail)) = self.structural_violation(&fix.issue_id, facts) {
                        notes.push(format!(
                            "{} 结构核对未过（{}）：{}；停在 fixing，可用 assign 改派新任务。",
                            fix.issue_id, code, detail
                        ));
                    } else {
                        match self.transition(
                            actor,
                            &fix.issue_id,
                            Transition::new(IssueStatus::FixedPendingReview),
                        ) {
                            Ok(status) => {
                                notes.push(format!("{} → {}", fix.issue_id, status.as_str()))
                            }
                            Err(error) => notes.push(format!(
                                "{} 状态迁移失败（{}）：{}",
                                fix.issue_id,
                                error.code(),
                                error.message()
                            )),
                        }
                    }
                }
                Err(error) => notes.push(format!(
                    "修复帖失败（{}）：{}",
                    error.code(),
                    error.message()
                )),
            }
        }
        if let Some(wontfix) = &event.wontfix {
            match self.transition(
                actor,
                &wontfix.issue_id,
                Transition::new(IssueStatus::Wontfix).note(&wontfix.reason),
            ) {
                Ok(status) => notes.push(format!("{} → {}", wontfix.issue_id, status.as_str())),
                Err(error) => notes.push(format!(
                    "{} 提 wontfix 失败（{}）：{}",
                    wontfix.issue_id,
                    error.code(),
                    error.message()
                )),
            }
        }
        for issue_id in &event.request_close {
            if let Some((code, detail)) = self.structural_violation(issue_id, facts) {
                notes.push(format!("{issue_id} 请求关闭失败（{code}）：{detail}"));
                continue;
            }
            match self.transition(
                actor,
                issue_id,
                Transition::new(IssueStatus::FixedPendingReview),
            ) {
                Ok(status) => notes.push(format!("{issue_id} → {}", status.as_str())),
                Err(error) => notes.push(format!(
                    "{issue_id} 请求关闭失败（{}）：{}",
                    error.code(),
                    error.message()
                )),
            }
        }
        notes
    }

    /// 层级一的入口：取当前 Issue 与它的 fix 帖，返回第一条违规。
    pub(super) fn structural_violation(
        &self,
        issue_id: &str,
        facts: &DiffFacts,
    ) -> Option<(String, String)> {
        let issue = self.issue(issue_id)?;
        let thread = self.thread(&issue.thread_id)?;
        let assignee = issue.assignee.clone().unwrap_or_default();
        let fix_post = thread.fix_post_for(issue_id, &assignee);
        structural_check(&issue, fix_post, facts)
            .into_iter()
            .next()
            .map(|violation| (violation.code.to_string(), violation.detail))
    }
}
