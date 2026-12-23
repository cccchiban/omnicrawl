//! 不连后端的示例界面：`--snapshot` 用它离屏出图，也方便在没有内核时先看版式。
//!
//! 数据是写死的，不产生任何副作用；渲染走的是与真实界面完全相同的那套组件。

use cpui::{App, Appearance, Ui};
use serde_json::json;

use crate::attach::Attachment;
use crate::backend::ModelList;
use crate::configview::ConfigSection;

use crate::app::{Meta, Usage};
use crate::chat::Chat;
use crate::chatview;
use crate::commands;
use crate::ui;
use crate::views::{self, SessionsAction, SettingsAction, SettingsTab, TasksAction, View};

/// 演示用的 system prompt 片段。
///
/// 真实那份几万字（模板 + 顾问准则 + 模式区块 + 附加段），出图只截开头几段 + 模式
/// 区块 + 附加段尾巴，够看清「整段提示词长什么样、在哪结束」。
const DEMO_SYSTEM_PROMPT: &str = "OmniCrawl 是一个能够长期处理本地项目任务的 Agent。

工作守则：
- 修改项目开始时，先检索工作日志（`worklog(action=\"search\")`）中关于该项目的相关记录；每完成项目的一个具体更改时，完善工作日志中关于该项目的相关记录（`worklog(action=\"write\")`/`worklog(action=\"append\")`）。
- 复杂工作开始时先进行 Todo 规划（`update_todos`）；执行过程中不偏离规划，不偏离任务目标。
- 工作过程中在一阶段完成后请及时更新Todo。
- 工作开始时，调用 `memory` 工具搜索并读取相关记忆：先用 `action=\"search\"` + `scope=\"project\"` 检索项目级记忆，再用 `scope=\"user\"` 检索用户级记忆；用户级记忆重要等级最高，项目级记忆最低。
- 工作完成后，调用 `memory(action=\"write\")` 把工作内容写入记忆，并简短汇报结果报告，包括\"修改文件\"、\"验证结果\"、\"结论\"。

记忆规则（`memory` 工具按 `action` 选择 `search`/`read`/`expand_related`/`write`/`delete`，`scope` 省略时按 project 处理）：
- `scope=\"project\"`（绑定工作区）：具体技术事实、架构、配置、约束和可复用的故障排查信息。`scope=\"session\"`（仅当前会话）：目标、约束、决策、文件、状态和后续事项；不得读取跨会话事实。
- 当前用户指令始终高于所有历史记忆。

Skill 使用协议：
- 可用 Skill 名称列表已注入上下文（`<available_skills>`）：需要某个 Skill 的介绍与位置时用 `skill_search` 检索索引（`query` 写任务关键词，`scope` 取 all/project/user/enterprise/path 收窄范围），命中后用读取命令（`bash` 的 `cat`/`sed -n` 或 `powershell` 的 `Get-Content`）打开结果里的 `location` 读正文，再按其中的流程执行。

<active_mode_prompt name=\"plan\">
计划模式：先给出可执行的步骤清单（`update_todos`），每一步说明改哪个文件、验证什么；未经确认不写代码。
</active_mode_prompt>

回答一律用中文，先说结论；代码改动标出改了哪几行。";

/// 演示用的整页集合。
pub struct Demo {
    pub view: View,
    /// 是否顺手把审批弹层打开（截图里用得着）。
    pub dialog: bool,
    chat: Chat,
    composer: String,
    /// 命令候选菜单的翻页位置（出图要看翻页后的样子就改它）。
    palette: chatview::PaletteState,
    /// 是否把 `/model` 的选择器打开（`--models` 出图用）。
    model_picker: bool,
    /// 点开的大图（`--lightbox` 出图用）。
    lightbox: Option<crate::lightbox::Lightbox>,
    todo: Vec<(String, bool)>,
    queue: Vec<chatview::QueuedLine>,
    /// 排队列表的展开状态（`--queue=all` 出图用）。
    queue_state: chatview::QueueState,
    meta: Meta,
    usage: Usage,
    sessions: Vec<crate::backend::SessionRow>,
    /// 顶部标签栏的演示数据（多开的会话 + 一格子代理）。
    tabs: Vec<crate::tabs::Tab>,
    active_tab: usize,
    /// 子代理标签那页的只读正文（`--snapshot subagent` 出图用）。
    sub_chat: Chat,
    tasks: Vec<(String, String, String, String, bool)>,
    approval: String,
    effort: String,
    snapshot: String,
    rename: String,
    tab: SettingsTab,
    /// 「提示词管理」的演示数据：几行历史提问 + 搜索词。
    prompt_history: Vec<(String, String)>,
    prompt_query: String,
    mcp: String,
    /// MCP 栏的示例配置（可编辑面）：两台 Server，展示全局开关与清单。
    mcp_settings: Option<crate::mcpview::McpSettings>,
    mcp_draft: Option<crate::mcpview::Draft>,
    mcp_pending: Option<String>,
    clis: Vec<(String, String)>,
    cli_pending: Option<String>,
    mcp_error: String,
    mcp_notice: String,
    diagnostics: String,
    models: ModelList,
    skills: Vec<(String, String)>,
    projects: Vec<(String, String, bool)>,
    tool_switches: Vec<(String, bool)>,
    prompt_append: String,
    /// 配置栏的示例数据（截图用，不读真实配置）。
    config: Vec<ConfigSection>,
    config_note: String,
    config_edit: Option<(String, String)>,
    /// 对象栏的示例清单（截图用；没有就是「还没读到」那一态）。
    entities: Vec<crate::entityview::Pane>,
    entity_draft: Option<crate::entityview::Draft>,
    /// 演示页里已经点过一次「删」的那一条（截图看二次确认样式）。
    entity_pending: Option<String>,
    /// 子代理栏的示例清单（截图用；`None` 就是「还没读到」那一态）。
    agents: Option<crate::agentview::AgentCatalog>,
    /// 子代理栏的表单（`--snapshot settings:agents` 里要看到编辑态就填它）。
    agent_draft: Option<crate::agentview::Draft>,
    /// 子代理栏里已经点过一次「删」的那一条。
    agent_pending: Option<String>,
    /// 截图用：打开网络审批弹层时填 (目标, 剩余秒数)。
    net: Option<(String, u64)>,
    /// 输入区的示例附件（拖入文件 / 粘贴路径后的样子）。
    attach: Vec<Attachment>,
    /// 诊断页的系统块：开机自启开关、自部署现状、启动期服务日志。
    autostart: bool,
    onejev: String,
    boot: Vec<String>,
    /// 截图用的外观：`None` 表示不动（沿用 `Context` 建帧时的主题）。
    appearance: Option<Appearance>,
    /// `--git` 出图：塞一份假状态，把右侧 Git 面板撑起来。
    git: Option<crate::git::Panel>,
    /// `preview` 出图：生成中翻看另一条会话的只读快照。
    preview: Option<Chat>,
}

/// 中英混排的思考样张：中文行、纯英文行、中英混排行各来一条，用来看行距是否一致
/// （`--snapshot think` 用）。
const REASONING_SAMPLE: &str = "\
用户想搜索终末地 (Arknights: Endfield, 明日方舟: 终末地) 最新版本相关资讯。这是公开资料搜索，用 web_search。
先看看当前时间背景？不知道具体日期，但可以直接搜索。
我应该先调用 web_search。注意可能有多个渠道。先搜一次中文关键词。
There's some inconsistency: 1.7 vs 2.0 for \"Meeting You in the World o'Shrooms\". Let me fetch official page.
Let me fetch the official version update notes and the version briefing page.
Let me fetch:
";

/// Markdown 样张：一段回复里把能画的块都排一遍（`--snapshot md` 用）。
///
/// 存在的意义是回归：改配色或排版后，深浅两版各拍一张，一眼看得出哪块糊了。
const MARKDOWN_SAMPLE: &str = "\
# 一级标题

## 二级标题

### 三级标题

普通段落，含 **粗体**、*斜体*、`行内代码`、[链接文字](https://example.com) 与删除线 ~~划掉~~。

- 第一层要点
  - 第二层要点
    - 第三层要点
- 回到第一层

1. 准备环境
2. 跑一遍全量测试
3. 收尾

- [x] 已经做完的
- [ ] 还没做的

> 引用一段别人的话，行尾不带引号。
> 第二行仍在同一块里。

```rust
// 注释
pub fn close(h: *mut c_void) {
    let value = 0x1f + 42;
    println!(\"done: {}\", value);
}
```

| 集合 | 条数 | 说明 |
| --- | --- | --- |
| models | 3 | 模型条目 |
| channels | 2 | 渠道与凭据 |
| embeddings | 1 | 向量化 |

---

行内公式 $a^2 + b^2 = c^2$ 与 $\\frac{1}{2}$ 各占一段。

$$
\\sum_{i=1}^{n} x_i = \\frac{n(n+1)}{2}
$$
";

/// 压测样张里每轮都重复的那段回复：长度接近一条正常的长答案（几百字 + 代码 + 表格），
/// 这样块高不是「96 的估算值」，量出来的帧耗时才有意义。
const STRESS_REPLY: &str = "\
## 这一轮的结论

按 crate 分组数完，**27 处** `unsafe` 调用点里有 14 处在内核程序的 FFI 边界上，
9 处在连接器的 Windows 句柄封装里，剩下 4 处是测试用的临时桩。计数用 grep 交叉核对过，
每个调用点都记了文件与行号，逐条点开能对上。

- 内核程序的 FFI 边界：`rust/crates/omnicrawl-host/src/sandbox/windows/`
- 连接器的句柄封装：`rust/crates/omnicrawl-connectors/src/platform/`
- 测试桩：`rust/crates/*/tests/`

```rust
// 把句柄封装收进一个安全类型，调用点不再裸传指针
pub struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}
```

| crate | unsafe | 说明 |
| --- | --- | --- |
| omnicrawl-host | 14 | FFI 边界 |
| omnicrawl-connectors | 9 | 句柄封装 |
| 其余 | 4 | 测试桩 |

下一步打算把这批封装进去，再跑一遍全量测试确认没有回归。目录占用那边，
`desktop` 自己不到 2MB，真正占地方的是 G 盘的编译产物与 node_modules。
";

impl Demo {
    /// 指定出图用的外观（`--light` / `--dark`）：既记在页面上，也真的切一次主题。
    pub fn appearance(mut self, mode: Appearance) -> Demo {
        self.appearance = Some(mode);
        self
    }

    /// 把示例对话换成 Markdown 样张（其余字段仍走 `new` 那套）。
    pub fn markdown(mut self) -> Demo {
        let mut chat = Chat::new();
        chat.push_user("把这些块都画一遍。");
        chat.begin_run();
        chat.append_delta(MARKDOWN_SAMPLE);
        chat.finish("");
        self.chat = chat;
        self.attach.clear();
        self.queue.clear();
        self
    }

    /// 把示例对话换成一段中英混排的思考块（只留一屏，用来看中英文行距）。
    pub fn reasoning_only(mut self) -> Demo {
        let mut chat = Chat::new();
        chat.push_user("查一下终末地最新版本。");
        chat.begin_run();
        chat.append_reasoning(REASONING_SAMPLE);
        chat.finish("");
        self.chat = chat;
        self.attach.clear();
        self.queue.clear();
        self.todo.clear();
        self
    }

    /// 造一段长对话：反复叠「提问 + 长回复 + 工具卡」。
    ///
    /// 存在的意义是量滚动：对话区是「只画盖住视窗的那几块」，块一多、块一长，
    /// 滚动到底卡不卡就全靠这个样张看得出来（`--snapshot chat --stress=40`）。
    pub fn stress(mut self, rounds: usize) -> Demo {
        let mut chat = Chat::new();
        for round in 0..rounds {
            chat.push_user(&format!(
                "第 {round} 轮：把 rust/crates 下这一批调用点整理出来，顺带看下 desktop 目录多大。"
            ));
            chat.begin_run();
            // 每轮都标上轮次：样张里的块长得一模一样，不编号就分不清滚到了哪一块。
            chat.append_delta(&STRESS_REPLY.replace("这一轮的结论", &format!("第 {round} 轮结论")));
            chat.finish("");
            chat.tool_started(
                &format!("stress-{round}"),
                "worklog",
                json!({ "action": "search", "query": format!("unsafe 用法 {round}"), "max_results": 5 }),
            );
            chat.tool_finished(
                &format!("stress-{round}"),
                true,
                "命中 3 条工作日志：rust/crates/omnicrawl-host/src/sandbox/windows/handle.rs 等。",
            );
        }
        self.chat = chat;
        self.attach.clear();
        self.queue.clear();
        self
    }

    /// 把对话区钉在某个滚动位置（`scroll` 是「视窗下沿离内容末尾多远」）。
    pub fn scrolled(mut self, scroll: f32) -> Demo {
        self.chat.scroll = scroll;
        self
    }

    /// `empty` 为真时不给示例对话，用来拍欢迎页。
    pub fn new(view: View, dialog: bool, tab: SettingsTab, empty: bool) -> Demo {
        // 对象栏 + `--dialog`：把「改一条」的表单也打开，截图能一次看全列表与表单；
        // 同时把第一行按成「确认删除」，顺带看得见二次确认的样式。
        let (entities, entity_draft, entity_pending) = {
            let panes = demo_entities();
            let (draft, pending) = match (dialog, tab) {
                (true, SettingsTab::Entities(collection)) => {
                    match panes.iter().find(|pane| pane.collection == collection) {
                        Some(pane) => (
                            pane.rows.first().map(|row| pane.draft_of(row)),
                            pane.rows.first().map(|row| row.key.clone()),
                        ),
                        None => (None, None),
                    }
                }
                _ => (None, None),
            };
            (panes, draft, pending)
        };
        let mut chat = Chat::new();
        let mut attach: Vec<Attachment> = Vec::new();
        if !empty {
            chat.push_user("把 rust/crates 下的 unsafe 用法列出来，顺便看下 desktop 目录多大。");
            chat.begin_run();
            chat.append_reasoning(
                "先按 crate 分组数一遍 unsafe 的调用点，再用 grep 交叉核对计数。\n\
                 目录占用打算走一遍 du，把 target 与 node_modules 排除掉，否则 G 盘的编译产物会盖过源码量。\n",
            );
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
                 | omnicrawl-connectors | 9 | 句柄封装 |\n\n\
                 顺手把两段公式也排一下，验一验分式、根号与上下标的二维版式：\n\n\
                 $$\\frac{\\partial L}{\\partial w} = \\frac{1}{N}\\sum_{i=1}^{N}(y_i - \\hat{y}_i)\\,x_i$$\n\n\
                 $$\\sqrt[3]{x^2 + y_0^2} \\le \\alpha \\cdot \\beta + \\frac{a+b}{c}$$\n",
            );
            chat.tool_started(
                "call-1",
                "worklog",
                json!({ "action": "search", "query": "unsafe 用法", "max_results": 5 }),
            );
            chat.tool_finished("call-1", true, "命中 3 条工作日志。");
            chat.tool_started(
                "call-2",
                // 参数名用内核真实的 `old_text` / `new_text`：样张要能验到「改动整段铺开」，
                // 而不是退化成一段转义 JSON。
                "Edit_file",
                json!({
                    "path": "rust/crates/omnicrawl-host/src/sandbox/windows/handle.rs",
                    "old_text": "pub struct Handle(*mut c_void);\n\nimpl Handle {\n    pub fn new(raw: *mut c_void) -> Self {\n        Self(raw)\n    }\n\n    pub fn close(self) {\n        unsafe { CloseHandle(self.0) };\n    }\n}\n",
                    "new_text": "pub struct Handle(NonNull<c_void>);\n\nimpl Handle {\n    pub fn new(raw: *mut c_void) -> Option<Self> {\n        NonNull::new(raw).map(Self)\n    }\n\n    pub fn raw(&self) -> *mut c_void {\n        self.0.as_ptr()\n    }\n\n    pub fn close(self) {\n        // 句柄由 Handle 独占，调用点不再裸传指针\n        unsafe { CloseHandle(self.0.as_ptr()) };\n    }\n}\n"
                }),
            );
            chat.tool_finished("call-2", true, "已修改 handle.rs，替换 1 处。");
            // 普通工具的输出：收起态只露首 2 行 + 省略提示 + 尾 2 行（与 TUI 同一套折叠），
            // 截图里用来核对「正文铺开、点一下再展开」。
            chat.tool_started(
                "call-5",
                "bash",
                json!({ "command": "rg -n \"unsafe\" rust/crates/omnicrawl-host/src" }),
            );
            chat.tool_finished(
                "call-5",
                true,
                "src/sandbox/windows/handle.rs:14:        unsafe { CloseHandle(self.0.as_ptr()) };\n\
                 src/sandbox/windows/job.rs:9:    let job = unsafe { CreateJobObjectW(null(), null()) };\n\
                 src/sandbox/windows/job.rs:23:        unsafe { AssignProcessToJobObject(job, process) };\n\
                 src/sandbox/windows/job.rs:41:        unsafe { TerminateJobObject(job, 1) };\n\
                 src/sandbox/windows/pipe.rs:17:    let pipe = unsafe { CreatePipe(&mut read, &mut write, null(), 0) };\n\
                 src/sandbox/windows/pipe.rs:28:    unsafe { SetHandleInformation(write, HANDLE_FLAG_INHERIT, 0) };\n\
                 src/sandbox/windows/pipe.rs:52:    unsafe { ReadFile(read, buf.as_mut_ptr(), len, &mut read_len, null()) };\n\
                 src/sandbox/windows/pipe.rs:66:    unsafe { CloseHandle(read) };\n\
                 src/sandbox/windows/pipe.rs:67:    unsafe { CloseHandle(write) };\n\
                 src/sandbox/windows/token.rs:12:    unsafe { OpenProcessToken(process, TOKEN_ALL_ACCESS, &mut token) };\n\
                 src/sandbox/windows/token.rs:30:    unsafe { GetTokenInformation(token, TokenUser, buf, len, &mut needed) };\n\
                 src/sandbox/windows/token.rs:44:    unsafe { CloseHandle(token) };\n\
                 共 12 处。",
            );
            // 工具卡默认收起：普通工具只露首尾两行，但文件变更工具的 diff 不折叠——
            // 这张图里那一整段改动应该是全的，不用点开。
            // 还在写参数的卡片：截图里用来核对「调用中」那一态。
            chat.tool_call_started("call-3", "write_file");
            chat.tool_arguments(
                "call-3",
                "{\"path\": \"rust/crates/omnicrawl-host/src/sandbox/windows/handle.rs\", \"content\": \"// 句柄封装：",
            );
            // 图片预览：临时目录里真写一张 PNG，让工具卡与附件条都有东西可画。
            // 走的是与真实界面完全相同的解码/缩略路径（`attach::preview`）。
            if let Some(sample) = sample_image() {
                chat.tool_started(
                    "call-4",
                    "read_image",
                    json!({ "path": sample.display().to_string() }),
                );
                chat.tool_finished(
                    "call-4",
                    true,
                    format!("已读取 {}（480×280）", sample.display()).as_str(),
                );
                let mut item = Attachment::new(1, sample);
                item.open = true;
                attach.push(item);
            }
            chat.finish("");
            // 公式样张放在最末一段：离屏截图默认滚到底，不用翻就能验收二维排版。
            chat.push_user("这两段也排一下，我要看分式、根号、上下标跟运算符对不对齐。");
            chat.begin_run();
            chat.append_delta(
                "行内也验一遍：设 $x_i^2 + \\frac{1}{2}y$ 是第 $i$ 项，则 $\\sum_{i=1}^{n} x_i$ 收敛。\n\n\
                 $$\\int_{0}^{1} \\frac{x^{2} + 1}{\\sqrt{1 - x^{2}}}\\, dx = \\frac{\\pi}{2}$$\n\n\
                 $$a_{n+1} = \\frac{1}{2}\\left(a_n + \\frac{2}{a_n}\\right), \\quad \\lim_{n \\to \\infty} a_n = \\sqrt{2}$$\n\n\
                 $$\\begin{aligned} (a+b)^2 &= a^2 + 2ab + b^2 \\\\ (a-b)^2 &= a^2 - 2ab + b^2 \\end{aligned}$$\n\n\
                 $$A = \\begin{pmatrix} 1 & 2 \\\\ 3 & 4 \\end{pmatrix}, \\quad |x| = \\begin{cases} x & x \\ge 0 \\\\ -x & x < 0 \\end{cases}$$\n",
            );
            chat.finish("");
        }

        Demo {
            view,
            dialog,
            chat,
            composer: String::new(),
            palette: chatview::PaletteState::default(),
            model_picker: false,
            lightbox: None,
            todo: vec![
                ("扫描 rust/crates 的 unsafe".to_string(), true),
                ("统计 desktop 目录占用".to_string(), true),
                ("整理成 Markdown 表格".to_string(), false),
            ],
            queue: if empty {
                Vec::new()
            } else {
                vec![chatview::QueuedLine {
                    text: "再按 crate 排个序".to_string(),
                    images: 0,
                }]
            },
            queue_state: chatview::QueueState::default(),
            meta: Meta {
                model: "claude-sonnet-4.5".to_string(),
                workspace: "D:\\PythonProject\\Python程序设计\\omnicrawl仓库".to_string(),
                session: "20261201-093012-7f3a".to_string(),
                mode: "plan".to_string(),
            },
            usage: Usage {
                input: 18240,
                output: 1362,
                live: 0,
                rate: Some(38.0),
            },
            // 按工作区分组靠这个字段：两条在本仓库、一条在另一个项目，时间交错，
            // 出图能同时看到「最新工作区在前」和「组内新的在上」。
            sessions: vec![
                crate::backend::SessionRow {
                    id: "20261201-093012-7f3a".to_string(),
                    title: "unsafe 用法盘点".to_string(),
                    updated: "12-01 09:30".to_string(),
                    messages: 24,
                    workspace: "D:\\PythonProject\\Python程序设计\\omnicrawl仓库".to_string(),
                    current: true,
                },
                crate::backend::SessionRow {
                    id: "20261130-221144-1c02".to_string(),
                    title: "G 盘编译目录迁移".to_string(),
                    updated: "11-30 22:11".to_string(),
                    messages: 56,
                    workspace: "D:\\PythonProject\\Python程序设计\\astrbot_plugin_web".to_string(),
                    current: false,
                },
                crate::backend::SessionRow {
                    id: "20261130-101501-9de4".to_string(),
                    title: "知识库改成工作日志".to_string(),
                    updated: "11-30 10:15".to_string(),
                    messages: 88,
                    workspace: "D:\\PythonProject\\Python程序设计\\omnicrawl仓库".to_string(),
                    current: false,
                },
            ],
            tabs: vec![
                crate::tabs::Tab::session("20261201-093012-7f3a", "unsafe 用法盘点"),
                crate::tabs::Tab::session("20261130-221144-1c02", "G 盘编译目录迁移"),
                crate::tabs::Tab::subagent(
                    "batch-7f31",
                    "batch-7f31",
                    "子代理 · 扫描 unsafe",
                ),
            ],
            active_tab: 0,
            tasks: vec![                (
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
            snapshot: "{\n  \"workspace_root\": \"D:\\\\PythonProject\\\\Python程序设计\\\\omnicrawl仓库\",\n  \"session_id\": \"20261201-093012-7f3a\",\n  \"model\": \"claude-sonnet-4.5\",\n  \"reasoning_effort\": \"medium\",\n  \"approval_mode\": \"review\",\n  \"active_run_id\": null\n}".to_string(),
            rename: "unsafe 用法盘点".to_string(),
            tab,
            mcp: "已连接 2 个 Server：worklog（12 个工具）、filesystem（4 个工具）。\n最近一次重载：12-01 09:31，耗时 840ms。".to_string(),
            mcp_settings: Some(demo_mcp_settings()),
            mcp_draft: None,
            mcp_pending: None,
            clis: vec![
                (
                    "gh".to_string(),
                    "GitHub CLI：在终端操作仓库、Issue 与 PR。".to_string(),
                ),
                (
                    "ffmpeg".to_string(),
                    "音视频转码与剪辑。".to_string(),
                ),
            ],
            cli_pending: None,
            mcp_error: String::new(),
            mcp_notice: String::new(),
            diagnostics: "{\n  \"session_id\": \"20261201-093012-7f3a\",\n  \"events\": 128,\n  \"tool_calls\": 9,\n  \"tokens\": { \"input\": 18240, \"output\": 1362 },\n  \"compactions\": 0\n}".to_string(),
            models: ModelList {
                current: "claude-sonnet-4.5".to_string(),
                rows: vec![
                    (
                        "deepseek-v4.1-flash".to_string(),
                        "DeepSeek V4.1 Flash".to_string(),
                        "deepseek".to_string(),
                    ),
                    (
                        "claude-sonnet-4.5".to_string(),
                        "Claude Sonnet 4.5".to_string(),
                        "anthropic".to_string(),
                    ),
                    (
                        "gpt-5.1".to_string(),
                        "GPT-5.1".to_string(),
                        "openai".to_string(),
                    ),
                ],
                ..ModelList::default()
            },
            skills: vec![
                (
                    "worklog".to_string(),
                    "工作日志检索与整理".to_string(),
                ),
                (
                    "sandbox".to_string(),
                    "隔离工作区里执行工具".to_string(),
                ),
                (
                    "subagent".to_string(),
                    "并行子代理批次".to_string(),
                ),
            ],
            projects: vec![
                (
                    "omnicrawl".to_string(),
                    "D:\\PythonProject\\Python程序设计\\omnicrawl仓库".to_string(),
                    true,
                ),
                ("scratch".to_string(), "D:\\scratch".to_string(), false),
            ],
            tool_switches: vec![
                ("bash".to_string(), true),
                ("Edit_file".to_string(), true),
                ("memory".to_string(), true),
                ("powershell".to_string(), false),
                ("subagent".to_string(), true),
                ("web_search".to_string(), true),
            ],
            prompt_append: "回答一律用中文，先说结论；代码改动标出改了哪几行。".to_string(),
            prompt_history: vec![
                (
                    "修复启动侧边栏 git 时会闪过一个命令行窗口的问题".to_string(),
                    "12-02 21:44".to_string(),
                ),
                (
                    "把设置里本地决策服务设置移动到决策设置区域".to_string(),
                    "12-02 21:40".to_string(),
                ),
                (
                    "将蓝色光晕和蓝色光标改为淡黄色光晕和淡黄色光标".to_string(),
                    "12-02 21:30".to_string(),
                ),
                (
                    "修复发送框这里边角有一个凸起的问题".to_string(),
                    "12-02 21:22".to_string(),
                ),
            ],
            prompt_query: String::new(),
            config: demo_config(),
            config_note: String::new(),
            config_edit: None,
            sub_chat: Chat::new(),
            entities,
            entity_draft,
            entity_pending,
            agents: Some(demo_agents()),
            agent_draft: None,
            agent_pending: None,
            net: None,
            attach,
            autostart: true,
            onejev: "运行环境就绪 · 服务未运行，9B 权重已就绪 · C:\\Users\\Administrator\\.omnicrawl\\onejev"
                .to_string(),
            boot: vec![
                "决策接口：已就绪 127.0.0.1:8791，本实例直接复用。".to_string(),
                "抓取接口：未启用。".to_string(),
                "本地决策服务：已就绪，复用本机那一份（pid 31284）。".to_string(),
            ],
            appearance: None,
            git: None,
            preview: None,
        }
    }

    /// 截图用：排上几条待发消息，看排队列表（`--queue=fold` 折叠 / `all` 展开）。
    pub fn queued(mut self, expanded: bool) -> Demo {
        self.queue = vec![
            chatview::QueuedLine {
                text: "先把 desktop/src/app.rs 里队列那条路径理一遍".to_string(),
                images: 0,
            },
            chatview::QueuedLine {
                text: "再把撤回之后光标落在末尾这件事补个测试".to_string(),
                images: 2,
            },
            chatview::QueuedLine {
                text: "最后跑一遍 cargo test 和 rustfmt".to_string(),
                images: 0,
            },
            chatview::QueuedLine {
                text: "顺手把 TUI 那边的措辞对齐一下".to_string(),
                images: 0,
            },
        ];
        self.queue_state.expanded = expanded;
        self
    }

    /// 截图用：切到子代理那格标签，正文填成「跑了一半」的样子。
    pub fn subagent_tab(mut self) -> Demo {
        self.active_tab = 2;
        self.sub_chat.push_notice("review 子代理开始执行。");
        self.sub_chat
            .push_user("审一下 desktop/src/app.rs 里标签栏那条路径");
        self.sub_chat.append_delta(
            "先看切换这一条：`select_tab` 只在会话 id 真的变了才请内核重起，\n同一格重复点不会白等一次回放。",
        );
        self.sub_chat.finish("");
        self.sub_chat.tool_started(
            "call-1",
            "bash",
            json!({ "command": "rg -n SwitchSession" }),
        );
        self.sub_chat
            .tool_finished("call-1", true, "app.rs:1141  Command::SwitchSession(id)");
        self.sub_chat.push_notice("子代理完成。");
        self
    }

    /// 生成中翻看另一条会话：只读快照那一页（照的是 `PreviewSession` 回放的正文）。
    pub fn preview_tab(mut self) -> Demo {
        self.active_tab = 1;
        let mut chat = Chat::new();
        chat.push_user("把桌面端的会话切换那条路径理一遍，生成中也得能翻别的会话。");
        chat.push_assistant(
            "切换要重起内核，而回合在途时内核被独占，所以生成中点别的会话只能读快照：\n正文从磁盘转录回放，回合一结束再真正切过去。",
        );
        chat.tool_started(
            "call-9",
            "bash",
            json!({ "command": "rg -n try_lock rust/crates/omnicrawl-api" }),
        );
        chat.tool_finished(
            "call-9",
            true,
            "service/sessions.rs:189  kernel_busy(\"生成任务进行中，暂不能切换会话。\")",
        );
        self.preview = Some(chat);
        self
    }

    /// 截图用：把网络审批弹层支起来。
    pub fn open_net_dialog(&mut self, target: &str, remaining: u64) {
        self.net = Some((target.to_string(), remaining));
    }

    /// 截图用：把 `/model` 的选择器支起来。
    pub fn open_model_picker(mut self) -> Demo {
        self.model_picker = true;
        self
    }

    /// 截图用：把示例图摊成大图预览（拖动 / 缩放 / 复制那一层）。
    ///
    /// `zoom` 给 `--lightbox=3` 这种「放大到超出窗口」的取景用，默认 1 表示「适合窗口」。
    pub fn open_lightbox(mut self, zoom: f32) -> Demo {
        if let Some(path) = sample_image() {
            self.lightbox = crate::lightbox::Lightbox::open(&path);
            if let Some(light) = &mut self.lightbox {
                light.set_zoom(zoom);
            }
        }
        self
    }

    /// 截图用：给输入区挂一个附件（拖入文件 / 粘贴路径之后的样子）。
    pub fn with_attachment(mut self, path: std::path::PathBuf, open: bool) -> Demo {
        let mut item = Attachment::new(self.attach.len() + 1, path);
        item.open = open;
        self.attach.push(item);
        self
    }

    /// 截图用：往输入框里放一段草稿（`--compose`），看自动长高与命令候选。
    pub fn with_composer(mut self, text: &str) -> Demo {
        self.composer = text.to_string();
        self
    }

    /// 截图用：把右侧 Git 面板撑开（`--git`）。
    pub fn with_git(mut self) -> Demo {
        self.git = Some(crate::git::Panel::preview(sample_git()));
        self
    }
}

/// 出图用的假 git 状态：分支、同步数、文件形状都与真数据一致，只是内容写死。
fn sample_git() -> crate::git::Status {
    use crate::git::{Change, Mark, Status};

    fn change(mark: Mark, path: &str, staged: bool) -> Change {
        let name = path.rsplit('/').next().unwrap_or(path).to_string();
        Change {
            mark,
            name,
            path: path.to_string(),
            staged,
        }
    }

    Status {
        branch: "main".to_string(),
        ahead: 1,
        behind: 0,
        changes: vec![
            change(Mark::Modified, "desktop/src/app.rs", true),
            change(Mark::Modified, "desktop/src/ui.rs", false),
            change(Mark::Added, "desktop/src/git.rs", true),
            change(Mark::Modified, "desktop/src/tabs.rs", false),
            change(Mark::Deleted, "desktop/src/layout_old.rs", false),
            change(Mark::Renamed, "desktop/src/chrome.rs", false),
        ],
        untracked: vec![
            change(Mark::Untracked, "desktop/assets/omnicrawl.ico", false),
            change(Mark::Untracked, "desktop/installer/build.ps1", false),
            change(
                Mark::Untracked,
                "rust/crates/omnicrawl-cli/tests/legacy.rs",
                false,
            ),
        ],
        insertions: 3187,
        deletions: 524,
        branches: vec![
            "main".to_string(),
            "dev".to_string(),
            "feature/git-panel".to_string(),
        ],
    }
}

impl App for Demo {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some(mode) = self.appearance {
            ui.set_appearance(mode);
        }
        let theme = ui.theme();
        let mut next_view = None;
        ui.column().fill().bg(theme.background).children(|ui| {
            // 与真窗口同一层外壳：出图里能看见自绘标题栏，改版才不用靠想象。
            let _ = ui::titlebar(ui, false);
            ui.row().fill().children(|ui| {
                if let Some(ui::SidebarAction::Go(target)) = ui::sidebar(
                    ui,
                    &self.meta,
                    &self.usage,
                    &self.todo,
                    "就绪",
                    &self.approval,
                    false,
                    self.view,
                ) {
                    next_view = Some(target);
                }
                ui.column().fill().children(|ui| {
                    // 标签栏与真窗口同一处：多开的会话与子代理各占一格。
                    let _ = crate::tabs::bar(
                        ui,
                        &self.tabs,
                        self.active_tab,
                        self.git.is_some(),
                        ui.window_size().0 - ui::SIDEBAR_WIDTH,
                    );
                    match self.view {
                        View::Chat => {
                            // 子代理那格只有正文，和真窗口一样不画输入区。
                            let on_subagent = self.tabs.get(self.active_tab).is_some_and(|tab| {
                                matches!(tab.target, crate::tabs::TabTarget::Subagent { .. })
                            });
                            if on_subagent {
                                chatview::transcript(ui, &mut self.sub_chat);
                                chatview::readonly_footer(ui, false);
                            } else if let Some(shown) = self.preview.as_mut() {
                                chatview::transcript(ui, shown);
                                let title = self
                                    .tabs
                                    .get(self.active_tab)
                                    .map(|tab| tab.title.as_str())
                                    .unwrap_or("会话");
                                chatview::preview_footer(ui, title);
                            } else {
                                chatview::transcript(ui, &mut self.chat);
                                let palette =
                                    commands::palette(self.composer.as_str(), &self.skills);
                                chatview::composer(
                                    ui,
                                    &mut self.composer,
                                    false,
                                    &self.queue,
                                    &mut self.queue_state,
                                    &palette,
                                    &mut self.attach,
                                    &mut self.palette,
                                    chatview::ComposerSettings {
                                        model: &self.meta.model,
                                        effort: &self.effort,
                                        model_picker: self.model_picker,
                                    },
                                );
                            }
                        }
                        View::Sessions => {
                            // 两个字段互不相干，分开借即可，不必整份复制行数据。
                            match views::sessions(ui, &self.sessions, &mut self.rename, None) {
                                SessionsAction::None => {}
                                _ => {}
                            }
                        }
                        View::Settings => {
                            let mut data = views::SettingsData {
                                tab: self.tab,
                                approval: self.approval.as_str(),
                                effort: self.effort.as_str(),
                                model: self.meta.model.as_str(),
                                snapshot: self.snapshot.as_str(),
                                mcp: self.mcp.as_str(),
                                diagnostics: self.diagnostics.as_str(),
                                models: &self.models,
                                skills: &self.skills,
                                clis: &self.clis,
                                cli_pending: self.cli_pending.as_deref(),
                                projects: &self.projects,
                                tool_switches: &self.tool_switches,
                                tool_error: "",
                                prompt_append: &mut self.prompt_append,
                                system_prompt: DEMO_SYSTEM_PROMPT,
                                prompt_templates: "rust/assets/templates",
                                prompt_history: &self.prompt_history,
                                prompt_query: &mut self.prompt_query,
                                config: &self.config,
                                config_note: self.config_note.as_str(),
                                config_edit: &mut self.config_edit,
                                // 演示页不拉真清单：对象栏只画「没有读到」那一态。
                                entities: &self.entities,
                                entity_draft: &mut self.entity_draft,
                                entity_error: "",
                                entity_error_pane: "",
                                entity_busy: false,
                                entity_pending: &mut self.entity_pending,
                                agents: self.agents.as_ref(),
                                agent_draft: &mut self.agent_draft,
                                agent_error: "",
                                agent_busy: false,
                                agent_pending: &mut self.agent_pending,
                                mcp_settings: self.mcp_settings.as_ref(),
                                mcp_load_error: "",
                                mcp_notice: self.mcp_notice.as_str(),
                                mcp_draft: &mut self.mcp_draft,
                                mcp_error: self.mcp_error.as_str(),
                                mcp_busy: false,
                                mcp_pending: &mut self.mcp_pending,
                                tray: "已挂到通知区（左键显隐 · 右键直达新会话 · 气泡提醒）",
                                autostart: self.autostart,
                                onejev: self.onejev.as_str(),
                                // 演示页给一帧「下载到 42%」，看一眼进度条与托盘环。
                                download: Some((
                                    Some(0.42),
                                    "aoci 9B · 4.6 GB / 11.0 GB".to_string(),
                                )),
                                boot: &self.boot,
                                // 设置页那一行按钮要显示当前外观；没指定就按深色（截图默认）。
                                appearance: self.appearance.unwrap_or(Appearance::Dark),
                            };
                            match views::settings(ui, &mut data) {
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
                });
                // 与真窗口同一处：Git 面板贴在正文右侧。
                if let Some(panel) = self.git.as_mut() {
                    let _ = ui::git_panel(ui, panel);
                }
            });
        });
        if let Some(target) = next_view {
            self.view = target;
        }

        if let Some((target, remaining)) = self.net.clone() {
            if !ui.is_dialog_open("net") {
                ui.open_dialog("net");
            }
            let _ = ui.dialog("net").title("沙盒内程序要联网").children(|ui| {
                ui.text(target).mono().text_sm();
                ui.text(format_args!("还有 {remaining} 秒，超时按拒绝处理。"))
                    .text_sm()
                    .muted();
                ui.text("这条连接来自沙盒里跑的命令，放行只影响这一次请求。")
                    .text_sm()
                    .muted();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    ui.button("拒绝");
                    ui.button("放行").primary();
                });
            });
        }

        // `/model` 的选择器：壳子与真窗口一致，内容直接复用 `views::model_picker`。
        if self.model_picker {
            if !ui.is_dialog_open("models") {
                ui.open_dialog("models");
            }
            let _ = ui.dialog("models").title("切换模型").children(|ui| {
                let _ = views::model_picker(ui, &self.models);
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    ui.button("关闭");
                });
            });
        }

        // 审批弹层只在对话页开：设置页（尤其对象栏表单）被它盖住就什么都看不见了。
        if self.dialog && self.view == View::Chat {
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

        // 点开的大图（`--lightbox` 出图用）：与真窗口同一份实现。
        if let Some(light) = &mut self.lightbox {
            crate::lightbox::show(ui, light);
        }
    }
}

/// 配置栏的示例数据：照真实 `config.toml` 的键铺，够检查排版就行。
///
/// 键名必须和 `configview::SECTIONS` 对得上，否则截图里落进「其他设置」，
/// 就等于没验到字段表那条路。
fn demo_config() -> Vec<crate::configview::ConfigSection> {
    use crate::configview::{ConfigRow, ConfigSection};
    fn row(key: &str, kind: &str, value: &str) -> ConfigRow {
        ConfigRow {
            key: key.to_string(),
            kind: kind.to_string(),
            value: value.to_string(),
            secret: key.ends_with("api_key"),
        }
    }
    vec![
        ConfigSection {
            key: "sandbox".to_string(),
            rows: vec![
                row("enabled", "bool", "开"),
                row("mode", "string", "appcontainer"),
                row("net.policy", "string", "ask"),
                row("net.allow", "array", "pypi.org、api.deepseek.com"),
                row("net.deny", "array", ""),
                row("net.allow_private", "bool", "关"),
                row("net.socks5", "bool", "开"),
                row("net.approval_timeout_seconds", "int", "60"),
                row("net.log_all", "bool", "关"),
                row("fs.readable", "array", "C:\\Temp"),
                row("fs.writable", "array", "1 项"),
                row("fs.deny", "array", "**/*.env"),
                row("fs.read_only", "bool", "关"),
                row("harden", "bool", "关"),
                row("limits.max_processes", "int", "64"),
                row("limits.max_memory_mb", "int", "2048"),
                row("limits.cpu_rate_percent", "int", "80"),
            ],
        },
        ConfigSection {
            key: "llm".to_string(),
            rows: vec![
                row("active_model.model_id", "string", "claude-sonnet-4-5"),
                row("active_model.profile", "string", "anthropic"),
                row("active_model.protocol", "string", "anthropic"),
                row("active_model.source", "string", "detected"),
                row("defaults.request_timeout_seconds", "int", "120"),
                row("defaults.request_retry_count", "int", "2"),
                row("defaults.discovery_timeout_seconds", "int", "20"),
                row("defaults.discovery_cache_ttl_seconds", "int", "3600"),
                row("defaults.reasoning_effort", "string", "medium"),
                row("defaults.thinking_type", "string", "auto"),
                row("defaults.context_window_tokens", "int", "200000"),
                // 渠道的地址 / Key 归「渠道」栏：这一段里只该出现一句指路。
                row("profiles.anthropic.api_key", "string", "******"),
                row(
                    "profiles.anthropic.base_url",
                    "string",
                    "https://api.anthropic.com",
                ),
            ],
        },
        ConfigSection {
            key: "tools".to_string(),
            rows: vec![
                row("powershell", "bool", "开"),
                row("bash", "bool", "关"),
                row("read_image", "bool", "开"),
                row("write_file", "bool", "开"),
                row("Edit_file", "bool", "开"),
                row("web_search", "bool", "开"),
                row("fetcher", "bool", "开"),
                row("subagent", "bool", "开"),
                row("memory", "bool", "开"),
                row("config_edit", "bool", "开"),
            ],
        },
        ConfigSection {
            key: "context_compaction".to_string(),
            rows: vec![
                row("trigger_context_tokens", "int", "120000"),
                row("trigger_context_percent", "int", "80"),
                row("next_user_reserve_tokens", "int", "8000"),
                row("emergency_context_ratio", "float", "0.95"),
                row("minimum_turns_between_model_compactions", "int", "2"),
                row("summary_profile", "string", ""),
                row("reasoning_effort", "string", "low"),
                row("recent_turns", "int", "4"),
                row("target_summary_tokens", "int", "6000"),
                row("archive_compacted_events", "bool", "开"),
                row("auto_memory_recall", "bool", "开"),
                row("preserve_exact_evidence", "bool", "开"),
                row("allow_cross_provider", "bool", "关"),
                row("native_gpt", "bool", "关"),
                row("failure_fallback", "string", "deterministic"),
            ],
        },
        ConfigSection {
            key: "mcp".to_string(),
            rows: vec![
                row("enabled", "bool", "开"),
                row("default_timeout_seconds", "int", "60"),
                row("policy.require_confirmation_for_write", "bool", "开"),
                row("policy.require_confirmation_for_command", "bool", "开"),
                row("policy.allow_external_network_tools", "bool", "关"),
                row("policy.audit_log_enabled", "bool", "开"),
                row("servers.filesystem.enabled", "bool", "开"),
                row("servers.filesystem.transport", "string", "stdio"),
                row("servers.filesystem.command", "string", "npx"),
                row(
                    "servers.filesystem.args",
                    "array",
                    "-y、@modelcontextprotocol/server-filesystem、D:\\",
                ),
                row("servers.filesystem.timeout_seconds", "int", "60"),
                row("servers.filesystem.risk_level", "string", "trusted"),
                row("servers.filesystem.env", "table", "0 项"),
                row("servers.github.enabled", "bool", "关"),
                row("servers.github.transport", "string", "streamable_http"),
                row(
                    "servers.github.url",
                    "string",
                    "https://api.githubcopilot.com/mcp/",
                ),
                row("servers.github.timeout_seconds", "int", "30"),
                row("servers.github.risk_level", "string", "restricted"),
                row("servers.github.headers", "table", "1 项"),
            ],
        },
        ConfigSection {
            key: "ui".to_string(),
            rows: vec![row("show_thinking", "bool", "开")],
        },
        ConfigSection {
            key: "web_search".to_string(),
            rows: vec![
                row("engine", "string", "tavily"),
                row("tavily_api_key", "string", "******"),
                row("github_token", "string", ""),
                row("grok_search_url", "string", "https://api.x.ai/v1/responses"),
            ],
        },
        ConfigSection {
            key: "memory".to_string(),
            rows: vec![
                row("enabled", "bool", "开"),
                row("forget_after_days", "int", "30"),
            ],
        },
        ConfigSection {
            key: "worklog".to_string(),
            rows: vec![
                row("enabled", "bool", "开"),
                row(
                    "base_dir",
                    "string",
                    "C:\\Users\\Administrator\\.OmniCrawl\\worklog",
                ),
                row("flush_seconds", "int", "30"),
            ],
        },
        // 这两段最容易看串：`[suggestion]` 只有一个「建议 Skill」开关，`[skills]` 才是
        // 额外路径与常驻 Skill。样张里各给一段，用来核对「标题 ↔ 内容」有没有对上。
        ConfigSection {
            key: "suggestion".to_string(),
            rows: vec![row("skills", "bool", "关")],
        },
        ConfigSection {
            key: "skills".to_string(),
            rows: vec![
                row("extra_paths", "array", "D:\\skills、D:\\team-skills"),
                row("resident_skills", "array", "ego-browser、kimi-docx"),
            ],
        },
    ]
}

/// 截图用的示例图片：临时目录里画一张渐变 PNG（已存在就复用，不反复写盘）。
///
/// 走的是与真实附件完全相同的解码路径，所以「截图里能看见图」就等于「读图这条链是通的」。
fn sample_image() -> Option<std::path::PathBuf> {
    let dir = std::env::temp_dir().join("omni");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("demo_attach.png");
    if path.is_file() {
        return Some(path);
    }
    let mut buffer = image::RgbaImage::new(480, 280);
    for (x, y, pixel) in buffer.enumerate_pixels_mut() {
        let r = (x * 255 / 480) as u8;
        let g = (y * 255 / 280) as u8;
        *pixel = image::Rgba([r, g, 140, 255]);
    }
    buffer.save(&path).ok()?;
    Some(path)
}

/// 对象栏的示例清单：截图用，字段与 `/settings/entities/channels` 回来的那份同形。
fn demo_entities() -> Vec<crate::entityview::Pane> {
    use crate::entityview::{Field, Pane, Row};
    fn field(key: &str, label: &str, kind: &str, hint: &str) -> Field {
        Field {
            key: key.to_string(),
            label: label.to_string(),
            kind: kind.to_string(),
            hint: hint.to_string(),
            options: if kind == "bool" {
                vec!["true".to_string(), "false".to_string()]
            } else if kind == "choice" {
                vec![
                    "openai".to_string(),
                    "anthropic".to_string(),
                    "gemini".to_string(),
                ]
            } else {
                Vec::new()
            },
        }
    }
    let fields = vec![
        field("key", "键", "text", "渠道 key，也是模型条目的键"),
        field("name", "名称", "text", "显示名"),
        field("profile_id", "Profile", "text", "留空与键相同"),
        field("provider", "Provider", "choice", ""),
        field("base_url", "接口地址", "text", "https://…"),
        field("api_key", "API Key", "secret", "只显示是否已配置"),
        field("model_id", "模型 ID", "text", "发给服务端的 model 名"),
        field("enabled", "启用", "bool", ""),
    ];
    let rows = vec![
        Row {
            key: "deepseek".to_string(),
            group: String::new(),
            title: "DeepSeek 主力".to_string(),
            active: true,
            values: [
                "deepseek",
                "DeepSeek 主力",
                "deepseek",
                "openai",
                "https://api.deepseek.com",
                "******",
                "deepseek-v4.1-flash",
                "true",
            ]
            .iter()
            .map(|item| (*item).to_string())
            .collect(),
        },
        Row {
            key: "openai".to_string(),
            group: String::new(),
            title: "OpenAI 备用".to_string(),
            active: false,
            values: [
                "openai",
                "OpenAI 备用",
                "openai",
                "openai",
                "https://api.openai.com/v1",
                "******",
                "gpt-4o-mini",
                "true",
            ]
            .iter()
            .map(|item| (*item).to_string())
            .collect(),
        },
    ];
    vec![Pane {
        collection: "channels".to_string(),
        label: "渠道".to_string(),
        note: "渠道 = config.toml 的 profile + models.toml 的模型条目，写回时两侧一起更新（凭据只落在 config.toml）。"
            .to_string(),
        allows_new: true,
        allows_delete: true,
        fields,
        rows,
    }]
}

/// MCP 栏的示例配置：一台 stdio（带环境变量）、一台 streamable_http。
fn demo_mcp_settings() -> crate::mcpview::McpSettings {
    use crate::mcpview::{McpServer, McpSettings};
    McpSettings {
        enabled: true,
        allow_external_network_tools: false,
        require_confirmation_for_write: true,
        require_confirmation_for_command: true,
        audit_log_enabled: true,
        default_timeout_seconds: 30,
        servers: vec![
            McpServer {
                name: "worklog".to_string(),
                enabled: true,
                transport: "stdio".to_string(),
                risk_level: "trusted".to_string(),
                command: "uvx".to_string(),
                args: vec!["worklog-mcp".to_string(), "--stdio".to_string()],
                url: String::new(),
                timeout_seconds: 60,
                env: vec![("WORKLOG_HOME".to_string(), "D:\\worklog".to_string())],
                headers: vec![],
            },
            McpServer {
                name: "tools3000".to_string(),
                enabled: true,
                transport: "streamable_http".to_string(),
                risk_level: "restricted".to_string(),
                command: String::new(),
                args: vec![],
                url: "http://127.0.0.1:8765/mcp".to_string(),
                timeout_seconds: 30,
                env: vec![],
                headers: vec![("X-Client".to_string(), "omnicrawl".to_string())],
            },
        ],
    }
}

/// 子代理栏的示例清单：三条（项目 / 用户 / 内置各一条），把来源标签与摘要都露出来。
fn demo_agents() -> crate::agentview::AgentCatalog {
    use crate::agentview::AgentDefinition;
    fn agent(
        name: &str,
        description: &str,
        source: &str,
        model: &str,
        tools: &[&str],
        prompt: &str,
    ) -> AgentDefinition {
        AgentDefinition {
            name: name.to_string(),
            description: description.to_string(),
            source: source.to_string(),
            path: format!(
                "D:\\PythonProject\\Python程序设计\\omnicrawl仓库\\{}\\{name}.md",
                if source == "user" {
                    ".agents/agents".to_string()
                } else {
                    ".omnicrawl/agents".to_string()
                }
            ),
            model: model.to_string(),
            tools: tools.iter().map(|tool| (*tool).to_string()).collect(),
            permission_mode: "standard".to_string(),
            prompt: prompt.to_string(),
            prompt_chars: prompt.chars().count(),
        }
    }
    crate::agentview::AgentCatalog {
        definitions: vec![
            agent(
                "code-review",
                "审查改动的正确性与回归风险，只读不改。",
                "project",
                "",
                &["bash", "Edit_file"],
                "你是代码审查子代理。只读不改：先读改动，再按风险排序给出结论，每条都指到文件与行。",
            ),
            agent(
                "doc-digest",
                "把长文档压成一页要点，保留出处链接。",
                "user",
                "gpt-5.1-mini",
                &["read_image", "fetcher"],
                "你是文档摘要子代理。按主题分块，每块一句结论加一条出处；不确定的地方直接说不确定。",
            ),
            agent(
                "explore",
                "在仓库里定位实现：给结论之前先把调用链走通。",
                "builtin",
                "",
                &[],
                "你是代码探索子代理。从入口一路读到落点，只报能引用的文件与函数。",
            ),
        ],
        diagnostics: Vec::new(),
        directory: "D:\\PythonProject\\Python程序设计\\omnicrawl仓库\\.omnicrawl\\agents".to_string(),
    }
}
