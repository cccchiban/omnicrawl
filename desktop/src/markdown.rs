//! Markdown 子集：把模型回复拆成能直接拿 cpui 组件画的块。
//!
//! cpui 的文本只有一种样式（没有富文本 span），所以这里只做**块级**解析：
//! 标题、段落、列表、引用、代码块、表格、分隔线。行内的 `**粗体**`、`` `代码` ``、
//! `[文字](链接)` 统一降级成纯文字——终端版 TUI 会逐 token 上色，GUI 这边换成
//! 代码块底色 + 等宽字体，可读性靠排版而不是靠色号。

/// 解析后的块。
#[derive(Debug)]
pub enum Md {
    Heading(u8, String),
    Para(String),
    Bullets(Vec<(usize, String)>),
    Ordered(Vec<(usize, String)>),
    Quote(String),
    Code {
        lang: String,
        lines: Vec<String>,
    },
    Table {
        head: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    /// 块级公式（`$$ ... $$`，可以跨行）。
    Math(String),
    Rule,
}

/// 解析一段 Markdown。认不出来的一律当段落，保证「再奇怪的回复也画得出来」。
pub fn parse(text: &str) -> Vec<Md> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // 围栏代码块
        if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest.trim().to_string();
            let mut code = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                code.push(lines[i].to_string());
                i += 1;
            }
            i += 1;
            out.push(Md::Code { lang, lines: code });
            continue;
        }

        if let Some((level, rest)) = heading(trimmed) {
            out.push(Md::Heading(level, strip_inline(rest)));
            i += 1;
            continue;
        }

        // 块级公式：`$$` 独占的块。没配对的 `$$` 当普通段落，别把后半段整段吞掉。
        if let Some(rest) = trimmed.strip_prefix("$$") {
            let mut body = String::new();
            if let Some(tail) = rest.strip_suffix("$$") {
                out.push(Md::Math(tail.trim().to_string()));
                i += 1;
                continue;
            }
            if !rest.trim().is_empty() {
                body.push_str(rest.trim());
                body.push('\n');
            }
            let mut end = None;
            let mut cursor = i + 1;
            while cursor < lines.len() {
                let line = lines[cursor].trim();
                if let Some(tail) = line.strip_suffix("$$") {
                    if !tail.trim().is_empty() {
                        body.push_str(tail.trim());
                    }
                    end = Some(cursor);
                    break;
                }
                body.push_str(lines[cursor]);
                body.push('\n');
                cursor += 1;
            }
            if let Some(end) = end {
                out.push(Md::Math(body.trim_end().to_string()));
                i = end + 1;
                continue;
            }
        }

        if is_rule(trimmed) {
            out.push(Md::Rule);
            i += 1;
            continue;
        }

        if trimmed.starts_with('>') {
            let mut buf = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('>') {
                let body = lines[i].trim().trim_start_matches('>').trim();
                buf.push(strip_inline(body));
                i += 1;
            }
            out.push(Md::Quote(buf.join("\n")));
            continue;
        }

        if trimmed.contains('|') && i + 1 < lines.len() && is_table_sep(lines[i + 1]) {
            let head = split_row(trimmed);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                rows.push(split_row(lines[i].trim()));
                i += 1;
            }
            out.push(Md::Table { head, rows });
            continue;
        }

        if bullet(trimmed).is_some() {
            let mut items = Vec::new();
            while i < lines.len() {
                let cur = lines[i].trim();
                match bullet(cur) {
                    Some((level, text)) => {
                        items.push((level, strip_inline(text)));
                        i += 1;
                    }
                    None if !cur.is_empty() && !heading(cur).is_some() => {
                        // 续行并到上一条
                        if let Some(last) = items.last_mut() {
                            let text: &mut String = &mut last.1;
                            text.push(' ');
                            text.push_str(&strip_inline(cur));
                        }
                        i += 1;
                    }
                    None => break,
                }
            }
            out.push(Md::Bullets(items));
            continue;
        }

        if ordered(trimmed).is_some() {
            let mut items = Vec::new();
            while i < lines.len() {
                match ordered(lines[i].trim()) {
                    Some((number, text)) => {
                        items.push((number, strip_inline(text)));
                        i += 1;
                    }
                    None => break,
                }
            }
            out.push(Md::Ordered(items));
            continue;
        }

        // 段落：吃到空行或下一个块级标记
        let mut buf = Vec::new();
        while i < lines.len() {
            let cur = lines[i].trim();
            if cur.is_empty() || cur.starts_with("```") || is_rule(cur) || heading(cur).is_some() {
                break;
            }
            if bullet(cur).is_some() || ordered(cur).is_some() || cur.starts_with('>') {
                break;
            }
            buf.push(strip_inline(cur));
            i += 1;
        }
        if !buf.is_empty() {
            out.push(Md::Para(join_lines(&buf)));
        }
    }
    out
}

/// 去掉行内标记：`**粗**`、`` `码` ``、`[文字](链接)`、成对的 `_`。
pub fn strip_inline(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            i += 1;
            while i < chars.len() && chars[i] != '`' {
                out.push(chars[i]);
                i += 1;
            }
            i += 1;
            continue;
        }
        if (c == '*' || c == '_') && i + 1 < chars.len() && chars[i + 1] == c {
            i += 2;
            continue;
        }
        if c == '[' {
            if let Some(close) = chars[i..].iter().position(|&ch| ch == ']') {
                let close = i + close;
                if close + 1 < chars.len() && chars[close + 1] == '(' {
                    if let Some(end) = chars[close..].iter().position(|&ch| ch == ')') {
                        for ch in &chars[i + 1..close] {
                            out.push(*ch);
                        }
                        i = close + end + 1;
                        continue;
                    }
                }
            }
        }
        if c == '*' || c == '_' {
            // 单个 * / _ 当普通字符，但句首列表符号已经在上层处理掉了
            out.push(c);
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &line[hashes..];
    if !rest.starts_with(' ') {
        return None;
    }
    Some((hashes as u8, rest.trim()))
}

fn is_rule(line: &str) -> bool {
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    (compact.len() >= 3)
        && (compact.chars().all(|c| c == '-')
            || compact.chars().all(|c| c == '*')
            || compact.chars().all(|c| c == '_'))
}

fn bullet(line: &str) -> Option<(usize, &str)> {
    let indent = line.chars().take_while(|c| *c == ' ').count();
    let rest = &line[indent..];
    let mut chars = rest.chars();
    let mark = chars.next()?;
    if !matches!(mark, '-' | '*' | '+') {
        return None;
    }
    let after = chars.as_str();
    if !after.starts_with(' ') {
        return None;
    }
    Some((indent / 2, after.trim()))
}

fn ordered(line: &str) -> Option<(usize, &str)> {
    let indent = line.chars().take_while(|c| *c == ' ').count();
    let rest = &line[indent..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = rest[digits.len()..].strip_prefix(' ')?;
    let after = after.strip_prefix('.')?;
    let body = after.strip_prefix(' ')?;
    Some((digits.parse().unwrap_or(1), body.trim()))
}

fn is_table_sep(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty()
        && line.contains('|')
        && line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn split_row(line: &str) -> Vec<String> {
    let line = line.trim().trim_start_matches('|').trim_end_matches('|');
    line.split('|')
        .map(|cell| strip_inline(cell.trim()))
        .collect()
}

/// 段落续行拼接：中文之间不加空格，中英文之间加一个空格。
fn join_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            let prev_cjk = out.chars().last().map(is_cjk).unwrap_or(false);
            let next_cjk = line.chars().next().map(is_cjk).unwrap_or(false);
            if !prev_cjk && !next_cjk {
                out.push(' ');
            }
        }
        out.push_str(line);
    }
    out
}

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_paragraphs_and_inline_marks() {
        let blocks = parse("# 标题\n\n这是 **加粗** 和 `代码`。\n第二行");
        assert!(matches!(&blocks[0], Md::Heading(1, title) if title == "标题"));
        match &blocks[1] {
            Md::Para(text) => {
                assert!(text.contains("加粗") && text.contains("代码"));
                assert!(!text.contains('*') && !text.contains('`'));
                assert!(text.contains("。第二行"), "中文续行不该插空格：{text}");
            }
            _ => panic!("第二块应是段落"),
        }
    }

    #[test]
    fn fenced_code_keeps_lines() {
        let blocks = parse("说明\n\n```rust\nfn main() {}\n```\n");
        match &blocks[1] {
            Md::Code { lang, lines } => {
                assert_eq!(lang, "rust");
                assert_eq!(lines, &vec!["fn main() {}".to_string()]);
            }
            _ => panic!("应解析出代码块"),
        }
    }

    #[test]
    fn bullets_quotes_tables() {
        let blocks = parse("- 一\n- 二\n\n> 引用\n\n| a | b |\n| --- | --- |\n| 1 | 2 |");
        assert!(matches!(&blocks[0], Md::Bullets(items) if items.len() == 2));
        assert!(matches!(&blocks[1], Md::Quote(text) if text == "引用"));
        match &blocks[2] {
            Md::Table { head, rows } => {
                assert_eq!(head.len(), 2);
                assert_eq!(rows[0], vec!["1".to_string(), "2".to_string()]);
            }
            _ => panic!("应解析出表格"),
        }
    }

    #[test]
    fn display_math_becomes_its_own_block() {
        let blocks = parse("前文\n\n$$\n\\frac{a}{b} = c\n$$\n\n后文");
        assert!(matches!(&blocks[1], Md::Math(body) if body.contains("frac")));
        // 单行写法也认。
        let inline = parse("$$ E = mc^2 $$");
        assert!(matches!(&inline[0], Md::Math(body) if body == "E = mc^2"));
        // 没配对时回落成段落，不能把后面的内容一起吞掉。
        let broken = parse("$$\n只有开头\n\n后面照旧");
        assert!(matches!(&broken[0], Md::Para(_)));
    }
}
