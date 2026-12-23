use std::path::{Component, Path, PathBuf};

use super::glob;

pub(super) fn path_text(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

/// 折掉 `.` 与 `..`（不访问文件系统，纯词法）。
///
/// 前缀比较必须在词法归一之后做，否则 `工作区\..\Windows` 会被误判为"在工作区内"。
pub(super) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // 根之后无处可退时保留，交给后续比较去判断（不会变成"在内部"）。
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` 是否等于 `base` 或在其之下（大小写不敏感，Windows 语义）。
pub(super) fn is_within(path: &Path, base: &Path) -> bool {
    let path = normalize(path);
    let base = normalize(base);
    let mut path_components = path.components();
    let mut base_components = base.components();
    loop {
        match (base_components.next(), path_components.next()) {
            (None, _) => return true,
            (Some(expected), Some(actual)) => {
                let expected = expected.as_os_str().to_string_lossy().to_lowercase();
                let actual = actual.as_os_str().to_string_lossy().to_lowercase();
                if expected != actual {
                    return false;
                }
            }
            (Some(_), None) => return false,
        }
    }
}

/// 拆 `host:port`；IPv6 字面量按 `[::1]:8080` 处理。
pub(super) fn split_target(target: &str) -> (&str, Option<&str>) {
    if let Some(rest) = target.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = &rest[..end];
            let port = rest[end + 1..].strip_prefix(':');
            return (host, port);
        }
    }
    match target.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|value| value.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (target, None),
    }
}

pub(super) fn is_loopback(host: &str) -> bool {
    let host = host.trim().to_lowercase();
    host == "localhost" || host == "::1" || host == "0.0.0.0" || host.starts_with("127.")
}

/// `[sandbox.fs]` 里的一条路径规则（`writable` / `readable` / `deny` 共用）。
///
/// 不含通配符的条目仍按既有的前缀语义（[`is_within`]）；含 `*` / `**` / `?` 的条目
/// 走 [`glob`] 的段匹配，并且「模式匹配到目录前缀」时后代自动算命中。
#[derive(Debug, Clone)]
pub(super) struct PathRule {
    /// 归一化后的模式串（绝对、`/` 分隔）。
    pattern: String,
    wildcard: bool,
}

impl PathRule {
    pub(super) fn new(entry: &str, root: &Path, home: Option<&Path>) -> Self {
        let wildcard = glob::has_wildcard(entry);
        Self {
            pattern: glob::resolve_pattern(entry, root, home),
            wildcard,
        }
    }

    /// `resolved` 必须是已按工作区根展开、词法归一过的绝对路径。
    pub(super) fn matches(&self, resolved: &Path) -> bool {
        if self.wildcard {
            let text = glob::path_string(&normalize(resolved));
            glob::matches(&self.pattern, &text)
        } else {
            is_within(resolved, Path::new(&self.pattern))
        }
    }
}

/// 一组路径规则里是否有任意一条命中。
pub(super) fn any_rule_matches(entries: &[String], resolved: &Path, root: &Path) -> bool {
    let home = glob::home_dir();
    entries
        .iter()
        .any(|entry| PathRule::new(entry, root, home.as_deref()).matches(resolved))
}

/// 地址是否属于「非公网」：私网、回环、链路本地、CGNAT、未指定、组播、文档/基准段等。
///
/// `[sandbox.net] allow_private` 关着时，非回环目标一旦解析到这类地址就默认拒绝——
/// 这既是防内网探测，也是 DNS rebinding 的兜底（公网域名指回 127.0.0.1 / 10.x）。
pub(super) fn is_non_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || octets[0] == 0 // 0.0.0.0/8
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0) // 192.0.0.0/24 IETF
                || (octets[0] == 198 && (octets[1] & 0xfe) == 18) // 198.18.0.0/15 基准测试
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_non_public_ip(std::net::IpAddr::V4(mapped));
            }
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00 // fc00::/7 唯一本地
                || (segments[0] & 0xffc0) == 0xfe80 // fe80::/10 链路本地
                || (segments[0] & 0xffc0) == 0xfec0 // fec0::/10 站点本地（已废弃）
        }
    }
}

/// 域名匹配：精确相等，或 `*.suffix` 的后缀匹配。
///
/// `*.example.com` **不**匹配裸 `example.com`，避免 `evil-example.com` 这类混淆
/// （它与 `example.com` 只差一个连字符，后缀匹配会误放行）。
pub(super) fn matches_any(host: &str, patterns: &[String]) -> bool {
    let host = host.trim().to_lowercase();
    patterns.iter().any(|pattern| {
        let pattern = pattern.trim().to_lowercase();
        if let Some(suffix) = pattern.strip_prefix("*.") {
            host.ends_with(&format!(".{suffix}")) && host.len() > suffix.len() + 1
        } else {
            host == pattern
        }
    })
}
