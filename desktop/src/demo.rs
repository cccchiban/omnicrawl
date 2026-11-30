//! 不连后端的示例界面：`--snapshot` 用它离屏出图，也方便在没有内核时先看版式。
//!
//! 数据是写死的，不产生任何副作用；渲染走的是与真实界面完全相同的那套组件。

use cpui::{App, Ui};
use serde_json::json;

use crate::app::{Meta, Usage};
use crate::chat::Chat;
use crate::chatview;
use crate::commands;
use crate::ui;
use crate::views::{self, SessionsAction, SettingsAction, TasksAction, View};

/// 演示用的整页集合。
pub struct Demo {
    pub view: View,
    /// 是否顺手把审批弹层打开（截图里用得着）。
    pub dialog: bool,
    chat: Chat,
    composer: String,
    todo: Vec<(String, bool)>,
    queue: Vec<String>,
    meta: Meta,
    usage: Usage,
    sessions: Vec<(String, String, String, u64, bool)>,
    tasks: Vec<(String, String, String, String, bool)>,
    approval: String,
    effort: String,
    snapshot: String,
    rename: String,
}

impl Demo {
    pub fn new(view: View, dialog: bool) -> Demo {
        let mut chat = Chat::new();
        chat.push_user("把 rust/crates 下的 unsafe 用法列出来，顺便看下 desktop 目录多大。");
        chat.begin_run();
        chat.append_delta(
            "## 结论：27 处 `unsafe`\n\n\
             - 内核程序的 FFI 边界（14 处）\n\
             - 连接器的 Windows 句柄封装（9 处）\n\n\
             ```rust\n\
             // 把句柄封装收进一个安全类型\n\
             pub struct Handle(*mut c_void);\n\
             ```\n\n\
             | crate | unsafe | 说明 |\n\
             | --- | --- | --- |\n\
             | omnicrawl-host | 14 | FFI 边界 |\n\
             | omnicrawl-connectors | 9 | 句柄封装 |\n",
        );
        chat.tool_started(
            "call-1",
            "worklog_search_rerank",
            json!({ "query": "unsafe 用法", "limit": 5 }),
        );
        chat.tool_finished("call-1", true, "命中 3 条工作日志。");
        chat.tool_started(
            "call-2",
            "edit_file",
            json!({
                "path": "rust/crates/omnicrawl-host/src/sandbox/windows/handle.rs",
                "old_string": "pub fn close(h: *mut c_void) {\n    unsafe { CloseHandle(h) };\n}\n",
                "new_string": "pub fn close(h: *mut c_void) {\n    // 句柄由 Handle 独占，调用点不再裸传指针\n    unsafe { CloseHandle(h) };\n}\n"
            }),
        );
        chat.tool_finished("call-2", true, "已替换 1 处。");
        chat.finish("");

        Demo {
            view,
            dialog,
            chat,
            composer: String::new(),
            todo: vec![
                ("扫描 rust/crates 的 unsafe".to_string(), true),
                ("统计 desktop 目录占用".to_string(), true),
                ("整理成 Markdown 表格".to_string(), false),
            ],
            queue: vec!["再按 crate 排个序".to_string()],
            meta: Meta {
                model: "claude-sonnet-4.5".to_string(),
                workspace: "D:\\PythonProject\\Python程序设计\\omnicrawl仓库".to_string(),
                session: "20261201-093012-7f3a".to_string(),
            },
            usage: Usage {
                input: 18240,
                output: 1362,
                rate: Some(38.0),
            },
            sessions: vec![
                (
                    "20261201-093012-7f3a".to_string(),
                    "unsafe 用法盘点".to_string(),
                    "12-01 09:30".to_string(),
                    24,
                    true,
                ),
                (
                    "20261130-221144-1c02".to_string(),
                    "G 盘编译目录迁移".to_string(),
                    "11-30 22:11".to_string(),
                    56,
                    false,
                ),
                (
                    "20261130-101501-9de4".to_string(),
                    "知识库改成工作日志".to_string(),
                    "11-30 10:15".to_string(),
                    88,
                    false,
                ),
            ],
            tasks: vec![
                (
                    "batch-7f31".to_string(),
                    "扫描 30 个 crate 的 unsafe 调用点".to_string(),
                    "运行中".to_string(),
                    "已处理 18/30 个 crate".to_string(),
                    true,
                ),
                (
                    "monitor-2c11".to_string(),
                    "cargo check 监听".to_string(),
                    "空闲".to_string(),
                    "最近一次：无告警".to_string(),
                    false,
                ),
            ],
            approval: "review".to_string(),
            effort: "medium".to_string(),
            snapshot: "{\n  \"approval\": \"review\",\n  \"reasoning_effort\": \"medium\",\n  \"model\": \"claude-sonnet-4.5\",\n  \"mcp\": \"已连接 2 个 Server\",\n  \"worklog\": \"开启\"\n}".to_string(),
            rename: "unsafe 用法盘点".to_string(),
        }
    }
}

impl App for Demo {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let mut next_view = None;
        ui.column().fill().bg(theme.background).children(|ui| {
            ui.row().fill().children(|ui| {
                if let Some(target) =
                    ui::sidebar(ui, &self.meta, &self.usage, &self.todo, false, self.view)
                {
                    next_view = Some(target);
                }
                ui.column().fill().children(|ui| {
                    let _ = ui::header(ui, &self.meta, "就绪", false, self.approval.as_str());
                    match self.view {
                        View::Chat => {
                            chatview::transcript(ui, &mut self.chat);
                            let palette = commands::candidates(self.composer.as_str())
                                .into_iter()
                                .map(|item| (item.name, item.hint))
                                .collect::<Vec<_>>();
                            let _ = chatview::composer(
                                ui,
                                &mut self.composer,
                                false,
                                &self.queue,
                                &palette,
                            );
                        }
                        View::Sessions => {
                            let rows = self.sessions.clone();
                            match views::sessions(ui, &rows, &mut self.rename) {
                                SessionsAction::None => {}
                                _ => {}
                            }
                        }
                        View::Settings => {
                            match views::settings(
                                ui,
                                self.approval.as_str(),
                                self.effort.as_str(),
                                self.meta.model.as_str(),
                                self.snapshot.as_str(),
                            ) {
                                SettingsAction::None => {}
                                _ => {}
                            }
                        }
                        View::Tasks => {
                            let rows = self.tasks.clone();
                            match views::tasks(ui, &rows) {
                                TasksAction::None => {}
                                _ => {}
                            }
                        }
                    }
                    ui::footer(ui, &self.meta, &self.usage);
                });
            });
        });
        if let Some(target) = next_view {
            self.view = target;
        }

        if self.dialog {
            if !ui.is_dialog_open("confirm") {
                ui.open_dialog("confirm");
            }
            let _ = ui.dialog("confirm").title("需要确认").children(|ui| {
                ui.text("工具 edit_file 请求执行").w_fill();
                ui.text("（28 秒后按超时拒绝）").text_sm().muted();
                crate::toolcard::approval_preview(ui, "edit_file", &json!({
                    "path": "rust/crates/omnicrawl-host/src/sandbox/windows/handle.rs",
                    "old_string": "pub fn close(h: *mut c_void) {\n    unsafe { CloseHandle(h) };\n}\n",
                    "new_string": "pub fn close(h: *mut c_void) {\n    // 句柄由 Handle 独占，调用点不再裸传指针\n    unsafe { CloseHandle(h) };\n}\n"
                }));
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    ui.button("拒绝");
                    ui.button("允许").primary();
                });
            });
        }
    }
}
