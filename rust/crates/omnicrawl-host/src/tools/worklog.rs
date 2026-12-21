//! 工作日志工具执行体：Markdown + YAML frontmatter + 自动索引。
//!
//! 语义基准是 `omnicrawl/worklog/__init__.py`（笔记读写、检索与 `INDEX.md` 维护）与
//! `omnicrawl/agent/toolkit/worklog_tools.py`（工具参数与结果适配）。工作日志默认位于用户
//! 主目录的 `.OmniCrawl/worklog`，与工作区无关；所有读写路径都必须落在根目录内，`..` 拒绝。

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use omnicrawl_controllers::json::{python_dumps, python_number_text};
use omnicrawl_controllers::tool_args::{read_limited_int, read_optional_string_list};
use serde_json::{json, Map, Value};

use super::decision_search::{apply_order, RERANK_POOL_LIMIT};
use super::error::{ToolError, ToolOutcome};
use super::paths::resolve_lenient;
use crate::embedding_client::{rerank_scores, EmbeddingOptions};

pub const DEFAULT_WORKLOG_DIRNAME: &str = "worklog";
pub const INDEX_FILENAME: &str = "INDEX.md";
pub const README_FILENAME: &str = "README.md";
pub const MAX_SEARCH_RESULTS: i64 = 50;
pub const MAX_LIST_RESULTS: i64 = 200;
pub const READ_CHARS_DEFAULT: i64 = 50000;
pub const READ_CHARS_MAXIMUM: i64 = 200000;
pub const READ_TRUNCATED_SUFFIX: &str = "\n…（已截断，可提高 max_chars 读取更多内容）";

const FRONTMATTER_FIELD_ORDER: [&str; 7] = [
    "title", "created", "updated", "project", "tags", "type", "status",
];
const DEFAULT_TYPE: &str = "note";
const DEFAULT_STATUS: &str = "draft";
const VALID_TYPES: [&str; 6] = [
    "note",
    "meeting",
    "decision",
    "log",
    "research",
    "reference",
];
const VALID_STATUSES: [&str; 3] = ["draft", "done", "archived"];
const SNIPPET_RADIUS: usize = 80;

/// 笔记元数据（frontmatter + 相对路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteMeta {
    pub rel_path: String,
    pub title: String,
    pub created: String,
    pub updated: String,
    pub project: String,
    pub note_type: String,
    pub status: String,
    pub tags: Vec<String>,
}

impl NoteMeta {
    pub fn to_value(&self) -> Value {
        json!({
            "path": self.rel_path,
            "title": self.title,
            "created": self.created,
            "updated": self.updated,
            "project": self.project,
            "type": self.note_type,
            "status": self.status,
            "tags": self.tags,
        })
    }
}

/// 一次搜索命中的笔记摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub rel_path: String,
    pub title: String,
    pub project: String,
    pub note_type: String,
    pub status: String,
    pub tags: Vec<String>,
    pub snippet: String,
    pub score: i64,
}

impl SearchHit {
    pub fn to_value(&self) -> Value {
        json!({
            "path": self.rel_path,
            "title": self.title,
            "project": self.project,
            "type": self.note_type,
            "status": self.status,
            "tags": self.tags,
            "snippet": self.snippet,
            "score": self.score,
        })
    }
}

/// 一次写入的可选 frontmatter 字段。
#[derive(Debug, Clone, Default)]
pub struct WriteRequest<'a> {
    pub title: Option<&'a str>,
    pub project: Option<&'a str>,
    pub tags: Option<&'a [String]>,
    pub note_type: Option<&'a str>,
    pub status: Option<&'a str>,
    pub mode: &'a str,
}

/// 默认工作日志根：`~/.OmniCrawl/worklog`（Windows 上 `USERPROFILE` 优先，与 `Path.home()` 同序）。
///
/// 旧版本把同一份内容放在 `knowledge`，升级后仍旧目录：改名不该让用户的记录消失，
/// 因此这里优先认旧目录，并在写盘时由 [`migrate_legacy_root`] 把它搬到新名字下。
pub fn default_root() -> PathBuf {
    for name in ["USERPROFILE", "HOME"] {
        if let Ok(value) = std::env::var(name) {
            if !value.trim().is_empty() {
                let parent = PathBuf::from(value).join(".OmniCrawl");
                return migrate_legacy_root(&parent);
            }
        }
    }
    migrate_legacy_root(&PathBuf::from(".").join(".OmniCrawl"))
}

/// 旧目录 `knowledge` 存在、新目录 `worklog` 不存在时，把前者整目录改名成后者。
///
/// 两侧都在时保持现状（不合并：两份内容可能已经各自演进，静默合并会丢东西），
/// 改名失败也只回落旧目录——工作日志照旧能用，比报错更符合「读一次目录」这件事。
fn migrate_legacy_root(parent: &Path) -> PathBuf {
    let current = parent.join(DEFAULT_WORKLOG_DIRNAME);
    let legacy = parent.join("knowledge");
    if current.is_dir() || !legacy.is_dir() {
        return current;
    }
    match fs::rename(&legacy, &current) {
        Ok(()) => current,
        Err(_) => legacy,
    }
}

pub struct WorklogBase {
    root: PathBuf,
}

impl WorklogBase {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: resolve_lenient(&root.into()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 重建 `INDEX.md`（自动维护，不保留手工编辑内容）。
    pub fn refresh_index(&self) -> Result<(), ToolError> {
        let root = resolve_lenient(&self.root);
        fs::create_dir_all(&root).map_err(|error| {
            ToolError::new(format!("创建工作日志目录失败：{}，{error}", root.display()))
        })?;
        let notes = self.list_notes();
        let mut lines = vec![
            "# Worklog Index".to_string(),
            String::new(),
            "本文件由工作日志自动维护，请勿手工编辑。".to_string(),
            String::new(),
            format!("共 {} 篇笔记。", notes.len()),
            String::new(),
        ];
        for note in &notes {
            let tags = if note.tags.is_empty() {
                "-".to_string()
            } else {
                note.tags.join(", ")
            };
            let project = if note.project.is_empty() {
                "-"
            } else {
                note.project.as_str()
            };
            lines.push(format!(
                "- [{}]({}) — `{}` | 项目：{} | 状态：{} | 标签：{} | 更新：{}",
                note.title, note.rel_path, note.note_type, project, note.status, tags, note.updated
            ));
        }
        lines.push(String::new());
        let tmp = root.join(".INDEX.md.tmp");
        fs::write(&tmp, lines.join("\n")).map_err(|error| {
            ToolError::new(format!("写入工作日志索引失败：{}，{error}", tmp.display()))
        })?;
        fs::rename(&tmp, root.join(INDEX_FILENAME)).map_err(|error| {
            ToolError::new(format!("更新工作日志索引失败：{}，{error}", tmp.display()))
        })?;
        Ok(())
    }

    /// 把工具传入的相对路径解析到工作日志内；`..` 与越界路径一律拒绝。
    pub fn safe_join(&self, rel_path: &str, default_suffix: &str) -> Result<PathBuf, ToolError> {
        let raw = rel_path.trim().replace('\\', "/");
        let raw = raw.trim_start_matches('/');
        let mut parts: Vec<String> = raw
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .map(|part| part.to_string())
            .collect();
        if parts.iter().any(|part| part == "..") {
            return Err(ToolError::new("工作日志路径不允许包含 ..。"));
        }
        let root = resolve_lenient(&self.root);
        if parts.is_empty() {
            return Ok(root);
        }
        let last = parts.pop().expect("已确认非空");
        parts.push(if !default_suffix.is_empty() && !last.contains('.') {
            format!("{last}{default_suffix}")
        } else {
            last
        });
        let candidate = parts
            .iter()
            .fold(root.clone(), |path, part| path.join(part));
        let resolved = resolve_lenient(&candidate);
        if resolved != root && !resolved.starts_with(&root) {
            return Err(ToolError::new("工作日志路径超出根目录。"));
        }
        Ok(resolved)
    }

    /// 根目录相对的工作日志路径；越界时回落到文件名（与 Python `_display_path` 一致）。
    pub fn display_path(&self, target: &Path) -> String {
        let root = resolve_lenient(&self.root);
        match resolve_lenient(target).strip_prefix(&root) {
            Ok(relative) => to_posix(relative),
            Err(_) => target
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default(),
        }
    }

    /// 扫描工作日志全部笔记（跳过 `INDEX.md` / `README.md` 与隐藏项），按相对路径小写排序。
    ///
    /// 只读 frontmatter，不把正文读进内存：列表/索引页只需要元数据。
    pub fn list_notes(&self) -> Vec<NoteMeta> {
        let mut notes: Vec<NoteMeta> = self
            .scan_note_files()
            .into_iter()
            .filter_map(|(path, rel_path)| {
                let meta = read_note_frontmatter(&path)?;
                Some(meta_from_dict(&rel_path, &meta))
            })
            .collect();
        notes.sort_by_key(|note| note.rel_path.to_lowercase());
        notes
    }

    /// 遍历工作日志里的 Markdown 文件，返回 `(绝对路径, 根目录相对路径)`。
    ///
    /// 只做路径发现，不读文件内容；列表与搜索各自决定读多少。
    pub(crate) fn scan_note_files(&self) -> Vec<(PathBuf, String)> {
        let root = resolve_lenient(&self.root);
        if !root.is_dir() {
            return Vec::new();
        }
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(current) = stack.pop() {
            let Ok(entries) = fs::read_dir(&current) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                // 目录符号链接不跟随：`file_type` 对链接返回 symlink，走文件分支。
                if file_type.is_dir() {
                    stack.push(entry.path());
                    continue;
                }
                if !name.ends_with(".md") {
                    continue;
                }
                if name == INDEX_FILENAME || name == README_FILENAME {
                    continue;
                }
                let path = entry.path();
                let is_link = file_type.is_symlink();
                let resolved = if is_link {
                    resolve_lenient(&path)
                } else {
                    path.clone()
                };
                if is_link {
                    let linked = resolved
                        .file_name()
                        .map(|value| value.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if linked == INDEX_FILENAME || linked == README_FILENAME {
                        continue;
                    }
                }
                let Ok(relative) = resolved.strip_prefix(&root) else {
                    continue;
                };
                let rel_path = to_posix(relative);
                files.push((resolved, rel_path));
            }
        }
        files
    }

    pub fn read(&self, rel_path: &str) -> Result<String, ToolError> {
        let target = self.safe_join(rel_path, ".md")?;
        if !target.is_file() {
            return Err(ToolError::new(format!(
                "工作日志笔记不存在：{}。",
                self.display_path(&target)
            )));
        }
        let bytes = fs::read(&target).map_err(|error| {
            ToolError::new(format!(
                "读取工作日志笔记失败：{}。",
                python_os_error(&error)
            ))
        })?;
        String::from_utf8(bytes).map_err(|_| ToolError::new("工作日志笔记必须是 UTF-8 文本。"))
    }

    /// 新建、覆盖或追加一篇笔记，并刷新索引。
    pub fn write(
        &self,
        rel_path: &str,
        content: &str,
        request: &WriteRequest<'_>,
    ) -> Result<NoteMeta, ToolError> {
        let raw_mode = request.mode.trim().to_lowercase();
        let mode = if raw_mode.is_empty() {
            "overwrite".to_string()
        } else {
            raw_mode
        };
        if mode != "create" && mode != "overwrite" && mode != "append" {
            return Err(ToolError::new("mode 必须是 create、overwrite 或 append。"));
        }

        let target = self.safe_join(rel_path, ".md")?;
        let existed = target.is_file();
        if mode == "create" && existed {
            return Err(ToolError::new(format!(
                "笔记已存在：{}。",
                self.display_path(&target)
            )));
        }

        let mut old_meta = Map::new();
        let mut old_body = String::new();
        let mut extra: Vec<(String, Value)> = Vec::new();
        if existed {
            let bytes = fs::read(&target).map_err(|error| {
                ToolError::new(format!(
                    "读取工作日志笔记失败：{}。",
                    python_os_error(&error)
                ))
            })?;
            let text = String::from_utf8(bytes)
                .map_err(|_| ToolError::new("工作日志笔记必须是 UTF-8 文本。"))?;
            let (meta, body, extras) = parse_frontmatter(&text);
            old_meta = meta;
            old_body = body;
            extra = extras;
        }

        let today = today_text();
        let mut merged = Map::new();
        merged.insert(
            "title".to_string(),
            match request.title {
                Some(text) if !text.trim().is_empty() => Value::String(text.trim().to_string()),
                _ => match old_meta.get("title") {
                    Some(value) if truthy(value) => value.clone(),
                    _ => Value::String(file_stem(rel_path)),
                },
            },
        );
        merged.insert(
            "created".to_string(),
            match old_meta.get("created") {
                Some(value) if truthy(value) => Value::String(scalar_text(value)),
                _ => Value::String(today.clone()),
            },
        );
        merged.insert("updated".to_string(), Value::String(today));
        merged.insert(
            "project".to_string(),
            match request.project {
                Some(text) => Value::String(text.trim().to_string()),
                None => match old_meta.get("project") {
                    Some(value) if truthy(value) => value.clone(),
                    _ => Value::String(String::new()),
                },
            },
        );
        merged.insert(
            "tags".to_string(),
            match request.tags {
                Some(tags) => Value::Array(
                    tags.iter()
                        .map(|tag| tag.trim())
                        .filter(|tag| !tag.is_empty())
                        .map(|tag| Value::String(tag.to_string()))
                        .collect(),
                ),
                None => match old_meta.get("tags") {
                    Some(value) if truthy(value) => value.clone(),
                    _ => Value::Array(Vec::new()),
                },
            },
        );
        merged.insert(
            "type".to_string(),
            match request.note_type {
                Some(text) if !text.trim().is_empty() => Value::String(text.trim().to_lowercase()),
                _ => match old_meta.get("type") {
                    Some(value) if truthy(value) => value.clone(),
                    _ => Value::String(DEFAULT_TYPE.to_string()),
                },
            },
        );
        merged.insert(
            "status".to_string(),
            match request.status {
                Some(text) if !text.trim().is_empty() => Value::String(text.trim().to_lowercase()),
                _ => match old_meta.get("status") {
                    Some(value) if truthy(value) => value.clone(),
                    _ => Value::String(DEFAULT_STATUS.to_string()),
                },
            },
        );

        let merged_type = text_field(&merged, "type");
        if !VALID_TYPES.contains(&merged_type.as_str()) {
            let mut valid: Vec<&str> = VALID_TYPES.to_vec();
            valid.sort_unstable();
            return Err(ToolError::new(format!(
                "type 必须是 {} 之一。",
                valid.join(", ")
            )));
        }
        let merged_status = text_field(&merged, "status");
        if !VALID_STATUSES.contains(&merged_status.as_str()) {
            let mut valid: Vec<&str> = VALID_STATUSES.to_vec();
            valid.sort_unstable();
            return Err(ToolError::new(format!(
                "status 必须是 {} 之一。",
                valid.join(", ")
            )));
        }

        let stripped_content = content.trim();
        let body = if mode == "append" {
            if old_body.trim().is_empty() {
                stripped_content.to_string()
            } else {
                format!("{}\n\n{stripped_content}", old_body.trim_end())
            }
        } else {
            stripped_content.to_string()
        };

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                ToolError::new(format!(
                    "创建工作日志目录失败：{}，{error}",
                    parent.display()
                ))
            })?;
        }
        let mut parts = vec![format_frontmatter(&merged, &extra)];
        if !body.is_empty() {
            parts.push(body);
        }
        let text = format!("{}\n", parts.join("\n\n"));
        let file_name = target
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let tmp = target.with_file_name(format!("{file_name}.tmp"));
        fs::write(&tmp, text).map_err(|error| {
            ToolError::new(format!("写入工作日志笔记失败：{}，{error}", tmp.display()))
        })?;
        fs::rename(&tmp, &target).map_err(|error| {
            ToolError::new(format!(
                "保存工作日志笔记失败：{}，{error}",
                target.display()
            ))
        })?;
        self.refresh_index()?;
        self.record_change();
        let meta = self.meta_for(&target)?;
        // 旧向量条目立即失效：新正文由后续同步或下一次检索按文件戳重建。
        super::worklog_vector::invalidate_entry(&self.root, &meta.rel_path);
        Ok(meta)
    }

    /// 向已有笔记追加正文（只更新 `updated`）。
    pub fn append(&self, rel_path: &str, content: &str) -> Result<NoteMeta, ToolError> {
        self.write(
            rel_path,
            content,
            &WriteRequest {
                mode: "append",
                ..WriteRequest::default()
            },
        )
    }

    /// 删除一篇笔记并刷新索引；`INDEX.md` / `README.md` 由工作日志自动维护，不允许删除。
    ///
    /// 返回被删笔记的元数据，便于调用方回报「删了哪一篇」。
    pub fn delete(&self, rel_path: &str) -> Result<NoteMeta, ToolError> {
        let target = self.safe_join(rel_path, ".md")?;
        if !target.is_file() {
            return Err(ToolError::new(format!(
                "工作日志笔记不存在：{}。",
                self.display_path(&target)
            )));
        }
        let name = target
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        if name == INDEX_FILENAME || name == README_FILENAME {
            return Err(ToolError::new(format!(
                "{} 由工作日志自动维护，不能删除。",
                self.display_path(&target)
            )));
        }
        // 先读出元数据：删完就无从得知标题与路径了。
        let meta = self.meta_for(&target)?;
        fs::remove_file(&target).map_err(|error| {
            ToolError::new(format!(
                "删除工作日志笔记失败：{}，{}",
                self.display_path(&target),
                python_os_error(&error)
            ))
        })?;
        self.refresh_index()?;
        self.record_change();
        super::worklog_vector::invalidate_entry(&self.root, &meta.rel_path);
        Ok(meta)
    }

    /// 清空工作日志里的全部笔记，并刷新索引。
    ///
    /// 只删 `scan_note_files` 认到的笔记（`.md`、跳过隐藏项与 `INDEX.md` / `README.md`）：
    /// 根目录、`attachments/` 里的图片与手工放的其它文件都不动。返回被删笔记的相对路径。
    ///
    /// 删除失败的条目记进错误信息但不中断：能删多少删多少，最后如实报告。
    pub fn clear_notes(&self) -> Result<Vec<String>, ToolError> {
        let mut removed: Vec<String> = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        for (path, rel_path) in self.scan_note_files() {
            match fs::remove_file(&path) {
                Ok(()) => removed.push(rel_path),
                Err(error) => failures.push(format!("{}：{}", rel_path, python_os_error(&error))),
            }
        }
        if failures.is_empty() {
            super::worklog_vector::clear_index(&self.root);
        } else {
            for rel_path in &removed {
                super::worklog_vector::invalidate_entry(&self.root, rel_path);
            }
        }
        if !failures.is_empty() {
            return Err(ToolError::new(format!(
                "已删除 {} 篇，但以下笔记删除失败：{}",
                removed.len(),
                failures.join("；")
            )));
        }
        self.refresh_index()?;
        self.record_change();
        Ok(removed)
    }

    /// 记一次工作日志变更：只抬高整理水位，失败忽略。
    fn record_change(&self) {
        omnicrawl_session::worklog_dream::record_change(&resolve_lenient(&self.root));
    }

    fn meta_for(&self, target: &Path) -> Result<NoteMeta, ToolError> {
        let bytes = fs::read(target).map_err(|error| {
            ToolError::new(format!(
                "读取工作日志笔记失败：{}。",
                python_os_error(&error)
            ))
        })?;
        let text = String::from_utf8(bytes)
            .map_err(|_| ToolError::new("工作日志笔记必须是 UTF-8 文本。"))?;
        let (meta, _body, _extra) = parse_frontmatter(&text);
        let root = resolve_lenient(&self.root);
        let resolved = resolve_lenient(target);
        let rel_path = match resolved.strip_prefix(&root) {
            Ok(relative) => to_posix(relative),
            Err(_) => to_posix(target),
        };
        Ok(meta_from_dict(&rel_path, &meta))
    }

    /// 按关键词与结构化字段搜索笔记（先摘要、后全文）。
    pub fn search(
        &self,
        query: &str,
        project: Option<&str>,
        tags: Option<&[String]>,
        note_type: Option<&str>,
        status: Option<&str>,
        max_results: i64,
    ) -> Result<Vec<SearchHit>, ToolError> {
        let query = query.trim();
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|term| term.to_lowercase())
            .collect();
        if query.is_empty() || terms.is_empty() {
            return Err(ToolError::new("query 不能为空。"));
        }

        let note_type = note_type.filter(|value| !value.trim().is_empty());
        let status = status.filter(|value| !value.trim().is_empty());
        let project = project.filter(|value| !value.trim().is_empty());
        let mut results: Vec<SearchHit> = Vec::new();
        for (path, rel_path) in self.scan_note_files() {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let (meta, body, _extra) = parse_frontmatter(&text);
            let note = meta_from_dict(&rel_path, &meta);
            if !matches_filters(&note, project, note_type, status, tags) {
                continue;
            }
            let title_blob = [
                note.title.as_str(),
                note.project.as_str(),
                note.note_type.as_str(),
                note.status.as_str(),
                &note.tags.join(" "),
            ]
            .join(" ")
            .to_lowercase();
            let haystack = format!("{title_blob} {}", body.to_lowercase());
            if !terms.iter().all(|term| haystack.contains(term)) {
                continue;
            }
            let score = if terms.iter().all(|term| title_blob.contains(term)) {
                3
            } else {
                1
            };
            results.push(SearchHit {
                rel_path: note.rel_path,
                title: note.title,
                project: note.project,
                note_type: note.note_type,
                status: note.status,
                tags: note.tags,
                snippet: make_snippet(&body, &terms),
                score,
            });
        }
        results.sort_by(|left, right| {
            right.score.cmp(&left.score).then_with(|| {
                left.rel_path
                    .to_lowercase()
                    .cmp(&right.rel_path.to_lowercase())
            })
        });
        results.truncate(limit(max_results, MAX_SEARCH_RESULTS));
        Ok(results)
    }

    /// 浏览工作日志目录，或按字段筛选笔记。
    pub fn list_entries(
        &self,
        rel_path: Option<&str>,
        project: Option<&str>,
        tags: Option<&[String]>,
        note_type: Option<&str>,
        status: Option<&str>,
        max_results: i64,
    ) -> Result<Vec<NoteMeta>, ToolError> {
        let mut notes = self.list_notes();
        if let Some(raw_path) = rel_path.map(str::trim).filter(|value| !value.is_empty()) {
            let target = self.safe_join(raw_path, "")?;
            let root = resolve_lenient(&self.root);
            let resolved = resolve_lenient(&target);
            let Ok(relative) = resolved.strip_prefix(&root) else {
                return Err(ToolError::new(format!("工作日志路径不存在：{raw_path}。")));
            };
            let target_rel = to_posix(relative);
            if target.is_dir() {
                let prefix = if target_rel.is_empty() {
                    String::new()
                } else {
                    format!("{target_rel}/")
                };
                notes.retain(|note| note.rel_path.starts_with(&prefix));
            } else if target.is_file() {
                notes.retain(|note| note.rel_path == target_rel);
            } else {
                return Err(ToolError::new(format!("工作日志路径不存在：{raw_path}。")));
            }
        }

        let note_type = note_type.filter(|value| !value.trim().is_empty());
        let status = status.filter(|value| !value.trim().is_empty());
        let project = project.filter(|value| !value.trim().is_empty());
        notes.retain(|note| matches_filters(note, project, note_type, status, tags));
        notes.truncate(limit(max_results, MAX_LIST_RESULTS));
        Ok(notes)
    }
}

fn limit(max_results: i64, maximum: i64) -> usize {
    std::cmp::max(1, std::cmp::min(max_results, maximum)) as usize
}

pub(crate) fn matches_filters(
    note: &NoteMeta,
    project: Option<&str>,
    note_type: Option<&str>,
    status: Option<&str>,
    tags: Option<&[String]>,
) -> bool {
    if let Some(expected) = project {
        if note.project.to_lowercase() != expected.trim().to_lowercase() {
            return false;
        }
    }
    if let Some(expected) = note_type {
        if note.note_type.to_lowercase() != expected.trim().to_lowercase() {
            return false;
        }
    }
    if let Some(expected) = status {
        if note.status.to_lowercase() != expected.trim().to_lowercase() {
            return false;
        }
    }
    if let Some(filters) = tags {
        let wanted: Vec<String> = filters
            .iter()
            .map(|tag| tag.trim().to_lowercase())
            .filter(|tag| !tag.is_empty())
            .collect();
        if !wanted.is_empty() {
            let note_tags: Vec<String> = note.tags.iter().map(|tag| tag.to_lowercase()).collect();
            if !wanted.iter().any(|tag| note_tags.contains(tag)) {
                return false;
            }
        }
    }
    true
}

fn text_field(meta: &Map<String, Value>, key: &str) -> String {
    match meta.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(other) => scalar_text(other),
        None => String::new(),
    }
}

/// frontmatter 的读取上限：只读头部，正文永远不进列表/索引路径。
const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;

/// 只读取 Markdown 头部的 YAML frontmatter，不把正文读进内存。
fn read_note_frontmatter(path: &Path) -> Option<Map<String, Value>> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut first = String::new();
    if reader.read_line(&mut first).ok()? == 0 {
        return Some(Map::new());
    }
    if first.trim() != "---" {
        return Some(Map::new());
    }
    // 统一用 LF 重新拼头部：`parse_frontmatter` 只认 `---\n`，CRLF 文件也要能读。
    let mut text = String::from("---\n");
    for line in reader.lines() {
        let line = line.ok()?;
        text.push_str(&line);
        text.push('\n');
        if line.trim() == "---" {
            break;
        }
        if text.len() > MAX_FRONTMATTER_BYTES {
            return None;
        }
    }
    let (meta, _body, _extra) = parse_frontmatter(&text);
    Some(meta)
}

pub(crate) fn parse_frontmatter(text: &str) -> (Map<String, Value>, String, Vec<(String, Value)>) {
    if !text.starts_with("---\n") {
        return (Map::new(), text.to_string(), Vec::new());
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut end_index = None;
    for (index, line) in lines.iter().enumerate().skip(1) {
        if line.trim() == "---" {
            end_index = Some(index);
            break;
        }
    }
    let Some(end_index) = end_index else {
        return (Map::new(), text.to_string(), Vec::new());
    };
    let mut meta = Map::new();
    let mut extra: Vec<(String, Value)> = Vec::new();
    let front = &lines[1..end_index];
    let mut index = 0;
    while index < front.len() {
        let line = front[index];
        index += 1;
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') || !line.contains(':') {
            continue;
        }
        let (key, value) = line.split_once(':').expect("已确认存在冒号");
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        let parsed = if value.is_empty() || value.starts_with('#') {
            // Obsidian 的 Properties 面板把列表改写成块状：`key:` 后跟 `- item` 续行。
            let mut items = Vec::new();
            while index < front.len() {
                let Some(item) = block_list_item(front[index]) else {
                    break;
                };
                items.push(Value::String(item));
                index += 1;
            }
            if items.is_empty() {
                Value::String(String::new())
            } else {
                Value::Array(items)
            }
        } else {
            parse_scalar(value)
        };
        if FRONTMATTER_FIELD_ORDER.contains(&key) {
            meta.insert(key.to_string(), parsed);
        } else {
            extra.push((key.to_string(), parsed));
        }
    }
    let body = lines[end_index + 1..].join("\n");
    (meta, body, extra)
}

fn format_frontmatter(meta: &Map<String, Value>, extra: &[(String, Value)]) -> String {
    let mut lines = vec!["---".to_string()];
    for key in FRONTMATTER_FIELD_ORDER {
        let value = meta
            .get(key)
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        lines.push(format!("{key}: {}", format_scalar(&value)));
    }
    for (key, value) in extra {
        lines.push(format!("{key}: {}", format_scalar(value)));
    }
    lines.push("---".to_string());
    lines.join("\n")
}

fn unquote_yaml(value: &str) -> String {
    let value = value.trim();
    let chars: Vec<char> = value.chars().collect();
    if chars.len() >= 2
        && chars[0] == chars[chars.len() - 1]
        && (chars[0] == '\'' || chars[0] == '"')
    {
        let inner: String = chars[1..chars.len() - 1].iter().collect();
        if chars[0] == '\'' {
            return inner.replace("''", "'");
        }
        return inner.replace("\\\"", "\"");
    }
    value.to_string()
}

/// 识别 `key:` 之后的块状列表项；非列表行返回 `None` 以便外层继续按普通键值解析。
fn block_list_item(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if !line.starts_with(char::is_whitespace) || !trimmed.starts_with('-') {
        return None;
    }
    let rest = trimmed[1..].trim_start();
    if rest.starts_with('-') {
        return None;
    }
    Some(unquote_yaml(strip_yaml_comment(rest)))
}

/// 去掉行尾 `#` 注释：引号内的 `#` 不算注释。
fn strip_yaml_comment(value: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut previous_is_boundary = true;
    for (index, character) in value.char_indices() {
        match quote {
            Some(active) if character == active => quote = None,
            Some(_) => {}
            None if character == '\'' || character == '"' => quote = Some(character),
            None if character == '#' && previous_is_boundary => {
                return value[..index].trim_end();
            }
            None => {}
        }
        previous_is_boundary = character.is_whitespace();
    }
    value
}

fn parse_scalar(value: &str) -> Value {
    let value = value.trim();
    if value.starts_with('[') && value.ends_with(']') && value.chars().count() >= 2 {
        let inner = value[1..value.len() - 1].trim();
        if inner.is_empty() {
            return Value::Array(Vec::new());
        }
        return Value::Array(
            inner
                .split(',')
                .filter(|item| !item.trim().is_empty())
                .map(|item| Value::String(unquote_yaml(item)))
                .collect(),
        );
    }
    Value::String(unquote_yaml(value))
}

fn yaml_quote(value: &str) -> String {
    if value.is_empty() {
        return "\"\"".to_string();
    }
    let reserved = ["true", "false", "null", "~", "yes", "no", "on", "off"];
    let needs_quote = value != value.trim()
        || value
            .chars()
            .any(|character| ":,[]{}#&*!|>'\"%@`".contains(character))
        || reserved.contains(&value)
        || value.starts_with('-')
        || value.starts_with('?')
        || value.starts_with(' ');
    if needs_quote {
        return format!("'{}'", value.replace('\'', "''"));
    }
    value.to_string()
}

fn format_scalar(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let rendered: Vec<String> = items
                .iter()
                .map(|item| yaml_quote(&scalar_text(item)))
                .collect();
            format!("[{}]", rendered.join(", "))
        }
        other => yaml_quote(&scalar_text(other)),
    }
}

/// Python `str(value)` 的可用子集（frontmatter 值只会是字符串或字符串列表）。
fn scalar_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Bool(flag) => if *flag { "True" } else { "False" }.to_string(),
        Value::Number(_) => python_number_text(value),
        Value::Array(items) => {
            let rendered: Vec<String> = items
                .iter()
                .map(|item| match item {
                    Value::String(text) => {
                        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
                    }
                    other => scalar_text(other),
                })
                .collect();
            format!("[{}]", rendered.join(", "))
        }
        Value::Object(_) => String::new(),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|item| item != 0.0).unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

pub(crate) fn meta_from_dict(rel_path: &str, meta: &Map<String, Value>) -> NoteMeta {
    let field = |key: &str| match meta.get(key) {
        Some(value) if truthy(value) => scalar_text(value),
        _ => String::new(),
    };
    let note_type = match meta.get("type") {
        Some(value) if truthy(value) => scalar_text(value),
        _ => DEFAULT_TYPE.to_string(),
    };
    let status = match meta.get("status") {
        Some(value) if truthy(value) => scalar_text(value),
        _ => DEFAULT_STATUS.to_string(),
    };
    let title = match meta.get("title") {
        Some(value) if truthy(value) => scalar_text(value),
        _ => file_stem(rel_path),
    };
    NoteMeta {
        rel_path: rel_path.to_string(),
        title,
        created: field("created"),
        updated: field("updated"),
        project: field("project"),
        note_type,
        status,
        tags: meta_tags(meta.get("tags")),
    }
}

fn meta_tags(value: Option<&Value>) -> Vec<String> {
    let items: Vec<String> = match value {
        Some(Value::Array(entries)) => entries.iter().map(scalar_text).collect(),
        Some(Value::String(text)) => text.chars().map(|item| item.to_string()).collect(),
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter(|tag| !tag.trim().is_empty())
        .collect()
}

pub(crate) fn make_snippet(body: &str, terms: &[String]) -> String {
    if body.trim().is_empty() {
        return String::new();
    }
    let body_chars: Vec<char> = body.chars().collect();
    let lowered: Vec<char> = body.to_lowercase().chars().collect();
    let mut first_pos: Option<usize> = None;
    for term in terms {
        let needle: Vec<char> = term.chars().collect();
        if needle.is_empty() {
            continue;
        }
        if let Some(position) = find_chars(&lowered, &needle) {
            if first_pos.map(|current| position < current).unwrap_or(true) {
                first_pos = Some(position);
            }
        }
    }
    match first_pos {
        None => body_chars
            .iter()
            .take(SNIPPET_RADIUS * 2)
            .collect::<String>()
            .trim()
            .to_string(),
        Some(position) => {
            let start = position.saturating_sub(SNIPPET_RADIUS);
            let end = std::cmp::min(body_chars.len(), position + SNIPPET_RADIUS * 2);
            let prefix = if start > 0 { "…" } else { "" };
            let suffix = if end < body_chars.len() { "…" } else { "" };
            let slice: String = body_chars[start..end].iter().collect();
            format!("{prefix}{}{suffix}", slice.trim())
        }
    }
}

fn find_chars(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .find(|start| &haystack[*start..*start + needle.len()] == needle)
}

fn file_stem(rel_path: &str) -> String {
    let name = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    match name.rfind('.') {
        Some(index) if index > 0 => name[..index].to_string(),
        _ => name.to_string(),
    }
}

fn to_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn today_text() -> String {
    chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// Python `OSError` 的文案尾巴：这里只取系统消息，避免平台前缀差异。
fn python_os_error(error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!("[Errno {code}] {error}"),
        None => error.to_string(),
    }
}

fn argument_text(arguments: &Map<String, Value>, key: &str) -> String {
    match arguments.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_string(),
        Some(other) => scalar_text(other).trim().to_string(),
    }
}

fn optional_text(arguments: &Map<String, Value>, key: &str) -> Option<String> {
    let value = arguments.get(key)?;
    let Value::String(text) = value else {
        return None;
    };
    let stripped = text.trim();
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

/// 送进重排的候选描述：标题、路径与摘要即可判断相关度，不必带整段正文。
fn rerank_candidate_text(hit: &SearchHit) -> String {
    let mut parts = vec![
        format!("标题：{}", hit.title),
        format!("路径：{}", hit.rel_path),
    ];
    if !hit.snippet.trim().is_empty() {
        parts.push(format!("摘要：{}", hit.snippet));
    }
    parts.join("\n")
}

pub fn worklog_search(
    base: &WorklogBase,
    embedding: &EmbeddingOptions,
    arguments: &Map<String, Value>,
) -> ToolOutcome {
    let query = argument_text(arguments, "query");
    if query.is_empty() {
        return Err(ToolError::new("query 不能为空。"));
    }
    let project = optional_text(arguments, "project");
    let tags = read_optional_string_list(arguments, "tags");
    let note_type = optional_text(arguments, "type");
    let status = optional_text(arguments, "status");
    let max_results = read_limited_int(arguments, "max_results", 10, MAX_SEARCH_RESULTS);
    // 重排开启时，向量与本地召回都先取更宽的候选池。
    let pooling = embedding.rerank_active();
    let pool = if pooling {
        max_results.max(RERANK_POOL_LIMIT as i64)
    } else {
        max_results
    };
    let mut hits = if embedding.active() && !embedding.cooling_down() {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|term| term.to_lowercase())
            .collect();
        match super::worklog_vector::semantic_search(
            base,
            embedding,
            &query,
            &terms,
            project.as_deref(),
            tags.as_deref(),
            note_type.as_deref(),
            status.as_deref(),
            pool as usize,
        ) {
            // 与 memory_store::search 同序：向量召回可用就直接采用其结果，不再全文扫描。
            Some(vector_hits) => vector_hits,
            None => base.search(
                &query,
                project.as_deref(),
                tags.as_deref(),
                note_type.as_deref(),
                status.as_deref(),
                pool,
            )?,
        }
    } else {
        base.search(
            &query,
            project.as_deref(),
            tags.as_deref(),
            note_type.as_deref(),
            status.as_deref(),
            pool,
        )?
    };
    if pooling && !embedding.rerank_cooling_down() {
        let texts: Vec<String> = hits.iter().map(rerank_candidate_text).collect();
        if let Some(scored) = rerank_scores(embedding, &query, &texts) {
            let order: Vec<usize> = scored.into_iter().map(|(index, _)| index).collect();
            hits = apply_order(hits, &order);
        }
    }
    hits.truncate(max_results as usize);
    Ok(python_dumps(
        &Value::Array(hits.iter().map(SearchHit::to_value).collect()),
        2,
    ))
}

pub fn worklog_read(base: &WorklogBase, arguments: &Map<String, Value>) -> ToolOutcome {
    let path = argument_text(arguments, "path");
    if path.is_empty() {
        return Err(ToolError::new("path 不能为空。"));
    }
    let text = base.read(&path)?;
    let max_chars = read_limited_int(
        arguments,
        "max_chars",
        READ_CHARS_DEFAULT,
        READ_CHARS_MAXIMUM,
    ) as usize;
    let chars: Vec<char> = text.chars().collect();
    if chars.len() > max_chars {
        return Ok(format!(
            "{}{READ_TRUNCATED_SUFFIX}",
            chars[..max_chars].iter().collect::<String>()
        ));
    }
    Ok(text)
}

pub fn worklog_write(base: &WorklogBase, arguments: &Map<String, Value>) -> ToolOutcome {
    let path = argument_text(arguments, "path");
    if path.is_empty() {
        return Err(ToolError::new("path 不能为空。"));
    }
    let Some(content) = arguments.get("content").and_then(Value::as_str) else {
        return Err(ToolError::new("content 必须是字符串。"));
    };
    let mode = match arguments.get("mode") {
        None | Some(Value::Null) => "overwrite".to_string(),
        Some(Value::String(text)) => text.trim().to_lowercase(),
        Some(other) => scalar_text(other).trim().to_lowercase(),
    };
    if mode != "create" && mode != "overwrite" && mode != "append" {
        return Err(ToolError::new("mode 必须是 create、overwrite 或 append。"));
    }
    let title = optional_text(arguments, "title");
    let project = optional_text(arguments, "project");
    let tags = read_optional_string_list(arguments, "tags");
    let note_type = optional_text(arguments, "type");
    let status = optional_text(arguments, "status");
    let meta = base.write(
        &path,
        content,
        &WriteRequest {
            title: title.as_deref(),
            project: project.as_deref(),
            tags: tags.as_deref(),
            note_type: note_type.as_deref(),
            status: status.as_deref(),
            mode: &mode,
        },
    )?;
    Ok(python_dumps(
        &json!({"note": meta.to_value(), "mode": mode}),
        2,
    ))
}

pub fn worklog_append(base: &WorklogBase, arguments: &Map<String, Value>) -> ToolOutcome {
    let path = argument_text(arguments, "path");
    if path.is_empty() {
        return Err(ToolError::new("path 不能为空。"));
    }
    let Some(content) = arguments.get("content").and_then(Value::as_str) else {
        return Err(ToolError::new("content 必须是字符串。"));
    };
    let meta = base.append(&path, content)?;
    Ok(python_dumps(
        &json!({"note": meta.to_value(), "mode": "append"}),
        2,
    ))
}

/// 删除一篇笔记（`INDEX.md` / `README.md` 不允许删除），并刷新索引。
pub fn worklog_delete(base: &WorklogBase, arguments: &Map<String, Value>) -> ToolOutcome {
    let path = argument_text(arguments, "path");
    if path.is_empty() {
        return Err(ToolError::new("path 不能为空。"));
    }
    let meta = base.delete(&path)?;
    Ok(python_dumps(&json!({"deleted": meta.to_value()}), 2))
}

pub fn worklog_list(base: &WorklogBase, arguments: &Map<String, Value>) -> ToolOutcome {
    let path = optional_text(arguments, "path");
    let project = optional_text(arguments, "project");
    let tags = read_optional_string_list(arguments, "tags");
    let note_type = optional_text(arguments, "type");
    let status = optional_text(arguments, "status");
    let max_results = read_limited_int(arguments, "max_results", 100, MAX_LIST_RESULTS);
    let notes = base.list_entries(
        path.as_deref(),
        project.as_deref(),
        tags.as_deref(),
        note_type.as_deref(),
        status.as_deref(),
        max_results,
    )?;
    Ok(python_dumps(
        &Value::Array(notes.iter().map(NoteMeta::to_value).collect()),
        2,
    ))
}

/// 合并后的 `worklog` 工具入口：解析 `action`，按动作校验参数后分派到原有六个函数。
///
/// 字段约束与 `agent_tools.json` 的扁平 schema 对齐；未知动作、缺必填、越界数值和该动作
/// 不支持的字段都在这里以文本错误拒绝，不静默忽略。
pub fn worklog_dispatch(
    base: &WorklogBase,
    embedding: &EmbeddingOptions,
    arguments: &Map<String, Value>,
) -> ToolOutcome {
    const ACTIONS: [&str; 6] = ["search", "read", "write", "append", "list", "delete"];
    let action = match arguments.get("action") {
        Some(Value::String(text)) => text.trim().to_lowercase(),
        Some(Value::Null) | None => {
            return Err(ToolError::new(format!(
                "缺少 action。合法动作：{}。",
                ACTIONS.join("、")
            )))
        }
        Some(_) => {
            return Err(ToolError::new(format!(
                "action 必须是字符串。合法动作：{}。",
                ACTIONS.join("、")
            )))
        }
    };
    if !ACTIONS.contains(&action.as_str()) {
        return Err(ToolError::new(format!(
            "未知 action：{action}。合法动作：{}。",
            ACTIONS.join("、")
        )));
    }

    let fields: &[&str] = match action.as_str() {
        "search" => &["query", "project", "tags", "type", "status", "max_results"],
        "read" => &["path", "max_chars"],
        "write" => &[
            "path", "content", "mode", "title", "project", "tags", "type", "status",
        ],
        "append" => &["path", "content"],
        "list" => &["path", "project", "tags", "type", "status", "max_results"],
        _ => &["path"],
    };
    let mut extras: Vec<&str> = arguments
        .keys()
        .map(String::as_str)
        .filter(|key| *key != "action" && !fields.contains(key))
        .collect();
    extras.sort_unstable();
    if !extras.is_empty() {
        let mut available = vec!["action"];
        available.extend_from_slice(fields);
        return Err(ToolError::new(format!(
            "{action} 不支持参数 {}。{action} 可用字段：{}。",
            extras.join("、"),
            available.join("、")
        )));
    }

    for key in [
        "query", "path", "content", "mode", "title", "project", "type", "status",
    ] {
        if let Some(value) = arguments.get(key) {
            if !matches!(value, Value::String(_) | Value::Null) {
                return Err(ToolError::new(format!("{key} 必须是字符串。")));
            }
        }
    }
    if let Some(value) = arguments.get("tags") {
        let valid = match value {
            Value::Null => true,
            Value::Array(items) => items.iter().all(Value::is_string),
            _ => false,
        };
        if !valid {
            return Err(ToolError::new("tags 必须是字符串数组。"));
        }
    }

    let non_empty = |key: &str| -> bool {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false)
    };
    match action.as_str() {
        "search" => {
            if !non_empty("query") {
                return Err(ToolError::new("query 不能为空。"));
            }
            validate_bounded_integer(arguments, "max_results", 1, MAX_SEARCH_RESULTS)?;
        }
        "read" => {
            if !non_empty("path") {
                return Err(ToolError::new("path 不能为空。"));
            }
            validate_bounded_integer(arguments, "max_chars", 1, READ_CHARS_MAXIMUM)?;
        }
        "write" | "append" => {
            if !non_empty("path") {
                return Err(ToolError::new("path 不能为空。"));
            }
            if !matches!(arguments.get("content"), Some(Value::String(_))) {
                return Err(ToolError::new("content 必须是字符串。"));
            }
        }
        "list" => {
            validate_bounded_integer(arguments, "max_results", 1, MAX_LIST_RESULTS)?;
        }
        "delete" => {
            if !non_empty("path") {
                return Err(ToolError::new("path 不能为空。"));
            }
        }
        _ => {}
    }

    match action.as_str() {
        "search" => worklog_search(base, embedding, arguments),
        "read" => worklog_read(base, arguments),
        "write" => {
            let outcome = worklog_write(base, arguments)?;
            super::worklog_vector::sync_vectors(base, embedding);
            Ok(outcome)
        }
        "append" => {
            let outcome = worklog_append(base, arguments)?;
            super::worklog_vector::sync_vectors(base, embedding);
            Ok(outcome)
        }
        "list" => worklog_list(base, arguments),
        "delete" => {
            let outcome = worklog_delete(base, arguments)?;
            super::worklog_vector::sync_vectors(base, embedding);
            Ok(outcome)
        }
        _ => Err(ToolError::new("未知工作日志操作。")),
    }
}

/// 有界整数参数校验：接受 JSON 整数或可解析的整数字符串（沿用旧函数的宽松输入），
/// 但不再静默夹断；缺失/null 使用原函数默认值。
fn validate_bounded_integer(
    arguments: &Map<String, Value>,
    key: &str,
    minimum: i64,
    maximum: i64,
) -> Result<(), ToolError> {
    let Some(value) = arguments.get(key) else {
        return Ok(());
    };
    if matches!(value, Value::Null) {
        return Ok(());
    }
    let parsed = match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(number) if (minimum..=maximum).contains(&number) => Ok(()),
        _ => Err(ToolError::new(format!(
            "{key} 必须是 {minimum} 到 {maximum} 之间的整数。"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("omnicrawl-tui-worklog-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作日志");
        root
    }

    #[test]
    fn the_legacy_directory_is_renamed_once_and_found_afterwards() {
        let parent = std::env::temp_dir().join("omnicrawl-worklog-migrate");
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(parent.join("knowledge")).expect("建旧目录");
        std::fs::write(parent.join("knowledge").join("note.md"), "正文").expect("写旧笔记");

        let root = migrate_legacy_root(&parent);
        assert_eq!(root, parent.join("worklog"));
        assert!(
            parent.join("worklog").join("note.md").is_file(),
            "内容跟着搬过去"
        );
        assert!(!parent.join("knowledge").exists(), "旧目录不留副本");
        // 再调一次是幂等的：新目录已在，直接返回它。
        assert_eq!(migrate_legacy_root(&parent), parent.join("worklog"));

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn two_directories_are_never_merged() {
        let parent = std::env::temp_dir().join("omnicrawl-worklog-migrate-both");
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(parent.join("knowledge")).expect("建旧目录");
        std::fs::create_dir_all(parent.join("worklog")).expect("建新目录");

        // 两侧都在时不合并：静默合并可能丢掉各自已经演进的内容。
        assert_eq!(migrate_legacy_root(&parent), parent.join("worklog"));
        assert!(parent.join("knowledge").exists(), "旧目录原样保留");

        let _ = std::fs::remove_dir_all(&parent);
    }

    fn arguments(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    /// Obsidian 的 Properties 面板会把 `tags: [a, b]` 改成块状列表，读回时不能丢标签。
    #[test]
    fn block_style_frontmatter_lists_are_parsed() {
        let text = "---\ntitle: 块状标签\ncreated: 2026-11-01\nupdated: 2026-11-02\n\
                    project: omnicrawl\ntags:\n  - tui\n  - rendering\n  - wrap\n\
                    type: log\nstatus: done\naliases:\n  - 别名一\n  - 别名二\n---\n正文\n";
        let (meta, body, extra) = parse_frontmatter(text);
        assert_eq!(body.trim(), "正文");
        let tags = meta_tags(meta.get("tags"));
        assert_eq!(tags, vec!["tui", "rendering", "wrap"]);
        assert_eq!(
            extra
                .iter()
                .find(|(key, _)| key == "aliases")
                .map(|(_, value)| scalar_text(value)),
            Some("['别名一', '别名二']".to_string())
        );
    }

    /// 块状列表里的引号、行尾注释与带 `#` 的标签都要按 YAML 语义还原。
    #[test]
    fn block_list_items_unquote_and_drop_trailing_comments() {
        let text = "---\ntitle: 引号与注释\ntags:\n  - plain\n  - 'quoted tag'\n  \
                    - \"hash#inside\"\n  - commented # 行尾说明\n  - '#leading'\n---\n";
        let (meta, _, _) = parse_frontmatter(text);
        assert_eq!(
            meta_tags(meta.get("tags")),
            vec![
                "plain",
                "quoted tag",
                "hash#inside",
                "commented",
                "#leading"
            ]
        );
    }

    /// 行内写法的既有行为不能被子串匹配或块状分支改动破坏。
    #[test]
    fn inline_list_still_parses_after_block_support() {
        let text = "---\ntitle: 行内\ntags: [a, b]\ntype: note\nstatus: draft\n---\n";
        let (meta, _, extra) = parse_frontmatter(text);
        assert_eq!(meta_tags(meta.get("tags")), vec!["a", "b"]);
        assert!(extra.is_empty(), "白名单外观测到的键不该重复：{extra:?}");
    }

    /// 键值对之间的空列表 `tags:` 之后若紧跟下一个键，应按空字符串而不是吞掉后续键。
    #[test]
    fn empty_block_list_does_not_swallow_following_keys() {
        let text = "---\ntitle: 空标签\ntags:\ntype: note\nstatus: done\n---\n";
        let (meta, _, _) = parse_frontmatter(text);
        assert_eq!(meta_tags(meta.get("tags")), Vec::<String>::new());
        assert_eq!(text_field(&meta, "type"), "note");
        assert_eq!(text_field(&meta, "status"), "done");
    }

    #[test]
    fn dot_dot_paths_are_rejected() {
        let base = WorklogBase::new(temp_root("escape"));
        assert_eq!(
            base.safe_join("../secret.md", "").unwrap_err().message,
            "工作日志路径不允许包含 ..。"
        );
        assert_eq!(
            base.read("../secret").unwrap_err().message,
            "工作日志路径不允许包含 ..。"
        );
    }

    #[test]
    fn notes_are_written_with_frontmatter_and_indexed() {
        let root = temp_root("write");
        let base = WorklogBase::new(&root);
        let meta = base
            .write(
                "projects/demo/2026-09-20-笔记",
                "正文",
                &WriteRequest {
                    title: Some("示例"),
                    tags: Some(&["rust".to_string(), "内核".to_string()]),
                    mode: "create",
                    ..WriteRequest::default()
                },
            )
            .expect("写入应当成功");
        assert_eq!(meta.rel_path, "projects/demo/2026-09-20-笔记.md");
        assert_eq!(meta.title, "示例");
        assert_eq!(meta.note_type, "note");
        assert_eq!(meta.status, "draft");
        assert_eq!(meta.tags, vec!["rust".to_string(), "内核".to_string()]);
        let index = std::fs::read_to_string(root.join(INDEX_FILENAME)).expect("索引应当存在");
        assert!(index.contains("共 1 篇笔记。"), "{index}");
        assert!(
            index.contains("- [示例](projects/demo/2026-09-20-笔记.md)"),
            "{index}"
        );
    }

    #[test]
    fn search_scores_title_matches_higher_and_snippets_around_the_term() {
        let root = temp_root("search");
        let base = WorklogBase::new(&root);
        base.write(
            "topics/rust.md",
            "Rust 内核重写进度：检索命中。",
            &WriteRequest {
                title: Some("Rust 迁移"),
                mode: "create",
                ..WriteRequest::default()
            },
        )
        .expect("写入应当成功");
        base.write(
            "topics/other.md",
            "正文里提到 rust 但与标题无关。",
            &WriteRequest {
                title: Some("其它"),
                mode: "create",
                ..WriteRequest::default()
            },
        )
        .expect("写入应当成功");
        let hits = worklog_search(
            &base,
            &EmbeddingOptions::default(),
            &arguments(json!({"query": "rust"})),
        )
        .expect("搜索应当成功");
        let parsed: Value = serde_json::from_str(&hits).expect("结果是 JSON");
        let entries = parsed.as_array().expect("结果是数组");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["path"], "topics/rust.md");
        assert_eq!(entries[0]["score"], 3);
        assert_eq!(entries[1]["score"], 1);
    }

    /// 重排桩（[memory_rerank]）：倒序返回下标，并记录收到的文档数。
    struct StubEmbeddingRerank {
        seen: std::sync::Mutex<Vec<usize>>,
        fail: bool,
    }

    impl crate::embedding_client::RerankClient for StubEmbeddingRerank {
        fn rerank(
            &self,
            _channel: &crate::embedding_client::RerankChannel,
            _query: &str,
            documents: &[String],
        ) -> Result<Vec<(usize, f32)>, String> {
            self.seen.lock().expect("记录未毒化").push(documents.len());
            if self.fail {
                return Err("桩：故意失败".to_string());
            }
            Ok((0..documents.len())
                .rev()
                .map(|index| (index, index as f32 * 0.1))
                .collect())
        }
    }

    fn embedding_rerank_options(stub: &std::sync::Arc<StubEmbeddingRerank>) -> EmbeddingOptions {
        EmbeddingOptions {
            rerank_enabled: true,
            rerank_channel: Some(crate::embedding_client::RerankChannel {
                model: "stub-rerank".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "stub-key".to_string(),
                timeout_seconds: 5,
            }),
            rerank_client: stub.clone(),
            ..EmbeddingOptions::default()
        }
    }

    #[test]
    fn rerank_reorders_hits_and_keeps_max_results() {
        let root = temp_root("rerank");
        let base = WorklogBase::new(&root);
        for (path, title, body) in [
            ("topics/a.md", "甲", "rust 检索：内核工具表"),
            ("topics/b.md", "乙", "rust 检索：记忆排序"),
            ("topics/c.md", "丙", "rust 检索：工作日志索引"),
        ] {
            base.write(
                path,
                body,
                &WriteRequest {
                    title: Some(title),
                    mode: "create",
                    ..WriteRequest::default()
                },
            )
            .expect("写入应当成功");
        }

        // 倒序重排：结果顺序按重排给出的下标，条数仍按 max_results。
        let stub = std::sync::Arc::new(StubEmbeddingRerank {
            seen: std::sync::Mutex::new(Vec::new()),
            fail: false,
        });
        let options = embedding_rerank_options(&stub);
        let hits = worklog_search(
            &base,
            &options,
            &arguments(json!({"query": "rust 检索", "max_results": 2})),
        )
        .expect("搜索应当成功");
        let parsed: Value = serde_json::from_str(&hits).expect("结果是 JSON");
        let entries = parsed.as_array().expect("结果是数组");
        assert_eq!(entries.len(), 2, "返回条数仍按 max_results：{hits}");
        assert_eq!(entries[0]["path"], "topics/c.md", "按重排顺序返回：{hits}");
        assert_eq!(entries[1]["path"], "topics/b.md", "{hits}");
        assert_eq!(stub.seen.lock().expect("记录未毒化").as_slice(), [3]);
    }

    #[test]
    fn rerank_failure_falls_back_to_local_order() {
        let root = temp_root("rerank-fail");
        let base = WorklogBase::new(&root);
        for (path, title, body) in [
            ("topics/only.md", "回退", "rust 检索回退"),
            ("topics/second.md", "次条", "rust 检索次条"),
        ] {
            base.write(
                path,
                body,
                &WriteRequest {
                    title: Some(title),
                    mode: "create",
                    ..WriteRequest::default()
                },
            )
            .expect("写入应当成功");
        }
        // 重排不可用：检索照旧返回本地排序结果，且失败进入冷却不再外发。
        let stub = std::sync::Arc::new(StubEmbeddingRerank {
            seen: std::sync::Mutex::new(Vec::new()),
            fail: true,
        });
        let options = embedding_rerank_options(&stub);
        let query = arguments(json!({"query": "rust 检索"}));
        let local = worklog_search(&base, &EmbeddingOptions::default(), &query).expect("本地检索");
        let hits = worklog_search(&base, &options, &query).expect("重排失败后回退");
        assert_eq!(hits, local);
        assert!(options.rerank_cooling_down());
        let second = worklog_search(&base, &options, &query).expect("冷却期内本地检索");
        assert_eq!(second, local);
        assert_eq!(stub.seen.lock().expect("记录未毒化").as_slice(), [2]);
    }

    /// 删除笔记：文件消失、索引同步、元数据回传。
    #[test]
    fn deleting_a_note_removes_it_from_the_index() {
        let root = temp_root("delete");
        let base = WorklogBase::new(&root);
        base.write(
            "topics/gone.md",
            "正文",
            &WriteRequest {
                title: Some("待删"),
                project: Some("demo"),
                mode: "create",
                ..WriteRequest::default()
            },
        )
        .expect("写入应当成功");
        assert_eq!(base.list_notes().len(), 1);

        let output = worklog_delete(&base, &arguments(json!({"path": "topics/gone"})))
            .expect("删除应当成功");
        let parsed: Value = serde_json::from_str(&output).expect("结果是 JSON");
        assert_eq!(parsed["deleted"]["title"], "待删", "{output}");
        assert_eq!(parsed["deleted"]["path"], "topics/gone.md", "{output}");
        assert!(base.list_notes().is_empty(), "索引里不该再有这篇");
        assert!(
            !root.join("topics").join("gone.md").is_file(),
            "文件应当已删除"
        );
        let index = std::fs::read_to_string(root.join("INDEX.md")).expect("索引已重建");
        assert!(!index.contains("待删"), "索引正文不该残留：{index}");
    }

    /// 不存在的笔记报错而不是静默成功：删除拼错路径必须让调用方知道。
    #[test]
    fn deleting_a_missing_note_reports_its_path() {
        let root = temp_root("delete-missing");
        let base = WorklogBase::new(&root);
        let error = worklog_delete(&base, &arguments(json!({"path": "topics/none"})))
            .expect_err("不存在的笔记应当报错");
        assert!(
            error.message.contains("工作日志笔记不存在"),
            "{}",
            error.message
        );
    }

    /// INDEX.md / README.md 由工作日志自动维护，删除必须被拒绝。
    #[test]
    fn index_and_readme_cannot_be_deleted() {
        let root = temp_root("delete-index");
        let base = WorklogBase::new(&root);
        base.refresh_index().expect("索引已建立");
        for name in ["INDEX.md", "README.md"] {
            std::fs::write(
                root.join(name),
                "# 由工作日志维护
",
            )
            .expect("写文件");
            let error = worklog_delete(&base, &arguments(json!({"path": name})))
                .expect_err("不该允许删除自动维护的文件");
            assert!(
                error.message.contains("由工作日志自动维护"),
                "{name}: {}",
                error.message
            );
            assert!(root.join(name).is_file(), "{name} 不该被删掉");
        }
    }

    /// 清除工作日志只删笔记：根目录、`README.md`、`INDEX.md` 与非 Markdown 文件都留下。
    #[test]
    fn clear_notes_keeps_the_directory_and_managed_files() {
        let root = temp_root("clear-notes");
        let base = WorklogBase::new(&root);
        std::fs::create_dir_all(root.join("projects")).expect("建子目录");
        std::fs::create_dir_all(root.join("attachments")).expect("建附件目录");
        base.refresh_index().expect("索引已建立");
        std::fs::write(root.join("README.md"), "# 说明\n").expect("写 README");
        std::fs::write(root.join("a.md"), "---\ntitle: A\n---\n正文\n").expect("写笔记");
        std::fs::write(root.join("projects/b.md"), "---\ntitle: B\n---\n正文\n").expect("写笔记");
        std::fs::write(root.join("attachments/pic.png"), "png").expect("写附件");

        let mut removed = base.clear_notes().expect("清除应当成功");
        removed.sort();

        assert_eq!(
            removed,
            vec!["a.md".to_string(), "projects/b.md".to_string()]
        );
        assert!(root.is_dir(), "根目录不该被删");
        assert!(root.join("README.md").is_file(), "README 由工作日志维护");
        assert!(root.join(INDEX_FILENAME).is_file(), "索引要重建出来");
        assert!(root.join("attachments/pic.png").is_file(), "附件不是笔记");
        assert!(!root.join("a.md").exists());
        assert!(!root.join("projects/b.md").exists());
        assert!(base.list_notes().is_empty(), "笔记应当全没了");
    }

    /// 空工作日志清除不报错，返回空清单。
    #[test]
    fn clearing_an_empty_worklog_base_is_a_no_op() {
        let root = temp_root("clear-empty");
        let base = WorklogBase::new(&root);
        assert!(base.clear_notes().expect("空库也算成功").is_empty());
    }

    /// 越界路径与 write/read 同口径，一律拒绝。
    #[test]
    fn deleting_outside_the_worklog_base_is_rejected() {
        let root = temp_root("delete-escape");
        let base = WorklogBase::new(&root);
        let error = worklog_delete(&base, &arguments(json!({"path": "../secret"})))
            .expect_err("越界路径应当被拒绝");
        assert_eq!(error.message, "工作日志路径不允许包含 ..。");
    }

    fn dispatch(base: &WorklogBase, value: Value) -> ToolOutcome {
        worklog_dispatch(
            base,
            &EmbeddingOptions::default(),
            &arguments(value),
        )
    }

    fn direct_arguments(value: Value) -> Map<String, Value> {
        let mut map = arguments(value);
        map.remove("action");
        map
    }

    #[test]
    fn worklog_dispatch_validates_action_and_per_action_fields() {
        let root = temp_root("dispatch-validation");
        let base = WorklogBase::new(&root);

        let missing = dispatch(&base, json!({"query": "x"})).expect_err("缺 action 应报错");
        assert_eq!(
            missing.message,
            "缺少 action。合法动作：search、read、write、append、list、delete。"
        );
        let unknown = dispatch(&base, json!({"action": "find"})).expect_err("未知 action 应报错");
        assert_eq!(
            unknown.message,
            "未知 action：find。合法动作：search、read、write、append、list、delete。"
        );
        assert_eq!(
            dispatch(&base, json!({"action": "search"}))
                .unwrap_err()
                .message,
            "query 不能为空。"
        );
        assert_eq!(
            dispatch(&base, json!({"action": "read"}))
                .unwrap_err()
                .message,
            "path 不能为空。"
        );
        assert_eq!(
            dispatch(&base, json!({"action": "search", "query": "x", "content": "y"}))
                .unwrap_err()
                .message,
            "search 不支持参数 content。search 可用字段：action、query、project、tags、type、status、max_results。"
        );
        assert_eq!(
            dispatch(
                &base,
                json!({"action": "delete", "path": "notes/a.md", "query": "x"})
            )
            .unwrap_err()
            .message,
            "delete 不支持参数 query。delete 可用字段：action、path。"
        );
        assert_eq!(
            dispatch(
                &base,
                json!({"action": "search", "query": "x", "max_results": 51})
            )
            .unwrap_err()
            .message,
            "max_results 必须是 1 到 50 之间的整数。"
        );
        // list 上限 200：到边界放行，超过报错。
        assert!(dispatch(&base, json!({"action": "list", "max_results": 200})).is_ok());
        assert_eq!(
            dispatch(&base, json!({"action": "list", "max_results": 201}))
                .unwrap_err()
                .message,
            "max_results 必须是 1 到 200 之间的整数。"
        );
        assert_eq!(
            dispatch(
                &base,
                json!({"action": "read", "path": "notes/a", "max_chars": 200001})
            )
            .unwrap_err()
            .message,
            "max_chars 必须是 1 到 200000 之间的整数。"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn worklog_dispatch_matches_direct_functions_for_six_actions() {
        let dispatch_root = temp_root("dispatch-six-a");
        let direct_root = temp_root("dispatch-six-b");
        let dispatch_base = WorklogBase::new(&dispatch_root);
        let direct_base = WorklogBase::new(&direct_root);
        let embedding = EmbeddingOptions::default();

        // write
        let write_args = json!({
            "action": "write",
            "path": "notes/dispatch.md",
            "content": "dispatch 正文",
            "title": "分发测试",
            "tags": ["rust"]
        });
        let written = worklog_dispatch(
            &dispatch_base,
            &embedding,
            &arguments(write_args.clone()),
        )
        .expect("write 成功");
        assert_eq!(
            written,
            worklog_write(&direct_base, &direct_arguments(write_args)).expect("direct write 成功")
        );
        assert!(written.contains("notes/dispatch.md"), "{written}");

        // read
        let read_args = json!({"action": "read", "path": "notes/dispatch.md"});
        assert_eq!(
            worklog_dispatch(
                &dispatch_base,
                &embedding,
                &arguments(read_args.clone())
            )
            .expect("read 成功"),
            worklog_read(&direct_base, &direct_arguments(read_args)).expect("direct read 成功")
        );

        // append
        let append_args = json!({
            "action": "append",
            "path": "notes/dispatch.md",
            "content": "追加一段"
        });
        assert_eq!(
            worklog_dispatch(
                &dispatch_base,
                &embedding,
                &arguments(append_args.clone())
            )
            .expect("append 成功"),
            worklog_append(&direct_base, &direct_arguments(append_args))
                .expect("direct append 成功")
        );

        // list
        let list_args = json!({"action": "list", "path": "notes"});
        assert_eq!(
            worklog_dispatch(
                &dispatch_base,
                &embedding,
                &arguments(list_args.clone())
            )
            .expect("list 成功"),
            worklog_list(&direct_base, &direct_arguments(list_args)).expect("direct list 成功")
        );

        // search
        let search_args = json!({"action": "search", "query": "dispatch"});
        assert_eq!(
            worklog_dispatch(
                &dispatch_base,
                &embedding,
                &arguments(search_args.clone())
            )
            .expect("search 成功"),
            worklog_search(
                &direct_base,
                &embedding,
                &direct_arguments(search_args)
            )
            .expect("direct search 成功")
        );

        // delete
        let delete_args = json!({"action": "delete", "path": "notes/dispatch.md"});
        assert_eq!(
            worklog_dispatch(
                &dispatch_base,
                &embedding,
                &arguments(delete_args.clone())
            )
            .expect("delete 成功"),
            worklog_delete(&direct_base, &direct_arguments(delete_args))
                .expect("direct delete 成功")
        );
        assert!(!dispatch_root.join("notes/dispatch.md").exists());
        let _ = std::fs::remove_dir_all(&dispatch_root);
        let _ = std::fs::remove_dir_all(&direct_root);
    }
}
