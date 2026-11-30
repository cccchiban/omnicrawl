//! 行级 diff：写文件/改文件工具卡里的改动预览。
//!
//! TUI 侧是 `difflib.SequenceMatcher` + git 旁注行号；这里只做一件事——把改动按行
//! 标成「同 / 增 / 删」，用颜色和符号区分。够看清「模型到底改了哪几行」，不做行号列。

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
pub fn for_tool(tool: &str, args: &Value) -> Option<ToolDiff> {
    let name = tool.to_ascii_lowercase();
    let is_write = name.contains("write_file") || name.contains("create_file");
    let is_edit = name.contains("edit_file") || name.contains("multi_edit");
    if !is_write && !is_edit {
        return None;
    }

    let path = pick(args, &["path", "file_path", "filepath", "target"])?;
    let old = if is_write {
        pick(args, &["old_content", "original", "before"]).unwrap_or_default()
    } else {
        pick(args, &["old_string", "old_content", "original", "before"]).unwrap_or_default()
    };
    let new = pick(
        args,
        &["content", "new_content", "new_string", "after", "text"],
    )?;

    let ops = ops(&old, &new);
    let added = ops.iter().filter(|op| matches!(op, Op::Add(_))).count();
    let removed = ops.iter().filter(|op| matches!(op, Op::Del(_))).count();
    Some(ToolDiff {
        path,
        ops,
        added,
        removed,
    })
}

fn pick(args: &Value, keys: &[&str]) -> Option<String> {
    let object = args.as_object()?;
    for key in keys {
        if let Some(value) = object.get(*key).and_then(Value::as_str) {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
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
    fn recognizes_edit_tools_only() {
        let args = json!({"path": "a.rs", "old_string": "x", "new_string": "y"});
        let diff = for_tool("edit_file", &args).expect("应认出 edit_file");
        assert_eq!(diff.path, "a.rs");
        assert_eq!((diff.added, diff.removed), (1, 1));
        assert!(for_tool("read_file", &args).is_none());

        let write = json!({"path": "b.md", "content": "新内容"});
        let diff = for_tool("write_file", &write).expect("应认出 write_file");
        assert_eq!(diff.removed, 0);
        assert_eq!(diff.added, 1);
    }
}
