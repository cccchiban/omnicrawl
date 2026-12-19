//! 长期记忆的原始索引、Markdown 正文、访问计数与向量检索。

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, FixedOffset, Local};
use serde_json::{json, Value};

use crate::error::SessionStoreError;
use crate::locking::{atomic_write_text, DurableWritePolicy};
use crate::memory::{
    dedupe_directories, format_memory_datetime, format_memory_markdown, normalize_content,
    normalize_directory, read_markdown_body, MemoryIndexEntry,
};
use crate::memory_ranking::{
    classify_storage_directory, directories_overlap, make_summary, merge_memory_content,
    normalize_for_compare, score_related_entry, text_similarity, DocumentProfile, MemoryScorer,
    SearchQuery, DEFAULT_STORAGE_DIRECTORIES,
};
use crate::memory_vector::MemoryEmbedder;

/// 候选记忆摘要，供模型先低成本判断是否需要读取全文。
#[derive(Debug, Clone, PartialEq)]
pub struct MemorySearchResult {
    pub id: String,
    pub summary: String,
    pub storage_directory: String,
    pub related_directories: Vec<String>,
    pub timestamp: DateTime<FixedOffset>,
}

/// 完整记忆内容，只有模型明确需要细节时才返回。
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryRecord {
    pub id: String,
    pub timestamp: DateTime<FixedOffset>,
    pub related_directories: Vec<String>,
    pub content: String,
}

/// 模型写入长期记忆时提交的最小结构。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryWriteRequest {
    pub content: String,
    pub related_directories: Vec<String>,
    pub storage_directory: Option<String>,
    pub source_event: Option<String>,
    /// 这条写入**推翻**了哪些既有记忆（对应 Mem0 的 DELETE）。
    ///
    /// 只当新事实与旧记忆冲突时才填：被点名的记忆在本次写入后删除，新事实按新增落盘。
    /// 为空表示「补充或新增」，不会删除任何既有记忆。
    pub supersedes: Vec<String>,
}

pub struct MemoryStore {
    root: PathBuf,
    index_path: PathBuf,
    policy: DurableWritePolicy,
    embedder: Option<Arc<dyn MemoryEmbedder>>,
}

impl MemoryStore {
    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self::open_with_policy(root, DurableWritePolicy::default())
    }

    pub fn open_with_policy(root: impl Into<PathBuf>, policy: DurableWritePolicy) -> Self {
        let root = root.into();
        Self {
            index_path: root.join("index.json"),
            root,
            policy,
            embedder: None,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 挂载记忆向量化执行器：搜索、读取与写后同步/失效会走持久化向量索引。
    pub fn with_embedder(mut self, embedder: Arc<dyn MemoryEmbedder>) -> Self {
        self.embedder = Some(embedder);
        self
    }

    pub(crate) fn memory_embedder(&self) -> Option<&Arc<dyn MemoryEmbedder>> {
        self.embedder.as_ref()
    }

    pub(crate) fn durable_policy(&self) -> &DurableWritePolicy {
        &self.policy
    }

    /// 读取指定记忆全文，并对实际读到的记忆执行加深回忆。
    ///
    /// 挂载嵌入器且向量库里有校验通过的完整正文时优先从向量库读回；否则回退 Markdown 文件。
    pub fn read(&self, memory_ids: &[Value]) -> Result<Vec<MemoryRecord>, SessionStoreError> {
        let ids = crate::memory::dedupe_strings(memory_ids);
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut preferred = self.vector_backed_bodies(&ids);
        let using_vectors = !preferred.is_empty();
        let mut entries = self.load_entries()?;
        let now = Local::now().fixed_offset();
        let mut records = Vec::new();
        for id in ids {
            let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) else {
                continue;
            };
            let content = if let Some(content) = preferred.remove(&id) {
                content
            } else {
                let path = self.memory_path(entry)?;
                if !path.is_file() {
                    continue;
                }
                let content = read_markdown_body(&path)?;
                let markdown = format_memory_markdown(now, &entry.related_directories, &content);
                std::fs::write(&path, markdown).map_err(|error| {
                    SessionStoreError::new(format!("写入记忆文件失败：{}，{error}", path.display()))
                })?;
                content
            };
            entry.timestamp = now;
            entry.touch_count += 1;
            records.push(MemoryRecord {
                id,
                timestamp: now,
                related_directories: entry.related_directories.clone(),
                content,
            });
        }
        if !records.is_empty() {
            self.save_entries(&mut entries)?;
            if using_vectors {
                self.touch_snapshot(&entries);
            }
        }
        Ok(records)
    }

    /// 读取索引；索引文件不存在时返回空列表。
    pub fn load_entries(&self) -> Result<Vec<MemoryIndexEntry>, SessionStoreError> {
        if !self.index_path.is_file() {
            return Ok(Vec::new());
        }
        let text = std::fs::read_to_string(&self.index_path).map_err(|error| {
            SessionStoreError::new(format!(
                "读取记忆索引失败：{}，{error}",
                self.index_path.display()
            ))
        })?;
        let data: Value = serde_json::from_str(&text).map_err(|error| {
            SessionStoreError::new(format!(
                "记忆索引 JSON 解析失败：{}，第 {} 行第 {} 列：{error}",
                self.index_path.display(),
                error.line(),
                error.column()
            ))
        })?;
        let memories = match data.get("memories") {
            None => &Vec::new(),
            Some(Value::Array(items)) => items,
            Some(_) => {
                return Err(SessionStoreError::new(
                    "记忆索引顶层字段 memories 必须是列表。",
                ))
            }
        };
        let mut entries = Vec::new();
        for item in memories {
            if item.is_object() {
                entries.push(MemoryIndexEntry::from_dict(item)?);
            }
        }
        Ok(entries)
    }

    /// 落盘索引：先按（存储目录、路径）排序，再走原子替换。
    pub fn save_entries(&self, entries: &mut [MemoryIndexEntry]) -> Result<(), SessionStoreError> {
        std::fs::create_dir_all(&self.root).map_err(|error| {
            SessionStoreError::new(format!(
                "创建记忆目录失败：{}，{error}",
                self.root.display()
            ))
        })?;
        entries.sort_by(|left, right| {
            (left.storage_directory.as_str(), left.path.as_str())
                .cmp(&(right.storage_directory.as_str(), right.path.as_str()))
        });
        let payload = json!({
            "memories": entries.iter().map(MemoryIndexEntry::to_dict).collect::<Vec<Value>>(),
        });
        let text = serde_json::to_string_pretty(&payload).expect("记忆索引可序列化");
        atomic_write_text(&self.index_path, &text, self.policy.fsync).map_err(|error| {
            SessionStoreError::new(format!(
                "写入记忆索引失败：{}，{error}",
                self.index_path.display()
            ))
        })
    }

    /// 记忆条目对应的绝对路径；越出记忆根目录时报错。
    pub fn memory_path(&self, entry: &MemoryIndexEntry) -> Result<PathBuf, SessionStoreError> {
        let candidate = self.root.join(&entry.path);
        let path = normalize_path(&candidate)?;
        let root = normalize_path(&self.root)?;
        if !path.starts_with(&root) {
            return Err(SessionStoreError::new(format!(
                "记忆路径越界：{}",
                entry.path
            )));
        }
        Ok(path)
    }

    pub fn to_search_result(&self, entry: &MemoryIndexEntry) -> MemorySearchResult {
        MemorySearchResult {
            id: entry.id.clone(),
            summary: entry.summary.clone(),
            storage_directory: entry.storage_directory.clone(),
            related_directories: entry.related_directories.clone(),
            timestamp: entry.timestamp,
        }
    }

    /// 生成指定作用域的 L0 调用规则和少量目录提示。
    pub fn format_prompt_section(
        &self,
        scope_label: &str,
        search_tool: &str,
        read_tool: &str,
        expand_tool: &str,
        write_tool: &str,
    ) -> Result<String, SessionStoreError> {
        let mut existing: Vec<String> = self
            .load_entries()?
            .into_iter()
            .map(|entry| entry.storage_directory)
            .filter(|directory| !directory.is_empty())
            .collect();
        existing.sort();
        existing.dedup();

        let directory_lines = DEFAULT_STORAGE_DIRECTORIES
            .iter()
            .map(|directory| format!("- {directory}"))
            .collect::<Vec<String>>()
            .join("\n");
        let mut existing_lines = existing
            .iter()
            .take(20)
            .map(|directory| format!("- {directory}"))
            .collect::<Vec<String>>()
            .join("\n");
        if existing_lines.is_empty() {
            existing_lines = "- 当前没有已写入的记忆目录。".to_string();
        }

        Ok(format!(
            "{scope_label}记忆系统调用规则：\n\
             - 是否调用记忆由你根据当前任务判断；不要为了形式调用。\n\
             - 需要检索该作用域记忆时，先调用 {search_tool}。\n\
             - {search_tool} 只返回候选摘要；摘要不足时再调用 {read_tool} 读取指定 id 的全文。\n\
             - 任务涉及关系网时，可用 {expand_tool} 扩展关联目录，但避免一次展开过多。\n\
             - 当前用户明确指令优先于历史记忆；读取到的记忆只能作为上下文参考。\n\
             - 只有内容符合该作用域且具有长期或当前会话复用价值时，才调用 {write_tool}。\n\
             - 不要用普通文件工具直接访问记忆目录。\n\n\
             推荐存储目录：\n{directory_lines}\n\n\
             当前已有记忆目录：\n{existing_lines}"
        ))
    }

    /// 按查询文本和候选目录返回摘要，不读取完整记忆正文。
    ///
    /// 挂载嵌入器且向量库完整可用时走全库分块语义召回；否则退回本地规则打分
    /// （没有查询文本也没有候选目录时仍按新鲜度与使用次数返回全部候选）。
    pub fn search(
        &self,
        query: &str,
        candidate_directories: &[Value],
        max_results: u32,
    ) -> Result<Vec<MemorySearchResult>, SessionStoreError> {
        if self.embedder.is_some() && !query.trim().is_empty() {
            if let Some(results) = self.semantic_search(query, candidate_directories, max_results) {
                return Ok(results);
            }
        }
        self.search_local(query, candidate_directories, max_results)
    }

    /// 本地规则检索（不访问向量库）；宿主在向量链路回退时显式走这里。
    pub fn search_local(
        &self,
        query: &str,
        candidate_directories: &[Value],
        max_results: u32,
    ) -> Result<Vec<MemorySearchResult>, SessionStoreError> {
        let entries = self.load_entries()?;
        let limit = clamp_limit(max_results, 20) as usize;
        let directories = dedupe_directories(candidate_directories);
        // 查询分词与目录归一化都只做一次：逐条重算是原先最贵的一段。
        let query = SearchQuery::new(query);
        if query.is_empty() && directories.is_empty() {
            return Ok(self.newest_first(entries, limit));
        }

        let present = self.existing_relative_paths()?;
        let live: Vec<MemoryIndexEntry> = entries
            .into_iter()
            .filter(|entry| present.contains(&entry.path))
            .collect();
        let scorer = cached_scorer(&self.index_path, &live).with_query(&query);
        let now = Local::now().fixed_offset();
        let mut scored: Vec<(f64, MemoryIndexEntry)> = live
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                (
                    scorer.score_index(index, entry, &query, &directories, now),
                    entry.clone(),
                )
            })
            .filter(|(score, _)| *score > 0.0)
            .collect();

        // 稳定排序：分数、时间戳、使用次数依次降序，完全并列时保持索引顺序。
        scored.sort_by(|left, right| {
            right
                .0
                .partial_cmp(&left.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.1.timestamp.cmp(&left.1.timestamp))
                .then_with(|| right.1.touch_count.cmp(&left.1.touch_count))
        });
        Ok(scored
            .into_iter()
            .take(limit)
            .map(|(_, entry)| self.to_search_result(&entry))
            .collect())
    }

    /// 无查询时的候选：按新鲜度与使用次数排序，不需要任何打分。
    fn newest_first(
        &self,
        entries: Vec<MemoryIndexEntry>,
        limit: usize,
    ) -> Vec<MemorySearchResult> {
        let Ok(present) = self.existing_relative_paths() else {
            return Vec::new();
        };
        let mut live: Vec<MemoryIndexEntry> = entries
            .into_iter()
            .filter(|entry| present.contains(&entry.path))
            .collect();
        live.sort_by(|left, right| {
            right
                .timestamp
                .cmp(&left.timestamp)
                .then_with(|| right.touch_count.cmp(&left.touch_count))
        });
        live.into_iter()
            .take(limit)
            .map(|entry| self.to_search_result(&entry))
            .collect()
    }

    /// 记忆根目录下实际存在的相对路径集合（统一分隔符）。
    ///
    /// 逐条 `is_file()` 每次都要解析路径；记忆上百条时这一段是主要的固定开销，
    /// 一次目录遍历足以回答「哪些条目还活着」。
    fn existing_relative_paths(&self) -> Result<BTreeSet<String>, SessionStoreError> {
        let mut present: BTreeSet<String> = BTreeSet::new();
        let mut stack = vec![self.root.clone()];
        while let Some(directory) = stack.pop() {
            let Ok(reader) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in reader.flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() {
                    stack.push(path);
                    continue;
                }
                let Ok(relative) = path.strip_prefix(&self.root) else {
                    continue;
                };
                present.insert(relative.to_string_lossy().replace('\\', "/"));
            }
        }
        Ok(present)
    }

    /// 沿关联目录扩展候选摘要，默认只展开一层关系。
    pub fn expand_related(
        &self,
        memory_ids: &[Value],
        max_depth: u32,
        max_results: u32,
    ) -> Result<Vec<MemorySearchResult>, SessionStoreError> {
        let ids = crate::memory::dedupe_strings(memory_ids);
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let entries = self.load_entries()?;
        let mut frontier: BTreeSet<String> = BTreeSet::new();
        for memory_id in &ids {
            let Some(entry) = entries.iter().find(|entry| &entry.id == memory_id) else {
                continue;
            };
            frontier.insert(entry.storage_directory.clone());
            frontier.extend(entry.related_directories.iter().cloned());
        }
        if frontier.is_empty() {
            return Ok(Vec::new());
        }

        let limit = clamp_limit(max_results, 20) as usize;
        let depth_limit = clamp_limit(max_depth, 3) as usize;
        let mut seen: BTreeSet<String> = ids.iter().cloned().collect();
        let mut found: Vec<(String, f64, MemoryIndexEntry)> = Vec::new();

        for depth in 0..depth_limit {
            let mut next_frontier: BTreeSet<String> = BTreeSet::new();
            for entry in &entries {
                if seen.contains(&entry.id) || !self.memory_path(entry)?.is_file() {
                    continue;
                }
                let score = score_related_entry(entry, &frontier, depth);
                if score <= 0.0 {
                    continue;
                }
                found.push((entry.id.clone(), score, entry.clone()));
                seen.insert(entry.id.clone());
                next_frontier.extend(entry.related_directories.iter().cloned());
                next_frontier.insert(entry.storage_directory.clone());
            }

            if next_frontier.is_empty() || found.len() >= limit {
                break;
            }
            frontier = next_frontier;
        }

        found.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.2.timestamp.cmp(&left.2.timestamp))
                .then_with(|| right.2.touch_count.cmp(&left.2.touch_count))
        });
        Ok(found
            .into_iter()
            .take(limit)
            .map(|(_, _, entry)| self.to_search_result(&entry))
            .collect())
    }

    /// 写入或合并长期记忆，并在写入后执行一次过期清理。
    ///
    /// 批量请求先全部校验与归一化，再开始落盘——避免后续请求非法时前面已经写出
    /// Markdown 但索引没更新。落盘中途出错则尽力回滚，不留未索引记忆。
    pub fn write(
        &self,
        memories: &[MemoryWriteRequest],
    ) -> Result<Vec<MemoryRecord>, SessionStoreError> {
        if memories.is_empty() {
            return Ok(Vec::new());
        }

        let mut prepared = Vec::new();
        for request in memories {
            prepared.push(self.prepare_write_request(request)?);
        }
        std::fs::create_dir_all(&self.root).map_err(|error| {
            SessionStoreError::new(format!(
                "创建记忆目录失败：{}，{error}",
                self.root.display()
            ))
        })?;

        let mut entries = self.load_entries()?;
        let mut records = Vec::new();
        let mut created_paths: Vec<PathBuf> = Vec::new();
        let mut updated_backups: Vec<(PathBuf, Option<String>)> = Vec::new();
        let mut superseded_ids: Vec<String> = Vec::new();

        let outcome = (|| -> Result<(), SessionStoreError> {
            for (prepared_request, (content, storage_directory, related_directories)) in
                memories.iter().zip(prepared.iter())
            {
                // 被本条写入推翻的旧记忆先收集，落盘成功后再统一删除：删除不可回滚，
                // 因此只在整个批次都写成功之后执行。
                for memory_id in &prepared_request.supersedes {
                    let normalized = memory_id.trim();
                    if normalized.is_empty() {
                        continue;
                    }
                    if !entries.iter().any(|entry| entry.id == normalized) {
                        return Err(SessionStoreError::new(format!(
                            "要取代的记忆不存在：{normalized}"
                        )));
                    }
                    if !superseded_ids.iter().any(|known| known == normalized) {
                        superseded_ids.push(normalized.to_string());
                    }
                }
                let existing = self.find_duplicate_entry(
                    &entries,
                    content,
                    storage_directory,
                    related_directories,
                )?;
                match existing {
                    Some(index) => {
                        let path = self.memory_path(&entries[index])?;
                        if !updated_backups.iter().any(|(known, _)| known == &path) {
                            let previous = if path.is_file() {
                                Some(std::fs::read_to_string(&path).map_err(|error| {
                                    SessionStoreError::new(format!(
                                        "读取记忆文件失败：{}，{error}",
                                        path.display()
                                    ))
                                })?)
                            } else {
                                None
                            };
                            updated_backups.push((path, previous));
                        }
                        let record = self.update_existing_memory(
                            &mut entries[index],
                            content,
                            related_directories,
                        )?;
                        records.push(record);
                    }
                    None => {
                        let record = self.create_memory(
                            content,
                            storage_directory,
                            related_directories,
                            &entries,
                        )?;
                        created_paths.push(
                            self.root
                                .join(storage_directory)
                                .join(format!("{}.md", record.id)),
                        );
                        entries.push(MemoryIndexEntry {
                            id: record.id.clone(),
                            path: format!("{storage_directory}/{}.md", record.id),
                            storage_directory: storage_directory.clone(),
                            timestamp: record.timestamp,
                            touch_count: 0,
                            related_directories: record.related_directories.clone(),
                            summary: make_summary(&record.content, 120),
                        });
                        records.push(record);
                    }
                }
            }
            self.save_entries(&mut entries)
        })();

        if let Err(error) = outcome {
            self.rollback_file_changes(&created_paths, &updated_backups);
            return Err(error);
        }

        // 索引已落盘，此时再删被取代的记忆文件；删不掉就让整次写入失败，
        // 免得正文留在盘上、索引里却已经没有了。
        if !superseded_ids.is_empty() {
            let _ = self.remove_superseded_entries(&superseded_ids)?;
        }

        // 内容变了就抬一次做梦水位：整理时机由状态层判定，这里只报事实。
        crate::memory_dream::record_memory_change(&self.root);
        self.clean_expired_memories()?;
        if self.embedder.is_some() {
            self.prepare_vectors();
        } else {
            let ids = records.iter().map(|record| record.id.clone()).collect::<Vec<_>>();
            self.invalidate_vector_entries(&ids);
        }
        Ok(records)
    }

    /// 删除被新事实推翻的既有记忆（含索引条目），并清理空目录；返回实际删掉的 id。
    fn remove_superseded_entries(
        &self,
        memory_ids: &[String],
    ) -> Result<Vec<String>, SessionStoreError> {
        let mut entries = self.load_entries()?;
        let mut removed: Vec<String> = Vec::new();
        entries.retain(|entry| {
            if memory_ids.iter().any(|memory_id| memory_id == &entry.id) {
                removed.push(entry.id.clone());
                if let Ok(path) = self.memory_path(entry) {
                    if path.is_file() {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                false
            } else {
                true
            }
        });
        if removed.is_empty() {
            return Ok(Vec::new());
        }
        self.save_entries(&mut entries)?;
        self.invalidate_vector_entries(&removed);
        self.clean_empty_directories();
        crate::memory_dream::record_memory_change(&self.root);
        Ok(removed)
    }

    /// 校验并归一化一条写入请求：正文、存储目录、关联目录。
    fn prepare_write_request(
        &self,
        request: &MemoryWriteRequest,
    ) -> Result<(String, String, Vec<String>), SessionStoreError> {
        let content = normalize_content(&request.content);
        if content.is_empty() {
            return Err(SessionStoreError::new("写入记忆的 content 不能为空。"));
        }
        let storage_directory =
            self.choose_storage_directory(&content, request.storage_directory.as_deref())?;
        let requested: Vec<Value> = request
            .related_directories
            .iter()
            .map(|item| Value::String(item.clone()))
            .collect();
        let mut related_directories = dedupe_directories(&requested);
        if !related_directories.contains(&storage_directory) {
            related_directories.push(storage_directory.clone());
        }
        Ok((content, storage_directory, related_directories))
    }

    fn choose_storage_directory(
        &self,
        content: &str,
        requested_directory: Option<&str>,
    ) -> Result<String, SessionStoreError> {
        match requested_directory {
            Some(directory) if !directory.trim().is_empty() => normalize_directory(directory),
            _ => Ok(classify_storage_directory(content)),
        }
    }

    fn create_memory(
        &self,
        content: &str,
        storage_directory: &str,
        related_directories: &[String],
        existing_entries: &[MemoryIndexEntry],
    ) -> Result<MemoryRecord, SessionStoreError> {
        let timestamp = Local::now().fixed_offset();
        let memory_id = self.make_memory_id(timestamp, existing_entries);
        let path = self
            .root
            .join(storage_directory)
            .join(format!("{memory_id}.md"));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                SessionStoreError::new(format!("创建记忆目录失败：{}，{error}", parent.display()))
            })?;
        }
        let markdown = format_memory_markdown(timestamp, related_directories, content);
        std::fs::write(&path, markdown).map_err(|error| {
            SessionStoreError::new(format!("写入记忆文件失败：{}，{error}", path.display()))
        })?;
        Ok(MemoryRecord {
            id: memory_id,
            timestamp,
            related_directories: related_directories.to_vec(),
            content: content.to_string(),
        })
    }

    fn update_existing_memory(
        &self,
        entry: &mut MemoryIndexEntry,
        content: &str,
        related_directories: &[String],
    ) -> Result<MemoryRecord, SessionStoreError> {
        let path = self.memory_path(entry)?;
        let old_content = if path.is_file() {
            read_markdown_body(&path)?
        } else {
            String::new()
        };
        let merged = merge_memory_content(&old_content, content);
        let timestamp = Local::now().fixed_offset();
        entry.timestamp = timestamp;
        entry.touch_count += 1;

        let mut combined: Vec<Value> = entry
            .related_directories
            .iter()
            .map(|item| Value::String(item.clone()))
            .collect();
        combined.extend(
            related_directories
                .iter()
                .map(|item| Value::String(item.clone())),
        );
        entry.related_directories = dedupe_directories(&combined);
        entry.summary = make_summary(&merged, 120);

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                SessionStoreError::new(format!("创建记忆目录失败：{}，{error}", parent.display()))
            })?;
        }
        let markdown = format_memory_markdown(timestamp, &entry.related_directories, &merged);
        std::fs::write(&path, markdown).map_err(|error| {
            SessionStoreError::new(format!("写入记忆文件失败：{}，{error}", path.display()))
        })?;
        Ok(MemoryRecord {
            id: entry.id.clone(),
            timestamp,
            related_directories: entry.related_directories.clone(),
            content: merged,
        })
    }

    /// 找近似重复的既有记忆：内容归一化后相同，或相似度达到 0.9。
    fn find_duplicate_entry(
        &self,
        entries: &[MemoryIndexEntry],
        content: &str,
        storage_directory: &str,
        related_directories: &[String],
    ) -> Result<Option<usize>, SessionStoreError> {
        let normalized_content = normalize_for_compare(content);
        for (index, entry) in entries.iter().enumerate() {
            if entry.storage_directory != storage_directory
                && !directories_overlap(&entry.related_directories, related_directories)
            {
                continue;
            }
            let path = self.memory_path(entry)?;
            let old_content = if path.is_file() {
                read_markdown_body(&path)?
            } else {
                entry.summary.clone()
            };
            if normalize_for_compare(&old_content) == normalized_content {
                return Ok(Some(index));
            }
            if text_similarity(&old_content, content) >= 0.9 {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    /// 批量写入失败时尽力回滚已落盘文件，避免未索引记忆残留。
    fn rollback_file_changes(
        &self,
        created_paths: &[PathBuf],
        updated_file_backups: &[(PathBuf, Option<String>)],
    ) {
        for path in created_paths {
            if path.is_file() {
                let _ = std::fs::remove_file(path);
            }
        }
        for (path, previous_text) in updated_file_backups {
            match previous_text {
                None => {
                    if path.is_file() {
                        let _ = std::fs::remove_file(path);
                    }
                }
                Some(text) => {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(path, text);
                }
            }
        }
    }

    /// 记忆 id：时间戳到秒，冲突时追加三位序号。
    fn make_memory_id(
        &self,
        timestamp: DateTime<FixedOffset>,
        existing_entries: &[MemoryIndexEntry],
    ) -> String {
        let base = timestamp.format("%Y%m%d-%H%M%S").to_string();
        let mut memory_id = base.clone();
        let mut suffix = 1;
        while existing_entries.iter().any(|entry| entry.id == memory_id)
            || self.memory_file_exists(&memory_id)
        {
            suffix += 1;
            memory_id = format!("{base}-{suffix:03}");
        }
        memory_id
    }

    fn memory_file_exists(&self, memory_id: &str) -> bool {
        if !self.root.is_dir() {
            return false;
        }
        let target = format!("{memory_id}.md");
        let mut stack = vec![self.root.clone()];
        while let Some(directory) = stack.pop() {
            let Ok(items) = std::fs::read_dir(&directory) else {
                continue;
            };
            for item in items.flatten() {
                let path = item.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.file_name().and_then(|name| name.to_str()) == Some(target.as_str()) {
                    return true;
                }
            }
        }
        false
    }

    /// 按 id 删除记忆：删文件、摘索引条目、清空目录。
    ///
    /// 返回实际删掉的 id。不存在的 id 只跳过、不报错——删除可重复执行，模型拿着一份稍旧
    /// 的摘要重试时不该因为「已经没了」而失败。
    pub fn delete(&self, memory_ids: &[Value]) -> Result<Vec<String>, SessionStoreError> {
        let ids = crate::memory::dedupe_strings(memory_ids);
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.remove_superseded_entries(&ids)
    }

    /// 按 7 + touch_count 天规则清理过期记忆，并移除空目录。
    ///
    /// 天数固定为「7 + touch_count」是历史行为；界面上可配遗忘时间之后，新路径走
    /// [`MemoryStore::clean_expired_memories_with`]，这里保留给不关心配置的调用方。
    pub fn clean_expired_memories(&self) -> Result<Vec<String>, SessionStoreError> {
        self.clean_expired_memories_with(7.0)
    }

    /// 按给定基准天数清理：`age_days >= forget_after_days + touch_count` 即过期。
    ///
    /// `touch_count` 加成保留：被反复召回的记忆更难被忘掉。天数由调用方从
    /// `[memory] forget_after_days` 取，配置缺省时是一年。
    pub fn clean_expired_memories_with(
        &self,
        forget_after_days: f64,
    ) -> Result<Vec<String>, SessionStoreError> {
        let mut entries = self.load_entries()?;
        if entries.is_empty() {
            return Ok(Vec::new());
        }

        let now = Local::now().fixed_offset();
        let mut kept: Vec<MemoryIndexEntry> = Vec::new();
        let mut deleted_paths: Vec<String> = Vec::new();
        let mut deleted_ids: Vec<String> = Vec::new();
        for entry in std::mem::take(&mut entries) {
            let age_days =
                (now - entry.timestamp).num_microseconds().unwrap_or(0) as f64 / 1e6 / 86400.0;
            let expire_days = forget_after_days + entry.touch_count as f64;
            if age_days < expire_days {
                kept.push(entry);
                continue;
            }

            let path = self.memory_path(&entry)?;
            deleted_paths.push(entry.path.clone());
            deleted_ids.push(entry.id.clone());
            if path.is_file() {
                std::fs::remove_file(&path).map_err(|error| {
                    SessionStoreError::new(format!("删除过期记忆失败：{}，{error}", entry.path))
                })?;
            }
        }

        if !deleted_paths.is_empty() {
            self.save_entries(&mut kept)?;
            self.invalidate_vector_entries(&deleted_ids);
            self.clean_empty_directories();
            crate::memory_dream::record_memory_change(&self.root);
        }
        Ok(deleted_paths)
    }

    /// 清空全部记忆：删掉根目录下所有索引条目与记忆文件，返回实际删掉的 id。
    ///
    /// 与 [`MemoryStore::delete`] 的区别是作用范围：这里不看 id、不看时间，整个 store 清空。
    /// 界面上是「消除所有记忆」，调用方必须先让用户确认——本方法不做二次确认。
    pub fn clear_all(&self) -> Result<Vec<String>, SessionStoreError> {
        let entries = self.load_entries()?;
        if entries.is_empty() {
            self.clear_vector_index();
            return Ok(Vec::new());
        }
        let mut removed: Vec<String> = Vec::new();
        for entry in &entries {
            removed.push(entry.id.clone());
            // 单条删不掉就继续：目标是把能删的都删掉，不该被一个坏条目卡住。
            if let Ok(path) = self.memory_path(entry) {
                if path.is_file() {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        self.save_entries(&mut Vec::new())?;
        self.clear_vector_index();
        self.clean_empty_directories();
        // 清空之后没有内容可整理：把水位一并归零，免得一次「消除所有记忆」还留下
        // 一个待整理标记、随后为一片空白做一次梦。
        let _ = crate::memory_dream::save_state(
            &self.root,
            &crate::memory_dream::DreamState::default(),
        );
        Ok(removed)
    }

    /// 递归删除记忆根目录下的空目录（失败忽略）。
    pub fn clean_empty_directories(&self) {
        if !self.root.is_dir() {
            return;
        }
        let mut directories: Vec<PathBuf> = Vec::new();
        let mut stack = vec![self.root.clone()];
        while let Some(directory) = stack.pop() {
            let Ok(items) = std::fs::read_dir(&directory) else {
                continue;
            };
            for item in items.flatten() {
                let path = item.path();
                if path.is_dir() {
                    directories.push(path.clone());
                    stack.push(path);
                }
            }
        }
        // 由深到浅删除，父目录才可能在子目录清空后也变空。
        directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        for directory in directories {
            let _ = std::fs::remove_dir(&directory);
        }
    }

    /// 渲染用：把时间戳按本地时区格式化（供调用方与对照测试使用）。
    pub fn render_timestamp(timestamp: DateTime<FixedOffset>) -> String {
        format_memory_datetime(timestamp)
    }
}

/// 条数上限：非法值按 1 处理，合法值夹在 [1, maximum] 内（对应 Python `_clamp`）。
fn clamp_limit(value: u32, maximum: u32) -> u32 {
    value.clamp(1, maximum)
}

/// 旧记忆目录迁移结果，供启动日志和测试使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryMigrationResult {
    pub migrated: bool,
    pub destination: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub imported_count: usize,
}

/// 把旧 `memory/` 迁移到项目级记忆目录，并保留失败可恢复性。
///
/// 目标不存在时直接改名，完整保留旧索引、时间戳与触碰次数；目标已存在时先通过 `MemoryStore`
/// 导入旧正文，再把源目录改名为带时间戳的备份——导入失败就不动源目录，避免启动过程造成
/// 不可逆的数据丢失。
pub fn migrate_legacy_memory(
    source_root: &Path,
    destination_root: &Path,
) -> Result<MemoryMigrationResult, SessionStoreError> {
    let source = source_root.to_path_buf();
    let destination = destination_root.to_path_buf();
    if source == destination || !source.exists() {
        return Ok(MemoryMigrationResult {
            migrated: false,
            destination,
            backup_path: None,
            imported_count: 0,
        });
    }
    if !source.is_dir() {
        return Err(SessionStoreError::new(format!(
            "旧记忆路径不是目录：{}",
            source.display()
        )));
    }
    if destination.exists() && !destination.is_dir() {
        return Err(SessionStoreError::new(format!(
            "项目级记忆路径不是目录：{}",
            destination.display()
        )));
    }

    if !destination.exists() {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                SessionStoreError::new(format!("创建记忆目录失败：{}，{error}", parent.display()))
            })?;
        }
        std::fs::rename(&source, &destination).map_err(|error| {
            SessionStoreError::new(format!(
                "迁移旧记忆目录失败：{} -> {}，{error}",
                source.display(),
                destination.display()
            ))
        })?;
        return Ok(MemoryMigrationResult {
            migrated: true,
            destination,
            backup_path: None,
            imported_count: 0,
        });
    }

    let source_store = MemoryStore::open(&source);
    let destination_store = MemoryStore::open(&destination);
    let mut requests: Vec<MemoryWriteRequest> = Vec::new();
    for entry in source_store.load_entries()? {
        let path = source_store.memory_path(&entry)?;
        if !path.is_file() {
            continue;
        }
        requests.push(MemoryWriteRequest {
            content: read_markdown_body(&path)?,
            related_directories: entry.related_directories.clone(),
            storage_directory: Some(entry.storage_directory.clone()),
            source_event: Some("legacy_memory_migration".to_string()),
            supersedes: Vec::new(),
        });
    }
    let imported_count = requests.len();
    if !requests.is_empty() {
        destination_store.write(&requests)?;
    }

    let backup_path = next_memory_backup_path(&source);
    std::fs::rename(&source, &backup_path).map_err(|error| {
        SessionStoreError::new(format!(
            "备份旧记忆目录失败：{} -> {}，{error}",
            source.display(),
            backup_path.display()
        ))
    })?;
    Ok(MemoryMigrationResult {
        migrated: true,
        destination,
        backup_path: Some(backup_path),
        imported_count,
    })
}

/// 备份目录名：`<原名>.migrated-<时间戳>`，冲突时追加三位序号。
fn next_memory_backup_path(source: &Path) -> PathBuf {
    let stamp = Local::now()
        .fixed_offset()
        .format("%Y%m%d-%H%M%S")
        .to_string();
    let name = source
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "memory".to_string());
    let mut candidate = source.with_file_name(format!("{name}.migrated-{stamp}"));
    let mut suffix = 1;
    while candidate.exists() {
        suffix += 1;
        candidate = source.with_file_name(format!("{name}.migrated-{stamp}-{suffix:03}"));
    }
    candidate
}

/// 折叠 `.` 与 `..` 得到绝对路径（不要求路径已存在）。
fn normalize_path(path: &Path) -> Result<PathBuf, SessionStoreError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| SessionStoreError::new(format!("取当前目录失败：{error}")))?
            .join(path)
    };
    let mut result = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    Ok(result)
}

/// 文档档案的进程级缓存。
///
/// `MemoryStore` 每次工具调用都重新构造，所以缓存必须挂在进程上；用索引文件的
/// 修改时间与长度当签名，索引一变（写入、删除、加深回忆都会重写它）就整份重算。
/// 记忆检索是无鉴权的本机读写，缓存不引入跨进程一致性问题：别处改了索引，
/// 签名随之变化，下一次检索自然重读。
struct CachedProfiles {
    signature: Option<(PathBuf, u128, u64)>,
    profiles: Vec<DocumentProfile>,
}

fn profile_cache() -> &'static Mutex<HashMap<PathBuf, CachedProfiles>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedProfiles>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 索引文件的签名：修改时间（相对 UNIX_EPOCH）与字节长度。
fn index_signature(path: &Path) -> Option<(u128, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((modified, metadata.len()))
}

/// 取这批候选的档案：索引没变就直接复用，变了才重新分词。
fn cached_scorer(index_path: &Path, entries: &[MemoryIndexEntry]) -> MemoryScorer {
    let signature = index_signature(index_path);
    let mut guard = profile_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let key = index_path.to_path_buf();
    if let Some(signature) = signature {
        if let Some(cached) = guard.get(&key) {
            if cached.signature.as_ref() == Some(&(key.clone(), signature.0, signature.1))
                && cached.profiles.len() == entries.len()
            {
                return MemoryScorer::from_profiles(cached.profiles.clone());
            }
        }
    }
    let scorer = MemoryScorer::new(entries);
    let profiles: Vec<DocumentProfile> = (0..entries.len())
        .filter_map(|index| scorer.profile_at(index).cloned())
        .collect();
    guard.insert(
        key.clone(),
        CachedProfiles {
            signature: signature.map(|(modified, len)| (key, modified, len)),
            profiles,
        },
    );
    scorer
}
