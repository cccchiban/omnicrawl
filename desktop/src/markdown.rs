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
    /// 缩进层数、任务框（`Some(是否勾上)`，普通要点是 `None`）、正文。
    Bullets(Vec<(usize, Option<bool>, String)>),
    /// 缩进层数、序号、正文——缩进要留着，子项才不会跟父项并成一列。
    Ordered(Vec<(usize, usize, String)>),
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
                // 按原始行判读：缩进是层数，`trim()` 会把它抹掉，子项就跟父项平起平坐了。
                match bullet(lines[i]) {
                    Some((level, text)) => {
                        // `- [x] 做完了`：方框当勾选记号画，不再把 `[x]` 留在正文里。
                        let (task, body) = match task_mark(text) {
                            Some((done, rest)) => (Some(done), rest),
                            None => (None, text),
                        };
                        items.push((level, task, strip_inline(body)));
                        i += 1;
                    }
                    None if !cur.is_empty() && !heading(cur).is_some() => {
                        // 续行并到上一条
                        if let Some(last) = items.last_mut() {
                            let text: &mut String = &mut last.2;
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
                match ordered(lines[i]) {
                    Some((level, number, text)) => {
                        items.push((level, number, strip_inline(text)));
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

/// 去掉行内标记：`**粗**`、`*斜*`、`~~删~~`、`` `码` ``、`[文字](链接)`、`![图](地址)`。
///
/// 强调符只在**成对**时去掉：`2 * 3` 里的单星号、`a_b` 里的下划线都留着，
/// 否则普通算式会被吃掉。图片只留替代文字（cpui 这层不下载网络图）。
pub fn strip_inline(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let pairs = emphasis_pairs(&chars);
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // 行内代码：整段照抄，里面的标记不再解释。
        if c == '`' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != '`' {
                j += 1;
            }
            for ch in &chars[i + 1..j] {
                out.push(*ch);
            }
            i = j + 1;
            continue;
        }
        // 链接与图片：只留可读的那部分。
        let image = c == '!' && i + 1 < chars.len() && chars[i + 1] == '[';
        if image || c == '[' {
            let start = if image { i + 1 } else { i };
            if let Some((text, end)) = link_at(&chars, start) {
                out.push_str(&text);
                i = end;
                continue;
            }
        }
        if let Some(&(_, width, _)) = pairs.iter().find(|(start, _, _)| *start == i) {
            i += width;
            continue;
        }
        if pairs.iter().any(|(_, _, end)| *end == i) {
            // 配对的后半截：连同标记一起跳过。
            i += chars[i..].iter().take_while(|ch| **ch == c).count().min(2);
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// 成对的强调符：返回 `(开头位置, 标记宽度, 结尾位置)`，位置都是字符下标。
fn emphasis_pairs(chars: &[char]) -> Vec<(usize, usize, usize)> {
    let mut pairs = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let marker = chars[i];
        if !matches!(marker, '*' | '_' | '~') {
            i += 1;
            continue;
        }
        let run = chars[i..].iter().take_while(|ch| **ch == marker).count();
        // `~` 只有成双才是删除线；`***` 之类按最长两格算。
        let width = if marker == '~' {
            if run < 2 {
                i += 1;
                continue;
            }
            2
        } else {
            run.min(2)
        };
        let mut j = i + width;
        let mut found = None;
        // 开标记紧贴文字（`*斜*`），不能是 `2 * 3` 这种被空格夹住的乘号。
        if chars.get(i + width).is_some_and(|ch| !ch.is_whitespace()) {
            while j + width <= chars.len() {
                let closes = chars[j..j + width].iter().all(|ch| *ch == marker)
                    && !chars[j - 1].is_whitespace();
                if closes {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
        }
        match found {
            Some(end) => {
                pairs.push((i, width, end));
                i = end + width;
            }
            None => i += width,
        }
    }
    pairs
}

/// `[文字](地址)`：返回文字与结束位置（`)` 之后）。
fn link_at(chars: &[char], start: usize) -> Option<(String, usize)> {
    let close = chars[start..].iter().position(|&ch| ch == ']')? + start;
    if close + 1 >= chars.len() || chars[close + 1] != '(' {
        return None;
    }
    let end = chars[close..].iter().position(|&ch| ch == ')')? + close;
    let text: String = chars[start + 1..close].iter().collect();
    Some((strip_inline(&text), end + 1))
}

/// `[x]` / `[ ]` / `[X]` 开头的任务项。
fn task_mark(text: &str) -> Option<(bool, &str)> {
    let rest = text.trim_start().strip_prefix('[')?;
    let mut chars = rest.chars();
    let mark = chars.next()?;
    if !matches!(mark, ' ' | 'x' | 'X') {
        return None;
    }
    let after = chars.as_str().strip_prefix(']')?;
    Some((mark != ' ', after.trim_start()))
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

/// `1. 文本`：给出缩进层数、序号与正文。
fn ordered(line: &str) -> Option<(usize, usize, &str)> {
    let indent = line.chars().take_while(|c| *c == ' ').count();
    let rest = &line[indent..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    // 先点是，再是空格：原来先 strip 空格，导致 `1. 文本` 永远匹配不上，
    // 整段有序列表被当成一个段落，序号和正文挤成一行。
    let after = rest[digits.len()..].strip_prefix('.')?;
    let after = after
        .strip_prefix(' ')
        .or_else(|| after.strip_prefix('\t'))?;
    Some((indent / 2, digits.parse().unwrap_or(1), after.trim()))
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

/// 段落续行拼接：中文之间不加空格，中英文之间补一个空格。
///
/// 原来是「两边都不是中文才补空格」，于是 `环境` 和 `2.` 会粘成 `环境2.`——
/// 有序列表一旦漏判成段落，序号就直接糊在上一句末尾。
fn join_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            let prev = out.chars().last().unwrap_or(' ');
            let next = line.chars().next().unwrap_or(' ');
            let boundary = (is_cjk(prev) && next.is_ascii_alphanumeric())
                || (prev.is_ascii_alphanumeric() && is_cjk(next));
            if boundary || (!is_cjk(prev) && !is_cjk(next)) {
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
    fn ordered_lists_parse() {
        // 曾经因为「先剥空格再剥点」永远匹配不上，整段被并成一句话。
        let blocks = parse("1. 准备环境\n2. 跑测试\n  1. 先跑子集\n3. 收尾");
        match &blocks[0] {
            Md::Ordered(items) => {
                // 缩进的子项单独一条，但层数要留着（渲染时才排得进父项下面）。
                assert_eq!(items.len(), 4, "四条：{items:?}");
                assert_eq!(items[0], (0, 1, "准备环境".to_string()));
                assert_eq!(items[2], (1, 1, "先跑子集".to_string()));
                assert_eq!(items[3], (0, 3, "收尾".to_string()));
            }
            other => panic!("应解析成有序列表，实际 {other:?}"),
        }
    }

    #[test]
    fn task_items_keep_their_state() {
        let blocks = parse("- [x] 做完了\n- [ ] 还没\n- 普通项");
        match &blocks[0] {
            Md::Bullets(items) => {
                assert_eq!(items[0].1, Some(true));
                assert_eq!(items[0].2, "做完了");
                assert_eq!(items[1].1, Some(false));
                assert_eq!(items[2].1, None);
            }
            other => panic!("应解析成要点，实际 {other:?}"),
        }
    }

    #[test]
    fn single_markers_are_stripped_only_when_paired() {
        assert_eq!(strip_inline("*斜体* 与 ~~划掉~~"), "斜体 与 划掉");
        assert_eq!(strip_inline("![图注](a.png) 和 [链接](b)"), "图注 和 链接");
        // 不成对的星号是算式，不能被吃掉。
        assert_eq!(strip_inline("2 * 3 * 4"), "2 * 3 * 4");
    }

    #[test]
    fn cjk_and_ascii_lines_get_a_space() {
        // 续行拼段落时，`环境` 与 `2.` 之间要空格，否则读成 `环境2.`。
        let blocks = parse("写到环境\n2 个文件");
        match &blocks[0] {
            Md::Para(text) => assert_eq!(text, "写到环境 2 个文件"),
            other => panic!("应是段落，实际 {other:?}"),
        }
    }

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
