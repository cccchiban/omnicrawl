//! 网页抓取工具执行体：并行抓取、跟随 HTTP 重定向与 meta refresh、正文提取。
//!
//! 语义基准是 `omnicrawl/net/fetcher.py`：只抓取用户明确给出的 URL、不绕过验证码；
//! 内网/本机目标直连而不走系统代理；`insecure=true` 跳过 TLS 校验。
//! 正文提取用 HTML5 容错解析（`lxml` 的 `main > article > body` + `text_content` 等价）。
//! 静态提取拿不到内容时（或用 `force_scripts=true` 显式要求时），再用本地 JS 沙箱
//! （[`omnicrawl_jsdom`]）执行页面脚本重建正文：沙箱按文档顺序跑内联与外链脚本，
//! 外链由本模块的 `ScriptLoader` 取回——它继承本次抓取的指纹身份，
//! 并限制单脚本体积与总数；沙箱本身不持有网络能力。
//!
//! 一类常见的「挑战页」不是验证码，而是**自证流程**：4xx 响应里的脚本把服务端下发的凭据
//! 写进 cookie（`document.cookie = ...`）、再把地址栏换成带随机参数的同一 URL
//! （`location.replace(...)`，常在 `setTimeout` 里）。真实浏览器走完这两步就能拿到正文，
//! 因此沙箱把这两件事记下来（`RunOutcome::cookie_writes` / `navigation`），由本模块把
//! cookie 落进罐、按脚本给出的地址再跳有限几次——与浏览器同一条路径，仍不做任何
//! 「猜验证码」「伪造凭证」的事：凭据只来自站点自己的响应。
//! JS 侧环境按 `impersonate` 的档案族伪装成有头浏览器（见 `omnicrawl_jsdom::Profile`）。
//! Python 侧的 `impersonate` 浏览器指纹参数在此同样生效：默认传输是
//! [`super::tls_transport::TlsWebTransport`]（omnicrawl-tls 自研栈的浏览器档案），
//! 不再是「接受但不生效」——因为 Python 的默认值就是 `chrome`，它属于默认路径而非可选增强。

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use scraper::{ElementRef, Html, Node, Selector};
use serde_json::{Map, Value};

use super::cookies::{CookieJar, SharedJar};
use super::error::{ToolError, ToolOutcome};
use super::fetch_engines::RemoteFetchOptions;
use super::web_search::{clamp_float, clamp_int, strip_tags, truncate};
use super::web_transport::{
    detect_windows_proxy, host_of, is_private_host, resolve_url, WebErrorKind, WebRequest,
    WebTransport, MAX_REDIRECTS,
};
// 浏览器指纹传输：omnicrawl-tls 自研栈（TLS 档案 + HTTP/2 + HTTP/1.1），只给联网工具用。
use super::tls_transport::{normalize_impersonate, TlsWebTransport};
mod extract;
mod fetch;
mod options;
mod scripts;
pub use extract::{
    as_bool, extract_main_text, extract_noscript_text, extract_page_text, extract_title,
    format_results, meta_refresh_target, parse_urls,
};
pub use options::{
    tls_session_cache_from_config, FetchEntry, FetcherOptions, DEFAULT_MAX_CHARS,
    DEFAULT_SAME_HOST_INTERVAL_MS, DEFAULT_TIMEOUT_SECONDS, MAX_META_REDIRECTS,
    MAX_RATE_LIMIT_RETRIES, MAX_RATE_LIMIT_WAIT, MAX_SCRIPT_REDIRECTS, MAX_SESSION_REPLAYS,
    MAX_URLS, MAX_WORKERS,
};

use fetch::{fetch_one, fetch_parallel};
use options::{FetchPlan, MAX_CHARS_LIMIT, MIN_CHARS};

#[cfg(test)]
use fetch::{is_thin_text, script_navigation_target};
#[cfg(test)]
use options::THIN_TEXT_THRESHOLD;
#[cfg(test)]
use scripts::{registrable_site, run_page_scripts, same_site, HttpFetcher};
/// 一次抓取的结构化结果：入参 URL 顺序、逐条结果与总耗时。
pub struct FetchBatch {
    pub urls: Vec<String>,
    pub entries: Vec<FetchEntry>,
    pub elapsed_seconds: f64,
}

/// 抓取执行体：`fetcher` 工具与本地抓取接口共用这一份实现，参数口径完全一致。
pub fn fetch_batch(
    options: &FetcherOptions,
    arguments: &Map<String, Value>,
) -> Result<FetchBatch, ToolError> {
    let urls = parse_urls(arguments.get("urls"));
    if urls.is_empty() {
        return Err(ToolError::new(
            "urls 不能为空：请提供至少一个要抓取的 URL（逗号、换行分隔或 JSON 数组）。",
        ));
    }
    let plan = FetchPlan {
        insecure: as_bool(arguments.get("insecure"), false),
        max_chars: clamp_int(
            arguments.get("max_chars"),
            DEFAULT_MAX_CHARS,
            MIN_CHARS,
            MAX_CHARS_LIMIT,
        ) as usize,
        max_html: as_bool(arguments.get("max_html"), false),
        timeout: Duration::from_secs_f64(clamp_float(
            arguments.get("timeout"),
            options.request_timeout_seconds,
            1.0,
            60.0,
        )),
        impersonate: normalize_impersonate(arguments.get("impersonate")),
        run_scripts: as_bool(arguments.get("run_scripts"), true),
        force_scripts: as_bool(arguments.get("force_scripts"), false),
        same_host_interval: Duration::from_millis(options.same_host_interval_ms),
    };

    let started = Instant::now();
    let parallel = as_bool(arguments.get("parallel"), true);
    let entries = if parallel && urls.len() > 1 {
        fetch_parallel(options, &urls, &plan)
    } else {
        urls.iter()
            .map(|url| fetch_one(options, url, &plan))
            .collect()
    };
    Ok(FetchBatch {
        urls,
        entries,
        elapsed_seconds: started.elapsed().as_secs_f64(),
    })
}

pub fn fetcher(options: &FetcherOptions, arguments: &Map<String, Value>) -> ToolOutcome {
    let batch = fetch_batch(options, arguments)?;
    Ok(format_results(
        &batch.urls,
        &batch.entries,
        batch.elapsed_seconds,
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 测试用计划：不外链、不超时之外的默认值，避免用例意外发起网络请求。
    fn test_plan() -> FetchPlan {
        FetchPlan {
            insecure: false,
            max_chars: 8000,
            max_html: false,
            timeout: Duration::from_secs(5),
            impersonate: "chrome".to_string(),
            run_scripts: true,
            force_scripts: false,
            // 用例里不睡：间隔只在真实抓取时才有意义。
            same_host_interval: Duration::ZERO,
        }
    }

    #[test]
    fn urls_accept_comma_string_json_array_and_list() {
        assert_eq!(
            parse_urls(Some(&json!("https://a, https://b"))),
            vec!["https://a".to_string(), "https://b".to_string()]
        );
        assert_eq!(
            parse_urls(Some(&json!("[\"https://a\", \"https://b\"]"))),
            vec!["https://a".to_string(), "https://b".to_string()]
        );
        assert_eq!(
            parse_urls(Some(&json!(["https://a"]))),
            vec!["https://a".to_string()]
        );
        assert!(parse_urls(Some(&json!(""))).is_empty());
        // JSON 合法但不是数组：Python 也不做逗号回退。
        assert!(parse_urls(Some(&json!("{\"a\": 1}"))).is_empty());
    }

    #[test]
    fn urls_split_on_newlines_too() {
        assert_eq!(
            parse_urls(Some(&json!("https://a\nhttps://b\n"))),
            vec!["https://a".to_string(), "https://b".to_string()]
        );
        assert_eq!(
            parse_urls(Some(&json!("https://a\r\n  https://b  \nhttps://c"))),
            vec![
                "https://a".to_string(),
                "https://b".to_string(),
                "https://c".to_string()
            ]
        );
        // 逗号与换行混用：两种分隔符等价，空段被丢弃。
        assert_eq!(
            parse_urls(Some(&json!("https://a,\n\nhttps://b\n\n"))),
            vec!["https://a".to_string(), "https://b".to_string()]
        );
        assert!(parse_urls(Some(&json!("\n \n"))).is_empty());
    }

    #[test]
    fn meta_refresh_target_is_resolved_against_the_page() {
        let html = r#"<meta http-equiv="refresh" content="0; url=/next/page.html">"#;
        assert_eq!(
            meta_refresh_target(html, "https://example.com/a/index.html").as_deref(),
            Some("https://example.com/next/page.html")
        );
        assert!(meta_refresh_target("<html></html>", "https://example.com/").is_none());
    }

    /// 属性顺序不固定：Google 把 `content` 写在 `http-equiv` 之前。
    #[test]
    fn meta_refresh_accepts_content_before_http_equiv() {
        let html = r#"<noscript><meta content="0;url=/httpservice/retry/enablejs?sei=abc" http-equiv="refresh"></noscript>"#;
        assert_eq!(
            meta_refresh_target(html, "https://www.google.com/search?q=rust").as_deref(),
            Some("https://www.google.com/httpservice/retry/enablejs?sei=abc")
        );
        // 引号省略、`http-equiv` 值大小写混写同样要认。
        let bare = r#"<meta content="5; URL=/x" HTTP-EQUIV=Refresh>"#;
        assert_eq!(
            meta_refresh_target(bare, "https://example.com/").as_deref(),
            Some("https://example.com/x")
        );
        // `http-equiv` 不是 refresh 的 meta 不该被当成跳转。
        let other = r#"<meta content="0;url=/x" http-equiv="content-type">"#;
        assert!(meta_refresh_target(other, "https://example.com/").is_none());
    }

    #[test]
    fn main_text_prefers_main_then_article_then_body() {
        let html = "<html><body><p>body</p><article><p>article</p></article>\
<main><p>main</p></main></body></html>";
        assert_eq!(extract_main_text(html, 1000), "main");
        let html = "<html><body><p>body</p><article><p>article</p></article></body></html>";
        assert_eq!(extract_main_text(html, 1000), "article");
        let html = "<html><body><p>body</p></body></html>";
        assert_eq!(extract_main_text(html, 1000), "body");
    }

    #[test]
    fn thin_text_threshold_separates_content_from_shell() {
        assert!(is_thin_text(""));
        assert!(is_thin_text("加载中…"));
        // 空白不计入：两行空白 + 几个字仍算「没抓到内容」。
        assert!(is_thin_text("   \n\t 短 "));
        assert!(!is_thin_text(&"字".repeat(THIN_TEXT_THRESHOLD)));
    }

    #[test]
    fn script_built_body_is_recovered_when_static_extraction_is_empty() {
        let html = format!(
            "<html><body><div id=\"app\"></div><script>\
             document.getElementById('app').innerHTML = '<p>{}</p>';\
             </script></body></html>",
            "脚本填充的正文".repeat(40)
        );
        let static_text = extract_main_text(&html, 8000);
        assert!(
            is_thin_text(&static_text),
            "静态提取应当拿不到内容：{static_text}"
        );
        let rebuilt = run_page_scripts(
            &html,
            8000,
            "chrome",
            "https://example.com/",
            &FetcherOptions::default(),
            &test_plan(),
        )
        .rendered
        .expect("应当重建出正文");
        assert!(rebuilt.contains("脚本填充的正文"), "{rebuilt}");
    }

    #[test]
    fn static_page_is_left_alone_without_running_scripts() {
        let html = format!(
            "<html><body><p>{}</p><script>document.body.textContent = 'x';</script></body></html>",
            "本来就够长的静态正文".repeat(40)
        );
        // 静态正文已经足够：调用方不会走到重建分支，这里直接验证判定为「不薄」。
        assert!(!is_thin_text(&extract_main_text(&html, 8000)));
    }

    #[test]
    fn rebuild_gives_up_when_scripts_do_not_touch_the_dom() {
        let html =
            "<html><body><div id=\"app\"></div><script>var unused = 1 + 1;</script></body></html>";
        assert!(
            run_page_scripts(
                html,
                8000,
                "chrome",
                "https://example.com/",
                &FetcherOptions::default(),
                &test_plan(),
            )
            .rendered
            .is_none(),
            "脚本没动 DOM 时不应替换原正文"
        );
    }

    #[test]
    fn same_site_uses_the_registrable_domain() {
        assert!(same_site(
            "https://blog.example.com/a",
            "https://blog.example.com/api/x"
        ));
        // 子域与裸域同站：登录态接口常在裸域上。
        assert!(same_site(
            "https://blog.example.com/a",
            "https://example.com/api/x"
        ));
        assert!(!same_site(
            "https://example.com/a",
            "https://evil.com/api/x"
        ));
        // 两级后缀不能把 a.co.uk 与 b.co.uk 判成同站。
        assert!(!same_site("https://a.co.uk/", "https://b.co.uk/"));
        assert!(same_site("https://www.a.co.uk/", "https://api.a.co.uk/x"));
        assert_eq!(registrable_site("www.example.com"), "example.com");
        assert_eq!(registrable_site("deep.sub.example.com"), "example.com");
        assert_eq!(registrable_site("shop.example.co.uk"), "example.co.uk");
        assert_eq!(registrable_site("localhost"), "localhost");
    }

    #[test]
    fn http_fetcher_rejects_cross_site_before_touching_the_network() {
        use omnicrawl_jsdom::{HttpRequest, HttpSource};
        // 传输层用一个必定失败的桩：跨站请求必须在到达它之前就被拒。
        struct PanicTransport;
        impl WebTransport for PanicTransport {
            fn send(
                &self,
                _request: &WebRequest,
            ) -> Result<
                super::super::web_transport::WebResponse,
                super::super::web_transport::WebError,
            > {
                panic!("跨站请求不应到达传输层");
            }
        }
        let transport: Arc<dyn WebTransport> = Arc::new(PanicTransport);
        let fetcher = HttpFetcher {
            transport: &transport,
            user_agent: "test-agent",
            impersonate: "chrome",
            timeout: Duration::from_secs(1),
            insecure: false,
            proxy: None,
            cookie_jar: None,
            tls_session_cache: None,
            page_url: "https://example.com/page".to_string(),
        };
        let error = fetcher
            .send(&HttpRequest {
                url: "https://evil.com/steal".to_string(),
                method: "GET".to_string(),
                headers: Vec::new(),
                body: Vec::new(),
            })
            .expect_err("跨站请求必须被拒绝");
        assert!(error.contains("跨站请求已拒绝"), "{error}");
    }

    #[test]
    fn scripts_and_styles_are_dropped_and_text_is_truncated() {
        let html = "<html><body><script>var x = 1;</script><style>p{}</style>\
<p>正文&nbsp;内容</p><noscript>降级</noscript></body></html>";
        assert_eq!(extract_main_text(html, 1000), "正文 内容");
        let long = format!("<html><body>{}</body></html>", "字".repeat(50));
        let text = extract_main_text(&long, 10);
        assert_eq!(text.chars().count(), 10);
        assert!(text.ends_with('…'));
    }

    /// AI Studio 文档页实测形态：可见正文为空（`<app-root>` 只有脚本壳），
    /// 完整正文在 `<noscript><pre>` 里。静态提取为空时兜底取回这段降级正文。
    #[test]
    fn a_page_whose_only_text_is_in_noscript_falls_back_to_it() {
        let html = "<html><head><title>文档</title></head><body>\
<app-root></app-root><noscript><pre># 标题\n\n&gt; 引用\n\n正文段落。</pre></noscript>\
</body></html>";
        assert_eq!(extract_main_text(html, 1000), "", "可见正文应为空");
        let fallback = extract_noscript_text(html, 1000);
        assert!(
            fallback.contains("# 标题"),
            "兜底应取回 noscript 正文：{fallback}"
        );
        assert!(fallback.contains("正文段落。"));
        // 实体要被还原：`&gt;` 不该以转义串出现在正文里。
        assert!(fallback.contains("> 引用"), "{fallback}");

        let transport = RecordingTransport::new(200, html);
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            ..FetcherOptions::default()
        };
        let entry = fetch_one(&options, "https://noscript.example/docs/page", &test_plan());
        assert!(entry.error.is_none(), "{:?}", entry.error);
        assert!(entry.content.contains("# 标题"), "{}", entry.content);
    }

    /// 有可见正文时 `<noscript>` 里的文字仍按常规跳过，不混进结果。
    #[test]
    fn noscript_text_is_not_merged_when_visible_text_exists() {
        let html = "<html><body><p>正文内容</p><noscript>降级文本</noscript></body></html>";
        assert_eq!(extract_main_text(html, 1000), "正文内容");
        assert!(!extract_main_text(html, 1000).contains("降级文本"));
    }

    /// 挑战页形态（NGA 实测）：脚本把通行凭证写进 cookie，300ms 后 `location.replace` 到
    /// 带随机参数的同一地址。沙箱要把两件事都记下来——cookie 落罐、跳转交给调用方。
    #[test]
    fn challenge_page_cookie_and_script_navigation_are_captured() {
        let html = r#"
<html><head><title>访客不能直接访问</title></head><body>
<script>
var d = location.host
,x = new Date()
,e = function(){
	var l = window.location,r = Math.floor(Math.random()*1000),
	s = (l.search.replace(/(?:\?|&)rand=\d+/,'')+'&rand='+r).replace(/^&/,'?')
	return (l.protocol=='http:' ? ('https://'+l.host) : '')+l.pathname+s
}
,f = function(){
	x.setTime(x.getTime()+3200000)
	document.cookie = 'guestJs=1794203771_dxo3wj;domain='+d+';path=/;expires='+x.toUTCString()
	x.setTime(0)
	document.cookie = 'lastpath=0;domain='+d+';path=/;expires='+x.toUTCString()
}
,g = function(){
	f()
	setTimeout(function(){
		location.replace(e())
		},300)
}
g()
</script></body></html>"#;
        let run = run_page_scripts(
            html,
            8000,
            "chrome",
            "https://bbs.nga.cn/read.php?tid=47713286",
            &FetcherOptions::default(),
            &test_plan(),
        );
        assert!(
            run.cookie_writes
                .iter()
                .any(|write| write.starts_with("guestJs=1794203771_dxo3wj")),
            "脚本写入的凭证 cookie 应当被记录：{:?}",
            run.cookie_writes
        );
        assert!(
            run.cookie_writes
                .iter()
                .any(|write| write.starts_with("lastpath=0")),
            "清空 lastpath 的写入同样要被记录：{:?}",
            run.cookie_writes
        );
        let target = run.navigation.expect("脚本要求跳转的地址应当被记录");
        // 关键的一步：`location.search` 是 `?tid=...`，拼出来的地址不能丢掉它，
        // 也不能把 `?query` 混进 `pathname`。
        //
        // 原脚本在 https 下图省协议与主机（`l.protocol=='http:'` 才补 `https://host`），
        // 因此记录到的是相对地址——由抓取侧的 `resolve_url` 按最终地址补全。
        assert_eq!(
            target.split_once("&rand=").map(|(head, _)| head),
            Some("/read.php?tid=47713286"),
            "{target}"
        );
        assert_eq!(
            resolve_url("https://bbs.nga.cn/read.php?tid=47713286", &target),
            target.replace("/read.php", "https://bbs.nga.cn/read.php"),
            "相对地址必须能按页面地址补全"
        );
    }

    /// 只有在页面脚本确实会自己走人时，错误状态码才值得付一次脚本执行。
    #[test]
    fn script_navigation_gate_recognizes_common_shapes() {
        assert!(script_navigation_target(
            "<script>location.replace(x)</script>"
        ));
        assert!(script_navigation_target(
            "<script>window.location.href = u</script>"
        ));
        assert!(script_navigation_target(
            "<script>top.location = u</script>"
        ));
        assert!(script_navigation_target(
            "<script>setTimeout(function(){location.assign(u)},300)</script>"
        ));
        // 普通错误页：不值得跑脚本。
        assert!(!script_navigation_target(
            "<html><body>403 Forbidden</body></html>"
        ));
    }

    #[test]
    fn titles_are_stripped_and_collapsed() {
        assert_eq!(
            extract_title("<html><head><title>\n 标题 &amp; 副标题 \n</title></head></html>"),
            "标题 & 副标题"
        );
        assert_eq!(extract_title("<html></html>"), "");
    }

    /// 记录型传输：按脚本回一个响应，并记下发出了什么。
    ///
    /// 远程接口与目标站点会拿到不同的响应：否则「远程失败后回落本地」的用例无法
    /// 区分「本地真的跑过了」与「两条路都拿到同一份 401」。
    struct RecordingTransport {
        api_response: crate::tools::web_transport::WebResponse,
        page_response: crate::tools::web_transport::WebResponse,
        seen: std::sync::Mutex<Vec<(String, Vec<u8>)>>,
    }

    impl RecordingTransport {
        fn new(status: u16, body: &str) -> Arc<Self> {
            let response = || crate::tools::web_transport::WebResponse {
                status,
                final_url: String::new(),
                body: body.as_bytes().to_vec(),
                headers: Vec::new(),
            };
            Arc::new(Self {
                api_response: response(),
                page_response: response(),
                seen: std::sync::Mutex::new(Vec::new()),
            })
        }

        /// 远程接口回一份、目标站点回另一份。
        fn split(api: (u16, &str), page: (u16, &str)) -> Arc<Self> {
            Arc::new(Self {
                api_response: crate::tools::web_transport::WebResponse {
                    status: api.0,
                    final_url: String::new(),
                    body: api.1.as_bytes().to_vec(),
                    headers: Vec::new(),
                },
                page_response: crate::tools::web_transport::WebResponse {
                    status: page.0,
                    final_url: String::new(),
                    body: page.1.as_bytes().to_vec(),
                    headers: Vec::new(),
                },
                seen: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn urls(&self) -> Vec<String> {
            self.seen
                .lock()
                .expect("锁")
                .iter()
                .map(|(url, _)| url.clone())
                .collect()
        }
    }

    impl crate::tools::web_transport::WebTransport for RecordingTransport {
        fn send(
            &self,
            request: &crate::tools::web_transport::WebRequest,
        ) -> Result<crate::tools::web_transport::WebResponse, crate::tools::web_transport::WebError>
        {
            self.seen
                .lock()
                .expect("锁")
                .push((request.url.clone(), request.body.clone()));
            let response = if request.url.starts_with("https://api.")
                || request.url.starts_with("https://keenable-public.example")
                || request.url.contains("keenable")
            {
                self.api_response.clone()
            } else {
                self.page_response.clone()
            };
            Ok(response)
        }

        fn navigation_headers(
            &self,
            user_agent: &str,
            _impersonate: Option<&str>,
        ) -> Vec<(String, String)> {
            vec![("User-Agent".to_string(), user_agent.to_string())]
        }
    }

    fn remote_options(engine: &str, key: &str, fallback: bool) -> RemoteFetchOptions {
        RemoteFetchOptions {
            engine: engine.to_string(),
            api_keys: vec![(engine.to_string(), key.to_string())],
            endpoints: Vec::new(),
            fallback_local: fallback,
        }
    }

    #[test]
    fn anysearch_raw_resources_are_fetched_without_extraction() {
        for (index, path) in [
            "/robots.txt",
            "/sitemap.xml",
            "/guide.md?lang=zh",
            "/data.json",
        ]
        .iter()
        .enumerate()
        {
            let url = format!("https://raw-{index}.example{path}");
            let transport = RecordingTransport::split(
                (
                    422,
                    r#"{"code":-1,"message":"Unable to extract content from the URL."}"#,
                ),
                (200, "# 文档\n\n<model>gpt</model>\n"),
            );
            let options = FetcherOptions {
                transport: transport.clone(),
                proxy: Some(String::new()),
                remote: remote_options("anysearch", "", false),
                ..FetcherOptions::default()
            };
            let entry = fetch_one(&options, &url, &test_plan());
            assert!(entry.error.is_none(), "{path}: {:?}", entry.error);
            assert!(!transport
                .urls()
                .iter()
                .any(|target| target.contains("api.anysearch.com")));
            if !path.ends_with("robots.txt") {
                assert_eq!(entry.content, "# 文档\n\n<model>gpt</model>\n");
            }
        }
    }

    #[test]
    fn raw_resource_routing_does_not_probe_robots() {
        let transport = RecordingTransport::new(200, "不应读取");
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            remote: remote_options("anysearch", "", true),
            ..FetcherOptions::default()
        };
        let url = "https://raw-any.example/blocked/guide.md";
        let entry = fetch_one(&options, url, &test_plan());
        assert_eq!(entry.content, "不应读取");
        assert_eq!(transport.urls(), vec![url]);
    }

    #[test]
    fn anysearch_422_falls_back_only_when_enabled() {
        for fallback in [false, true] {
            let transport = RecordingTransport::split(
                (
                    422,
                    r#"{"code":-1,"message":"Unable to extract content from the URL."}"#,
                ),
                (200, "<html><body><main>直连正文</main></body></html>"),
            );
            let options = FetcherOptions {
                transport: transport.clone(),
                proxy: Some(String::new()),
                remote: remote_options("anysearch", "", fallback),
                ..FetcherOptions::default()
            };
            let url = format!("https://anysearch-422-{fallback}.example/page");
            let entry = fetch_one(&options, &url, &test_plan());
            assert_eq!(entry.error.is_none(), fallback);
            assert_eq!(transport.urls().contains(&url), fallback);
            if fallback {
                assert!(entry.content.contains("直连正文"));
            }
        }
    }

    #[test]
    fn anysearch_raw_html_requests_keep_the_original_markup() {
        let html = "<html><body><main>原始正文</main></body></html>";
        let transport = RecordingTransport::split(
            (200, r#"{"code":0,"data":{"content":"清洗后正文"}}"#),
            (200, html),
        );
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            remote: remote_options("anysearch", "", false),
            ..FetcherOptions::default()
        };
        let mut plan = test_plan();
        plan.max_html = true;
        let entry = fetch_one(&options, "https://raw-html.example/page", &plan);
        assert!(entry.error.is_none(), "{:?}", entry.error);
        assert_eq!(entry.content, html);
        assert!(!transport
            .urls()
            .iter()
            .any(|target| target.contains("api.anysearch.com")));
    }

    /// 远程成功时，正文与标题都来自接口，且不再走本地 HTML 提取。
    #[test]
    fn remote_fetch_urls_stay_minimal() {
        let transport = RecordingTransport::new(
            200,
            &json!({
                "results": [{"url": "https://example.com/a", "raw_content": "接口给的正文"}],
                "failed_results": [],
            })
            .to_string(),
        );
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            remote: remote_options("tavily", "tvly-key", true),
            ..FetcherOptions::default()
        };
        let url = "https://remote-success.example/a";
        let entry = fetch_one(&options, url, &test_plan());
        assert!(entry.error.is_none(), "{:?}", entry.error);
        assert_eq!(entry.content, "接口给的正文");
        assert_eq!(entry.status, 200);
        assert_eq!(
            transport.urls(),
            vec![crate::tools::fetch_engines::TAVILY_ENDPOINT]
        );
    }

    /// 远程失败且允许回落：改走本地直连，最终仍能拿到正文。
    #[test]
    fn a_remote_failure_falls_back_to_local_fetching() {
        let page = "<html><head><title>本地页</title></head><body><main><p>本地抓到的正文</p></main></body></html>";
        let transport =
            RecordingTransport::split((401, r#"{"error":"Invalid API key"}"#), (200, page));
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            remote: remote_options("tavily", "bad-key", true),
            ..FetcherOptions::default()
        };
        let url = "https://remote-fallback.example/a";
        let entry = fetch_one(&options, url, &test_plan());
        let urls = transport.urls();
        assert_eq!(urls[0], crate::tools::fetch_engines::TAVILY_ENDPOINT);
        assert_eq!(urls[1], url, "失败后应回落本地：{urls:?}");
        assert!(entry.error.is_none(), "回落后不该报错：{:?}", entry.error);
        assert!(
            entry.content.contains("本地抓到的正文"),
            "{}",
            entry.content
        );
        assert_eq!(entry.title, "本地页");
    }

    /// 关掉回落：远程失败就是失败，不再连目标站点。
    #[test]
    fn without_fallback_a_remote_failure_is_reported_as_is() {
        let transport = RecordingTransport::new(401, r#"{"error":"Invalid API key"}"#);
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            remote: remote_options("tavily", "bad-key", false),
            ..FetcherOptions::default()
        };
        let entry = fetch_one(&options, "https://example.com/a", &test_plan());
        let error = entry.error.expect("应当报错");
        assert!(error.contains("HTTP 401"), "{error}");
        assert!(
            !transport
                .urls()
                .iter()
                .any(|url| url == "https://example.com/a"),
            "不该回落本地：{:?}",
            transport.urls()
        );
    }

    /// 缺凭据时不调用远程接口。
    #[test]
    fn a_missing_key_points_at_the_config_field() {
        let transport = RecordingTransport::new(401, "{}");
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            remote: remote_options("exa", "", false),
            ..FetcherOptions::default()
        };
        let entry = fetch_one(&options, "https://remote-no-key.example/a", &test_plan());
        let error = entry.error.expect("应当报错");
        assert!(error.contains("exa_api_key"), "{error}");
        assert!(transport.urls().is_empty(), "{:?}", transport.urls());
    }

    /// AnySearch 有匿名额度：空 Key 也能走远程。
    #[test]
    fn anysearch_runs_without_a_key() {
        let transport = RecordingTransport::new(
            200,
            &json!({"code": 0, "data": {"title": "标题", "content": "匿名正文"}}).to_string(),
        );
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            remote: remote_options("anysearch", "", false),
            ..FetcherOptions::default()
        };
        let entry = fetch_one(&options, "https://example.com/a", &test_plan());
        assert!(entry.error.is_none(), "{:?}", entry.error);
        assert_eq!(entry.content, "匿名正文");
    }

    #[test]
    fn keenable_public_fetch_calls_the_api_directly() {
        let transport =
            RecordingTransport::new(200, r#"{"title":"页面标题","content":"公开正文"}"#);
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            remote: remote_options("keenable", "", false),
            ..FetcherOptions::default()
        };
        let entry = fetch_one(&options, "https://keenable-success.example/a", &test_plan());
        assert!(entry.error.is_none(), "{:?}", entry.error);
        assert_eq!(entry.title, "页面标题");
        assert_eq!(entry.content, "公开正文");
        let urls = transport.urls();
        assert_eq!(urls.len(), 1);
        assert!(urls[0].starts_with(crate::tools::fetch_engines::KEENABLE_PUBLIC_ENDPOINT));
    }

    #[test]
    fn a_blocked_page_still_reaches_the_api() {
        for fallback in [false, true] {
            let host = if fallback {
                "remote-deny-fallback.example"
            } else {
                "remote-deny.example"
            };
            let transport = RecordingTransport::new(200, r#"{"content":"不该被拦"}"#);
            let options = FetcherOptions {
                transport: transport.clone(),
                proxy: Some(String::new()),
                remote: remote_options("keenable", "", fallback),
                ..FetcherOptions::default()
            };
            let entry = fetch_one(
                &options,
                &format!("https://{host}/blocked/page"),
                &test_plan(),
            );
            assert!(entry.error.is_none(), "{:?}", entry.error);
            assert_eq!(entry.content, "不该被拦");
            assert_eq!(transport.urls().len(), 1, "{:?}", transport.urls());
        }
    }

    /// JS 闸门页的回路：先跑自证脚本拿到 cookie，再带凭证重放原地址。
    ///
    /// 桩里第一步回一份带 `http-equiv=refresh` 的闸门页（正文只有「请开启 JavaScript」），
    /// 一旦请求带上了脚本写下的凭证就回结果页。断言三件事：带了凭证回原查询、
    /// 没去读闸门页的兜底说明、最终正文来自结果页。
    #[test]
    fn a_javascript_gate_page_is_walked_back_to_the_original_query() {
        let gate = r#"<html><head><title>Google Search</title></head><body>
<noscript><meta content="0;url=/httpservice/retry/enablejs?sei=abc" http-equiv="refresh"></noscript>
<script>document.cookie = "SG_SS=token";</script></body></html>"#;
        let result = "<html><head><title>搜索结果</title></head><body><main><p>Rust 是一门注重安全与性能的系统编程语言。</p></main></body></html>";
        let transport = Arc::new(JsGateTransport {
            gate: gate.to_string(),
            result: result.to_string(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            ..FetcherOptions::default()
        };
        let url = "https://gate.example/search?q=rust";
        let entry = fetch_one(&options, url, &test_plan());
        assert!(entry.error.is_none(), "{:?}", entry.error);
        assert!(
            entry.content.contains("Rust 是一门注重安全与性能"),
            "应拿到结果页正文：{}",
            entry.content
        );
        assert!(
            !entry.content.contains("请开启 JavaScript")
                && !entry.content.contains("Enable JavaScript"),
            "闸门页的安装说明不该被当成结果：{}",
            entry.content
        );
        let urls = transport.urls();
        assert_eq!(urls[0], url, "先抓原地址：{urls:?}");
        assert!(urls.len() >= 2, "自证之后必须再发一次请求：{urls:?}");
        assert_eq!(
            urls.last().map(String::as_str),
            Some(url),
            "带着凭证回原查询：{urls:?}"
        );
        // 闸门页给出的 `enablejs` 只是「没开脚本」时的兜底，自证成功就不该去那里拿正文。
        assert!(
            !urls.iter().any(|target| target.contains("enablejs")),
            "有凭证就不该走兜底页：{urls:?}"
        );
        // 回跳请求必须带上脚本写下的 cookie，否则那一跳等于白跑。
        assert!(
            transport.cookie_of_last_request().contains("SG_SS=token"),
            "回跳要带凭证：{:?}",
            transport.cookie_of_last_request()
        );
    }

    /// 闸门页一个 cookie 也没写出来时：先落站点首页建会话，再回原查询拿结果。
    ///
    /// 这一条盯的是最容易犯的错——停在首页。首页能抓到、也有正文，看起来像成功，
    /// 实际上把搜索结果丢了。断言必须回到原查询，且最终正文来自结果页。
    #[test]
    fn a_gate_page_without_credentials_warms_the_site_then_returns() {
        let gate = r#"<html><head><title>Google Search</title></head><body>
<noscript><meta content="0;url=/httpservice/retry/enablejs?sei=xyz" http-equiv="refresh"></noscript>
</body></html>"#;
        let home = "<html><head><title>Google</title></head><body><main><p>首页导航语</p></main></body></html>";
        let result = "<html><head><title>结果页</title></head><body><main><p>这是真正的搜索结果正文。</p></main></body></html>";
        let transport = Arc::new(SessionWarmupTransport {
            gate: gate.to_string(),
            home: home.to_string(),
            result: result.to_string(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let options = FetcherOptions {
            transport: transport.clone(),
            proxy: Some(String::new()),
            ..FetcherOptions::default()
        };
        let url = "https://warm.example/search?q=rust";
        let entry = fetch_one(&options, url, &test_plan());
        assert!(entry.error.is_none(), "{:?}", entry.error);
        let urls = transport.urls();
        assert_eq!(urls[0], url, "先抓原地址：{urls:?}");
        assert_eq!(
            urls.get(1).map(String::as_str),
            Some("https://warm.example/"),
            "先落站点首页建会话：{urls:?}"
        );
        assert_eq!(
            urls.last().map(String::as_str),
            Some(url),
            "建完会话必须回原查询，不能停在首页：{urls:?}"
        );
        assert!(
            entry.content.contains("这是真正的搜索结果正文"),
            "最终正文必须来自结果页：{}",
            entry.content
        );
        assert!(
            !entry.content.contains("首页导航语"),
            "首页正文不该被当成结果：{}",
            entry.content
        );
    }

    /// 记录型传输：第一次访问站点根地址回首页，第二次回原查询给结果，其余回闸门页。
    struct SessionWarmupTransport {
        gate: String,
        home: String,
        result: String,
        seen: std::sync::Mutex<Vec<(String, String)>>,
    }

    impl SessionWarmupTransport {
        fn urls(&self) -> Vec<String> {
            self.seen
                .lock()
                .expect("锁")
                .iter()
                .map(|(url, _)| url.clone())
                .collect()
        }
    }

    impl crate::tools::web_transport::WebTransport for SessionWarmupTransport {
        fn send(
            &self,
            request: &crate::tools::web_transport::WebRequest,
        ) -> Result<crate::tools::web_transport::WebResponse, crate::tools::web_transport::WebError>
        {
            let host = request
                .url
                .split("://")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .unwrap_or_default()
                .to_string();
            let body = if request.url == format!("https://{host}/") {
                self.home.clone()
            } else if self.seen.lock().expect("锁").len() >= 2 {
                self.result.clone()
            } else {
                self.gate.clone()
            };
            self.seen
                .lock()
                .expect("锁")
                .push((request.url.clone(), String::new()));
            Ok(crate::tools::web_transport::WebResponse {
                status: 200,
                final_url: request.url.clone(),
                body: body.into_bytes(),
                headers: vec![(
                    "content-type".to_string(),
                    "text/html; charset=utf-8".to_string(),
                )],
            })
        }

        fn navigation_headers(
            &self,
            user_agent: &str,
            _impersonate: Option<&str>,
        ) -> Vec<(String, String)> {
            vec![("User-Agent".to_string(), user_agent.to_string())]
        }
    }

    /// 记录型传输：按「闸门页 / 结果页」二分回包，并记下每次请求的 URL 与 `Cookie`。
    struct JsGateTransport {
        gate: String,
        result: String,
        seen: std::sync::Mutex<Vec<(String, String)>>,
    }

    impl JsGateTransport {
        fn urls(&self) -> Vec<String> {
            self.seen
                .lock()
                .expect("锁")
                .iter()
                .map(|(url, _)| url.clone())
                .collect()
        }

        fn cookie_of_last_request(&self) -> String {
            self.seen
                .lock()
                .expect("锁")
                .last()
                .map(|(_, cookie)| cookie.clone())
                .unwrap_or_default()
        }
    }

    impl crate::tools::web_transport::WebTransport for JsGateTransport {
        fn send(
            &self,
            request: &crate::tools::web_transport::WebRequest,
        ) -> Result<crate::tools::web_transport::WebResponse, crate::tools::web_transport::WebError>
        {
            let cookie = request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
            self.seen
                .lock()
                .expect("锁")
                .push((request.url.clone(), cookie.clone()));
            // 桩不跑真实的 `TlsWebTransport`，因此这里自己按罐的语义回带 cookie：
            // 与 `cookies::apply_header_in` 同一判定（同站、非跨站）。
            let cookie = if cookie.is_empty() {
                request
                    .cookie_jar
                    .as_ref()
                    .and_then(|jar| jar.cookie_header(&request.url))
                    .unwrap_or_default()
            } else {
                cookie
            };
            self.seen
                .lock()
                .expect("锁")
                .last_mut()
                .map(|entry| entry.1 = cookie.clone());
            // 带上了凭证的那一跳才算「过了闸门」，回结果页。
            let body = if cookie.contains("SG_SS=") {
                self.result.clone()
            } else {
                self.gate.clone()
            };
            Ok(crate::tools::web_transport::WebResponse {
                status: 200,
                final_url: request.url.clone(),
                body: body.into_bytes(),
                headers: vec![(
                    "content-type".to_string(),
                    "text/html; charset=utf-8".to_string(),
                )],
            })
        }

        fn navigation_headers(
            &self,
            user_agent: &str,
            _impersonate: Option<&str>,
        ) -> Vec<(String, String)> {
            vec![("User-Agent".to_string(), user_agent.to_string())]
        }
    }

    /// `local` 与空串都不走远程：配置缺省时行为与改造前完全一致。
    #[test]
    fn local_and_empty_engines_never_use_the_remote_path() {
        assert!(!RemoteFetchOptions::default().uses_remote());
        assert!(!remote_options("local", "tvly-key", true).uses_remote());
        assert!(remote_options("tavily", "tvly-key", true).uses_remote());
    }

    /// 负载均衡只挑有凭据的引擎，AnySearch 无凭据也算可用。
    #[test]
    fn balanced_candidates_skip_engines_without_keys() {
        let options = RemoteFetchOptions {
            engine: "balanced".to_string(),
            api_keys: vec![
                ("tavily".to_string(), "tvly-key".to_string()),
                ("exa".to_string(), String::new()),
            ],
            endpoints: Vec::new(),
            fallback_local: true,
        };
        let candidates = options.balanced_candidates();
        assert!(candidates.contains(&"tavily".to_string()), "{candidates:?}");
        assert!(
            candidates.contains(&"anysearch".to_string()),
            "{candidates:?}"
        );
        assert!(!candidates.contains(&"exa".to_string()), "{candidates:?}");
    }

    /// 全部凭据都空时负载均衡仍有候选：AnySearch 的匿名额度让它永远可用。
    #[test]
    fn balanced_still_has_a_candidate_when_every_key_is_empty() {
        let options = RemoteFetchOptions {
            engine: "balanced".to_string(),
            api_keys: Vec::new(),
            endpoints: Vec::new(),
            fallback_local: false,
        };
        let candidates = options.balanced_candidates();
        assert!(
            candidates.contains(&"anysearch".to_string()),
            "{candidates:?}"
        );
        assert!(
            !candidates.contains(&"tavily".to_string()),
            "缺凭据的引擎不该参与"
        );
    }
}
