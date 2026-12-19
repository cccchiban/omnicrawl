//! 记忆向量索引的离线行为测试：全部用 mock 嵌入器，不联网、不接触真实凭据。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use omnicrawl_session::{
    chunk_markdown, memory_vector_index_path, MemoryEmbedder, MemoryStore, MemoryWriteRequest,
    MEMORY_VECTOR_CHUNK_MAX_CHARS,
};
use serde_json::{json, Value};

fn request(content: &str, storage_directory: &str) -> MemoryWriteRequest {
    MemoryWriteRequest {
        content: content.to_string(),
        related_directories: vec![storage_directory.to_string()],
        storage_directory: Some(storage_directory.to_string()),
        source_event: None,
        supersedes: Vec::new(),
    }
}

fn temp_root(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let root = std::env::temp_dir().join(format!(
        "omnicrawl-memory-vectors-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).expect("建临时目录");
    root
}

struct MockEmbedder {
    fingerprint: String,
    calls: Mutex<Vec<Vec<String>>>,
    fail_contains: Mutex<Option<String>>,
    fail_all: AtomicBool,
}

impl MockEmbedder {
    fn new(fingerprint: &str) -> Self {
        Self {
            fingerprint: fingerprint.to_string(),
            calls: Mutex::new(Vec::new()),
            fail_contains: Mutex::new(None),
            fail_all: AtomicBool::new(false),
        }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().expect("调用记录未毒化").clone()
    }

    fn embedded_texts(&self) -> Vec<String> {
        self.calls().into_iter().flatten().collect()
    }

    fn clear_calls(&self) {
        self.calls.lock().expect("调用记录未毒化").clear();
    }

    fn fail_on(&self, marker: Option<&str>) {
        *self.fail_contains.lock().expect("失败标记未毒化") = marker.map(str::to_string);
    }
}

fn vector_for(text: &str) -> Vec<f32> {
    let lower = text.to_lowercase();
    let mut vector = vec![0.0_f32; 4];
    if lower.contains("postgres") || lower.contains("relational") {
        vector[0] = 1.0;
    }
    if lower.contains("css") || lower.contains("flexbox") {
        vector[1] = 1.0;
    }
    if lower.contains("rust") || lower.contains("cargo") {
        vector[2] = 1.0;
    }
    if lower.contains("memory") || lower.contains("记忆") {
        vector[3] = 1.0;
    }
    if vector.iter().all(|value| *value == 0.0) {
        vector[0] = 0.25;
        vector[3] = 0.25;
    }
    vector
}

impl MemoryEmbedder for MockEmbedder {
    fn fingerprint(&self) -> String {
        self.fingerprint.clone()
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        self.calls
            .lock()
            .expect("调用记录未毒化")
            .push(texts.to_vec());
        if self.fail_all.load(Ordering::SeqCst) {
            return Err("mock：服务不可用".to_string());
        }
        if let Some(marker) = self.fail_contains.lock().expect("失败标记未毒化").clone() {
            if texts.iter().any(|text| text.contains(marker.as_str())) {
                return Err(format!("mock：命中失败标记 {marker}"));
            }
        }
        Ok(texts.iter().map(|text| vector_for(text)).collect())
    }
}

fn read_vector_index(root: &std::path::Path) -> Value {
    let path = memory_vector_index_path(root);
    let text = std::fs::read_to_string(&path).expect("向量索引应当存在");
    serde_json::from_str(&text).expect("向量索引应当是合法 JSON")
}

fn vector_entry<'a>(index: &'a Value, id: &str) -> Option<&'a Value> {
    index["entries"].as_array().and_then(|entries| {
        entries
            .iter()
            .find(|entry| entry["id"].as_str() == Some(id))
    })
}

/// 首次启用会为已有记忆建立持久化索引；语义命中来自正文分块而不是本地关键词候选池。
#[test]
fn builds_scope_local_index_and_recalls_semantic_body_hit_that_local_search_misses() {
    let root = temp_root("first-build");
    let target_content = "# 数据库迁移方案\n\nPostgreSQL schema migration uses foreign keys.\n\n## 回滚\n\n```sql\n# 这不是标题\nSELECT * FROM schema_migrations;\n```\n\n回滚时先停写再切换版本。";
    let decoy_content = "数据仓库验收清单：检查 CSS flexbox 布局与导出按钮。";

    let plain = MemoryStore::open(&root);
    let target = plain
        .write(&[request(target_content, "project-context/general")])
        .expect("写目标记忆");
    let decoy = plain
        .write(&[request(decoy_content, "project-context/general")])
        .expect("写干扰记忆");
    let target_id = target[0].id.clone();
    let decoy_id = decoy[0].id.clone();

    // 本地关键词检索只返回干扰项：它包含查询词，目标正文没有这些关键词。
    let local = plain
        .search_local("relational 仓库验收", &[], 1)
        .expect("本地检索");
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].id, decoy_id, "本地关键词分数应把干扰项排在最前");

    let embedder = Arc::new(MockEmbedder::new("model-v1"));
    let embedded = MemoryStore::open(&root).with_embedder(embedder.clone());
    assert!(!embedded.vector_index_path().exists());

    let results = embedded
        .search("relational 仓库验收", &[], 1)
        .expect("语义检索");
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].id, target_id, "语义召回应直接命中正文内容");

    // 持久化索引在原作用域根下，含元数据、完整正文与分块向量。
    let index = read_vector_index(&root);
    assert_eq!(index["version"].as_u64(), Some(1));
    assert_eq!(index["fingerprint"], "model-v1");
    let stored = vector_entry(&index, &target_id).expect("目标条目应持久化");
    assert_eq!(stored["storage_directory"], "project-context/general");
    assert_eq!(
        stored["related_directories"],
        json!(["project-context/general"])
    );
    assert_eq!(stored["summary"].as_str().is_some(), true);
    assert_eq!(stored["content"], target_content.trim());
    let chunks = stored["chunks"].as_array().expect("分块列表");
    assert!(!chunks.is_empty());
    assert!(chunks.iter().all(|chunk| chunk["vector"]
        .as_array()
        .is_some_and(|vector| !vector.is_empty())));
    assert!(
        chunks.iter().any(|chunk| chunk["text"]
            .as_str()
            .is_some_and(|text| text.contains("PostgreSQL"))),
        "正文关键词应落在某个分块里"
    );
    assert!(
        chunks.iter().any(|chunk| chunk["text"]
            .as_str()
            .is_some_and(|text| text.contains("# 这不是标题"))),
        "代码围栏里的伪标题应被保留在同一代码分块中"
    );

    // 再次检索复用已存分块向量：只嵌入查询本身。
    embedder.clear_calls();
    let again = embedded
        .search("relational 仓库验收", &[], 1)
        .expect("再次语义检索");
    assert_eq!(again[0].id, target_id);
    let texts = embedder.embedded_texts();
    assert_eq!(texts, vec!["relational 仓库验收".to_string()]);

    let body_path = root.join(stored["path"].as_str().unwrap());
    let original = std::fs::read(&body_path).unwrap();
    let vectors = std::fs::read(embedded.vector_index_path()).unwrap();
    embedder.clear_calls();
    let records = embedded
        .read(&[Value::String(target_id.clone())])
        .expect("读取记忆");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].content, target_content.trim());
    assert!(embedder.embedded_texts().is_empty(), "读取不应重新嵌入正文");
    let entries = embedded.load_entries().expect("读取索引");
    let touched = entries
        .iter()
        .find(|entry| entry.id == target_id)
        .expect("索引仍含目标");
    assert_eq!(touched.touch_count, 1, "touch 计数应递增");
    assert_eq!(std::fs::read(&body_path).unwrap(), original);
    assert_eq!(std::fs::read(embedded.vector_index_path()).unwrap(), vectors);
    let records = embedded.read(&[json!(decoy_id), json!(target_id), json!(decoy_id)]).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].id, decoy_id);
    assert_eq!(records[1].id, target_id);
    assert!(embedder.embedded_texts().is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

/// 切块保护 Markdown 标题、段落与代码围栏，超长块按字符边界安全切分。
#[test]
fn chunker_preserves_markdown_structure_and_splits_long_blocks_safely() {
    let long_paragraph = "长".repeat(MEMORY_VECTOR_CHUNK_MAX_CHARS * 2 + 37);
    let long_code = format!(
        "```text\n{}\n```",
        "let value = 1; // 代码行\n".repeat(MEMORY_VECTOR_CHUNK_MAX_CHARS / 8)
    );
    let content = format!(
        "# 第一章\n\n第一段内容。\n\n## 第二节\n\n第二段内容。\n\n```rust\n// # 围栏内不是标题\n\nfn main() {{\n    println!(\"你好世界\");\n}}\n```\n\n{long_paragraph}\n\n{long_code}\n\n尾部标记_END"
    );
    let chunks = chunk_markdown(&content);
    assert!(chunks.len() >= 3, "应当拆出多个分块：{}", chunks.len());
    for chunk in &chunks {
        assert!(
            chunk.chars().count() <= MEMORY_VECTOR_CHUNK_MAX_CHARS,
            "分块超长：{} 字符",
            chunk.chars().count()
        );
        assert!(!chunk.trim().is_empty());
    }

    let rust_chunk = chunks
        .iter()
        .find(|chunk| chunk.contains("```rust"))
        .expect("代码分块存在");
    assert!(rust_chunk.contains("```rust"));
    assert!(rust_chunk.contains("// # 围栏内不是标题"));
    assert_eq!(
        rust_chunk.matches("```").count() >= 2,
        true,
        "围栏应成对保留在同一块"
    );
    assert!(rust_chunk.contains("println!(\"你好世界\")"));

    let first_chunk = chunks
        .iter()
        .find(|chunk| chunk.contains("# 第一章"))
        .expect("第一章分块");
    assert!(
        !first_chunk.contains("## 第二节"),
        "标题应当开启新的章节分块"
    );

    let long_chars: usize = chunks
        .iter()
        .map(|chunk| chunk.chars().filter(|character| *character == '长').count())
        .sum();
    assert_eq!(
        long_chars,
        long_paragraph.chars().count(),
        "长段落内容不应丢失"
    );
    assert!(chunks.iter().any(|chunk| chunk.contains("尾部标记_END")));

    // 超长代码围栏也不应在 UTF-8 字符中间截断，且所有分块仍受上限约束。
    assert!(chunks
        .iter()
        .all(|chunk| chunk.is_char_boundary(chunk.len())));
    let code_chunks: Vec<&String> = chunks
        .iter()
        .filter(|chunk| chunk.contains("代码行"))
        .collect();
    assert!(code_chunks.len() >= 2, "超长代码围栏应安全切分");
}

/// 更新、取代、删除与“其他写路径”改动后，向量库增量同步且不回传旧记录。
#[test]
fn updates_supersede_deletes_and_other_write_paths_never_leave_stale_hits() {
    let root = temp_root("sync");
    let embedder = Arc::new(MockEmbedder::new("model-v1"));
    let store = MemoryStore::open(&root).with_embedder(embedder.clone());

    // 写入即同步。
    let written = store
        .write(&[request(
            "PostgreSQL schema migration uses foreign keys.",
            "project-context/general",
        )])
        .expect("写入");
    let id = written[0].id.clone();
    let index = read_vector_index(&root);
    assert!(vector_entry(&index, &id).is_some());

    // 更新同一条记忆：近似内容合并成同一 id，旧分块应被替换。
    let updated = store
        .write(&[request(
            "PostgreSQL schema migration uses foreign keys. v2",
            "project-context/general",
        )])
        .expect("更新");
    assert_eq!(updated[0].id, id, "近似内容应更新同一 id");
    let index = read_vector_index(&root);
    let stored = vector_entry(&index, &id).expect("更新后条目仍在");
    assert!(stored["content"].as_str().unwrap_or("").contains("v2"));
    assert_eq!(stored["content"], updated[0].content);
    let record = store
        .read(&[Value::String(id.clone())])
        .expect("读取更新后内容");
    assert_eq!(record[0].content, updated[0].content);

    // 其他写路径（无嵌入器的 store）改动/删除后，启用向量的 store 仍以当前文件为准。
    let other = MemoryStore::open(&root);
    let other_content = format!("{} v3", updated[0].content);
    let other_update = other
        .write(&[request(&other_content, "project-context/general")])
        .expect("其他写路径更新");
    assert_eq!(other_update[0].id, id);
    embedder.clear_calls();
    let record = store
        .read(&[Value::String(id.clone())])
        .expect("读取同步后内容");
    assert!(
        record[0].content.contains("v3"),
        "应按当前正文重新校验/重建"
    );
    let index = read_vector_index(&root);
    assert_eq!(
        vector_entry(&index, &id).expect("条目存在")["content"],
        record[0].content
    );

    // 删除：索引与向量库同时摘除，搜索与读取都不再命中。
    let deleted = store.delete(&[Value::String(id.clone())]).expect("删除");
    assert_eq!(deleted, vec![id.clone()]);
    let index = read_vector_index(&root);
    assert!(
        vector_entry(&index, &id).is_none(),
        "删除后向量索引不应残留"
    );
    let searched = store
        .search("relational 数据仓库", &[], 10)
        .expect("删除后检索");
    assert!(searched.iter().all(|result| result.id != id));
    assert!(store.read(&[Value::String(id)]).expect("读取").is_empty());

    // 取代：旧 id 消失，新 id 命中。
    let old = store
        .write(&[request(
            "postgres legacy cluster keeps old route",
            "external-context/general",
        )])
        .expect("写旧记忆");
    let old_id = old[0].id.clone();
    let mut replacement = request(
        "postgres next cluster uses new route",
        "external-context/general",
    );
    replacement.supersedes = vec![old_id.clone()];
    let new = store.write(&[replacement]).expect("取代写入");
    let new_id = new[0].id.clone();
    assert_ne!(new_id, old_id);
    let index = read_vector_index(&root);
    assert!(vector_entry(&index, &old_id).is_none());
    assert!(vector_entry(&index, &new_id).is_some());
    let searched = store.search("relational postgres", &[], 10).expect("检索");
    assert!(searched.iter().all(|result| result.id != old_id));
    assert!(searched.iter().any(|result| result.id == new_id));
    assert!(store
        .read(&[Value::String(old_id.clone())])
        .expect("读旧")
        .is_empty());
    let new_back = store.read(&[Value::String(new_id.clone())]).expect("读新");
    assert_eq!(back_content(&new_back), new[0].content);

    // 其他写路径删除：即使向量库还留着旧条目，使用前也会被 reconcile 摘除。
    let other_delete_id = new_id.clone();
    other
        .delete(&[Value::String(other_delete_id.clone())])
        .expect("其他路径删除");
    let searched = store.search("relational postgres", &[], 10).expect("检索");
    assert!(searched.iter().all(|result| result.id != other_delete_id));
    let index = read_vector_index(&root);
    assert!(vector_entry(&index, &other_delete_id).is_none());

    let _ = std::fs::remove_dir_all(&root);
}

fn back_content(records: &[omnicrawl_session::MemoryRecord]) -> String {
    records
        .first()
        .map(|record| record.content.clone())
        .unwrap_or_default()
}

/// 部分失败：成功条目落盘，坏条目缺失导致回退本地；恢复后只补嵌入缺失项。
#[test]
fn partial_failure_persists_successes_and_retries_only_missing_entries() {
    let root = temp_root("partial");
    let embedder = Arc::new(MockEmbedder::new("model-v1"));
    let store = MemoryStore::open(&root).with_embedder(embedder.clone());

    let good = store
        .write(&[request(
            "postgres good memory marker",
            "project-context/general",
        )])
        .expect("写正常记忆");
    let good_id = good[0].id.clone();

    embedder.fail_on(Some("BAD_MARKER"));
    let bad = store
        .write(&[request(
            "postgres BAD_MARKER bad memory",
            "project-context/general",
        )])
        .expect("嵌入失败不应阻塞原始写入");
    let bad_id = bad[0].id.clone();

    let index = read_vector_index(&root);
    assert!(
        vector_entry(&index, &good_id).is_some(),
        "正常条目应当已落盘"
    );
    assert!(
        vector_entry(&index, &bad_id).is_none(),
        "失败条目不应留旧/坏分块"
    );

    // 向量库不完整时语义检索返回 None，store.search 自动回退本地规则检索。
    let fallback = store
        .search("BAD_MARKER", &[], 10)
        .expect("回退本地检索不能报错");
    assert!(
        fallback.iter().any(|result| result.id == bad_id),
        "本地回退应仍能找到记忆"
    );
    assert!(
        store
            .read(&[Value::String(bad_id.clone())])
            .expect("读取")
            .len()
            == 1
    );

    // 恢复后只重试缺失条目，已成功条目的分块向量直接复用。
    embedder.fail_on(None);
    embedder.clear_calls();
    let results = store
        .search("relational 数据仓库", &[], 10)
        .expect("恢复后检索");
    assert!(results.iter().any(|result| result.id == bad_id));
    assert!(results.iter().any(|result| result.id == good_id));
    let embedded = embedder.embedded_texts();
    assert!(
        embedded.iter().any(|text| text.contains("BAD_MARKER")),
        "应补嵌入失败条目：{embedded:?}"
    );
    assert!(
        embedded
            .iter()
            .all(|text| !text.contains("good memory marker")),
        "已落盘条目不应被重新嵌入：{embedded:?}"
    );
    let index = read_vector_index(&root);
    assert!(vector_entry(&index, &bad_id).is_some());
    assert!(vector_entry(&index, &good_id).is_some());

    let _ = std::fs::remove_dir_all(&root);
}

/// 索引损坏、模型指纹变化与重开复用：各自走重建或复用路径。
#[test]
fn persisted_vectors_are_reused_and_rebuilt_on_corruption_or_model_change() {
    let root = temp_root("reuse");
    let embedder = Arc::new(MockEmbedder::new("model-a"));
    let store = MemoryStore::open(&root).with_embedder(embedder.clone());
    let written = store
        .write(&[
            request("postgres schema notes", "project-context/general"),
            request("rust cargo workspace notes", "code-knowledge/general"),
        ])
        .expect("写入");
    let postgres_id = written[0].id.clone();
    assert!(vector_entry(&read_vector_index(&root), &postgres_id).is_some());

    // 重开同一作用域、同一模型：分块向量复用，只嵌入查询。
    embedder.clear_calls();
    let reopened_embedder = Arc::new(MockEmbedder::new("model-a"));
    let reopened = MemoryStore::open(&root).with_embedder(reopened_embedder.clone());
    let results = reopened
        .search("relational plan", &[], 5)
        .expect("重开后检索");
    assert!(results.iter().any(|result| result.id == postgres_id));
    let texts = reopened_embedder.embedded_texts();
    assert_eq!(texts, vec!["relational plan".to_string()]);

    // 索引损坏：重建整份索引而不是报错或返回空。
    let index_path = memory_vector_index_path(&root);
    std::fs::write(&index_path, "{ 这不是合法 JSON").expect("写坏索引");
    let corrupt_embedder = Arc::new(MockEmbedder::new("model-a"));
    let recovered = MemoryStore::open(&root).with_embedder(corrupt_embedder.clone());
    let results = recovered
        .search("relational plan", &[], 5)
        .expect("损坏后检索");
    assert!(results.iter().any(|result| result.id == postgres_id));
    let embedded = corrupt_embedder.embedded_texts();
    assert!(
        embedded
            .iter()
            .any(|text| text.contains("postgres schema notes")),
        "损坏后应重新嵌入正文分块：{embedded:?}"
    );
    assert!(read_vector_index(&root)["entries"].is_array());

    // 模型指纹变化：旧向量全部作废并重建。
    let changed_embedder = Arc::new(MockEmbedder::new("model-b"));
    let changed = MemoryStore::open(&root).with_embedder(changed_embedder.clone());
    let results = changed
        .search("relational plan", &[], 5)
        .expect("换模型检索");
    assert!(results.iter().any(|result| result.id == postgres_id));
    let embedded = changed_embedder.embedded_texts();
    assert!(embedded
        .iter()
        .any(|text| text.contains("postgres schema notes")));
    let index = read_vector_index(&root);
    assert_eq!(index["fingerprint"], "model-b");
    assert!(index["entries"]
        .as_array()
        .is_some_and(|entries| entries.iter().all(|entry| entry["id"].is_string())));

    let _ = std::fs::remove_dir_all(&root);
}

/// 禁用/服务不可用保留本地回退；重新启用后自动补齐停用期间的变更。
#[test]
fn disabled_or_unavailable_service_falls_back_and_re_enable_reconciles() {
    let root = temp_root("fallback");
    let plain = MemoryStore::open(&root);
    let existing = plain
        .write(&[request("postgres old body", "project-context/general")])
        .expect("写已有记忆");
    let id = existing[0].id.clone();

    let failing = Arc::new(MockEmbedder::new("model-a"));
    failing.fail_all.store(true, Ordering::SeqCst);
    let degraded = MemoryStore::open(&root).with_embedder(failing.clone());
    let written = degraded
        .write(&[request(
            "postgres new body while service down",
            "project-context/general",
        )])
        .expect("服务不可用时写入仍应成功");
    let new_id = written[0].id.clone();
    let searched = degraded
        .search("postgres", &[], 10)
        .expect("服务不可用时走本地回退");
    assert!(searched.iter().any(|result| result.id == id));
    assert!(searched.iter().any(|result| result.id == new_id));
    let read = degraded
        .read(&[Value::String(new_id.clone())])
        .expect("服务不可用读取回退文件");
    assert_eq!(back_content(&read), written[0].content);

    // 停用期间的普通写路径修改旧记忆。
    let updated = plain
        .write(&[request("postgres old body v2", "project-context/general")])
        .expect("停用期间更新");
    assert_eq!(updated[0].id, id);

    // 重新启用（服务恢复）：自动重建缺失/变化条目，不返回旧正文。
    let recovered_embedder = Arc::new(MockEmbedder::new("model-a"));
    let recovered = MemoryStore::open(&root).with_embedder(recovered_embedder.clone());
    let read = recovered
        .read(&[Value::String(id.clone())])
        .expect("重新读取");
    assert!(back_content(&read).contains("v2"));
    let index = read_vector_index(&root);
    assert!(vector_entry(&index, &id).is_some());
    assert!(vector_entry(&index, &new_id).is_some());
    assert!(vector_entry(&index, &id).expect("条目")["content"]
        .as_str()
        .unwrap_or("")
        .contains("v2"));

    let _ = std::fs::remove_dir_all(&root);
}

/// 语义检索保留目录过滤与数量上限；目录内低相似度条目仍可被目录限定召回。
#[test]
fn semantic_search_applies_directory_filter_and_result_limit() {
    let root = temp_root("filter");
    let embedder = Arc::new(MockEmbedder::new("model-a"));
    let store = MemoryStore::open(&root).with_embedder(embedder);
    let project = store
        .write(&[request("postgres project note", "project-context/general")])
        .expect("写项目记忆")[0]
        .id
        .clone();
    let code = store
        .write(&[request("rust cargo note", "code-knowledge/general")])
        .expect("写代码记忆")[0]
        .id
        .clone();

    let filtered = store
        .search("relational", &[json!("project-context")], 5)
        .expect("目录过滤检索");
    assert_eq!(filtered.len(), 1, "{filtered:?}");
    assert_eq!(filtered[0].id, project);

    let other_directory = store
        .search("relational", &[json!("code-knowledge")], 5)
        .expect("另一目录检索");
    assert_eq!(other_directory.len(), 1, "{other_directory:?}");
    assert_eq!(other_directory[0].id, code);

    let limited = store.search("relational", &[], 1).expect("数量限制检索");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].id, project, "全库召回应按最高语义相似度排序");

    let _ = std::fs::remove_dir_all(&root);
}

/// 并发读写不应损坏向量索引，也不应返回已删除记录。
#[test]
fn concurrent_searches_and_writes_keep_index_consistent() {
    let root = temp_root("concurrent");
    let embedder = Arc::new(MockEmbedder::new("model-a"));
    let store = Arc::new(MemoryStore::open(&root).with_embedder(embedder));
    let written = store
        .write(&[request("postgres shared note", "project-context/general")])
        .expect("写入");
    let id = written[0].id.clone();

    let mut handles = Vec::new();
    for _ in 0..4 {
        let store = Arc::clone(&store);
        let id = id.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..8 {
                let results = store.search("relational", &[], 5).expect("并发检索");
                assert!(results.iter().any(|result| result.id == id));
            }
        }));
    }
    {
        let store = Arc::clone(&store);
        let root_for_writer = root.clone();
        handles.push(std::thread::spawn(move || {
            store
                .write(&[request(
                    "postgres shared note v2",
                    "project-context/general",
                )])
                .expect("并发更新");
            let index = read_vector_index(&root_for_writer);
            assert!(entries_are_valid(&index));
        }));
    }
    for handle in handles {
        handle.join().expect("线程不应 panic");
    }
    let index = read_vector_index(&root);
    assert!(entries_are_valid(&index));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn failed_writes_expiry_and_clear_leave_no_vector_bodies() {
    let root = temp_root("cleanup");
    let embedder = Arc::new(MockEmbedder::new("model"));
    let store = MemoryStore::open(&root).with_embedder(embedder.clone());
    let note = request("postgres cleanup", "project-context/general");
    let blocked = root.join("project-context");
    std::fs::write(&blocked, "occupied").unwrap();
    assert!(store.write(std::slice::from_ref(&note)).is_err());
    assert!(!store.vector_index_path().exists());
    assert!(embedder.embedded_texts().is_empty());
    std::fs::remove_file(blocked).unwrap();
    store.write(std::slice::from_ref(&note)).unwrap();
    assert_eq!(store.clean_expired_memories_with(0.0).unwrap().len(), 1);
    assert_eq!(read_vector_index(&root)["entries"], json!([]));
    store.write(&[note]).unwrap();
    assert_eq!(store.clear_all().unwrap().len(), 1);
    assert!(!store.vector_index_path().exists());
    assert!(store.search("relational", &[], 5).unwrap().is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

fn entries_are_valid(index: &Value) -> bool {
    index["entries"].as_array().is_some_and(|entries| {
        entries.iter().all(|entry| {
            entry["id"].is_string()
                && entry["content"].is_string()
                && entry["chunks"]
                    .as_array()
                    .is_some_and(|chunks| !chunks.is_empty())
        })
    })
}
