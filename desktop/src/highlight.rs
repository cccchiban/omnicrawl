//! 代码高亮的极简实现：把一行切成若干片段，每段一个颜色。
//!
//! cpui 没有富文本 span（一个 text 只有一种颜色），所以高亮靠「同一行拼多个短 text」。
//! 不做语法树，只认四类东西：注释、字符串、数字、关键字——覆盖日常阅读已经够了。

use cpui::{Color, Theme};

/// 片段类别，决定颜色。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Plain,
    Comment,
    Str,
    Number,
    Keyword,
}

/// 跨语言的关键字并集：宁可多认，认错也就是颜色差一点。
const KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "def",
    "defer",
    "do",
    "elif",
    "else",
    "enum",
    "except",
    "export",
    "extern",
    "false",
    "final",
    "finally",
    "fn",
    "for",
    "from",
    "func",
    "function",
    "go",
    "if",
    "impl",
    "import",
    "in",
    "interface",
    "is",
    "lambda",
    "let",
    "loop",
    "match",
    "mod",
    "move",
    "mut",
    "new",
    "None",
    "not",
    "null",
    "Ok",
    "Err",
    "or",
    "package",
    "pass",
    "pub",
    "raise",
    "ref",
    "return",
    "select",
    "self",
    "Self",
    "static",
    "struct",
    "super",
    "then",
    "trait",
    "true",
    "try",
    "type",
    "use",
    "var",
    "where",
    "while",
    "with",
    "yield",
    "and",
    "assert",
    "del",
    "global",
    "nonlocal",
    "print",
    "map",
    "filter",
    "range",
    "len",
];

/// 把一行切成 `(文本, 类别)`。相邻同类会合并，减少 widget 数量。
pub fn split(line: &str) -> Vec<(String, Kind)> {
    let chars: Vec<char> = line.chars().collect();
    let mut out: Vec<(String, Kind)> = Vec::new();
    let mut i = 0;

    let push = |text: String, kind: Kind, out: &mut Vec<(String, Kind)>| {
        if text.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut() {
            if last.1 == kind {
                last.0.push_str(&text);
                return;
            }
        }
        out.push((text, kind));
    };

    while i < chars.len() {
        let rest = &chars[i..];
        let two: String = rest.iter().take(2).collect();

        // 注释：# 开头（脚本类）、// 与 -- 之后整段
        if two == "//" || two == "--" || (chars[i] == '#' && i + 1 < chars.len()) {
            push(chars[i..].iter().collect(), Kind::Comment, &mut out);
            break;
        }

        // 字符串：三种引号，允许转义，没闭合就吃到行尾
        if chars[i] == '"' || chars[i] == '\'' || chars[i] == '`' {
            let quote = chars[i];
            let mut end = i + 1;
            while end < chars.len() {
                if chars[end] == '\\' {
                    end += 2;
                    continue;
                }
                if chars[end] == quote {
                    end += 1;
                    break;
                }
                end += 1;
            }
            let text: String = chars[i..end.min(chars.len())].iter().collect();
            push(text, Kind::Str, &mut out);
            i = end;
            continue;
        }

        // 数字：连续数字与小数点
        if chars[i].is_ascii_digit() {
            let mut end = i;
            while end < chars.len()
                && (chars[end].is_ascii_digit()
                    || chars[end] == '.'
                    || chars[end].is_ascii_alphabetic()
                    || chars[end] == '_')
            {
                end += 1;
            }
            push(chars[i..end].iter().collect(), Kind::Number, &mut out);
            i = end;
            continue;
        }

        // 标识符：可能是关键字
        if chars[i].is_alphanumeric() || chars[i] == '_' {
            let mut end = i;
            while end < chars.len() && (chars[end].is_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            let word: String = chars[i..end].iter().collect();
            let kind = if KEYWORDS.contains(&word.as_str()) {
                Kind::Keyword
            } else {
                Kind::Plain
            };
            push(word, kind, &mut out);
            i = end;
            continue;
        }

        push(chars[i].to_string(), Kind::Plain, &mut out);
        i += 1;
    }
    out
}

/// 类别 → 颜色。
///
/// 代码块画在 `theme.muted` 上，所以语义色要先过一遍 `ink`：浅色主题里原样的绿/橙
/// 放在浅灰底上只有 3 左右，缩成 12px 就发飘了。
pub fn color(kind: Kind, theme: &Theme) -> Color {
    let base = match kind {
        Kind::Plain => theme.foreground,
        Kind::Comment => theme.muted_foreground,
        Kind::Str => theme.success,
        Kind::Number => theme.warning,
        Kind::Keyword => theme.accent,
    };
    crate::ink::on(theme, theme.muted, base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_keywords_strings_comments() {
        let parts = split(r#"let path = "a//b"; // 行尾注释"#);
        let kinds: Vec<Kind> = parts.iter().map(|(_, kind)| *kind).collect();
        assert_eq!(kinds.first(), Some(&Kind::Keyword));
        // 字符串里的 // 不算注释：整行只有一个 Comment 片段，且在最后。
        assert_eq!(kinds.iter().filter(|k| **k == Kind::Comment).count(), 1);
        assert_eq!(kinds.last(), Some(&Kind::Comment));
        assert!(parts
            .iter()
            .any(|(text, kind)| *kind == Kind::Str && text == "\"a//b\""));
    }

    #[test]
    fn plain_text_stays_plain() {
        let parts = split("hello world");
        assert!(parts.iter().all(|(_, kind)| *kind == Kind::Plain));
        assert_eq!(split(""), Vec::new());
    }
}
