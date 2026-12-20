use std::path::{Component, Path, PathBuf};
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
