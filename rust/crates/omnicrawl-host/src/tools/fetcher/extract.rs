use super::options::NON_CONTENT_TAGS;
use super::*;
pub fn as_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().map(|item| item != 0.0).unwrap_or(false),
        Some(Value::String(text)) => matches!(
            text.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => default,
    }
}

/// 解析 `urls` 参数：逗号或换行分隔字符串、JSON 数组字符串或 JSON 数组。
///
/// 换行分隔与逗号等价：模型常把多条网址一行一条地写进同一个字符串，按整串当单个 URL
/// 会拼出必然失败的地址。
pub fn parse_urls(value: Option<&Value>) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    match value {
        Some(Value::String(text)) => {
            let raw = text.trim();
            if raw.is_empty() {
                return Vec::new();
            }
            match serde_json::from_str::<Value>(raw) {
                Ok(Value::Array(items)) => parts = items.iter().map(scalar_text).collect(),
                Ok(_) => {}
                Err(_) => {
                    parts = raw
                        .split([',', '\n', '\r'])
                        .map(|part| part.trim().to_string())
                        .collect()
                }
            }
        }
        Some(Value::Array(items)) => parts = items.iter().map(scalar_text).collect(),
        _ => {}
    }
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .take(MAX_URLS)
        .collect()
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.trim().to_string(),
        Value::Bool(flag) => if *flag { "True" } else { "False" }.to_string(),
        other => omnicrawl_controllers::json::python_repr(other)
            .trim()
            .to_string(),
    }
}

/// 解析 `<meta http-equiv="refresh" content="N; url=X">` 的跳转目标。
///
/// 属性顺序不固定：Google 的挑战页把 `content` 写在 `http-equiv` **之前**
/// （`<meta content="0;url=/httpservice/retry/enablejs?sei=..." http-equiv="refresh">`）。
/// 因此按「整条 meta 标签」取属性串，再分别找 `http-equiv` 与 `content`，两种写法都认。
pub fn meta_refresh_target(html_text: &str, base_url: &str) -> Option<String> {
    let tag = meta_tag_pattern();
    let refresh = refresh_attr_pattern();
    let content = meta_content_pattern();
    let url_pattern = meta_url_pattern();
    for capture in tag.captures_iter(html_text) {
        let attributes = &capture[1];
        let Some(qualifier) = refresh.captures(attributes) else {
            continue;
        };
        if !qualifier[1].eq_ignore_ascii_case("refresh") {
            continue;
        }
        let Some(value) = content.captures(attributes) else {
            continue;
        };
        let Some(url_match) = url_pattern.captures(&value[1]) else {
            continue;
        };
        let target = url_match[1]
            .trim_matches(|character| character == '\'' || character == '"')
            .to_string();
        if target.is_empty() {
            continue;
        }
        return Some(resolve_url(base_url, &target));
    }
    None
}

/// 提取 `<title>` 文本；不存在时返回空串。
pub fn extract_title(html_text: &str) -> String {
    let pattern = title_pattern();
    match pattern.captures(html_text) {
        Some(capture) => collapse_whitespace(&strip_tags(&capture[1])),
        None => String::new(),
    }
}

/// 整条 `<meta ...>` 的属性串。
fn meta_tag_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"(?is)<meta\b([^>]*)>").expect("meta 标签正则应当合法"))
}

/// 属性串里的 `http-equiv="refresh"`（引号可省）。
fn refresh_attr_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?i)http-equiv\s*=\s*["']?([a-z0-9_-]+)"#).expect("http-equiv 正则应当合法")
    })
}

/// 属性串里的 `content="..."`。
fn meta_content_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?i)content\s*=\s*["']([^"']*)["']"#).expect("content 正则应当合法")
    })
}

fn meta_url_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"(?i)url\s*=\s*([^\s;]+)").expect("meta url 正则应当合法"))
}

fn title_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("title 正则应当合法"))
}

fn whitespace_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"\s+").expect("空白正则应当合法"))
}

/// 提取正文文本：优先 `main` → `article` → `body`，剔除脚本与样式后压缩空白。
pub fn extract_main_text(html_text: &str, max_chars: usize) -> String {
    let document = Html::parse_document(html_text);
    let container = container_selectors()
        .iter()
        .find_map(|selector| document.select(selector).next());
    let mut text = String::new();
    match container {
        Some(element) => append_text(element, &mut text),
        None => append_text(document.root_element(), &mut text),
    }
    truncate(&collapse_whitespace(&text), max_chars)
}

/// 正文提取入口：先按常规取可见正文，拿不到时才用 `<noscript>` 里的降级文本兜底。
pub fn extract_page_text(html_text: &str, max_chars: usize) -> String {
    let primary = extract_main_text(html_text, max_chars);
    if !primary.trim().is_empty() {
        return primary;
    }
    let fallback = extract_noscript_text(html_text, max_chars);
    if fallback.trim().is_empty() {
        primary
    } else {
        fallback
    }
}

/// 正文为空时的兜底：`<noscript>` 里的降级文本。
///
/// 有的站点把完整正文只放在 `<noscript>` 里给搜索引擎与无脚本读者（如 AI Studio 的文档页），
/// 服务器不下发可见的 SSR 正文，沙箱也渲染不出外部 bundle。`extract_main_text` 按常规
/// 跳过 `<noscript>`，这时若确实什么也没拿到，再从 `<noscript>` 里取。
pub fn extract_noscript_text(html_text: &str, max_chars: usize) -> String {
    let document = Html::parse_document(html_text);
    // html5ever 在 scripting 开启时把 `<noscript>` 的内容当原始文本（不解析标签、不解实体），
    // 因此取到的是一段含 `<pre>` 与 `&gt;` 的字符串，再按片段解析一次才拿到真正的正文。
    let mut raw = String::new();
    for element in document.select(noscript_selector()) {
        raw.push_str(&element.text().collect::<String>());
    }
    if raw.trim().is_empty() {
        return String::new();
    }
    let fragment = Html::parse_fragment(&raw);
    let mut text = String::new();
    append_text(fragment.root_element(), &mut text);
    truncate(&collapse_whitespace(&text), max_chars)
}

fn noscript_selector() -> &'static Selector {
    static SELECTOR: OnceLock<Selector> = OnceLock::new();
    SELECTOR.get_or_init(|| Selector::parse("noscript").expect("noscript 选择器应当合法"))
}

/// 正文容器的候选选择器：按优先级只解析一次。
fn container_selectors() -> &'static [Selector] {
    static SELECTORS: OnceLock<Vec<Selector>> = OnceLock::new();
    SELECTORS.get_or_init(|| {
        ["main", "article", "body"]
            .iter()
            .filter_map(|name| Selector::parse(name).ok())
            .collect()
    })
}

fn append_text(element: ElementRef<'_>, out: &mut String) {
    for child in element.children() {
        match child.value() {
            Node::Text(text) => out.push_str(&text.text),
            Node::Element(_) => {
                let Some(child_element) = ElementRef::wrap(child) else {
                    continue;
                };
                if NON_CONTENT_TAGS.contains(&child_element.value().name()) {
                    continue;
                }
                append_text(child_element, out);
            }
            _ => {}
        }
    }
}

fn collapse_whitespace(text: &str) -> String {
    whitespace_pattern()
        .replace_all(text, " ")
        .trim()
        .to_string()
}

pub fn format_results(urls: &[String], entries: &[FetchEntry], elapsed: f64) -> String {
    let mut lines = vec![format!(
        "网页抓取完成（{} 个 URL，用时 {elapsed:.2}s）",
        urls.len()
    )];
    for (index, entry) in entries.iter().enumerate() {
        lines.push(format!("{}. {}", index + 1, entry.url));
        if let Some(error) = &entry.error {
            lines.push(format!("   失败: {error}"));
            continue;
        }
        lines.push(format!(
            "   状态: {}｜最终地址: {}",
            entry.status, entry.final_url
        ));
        if !entry.title.is_empty() {
            lines.push(format!("   标题: {}", truncate(&entry.title, 200)));
        }
        lines.push(format!("   内容: {}", entry.content));
    }
    lines.join("\n")
}
