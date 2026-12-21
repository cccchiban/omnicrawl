//! `[web_search]` 段（联网搜索的默认引擎与接口型引擎凭据）的读取、校验与写回契约。
//!
//! 这段没有 Python 对映实现，因此不进 parity 数据集，自带本套件固定默认值、归一化、
//! 凭据解析与写回隔离。

use std::path::{Path, PathBuf};

use omnicrawl_config::core::runtime as R;
use omnicrawl_config::features::web_search::{
    load_web_search_configuration, save_web_search_configuration, WebSearchConfiguration,
    DEFAULT_WEB_SEARCH_ENGINE, WEB_SEARCH_ENGINES,
};

fn temp_root(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("oc-web-search-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("建立临时根目录");
    path
}

fn user_dir(root: &Path) -> PathBuf {
    let dir = root.join(R::USER_CONFIG_DIRNAME);
    std::fs::create_dir_all(&dir).expect("建立用户配置目录");
    dir
}

fn write_text(path: &Path, text: &str) {
    std::fs::write(path, text).expect("写配置");
}

/// 没有 `web_search` 段时：默认引擎是无需要凭据的 duckduckgo，各把密钥都为空。
#[test]
fn missing_section_yields_defaults() {
    let root = temp_root("empty");
    let env = R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32");
    let config = load_web_search_configuration(&env, None).expect("缺段时用默认值");
    assert_eq!(config, WebSearchConfiguration::default());
    assert_eq!(config.engine, DEFAULT_WEB_SEARCH_ENGINE);
    assert!(config.tavily_api_key.is_empty());
    assert!(config.exa_api_key.is_empty());
    assert!(config.firecrawl_api_key.is_empty());
    assert!(config.anysearch_api_key.is_empty());
    assert!(config.tinyfish_api_key.is_empty());
    assert!(config.keenable_api_key.is_empty(), "Keenable 默认走匿名通道");
    let _ = std::fs::remove_dir_all(&root);
}

/// 全字段读取：引擎名大小写与空白都归一，凭据去首尾空白。
#[test]
fn values_are_read_and_normalized() {
    let root = temp_root("read");
    let user = user_dir(&root);
    write_text(
        &user.join("config.toml"),
        r#"
[web_search]
engine = "  Exa "
tavily_api_key = "  tvly-key  "
exa_api_key = " exa-key "
firecrawl_api_key = " fc-key "
anysearch_api_key = " as-key "
tinyfish_api_key = " tf-key "
keenable_api_key = " keen-key "
"#,
    );
    let env = R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32");
    let config = load_web_search_configuration(&env, None).expect("读取联网搜索配置");
    assert_eq!(config.engine, "exa");
    assert_eq!(config.tavily_api_key, "tvly-key");
    assert_eq!(config.exa_api_key, "exa-key");
    assert_eq!(config.firecrawl_api_key, "fc-key");
    assert_eq!(config.anysearch_api_key, "as-key");
    assert_eq!(config.tinyfish_api_key, "tf-key");
    assert_eq!(config.keenable_api_key, "keen-key");
    let _ = std::fs::remove_dir_all(&root);
}

/// 空串按「没填」处理：引擎回落默认值，而不是把配置判为非法。
#[test]
fn blank_values_fall_back_to_defaults() {
    let root = temp_root("blank");
    let user = user_dir(&root);
    write_text(
        &user.join("config.toml"),
        "[web_search]\nengine = \"\"\ntavily_api_key = \"\"\n",
    );
    let env = R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32");
    let config = load_web_search_configuration(&env, None).expect("空串用默认值");
    assert_eq!(config.engine, DEFAULT_WEB_SEARCH_ENGINE);
    let _ = std::fs::remove_dir_all(&root);
}

/// 引擎清单是唯一来源；非法引擎报错并列出全部候选。
#[test]
fn unknown_engine_is_rejected_with_the_full_list() {
    let root = temp_root("bad-engine");
    let user = user_dir(&root);
    write_text(
        &user.join("config.toml"),
        "[web_search]\nengine = \"not_an_engine\"\n",
    );
    let env = R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32");
    let error = load_web_search_configuration(&env, None).expect_err("未知引擎应当被拒绝");
    assert_eq!(
        error.message(),
        format!(
            "web_search.engine 仅支持 {}。",
            WEB_SEARCH_ENGINES.join("、")
        )
    );
    assert_eq!(WEB_SEARCH_ENGINES.len(), 14);
    // 雅虎与 bing 已下线；混合搜索、负载均衡与站点检索引擎都是合法值。
    assert!(!WEB_SEARCH_ENGINES.contains(&"yahoo"));
    assert!(!WEB_SEARCH_ENGINES.contains(&"bing"));
    // Google 与 Semantic Scholar 已下线：拿不到结果，不再作为引擎名保留。
    assert!(!WEB_SEARCH_ENGINES.contains(&"google"));
    assert!(!WEB_SEARCH_ENGINES.contains(&"semantic_scholar"));
    assert!(WEB_SEARCH_ENGINES.contains(&"mixed"));
    assert!(WEB_SEARCH_ENGINES.contains(&"balanced"));
    assert!(WEB_SEARCH_ENGINES.contains(&"firecrawl"));
    assert!(WEB_SEARCH_ENGINES.contains(&"anysearch"));
    assert!(WEB_SEARCH_ENGINES.contains(&"tinyfish"));
    assert!(WEB_SEARCH_ENGINES.contains(&"keenable"), "Keenable 填不填 Key 都能搜索");
    for engine in ["github", "arxiv", "huggingface"] {
        assert!(WEB_SEARCH_ENGINES.contains(&engine), "{engine} 应当合法");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// 每把密钥只归自己的引擎：抓页面型引擎没有凭据。
#[test]
fn api_key_resolution_is_per_engine() {
    let config = WebSearchConfiguration {
        engine: "tavily".to_string(),
        tavily_api_key: "tvly-1".to_string(),
        exa_api_key: "exa-1".to_string(),
        firecrawl_api_key: "fc-1".to_string(),
        anysearch_api_key: "as-1".to_string(),
        tinyfish_api_key: "tf-1".to_string(),
        github_token: "ghp-1".to_string(),
        deepseek_api_key: "ds-1".to_string(),
        grok_api_key: "xai-1".to_string(),
        keenable_api_key: "keen-1".to_string(),
        ..WebSearchConfiguration::default()
    };
    assert_eq!(config.api_key_for("tavily"), "tvly-1");
    assert_eq!(config.api_key_for("Exa"), "exa-1", "大小写不敏感");
    assert_eq!(config.api_key_for("Firecrawl"), "fc-1");
    assert_eq!(config.api_key_for("AnySearch"), "as-1");
    assert_eq!(config.api_key_for("TinyFish"), "tf-1", "接口名大小写不敏感");
    assert_eq!(config.api_key_for("DeepSeek"), "ds-1", "DeepSeek 用自己的 Key");
    assert_eq!(config.api_key_for("Grok"), "xai-1", "Grok 用自己的 Key");
    assert_eq!(config.api_key_for("Keenable"), "keen-1", "Keenable 用自己的 Key");
    assert_eq!(config.api_key_for("keenable"), "keen-1");
    assert_eq!(config.api_key_for("duckduckgo"), "");
    assert_eq!(config.api_key_for("mixed"), "", "混合搜索本身没有凭据");
    assert_eq!(config.api_key_for("balanced"), "", "负载均衡本身没有凭据");
    // GitHub Token 不参与「缺凭据即报错」的判定：没有它引擎也照常可用。
    assert_eq!(config.api_key_for("github"), "");
}

/// 自定义地址与模型留空即回落内置默认值，填了就按补全规则使用（第三方接入）。
#[test]
fn custom_endpoints_and_model_fall_back_to_defaults() {
    let bare = WebSearchConfiguration::default();
    assert_eq!(
        bare.deepseek_endpoint(),
        omnicrawl_config::features::web_search::DEFAULT_DEEPSEEK_SEARCH_URL
    );
    assert_eq!(
        bare.grok_endpoint(),
        omnicrawl_config::features::web_search::DEFAULT_GROK_SEARCH_URL
    );
    assert_eq!(
        bare.grok_model_name(),
        omnicrawl_config::features::web_search::DEFAULT_GROK_SEARCH_MODEL
    );

    let custom = WebSearchConfiguration {
        deepseek_search_url: "  https://gw.example/ds  ".to_string(),
        grok_search_url: "https://gw.example/grok".to_string(),
        grok_model: " grok-lite ".to_string(),
        ..WebSearchConfiguration::default()
    }
    .normalize()
    .expect("自定义地址应当通过校验");
    assert_eq!(custom.deepseek_endpoint(), "https://gw.example/ds");
    assert_eq!(custom.grok_endpoint(), "https://gw.example/grok");
    assert_eq!(custom.grok_model_name(), "grok-lite");
}

/// 只写到主机名的地址补上默认地址的路径：否则请求会落到站点根路径拿到 HTML。
#[test]
fn bare_host_endpoints_gain_the_default_path() {
    let config = WebSearchConfiguration {
        deepseek_search_url: "https://gw.example".to_string(),
        grok_search_url: "https://gw.example".to_string(),
        ..WebSearchConfiguration::default()
    }
    .normalize()
    .expect("裸域名应当通过校验");
    assert_eq!(config.deepseek_endpoint(), "https://gw.example/v1/tools/search");
    assert_eq!(config.grok_endpoint(), "https://gw.example/v1/responses");
}

/// 抓取与搜索共用同一份自定义地址：网关的 Key 发到官方抓取接口必然是 401。
#[test]
fn deepseek_fetch_endpoint_follows_the_configured_gateway() {
    use omnicrawl_config::features::web_search::DEFAULT_DEEPSEEK_FETCH_URL;

    let bare = WebSearchConfiguration::default();
    assert_eq!(bare.deepseek_fetch_endpoint(), DEFAULT_DEEPSEEK_FETCH_URL);
    assert_eq!(
        bare.deepseek_fetch_endpoint(),
        "https://api.deepseek.com/v1/tools/fetch"
    );

    let host_only = WebSearchConfiguration {
        deepseek_search_url: "https://gw.example".to_string(),
        ..WebSearchConfiguration::default()
    }
    .normalize()
    .expect("裸域名应当通过校验");
    assert_eq!(host_only.deepseek_fetch_endpoint(), "https://gw.example/v1/tools/fetch");
    assert_eq!(host_only.deepseek_endpoint(), "https://gw.example/v1/tools/search");

    // 非标准路由的网关地址原样使用：对方的抓取路径不一定叫 /v1/tools/fetch。
    let routed = WebSearchConfiguration {
        deepseek_search_url: "https://gw.example/openai/deploy/x".to_string(),
        ..WebSearchConfiguration::default()
    }
    .normalize()
    .expect("自定义路由应当通过校验");
    assert_eq!(routed.deepseek_fetch_endpoint(), "https://gw.example/openai/deploy/x");
}

#[test]
fn deepseek_fetch_rewrites_only_the_standard_search_route_suffix() {
    use omnicrawl_config::features::web_search::{
        DEFAULT_DEEPSEEK_FETCH_URL, DEFAULT_DEEPSEEK_SEARCH_URL,
    };

    for (url, fetch) in [
        (DEFAULT_DEEPSEEK_SEARCH_URL, DEFAULT_DEEPSEEK_FETCH_URL),
        (
            "http://gw.example:8080/ds/v1/tools/search/?k=v#frag",
            "http://gw.example:8080/ds/v1/tools/fetch?k=v#frag",
        ),
    ] {
        let config = WebSearchConfiguration {
            deepseek_search_url: url.to_string(),
            ..WebSearchConfiguration::default()
        };
        assert_eq!(config.deepseek_endpoint(), url);
        assert_eq!(config.deepseek_fetch_endpoint(), fetch);
    }

    for url in [
        "https://gw.example/v1/tools/search/extra",
        "https://gw.example/v1/tools/searching",
        "https://gw.example?next=/v1/tools/search",
        "https://gw.example/v1/tools/fetch",
    ] {
        let config = WebSearchConfiguration {
            deepseek_search_url: url.to_string(),
            ..WebSearchConfiguration::default()
        };
        assert_eq!(config.deepseek_fetch_endpoint(), url);
    }
}

/// 末尾斜杠、端口、查询串与已带路由的写法都要各归各位。
#[test]
fn endpoint_completion_only_applies_to_host_only_urls() {
    use omnicrawl_config::features::web_search::complete_search_endpoint;

    let grok_default = omnicrawl_config::features::web_search::DEFAULT_GROK_SEARCH_URL;
    let cases = [
        ("https://gw.example/", "https://gw.example/v1/responses"),
        ("http://gw.example/", "http://gw.example/v1/responses"),
        ("https://gw.example:8080", "https://gw.example:8080/v1/responses"),
        ("https://gw.example/v1", "https://gw.example/v1"),
        ("https://gw.example/v1/responses", "https://gw.example/v1/responses"),
        ("https://gw.example/openai/deploy/x", "https://gw.example/openai/deploy/x"),
        ("https://gw.example?key=1", "https://gw.example?key=1"),
    ];
    for (configured, expected) in cases {
        assert_eq!(complete_search_endpoint(configured, grok_default), expected);
    }
    assert_eq!(complete_search_endpoint("  ", grok_default), grok_default);
}

/// 自定义地址只接受 http(s)：写错协议应当在保存时被拒绝，而不是调用时才炸。
#[test]
fn custom_endpoint_rejects_non_http_urls() {
    let error = WebSearchConfiguration {
        deepseek_search_url: "ftp://gw.example/ds".to_string(),
        ..WebSearchConfiguration::default()
    }
    .normalize()
    .expect_err("非 http(s) 地址应当被拒绝");
    assert!(error.message().contains("http"), "{}", error.message());
}

/// 写回只动 `web_search` 段，其他段保持原样。
#[test]
fn save_keeps_other_sections_and_round_trips() {
    let root = temp_root("save");
    let user = user_dir(&root);
    let config_path = user.join("config.toml");
    write_text(
        &config_path,
        "[llm]\nmodel = \"keep-me\"\n\n[tools]\npowershell = false\n",
    );
    let env = R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32");
    let configuration = WebSearchConfiguration {
        engine: "tavily".to_string(),
        tavily_api_key: "tvly-key".to_string(),
        exa_api_key: String::new(),
        firecrawl_api_key: "fc-key".to_string(),
        anysearch_api_key: String::new(),
        tinyfish_api_key: "tf-key".to_string(),
        github_token: "ghp-key".to_string(),
        deepseek_api_key: "ds-key".to_string(),
        grok_api_key: "xai-key".to_string(),
        grok_model: "grok-lite".to_string(),
        keenable_api_key: "keen-key".to_string(),
        deepseek_search_url: "https://gw.example/ds".to_string(),
        ..WebSearchConfiguration::default()
    };
    save_web_search_configuration(&env, &configuration, None).expect("写回联网搜索配置");

    let text = std::fs::read_to_string(&config_path).expect("读回配置");
    assert!(
        text.contains("[llm]\nmodel = \"keep-me\""),
        "其他段保持原样：{text}"
    );
    assert!(
        text.contains("[tools]\npowershell = false"),
        "`[tools]` 不得被改写：{text}"
    );

    let reloaded = load_web_search_configuration(&env, None).expect("重新读取");
    assert_eq!(reloaded, configuration);
    let _ = std::fs::remove_dir_all(&root);
}

/// 写回前先归一化：非法引擎不会被写进磁盘。
#[test]
fn save_rejects_invalid_engine_before_writing() {
    let root = temp_root("save-bad");
    let user = user_dir(&root);
    let config_path = user.join("config.toml");
    write_text(&config_path, "[llm]\nmodel = \"keep-me\"\n");
    let env = R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32");
    let configuration = WebSearchConfiguration {
        engine: "not_an_engine".to_string(),
        ..WebSearchConfiguration::default()
    };
    let error =
        save_web_search_configuration(&env, &configuration, None).expect_err("非法引擎应当被拒绝");
    assert!(error.message().contains("仅支持"), "{}", error.message());
    let text = std::fs::read_to_string(&config_path).expect("读回配置");
    assert_eq!(text, "[llm]\nmodel = \"keep-me\"\n", "拒绝时不得产生写入");
    let _ = std::fs::remove_dir_all(&root);
}

/// 清空的凭据必须真的落成空串：`mixed` 只按「凭据非空」判定渠道可用，
/// 清不掉就等于删不掉，渠道会一直参与综合搜索。
#[test]
fn clearing_a_credential_writes_an_empty_value() {
    let root = temp_root("clear");
    let user = user_dir(&root);
    let config_path = user.join("config.toml");
    write_text(
        &config_path,
        "[web_search]\nengine = \"mixed\"\ngrok_api_key = \"xai-key\"\ngrok_model = \"grok-lite\"\n",
    );
    let env = R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32");

    let mut configuration = load_web_search_configuration(&env, None).expect("读取");
    assert_eq!(configuration.grok_api_key, "xai-key");

    configuration.grok_api_key = String::new();
    configuration.grok_search_url = String::new();
    configuration.grok_model = String::new();
    save_web_search_configuration(&env, &configuration, None).expect("写回");

    let reloaded = load_web_search_configuration(&env, None).expect("重新读取");
    assert!(
        reloaded.grok_api_key.is_empty(),
        "空串必须落盘：{:?}",
        reloaded.grok_api_key
    );
    assert!(reloaded.grok_search_url.is_empty());
    assert!(reloaded.grok_model.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// `balanced` 负载均衡：读取时大小写与空白归一，保存后原样写回 `engine = "balanced"`。
#[test]
fn balanced_engine_round_trips_through_config() {
    let root = temp_root("balanced");
    let user = user_dir(&root);
    let config_path = user.join("config.toml");
    write_text(&config_path, "[web_search]\nengine = \"  Balanced  \"\n");
    let env = R::ConfigEnvironment::new(root.to_string_lossy().to_string(), "win32");

    let configuration = load_web_search_configuration(&env, None).expect("balanced 应当合法");
    assert_eq!(configuration.engine, "balanced");
    assert_eq!(configuration.api_key_for("balanced"), "");

    save_web_search_configuration(&env, &configuration, None).expect("写回 balanced");
    let text = std::fs::read_to_string(&config_path).expect("读回配置");
    assert!(text.contains("engine = \"balanced\""), "{text}");
    let reloaded = load_web_search_configuration(&env, None).expect("重新读取");
    assert_eq!(reloaded.engine, "balanced");
    let _ = std::fs::remove_dir_all(&root);
}
