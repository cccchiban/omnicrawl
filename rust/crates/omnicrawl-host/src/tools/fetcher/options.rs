use super::*;
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 15.0;
pub const DEFAULT_MAX_CHARS: i64 = 8000;
pub const MAX_URLS: usize = 20;
pub const MAX_META_REDIRECTS: usize = 3;
/// 一次抓取里允许跟随几次「页面脚本要求跳转」：与 meta refresh 分开计数。
///
/// 取 3：挑战页的形态是「一次凭证跳转 + 可能再有一次」，而 JS 闸门页的回路还要
/// 「回源取会话 cookie → 带凭证重放原查询」两步；脚本自己写出来的循环跳转必须被这道理性
/// 上限挡住，不能让一次抓取在原地打转。
pub const MAX_SCRIPT_REDIRECTS: usize = 3;
pub const MAX_WORKERS: usize = 8;
/// 同一站点两次请求的最小间隔：够避开「同一毫秒连击」，又不至于让抓取变成慢动作。
pub const DEFAULT_SAME_HOST_INTERVAL_MS: u64 = 700;
/// 闸门页上最多重放几次原地址（建会话 / 刷新）。
///
/// 取 2：真实浏览器在闸门页上「刷一下就好」，一次足矣；给两次是为了容忍首次会话
/// 尚未生效的情况，再多就只是给对端添流量了。
pub const MAX_SESSION_REPLAYS: usize = 2;
/// 被限流（429）时最多再试几次。
///
/// 取 1：限流是「慢下来就行」，不是「换个姿势绕过」；一次退避足以证明它是暂时的，
/// 再多次也只会让对端更确定这是自动化流量。
pub const MAX_RATE_LIMIT_RETRIES: usize = 1;
/// 限流退避的上限：对端给的 `Retry-After` 再大也不在一轮抓取里干等这么久。
pub const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(10);
/// 正文短于这个字数（不计空白）时，视为「没抓到内容」，值得在本机沙箱里重建一次。
///
/// 取 200：正常文章页的正文远超这个量，而「外壳 + 脚本填充」的页面静态提取通常只剩
/// 导航语与占位符。低于这条线才付出一次 JS 执行的代价。
pub(super) const THIN_TEXT_THRESHOLD: usize = 200;
pub(super) const MIN_CHARS: i64 = 200;
pub(super) const MAX_CHARS_LIMIT: i64 = 200000;
pub(super) const NON_CONTENT_TAGS: [&str; 5] = ["script", "style", "noscript", "svg", "template"];

#[derive(Clone)]
pub struct FetcherOptions {
    pub transport: Arc<dyn WebTransport>,
    pub user_agent: String,
    pub request_timeout_seconds: f64,
    pub max_workers: usize,
    /// `None`：自动检测 Windows 系统代理；`Some("")`：不使用代理；其他为显式地址。
    pub proxy: Option<String>,
    /// 进程内 cookie 罐：一次抓取内多个 URL 共用一份，`Set-Cookie` 会被后续请求回带。
    ///
    /// 不落盘：罐跟着进程走，退出即失。`None` 表示完全不做 cookie 处理。
    pub cookie_jar: Option<SharedJar>,
    /// TLS 会话缓存：`Some` 时第二次连同一站点会尝试恢复会话（默认 `None`，即关闭）。
    ///
    /// 由配置 `[tls_resumption] enabled` 控制。会话恢复改的是密钥调度，因此默认关闭；
    /// 开启后失败会回退完整握手，不会让本该成功的抓取失败。
    pub tls_session_cache: Option<Arc<omnicrawl_tls::session_cache::SessionCache>>,
    /// 抓取引擎运行期（`[fetcher] engine`）：`local` 时保持原有直连抓取，其余走远程接口。
    pub remote: RemoteFetchOptions,
    /// 同一个站点的两次请求之间至少间隔多少毫秒（0 表示不限）。
    ///
    /// 一次抓取里可能对同一站点连发好几次（自证页 → 回源 → 带凭证重放），这些请求
    /// 挤在同一毫秒里，在按速率判定的站点上就是「机器人」。真实浏览器不会这样连击：
    /// 它的人手操作天然有间隔，脚本里的 `setTimeout` 也有延迟。这里给同一站点补上这个
    /// 间隔，语义上等于「按人速回放」，而不是提速。
    pub same_host_interval_ms: u64,
}

impl Default for FetcherOptions {
    fn default() -> Self {
        Self {
            // 默认就走浏览器指纹传输：Python 的 `impersonate` 默认值是 chrome，
            // 用 ureq+rustls 的库指纹会在做 TLS 指纹校验的站点上直接失败。
            transport: Arc::new(TlsWebTransport::new()),
            user_agent: super::super::web_transport::DEFAULT_USER_AGENT.to_string(),
            request_timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            max_workers: MAX_WORKERS,
            proxy: None,
            cookie_jar: Some(Arc::new(CookieJar::new())),
            tls_session_cache: None,
            remote: RemoteFetchOptions::default(),
            same_host_interval_ms: DEFAULT_SAME_HOST_INTERVAL_MS,
        }
    }
}

/// 按 `[tls_resumption]` 段装配会话缓存（TUI 与 API 共用同一口径）。
///
/// 关闭时返回 `None`，传输层据此走完整握手——这正是配置段存在的意义：默认关闭，
/// 由用户显式开启。读不出配置时同样按关闭处理（会话恢复改的是密钥调度，不能猜）。
pub fn tls_session_cache_from_config(
    environment: &omnicrawl_config::core::runtime::ConfigEnvironment,
) -> Option<Arc<omnicrawl_tls::session_cache::SessionCache>> {
    let configuration =
        omnicrawl_config::features::tls_resumption::load_tls_resumption_configuration(
            environment,
            None,
        )
        .ok()?;
    if !configuration.enabled {
        return None;
    }
    Some(Arc::new(
        omnicrawl_tls::session_cache::SessionCache::with_capacity(configuration.cache_capacity),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchEntry {
    pub url: String,
    pub error: Option<String>,
    pub status: u16,
    pub final_url: String,
    pub title: String,
    pub content: String,
}

impl FetchEntry {
    pub fn failed(url: &str, error: String) -> Self {
        Self {
            url: url.to_string(),
            error: Some(error),
            status: 0,
            final_url: String::new(),
            title: String::new(),
            content: String::new(),
        }
    }

    pub fn done(url: &str, status: u16, final_url: String, title: String, content: String) -> Self {
        Self {
            url: url.to_string(),
            error: None,
            status,
            final_url,
            title,
            content,
        }
    }
}

pub(super) enum FetchError {
    /// 参数、状态码类错误：文案直接给模型，不再加工。
    Fatal(String),
    Transport(WebErrorKind, String),
}

pub(super) struct FetchPlan {
    pub(super) insecure: bool,
    pub(super) max_chars: usize,
    pub(super) max_html: bool,
    pub(super) timeout: Duration,
    /// 归一化后的浏览器指纹族名（`chrome`/`firefox`/`safari`/`edge`）。
    /// 在计划阶段就归一化，避免每个 URL、每个重定向轮次重复解析。
    pub(super) impersonate: String,
    /// 是否执行页面脚本（含 `<script src>`）：关闭后只做静态提取。
    pub(super) run_scripts: bool,
    /// 正文够长也照常执行脚本：用于「必须拿到脚本渲染结果」的页面（指纹站点、动态面板）。
    pub(super) force_scripts: bool,
    /// 同一站点两次请求的最小间隔。
    pub(super) same_host_interval: Duration,
}
