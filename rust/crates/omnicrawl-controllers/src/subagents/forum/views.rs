use serde_json::{json, Value};

use super::model::normalize_repo_path;
use super::store::clamp_chars;
use super::*;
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
