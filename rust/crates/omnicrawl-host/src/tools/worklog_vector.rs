//! 工作日志向量索引：按工作日志根目录独立持久化分块向量，语义召回直接替代本地关键词排序。
//!
//! 与记忆向量共用宿主同一套嵌入渠道、缓存、失败冷却与分块规则（[`StoreMemoryEmbedder`]、
//! `chunk_markdown`）：索引落在 `<worklog_root>/.worklog_vectors/index.json`，隐藏目录不会被
//! 工作日志扫描当作笔记。源文件（Markdown）是唯一真相源：按文件修改戳/内容哈希增量重建，
//! 写入、覆盖、追加、删除与清空都会让受影响条目失效，已有日志首次检索/预热时自动入索引。

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use omnicrawl_session::{MemoryEmbedder, atomic_write_text, chunk_markdown, process_lock_for_root};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::embedding_client::EmbeddingOptions;
use crate::memory_embedding::StoreMemoryEmbedder;

use super::worklog::{
    NoteMeta, SearchHit, WorklogBase, make_snippet, matches_filters, meta_from_dict,
    parse_frontmatter,
};

/// 工作日志向量索引目录名（相对工作日志根目录，隐藏目录不参与笔记扫描）。
pub const WORKLOG_VECTOR_DIR: &str = ".worklog_vectors";
/// 工作日志向量索引文件名。
pub const WORKLOG_VECTOR_INDEX_FILE: &str = "index.json";
/// 磁盘格式版本：切块规则或字段结构变化时递增，触发旧向量库重建。
const WORKLOG_VECTOR_SCHEMA_VERSION: u32 = 1;
const LOCK_TIMEOUT_SECONDS: f64 = 30.0;
const LOCK_POLL_SECONDS: f64 = 0.05;

/// 工作日志向量索引文件路径：`<worklog_root>/.worklog_vectors/index.json`。
pub fn worklog_vector_index_path(root: &Path) -> PathBuf {
    root.join(WORKLOG_VECTOR_DIR)
        .join(WORKLOG_VECTOR_INDEX_FILE)
}

#[derive(Debug, Clone, PartialEq)]
struct VectorChunk {
    ordinal: usize,
    text: String,
    vector: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq)]
struct VectorEntry {
    rel_path: String,
    title: String,
    project: String,
    note_type: String,
    status: String,
    tags: Vec<String>,
    stamp: Stamp,
    content_hash: String,
    chunks: Vec<VectorChunk>,
}

impl VectorEntry {
    fn note_meta(&self) -> NoteMeta {
        NoteMeta {
            rel_path: self.rel_path.clone(),
            title: self.title.clone(),
            created: String::new(),
            updated: String::new(),
            project: self.project.clone(),
            note_type: self.note_type.clone(),
            status: self.status.clone(),
            tags: self.tags.clone(),
        }
    }

    fn apply_meta(&mut self, meta: &NoteMeta) {
        self.title.clone_from(&meta.title);
        self.project.clone_from(&meta.project);
        self.note_type.clone_from(&meta.note_type);
        self.status.clone_from(&meta.status);
        self.tags.clone_from(&meta.tags);
    }
}

#[derive(Debug, Clone, PartialEq)]
struct VectorIndexFile {
    version: u32,
    fingerprint: String,
    entries: Vec<VectorEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp(SystemTime, u64);

fn file_stamp(path: &Path) -> Option<Stamp> {
    let metadata = path.metadata().ok()?;
    Some(Stamp(metadata.modified().ok()?, metadata.len()))
}

struct SourceFile {
    path: PathBuf,
    rel_path: String,
    stamp: Stamp,
}

fn scan_source(base: &WorklogBase) -> Vec<SourceFile> {
    let mut files = base.scan_note_files();
    files.sort_by(|left, right| {
        left.1
            .to_lowercase()
            .cmp(&right.1.to_lowercase())
            .then_with(|| left.1.cmp(&right.1))
    });
    files
        .into_iter()
        .filter_map(|(path, rel_path)| {
            file_stamp(&path).map(|stamp| SourceFile {
                path,
                rel_path,
                stamp,
            })
        })
        .collect()
}

fn source_signature(files: &[SourceFile]) -> Vec<(String, Stamp)> {
    files
        .iter()
        .map(|file| (file.rel_path.clone(), file.stamp))
        .collect()
}

fn current_signature(base: &WorklogBase) -> Vec<(String, Stamp)> {
    source_signature(&scan_source(base))
}

struct Snapshot {
    path: PathBuf,
    index: Option<Stamp>,
    fingerprint: String,
    source: Vec<(String, Stamp)>,
    records: Vec<VectorEntry>,
}

static SNAPSHOTS: Mutex<VecDeque<Arc<Snapshot>>> = Mutex::new(VecDeque::new());

fn evict_snapshot(path: &Path) {
    if let Ok(mut cache) = SNAPSHOTS.lock() {
        cache.retain(|snapshot| snapshot.path != path);
    }
}

fn make_embedder(options: &EmbeddingOptions) -> Option<StoreMemoryEmbedder> {
    if !options.active() || options.cooling_down() {
        return None;
    }
    let channel = options.channel.clone()?;
    Some(StoreMemoryEmbedder::new(Arc::new(options.clone()), channel))
}

/// 后台预热：把已有工作日志笔记同步进向量索引；未启用或冷却期直接跳过。
pub fn prepare_worklog_vectors(base: &WorklogBase, embedding: &EmbeddingOptions) {
    if make_embedder(embedding).is_none() {
        return;
    }
    let root = base.root().to_path_buf();
    let options = embedding.clone();
    let _ = std::thread::Builder::new()
        .name("worklog-index".into())
        .spawn(move || {
            let Some(embedder) = make_embedder(&options) else {
                return;
            };
            let base = WorklogBase::new(root);
            let _ = snapshot(&base, &embedder);
        });
}

/// 写入/追加重建后同步索引（增量复用未变分块，只补受影响条目）；失败忽略，检索会再兜底。
pub(crate) fn sync_vectors(base: &WorklogBase, embedding: &EmbeddingOptions) {
    let Some(embedder) = make_embedder(embedding) else {
        return;
    };
    let _ = snapshot(base, &embedder);
}

struct PendingEntry {
    rel_path: String,
    meta: NoteMeta,
    stamp: Stamp,
    content_hash: String,
    range: std::ops::Range<usize>,
}

fn chunk_source(body: &str, meta: &NoteMeta) -> String {
    if body.trim().is_empty() {
        meta.title.clone()
    } else {
        body.to_string()
    }
}

fn snapshot(base: &WorklogBase, embedder: &dyn MemoryEmbedder) -> Option<Arc<Snapshot>> {
    let root = base.root().to_path_buf();
    let path = worklog_vector_index_path(&root);
    let fingerprint = embedder.fingerprint();
    let initial = scan_source(base);
    let signature = source_signature(&initial);
    if initial.is_empty() {
        if path.is_file() {
            let lock = process_lock_for_root(&root.join(WORKLOG_VECTOR_DIR));
            if let Ok(_guard) = lock.acquire(LOCK_TIMEOUT_SECONDS, LOCK_POLL_SECONDS) {
                evict_snapshot(&path);
                if current_signature(base).is_empty() {
                    let _ = fs::remove_file(&path);
                }
            };
        }
        return Some(Arc::new(Snapshot {
            path,
            index: None,
            fingerprint,
            source: Vec::new(),
            records: Vec::new(),
        }));
    }

    if let Some(index_stamp) = file_stamp(&path) {
        if let Ok(cache) = SNAPSHOTS.lock() {
            if let Some(hit) = cache.iter().find(|snapshot| {
                snapshot.path == path
                    && snapshot.index == Some(index_stamp)
                    && snapshot.fingerprint == fingerprint
                    && snapshot.source == signature
            }) {
                return Some(Arc::clone(hit));
            }
        }
    }

    let lock = process_lock_for_root(&root.join(WORKLOG_VECTOR_DIR));
    let _guard = lock.acquire(LOCK_TIMEOUT_SECONDS, LOCK_POLL_SECONDS).ok()?;
    let source_files = scan_source(base);
    let signature = source_signature(&source_files);
    if source_files.is_empty() {
        evict_snapshot(&path);
        let _ = fs::remove_file(&path);
        return Some(Arc::new(Snapshot {
            path,
            index: None,
            fingerprint,
            source: Vec::new(),
            records: Vec::new(),
        }));
    }

    let stored = load_vector_index(&path).filter(|index| {
        index.version == WORKLOG_VECTOR_SCHEMA_VERSION && index.fingerprint == fingerprint
    });
    let mut changed = stored.is_none();
    let mut existing: HashMap<String, VectorEntry> = stored
        .into_iter()
        .flat_map(|index| index.entries)
        .map(|entry| (entry.rel_path.clone(), entry))
        .collect();
    let mut records: Vec<VectorEntry> = Vec::with_capacity(source_files.len());
    let mut pending: Vec<PendingEntry> = Vec::new();
    let mut texts: Vec<String> = Vec::new();

    for file in source_files {
        let previous = existing
            .remove(&file.rel_path)
            .filter(|entry| chunks_are_valid(&entry.chunks) && !entry.content_hash.is_empty());
        let previous = match previous {
            Some(entry) if entry.stamp == file.stamp => {
                records.push(entry);
                continue;
            }
            other => other,
        };
        let Ok(content) = fs::read_to_string(&file.path) else {
            changed = true;
            continue;
        };
        let (meta_map, body, _extra) = parse_frontmatter(&content);
        let meta = meta_from_dict(&file.rel_path, &meta_map);
        let source_text = chunk_source(&body, &meta);
        let hash = content_hash(&source_text);
        if let Some(mut entry) = previous.filter(|entry| entry.content_hash == hash) {
            entry.apply_meta(&meta);
            entry.stamp = file.stamp;
            records.push(entry);
            changed = true;
            continue;
        }
        changed = true;
        let chunks = chunk_markdown(&source_text);
        if chunks.is_empty() {
            continue;
        }
        let start = texts.len();
        texts.extend(chunks);
        pending.push(PendingEntry {
            rel_path: meta.rel_path.clone(),
            meta,
            stamp: file.stamp,
            content_hash: hash,
            range: start..texts.len(),
        });
    }
    changed |= !existing.is_empty();

    let mut complete = true;
    if !texts.is_empty() {
        let batch = embedder
            .embed(&texts)
            .ok()
            .filter(|vectors| vectors.len() == texts.len() && vectors_are_consistent(vectors));
        for item in pending {
            let vectors = match &batch {
                Some(all) => Some(all[item.range.clone()].to_vec()),
                None => embedder
                    .embed(&texts[item.range.clone()])
                    .ok()
                    .filter(|vectors| {
                        vectors.len() == item.range.len() && vectors_are_consistent(vectors)
                    }),
            };
            let Some(vectors) = vectors else {
                complete = false;
                continue;
            };
            let chunks = texts[item.range]
                .iter()
                .cloned()
                .zip(vectors)
                .enumerate()
                .map(|(ordinal, (text, vector))| VectorChunk {
                    ordinal,
                    text,
                    vector,
                })
                .collect();
            records.push(VectorEntry {
                rel_path: item.rel_path,
                title: item.meta.title.clone(),
                project: item.meta.project.clone(),
                note_type: item.meta.note_type.clone(),
                status: item.meta.status.clone(),
                tags: item.meta.tags.clone(),
                stamp: item.stamp,
                content_hash: item.content_hash,
                chunks,
            });
        }
    }

    if current_signature(base) != signature {
        return None;
    }
    records.sort_by(|left, right| {
        left.rel_path
            .to_lowercase()
            .cmp(&right.rel_path.to_lowercase())
            .then_with(|| left.rel_path.cmp(&right.rel_path))
    });
    if changed {
        let file = VectorIndexFile {
            version: WORKLOG_VECTOR_SCHEMA_VERSION,
            fingerprint: fingerprint.clone(),
            entries: records.clone(),
        };
        save_vector_index(&path, &file).ok()?;
    }
    if !complete {
        return None;
    }
    let index = file_stamp(&path)?;
    let snapshot = Arc::new(Snapshot {
        path: path.clone(),
        index: Some(index),
        fingerprint,
        source: signature,
        records,
    });
    if let Ok(mut cache) = SNAPSHOTS.lock() {
        cache.retain(|old| old.path != path);
        cache.push_front(Arc::clone(&snapshot));
        cache.truncate(8);
    }
    Some(snapshot)
}

/// 语义召回：与本地关键词检索使用同一套结构化过滤，直接按向量相似度降序返回。
/// 返回 `Some` 即视为向量召回可用（含“过滤后没有候选”的空结果），调用方不再扫全文；
/// 仅返回 `None`（未启用、冷却、建索引或查询向量失败）时才回落到本地关键词检索。
pub(crate) fn semantic_search(
    base: &WorklogBase,
    embedding: &EmbeddingOptions,
    query: &str,
    terms: &[String],
    project: Option<&str>,
    tags: Option<&[String]>,
    note_type: Option<&str>,
    status: Option<&str>,
    max_results: usize,
) -> Option<Vec<SearchHit>> {
    let embedder = make_embedder(embedding)?;
    let snapshot = snapshot(base, &embedder)?;
    let project = project.filter(|value| !value.trim().is_empty());
    let note_type = note_type.filter(|value| !value.trim().is_empty());
    let status = status.filter(|value| !value.trim().is_empty());
    let eligible: Vec<&VectorEntry> = snapshot
        .records
        .iter()
        .filter(|entry| matches_filters(&entry.note_meta(), project, note_type, status, tags))
        .collect();
    if eligible.is_empty() {
        return Some(Vec::new());
    }
    let vectors = embedder.embed(&[query.trim().to_string()]).ok()?;
    let [query_vector] = vectors.as_slice() else {
        return None;
    };
    if !vector_is_valid(query_vector) {
        return None;
    }
    let mut scored: Vec<(f64, &VectorEntry, &str)> = Vec::new();
    for entry in eligible {
        let mut best = f64::NEG_INFINITY;
        let mut best_text: Option<&str> = None;
        for chunk in &entry.chunks {
            if query_vector.len() != chunk.vector.len() {
                return None;
            }
            let similarity = cosine_similarity(query_vector, &chunk.vector);
            if similarity > best {
                best = similarity;
                best_text = Some(chunk.text.as_str());
            }
        }
        scored.push((best, entry, best_text.unwrap_or_default()));
    }
    if scored.is_empty() {
        return Some(Vec::new());
    }
    scored.sort_by(|left, right| {
        right
            .0
            .total_cmp(&left.0)
            .then_with(|| {
                left.1
                    .rel_path
                    .to_lowercase()
                    .cmp(&right.1.rel_path.to_lowercase())
            })
            .then_with(|| left.1.rel_path.cmp(&right.1.rel_path))
    });
    if current_signature(base) != snapshot.source {
        return None;
    }
    Some(
        scored
            .into_iter()
            .take(max_results.max(1))
            .map(|(_, entry, best_text)| SearchHit {
                rel_path: entry.rel_path.clone(),
                title: entry.title.clone(),
                project: entry.project.clone(),
                note_type: entry.note_type.clone(),
                status: entry.status.clone(),
                tags: entry.tags.clone(),
                snippet: make_snippet(best_text, terms),
                // 仅语义召回、没有命中全部关键词时的关键词分为 0。
                score: 0,
            })
            .collect(),
    )
}

/// 写入/覆盖/追加/删除后移除受影响条目的旧向量；失败不阻塞业务写入，下次检索会按文件戳重建。
pub(crate) fn invalidate_entry(root: &Path, rel_path: &str) {
    let path = worklog_vector_index_path(root);
    if rel_path.is_empty() || !path.is_file() {
        return;
    }
    evict_snapshot(&path);
    let lock = process_lock_for_root(&root.join(WORKLOG_VECTOR_DIR));
    let Ok(_guard) = lock.acquire(LOCK_TIMEOUT_SECONDS, LOCK_POLL_SECONDS) else {
        return;
    };
    let Some(mut file) = load_vector_index(&path) else {
        let _ = fs::remove_file(&path);
        return;
    };
    let before = file.entries.len();
    file.entries.retain(|entry| entry.rel_path != rel_path);
    if before != file.entries.len() {
        if file.entries.is_empty() || save_vector_index(&path, &file).is_err() {
            let _ = fs::remove_file(&path);
        }
    }
}

/// 清空全部笔记时删除整个向量索引文件并清掉进程内快照。
pub(crate) fn clear_index(root: &Path) {
    let path = worklog_vector_index_path(root);
    evict_snapshot(&path);
    if !path.is_file() {
        return;
    }
    let lock = process_lock_for_root(&root.join(WORKLOG_VECTOR_DIR));
    let Ok(_guard) = lock.acquire(LOCK_TIMEOUT_SECONDS, LOCK_POLL_SECONDS) else {
        return;
    };
    let _ = fs::remove_file(&path);
}

fn content_hash(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

fn load_vector_index(path: &Path) -> Option<VectorIndexFile> {
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    index_from_json(&value)
}

fn save_vector_index(path: &Path, file: &VectorIndexFile) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string(&index_to_json(file)).map_err(std::io::Error::other)?;
    atomic_write_text(path, &text, false)
}

fn stamp_to_json(stamp: Stamp) -> Value {
    let (secs, nanos) = stamp
        .0
        .duration_since(UNIX_EPOCH)
        .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
        .unwrap_or((0, 0));
    json!([secs, nanos, stamp.1])
}

fn stamp_from_json(value: &Value) -> Option<Stamp> {
    let parts = value.as_array()?;
    if parts.len() != 3 {
        return None;
    }
    let secs = parts[0].as_u64()?;
    let nanos = parts[1].as_u64()?;
    let len = parts[2].as_u64()?;
    if nanos > 999_999_999 {
        return None;
    }
    let time = UNIX_EPOCH.checked_add(Duration::new(secs, nanos as u32))?;
    Some(Stamp(time, len))
}

fn chunk_to_json(chunk: &VectorChunk) -> Value {
    json!({
        "ordinal": chunk.ordinal,
        "text": chunk.text,
        "vector": chunk
            .vector
            .iter()
            .map(|value| Value::from(f64::from(*value)))
            .collect::<Vec<_>>(),
    })
}

fn chunk_from_json(value: &Value) -> Option<VectorChunk> {
    let ordinal = value.get("ordinal")?.as_u64()? as usize;
    let text = value.get("text")?.as_str()?.to_string();
    let vector = value
        .get("vector")?
        .as_array()?
        .iter()
        .map(|value| value.as_f64().map(|number| number as f32))
        .collect::<Option<Vec<f32>>>()?;
    Some(VectorChunk {
        ordinal,
        text,
        vector,
    })
}

fn entry_to_json(entry: &VectorEntry) -> Value {
    json!({
        "rel_path": entry.rel_path,
        "title": entry.title,
        "project": entry.project,
        "note_type": entry.note_type,
        "status": entry.status,
        "tags": entry.tags,
        "stamp": stamp_to_json(entry.stamp),
        "content_hash": entry.content_hash,
        "chunks": entry
            .chunks
            .iter()
            .map(chunk_to_json)
            .collect::<Vec<_>>(),
    })
}

fn entry_from_json(value: &Value) -> Option<VectorEntry> {
    let tags = value
        .get("tags")?
        .as_array()?
        .iter()
        .map(|tag| tag.as_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()?;
    let chunks = value
        .get("chunks")?
        .as_array()?
        .iter()
        .map(chunk_from_json)
        .collect::<Option<Vec<VectorChunk>>>()?;
    Some(VectorEntry {
        rel_path: value.get("rel_path")?.as_str()?.to_string(),
        title: value.get("title")?.as_str()?.to_string(),
        project: value.get("project")?.as_str()?.to_string(),
        note_type: value.get("note_type")?.as_str()?.to_string(),
        status: value.get("status")?.as_str()?.to_string(),
        tags,
        stamp: stamp_from_json(value.get("stamp")?)?,
        content_hash: value.get("content_hash")?.as_str()?.to_string(),
        chunks,
    })
}

fn index_to_json(file: &VectorIndexFile) -> Value {
    json!({
        "version": file.version,
        "fingerprint": file.fingerprint,
        "entries": file
            .entries
            .iter()
            .map(entry_to_json)
            .collect::<Vec<_>>(),
    })
}

fn index_from_json(value: &Value) -> Option<VectorIndexFile> {
    let version = value.get("version")?.as_u64()? as u32;
    let fingerprint = value.get("fingerprint")?.as_str()?.to_string();
    let entries = value
        .get("entries")?
        .as_array()?
        .iter()
        .map(entry_from_json)
        .collect::<Option<Vec<VectorEntry>>>()?;
    Some(VectorIndexFile {
        version,
        fingerprint,
        entries,
    })
}

fn vector_is_valid(vector: &[f32]) -> bool {
    vector.iter().any(|value| *value != 0.0) && vector.iter().all(|value| value.is_finite())
}

fn vectors_are_consistent(vectors: &[Vec<f32>]) -> bool {
    let Some(first) = vectors.first() else {
        return false;
    };
    if !vector_is_valid(first) {
        return false;
    }
    let dimension = first.len();
    vectors
        .iter()
        .all(|vector| vector.len() == dimension && vector_is_valid(vector))
}

fn chunks_are_valid(chunks: &[VectorChunk]) -> bool {
    let Some(first) = chunks.first() else {
        return false;
    };
    let dimension = first.vector.len();
    if dimension == 0 {
        return false;
    }
    chunks.iter().all(|chunk| {
        chunk.vector.len() == dimension
            && vector_is_valid(&chunk.vector)
            && !chunk.text.trim().is_empty()
    })
}

fn cosine_similarity(left: &[f32], right: &[f32]) -> f64 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0_f64;
    let mut left_norm = 0.0_f64;
    let mut right_norm = 0.0_f64;
    for (a, b) in left.iter().zip(right.iter()) {
        let a = f64::from(*a);
        let b = f64::from(*b);
        dot += a * b;
        left_norm += a * a;
        right_norm += b * b;
    }
    if left_norm <= 0.0 || right_norm <= 0.0 {
        return 0.0;
    }
    dot / (left_norm.sqrt() * right_norm.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnicrawl_session::MemoryEmbedder;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::embedding_client::{
        EmbeddingCache, EmbeddingChannel, EmbeddingClient, RerankChannel, RerankClient,
    };
    use crate::tools::worklog::{
        WorklogBase, WriteRequest, worklog_dispatch, worklog_search, worklog_write,
    };

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "omnicrawl-worklog-vector-{}-{name}", std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("创建临时工作日志");
        root
    }

    fn arguments(value: Value) -> serde_json::Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn clear_snapshots() {
        if let Ok(mut cache) = SNAPSHOTS.lock() {
            cache.clear();
        }
    }

    fn stub_vector(text: &str) -> Vec<f32> {
        let lower = text.to_lowercase();
        let mut vector = vec![0.0_f32; 8];
        if lower.contains("postgres")
            || lower.contains("relational")
            || lower.contains("schema")
            || lower.contains("database")
        {
            vector[0] = 1.0;
        }
        if lower.contains("css") || lower.contains("flexbox") || lower.contains("数据仓库") {
            vector[1] = 1.0;
        }
        if lower.contains("rust") || lower.contains("检索") {
            vector[2] = 1.0;
        }
        if lower.contains("记忆") || lower.contains("memory") {
            vector[3] = 1.0;
        }
        if lower.contains("旧方案") || lower.contains("legacy") || lower.contains("deprecated") {
            vector[4] = 1.0;
        }
        if lower.contains("新方案") || lower.contains("modern") || lower.contains("current") {
            vector[5] = 1.0;
        }
        if lower.contains("zzz") || lower.contains("无关于此") {
            vector[6] = 1.0;
        }
        if lower.contains("worklog") || lower.contains("工作日志") {
            vector[7] = 1.0;
        }
        if vector.iter().all(|value| *value == 0.0) {
            vector[0] = 0.25;
            vector[1] = 0.25;
        }
        vector
    }

    struct StubEmbeddingClient {
        calls: Mutex<Vec<Vec<String>>>,
        fail: AtomicBool,
        fail_contains: Mutex<Option<String>>,
    }

    impl StubEmbeddingClient {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                fail: AtomicBool::new(false),
                fail_contains: Mutex::new(None),
            }
        }

        fn clear_calls(&self) {
            self.calls.lock().expect("调用记录未毒化").clear();
        }

        fn embedded_texts(&self) -> Vec<String> {
            self.calls
                .lock()
                .expect("调用记录未毒化")
                .iter()
                .flatten()
                .cloned()
                .collect()
        }

        fn call_count(&self) -> usize {
            self.calls.lock().expect("调用记录未毒化").len()
        }
    }

    impl EmbeddingClient for StubEmbeddingClient {
        fn embed(
            &self,
            _channel: &EmbeddingChannel,
            inputs: &[String],
        ) -> Result<Vec<Vec<f32>>, String> {
            self.calls
                .lock()
                .expect("调用记录未毒化")
                .push(inputs.to_vec());
            if self.fail.load(Ordering::SeqCst) {
                return Err("桩：向量服务不可用".to_string());
            }
            if let Some(needle) = self.fail_contains.lock().expect("失败条件未毒化").clone()
            {
                if inputs.iter().any(|text| text.contains(&needle)) {
                    return Err("桩：部分输入不可用".to_string());
                }
            }
            Ok(inputs.iter().map(|text| stub_vector(text)).collect())
        }
    }

    fn embedding_options(
        name: &str,
        batch_size: usize,
    ) -> (
        WorklogBase,
        PathBuf,
        Arc<StubEmbeddingClient>,
        EmbeddingOptions,
    ) {
        let root = temp_root(name);
        let base = WorklogBase::new(&root);
        let client = Arc::new(StubEmbeddingClient::new());
        let options = EmbeddingOptions {
            enabled: true,
            channel: Some(EmbeddingChannel {
                model: "stub-embedding".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "stub-key".to_string(),
                dimensions: 8,
                batch_size,
                timeout_seconds: 5,
            }),
            cache: Arc::new(EmbeddingCache::default()),
            client: client.clone(),
            ..EmbeddingOptions::default()
        };
        (base, root, client, options)
    }

    fn write_note(
        base: &WorklogBase,
        path: &str,
        title: &str,
        project: &str,
        tags: &[&str],
        note_type: &str,
        status: &str,
        body: &str,
    ) {
        let tags: Vec<String> = tags.iter().map(|tag| tag.to_string()).collect();
        base.write(
            path,
            body,
            &WriteRequest {
                title: Some(title),
                project: Some(project),
                tags: Some(&tags),
                note_type: Some(note_type),
                status: Some(status),
                mode: "create",
            },
        )
        .expect("写入工作日志");
    }

    fn search_paths(base: &WorklogBase, options: &EmbeddingOptions, args: Value) -> Vec<String> {
        let output = worklog_search(base, options, &arguments(args)).expect("搜索应当成功");
        let parsed: Value = serde_json::from_str(&output).expect("结果 JSON");
        parsed
            .as_array()
            .expect("结果是数组")
            .iter()
            .map(|item| item["path"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn search_entries(base: &WorklogBase, options: &EmbeddingOptions, args: Value) -> Vec<Value> {
        let output = worklog_search(base, options, &arguments(args)).expect("搜索应当成功");
        serde_json::from_str::<Value>(&output)
            .expect("结果 JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn index_json(root: &Path) -> Value {
        let text = fs::read_to_string(worklog_vector_index_path(root)).expect("向量索引应存在");
        serde_json::from_str(&text).expect("向量索引 JSON")
    }

    fn index_paths(root: &Path) -> Vec<String> {
        index_json(root)["entries"]
            .as_array()
            .expect("entries 数组")
            .iter()
            .map(|entry| entry["rel_path"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn index_chunks_text(root: &Path, rel_path: &str) -> String {
        index_json(root)["entries"]
            .as_array()
            .expect("entries 数组")
            .iter()
            .find(|entry| entry["rel_path"].as_str() == Some(rel_path))
            .map(|entry| {
                entry["chunks"]
                    .as_array()
                    .expect("chunks 数组")
                    .iter()
                    .filter_map(|chunk| chunk["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }

    #[test]
    fn existing_notes_are_indexed_and_semantic_recall_finds_body_hit() {
        let root = temp_root("semantic-recall");
        clear_snapshots();
        // 模拟启用前就已存在的工作日志：直接放 Markdown 文件，不走写入钩子。
        fs::write(
            root.join("database.md"),
            "---\ntitle: 数据库规范\nproject: infra\ntags: [db]\ntype: reference\nstatus: done\n---\nPostgreSQL schema migration uses foreign keys.\n",
        )
        .expect("写已有笔记");
        fs::write(
            root.join("ui.md"),
            "---\ntitle: 界面检查\nproject: web\ntags: [ui]\ntype: note\nstatus: draft\n---\n数据仓库验收：CSS flexbox 布局检查。\n",
        )
        .expect("写干扰笔记");
        let base = WorklogBase::new(&root);
        let client = Arc::new(StubEmbeddingClient::new());
        let options = EmbeddingOptions {
            enabled: true,
            channel: Some(EmbeddingChannel {
                model: "stub-embedding".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "stub-key".to_string(),
                dimensions: 8,
                batch_size: 8,
                timeout_seconds: 5,
            }),
            cache: Arc::new(EmbeddingCache::default()),
            client: client.clone(),
            ..EmbeddingOptions::default()
        };
        assert!(!worklog_vector_index_path(&root).exists());

        // 关键词完全不命中（query 里 relational 不在任何笔记里），语义召回仍应找到目标。
        let entries = search_entries(
            &base,
            &options,
            json!({"query": "relational", "max_results": 3}),
        );
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0]["path"], "database.md");
        assert_eq!(entries[0]["score"], 0);
        assert!(
            entries[0]["snippet"]
                .as_str()
                .unwrap_or_default()
                .contains("PostgreSQL")
        );
        assert_eq!(entries[1]["path"], "ui.md");
        assert_eq!(entries[1]["score"], 0);
        let mut paths = index_paths(&root);
        paths.sort();
        assert_eq!(paths, vec!["database.md".to_string(), "ui.md".to_string()]);
        // 隐藏向量目录不会被当成笔记或列进工作日志。
        assert_eq!(base.list_notes().len(), 2);

        // 第二次检索：已持久化的分块向量与缓存复用，只为新查询嵌入一次。
        client.clear_calls();
        let again = search_paths(
            &base,
            &options,
            json!({"query": "database", "max_results": 1}),
        );
        assert_eq!(again, vec!["database.md".to_string()]);
        assert_eq!(client.embedded_texts(), vec!["database".to_string()]);
    }

    #[test]
    fn vector_results_replace_keyword_scan_and_keep_all_similarities() {
        let (base, _root, _client, options) = embedding_options("vector-order", 8);
        // 本地关键词只命中 local.md（标题含全部查询词），向量只偏向 vector.md。
        write_note(
            &base,
            "local.md",
            "Rust relational 标题命中",
            "p",
            &[],
            "note",
            "draft",
            "无关于此",
        );
        write_note(
            &base,
            "vector.md",
            "向量目标",
            "p",
            &[],
            "note",
            "draft",
            "PostgreSQL relational schema 迁移说明",
        );
        // 确认本地关键词路径确实会把 local.md 排第一。
        let local = search_entries(
            &base,
            &EmbeddingOptions::default(),
            json!({"query": "Rust relational", "max_results": 10}),
        );
        assert_eq!(local.len(), 1, "{local:?}");
        assert_eq!(local[0]["path"], "local.md");
        assert_eq!(local[0]["score"], 3);

        // 向量可用时直接采用向量召回：与查询相似度为 0 的 local.md 也保留，不做任意门槛过滤，
        // 顺序按相似度降序而非本地关键词序。
        let entries = search_entries(
            &base,
            &options,
            json!({"query": "Rust relational", "max_results": 10}),
        );
        let paths: Vec<&str> = entries
            .iter()
            .map(|entry| entry["path"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(paths, vec!["vector.md", "local.md"], "{paths:?}");
        assert!(
            entries
                .iter()
                .all(|entry| entry["score"].as_i64() == Some(0))
        );
        let unique: HashSet<&str> = paths.iter().copied().collect();
        assert_eq!(unique.len(), paths.len(), "结果里不能有重复笔记：{paths:?}");
    }

    #[test]
    fn write_update_delete_and_clear_keep_index_and_index_md_consistent() {
        let (base, root, client, options) = embedding_options("lifecycle", 8);
        let index_md = root.join("INDEX.md");

        // 写入即同步向量索引与 INDEX.md。
        let written = worklog_dispatch(
            &base,
            &options,
            &arguments(json!({
                "action": "write",
                "path": "notes/legacy.md",
                "content": "旧方案已经废弃。",
                "title": "旧方案记录",
                "project": "alpha",
                "tags": ["legacy"],
                "type": "note",
                "status": "draft"
            })),
        )
        .expect("写入成功");
        assert!(written.contains("notes/legacy.md"), "{written}");
        assert_eq!(index_paths(&root), vec!["notes/legacy.md".to_string()]);
        assert!(index_chunks_text(&root, "notes/legacy.md").contains("旧方案"));
        assert!(
            fs::read_to_string(&index_md)
                .unwrap()
                .contains("旧方案记录")
        );

        // 覆盖更新：旧正文分块被新正文替换，元数据过滤也同步更新。
        worklog_dispatch(
            &base,
            &options,
            &arguments(json!({
                "action": "write",
                "path": "notes/legacy.md",
                "content": "新方案已经上线。",
                "title": "新方案记录",
                "project": "beta",
                "tags": ["modern"],
                "type": "decision",
                "status": "done",
                "mode": "overwrite"
            })),
        )
        .expect("覆盖成功");
        let chunks = index_chunks_text(&root, "notes/legacy.md");
        assert!(chunks.contains("新方案"), "{chunks}");
        assert!(!chunks.contains("旧方案"), "旧分块不应残留：{chunks}");
        let old_filtered = search_paths(
            &base,
            &options,
            json!({"query": "新方案", "project": "alpha"}),
        );
        assert!(
            old_filtered.is_empty(),
            "旧 project 过滤不应再命中：{old_filtered:?}"
        );
        let new_filtered = search_paths(
            &base,
            &options,
            json!({"query": "新方案", "project": "beta", "tags": ["modern"], "type": "decision", "status": "done"}),
        );
        assert_eq!(new_filtered, vec!["notes/legacy.md".to_string()]);
        assert!(
            fs::read_to_string(&index_md)
                .unwrap()
                .contains("新方案记录")
        );

        // 追加：新增正文进入分块。
        worklog_dispatch(
            &base,
            &options,
            &arguments(json!({
                "action": "append",
                "path": "notes/legacy.md",
                "content": "附带 PostgreSQL 迁移清单。"
            })),
        )
        .expect("追加成功");
        assert!(index_chunks_text(&root, "notes/legacy.md").contains("PostgreSQL"));

        // 删除：文件、INDEX.md、向量索引同时消失。
        worklog_dispatch(
            &base,
            &options,
            &arguments(json!({"action": "delete", "path": "notes/legacy.md"})),
        )
        .expect("删除成功");
        assert!(!root.join("notes/legacy.md").exists());
        assert!(
            !fs::read_to_string(&index_md)
                .unwrap()
                .contains("新方案记录")
        );
        assert!(
            !worklog_vector_index_path(&root).exists(),
            "空索引文件应清理"
        );

        // 重新写入后再清空全部笔记：向量索引整个删掉。
        worklog_dispatch(
            &base,
            &options,
            &arguments(json!({
                "action": "write",
                "path": "notes/again.md",
                "content": "PostgreSQL database 再次写入。",
                "title": "再次写入"
            })),
        )
        .expect("再次写入");
        assert!(worklog_vector_index_path(&root).is_file());
        let removed = base.clear_notes().expect("清空成功");
        assert_eq!(removed, vec!["notes/again.md".to_string()]);
        assert!(!worklog_vector_index_path(&root).exists());
        assert!(search_paths(&base, &options, json!({"query": "PostgreSQL"})).is_empty());
        // 清空后没有候选，不应再外发查询向量。
        client.clear_calls();
        assert!(search_paths(&base, &options, json!({"query": "relational"})).is_empty());
        assert_eq!(client.call_count(), 0);
    }

    #[test]
    fn direct_base_writes_invalidate_stale_entries_and_external_changes_reconcile() {
        let (base, root, _client, options) = embedding_options("reconcile", 8);
        write_note(
            &base,
            "notes/one.md",
            "一",
            "p",
            &[],
            "note",
            "draft",
            "旧方案 legacy 内容。",
        );
        assert_eq!(
            search_paths(&base, &options, json!({"query": "旧方案"})),
            vec!["notes/one.md".to_string()]
        );
        // 直接走 WorklogBase::write（不带嵌入参数）：旧条目被失效，下次检索按新文件重建。
        base.write(
            "notes/one.md",
            "新方案 modern 内容。",
            &WriteRequest {
                title: Some("一改"),
                project: Some("p"),
                mode: "overwrite",
                ..WriteRequest::default()
            },
        )
        .expect("直接覆盖");
        let entries = search_entries(&base, &options, json!({"query": "新方案"}));
        assert_eq!(entries[0]["path"], "notes/one.md");
        assert_eq!(entries[0]["title"], "一改");
        let chunks = index_chunks_text(&root, "notes/one.md");
        assert!(
            chunks.contains("新方案") && !chunks.contains("旧方案"),
            "{chunks}"
        );

        // 外部直接改文件（绕过写入 API）：按文件戳检测后重建。
        fs::write(
            root.join("notes/one.md"),
            "---\ntitle: 一改\nproject: p\ntags: []\ntype: note\nstatus: draft\n---\n数据库 schema database 外部更新。\n",
        )
        .expect("外部修改");
        let entries = search_entries(&base, &options, json!({"query": "relational"}));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["path"], "notes/one.md");

        // 外部删除：索引中的陈旧条目必须消失，无命中时返回空数组。
        fs::remove_file(root.join("notes/one.md")).expect("外部删除");
        assert!(search_paths(&base, &options, json!({"query": "relational"})).is_empty());
        assert!(!worklog_vector_index_path(&root).exists());
    }

    #[test]
    fn filters_apply_to_semantic_recall_and_no_eligible_skips_embedding() {
        let (base, _root, client, options) = embedding_options("filters", 8);
        write_note(
            &base,
            "alpha.md",
            "Alpha",
            "alpha",
            &["core"],
            "decision",
            "done",
            "PostgreSQL relational schema plan",
        );
        write_note(
            &base,
            "beta.md",
            "Beta",
            "beta",
            &["other"],
            "log",
            "draft",
            "PostgreSQL relational schema notes",
        );
        // 先建立索引（语义命中两者），再逐项验证过滤在语义侧同样生效。
        assert_eq!(
            search_paths(
                &base,
                &options,
                json!({"query": "relational", "max_results": 10})
            )
            .len(),
            2
        );
        for (args, expected) in [
            (
                json!({"query": "relational", "project": "alpha"}),
                vec!["alpha.md".to_string()],
            ),
            (
                json!({"query": "relational", "project": "beta"}),
                vec!["beta.md".to_string()],
            ),
            (
                json!({"query": "relational", "tags": ["core"]}),
                vec!["alpha.md".to_string()],
            ),
            (
                json!({"query": "relational", "tags": ["other"]}),
                vec!["beta.md".to_string()],
            ),
            (
                json!({"query": "relational", "type": "decision"}),
                vec!["alpha.md".to_string()],
            ),
            (
                json!({"query": "relational", "status": "draft"}),
                vec!["beta.md".to_string()],
            ),
        ] {
            assert_eq!(
                search_paths(&base, &options, args.clone()),
                expected,
                "{args}"
            );
        }
        // 过滤后无候选：不嵌入查询、不返回任何笔记。
        client.clear_calls();
        assert!(
            search_paths(
                &base,
                &options,
                json!({"query": "relational", "project": "missing"})
            )
            .is_empty()
        );
        assert_eq!(client.call_count(), 0, "无候选时不应为查询外发向量请求");
    }

    #[test]
    fn disabled_embedding_keeps_local_search_and_never_creates_index() {
        let root = temp_root("disabled");
        clear_snapshots();
        let base = WorklogBase::new(&root);
        write_note(
            &base,
            "notes/a.md",
            "Rust 迁移",
            "p",
            &[],
            "note",
            "draft",
            "Rust 内核重写进度。",
        );
        let client = Arc::new(StubEmbeddingClient::new());
        // 开关开但渠道缺凭据，同样按不可用处理。
        let mut options = EmbeddingOptions {
            enabled: true,
            channel: Some(EmbeddingChannel {
                model: "stub-embedding".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: String::new(),
                dimensions: 8,
                batch_size: 8,
                timeout_seconds: 5,
            }),
            client: client.clone(),
            ..EmbeddingOptions::default()
        };
        let local = worklog_search(
            &base,
            &EmbeddingOptions::default(),
            &arguments(json!({"query": "Rust"})),
        )
        .expect("本地搜索");
        let disabled = worklog_search(&base, &options, &arguments(json!({"query": "Rust"})))
            .expect("禁用向量时搜索");
        assert_eq!(disabled, local);
        assert!(search_paths(&base, &options, json!({"query": "relational"})).is_empty());
        worklog_dispatch(
            &base,
            &options,
            &arguments(json!({"action": "write", "path": "notes/b.md", "content": "新笔记", "title": "新笔记"})),
        )
        .expect("禁用时写入");
        worklog_dispatch(
            &base,
            &options,
            &arguments(json!({"action": "delete", "path": "notes/b.md"})),
        )
        .expect("禁用时删除");
        assert_eq!(client.call_count(), 0);
        assert!(
            !root.join(WORKLOG_VECTOR_DIR).exists(),
            "禁用时不应创建向量目录"
        );
        assert!(!worklog_vector_index_path(&root).exists());

        // 默认配置（未启用）同样不碰索引。
        options.enabled = false;
        assert_eq!(
            worklog_search(&base, &options, &arguments(json!({"query": "Rust"}))).unwrap(),
            local
        );
        assert!(!root.join(WORKLOG_VECTOR_DIR).exists());

        // 已有索引后关闭开关：检索退回纯本地，不改写既有索引。
        let (active_base, active_root, active_client, active) =
            embedding_options("disabled-existing", 8);
        write_note(
            &active_base,
            "notes/c.md",
            "C",
            "p",
            &[],
            "note",
            "draft",
            "PostgreSQL schema",
        );
        assert_eq!(
            search_paths(&active_base, &active, json!({"query": "relational"})),
            vec!["notes/c.md".to_string()]
        );
        let before = fs::read_to_string(worklog_vector_index_path(&active_root)).unwrap();
        active_client.clear_calls();
        let local_only = worklog_search(
            &active_base,
            &EmbeddingOptions::default(),
            &arguments(json!({"query": "relational"})),
        )
        .expect("关闭后搜索");
        assert_eq!(local_only.trim(), "[]");
        assert_eq!(active_client.call_count(), 0);
        assert_eq!(
            fs::read_to_string(worklog_vector_index_path(&active_root)).unwrap(),
            before,
            "禁用时不该改写已有索引"
        );
    }

    #[test]
    fn offline_failure_falls_back_to_local_and_enters_cooldown() {
        let root = temp_root("offline");
        clear_snapshots();
        let base = WorklogBase::new(&root);
        write_note(
            &base,
            "notes/a.md",
            "回退",
            "p",
            &[],
            "note",
            "draft",
            "rust 检索回退正文",
        );
        let client = Arc::new(StubEmbeddingClient::new());
        client.fail.store(true, Ordering::SeqCst);
        let options = EmbeddingOptions {
            enabled: true,
            channel: Some(EmbeddingChannel {
                model: "stub-embedding".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "stub-key".to_string(),
                dimensions: 8,
                batch_size: 8,
                timeout_seconds: 5,
            }),
            cache: Arc::new(EmbeddingCache::default()),
            client: client.clone(),
            ..EmbeddingOptions::default()
        };
        let local = worklog_search(
            &base,
            &EmbeddingOptions::default(),
            &arguments(json!({"query": "rust"})),
        )
        .expect("本地搜索");
        // 向量服务不可用：检索仍成功并按本地关键词排序返回，写入也不受影响。
        let fallback =
            worklog_search(&base, &options, &arguments(json!({"query": "rust"}))).expect("回退");
        assert_eq!(fallback, local);
        assert!(options.cooling_down(), "失败后应进入冷却");
        let calls_after_failure = client.call_count();
        assert!(calls_after_failure > 0, "首次应尝试外发");
        client.clear_calls();
        let second = worklog_search(&base, &options, &arguments(json!({"query": "rust"})))
            .expect("冷却回退");
        assert_eq!(second, local);
        assert_eq!(client.call_count(), 0, "冷却期内不应再外发");

        // 冷却解除后语义召回恢复；随后查询侧失败也回退本地。
        options.clear_failure();
        client.fail.store(false, Ordering::SeqCst);
        client.clear_calls();
        assert_eq!(
            search_paths(&base, &options, json!({"query": "relational"})),
            vec!["notes/a.md".to_string()]
        );
        client.fail.store(true, Ordering::SeqCst);
        let local_rust = worklog_search(
            &base,
            &EmbeddingOptions::default(),
            &arguments(json!({"query": "rust"})),
        )
        .expect("本地搜索");
        let query_failure = worklog_search(&base, &options, &arguments(json!({"query": "新查询"})))
            .expect("查询失败回退");
        // 查询语义失败时本地关键词也没命中该查询词，返回空而不是报错。
        assert_eq!(query_failure.trim(), "[]");
        assert!(options.cooling_down());
        // 写入在向量失败时依然成功且刷新 INDEX.md。
        let write_out = worklog_dispatch(
            &base,
            &options,
            &arguments(json!({"action": "write", "path": "notes/b.md", "content": "rust 写入回退", "title": "写入回退"})),
        )
        .expect("离线写入成功");
        assert!(write_out.contains("notes/b.md"));
        let local_after_write = worklog_search(
            &base,
            &EmbeddingOptions::default(),
            &arguments(json!({"query": "rust"})),
        )
        .expect("本地搜索");
        assert_ne!(local_rust, local_after_write);
        assert!(local_after_write.contains("notes/b.md"));
    }

    #[test]
    fn partial_embedding_failure_persists_successes_and_retries_only_missing() {
        let root = temp_root("partial");
        clear_snapshots();
        let base = WorklogBase::new(&root);
        write_note(
            &base,
            "good.md",
            "Good",
            "p",
            &[],
            "note",
            "draft",
            "PostgreSQL schema good content",
        );
        write_note(
            &base,
            "bad.md",
            "Bad",
            "p",
            &[],
            "note",
            "draft",
            "CSS flexbox bad content",
        );

        struct FlakyEmbedder {
            calls: Mutex<Vec<String>>,
            fail_contains: Mutex<Option<String>>,
        }
        impl MemoryEmbedder for FlakyEmbedder {
            fn fingerprint(&self) -> String {
                "flaky".to_string()
            }
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
                self.calls.lock().unwrap().extend(texts.iter().cloned());
                if let Some(needle) = self.fail_contains.lock().unwrap().clone() {
                    if texts.iter().any(|text| text.contains(&needle)) {
                        return Err("桩：这一条失败".to_string());
                    }
                }
                Ok(texts.iter().map(|text| stub_vector(text)).collect())
            }
        }
        let embedder = FlakyEmbedder {
            calls: Mutex::new(Vec::new()),
            fail_contains: Mutex::new(Some("CSS".to_string())),
        };
        // 整批失败后逐条重试：good 持久化成功，bad 缺失，整体快照不可用（返回 None）。
        assert!(snapshot(&base, &embedder).is_none());
        assert_eq!(index_paths(&root), vec!["good.md".to_string()]);
        embedder.calls.lock().unwrap().clear();
        clear_snapshots();
        // 下次只重试缺失的 bad（以及查询/整批？整批里只有未命中的 bad 文本再次发送）。
        let _ = snapshot(&base, &embedder);
        let calls = embedder.calls.lock().unwrap().clone();
        assert!(
            calls.iter().all(|text| !text.contains("PostgreSQL")),
            "已持久化的条目不应重嵌：{calls:?}"
        );
        assert!(calls.iter().any(|text| text.contains("CSS")), "{calls:?}");
        *embedder.fail_contains.lock().unwrap() = None;
        assert!(snapshot(&base, &embedder).is_some());
        let mut paths = index_paths(&root);
        paths.sort();
        assert_eq!(paths, vec!["bad.md".to_string(), "good.md".to_string()]);
    }

    struct StubEmbeddingRerank {
        seen: Mutex<Vec<Vec<String>>>,
        order: Vec<usize>,
        fail: AtomicBool,
    }

    impl RerankClient for StubEmbeddingRerank {
        fn rerank(
            &self,
            _channel: &RerankChannel,
            _query: &str,
            documents: &[String],
        ) -> Result<Vec<(usize, f32)>, String> {
            self.seen
                .lock()
                .expect("记录未毒化")
                .push(documents.to_vec());
            if self.fail.load(Ordering::SeqCst) {
                return Err("桩：重排失败".to_string());
            }
            Ok(self
                .order
                .iter()
                .map(|index| (*index, *index as f32 * 0.1))
                .collect())
        }
    }

    fn with_rerank(
        options: &EmbeddingOptions,
        stub: &Arc<StubEmbeddingRerank>,
    ) -> EmbeddingOptions {
        EmbeddingOptions {
            rerank_enabled: true,
            rerank_channel: Some(RerankChannel {
                model: "stub-rerank".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "stub-key".to_string(),
                timeout_seconds: 5,
            }),
            rerank_client: stub.clone(),
            ..options.clone()
        }
    }

    #[test]
    fn rerank_runs_once_on_unique_vector_candidates() {
        let (base, _root, _client, options) = embedding_options("rerank-vector", 8);
        write_note(
            &base,
            "topics/a.md",
            "甲",
            "p",
            &[],
            "note",
            "draft",
            "rust 检索：内核工具表",
        );
        write_note(
            &base,
            "topics/b.md",
            "乙",
            "p",
            &[],
            "note",
            "draft",
            "rust 检索：记忆排序",
        );
        // 重排桩故意返回重复与越界下标：结果仍必须唯一、不重复、不越界。
        let stub = Arc::new(StubEmbeddingRerank {
            seen: Mutex::new(Vec::new()),
            order: vec![1, 1, 0, 0, 99, 1],
            fail: AtomicBool::new(false),
        });
        let rerank_options = with_rerank(&options, &stub);
        let entries = search_entries(
            &base,
            &rerank_options,
            json!({"query": "rust 检索", "max_results": 2}),
        );
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0]["path"], "topics/b.md");
        assert_eq!(entries[1]["path"], "topics/a.md");
        let seen = stub.seen.lock().expect("记录未毒化");
        assert_eq!(seen.len(), 1, "重排只应调用一次");
        assert_eq!(
            seen[0].len(),
            2,
            "关键词与语义重复命中的笔记只送审一次：{:?}",
            seen[0]
        );
        assert_ne!(seen[0][0], seen[0][1], "送审候选不能重复");

        // 重排失败：保留向量召回顺序，结果不重复，第二次在冷却期内不再外发。
        let fail_stub = Arc::new(StubEmbeddingRerank {
            seen: Mutex::new(Vec::new()),
            order: vec![],
            fail: AtomicBool::new(true),
        });
        let fail_options = with_rerank(&options, &fail_stub);
        let baseline = search_entries(
            &base,
            &options,
            json!({"query": "rust 检索", "max_results": 5}),
        );
        let fallback = search_entries(
            &base,
            &fail_options,
            json!({"query": "rust 检索", "max_results": 5}),
        );
        assert_eq!(fallback, baseline, "重排失败应退回向量召回结果");
        let fallback_paths: Vec<&str> = fallback
            .iter()
            .map(|entry| entry["path"].as_str().unwrap_or_default())
            .collect();
        let unique: HashSet<&str> = fallback_paths.iter().copied().collect();
        assert_eq!(unique.len(), fallback_paths.len(), "{fallback_paths:?}");
        assert_eq!(fail_stub.seen.lock().expect("记录未毒化").len(), 1);
        let second = search_entries(
            &base,
            &fail_options,
            json!({"query": "rust 检索", "max_results": 5}),
        );
        assert_eq!(second, baseline);
        assert_eq!(
            fail_stub.seen.lock().expect("记录未毒化").len(),
            1,
            "冷却期内不再重排"
        );
    }

    #[test]
    fn indices_and_recall_are_isolated_per_worklog_root() {
        let root_a = temp_root("isolation-a");
        let root_b = temp_root("isolation-b");
        clear_snapshots();
        let base_a = WorklogBase::new(&root_a);
        let base_b = WorklogBase::new(&root_b);
        let client = Arc::new(StubEmbeddingClient::new());
        let options = EmbeddingOptions {
            enabled: true,
            channel: Some(EmbeddingChannel {
                model: "stub-embedding".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "stub-key".to_string(),
                dimensions: 8,
                batch_size: 8,
                timeout_seconds: 5,
            }),
            cache: Arc::new(EmbeddingCache::default()),
            client: client.clone(),
            ..EmbeddingOptions::default()
        };
        write_note(
            &base_a,
            "a-only.md",
            "A",
            "pa",
            &[],
            "note",
            "draft",
            "PostgreSQL schema A",
        );
        write_note(
            &base_b,
            "b-only.md",
            "B",
            "pb",
            &[],
            "note",
            "draft",
            "PostgreSQL schema B",
        );
        assert_eq!(
            search_paths(&base_a, &options, json!({"query": "relational"})),
            vec!["a-only.md".to_string()]
        );
        assert_eq!(
            search_paths(&base_b, &options, json!({"query": "relational"})),
            vec!["b-only.md".to_string()]
        );
        assert_eq!(index_paths(&root_a), vec!["a-only.md".to_string()]);
        assert_eq!(index_paths(&root_b), vec!["b-only.md".to_string()]);
        assert_ne!(
            worklog_vector_index_path(&root_a),
            worklog_vector_index_path(&root_b)
        );

        // 删除 A 的笔记不应影响 B 的索引与召回。
        worklog_dispatch(
            &base_a,
            &options,
            &arguments(json!({"action": "delete", "path": "a-only.md"})),
        )
        .expect("删除 A");
        assert!(!worklog_vector_index_path(&root_a).exists());
        assert_eq!(index_paths(&root_b), vec!["b-only.md".to_string()]);
        assert_eq!(
            search_paths(&base_b, &options, json!({"query": "relational"})),
            vec!["b-only.md".to_string()]
        );
        assert!(search_paths(&base_a, &options, json!({"query": "relational"})).is_empty());
    }

    #[test]
    fn persisted_index_reuses_chunks_and_rebuilds_on_corruption_or_model_change() {
        let (base, root, client, mut options) = embedding_options("persistence", 8);
        write_note(
            &base,
            "notes/p.md",
            "持久化",
            "p",
            &[],
            "note",
            "draft",
            "PostgreSQL schema persisted content",
        );
        assert_eq!(
            search_paths(&base, &options, json!({"query": "relational"})),
            vec!["notes/p.md".to_string()]
        );
        let before = index_json(&root);
        assert!(before["fingerprint"].is_string());
        assert_eq!(before["entries"].as_array().map(Vec::len), Some(1));

        // 模拟重启，只保留磁盘索引。
        clear_snapshots();
        options.cache = Arc::new(EmbeddingCache::default());
        client.clear_calls();
        assert_eq!(
            search_paths(&base, &options, json!({"query": "database"})),
            vec!["notes/p.md".to_string()]
        );
        assert_eq!(client.embedded_texts(), vec!["database".to_string()]);
        // 同一模型指纹的持久化索引不被改写。
        assert_eq!(index_json(&root), before);

        // 索引损坏：丢弃重建并产出新索引。
        fs::write(worklog_vector_index_path(&root), "{坏的 JSON").expect("写坏索引");
        clear_snapshots();
        client.clear_calls();
        assert_eq!(
            search_paths(&base, &options, json!({"query": "relational"})),
            vec!["notes/p.md".to_string()]
        );
        assert!(
            client
                .embedded_texts()
                .iter()
                .any(|text| text.contains("PostgreSQL"))
        );
        assert!(
            index_json(&root)["entries"]
                .as_array()
                .is_some_and(|items| items.len() == 1)
        );

        // 模型/渠道指纹变化：旧向量全部作废并重建。
        clear_snapshots();
        client.clear_calls();
        if let Some(channel) = options.channel.as_mut() {
            channel.model = "stub-embedding-v2".to_string();
        }
        assert_eq!(
            search_paths(&base, &options, json!({"query": "relational"})),
            vec!["notes/p.md".to_string()]
        );
        assert!(
            client
                .embedded_texts()
                .iter()
                .any(|text| text.contains("PostgreSQL"))
        );
        assert_ne!(index_json(&root)["fingerprint"], before["fingerprint"]);
    }

    #[test]
    fn prewarm_indexes_existing_notes_in_background_and_skips_when_disabled() {
        let root = temp_root("prewarm");
        clear_snapshots();
        let base = WorklogBase::new(&root);
        write_note(
            &base,
            "notes/p.md",
            "预热",
            "p",
            &[],
            "note",
            "draft",
            "PostgreSQL schema prewarm content",
        );
        let client = Arc::new(StubEmbeddingClient::new());
        let options = EmbeddingOptions {
            enabled: true,
            channel: Some(EmbeddingChannel {
                model: "stub-embedding".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "stub-key".to_string(),
                dimensions: 8,
                batch_size: 8,
                timeout_seconds: 5,
            }),
            cache: Arc::new(EmbeddingCache::default()),
            client: client.clone(),
            ..EmbeddingOptions::default()
        };
        prepare_worklog_vectors(&base, &options);
        let start = std::time::Instant::now();
        while !worklog_vector_index_path(&root).is_file() {
            assert!(start.elapsed().as_secs() < 5, "后台预热未完成");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(index_paths(&root), vec!["notes/p.md".to_string()]);
        client.clear_calls();
        assert_eq!(
            search_paths(&base, &options, json!({"query": "relational"})),
            vec!["notes/p.md".to_string()]
        );
        assert_eq!(client.embedded_texts(), vec!["relational".to_string()]);

        // 禁用：不创建索引、不调用嵌入。
        let (disabled_base, disabled_root, disabled_client, _) =
            embedding_options("prewarm-disabled", 8);
        write_note(
            &disabled_base,
            "notes/x.md",
            "X",
            "p",
            &[],
            "note",
            "draft",
            "PostgreSQL schema",
        );
        prepare_worklog_vectors(&disabled_base, &EmbeddingOptions::default());
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!worklog_vector_index_path(&disabled_root).exists());
        assert_eq!(disabled_client.call_count(), 0);
    }

    #[test]
    fn empty_worklog_and_no_eligible_filter_return_no_hits() {
        let (base, root, client, options) = embedding_options("no-hits", 8);
        client.clear_calls();
        assert!(search_paths(&base, &options, json!({"query": "relational"})).is_empty());
        assert_eq!(client.call_count(), 0, "空工作日志不应外发向量请求");
        assert!(!worklog_vector_index_path(&root).exists());

        write_note(
            &base,
            "notes/a.md",
            "A",
            "p",
            &[],
            "note",
            "draft",
            "PostgreSQL schema content",
        );
        // 向量可用时不做任意相似度门槛：余弦为 0 的条目也按向量序返回。
        let entries = search_entries(&base, &options, json!({"query": "zzz"}));
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0]["path"], "notes/a.md");
        assert_eq!(entries[0]["score"], 0);

        // 过滤后无候选：直接返回空数组，不为查询外发向量请求。
        client.clear_calls();
        let filtered = search_paths(
            &base,
            &options,
            json!({"query": "zzz", "project": "missing"}),
        );
        assert!(filtered.is_empty(), "{filtered:?}");
        assert_eq!(client.call_count(), 0, "无候选时不应为查询外发向量请求");
        // 向量通道未启用时回落本地关键词，查询无关键词命中返回 []。
        assert_eq!(
            worklog_search(
                &base,
                &EmbeddingOptions::default(),
                &arguments(json!({"query": "zzz"}))
            )
            .unwrap()
            .trim(),
            "[]"
        );
    }

    #[test]
    fn worklog_write_direct_function_remains_unchanged_api() {
        let (base, _root, _client, options) = embedding_options("api", 8);
        let out = worklog_write(
            &base,
            &arguments(json!({
                "path": "notes/api.md",
                "content": "PostgreSQL schema API",
                "title": "API",
                "mode": "create"
            })),
        )
        .expect("直接写入成功");
        let parsed: Value = serde_json::from_str(&out).expect("JSON");
        assert_eq!(parsed["mode"], "create");
        assert_eq!(parsed["note"]["path"], "notes/api.md");
        let dispatch_out = worklog_dispatch(
            &base,
            &options,
            &arguments(json!({"action": "search", "query": "relational"})),
        )
        .expect("分发搜索");
        let parsed: Value = serde_json::from_str(&dispatch_out).expect("JSON");
        assert_eq!(parsed.as_array().map(Vec::len), Some(1), "{dispatch_out}");
        assert_eq!(parsed[0]["path"], "notes/api.md");
    }
}
