//! 记忆工具执行体：统一的 `memory` 工具按 `action` 分发到五个动作，按 `scope` 解析三处记忆存储，
//! 再交给 `omnicrawl-session` 的存储层。
//!
//! 语义基准是 `omnicrawl/agent/toolkit/memory_tools.py`（四个工具的参数与结果适配）与
//! `omnicrawl/agent/controllers/tools/implementations.py` 的
//! `_require_memory_store_for_arguments`（作用域路由与「未启用」文案）。

use std::path::PathBuf;
use std::sync::Arc;

use omnicrawl_controllers::json::{python_dumps, python_number_text};
use omnicrawl_controllers::memory::{
    project_memory_root, session_memory_root, user_data_root, user_memory_root,
    DEFAULT_MEMORY_DIRECTORY,
};
use omnicrawl_controllers::tool_args::{
    read_limited_int, read_optional_string_list, read_required_string_list,
};
use omnicrawl_controllers::tool_impl::{
    memory_store_missing_error, parse_memory_scope, MemoryScope,
};
use omnicrawl_session::memory_store::{
    MemoryRecord, MemorySearchResult, MemoryStore, MemoryWriteRequest,
};
use serde_json::{json, Map, Value};

use super::decision_search::{apply_order, RERANK_POOL_LIMIT};
use super::error::{ToolError, ToolOutcome};
use crate::embedding_client::{rerank_scores, EmbeddingOptions};
use crate::memory_embedding::StoreMemoryEmbedder;

/// 三个作用域各自的开关与目录；会话级还需要当前会话 ID。
#[derive(Debug, Clone, Default)]
pub struct MemoryOptions {
    pub workspace_root: PathBuf,
    pub home: PathBuf,
    /// 项目级记忆目录（相对路径以工作区为基准），空串时用默认目录。
    pub project_directory: String,
    pub project_enabled: bool,
    pub user_enabled: bool,
    pub session_id: Option<String>,
    pub session_enabled: bool,
    /// 向量召回（`config.toml` 的 `[memory_embedding]`）；未启用时只用本地规则打分。
    pub embedding: Arc<EmbeddingOptions>,
}

impl MemoryOptions {
    pub(super) fn prepare_vectors(&self, session_only: bool) {
        if !self.embedding.active() || self.embedding.cooling_down() {
            return;
        }
        let options = self.clone();
        let _ = std::thread::Builder::new().name("memory-index".into()).spawn(move || {
            for scope in [MemoryScope::Project, MemoryScope::User, MemoryScope::Session] {
                if session_only && !matches!(scope, MemoryScope::Session) {
                    continue;
                }
                if let Ok(store) = options.store(scope) {
                    store.prepare_vectors();
                }
            }
        });
    }
    /// 解析某个作用域的存储；该作用域未启用时返回「未启用」错误。
    pub fn store(&self, scope: MemoryScope) -> Result<MemoryStore, ToolError> {
        let root = match scope {
            MemoryScope::Project => {
                if !self.project_enabled {
                    return Err(disabled_error(scope));
                }
                let directory = if self.project_directory.trim().is_empty() {
                    DEFAULT_MEMORY_DIRECTORY.to_string()
                } else {
                    self.project_directory.clone()
                };
                project_memory_root(&self.workspace_root, &directory)
                    .map_err(|error| ToolError::new(error.message().to_string()))?
            }
            MemoryScope::User => {
                if !self.user_enabled {
                    return Err(disabled_error(scope));
                }
                user_memory_root(&user_data_root(&self.home_path()))
            }
            MemoryScope::Session => {
                let session_id = match self.session_id.as_deref() {
                    Some(session_id) if self.session_enabled => session_id,
                    _ => return Err(disabled_error(scope)),
                };
                session_memory_root(&user_data_root(&self.home_path()), session_id)
                    .map_err(|error| ToolError::new(error.message().to_string()))?
            }
        };
        let mut store = MemoryStore::open(root);
        if self.embedding.active() {
            if let Some(channel) = self.embedding.channel.clone() {
                store = store.with_embedder(Arc::new(StoreMemoryEmbedder::new(
                    Arc::clone(&self.embedding),
                    channel,
                )));
            }
        }
        Ok(store)
    }

    fn home_path(&self) -> PathBuf {
        if self.home.as_os_str().is_empty() {
            default_home()
        } else {
            self.home.clone()
        }
    }
}

/// 用户主目录（与内核 `omnicrawl-controllers::workspace` 的解析同序）。
pub fn default_home() -> PathBuf {
    for name in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(name) {
            if !value.trim().is_empty() {
                return PathBuf::from(value);
            }
        }
    }
    PathBuf::from(".")
}

fn disabled_error(scope: MemoryScope) -> ToolError {
    ToolError::new(memory_store_missing_error(scope).message().to_string())
}

fn store_error(error: omnicrawl_session::SessionStoreError) -> ToolError {
    ToolError::new(error.message().to_string())
}

fn scope_for(arguments: &Map<String, Value>) -> Result<MemoryScope, ToolError> {
    parse_memory_scope(arguments.get("scope"))
        .map_err(|error| ToolError::new(error.message().to_string()))
}

fn text_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => if *flag { "True" } else { "False" }.to_string(),
        Value::Number(_) => python_number_text(value),
        _ => String::new(),
    }
}

fn argument_text(arguments: &Map<String, Value>, key: &str) -> String {
    match arguments.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(value) => text_value(value).trim().to_string(),
    }
}

fn memory_ids(arguments: &Map<String, Value>) -> Result<Vec<Value>, ToolError> {
    let ids = read_required_string_list(arguments, "memory_ids");
    if ids.is_empty() {
        return Err(ToolError::new("memory_ids 不能为空。"));
    }
    Ok(ids.into_iter().map(Value::String).collect())
}

fn search_result_value(result: &MemorySearchResult) -> Value {
    json!({
        "id": result.id,
        "summary": result.summary,
        "storage_directory": result.storage_directory,
        "related_directories": result.related_directories,
        "timestamp": MemoryStore::render_timestamp(result.timestamp),
    })
}

/// 送进重排的候选描述：只带判断相关度所需的三项，不含正文。
fn rerank_candidate_text(result: &MemorySearchResult) -> String {
    let mut parts = vec![result.summary.clone()];
    if !result.storage_directory.trim().is_empty() {
        parts.push(format!("存储目录：{}", result.storage_directory));
    }
    if !result.related_directories.is_empty() {
        parts.push(format!(
            "关联目录：{}",
            result.related_directories.join("、")
        ));
    }
    parts.join("\n")
}

fn record_value(record: &MemoryRecord) -> Value {
    json!({
        "id": record.id,
        "timestamp": MemoryStore::render_timestamp(record.timestamp),
        "related_directories": record.related_directories,
        "content": record.content,
    })
}

/// 合并后的 `memory` 工具支持的 action。
pub const MEMORY_ACTIONS: [&str; 5] = ["search", "read", "expand_related", "write", "delete"];

/// `memory` 工具入口：按 `action` 分发到五个动作实现。
pub fn memory_dispatch(options: &MemoryOptions, arguments: &Map<String, Value>) -> ToolOutcome {
    let action = argument_text(arguments, "action");
    match action.as_str() {
        "search" => memory_search(options, arguments),
        "read" => memory_read(options, arguments),
        "expand_related" => memory_expand_related(options, arguments),
        "write" => memory_write(options, arguments),
        "delete" => memory_delete(options, arguments),
        _ => Err(ToolError::new(format!(
            "memory 需要 action：{}；收到：{}。",
            MEMORY_ACTIONS.join("、"),
            if action.is_empty() {
                "（缺失）".to_string()
            } else {
                action
            }
        ))),
    }
}

pub fn memory_search(options: &MemoryOptions, arguments: &Map<String, Value>) -> ToolOutcome {
    let scope = scope_for(arguments)?;
    let store = options.store(scope)?;
    let query = argument_text(arguments, "query");
    if query.is_empty() {
        return Err(ToolError::new("query 不能为空。"));
    }
    let candidates: Vec<Value> = read_optional_string_list(arguments, "candidate_directories")
        .unwrap_or_default()
        .into_iter()
        .map(Value::String)
        .collect();
    let max_results = read_limited_int(arguments, "max_results", 5, 20) as u32;
    let pool = if options.embedding.rerank_active() {
        max_results.max(RERANK_POOL_LIMIT as u32)
    } else {
        max_results
    };
    let mut ranked = store.search(&query, &candidates, pool).map_err(store_error)?;

    // 第二阶段：重排序模型对召回出的候选逐条打分，把最相关的排到最前面。
    if options.embedding.rerank_active() && !options.embedding.rerank_cooling_down() {
        let texts: Vec<String> = ranked.iter().map(rerank_candidate_text).collect();
        if let Some(scored) = rerank_scores(options.embedding.as_ref(), &query, &texts) {
            let order: Vec<usize> = scored.into_iter().map(|(index, _)| index).collect();
            ranked = apply_order(ranked, &order);
        }
    }
    let mut results = ranked;
    results.truncate(max_results as usize);
    Ok(python_dumps(
        &Value::Array(results.iter().map(search_result_value).collect()),
        2,
    ))
}

pub fn memory_read(options: &MemoryOptions, arguments: &Map<String, Value>) -> ToolOutcome {
    let scope = scope_for(arguments)?;
    let store = options.store(scope)?;
    let ids = memory_ids(arguments)?;
    let records = store.read(&ids).map_err(store_error)?;
    Ok(python_dumps(
        &Value::Array(records.iter().map(record_value).collect()),
        2,
    ))
}

pub fn memory_expand_related(
    options: &MemoryOptions,
    arguments: &Map<String, Value>,
) -> ToolOutcome {
    let scope = scope_for(arguments)?;
    let store = options.store(scope)?;
    let ids = memory_ids(arguments)?;
    let max_depth = read_limited_int(arguments, "max_depth", 1, 3) as u32;
    let max_results = read_limited_int(arguments, "max_results", 5, 20) as u32;
    let results = store
        .expand_related(&ids, max_depth, max_results)
        .map_err(store_error)?;
    Ok(python_dumps(
        &Value::Array(results.iter().map(search_result_value).collect()),
        2,
    ))
}

/// 删除长期记忆：按 id 删文件并摘除索引条目。
///
/// 删除过后 `memory_search` / `memory_read` 都不再返回它。`deleted` 只含真正删掉的 id：
/// 已经不存在或不属于该作用域的 id 会被静默跳过（见 `deleted_count`），便于模型重试。
pub fn memory_delete(options: &MemoryOptions, arguments: &Map<String, Value>) -> ToolOutcome {
    let scope = scope_for(arguments)?;
    let store = options.store(scope)?;
    let ids = memory_ids(arguments)?;
    let deleted = store.delete(&ids).map_err(store_error)?;
    Ok(python_dumps(
        &json!({
            "scope": scope.as_str(),
            "requested_count": ids.len(),
            "deleted": deleted,
            "deleted_count": deleted.len(),
        }),
        2,
    ))
}

pub fn memory_write(options: &MemoryOptions, arguments: &Map<String, Value>) -> ToolOutcome {
    let scope = scope_for(arguments)?;
    // Python 侧先解析作用域存储、再进工具函数校验参数，未启用作用域要优先报错。
    let store = options.store(scope)?;
    let Some(Value::Array(items)) = arguments.get("memories") else {
        return Err(ToolError::new("memories 必须是非空列表。"));
    };
    if items.is_empty() {
        return Err(ToolError::new("memories 必须是非空列表。"));
    }

    let mut requests: Vec<MemoryWriteRequest> = Vec::new();
    for (index, raw_memory) in items.iter().enumerate() {
        let number = index + 1;
        let Some(memory) = raw_memory.as_object() else {
            return Err(ToolError::new(format!(
                "第 {number} 条记忆必须是 JSON 对象。"
            )));
        };
        let content = match memory.get("content") {
            None | Some(Value::Null) => String::new(),
            Some(value) => text_value(value).trim().to_string(),
        };
        if content.is_empty() {
            return Err(ToolError::new(format!(
                "第 {number} 条记忆 content 不能为空。"
            )));
        }
        let related_directories = match memory.get("related_directories") {
            None => Vec::new(),
            Some(Value::Array(entries)) => {
                if !entries.iter().all(Value::is_string) {
                    return Err(ToolError::new(format!(
                        "第 {number} 条记忆 related_directories 必须是字符串列表。"
                    )));
                }
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            }
            Some(_) => {
                return Err(ToolError::new(format!(
                    "第 {number} 条记忆 related_directories 必须是字符串列表。"
                )))
            }
        };
        requests.push(MemoryWriteRequest {
            content,
            related_directories,
            storage_directory: optional_string(memory, "storage_directory", number)?,
            source_event: optional_string(memory, "source_event", number)?,
            supersedes: match memory.get("supersedes") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(entries)) => {
                    if !entries.iter().all(Value::is_string) {
                        return Err(ToolError::new(format!(
                            "第 {number} 条记忆 supersedes 必须是字符串列表。"
                        )));
                    }
                    entries
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string)
                        .collect()
                }
                Some(_) => {
                    return Err(ToolError::new(format!(
                        "第 {number} 条记忆 supersedes 必须是字符串列表。"
                    )))
                }
            },
        });
    }

    let records = store.write(&requests).map_err(store_error)?;
    Ok(python_dumps(
        &Value::Array(records.iter().map(record_value).collect()),
        2,
    ))
}

fn optional_string(
    memory: &Map<String, Value>,
    key: &str,
    number: usize,
) -> Result<Option<String>, ToolError> {
    match memory.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ToolError::new(format!(
            "第 {number} 条记忆 {key} 必须是字符串或 null。"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn options(name: &str) -> (MemoryOptions, PathBuf) {
        let root = std::env::temp_dir().join(format!("omnicrawl-tui-memory-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        let options = MemoryOptions {
            workspace_root: root.clone(),
            home: root.join("home"),
            project_directory: ".omnicrawl/.oclmemory".to_string(),
            project_enabled: true,
            user_enabled: true,
            session_id: Some("session-1".to_string()),
            session_enabled: true,
            ..MemoryOptions::default()
        };
        (options, root)
    }

    #[test]
    fn disabled_scopes_report_their_own_message() {
        let options = MemoryOptions::default();
        let error = memory_search(&options, &arguments(json!({"query": "x", "reason": "y"})))
            .expect_err("默认配置下项目级记忆未启用");
        assert_eq!(error.message, "project 级记忆系统未启用。");
    }

    #[test]
    fn scope_is_resolved_before_arguments_are_validated() {
        let options = MemoryOptions::default();
        for (tool, payload) in [
            ("write", json!({"memories": []})),
            ("read", json!({"memory_ids": []})),
            ("expand", json!({"memory_ids": []})),
            ("search", json!({"query": "", "reason": ""})),
        ] {
            let outcome = match tool {
                "write" => memory_write(&options, &arguments(payload)),
                "read" => memory_read(&options, &arguments(payload)),
                "expand" => memory_expand_related(&options, &arguments(payload)),
                _ => memory_search(&options, &arguments(payload)),
            };
            let error = outcome.expect_err("未启用作用域应当优先报错");
            assert_eq!(error.message, "project 级记忆系统未启用。", "{tool}");
        }
    }

    #[test]
    fn invalid_scope_is_rejected_with_its_value() {
        let (options, _root) = options("scope");
        let error = memory_read(
            &options,
            &arguments(json!({"scope": "team", "memory_ids": ["m1"]})),
        )
        .expect_err("非法作用域应当被拒绝");
        assert_eq!(
            error.message,
            "scope 仅支持 project、session、user；收到：team。"
        );
    }

    #[test]
    fn write_then_search_round_trips_through_the_store() {
        let (options, _root) = options("round-trip");
        let written = memory_write(
            &options,
            &arguments(json!({
                "memories": [{
                    "content": "Rust 客户端需要独立执行工具。",
                    "related_directories": ["rust/crates"],
                }],
            })),
        )
        .expect("写入应当成功");
        let records: Value = serde_json::from_str(&written).expect("结果是 JSON");
        assert_eq!(records.as_array().map(Vec::len), Some(1));
        assert_eq!(records[0]["related_directories"][0], "rust/crates");

        let found = memory_search(
            &options,
            &arguments(json!({
                "query": "Rust 客户端",
                "reason": "继续实现工具",
                "candidate_directories": ["rust/crates"],
            })),
        )
        .expect("搜索应当成功");
        let results: Value = serde_json::from_str(&found).expect("结果是 JSON");
        assert!(
            results
                .as_array()
                .map(|items| !items.is_empty())
                .unwrap_or(false),
            "{found}"
        );
    }

    #[test]
    fn write_validates_each_memory_shape() {
        let (options, _root) = options("validate");
        let error = memory_write(&options, &arguments(json!({"memories": []})))
            .expect_err("空列表应当被拒绝");
        assert_eq!(error.message, "memories 必须是非空列表。");

        let error = memory_write(
            &options,
            &arguments(json!({"memories": [{"related_directories": ["a"]}]})),
        )
        .expect_err("缺 content 应当被拒绝");
        assert_eq!(error.message, "第 1 条记忆 content 不能为空。");

        let error = memory_write(
            &options,
            &arguments(json!({"memories": [{"content": "x", "related_directories": null}]})),
        )
        .expect_err("null 关联目录应当被拒绝");
        assert_eq!(
            error.message,
            "第 1 条记忆 related_directories 必须是字符串列表。"
        );

        let error = memory_write(
            &options,
            &arguments(json!({"memories": [{"content": "x", "source_event": 7}]})),
        )
        .expect_err("非字符串来源事件应当被拒绝");
        assert_eq!(
            error.message,
            "第 1 条记忆 source_event 必须是字符串或 null。"
        );
    }

    /// 删除记忆：文件与索引一起消失，之后 search / read 都不再命中。
    #[test]
    fn deleting_a_memory_removes_it_from_the_index() {
        let (options, _root) = options("delete");
        memory_write(
            &options,
            &arguments(json!({"memories": [{"content": "待删记忆：内核检索"}]})),
        )
        .expect("写入应当成功");
        let found = memory_search(
            &options,
            &arguments(json!({"query": "待删记忆", "reason": "取 id"})),
        )
        .expect("检索应当成功");
        let hits: Value = serde_json::from_str(&found).expect("结果是 JSON");
        let id = hits[0]["id"].as_str().expect("有 id").to_string();

        let output =
            memory_delete(&options, &arguments(json!({"memory_ids": [id]}))).expect("删除应当成功");
        let parsed: Value = serde_json::from_str(&output).expect("结果是 JSON");
        assert_eq!(parsed["deleted_count"], 1, "{output}");
        assert_eq!(parsed["deleted"][0].as_str(), Some(id.as_str()), "{output}");
        assert_eq!(parsed["scope"], "project", "{output}");

        let after = memory_search(
            &options,
            &arguments(json!({"query": "待删记忆", "reason": "确认已删"})),
        )
        .expect("检索应当成功");
        let remaining: Value = serde_json::from_str(&after).expect("结果是 JSON");
        assert!(
            remaining.as_array().is_none_or(|items| !items
                .iter()
                .any(|item| item["id"].as_str() == Some(id.as_str()))),
            "删除后不该再命中：{after}"
        );
        let read =
            memory_read(&options, &arguments(json!({"memory_ids": [id]}))).expect("读取不报错");
        assert_eq!(read.trim(), "[]", "删除后按 id 读不到：{read}");
    }

    /// 已不存在的 id 静默跳过：删除可重复执行，重试不该失败。
    #[test]
    fn deleting_an_unknown_id_reports_zero_deleted() {
        let (options, _root) = options("delete-unknown");
        let output = memory_delete(
            &options,
            &arguments(json!({"memory_ids": ["20200101-000000"]})),
        )
        .expect("删除未知 id 不算错误");
        let parsed: Value = serde_json::from_str(&output).expect("结果是 JSON");
        assert_eq!(parsed["deleted_count"], 0, "{output}");
        assert_eq!(parsed["requested_count"], 1, "{output}");
    }

    /// 空列表与未启用作用域的错误口径与其它记忆工具一致。
    #[test]
    fn deleting_validates_scope_and_ids() {
        let disabled = MemoryOptions::default();
        let error = memory_delete(&disabled, &arguments(json!({"memory_ids": ["m1"]})))
            .expect_err("未启用作用域应当优先报错");
        assert_eq!(error.message, "project 级记忆系统未启用。");

        let (enabled, _root) = options("delete-empty");
        let error = memory_delete(&enabled, &arguments(json!({"memory_ids": []})))
            .expect_err("空列表应当被拒绝");
        assert_eq!(error.message, "memory_ids 不能为空。");
    }

    struct StubEmbeddingClient {
        calls: std::sync::Mutex<Vec<Vec<String>>>,
        fail: std::sync::atomic::AtomicBool,
    }

    impl StubEmbeddingClient {
        fn new() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
                fail: std::sync::atomic::AtomicBool::new(false),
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
    }

    fn stub_vector_for(text: &str) -> Vec<f32> {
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

    impl crate::embedding_client::EmbeddingClient for StubEmbeddingClient {
        fn embed(
            &self,
            _channel: &crate::embedding_client::EmbeddingChannel,
            inputs: &[String],
        ) -> Result<Vec<Vec<f32>>, String> {
            self.calls
                .lock()
                .expect("调用记录未毒化")
                .push(inputs.to_vec());
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("桩：向量服务不可用".to_string());
            }
            Ok(inputs.iter().map(|text| stub_vector_for(text)).collect())
        }
    }

    fn embedding_options(name: &str) -> (MemoryOptions, PathBuf, Arc<StubEmbeddingClient>) {
        let (mut options, root) = options(name);
        let client = Arc::new(StubEmbeddingClient::new());
        options.embedding = Arc::new(EmbeddingOptions {
            enabled: true,
            channel: Some(crate::embedding_client::EmbeddingChannel {
                model: "stub-embedding".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "stub-key".to_string(),
                dimensions: 4,
                batch_size: 4,
                timeout_seconds: 5,
            }),
            client: client.clone(),
            ..EmbeddingOptions::default()
        });
        (options, root, client)
    }

    #[test]
    fn enabling_embeddings_indexes_existing_scopes_before_search() {
        let (options, root, client) = embedding_options("vector-prewarm");
        let plain = MemoryOptions { embedding: Arc::default(), ..options.clone() };
        let mut paths = Vec::new();
        for scope in [MemoryScope::Project, MemoryScope::User, MemoryScope::Session] {
            memory_write(&plain, &arguments(json!({
                "scope": scope.as_str(), "memories": [{"content": format!("postgres {}", scope.as_str())}]
            }))).unwrap();
            let path = plain.store(scope).unwrap().vector_index_path();
            assert!(!path.exists());
            paths.push(path);
        }
        options.prepare_vectors(false);
        let start = std::time::Instant::now();
        while !paths.iter().all(|path| path.is_file()) {
            assert!(start.elapsed().as_secs() < 5, "未完成后台建库");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(client.embedded_texts().len(), 3);
        client.clear_calls();
        let found = memory_search(&options, &arguments(json!({"query": "relational"}))).unwrap();
        let results: Value = serde_json::from_str(&found).unwrap();
        assert_eq!(results.as_array().unwrap().len(), 1);
        assert_eq!(results[0]["summary"], "postgres project");
        assert_eq!(client.embedded_texts(), ["relational"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn vector_search_recalls_semantic_body_hit_and_reuses_persisted_chunks() {
        let (options, _root, client) = embedding_options("vector-search");
        let target = memory_write(
            &options,
            &arguments(json!({
                "memories": [{
                    "content": "PostgreSQL schema migration uses foreign keys.",
                    "related_directories": ["project-context/general"],
                }],
            })),
        )
        .expect("写目标记忆");
        let target: Value = serde_json::from_str(&target).expect("JSON");
        let target_id = target[0]["id"].as_str().expect("id").to_string();
        memory_write(
            &options,
            &arguments(json!({
                "memories": [{
                    "content": "数据仓库验收：CSS flexbox 布局检查。",
                    "related_directories": ["project-context/general"],
                }],
            })),
        )
        .expect("写干扰记忆");

        // 写入阶段已同步分块向量；搜索阶段只应嵌入查询本身，不为候选摘要重新嵌入。
        client.clear_calls();
        let found = memory_search(
            &options,
            &arguments(json!({
                "query": "relational 数据仓库",
                "max_results": 1,
            })),
        )
        .expect("语义搜索");
        let results: Value = serde_json::from_str(&found).expect("JSON");
        assert_eq!(results.as_array().map(Vec::len), Some(1), "{found}");
        assert_eq!(
            results[0]["id"].as_str(),
            Some(target_id.as_str()),
            "{found}"
        );
        assert_eq!(
            client.embedded_texts(),
            vec!["relational 数据仓库".to_string()],
            "搜索只能嵌入查询，不能重嵌已存分块或候选摘要"
        );

        // 读取优先向量库正文且不重新嵌入。
        client.clear_calls();
        let read = memory_read(&options, &arguments(json!({"memory_ids": [target_id]})))
            .expect("读取记忆");
        let records: Value = serde_json::from_str(&read).expect("JSON");
        assert_eq!(
            records[0]["content"],
            "PostgreSQL schema migration uses foreign keys."
        );
        assert!(
            client.embedded_texts().is_empty(),
            "读取不应重新嵌入：{:?}",
            client.embedded_texts()
        );
    }

    /// 重排桩（[memory_rerank]）：倒序返回下标，并记录收到的文档数。
    struct StubEmbeddingRerank {
        seen: std::sync::Mutex<Vec<usize>>,
    }

    impl crate::embedding_client::RerankClient for StubEmbeddingRerank {
        fn rerank(
            &self,
            _channel: &crate::embedding_client::RerankChannel,
            _query: &str,
            documents: &[String],
        ) -> Result<Vec<(usize, f32)>, String> {
            self.seen.lock().expect("记录未毒化").push(documents.len());
            Ok((0..documents.len())
                .rev()
                .map(|index| (index, index as f32 * 0.1))
                .collect())
        }
    }

    #[test]
    fn vector_search_preserves_rerank_and_max_results() {
        let (mut options, _root, _client) = embedding_options("vector-rerank");
        for content in [
            "postgres alpha design notes",
            "postgres beta rollout checklist",
        ] {
            memory_write(
                &options,
                &arguments(json!({"memories": [{"content": content}]})),
            )
            .expect("写入");
        }
        let baseline = memory_search(
            &options,
            &arguments(json!({"query": "relational plan", "max_results": 2})),
        )
        .expect("基准语义搜索");
        let baseline: Value = serde_json::from_str(&baseline).expect("JSON");
        let baseline_ids: Vec<String> = baseline
            .as_array()
            .expect("数组")
            .iter()
            .map(|item| item["id"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(baseline_ids.len(), 2, "{baseline}");

        let stub = Arc::new(StubEmbeddingRerank {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        options.embedding = Arc::new(EmbeddingOptions {
            rerank_enabled: true,
            rerank_channel: Some(crate::embedding_client::RerankChannel {
                model: "stub-rerank".to_string(),
                base_url: "https://example.invalid/v1".to_string(),
                api_key: "stub-key".to_string(),
                timeout_seconds: 5,
            }),
            rerank_client: stub.clone(),
            ..options.embedding.as_ref().clone()
        });
        let found = memory_search(
            &options,
            &arguments(json!({
                "query": "relational plan",
                "max_results": 1,
            })),
        )
        .expect("重排后的语义搜索");
        let results: Value = serde_json::from_str(&found).expect("JSON");
        assert_eq!(results.as_array().map(Vec::len), Some(1), "{found}");
        assert_eq!(
            results[0]["id"].as_str(),
            Some(baseline_ids[1].as_str()),
            "重排顺序应当覆盖语义默认顺序，且条数受 max_results 限制：{found}"
        );
        assert_eq!(stub.seen.lock().expect("记录未毒化").as_slice(), [2]);
    }

    #[test]
    fn vector_failure_falls_back_to_local_search_and_read() {
        let (options, _root, client) = embedding_options("vector-failure");
        client.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let written = memory_write(
            &options,
            &arguments(json!({
                "memories": [{"content": "postgres 本地回退记忆"}],
            })),
        )
        .expect("向量服务不可用时写入仍应成功");
        let written: Value = serde_json::from_str(&written).expect("JSON");
        let id = written[0]["id"].as_str().expect("id").to_string();
        let found = memory_search(
            &options,
            &arguments(json!({"query": "本地回退", "max_results": 3})),
        )
        .expect("回退本地检索");
        let results: Value = serde_json::from_str(&found).expect("JSON");
        assert_eq!(results.as_array().map(Vec::len), Some(1), "{found}");
        assert_eq!(results[0]["id"].as_str(), Some(id.as_str()));
        let read =
            memory_read(&options, &arguments(json!({"memory_ids": [id]}))).expect("回退读取文件");
        let records: Value = serde_json::from_str(&read).expect("JSON");
        assert_eq!(records[0]["content"], "postgres 本地回退记忆");
    }
}
