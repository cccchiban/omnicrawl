use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use super::ops::{required_str, str_list};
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

    pub(super) fn argument(message: impl Into<String>) -> Self {
        Self::new(codes::ARGUMENT_INVALID, message)
    }

    pub(super) fn not_moderator(action: &str) -> Self {
        Self::new(codes::NOT_MODERATOR, format!("{action} 只能由主代理执行。"))
    }

    pub(super) fn not_assignee(action: &str) -> Self {
        Self::new(
            codes::NOT_ASSIGNEE,
            format!("{action} 只能由该 Issue 的 assignee 执行。"),
        )
    }

    pub(super) fn close_forbidden(action: &str) -> Self {
        Self::new(
            codes::CLOSE_FORBIDDEN,
            format!("{action} 只允许开单人或主代理执行，执行方只能请求关闭。"),
        )
    }

    pub(super) fn thread_not_found(thread_id: &str) -> Self {
        Self::new(
            codes::THREAD_NOT_FOUND,
            format!("Thread 不存在：{thread_id}。"),
        )
    }

    pub(super) fn thread_closed(thread_id: &str) -> Self {
        Self::new(
            codes::THREAD_CLOSED,
            format!("Thread 已结束，不能再发言：{thread_id}。"),
        )
    }

    pub(super) fn issue_not_found(issue_id: &str) -> Self {
        Self::new(
            codes::ISSUE_NOT_FOUND,
            format!("Issue 不存在：{issue_id}。"),
        )
    }

    pub(super) fn issue_terminal(issue_id: &str, status: IssueStatus) -> Self {
        Self::new(
            codes::ISSUE_TERMINAL,
            format!(
                "Issue {issue_id} 已是终态（{}），不能再迁移。",
                status.as_str()
            ),
        )
    }

    pub(super) fn transition_invalid(from: IssueStatus, to: IssueStatus) -> Self {
        Self::new(
            codes::TRANSITION_INVALID,
            format!("不允许的状态迁移：{} → {}。", from.as_str(), to.as_str()),
        )
    }

    pub(super) fn evidence_required() -> Self {
        Self::new(
            codes::EVIDENCE_REQUIRED,
            "开 Issue 必须带 evidence：至少给出 code_location 或可复算的 command。",
        )
    }

    pub(super) fn fix_post_required(issue_id: &str) -> Self {
        Self::new(
            codes::FIX_POST_REQUIRED,
            format!("Issue {issue_id} 还没有 fix 帖，不能请求关闭。"),
        )
    }

    pub(super) fn review_required(issue_id: &str, target: &str) -> Self {
        Self::new(
            codes::REVIEW_REQUIRED,
            format!("Issue {issue_id} 缺少进入 {target} 所需的 review 帖。"),
        )
    }

    pub(super) fn resolution_required(status: IssueStatus) -> Self {
        Self::new(
            codes::RESOLUTION_REQUIRED,
            format!("迁移到 {} 必须写明原因（resolution）。", status.as_str()),
        )
    }

    pub(super) fn limit_reached(what: &str, max: usize) -> Self {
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

    pub(super) fn as_value(&self) -> Value {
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
    pub(super) fn as_value(&self) -> Value {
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
    pub(super) next_post_seq: u32,
    pub(super) next_issue_seq: u32,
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
#[derive(Debug)]
pub(super) struct ForumState {
    pub(super) threads: BTreeMap<String, Thread>,
    pub(super) next_thread: u32,
}

/// 论坛本体；克隆只复制句柄，状态共享。
#[derive(Debug, Clone)]
pub struct Forum {
    pub(super) inner: Arc<Mutex<ForumState>>,
    pub(super) retention_seconds: f64,
}
/// 统一的路径归一化：反斜杠转正斜杠、去 `./` 前缀、去首尾空白。
pub(super) fn normalize_repo_path(path: &str) -> String {
    let mut text = path.trim().replace('\\', "/");
    while let Some(rest) = text.strip_prefix("./") {
        text = rest.to_string();
    }
    text.trim_end_matches('/').to_string()
}
/// 任务号硬约束：`task-` + 12 位小写十六进制。权威判据在
/// `omnicrawl-session/src/artifact.rs::is_subagent_task_id`，这里复刻一份只为在入口挡住手误。
pub(super) fn looks_like_task_id(task_id: &str) -> bool {
    let Some(rest) = task_id.strip_prefix("task-") else {
        return false;
    };
    rest.len() == 12
        && rest
            .chars()
            .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase())
}
