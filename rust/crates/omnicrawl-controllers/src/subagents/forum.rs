//! 子代理协作论坛：Thread / Post / Issue 的内存事实面。
//!
//! 对应设计 `designs/subagent_forum_design.md`。落点与文档不同：论坛**不进** `tasks.rs`
//! （那里只认任务，不持有 Session、角色身份与 diff 基线），由宿主与 `SubAgentTaskManager`
//! 并列持有、同生命周期（默认 60 分钟保留期，不落盘）。
//!
//! 三条硬规则在这里机制化，而不是靠提示词：
//!
//! - **执行方不能自己关单**：`closed` 只接受主代理，且必须先有 `verdict: pass` 的 review 帖；
//! - **核对不通过只能退回**：`fixed_pending_review → fixing` 保留 Issue 与全部帖子；
//! - **一切文本入库前脱敏**：`redact_sensitive_text`，因为论坛正文会被注入回双方上下文。
//!
//! 设计文档 R1 写「只有 reporter 或主代理能 closed / rejected / wontfix」，状态图却写
//! 「assigned → wontfix 由执行方发起」。这里按状态图实现：执行方可以提 `wontfix`（必须
//! 给原因），但它不是终点——主代理复核后可 `wontfix → open` 重新开。`closed` 与
//! `rejected` 始终只在主代理手里，与 R1 的意图一致。

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use omnicrawl_session::redaction::redact_sensitive_text;

/// 单个 Thread 的帖子上限；到顶由主代理拆新 Thread，不静默截断。
pub const MAX_POSTS_PER_THREAD: usize = 64;
/// 单个 Thread 的 Issue 上限。
pub const MAX_ISSUES_PER_THREAD: usize = 32;
/// 单个 Thread 同时活动的子代理数上限（由调度层读取，论坛只提供常量）。
pub const MAX_ACTIVE_PER_THREAD: usize = 4;
/// Issue 标题字符上限。
pub const MAX_ISSUE_TITLE_CHARS: usize = 80;
/// 帖文正文与 Issue 正文的字符上限（脱敏后计算）。
pub const MAX_BODY_CHARS: usize = 4000;
/// 注入与快照的字符预算：与 `RESULT_SUMMARY_CHARS = 6000` 同量级。
pub const THREAD_SUMMARY_CHARS: usize = 4000;

/// 稳定错误码。上层按 `code` 分支，不解析文案。
pub mod codes {
    pub const ARGUMENT_INVALID: &str = "FORUM_ARGUMENT_INVALID";
    pub const PERMISSION_DENIED: &str = "FORUM_PERMISSION_DENIED";
    pub const NOT_MODERATOR: &str = "FORUM_NOT_MODERATOR";
    pub const NOT_ASSIGNEE: &str = "FORUM_NOT_ASSIGNEE";
    pub const CLOSE_FORBIDDEN: &str = "FORUM_CLOSE_FORBIDDEN";
    pub const THREAD_NOT_FOUND: &str = "FORUM_THREAD_NOT_FOUND";
    pub const THREAD_CLOSED: &str = "FORUM_THREAD_CLOSED";
    pub const THREAD_HAS_OPEN_ISSUES: &str = "FORUM_THREAD_HAS_OPEN_ISSUES";
    pub const ISSUE_NOT_FOUND: &str = "FORUM_ISSUE_NOT_FOUND";
    pub const ISSUE_TERMINAL: &str = "FORUM_ISSUE_TERMINAL";
    pub const TRANSITION_INVALID: &str = "FORUM_TRANSITION_INVALID";
    pub const EVIDENCE_REQUIRED: &str = "FORUM_EVIDENCE_REQUIRED";
    pub const FIX_POST_REQUIRED: &str = "FORUM_FIX_POST_REQUIRED";
    pub const REVIEW_REQUIRED: &str = "FORUM_REVIEW_REQUIRED";
    pub const REVIEW_CHECKED_MISSING: &str = "FORUM_REVIEW_CHECKED_MISSING";
    pub const REVIEW_CHECKED_INSUFFICIENT: &str = "FORUM_REVIEW_CHECKED_INSUFFICIENT";
    pub const REVIEW_STATE_INVALID: &str = "FORUM_REVIEW_STATE_INVALID";
    pub const THREAD_MISMATCH: &str = "FORUM_THREAD_MISMATCH";
    pub const ASSIGNEE_NOT_FOUND: &str = "FORUM_ASSIGNEE_NOT_FOUND";
    pub const RESOLUTION_REQUIRED: &str = "FORUM_RESOLUTION_REQUIRED";
    pub const BASELINE_REQUIRED: &str = "FORUM_BASELINE_REQUIRED";
    pub const LIMIT_REACHED: &str = "FORUM_LIMIT_REACHED";
}

/// 论坛侧失败：稳定 `code` + 直接进 UI / 模型上下文的文案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForumError {
    code: String,
    message: String,
}

impl ForumError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// 与 `coordinator::validate_task_arguments` 同形状，便于工具层直接返回。
    pub fn into_pair(self) -> (String, String) {
        (self.code, self.message)
    }

    fn argument(message: impl Into<String>) -> Self {
        Self::new(codes::ARGUMENT_INVALID, message)
    }

    fn not_moderator(action: &str) -> Self {
        Self::new(codes::NOT_MODERATOR, format!("{action} 只能由主代理执行。"))
    }

    fn not_assignee(action: &str) -> Self {
        Self::new(
            codes::NOT_ASSIGNEE,
            format!("{action} 只能由该 Issue 的 assignee 执行。"),
        )
    }

    fn close_forbidden(action: &str) -> Self {
        Self::new(
            codes::CLOSE_FORBIDDEN,
            format!("{action} 只允许开单人或主代理执行，执行方只能请求关闭。"),
        )
    }

    fn thread_not_found(thread_id: &str) -> Self {
        Self::new(
            codes::THREAD_NOT_FOUND,
            format!("Thread 不存在：{thread_id}。"),
        )
    }

    fn thread_closed(thread_id: &str) -> Self {
        Self::new(
            codes::THREAD_CLOSED,
            format!("Thread 已结束，不能再发言：{thread_id}。"),
        )
    }

    fn issue_not_found(issue_id: &str) -> Self {
        Self::new(
            codes::ISSUE_NOT_FOUND,
            format!("Issue 不存在：{issue_id}。"),
        )
    }

    fn issue_terminal(issue_id: &str, status: IssueStatus) -> Self {
        Self::new(
            codes::ISSUE_TERMINAL,
            format!(
                "Issue {issue_id} 已是终态（{}），不能再迁移。",
                status.as_str()
            ),
        )
    }

    fn transition_invalid(from: IssueStatus, to: IssueStatus) -> Self {
        Self::new(
            codes::TRANSITION_INVALID,
            format!("不允许的状态迁移：{} → {}。", from.as_str(), to.as_str()),
        )
    }

    fn evidence_required() -> Self {
        Self::new(
            codes::EVIDENCE_REQUIRED,
            "开 Issue 必须带 evidence：至少给出 code_location 或可复算的 command。",
        )
    }

    fn fix_post_required(issue_id: &str) -> Self {
        Self::new(
            codes::FIX_POST_REQUIRED,
            format!("Issue {issue_id} 还没有 fix 帖，不能请求关闭。"),
        )
    }

    fn review_required(issue_id: &str, target: &str) -> Self {
        Self::new(
            codes::REVIEW_REQUIRED,
            format!("Issue {issue_id} 缺少进入 {target} 所需的 review 帖。"),
        )
    }

    fn resolution_required(status: IssueStatus) -> Self {
        Self::new(
            codes::RESOLUTION_REQUIRED,
            format!("迁移到 {} 必须写明原因（resolution）。", status.as_str()),
        )
    }

    fn limit_reached(what: &str, max: usize) -> Self {
        Self::new(
            codes::LIMIT_REACHED,
            format!("{what} 已达上限 {max}，请拆新 Thread。"),
        )
    }
}

impl fmt::Display for ForumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ForumError {}

/// 发言者身份。子代理一律是 `Task(task-…)`，不认名字只认任务号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    Moderator,
    Task(String),
}

impl Actor {
    pub fn is_moderator(&self) -> bool {
        matches!(self, Self::Moderator)
    }

    pub fn task_id(&self) -> Option<&str> {
        match self {
            Self::Task(task_id) => Some(task_id),
            Self::Moderator => None,
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Moderator => "moderator",
            Self::Task(task_id) => task_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadStatus {
    Open,
    Reviewing,
    Resolved,
    Abandoned,
}

impl ThreadStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Reviewing => "reviewing",
            Self::Resolved => "resolved",
            Self::Abandoned => "abandoned",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "open" => Some(Self::Open),
            "reviewing" => Some(Self::Reviewing),
            "resolved" => Some(Self::Resolved),
            "abandoned" => Some(Self::Abandoned),
            _ => None,
        }
    }

    /// 已结束的 Thread 不再接受帖子与开单。
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Resolved | Self::Abandoned)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostKind {
    Dispatch,
    Finding,
    Fix,
    Review,
    Note,
}

impl PostKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dispatch => "dispatch",
            Self::Finding => "finding",
            Self::Fix => "fix",
            Self::Review => "review",
            Self::Note => "note",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "dispatch" => Some(Self::Dispatch),
            "finding" => Some(Self::Finding),
            "fix" => Some(Self::Fix),
            "review" => Some(Self::Review),
            "note" => Some(Self::Note),
            _ => None,
        }
    }

    /// 该帖谁有资格发：`dispatch` 与 `review` 只在主代理手里，`fix` 只在执行方手里。
    pub fn requires_moderator(&self) -> bool {
        matches!(self, Self::Dispatch | Self::Review)
    }

    pub fn requires_assignee(&self) -> bool {
        matches!(self, Self::Fix)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStatus {
    Open,
    Assigned,
    Fixing,
    FixedPendingReview,
    Closed,
    Rejected,
    Wontfix,
}

impl IssueStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Assigned => "assigned",
            Self::Fixing => "fixing",
            Self::FixedPendingReview => "fixed_pending_review",
            Self::Closed => "closed",
            Self::Rejected => "rejected",
            Self::Wontfix => "wontfix",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "open" => Some(Self::Open),
            "assigned" => Some(Self::Assigned),
            "fixing" => Some(Self::Fixing),
            "fixed_pending_review" => Some(Self::FixedPendingReview),
            "closed" => Some(Self::Closed),
            "rejected" => Some(Self::Rejected),
            "wontfix" => Some(Self::Wontfix),
            _ => None,
        }
    }

    /// 未关单：仍要进注入与摘要。
    pub fn is_open(&self) -> bool {
        matches!(
            self,
            Self::Open | Self::Assigned | Self::Fixing | Self::FixedPendingReview
        )
    }

    /// 终态：不能再迁移。
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Closed | Self::Rejected)
    }
}

/// 复现或定位证据。开单至少要有一项可复算的东西，纯叙述不收。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evidence {
    pub code_location: Option<String>,
    pub command: Option<String>,
    pub detail: Option<String>,
}

impl Evidence {
    pub fn location(&self) -> String {
        self.code_location.clone().unwrap_or_default()
    }

    /// `code_location` 或 `command` 至少一项非空。
    pub fn is_actionable(&self) -> bool {
        self.code_location
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
            || self
                .command
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
    }

    fn as_value(&self) -> Value {
        json!({
            "code_location": self.code_location,
            "command": self.command,
            "detail": self.detail,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Post {
    pub id: String,
    pub thread_id: String,
    pub kind: PostKind,
    pub author: Actor,
    pub body: String,
    pub refs: Vec<String>,
    /// 只对 fix 帖有意义：声明的改动文件（已归一化）。结构核对拿它和真实 diff 比。
    pub files: Vec<String>,
    /// 只对 dispatch 帖有意义：指派人、理由、单号与派发时的基线。
    pub dispatch: Option<DispatchPayload>,
    pub created_at: f64,
}

/// 派发时记下的基线：HEAD 与工作区脏文件（`git status` 已按 `.gitignore` 过滤）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    pub head: String,
    pub dirty: Vec<String>,
}

/// Thread 负载：活跃 Issue、待审 Issue、待派发 Issue。
///
/// `active` 含 `assigned` / `fixing` / `fixed_pending_review`：这三种都占着一个任务位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadLoad {
    pub active: usize,
    pub review: usize,
    pub open: usize,
}

impl Baseline {
    /// 只接受 `{"head": "...", "dirty": ["..."]}`；dirty 归一化后排重。
    pub fn parse(value: &Value) -> Result<Self, ForumError> {
        let object = value
            .as_object()
            .ok_or_else(|| ForumError::argument("baseline 必须是对象：{head, dirty}。"))?;
        let head = object
            .get("head")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if head.is_empty() {
            return Err(ForumError::argument("baseline.head 不能为空。"));
        }
        if head.len() > 128 {
            return Err(ForumError::argument("baseline.head 过长（上限 128）。"));
        }
        let mut dirty: Vec<String> = string_list(object.get("dirty"))
            .iter()
            .map(|path| normalize_repo_path(path))
            .filter(|path| !path.is_empty())
            .collect();
        dirty.sort();
        dirty.dedup();
        Ok(Self { head, dirty })
    }

    pub fn to_value(&self) -> Value {
        json!({"head": self.head, "dirty": self.dirty})
    }
}

/// dispatch 帖的结构化内容；`reason` 同时是帖文正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchPayload {
    pub assignee: String,
    pub reason: String,
    pub issue_ids: Vec<String>,
    pub baseline: Option<Baseline>,
}

impl DispatchPayload {
    pub fn parse(payload: &Value) -> Result<Self, ForumError> {
        let assignee = required_str(payload, "assignee")?;
        if !looks_like_task_id(&assignee) {
            return Err(ForumError::argument(format!(
                "assignee 必须是任务号（task- + 12 位小写十六进制），收到：{assignee}。"
            )));
        }
        let reason = required_str(payload, "reason")?;
        let issue_ids = str_list(payload, "issue_ids");
        if issue_ids.is_empty() {
            return Err(ForumError::argument(
                "dispatch 必须带 issue_ids（至少一张单），空派发没有意义。",
            ));
        }
        let baseline = match payload.get("baseline") {
            None | Some(Value::Null) => None,
            Some(value) => Some(Baseline::parse(value)?),
        };
        Ok(Self {
            assignee,
            reason,
            issue_ids,
            baseline,
        })
    }
}

/// dispatch 时对基线的要求：shared 工作区必须记，worktree 可空（隔离树本身就是基线）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaselinePolicy {
    Optional,
    Required,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    pub id: String,
    pub thread_id: String,
    pub title: String,
    pub body: String,
    /// 0..3，对齐 `review` 角色输出的 `priority`。
    pub severity: u8,
    pub reporter: Actor,
    /// 空表示未分配。
    pub assignee: Option<String>,
    pub evidence: Evidence,
    pub status: IssueStatus,
    pub resolution: Option<String>,
    pub closed_by: Option<String>,
    /// Issue 正文里编号要求的条数，`review` 帖的 `checked` 至少要覆盖这么多条。
    pub required_checks: usize,
    pub created_at: f64,
}

impl Issue {
    fn as_value(&self) -> Value {
        json!({
            "id": self.id,
            "thread_id": self.thread_id,
            "title": self.title,
            "body": self.body,
            "severity": self.severity,
            "reporter": self.reporter.as_str(),
            "assignee": self.assignee,
            "evidence": self.evidence.as_value(),
            "status": self.status.as_str(),
            "resolution": self.resolution,
            "closed_by": self.closed_by,
            "required_checks": self.required_checks,
            "created_at": self.created_at,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Thread {
    pub id: String,
    pub title: String,
    pub owner_agent: String,
    pub status: ThreadStatus,
    pub created_at: f64,
    pub updated_at: f64,
    pub posts: Vec<Post>,
    pub issues: Vec<Issue>,
    /// 自增序号不回收：删帖/删单都不存在，但序号仍单独记，免得以后加删除时复用。
    next_post_seq: u32,
    next_issue_seq: u32,
}

impl Thread {
    pub fn open_issues(&self) -> Vec<&Issue> {
        self.issues
            .iter()
            .filter(|issue| issue.status.is_open())
            .collect()
    }

    /// 该 Issue 的 fix 帖：必须挂着 `issue_id`，且作者就是它的 assignee。
    pub fn fix_post_for(&self, issue_id: &str, assignee: &str) -> Option<&Post> {
        self.posts.iter().rev().find(|post| {
            post.kind == PostKind::Fix
                && post.refs.iter().any(|item| item == issue_id)
                && post.author.as_str() == assignee
        })
    }

    pub fn latest_review_for(&self, issue_id: &str) -> Option<ReviewPayload> {
        self.posts
            .iter()
            .rev()
            .filter(|post| {
                post.kind == PostKind::Review && post.refs.iter().any(|item| item == issue_id)
            })
            .find_map(|post| ReviewPayload::parse(&post.body))
    }
}

/// `review` 帖的正文结构；判 pass/reject 只认它，不认自然语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Reject,
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Reject => "reject",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "pass" => Some(Self::Pass),
            "reject" => Some(Self::Reject),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewPayload {
    pub verdict: Verdict,
    pub issue_id: String,
    /// 逐条对应 Issue 正文的要求，不能是一句「已核对」。
    pub checked: Vec<String>,
    pub evidence: Vec<String>,
}

impl ReviewPayload {
    /// 只接受 JSON 对象；自然语言一律当缺字段。
    pub fn parse(body: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(body).ok()?;
        let object = value.as_object()?;
        let verdict = Verdict::parse(object.get("verdict")?.as_str()?)?;
        let issue_id = object.get("issue_id")?.as_str()?.trim().to_string();
        if issue_id.is_empty() {
            return None;
        }
        Some(Self {
            verdict,
            issue_id,
            checked: string_list(object.get("checked")),
            evidence: string_list(object.get("evidence")),
        })
    }

    /// pass 必须逐条覆盖；reject 允许 `checked` 为空，但必须给证据。
    pub fn validate(&self, required_checks: usize) -> Result<(), ForumError> {
        if self.evidence.is_empty() {
            return Err(ForumError::evidence_required());
        }
        if self.verdict == Verdict::Pass {
            if self.checked.is_empty() {
                return Err(ForumError::new(
                    codes::REVIEW_CHECKED_MISSING,
                    "review 判 pass 必须逐条列出 checked，不能一句「已核对」。",
                ));
            }
            if self.checked.len() < required_checks {
                return Err(ForumError::new(
                    codes::REVIEW_CHECKED_INSUFFICIENT,
                    format!(
                        "Issue 正文有 {required_checks} 条要求，checked 只核了 {} 条。",
                        self.checked.len()
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// 工具层入口：review 帖落库前先解析并按 Issue 的 `required_checks` 校验。
///
/// 关单时 `transition` 还会再校验一次；这里是「写坏帖之前就挡住」的那道。
pub fn validate_review_post(
    payload: &Value,
    required_checks: usize,
) -> Result<ReviewPayload, ForumError> {
    let review = ReviewPayload::parse(&payload.to_string()).ok_or_else(|| {
        ForumError::argument("review 帖必须是 JSON 对象，至少含 verdict、issue_id、evidence。")
    })?;
    review.validate(required_checks)?;
    Ok(review)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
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

/// 开单入参；`required_checks` 缺省由正文编号解析。
#[derive(Debug, Clone)]
pub struct NewIssue<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub severity: u8,
    pub evidence: Evidence,
    pub required_checks: Option<usize>,
}

impl<'a> NewIssue<'a> {
    pub fn new(title: &'a str, body: &'a str, evidence: Evidence) -> Self {
        Self {
            title,
            body,
            severity: 2,
            evidence,
            required_checks: None,
        }
    }
}

/// 一次状态迁移请求。
#[derive(Debug, Clone)]
pub struct Transition<'a> {
    pub to: IssueStatus,
    pub assignee: Option<&'a str>,
    pub note: Option<&'a str>,
}

impl<'a> Transition<'a> {
    pub fn new(to: IssueStatus) -> Self {
        Self {
            to,
            assignee: None,
            note: None,
        }
    }

    pub fn assignee(mut self, assignee: &'a str) -> Self {
        self.assignee = Some(assignee);
        self
    }

    pub fn note(mut self, note: &'a str) -> Self {
        self.note = Some(note);
        self
    }
}

/// 合法迁移所需的发言者。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequiredActor {
    Moderator,
    Assignee,
    ReporterOrModerator,
}

/// 规则表：不在表里的 `(from, to)` 一律 `FORUM_TRANSITION_INVALID`。
fn required_actor(from: IssueStatus, to: IssueStatus) -> Option<RequiredActor> {
    use IssueStatus::*;
    match (from, to) {
        (Open, Assigned) => Some(RequiredActor::Moderator),
        (Open, Rejected) => Some(RequiredActor::ReporterOrModerator),
        (Assigned, Fixing) => Some(RequiredActor::Assignee),
        (Assigned, Wontfix) => Some(RequiredActor::Assignee),
        // 执行方已经交过修复、但结构核对没过时会停在 Fixing；这时它也可以直接提
        // wontfix（例如确认不可复现），不必再发一版 fix。
        (Fixing, Wontfix) => Some(RequiredActor::Assignee),
        // 主代理改派：review reject 或结构核对失败后，旧任务已经结束，必须允许把单
        // 交给新任务；没有这条边，Issue 会永远卡在 Fixing。
        (Fixing, Assigned) => Some(RequiredActor::Moderator),
        // 主代理拒单：任何未关状态都能拒，避免凑数/不可复现的单只能永远挂着。
        (Assigned, Rejected) => Some(RequiredActor::Moderator),
        (Fixing, Rejected) => Some(RequiredActor::Moderator),
        (FixedPendingReview, Rejected) => Some(RequiredActor::Moderator),
        (Wontfix, Rejected) => Some(RequiredActor::Moderator),
        (Wontfix, Open) => Some(RequiredActor::Moderator),
        (Fixing, FixedPendingReview) => Some(RequiredActor::Assignee),
        (FixedPendingReview, Closed) => Some(RequiredActor::Moderator),
        (FixedPendingReview, Fixing) => Some(RequiredActor::Moderator),
        _ => None,
    }
}

#[derive(Debug)]
struct ForumState {
    threads: BTreeMap<String, Thread>,
    next_thread: u32,
}

/// 论坛本体；克隆只复制句柄，状态共享。
#[derive(Debug, Clone)]
pub struct Forum {
    inner: Arc<Mutex<ForumState>>,
    retention_seconds: f64,
}

impl Forum {
    pub fn new(retention_seconds: f64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ForumState {
                threads: BTreeMap::new(),
                next_thread: 0,
            })),
            retention_seconds: retention_seconds.max(0.0),
        }
    }

    pub fn retention_seconds(&self) -> f64 {
        self.retention_seconds
    }

    fn lock(&self) -> MutexGuard<'_, ForumState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 开 Thread：只有主代理能开，子代理只能在既有 Thread 里活动。
    pub fn open_thread(
        &self,
        actor: &Actor,
        title: &str,
        owner_agent: &str,
    ) -> Result<String, ForumError> {
        if !actor.is_moderator() {
            return Err(ForumError::not_moderator("开 Thread"));
        }
        let title = prepare_title(title, false)?;
        let mut state = self.lock();
        state.next_thread += 1;
        let id = format!("thread-{}", state.next_thread);
        let now = now_seconds();
        state.threads.insert(
            id.clone(),
            Thread {
                id: id.clone(),
                title,
                owner_agent: owner_agent.trim().to_string(),
                status: ThreadStatus::Open,
                created_at: now,
                updated_at: now,
                posts: Vec::new(),
                issues: Vec::new(),
                next_post_seq: 0,
                next_issue_seq: 0,
            },
        );
        Ok(id)
    }

    /// 发帖。`refs` 用来挂 Issue / task / 文件行，状态迁移也只从这里读证据。
    pub fn post(
        &self,
        actor: &Actor,
        thread_id: &str,
        kind: PostKind,
        body: &str,
        refs: &[String],
    ) -> Result<String, ForumError> {
        self.post_with_files(actor, thread_id, kind, body, refs, &[])
    }

    /// 发帖并声明改动文件；只有 fix 帖需要 `files`，结构核对靠它比对真实 diff。
    pub fn post_with_files(
        &self,
        actor: &Actor,
        thread_id: &str,
        kind: PostKind,
        body: &str,
        refs: &[String],
        files: &[String],
    ) -> Result<String, ForumError> {
        self.post_structured(actor, thread_id, kind, body, refs, files, None)
    }

    /// 发 dispatch 帖：帖文是 reason，refs 是单号，结构化的基线一并落库。
    pub fn post_dispatch(
        &self,
        actor: &Actor,
        thread_id: &str,
        payload: &DispatchPayload,
    ) -> Result<String, ForumError> {
        self.post_structured(
            actor,
            thread_id,
            PostKind::Dispatch,
            &payload.reason,
            &payload.issue_ids,
            &[],
            Some(payload.clone()),
        )
    }

    fn post_structured(
        &self,
        actor: &Actor,
        thread_id: &str,
        kind: PostKind,
        body: &str,
        refs: &[String],
        files: &[String],
        dispatch: Option<DispatchPayload>,
    ) -> Result<String, ForumError> {
        if kind.requires_moderator() && !actor.is_moderator() {
            return Err(ForumError::new(
                codes::PERMISSION_DENIED,
                format!("{} 帖只能由主代理发。", kind.as_str()),
            ));
        }
        if kind.requires_assignee() && actor.is_moderator() {
            return Err(ForumError::new(
                codes::PERMISSION_DENIED,
                "fix 帖只能由执行方发，主代理只写 review。".to_string(),
            ));
        }
        let body = clean_text(body, MAX_BODY_CHARS);
        if body.is_empty() {
            return Err(ForumError::argument("帖文正文不能为空。"));
        }
        let mut declared: Vec<String> = files
            .iter()
            .map(|path| normalize_repo_path(path))
            .filter(|path| !path.is_empty())
            .collect();
        declared.sort();
        declared.dedup();
        let mut state = self.lock();
        let now = now_seconds();
        let thread = state
            .threads
            .get_mut(thread_id)
            .ok_or_else(|| ForumError::thread_not_found(thread_id))?;
        if thread.status.is_closed() {
            return Err(ForumError::thread_closed(thread_id));
        }
        if thread.posts.len() >= MAX_POSTS_PER_THREAD {
            return Err(ForumError::limit_reached(
                "Thread 帖子数",
                MAX_POSTS_PER_THREAD,
            ));
        }
        thread.next_post_seq += 1;
        let id = format!("p-{}-{}", thread.id, thread.next_post_seq);
        thread.updated_at = now;
        thread.posts.push(Post {
            id: id.clone(),
            thread_id: thread.id.clone(),
            kind,
            author: actor.clone(),
            body,
            refs: refs.to_vec(),
            files: declared,
            dispatch,
            created_at: now,
        });
        Ok(id)
    }

    /// 开 Issue：任何一方都能开，但必须带可复算证据。
    pub fn open_issue(
        &self,
        actor: &Actor,
        thread_id: &str,
        new: NewIssue<'_>,
    ) -> Result<String, ForumError> {
        let title = prepare_title(new.title, true)?;
        let body = clean_text(new.body, MAX_BODY_CHARS);
        if body.is_empty() {
            return Err(ForumError::argument("Issue 正文不能为空。"));
        }
        if new.severity > 3 {
            return Err(ForumError::argument(format!(
                "severity 必须是 0..3，收到 {}。",
                new.severity
            )));
        }
        if !new.evidence.is_actionable() {
            return Err(ForumError::evidence_required());
        }
        let evidence = Evidence {
            code_location: new
                .evidence
                .code_location
                .as_deref()
                .map(|text| clean_text(text, 200))
                .filter(|text| !text.is_empty()),
            command: new
                .evidence
                .command
                .as_deref()
                .map(|text| clean_text(text, 400))
                .filter(|text| !text.is_empty()),
            detail: new
                .evidence
                .detail
                .as_deref()
                .map(|text| clean_text(text, 400))
                .filter(|text| !text.is_empty()),
        };
        let required_checks = new
            .required_checks
            .unwrap_or_else(|| count_numbered_requirements(&body))
            .clamp(1, 16);
        let mut state = self.lock();
        let now = now_seconds();
        let thread = state
            .threads
            .get_mut(thread_id)
            .ok_or_else(|| ForumError::thread_not_found(thread_id))?;
        if thread.status.is_closed() {
            return Err(ForumError::thread_closed(thread_id));
        }
        if thread.issues.len() >= MAX_ISSUES_PER_THREAD {
            return Err(ForumError::limit_reached(
                "Thread Issue 数",
                MAX_ISSUES_PER_THREAD,
            ));
        }
        thread.next_issue_seq += 1;
        let id = format!("issue-{}-{}", thread.id, thread.next_issue_seq);
        thread.updated_at = now;
        thread.issues.push(Issue {
            id: id.clone(),
            thread_id: thread.id.clone(),
            title,
            body,
            severity: new.severity,
            reporter: actor.clone(),
            assignee: None,
            evidence,
            status: IssueStatus::Open,
            resolution: None,
            closed_by: None,
            required_checks,
            created_at: now,
        });
        Ok(id)
    }

    /// 唯一的状态迁移入口：R1–R4 全在这里，调用点不重复判权限。
    pub fn transition(
        &self,
        actor: &Actor,
        issue_id: &str,
        request: Transition<'_>,
    ) -> Result<IssueStatus, ForumError> {
        let mut state = self.lock();
        let (thread_id, index) =
            locate_issue(&state, issue_id).ok_or_else(|| ForumError::issue_not_found(issue_id))?;
        let now = now_seconds();

        let (from, assignee, reporter) = {
            let thread = state
                .threads
                .get(&thread_id)
                .ok_or_else(|| ForumError::thread_not_found(&thread_id))?;
            let issue = thread
                .issues
                .get(index)
                .ok_or_else(|| ForumError::issue_not_found(issue_id))?;
            (issue.status, issue.assignee.clone(), issue.reporter.clone())
        };
        if from.is_terminal() {
            return Err(ForumError::issue_terminal(issue_id, from));
        }
        let required = required_actor(from, request.to)
            .ok_or_else(|| ForumError::transition_invalid(from, request.to))?;
        match required {
            RequiredActor::Moderator => {
                if !actor.is_moderator() {
                    return Err(match request.to {
                        IssueStatus::Closed => ForumError::close_forbidden("关单"),
                        IssueStatus::Rejected => ForumError::close_forbidden("拒单"),
                        _ => ForumError::not_moderator("该状态迁移"),
                    });
                }
            }
            RequiredActor::Assignee => {
                let expected = assignee.as_deref().unwrap_or_default();
                if actor.task_id() != Some(expected) {
                    return Err(ForumError::not_assignee(match request.to {
                        IssueStatus::Wontfix => "提 wontfix",
                        IssueStatus::FixedPendingReview => "请求关闭",
                        _ => "开始处理",
                    }));
                }
            }
            RequiredActor::ReporterOrModerator => {
                if !actor.is_moderator() && actor != &reporter {
                    return Err(ForumError::close_forbidden("拒单"));
                }
            }
        }

        // 附加条件：全部在可变借用之前算完。
        match request.to {
            IssueStatus::Assigned => {
                if request
                    .assignee
                    .map(str::trim)
                    .unwrap_or_default()
                    .is_empty()
                {
                    return Err(ForumError::argument("指派必须给出 assignee。"));
                }
            }
            IssueStatus::FixedPendingReview => {
                let thread = state
                    .threads
                    .get(&thread_id)
                    .ok_or_else(|| ForumError::thread_not_found(&thread_id))?;
                if thread
                    .fix_post_for(issue_id, assignee.as_deref().unwrap_or_default())
                    .is_none()
                {
                    return Err(ForumError::fix_post_required(issue_id));
                }
            }
            IssueStatus::Closed => {
                let thread = state
                    .threads
                    .get(&thread_id)
                    .ok_or_else(|| ForumError::thread_not_found(&thread_id))?;
                let payload = thread
                    .latest_review_for(issue_id)
                    .ok_or_else(|| ForumError::review_required(issue_id, "closed"))?;
                if payload.verdict != Verdict::Pass {
                    return Err(ForumError::review_required(issue_id, "closed"));
                }
                let issue = thread
                    .issues
                    .get(index)
                    .ok_or_else(|| ForumError::issue_not_found(issue_id))?;
                payload.validate(issue.required_checks)?;
            }
            IssueStatus::Fixing if from == IssueStatus::FixedPendingReview => {
                let thread = state
                    .threads
                    .get(&thread_id)
                    .ok_or_else(|| ForumError::thread_not_found(&thread_id))?;
                let payload = thread
                    .latest_review_for(issue_id)
                    .ok_or_else(|| ForumError::review_required(issue_id, "fixing"))?;
                if payload.verdict != Verdict::Reject {
                    return Err(ForumError::review_required(issue_id, "fixing"));
                }
            }
            _ => {}
        }
        if matches!(
            request.to,
            IssueStatus::Closed | IssueStatus::Rejected | IssueStatus::Wontfix
        ) && request.note.map(str::trim).unwrap_or_default().is_empty()
        {
            return Err(ForumError::resolution_required(request.to));
        }

        let thread = state
            .threads
            .get_mut(&thread_id)
            .ok_or_else(|| ForumError::thread_not_found(&thread_id))?;
        thread.updated_at = now;
        let issue = thread
            .issues
            .get_mut(index)
            .ok_or_else(|| ForumError::issue_not_found(issue_id))?;
        issue.status = request.to;
        if request.to == IssueStatus::Assigned {
            if let Some(assignee) = request.assignee {
                issue.assignee = Some(assignee.trim().to_string());
            }
        }
        if request.to == IssueStatus::Open {
            issue.assignee = None;
            issue.resolution = None;
            issue.closed_by = None;
        }
        if matches!(
            request.to,
            IssueStatus::Closed | IssueStatus::Rejected | IssueStatus::Wontfix
        ) {
            issue.resolution = request.note.map(|note| clean_text(note, MAX_BODY_CHARS));
            issue.closed_by = Some(actor.as_str().to_string());
        }
        Ok(issue.status)
    }

    pub fn thread(&self, thread_id: &str) -> Option<Thread> {
        self.lock().threads.get(thread_id).cloned()
    }

    /// Thread 的负载快照；用于 spawn 前的背压判定。
    ///
    /// `excluding` 是本批即将创建的任务号：它们名下的 Issue 已经算在 `active` 里，
    /// 但对应的 worker 还没起来，不能拿自己的单把自己挡回去。
    pub fn thread_load_excluding(&self, thread_id: &str, excluding: &[&str]) -> Option<ThreadLoad> {
        let state = self.lock();
        let thread = state.threads.get(thread_id)?;
        let mut load = ThreadLoad::default();
        for issue in &thread.issues {
            let own = issue
                .assignee
                .as_deref()
                .is_some_and(|assignee| excluding.contains(&assignee));
            if own {
                continue;
            }
            if matches!(
                issue.status,
                IssueStatus::Assigned | IssueStatus::Fixing | IssueStatus::FixedPendingReview
            ) {
                load.active += 1;
            }
            match issue.status {
                IssueStatus::FixedPendingReview => load.review += 1,
                IssueStatus::Open => load.open += 1,
                _ => {}
            }
        }
        Some(load)
    }

    /// 不排除任何任务号的负载快照。
    pub fn thread_load(&self, thread_id: &str) -> Option<ThreadLoad> {
        self.thread_load_excluding(thread_id, &[])
    }

    /// 该任务在这个 Thread 最近一次 dispatch 落下的基线；没有就返回 `None`。
    pub fn latest_dispatch_baseline(&self, thread_id: &str, assignee: &str) -> Option<Baseline> {
        let state = self.lock();
        let thread = state.threads.get(thread_id)?;
        thread
            .posts
            .iter()
            .rev()
            .filter(|post| post.kind == PostKind::Dispatch)
            .filter_map(|post| post.dispatch.as_ref())
            .find(|dispatch| dispatch.assignee == assignee)
            .and_then(|dispatch| dispatch.baseline.clone())
    }

    /// 结束 Thread：只有主代理能结；`resolved` 还要求所有 Issue 都已关。
    pub fn close_thread(
        &self,
        actor: &Actor,
        thread_id: &str,
        status: ThreadStatus,
    ) -> Result<(), ForumError> {
        if !actor.is_moderator() {
            return Err(ForumError::not_moderator("结束 Thread"));
        }
        if !status.is_closed() {
            return Err(ForumError::argument(
                "Thread 的结束态只能是 resolved 或 abandoned。",
            ));
        }
        let mut state = self.lock();
        let thread = state
            .threads
            .get_mut(thread_id)
            .ok_or_else(|| ForumError::thread_not_found(thread_id))?;
        if status == ThreadStatus::Resolved {
            let open = thread
                .issues
                .iter()
                .filter(|issue| issue.status.is_open())
                .count();
            if open > 0 {
                return Err(ForumError::new(
                    codes::THREAD_HAS_OPEN_ISSUES,
                    format!("还有 {open} 张未关 Issue，不能标 resolved。"),
                ));
            }
        }
        thread.status = status;
        thread.updated_at = now_seconds();
        Ok(())
    }

    pub fn thread_ids(&self) -> Vec<String> {
        self.lock().threads.keys().cloned().collect()
    }

    pub fn threads(&self) -> Vec<Thread> {
        let mut threads: Vec<Thread> = self.lock().threads.values().cloned().collect();
        threads.sort_by(|a, b| {
            a.created_at
                .partial_cmp(&b.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
        threads
    }

    pub fn issue(&self, issue_id: &str) -> Option<Issue> {
        let state = self.lock();
        let (thread_id, index) = locate_issue(&state, issue_id)?;
        state.threads.get(&thread_id)?.issues.get(index).cloned()
    }

    /// 单条 Issue 的完整投影（含 evidence 与关单依据），供详情查询使用。
    pub fn issue_detail(&self, issue_id: &str) -> Option<Value> {
        self.issue(issue_id).map(|issue| issue.as_value())
    }

    /// Thread 的完整只读投影：Issue 正文、证据、最近 `limit` 条帖子。
    ///
    /// 主代理审单需要读 fix 帖与 Issue 正文；`thread_summary` 只给摘要，不承担这个职责。
    pub fn thread_detail(&self, thread_id: &str, limit: usize) -> Option<Value> {
        let thread = self.thread(thread_id)?;
        let limit = limit.clamp(1, 100);
        let posts_truncated = thread.posts.len() > limit;
        let start = thread.posts.len().saturating_sub(limit);
        let posts: Vec<Value> = thread.posts[start..]
            .iter()
            .map(|post| {
                json!({
                    "id": post.id,
                    "kind": post.kind.as_str(),
                    "author": post.author.as_str(),
                    "body": post.body,
                    "refs": post.refs,
                    "files": post.files,
                    "created_at": post.created_at,
                })
            })
            .collect();
        let issues: Vec<Value> = thread.issues.iter().map(Issue::as_value).collect();
        let open_count = thread.open_issues().len();
        Some(json!({
            "id": thread.id,
            "title": thread.title,
            "status": thread.status.as_str(),
            "owner_agent": thread.owner_agent,
            "open_count": open_count,
            "closed_count": thread.issues.len().saturating_sub(open_count),
            "created_at": thread.created_at,
            "updated_at": thread.updated_at,
            "issues": issues,
            "posts": posts,
            "posts_truncated": posts_truncated,
        }))
    }

    /// 跟随任务保留期清理：只回收已结束的 Thread，进行中的一律留着。
    pub fn purge_expired(&self, now: f64) -> usize {
        let cutoff = now - self.retention_seconds;
        let mut state = self.lock();
        let expired: Vec<String> = state
            .threads
            .iter()
            .filter(|(_, thread)| thread.status.is_closed() && thread.updated_at <= cutoff)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            state.threads.remove(id);
        }
        expired.len()
    }

    /// 生产入口用的清理：用内核当前时间，调用方不必自己算 `now`。
    pub fn purge_expired_now(&self) -> usize {
        self.purge_expired(now_seconds())
    }
}

fn locate_issue(state: &ForumState, issue_id: &str) -> Option<(String, usize)> {
    let issue_id = issue_id.trim();
    if issue_id.is_empty() {
        return None;
    }
    for (thread_id, thread) in &state.threads {
        if let Some(index) = thread.issues.iter().position(|issue| issue.id == issue_id) {
            return Some((thread_id.clone(), index));
        }
    }
    None
}

/// 标题：先按原文长度判超限（超了拒绝，不静默截断），再做脱敏与截断。
fn validate_title(title: &str, imperative: bool) -> Result<(), ForumError> {
    if title.is_empty() {
        return Err(ForumError::argument("标题不能为空。"));
    }
    if title.chars().count() > MAX_ISSUE_TITLE_CHARS {
        return Err(ForumError::argument(format!(
            "标题最多 {MAX_ISSUE_TITLE_CHARS} 个字符，收到 {} 个。",
            title.chars().count()
        )));
    }
    if imperative && title.ends_with(['?', '？']) {
        return Err(ForumError::argument(
            "Issue 标题要写成陈述句（例如「X 在 Y 时返回空」），不要用问句。",
        ));
    }
    Ok(())
}

/// 标题的唯一入口：校验 → 脱敏 → 截断。
fn prepare_title(raw: &str, imperative: bool) -> Result<String, ForumError> {
    let trimmed = raw.trim();
    validate_title(trimmed, imperative)?;
    Ok(clean_text(trimmed, MAX_ISSUE_TITLE_CHARS))
}

/// 去首尾空白 + 脱敏 + 按字符截断。顺序固定：先脱敏再截断，避免把凭据切一半漏网。
fn clean_text(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    clamp_chars(&redact_sensitive_text(trimmed), limit)
}

fn clamp_chars(text: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// 正文里以 `1.` / `2)` / `3、` 编号的要求条数；没有编号时算 1 条整断言。
fn count_numbered_requirements(body: &str) -> usize {
    let mut count = 0;
    for line in body.lines() {
        let trimmed = line.trim_start();
        let mut peek = trimmed.chars().peekable();
        let mut digits = 0;
        while peek.peek().is_some_and(char::is_ascii_digit) {
            peek.next();
            digits += 1;
        }
        if digits == 0 {
            continue;
        }
        if matches!(peek.next(), Some('.') | Some(')') | Some('）') | Some('、')) {
            count += 1;
        }
    }
    count.clamp(1, 16)
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// 子代理的只读论坛入口名：干活途中自查有没有人开过同一张单。
///
/// 父代理不声明它（用 `subagent_list` 的 `threads`），所以它属于「子代理专属工具」。
pub const THREAD_READ_TOOL_NAME: &str = "thread_read";

/// 子代理从 Inject 快照之后唯一能主动读的论坛视图：只含未关单。
pub fn thread_read_view(thread: &Thread, task_id: &str, limit: usize) -> Value {
    let mut open: Vec<&Issue> = thread
        .issues
        .iter()
        .filter(|issue| issue.status.is_open())
        .collect();
    open.sort_by(|a, b| a.severity.cmp(&b.severity).then_with(|| a.id.cmp(&b.id)));
    let truncated = open.len() > limit;
    let items: Vec<Value> = open
        .iter()
        .take(limit)
        .map(|issue| issue_digest(issue, Some(task_id)))
        .collect();
    let mine: Vec<&str> = open
        .iter()
        .filter(|issue| issue.assignee.as_deref() == Some(task_id))
        .map(|issue| issue.id.as_str())
        .collect();
    json!({
        "thread_id": thread.id,
        "title": thread.title,
        "status": thread.status.as_str(),
        "items": items,
        "mine": mine,
        "truncated": truncated,
    })
}

/// 给注入与 `subagent_list` 用的最小单条投影。
///
/// `mine=true`（子代理自查自己名下的单）时额外带正文、证据与关单依据：执行方要按
/// 正文里的编号要求干活，只给标题等于让它猜。主代理的摘要投影不带这些大字段。
pub fn issue_digest(issue: &Issue, for_assignee: Option<&str>) -> Value {
    let mine = for_assignee.is_some_and(|task| issue.assignee.as_deref() == Some(task));
    let mut value = json!({
        "id": issue.id,
        "title": issue.title,
        "severity": issue.severity,
        "status": issue.status.as_str(),
        "assignee": issue.assignee,
        "code_location": clamp_chars(&issue.evidence.location(), 200),
        "mine": mine,
    });
    if mine {
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "body".to_string(),
                Value::String(clamp_chars(&issue.body, 1200)),
            );
            object.insert("evidence".to_string(), issue.evidence.as_value());
            object.insert(
                "resolution".to_string(),
                issue
                    .resolution
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
        }
    }
    value
}

/// Thread 摘要：只含未关单，按 severity 升序装进预算，装不下的只报数量。
pub fn thread_summary(thread: &Thread, budget_chars: usize) -> Value {
    let mut open = thread.open_issues();
    open.sort_by(|a, b| a.severity.cmp(&b.severity).then_with(|| a.id.cmp(&b.id)));
    let mut issues = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;
    for issue in &open {
        let digest = issue_digest(issue, None);
        let size = serde_json::to_string(&digest)
            .map(|text| text.chars().count())
            .unwrap_or(0);
        if !issues.is_empty() && used + size > budget_chars {
            truncated = true;
            continue;
        }
        used += size;
        issues.push(digest);
    }
    json!({
        "id": thread.id,
        "title": thread.title,
        "status": thread.status.as_str(),
        "open_count": open.len(),
        "closed_count": thread.issues.len().saturating_sub(open.len()),
        "issues": issues,
        "truncated": truncated,
    })
}

/// 注入子代理首条消息的纯文本快照；只放「与我有关」的东西。
pub fn thread_snapshot(thread: &Thread, task_id: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "<thread id=\"{}\" status=\"{}\">",
        thread.id,
        thread.status.as_str()
    ));
    lines.push(format!("标题：{}", thread.title));

    let mine: Vec<&Issue> = thread
        .issues
        .iter()
        .filter(|issue| issue.status.is_open() && issue.assignee.as_deref() == Some(task_id))
        .collect();
    if mine.is_empty() {
        lines.push("你名下暂无未关 Issue。".to_string());
    } else {
        lines.push("你名下的未关 Issue：".to_string());
        for issue in mine.iter().take(10) {
            lines.push(format!(
                "- {} [P{}][{}] {}（{}）",
                issue.id,
                issue.severity,
                issue.status.as_str(),
                issue.title,
                clamp_chars(&issue.evidence.location(), 200)
            ));
        }
        if mine.len() > 10 {
            lines.push(format!(
                "另有 {} 张未关单，用 thread_read 查看。",
                mine.len() - 10
            ));
        }
    }

    let dispatch = thread
        .posts
        .iter()
        .filter(|post| post.kind == PostKind::Dispatch)
        .find(|post| {
            post.dispatch
                .as_ref()
                .is_some_and(|dispatch| dispatch.assignee == task_id)
        })
        .or_else(|| {
            thread
                .posts
                .iter()
                .find(|post| post.kind == PostKind::Dispatch)
        });
    if let Some(dispatch) = dispatch {
        lines.push(format!("职责边界：{}", clamp_chars(&dispatch.body, 600)));
    }
    lines.push("</thread>".to_string());

    let text = lines.join("\n");
    if text.chars().count() <= THREAD_SUMMARY_CHARS {
        text
    } else {
        clamp_chars(&text, THREAD_SUMMARY_CHARS)
    }
}

// ===== 层级一：结构核对 =====
//
// 纯函数，不碰论坛状态：调用方把 Issue、它的 fix 帖与真实 diff 事实传进来，
// 拿回一串可分类的违规。这一层只保证「单子真的对应到一次改动」，不保证改得对。

pub const FIX_NOT_ASSIGNEE: &str = "FIX_NOT_ASSIGNEE";
pub const FIX_SCOPE_MISMATCH: &str = "FIX_SCOPE_MISMATCH";
pub const FIX_LOCATION_UNTOUCHED: &str = "FIX_LOCATION_UNTOUCHED";

/// 真实 diff 的事实面。
///
/// `collected = false` 表示没有可靠来源（shared 模式还没记 baseline）：此时只核对
/// fix 帖归属，不判文件范围——用「没数据」去判越界会误伤所有任务。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffFacts {
    pub collected: bool,
    pub files: Vec<String>,
}

impl DiffFacts {
    pub fn new<I: IntoIterator<Item = String>>(files: I) -> Self {
        let mut files: Vec<String> = files
            .into_iter()
            .map(|path| normalize_repo_path(&path))
            .filter(|path| !path.is_empty())
            .collect();
        files.sort();
        files.dedup();
        Self {
            collected: true,
            files,
        }
    }

    /// 没有 diff 来源：只做归属核对。
    pub fn unknown() -> Self {
        Self::default()
    }

    /// 路径是否落在本次 diff 里；允许绝对路径与相对路径互为后缀。
    pub fn covers(&self, path: &str) -> bool {
        let target = normalize_repo_path(path);
        if target.is_empty() {
            return false;
        }
        self.files.iter().any(|file| {
            *file == target
                || file.ends_with(&format!("/{target}"))
                || target.ends_with(&format!("/{file}"))
        })
    }
}

/// 一条结构违规；`code` 是稳定字符串，上层按它分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub code: &'static str,
    pub detail: String,
}

/// 层级一：机器核对 fix 帖与真实 diff。
///
/// 三项检查对应三种「关单但没干活」：帖不是执行方发的、改动范围与声明不符、
/// 问题定位的文件根本没被碰。
pub fn structural_check(
    issue: &Issue,
    fix_post: Option<&Post>,
    facts: &DiffFacts,
) -> Vec<Violation> {
    let mut violations = Vec::new();
    let Some(post) = fix_post else {
        violations.push(Violation {
            code: FIX_NOT_ASSIGNEE,
            detail: format!("{} 没有 fix 帖。", issue.id),
        });
        return violations;
    };
    let assignee = issue.assignee.as_deref().unwrap_or_default();
    if assignee.is_empty() || post.author.task_id() != Some(assignee) {
        violations.push(Violation {
            code: FIX_NOT_ASSIGNEE,
            detail: format!(
                "fix 帖作者是 {}，Issue 的 assignee 是 {}。",
                post.author.as_str(),
                if assignee.is_empty() {
                    "（未指派）"
                } else {
                    assignee
                }
            ),
        });
    }
    if !post.refs.iter().any(|item| item == &issue.id) {
        violations.push(Violation {
            code: FIX_NOT_ASSIGNEE,
            detail: format!("fix 帖没有挂到 {} 上。", issue.id),
        });
    }
    if !facts.collected {
        return violations;
    }
    if post.files != facts.files {
        let missing: Vec<&String> = post
            .files
            .iter()
            .filter(|file| !facts.files.contains(file))
            .collect();
        let extra: Vec<&String> = facts
            .files
            .iter()
            .filter(|file| !post.files.contains(file))
            .collect();
        violations.push(Violation {
            code: FIX_SCOPE_MISMATCH,
            detail: format!(
                "声明 {} 个文件、实际改动 {} 个；声明了但没改：{}；改了但没声明：{}。",
                post.files.len(),
                facts.files.len(),
                if missing.is_empty() {
                    "无".to_string()
                } else {
                    missing
                        .iter()
                        .map(|file| file.as_str())
                        .collect::<Vec<_>>()
                        .join("、")
                },
                if extra.is_empty() {
                    "无".to_string()
                } else {
                    extra
                        .iter()
                        .map(|file| file.as_str())
                        .collect::<Vec<_>>()
                        .join("、")
                },
            ),
        });
    }
    if let Some(location) = issue.evidence.code_location.as_deref() {
        let target = location.split(':').next().unwrap_or_default().trim();
        if !target.is_empty() && !facts.covers(target) {
            violations.push(Violation {
                code: FIX_LOCATION_UNTOUCHED,
                detail: format!("Issue 定位在 {target}，本次 diff 没有碰它。"),
            });
        }
    }
    violations
}

/// 统一的路径归一化：反斜杠转正斜杠、去 `./` 前缀、去首尾空白。
fn normalize_repo_path(path: &str) -> String {
    let mut text = path.trim().replace('\\', "/");
    while let Some(rest) = text.strip_prefix("./") {
        text = rest.to_string();
    }
    text.trim_end_matches('/').to_string()
}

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

/// 任务号硬约束：`task-` + 12 位小写十六进制。权威判据在
/// `omnicrawl-session/src/artifact.rs::is_subagent_task_id`，这里复刻一份只为在入口挡住手误。
fn looks_like_task_id(task_id: &str) -> bool {
    let Some(rest) = task_id.strip_prefix("task-") else {
        return false;
    };
    rest.len() == 12
        && rest
            .chars()
            .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase())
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

fn evidence_field(object: &serde_json::Map<String, Value>) -> Result<Evidence, ForumError> {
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

fn required_str(payload: &Value, key: &str) -> Result<String, ForumError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ForumError::argument(format!("缺少 {key}。")))
}

/// 可选字符串数组：缺失、null 或非数组都当空，交给下游按业务判必填。
fn str_list(payload: &Value, key: &str) -> Vec<String> {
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
    fn structural_violation(&self, issue_id: &str, facts: &DiffFacts) -> Option<(String, String)> {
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
