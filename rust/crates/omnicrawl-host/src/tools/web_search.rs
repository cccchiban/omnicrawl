//! 网页搜索工具执行体：查询搜索引擎并返回标题、链接与摘要。
//!
//! 抓页面型引擎（DuckDuckGo / GitHub / arXiv / Hugging Face）的语义基准是
//! `omnicrawl/net/web_search.py`：同一套端点与查询参数、同一套页面解析规则（正则而非 DOM）、
//! 同一套拦截检测与文案，只访问公开搜索页面，检测到
//! 验证码或 JS 挑战即如实报错、不绕过。接口型引擎（Tavily / Exa / Firecrawl / AnySearch / TinyFish /
//! DeepSeek / Grok / Keenable）走各自的 JSON 检索接口，凭据取 `[web_search]` 段（见 [`WebSearchOptions`]）。
//!
//! `mixed` 是混合搜索：并发查询全部可用渠道，按 URL 去重后合并成一份结果。默认只跑通用渠道
//! （DuckDuckGo + 已配置凭据的接口型引擎，AnySearch 无凭据也参与）；GitHub / arXiv / Hugging Face
//! 是垂直站点，需在调用时用 `sources` 参数显式点名才会加入。
//!
//! `balanced` 是负载均衡：复用 `mixed` 的可用渠道集合与进程内轮转游标，每次只挑选并请求一家；
//! 选中那家失败（含空结果）时按候选顺序回落到下一家，直到有一家返回结果，绝不并发全发。
//!
//! 请求走 [`super::tls_transport::TlsWebTransport`]（omnicrawl-tls 自研栈的浏览器档案），
//! 与 `fetcher` 同一个「模拟有头浏览器」环境：TLS/HTTP2 指纹与 UA、Client Hints 同源，
//! 不做手写头拼接——两者对不上反而暴露成非浏览器流量。

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};
use std::thread::sleep;
use std::time::{Duration, Instant};

use chrono::DateTime;
use omnicrawl_config::features::web_search::{complete_search_endpoint, WEB_SEARCH_ENGINES};
use regex::Regex;
use scraper::Html;
use serde_json::{Map, Value};

use super::decision_search::apply_order;
use super::error::{ToolError, ToolOutcome};
use super::tls_transport::{normalize_impersonate, TlsWebTransport};
use super::web_rank::{channel_ranking, WebRankOptions};
use super::web_transport::{
    detect_windows_proxy, host_of, is_private_host, WebErrorKind, WebRequest, WebTransport,
    MAX_REDIRECTS,
};

pub const DEFAULT_TIMEOUT_SECONDS: f64 = 100.0;
/// 单渠道一次取回的候选上限：既是未传 `max_results` 时的默认条数，也是单引擎返回的条数上限。
pub const MAX_RESULTS_PER_ENGINE: i64 = 50;
/// 混合搜索里每路渠道取回的条数：`max_results` 只收窄总条数，不会把每路压到这条线以下。
/// 总条数因此随渠道数增长（渠道数 × 该值），没有固定总量上限。
pub const MIXED_RESULTS_PER_CHANNEL: i64 = 10;
/// 支持的全部引擎；清单的唯一来源在配置域（界面候选与配置值归一化读同一张表）。
pub const SUPPORTED_ENGINES: [&str; 14] = WEB_SEARCH_ENGINES;

/// 单路排序后每路渠道保留的条数，也是路内最终返回的条数。
pub use super::web_rank::RERANK_KEEP_PER_CHANNEL;
/// 单路向渠道要回的候选数：接口型引擎与混合搜索都按这个数取，排序从这一路里挑前几名。
const RERANK_CHANNEL_POOL: usize = super::web_rank::RERANK_CHANNEL_POOL;

/// 混合搜索的引擎名（并发多路 + 去重合并）。
pub const MIXED_ENGINE: &str = omnicrawl_config::features::web_search::MIXED_WEB_SEARCH_ENGINE;
/// 负载均衡的引擎名（每次轮转只请求一家，失败顺序回落）。
pub const BALANCED_ENGINE: &str =
    omnicrawl_config::features::web_search::BALANCED_WEB_SEARCH_ENGINE;

/// 综合搜索默认参与的抓页面渠道：只有无需凭据、面向通用的 DuckDuckGo。
///
/// GitHub / arXiv / Hugging Face 是垂直站点，默认不掺进综合结果，需要调用方用
/// `sources` 参数显式点名（见 [`OPTIONAL_MIXED_PAGE_ENGINES`]）。
const DEFAULT_MIXED_PAGE_ENGINES: [&str; 1] = ["duckduckgo"];
/// 只有显式点名才参与综合搜索的垂直渠道；单独作为引擎使用时不受影响。
const OPTIONAL_MIXED_PAGE_ENGINES: [&str; 3] = ["github", "arxiv", "huggingface"];
/// 接口型引擎：一次请求回 JSON 结果，不走页面解析（TinyFish 用 `GET`，其余用 `POST`）。
///
/// Tavily / Exa / Firecrawl / TinyFish 需要各自配置凭据；AnySearch 没有 Key 也能匿名调用，
/// 因此它在混合搜索里始终参与（见 [`mixed_engines`]）。Keenable 也能匿名调用，但匿名额度是
/// 出口 IP 共享的公共池，所以它只在被单独选为引擎时匿名可用，参与综合搜索需配 Key。
const API_ENGINES: [&str; 8] = [
    "tavily",
    "exa",
    "firecrawl",
    "anysearch",
    "tinyfish",
    "deepseek",
    "grok",
    "keenable",
];
/// 唯一「凭据可选」的接口型渠道之一：缺 Key 走匿名额度，而不是报错或跳过。
const ANYSEARCH_ENGINE: &str = "anysearch";
/// TinyFish：`GET` 检索接口，Key 必填（没有匿名通道）。
const TINYFISH_ENGINE: &str = "tinyfish";
/// DeepSeek：`POST /v1/tools/search`，回 `results[]`，Key 必填。
const DEEPSEEK_ENGINE: &str = "deepseek";
/// Grok：Responses API + `web_search` 服务端工具，回模型回答与 `citations`，Key 必填。
const GROK_ENGINE: &str = "grok";
/// Keenable：`POST /v1/search`（`X-API-Key`）；无 Key 时改打 `/v1/search/public`，
/// 必须带 `X-Keenable-Title`。两条通道回同一份结构，只有额度与速率不同。
const KEENABLE_ENGINE: &str = "keenable";

/// Tavily 检索接口（`POST`，Bearer 鉴权）。
const TAVILY_ENDPOINT: &str = "https://api.tavily.com/search";
/// Exa 检索接口（`POST`，`x-api-key` 鉴权）。
const EXA_ENDPOINT: &str = "https://api.exa.ai/search";
/// Firecrawl 检索接口（v2，`POST`，Bearer 鉴权；v1 已于 2026-12-17 永久下线，返回 HTTP 410）。
const FIRECRAWL_ENDPOINT: &str = "https://api.firecrawl.dev/v2/search";
/// AnySearch 检索接口（`POST`，Bearer 鉴权可选：不带头即按 IP 走匿名免费额度）。
const ANYSEARCH_ENDPOINT: &str = "https://api.anysearch.com/v1/search";
/// AnySearch 单次请求的结果条数上限（接口硬限制，超出即 400）。
const ANYSEARCH_MAX_RESULTS: i64 = 10;
/// TinyFish 检索接口（`GET`，`X-API-Key` 鉴权；每天 12,000 次以内免费）。
const TINYFISH_ENDPOINT: &str = "https://api.search.tinyfish.ai/";
/// DeepSeek 检索接口（`POST /v1/tools/search`，Bearer 鉴权）。
const DEFAULT_DEEPSEEK_ENDPOINT: &str = "https://api.deepseek.com/v1/tools/search";
/// DeepSeek 单次请求的条数上限（接口硬限制 1–50）。
const DEEPSEEK_MAX_RESULTS: i64 = 50;
/// Grok 检索接口：Responses API + `web_search` 服务端工具（Bearer 鉴权）。
const GROK_ENDPOINT: &str = "https://api.x.ai/v1/responses";
/// Grok 默认模型；第三方网关上的模型名不同时可自行填写。
const DEFAULT_GROK_MODEL: &str = "grok-4.7";
/// Keenable 检索接口（`POST`，`X-API-Key` 鉴权）。
const KEENABLE_ENDPOINT: &str = "https://api.keenable.ai/v1/search";
/// Keenable 的匿名通道：请求体与结构同正式接口，不要 Key，但必须带应用名头。
const KEENABLE_PUBLIC_ENDPOINT: &str = "https://api.keenable.ai/v1/search/public";
/// 匿名通道要求的应用名头。它只用于让 Keenable 标识调用方，写死成工具名即可。
const KEENABLE_PUBLIC_TITLE_HEADER: &str = "X-Keenable-Title";
const KEENABLE_PUBLIC_TITLE: &str = "OmniCrawl";
/// Keenable 单次请求的条数上限（接口硬限制 1–50）。
const KEENABLE_MAX_RESULTS: i64 = 50;
/// 向 Keenable 要的摘要长度：接口允许 180–10000，默认会回几千字，取够排序与引用即可。
const KEENABLE_SNIPPET_MAX_LENGTH: i64 = 400;
/// GitHub 仓库检索接口（`GET`，带 Token 时用 Bearer 鉴权）。
const GITHUB_SEARCH_ENDPOINT: &str = "https://api.github.com/search/repositories";
/// GitHub 接口版本：固定版本比跟随默认值稳定，避免上游改默认行为时静默变化。
const GITHUB_API_VERSION: &str = "2022-11-28";

/// 拦截特征：命中即判定为验证码 / JS 挑战页，如实报错而不尝试绕过。
///
/// 只列**拦截页专有**的文案。像 `captcha`、`awswaf`、`challenge.js` 这类词在正常页面里也
/// 会作为站点配置出现（Hugging Face 的 `captchaApiKey`、GitHub 的 `octocaptcha…` 特性名），
/// 拿它们做判据会把正常结果页误判成拦截页。
const INTERCEPTION_MARKERS: [&str; 7] = [
    "unusual traffic",
    "enable cookies",
    "verify you're human",
    "verify that you're not a robot",
    "javascript is disabled",
    "请输入验证码",
    "人机验证",
];

/// 仅用于验证码挑战页的特征（reCAPTCHA 表单与异常流量提示页）。
const CAPTCHA_PAGE_MARKERS: [&str; 3] = [
    "g-recaptcha",
    "recaptcha/api.js",
    "detected unusual traffic",
];

const DDG_REGIONS: [(&str, &str); 7] = [
    ("zh", "cn-zh"),
    ("zh-cn", "cn-zh"),
    ("zh-tw", "tw-zh"),
    ("en", "us-en"),
    ("en-us", "us-en"),
    ("en-gb", "uk-en"),
    ("ja", "jp-ja"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// 发布时间的 Unix 秒数；引擎没给日期时为 `None`。
    pub published: Option<i64>,
}

#[derive(Clone)]
pub struct WebSearchOptions {
    pub transport: Arc<dyn WebTransport>,
    pub user_agent: String,
    pub timeout_seconds: f64,
    pub max_retries: usize,
    pub request_delay_seconds: f64,
    /// `None`：自动检测 Windows 系统代理；`Some("")`：不使用代理；其他为显式地址。
    pub proxy: Option<String>,
    /// 用哪个引擎（`[web_search] engine`）；配成 `mixed` 即综合搜索，配成 `balanced` 即多引擎负载均衡。
    /// 工具参数不能覆盖它：引擎由使用者在设置里决定。
    pub default_engine: String,
    /// Tavily API Key（空串表示未配置）。
    pub tavily_api_key: String,
    /// Exa API Key（空串表示未配置）。
    pub exa_api_key: String,
    /// Firecrawl API Key（空串表示未配置）。
    pub firecrawl_api_key: String,
    /// AnySearch API Key（空串表示匿名调用：按 IP 限流，走每日免费额度）。
    pub anysearch_api_key: String,
    /// TinyFish API Key（空串表示未配置：该接口没有匿名通道）。
    pub tinyfish_api_key: String,
    /// GitHub Token（空串表示未配置）。
    ///
    /// 只影响 GitHub 引擎：有 Token 走 REST 检索接口（认证后 30 次/分钟），
    /// 没有 Token 仍抓公开搜索页（未认证 10 次/分钟），引擎始终可用。
    pub github_token: String,
    /// DeepSeek 搜索接口地址（空串表示用内置默认地址；可指向第三方网关）。
    pub deepseek_search_url: String,
    /// DeepSeek 搜索 API Key（空串表示未配置）。
    pub deepseek_api_key: String,
    /// Grok 搜索接口地址（空串表示用内置默认地址；可指向第三方网关）。
    pub grok_search_url: String,
    /// Grok 搜索 API Key（空串表示未配置）。
    pub grok_api_key: String,
    /// Grok 搜索使用的模型名（空串表示用内置默认模型）。
    pub grok_model: String,
    /// Keenable API Key（空串表示走匿名通道：按 IP 限流，共用公共池）。
    pub keenable_api_key: String,
    /// 混合搜索的并发度数（每路一个线程）；0 与 1 都表示串行。
    pub mixed_parallelism: usize,
    /// 抓页面型引擎用的浏览器指纹档案（`chrome`/`firefox`/`safari`/`edge`）。
    ///
    /// 与 `fetcher` 的 `impersonate` 同一口径：默认 `chrome`，由
    /// [`super::tls_transport::normalize_impersonate`] 归一化后交给指纹传输挑 TLS 档案。
    pub impersonate: String,
    /// 联网搜索的重排序（`decision_models.toml` 的 `web_search_rerank` 开关）。
    pub rerank: Arc<WebRankOptions>,
}

impl Default for WebSearchOptions {
    fn default() -> Self {
        Self {
            // 默认就走浏览器指纹传输：抓页面型引擎所在站点会按 TLS 指纹与 HTTP2 特征
            // 判别客户端，ureq+rustls 的库指纹会被直接拦下。
            transport: Arc::new(TlsWebTransport::new()),
            user_agent: super::web_transport::DEFAULT_USER_AGENT.to_string(),
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            max_retries: 1,
            request_delay_seconds: 0.0,
            proxy: None,
            default_engine: DEFAULT_ENGINE.to_string(),
            tavily_api_key: String::new(),
            exa_api_key: String::new(),
            firecrawl_api_key: String::new(),
            anysearch_api_key: String::new(),
            tinyfish_api_key: String::new(),
            github_token: String::new(),
            deepseek_search_url: String::new(),
            deepseek_api_key: String::new(),
            grok_search_url: String::new(),
            grok_api_key: String::new(),
            grok_model: String::new(),
            keenable_api_key: String::new(),
            mixed_parallelism: 4,
            impersonate: super::tls_transport::DEFAULT_IMPERSONATE.to_string(),
            // 缺省不启用决策模型重排序：它是可选项，开关关着时连配置都不读。
            rerank: Arc::new(WebRankOptions::default()),
        }
    }
}

impl WebSearchOptions {
    /// 指定引擎下生效的 API Key；抓页面型引擎没有凭据，返回空串。
    pub fn api_key_for(&self, engine: &str) -> &str {
        match engine {
            "tavily" => self.tavily_api_key.as_str(),
            "exa" => self.exa_api_key.as_str(),
            "firecrawl" => self.firecrawl_api_key.as_str(),
            "anysearch" => self.anysearch_api_key.as_str(),
            "tinyfish" => self.tinyfish_api_key.as_str(),
            "deepseek" => self.deepseek_api_key.as_str(),
            "grok" => self.grok_api_key.as_str(),
            "keenable" => self.keenable_api_key.as_str(),
            _ => "",
        }
    }

    /// DeepSeek 引擎的接口地址：配了就用配的，否则用内置默认值。
    fn deepseek_endpoint(&self) -> String {
        complete_search_endpoint(&self.deepseek_search_url, DEFAULT_DEEPSEEK_ENDPOINT)
    }

    /// Grok 引擎的接口地址：配了就用配的，否则用内置默认值。
    fn grok_endpoint(&self) -> String {
        complete_search_endpoint(&self.grok_search_url, GROK_ENDPOINT)
    }

    /// Grok 引擎的模型名：配了就用配的，否则用内置默认值。
    fn grok_model(&self) -> String {
        let model = self.grok_model.trim();
        if model.is_empty() {
            DEFAULT_GROK_MODEL.to_string()
        } else {
            model.to_string()
        }
    }

    /// 配置里的引擎，归一化后回落到无需凭据的默认引擎（手改坏时不至于整条通路失效）。
    fn resolve_default_engine(&self) -> &'static str {
        let engine = self.default_engine.trim().to_lowercase();
        SUPPORTED_ENGINES
            .iter()
            .copied()
            .find(|candidate| *candidate == engine.as_str())
            .unwrap_or(DEFAULT_ENGINE)
    }

    fn balanced_candidates(&self) -> Vec<&'static str> {
        mixed_engines(self, &[])
    }
}

/// 无需凭据的默认引擎（配置缺失或非法时的兜底）。
pub const DEFAULT_ENGINE: &str = "duckduckgo";

/// 按 `[web_search]` 段装配搜索运行期（TUI 与 API 共用同一口径）。
///
/// 读不出配置时用默认选项（默认引擎 + 未配置凭据）：接口型引擎在被调用时会如实报
/// 「缺 API Key」，而不是让工具整组不可用。
pub fn web_search_options_from_config(
    environment: &omnicrawl_config::core::runtime::ConfigEnvironment,
) -> WebSearchOptions {
    let configuration =
        omnicrawl_config::features::web_search::load_web_search_configuration(environment, None);
    let configuration = match configuration {
        Ok(configuration) => configuration,
        Err(_) => omnicrawl_config::features::web_search::WebSearchConfiguration::default(),
    };
    WebSearchOptions {
        default_engine: configuration.engine,
        tavily_api_key: configuration.tavily_api_key,
        exa_api_key: configuration.exa_api_key,
        firecrawl_api_key: configuration.firecrawl_api_key,
        anysearch_api_key: configuration.anysearch_api_key,
        tinyfish_api_key: configuration.tinyfish_api_key,
        github_token: configuration.github_token,
        deepseek_search_url: configuration.deepseek_search_url,
        deepseek_api_key: configuration.deepseek_api_key,
        grok_search_url: configuration.grok_search_url,
        grok_api_key: configuration.grok_api_key,
        grok_model: configuration.grok_model,
        keenable_api_key: configuration.keenable_api_key,
        rerank: Arc::new(super::web_rank::web_rank_options_from_config(environment)),
        ..WebSearchOptions::default()
    }
}

/// 一次请求的失败分类：`Fatal` 不重试（参数、拦截、解析），`Network` 允许重试。
enum SearchFailure {
    Fatal(ToolError),
    Network(String),
}

/// 剥离 HTML 标签、还原实体并把连续空白压缩为单个空格。
pub fn strip_tags(text: &str) -> String {
    let spaced = tag_pattern().replace_all(text, " ");
    let decoded = decode_entities(&spaced);
    whitespace_pattern()
        .replace_all(&decoded, " ")
        .trim()
        .to_string()
}

/// 编译只做一次：结果解析对每条候选都要剥标签，正则在解析器里缓存。
fn tag_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"<[^>]+>").expect("标签正则应当合法"))
}

fn whitespace_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"\s+").expect("空白正则应当合法"))
}

/// 用 HTML5 分词器解码实体（`html.unescape` 的等价实现）；无实体时原样返回。
fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let document = Html::parse_fragment(text);
    document.root_element().text().collect::<String>()
}

fn parse_duckduckgo(html_text: &str) -> Vec<WebSearchResult> {
    let anchor_re = duckduckgo_anchor_pattern();
    let snippet_re = duckduckgo_snippet_pattern();

    let mut results: Vec<WebSearchResult> = Vec::new();
    for capture in anchor_re.captures_iter(html_text) {
        let url = clean_duckduckgo_url(&capture[1]);
        let title = strip_tags(&capture[2]);
        if !url.starts_with("http") || title.is_empty() {
            continue;
        }
        results.push(WebSearchResult {
            title,
            url,
            snippet: String::new(),
            published: None,
        });
    }
    for (index, capture) in snippet_re.captures_iter(html_text).enumerate() {
        if index >= results.len() {
            break;
        }
        let snippet = strip_tags(&capture[1]);
        if !snippet.is_empty() {
            results[index].snippet = snippet;
        }
    }
    results
}

fn duckduckgo_anchor_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]*)"[^>]*>(.*?)</a>"#)
            .expect("ddg 锚点")
    })
}

fn duckduckgo_snippet_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</a>"#)
            .expect("ddg 摘要")
    })
}

fn parse_results(engine: &str, html_text: &str) -> Vec<WebSearchResult> {
    match engine {
        "github" => parse_github(html_text),
        "arxiv" => parse_arxiv(html_text),
        "huggingface" => parse_huggingface(html_text),
        _ => parse_duckduckgo(html_text),
    }
}

/// 去掉结果高亮包裹标签（`<em>`、`<span class="search-hit">` 等）而**不**插入空格。
///
/// 搜索引擎把命中词裹一层标记：直接交给 [`strip_tags`] 会把词切开
/// （`flosse/<em>rust</em>-web` → `flosse/ rust -web`），标题里的人为空格比丢标记更糟。
fn strip_highlight(text: &str) -> String {
    strip_tags(&highlight_pattern().replace_all(text, ""))
}

fn highlight_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?i)</?(?:em|b|strong|i|mark|span|u)\b[^>]*>").expect("高亮标签正则应当合法")
    })
}

/// GitHub 结果页：每条结果一个 `div.resultRow`，标题在 `.search-title` 里，摘要在 `.Content` 里。
fn parse_github(html_text: &str) -> Vec<WebSearchResult> {
    let anchor_re = github_anchor_pattern();
    let description_re = github_description_pattern();

    let mut results = Vec::new();
    for block in html_text.split("class=\"resultRow").skip(1) {
        let Some(anchor) = anchor_re.captures(block) else {
            continue;
        };
        let href = anchor[1].trim();
        // 只要仓库首页链接（`/owner/repo`）；其余是语言、话题、star 等附属链接。
        let parts: Vec<&str> = href.trim_matches('/').split('/').collect();
        if !href.starts_with('/') || parts.len() != 2 || parts.iter().any(|part| part.is_empty()) {
            continue;
        }
        let title = strip_highlight(&anchor[2]);
        if title.is_empty() {
            continue;
        }
        let snippet = description_re
            .captures(block)
            .map(|description| strip_highlight(&description[1]))
            .unwrap_or_default();
        results.push(WebSearchResult {
            title,
            url: format!("https://github.com{href}"),
            snippet,
            published: None,
        });
    }
    results
}

fn github_anchor_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"<div class="search-title[^"]*"[^>]*>\s*<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#)
            .expect("github 锚点")
    })
}

fn github_description_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"<div class="Content[^"]*"[^>]*>(.*?)</div>"#).expect("github 摘要")
    })
}

/// arXiv 结果页：每条结果一个 `li.arxiv-result`，标题 `.title is-5`，摘要 `.abstract-full`。
fn parse_arxiv(html_text: &str) -> Vec<WebSearchResult> {
    let block_re = arxiv_block_pattern();
    let title_re = arxiv_title_pattern();
    let link_re = arxiv_link_pattern();
    let full_re = arxiv_full_pattern();
    let short_re = arxiv_short_pattern();

    let mut results = Vec::new();
    for block in block_re.captures_iter(html_text) {
        let block = &block[1];
        let (Some(title), Some(link)) = (title_re.captures(block), link_re.captures(block)) else {
            continue;
        };
        let title = strip_highlight(&title[1]);
        let url = link[1].trim().to_string();
        if !url.starts_with("http") || title.is_empty() {
            continue;
        }
        // 折叠态（`abstract-short`）以省略号截断，展开态才是完整摘要：优先后者。
        let snippet = full_re
            .captures(block)
            .or_else(|| short_re.captures(block))
            .map(|abstract_text| strip_highlight(&abstract_text[1]))
            .unwrap_or_default();
        results.push(WebSearchResult {
            title,
            url,
            snippet,
            published: None,
        });
    }
    results
}

fn arxiv_block_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?s)<li class="arxiv-result">(.*?)</li>"#).expect("arxiv 区块")
    })
}

fn arxiv_title_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?s)<p class="title is-5[^"]*">(.*?)</p>"#).expect("arxiv 标题")
    })
}

fn arxiv_link_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?s)<p class="list-title[^"]*">\s*<a[^>]*href="([^"]+)""#)
            .expect("arxiv 链接")
    })
}

fn arxiv_full_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?s)<span class="abstract-full[^"]*"[^>]*>(.*?)</p>"#).expect("arxiv 全文")
    })
}

fn arxiv_short_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?s)<span class="abstract-short[^"]*"[^>]*>(.*?)<a class="is-size-7""#)
            .expect("arxiv 摘要")
    })
}

/// Hugging Face 模型列表页：每条结果一个 `article.overview-card-wrapper`，元信息在第二个描述行里。
fn parse_huggingface(html_text: &str) -> Vec<WebSearchResult> {
    let article_re = huggingface_article_pattern();
    let link_re = huggingface_link_pattern();
    let title_re = huggingface_title_pattern();
    let meta_re = huggingface_meta_pattern();
    let separator_re = huggingface_separator_pattern();

    let mut results = Vec::new();
    for article in article_re.captures_iter(html_text) {
        let article = &article[1];
        let (Some(link), Some(title)) = (link_re.captures(article), title_re.captures(article))
        else {
            continue;
        };
        let href = link[1].trim();
        let title = strip_tags(&title[1]);
        if !href.starts_with('/') || title.is_empty() {
            continue;
        }
        // 元信息里任务、参数量、更新时间与下载量之间用图标分隔，取文本后会留下一串孤立的 `•`。
        let snippet = meta_re
            .captures(article)
            .map(|meta| {
                separator_re
                    .replace_all(&strip_tags(&meta[1]), " • ")
                    .trim_matches(|character: char| character == '•' || character.is_whitespace())
                    .to_string()
            })
            .unwrap_or_default();
        results.push(WebSearchResult {
            title,
            url: format!("https://huggingface.co{href}"),
            snippet,
            published: None,
        });
    }
    results
}

fn huggingface_article_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?s)<article[^>]*class="overview-card-wrapper[^"]*"[^>]*>(.*?)</article>"#)
            .expect("hf 结果块")
    })
}

fn huggingface_link_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r#"<a[^>]*href="([^"]+)""#).expect("hf 链接"))
}

fn huggingface_title_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r#"(?s)<h4[^>]*>(.*?)</h4>"#).expect("hf 标题"))
}

fn huggingface_meta_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r#"(?s)class="mr-1 flex items-center overflow-hidden whitespace-nowrap[^"]*"[^>]*>(.*?)</div>"#,
        )
        .expect("hf 元信息")
    })
}

fn huggingface_separator_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"(?:\s*•\s*)+").expect("hf 分隔符"))
}

/// 还原 DuckDuckGo 的 `uddg=` 跳转参数（先按查询串语义解码，再去百分号转义）。
fn clean_duckduckgo_url(raw: &str) -> String {
    let Ok(uri) = ureq::http::Uri::from_str(raw) else {
        return raw.to_string();
    };
    let Some(query) = uri.query() else {
        return raw.to_string();
    };
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "uddg" && !value.is_empty() {
            return percent_decode(&percent_decode(value, true), false);
        }
    }
    raw.to_string()
}

fn percent_decode(value: &str, plus_as_space: bool) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                index += 1;
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn endpoint(engine: &str, query: &str, language: Option<&str>) -> (String, Vec<(String, String)>) {
    let query = query.to_string();
    match engine {
        // GitHub 搜索页：仓库搜索是站点默认口径（`type=repositories`）。
        "github" => (
            "https://github.com/search".to_string(),
            vec![
                ("q".to_string(), query),
                ("type".to_string(), "repositories".to_string()),
            ],
        ),
        // arXiv 检索页：`searchtype=all` 对应全字段检索。
        "arxiv" => (
            "https://arxiv.org/search/".to_string(),
            vec![
                ("searchtype".to_string(), "all".to_string()),
                ("query".to_string(), query),
            ],
        ),
        // Hugging Face 模型列表页：`search` 即关键词过滤。
        "huggingface" => (
            "https://huggingface.co/models".to_string(),
            vec![("search".to_string(), query)],
        ),
        // DuckDuckGo html 检索页：`kl` 指定地区，也是抓页面通路的兜底分支。
        _ => {
            let lookup = language.unwrap_or("zh-CN").trim().to_lowercase();
            let region = DDG_REGIONS
                .iter()
                .find(|(key, _)| *key == lookup)
                .map(|(_, value)| (*value).to_string())
                .unwrap_or_else(|| "us-en".to_string());
            (
                "https://html.duckduckgo.com/html/".to_string(),
                vec![("q".to_string(), query), ("kl".to_string(), region)],
            )
        }
    }
}

fn build_url(base: &str, params: &[(String, String)]) -> String {
    let encoded: Vec<String> = params
        .iter()
        .map(|(key, value)| format!("{}={}", encode_component(key), encode_component(value)))
        .collect();
    format!("{base}?{}", encoded.join("&"))
}

/// `application/x-www-form-urlencoded` 的百分号编码（空格写成 `+`，与 httpx 的 params 一致）。
fn encode_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(*byte as char)
            }
            b' ' => encoded.push('+'),
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

/// 拦截检测：页面里出现验证码、异常流量或 JS 挑战的专有文案就如实报错，不尝试绕过。
fn check_interception(text: &str) -> Result<(), ToolError> {
    let chars: Vec<char> = text.chars().collect();
    let head: String = chars.iter().take(4000).collect();
    let tail: String = chars
        .iter()
        .skip(chars.len().saturating_sub(1000))
        .collect();
    let low = format!("{head}{tail}").to_lowercase();
    if INTERCEPTION_MARKERS
        .iter()
        .chain(CAPTCHA_PAGE_MARKERS.iter())
        .any(|marker| low.contains(marker))
    {
        return Err(ToolError::new(
            "搜索引擎要求人机验证、JS 挑战或检测到异常流量，已停止请求（不会绕过验证）。\
可稍后重试或换用其他引擎。",
        ));
    }
    Ok(())
}

fn friendly_network_error(kind: WebErrorKind, message: &str) -> String {
    match kind {
        WebErrorKind::Timeout => "请求超时。".to_string(),
        WebErrorKind::Connect => "无法连接到搜索引擎（网络不可达）。".to_string(),
        _ => format!("网络请求失败：{message}"),
    }
}

fn status_message(status: u16) -> String {
    match status {
        429 => "请求过于频繁（HTTP 429），请稍后重试。".to_string(),
        403 | 451 => "搜索引擎拒绝访问（HTTP 403/451），可能触发了反爬限制。".to_string(),
        other => format!("搜索引擎返回 HTTP {other}。"),
    }
}

/// 单路排序的收口：排序可用时按最终顺序重排并截到 [`RERANK_KEEP_PER_CHANNEL`] 条；
/// 否则原样返回本地顺序（条数交回 `max_results`）。
fn reranked_channel<T>(
    options: &WebSearchOptions,
    query: &str,
    language: Option<&str>,
    items: Vec<T>,
    text_of: impl Fn(&T) -> String,
    published_of: impl Fn(&T) -> Option<i64>,
) -> Vec<T> {
    let texts: Vec<String> = items.iter().map(&text_of).collect();
    let published: Vec<Option<i64>> = items.iter().map(&published_of).collect();
    let state = serde_json::json!({
        "query": query,
        "language": language,
        "result_count": items.len(),
    });
    let now = chrono::Utc::now().timestamp();
    match channel_ranking(&options.rerank, &state, &texts, &published, now) {
        Some(ranking) => {
            let ordered = apply_order(items, &ranking.order);
            ordered.into_iter().take(RERANK_KEEP_PER_CHANNEL).collect()
        }
        None => items,
    }
}

/// 一条结果的排序候选描述：标题、链接与摘要足以判断相关度。
fn candidate_text(result: &WebSearchResult) -> String {
    let mut lines = vec![
        result.title.trim().to_string(),
        result.url.trim().to_string(),
    ];
    let snippet = result.snippet.trim();
    if !snippet.is_empty() {
        lines.push(snippet.to_string());
    }
    lines.join("\n")
}

pub fn web_search(options: &WebSearchOptions, arguments: &Map<String, Value>) -> ToolOutcome {
    let query = argument_text(arguments, "query");
    if query.is_empty() {
        return Err(ToolError::new("query 不能为空。"));
    }
    // 引擎只看设置（`[web_search] engine`）：工具参数里的 engine 一律不参与判断。
    // 走哪条搜索通路是使用者的策略，模型不该按单次任务临时改写。
    let engine = options.resolve_default_engine().to_string();
    // `max_results` 在 mixed 里语义不同：未传时混合搜索不设总数上限（总量 = 渠道数 × 每路条数），
    // 传了才收窄总数。因此这里保留「有没有显式给」这一位信息。
    let max_results = clamp_int(
        arguments.get("max_results"),
        MAX_RESULTS_PER_ENGINE,
        1,
        MAX_RESULTS_PER_ENGINE,
    );
    let explicit_max_results = match arguments.get("max_results") {
        None | Some(Value::Null) => None,
        Some(_) => Some(max_results),
    };
    let language = match arguments.get("language") {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_string()),
        Some(value) => {
            let text = scalar_text(value);
            if text.trim().is_empty() {
                None
            } else {
                Some(text.trim().to_string())
            }
        }
        None => None,
    };

    if engine == MIXED_ENGINE {
        // GitHub / arXiv / Hugging Face 不在综合搜索的默认渠道里：只有 `sources` 点名才加入。
        let extra_sources = optional_sources(arguments);
        return mixed_search(
            options,
            &query,
            explicit_max_results,
            language.as_deref(),
            &extra_sources,
        );
    }

    if engine == BALANCED_ENGINE {
        return balanced_search(options, &query, max_results, language.as_deref());
    }

    if API_ENGINES.contains(&engine.as_str()) {
        return api_search(options, &engine, &query, max_results, language.as_deref());
    }

    let started = Instant::now();
    let results = page_or_github_results(options, &engine, &query, language.as_deref())?;
    if results.is_empty() {
        return Err(ToolError::new("未找到相关搜索结果（或页面结构无法解析）。"));
    }
    // 排序后取靠前的若干条；排序无从判断时按 max_results 截断。
    let results = reranked_channel(
        options,
        &query,
        language.as_deref(),
        results,
        candidate_text,
        |result| result.published,
    );
    let elapsed = started.elapsed().as_secs_f64();
    Ok(format_results(
        &engine,
        &query,
        &results[..results.len().min(max_results as usize)],
        elapsed,
    ))
}

/// 抓页面型引擎的单路检索：带重试，返回解析后的结果（可能为空，截断与空结果判定交给调用方）。
fn page_results(
    options: &WebSearchOptions,
    engine: &str,
    query: &str,
    language: Option<&str>,
) -> Result<Vec<WebSearchResult>, ToolError> {
    let mut last_error: Option<String> = None;
    for attempt in 0..=options.max_retries {
        match request_html(options, engine, query, language) {
            Ok(html_text) => return Ok(parse_results(engine, &html_text)),
            Err(SearchFailure::Fatal(error)) => return Err(error),
            Err(SearchFailure::Network(message)) => {
                last_error = Some(message);
                if attempt < options.max_retries {
                    let delay = if options.request_delay_seconds > 0.0 {
                        options.request_delay_seconds
                    } else {
                        0.4 * (attempt as f64 + 1.0)
                    };
                    sleep(Duration::from_secs_f64(delay));
                }
            }
        }
    }
    Err(ToolError::new(format!(
        "搜索失败（{engine}）：{}",
        last_error.unwrap_or_default()
    )))
}

/// 抓页面通路的入口：GitHub 配了 Token 时改走 REST 接口，其余一律抓公开搜索页。
///
/// GitHub 是唯一「同一引擎两条通路」的：有 Token 走 REST（额度 30 次/分钟），没有 Token
/// 仍抓搜索页（10 次/分钟），引擎始终可用。两条通路返回同一形状的结果，调用方无需区分。
fn page_or_github_results(
    options: &WebSearchOptions,
    engine: &str,
    query: &str,
    language: Option<&str>,
) -> Result<Vec<WebSearchResult>, ToolError> {
    if engine == "github" && !options.github_token.trim().is_empty() {
        // 与页面通路一致地对待空结果：由调用方判定「未找到」。
        return github_api_results(options, query, MAX_RESULTS_PER_ENGINE);
    }
    page_results(options, engine, query, language)
}

/// 单路检索：抓页面型与接口型统一入口（混合搜索按路并发调用它）。
fn channel_results(
    options: &WebSearchOptions,
    engine: &str,
    query: &str,
    max_results: i64,
    language: Option<&str>,
) -> Result<Vec<WebSearchResult>, ToolError> {
    if API_ENGINES.contains(&engine) {
        return api_results(options, engine, query, max_results);
    }
    page_or_github_results(options, engine, query, language)
}

/// 负载均衡的轮转游标：进程内计数，不落盘；与抓取引擎的游标相互独立。
static BALANCED_SEARCH_CURSOR: AtomicUsize = AtomicUsize::new(0);

/// 负载均衡搜索：每次按轮转挑一家候选发起请求，成功即返回；失败（含空结果）按候选顺序
/// 回落到下一家。全程串行，同一时刻至多一家在途，绝不并发全发。
fn balanced_search(
    options: &WebSearchOptions,
    query: &str,
    max_results: i64,
    language: Option<&str>,
) -> ToolOutcome {
    let mut candidates = options.balanced_candidates();
    if candidates.is_empty() {
        return Err(ToolError::new(
            "负载均衡搜索失败：没有可用的搜索渠道".to_string(),
        ));
    }
    let start = BALANCED_SEARCH_CURSOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        % candidates.len();
    candidates.rotate_left(start);
    let started = Instant::now();
    let mut failures: Vec<String> = Vec::new();
    for engine in candidates {
        match balanced_engine_results(options, engine, query, max_results, language) {
            Ok(Some(results)) => {
                let elapsed = started.elapsed().as_secs_f64();
                let limit = results.len().min(max_results.max(0) as usize);
                return Ok(format_results(engine, query, &results[..limit], elapsed));
            }
            Ok(None) => failures.push(format!("{engine}：未找到相关搜索结果")),
            Err(error) => failures.push(failure_note(engine, &error.message)),
        }
    }
    Err(ToolError::new(format!(
        "负载均衡全部引擎均未返回结果：{}",
        failures.join("；")
    )))
}

/// 单家引擎的一次检索 + 路内排序；`Ok(None)` 表示空结果，交给上层顺序回落。
fn balanced_engine_results(
    options: &WebSearchOptions,
    engine: &str,
    query: &str,
    max_results: i64,
    language: Option<&str>,
) -> Result<Option<Vec<WebSearchResult>>, ToolError> {
    let pool = max_results.max(RERANK_CHANNEL_POOL as i64);
    let results = channel_results(options, engine, query, pool, language)?;
    if results.is_empty() {
        return Ok(None);
    }
    Ok(Some(reranked_channel(
        options,
        query,
        language,
        results,
        candidate_text,
        |result| result.published,
    )))
}

/// 混合搜索：并发查询全部可用渠道，按 URL 去重后合并。
///
/// 「可用」= 默认抓页面渠道（DuckDuckGo）、`sources` 点名的垂直渠道，加上已配置凭据的接口型渠道
/// （AnySearch 无凭据也参与）；凭据未配置的接口型渠道直接跳过（不是失败）。
/// 单路失败只记录在案的失败清单里并继续合并其余渠道，全部失败才报错。
///
/// 条数语义：每路取 [`MIXED_RESULTS_PER_CHANNEL`] 条，排序后由 [`RERANK_KEEP_PER_CHANNEL`] 决定
/// 每路保留前几条，因此总量随渠道数增长、没有固定总数上限；调用方显式给了 `max_results` 才收窄总数。
fn mixed_search(
    options: &WebSearchOptions,
    query: &str,
    max_results: Option<i64>,
    language: Option<&str>,
    extra_sources: &[&'static str],
) -> ToolOutcome {
    let engines = mixed_engines(options, extra_sources);
    let started = Instant::now();
    let mut merged: Vec<MergedResult> = Vec::new();
    let mut index_of: HashMap<String, usize> = HashMap::new();
    let mut served: Vec<&str> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut duplicates = 0usize;
    // 每路取满即可：排序靠本地圈池 + 模型定序，不需要向渠道多要候选。
    let per_channel = MIXED_RESULTS_PER_CHANNEL;

    for batch in engines.chunks(options.mixed_parallelism.max(1)) {
        let collected: Vec<Result<Vec<WebSearchResult>, ToolError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .copied()
                .map(|engine| {
                    scope.spawn(move || {
                        // 抓页面通路不按 max_results 截断，这里统一把每路压到 per_channel 条：
                        // 排序要从整路里挑前几名，先取满这一路的候选。
                        let limit = per_channel.max(1) as usize;
                        let results: Vec<WebSearchResult> =
                            channel_results(options, engine, query, per_channel, language)?
                                .into_iter()
                                .take(limit)
                                .collect();
                        Ok(reranked_channel(
                            options,
                            query,
                            language,
                            results,
                            candidate_text,
                            |result| result.published,
                        ))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err(ToolError::new("搜索线程异常终止。")))
                })
                .collect()
        });
        for (engine, outcome) in batch.iter().copied().zip(collected) {
            match outcome {
                Ok(results) => {
                    // 请求成功即算「参与过」：即便一条都没解析出来，也要出现在表头里。
                    served.push(engine);
                    for result in results {
                        let key = url_key(&result.url);
                        let existing = index_of.get(&key).copied();
                        match existing {
                            Some(index) => {
                                duplicates += 1;
                                merged[index].merge(&result, engine);
                            }
                            None => {
                                index_of.insert(key, merged.len());
                                merged.push(MergedResult::new(result, engine));
                            }
                        }
                    }
                }
                Err(error) => failures.push(failure_note(engine, &error.message)),
            }
        }
    }

    if served.is_empty() {
        return Err(ToolError::new(format!(
            "混合搜索全部渠道均未返回结果：{}",
            failures.join("；")
        )));
    }
    if merged.is_empty() {
        return Err(ToolError::new(format!(
            "未找到相关搜索结果（已请求 {}）。",
            served.join("、")
        )));
    }
    let total = match max_results {
        Some(limit) => merged.len().min(limit as usize),
        None => merged.len(),
    };
    let elapsed = started.elapsed().as_secs_f64();
    Ok(format_mixed_results(
        &served,
        &failures,
        query,
        &merged[..total],
        duplicates,
        elapsed,
    ))
}

/// 混合搜索参与的路：默认抓页面渠道 + 显式点名的垂直渠道，接口型只上有凭据的。
///
/// AnySearch 是例外：没有凭据也能匿名检索，因此它始终参与。Keenable 也能匿名调用，
/// 但匿名额度是整个出口 IP 共享的公共池，混进综合搜索会持续摊薄它，所以它只在自己
/// 被选为引擎时匿名可用，参与综合搜索需配 Key。
/// `extra_sources` 是调用方通过 `sources` 参数点名的垂直渠道（GitHub / arXiv / Hugging Face）：
/// 它们不默认参与综合搜索，点名后按固定顺序插在默认渠道之后。
fn mixed_engines(options: &WebSearchOptions, extra_sources: &[&'static str]) -> Vec<&'static str> {
    let mut engines: Vec<&'static str> = DEFAULT_MIXED_PAGE_ENGINES.to_vec();
    for engine in OPTIONAL_MIXED_PAGE_ENGINES {
        if extra_sources.contains(&engine) {
            engines.push(engine);
        }
    }
    for engine in API_ENGINES {
        if engine == ANYSEARCH_ENGINE || !options.api_key_for(engine).trim().is_empty() {
            engines.push(engine);
        }
    }
    engines
}

/// `sources` 参数 → 可参与综合搜索的垂直渠道（去重、按 [`OPTIONAL_MIXED_PAGE_ENGINES`] 顺序）。
///
/// 只接受垂直渠道名；别的名字一律忽略而不是报错——`sources` 是「加几路」的开关，
/// 写错一个名字不该让整次搜索失败。
fn optional_sources(arguments: &Map<String, Value>) -> Vec<&'static str> {
    let Some(value) = arguments.get("sources") else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    match value {
        Value::String(text) => names.extend(
            text.split(|ch: char| ch == ',' || ch.is_whitespace())
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_lowercase),
        ),
        Value::Array(items) => names.extend(
            items
                .iter()
                .map(|item| scalar_text(item).trim().to_lowercase()),
        ),
        other => names.push(scalar_text(other).trim().to_lowercase()),
    }
    OPTIONAL_MIXED_PAGE_ENGINES
        .iter()
        .copied()
        .filter(|engine| names.iter().any(|name| name == engine))
        .collect()
}

/// 合并中的一条结果：保留首次出现的标题与摘要，记下提供过它的渠道。
struct MergedResult {
    result: WebSearchResult,
    sources: Vec<&'static str>,
}

impl MergedResult {
    fn new(result: WebSearchResult, engine: &'static str) -> Self {
        Self {
            result,
            sources: vec![engine],
        }
    }

    /// 重复 URL 的合并：补上已有摘要的缺口，并把它算作这条结果的来源之一。
    fn merge(&mut self, other: &WebSearchResult, engine: &'static str) {
        if self.result.snippet.trim().is_empty() && !other.snippet.trim().is_empty() {
            self.result.snippet = other.snippet.clone();
        }
        if self.result.title.trim().is_empty() && !other.title.trim().is_empty() {
            self.result.title = other.title.clone();
        }
        // 日期同样取第一个非空值：同一条结果在多路里出现时，先给出日期的那个说了算。
        if self.result.published.is_none() {
            self.result.published = other.published;
        }
        if !self.sources.contains(&engine) {
            self.sources.push(engine);
        }
    }
}

/// 去重键：忽略首尾空白、大小写与末尾斜杠，其余按原样比对。
fn url_key(url: &str) -> String {
    let trimmed = url.trim();
    trimmed.strip_suffix('/').unwrap_or(trimmed).to_lowercase()
}

/// 单条失败说明：接口型通路的错误文案已自带「搜索失败（engine）：」前缀，这里剥掉再带上渠道名。
fn failure_note(engine: &str, message: &str) -> String {
    let text = one_line(message);
    let prefix = format!("搜索失败（{engine}）：");
    let detail = text.strip_prefix(prefix.as_str()).unwrap_or(text.as_str());
    format!("{engine}：{detail}")
}

fn one_line(text: &str) -> String {
    text.replace('\n', " ").trim().to_string()
}

fn request_html(
    options: &WebSearchOptions,
    engine: &str,
    query: &str,
    language: Option<&str>,
) -> Result<String, SearchFailure> {
    let (base, params) = endpoint(engine, query, language);
    let url = build_url(&base, &params);
    // 与 fetcher 同一口径的「模拟有头浏览器」请求：走传输层给的导航头（指纹档案传输只补
    // 档案没带的头），并把档案名一并交给传输层挑设备档案。
    let impersonate = normalize_impersonate(Some(&Value::String(options.impersonate.clone())));
    let headers = options
        .transport
        .navigation_headers(&options.user_agent, Some(impersonate.as_str()));
    let proxy = resolve_proxy(&url, options);
    let mut request = WebRequest::new(url, headers, timeout(options.timeout_seconds));
    request.proxy = proxy;
    request.max_redirects = MAX_REDIRECTS;
    request.impersonate = Some(impersonate);
    let response = options.transport.send(&request).map_err(|error| {
        SearchFailure::Network(friendly_network_error(error.kind, &error.message))
    })?;
    if response.status >= 400 {
        return Err(SearchFailure::Network(status_message(response.status)));
    }
    let text = response.text();
    check_interception(&text).map_err(SearchFailure::Fatal)?;
    Ok(text)
}

/// 接口型引擎（Tavily / Exa / Firecrawl）的检索：一次 `POST`，响应体是 JSON 结果列表。
///
/// 与抓页面型引擎分开：这三条通路不回 HTML，因此没有页面解析与验证码检测；凭据缺失、
/// 鉴权失败或响应结构异常都如实报错，不静默回落到抓页面通路。
fn api_search(
    options: &WebSearchOptions,
    engine: &str,
    query: &str,
    max_results: i64,
    language: Option<&str>,
) -> ToolOutcome {
    let started = Instant::now();
    // 向接口型引擎要更宽的一池候选（本地只负责挑池子），条数由排序与 max_results 定。
    let pool = max_results.max(RERANK_CHANNEL_POOL as i64);
    let results = api_results(options, engine, query, pool)?;
    if results.is_empty() {
        return Err(ToolError::new("未找到相关搜索结果。"));
    }
    let results = reranked_channel(
        options,
        query,
        language,
        results,
        candidate_text,
        |result| result.published,
    );
    Ok(format_results(
        engine,
        query,
        &results[..results.len().min(max_results as usize)],
        started.elapsed().as_secs_f64(),
    ))
}

/// GitHub 的 REST 检索：带 Token 时走这条，额度从 10 次/分钟提到 30 次/分钟。
///
/// 不用网页搜索页的另一个原因：搜索页的交互式结果由浏览器脚本渲染，服务端 HTML 只给出
/// 前若干条；REST 接口一次可到位地返回 `owner/repo`、描述与语言。Token 只影响额度与鉴权，
/// 不改变结果语义——因此没配 Token 时仍走原来的抓页面通路，引擎保持可用。
fn github_api_results(
    options: &WebSearchOptions,
    query: &str,
    max_results: i64,
) -> Result<Vec<WebSearchResult>, ToolError> {
    let token = options.github_token.trim();
    if token.is_empty() {
        return Ok(Vec::new());
    }
    let url = build_url(
        GITHUB_SEARCH_ENDPOINT,
        &[
            ("q".to_string(), query.to_string()),
            (
                "per_page".to_string(),
                max_results.clamp(1, 100).to_string(),
            ),
        ],
    );
    // 指纹档案会补齐它自己那套导航头；Authorization 单独追加，避免被档案覆盖。
    let mut headers = options
        .transport
        .navigation_headers(&options.user_agent, None);
    headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    headers.push((
        "Accept".to_string(),
        "application/vnd.github+json".to_string(),
    ));
    headers.push((
        "X-GitHub-Api-Version".to_string(),
        GITHUB_API_VERSION.to_string(),
    ));
    let mut request = WebRequest::new(url, headers, timeout(options.timeout_seconds));
    request.proxy = resolve_proxy(&request.url, options);
    let response = options.transport.send(&request).map_err(|error| {
        ToolError::new(format!(
            "搜索失败（github）：{}",
            friendly_network_error(error.kind, &error.message)
        ))
    })?;
    if response.status >= 400 {
        return Err(ToolError::new(format!(
            "搜索失败（github）：{}",
            github_status_message(response.status)
        )));
    }
    parse_github_api_results(&response.text())
}

/// GitHub 检索接口的状态码文案：401/403 多与 Token 失效或额度耗尽有关，如实指路配置项。
fn github_status_message(status: u16) -> String {
    match status {
        401 => "GitHub Token 无效或已过期，请更新 config.toml 的 [web_search] github_token。"
            .to_string(),
        403 | 429 => "GitHub 接口额度已用尽或拒绝了本次请求（HTTP 403/429），\
可稍后重试，或确认 github_token 是否有效。"
            .to_string(),
        other => format!("GitHub 返回 HTTP {other}。"),
    }
}

/// 解析 GitHub 检索接口的响应：`items[]` 里每项是一个仓库。
fn parse_github_api_results(body: &str) -> Result<Vec<WebSearchResult>, ToolError> {
    let parsed: Value = serde_json::from_str(body).map_err(|error| {
        ToolError::new(format!("搜索失败（github）：响应不是合法 JSON：{error}"))
    })?;
    let items = parsed
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ToolError::new(format!(
                "搜索失败（github）：响应缺少 items 数组：{}",
                truncate(body, 200)
            ))
        })?;
    Ok(items
        .iter()
        .filter_map(|item| {
            let url = item.get("html_url").and_then(Value::as_str)?;
            let title = item
                .get("full_name")
                .and_then(Value::as_str)
                .unwrap_or(url)
                .to_string();
            let mut snippet = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if let Some(language) = item.get("language").and_then(Value::as_str) {
                snippet = format!("{snippet} · {language}")
                    .trim_start_matches(" · ")
                    .to_string();
            }
            if let Some(stars) = item.get("stargazers_count").and_then(Value::as_i64) {
                snippet = format!("{snippet} · ★{stars}");
            }
            Some(WebSearchResult {
                title,
                url: url.to_string(),
                snippet: snippet.trim_matches(' ').to_string(),
                published: date_of(item, &["pushed_at", "updated_at", "created_at"]),
            })
        })
        .collect())
}

/// 发布时间的候选字段名：各引擎叫法不同，按序取第一个能解析的。
///
/// 页面型引擎（DuckDuckGo 等）的结果里没有结构化日期，一律 `None`；接口型引擎多数给
/// RFC 3339 或 `YYYY-MM-DD`，两种都认。
fn date_of(item: &Value, fields: &[&str]) -> Option<i64> {
    fields.iter().find_map(|field| {
        let raw = item.get(*field).and_then(Value::as_str)?.trim();
        parse_date(raw)
    })
}

/// 把引擎给的日期文本折成 Unix 秒数：完整时间戳、纯日期与不带时区的写法都接受。
fn parse_date(raw: &str) -> Option<i64> {
    if raw.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return Some(parsed.timestamp());
    }
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, format) {
            return Some(naive.and_utc().timestamp());
        }
    }
    chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|naive| naive.and_utc().timestamp())
}

/// 接口型引擎的单路检索：返回结果（可能为空，截断与空结果判定交给调用方）。
///
/// AnySearch 与 Keenable 没有 Key 也照常请求（匿名额度），因此缺凭据的判定只对其余接口型引擎成立。
fn api_results(
    options: &WebSearchOptions,
    engine: &str,
    query: &str,
    max_results: i64,
) -> Result<Vec<WebSearchResult>, ToolError> {
    let api_key = options.api_key_for(engine).trim().to_string();
    if api_key.is_empty() && engine != ANYSEARCH_ENGINE && engine != KEENABLE_ENGINE {
        return Err(ToolError::new(format!(
            "缺少 {} 的 API Key：请在 config.toml 的 [web_search] 段填写 {}。",
            engine_label(engine),
            key_field(engine)
        )));
    }
    let (url, headers, payload) = api_request(options, engine, query, max_results, &api_key);
    // TinyFish 是唯一的 `GET` 通路（查询串带上条件，没有请求体）。
    let mut request = if engine == TINYFISH_ENGINE {
        WebRequest::new(url, headers, timeout(options.timeout_seconds))
    } else {
        WebRequest::post_json(url, headers, &payload, timeout(options.timeout_seconds))
    };
    request.proxy = resolve_proxy(&request.url, options);
    let response = options.transport.send(&request).map_err(|error| {
        ToolError::new(format!(
            "搜索失败（{engine}）：{}",
            friendly_network_error(error.kind, &error.message)
        ))
    })?;
    if response.status >= 400 {
        return Err(ToolError::new(format!(
            "搜索失败（{engine}）：{}",
            api_status_message(engine, response.status, &response.text())
        )));
    }
    let results = parse_api_results(engine, &response.text())?;
    Ok(results)
}

/// 一条引擎的请求三件套：地址、请求头与 JSON 请求体。
///
/// TinyFish 是唯一的 `GET` 通路：条件全在查询串里，请求体留空。
fn api_request(
    options: &WebSearchOptions,
    engine: &str,
    query: &str,
    max_results: i64,
    api_key: &str,
) -> (String, Vec<(String, String)>, String) {
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    if engine == TINYFISH_ENGINE {
        headers = vec![("X-API-Key".to_string(), api_key.to_string())];
        // 接口一次只回一页（默认 10 条），没有条数参数：`max_results` 由调用方在本地截断。
        let url = build_url(
            TINYFISH_ENDPOINT,
            &[("query".to_string(), query.to_string())],
        );
        return (url, headers, String::new());
    }
    if engine == GROK_ENGINE {
        // Responses API：把 `web_search` 当服务端工具交给模型，检索由它自己完成。
        // `no_inline_citations` 让正文不带 `[[N]](url)`，来源统一从顶层 `citations` 取。
        headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
        let payload = serde_json::json!({
            "model": options.grok_model(),
            "input": [{ "role": "user", "content": query }],
            "tools": [{ "type": "web_search" }],
            "include": ["no_inline_citations"],
            "store": false,
        });
        return (options.grok_endpoint(), headers, payload.to_string());
    }
    if engine == KEENABLE_ENGINE {
        // 有 Key 走正式接口；没有 Key 改打 `/public`——它必须带应用名头，否则 400。
        // 两条通道请求体与响应结构相同，差别只在额度：匿名按 IP 限流且共用公共池。
        let url = if api_key.is_empty() {
            headers.push((
                KEENABLE_PUBLIC_TITLE_HEADER.to_string(),
                KEENABLE_PUBLIC_TITLE.to_string(),
            ));
            KEENABLE_PUBLIC_ENDPOINT.to_string()
        } else {
            headers.push(("X-API-Key".to_string(), api_key.to_string()));
            KEENABLE_ENDPOINT.to_string()
        };
        let payload = serde_json::json!({
            "query": query,
            "max_results": max_results.clamp(1, KEENABLE_MAX_RESULTS),
            // 摘要默认可能上千字：截到够排序与引用即可，省令牌也省上下文。
            "snippet_max_length": KEENABLE_SNIPPET_MAX_LENGTH,
            // 卡片是 Keenable 自己写的答案，URL 只活一天；搜索结果要可复核的网页。
            "disable_cards": true,
        });
        return (url, headers, payload.to_string());
    }
    let payload = match engine {
        "exa" => {
            headers.push(("x-api-key".to_string(), api_key.to_string()));
            serde_json::json!({
                "query": query,
                "numResults": max_results,
                "contents": { "text": true },
            })
        }
        "firecrawl" => {
            headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
            serde_json::json!({
                "query": query,
                // v2 的 limit 必填范围是 1–100，超出会直接被 400 拒绝。
                "limit": max_results.clamp(1, 100),
            })
        }
        "anysearch" => {
            // 匿名调用不带 Authorization：带上无效 Key 会被直接 401，不回落到匿名额度。
            if !api_key.is_empty() {
                headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
            }
            serde_json::json!({
                "query": query,
                "max_results": max_results.clamp(1, ANYSEARCH_MAX_RESULTS),
            })
        }
        DEEPSEEK_ENGINE => {
            headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
            serde_json::json!({
                "query": query,
                "count": max_results.clamp(1, DEEPSEEK_MAX_RESULTS),
            })
        }
        _ => {
            headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
            serde_json::json!({
                "query": query,
                "max_results": max_results,
            })
        }
    };
    (endpoint_of(options, engine), headers, payload.to_string())
}

fn endpoint_of(options: &WebSearchOptions, engine: &str) -> String {
    match engine {
        "exa" => EXA_ENDPOINT.to_string(),
        "firecrawl" => FIRECRAWL_ENDPOINT.to_string(),
        "anysearch" => ANYSEARCH_ENDPOINT.to_string(),
        "tinyfish" => TINYFISH_ENDPOINT.to_string(),
        DEEPSEEK_ENGINE => options.deepseek_endpoint(),
        GROK_ENGINE => options.grok_endpoint(),
        KEENABLE_ENGINE => KEENABLE_ENDPOINT.to_string(),
        _ => TAVILY_ENDPOINT.to_string(),
    }
}

fn engine_label(engine: &str) -> &'static str {
    match engine {
        "exa" => "Exa",
        "firecrawl" => "Firecrawl",
        "anysearch" => "AnySearch",
        "tinyfish" => "TinyFish",
        DEEPSEEK_ENGINE => "DeepSeek",
        GROK_ENGINE => "Grok",
        KEENABLE_ENGINE => "Keenable",
        _ => "Tavily",
    }
}

/// 凭据所在的配置键名（缺凭据的报错文案用）。
fn key_field(engine: &str) -> &'static str {
    match engine {
        "exa" => "exa_api_key",
        "firecrawl" => "firecrawl_api_key",
        "anysearch" => "anysearch_api_key",
        "tinyfish" => "tinyfish_api_key",
        DEEPSEEK_ENGINE => "deepseek_api_key",
        GROK_ENGINE => "grok_api_key",
        KEENABLE_ENGINE => "keenable_api_key",
        _ => "tavily_api_key",
    }
}

/// 解析接口返回的结果数组；结构异常（不是 JSON、缺结果数组）如实报错。
///
/// Tavily / Exa 把列表放在 `results`，Firecrawl v2 放在 `data.web`，AnySearch 放在 `data.results`
/// （外层还带 `code`/`message` 与 `request_id`），TinyFish 与 Keenable 放在顶层 `results`。
fn parse_api_results(engine: &str, body: &str) -> Result<Vec<WebSearchResult>, ToolError> {
    if engine == GROK_ENGINE {
        return parse_grok_results(body);
    }
    let parsed: Value = serde_json::from_str(body).map_err(|error| {
        ToolError::new(format!("搜索失败（{engine}）：响应不是合法 JSON：{error}"))
    })?;
    if engine == "firecrawl" && parsed.get("success").and_then(Value::as_bool) == Some(false) {
        let reason = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        return Err(ToolError::new(format!(
            "搜索失败（firecrawl）：{}",
            if reason.is_empty() {
                "接口返回 success=false".to_string()
            } else {
                reason.to_string()
            }
        )));
    }
    let (field, items) = if engine == ANYSEARCH_ENGINE {
        // 业务码非 0 时 `data` 可能缺失或为空，按接口给的 message 报错。
        if let Some(code) = parsed.get("code").and_then(Value::as_i64) {
            if code != 0 {
                let message = parsed
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                return Err(ToolError::new(format!(
                    "搜索失败（{engine}）：{}",
                    if message.is_empty() {
                        format!("接口返回业务码 {code}")
                    } else {
                        message.to_string()
                    }
                )));
            }
        }
        let items = parsed
            .get("data")
            .and_then(|data| data.get("results"))
            .and_then(Value::as_array);
        ("data.results", items)
    } else if engine == "firecrawl" {
        let items = parsed
            .get("data")
            .and_then(|data| data.get("web"))
            .and_then(Value::as_array);
        ("data.web", items)
    } else {
        ("results", parsed.get("results").and_then(Value::as_array))
    };
    let items = items.ok_or_else(|| {
        ToolError::new(format!(
            "搜索失败（{engine}）：响应缺少 {field} 数组：{}",
            truncate(body.trim(), 200)
        ))
    })?;
    Ok(items
        .iter()
        .filter_map(|item| {
            let url = item.get("url").and_then(Value::as_str)?.trim().to_string();
            if url.is_empty() {
                return None;
            }
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            // Tavily 的摘要字段是 `content`；Exa 在 `contents.text` 下给正文；
            // Firecrawl 是 `description`（开了抓取时另有 `markdown`）；
            // AnySearch 的 `snippet` 是短摘要、`content` 是清洗后的正文，优先用短的；
            // TinyFish 只给 `snippet`。几个字段按序取第一个非空值，命中哪个都算。
            let snippet = item
                .get("snippet")
                .and_then(Value::as_str)
                .or_else(|| item.get("content").and_then(Value::as_str))
                .or_else(|| item.get("text").and_then(Value::as_str))
                .or_else(|| item.get("description").and_then(Value::as_str))
                .or_else(|| {
                    item.get("contents")
                        .and_then(|contents| contents.get("text"))
                        .and_then(Value::as_str)
                })
                .unwrap_or_default()
                .trim()
                .to_string();
            Some(WebSearchResult {
                title: if title.is_empty() { url.clone() } else { title },
                url,
                snippet: snippet.replace('\n', " "),
                published: date_of(
                    item,
                    &[
                        "published_date",
                        "publishedDate",
                        "published_at",
                        "publishedAt",
                        "date",
                        "created_at",
                    ],
                ),
            })
        })
        .collect())
}

/// Grok 的结果解析：来源在顶层 `citations`（URL 列表），标题与摘要在 `output[]` 的
/// `annotations` 与正文里。它没有逐条的结构化结果，因此每条只保证有 URL。
///
/// 优先用 `annotations` 里的 `url_citation`（带标题、以及对应正文片段）；没有时就退到
/// 纯 URL 列表并让标题等于 URL——与其余引擎「至少给出可访问的链接」保持一致。
fn parse_grok_results(body: &str) -> Result<Vec<WebSearchResult>, ToolError> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|error| ToolError::new(format!("搜索失败（grok）：响应不是合法 JSON：{error}")))?;
    if let Some(error) = parsed.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
            .unwrap_or_default()
            .trim();
        if !message.is_empty() {
            return Err(ToolError::new(format!("搜索失败（grok）：{message}")));
        }
    }
    // 先按 `citations` 定顺序（它是接口给的完整来源列表），标题暂时等于 URL。
    let mut collected: Vec<WebSearchResult> = Vec::new();
    if let Some(citations) = parsed.get("citations").and_then(Value::as_array) {
        for citation in citations {
            let Some(url) = citation.as_str().map(str::trim) else {
                continue;
            };
            if url.is_empty()
                || collected
                    .iter()
                    .any(|item| url_key(&item.url) == url_key(url))
            {
                continue;
            }
            collected.push(WebSearchResult {
                title: url.to_string(),
                url: url.to_string(),
                snippet: String::new(),
                published: None,
            });
        }
    }
    // 再用 `output[].content[].annotations` 补标题与摘要；没在 citations 里的也一并收下。
    let output_blocks: Vec<&Value> = parsed
        .get("output")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .flat_map(|item| {
                    item.get("content")
                        .and_then(Value::as_array)
                        .map(|content| content.as_slice())
                        .unwrap_or(&[])
                })
                .collect()
        })
        .unwrap_or_default();
    for block in output_blocks {
        let Some(annotations) = block.get("annotations").and_then(Value::as_array) else {
            continue;
        };
        for annotation in annotations {
            let Some(url) = annotation.get("url").and_then(Value::as_str) else {
                continue;
            };
            let url = url.trim();
            if url.is_empty() {
                continue;
            }
            let title = annotation
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .replace('\n', " ");
            let snippet = annotation
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .replace('\n', " ");
            match collected
                .iter_mut()
                .find(|item| url_key(&item.url) == url_key(url))
            {
                Some(existing) => {
                    if !title.is_empty() {
                        existing.title = title;
                    }
                    if existing.snippet.trim().is_empty() {
                        existing.snippet = snippet;
                    }
                }
                None => collected.push(WebSearchResult {
                    title: if title.is_empty() {
                        url.to_string()
                    } else {
                        title
                    },
                    url: url.to_string(),
                    snippet,
                    published: None,
                }),
            }
        }
    }
    if collected.is_empty() {
        return Err(ToolError::new(format!(
            "搜索失败（grok）：响应里既没有 citations 也没有引用标注：{}",
            truncate(body.trim(), 200)
        )));
    }
    Ok(collected)
}

fn api_status_message(engine: &str, status: u16, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|parsed| {
            parsed
                .get("detail")
                .and_then(|detail| detail.get("error"))
                .and_then(Value::as_str)
                .or_else(|| parsed.get("error").and_then(Value::as_str))
                // TinyFish 的错误信封是 `error.code` / `error.message`；同样只在单行时采信。
                .or_else(|| {
                    parsed
                        .get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(Value::as_str)
                        .filter(|text| !text.contains('\n'))
                })
                .or_else(|| parsed.get("detail").and_then(Value::as_str))
                // AnySearch 的错误信封是 `code`/`message`；402 的 message 里可能带自动下发的凭据，
                // 因此只在文案不含换行时采信，避免把密钥带进工具输出。
                .or_else(|| {
                    parsed
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|text| !text.contains('\n'))
                })
                .map(str::to_string)
        })
        .unwrap_or_else(|| truncate(body.trim(), 200));
    match status {
        401 | 403 => format!(
            "{} 拒绝访问（HTTP {status}），请检查 [web_search] 段里的 {}。",
            engine_label(engine),
            key_field(engine)
        ),
        402 => format!(
            "{} 的额度已用尽（HTTP 402），可稍后重试或在 [web_search] 段填写 {}。",
            engine_label(engine),
            key_field(engine)
        ),
        429 => "请求过于频繁（HTTP 429），请稍后重试。".to_string(),
        other if detail.is_empty() => format!("{} 返回 HTTP {other}。", engine_label(engine)),
        other => format!("{} 返回 HTTP {other}：{detail}", engine_label(engine)),
    }
}

/// `None` 表示自动检测系统代理；`Some("")` 表示禁用；其余为显式地址。
fn resolve_proxy(url: &str, options: &WebSearchOptions) -> Option<String> {
    match options.proxy.as_deref() {
        None => {
            let host = host_of(url).unwrap_or_default();
            if is_private_host(&host) {
                None
            } else {
                detect_windows_proxy()
            }
        }
        Some("") => None,
        Some(explicit) => Some(explicit.to_string()),
    }
}

fn timeout(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds.max(1.0))
}

fn format_results(engine: &str, query: &str, results: &[WebSearchResult], elapsed: f64) -> String {
    let mut lines = vec![format!(
        "来源：{engine}｜查询：{query}｜用时：{elapsed:.2}s｜共 {} 条",
        results.len()
    )];
    for (index, result) in results.iter().enumerate() {
        let title = result.title.trim().replace('\n', " ");
        // 接口型引擎缺标题时用 url 顶上（见 parse_api_results），此时不要再重复一行 url。
        if title.is_empty() || title == result.url {
            lines.push(format!("{}. {}", index + 1, result.url));
        } else {
            lines.push(format!("{}. {}", index + 1, truncate(&title, 150)));
            lines.push(format!("   {}", result.url));
        }
        let snippet = result.snippet.trim().replace('\n', " ");
        if !snippet.is_empty() {
            lines.push(format!("   {}", truncate(&snippet, 300)));
        }
    }
    lines.join("\n")
}

/// 混合搜索的输出：表头写明参与的渠道、去重掉多少条、哪些渠道失败。
fn format_mixed_results(
    served: &[&str],
    failures: &[String],
    query: &str,
    results: &[MergedResult],
    duplicates: usize,
    elapsed: f64,
) -> String {
    let mut lines = vec![format!(
        "来源：mixed（{}）｜查询：{query}｜用时：{elapsed:.2}s｜共 {} 条（去重 {duplicates} 条）",
        served.join("+"),
        results.len()
    )];
    if !failures.is_empty() {
        lines.push(format!("失败渠道：{}", failures.join("；")));
    }
    for (index, merged) in results.iter().enumerate() {
        let title = merged.result.title.trim().replace('\n', " ");
        if title.is_empty() || title == merged.result.url {
            lines.push(format!("{}. {}", index + 1, merged.result.url));
        } else {
            lines.push(format!("{}. {}", index + 1, truncate(&title, 150)));
            lines.push(format!("   {}", merged.result.url));
        }
        let snippet = merged.result.snippet.trim().replace('\n', " ");
        if !snippet.is_empty() {
            lines.push(format!("   {}", truncate(&snippet, 300)));
        }
        if merged.sources.len() > 1 {
            lines.push(format!("   来源：{}", merged.sources.join("+")));
        }
    }
    lines.join("\n")
}

pub fn truncate(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let mut head: String = chars[..limit.saturating_sub(1)].iter().collect();
    head.push('…');
    head
}

pub fn clamp_int(value: Option<&Value>, default: i64, minimum: i64, maximum: i64) -> i64 {
    let parsed = match value {
        Some(Value::Bool(flag)) => Some(i64::from(*flag)),
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|item| item.trunc() as i64)),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    parsed
        .map(|item| item.clamp(minimum, maximum))
        .unwrap_or(default)
}

pub fn clamp_float(value: Option<&Value>, default: f64, minimum: f64, maximum: f64) -> f64 {
    let parsed = match value {
        Some(Value::Bool(flag)) => Some(if *flag { 1.0 } else { 0.0 }),
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    parsed
        .map(|item| item.clamp(minimum, maximum))
        .unwrap_or(default)
}

/// `str(value or "").strip()` 的可用子集（数字与布尔也要能读成文本）。
fn argument_text(arguments: &Map<String, Value>, key: &str) -> String {
    match arguments.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(value) => scalar_text(value).trim().to_string(),
    }
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Bool(flag) => if *flag { "True" } else { "False" }.to_string(),
        other => omnicrawl_controllers::json::python_repr(other),
    }
}

#[cfg(test)]
mod tests {
    use super::super::web_rank::RankLane;
    use super::*;
    use crate::tools::web_transport::{WebError, WebResponse};
    use serde_json::json;
    use std::sync::Mutex;

    fn arguments(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    /// 引擎抓取的默认超时是 100 秒：留一条断言，避免以后被误改回旧值。
    #[test]
    fn default_timeout_is_one_hundred_seconds() {
        assert_eq!(DEFAULT_TIMEOUT_SECONDS, 100.0);
        assert_eq!(WebSearchOptions::default().timeout_seconds, 100.0);
    }

    /// 按 URL 片段分发的传输桩：命中不了任何路由就报连接失败（用来造单路失败）。
    struct RouteTransport {
        routes: Mutex<Vec<(String, String)>>,
        requests: Mutex<Vec<String>>,
    }

    impl RouteTransport {
        fn new(routes: &[(&str, &str)]) -> Self {
            Self {
                routes: Mutex::new(
                    routes
                        .iter()
                        .map(|(marker, body)| ((*marker).to_string(), (*body).to_string()))
                        .collect(),
                ),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn take_requests(&self) -> Vec<String> {
            std::mem::take(&mut *self.requests.lock().expect("请求锁"))
        }
    }

    impl WebTransport for RouteTransport {
        fn send(&self, request: &WebRequest) -> Result<WebResponse, WebError> {
            self.requests
                .lock()
                .expect("请求锁")
                .push(request.url.clone());
            let routes = self.routes.lock().expect("路由锁");
            for (marker, body) in routes.iter() {
                if request.url.contains(marker.as_str()) {
                    return Ok(WebResponse {
                        status: 200,
                        final_url: request.url.clone(),
                        body: body.clone().into_bytes(),
                        headers: Vec::new(),
                    });
                }
            }
            Err(WebError::new(WebErrorKind::Connect, "没有匹配的路由"))
        }
    }

    /// 混合搜索用例的选项：桩 + 关代理 + 不重试 + 串行（请求集合可比）。
    fn route_options(transport: Arc<RouteTransport>) -> WebSearchOptions {
        WebSearchOptions {
            transport,
            proxy: Some(String::new()),
            max_retries: 0,
            mixed_parallelism: 1,
            ..WebSearchOptions::default()
        }
    }

    /// 设置里选了综合搜索的选项。
    fn mixed_options(transport: Arc<RouteTransport>) -> WebSearchOptions {
        WebSearchOptions {
            default_engine: MIXED_ENGINE.to_string(),
            ..route_options(transport)
        }
    }

    /// 混合搜索里「该渠道参与、但一条结果都没解析出来」用的页面。
    const EMPTY_PAGE: &str = "<html><body>没有结果</body></html>";

    /// GitHub 搜索页的一份样例：一条 `owner/repo` 结果，另带话题链接（不得被当成结果）。
    const GITHUB_PAGE: &str = r#"<div class="resultRow__x"><h3 class="header__y"><div class="search-title title__z">
<a class="prc-Link" href="/rwf2/Rocket"><span>rwf2/Rocket</span></a></div></h3>
<div class="Content__a"><span>A <em>web</em> <em>framework</em> for Rust.</span></div>
<ul class="footer__b"><li><a href="/topics/rust">rust</a></li></ul></div>"#;
    /// 把输出里的耗时字段抹平（真实时钟读数不参与断言）。
    fn normalize(text: &str) -> String {
        Regex::new(r"用时：[\d.]+s")
            .expect("耗时正则")
            .replace_all(text, "用时：{ELAPSED}s")
            .to_string()
    }

    #[test]
    fn strip_tags_decodes_entities_and_collapses_space() {
        assert_eq!(
            strip_tags("<b>标题</b>&amp;\n  正文&nbsp;结尾"),
            "标题 & 正文 结尾"
        );
    }

    #[test]
    fn duckduckgo_redirects_are_unwrapped() {
        assert_eq!(
            clean_duckduckgo_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fb&rut=x"),
            "https://example.com/b"
        );
    }

    #[test]
    fn captcha_pages_are_refused() {
        let error = check_interception("<html>Please verify you're human</html>")
            .expect_err("拦截特征应当被识别");
        assert!(error.message.contains("人机验证"), "{}", error.message);
        // AWS WAF 挑战页（无 JS 客户端拿到的挑战页）同样按拦截处理。
        assert!(check_interception("<noscript>JavaScript is disabled</noscript>").is_err());
        // 正常页面里的同名词不算拦截：HF 的 `captchaApiKey`、GitHub 的 `octocaptcha…` 特性名。
        assert!(check_interception(
            r#"{"captchaApiKey":"5bd0","features":["octocaptcha_origin"]}"#
        )
        .is_ok());
        assert!(check_interception("<html><body><li>正常结果</li></body></html>").is_ok());
    }

    #[test]
    fn engine_comes_from_config_and_query_is_validated_before_any_request() {
        let options = WebSearchOptions::default();
        assert_eq!(
            web_search(&options, &arguments(json!({"query": " "})))
                .expect_err("空查询应当被拒绝")
                .message,
            "query 不能为空。"
        );
        // 引擎不再由参数决定：传进来的 engine 一律无作用，连非法值都不报错。
        let transport = Arc::new(RouteTransport::new(&[(
            "duckduckgo.com",
            r#"<a class="result__a" href="https://a.example">甲</a>"#,
        )]));
        let options = route_options(Arc::clone(&transport));
        for engine in ["not_an_engine", "yahoo", "bing", "tavily"] {
            let output = web_search(
                &options,
                &arguments(json!({"query": "x", "engine": engine})),
            )
            .expect("engine 参数不该影响结果");
            assert!(
                output.starts_with("来源：duckduckgo｜"),
                "engine={engine} 时仍按设置的 duckduckgo 搜索：{output}"
            );
        }
    }

    #[test]
    fn max_results_defaults_to_the_cap_and_is_clamped() {
        assert_eq!(MAX_RESULTS_PER_ENGINE, 50);
        // 没给 max_results：默认就是上限（50）。
        assert_eq!(
            clamp_int(None, MAX_RESULTS_PER_ENGINE, 1, MAX_RESULTS_PER_ENGINE),
            50
        );
        // 超出上限夹到 50，下限夹到 1。
        assert_eq!(
            clamp_int(
                Some(&json!(99)),
                MAX_RESULTS_PER_ENGINE,
                1,
                MAX_RESULTS_PER_ENGINE
            ),
            50
        );
        assert_eq!(
            clamp_int(
                Some(&json!(0)),
                MAX_RESULTS_PER_ENGINE,
                1,
                MAX_RESULTS_PER_ENGINE
            ),
            1
        );
    }

    #[test]
    fn duckduckgo_endpoint_carries_the_region() {
        let (url, params) = endpoint("duckduckgo", "rust", None);
        assert_eq!(url, "https://html.duckduckgo.com/html/");
        assert!(
            params.contains(&("q".to_string(), "rust".to_string())),
            "{params:?}"
        );
        assert!(
            params.contains(&("kl".to_string(), "cn-zh".to_string())),
            "{params:?}"
        );
    }

    #[test]
    fn page_engines_use_their_site_search_endpoints() {
        let (url, params) = endpoint("github", "rust", None);
        assert_eq!(url, "https://github.com/search");
        assert!(params.contains(&("type".to_string(), "repositories".to_string())));
        assert!(params.contains(&("q".to_string(), "rust".to_string())));

        let (url, params) = endpoint("arxiv", "rust", None);
        assert_eq!(url, "https://arxiv.org/search/");
        assert!(params.contains(&("searchtype".to_string(), "all".to_string())));
        assert!(params.contains(&("query".to_string(), "rust".to_string())));

        let (url, params) = endpoint("huggingface", "bert", None);
        assert_eq!(url, "https://huggingface.co/models");
        assert_eq!(params, vec![("search".to_string(), "bert".to_string())]);
    }

    #[test]
    fn github_search_rows_become_owner_repo_results() {
        let html = GITHUB_PAGE;
        let results = parse_results("github", html);
        assert_eq!(results.len(), 1);
        // 高亮标签直接删掉而不是换成空格：`rust-web-framework` 不能被切成 `rust - web`。
        assert_eq!(results[0].title, "rwf2/Rocket");
        assert_eq!(results[0].url, "https://github.com/rwf2/Rocket");
        assert_eq!(results[0].snippet, "A web framework for Rust.");

        // 语言、话题等附属链接（非 `/owner/repo`）不得被当成结果。
        let noise = r#"<div class="resultRow__x"><a href="/topics/rust">rust</a></div>"#;
        assert!(parse_results("github", noise).is_empty());
    }

    #[test]
    fn arxiv_results_prefer_the_full_abstract_and_skip_broken_blocks() {
        let html = r#"<li class="arxiv-result">
<p class="list-title is-inline-block"><a href="https://arxiv.org/abs/2610.22367">arXiv:2610.22367</a></p>
<p class="title is-5 mathjax">Discovering <span class="search-hit mathjax">large</span> models</p>
<p class="abstract mathjax"><span class="abstract-short">短摘要&hellip;</span>
<span class="abstract-full">完整摘要文本</span></p></li>
<li class="arxiv-result"><p class="title is-5">缺链接</p></li>"#;
        let results = parse_results("arxiv", html);
        assert_eq!(results.len(), 1, "缺链接的结果块应当被跳过");
        assert_eq!(results[0].title, "Discovering large models");
        assert_eq!(results[0].url, "https://arxiv.org/abs/2610.22367");
        assert_eq!(results[0].snippet, "完整摘要文本");
    }

    #[test]
    fn huggingface_cards_keep_the_meta_line_as_snippet() {
        let html = r#"<article class="overview-card-wrapper group/repo"><a href="/google-bert/bert-base-cased">
<header><h4 class="text-md">google-bert/bert-base-cased</h4></header>
<div class="mr-1 flex items-center overflow-hidden whitespace-nowrap text-sm"><svg></svg>Fill-Mask
<span>•</span> 0.1B <span>•</span> Updated Feb 19, 2024</div></a></article>"#;
        let results = parse_results("huggingface", html);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "google-bert/bert-base-cased");
        assert_eq!(
            results[0].url,
            "https://huggingface.co/google-bert/bert-base-cased"
        );
        assert_eq!(
            results[0].snippet,
            "Fill-Mask • 0.1B • Updated Feb 19, 2024"
        );
    }

    #[test]
    fn default_engine_comes_from_config_and_falls_back() {
        let mut options = WebSearchOptions::default();
        assert_eq!(
            options.resolve_default_engine(),
            "duckduckgo",
            "缺配置时用 duckduckgo"
        );
        options.default_engine = "  Tavily ".to_string();
        assert_eq!(
            options.resolve_default_engine(),
            "tavily",
            "配置值大小写与空白都归一"
        );
        options.default_engine = "not_an_engine".to_string();
        assert_eq!(
            options.resolve_default_engine(),
            "duckduckgo",
            "配置被改坏时回落到无需凭据的默认引擎"
        );
        // 新引擎也是合法配置值：不再落到兜底分支。
        options.default_engine = " HuggingFace ".to_string();
        assert_eq!(options.resolve_default_engine(), "huggingface");
    }

    #[test]
    fn configured_engine_wins_over_the_argument() {
        // 配成 mixed：传什么 engine 都走综合搜索。
        let transport = Arc::new(RouteTransport::new(&[
            (
                "duckduckgo.com",
                r#"<a class="result__a" href="https://a.example">甲</a>"#,
            ),
            ("github.com", EMPTY_PAGE),
            ("arxiv.org", EMPTY_PAGE),
            ("huggingface.co", EMPTY_PAGE),
            (
                "api.anysearch.com",
                r#"{"code":0,"message":"ok","data":{"results":[]}}"#,
            ),
        ]));
        let options = WebSearchOptions {
            default_engine: "mixed".to_string(),
            ..route_options(Arc::clone(&transport))
        };
        for engine in ["tavily", "unknown"] {
            let output = web_search(
                &options,
                &arguments(json!({"query": "rust", "engine": engine})),
            )
            .expect("engine 参数不该影响结果");
            assert!(
                output.starts_with("来源：mixed（"),
                "engine={engine} 时应当走综合搜索：{output}"
            );
            let requests = transport.take_requests();
            assert!(
                requests.iter().any(|url| url.contains("duckduckgo.com")),
                "{requests:?}"
            );
        }

        // 配成单一引擎同理：参数不得把它顶掉。
        let single = Arc::new(RouteTransport::new(&[(
            "arxiv.org",
            r#"<li class="arxiv-result">
<p class="list-title is-inline-block"><a href="https://arxiv.org/abs/2610.00001">arXiv:2610.00001</a></p>
<p class="title is-5 mathjax">甲</p></li>"#,
        )]));
        let options = WebSearchOptions {
            default_engine: "arxiv".to_string(),
            ..route_options(Arc::clone(&single))
        };
        let output = web_search(
            &options,
            &arguments(json!({"query": "rust", "engine": "tavily"})),
        )
        .expect("配置的 arxiv 应当生效");
        assert!(output.starts_with("来源：arxiv｜"), "{output}");
        let requests = single.take_requests();
        assert!(
            requests.iter().all(|url| url.contains("arxiv.org")),
            "{requests:?}"
        );
    }

    #[test]
    fn api_engines_require_their_own_key_before_any_request() {
        let engine_options = |engine: &str| WebSearchOptions {
            default_engine: engine.to_string(),
            ..WebSearchOptions::default()
        };
        assert_eq!(
            web_search(&engine_options("tavily"), &arguments(json!({"query": "x"})))
                .expect_err("缺 Tavily 密钥应当被拒绝")
                .message,
            "缺少 Tavily 的 API Key：请在 config.toml 的 [web_search] 段填写 tavily_api_key。"
        );
        assert_eq!(
            web_search(&engine_options("exa"), &arguments(json!({"query": "x"})))
                .expect_err("缺 Exa 密钥应当被拒绝")
                .message,
            "缺少 Exa 的 API Key：请在 config.toml 的 [web_search] 段填写 exa_api_key。"
        );
        assert_eq!(
            web_search(&engine_options("firecrawl"), &arguments(json!({"query": "x"})))
                .expect_err("缺 Firecrawl 密钥应当被拒绝")
                .message,
            "缺少 Firecrawl 的 API Key：请在 config.toml 的 [web_search] 段填写 firecrawl_api_key。"
        );
        assert_eq!(
            web_search(
                &engine_options("tinyfish"),
                &arguments(json!({"query": "x"}))
            )
            .expect_err("缺 TinyFish 密钥应当被拒绝")
            .message,
            "缺少 TinyFish 的 API Key：请在 config.toml 的 [web_search] 段填写 tinyfish_api_key。"
        );
        // 只有 Tavily 的密钥时，Exa 仍然缺凭据（各把钥匙不互相顶替）。
        let only_tavily = WebSearchOptions {
            tavily_api_key: "tvly-x".to_string(),
            ..WebSearchOptions::default()
        };
        for engine in ["exa", "firecrawl"] {
            let options = WebSearchOptions {
                default_engine: engine.to_string(),
                ..only_tavily.clone()
            };
            assert!(
                web_search(&options, &arguments(json!({"query": "x"}))).is_err(),
                "{engine} 不该借用 Tavily 的密钥"
            );
        }
    }

    #[test]
    fn anysearch_works_without_a_key_and_uses_it_when_present() {
        let body = r#"{"code":0,"message":"success","data":{"results":[
            {"title":"甲","url":"https://a.example","snippet":"摘要甲"}
        ]}}"#;
        let anonymous_transport = Arc::new(RouteTransport::new(&[("api.anysearch.com", body)]));
        let anonymous = WebSearchOptions {
            default_engine: "anysearch".to_string(),
            ..route_options(Arc::clone(&anonymous_transport))
        };
        let output = web_search(&anonymous, &arguments(json!({"query": "rust"})))
            .expect("没有 Key 也应当走匿名通路");
        assert!(
            normalize(&output).starts_with("来源：anysearch｜查询：rust"),
            "{output}"
        );
        assert_eq!(anonymous_transport.take_requests().len(), 1);

        // 匿名时不得带 Authorization：带上无效 Key 会被直接 401，不回落匿名额度。
        let (_, headers, payload) =
            api_request(&WebSearchOptions::default(), "anysearch", "rust", 3, "");
        assert!(
            !headers.iter().any(|(name, _)| name == "Authorization"),
            "{headers:?}"
        );
        let request_body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(request_body["max_results"], 3);

        // 配了 Key 就走 Bearer。
        let (_, headers, _) = api_request(
            &WebSearchOptions::default(),
            "anysearch",
            "rust",
            3,
            "as-key",
        );
        assert_eq!(
            headers,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), "Bearer as-key".to_string()),
            ]
        );
    }

    #[test]
    fn anysearch_clamps_max_results_to_the_interface_cap() {
        // 接口硬限制 1–10，超出会被上游 400；本地先夹住，避免调用方传 50 就必然失败。
        let (_, _, payload) = api_request(
            &WebSearchOptions::default(),
            "anysearch",
            "rust",
            MAX_RESULTS_PER_ENGINE,
            "",
        );
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["max_results"], ANYSEARCH_MAX_RESULTS);
    }

    #[test]
    fn anysearch_results_come_from_the_nested_data_array() {
        let body = r#"{"code":0,"message":"success","request_id":"r-1","data":{"results":[
            {"title":"甲","url":"https://a.example","snippet":"短摘要","content":"正文"},
            {"title":"乙","url":"https://b.example","content":"只有正文"},
            {"url":"https://c.example"},
            {"title":"没 url","url":""}
        ],"metadata":{"total_results":3}}}"#;
        let results = parse_api_results("anysearch", body).expect("AnySearch 结构");
        assert_eq!(results.len(), 3, "没有 url 的条目应当被丢弃");
        assert_eq!(results[0].snippet, "短摘要", "snippet 优先于 content");
        assert_eq!(results[1].snippet, "只有正文", "缺 snippet 时退到 content");
        assert_eq!(results[2].title, "https://c.example", "缺标题时用 url 顶上");

        // 业务码非 0：按接口给的 message 报错，而不是当作「缺数组」。
        let error = parse_api_results("anysearch", r#"{"code":-1,"message":"Query is required."}"#)
            .expect_err("业务码非 0 应当报错");
        assert_eq!(error.message, "搜索失败（anysearch）：Query is required.");
    }

    #[test]
    fn anysearch_quota_errors_point_at_the_optional_key() {
        let quota = api_status_message(
            "anysearch",
            402,
            r#"{"code":-1,"message":"Quota exhausted."}"#,
        );
        assert!(quota.contains("额度已用尽"), "{quota}");
        assert!(quota.contains("anysearch_api_key"), "{quota}");
        // 402 的 message 可能带自动下发的凭据（多行），不得原样带进工具输出。
        let leaky = api_status_message(
            "anysearch",
            402,
            "{\"code\":-1,\"message\":\"auto generated\\napi_key=SECRET\"}",
        );
        assert!(!leaky.contains("SECRET"), "{leaky}");

        let unauthorized = api_status_message(
            "anysearch",
            401,
            r#"{"code":-1,"message":"Invalid API key."}"#,
        );
        assert!(unauthorized.contains("anysearch_api_key"), "{unauthorized}");
    }

    /// DeepSeek：`POST` + Bearer，请求体是 `query` / `count`；结果在顶层 `results`。
    #[test]
    fn deepseek_uses_count_in_the_body_and_reads_top_level_results() {
        let (url, headers, payload) = api_request(
            &WebSearchOptions::default(),
            "deepseek",
            "rust 工具",
            8,
            "ds-key",
        );
        assert_eq!(url, "https://api.deepseek.com/v1/tools/search");
        assert_eq!(
            headers,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), "Bearer ds-key".to_string()),
            ]
        );
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["query"], "rust 工具");
        assert_eq!(body["count"], 8, "DeepSeek 的条数参数叫 count");

        let response = r#"{"results":[
            {"rerank_score":2.4,"title":"甲","url":"https://a.example","snippet":"短摘要",
             "summary":"长摘要","content":"","site_name":"站点","authority":3},
            {"title":"乙","url":"https://b.example","summary":"只有长摘要"},
            {"title":"没 url","url":""}
        ]}"#;
        let results = parse_api_results("deepseek", response).expect("DeepSeek 结构");
        assert_eq!(results.len(), 2, "没有 url 的条目应当被丢弃");
        assert_eq!(
            results[0].snippet, "短摘要",
            "snippet 优先于 content 与 summary"
        );
        assert_eq!(
            results[1].snippet, "",
            "DeepSeek 的长摘要在 summary 里，不当作 snippet"
        );
    }

    /// DeepSeek 自定义地址原样使用：第三方网关接入不需要改代码。
    #[test]
    fn deepseek_honours_a_custom_endpoint() {
        let options = WebSearchOptions {
            deepseek_search_url: "https://gateway.example/v1/tools/search".to_string(),
            ..WebSearchOptions::default()
        };
        let (url, _, _) = api_request(&options, "deepseek", "x", 3, "k");
        assert_eq!(url, "https://gateway.example/v1/tools/search");
    }

    /// Grok：Responses API 的 `web_search` 工具，模型与地址都可自定义。
    #[test]
    fn grok_uses_the_responses_web_search_tool() {
        let options = WebSearchOptions::default();
        let (url, headers, payload) = api_request(&options, "grok", "rust 工具", 5, "xai-key");
        assert_eq!(url, "https://api.x.ai/v1/responses");
        assert_eq!(
            headers,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), "Bearer xai-key".to_string()),
            ]
        );
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["model"], DEFAULT_GROK_MODEL);
        assert_eq!(body["tools"][0]["type"], "web_search");
        assert_eq!(body["input"][0]["content"], "rust 工具");
        assert_eq!(body["include"][0], "no_inline_citations");

        let custom = WebSearchOptions {
            grok_search_url: "https://gateway.example/v1/responses".to_string(),
            grok_model: "grok-custom".to_string(),
            ..WebSearchOptions::default()
        };
        let (url, _, payload) = api_request(&custom, "grok", "x", 3, "k");
        assert_eq!(url, "https://gateway.example/v1/responses");
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["model"], "grok-custom", "模型名可自定义");
    }

    /// Grok 的来源在顶层 `citations`，标题与摘要优先取 `annotations`。
    #[test]
    fn grok_reads_citations_and_annotation_titles() {
        let body = r#"{
            "citations":["https://a.example","https://b.example","https://c.example"],
            "output":[
                {"type":"reasoning","content":[]},
                {"type":"message","content":[
                    {"type":"output_text","text":"回答正文","annotations":[
                        {"type":"url_citation","url":"https://b.example","title":"乙站","start_index":0,"end_index":3}
                    ]}
                ]}
            ]
        }"#;
        let results = parse_grok_results(body).expect("Grok 结构");
        assert_eq!(results.len(), 3, "citations 里的来源应当全部保留");
        assert_eq!(results[0].url, "https://a.example");
        assert_eq!(
            results[0].title, "https://a.example",
            "没有标注时标题用 URL"
        );
        assert_eq!(results[1].url, "https://b.example");
        assert_eq!(results[1].title, "乙站", "标注给了标题就用它");

        // 只有 citations、没有任何标注：仍然给出可访问的链接。
        let bare = parse_grok_results(r#"{"citations":["https://x.example"]}"#)
            .expect("只有 citations 也应可用");
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].url, "https://x.example");

        // 两者都没有：如实报错，不返回空结果当作「搜索成功」。
        let error = parse_grok_results(r#"{"output":[]}"#).expect_err("没有来源应当报错");
        assert!(error.message.contains("citations"), "{}", error.message);

        // 错误信封优先按其 message 报错。
        let error = parse_grok_results(r#"{"error":{"message":"invalid api key"}}"#)
            .expect_err("错误信封应当报错");
        assert_eq!(error.message, "搜索失败（grok）：invalid api key");
    }

    /// 新增的两个接口型引擎同样在混合理参与（有凭据时）。
    #[test]
    fn deepseek_and_grok_join_mixed_search_when_configured() {
        let options = WebSearchOptions {
            deepseek_api_key: "ds".to_string(),
            grok_api_key: "xai".to_string(),
            ..WebSearchOptions::default()
        };
        let engines = mixed_engines(&options, &[]);
        assert!(engines.contains(&"deepseek"), "{engines:?}");
        assert!(engines.contains(&"grok"), "{engines:?}");

        // 没凭据时不参与：它们没有匿名通道。
        let bare = mixed_engines(&WebSearchOptions::default(), &[]);
        assert!(!bare.contains(&"deepseek"), "{bare:?}");
        assert!(!bare.contains(&"grok"), "{bare:?}");
    }

    /// Keenable 匿名也能单独用，但综合搜索要它参与就得配 Key：匿名额度是出口 IP 共享的公共池。
    #[test]
    fn keenable_joins_mixed_search_only_with_a_key() {
        let bare = mixed_engines(&WebSearchOptions::default(), &[]);
        assert!(!bare.contains(&"keenable"), "{bare:?}");
        let configured = WebSearchOptions {
            keenable_api_key: "keen-key".to_string(),
            ..WebSearchOptions::default()
        };
        let engines = mixed_engines(&configured, &[]);
        assert_eq!(engines, vec!["duckduckgo", "anysearch", "keenable"]);
    }

    /// Keenable 两条通道：带 Key 打 `/v1/search` 并加 `X-API-Key`；
    /// 不带 Key 改打 `/v1/search/public`，必须附应用名头（缺它就是 400）。
    #[test]
    fn keenable_switches_between_the_keyed_and_public_endpoints() {
        let (url, headers, payload) = api_request(
            &WebSearchOptions::default(),
            "keenable",
            "rust 工具",
            8,
            "keen-key",
        );
        assert_eq!(url, KEENABLE_ENDPOINT);
        assert_eq!(
            headers,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("X-API-Key".to_string(), "keen-key".to_string()),
            ]
        );
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["query"], "rust 工具");
        assert_eq!(body["max_results"], 8);
        assert_eq!(
            body["disable_cards"], true,
            "卡片 URL 只活一天，结果里不要它"
        );

        let (url, headers, _) =
            api_request(&WebSearchOptions::default(), "keenable", "rust", 3, "");
        assert_eq!(url, KEENABLE_PUBLIC_ENDPOINT);
        assert!(
            headers.contains(&(
                KEENABLE_PUBLIC_TITLE_HEADER.to_string(),
                KEENABLE_PUBLIC_TITLE.to_string()
            )),
            "匿名通道缺应用名头会被 400 拒绝：{headers:?}"
        );
        assert!(
            !headers.iter().any(|(name, _)| name == "X-API-Key"),
            "匿名通道不该带 Key：{headers:?}"
        );
    }

    #[test]
    fn keenable_works_without_a_key_and_clamps_max_results() {
        let body = r#"{"query":"rust","mode":"pro","results":[
            {"title":"甲","url":"https://a.example","description":"","snippet":"摘要甲"},
            {"title":"乙","url":"https://b.example","snippet":"摘要乙"}
        ]}"#;
        let transport = Arc::new(RouteTransport::new(&[("api.keenable.ai", body)]));
        let options = WebSearchOptions {
            default_engine: "keenable".to_string(),
            ..route_options(Arc::clone(&transport))
        };
        let output =
            web_search(&options, &arguments(json!({"query": "rust"}))).expect("没有 Key 也能搜索");
        assert!(
            normalize(&output).starts_with("来源：keenable｜查询：rust"),
            "{output}"
        );
        let requests = transport.take_requests();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].contains("/v1/search/public"),
            "没有 Key 时走匿名通道：{requests:?}"
        );

        // 接口硬限制 1–50：本地先夹住，避免调用方传了越界值就必然 400。
        let (_, _, payload) = api_request(
            &WebSearchOptions::default(),
            "keenable",
            "rust",
            MAX_RESULTS_PER_ENGINE + 40,
            "k",
        );
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["max_results"], KEENABLE_MAX_RESULTS);
    }

    /// Keenable 的结果在顶层 `results`，摘要字段是 `snippet`，没有 `description` 时也不为空。
    #[test]
    fn keenable_reads_top_level_results() {
        let body = r#"{"query":"rust","mode":"pro","results":[
            {"title":"甲","url":"https://a.example","description":"","snippet":"摘要甲"},
            {"url":"https://b.example","snippet":"缺标题"},
            {"title":"没 url","url":""}
        ]}"#;
        let results = parse_api_results("keenable", body).expect("Keenable 结构");
        assert_eq!(results.len(), 2, "没有 url 的条目应当被丢弃");
        assert_eq!(results[0].title, "甲");
        assert_eq!(results[0].snippet, "摘要甲");
        assert_eq!(results[1].title, "https://b.example", "缺标题时用 url 顶上");

        let error = parse_api_results("keenable", r#"{"mode":"pro"}"#)
            .expect_err("缺 results 数组应当报错");
        assert!(error.message.contains("results"), "{}", error.message);
    }

    /// Keenable 的 Key 可留空（匿名可用），因此缺凭据不报错；显式配错 Key 才由 401 指路。
    #[test]
    fn keenable_key_is_optional_but_a_rejected_key_points_at_the_field() {
        assert_eq!(WebSearchOptions::default().api_key_for("Keenable"), "");
        let options = WebSearchOptions {
            keenable_api_key: " keen-key ".to_string(),
            ..WebSearchOptions::default()
        };
        assert_eq!(options.api_key_for("keenable"), " keen-key ");

        let unauthorized = api_status_message(
            "keenable",
            401,
            r#"{"error":"Invalid key","code":"invalid_api_key","message":"Invalid API key."}"#,
        );
        assert!(unauthorized.contains("keenable_api_key"), "{unauthorized}");
    }

    #[test]
    fn api_requests_carry_engine_specific_url_headers_and_body() {
        let options = WebSearchOptions::default();
        let (url, headers, payload) = api_request(&options, "tavily", "rust 工具", 3, "tvly-key");
        assert_eq!(url, "https://api.tavily.com/search");
        assert_eq!(
            headers,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), "Bearer tvly-key".to_string()),
            ]
        );
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["query"], "rust 工具");
        assert_eq!(body["max_results"], 3);

        let (url, headers, payload) = api_request(&options, "exa", "rust 工具", 4, "exa-key");
        assert_eq!(url, "https://api.exa.ai/search");
        assert_eq!(
            headers,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("x-api-key".to_string(), "exa-key".to_string()),
            ]
        );
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["query"], "rust 工具");
        assert_eq!(body["numResults"], 4);
        assert_eq!(body["contents"]["text"], true);

        let (url, headers, payload) = api_request(&options, "firecrawl", "rust 工具", 5, "fc-key");
        assert_eq!(url, "https://api.firecrawl.dev/v2/search");
        assert_eq!(
            headers,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), "Bearer fc-key".to_string()),
            ]
        );
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["query"], "rust 工具");
        assert_eq!(body["limit"], 5);

        // v2 的 limit 上限 100：超出时收紧到合法范围内，避免被接口 400 拒绝。
        let (_, _, payload) = api_request(&options, "firecrawl", "rust 工具", 500, "fc-key");
        let body: Value = serde_json::from_str(&payload).expect("请求体是 JSON");
        assert_eq!(body["limit"], 100);
    }

    /// TinyFish：`GET` + `X-API-Key`，查询串带 query，没有请求体。
    #[test]
    fn tinyfish_uses_a_get_request_with_the_api_key_header() {
        let (url, headers, payload) = api_request(
            &WebSearchOptions::default(),
            "tinyfish",
            "rust 工具",
            20,
            "tf-key",
        );
        assert_eq!(
            url,
            "https://api.search.tinyfish.ai/?query=rust+%E5%B7%A5%E5%85%B7"
        );
        assert_eq!(
            headers,
            vec![("X-API-Key".to_string(), "tf-key".to_string())]
        );
        assert_eq!(payload, "");

        let body = r#"{"query":"rust","results":[
            {"position":1,"site_name":"a.example","title":"甲","url":"https://a.example","snippet":"摘要甲"},
            {"title":"乙","url":"https://b.example"},
            {"title":"没 url","url":""}
        ],"total_results":3,"page":0}"#;
        // 记下方法、地址与请求头：GET 与 POST 的区别只能从请求本身看出来。
        struct MethodTransport {
            body: String,
            requests: Mutex<Vec<(String, String, Vec<(String, String)>)>>,
        }
        impl WebTransport for MethodTransport {
            fn send(&self, request: &WebRequest) -> Result<WebResponse, WebError> {
                self.requests.lock().expect("请求锁").push((
                    request.method.clone(),
                    request.url.clone(),
                    request.headers.clone(),
                ));
                Ok(WebResponse {
                    status: 200,
                    final_url: request.url.clone(),
                    body: self.body.clone().into_bytes(),
                    headers: Vec::new(),
                })
            }
        }
        let transport = Arc::new(MethodTransport {
            body: body.to_string(),
            requests: Mutex::new(Vec::new()),
        });
        let options = WebSearchOptions {
            transport: Arc::clone(&transport) as Arc<dyn WebTransport>,
            proxy: Some(String::new()),
            max_retries: 0,
            default_engine: "tinyfish".to_string(),
            tinyfish_api_key: "tf-key".to_string(),
            ..WebSearchOptions::default()
        };
        let output = web_search(&options, &arguments(json!({"query": "rust"})))
            .expect("配了 Key 应当能检索");
        assert!(
            normalize(&output).starts_with("来源：tinyfish｜查询：rust"),
            "{output}"
        );
        assert!(output.contains("2. 乙\n   https://b.example"), "{output}");
        assert!(!output.contains("没 url"), "{output}");

        let requests = transport.requests.lock().expect("请求锁");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "GET");
        assert_eq!(requests[0].1, "https://api.search.tinyfish.ai/?query=rust");
        assert!(
            requests[0]
                .2
                .iter()
                .any(|(name, value)| name == "X-API-Key" && value == "tf-key"),
            "{:?}",
            requests[0].2
        );
    }

    /// 引擎给的日期字段名各不相同：常见的几种都要能解析出来。
    #[test]
    fn api_results_read_published_dates() {
        let tavily = r#"{"results":[
            {"title":"甲","url":"https://a.example","published_date":"2026-11-01"},
            {"title":"乙","url":"https://b.example"}
        ]}"#;
        let results = parse_api_results("tavily", tavily).expect("Tavily 结构");
        assert_eq!(results[0].published, parse_date("2026-11-01"));
        assert_eq!(results[1].published, None, "没给日期时留空");

        // RFC 3339 与不带时区的写法都认。
        assert!(parse_date("2026-11-01T10:20:30Z").is_some());
        assert!(parse_date("2026-11-01 10:20:30").is_some());
        assert_eq!(parse_date(""), None);
        assert_eq!(parse_date("不是日期"), None);
    }

    #[test]
    fn api_results_cover_both_shapes_and_skip_broken_items() {
        let tavily = r#"{"results":[
            {"title":"甲","url":"https://a.example","content":"摘要甲"},
            {"title":"靠 url 兜底","url":"https://b.example"},
            {"title":"没 url","url":""},
            {"title":"缺字段"}
        ]}"#;
        let results = parse_api_results("tavily", tavily).expect("Tavily 结构");
        assert_eq!(results.len(), 2, "没有 url 的条目应当被丢弃");
        assert_eq!(results[0].title, "甲");
        assert_eq!(results[0].snippet, "摘要甲");
        assert_eq!(
            results[1].title, "靠 url 兜底",
            "缺摘要时留下空串而不是报错"
        );

        let exa = r#"{"results":[{"title":"乙","url":"https://c.example","text":"正文乙"}]}"#;
        let results = parse_api_results("exa", exa).expect("Exa 结构");
        assert_eq!(results[0].snippet, "正文乙");

        // Exa 也可能把正文放在嵌套的 `contents.text` 里，一并认。
        let nested = r#"{"results":[{"url":"https://d.example","contents":{"text":"嵌套正文"}}]}"#;
        let results = parse_api_results("exa", nested).expect("Exa 嵌套结构");
        assert_eq!(results[0].snippet, "嵌套正文");
        assert_eq!(results[0].title, "https://d.example", "缺标题时用 url 顶上");

        // Firecrawl v2 的结果在 `data.web` 里，摘要字段是 `description`。
        let firecrawl = r#"{"success":true,"data":{"web":[
            {"title":"丙","url":"https://e.example","description":"摘要丙"},
            {"url":"https://f.example"}
        ]}}"#;
        let results = parse_api_results("firecrawl", firecrawl).expect("Firecrawl 结构");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].snippet, "摘要丙");
        assert_eq!(results[1].title, "https://f.example");

        // v2 回包里 success=false 时带着 error，按 error 原文报错。
        let failed = parse_api_results(
            "firecrawl",
            r#"{"success":false,"error":"Invalid API key"}"#,
        )
        .expect_err("success=false 应当报错");
        assert!(
            failed.message.contains("Invalid API key"),
            "{}",
            failed.message
        );

        let error = parse_api_results("tavily", "not json").expect_err("非 JSON 应当报错");
        assert!(
            error.message.contains("响应不是合法 JSON"),
            "{}",
            error.message
        );
        let error = parse_api_results("tavily", r#"{"answer":"x"}"#).expect_err("缺 results");
        assert!(
            error.message.contains("缺少 results 数组"),
            "{}",
            error.message
        );
        let error =
            parse_api_results("firecrawl", r#"{"success":true}"#).expect_err("缺 data.web 数组");
        assert!(
            error.message.contains("缺少 data.web 数组"),
            "{}",
            error.message
        );
    }

    #[test]
    fn github_api_results_keep_token_rate_limit_but_optional() {
        // 没有 Token：不请求接口，交由抓页面通路处理（返回空，由调用方决定跳过）。
        let transport = Arc::new(RouteTransport::new(&[(
            "api.github.com",
            r#"{"items":[{"full_name":"rwf2/Rocket","html_url":"https://github.com/rwf2/Rocket"}]}"#,
        )]));
        let options = route_options(Arc::clone(&transport));
        let results = github_api_results(&options, "rocket", 10).expect("无 Token 不该报错");
        assert!(results.is_empty(), "无 Token 时不走 REST 通路");
        assert!(
            transport.take_requests().is_empty(),
            "无 Token 时不应发起接口请求"
        );
    }

    #[test]
    fn github_token_routes_through_the_rest_interface() {
        let body = r#"{"total_count":1,"incomplete_results":false,"items":[
            {"full_name":"rwf2/Rocket","html_url":"https://github.com/rwf2/Rocket",
             "description":"异步 Web 框架","language":"Rust","stargazers_count":12345}
        ]}"#;
        let transport = Arc::new(RouteTransport::new(&[("api.github.com", body)]));
        let options = WebSearchOptions {
            github_token: "ghp_fixture".to_string(),
            ..route_options(Arc::clone(&transport))
        };
        let results = github_api_results(&options, "rocket", 10).expect("REST 通路应当成功");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "rwf2/Rocket");
        assert_eq!(results[0].url, "https://github.com/rwf2/Rocket");
        assert!(results[0].snippet.contains("异步 Web 框架"));
        assert!(results[0].snippet.contains("Rust"));
        assert!(results[0].snippet.contains("★12345"));
    }

    #[test]
    fn github_search_uses_the_rest_interface_only_when_a_token_exists() {
        // 同一份桩：带 Token 命中 api.github.com，不带 Token 命中网页搜索页。
        let transport = Arc::new(RouteTransport::new(&[
            (
                "api.github.com",
                r#"{"items":[{"full_name":"api/repo","html_url":"https://github.com/api/repo"}]}"#,
            ),
            ("github.com/search", GITHUB_PAGE),
        ]));
        let with_token = WebSearchOptions {
            github_token: "ghp_fixture".to_string(),
            ..route_options(Arc::clone(&transport))
        };
        let results = channel_results(&with_token, "github", "repo", 10, None).expect("带 Token");
        assert_eq!(results[0].url, "https://github.com/api/repo");

        let without_token = route_options(Arc::clone(&transport));
        let results =
            channel_results(&without_token, "github", "repo", 10, None).expect("无 Token");
        assert_eq!(
            results[0].url, "https://github.com/rwf2/Rocket",
            "无 Token 时仍走页面通路"
        );
    }

    #[test]
    fn github_api_errors_point_at_the_token_field() {
        let unauthorized = github_status_message(401);
        assert!(unauthorized.contains("github_token"), "{unauthorized}");
        let limited = github_status_message(429);
        assert!(limited.contains("额度"), "{limited}");
        let error = parse_github_api_results("not json").expect_err("非 JSON 应当报错");
        assert!(
            error.message.contains("响应不是合法 JSON"),
            "{}",
            error.message
        );
        let error = parse_github_api_results(r#"{"total_count":0}"#).expect_err("缺 items");
        assert!(
            error.message.contains("缺少 items 数组"),
            "{}",
            error.message
        );
    }

    #[test]
    fn api_status_messages_explain_auth_and_rate_limits() {
        let unauthorized = api_status_message(
            "tavily",
            401,
            r#"{"detail":{"error":"Unauthorized: missing or invalid API key."}}"#,
        );
        assert!(unauthorized.contains("Tavily 拒绝访问"), "{unauthorized}");
        assert!(unauthorized.contains("tavily_api_key"), "{unauthorized}");

        let exa_forbidden = api_status_message("exa", 403, r#"{"error":"forbidden"}"#);
        assert!(exa_forbidden.contains("exa_api_key"), "{exa_forbidden}");

        let limited = api_status_message("tavily", 429, "");
        assert!(limited.contains("请求过于频繁"), "{limited}");

        let bad_request =
            api_status_message("tavily", 400, r#"{"detail":{"error":"Invalid topic."}}"#);
        assert_eq!(
            bad_request, "Tavily 返回 HTTP 400：Invalid topic.",
            "带明细的错误应当原样带出"
        );
    }

    /// 清掉 grok 的凭据（地址与模型也留空）之后，综合搜索就不能再打 grok 的接口。
    ///
    /// `grok_search_url` / `grok_model` 留空只是回落内置默认值，并不影响参与与否；
    /// 判定只看凭据。凭据一旦能删掉，这条路径就随之关闭。
    #[test]
    fn grok_leaves_mixed_search_once_its_credential_is_cleared() {
        let configured = WebSearchOptions {
            grok_search_url: String::new(),
            grok_model: String::new(),
            grok_api_key: "xai-key".to_string(),
            ..WebSearchOptions::default()
        };
        assert!(
            mixed_engines(&configured, &[]).contains(&"grok"),
            "有凭据时参与：地址与模型留空也不影响"
        );

        let cleared = WebSearchOptions {
            grok_api_key: String::new(),
            ..configured
        };
        assert_eq!(
            mixed_engines(&cleared, &[]),
            vec!["duckduckgo", "anysearch"],
            "凭据清空后综合搜索不再包含 grok"
        );
    }

    #[test]
    fn mixed_engines_default_to_generic_channels_only() {
        let options = WebSearchOptions::default();
        assert_eq!(
            mixed_engines(&options, &[]),
            vec!["duckduckgo", "anysearch"],
            "综合搜索默认只跑通用抓页面渠道，外加可匿名调用的 anysearch；垂直渠道默认不掺进来"
        );
        let configured = WebSearchOptions {
            tavily_api_key: "tvly-x".to_string(),
            firecrawl_api_key: " fc-x ".to_string(),
            ..WebSearchOptions::default()
        };
        assert_eq!(
            mixed_engines(&configured, &[]),
            vec!["duckduckgo", "tavily", "firecrawl", "anysearch"],
            "已配凭据的接口型渠道按固定顺序追加，未配的跳过（anysearch 始终在列）"
        );

        // TinyFish 没有匿名通道：不配 Key 就不参与，配了才追加。
        let with_tinyfish = WebSearchOptions {
            tinyfish_api_key: "tf-x".to_string(),
            ..WebSearchOptions::default()
        };
        assert_eq!(
            mixed_engines(&with_tinyfish, &[]),
            vec!["duckduckgo", "anysearch", "tinyfish"]
        );
    }

    #[test]
    fn vertical_channels_join_mixed_only_when_named() {
        let options = WebSearchOptions::default();
        // 点名顺序不影响结果顺序：一律按固定次序排在默认渠道之后。
        assert_eq!(
            mixed_engines(&options, &["huggingface", "github"]),
            vec!["duckduckgo", "github", "huggingface", "anysearch"]
        );
        assert_eq!(
            mixed_engines(&options, &["arxiv"]),
            vec!["duckduckgo", "arxiv", "anysearch"]
        );
        assert_eq!(
            mixed_engines(&options, &["github", "arxiv", "huggingface"]),
            vec!["duckduckgo", "github", "arxiv", "huggingface", "anysearch"]
        );
    }

    #[test]
    fn sources_argument_accepts_list_text_and_ignores_unknown_names() {
        let names =
            |value: Value| optional_sources(&arguments(json!({"query": "x", "sources": value})));
        assert_eq!(names(json!(["github"])), vec!["github"]);
        assert_eq!(names(json!("arxiv, GitHub")), vec!["github", "arxiv"]);
        assert_eq!(
            names(json!(["huggingface", "huggingface"])),
            vec!["huggingface"],
            "重复点名只加一路"
        );
        // 非垂直渠道名与引擎名都不该生效：sources 只管「加哪几路垂直渠道」。
        assert!(names(json!(["tavily", "duckduckgo", "mixed"])).is_empty());
        assert!(optional_sources(&arguments(json!({"query": "x"}))).is_empty());
    }

    #[test]
    fn mixed_search_merges_channels_and_dedupes_by_url() {
        let transport = Arc::new(RouteTransport::new(&[
            (
                "duckduckgo.com",
                r#"<a class="result__a" href="https://a.example/x/">甲</a>
<a class="result__a" href="https://c.example">丙</a>"#,
            ),
            (
                "api.tavily.com",
                r#"{"results":[{"title":"丁","url":"https://d.example","content":"摘要丁"}]}"#,
            ),
            (
                "api.anysearch.com",
                r#"{"code":0,"message":"success","data":{"results":[
                    {"title":"甲的另一份","url":"https://a.example/x","snippet":"来自 anysearch"},
                    {"title":"乙","url":"https://b.example/","snippet":"只出现在 anysearch"},
                    {"title":"戊","url":"https://e.example","snippet":"摘要戊"}
                ]}}"#,
            ),
            // 其余抓页面渠道不再默认参与；这里只给 duckduckgo 与已经配凭据的接口型渠道路由。
        ]));
        let options = WebSearchOptions {
            tavily_api_key: "tvly-x".to_string(),
            ..mixed_options(transport.clone())
        };
        let output = web_search(
            &options,
            &arguments(json!({"query": "rust", "max_results": 5})),
        )
        .expect("混合搜索应当成功");

        // DuckDuckGo + 已配凭据的 tavily + 始终参与的 anysearch 三路请求；
        // 没配凭据的 exa / firecrawl 不请求，未点名的垂直渠道也不请求。
        let requests = transport.take_requests();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(requests.iter().any(|url| url.contains("duckduckgo.com")));
        assert!(requests.iter().any(|url| url.contains("api.tavily.com")));
        assert!(requests.iter().any(|url| url.contains("api.anysearch.com")));
        assert!(!requests.iter().any(|url| url.contains("github.com")));
        assert!(!requests.iter().any(|url| url.contains("arxiv.org")));
        assert!(!requests.iter().any(|url| url.contains("huggingface.co")));
        assert!(!requests.iter().any(|url| url.contains("api.exa.ai")));

        // `https://a.example/x` 与 `https://a.example/x/` 是同一份：两路合并后来源标注齐全。
        let normalized = normalize(&output);
        assert!(
            normalized.starts_with("来源：mixed（duckduckgo+tavily+anysearch）｜查询：rust｜用时：{ELAPSED}s｜共 5 条（去重 1 条）"),
            "{normalized}"
        );
        assert!(
            normalized.contains(
                "1. 甲\n   https://a.example/x/\n   来自 anysearch\n   来源：duckduckgo+anysearch"
            ),
            "{normalized}"
        );
        assert!(
            normalized.contains("4. 乙\n   https://b.example/"),
            "{normalized}"
        );
        assert!(
            normalized.contains("2. 丙\n   https://c.example"),
            "{normalized}"
        );
        assert!(
            normalized.contains("3. 丁\n   https://d.example\n   摘要丁"),
            "{normalized}"
        );
        assert!(
            normalized.contains("5. 戊\n   https://e.example\n   摘要戊"),
            "{normalized}"
        );
        assert!(
            !normalized.contains("甲的另一份"),
            "先到的标题保留：{normalized}"
        );
        assert!(
            !normalized.contains("失败渠道"),
            "给了路由的渠道都不该失败：{normalized}"
        );
    }

    #[test]
    fn sources_argument_adds_vertical_channels_to_the_request_set() {
        let transport = Arc::new(RouteTransport::new(&[
            ("duckduckgo.com", EMPTY_PAGE),
            ("github.com", EMPTY_PAGE),
            ("arxiv.org", EMPTY_PAGE),
            ("huggingface.co", EMPTY_PAGE),
            (
                "api.anysearch.com",
                r#"{"code":0,"message":"ok","data":{"results":[{"title":"甲","url":"https://a.example"}]}}"#,
            ),
        ]));
        let options = mixed_options(Arc::clone(&transport));
        let output = web_search(
            &options,
            &arguments(json!({"query": "rust", "sources": ["arxiv", "github"]})),
        )
        .expect("混合搜索应当成功");

        let requests = transport.take_requests();
        assert!(
            requests.iter().any(|url| url.contains("github.com")),
            "点名 github 应当请求它：{requests:?}"
        );
        assert!(
            requests.iter().any(|url| url.contains("arxiv.org")),
            "点名 arxiv 应当请求它：{requests:?}"
        );
        assert!(
            !requests.iter().any(|url| url.contains("huggingface.co")),
            "没点名的 huggingface 不参与：{requests:?}"
        );
        let normalized = normalize(&output);
        assert!(
            normalized.starts_with("来源：mixed（duckduckgo+github+arxiv+anysearch）｜"),
            "{normalized}"
        );
    }

    #[test]
    fn mixed_search_without_max_results_has_no_total_cap() {
        // 两路各 10 条且 URL 全不相同：每路排序后保留 5 条，合计 10 条，没有固定总数上限。
        let ddg: String = (0..10)
            .map(|index| {
                format!(r#"<a class="result__a" href="https://ddg.example/{index}">乙{index}</a>"#)
            })
            .collect();
        let anysearch: String = format!(
            r#"{{"code":0,"message":"success","data":{{"results":[{}]}}}}"#,
            (0..10)
                .map(|index| format!(
                    r#"{{"title":"甲{index}","url":"https://any.example/{index}","snippet":"摘要甲{index}"}}"#
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        let transport = Arc::new(RouteTransport::new(&[
            ("duckduckgo.com", &ddg),
            ("api.anysearch.com", &anysearch),
        ]));
        let options = mixed_options(transport);
        let output =
            web_search(&options, &arguments(json!({"query": "rust"}))).expect("混合搜索应当成功");
        let normalized = normalize(&output);
        assert!(
            normalized.contains("共 10 条（去重 0 条）"),
            "每路保留 5 条、两路共 10 条，不该另有总上限：{normalized}"
        );
        assert!(normalized.contains("10. 甲4"), "{normalized}");
    }

    #[test]
    fn mixed_search_takes_ten_per_channel_even_with_a_larger_max_results() {
        // `max_results` 只收窄总数，不会把每路抬高：duckduckgo 给了 20 条也先压到 10 条，
        // 排序后每路保留 5 条。
        let ddg: String = (0..20)
            .map(|index| {
                format!(r#"<a class="result__a" href="https://ddg.example/{index}">甲{index}</a>"#)
            })
            .collect();
        let transport = Arc::new(RouteTransport::new(&[("duckduckgo.com", &ddg)]));
        let options = mixed_options(transport);
        let output = web_search(
            &options,
            &arguments(json!({"query": "rust", "max_results": 30})),
        )
        .expect("混合搜索应当成功");
        let normalized = normalize(&output);
        assert!(
            normalized.contains("共 5 条（去重 0 条）"),
            "每路先取 10 条再保留 5 条：{normalized}"
        );
        assert!(normalized.contains("甲0"), "{normalized}");
        assert!(
            !normalized.contains("甲10"),
            "第 10 条之后的候选不参与排序：{normalized}"
        );
    }

    #[test]
    fn mixed_search_keeps_five_per_channel() {
        // 两路各 10 条：排序后每路只留前 5 条，合计 10 条（不是 5 条总量）。
        let ddg: String = (0..10)
            .map(|index| {
                format!(
                    r#"<a class="result__a" href="https://ddg.example/{index}">乙{index}</a>
<a class="result__snippet">rust 摘要乙{index}</a>"#
                )
            })
            .collect();
        let anysearch: String = format!(
            r#"{{"code":0,"message":"success","data":{{"results":[{}]}}}}"#,
            (0..10)
                .map(|index| format!(
                    r#"{{"title":"甲{index}","url":"https://any.example/{index}","snippet":"rust 摘要甲{index}"}}"#
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        let transport = Arc::new(RouteTransport::new(&[
            ("duckduckgo.com", &ddg),
            ("api.anysearch.com", &anysearch),
        ]));
        let options = mixed_options(transport);
        let output =
            web_search(&options, &arguments(json!({"query": "rust"}))).expect("混合搜索应当成功");
        let normalized = normalize(&output);
        assert!(
            normalized.contains("共 10 条（去重 0 条）"),
            "两路各 5 条 = 10 条：{normalized}"
        );
        // 本地不介入重排：名次就是引擎原顺序，取前五。
        for kept in ["甲0", "甲4", "乙0", "乙4"] {
            assert!(normalized.contains(kept), "应保留 {kept}：{normalized}");
        }
        for dropped in ["甲5", "乙5", "乙9"] {
            assert!(
                !normalized.contains(dropped),
                "应截掉 {dropped}：{normalized}"
            );
        }
    }

    #[test]
    fn mixed_search_truncates_to_max_results_after_merging() {
        let transport = Arc::new(RouteTransport::new(&[(
            "duckduckgo.com",
            r#"<a class="result__a" href="https://a.example">甲</a>
<a class="result__a" href="https://b.example">乙</a>
<a class="result__a" href="https://c.example">丙</a>"#,
        )]));
        let options = mixed_options(transport);
        let output = web_search(
            &options,
            &arguments(json!({"query": "rust", "max_results": 2})),
        )
        .expect("混合搜索应当成功");
        let normalized = normalize(&output);
        assert!(normalized.contains("共 2 条（去重 0 条）"), "{normalized}");
        assert!(normalized.contains("https://b.example"), "{normalized}");
        assert!(!normalized.contains("https://c.example"), "{normalized}");
    }

    #[test]
    fn mixed_search_reports_failed_channels_but_keeps_the_rest() {
        // 除 duckduckgo 外的渠道都没有路由：它们失败，duckduckgo 仍然给出结果。
        let transport = Arc::new(RouteTransport::new(&[(
            "duckduckgo.com",
            r#"<a class="result__a" href="https://a.example">甲</a>"#,
        )]));
        let options = WebSearchOptions {
            tavily_api_key: "tvly-x".to_string(),
            ..mixed_options(transport)
        };
        let output = web_search(&options, &arguments(json!({"query": "rust"})))
            .expect("单路失败不该让整次搜索失败");
        let normalized = normalize(&output);
        assert!(
            normalized.contains("来源：mixed（duckduckgo）｜查询：rust"),
            "{normalized}"
        );
        assert!(
            normalized.contains("失败渠道：tavily：无法连接到搜索引擎（网络不可达）。"),
            "{normalized}"
        );
        // 未点名的垂直渠道默认不参与，因此也不会出现在失败清单里。
        for engine in ["github", "arxiv", "huggingface"] {
            assert!(
                !normalized.contains(&format!("{engine}：无法连接到搜索引擎（网络不可达）。")),
                "{engine} 默认不参与综合搜索：{normalized}"
            );
        }
        // AnySearch 始终参与，因此它连不上时也会如实出现在失败清单里。
        assert!(
            normalized.contains("anysearch：无法连接到搜索引擎（网络不可达）。"),
            "{normalized}"
        );
        assert!(normalized.contains("https://a.example"), "{normalized}");
    }

    #[test]
    fn mixed_search_fails_only_when_every_channel_fails() {
        let transport = Arc::new(RouteTransport::new(&[]));
        let options = mixed_options(transport);
        let error = web_search(&options, &arguments(json!({"query": "rust"})))
            .expect_err("全部渠道失败应当报错");
        assert!(
            error
                .message
                .starts_with("混合搜索全部渠道均未返回结果：duckduckgo："),
            "{}",
            error.message
        );
        assert!(error.message.contains("anysearch："), "{}", error.message);
        assert!(
            !error.message.contains("github："),
            "未点名的垂直渠道不该出现在失败清单里：{}",
            error.message
        );
    }

    #[test]
    fn mixed_search_reports_when_no_channel_has_results() {
        // 所有默认渠道都能打开但一条结果都解析不出来；anysearch 匿名请求返回空列表。
        let transport = Arc::new(RouteTransport::new(&[
            ("duckduckgo.com", EMPTY_PAGE),
            (
                "api.anysearch.com",
                r#"{"code":0,"message":"success","data":{"results":[]}}"#,
            ),
        ]));
        let options = mixed_options(transport);
        let error = web_search(&options, &arguments(json!({"query": "rust"})))
            .expect_err("没有任何结果应当报错");
        assert_eq!(
            error.message,
            "未找到相关搜索结果（已请求 duckduckgo、anysearch）。"
        );
    }

    #[test]
    fn mixed_search_skips_uncallable_channels_instead_of_failing() {
        // 未配 tavily 凭据：它根本不参与，也不会出现在失败清单里（anysearch 匿名仍参与）。
        let transport = Arc::new(RouteTransport::new(&[
            (
                "duckduckgo.com",
                r#"<a class="result__a" href="https://b.example">乙</a>"#,
            ),
            (
                "api.anysearch.com",
                r#"{"code":0,"message":"success","data":{"results":[
                    {"title":"丙","url":"https://c.example","snippet":"摘要丙"}
                ]}}"#,
            ),
        ]));
        let options = mixed_options(transport.clone());
        let output =
            web_search(&options, &arguments(json!({"query": "rust"}))).expect("抓页面渠道都该成功");
        let normalized = normalize(&output);
        assert!(
            normalized.contains("来源：mixed（duckduckgo+anysearch）"),
            "{normalized}"
        );
        assert!(!normalized.contains("失败渠道"), "{normalized}");
        let requests = transport.take_requests();
        assert_eq!(
            requests.len(),
            2,
            "只请求默认渠道与 anysearch：{requests:?}"
        );
        assert!(
            !requests
                .iter()
                .any(|url| url.contains("api.tavily.com") || url.contains("api.exa.ai")),
            "{requests:?}"
        );
    }

    /// 逐站点判定的桩：按候选文本里的 URL 序号给出综合置信度，并可指定某个站点判定失败。
    ///
    /// 判定是并发的，因此桩按**候选内容**认站点，而不是按调用顺序——否则「第 2 个失败」
    /// 在并发下会落到随机一个，测试结论不稳定。
    struct StubJudge {
        /// URL 序号在这些值里时返回 `Err`（模拟该站点判定不可用）。
        failing: Vec<usize>,
        /// URL 序号 → 综合置信度；未列出的按 `default_confidence`。
        scores: Mutex<Vec<(usize, f64)>>,
        default_confidence: f64,
        /// 每次判定的输入，按到达顺序记录（并发下顺序不定）。
        judged: Mutex<Vec<String>>,
    }

    impl StubJudge {
        /// 默认全部给同一个置信度（排序完全由原始名次决定）。
        fn uniform(confidence: f64) -> Arc<Self> {
            Arc::new(Self {
                failing: Vec::new(),
                scores: Mutex::new(Vec::new()),
                default_confidence: confidence,
                judged: Mutex::new(Vec::new()),
            })
        }

        /// 指定某些站点的置信度，其余为 0。
        fn scored(entries: &[(usize, f64)]) -> Arc<Self> {
            Arc::new(Self {
                failing: Vec::new(),
                scores: Mutex::new(entries.to_vec()),
                default_confidence: 0.0,
                judged: Mutex::new(Vec::new()),
            })
        }

        fn failing(entries: Vec<usize>) -> Arc<Self> {
            Arc::new(Self {
                failing: entries,
                scores: Mutex::new(Vec::new()),
                default_confidence: 0.0,
                judged: Mutex::new(Vec::new()),
            })
        }

        /// 判过的站点（URL 序号），升序。
        fn judged_sites(&self) -> Vec<usize> {
            let mut sites: Vec<usize> = self
                .judged
                .lock()
                .expect("记录未被毒化")
                .iter()
                .map(|text| candidate_index(text))
                .collect();
            sites.sort_unstable();
            sites
        }
    }

    /// 从候选文本里取 URL 序号（`candidate_text` 的第二行是链接）。
    fn candidate_index(text: &str) -> usize {
        text.split("example.com/")
            .nth(1)
            .and_then(|rest| {
                rest.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .ok()
            })
            .unwrap_or(usize::MAX)
    }

    impl super::super::web_rank::SiteJudge for StubJudge {
        fn judge(
            &self,
            request: &super::super::web_rank::JudgeRequest<'_>,
        ) -> Result<super::super::web_rank::SiteConfidence, String> {
            let site = request
                .state
                .get("site")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let index = candidate_index(&site);
            self.judged.lock().expect("记录未被毒化").push(site);
            if self.failing.contains(&index) {
                return Err("该站点判定不可用".to_string());
            }
            let composite = self
                .scores
                .lock()
                .expect("记录未被毒化")
                .iter()
                .find(|(site, _)| *site == index)
                .map(|(_, score)| *score)
                .unwrap_or(self.default_confidence);
            // 三级各自取与综合置信度相同的值：综合置信度就是它的乘积，桩只需要控制结果。
            Ok(super::super::web_rank::SiteConfidence {
                relevance: 1.0,
                degree: composite,
                purpose: 1.0,
            })
        }
    }

    /// 排序运行期：给一个桩判定器，开关与渠道齐备。
    fn rank_options(judge: Arc<StubJudge>) -> Arc<WebRankOptions> {
        Arc::new(WebRankOptions {
            enabled: true,
            channel: Some(super::super::decision_search::RerankChannel {
                mode: "jev".to_string(),
                model: "jev-latest".to_string(),
                base_url: "http://127.0.0.1:1".to_string(),
                api_key: "jv_test".to_string(),
                retry_count: 0,
            }),
            masking: None,
            judge,
        })
    }

    /// 造 n 条结果：标题带序号，摘要里带上查询词（本地覆盖度打平时按原顺序）。
    fn results(count: usize) -> Vec<WebSearchResult> {
        (0..count)
            .map(|index| WebSearchResult {
                title: format!("结果{index}"),
                url: format!("https://example.com/{index}"),
                snippet: format!("rust 摘要 {index}"),
                published: None,
            })
            .collect()
    }

    /// 无日期的候选时间序列：时间这一路整路缺席，名次只由原始排序与决策模型决定。
    fn no_dates(count: usize) -> Vec<Option<i64>> {
        vec![None; count]
    }

    /// 同一条结果的候选文本，但去掉摘要里的查询词：确认查询词本身不再影响名次。
    ///
    /// 保留链接：决策桩按链接里的序号认候选。
    fn without_query(result: &WebSearchResult) -> String {
        format!(
            "{}\n{}\n{}",
            result.title,
            result.url,
            result.snippet.replace("rust", "").trim()
        )
    }

    fn duckduckgo_page(count: usize) -> String {
        let blocks: String = (0..count)
            .map(|index| {
                format!(
                    r#"<a class="result__a" href="https://example.com/{index}">结果{index}</a>
<a class="result__snippet">rust 摘要 {index}</a>"#
                )
            })
            .collect();
        format!("<html><body>{blocks}</body></html>")
    }

    /// 开关关着：只按搜索原始排序，绝不调用决策模型。
    #[test]
    fn weighted_lane_orders_without_the_decision_model() {
        let options = WebSearchOptions::default();
        let items = results(MIXED_RESULTS_PER_CHANNEL as usize);
        let texts: Vec<String> = items.iter().map(candidate_text).collect();
        let ranking = channel_ranking(
            &options.rerank,
            &json!({"query": "rust"}),
            &texts,
            &no_dates(texts.len()),
            0,
        )
        .expect("原始名次总是可用");
        assert_eq!(ranking.lane, RankLane::Weighted, "开关关着时只有原始排序");
        assert_eq!(ranking.order, (0..texts.len()).collect::<Vec<_>>());
    }

    /// 摘要里出现查询词也不改变名次：联网搜索不再做本地词面打分。
    #[test]
    fn query_words_do_not_affect_the_weighted_lane() {
        let items = results(MIXED_RESULTS_PER_CHANNEL as usize);
        let texts: Vec<String> = items.iter().map(candidate_text).collect();
        let ranking = channel_ranking(
            &WebSearchOptions::default().rerank,
            &json!({"query": "rust"}),
            &texts,
            &no_dates(texts.len()),
            0,
        )
        .expect("原始名次总是可用");
        assert_eq!(ranking.order, (0..texts.len()).collect::<Vec<_>>());
    }

    /// 决策模型关着：名次就是搜索原始排序，与候选文本无关。
    #[test]
    fn switch_off_keeps_the_source_order() {
        let items = results(MIXED_RESULTS_PER_CHANNEL as usize);
        let texts: Vec<String> = items.iter().map(without_query).collect();
        let ranking = channel_ranking(
            &WebSearchOptions::default().rerank,
            &json!({"query": "rust"}),
            &texts,
            &no_dates(texts.len()),
            0,
        )
        .expect("原始名次总是可用");
        assert_eq!(ranking.lane, RankLane::Weighted);
        assert_eq!(ranking.order, (0..texts.len()).collect::<Vec<_>>());
    }

    #[test]
    fn channel_ranking_skips_when_too_few_candidates() {
        let judge = StubJudge::uniform(1.0);
        let options = WebSearchOptions {
            rerank: rank_options(judge.clone()),
            ..WebSearchOptions::default()
        };
        let few: Vec<String> = results(RERANK_KEEP_PER_CHANNEL)
            .iter()
            .map(candidate_text)
            .collect();
        assert!(channel_ranking(
            &options.rerank,
            &json!({"query": "rust"}),
            &few,
            &no_dates(few.len()),
            0,
        )
        .is_none());
        assert!(judge.judged_sites().is_empty(), "候选太少时不该判定");
    }

    /// 决策模型开着：每个站点单独并发判定，综合置信度高的排在前面。
    #[test]
    fn decision_lane_ranks_by_composite_confidence() {
        let items = results(MIXED_RESULTS_PER_CHANNEL as usize);
        let texts: Vec<String> = items.iter().map(without_query).collect();
        // 只有第 6 个站点判定为高度符合：原始名次最靠后也能被顶上来。
        let judge = StubJudge::scored(&[(6, 1.0)]);
        let options = WebSearchOptions {
            rerank: rank_options(judge.clone()),
            ..WebSearchOptions::default()
        };
        let ranking = channel_ranking(
            &options.rerank,
            &json!({"query": "rust"}),
            &texts,
            &no_dates(texts.len()),
            0,
        )
        .expect("决策模型开启时应当排出来");
        assert_eq!(ranking.lane, RankLane::Decision, "开关开着时接入决策模型");
        assert_eq!(ranking.order[0], 6, "综合置信度最高的排第一");
        // 一次一路、一个站点一个请求：判过的站点就是整条候选。
        assert_eq!(judge.judged_sites(), (0..texts.len()).collect::<Vec<_>>());
    }

    /// 判定全部失败：退回搜索原始排序，搜索不失败。
    #[test]
    fn decision_failures_fall_back_to_the_weighted_lane() {
        let items = results(MIXED_RESULTS_PER_CHANNEL as usize);
        let texts: Vec<String> = items.iter().map(candidate_text).collect();
        let judge = StubJudge::failing((0..texts.len()).collect());
        let options = WebSearchOptions {
            rerank: rank_options(judge.clone()),
            ..WebSearchOptions::default()
        };
        let ranking = channel_ranking(
            &options.rerank,
            &json!({"query": "rust"}),
            &texts,
            &no_dates(texts.len()),
            0,
        )
        .expect("判定失败时仍应用原始排序");
        assert_eq!(ranking.lane, RankLane::Weighted, "判定不可用时只剩原始排序");
        assert_eq!(ranking.order[0], 0, "按原始名次排");
    }

    /// 只有部分站点判定失败：失败的按已判定项的均值参与，不埋到最后也不凭空加分。
    #[test]
    fn partially_failed_sites_take_the_judged_mean() {
        let items = results(MIXED_RESULTS_PER_CHANNEL as usize);
        let texts: Vec<String> = items.iter().map(without_query).collect();
        // 第 0 个站点给 1.0，其余全部判定失败 → 失败项取均值 1.0，名次保持原顺序。
        let judge = Arc::new(StubJudge {
            failing: (1..texts.len()).collect(),
            scores: Mutex::new(vec![(0, 1.0)]),
            default_confidence: 0.0,
            judged: Mutex::new(Vec::new()),
        });
        let options = WebSearchOptions {
            rerank: rank_options(judge),
            ..WebSearchOptions::default()
        };
        let ranking = channel_ranking(
            &options.rerank,
            &json!({"query": "rust"}),
            &texts,
            &no_dates(texts.len()),
            0,
        )
        .expect("部分失败仍应排序");
        assert_eq!(ranking.lane, RankLane::Decision);
        assert_eq!(ranking.order[0], 0, "全部同分时按原始名次排");
    }

    #[test]
    fn reranked_single_engine_keeps_five_and_respects_a_smaller_max_results() {
        let page = duckduckgo_page(50);
        let transport = Arc::new(RouteTransport::new(&[("duckduckgo.com", &page)]));
        // 开关开着、判定全部失败 → 落回搜索原始排序，仍按保留数收口。
        let judge = StubJudge::failing((0..100).collect());
        let options = WebSearchOptions {
            rerank: rank_options(judge),
            ..route_options(transport)
        };

        let output =
            web_search(&options, &arguments(json!({"query": "rust"}))).expect("搜索应当成功");
        let normalized = normalize(&output);
        // 回退到搜索原始排序加权后同样每路保留 5 条。
        assert!(normalized.contains("共 5 条"), "{normalized}");
        assert!(normalized.contains("1. 结果0"), "{normalized}");
        assert!(normalized.contains("5. 结果4"), "{normalized}");
        assert!(!normalized.contains("6. "), "{normalized}");

        let output = web_search(
            &options,
            &arguments(json!({"query": "rust", "max_results": 3})),
        )
        .expect("搜索应当成功");
        let normalized = normalize(&output);
        assert!(normalized.contains("共 3 条"), "{normalized}");
        assert!(normalized.contains("1. 结果0"), "{normalized}");
    }

    /// 原始名次在综合置信度之外仍然有效：置信度相同则名次靠前的先出。
    #[test]
    fn source_order_breaks_composite_ties() {
        let items = results(RERANK_CHANNEL_POOL);
        let texts: Vec<String> = items.iter().map(without_query).collect();
        let judge = StubJudge::uniform(0.5);
        let options = WebSearchOptions {
            rerank: rank_options(judge),
            ..WebSearchOptions::default()
        };
        let ranking = channel_ranking(
            &options.rerank,
            &json!({"query": "rust"}),
            &texts,
            &no_dates(texts.len()),
            0,
        )
        .expect("决策模型开启时应当排出来");
        assert_eq!(
            ranking.order,
            (0..texts.len()).collect::<Vec<_>>(),
            "置信度打平时按原始名次"
        );
    }

    /// 不开决策模型时同样按搜索原始排序收口到保留数。
    #[test]
    fn weighted_lane_trims_to_the_keep_count() {
        let transport = Arc::new(RouteTransport::new(&[(
            "duckduckgo.com",
            &duckduckgo_page(50),
        )]));
        let options = route_options(transport);
        // 每条的摘要都含「rust 摘要」，只有第 7 条多出「7」——本地不再据此加权。
        let output = web_search(&options, &arguments(json!({"query": "rust 摘要 7"})))
            .expect("加权排序下的搜索应当成功");
        let normalized = normalize(&output);
        assert!(normalized.contains("共 5 条"), "{normalized}");
        assert!(
            normalized.contains("1. 结果0"),
            "名次完全由搜索原始排序决定：{normalized}"
        );
    }

    #[test]
    fn url_key_ignores_trailing_slash_and_case() {
        assert_eq!(
            url_key(" https://Example.com/A/ "),
            url_key("https://example.com/A")
        );
        assert_ne!(
            url_key("https://example.com/a/b"),
            url_key("https://example.com/a")
        );
    }

    /// 负载均衡的选项：走轮转，其他同 route_options。
    fn balanced_options(transport: Arc<RouteTransport>) -> WebSearchOptions {
        WebSearchOptions {
            default_engine: BALANCED_ENGINE.to_string(),
            ..route_options(transport)
        }
    }

    const ANYSEARCH_HIT: &str = r#"{"code":0,"message":"success","data":{"results":[
        {"title":"甲","url":"https://any.example","snippet":"摘要甲"}
    ]}}"#;

    /// 轮转游标是进程级静态量：同文件里依赖交替顺序的用例用这把锁串行化。
    static BALANCED_CURSOR_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn balanced_candidates_reuse_mixed_engines_and_filter_invalid_entries() {
        let bare = WebSearchOptions::default();
        assert_eq!(
            bare.balanced_candidates(),
            vec!["duckduckgo", "anysearch"],
            "复用综合搜索的可用渠道集合，不含 mixed/balanced 自身"
        );
        let configured = WebSearchOptions {
            tavily_api_key: "tvly-x".to_string(),
            firecrawl_api_key: "fc-x".to_string(),
            keenable_api_key: "keen-x".to_string(),
            ..WebSearchOptions::default()
        };
        let candidates = configured.balanced_candidates();
        assert_eq!(
            candidates,
            vec!["duckduckgo", "tavily", "firecrawl", "anysearch", "keenable"]
        );
        assert!(
            candidates
                .iter()
                .all(|engine| SUPPORTED_ENGINES.contains(engine)
                    && *engine != MIXED_ENGINE
                    && *engine != BALANCED_ENGINE),
            "候选必须是可独立检索的有效引擎：{candidates:?}"
        );
        assert!(
            !candidates.contains(&"exa") && !candidates.contains(&"tinyfish"),
            "未配凭据的接口型引擎不参与：{candidates:?}"
        );
        // 重复调用不应产生重复候选。
        let mut sorted = candidates.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), candidates.len());
    }

    #[test]
    fn balanced_rotates_one_engine_per_call_and_stops_after_first_success() {
        let _guard = BALANCED_CURSOR_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let transport = Arc::new(RouteTransport::new(&[
            (
                "duckduckgo.com",
                r#"<a class="result__a" href="https://a.example">甲</a>"#,
            ),
            ("api.anysearch.com", ANYSEARCH_HIT),
        ]));
        let options = balanced_options(Arc::clone(&transport));
        let mut seen = Vec::new();
        for _ in 0..4 {
            let output = web_search(&options, &arguments(json!({"query": "rust"})))
                .expect("负载均衡应当成功");
            let normalized = normalize(&output);
            let source = if normalized.starts_with("来源：duckduckgo｜") {
                "duckduckgo"
            } else if normalized.starts_with("来源：anysearch｜") {
                "anysearch"
            } else {
                panic!("输出应标明实际命中的那一家的来源：{normalized}");
            };
            let requests = transport.take_requests();
            assert_eq!(requests.len(), 1, "每次只请求一家，成功即止：{requests:?}");
            seen.push(source);
        }
        // 连续四次覆盖一个完整轮转周期：两家各命中两次，且相邻两次不同。
        for engine in ["duckduckgo", "anysearch"] {
            assert_eq!(
                seen.iter().filter(|item| **item == engine).count(),
                2,
                "轮转应当均匀覆盖：{seen:?}"
            );
        }
        for pair in seen.windows(2) {
            assert_ne!(pair[0], pair[1], "相邻两次应轮转到不同引擎：{seen:?}");
        }
    }

    #[test]
    fn balanced_falls_back_in_order_when_the_picked_engine_fails() {
        let _guard = BALANCED_CURSOR_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // 只让 duckduckgo 有路由；anysearch 必然失败。四次调用覆盖两个起点，
        // 其中从 anysearch 起步的那两次必须先失败再顺序回落到 duckduckgo。
        let transport = Arc::new(RouteTransport::new(&[(
            "duckduckgo.com",
            r#"<a class="result__a" href="https://a.example">甲</a>"#,
        )]));
        let options = balanced_options(Arc::clone(&transport));
        let mut fallback_calls = 0;
        for _ in 0..4 {
            let output = web_search(&options, &arguments(json!({"query": "rust"})))
                .expect("轮到失败的那家时应回落到下一家");
            assert!(
                normalize(&output).starts_with("来源：duckduckgo｜"),
                "{output}"
            );
            let requests = transport.take_requests();
            assert!(
                requests.len() == 1 || requests.len() == 2,
                "最多按顺序尝试全部候选：{requests:?}"
            );
            if requests.len() == 2 {
                fallback_calls += 1;
                assert!(
                    requests[0].contains("api.anysearch.com")
                        && requests[1].contains("duckduckgo.com"),
                    "失败后按候选顺序回落到下一家：{requests:?}"
                );
            }
        }
        assert_eq!(fallback_calls, 2, "两个起点各触发一次顺序回落");
    }

    #[test]
    fn balanced_treats_empty_results_as_failure_and_falls_back() {
        let _guard = BALANCED_CURSOR_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let transport = Arc::new(RouteTransport::new(&[
            ("duckduckgo.com", EMPTY_PAGE),
            (
                "api.anysearch.com",
                r#"{"code":0,"message":"success","data":{"results":[]}}"#,
            ),
        ]));
        let options = balanced_options(transport);
        let error = web_search(&options, &arguments(json!({"query": "rust"})))
            .expect_err("所有候选都没有结果时应当报错");
        assert!(
            error.message.starts_with("负载均衡全部引擎均未返回结果："),
            "{}",
            error.message
        );
        assert!(error.message.contains("duckduckgo"), "{}", error.message);
        assert!(error.message.contains("anysearch"), "{}", error.message);
    }

    /// 记录同时在途请求数的传输桩：所有请求都失败，用来验证回落过程严格串行。
    struct SerialProbeTransport {
        active: std::sync::atomic::AtomicUsize,
        max_active: std::sync::atomic::AtomicUsize,
        requests: Mutex<Vec<String>>,
    }

    impl WebTransport for SerialProbeTransport {
        fn send(&self, request: &WebRequest) -> Result<WebResponse, WebError> {
            use std::sync::atomic::Ordering;
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now, Ordering::SeqCst);
            self.requests
                .lock()
                .expect("请求锁")
                .push(request.url.clone());
            std::thread::sleep(Duration::from_millis(5));
            self.active.fetch_sub(1, Ordering::SeqCst);
            Err(WebError::new(WebErrorKind::Connect, "串行探针失败"))
        }
    }

    #[test]
    fn balanced_never_requests_all_candidates_concurrently() {
        let _guard = BALANCED_CURSOR_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let transport = Arc::new(SerialProbeTransport {
            active: std::sync::atomic::AtomicUsize::new(0),
            max_active: std::sync::atomic::AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let as_transport: Arc<dyn WebTransport> = transport.clone();
        let options = WebSearchOptions {
            default_engine: BALANCED_ENGINE.to_string(),
            transport: as_transport,
            proxy: Some(String::new()),
            max_retries: 0,
            ..WebSearchOptions::default()
        };
        let error = web_search(&options, &arguments(json!({"query": "rust"})))
            .expect_err("全部失败应当报错");
        assert!(
            error.message.contains("duckduckgo") && error.message.contains("anysearch"),
            "失败清单应包含尝试过的候选：{}",
            error.message
        );
        assert_eq!(
            transport
                .max_active
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "同一时刻只能有一家在途，禁止并发全发"
        );
        let requests = transport.requests.lock().expect("请求锁");
        assert_eq!(requests.len(), 2, "依次尝试完两个候选就停止：{requests:?}");
        let ordered = (requests[0].contains("duckduckgo.com")
            && requests[1].contains("api.anysearch.com"))
            || (requests[0].contains("api.anysearch.com")
                && requests[1].contains("duckduckgo.com"));
        assert!(ordered, "回落顺序必须是候选顺序的轮转：{requests:?}");
    }
}
