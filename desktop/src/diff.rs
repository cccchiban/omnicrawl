//! 行级 diff：写文件/改文件工具卡里的改动预览。
//!
//! TUI 侧是 `difflib.SequenceMatcher` + git 旁注行号；这里只做一件事——把改动按行
//! 标成「同 / 增 / 删」，再由 `toolcard` 补上旁注行号。够看清「模型到底改了哪几行」。
//!
//! 参数名按内核的真实工具走：`Edit_file` 收 `old_text` / `new_text`，`write_file` 收
//! `content`。以前只认 `old_string` / `new_string`，真机上永远取不到 diff，整张卡退化成
//! 一坨转义过的 JSON——「编辑工具不显示改动内容」就是这么来的。

use serde_json::Value;

/// 一行改动。
pub enum Op {
    Same(String),
    Add(String),
    Del(String),
}

/// 一张工具卡的 diff。
pub struct ToolDiff {
    pub path: String,
    pub ops: Vec<Op>,
    pub added: usize,
    pub removed: usize,
    /// 第一行在文件里的真实行号（`Edit_file` 从结果里的上下文块推出来；新建/覆盖写从 1 起）。
    ///
    /// 旁注行号靠它，不然「替换第 120 行」会被标成第 2 行。
    pub start_line: usize,
}

/// 参与 diff 的行数上限：超过就退化成「整段替换」，免得一屏渲染上千行。
const MAX_LINES: usize = 240;
/// LCS 表的规模上限，超过直接走退化路径。
const MAX_CELLS: usize = 400_000;

/// 对比两段文本。
pub fn ops(old: &str, new: &str) -> Vec<Op> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    if a.len() > MAX_LINES || b.len() > MAX_LINES || a.len() * b.len() > MAX_CELLS {
        let mut out: Vec<Op> = a
            .into_iter()
            .map(|line| Op::Del(line.to_string()))
            .collect();
        out.extend(b.into_iter().map(|line| Op::Add(line.to_string())));
        return out;
    }

    // 经典 LCS 长度表，再从后往前走一遍还原。
    let (n, m) = (a.len(), b.len());
    let mut table = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if a[i] == b[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }

    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push(Op::Same(a[i].to_string()));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            out.push(Op::Del(a[i].to_string()));
            i += 1;
        } else {
            out.push(Op::Add(b[j].to_string()));
            j += 1;
        }
    }
    while i < n {
        out.push(Op::Del(a[i].to_string()));
        i += 1;
    }
    while j < m {
        out.push(Op::Add(b[j].to_string()));
        j += 1;
    }
    out
}

/// 认出「写文件 / 改文件」这类工具，并取出 diff。认不出来返回 `None`，交给普通输出渲染。
///
/// `output` 只在 `Edit_file` 上用到：工具结果里带着「首个替换位置上下文」，旁注行号要从
/// 那里读。审批弹层拿不到输出，传空串就是「从第 1 行开始标」。
pub fn for_tool(tool: &str, args: &Value, output: &str) -> Option<ToolDiff> {
    let name = tool.to_ascii_lowercase();
    let op = name.rsplit('.').next().unwrap_or(name.as_str());
    let is_write = matches!(op, "write_file" | "create_file" | "new_file");
    let is_edit = matches!(
        op,
        "edit_file" | "edit" | "multi_edit" | "replace" | "str_replace" | "apply_patch" | "patch"
    );
    if !is_write && !is_edit {
        return None;
    }

    let path = text_arg(args, &["path", "file_path", "filepath", "target"])?;
    let (old, new, start_line) = if is_edit {
        let old = text_arg(
            args,
            &[
                "old_text",
                "old_string",
                "old_content",
                "original",
                "before",
            ],
        )
        .unwrap_or_default();
        // `new_text` 允许是空串（删除一段文本），所以这里不能按「非空才算有值」过滤。
        let new = text_arg(
            args,
            &[
                "new_text",
                "new_string",
                "new_content",
                "content",
                "after",
                "text",
            ],
        )?;
        let start = edit_start_line(output, &new);
        (old, new, start)
    } else {
        let content = text_arg(args, &["content", "new_content", "text"])?;
        let old = text_arg(args, &["old_content", "original", "before"]).unwrap_or_default();
        (old, content, 1)
    };

    let ops = ops(&old, &new);
    let added = ops.iter().filter(|op| matches!(op, Op::Add(_))).count();
    let removed = ops.iter().filter(|op| matches!(op, Op::Del(_))).count();
    Some(ToolDiff {
        path,
        ops,
        added,
        removed,
        start_line,
    })
}

/// 取一个字符串参数：**存在即算有值**（空串也是值——删空一段文本是合法的编辑）。
fn text_arg(args: &Value, keys: &[&str]) -> Option<String> {
    let object = args.as_object()?;
    for key in keys {
        if let Some(value) = object.get(*key).and_then(Value::as_str) {
            return Some(value.to_string());
        }
    }
    None
}

/// 从 `Edit_file` 的结果里解析「首个替换位置上下文」块，取出替换位置的真实起始行号。
///
/// 与 TUI 的 `edit_start_line` 同一套口径：先找上下文块标题（顺带读「前后各 N 行」），
/// 再把 `<行号>: <内容>` 收集起来，用 `new_text` 首行去命中；命中不了就跳过前置上下文行。
/// 不用正则：格式是内核自己写死的，按行拆就够。
pub fn edit_start_line(result: &str, new_text: &str) -> usize {
    if result.is_empty() {
        return 1;
    }
    let lines: Vec<&str> = result.lines().collect();
    let mut context_lines = 2usize;
    let mut block_start: Option<usize> = None;
    for (index, line) in lines.iter().enumerate() {
        if line.contains("首个替换位置上下文") {
            block_start = Some(index + 1);
            if let Some(count) = between(line, "前后各", "行") {
                context_lines = count;
            }
            break;
        }
    }
    let Some(block_start) = block_start else {
        return 1;
    };

    let mut numbered: Vec<(usize, String)> = Vec::new();
    for line in lines.iter().skip(block_start) {
        let trimmed = line.trim_start();
        let Some((number, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let Ok(lineno) = number.trim().parse::<usize>() else {
            continue;
        };
        numbered.push((lineno, rest.trim().to_string()));
    }
    if numbered.is_empty() {
        return 1;
    }
    let first_new = new_text.lines().next().unwrap_or("").trim();
    if !first_new.is_empty() {
        for (lineno, content) in &numbered {
            if content == first_new {
                return *lineno;
            }
        }
    }
    // 回退：跳过前置上下文行，取替换位置首行；否则取块首行。
    if numbered.len() > context_lines {
        return numbered[context_lines].0;
    }
    numbered[0].0
}

/// 取 `text` 里 `start` 与 `end` 之间那段里的那个整数（「前后各 3 行」→ 3）。
fn between(text: &str, start: &str, end: &str) -> Option<usize> {
    let after = &text[text.find(start)? + start.len()..];
    after.split(end).next()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn marks_added_and_removed_lines() {
        let ops = ops("a\nb\nc", "a\nB\nc");
        let added = ops.iter().filter(|op| matches!(op, Op::Add(_))).count();
        let removed = ops.iter().filter(|op| matches!(op, Op::Del(_))).count();
        assert_eq!((added, removed), (1, 1));
    }

    #[test]
    fn recognizes_edit_tools_with_kernel_parameter_names() {
        // 内核的 `Edit_file` 收 `old_text` / `new_text`，不是 `old_string`。
        let args = json!({"path": "a.rs", "old_text": "x", "new_text": "y"});
        let diff = for_tool("Edit_file", &args, "").expect("应认出 Edit_file");
        assert_eq!(diff.path, "a.rs");
        assert_eq!((diff.added, diff.removed), (1, 1));
        // 兼容旧参数名（历史样张 / 其他宿主）。
        let legacy = json!({"path": "a.rs", "old_string": "x", "new_string": "y"});
        assert!(for_tool("edit_file", &legacy, "").is_some());
        assert!(for_tool("read", &args, "").is_none());

        let write = json!({"path": "b.md", "content": "新内容"});
        let diff = for_tool("write_file", &write, "").expect("应认出 write_file");
        assert_eq!(diff.removed, 0);
        assert_eq!(diff.added, 1);
    }

    #[test]
    fn empty_new_text_is_a_valid_edit() {
        let args = json!({"path": "a.rs", "old_text": "旧", "new_text": ""});
        let diff = for_tool("Edit_file", &args, "").expect("删除文本也算改动");
        assert_eq!((diff.added, diff.removed), (0, 1));
    }

    #[test]
    fn start_line_comes_from_the_context_block() {
        let result = "已修改 a.rs，替换 1 处。\n\
                      首个替换位置上下文（第 120-126 行，前后各 3 行）：\n\
                      117: before\n\
                      118: before2\n\
                      119: before3\n\
                      120: 新的一行\n\
                      121: after";
        assert_eq!(edit_start_line(result, "新的一行"), 120);
        // new_text 首行不在上下文里：跳过前置上下文行（前后各 3 行 → 取第 4 行）。
        assert_eq!(edit_start_line(result, "不在上下文里"), 120);
        assert_eq!(edit_start_line("", "x"), 1);
        assert_eq!(edit_start_line("没有上下文块", "x"), 1);
    }

    #[test]
    fn between_reads_the_context_width() {
        assert_eq!(
            between("第 10-14 行，前后各 2 行）：", "前后各", "行"),
            Some(2)
        );
        assert_eq!(between("前后各 行", "前后各", "行"), None);
        assert_eq!(between("没有数字", "前后各", "行"), None);
    }
}
