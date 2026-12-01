//! 结构化清单的增删改：模型、渠道、向量、重排序、决策、TTS 服务商。
//!
//! 这几样不是 `config.toml` 的键值叶子，而是 `models.toml` / 各自清单里的「对象」：
//! 一条记录十来个字段、能新增能删除、还能指定「当前用哪一条」。设置页的通用配置栏
//! 只做单叶子写入（刻意如此），装不下这种形状，所以这里单独开一层：
//!
//! * [`Collection::fields`]：字段表，界面照着它画表单；
//! * [`load`]：读清单，每行按字段顺序给一串值（凭据脱敏成 `******`）；
//! * [`upsert`]：新增或改一条（`original` 为原键，改名也认）；
//! * [`remove`] / [`activate`]：删一条、把某条设成当前。
//!
//! 值一律以字符串进出：界面只管把输入框里的字交上来，解析、校验、写回由这里按
//! [`FieldKind`] 决定。凭据写回时若还是 `******`，表示「没改」，沿用原值。

use std::collections::BTreeMap;

use omnicrawl_protocol::Protocol;

use crate::core::runtime::{load_config_data, ConfigEnvironment};
use crate::error::ConfigError;
use crate::features::decision_model::{
    load_decision_model_configuration, save_decision_model_configuration, DecisionChannelConfig,
    DECISION_MODES,
};
use crate::features::embedding::{
    load_embedding_model_configuration, save_embedding_model_configuration, EmbeddingChannelConfig,
    RerankChannelConfig,
};
use crate::features::tts_cloud::{
    load_tts_api_configuration, load_tts_cloud_configuration, load_tts_deepseek_configuration,
    load_tts_gemini_configuration, save_tts_api_configuration, save_tts_cloud_configuration,
    save_tts_deepseek_configuration, save_tts_gemini_configuration, TtsCloudConfiguration,
    TTS_PROVIDERS,
};
use crate::models::channels::{
    default_channel, load_channel_configuration, save_channel_configuration, unique_channel_key,
};
use crate::models::llm::{load_llm_config, save_active_model_ref, ActiveModelRef};
use crate::models::model_store::{
    is_valid_model_key, load_model_store, save_model_store, CustomModelRecord, ModelStore,
};
use crate::toml::Table;
use crate::value::python_str;

/// 凭据占位符：界面读到的就是它，写回还是它就表示没改。
pub const MASKED: &str = "******";

/// 字段的类型（决定界面给输入框、开关还是下拉，以及写回时怎么解析）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    /// 凭据：读出来是 `******`。
    Secret,
    Bool,
    Int,
    Float,
    /// 取值域固定的下拉框。
    Choice(&'static [&'static str]),
}

/// 一个字段的说明。
#[derive(Clone, Copy, Debug)]
pub struct FieldSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: FieldKind,
    pub hint: &'static str,
}

/// 清单里的一个对象。
#[derive(Clone, Debug)]
pub struct EntityRow {
    /// 唯一键（TTS 用服务商名）。
    pub key: String,
    /// 分组（只有向量页用：嵌入 / 重排序）。
    pub group: &'static str,
    /// 界面上那一行的标题。
    pub title: String,
    /// 是不是「当前」那一条。
    pub active: bool,
    /// 与 `fields()` 同序的值。
    pub values: Vec<String>,
}

/// 一份清单。
#[derive(Clone, Debug)]
pub struct EntityView {
    pub rows: Vec<EntityRow>,
    /// 页面顶部的一行说明（「至少保留一条」之类的口径）。
    pub note: String,
}

/// 哪一份清单。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Collection {
    /// `models.toml` 里的自定义模型。
    Models,
    /// `config.toml` 的渠道 profile × `models.toml` 的模型条目。
    Channels,
    /// 向量（嵌入）渠道。
    Embeddings,
    /// 重排序渠道。
    Rerank,
    /// 决策渠道。
    Decisions,
    /// TTS 服务商参数（固定三家，不可增删）。
    Tts,
}

const PROVIDERS: [&str; 3] = ["openai", "anthropic", "gemini"];
const PROTOCOLS: [&str; 4] = [
    "openai_chat_completions",
    "openai_responses",
    "anthropic_messages",
    "gemini_generate_content",
];
const TTS_TRANSPORTS: [&str; 2] = ["websocket", "http"];
const TRI_STATE: [&str; 3] = ["", "true", "false"];

const MODEL_FIELDS: &[FieldSpec] = &[
    FieldSpec { key: "key", label: "键", kind: FieldKind::Text, hint: "models.toml 里的键，字母数字与 - _ ." },
    FieldSpec { key: "display_name", label: "显示名", kind: FieldKind::Text, hint: "会话里显示的名字" },
    FieldSpec { key: "profile", label: "渠道 profile", kind: FieldKind::Text, hint: "对应 llm.profiles 里的 id；填渠道键即可" },
    FieldSpec { key: "model_id", label: "模型 ID", kind: FieldKind::Text, hint: "发给服务端的 model 名" },
    FieldSpec { key: "protocol", label: "协议", kind: FieldKind::Choice(&PROTOCOLS), hint: "留空按 Provider 默认" },
    FieldSpec { key: "enabled", label: "启用", kind: FieldKind::Bool, hint: "" },
    FieldSpec { key: "aliases", label: "别名", kind: FieldKind::Text, hint: "逗号分隔" },
    FieldSpec { key: "description", label: "描述", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "context_window_tokens", label: "上下文窗口", kind: FieldKind::Int, hint: "0 表示不声明" },
    FieldSpec { key: "max_output_tokens", label: "最大输出", kind: FieldKind::Int, hint: "0 表示不声明" },
    FieldSpec { key: "temperature", label: "温度", kind: FieldKind::Float, hint: "留空表示不声明" },
    FieldSpec { key: "native_vision", label: "原生视觉", kind: FieldKind::Choice(&TRI_STATE), hint: "留空表示按能力判定" },
    FieldSpec { key: "sort_order", label: "排序", kind: FieldKind::Int, hint: "小的在前" },
];

const CHANNEL_FIELDS: &[FieldSpec] = &[
    FieldSpec { key: "key", label: "键", kind: FieldKind::Text, hint: "渠道 key，也是模型条目的键" },
    FieldSpec { key: "name", label: "名称", kind: FieldKind::Text, hint: "显示名" },
    FieldSpec { key: "profile_id", label: "Profile", kind: FieldKind::Text, hint: "留空与键相同" },
    FieldSpec { key: "provider", label: "Provider", kind: FieldKind::Choice(&PROVIDERS), hint: "" },
    FieldSpec { key: "protocol", label: "协议", kind: FieldKind::Choice(&PROTOCOLS), hint: "" },
    FieldSpec { key: "base_url", label: "接口地址", kind: FieldKind::Text, hint: "https://…" },
    FieldSpec { key: "api_key", label: "API Key", kind: FieldKind::Secret, hint: "只显示是否已配置" },
    FieldSpec { key: "model_id", label: "模型 ID", kind: FieldKind::Text, hint: "发给服务端的 model 名" },
    FieldSpec { key: "enabled", label: "启用", kind: FieldKind::Bool, hint: "" },
    FieldSpec { key: "user_agent", label: "User-Agent", kind: FieldKind::Text, hint: "留空用默认" },
];

const EMBEDDING_FIELDS: &[FieldSpec] = &[
    FieldSpec { key: "key", label: "键", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "name", label: "名称", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "base_url", label: "接口地址", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "api_key", label: "API Key", kind: FieldKind::Secret, hint: "" },
    FieldSpec { key: "model", label: "模型", kind: FieldKind::Text, hint: "如 text-embedding-3-small" },
    FieldSpec { key: "dimensions", label: "维度", kind: FieldKind::Int, hint: "0 表示由服务端决定" },
    FieldSpec { key: "batch_size", label: "批大小", kind: FieldKind::Int, hint: "单次最多几条文本" },
    FieldSpec { key: "timeout_seconds", label: "超时秒", kind: FieldKind::Int, hint: "" },
    FieldSpec { key: "enabled", label: "启用", kind: FieldKind::Bool, hint: "" },
];

const RERANK_FIELDS: &[FieldSpec] = &[
    FieldSpec { key: "key", label: "键", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "name", label: "名称", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "base_url", label: "接口地址", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "api_key", label: "API Key", kind: FieldKind::Secret, hint: "" },
    FieldSpec { key: "model", label: "模型", kind: FieldKind::Text, hint: "如 jina-reranker-v2" },
    FieldSpec { key: "timeout_seconds", label: "超时秒", kind: FieldKind::Int, hint: "" },
    FieldSpec { key: "enabled", label: "启用", kind: FieldKind::Bool, hint: "" },
];

const DECISION_FIELDS: &[FieldSpec] = &[
    FieldSpec { key: "key", label: "键", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "name", label: "名称", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "mode", label: "方式", kind: FieldKind::Choice(&DECISION_MODES), hint: "jev / onejev / chat_completions / cloudflare" },
    FieldSpec { key: "base_url", label: "接口地址", kind: FieldKind::Text, hint: "cloudflare 方式不用填" },
    FieldSpec { key: "account_id", label: "账户号", kind: FieldKind::Text, hint: "仅 Cloudflare Workers AI" },
    FieldSpec { key: "api_key", label: "API Key", kind: FieldKind::Secret, hint: "" },
    FieldSpec { key: "model", label: "模型", kind: FieldKind::Text, hint: "如 jev-latest" },
    FieldSpec { key: "retry_count", label: "重试次数", kind: FieldKind::Int, hint: "0 表示不重试" },
    FieldSpec { key: "enabled", label: "启用", kind: FieldKind::Bool, hint: "" },
];

const TTS_FIELDS: &[FieldSpec] = &[
    FieldSpec { key: "base_url", label: "接口地址", kind: FieldKind::Text, hint: "" },
    FieldSpec { key: "api_key", label: "API Key", kind: FieldKind::Secret, hint: "" },
    FieldSpec { key: "model", label: "模型", kind: FieldKind::Text, hint: "DeepSeek 没有这一项" },
    FieldSpec { key: "voice", label: "音色", kind: FieldKind::Text, hint: "OpenAI: alloy… / Gemini: Kore…" },
    FieldSpec { key: "instructions", label: "语气指令", kind: FieldKind::Text, hint: "留空不下发" },
    FieldSpec { key: "speed", label: "语速", kind: FieldKind::Float, hint: "仅 OpenAI，0.25~4" },
    FieldSpec { key: "transport", label: "传输", kind: FieldKind::Choice(&TTS_TRANSPORTS), hint: "仅 DeepSeek" },
    FieldSpec { key: "filter_markdown", label: "去掉 Markdown", kind: FieldKind::Bool, hint: "仅 DeepSeek" },
    FieldSpec { key: "timeout_seconds", label: "超时秒", kind: FieldKind::Int, hint: "" },
];

impl Collection {
    /// 从 URL / 协议里的名字解析。
    pub fn parse(name: &str) -> Option<Collection> {
        match name.trim() {
            "models" => Some(Collection::Models),
            "channels" => Some(Collection::Channels),
            "embeddings" => Some(Collection::Embeddings),
            "rerank" => Some(Collection::Rerank),
            "decisions" => Some(Collection::Decisions),
            "tts" => Some(Collection::Tts),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Collection::Models => "models",
            Collection::Channels => "channels",
            Collection::Embeddings => "embeddings",
            Collection::Rerank => "rerank",
            Collection::Decisions => "decisions",
            Collection::Tts => "tts",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Collection::Models => "模型",
            Collection::Channels => "渠道",
            Collection::Embeddings => "向量模型",
            Collection::Rerank => "重排序模型",
            Collection::Decisions => "决策模型",
            Collection::Tts => "TTS 渠道",
        }
    }

    pub fn fields(self) -> &'static [FieldSpec] {
        match self {
            Collection::Models => MODEL_FIELDS,
            Collection::Channels => CHANNEL_FIELDS,
            Collection::Embeddings => EMBEDDING_FIELDS,
            Collection::Rerank => RERANK_FIELDS,
            Collection::Decisions => DECISION_FIELDS,
            Collection::Tts => TTS_FIELDS,
        }
    }

    /// 能不能新增。
    pub fn allows_new(self) -> bool {
        !matches!(self, Collection::Tts)
    }

    /// 能不能删除。
    pub fn allows_delete(self) -> bool {
        !matches!(self, Collection::Tts)
    }
}

/// 读一份清单。
pub fn load(env: &ConfigEnvironment, collection: Collection) -> Result<EntityView, ConfigError> {
    match collection {
        Collection::Models => load_models(env),
        Collection::Channels => load_channels(env),
        Collection::Embeddings => load_embeddings(env),
        Collection::Rerank => load_rerank(env),
        Collection::Decisions => load_decisions(env),
        Collection::Tts => load_tts(env),
    }
}

/// 新增或改一条，返回最终的键。
pub fn upsert(
    env: &ConfigEnvironment,
    collection: Collection,
    original: Option<&str>,
    values: &BTreeMap<String, String>,
) -> Result<String, ConfigError> {
    match collection {
        Collection::Models => upsert_model(env, original, values),
        Collection::Channels => upsert_channel(env, original, values),
        Collection::Embeddings => upsert_embedding(env, original, values),
        Collection::Rerank => upsert_rerank(env, original, values),
        Collection::Decisions => upsert_decision(env, original, values),
        Collection::Tts => upsert_tts(env, original, values),
    }
}

/// 删一条。
pub fn remove(env: &ConfigEnvironment, collection: Collection, key: &str) -> Result<(), ConfigError> {
    match collection {
        Collection::Models => remove_model(env, key),
        Collection::Channels => remove_channel(env, key),
        Collection::Embeddings => remove_embedding(env, key),
        Collection::Rerank => remove_rerank(env, key),
        Collection::Decisions => remove_decision(env, key),
        Collection::Tts => Err(ConfigError::new("TTS 服务商是固定的三家，不能删除。")),
    }
}

/// 把某一条设成「当前」。
pub fn activate(env: &ConfigEnvironment, collection: Collection, key: &str) -> Result<(), ConfigError> {
    match collection {
        Collection::Models => activate_model(env, key),
        Collection::Channels => activate_channel(env, key),
        Collection::Embeddings => activate_embedding(env, key),
        Collection::Rerank => activate_rerank(env, key),
        Collection::Decisions => activate_decision(env, key),
        Collection::Tts => activate_tts(env, key),
    }
}

// ---------------------------------------------------------------- 模型

fn load_models(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
    let store = load_model_store(env, None)?;
    let current = load_llm_config(env)
        .map(|config| config.model)
        .unwrap_or_default();
    let fields = Collection::Models.fields();
    let rows = store
        .models
        .iter()
        .map(|record| {
            let mut map: BTreeMap<&str, String> = BTreeMap::new();
            map.insert("key", record.key.clone());
            map.insert("display_name", record.display_name.clone());
            map.insert("profile", record.profile.clone());
            map.insert("model_id", record.model_id.clone());
            map.insert("protocol", record.protocol.as_str().to_string());
            map.insert("enabled", flag_text(record.enabled));
            map.insert("aliases", record.aliases.join(", "));
            map.insert("description", record.description.clone());
            map.insert(
                "context_window_tokens",
                record.context_window_tokens.to_string(),
            );
            map.insert("max_output_tokens", record.max_output_tokens.to_string());
            map.insert(
                "temperature",
                record
                    .temperature
                    .map(|value| value.to_string())
                    .unwrap_or_default(),
            );
            map.insert(
                "native_vision",
                match record.native_vision {
                    Some(true) => "true",
                    Some(false) => "false",
                    None => "",
                }
                .to_string(),
            );
            map.insert("sort_order", record.sort_order.to_string());
            EntityRow {
                key: record.key.clone(),
                group: "",
                title: if record.display_name.trim().is_empty() {
                    record.key.clone()
                } else {
                    record.display_name.clone()
                },
                active: !current.is_empty()
                    && (current == record.key || current == record.model_id),
                values: ordered(fields, map),
            }
        })
        .collect();
    Ok(EntityView {
        rows,
        note: "模型来自 models.toml；有了渠道之后，模型条目与渠道是成对的，改这里不会动渠道凭据。"
            .to_string(),
    })
}

fn upsert_model(
    env: &ConfigEnvironment,
    original: Option<&str>,
    values: &BTreeMap<String, String>,
) -> Result<String, ConfigError> {
    let mut store: ModelStore = load_model_store(env, None)?;
    let key = resolve_key(values, original, "key", |text| {
        let mut base = String::new();
        for ch in text.trim().to_lowercase().chars() {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                base.push(ch);
            } else if !base.ends_with('-') {
                base.push('-');
            }
        }
        base.trim_matches('-').to_string()
    }, "model");
    if !is_valid_model_key(&key) {
        return Err(ConfigError::new(format!(
            "模型键 {key} 不合法：只能用字母、数字与 - _ ."
        )));
    }
    let existing = original
        .and_then(|old| store.models.iter().position(|item| item.key == old))
        .or_else(|| store.models.iter().position(|item| item.key == key));
    if existing.is_none() && store.models.iter().any(|item| item.key == key) {
        return Err(ConfigError::new(format!("已经有一个模型叫 {key}。")));
    }
    let mut record = match existing {
        Some(index) => store.models.remove(index),
        None => new_model_record(&key),
    };
    record.key = key.clone();
    if let Some(text) = non_empty(values, "display_name") {
        record.display_name = text;
    } else if record.display_name.trim().is_empty() {
        record.display_name = key.clone();
    }
    if let Some(text) = values.get("profile") {
        record.profile = text.trim().to_string();
    }
    if let Some(text) = values.get("model_id") {
        record.model_id = text.trim().to_string();
    }
    if let Some(text) = non_empty(values, "protocol") {
        record.protocol = Protocol::parse(text.trim()).ok_or_else(|| {
            ConfigError::new(format!("未知协议 {text}，可选：{}", PROTOCOLS.join("、")))
        })?;
    }
    record.enabled = flag_of(values, "enabled", record.enabled);
    if let Some(text) = values.get("aliases") {
        record.aliases = split_list(text);
    }
    if let Some(text) = values.get("description") {
        record.description = text.trim().to_string();
    }
    record.context_window_tokens = int_of(values, "context_window_tokens")?;
    record.max_output_tokens = int_of(values, "max_output_tokens")?;
    record.temperature = match values.get("temperature").map(|text| text.trim()) {
        Some("") | None => None,
        Some(text) => Some(
            text.parse::<f64>()
                .map_err(|_| ConfigError::new(format!("温度 {text} 不是数字。")))?,
        ),
    };
    record.native_vision = match values.get("native_vision").map(|text| text.trim()) {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    record.sort_order = int_of(values, "sort_order")?;
    store.models.push(record);
    save_model_store(env, &store, None)?;
    Ok(key)
}

fn new_model_record(key: &str) -> CustomModelRecord {
    CustomModelRecord {
        key: key.to_string(),
        display_name: key.to_string(),
        profile: String::new(),
        model_id: String::new(),
        protocol: Protocol::OpenaiChatCompletions,
        enabled: true,
        aliases: Vec::new(),
        description: String::new(),
        tags: Vec::new(),
        context_window_tokens: 0,
        max_output_tokens: 0,
        temperature: None,
        native_vision: None,
        capabilities: Default::default(),
        provider_options: Table::new(),
        sort_order: 0,
    }
}

fn remove_model(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut store = load_model_store(env, None)?;
    let before = store.models.len();
    store.models.retain(|item| item.key != key);
    if store.models.len() == before {
        return Err(ConfigError::new(format!("没有名为 {key} 的模型。")));
    }
    save_model_store(env, &store, None)?;
    Ok(())
}

fn activate_model(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let store = load_model_store(env, None)?;
    let Some(record) = store.by_key(key) else {
        return Err(ConfigError::new(format!("没有名为 {key} 的模型。")));
    };
    save_active_model_ref(
        env,
        &ActiveModelRef {
            source: "custom".to_string(),
            key: key.to_string(),
            profile: record.profile.clone(),
            model_id: record.model_id.clone(),
            protocol: record.protocol.as_str().to_string(),
        },
        None,
    )?;
    Ok(())
}

// ---------------------------------------------------------------- 渠道

fn load_channels(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
    let configuration = load_channel_configuration(env, None, None)?;
    let fields = Collection::Channels.fields();
    let rows = configuration
        .channels
        .iter()
        .map(|channel| {
            let mut map: BTreeMap<&str, String> = BTreeMap::new();
            map.insert("key", channel.key.clone());
            map.insert("name", channel.name.clone());
            map.insert("profile_id", channel.profile_id.clone());
            map.insert("provider", channel.provider.clone());
            map.insert("protocol", channel.protocol.clone());
            map.insert("base_url", channel.base_url.clone());
            map.insert(
                "api_key",
                if channel.api_key.trim().is_empty() {
                    String::new()
                } else {
                    MASKED.to_string()
                },
            );
            map.insert("model_id", channel.model_id.clone());
            map.insert("enabled", flag_text(channel.enabled));
            map.insert("user_agent", channel.user_agent.clone());
            EntityRow {
                key: channel.key.clone(),
                group: "",
                title: channel.name.clone(),
                active: channel.key == configuration.default_key,
                values: ordered(fields, map),
            }
        })
        .collect();
    Ok(EntityView {
        rows,
        note: "渠道 = config.toml 的 profile + models.toml 的模型条目，写回时两侧一起更新（凭据只落在 config.toml）。至少保留一条启用的渠道。"
            .to_string(),
    })
}

fn upsert_channel(
    env: &ConfigEnvironment,
    original: Option<&str>,
    values: &BTreeMap<String, String>,
) -> Result<String, ConfigError> {
    let mut configuration = load_channel_configuration(env, None, None)?;
    let existing_keys: Vec<String> = configuration
        .channels
        .iter()
        .map(|item| item.key.clone())
        .collect();
    let key = match non_empty(values, "key") {
        Some(text) => text,
        None => match original {
            Some(old) => old.to_string(),
            None => unique_channel_key(
                values.get("name").map(String::as_str).unwrap_or(""),
                &existing_keys,
            ),
        },
    };
    let mut channel = match original
        .and_then(|old| configuration.channels.iter().position(|item| item.key == old))
        .or_else(|| configuration.channels.iter().position(|item| item.key == key))
    {
        Some(index) => configuration.channels.remove(index),
        None => {
            if existing_keys.iter().any(|item| item == &key) {
                return Err(ConfigError::new(format!("已经有一个渠道叫 {key}。")));
            }
            let provider = non_empty(values, "provider").unwrap_or_else(|| "openai".to_string());
            default_channel(&provider, Some(key.as_str()))?
        }
    };
    channel.key = key.clone();
    if let Some(text) = non_empty(values, "name") {
        channel.name = text;
    }
    channel.profile_id = match non_empty(values, "profile_id") {
        Some(text) => text,
        None => key.clone(),
    };
    if let Some(text) = non_empty(values, "provider") {
        channel.provider = text;
    }
    if let Some(text) = non_empty(values, "protocol") {
        channel.protocol = text;
    }
    if let Some(text) = values.get("base_url") {
        channel.base_url = text.trim().to_string();
    }
    let previous_key = channel.api_key.clone();
    channel.api_key = secret_of(values, "api_key", &previous_key);
    if let Some(text) = values.get("model_id") {
        channel.model_id = text.trim().to_string();
    }
    channel.enabled = flag_of(values, "enabled", channel.enabled);
    if let Some(text) = values.get("user_agent") {
        channel.user_agent = text.trim().to_string();
    }
    configuration.channels.push(channel);
    if configuration.default_key.trim().is_empty() {
        configuration.default_key = key.clone();
    }
    save_channel_configuration(env, &configuration, None, None)?;
    Ok(key)
}

fn remove_channel(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut configuration = load_channel_configuration(env, None, None)?;
    if configuration.channels.len() <= 1 {
        return Err(ConfigError::new("至少需要保留一个模型渠道。"));
    }
    let before = configuration.channels.len();
    configuration.channels.retain(|item| item.key != key);
    if configuration.channels.len() == before {
        return Err(ConfigError::new(format!("没有名为 {key} 的渠道。")));
    }
    if configuration.default_key == key {
        configuration.default_key = configuration
            .channels
            .iter()
            .find(|item| item.enabled)
            .map(|item| item.key.clone())
            .unwrap_or_default();
    }
    save_channel_configuration(env, &configuration, None, None)?;
    Ok(())
}

fn activate_channel(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut configuration = load_channel_configuration(env, None, None)?;
    if !configuration.channels.iter().any(|item| item.key == key) {
        return Err(ConfigError::new(format!("没有名为 {key} 的渠道。")));
    }
    configuration.default_key = key.to_string();
    // 设成默认的那条必须启用，否则写盘时会被回退到别的渠道。
    if let Some(channel) = configuration
        .channels
        .iter_mut()
        .find(|item| item.key == key)
    {
        channel.enabled = true;
    }
    save_channel_configuration(env, &configuration, None, None)?;
    Ok(())
}

// ---------------------------------------------------------------- 向量 / 重排序

fn load_embeddings(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
    let configuration = load_embedding_model_configuration(env, None)?;
    let fields = Collection::Embeddings.fields();
    let rows = configuration
        .channels
        .iter()
        .map(|channel| {
            let mut map: BTreeMap<&str, String> = BTreeMap::new();
            map.insert("key", channel.key.clone());
            map.insert("name", channel.name.clone());
            map.insert("base_url", channel.base_url.clone());
            map.insert(
                "api_key",
                if channel.api_key.trim().is_empty() {
                    String::new()
                } else {
                    MASKED.to_string()
                },
            );
            map.insert("model", channel.model.clone());
            map.insert("dimensions", channel.dimensions.to_string());
            map.insert("batch_size", channel.batch_size.to_string());
            map.insert("timeout_seconds", channel.timeout_seconds.to_string());
            map.insert("enabled", flag_text(channel.enabled));
            EntityRow {
                key: channel.key.clone(),
                group: "嵌入",
                title: channel.name.clone(),
                active: channel.key == configuration.default_key,
                values: ordered(fields, map),
            }
        })
        .collect();
    Ok(EntityView {
        rows,
        note: "向量渠道写 embedding_models.toml；至少保留一条启用的渠道。".to_string(),
    })
}

fn upsert_embedding(
    env: &ConfigEnvironment,
    original: Option<&str>,
    values: &BTreeMap<String, String>,
) -> Result<String, ConfigError> {
    let mut configuration = load_embedding_model_configuration(env, None)?;
    let key = resolve_key(values, original, "key", slugify, "embedding");
    let mut channel = match original
        .and_then(|old| configuration.channels.iter().position(|item| item.key == old))
        .or_else(|| configuration.channels.iter().position(|item| item.key == key))
    {
        Some(index) => configuration.channels.remove(index),
        None => EmbeddingChannelConfig {
            key: key.clone(),
            ..EmbeddingChannelConfig::default()
        },
    };
    channel.key = key.clone();
    if let Some(text) = non_empty(values, "name") {
        channel.name = text;
    }
    if let Some(text) = values.get("base_url") {
        channel.base_url = text.trim().to_string();
    }
    let previous = channel.api_key.clone();
    channel.api_key = secret_of(values, "api_key", &previous);
    if let Some(text) = values.get("model") {
        channel.model = text.trim().to_string();
    }
    if values.contains_key("dimensions") {
        channel.dimensions = int_of(values, "dimensions")?;
    }
    if values.contains_key("batch_size") {
        channel.batch_size = int_of(values, "batch_size")?;
    }
    if values.contains_key("timeout_seconds") {
        channel.timeout_seconds = int_of(values, "timeout_seconds")?;
    }
    channel.enabled = flag_of(values, "enabled", channel.enabled);
    // 值域校验走库里那一份，别在这里重复一套文案。
    let channel = channel.normalize()?;
    configuration.channels.push(channel);
    if configuration.default_key.trim().is_empty() {
        configuration.default_key = key.clone();
    }
    save_embedding_model_configuration(env, &configuration, None)?;
    Ok(key)
}

fn remove_embedding(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut configuration = load_embedding_model_configuration(env, None)?;
    if configuration.channels.len() <= 1 {
        return Err(ConfigError::new("至少需要保留一个嵌入模型渠道。"));
    }
    let before = configuration.channels.len();
    configuration.channels.retain(|item| item.key != key);
    if configuration.channels.len() == before {
        return Err(ConfigError::new(format!("没有名为 {key} 的向量渠道。")));
    }
    if configuration.default_key == key {
        configuration.default_key = configuration
            .channels
            .iter()
            .find(|item| item.enabled)
            .map(|item| item.key.clone())
            .unwrap_or_default();
    }
    save_embedding_model_configuration(env, &configuration, None)?;
    Ok(())
}

fn activate_embedding(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut configuration = load_embedding_model_configuration(env, None)?;
    if !configuration.channels.iter().any(|item| item.key == key) {
        return Err(ConfigError::new(format!("没有名为 {key} 的向量渠道。")));
    }
    configuration.default_key = key.to_string();
    if let Some(channel) = configuration
        .channels
        .iter_mut()
        .find(|item| item.key == key)
    {
        channel.enabled = true;
    }
    save_embedding_model_configuration(env, &configuration, None)?;
    Ok(())
}

fn load_rerank(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
    let configuration = load_embedding_model_configuration(env, None)?;
    let fields = Collection::Rerank.fields();
    let rows = configuration
        .rerank_channels
        .iter()
        .map(|channel| {
            let mut map: BTreeMap<&str, String> = BTreeMap::new();
            map.insert("key", channel.key.clone());
            map.insert("name", channel.name.clone());
            map.insert("base_url", channel.base_url.clone());
            map.insert(
                "api_key",
                if channel.api_key.trim().is_empty() {
                    String::new()
                } else {
                    MASKED.to_string()
                },
            );
            map.insert("model", channel.model.clone());
            map.insert("timeout_seconds", channel.timeout_seconds.to_string());
            map.insert("enabled", flag_text(channel.enabled));
            EntityRow {
                key: channel.key.clone(),
                group: "重排序",
                title: channel.name.clone(),
                active: channel.key == configuration.rerank_default_key,
                values: ordered(fields, map),
            }
        })
        .collect();
    Ok(EntityView {
        rows,
        note: "重排序渠道与嵌入渠道同文件（embedding_models.toml），用于检索后的精排。".to_string(),
    })
}

fn upsert_rerank(
    env: &ConfigEnvironment,
    original: Option<&str>,
    values: &BTreeMap<String, String>,
) -> Result<String, ConfigError> {
    let mut configuration = load_embedding_model_configuration(env, None)?;
    let key = resolve_key(values, original, "key", slugify, "rerank");
    let mut channel = match original
        .and_then(|old| configuration.rerank_channels.iter().position(|item| item.key == old))
        .or_else(|| {
            configuration
                .rerank_channels
                .iter()
                .position(|item| item.key == key)
        }) {
        Some(index) => configuration.rerank_channels.remove(index),
        None => RerankChannelConfig {
            key: key.clone(),
            ..RerankChannelConfig::default()
        },
    };
    channel.key = key.clone();
    if let Some(text) = non_empty(values, "name") {
        channel.name = text;
    }
    if let Some(text) = values.get("base_url") {
        channel.base_url = text.trim().to_string();
    }
    let previous = channel.api_key.clone();
    channel.api_key = secret_of(values, "api_key", &previous);
    if let Some(text) = values.get("model") {
        channel.model = text.trim().to_string();
    }
    if values.contains_key("timeout_seconds") {
        channel.timeout_seconds = int_of(values, "timeout_seconds")?;
    }
    channel.enabled = flag_of(values, "enabled", channel.enabled);
    let channel = channel.normalize()?;
    configuration.rerank_channels.push(channel);
    if configuration.rerank_default_key.trim().is_empty() {
        configuration.rerank_default_key = key.clone();
    }
    save_embedding_model_configuration(env, &configuration, None)?;
    Ok(key)
}

fn remove_rerank(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut configuration = load_embedding_model_configuration(env, None)?;
    if configuration.rerank_channels.len() <= 1 {
        return Err(ConfigError::new("至少需要保留一个重排序渠道。"));
    }
    let before = configuration.rerank_channels.len();
    configuration.rerank_channels.retain(|item| item.key != key);
    if configuration.rerank_channels.len() == before {
        return Err(ConfigError::new(format!("没有名为 {key} 的重排序渠道。")));
    }
    if configuration.rerank_default_key == key {
        configuration.rerank_default_key = configuration
            .rerank_channels
            .iter()
            .find(|item| item.enabled)
            .map(|item| item.key.clone())
            .unwrap_or_default();
    }
    save_embedding_model_configuration(env, &configuration, None)?;
    Ok(())
}

fn activate_rerank(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut configuration = load_embedding_model_configuration(env, None)?;
    if !configuration.rerank_channels.iter().any(|item| item.key == key) {
        return Err(ConfigError::new(format!("没有名为 {key} 的重排序渠道。")));
    }
    configuration.rerank_default_key = key.to_string();
    if let Some(channel) = configuration
        .rerank_channels
        .iter_mut()
        .find(|item| item.key == key)
    {
        channel.enabled = true;
    }
    save_embedding_model_configuration(env, &configuration, None)?;
    Ok(())
}

// ---------------------------------------------------------------- 决策

fn load_decisions(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
    let configuration = load_decision_model_configuration(env, None)?;
    let fields = Collection::Decisions.fields();
    let rows = configuration
        .channels
        .iter()
        .map(|channel| {
            let mut map: BTreeMap<&str, String> = BTreeMap::new();
            map.insert("key", channel.key.clone());
            map.insert("name", channel.name.clone());
            map.insert("mode", channel.mode.clone());
            map.insert("base_url", channel.base_url.clone());
            map.insert("account_id", channel.account_id.clone());
            map.insert(
                "api_key",
                if channel.api_key.trim().is_empty() {
                    String::new()
                } else {
                    MASKED.to_string()
                },
            );
            map.insert("model", channel.model.clone());
            map.insert("retry_count", channel.retry_count.to_string());
            map.insert("enabled", flag_text(channel.enabled));
            EntityRow {
                key: channel.key.clone(),
                group: "",
                title: channel.name.clone(),
                active: channel.key == configuration.default_key,
                values: ordered(fields, map),
            }
        })
        .collect();
    Ok(EntityView {
        rows,
        note: "决策渠道写 decision_models.toml；工具审查、检索排序这些开关在「配置·决策」里。"
            .to_string(),
    })
}

fn upsert_decision(
    env: &ConfigEnvironment,
    original: Option<&str>,
    values: &BTreeMap<String, String>,
) -> Result<String, ConfigError> {
    let mut configuration = load_decision_model_configuration(env, None)?;
    let key = resolve_key(values, original, "key", slugify, "decision");
    let mut channel = match original
        .and_then(|old| configuration.channels.iter().position(|item| item.key == old))
        .or_else(|| configuration.channels.iter().position(|item| item.key == key))
    {
        Some(index) => configuration.channels.remove(index),
        None => DecisionChannelConfig {
            key: key.clone(),
            ..DecisionChannelConfig::default()
        },
    };
    channel.key = key.clone();
    if let Some(text) = non_empty(values, "name") {
        channel.name = text;
    }
    if let Some(text) = non_empty(values, "mode") {
        channel.mode = text;
    }
    if let Some(text) = values.get("base_url") {
        channel.base_url = text.trim().to_string();
    }
    if let Some(text) = values.get("account_id") {
        channel.account_id = text.trim().to_string();
    }
    let previous = channel.api_key.clone();
    channel.api_key = secret_of(values, "api_key", &previous);
    if let Some(text) = values.get("model") {
        channel.model = text.trim().to_string();
    }
    if values.contains_key("retry_count") {
        channel.retry_count = int_of(values, "retry_count")?;
    }
    channel.enabled = flag_of(values, "enabled", channel.enabled);
    let channel = channel.normalize()?;
    configuration.channels.push(channel);
    if configuration.default_key.trim().is_empty() {
        configuration.default_key = key.clone();
    }
    save_decision_model_configuration(env, &configuration, None)?;
    Ok(key)
}

fn remove_decision(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut configuration = load_decision_model_configuration(env, None)?;
    if configuration.channels.len() <= 1 {
        return Err(ConfigError::new("至少需要保留一个决策渠道。"));
    }
    let before = configuration.channels.len();
    configuration.channels.retain(|item| item.key != key);
    if configuration.channels.len() == before {
        return Err(ConfigError::new(format!("没有名为 {key} 的决策渠道。")));
    }
    if configuration.default_key == key {
        configuration.default_key = configuration
            .channels
            .iter()
            .find(|item| item.enabled)
            .map(|item| item.key.clone())
            .unwrap_or_default();
    }
    save_decision_model_configuration(env, &configuration, None)?;
    Ok(())
}

fn activate_decision(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut configuration = load_decision_model_configuration(env, None)?;
    if !configuration.channels.iter().any(|item| item.key == key) {
        return Err(ConfigError::new(format!("没有名为 {key} 的决策渠道。")));
    }
    configuration.default_key = key.to_string();
    if let Some(channel) = configuration
        .channels
        .iter_mut()
        .find(|item| item.key == key)
    {
        channel.enabled = true;
    }
    save_decision_model_configuration(env, &configuration, None)?;
    Ok(())
}

// ---------------------------------------------------------------- TTS

fn load_tts(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
    let active = load_tts_cloud_configuration(env, None)
        .map(|config| config.provider)
        .unwrap_or_else(|_| "openai".to_string());
    let fields = Collection::Tts.fields();
    let mut rows = Vec::new();
    for provider in TTS_PROVIDERS {
        let mut map: BTreeMap<&str, String> = BTreeMap::new();
        match provider {
            "openai" => {
                let config = load_tts_api_configuration(env, None)?;
                map.insert("base_url", config.base_url);
                map.insert("api_key", mask(&config.api_key));
                map.insert("model", config.model);
                map.insert("voice", config.voice);
                map.insert("instructions", config.instructions);
                map.insert("speed", config.speed.to_string());
                map.insert("timeout_seconds", config.timeout_seconds.to_string());
            }
            "gemini" => {
                let config = load_tts_gemini_configuration(env, None)?;
                map.insert("base_url", config.base_url);
                map.insert("api_key", mask(&config.api_key));
                map.insert("model", config.model);
                map.insert("voice", config.voice);
                map.insert("instructions", config.instructions);
                map.insert("timeout_seconds", config.timeout_seconds.to_string());
            }
            "deepseek" => {
                let config = load_tts_deepseek_configuration(env, None)?;
                map.insert("base_url", config.base_url);
                map.insert("api_key", mask(&config.api_key));
                map.insert("voice", config.voice);
                map.insert("transport", config.transport);
                map.insert("filter_markdown", flag_text(config.filter_markdown));
                map.insert("timeout_seconds", config.timeout_seconds.to_string());
            }
            _ => {}
        }
        rows.push(EntityRow {
            key: provider.to_string(),
            group: "TTS 服务商",
            title: match provider {
                "openai" => "OpenAI（tts_api）".to_string(),
                "gemini" => "Gemini（tts_gemini）".to_string(),
                _ => "DeepSeek（tts_deepseek）".to_string(),
            },
            active: provider == active,
            values: ordered(fields, map),
        });
    }
    Ok(EntityView {
        rows,
        note: "TTS 的服务商是固定的三家（[tts_api] / [tts_gemini] / [tts_deepseek]），只能改参数与当前用哪一家；总开关在「配置·TTS 语音」。"
            .to_string(),
    })
}

fn upsert_tts(
    env: &ConfigEnvironment,
    original: Option<&str>,
    values: &BTreeMap<String, String>,
) -> Result<String, ConfigError> {
    let provider = original
        .map(str::to_string)
        .or_else(|| non_empty(values, "key"))
        .unwrap_or_else(|| "openai".to_string());
    match provider.as_str() {
        "openai" => {
            let mut config = load_tts_api_configuration(env, None)?;
            if let Some(text) = values.get("base_url") {
                config.base_url = text.trim().to_string();
            }
            config.api_key = secret_of(values, "api_key", &config.api_key);
            if let Some(text) = values.get("model") {
                config.model = text.trim().to_string();
            }
            if let Some(text) = values.get("voice") {
                config.voice = text.trim().to_string();
            }
            if let Some(text) = values.get("instructions") {
                config.instructions = text.trim().to_string();
            }
            if values.contains_key("speed") {
                let text = values.get("speed").map(String::as_str).unwrap_or("").trim();
                if !text.is_empty() {
                    config.speed = text
                        .parse::<f64>()
                        .map_err(|_| ConfigError::new(format!("语速 {text} 不是数字。")))?;
                }
            }
            if values.contains_key("timeout_seconds") {
                config.timeout_seconds = int_of(values, "timeout_seconds")?;
            }
            save_tts_api_configuration(env, &config, None)?;
        }
        "gemini" => {
            let mut config = load_tts_gemini_configuration(env, None)?;
            if let Some(text) = values.get("base_url") {
                config.base_url = text.trim().to_string();
            }
            config.api_key = secret_of(values, "api_key", &config.api_key);
            if let Some(text) = values.get("model") {
                config.model = text.trim().to_string();
            }
            if let Some(text) = values.get("voice") {
                config.voice = text.trim().to_string();
            }
            if let Some(text) = values.get("instructions") {
                config.instructions = text.trim().to_string();
            }
            if values.contains_key("timeout_seconds") {
                config.timeout_seconds = int_of(values, "timeout_seconds")?;
            }
            save_tts_gemini_configuration(env, &config, None)?;
        }
        "deepseek" => {
            let mut config = load_tts_deepseek_configuration(env, None)?;
            if let Some(text) = values.get("base_url") {
                config.base_url = text.trim().to_string();
            }
            config.api_key = secret_of(values, "api_key", &config.api_key);
            if let Some(text) = values.get("voice") {
                config.voice = text.trim().to_string();
            }
            if let Some(text) = non_empty(values, "transport") {
                config.transport = text;
            }
            if values.contains_key("filter_markdown") {
                config.filter_markdown = flag_of(values, "filter_markdown", config.filter_markdown);
            }
            if values.contains_key("timeout_seconds") {
                config.timeout_seconds = int_of(values, "timeout_seconds")?;
            }
            save_tts_deepseek_configuration(env, &config, None)?;
        }
        other => {
            return Err(ConfigError::new(format!(
                "TTS 只有 {} 三家，没有 {other}。",
                TTS_PROVIDERS.join("、")
            )))
        }
    }
    Ok(provider)
}

fn activate_tts(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    if !TTS_PROVIDERS.contains(&key) {
        return Err(ConfigError::new(format!("TTS 只有 {} 三家。", TTS_PROVIDERS.join("、"))));
    }
    save_tts_cloud_configuration(
        env,
        &TtsCloudConfiguration {
            provider: key.to_string(),
        },
        None,
    )?;
    Ok(())
}

// ---------------------------------------------------------------- 小工具

fn ordered(fields: &[FieldSpec], map: BTreeMap<&str, String>) -> Vec<String> {
    fields
        .iter()
        .map(|spec| map.get(spec.key).cloned().unwrap_or_default())
        .collect()
}

fn flag_text(value: bool) -> String {
    if value {
        "true".to_string()
    } else {
        "false".to_string()
    }
}

fn mask(secret: &str) -> String {
    if secret.trim().is_empty() {
        String::new()
    } else {
        MASKED.to_string()
    }
}

/// 凭据：空着表示清空，`******` 表示不改动。
fn secret_of(values: &BTreeMap<String, String>, key: &str, current: &str) -> String {
    match values.get(key).map(|text| text.trim()) {
        None => current.to_string(),
        Some(MASKED) => current.to_string(),
        Some(text) => text.to_string(),
    }
}

fn non_empty(values: &BTreeMap<String, String>, key: &str) -> Option<String> {
    values
        .get(key)
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn flag_of(values: &BTreeMap<String, String>, key: &str, fallback: bool) -> bool {
    match values.get(key).map(|text| text.trim()) {
        Some("true") | Some("开") | Some("1") | Some("on") => true,
        Some("false") | Some("关") | Some("0") | Some("off") => false,
        _ => fallback,
    }
}

fn int_of(values: &BTreeMap<String, String>, key: &str) -> Result<i64, ConfigError> {
    match values.get(key).map(|text| text.trim()) {
        Some("") | None => Ok(0),
        Some(text) => text
            .parse::<i64>()
            .map_err(|_| ConfigError::new(format!("{key} 需要一个整数，收到：{text}"))),
    }
}

fn split_list(text: &str) -> Vec<String> {
    text.split([',', '、', ' '])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

fn slugify(text: &str) -> String {
    let mut base = String::new();
    for ch in text.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            base.push(ch);
        } else if !base.ends_with('-') {
            base.push('-');
        }
    }
    base.trim_matches('-').to_string()
}

/// 新键：显式给了就用，否则沿用原键，再否则由名字派生（派生不出来用兜底名）。
fn resolve_key(
    values: &BTreeMap<String, String>,
    original: Option<&str>,
    field: &str,
    derive: fn(&str) -> String,
    fallback: &str,
) -> String {
    if let Some(text) = non_empty(values, field) {
        return text;
    }
    if let Some(old) = original {
        return old.to_string();
    }
    let derived = derive(values.get("name").map(String::as_str).unwrap_or(""));
    if derived.is_empty() {
        fallback.to_string()
    } else {
        derived
    }
}

/// 读一遍 `config.toml` 里 `tts_cloud.provider`（TTS 页展示用；出错时按默认服务商算）。
pub fn tts_provider(env: &ConfigEnvironment) -> String {
    load_config_data(env, None)
        .ok()
        .and_then(|data| data.get("tts_cloud").cloned())
        .and_then(|value| value.as_table().cloned())
        .map(|table| python_str(table.get("provider")).trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "openai".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个测试一个独立 home：写盘互不干扰，也不碰真实配置。
    fn env(tag: &str) -> ConfigEnvironment {
        let root = std::env::temp_dir().join(format!(
            "omnicrawl-entities-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        ConfigEnvironment::new(root, "windows")
    }

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn field_tables_have_unique_keys_and_choices_have_options() {
        for collection in [
            Collection::Models,
            Collection::Channels,
            Collection::Embeddings,
            Collection::Rerank,
            Collection::Decisions,
            Collection::Tts,
        ] {
            let fields = collection.fields();
            assert!(!fields.is_empty(), "{} 没有字段表", collection.label());
            for (index, spec) in fields.iter().enumerate() {
                assert!(
                    fields[..index].iter().all(|other| other.key != spec.key),
                    "{} 的字段 {} 重复",
                    collection.label(),
                    spec.key
                );
                if let FieldKind::Choice(options) = spec.kind {
                    assert!(!options.is_empty(), "{} 的 {} 没有选项", collection.label(), spec.key);
                }
            }
        }
    }

    #[test]
    fn models_round_trip_including_rename() {
        let env = env("models");
        let key = upsert(
            &env,
            Collection::Models,
            None,
            &values(&[
                ("key", "m1"),
                ("display_name", "M1"),
                ("profile", "m1"),
                ("model_id", "gpt-x"),
                ("protocol", "openai_chat_completions"),
                ("enabled", "true"),
                ("context_window_tokens", "128000"),
            ]),
        )
        .expect("新增模型");
        assert_eq!(key, "m1");

        let view = load(&env, Collection::Models).expect("读模型库");
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.rows[0].key, "m1");
        // values 与 fields 同序：第 0 个就是键。
        assert_eq!(view.rows[0].values.len(), Collection::Models.fields().len());
        assert_eq!(view.rows[0].values[1], "M1");

        // 改名：原键还在钉着，改完只该剩新键。
        let renamed = upsert(
            &env,
            Collection::Models,
            Some("m1"),
            &values(&[
                ("key", "m2"),
                ("display_name", "M2"),
                ("model_id", "gpt-y"),
                ("enabled", "true"),
            ]),
        )
        .expect("改名");
        assert_eq!(renamed, "m2");
        let view = load(&env, Collection::Models).expect("读模型库");
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.rows[0].key, "m2");

        remove(&env, Collection::Models, "m2").expect("删模型");
        assert!(load(&env, Collection::Models).expect("读模型库").rows.is_empty());
    }

    #[test]
    fn tts_switches_provider_and_keeps_other_fields() {
        let env = env("tts");
        activate(&env, Collection::Tts, "gemini").expect("切到 gemini");
        assert_eq!(tts_provider(&env), "gemini");
        upsert(
            &env,
            Collection::Tts,
            Some("gemini"),
            &values(&[("voice", "Kore"), ("timeout_seconds", "45")]),
        )
        .expect("改 gemini 音色");

        let view = load(&env, Collection::Tts).expect("读 TTS");
        assert_eq!(view.rows.len(), TTS_PROVIDERS.len());
        let gemini = view
            .rows
            .iter()
            .find(|row| row.key == "gemini")
            .expect("有 gemini 这一行");
        assert!(gemini.active, "当前服务商该是 gemini");
        let voice_index = Collection::Tts
            .fields()
            .iter()
            .position(|spec| spec.key == "voice")
            .expect("有 voice 字段");
        assert_eq!(gemini.values[voice_index], "Kore");
        // 固定的三家不能删。
        assert!(remove(&env, Collection::Tts, "gemini").is_err());
    }

    #[test]
    fn channels_need_at_least_one_and_keep_secrets_masked() {
        let env = env("channels");
        let key = upsert(
            &env,
            Collection::Channels,
            None,
            &values(&[
                ("key", "main"),
                ("name", "主力"),
                ("provider", "openai"),
                ("protocol", "openai_chat_completions"),
                ("base_url", "https://api.openai.com/v1"),
                ("api_key", "sk-test"),
                ("model_id", "gpt-4o-mini"),
                ("enabled", "true"),
            ]),
        )
        .expect("新增渠道");
        assert_eq!(key, "main");
        let view = load(&env, Collection::Channels).expect("读渠道");
        assert_eq!(view.rows.len(), 1);
        let secret_index = Collection::Channels
            .fields()
            .iter()
            .position(|spec| spec.key == "api_key")
            .expect("有 api_key");
        assert_eq!(view.rows[0].values[secret_index], MASKED, "凭据只回占位符");
        // 最后一条不许删。
        assert!(remove(&env, Collection::Channels, &key).is_err());
    }
}
