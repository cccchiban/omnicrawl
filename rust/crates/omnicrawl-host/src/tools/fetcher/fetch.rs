use super::options::{FetchEntry, FetchError, FetchPlan, FetcherOptions, THIN_TEXT_THRESHOLD};
use super::scripts::run_page_scripts;
use super::*;
pub(super) fn fetch_parallel(
    options: &FetcherOptions,
    urls: &[String],
    plan: &FetchPlan,
) -> Vec<FetchEntry> {
    let workers = std::cmp::max(1, std::cmp::min(urls.len(), options.max_workers));
    let chunk_size = urls.len().div_ceil(workers);
    let mut collected: Vec<(usize, FetchEntry)> = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = urls
            .chunks(chunk_size)
            .enumerate()
            .map(|(chunk_index, chunk)| {
                let offset = chunk_index * chunk_size;
                scope.spawn(move || {
                    chunk
                        .iter()
                        .enumerate()
                        .map(|(index, url)| (offset + index, fetch_one(options, url, plan)))
                        .collect::<Vec<(usize, FetchEntry)>>()
                })
            })
            .collect();
        for handle in handles {
            match handle.join() {
                Ok(items) => collected.extend(items),
                Err(_) => collected.push((
                    usize::MAX,
                    FetchEntry::failed("", "抓取线程异常终止。".to_string()),
                )),
            }
        }
    });
    collected.sort_by_key(|(index, _)| *index);
    collected.into_iter().map(|(_, entry)| entry).collect()
}

pub(super) fn fetch_one(options: &FetcherOptions, url: &str, plan: &FetchPlan) -> FetchEntry {
    if let Some(entry) = fetch_remote_entry(options, url, plan) {
        return entry;
    }
    match fetch_one_inner(options, url, plan) {
        Ok(entry) => entry,
        Err(FetchError::Fatal(message)) => FetchEntry::failed(url, message),
        Err(FetchError::Transport(kind, message)) => {
            FetchEntry::failed(url, friendly_error(kind, &message))
        }
    }
}

/// 走远程抓取接口；`None` 表示这次该交给本地抓取（未启用、或失败后回落）。
fn fetch_remote_entry(options: &FetcherOptions, url: &str, plan: &FetchPlan) -> Option<FetchEntry> {
    if !options.remote.uses_remote()
        || plan.max_html
        || super::super::fetch_engines::raw_resource(url)
    {
        return None;
    }
    let outcome = super::super::fetch_engines::remote_entry(
        options.transport.as_ref(),
        &options.remote,
        &super::super::fetch_engines::RemotePlan {
            url,
            insecure: plan.insecure,
            impersonate: plan.impersonate.as_str(),
            timeout: plan.timeout,
            max_chars: plan.max_chars,
            proxy: options.proxy.clone(),
        },
    )?;
    Some(match outcome {
        Ok(entry) => FetchEntry::done(url, 200, url.to_string(), entry.title, entry.content),
        Err(error) => FetchEntry::failed(url, error.0),
    })
}

fn fetch_one_inner(
    options: &FetcherOptions,
    url: &str,
    plan: &FetchPlan,
) -> Result<FetchEntry, FetchError> {
    let mut current = url.to_string();
    // 最后一跳是不是「请开启 JavaScript」的闸门页：是就说明本次抓取没拿到内容，
    // 不能把它的安装说明当结果交出去。
    let mut gate_page: bool;
    // 循环结束时这几个都已被最后一轮赋值；初值只为「至少一轮」这一前提，不参与结果。
    let mut status: u16;
    let mut final_url: String;
    let mut html_text: String;
    // 上一跳的最终地址：页面自己发起的导航（meta refresh、脚本 `location`）会把它填成
    // `Referer`——真实浏览器就是这么带的，而不少站点的挑战校验正是拿它做同源判据。
    let mut initiator: Option<String> = None;
    let mut meta_hops = 0usize;
    let mut script_hops = 0usize;
    // 「建会话后重放原地址」单独计数：它不属于脚本跳转，也不能无限重复。
    let mut session_hops = 0usize;
    // 上一次跳是为了建会话而落到站点首页：落地之后必须回到原查询，不能就此收工。
    let mut session_replay_pending = false;
    // 被限流后的退避重试次数（见 `MAX_RATE_LIMIT_RETRIES`）。
    let mut retry_hops = 0usize;
    let mut rendered: Option<String>;
    loop {
        // 同一站点的连发按人速隔开（见 `FetcherOptions::same_host_interval_ms`）。
        // 闸门在传输层之前、且按站点而不是按 URL 记：并行抓多个站点时各自互不等待。
        if plan.same_host_interval > Duration::ZERO {
            if let Some(host) = host_of(&current) {
                pace_host(&host, plan.same_host_interval);
            }
        }
        rendered = None;
        let mut request = WebRequest::new(
            current.clone(),
            options
                .transport
                .navigation_headers(&options.user_agent, Some(plan.impersonate.as_str())),
            plan.timeout,
        );
        request.proxy = resolve_proxy(&current, options);
        request.insecure = plan.insecure;
        request.max_redirects = MAX_REDIRECTS;
        request.impersonate = Some(plan.impersonate.clone());
        request.cookie_jar = options.cookie_jar.clone();
        request.tls_session_cache = options.tls_session_cache.clone();
        request.initiator = initiator.clone();
        let response = options
            .transport
            .send(&request)
            .map_err(|error| FetchError::Transport(error.kind, error.message))?;
        status = response.status;
        html_text = response.text();
        final_url = response.final_url.clone();
        trace_hop(&current, status, &final_url, options.cookie_jar.as_deref());

        let media_type = response
            .header("content-type")
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if status < 400
            && !plan.max_html
            && (super::super::fetch_engines::raw_resource(url)
                || (media_type.starts_with("text/") && media_type != "text/html")
                || matches!(media_type.as_str(), "application/json" | "application/xml"))
        {
            return Ok(FetchEntry::done(
                url,
                status,
                final_url,
                String::new(),
                truncate(&html_text, plan.max_chars),
            ));
        }
        // 页面脚本这一趟同时管两件事：把「写 cookie + 跳转」的挑战页走完，以及为
        // 外壳型页面重建正文。错误状态码只有在脚本确实喊了跳转时才值得跑一次脚本。
        let static_text = if plan.max_html {
            String::new()
        } else {
            extract_page_text(&html_text, plan.max_chars)
        };
        let wants_scripts = plan.run_scripts
            && if status >= 400 {
                // 错误页没有正文可保，只有「页面自己要求跳转」才值得付一次脚本执行的代价。
                script_navigation_target(&html_text)
            } else if plan.max_html {
                // 调用方要的是原始 HTML：没有正文要重建，脚本只为重建而跑。
                false
            } else {
                plan.force_scripts || is_thin_text(&static_text)
            };
        if wants_scripts {
            let run = run_page_scripts(
                &html_text,
                plan.max_chars,
                plan.impersonate.as_str(),
                &final_url,
                options,
                plan,
            );
            // 脚本写下的 cookie 立刻落进罐：下一跳要带着它才过得去。
            super::super::cookies::harvest(
                options.cookie_jar.as_deref(),
                &final_url,
                run.cookie_writes.iter().map(String::as_str),
            );
            // 脚本自己要求的跳转（挑战页的「写凭证 → 重跳」）：只跟有限的几次，
            // 并把它记作下一跳的发起方——站点常按 `Referer` 判断是否同源。
            let follow = run
                .navigation
                .as_deref()
                .filter(|_| script_hops < MAX_SCRIPT_REDIRECTS)
                .map(|target| resolve_url(&final_url, target));
            if let Some(target) = follow {
                if target != current {
                    script_hops += 1;
                    initiator = Some(final_url.clone());
                    current = target;
                    continue;
                }
            }
            // 自证成功的第二种出口：脚本不跳走，只把凭证写进 cookie，并要求回到原查询。
            // 只在这一跳确实落回了「JS 门槛页」时才做，且只做一次——门槛页本身没有正文，
            // 不回头就等于把一次成功的自证白白扔掉。
            //
            // 回跳时**不带** `Referer`：浏览器在 `location.replace` 之后紧接着重放地址栏
            // 输入时，这一跳的发起方是「无」，`sec-fetch-site` 因此是 `none`。把闸门页填进
            // `initiator` 会把它描述成 `same-origin` 的站内跳转，与真实浏览器的请求自相矛盾。
            if !run.cookie_writes.is_empty()
                && script_hops < MAX_SCRIPT_REDIRECTS
                && super::super::fetch_engines::js_gate(&html_text)
            {
                script_hops += 1;
                initiator = None;
                current = url.to_string();
                continue;
            }
            // 闸门页没给出可用的凭证：真实浏览器的第一步是**先落站点首页**建立会话。
            // 站点据此下发 `NID` / `AEC` 这类会话 cookie，闸门页判定的正是「这个会话有
            // 没有走过正常入口」；随后才带这些 cookie 重放原查询。
            //
            // 两步都算「地址栏级别的输入」（浏览器里是新开标签访问站点、再输入查询），
            // 因此都**不带** `Referer`：从闸门页带着 `Referer` 回查询是浏览器不会发生的事。
            //
            // 顺序由 `session_hops` 决定：第 1 次落首页，之后每次都回原地址。
            // `MAX_SESSION_REPLAYS` 挡住原地打转。
            if run.cookie_writes.is_empty()
                && session_hops < MAX_SESSION_REPLAYS
                && super::super::fetch_engines::js_gate(&html_text)
            {
                let target = match super::super::fetch_engines::origin_of(url) {
                    Some(origin) if session_hops == 0 => origin,
                    _ => url.to_string(),
                };
                // 目标就是当前地址时不再重发：那只会把同一份闸门页再取一遍。
                if target != current {
                    session_hops += 1;
                    session_replay_pending = target != url;
                    initiator = None;
                    current = target;
                    continue;
                }
                // 目标就是当前地址：已经没有可再走的下一步，别再原地重试同一页。
                session_hops = MAX_SESSION_REPLAYS;
            }
            rendered = run.rendered;
        }

        if status >= 400 {
            // 人机验证页不是限流：`/sorry/index` 是「请你先证明自己是人」的独立页面，
            // 到达它说明对端已经把这次会话判成自动化流量。重试只会把同一份判定再拿一次，
            // 而且重试时还带着自证用的 `sg_ss` 参数——那更像在硬闯。如实报错并说明这是
            // 验证页，由调用方决定要不要换策略（换出口、降速、改走站点自己的搜索接口）。
            if super::super::fetch_engines::verification_page(&final_url, &html_text) {
                return Err(FetchError::Fatal(
                    super::super::fetch_engines::verification_message(&final_url),
                ));
            }
            // 限流是「慢一点就能过」，不是「这一页取不到」：按对端给的 `Retry-After`
            // （没有就按站点间隔的整数倍）让一次再走，不动任何其余参数。
            if status == 429 && retry_hops < MAX_RATE_LIMIT_RETRIES {
                retry_hops += 1;
                let wait = response
                    .header("retry-after")
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map(Duration::from_secs)
                    .unwrap_or(plan.same_host_interval * 4)
                    .min(MAX_RATE_LIMIT_WAIT);
                std::thread::sleep(wait);
                initiator = None;
                continue;
            }
            return Err(FetchError::Fatal(format!(
                "HTTP {status}（目标返回错误状态码）"
            )));
        }
        // 闸门页的正文一律丢掉：它只有「请开启 JavaScript」的安装说明，把它当结果返回
        // 会让一次成功的自证看起来像抓到了页面。自证已经成功（脚本写了凭证或回跳已发），
        // 这一页就没有任何价值；循环末尾用下面的 `gate_page` 标记把它排除。
        gate_page = super::super::fetch_engines::js_gate(&html_text);
        // 为了建会话落到站点首页之后，必须回到原查询：停在首页等于把搜索结果丢在半路
        // （首页能抓到、正文也有，正是因为这样才更容易被误当成「抓到了」）。
        if session_replay_pending && !gate_page {
            session_replay_pending = false;
            initiator = None;
            current = url.to_string();
            continue;
        }
        match meta_refresh_target(&html_text, &final_url) {
            // 闸门页上的 `refresh` 是「没开脚本时的兜底」：脚本已经自证成功时再去读完
            // 那个兜底页，只会把「请开启 JavaScript」的安装说明当成结果。
            Some(target) if meta_hops < MAX_META_REDIRECTS && !gate_page => {
                meta_hops += 1;
                initiator = Some(final_url.clone());
                current = target;
            }
            _ => break,
        }
    }
    let title = extract_title(&html_text);
    let content = if plan.max_html {
        html_text
    } else {
        // 脚本重建出的正文才是这一页的真实内容；没有就当静态提取的结果。
        match rendered {
            Some(text) => text,
            None => extract_page_text(&html_text, plan.max_chars),
        }
    };
    if !plan.max_html && gate_page && content.trim().is_empty() {
        // 自证走完了但结果页也没给出正文：如实说清「闸门页没有内容可交」，不把安装说明
        // 冒充成搜索结果，也不假装抓取成功。
        return Err(FetchError::Fatal(format!(
            "目标返回了 JS 闸门页（{final_url}），自证后仍未拿到正文"
        )));
    }
    Ok(FetchEntry::done(url, status, final_url, title, content))
}

/// 页面脚本会不会自己走人：`location.replace/assign/href =` 与 `top.location =` 等写法。
///
/// 只用来判断「这一页的脚本会不会导航」，不解析具体地址——真实地址由沙箱执行脚本后
/// 记录（脚本可能用变量拼出来，正则看不出来）。因此它是一道**代价闸门**，不是导航实现。
pub(super) fn script_navigation_target(html_text: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(r"(?i)location\s*(?:\.\s*(?:replace|assign|href)|\[[^\]]*\])|\.location\s*=")
            .expect("脚本跳转正则应当合法")
    });
    pattern.is_match(html_text)
}

/// 正文短到不像「抓到了内容」时返回 `true`：用于决定是否值得再跑一次脚本重建。
pub(super) fn is_thin_text(text: &str) -> bool {
    text.chars()
        .filter(|character| !character.is_whitespace())
        .count()
        < THIN_TEXT_THRESHOLD
}
/// 逐跳诊断：设 `OMNICRAWL_FETCH_TRACE=1` 时把每一跳的 URL、状态、最终地址与罐里的
/// cookie 条数打到 stderr。
///
/// 抓取链现在会为闸门页、重定向、脚本跳转各发若干次请求，「为什么停在首页」「为什么
/// 被限流」这类问题只能靠跳序回答；而它平时一行都不该出声，所以开关在环境变量上。
fn trace_hop(
    requested: &str,
    status: u16,
    final_url: &str,
    jar: Option<&super::super::cookies::CookieJar>,
) {
    if std::env::var_os("OMNICRAWL_FETCH_TRACE").is_none() {
        return;
    }
    eprintln!(
        "[fetch] {status} {requested} -> {final_url} cookies={}",
        jar.map(super::super::cookies::CookieJar::count)
            .unwrap_or(0)
    );
}

/// 按站点排队：让同一 host 的两次请求之间至少隔 `interval`。
///
/// 为什么不是「每个抓取线程自己 sleep」：`fetcher` 默认并行抓多个 URL，同站点的几次
/// 交互分散在不同线程里时，各自 sleep 完全挡不住「同一毫秒连击」。这里用一张按 host
/// 记账的共享表，谁先到谁占住下一个时间片，其余人等自己的那一格。
fn pace_host(host: &str, interval: Duration) {
    static GATES: OnceLock<std::sync::Mutex<std::collections::HashMap<String, Instant>>> =
        OnceLock::new();
    let gates = GATES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let slot = {
        let mut guard = gates.lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        let entry = guard.entry(host.to_ascii_lowercase()).or_insert(now);
        let slot = (*entry).max(now);
        *entry = slot + interval;
        // 表不该随访问过的站点无限增长：抓一次网页碰到的 host 数量有界，偶尔清理即可。
        if guard.len() > 64 {
            guard.retain(|_, next| *next > now);
        }
        slot
    };
    let wait = slot.saturating_duration_since(Instant::now());
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }
}

/// `None` 表示自动检测系统代理；内网/本机目标一律直连。
pub(super) fn resolve_proxy(url: &str, options: &FetcherOptions) -> Option<String> {
    let host = host_of(url).unwrap_or_default();
    if is_private_host(&host) {
        return None;
    }
    match options.proxy.as_deref() {
        None => detect_windows_proxy(),
        Some("") => None,
        Some(explicit) => Some(explicit.to_string()),
    }
}

fn friendly_error(kind: WebErrorKind, message: &str) -> String {
    match kind {
        WebErrorKind::Timeout => "请求超时。".to_string(),
        WebErrorKind::Connect => "无法连接目标（网络不可达或目标拒绝连接）。".to_string(),
        WebErrorKind::Tls => {
            "TLS 证书校验失败；内网自签名站点可在参数中加 insecure=true 重试。".to_string()
        }
        // 握手谈不成与证书无关：这里必须透出真实原因，否则会把人引去查证书。
        WebErrorKind::Handshake => format!("TLS 握手失败：{message}"),
        WebErrorKind::Other => format!("网络请求失败：{message}"),
    }
}
