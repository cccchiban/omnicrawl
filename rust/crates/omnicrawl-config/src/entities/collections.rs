//! 各集合的读 / 写实现：模型、渠道、向量、重排序、决策、TTS。
//!
//! 由 [`super`] 的 `Collection` 分派进来。这里只回答「一份清单怎么读、怎么改回文件」，
//! 字段表与分派留在上一层（[`super::Collection::fields`]）。

use super::*;

// ---------------------------------------------------------------- 模型

pub(super) fn load_models(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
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

pub(super) fn upsert_model(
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

pub(super) fn new_model_record(key: &str) -> CustomModelRecord {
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

pub(super) fn remove_model(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
    let mut store = load_model_store(env, None)?;
    let before = store.models.len();
    store.models.retain(|item| item.key != key);
    if store.models.len() == before {
        return Err(ConfigError::new(format!("没有名为 {key} 的模型。")));
    }
    save_model_store(env, &store, None)?;
    Ok(())
}

pub(super) fn activate_model(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn load_channels(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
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

pub(super) fn upsert_channel(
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

pub(super) fn remove_channel(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn activate_channel(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn load_embeddings(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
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

pub(super) fn upsert_embedding(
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

pub(super) fn remove_embedding(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn activate_embedding(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn load_rerank(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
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

pub(super) fn upsert_rerank(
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

pub(super) fn remove_rerank(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn activate_rerank(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn load_decisions(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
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

pub(super) fn upsert_decision(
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

pub(super) fn remove_decision(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn activate_decision(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn load_tts(env: &ConfigEnvironment) -> Result<EntityView, ConfigError> {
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

pub(super) fn upsert_tts(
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

pub(super) fn activate_tts(env: &ConfigEnvironment, key: &str) -> Result<(), ConfigError> {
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

pub(super) fn ordered(fields: &[FieldSpec], map: BTreeMap<&str, String>) -> Vec<String> {
    fields
        .iter()
        .map(|spec| map.get(spec.key).cloned().unwrap_or_default())
        .collect()
}

pub(super) fn flag_text(value: bool) -> String {
    if value {
        "true".to_string()
    } else {
        "false".to_string()
    }
}

pub(super) fn mask(secret: &str) -> String {
    if secret.trim().is_empty() {
        String::new()
    } else {
        MASKED.to_string()
    }
}

/// 凭据：空着表示清空，`******` 表示不改动。
pub(super) fn secret_of(values: &BTreeMap<String, String>, key: &str, current: &str) -> String {
    match values.get(key).map(|text| text.trim()) {
        None => current.to_string(),
        Some(MASKED) => current.to_string(),
        Some(text) => text.to_string(),
    }
}

pub(super) fn non_empty(values: &BTreeMap<String, String>, key: &str) -> Option<String> {
    values
        .get(key)
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

pub(super) fn flag_of(values: &BTreeMap<String, String>, key: &str, fallback: bool) -> bool {
    match values.get(key).map(|text| text.trim()) {
        Some("true") | Some("开") | Some("1") | Some("on") => true,
        Some("false") | Some("关") | Some("0") | Some("off") => false,
        _ => fallback,
    }
}

pub(super) fn int_of(values: &BTreeMap<String, String>, key: &str) -> Result<i64, ConfigError> {
    match values.get(key).map(|text| text.trim()) {
        Some("") | None => Ok(0),
        Some(text) => text
            .parse::<i64>()
            .map_err(|_| ConfigError::new(format!("{key} 需要一个整数，收到：{text}"))),
    }
}

pub(super) fn split_list(text: &str) -> Vec<String> {
    text.split([',', '、', ' '])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

pub(super) fn slugify(text: &str) -> String {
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
pub(super) fn resolve_key(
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

