//! 会话存储的磁盘读写：目录骨架、索引维护、转录追加与读取、会话生命周期编排。
//!
//! 语义基准是 Python `omnicrawl/state/session.py` 的 `ensure` / `start_session` / `append_event` /
//! `read_session_events` / `list_sessions` / `rename_session` / `export_session_markdown` /
//! `archive_session` / `unarchive_session` / `delete_session` / `discard_empty_session` /
//! `list_project_paths`。两个实现读写同一批文件，所以文件布局、JSON 字节与错误文案都必须一致：
//! 索引是 `index.json`（紧凑 JSON + 换行），转录是 `sessions/<id>.jsonl`（一行一事件），
//! 归档转录落在 `archive/<id>.jsonl`，导出落在 `exports/`。
//!
//! 载荷整理（超长工具输出转 artifact、值级脱敏）委托 `crate::artifact::SessionArtifactStore`，
//! 与 Python `_prepare_event_payload` 同源；跨进程写锁在 `crate::locking`。

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use memmap2::Mmap;
use serde_json::{json, Map, Value};

use crate::artifact::SessionArtifactStore;
use crate::consistency::{build_consistency_report, write_index_backup, SessionConsistencyReport};
use crate::error::SessionStoreError;
use crate::event::SessionEvent;
use crate::index::SessionIndexEntry;
use crate::locking::{
    append_text_line, atomic_write_text, process_lock_for_root, DurableWritePolicy,
    ProcessFileLock, ProcessLockGuard,
};
use crate::naming::{
    clean_title, new_session_id, normalize_relative_file_path, normalize_session_id,
    EMPTY_SESSION_EVENT_TYPES,
};
use crate::projection::{active_session_events_owned, TURN_UNDONE_EVENT_TYPE};
use crate::prompt_history::{clean_prompt_display, PromptHistoryEntry, PromptHistoryStore};
use crate::records::{
    read_session_events_with_diagnostics as read_events_with_diagnostics, SessionEventReadResult,
};
use crate::undo::{build_undo_plan, SessionUndoPlan};

/// `session_started` 载荷里的运行时身份。
///
/// Python 记的是源码哈希与已加载模块（依赖解释器环境），内核记自己的实现版本；
/// 这个字段不参与跨实现比对。
pub fn kernel_runtime_identity() -> Value {
    json!({
        "implementation": "omnicrawl-kernel",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// 新建会话的返回值（对应 Python 那边从 `SessionState` 取用的几个字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedSession {
    pub session_id: String,
    pub title: String,
    pub event_count: u64,
    pub last_event_type: String,
}

/// `list_sessions` 的筛选条件：工作区/项目路径、归档可见性与条数。
///
/// `project_path` 优先于 `workspace_root`（与 Python 的关键字参数一致）。
#[derive(Debug, Clone)]
pub struct SessionListQuery<'a> {
    pub workspace_root: Option<&'a str>,
    pub project_path: Option<&'a str>,
    pub limit: usize,
    pub include_archived: bool,
    pub archived_only: bool,
    /// 隐藏还没有任何消息的空占位会话（见 `SessionStore::is_empty_placeholder`）。
    ///
    /// 默认关：Python 的 `list_sessions` 会把占位会话一起返回，对照数据集按那个口径固定。
    /// 面向用户的列表（宿主 `/sessions`、设置面板、HTTP `/sessions`）打开它——占位会话
    /// 既恢复不出内容，也不该占掉「最近会话」的名额。
    pub exclude_empty_placeholders: bool,
    /// `exclude_empty_placeholders` 的例外：这条会话即使是空占位也照列。
    ///
    /// 内核传当前会话：刚 `/new` 完还没说话时，列表里看不到自己那条才是怪事。
    pub keep_empty_placeholder: Option<&'a str>,
}

impl Default for SessionListQuery<'_> {
    fn default() -> Self {
        Self {
            workspace_root: None,
            project_path: None,
            limit: 10,
            include_archived: false,
            archived_only: false,
            exclude_empty_placeholders: false,
            keep_empty_placeholder: None,
        }
    }
}

pub struct SessionStore {
    root: PathBuf,
    index_path: PathBuf,
    sessions_dir: PathBuf,
    history_path: PathBuf,
    write_lock: Mutex<()>,
    process_lock: Arc<ProcessFileLock>,
    policy: DurableWritePolicy,
}

/// 写路径的持锁凭据：先进程内锁、再跨进程文件锁（顺序固定，避免交叉死锁）。
struct WriteAccess<'a> {
    _thread: MutexGuard<'a, ()>,
    _process: ProcessLockGuard<'a>,
}

impl SessionStore {
    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self::open_with_policy(root, DurableWritePolicy::default())
    }

    pub fn open_with_policy(root: impl Into<PathBuf>, policy: DurableWritePolicy) -> Self {
        let root = root.into();
        Self {
            index_path: root.join("index.json"),
            sessions_dir: root.join("sessions"),
            history_path: root.join("history.jsonl"),
            process_lock: process_lock_for_root(&root),
            write_lock: Mutex::new(()),
            policy,
            root,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 建目录骨架与索引文件；已就绪时直接返回。
    pub fn ensure(&self) -> Result<(), SessionStoreError> {
        for relative in [
            "sessions",
            "artifacts",
            "summaries",
            "exports",
            "archive",
            "archive/compacted",
        ] {
            let path = self.root.join(relative);
            fs::create_dir_all(&path).map_err(|error| io_error("创建会话目录", &path, &error))?;
        }
        if !self.index_path.exists() {
            self.save_entries(&[])?;
        }
        if !self.history_path.exists() {
            File::create(&self.history_path)
                .map_err(|error| io_error("创建历史文件", &self.history_path, &error))?;
        }
        Ok(())
    }

    /// 新建会话并立即写入 `session_started` 事件。
    pub fn start_session(
        &self,
        workspace_root: &str,
        title: &str,
        now: DateTime<Utc>,
    ) -> Result<CreatedSession, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;

        let entries = self.load_entries()?;
        let session_id = self.allocate_session_id(&entries, now)?;
        let workspace = resolve_path_text(workspace_root);
        let title = {
            let cleaned = clean_title(title);
            if cleaned.is_empty() {
                "新会话".to_string()
            } else {
                cleaned
            }
        };
        let entry = SessionIndexEntry {
            session_id: session_id.clone(),
            title: title.clone(),
            workspace_root: workspace.clone(),
            path: format!("sessions/{session_id}.jsonl"),
            created_at: now,
            updated_at: now,
            event_count: 0,
            message_count: 0,
            last_event_type: String::new(),
            archived_at: None,
        };
        let mut entries = entries;
        entries.push(entry);
        self.save_entries(&entries)?;

        let payload = json!({
            "workspace_root": workspace,
            "title": title,
            "runtime": kernel_runtime_identity(),
        });
        let event = self.append_event_locked(
            &session_id,
            "session_started",
            as_object(payload),
            None,
            now,
            None,
        )?;

        Ok(CreatedSession {
            session_id: event.session_id,
            title,
            event_count: 1,
            last_event_type: "session_started".to_string(),
        })
    }

    /// 追加一个事件并更新索引。
    pub fn append_event(
        &self,
        session_id: &str,
        event_type: &str,
        payload: Map<String, Value>,
        parent_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<SessionEvent, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        self.append_event_locked(session_id, event_type, payload, parent_id, now, None)
    }

    fn append_event_locked(
        &self,
        session_id: &str,
        event_type: &str,
        payload: Map<String, Value>,
        parent_id: Option<&str>,
        now: DateTime<Utc>,
        undo_plan: Option<&SessionUndoPlan>,
    ) -> Result<SessionEvent, SessionStoreError> {
        let session_id = normalize_session_id(session_id)?;
        let mut entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        let payload = as_object(self.artifact_store().prepare_event_payload(
            &session_id,
            event_type,
            Some(&Value::Object(payload)),
        )?);
        let event = SessionEvent::create(&session_id, event_type, payload, parent_id, now)?;

        let entry = &mut entries[index];
        let path = self.session_path(&entry.path)?;
        if event.event_type == TURN_UNDONE_EVENT_TYPE {
            let mut active = active_session_events_owned(read_events_from_path(&path)?);
            if let Some(plan) = undo_plan {
                let current = build_undo_plan(&session_id, &active)?;
                if current.event_ids != plan.event_ids {
                    return Err(SessionStoreError::new(
                        "最近一轮在回退期间发生变化，已取消回退。",
                    ));
                }
            }
            let hidden = crate::projection::hidden_event_ids(std::slice::from_ref(&event));
            active.retain(|item| !hidden.contains(&item.event_id));
            crate::consistency::update_active_fields(entry, &active);
        }
        update_entry_after_event(entry, &event);
        let line = format!("{}\n", event.to_json_line());
        append_text_line(&path, &line, self.policy.fsync).map_err(|error| {
            SessionStoreError::new(format!("写入会话转录失败：{}，{error}", path.display()))
        })?;

        self.save_entries(&entries)?;
        Ok(event)
    }

    /// 读取会话转录；坏行记为诊断并跳过（与 Python 一致）。
    pub fn read_events(&self, session_id: &str) -> Result<Vec<SessionEvent>, SessionStoreError> {
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        let path = self.session_path(&entries[index].path)?;
        read_events_from_path(&path)
    }

    /// 回退投影后的有效事件流：对齐 Python 公开的 `read_session_events`。
    ///
    /// 与 `read_events` 的差别只在有 `turn_undone` 时：被回退轮次的事件与 `turn_undone` 自身都不出现。
    /// 上下文重建、证据召回、历史投影与 UI 回放走这一条；一致性扫描等需要看原始转录的场景用 `read_events`。
    pub fn read_active_events(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionEvent>, SessionStoreError> {
        Ok(active_session_events_owned(self.read_events(session_id)?))
    }

    /// 最后一条**有效**事件的类型。
    ///
    /// 退出收尾只需要这个值来决定是否补写 `session_closed`；走索引可以避免为了
    /// 一个字段把整份转录读进内存。索引在每次 `append_event` 后同步更新。
    ///
    /// 索引为空（旧索引）或停在 `turn_undone` 上时回退到有效事件流：回退事件本身
    /// 不参与投影，最后一条有效事件的类型可能与索引里的原始类型不同。
    pub fn last_active_event_type(
        &self,
        session_id: &str,
    ) -> Result<Option<String>, SessionStoreError> {
        let entry = self.entry_of(session_id)?;
        let value = entry.last_event_type.trim();
        if value.is_empty() || value == crate::projection::TURN_UNDONE_EVENT_TYPE {
            let events = self.read_active_events(session_id)?;
            return Ok(events.last().map(|event| event.event_type.clone()));
        }
        Ok(Some(value.to_string()))
    }

    /// 提示历史存储（`history.jsonl`）：与 Python `SessionStore.prompt_history` 同义。
    pub fn prompt_history(&self) -> PromptHistoryStore {
        PromptHistoryStore::open(&self.history_path, self.policy.fsync)
    }

    /// 追加一条用户提示历史（`history.jsonl`），与其它会话写入共用同一把跨进程写锁。
    ///
    /// 提示历史独立于会话转录：只供输入框上箭头回看与 `/history` 查询，不进入模型上下文。
    pub fn append_prompt_history(
        &self,
        display: &str,
        project: &str,
        session_id: &str,
        pasted_contents: Option<Map<String, Value>>,
        now: Option<DateTime<Utc>>,
    ) -> Result<Option<PromptHistoryEntry>, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        self.prompt_history()
            .append(display, project, session_id, pasted_contents, now)
    }

    /// `history.jsonl` 尚无有效记录时，用各会话转录里的 `user_message` 回填提示历史。
    ///
    /// 补齐提示历史写入之前，用户提问只落在会话转录里；升级后首次打开会话时从索引里
    /// 有消息的会话重建一次，输入框上键才能串起升级前各会话的提问。已有提示历史时
    /// 直接返回 0，不重复扫描转录。后台回合（`visibility=background`）与已回退的回合
    /// 不算用户亲手提交的提示，跳过。
    pub fn backfill_prompt_history_from_sessions(&self) -> Result<usize, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let history = self.prompt_history();
        let (existing, _) = history.read_entries_with_diagnostics()?;
        if !existing.is_empty() {
            return Ok(0);
        }
        let entries = self.load_entries()?;
        let mut records: Vec<(DateTime<Utc>, String, String, String)> = Vec::new();
        for entry in &entries {
            if entry.message_count == 0 {
                continue;
            }
            let Ok(events) = self.read_events_locked(entry) else {
                continue;
            };
            for event in active_session_events_owned(events) {
                if event.event_type != "user_message" {
                    continue;
                }
                if event.payload.get("visibility").and_then(Value::as_str)
                    == Some("background")
                {
                    continue;
                }
                let Some(content) = event.payload.get("content").and_then(Value::as_str) else {
                    continue;
                };
                let display = clean_prompt_display(content);
                if display.trim().is_empty() {
                    continue;
                }
                records.push((
                    event.created_at,
                    display,
                    entry.workspace_root.clone(),
                    entry.session_id.clone(),
                ));
            }
        }
        records.sort_by_key(|(created_at, ..)| *created_at);
        let fallback_project = std::env::current_dir()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string());
        let mut lines: Vec<String> = Vec::with_capacity(records.len());
        for (created_at, display, project, session_id) in records {
            let created =
                PromptHistoryEntry::create(&display, &project, &session_id, None, Some(created_at))
                    .or_else(|_| {
                        PromptHistoryEntry::create(
                            &display,
                            &fallback_project,
                            &session_id,
                            None,
                            Some(created_at),
                        )
                    });
            let Ok(item) = created else {
                continue;
            };
            lines.push(serde_json::to_string(&item.to_dict()).expect("提示历史可序列化"));
        }
        if lines.is_empty() {
            return Ok(0);
        }
        append_text_line(&self.history_path, &lines.join("\n"), self.policy.fsync)
            .map_err(|error| {
                SessionStoreError::new(format!(
                    "写入提示历史失败：{}，{error}",
                    self.history_path.display()
                ))
            })?;
        Ok(lines.len())
    }

    /// 读取转录并收集版本/损坏诊断（对应 Python `read_session_events_with_diagnostics`）。
    ///
    /// 与 `read_events` 的差别是坏行不静默丢弃：诊断随结果一起返回。未知会话照旧报错——
    /// Python 侧也是先 `load_session` 再读。
    pub fn read_session_events_with_diagnostics(
        &self,
        session_id: &str,
    ) -> Result<SessionEventReadResult, SessionStoreError> {
        let entry = self.entry_of(session_id)?;
        let path = self.session_path(&entry.path)?;
        read_events_with_diagnostics(&path, Some(&entry.session_id), Some(&entry.path))
    }

    /// 把被压缩窗口的原始事件写入二级归档，返回 archive_id。
    ///
    /// 归档目录为 `archive/compacted/<session_id>/<archive_id>.jsonl`，与整会话归档隔离；
    /// 每条事件一行 JSON，调用方传入与 Session 事件同构的 dict。归档失败不阻塞压缩主流程，
    /// 由调用方按 warning 处理。
    pub fn archive_compacted_events(
        &self,
        session_id: &str,
        events: &[Value],
        archive_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<String, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        // 不存在时抛错：归档只允许落在已有会话名下。
        self.entry_index(&entries, &session_id)?;

        let safe_archive_id = match archive_id {
            None => generated_archive_id(now),
            Some("") => generated_archive_id(now),
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(SessionStoreError::new("archive_id 必须是非空字符串。"));
                }
                if trimmed.contains('/')
                    || trimmed.contains(char::from(92))
                    || trimmed.contains(char::from(0))
                {
                    return Err(SessionStoreError::new("archive_id 不能包含路径分隔符。"));
                }
                trimmed.to_string()
            }
        };

        let compacted_dir = self.root.join("archive").join("compacted");
        let session_dir = compacted_dir.join(&session_id);
        if !is_within(&session_dir, &compacted_dir) {
            return Err(SessionStoreError::new(format!(
                "会话归档目录越界：{session_id}"
            )));
        }
        fs::create_dir_all(&session_dir)
            .map_err(|error| io_error("创建压缩归档目录", &session_dir, &error))?;
        let path = session_dir.join(format!("{safe_archive_id}.jsonl"));
        if !is_within(&path, &session_dir) {
            return Err(SessionStoreError::new("归档路径越界。"));
        }

        let lines: Vec<String> = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap_or_default())
            .collect();
        append_text_line(
            &path,
            &lines.join(
                "
",
            ),
            self.policy.fsync,
        )
        .map_err(|error| {
            SessionStoreError::new(format!("写入压缩事件归档失败：{}，{error}", path.display()))
        })?;
        Ok(safe_archive_id)
    }

    /// 读取该会话全部压缩归档事件，按 archive_id 字典序合并。
    ///
    /// 返回的事件 dict 与 `SessionEvent::to_dict()` 同构，可转回 SourceEvent
    /// 供精确证据恢复使用；不含归档则返回空列表。
    pub fn read_compacted_events(&self, session_id: &str) -> Result<Vec<Value>, SessionStoreError> {
        self.ensure()?;
        let session_id = normalize_session_id(session_id)?;
        let compacted_dir = self.root.join("archive").join("compacted");
        let session_dir = compacted_dir.join(&session_id);
        if !is_within(&session_dir, &compacted_dir) {
            return Err(SessionStoreError::new(format!(
                "会话归档目录越界：{session_id}"
            )));
        }
        if !session_dir.is_dir() {
            return Ok(Vec::new());
        }

        let mut paths: Vec<PathBuf> = fs::read_dir(&session_dir)
            .map_err(|error| io_error("读取压缩归档目录", &session_dir, &error))?
            .filter_map(|item| item.ok())
            .map(|item| item.path())
            .filter(|path| path.extension().map(|ext| ext == "jsonl").unwrap_or(false))
            .collect();
        paths.sort();

        let mut events: Vec<Value> = Vec::new();
        for path in paths {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(parsed) = serde_json::from_str::<Value>(line) {
                    if parsed.is_object() {
                        events.push(parsed);
                    }
                }
            }
        }
        Ok(events)
    }

    /// 列出索引里的全部会话：按更新时间倒序（同刻按创建时间倒序），不过滤归档也不截断。
    ///
    /// 这是给内核内部扫描用的「全量视图」；要 Python `list_sessions()` 的语义
    /// （默认隐藏归档、上限 10 条）用 `list_sessions_filtered`。
    pub fn list_sessions(&self) -> Result<Vec<SessionIndexEntry>, SessionStoreError> {
        let mut entries = self.keep_existing(self.load_entries()?);
        entries.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.created_at.cmp(&left.created_at))
        });
        Ok(entries)
    }

    /// 带筛选的会话列表：对齐 Python `list_sessions` 的工作区/项目、归档与条数语义。
    ///
    /// 排序只按更新时间倒序且保持稳定（同刻按索引顺序），与 Python 的 `reverse=True` 一致；
    /// `limit` 按 `max(1, min(100, limit))` 收敛，避免调用方传 0 或超大值。
    pub fn list_sessions_filtered(
        &self,
        query: &SessionListQuery<'_>,
    ) -> Result<Vec<SessionIndexEntry>, SessionStoreError> {
        self.ensure()?;
        let mut entries = self.keep_existing(self.load_entries()?);
        let filter_path = query.project_path.or(query.workspace_root);
        if let Some(raw) = filter_path {
            let workspace = resolve_path_text(raw);
            entries.retain(|entry| entry.workspace_root == workspace);
        }
        if query.archived_only {
            entries.retain(|entry| entry.archived_at.is_some());
        } else if !query.include_archived {
            entries.retain(|entry| entry.archived_at.is_none());
        }
        if query.exclude_empty_placeholders {
            let keep = query.keep_empty_placeholder;
            entries.retain(|entry| {
                Some(entry.session_id.as_str()) == keep || !self.is_empty_placeholder(entry)
            });
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
        let limit = query.limit.clamp(1, 100);
        entries.truncate(limit);
        Ok(entries)
    }

    /// 是否为空占位会话：还没有任何消息、未归档，且转录里除了
    /// `EMPTY_SESSION_EVENT_TYPES` 之外什么都没有。
    ///
    /// 与 `discard_empty_session` 同一判据，只是不删文件——列表用它把占位会话藏起来。
    /// 索引能直接判定的情形（只有 `session_started`）不读转录：会话目录里这类占位
    /// 动辄上千条，逐条读盘会把 `/sessions` 拖成秒级。
    pub fn is_empty_placeholder(&self, entry: &SessionIndexEntry) -> bool {
        if entry.archived_at.is_some() || entry.message_count > 0 {
            return false;
        }
        if entry.event_count == 1 && entry.last_event_type == "session_started" {
            return true;
        }
        if entry.event_count == 0
            || (entry.last_event_type != TURN_UNDONE_EVENT_TYPE
                && !EMPTY_SESSION_EVENT_TYPES.contains(&entry.last_event_type.as_str()))
        {
            // 最后一条是业务事件：不用读转录就能判定不是占位。
            return entry.event_count == 0;
        }
        let Ok(events) = self.read_events_locked(entry) else {
            return false;
        };
        active_session_events_owned(events)
            .iter()
            .all(|event| EMPTY_SESSION_EVENT_TYPES.contains(&event.event_type.as_str()))
    }

    /// 列出索引中出现过的项目路径：按大小写折叠去重，再按同一折叠键排序。
    pub fn list_project_paths(
        &self,
        include_archived: bool,
    ) -> Result<Vec<String>, SessionStoreError> {
        self.ensure()?;
        let entries = self.load_entries()?;
        let mut seen: Vec<(String, String)> = Vec::new();
        for entry in entries {
            if !include_archived && entry.archived_at.is_some() {
                continue;
            }
            let key = entry.workspace_root.to_lowercase();
            if seen.iter().all(|(existing, _)| existing != &key) {
                seen.push((key, entry.workspace_root));
            }
        }
        seen.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(seen.into_iter().map(|(_, value)| value).collect())
    }

    /// 更新会话标题：先写 `session_renamed` 事件，再刷新索引条目。
    ///
    /// 标题是可恢复元数据，不能只改 `index.json`；索引重建时靠这条事件还原最后一次命名。
    pub fn rename_session(
        &self,
        session_id: &str,
        title: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionIndexEntry, SessionStoreError> {
        let cleaned = clean_title(title);
        if cleaned.is_empty() {
            return Err(SessionStoreError::new("会话标题不能为空。"));
        }
        self.append_event(
            session_id,
            "session_renamed",
            as_object(json!({ "title": cleaned })),
            None,
            now,
        )?;
        self.entry_of(session_id)
    }

    /// 把用户主动导出的会话 Markdown 写进 `exports/`，并记一条 `session_exported` 事件。
    ///
    /// 事件只存相对路径，不把整份 Markdown 写回转录，避免转录重复膨胀。
    pub fn export_session_markdown(
        &self,
        session_id: &str,
        markdown_text: &str,
        now: DateTime<Utc>,
    ) -> Result<PathBuf, SessionStoreError> {
        if markdown_text.trim().is_empty() {
            return Err(SessionStoreError::new("导出内容不能为空。"));
        }
        self.ensure()?;
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        self.entry_index(&entries, &session_id)?;

        let filename = format!(
            "chat_export_{session_id}_{}.md",
            now.format("%Y%m%d_%H%M%S")
        );
        let path = self.root.join("exports").join(&filename);
        if !is_within(&path, &self.root) {
            return Err(SessionStoreError::new(format!("导出路径越界：{filename}")));
        }
        fs::write(&path, markdown_text).map_err(|error| io_error("写入会话导出", &path, &error))?;
        let relative = relative_posix(&path, &self.root)?;
        self.append_event(
            &session_id,
            "session_exported",
            as_object(json!({ "path": relative, "format": "markdown" })),
            None,
            now,
        )?;
        Ok(path)
    }

    /// 归档会话：把转录移进 `archive/` 并从默认列表隐藏。
    ///
    /// 只移动 JSONL，不动 artifact、summary 与 export；事件里同时留下旧路径与归档路径，
    /// 便于索引重建时看出归档动作。
    pub fn archive_session(
        &self,
        session_id: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionIndexEntry, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        if entries[index].archived_at.is_some() {
            return Err(SessionStoreError::new(format!(
                "会话已在归档中：{session_id}"
            )));
        }
        let archive_path = format!("archive/{session_id}.jsonl");
        let payload = json!({
            "previous_path": entries[index].path,
            "archive_path": archive_path,
        });
        self.append_event_locked(
            &session_id,
            "session_archived",
            as_object(payload),
            None,
            now,
            None,
        )?;
        let entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        let entry = entries[index].clone();
        self.move_session_file(&entry, &archive_path)?;
        self.replace_entry(&entry, &archive_path, Some(now), now)?;
        self.entry_of(&session_id)
    }

    /// 取消归档：把转录移回 `sessions/`，供 `/resume` 继续写入。
    pub fn unarchive_session(
        &self,
        session_id: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionIndexEntry, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        if entries[index].archived_at.is_none() {
            return Ok(entries[index].clone());
        }
        let active_path = format!("sessions/{session_id}.jsonl");
        let payload = json!({
            "previous_path": entries[index].path,
            "active_path": active_path,
        });
        self.append_event_locked(
            &session_id,
            "session_unarchived",
            as_object(payload),
            None,
            now,
            None,
        )?;
        let entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        let entry = entries[index].clone();
        self.move_session_file(&entry, &active_path)?;
        self.replace_entry(&entry, &active_path, None, now)?;
        self.entry_of(&session_id)
    }

    /// 彻底删除会话：移除转录、关联 artifact 目录与索引条目。不可逆，调用方自行确认。
    pub fn delete_session(&self, session_id: &str) -> Result<(), SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        self.remove_session_files(&entries[index], &session_id)?;
        Ok(())
    }

    /// 清理幽灵会话：索引里指向的转录文件已经不在了，就把这条记录删掉。
    ///
    /// 索引与转录是两份文件，用户清理磁盘、杀进程删目录、手动删 `sessions/*.jsonl`
    /// 之后，`index.json` 仍会留着这些 id——列表里看得见，点进去只会「加载失败」。
    /// 这里按「转录是否还在」判定，没有幽灵条目时不碰磁盘；有则先备份索引再写回。
    ///
    /// 返回被清掉的会话 id（按索引顺序）。
    pub fn prune_missing_sessions(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<String>, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let entries = self.load_entries()?;
        let (keep, dropped): (Vec<SessionIndexEntry>, Vec<SessionIndexEntry>) = entries
            .into_iter()
            .partition(|entry| self.transcript_exists(entry));
        if dropped.is_empty() {
            return Ok(Vec::new());
        }
        // 与 `rebuild_index` 同口径：改索引前先在同目录留一份带时间戳的备份。
        write_index_backup(&self.index_path, now)?;
        self.save_entries(&keep)?;
        Ok(dropped.into_iter().map(|entry| entry.session_id).collect())
    }

    /// 索引条目指向的转录文件是否还在（路径越界按「不存在」处理）。
    fn transcript_exists(&self, entry: &SessionIndexEntry) -> bool {
        match self.session_path(&entry.path) {
            Ok(path) => path.is_file(),
            Err(_) => false,
        }
    }

    /// 滤掉转录已被删掉的索引条目，只留真正能打开的会话。
    ///
    /// 列表路径上做这件事，是让「幽灵条目」连露面的机会都没有；要把索引里的记录
    /// 真正删掉用 `prune_missing_sessions`。这里只读不写：列表调用频繁，不该带副作用。
    fn keep_existing(&self, entries: Vec<SessionIndexEntry>) -> Vec<SessionIndexEntry> {
        entries
            .into_iter()
            .filter(|entry| self.transcript_exists(entry))
            .collect()
    }

    /// 删除还没有真实聊天内容的空会话，返回是否真的删掉。
    ///
    /// 只有「索引计数为 0、未归档、且事件流全部属于空会话事件类型」才删：占位会话不该出现在历史里，
    /// 但任何业务事件（用户消息、回复、工具结果、重命名、导出、归档）都会让它留下。
    pub fn discard_empty_session(&self, session_id: &str) -> Result<bool, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        let entry = entries[index].clone();
        if entry.archived_at.is_some() || entry.message_count > 0 {
            return Ok(false);
        }
        let events = active_session_events_owned(self.read_events_locked(&entry)?);
        let has_business_event = events
            .iter()
            .any(|event| !EMPTY_SESSION_EVENT_TYPES.contains(&event.event_type.as_str()));
        if has_business_event {
            return Ok(false);
        }
        self.remove_session_files(&entry, &session_id)?;
        Ok(true)
    }

    /// 算出最近一轮的稳定事件计划（只读，不改转录）。
    ///
    /// 调用方拿到计划后做副作用预检（工作区快照恢复），再回 `commit_undo_plan` 提交。
    pub fn prepare_undo_last_turn(
        &self,
        session_id: &str,
    ) -> Result<SessionUndoPlan, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        let active = active_session_events_owned(self.read_events_locked(&entries[index])?);
        build_undo_plan(&session_id, &active)
    }

    /// 提交回退：确认计划仍指向最后一轮后追加 `turn_undone`，返回该事件。
    ///
    /// 与 Python 的差异：时间戳由调用方传入（内核不读系统时钟），Python 侧用当前时间。
    pub fn commit_undo_plan(
        &self,
        plan: &SessionUndoPlan,
        side_effects_reverted: bool,
        now: DateTime<Utc>,
    ) -> Result<SessionEvent, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;

        let payload = json!({
            "event_ids": plan.event_ids,
            "user_event_id": plan.user_event_id,
            "assistant_event_id": match plan.assistant_event_id.as_deref() {
                Some(event_id) => Value::String(event_id.to_string()),
                None => Value::Null,
            },
            "message_count": plan.message_count(),
            "kind": plan.kind,
            "side_effects_reverted": side_effects_reverted,
        });
        self.append_event_locked(
            &plan.session_id,
            TURN_UNDONE_EVENT_TYPE,
            as_object(payload),
            None,
            now,
            Some(plan),
        )
    }

    /// 兼容入口：只做逻辑回退（准备 + 提交），不走副作用预检。
    pub fn undo_last_turn(
        &self,
        session_id: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionEvent, SessionStoreError> {
        let plan = self.prepare_undo_last_turn(session_id)?;
        self.commit_undo_plan(&plan, false, now)
    }

    /// 一致性扫描：只读检查索引、转录与 artifact，不改任何文件。
    pub fn check_consistency(&self) -> Result<SessionConsistencyReport, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        self.build_consistency_report_locked()
    }

    /// 按磁盘转录重建 `index.json`：`apply` 为假只返回诊断与建议索引，为真则先备份再写回。
    ///
    /// 只重写索引条目，不删转录、artifact 或任何无法判断归属的数据。
    pub fn rebuild_index(
        &self,
        apply: bool,
        now: DateTime<Utc>,
    ) -> Result<SessionConsistencyReport, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let report = self.build_consistency_report_locked()?;
        if !apply {
            return Ok(report);
        }
        let backup = write_index_backup(&self.index_path, now)?;
        self.save_entries(&report.proposed_entries)?;
        Ok(report.with_applied(backup.map(|path| path_to_posix(&path))))
    }

    /// 持写锁期间构建一致性报告；读取注入 SessionStore 自己的路径边界检查。
    fn build_consistency_report_locked(
        &self,
    ) -> Result<SessionConsistencyReport, SessionStoreError> {
        let entries = self.load_entries()?;
        build_consistency_report(&self.root, &entries, |path, session_id| {
            self.read_events_for_consistency(path, session_id)
        })
    }

    /// 一致性扫描专用读取：校验路径边界后解析 JSONL（坏行只留诊断）。
    fn read_events_for_consistency(
        &self,
        path: &Path,
        session_id: &str,
    ) -> Result<Vec<SessionEvent>, SessionStoreError> {
        let Some(relative) = relative_under_root(path, &self.root) else {
            return Err(SessionStoreError::new(format!(
                "会话路径越界：{}",
                path.display()
            )));
        };
        let relative = posix_of(&relative)?;
        let result = crate::records::read_session_events_with_diagnostics(
            path,
            Some(session_id),
            Some(&relative),
        )?;
        Ok(result.events)
    }

    /// 读取会话 artifact 文本：路径规范化、会话归属与目录边界校验后返回内容。
    pub fn read_artifact_text(
        &self,
        session_id: &str,
        artifact_path: &str,
    ) -> Result<String, SessionStoreError> {
        let session_id = normalize_session_id(session_id)?;
        self.artifact_store().read_text(&session_id, artifact_path)
    }

    /// artifact 根目录（`artifacts/`）。
    pub fn artifacts_root(&self) -> PathBuf {
        self.artifact_store().artifacts_root()
    }

    /// 会话 artifact 目录（`artifacts/<会话 id>/`）：undo 快照等附属文件落在这里。
    pub fn session_artifacts_dir(&self, session_id: &str) -> Result<PathBuf, SessionStoreError> {
        self.artifact_store()
            .ensure_session_artifacts_dir(session_id)
    }

    /// 把完整工具输出写进当前会话 artifact，返回相对路径（供批次输出预算使用）。
    pub fn write_tool_result_artifact(
        &self,
        session_id: &str,
        output: &str,
    ) -> Result<String, SessionStoreError> {
        let _access = self.exclusive_write()?;
        self.ensure()?;
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        self.entry_index(&entries, &session_id)?;
        self.artifact_store()
            .write_tool_result_artifact(&session_id, output)
    }

    /// 索引里是否有这条会话（含归档），不报错。
    ///
    /// 给「按 id 打开会话」前做存在性检查用：索引里根本没有的 id 拿去重起内核，
    /// 内核只会在握手里回「未找到会话」，宿主却已经把手上那个内核收掉了。
    pub fn has_session(&self, session_id: &str) -> Result<bool, SessionStoreError> {
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        Ok(entries.iter().any(|entry| entry.session_id == session_id))
    }

    /// 按会话 id 取索引条目；不存在时报「未找到会话」。
    fn entry_of(&self, session_id: &str) -> Result<SessionIndexEntry, SessionStoreError> {
        let session_id = normalize_session_id(session_id)?;
        let entries = self.load_entries()?;
        let index = self.entry_index(&entries, &session_id)?;
        Ok(entries[index].clone())
    }

    /// 移动转录到目标相对路径（归档/取消归档共用）：目标必须不存在，源必须存在。
    fn move_session_file(
        &self,
        entry: &SessionIndexEntry,
        destination: &str,
    ) -> Result<(), SessionStoreError> {
        let source_path = self.session_path(&entry.path)?;
        let destination_relative = normalize_relative_file_path(destination)?;
        let destination_path = self.root.join(&destination_relative);
        if !is_within(&destination_path, &self.root) {
            return Err(SessionStoreError::new(format!(
                "会话归档路径越界：{destination}"
            )));
        }
        if let Some(parent) = destination_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| io_error("创建会话归档目录", parent, &error))?;
        }
        if destination_path.exists() {
            return Err(SessionStoreError::new(format!(
                "会话归档目标已存在：{destination}"
            )));
        }
        if !source_path.exists() {
            return Err(SessionStoreError::new(format!(
                "会话转录不存在：{}",
                source_path.display()
            )));
        }
        fs::rename(&source_path, &destination_path).map_err(|error| {
            SessionStoreError::new(format!(
                "移动会话转录失败：{} -> {}，{error}",
                source_path.display(),
                destination_path.display()
            ))
        })
    }

    /// 替换索引里的转录路径与归档状态，保留标题、计数等业务元数据。
    fn replace_entry(
        &self,
        entry: &SessionIndexEntry,
        path: &str,
        archived_at: Option<DateTime<Utc>>,
        updated_at: DateTime<Utc>,
    ) -> Result<(), SessionStoreError> {
        let normalized_path = normalize_relative_file_path(path)?;
        let mut entries = self.load_entries()?;
        let index = self.entry_index(&entries, &entry.session_id)?;
        entries[index].path = normalized_path;
        entries[index].archived_at = archived_at;
        entries[index].updated_at = updated_at;
        self.save_entries(&entries)
    }

    /// 删除转录文件、artifact 目录与索引条目（删除与丢弃空会话共用）。
    fn remove_session_files(
        &self,
        entry: &SessionIndexEntry,
        session_id: &str,
    ) -> Result<(), SessionStoreError> {
        let session_file = self.session_path(&entry.path)?;
        if session_file.exists() {
            fs::remove_file(&session_file)
                .map_err(|error| io_error("删除会话转录", &session_file, &error))?;
        }
        let artifact_dir = self.root.join("artifacts").join(session_id);
        if artifact_dir.is_dir() {
            // 与 Python 的 `ignore_errors=True` 一致：清理失败不影响会话删除。
            let _ = fs::remove_dir_all(&artifact_dir);
        }
        let entries = self.load_entries()?;
        let remaining: Vec<SessionIndexEntry> = entries
            .into_iter()
            .filter(|item| item.session_id != session_id)
            .collect();
        self.save_entries(&remaining)
    }

    fn artifact_store(&self) -> SessionArtifactStore {
        SessionArtifactStore::new(&self.root, self.root.join("artifacts"))
    }

    /// 读持有写锁期间的转录（不重复取锁）。
    fn read_events_locked(
        &self,
        entry: &SessionIndexEntry,
    ) -> Result<Vec<SessionEvent>, SessionStoreError> {
        let path = self.session_path(&entry.path)?;
        read_events_from_path(&path)
    }

    fn load_entries(&self) -> Result<Vec<SessionIndexEntry>, SessionStoreError> {
        if !self.index_path.exists() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(&self.index_path)
            .map_err(|error| io_error("读取会话索引", &self.index_path, &error))?;
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let value: Value = serde_json::from_str(&text).map_err(|error| {
            SessionStoreError::new(format!(
                "会话索引不是合法 JSON：{}，{error}",
                self.index_path.display()
            ))
        })?;
        if !value.is_object() {
            return Err(SessionStoreError::new("会话索引顶层必须是 JSON 对象。"));
        }
        if let Some(version) = value.get("schema_version") {
            if version.as_u64() != Some(u64::from(INDEX_SCHEMA_VERSION)) {
                return Err(SessionStoreError::new(format!(
                    "暂不支持的会话索引版本：{version}。"
                )));
            }
        }
        let Some(items) = value.get("sessions").and_then(Value::as_array) else {
            return Err(SessionStoreError::new(format!(
                "会话索引缺少 sessions 数组：{}",
                self.index_path.display()
            )));
        };
        items.iter().map(SessionIndexEntry::from_dict).collect()
    }

    fn save_entries(&self, entries: &[SessionIndexEntry]) -> Result<(), SessionStoreError> {
        let value = json!({
            "schema_version": INDEX_SCHEMA_VERSION,
            "sessions": entries.iter().map(SessionIndexEntry::to_dict).collect::<Vec<Value>>(),
        });
        let text = format!(
            "{}\n",
            serde_json::to_string(&value).expect("索引条目均可序列化")
        );
        atomic_write_text(&self.index_path, &text, self.policy.fsync).map_err(|error| {
            SessionStoreError::new(format!(
                "原子写入失败：{}，{error}",
                self.index_path.display()
            ))
        })
    }

    fn entry_index(
        &self,
        entries: &[SessionIndexEntry],
        session_id: &str,
    ) -> Result<usize, SessionStoreError> {
        entries
            .iter()
            .position(|entry| entry.session_id == session_id)
            .ok_or_else(|| SessionStoreError::new(format!("未找到会话：{session_id}")))
    }

    /// 转录路径必须落在会话目录内，越界即拒绝（索引由外部写入，不能当作可信输入）。
    fn session_path(&self, relative: &str) -> Result<PathBuf, SessionStoreError> {
        let relative = normalize_relative_file_path(relative)?;
        let path = self.root.join(&relative);
        if !is_within(&path, &self.root) {
            return Err(SessionStoreError::new(format!("会话路径越界：{relative}")));
        }
        Ok(path)
    }

    fn allocate_session_id(
        &self,
        entries: &[SessionIndexEntry],
        now: DateTime<Utc>,
    ) -> Result<String, SessionStoreError> {
        let existing: BTreeSet<&str> = entries
            .iter()
            .map(|entry| entry.session_id.as_str())
            .collect();
        for _ in 0..64 {
            let session_id = new_session_id(now);
            let taken = existing.contains(session_id.as_str())
                || self
                    .sessions_dir
                    .join(format!("{session_id}.jsonl"))
                    .exists();
            if !taken {
                return Ok(session_id);
            }
        }
        Err(SessionStoreError::new("无法分配会话 id：连续撞车。"))
    }

    /// 写路径统一入口：先进程内串行，再取跨进程文件锁；顺序固定，避免交叉死锁。
    ///
    /// 不可重入：内部步骤一律走 `*_locked` 方法，不要在持锁期间再调公开写方法。
    fn exclusive_write(&self) -> Result<WriteAccess<'_>, SessionStoreError> {
        let thread = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let process = self.process_lock.acquire(
            self.policy.lock_timeout_seconds,
            self.policy.lock_poll_seconds,
        )?;
        Ok(WriteAccess {
            _thread: thread,
            _process: process,
        })
    }
}

/// 归档 id：`compact-<UTC 时间戳>-<随机后缀>`；随机后缀复用会话 id 的熵源。
fn generated_archive_id(now: DateTime<Utc>) -> String {
    format!(
        "compact-{}-{}",
        now.format("%Y%m%d-%H%M%S"),
        crate::naming::random_suffix()
    )
}

/// 索引信封版本；与 Python 侧一致，读的时候只认 sessions 数组。
const INDEX_SCHEMA_VERSION: u32 = 1;

/// 读任意转录路径：大文件走只读内存映射，坏行只留诊断。
fn read_events_from_path(path: &Path) -> Result<Vec<SessionEvent>, SessionStoreError> {
    let file = File::open(path).map_err(|error| io_error("读取会话转录", path, &error))?;
    let size = file
        .metadata()
        .map_err(|error| io_error("读取会话转录", path, &error))?
        .len();

    let mut events = Vec::new();
    if size >= TRANSCRIPT_MMAP_THRESHOLD_BYTES {
        // 只读映射：整份转录不复制进堆，逐行解析只借用映射内的切片。
        let mapped =
            unsafe { Mmap::map(&file) }.map_err(|error| io_error("读取会话转录", path, &error))?;
        let text = std::str::from_utf8(&mapped).map_err(|error| {
            io_error(
                "读取会话转录",
                path,
                &std::io::Error::new(std::io::ErrorKind::InvalidData, error),
            )
        })?;
        collect_events(text, &mut events)?;
    } else {
        let text =
            fs::read_to_string(path).map_err(|error| io_error("读取会话转录", path, &error))?;
        collect_events(&text, &mut events)?;
    }
    Ok(events)
}

/// 绝对路径的 posix 写法（对齐 Python `Path.as_posix()`：反斜杠换成正斜杠，盘符保留）。
fn path_to_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// `path` 相对 `root` 的部分。
///
/// 既接受 `path` 直接以 `root` 开头的形态，也接受 `path` 已被 `canonicalize` 规范化过的形态
/// （Windows 上会带 `\\?\` 前缀，与原始 `root` 的字面前缀不同）。
fn relative_under_root(path: &Path, root: &Path) -> Option<PathBuf> {
    if let Ok(relative) = path.strip_prefix(root) {
        return Some(relative.to_path_buf());
    }
    let canonical_root = fs::canonicalize(root).ok()?;
    path.strip_prefix(&canonical_root)
        .ok()
        .map(Path::to_path_buf)
}

/// 相对路径的 posix 写法：逐组件拼成长度非零的 `a/b/c`。
fn posix_of(path: &Path) -> Result<String, SessionStoreError> {
    let parts: Vec<String> = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect();
    if parts.is_empty() {
        return Err(SessionStoreError::new(format!(
            "路径不是有效相对路径：{}",
            path.display()
        )));
    }
    Ok(parts.join("/"))
}

/// 路径相对 `root` 的 posix 写法（事件载荷里的路径统一用正斜杠）。
fn relative_posix(path: &Path, root: &Path) -> Result<String, SessionStoreError> {
    let relative = relative_under_root(path, root)
        .ok_or_else(|| SessionStoreError::new(format!("路径不在会话目录内：{}", path.display())))?;
    posix_of(&relative)
}

/// 索引计数与标题随事件演进，规则与 Python `_update_entry_after_event` 一致。
fn update_entry_after_event(entry: &mut SessionIndexEntry, event: &SessionEvent) {
    entry.event_count += 1;
    entry.updated_at = event.created_at;
    entry.last_event_type = event.event_type.clone();
    if crate::naming::MESSAGE_EVENT_TYPES.contains(&event.event_type.as_str()) {
        entry.message_count += 1;
    }
    if entry.message_count == 1 && event.event_type == "user_message" {
        if let Some(content) = event.payload.get("content").and_then(Value::as_str) {
            if !content.trim().is_empty() {
                entry.title = clean_title(content);
            }
        }
    }
    if event.event_type == "workspace_switched" {
        if let Some(to) = event.payload.get("to").and_then(Value::as_str) {
            if !to.trim().is_empty() {
                entry.workspace_root = resolve_path_text(to);
            }
        }
    }
    if event.event_type == "session_renamed" {
        if let Some(title) = event.payload.get("title").and_then(Value::as_str) {
            if !title.trim().is_empty() {
                entry.title = clean_title(title);
            }
        }
    }
}

fn as_object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// 超过该体量的转录走只读内存映射，避免整份内容复制进内核堆。
const TRANSCRIPT_MMAP_THRESHOLD_BYTES: u64 = 1 << 20;

/// 逐行解析转录文本：空白行跳过，坏行只留一行 stderr 诊断（与 Python 一致）。
fn collect_events(text: &str, events: &mut Vec<SessionEvent>) -> Result<(), SessionStoreError> {
    for (number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            eprintln!("[kernel] 会话转录 JSON 损坏：第 {} 行。", number + 1);
            continue;
        };
        events.push(SessionEvent::from_dict(&value)?);
    }
    Ok(())
}

fn io_error(action: &str, path: &Path, error: &std::io::Error) -> SessionStoreError {
    SessionStoreError::new(format!("{action}失败：{}，{error}", path.display()))
}

/// 路径是否位于 `root` 之内（逐组件比较，避免前缀字符串误判）。
fn is_within(path: &Path, root: &Path) -> bool {
    let mut components = path.components();
    for root_component in root.components() {
        if components.next() != Some(root_component) {
            return false;
        }
    }
    true
}

/// 把工作区路径规范化成 Python `str(Path(...).resolve())` 的形状：
/// 绝对化、折叠 `.` 与 `..`、使用平台分隔符。
pub(crate) fn resolve_path_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = Path::new(trimmed);
    let (prefix, parts): (String, Vec<String>) = if path.is_absolute() {
        let mut components = path.components();
        let prefix = components
            .next()
            .map(|component| component.as_os_str().to_string_lossy().to_string())
            .unwrap_or_default();
        (prefix, Vec::new())
    } else {
        let cwd = std::env::current_dir().unwrap_or_default();
        let mut parts: Vec<String> = cwd
            .components()
            .map(|component| component.as_os_str().to_string_lossy().to_string())
            .collect();
        let prefix = parts.remove(0);
        (prefix, parts)
    };
    let mut collected = parts;
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => {}
            Component::CurDir => {}
            Component::ParentDir => {
                collected.pop();
            }
            Component::Normal(part) => collected.push(part.to_string_lossy().to_string()),
        }
    }
    let separator = std::path::MAIN_SEPARATOR.to_string();
    let joined = collected.join(&separator);
    if prefix.ends_with(&separator) {
        format!("{prefix}{joined}")
    } else {
        format!("{prefix}{separator}{joined}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 退出收尾用的最后类型来自索引；索引停在 `turn_undone` 时回退到有效事件流。
    #[test]
    fn last_active_event_type_reads_the_index_and_handles_undo() {
        let root = std::env::temp_dir().join(format!(
            "omnicrawl-session-last-active-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let store = SessionStore::open(&root);
        store.ensure().expect("会话根应当就绪");
        let session = store
            .start_session("D:/work", "最后类型", Utc::now())
            .expect("应当能建会话");

        assert_eq!(
            store
                .last_active_event_type(&session.session_id)
                .expect("应当读到索引")
                .as_deref(),
            Some("session_started")
        );

        let user = store
            .append_event(
                &session.session_id,
                "user_message",
                json!({"content": "问"})
                    .as_object()
                    .cloned()
                    .expect("载荷是对象"),
                None,
                Utc::now(),
            )
            .expect("应当能追加用户消息");
        assert_eq!(
            store
                .last_active_event_type(&session.session_id)
                .expect("应当读到索引")
                .as_deref(),
            Some("user_message")
        );

        store
            .append_event(
                &session.session_id,
                "turn_undone",
                json!({"event_ids": [user.event_id]})
                    .as_object()
                    .cloned()
                    .expect("载荷是对象"),
                None,
                Utc::now(),
            )
            .expect("应当能追加回退事件");
        // `turn_undone` 自身不参与投影，最后有效事件退回 `session_started`。
        assert_eq!(
            store
                .last_active_event_type(&session.session_id)
                .expect("应当回退到有效事件流")
                .as_deref(),
            Some("session_started")
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// 转录被删掉的会话不出现在列表里，并且能被真正清出索引。
    ///
    /// 复现的是「清理电脑把历史会话删了、索引还留着记录」那种情形：列表里点一条
    /// 已不存在的会话只能加载失败，所以列表先把它藏掉，`prune_missing_sessions`
    /// 再把记录从索引里删干净（删之前备份索引）。
    #[test]
    fn missing_transcripts_are_hidden_and_pruned() {
        let root =
            std::env::temp_dir().join(format!("omnicrawl-session-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let store = SessionStore::open(&root);
        store.ensure().expect("会话根应当就绪");

        let kept = store
            .start_session("D:/work", "还在", Utc::now())
            .expect("应当能建会话");
        let gone = store
            .start_session("D:/work", "被删了", Utc::now())
            .expect("应当能建会话");
        for (session, text) in [(&kept.session_id, "问题"), (&gone.session_id, "问题")] {
            store
                .append_event(
                    session,
                    "user_message",
                    json!({"content": text}).as_object().cloned().unwrap(),
                    None,
                    Utc::now(),
                )
                .expect("应当能追加用户消息");
        }
        // 模拟用户在磁盘上删掉其中一条会话的转录。
        fs::remove_file(
            root.join("sessions")
                .join(format!("{}.jsonl", gone.session_id)),
        )
        .expect("应当能删转录");

        let listed = store
            .list_sessions_filtered(&SessionListQuery::default())
            .expect("应当能列会话");
        let ids: Vec<&str> = listed
            .iter()
            .map(|entry| entry.session_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![kept.session_id.as_str()],
            "被删掉的会话不该列出来"
        );
        // 列表只读：索引此时还是两条，清理要显式调用。
        assert_eq!(
            store.load_entries().expect("应当能读索引").len(),
            2,
            "列会话不改索引"
        );

        let dropped = store
            .prune_missing_sessions(Utc::now())
            .expect("应当能清理幽灵会话");
        assert_eq!(
            dropped,
            vec![gone.session_id.clone()],
            "只清掉文件不在的那条"
        );
        assert_eq!(
            store.load_entries().expect("应当能读索引").len(),
            1,
            "索引里只剩还在的那条"
        );
        assert!(
            !store
                .prune_missing_sessions(Utc::now())
                .expect("再清一次应当为空")
                .len()
                > 0,
            "没有幽灵条目时不该再动索引"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// 0 条的空占位不是会话：列表默认不列它，但确实有内容的会话照列。
    #[test]
    fn empty_placeholders_are_hidden_from_the_session_list() {
        let root = std::env::temp_dir().join(format!(
            "omnicrawl-session-empty-placeholder-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let store = SessionStore::open(&root);
        store.ensure().expect("会话根应当就绪");

        let placeholder = store
            .start_session("D:/work", "", Utc::now())
            .expect("应当能建会话");
        let closed = store
            .start_session("D:/work", "", Utc::now())
            .expect("应当能建会话");
        store
            .append_event(
                &closed.session_id,
                "session_closed",
                Map::new(),
                None,
                Utc::now(),
            )
            .expect("应当能补写关闭事件");
        let talked = store
            .start_session("D:/work", "有内容", Utc::now())
            .expect("应当能建会话");
        store
            .append_event(
                &talked.session_id,
                "user_message",
                json!({"content": "问"}).as_object().cloned().unwrap(),
                None,
                Utc::now(),
            )
            .expect("应当能追加用户消息");

        let visible = store
            .list_sessions_filtered(&SessionListQuery {
                limit: 10,
                exclude_empty_placeholders: true,
                ..SessionListQuery::default()
            })
            .expect("应当能列会话");
        let ids: Vec<&str> = visible
            .iter()
            .map(|entry| entry.session_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![talked.session_id.as_str()],
            "只应留下有内容的会话"
        );

        // Python 口径（默认关）照旧把占位一起列出来，对照数据集才不会漂。
        let all = store
            .list_sessions_filtered(&SessionListQuery::default())
            .expect("应当能列会话");
        assert_eq!(all.len(), 3, "关掉过滤时占位照旧可见");
        let placeholders: Vec<&str> = all
            .iter()
            .filter(|entry| store.is_empty_placeholder(entry))
            .map(|entry| entry.session_id.as_str())
            .collect();
        assert!(
            placeholders.contains(&placeholder.session_id.as_str())
                && placeholders.contains(&closed.session_id.as_str()),
            "只有 session_started 与 session_started+session_closed 算占位：{placeholders:?}"
        );
        assert!(!placeholders.contains(&talked.session_id.as_str()));

        let _ = fs::remove_dir_all(&root);
    }

    /// 换会话前的存在性检查：建过的在，被丢弃的空占位与从没建过的 id 都不在。
    ///
    /// 「不在」这一档很要紧：拿这种 id 去重起内核，内核只会在握手里回「未找到会话」，
    /// 宿主却已经把手上那个内核收掉了，界面就只剩一条关不掉的标签。
    #[test]
    fn has_session_sees_created_and_discarded_sessions() {
        let root = std::env::temp_dir().join(format!(
            "omnicrawl-session-has-session-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let store = SessionStore::open(&root);
        store.ensure().expect("会话根应当就绪");

        let talked = store
            .start_session("D:/work", "有内容", Utc::now())
            .expect("应当能建会话");
        store
            .append_event(
                &talked.session_id,
                "user_message",
                json!({"content": "问"}).as_object().cloned().unwrap(),
                None,
                Utc::now(),
            )
            .expect("应当能追加用户消息");
        let placeholder = store
            .start_session("D:/work", "", Utc::now())
            .expect("应当能建会话");

        assert!(
            store.has_session(&talked.session_id).expect("应当能查会话"),
            "有内容的会话必须在索引里"
        );
        assert!(
            store
                .has_session(&placeholder.session_id)
                .expect("应当能查会话"),
            "还没说话的空占位也是可以切回去的会话"
        );

        assert!(
            store
                .discard_empty_session(&placeholder.session_id)
                .expect("应当能丢空占位"),
            "0 条的空占位应当被丢掉"
        );
        assert!(
            !store
                .has_session(&placeholder.session_id)
                .expect("应当能查会话"),
            "占位被丢之后不该再被当成可打开的会话"
        );
        assert!(
            !store
                .has_session("20260101-000000-abcdef")
                .expect("应当能查会话"),
            "从没建过的 id 不算存在"
        );
        assert!(
            store.has_session(&talked.session_id).expect("应当能查会话"),
            "丢掉占位不该波及别的会话"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// 旧的会话转录只在事件流里留有提问：history.jsonl 为空时按时间顺序回填一次。
    #[test]
    fn prompt_history_backfills_from_existing_sessions_once() {
        let root = std::env::temp_dir().join(format!(
            "omnicrawl-session-history-backfill-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let store = SessionStore::open(&root);
        store.ensure().expect("会话根应当就绪");

        let base = Utc::now() - chrono::Duration::hours(1);
        let at = |seconds: i64| base + chrono::Duration::seconds(seconds);
        let first = store
            .start_session("D:/work/a", "", at(0))
            .expect("应当能建会话");
        let append = |session_id: &str, event_type: &str, payload: Value, seconds: i64| {
            store
                .append_event(
                    session_id,
                    event_type,
                    payload.as_object().cloned().expect("载荷是对象"),
                    None,
                    at(seconds),
                )
                .expect("应当能追加事件")
        };
        append(
            &first.session_id,
            "user_message",
            json!({"content": "第一问", "pending_user_text": "第一问"}),
            1,
        );
        let undone = append(
            &first.session_id,
            "user_message",
            json!({"content": "被撤销的问", "pending_user_text": "被撤销的问"}),
            2,
        );
        append(
            &first.session_id,
            "turn_undone",
            json!({"event_ids": [undone.event_id]}),
            3,
        );
        append(
            &first.session_id,
            "user_message",
            json!({"content": "后台唤醒", "visibility": "background"}),
            4,
        );
        append(
            &first.session_id,
            "user_message",
            json!({"content": "第二问", "pending_user_text": "第二问"}),
            5,
        );
        let second = store
            .start_session("D:/work/b", "", at(6))
            .expect("应当能建会话");
        append(
            &second.session_id,
            "user_message",
            json!({"content": "第三问", "pending_user_text": "第三问"}),
            7,
        );

        assert_eq!(
            store
                .backfill_prompt_history_from_sessions()
                .expect("应当能回填提示历史"),
            3,
            "只回填有效会话里的真实用户提问"
        );
        assert_eq!(
            store
                .backfill_prompt_history_from_sessions()
                .expect("再次回填应当直接跳过"),
            0,
            "已有提示历史时不重复扫描"
        );

        let entries = store
            .prompt_history()
            .search(None, None, "", 20)
            .expect("应当能读提示历史");
        let displays: Vec<&str> = entries.iter().map(|entry| entry.display.as_str()).collect();
        assert_eq!(
            displays,
            vec!["第三问", "第二问", "第一问"],
            "按时间倒序返回，撤销与后台回合不入列"
        );
        let sessions: Vec<&str> = entries
            .iter()
            .map(|entry| entry.session_id.as_str())
            .collect();
        assert_eq!(
            sessions,
            vec![
                second.session_id.as_str(),
                first.session_id.as_str(),
                first.session_id.as_str()
            ],
            "每条提示都归属到原会话"
        );
        let projects: Vec<String> = entries
            .iter()
            .map(|entry| entry.project.replace('\\', "/"))
            .collect();
        assert!(
            projects[0].ends_with("work/b") && projects[1].ends_with("work/a"),
            "项目归属按原会话的工作区记录：{projects:?}"
        );

        // 正常追加走同一把写锁，追加后不再触发回填。
        store
            .append_prompt_history("新提问", "D:/work/b", &second.session_id, None, None)
            .expect("应当能追加提示历史");
        assert_eq!(
            store
                .backfill_prompt_history_from_sessions()
                .expect("已有提示历史时跳过"),
            0
        );
        let latest = store
            .prompt_history()
            .search(None, None, "", 1)
            .expect("应当能查到新提问");
        assert_eq!(latest[0].display, "新提问");

        let _ = fs::remove_dir_all(&root);
    }
}
