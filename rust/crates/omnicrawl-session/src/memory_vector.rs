//! 每个记忆作用域独立持久化正文和分块向量，按源索引与向量文件版本复用快照。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::locking::{atomic_write_text, process_lock_for_root};
use crate::memory::{read_markdown_body, MemoryIndexEntry};
use crate::memory_ranking::directory_match_score;
use crate::memory_store::{MemorySearchResult, MemoryStore};

/// 向量索引目录名（相对各作用域记忆根目录）。
pub const MEMORY_VECTOR_DIR: &str = ".memory_vectors";
/// 向量索引文件名。
pub const MEMORY_VECTOR_INDEX_FILE: &str = "index.json";
/// 单个分块的最大字符数：留在宿主向量接口 2000 字符截断之内，避免正文被静默截尾。
pub const MEMORY_VECTOR_CHUNK_MAX_CHARS: usize = 1200;
/// 磁盘格式版本：切块规则或字段结构变化时递增，触发旧向量库重建。
const MEMORY_VECTOR_SCHEMA_VERSION: u32 = 1;

/// 记忆向量化执行器：由宿主层用现有嵌入渠道与缓存实现。
pub trait MemoryEmbedder: Send + Sync {
    /// 模型/渠道指纹；变化时旧向量全部作废并重建。
    fn fingerprint(&self) -> String;
    /// 按输入顺序返回向量；`Err` 表示本次不可用。
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String>;
}

/// 向量索引文件路径：`<scope_root>/.memory_vectors/index.json`。
pub fn memory_vector_index_path(root: &Path) -> PathBuf {
    root.join(MEMORY_VECTOR_DIR).join(MEMORY_VECTOR_INDEX_FILE)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct VectorChunk {
    ordinal: usize,
    text: String,
    vector: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct VectorEntry {
    id: String,
    path: String,
    storage_directory: String,
    related_directories: Vec<String>,
    modified: Stamp,
    summary: String,
    content_hash: String,
    content: String,
    chunks: Vec<VectorChunk>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct VectorIndexFile {
    version: u32,
    fingerprint: String,
    entries: Vec<VectorEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp(SystemTime, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let metadata = path.metadata().ok()?;
    Some(Stamp(metadata.modified().ok()?, metadata.len()))
}

struct Snapshot {
    path: PathBuf,
    source: Stamp,
    index: Stamp,
    fingerprint: String,
    records: Vec<(MemoryIndexEntry, VectorEntry)>,
}

static SNAPSHOTS: Mutex<VecDeque<Arc<Snapshot>>> = Mutex::new(VecDeque::new());

impl MemoryStore {
    pub fn vector_index_path(&self) -> PathBuf {
        memory_vector_index_path(self.root())
    }

    fn snapshot(&self) -> Option<Arc<Snapshot>> {
        let embedder = self.memory_embedder()?;
        let fingerprint = embedder.fingerprint();
        let path = self.vector_index_path();
        let source_path = self.root().join("index.json");
        let source = stamp(&source_path)?;
        if let Some(index) = stamp(&path) {
            let cache = SNAPSHOTS.lock().ok()?;
            if let Some(hit) = cache.iter().find(|s| {
                s.path == path && s.index == index && s.source == source && s.fingerprint == fingerprint
            }) {
                return Some(Arc::clone(hit));
            }
        }

        let lock = process_lock_for_root(&self.root().join(MEMORY_VECTOR_DIR));
        let _guard = lock.acquire(self.durable_policy().lock_timeout_seconds, self.durable_policy().lock_poll_seconds).ok()?;
        let source = stamp(&source_path)?;
        let entries = self.load_entries().ok()?;
        let stored = load_vector_index(&path).filter(|index| {
            index.version == MEMORY_VECTOR_SCHEMA_VERSION && index.fingerprint == fingerprint
        });
        let mut changed = stored.is_none();
        let mut existing: HashMap<_, _> = stored.into_iter().flat_map(|index| index.entries)
            .map(|item| (item.id.clone(), item)).collect();
        let mut records = Vec::with_capacity(entries.len());
        let mut pending = Vec::new();
        let mut texts = Vec::new();
        for entry in entries {
            let file = self.memory_path(&entry).ok()?;
            let Some(modified) = stamp(&file) else {
                continue;
            };
            let previous = existing.remove(&entry.id).filter(|item| {
                item.path == entry.path && chunks_are_valid(&item.chunks)
                    && content_hash(&item.content) == item.content_hash
            });
            let content = match &previous {
                Some(item) if item.modified == modified => None,
                _ => Some(read_markdown_body(&file).ok()?),
            };
            if let Some(mut item) = previous.filter(|old| content.as_ref().is_none_or(|body| body == &old.content)) {
                if item.modified != modified || item.summary != entry.summary || item.related_directories != entry.related_directories || item.storage_directory != entry.storage_directory {
                    item.modified = modified;
                    item.summary.clone_from(&entry.summary);
                    item.related_directories.clone_from(&entry.related_directories);
                    item.storage_directory.clone_from(&entry.storage_directory);
                    changed = true;
                }
                records.push((entry, item));
                continue;
            }
            changed = true;
            let body = content?;
            let start = texts.len();
            texts.extend(chunk_markdown(&body));
            if start == texts.len() { continue; }
            pending.push((entry, body, modified, start..texts.len()));
        }
        changed |= !existing.is_empty();
        let mut complete = true;
        if !texts.is_empty() {
            let batch = embedder.embed(&texts).ok().filter(|v| v.len() == texts.len() && vectors_are_consistent(v));
            for (entry, content, modified, range) in pending {
                let vectors = match &batch {
                    Some(all) => Some(all[range.clone()].to_vec()),
                    None => embedder.embed(&texts[range.clone()]).ok().filter(|v| v.len() == range.len() && vectors_are_consistent(v)),
                };
                let Some(vectors) = vectors else {
                    complete = false;
                    continue;
                };
                let chunks = texts[range].iter().cloned().zip(vectors).enumerate()
                    .map(|(ordinal, (text, vector))| VectorChunk { ordinal, text, vector }).collect();
                let item = VectorEntry {
                    id: entry.id.clone(), path: entry.path.clone(), storage_directory: entry.storage_directory.clone(),
                    related_directories: entry.related_directories.clone(), summary: entry.summary.clone(),
                    modified, content_hash: content_hash(&content), content, chunks,
                };
                records.push((entry, item));
            }
        }
        if stamp(&source_path) != Some(source) {
            return None;
        }
        if changed {
            let file = VectorIndexFile {
                version: MEMORY_VECTOR_SCHEMA_VERSION,
                fingerprint: fingerprint.clone(),
                entries: records.iter().map(|(_, item)| item.clone()).collect(),
            };
            save_vector_index(&path, &file, self.durable_policy().fsync).ok()?;
        }
        if !complete {
            return None;
        }
        let snapshot = Arc::new(Snapshot { index: stamp(&path)?, path, source, fingerprint, records });
        let mut cache = SNAPSHOTS.lock().ok()?;
        cache.retain(|old| old.path != snapshot.path);
        cache.push_front(Arc::clone(&snapshot));
        cache.truncate(8);
        Some(snapshot)
    }

    pub fn prepare_vectors(&self) -> bool {
        self.snapshot().is_some()
    }

    pub(crate) fn semantic_search(
        &self,
        query: &str,
        candidate_directories: &[serde_json::Value],
        max_results: u32,
    ) -> Option<Vec<MemorySearchResult>> {
        let embedder = self.memory_embedder()?;
        let mut snapshot = self.snapshot()?;
        let directories = crate::memory::dedupe_directories(candidate_directories);
        let eligible = |entry: &MemoryIndexEntry| {
            directories.is_empty()
                || directories.iter().any(|dir| directory_match_score(entry, dir) > 0.0)
        };
        if !snapshot.records.iter().any(|(entry, _)| eligible(entry)) {
            return Some(Vec::new());
        }
        let vectors = embedder.embed(&[query.trim().to_string()]).ok()?;
        let [query_vector] = vectors.as_slice() else {
            return None;
        };
        if !vector_is_valid(query_vector) {
            return None;
        }
        let source_path = self.root().join("index.json");
        if stamp(&source_path) != Some(snapshot.source) {
            snapshot = self.snapshot()?;
        }
        let mut scored = Vec::new();
        for (entry, stored) in &snapshot.records {
            if !eligible(entry) {
                continue;
            }
            let mut best = f64::NEG_INFINITY;
            for chunk in &stored.chunks {
                if query_vector.len() != chunk.vector.len() {
                    return None;
                }
                best = best.max(cosine_similarity(query_vector, &chunk.vector));
            }
            scored.push((best, entry));
        }
        scored.sort_by(|left, right| {
            right.0.total_cmp(&left.0)
                .then_with(|| right.1.timestamp.cmp(&left.1.timestamp))
                .then_with(|| right.1.touch_count.cmp(&left.1.touch_count))
                .then_with(|| left.1.id.cmp(&right.1.id))
        });
        if stamp(&source_path) != Some(snapshot.source) {
            return None;
        }
        Some(scored.into_iter()
            .take(max_results.clamp(1, 20) as usize)
            .map(|(_, entry)| self.to_search_result(entry))
            .collect())
    }

    pub(crate) fn vector_backed_bodies(&self, ids: &[String]) -> HashMap<String, String> {
        let Some(snapshot) = self.snapshot() else { return HashMap::new() };
        snapshot.records.iter().filter(|(entry, _)| ids.contains(&entry.id))
            .map(|(entry, item)| (entry.id.clone(), item.content.clone())).collect()
    }

    pub(crate) fn touch_snapshot(&self, entries: &[MemoryIndexEntry]) {
        let path = self.vector_index_path();
        let Some(source) = stamp(&self.root().join("index.json")) else { return };
        let Ok(mut cache) = SNAPSHOTS.lock() else { return };
        let Some(snapshot) = cache.iter_mut().find(|s| s.path == path).and_then(Arc::get_mut) else { return };
        let by_id: HashMap<_, _> = entries.iter().map(|e| (&e.id, e)).collect();
        if by_id.len() != snapshot.records.len() { return; }
        for (entry, _) in &mut snapshot.records {
            let Some(current) = by_id.get(&entry.id) else { return };
            if current.path != entry.path || current.summary != entry.summary || current.related_directories != entry.related_directories { return; }
            entry.timestamp = current.timestamp;
            entry.touch_count = current.touch_count;
        }
        snapshot.source = source;
    }

    pub(crate) fn invalidate_vector_entries(&self, ids: &[String]) {
        let path = self.vector_index_path();
        if ids.is_empty() || !path.is_file() { return; }
        let lock = process_lock_for_root(&self.root().join(MEMORY_VECTOR_DIR));
        let Ok(_guard) = lock.acquire(self.durable_policy().lock_timeout_seconds, self.durable_policy().lock_poll_seconds) else { return };
        if let Ok(mut cache) = SNAPSHOTS.lock() { cache.retain(|s| s.path != path); }
        let Some(mut file) = load_vector_index(&path) else {
            let _ = std::fs::remove_file(path);
            return;
        };
        let before = file.entries.len();
        file.entries.retain(|entry| !ids.contains(&entry.id));
        if before != file.entries.len() && save_vector_index(&path, &file, self.durable_policy().fsync).is_err() {
            let _ = std::fs::remove_file(path);
        }
    }

    pub(crate) fn clear_vector_index(&self) {
        let path = self.vector_index_path();
        if !path.is_file() { return; }
        let lock = process_lock_for_root(&self.root().join(MEMORY_VECTOR_DIR));
        let Ok(_guard) = lock.acquire(self.durable_policy().lock_timeout_seconds, self.durable_policy().lock_poll_seconds) else { return };
        if let Ok(mut cache) = SNAPSHOTS.lock() { cache.retain(|s| s.path != path); }
        let _ = std::fs::remove_file(path);
    }
}

/// 按 Markdown 章节、段落与代码围栏切块；长块按字符边界安全切分。
pub fn chunk_markdown(content: &str) -> Vec<String> {
    let blocks = parse_markdown_blocks(content);
    let max = MEMORY_VECTOR_CHUNK_MAX_CHARS;
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();

    let flush = |current: &mut String, chunks: &mut Vec<String>| {
        let trimmed = current.trim();
        if !trimmed.is_empty() {
            chunks.push(trimmed.to_string());
        }
        current.clear();
    };

    for block in blocks {
        let text = block.text.trim();
        if text.is_empty() {
            continue;
        }
        if block.kind == BlockKind::Heading && !current.trim().is_empty() {
            flush(&mut current, &mut chunks);
        }
        let char_count = text.chars().count();
        if char_count > max {
            flush(&mut current, &mut chunks);
            chunks.extend(split_long_block(
                text,
                max,
                block.kind == BlockKind::CodeFence,
            ));
            continue;
        }
        if current.is_empty() {
            current.push_str(text);
        } else if current.chars().count() + 2 + char_count <= max {
            current.push_str("\n\n");
            current.push_str(text);
        } else {
            flush(&mut current, &mut chunks);
            current.push_str(text);
        }
    }
    flush(&mut current, &mut chunks);

    if chunks.is_empty() && !content.trim().is_empty() {
        chunks.extend(split_long_block(content.trim(), max, false));
    }
    chunks
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Heading,
    Paragraph,
    CodeFence,
}

struct Block {
    kind: BlockKind,
    text: String,
}

fn parse_markdown_blocks(content: &str) -> Vec<Block> {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut blocks = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            index += 1;
            continue;
        }
        if let Some(fence) = opening_fence(line) {
            let mut block_lines = vec![line.trim_end().to_string()];
            index += 1;
            while index < lines.len() {
                block_lines.push(lines[index].trim_end().to_string());
                if closing_fence(lines[index], fence) {
                    index += 1;
                    break;
                }
                index += 1;
            }
            blocks.push(Block {
                kind: BlockKind::CodeFence,
                text: block_lines.join("\n"),
            });
            continue;
        }
        if is_markdown_heading(line) {
            blocks.push(Block {
                kind: BlockKind::Heading,
                text: line.trim_end().to_string(),
            });
            index += 1;
            continue;
        }
        let mut paragraph = Vec::new();
        while index < lines.len()
            && !lines[index].trim().is_empty()
            && opening_fence(lines[index]).is_none()
            && !is_markdown_heading(lines[index])
        {
            paragraph.push(lines[index].trim_end().to_string());
            index += 1;
        }
        if !paragraph.is_empty() {
            blocks.push(Block {
                kind: BlockKind::Paragraph,
                text: paragraph.join("\n"),
            });
        }
    }
    blocks
}

fn opening_fence(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    let mut chars = trimmed.chars();
    let marker = chars.next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let count = trimmed
        .chars()
        .take_while(|character| *character == marker)
        .count();
    if count < 3 {
        return None;
    }
    Some((marker, count))
}

fn closing_fence(line: &str, fence: (char, usize)) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= fence.1 && trimmed.chars().all(|ch| ch == fence.0)
}

fn is_markdown_heading(line: &str) -> bool {
    let trimmed = line.trim_start();
    let hashes = trimmed
        .chars()
        .take_while(|character| *character == '#')
        .count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    match trimmed.chars().nth(hashes) {
        None => true,
        Some(character) => character.is_whitespace(),
    }
}

fn split_long_block(text: &str, max: usize, is_code: bool) -> Vec<String> {
    if max == 0 {
        return vec![text.to_string()];
    }
    let mut pieces = Vec::new();
    let mut remaining = text;
    while let Some((mut end, _)) = remaining.char_indices().nth(max) {
        let window = &remaining[..end];
        let min_chars = max / 2;
        if let Some(cut) = find_break_point(window, min_chars, is_code) {
            if cut > 0 {
                end = cut;
            }
        }
        let piece = remaining[..end].trim_end();
        if !piece.is_empty() {
            pieces.push(piece.to_string());
        }
        remaining = &remaining[end..];
        if is_code {
            remaining = remaining.trim_start_matches('\n');
        } else {
            remaining = remaining.trim_start_matches(|character: char| {
                character == '\n' || character == ' ' || character == '\t'
            });
        }
    }
    let tail = remaining.trim();
    if !tail.is_empty() {
        pieces.push(tail.to_string());
    }
    if pieces.is_empty() && !text.trim().is_empty() {
        pieces.push(text.trim().to_string());
    }
    pieces
}

fn find_break_point(window: &str, min_chars: usize, is_code: bool) -> Option<usize> {
    let mut newline_cut: Option<usize> = None;
    let mut sentence_cut: Option<usize> = None;
    let mut whitespace_cut: Option<usize> = None;
    for (ordinal, (byte_index, character)) in window.char_indices().enumerate() {
        if ordinal < min_chars {
            continue;
        }
        match character {
            '\n' => newline_cut = Some(byte_index),
            '。' | '！' | '？' | '!' | '?' | '；' | ';' | '.' | '，' | ',' if !is_code => {
                sentence_cut = Some(byte_index + character.len_utf8());
            }
            character if character.is_whitespace() && !is_code => {
                whitespace_cut = Some(byte_index);
            }
            _ => {}
        }
    }
    newline_cut.or(sentence_cut).or(whitespace_cut)
}

fn content_hash(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

fn load_vector_index(path: &Path) -> Option<VectorIndexFile> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<VectorIndexFile>(&text).ok()
}

fn save_vector_index(path: &Path, file: &VectorIndexFile, fsync: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string(file).map_err(std::io::Error::other)?;
    atomic_write_text(path, &text, fsync)
}

fn vector_is_valid(vector: &[f32]) -> bool {
    vector.iter().any(|v| *v != 0.0) && vector.iter().all(|v| v.is_finite())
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
    if chunks.is_empty() {
        return false;
    }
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
