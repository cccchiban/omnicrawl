//! 路径 glob：`*` 不跨目录、`**` 跨任意层目录、`?` 单字符。
//!
//! 约定（与 `[sandbox.fs]` 的 `writable` / `readable` / `deny` 共用）：
//! - 含通配符的模式按路径段整串匹配；**模式一旦匹配完某个路径前缀，其后代也算命中**，
//!   所以 `docs/**` 与 `docs` 的覆盖范围一致；
//! - 不含通配符的条目保持原来的前缀语义（见 `path_rules::is_within`），不做通配解释；
//! - 相对模式按工作区根解析；`~` / `~/…` 按宿主 HOME 解析；
//! - Windows 下比较大小写不敏感，其它平台区分大小写。
//!
//! 这里只做纯词法匹配，不访问文件系统；需要把模式落到具体路径（给 ACL / Landlock
//! 授权用）的地方走 [`expand`]。

use std::path::{Component, Path, PathBuf};

/// 模式里是否含通配符。
pub(crate) fn has_wildcard(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

/// 宿主 HOME：Linux 读 `HOME`，Windows 优先 `USERPROFILE`。
pub(crate) fn home_dir() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["USERPROFILE", "HOME"]
    } else {
        &["HOME"]
    };
    names
        .iter()
        .find_map(|name| std::env::var_os(name).filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// 把用户写的模式折成「绝对、`/` 分隔、词法归一」的字符串。
pub(crate) fn resolve_pattern(pattern: &str, root: &Path, home: Option<&Path>) -> String {
    let trimmed = pattern.trim();
    let expanded = if trimmed == "~" {
        home.map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(trimmed))
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        home.map(|dir| dir.join(rest))
            .unwrap_or_else(|| PathBuf::from(trimmed))
    } else {
        PathBuf::from(trimmed)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    path_string(&fold_lexical(&joined))
}

/// 路径 → `/` 分隔的文本（去掉 Windows 的 `\\?\` 前缀）。
pub(crate) fn path_string(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw);
    raw.trim_end_matches('/').to_string()
}

/// 折叠 `.` 与 `..`（纯词法，不访问文件系统）。
fn fold_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(windows)]
fn fold_case(text: &str) -> String {
    text.to_lowercase()
}

#[cfg(not(windows))]
fn fold_case(text: &str) -> String {
    text.to_string()
}

fn segments(text: &str) -> Vec<&str> {
    text.split('/').filter(|segment| !segment.is_empty()).collect()
}

/// 模式是否命中 `text`（含「模式只匹配到某个目录前缀」的情况）。
pub(crate) fn matches(pattern: &str, text: &str) -> bool {
    if !has_wildcard(pattern) {
        return prefix_within(text, pattern);
    }
    let pattern = fold_case(pattern);
    let text = fold_case(text);
    let pattern_segments = segments(&pattern);
    let text_segments = segments(&text);
    match_segments(&pattern_segments, &text_segments)
}

/// 非通配模式的「相同或在其下」比较（大小写不敏感，与既有前缀语义一致）。
fn prefix_within(text: &str, base: &str) -> bool {
    let text = text.trim_end_matches('/').to_lowercase();
    let base = base.trim_end_matches('/').to_lowercase();
    if base.is_empty() {
        return true;
    }
    text == base
        || text
            .strip_prefix(&base)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// 模式匹配 `text` 的某个前缀即算命中：`pattern` 消费完即返回真（后代自动归入）。
fn match_segments(pattern: &[&str], text: &[&str]) -> bool {
    if pattern.is_empty() {
        return true;
    }
    if text.is_empty() {
        // 剩下的模式必须是纯 `**` 才能匹配零层目录。
        return pattern.iter().all(|segment| *segment == "**");
    }
    if pattern[0] == "**" {
        // `**` 可以吞零层（跳过它）或吞掉当前一层。
        return match_segments(&pattern[1..], text) || match_segments(pattern, &text[1..]);
    }
    if segment_matches(pattern[0], text[0]) {
        return match_segments(&pattern[1..], &text[1..]);
    }
    false
}

/// 单段匹配：`*` 任意多个字符、`?` 恰好一个字符（都不跨 `/`，因为比较单元就是段）。
fn segment_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut star_text) = (usize::MAX, 0usize);
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = pi;
            star_text = ti;
            pi += 1;
        } else if star != usize::MAX {
            // 回溯：让上一个 `*` 多吞一个字符。
            pi = star + 1;
            star_text += 1;
            ti = star_text;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

/// 把一组模式展开成工作区里实际存在的具体路径（给 ACL / Landlock 授权与 deny 用）。
///
/// - 非通配条目原样返回（不要求存在，交给调用方决定）；
/// - 通配条目从 `root` 开始做有界遍历（最多 [`EXPAND_LIMIT`] 个命中、最多下探
///   [`EXPAND_DEPTH`] 层），只返回真实存在的路径；
/// - 返回结果去重并保持顺序。
pub(crate) fn expand(patterns: &[String], root: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for pattern in patterns {
        if !has_wildcard(pattern) {
            let resolved = resolve_pattern(pattern, root, home);
            let path = PathBuf::from(&resolved);
            if !out.contains(&path) {
                out.push(path);
            }
            continue;
        }
        let resolved = resolve_pattern(pattern, root, home);
        for found in expand_one(&resolved, root) {
            if !out.contains(&found) {
                out.push(found);
            }
            if out.len() >= EXPAND_LIMIT {
                return out;
            }
        }
    }
    out
}

/// 单条通配模式的有界展开：从最具体的既有祖先目录开始遍历。
fn expand_one(pattern: &str, root: &Path) -> Vec<PathBuf> {
    let pattern_segments: Vec<&str> = segments(pattern);
    let folded_pattern: Vec<String> = pattern_segments
        .iter()
        .map(|segment| fold_case(segment))
        .collect();
    // 遍历起点：模式里第一个通配段之前的字面量目录（存在则用，否则退回工作区根）。
    let start = start_directory(&pattern_segments, root);
    let start_text = fold_case(&path_string(&fold_lexical(&start)));
    let start_segments: Vec<String> = segments(&start_text).iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    walk_collect(&start, &start_segments, &folded_pattern, &mut out, 0);
    out
}

/// 通配模式里第一个通配段之前的目录（存在则作为遍历起点，否则退回 root）。
fn start_directory(pattern_segments: &[&str], root: &Path) -> PathBuf {
    let mut literal: Vec<&str> = Vec::new();
    for segment in pattern_segments {
        if has_wildcard(segment) || *segment == "**" {
            break;
        }
        literal.push(segment);
    }
    if literal.is_empty() {
        return root.to_path_buf();
    }
    // Windows 段形如 `d:`，拼回 `d:/...`；Unix 以 `/` 开头。
    let joined = if cfg!(windows) {
        literal.join("/")
    } else {
        format!("/{}", literal.join("/"))
    };
    let candidate = PathBuf::from(joined);
    if candidate.is_dir() {
        candidate
    } else {
        root.to_path_buf()
    }
}

fn walk_collect(
    dir: &Path,
    dir_segments: &[String],
    folded_pattern: &[String],
    out: &mut Vec<PathBuf>,
    depth: usize,
) {
    if out.len() >= EXPAND_LIMIT || depth > EXPAND_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    children.sort();
    for child in children {
        if out.len() >= EXPAND_LIMIT {
            return;
        }
        let Some(name) = child.file_name() else {
            continue;
        };
        let mut full = dir_segments.to_vec();
        full.push(fold_case(&name.to_string_lossy()));
        let pattern_text = folded_pattern.join("/");
        let full_text = full.join("/");
        // 命中即覆盖整棵子树（前缀语义），不再下探；没命中的目录看模式是否还有机会匹配更深。
        if matches(&format!("/{pattern_text}"), &format!("/{full_text}")) {
            out.push(child);
            continue;
        }
        if child.is_dir() && could_match_deeper(folded_pattern, &full) {
            walk_collect(&child, &full, folded_pattern, out, depth + 1);
        }
    }
}

/// 在当前路径之后，模式是否还有能继续匹配更深层的可能。
fn could_match_deeper(pattern: &[String], path: &[String]) -> bool {
    if pattern.is_empty() {
        return false; // 模式已消费完：后代都归入当前命中，不必再下探
    }
    if pattern[0] == "**" {
        return true;
    }
    if path.is_empty() {
        return true;
    }
    let head = pattern[0].as_str();
    if segment_matches(head, &path[0]) {
        return could_match_deeper(&pattern[1..], &path[1..]);
    }
    false
}

/// 一次展开最多返回多少个命中（避免 `**` 在巨型仓库里失控）。
pub(crate) const EXPAND_LIMIT: usize = 512;
/// 展开时最多下探多少层。
pub(crate) const EXPAND_DEPTH: usize = 12;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_does_not_cross_directories_and_double_star_does() {
        assert!(matches("/work/docs/*.md", "/work/docs/a.md"));
        assert!(!matches("/work/docs/*.md", "/work/docs/sub/a.md"));
        assert!(matches("/work/docs/**/*.md", "/work/docs/sub/deep/a.md"));
        assert!(matches("/work/docs/**/*.md", "/work/docs/a.md"));
        assert!(!matches("/work/docs/**/*.md", "/work/docs/a.txt"));
    }

    #[test]
    fn matched_directory_prefix_covers_descendants() {
        assert!(matches("/work/secrets/**", "/work/secrets/a/b/c.txt"));
        assert!(matches("/work/secrets/**", "/work/secrets"));
        assert!(!matches("/work/secrets/**", "/work/secrets2/a.txt"));
        // 模式只匹配到目录前缀：`docs/*` 命中 `docs/a` 后，`docs/a/x` 也算在其下。
        assert!(matches("/work/docs/*", "/work/docs/a/x"));
    }

    #[test]
    fn question_mark_matches_exactly_one_character() {
        assert!(matches("/work/a?.txt", "/work/ab.txt"));
        assert!(!matches("/work/a?.txt", "/work/abc.txt"));
        assert!(!matches("/work/a?.txt", "/work/a/.txt"));
    }

    #[test]
    fn dotfiles_are_matched_by_star() {
        assert!(matches("/work/**/.env", "/work/.env"));
        assert!(matches("/work/**/.env", "/work/apps/x/.env"));
        assert!(matches("/work/**/*.env", "/work/.env"));
    }

    #[test]
    fn plain_patterns_keep_prefix_semantics() {
        assert!(matches("/work/out", "/work/out/a.txt"));
        assert!(matches("/work/out", "/work/out"));
        assert!(!matches("/work/out", "/work/output/a.txt"));
    }

    #[test]
    fn tilde_and_relative_resolve_against_home_and_root() {
        let home = Path::new("/home/me");
        let root = Path::new("/work/repo");
        assert_eq!(resolve_pattern("~/**/.env", root, Some(home)), "/home/me/**/.env");
        assert_eq!(resolve_pattern("**/*.pem", root, Some(home)), "/work/repo/**/*.pem");
    }

    #[test]
    fn expand_returns_concrete_existing_paths() {
        let base = std::env::temp_dir().join(format!(
            "omnicrawl-glob-expand-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("apps/api")).expect("应能建目录");
        std::fs::write(base.join("apps/api/.env"), "x").expect("应能写文件");
        std::fs::write(base.join(".env"), "x").expect("应能写文件");
        std::fs::write(base.join("readme.md"), "x").expect("应能写文件");

        let found = expand(&["**/.env".to_string()], &base, None);
        let texts: Vec<String> = found.iter().map(|path| path_string(path)).collect();
        assert!(texts.iter().any(|text| text.ends_with("/.env")), "{texts:?}");
        assert!(
            texts.iter().any(|text| text.ends_with("apps/api/.env")),
            "{texts:?}"
        );
        assert!(!texts.iter().any(|text| text.ends_with("readme.md")), "{texts:?}");

        let plain = expand(&["out".to_string()], &base, None);
        assert_eq!(plain.len(), 1);
        assert!(path_string(&plain[0]).ends_with("/out"));

        let _ = std::fs::remove_dir_all(&base);
    }
}