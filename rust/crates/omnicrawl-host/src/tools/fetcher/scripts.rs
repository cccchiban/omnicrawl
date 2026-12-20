use super::fetch::{is_thin_text, resolve_proxy};
use super::options::{FetchPlan, FetcherOptions};
use super::*;
/// 一次页面脚本执行带回来的两样东西。
pub(super) struct ScriptRun {
    /// 脚本重建出的正文；脚本没动过 DOM 或重建后仍无内容时为 `None`。
    pub(super) rendered: Option<String>,
    /// 脚本写下的 cookie 原始赋值串（可直接当 `Set-Cookie` 用）。
    pub(super) cookie_writes: Vec<String>,
    /// 脚本要求的跳转地址（原样，可能是相对路径）。
    pub(super) navigation: Option<String>,
}

/// 在本地 JS 沙箱里跑一遍页面脚本，取回正文、cookie 写入与脚本自己要求的跳转。
///
/// 两个取数通道都交给沙箱：
/// - `ScriptLoader` 取 `<script src>` 的脚本正文；
/// - `HttpFetcher` 承接脚本内 `fetch`/XHR（SPA 外壳的正文就靠它）。
///
/// 沙箱自身仍然不持网络能力，访问控制全在这两个实现里。跳转也不由沙箱执行：
/// 它只记下目标，交给调用方决定是否再发一次请求。
pub(super) fn run_page_scripts(
    html_text: &str,
    max_chars: usize,
    family: &str,
    page_url: &str,
    options: &FetcherOptions,
    plan: &FetchPlan,
) -> ScriptRun {
    let cookie_header = options
        .cookie_jar
        .as_deref()
        .and_then(|jar| jar.cookie_header(page_url))
        .unwrap_or_default();
    let profile = omnicrawl_jsdom::Profile::for_family(family)
        .with_href(page_url)
        .with_cookies(&cookie_header);
    let loader = ScriptLoader {
        transport: &options.transport,
        user_agent: &options.user_agent,
        impersonate: plan.impersonate.as_str(),
        timeout: plan.timeout,
        insecure: plan.insecure,
        proxy: resolve_proxy(page_url, options),
        count: std::sync::atomic::AtomicUsize::new(0),
        total_bytes: std::sync::atomic::AtomicUsize::new(0),
    };
    let fetcher = HttpFetcher {
        transport: &options.transport,
        user_agent: &options.user_agent,
        impersonate: plan.impersonate.as_str(),
        timeout: plan.timeout,
        insecure: plan.insecure,
        proxy: resolve_proxy(page_url, options),
        cookie_jar: options.cookie_jar.clone(),
        tls_session_cache: options.tls_session_cache.clone(),
        page_url: page_url.to_string(),
    };
    let outcome =
        omnicrawl_jsdom::run_with_sources(html_text, &profile, Some(&loader), Some(&fetcher));
    let rendered = omnicrawl_jsdom::touches_dom(&outcome)
        .then(|| extract_main_text(&outcome.html, max_chars))
        .filter(|text| !is_thin_text(text));
    ScriptRun {
        rendered,
        cookie_writes: outcome.cookie_writes,
        navigation: outcome.navigation,
    }
}

/// 外链脚本加载器：给 JS 沙箱取 `<script src=...>` 的正文。
///
/// 访问控制全在这一层，沙箱本身不持有网络能力：
/// - 只接受 `http(s)`；
/// - 单脚本体积上限、总脚本数与总字节数上限，避免把整站 bundle 拖进来；
/// - 复用顶层抓取的身份（同样的 `impersonate` 族与 UA），否则脚本请求的 TLS 指纹会和页面请求不一致。
struct ScriptLoader<'a> {
    transport: &'a Arc<dyn WebTransport>,
    user_agent: &'a str,
    impersonate: &'a str,
    timeout: Duration,
    insecure: bool,
    proxy: Option<String>,
    /// 已取脚本数：超上限后直接拒绝，避免页面挂上百个 `<script src>`。
    count: std::sync::atomic::AtomicUsize,
    /// 已取脚本的总字节数。
    total_bytes: std::sync::atomic::AtomicUsize,
}

/// 单个外链脚本最多取多少字节：超过就跳过，页面脚本通常远小于此。
const MAX_SCRIPT_BODY_BYTES: usize = 8 * 1024 * 1024;
/// 一份文档最多取多少个外链脚本。
const MAX_EXTERNAL_SCRIPTS: usize = 16;
/// 一份文档所有外链脚本的合计上限。
const MAX_EXTERNAL_TOTAL_BYTES: usize = 16 * 1024 * 1024;

impl omnicrawl_jsdom::ScriptSource for ScriptLoader<'_> {
    fn load(&self, url: &str) -> Result<String, String> {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("非 http(s) 协议".to_string());
        }
        if self
            .count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            >= MAX_EXTERNAL_SCRIPTS
        {
            return Err("外链脚本数量超出上限".to_string());
        }
        let mut request = WebRequest::new(
            url.to_string(),
            self.transport
                .navigation_headers(self.user_agent, Some(self.impersonate)),
            self.timeout,
        );
        request.proxy = self.proxy.clone();
        request.insecure = self.insecure;
        request.impersonate = Some(self.impersonate.to_string());
        let response = self
            .transport
            .send(&request)
            .map_err(|error| format!("{}（HTTP 层）", error.message))?;
        if response.status >= 400 {
            return Err(format!("HTTP {}", response.status));
        }
        if response.body.len() > MAX_SCRIPT_BODY_BYTES {
            return Err(format!("脚本超过 {} 字节", MAX_SCRIPT_BODY_BYTES));
        }
        let used = self
            .total_bytes
            .fetch_add(response.body.len(), std::sync::atomic::Ordering::Relaxed);
        if used + response.body.len() > MAX_EXTERNAL_TOTAL_BYTES {
            return Err("外链脚本总字节数超出上限".to_string());
        }
        Ok(response.text())
    }
}

/// 脚本内请求的取数通道：给沙箱的 `fetch` / `XMLHttpRequest` 提供真实网络能力。
///
/// 访问控制与脚本加载器同源：
/// - 只接受 `http(s)`；
/// - **同站限定**：只允许页面所在站点（可注册域）发起的请求。跨站接口调用既不符合
///   「重建这一页正文」的目标，也是把抓取变成站外探测的入口，一律拒绝；
/// - 请求与响应体都有体积上限，总字节数与请求数由沙箱再兜一层。
///
/// 身份与顶层抓取一致（同样的 `impersonate` 族、UA、`cookie_jar`），
/// 因此接口请求拿到的是与页面同一会话的数据，而不是匿名视角。
pub(super) struct HttpFetcher<'a> {
    pub(super) transport: &'a Arc<dyn WebTransport>,
    pub(super) user_agent: &'a str,
    pub(super) impersonate: &'a str,
    pub(super) timeout: Duration,
    pub(super) insecure: bool,
    pub(super) proxy: Option<String>,
    pub(super) cookie_jar: Option<SharedJar>,
    pub(super) tls_session_cache: Option<Arc<omnicrawl_tls::session_cache::SessionCache>>,
    /// 页面地址：用来判定「同站」，也是 `Sec-Fetch-Site` 的发起方。
    pub(super) page_url: String,
}

/// 脚本内单个请求的请求体上限。
const MAX_XHR_REQUEST_BYTES: usize = 256 * 1024;
/// 脚本内单个响应的体积上限（沙箱自己也有一道，这里先挡在传输层）。
const MAX_XHR_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

impl omnicrawl_jsdom::HttpSource for HttpFetcher<'_> {
    fn send(
        &self,
        request: &omnicrawl_jsdom::HttpRequest,
    ) -> Result<omnicrawl_jsdom::HttpResponse, String> {
        if !(request.url.starts_with("http://") || request.url.starts_with("https://")) {
            return Err("非 http(s) 协议".to_string());
        }
        if !same_site(&self.page_url, &request.url) {
            return Err(format!("跨站请求已拒绝：{}", request.url));
        }
        if request.body.len() > MAX_XHR_REQUEST_BYTES {
            return Err(format!("请求体超过 {MAX_XHR_REQUEST_BYTES} 字节"));
        }

        let headers = self
            .transport
            .navigation_headers(self.user_agent, Some(self.impersonate));
        let mut web = WebRequest::new(request.url.clone(), headers, self.timeout);
        web.method = request.method.clone();
        web.body = request.body.clone();
        web.proxy = self.proxy.clone();
        web.insecure = self.insecure;
        web.impersonate = Some(self.impersonate.to_string());
        web.cookie_jar = self.cookie_jar.clone();
        web.tls_session_cache = self.tls_session_cache.clone();
        web.initiator = Some(self.page_url.clone());
        web.purpose = super::super::fetch_metadata::Purpose::Api;
        // 脚本显式设置的头覆盖默认值：页面自己知道该发什么（如 `content-type`）。
        for (name, value) in &request.headers {
            web.headers
                .retain(|(key, _)| !key.eq_ignore_ascii_case(name));
            web.headers.push((name.clone(), value.clone()));
        }

        let response = self
            .transport
            .send(&web)
            .map_err(|error| format!("{}（HTTP 层）", error.message))?;
        if response.body.len() > MAX_XHR_RESPONSE_BYTES {
            return Err(format!("响应体超过 {MAX_XHR_RESPONSE_BYTES} 字节"));
        }
        Ok(omnicrawl_jsdom::HttpResponse {
            status: response.status,
            status_text: status_text(response.status).to_string(),
            redirected: response.final_url != request.url,
            url: response.final_url,
            headers: response.headers,
            body: response.body,
        })
    }
}

/// 两个地址是否同站（可注册域一致）：脚本内请求只允许打回页面自己的站点。
///
/// 用可注册域而不是完整源：站点常见 `api.example.com` 与 `www.example.com` 分列，
/// 按完整源判定会把登录态接口全挡掉。
pub(super) fn same_site(page: &str, target: &str) -> bool {
    match (host_of(page), host_of(target)) {
        (Some(page), Some(target)) => registrable_site(&page) == registrable_site(&target),
        _ => false,
    }
}

pub(super) fn registrable_site(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() <= 2 {
        return host;
    }
    // 两级后缀（`co.uk`、`com.cn`）按三段取；其余取末两段。
    const TWO_LEVEL_SUFFIXES: [&str; 10] = [
        "co.uk", "org.uk", "ac.uk", "gov.uk", "com.cn", "net.cn", "org.cn", "com.au", "co.jp",
        "com.br",
    ];
    let tail = labels[labels.len().saturating_sub(2)..].join(".");
    if TWO_LEVEL_SUFFIXES.contains(&tail.as_str()) && labels.len() >= 3 {
        labels[labels.len() - 3..].join(".")
    } else {
        tail
    }
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}
