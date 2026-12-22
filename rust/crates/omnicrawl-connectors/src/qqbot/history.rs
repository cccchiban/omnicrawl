//! 群聊文字消息记录：静默落盘到单个 Markdown 文件，供模型回复时参考。
//!
//! 平台不为群聊提供任何历史消息接口，因此记录只能由连接器自己攒：群开启「接收所有消息」
//! 后每条群消息都会推过来（[`super::dispatch::EVENT_GROUP_MESSAGE`]），这里只把**文字内容**
//! 追加进 `.agent_tmp/qqbot_history/group_messages.md`。
//!
//! 约定：
//!
//! - **单个文件**：所有群的文字消息都写进同一个 Markdown 文件，每行带群 openid 标记
//!   （`[群 <openid>]`），模型需要时读取文件、按标记筛出当前群即可。
//! - **只存文字**：图片、视频、文件、语音等多媒体一律不记（不下载、不存 URL、也不留标记）。
//! - **静默写入**：落盘失败只记日志，不向群里发任何提示。
//! - **滚动上限**：最多保留最近 [`MAX_LOG_MESSAGES`] 条，超出时丢弃最旧的行。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::telegram::files::relative_display_path;

/// 记录目录名（相对 `.agent_tmp`）：与附件分类目录同级但独立。
pub const LOG_DIRNAME: &str = "qqbot_history";

/// 单个记录文件名：所有群共用这一份 Markdown。
pub const LOG_FILENAME: &str = "group_messages.md";

/// 文件里最多保留的消息条数（超出丢最旧的）。
pub const MAX_LOG_MESSAGES: usize = 2000;

/// 单条文字内容的最大字符数：超长只留开头，避免一条长文占满整份记录。
pub const MAX_RECORD_CHARS: usize = 2000;

const HEADER: &str = "# QQ 群文字消息记录\n\n每条格式：[时间] [群 openid] 昵称（openid）：内容\n\n";

/// 群聊文字消息记录：内存里只保留一把写锁，内容直接读写同一个 Markdown 文件。
pub struct GroupChatLog {
    file: PathBuf,
    limit: usize,
    lock: Mutex<()>,
}

impl GroupChatLog {
    /// 按 `.agent_tmp/qqbot_history/group_messages.md` 打开（目录不存在时第一次写入再建）。
    pub fn open(temp_root: impl AsRef<Path>) -> GroupChatLog {
        GroupChatLog::with_limit(temp_root, MAX_LOG_MESSAGES)
    }

    /// 自定义滚动条数上限（测试用）。
    pub fn with_limit(temp_root: impl AsRef<Path>, limit: usize) -> GroupChatLog {
        GroupChatLog {
            file: temp_root.as_ref().join(LOG_DIRNAME).join(LOG_FILENAME),
            limit: limit.max(1),
            lock: Mutex::new(()),
        }
    }

    /// 记录文件的绝对路径。
    pub fn path(&self) -> &Path {
        &self.file
    }

    /// 给模型看的路径：在工作区内时写相对路径，否则写绝对路径。
    pub fn display_path(&self, workspace_root: &Path) -> String {
        relative_display_path(&self.file, workspace_root)
    }

    /// 追加一条群文字消息；正文为空（纯多媒体或空白）时直接忽略。
    pub fn append(
        &self,
        group: &str,
        sender: &str,
        sender_name: &str,
        content: &str,
        at: i64,
    ) -> Result<(), String> {
        if group.trim().is_empty() {
            return Ok(());
        }
        let body = clamp_content(content);
        if body.is_empty() {
            return Ok(());
        }
        let line = format_line(at, group, sender, sender_name, &body);
        let _guard = self.lock.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(parent) = self.file.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("创建记录目录失败：{error}"))?;
        }
        let existing = self.read_all();
        let mut messages: Vec<String> = existing
            .lines()
            .filter(|line| line.starts_with("- "))
            .map(|line| line.to_string())
            .collect();
        messages.push(line);
        if messages.len() > self.limit {
            let drop_count = messages.len() - self.limit;
            messages.drain(0..drop_count);
        }
        let mut text = String::from(HEADER);
        text.push_str(&messages.join("\n"));
        text.push('\n');
        let temp = self.file.with_extension("md.tmp");
        let mut file = fs::File::create(&temp).map_err(|error| format!("写入记录失败：{error}"))?;
        file.write_all(text.as_bytes())
            .map_err(|error| format!("写入记录失败：{error}"))?;
        drop(file);
        fs::rename(&temp, &self.file).map_err(|error| format!("替换记录失败：{error}"))
    }

    /// 记录文件是否已有该群的文字消息（用于判断纯 @ 时有没有可参考的上下文）。
    pub fn has_group(&self, group: &str) -> bool {
        let marker = format!("[群 {group}]");
        self.read_all().lines().any(|line| line.starts_with("- ") && line.contains(&marker))
    }

    /// 读取整份记录（文件不存在时返回空串）。
    pub fn read_all(&self) -> String {
        fs::read_to_string(&self.file).unwrap_or_default()
    }
}

/// 展示成一行：`- [2026-12-21 12:34:56] [群 A1B2] 昵称（openid）：正文`。
fn format_line(at: i64, group: &str, sender: &str, sender_name: &str, body: &str) -> String {
    use chrono::{Local, TimeZone};
    let stamp = match Local.timestamp_opt(at, 0) {
        chrono::LocalResult::Single(time) => time.format("%Y-%m-%d %H:%M:%S").to_string(),
        _ => "----/--/-- --:--:--".to_string(),
    };
    let who = if sender_name.trim().is_empty() {
        sender.to_string()
    } else {
        format!("{}（{}）", sender_name.trim(), sender)
    };
    format!("- [{stamp}] [群 {group}] {who}：{body}")
}

/// 正文清洗：多行压成一行，超长只留开头。
fn clamp_content(text: &str) -> String {
    let squeezed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if squeezed.chars().count() <= MAX_RECORD_CHARS {
        return squeezed;
    }
    let head: String = squeezed.chars().take(MAX_RECORD_CHARS).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omnicrawl-qqbot-log-{tag}-{}-{}",
            std::process::id(),
            crate::qqbot::files::unix_seconds()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn writes_single_markdown_file_with_group_markers() {
        let dir = temp_dir("single");
        let log = GroupChatLog::open(&dir);
        log.append("G-1", "A", "小明", "群一的话", 1_700_000_000).unwrap();
        log.append("G-2", "B", "小红", "群二的话", 1_700_000_001).unwrap();
        let text = fs::read_to_string(log.path()).expect("记录文件应存在");
        assert!(text.starts_with("# QQ 群文字消息记录"));
        assert!(text.contains("[群 G-1] 小明（A）：群一的话"), "{text}");
        assert!(text.contains("[群 G-2] 小红（B）：群二的话"), "{text}");
        assert!(log.has_group("G-1"));
        assert!(!log.has_group("G-9"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_text_messages_are_recorded() {
        let dir = temp_dir("text-only");
        let log = GroupChatLog::open(&dir);
        log.append("G-1", "A", "小明", "   \n  ", 1000).unwrap();
        log.append("G-1", "A", "小明", "有字", 1000).unwrap();
        let text = fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = text.lines().filter(|line| line.starts_with("- ")).collect();
        assert_eq!(lines.len(), 1, "{text}");
        assert!(lines[0].ends_with("：有字"), "{text}");
        assert!(!text.contains("[图片]"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_rolling_limit_drops_the_oldest_lines() {
        let dir = temp_dir("limit");
        let log = GroupChatLog::with_limit(&dir, 3);
        for index in 0..6 {
            log.append("G-1", "A", "", &format!("第{index}条"), 1000 + index).unwrap();
        }
        let text = fs::read_to_string(log.path()).unwrap();
        assert!(!text.contains("第0条"), "{text}");
        assert!(text.contains("第3条"), "{text}");
        assert!(text.contains("第5条"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn records_survive_a_reopen() {
        let dir = temp_dir("persist");
        {
            let log = GroupChatLog::open(&dir);
            log.append("G-1", "A", "", "重启前", 1000).unwrap();
        }
        let reopened = GroupChatLog::open(&dir);
        assert!(reopened.read_all().contains("重启前"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_path_is_relative_inside_the_workspace() {
        let dir = temp_dir("display");
        let log = GroupChatLog::open(&dir);
        log.append("G-1", "A", "", "你好", 1000).unwrap();
        let path = log.display_path(&dir);
        assert!(path.ends_with("qqbot_history/group_messages.md"), "{path}");
        assert!(!path.contains('\\'), "{path}");
        let _ = fs::remove_dir_all(&dir);
    }
}