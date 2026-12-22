//! 群聊文字消息的静默记录与「可参考的记录文件」提示。
//!
//! 群开启「接收所有消息」后，每条群文字消息都会静默追加进单个 Markdown 记录文件；
//! 机器人被 @ 时只在任务文本里给出该文件的路径，模型需要时自行读取（按群 openid 筛选），
//! 不再把群消息内容直接拼进提示，也不做任何定时总结/记忆提取。

use std::path::PathBuf;

use serde_json::Value;

use crate::agent::AgentDriver;

use crate::qqbot::dispatch::Inbound;
use super::QqBot;
use crate::qqbot::api::Target;
use super::query::task_text_with_context;

impl<D: AgentDriver> QqBot<D> {
    pub(super) fn record_group_message(&self, data: &Value) {
        let bot_openid = self
            .bot_openid
            .lock()
            .map(|id| id.clone())
            .unwrap_or_default();
        let bot_name = self
            .bot_name
            .lock()
            .map(|name| name.clone())
            .unwrap_or_default();
        let Some(inbound) = crate::qqbot::dispatch::parse_message_with_bot(
            crate::qqbot::dispatch::EVENT_GROUP_MESSAGE,
            data,
            crate::qqbot::dispatch::BotIdentity {
                openid: &bot_openid,
                name: &bot_name,
            },
        ) else {
            return;
        };
        self.store_group_record(&inbound);
    }

    /// @ 机器人的群消息：同样静默入记录（此时正文已剥掉提及）。
    pub(super) fn record_inbound(&self, inbound: &Inbound) {
        if matches!(inbound.target, Target::Group(_)) {
            self.store_group_record(inbound);
        }
    }

    /// 静默落一条群文字消息：只存正文，多媒体不记；落盘失败只记日志。
    pub(super) fn store_group_record(&self, inbound: &Inbound) {
        let Target::Group(group) = &inbound.target else {
            return;
        };
        if inbound.content.trim().is_empty() {
            return;
        }
        if let Err(error) = self.history.append(
            group,
            &inbound.sender,
            &inbound.sender_name,
            &inbound.content,
            crate::qqbot::files::unix_seconds(),
        ) {
            eprintln!("[qqbot] 群消息记录落盘失败（{group}）：{error}");
        }
    }

    /// 该群是否已有可参考的文字记录（纯 @ 没有正文时用来判断是否值得触发回合）。
    pub(super) fn has_group_context(&self, inbound: &Inbound) -> bool {
        let Target::Group(group) = &inbound.target else {
            return false;
        };
        self.history.has_group(group)
    }

    /// 任务文本：群聊附上记录文件路径供模型参考，其余场景与原来一致。
    pub(super) fn task_text_for(&self, inbound: &Inbound) -> String {
        let reference = match &inbound.target {
            Target::Group(group) => {
                let workspace = PathBuf::from(self.driver.status().workspace_root);
                let path = self.history.display_path(&workspace);
                Some(format!(
                    "群聊文字消息记录文件（回复时可读取参考）：{path}\n其中每条带 [群 openid] 标记，只看本群 [群 {group}] 的行。"
                ))
            }
            Target::User(_) | Target::Channel(_) => None,
        };
        task_text_with_context(inbound, reference)
    }
}