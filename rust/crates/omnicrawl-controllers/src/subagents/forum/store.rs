use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use omnicrawl_session::redaction::redact_sensitive_text;
use serde_json::{json, Value};

use super::model::{normalize_repo_path, ForumState};
use super::*;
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
pub(super) fn prepare_title(raw: &str, imperative: bool) -> Result<String, ForumError> {
    let trimmed = raw.trim();
    validate_title(trimmed, imperative)?;
    Ok(clean_text(trimmed, MAX_ISSUE_TITLE_CHARS))
}

/// 去首尾空白 + 脱敏 + 按字符截断。顺序固定：先脱敏再截断，避免把凭据切一半漏网。
pub(super) fn clean_text(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    clamp_chars(&redact_sensitive_text(trimmed), limit)
}

pub(super) fn clamp_chars(text: &str, limit: usize) -> String {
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
