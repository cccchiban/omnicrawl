# 桌面端 vs TUI 功能对照

初测于 2026-12-01 白天（当时结论：远未对齐），随后按 P0/P1/P2 补了两轮。下面是补完之后的实况。

## 规模

| | TUI | 桌面 |
| --- | --- | --- |
| 源码 | 52,024 行（`src/`） | 4,700 行（16 个文件） |
| 斜杠命令 | 20 个 + `/skill:<名>` | 23 条可用 + 2 条占位提示 |
| 设置页 | 24 页 | 8 栏（运行期 / 模型 / 工具 / 提示词 / MCP / Skills / 项目 / 诊断） |
| 会话管理 | 列表/切换/改名/归档/删除/回看 | 列表/新建/切换/改名/归档/删除/回看 |

行数不是对齐指标：TUI 的体量大头是字符网格上的排版算法（latex、highlight、image_preview），
桌面把这些交给 cpui 的排版与绘制，同样的界面用不着那么多代码。

## 第一轮补齐

| 能力 | 实现位置 |
| --- | --- |
| Ctrl+Enter 发送、Esc 取消/返回 | `app.rs::shortcuts` |
| 空输入框上下键翻已发送历史 | `app.rs::shortcuts`（`history`） |
| 审批倒计时（到点按超时拒绝，弹层自动关） | `app.rs::dialogs` |
| 审批弹层显示 diff 预览而不是原始 JSON | `toolcard::approval_preview` |
| 任务清单 `▣/▢`（`todo.updated`） | `ui.rs::sidebar` |
| 生成期间排队 + 结束后自动发下一条 | `app.rs`（`queue`） |
| Markdown：标题/段落/列表/引用/代码块/表格/分隔线 | `markdown.rs` + `render_md.rs` |
| 表格按列宽对齐（中文按 2 格算） | `render_md.rs::display_width` |
| 文件改动 diff（LCS 行级，+/- 着色，可展开） | `diff.rs` + `toolcard.rs` |
| 工具卡展开/收起、状态图标 | `toolcard.rs` |
| 斜杠命令菜单（输入 `/` 出候选，最多 6 行） | `commands.rs` + `chatview.rs` |
| 会话页：列表、新建、切换、改名 | `views.rs::sessions` |
| 任务页：子代理任务 + 后台监控，可取消 | `views.rs::tasks` |
| 会话切换后的历史回放（尽力还原 user/assistant/tool） | `backend.rs::replay` |
| 底部遥测（token/s、工作区、版本） | `ui.rs::footer` |
| 离屏渲染验证（多视图、BMP） | `snapshot.rs`、`--snapshot` |

## 第二轮补齐

| 能力 | 实现位置 |
| --- | --- |
| 代码语法高亮（注释/字符串/数字/关键字） | `highlight.rs` + `render_md.rs::code_line` |
| 空会话欢迎页、内核连接前的启动画面 | `chatview.rs::welcome` / `splash` |
| Ctrl+Z 撤回栈（输入框内容逐帧快照，上限 120 份） | `app.rs`（`undo` / `last_composer`） |
| 会话删除（删除 → 确认删除两下，切页自动撤销） | `views.rs::sessions` + `app.rs::pending_delete` |
| 设置页拆成 6 栏，可按栏拉数据 | `views.rs::settings` + `Command::Load*`（第三轮扩到 8 栏） |
| 记忆清理（结果条数回显） | `Command::CleanMemory` |
| 诊断快照（按栏展示 `session_diagnostics` 的键值） | `Command::LoadDiagnostics` |
| 日志落地到 `logs/desktop.log`（超过 4MB 重写） | `log.rs` |
| 命令补到 17 条：`/mcp` `/skills` `/history` `/memory:clean` `/diagnostics` | `commands.rs` |

## 第三轮补齐（跨 crate）

这一轮动了 `omnicrawl-api`，因为有几项缺口不在界面层。

| 能力 | 实现位置 |
| --- | --- |
| 思考段逐字展开 | `ServiceOptions::stream_partials` + `service/runs.rs::publish` 下发 `assistant.reasoning`；桌面 `chat::append_reasoning` + `toolcard::Kind::Thinking` |
| 工具卡「参数还在流里就立起来」 | 同上三条事件 `tool.call_started` / `tool.call_arguments` / `tool.output`；桌面 `chat::tool_call_started` 复用同一张卡 |
| 网络审批面板（沙盒内程序联网） | `AgentService::net_approvals()` 暴露宿主 `ApprovalStation`；桌面每帧取队列、弹层显示目标与剩余秒数，退出时交还接管权 |
| 模型切换 | `AgentService::switch_model(id)`（同网关沿用端点，配了渠道走渠道凭据）+ 设置页「模型」栏 |
| 工具开关 | `AgentService::tool_switches()` / `set_tool_switch()`（`save_tool_switch` 落盘 + `reload_tool_switches` 即时重建）+ 设置页「工具」栏 |
| 工作区切换 | 设置页「项目」栏走 `switch_session(id, Some(path))`，内核按新根重起 |
| 提示词附加段 | `prompt_append()` / `set_prompt_append()` + 设置页「提示词」栏（可编辑、可保存） |
| 计划模式 | `/plan` `/solve` `/programming` `/mode off` 接 `activate_mode` / `deactivate_mode`，顶栏显示当前模式 |
| 会话直达 | `/resume <id>` |
| 行内与块级公式 | `markdown::Md::Math` + `render_md::split_inline_math`（等宽 + 强调色；不做二维排版） |

## 仍然缺（TUI 有、桌面没有）

### 表达力

1. **LaTeX 二维排版**：桌面认 `$...$` 与 `$$...$$`，但只做「等宽 + 强调色 + 单独成块」，
   不画分式、根号、矩阵。要渲染成排版图得接一个数学排版器再画到画布上。
2. **工具卡里的图片预览**：TUI 把图片附件画成半块字形缩略图，桌面只显示路径/文本；
   cpui 没有图片控件，得先给它加一条贴图路径。

### 输入与编辑

3. **粘贴识别**（长文本折叠、剪贴板图片落盘、文档路径折成 `[ #1 .pdf ]`）：cpui 的输入框
   只把粘贴当普通文本落下，界面上拿不到「这是一次粘贴」这个事实。
4. **拖选复制到系统剪贴板**：`selectable()` 能选中，但没有写入系统剪贴板的接口。

### 会话、工作区与子代理

5. **子代理独立窗口**（TUI 用 `CREATE_NEW_CONSOLE` 拉一个跟随窗口）；桌面是一个「任务」页。
6. `/sandbox` `/review` 仍是占位提示：沙盒策略页与审查流程页都还没搬。

### 设置与系统集成

7. **24 页设置**：8 栏覆盖了运行期/模型/工具/提示词/MCP/Skills/项目/诊断，还缺记忆浏览、
   工作日志、TTS、上下文长度、图像生成等纯配置页。
8. **常驻托盘 / 开机自启 / OneJev 自启动**：cpui 没有托盘与原位启动项能力，得走 Win32 或
   另起一个壳进程。

## 为什么这些没补

- 第 1、2 项缺的是渲染能力（数学排版器、图片控件），不是「接一下就有」。
- 第 3、4 项缺的是输入/剪贴板接口：cpui 目前不暴露「粘贴事件」与「写系统剪贴板」。
- 第 7 项是纯机械劳动，接口基本齐（`runtime_snapshot`、`mcp_status`、`model_options`、
  `tool_switches`、`skills`、`list_projects`、`session_diagnostics`、`clean_memory`），
  一页一页接即可。
- 第 8 项是操作系统集成，与界面框架无关，属于单独一条线。

## cpui 的坑（踩过，记下来）

1. **`Style::overflow_hidden()` 会把容器压扁**：多行文本套上它只剩一行。代码块、diff 预览、
   设置页文本框都因此去掉该样式，改用「只取前 N 行」控制长度。
2. **没有富文本 span / inline run**：一行只能一种颜色。所以语法高亮只能把一行切成若干短
   `ui.text` 用 `ui.row().gap(0)` 拼起来，字距靠 `gap(0)` 才正常。
3. **`Key` 枚举没有字母变体**（无 `Key::Z`），字母组合键用 `Shortcut::new('z').ctrl()`。
4. **等宽字体缺方块字与制表符字形**，ASCII 艺术字 logo 会被拉歪或退化成乱码；
   欢迎页改用图标 + 标题。

## 验证方式

```powershell
$env:CARGO_TARGET_DIR='G:\compile\cargo-target'
cd desktop
cargo build --message-format short
cargo test
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\chat.bmp chat
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\chat_tall.bmp chat --tall
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\welcome.bmp welcome
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\sessions.bmp sessions
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\settings.bmp settings
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\models.bmp settings:models
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\tools.bmp settings:tools
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\prompt.bmp settings:prompt
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\projects.bmp settings:projects
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\skills.bmp settings:skills
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\tasks.bmp tasks
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\approval.bmp chat --dialog
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\net.bmp chat --net
.\omnicrawl-desktop.exe --probe
```

`--tall` 拍 1280×1400 的高图：一屏装得多，能看见平时滚出视野的上半段（思考块等）。

跨 crate 部分（事件面）另有验证：`cd rust; cargo test -p omnicrawl-api`（42 项）。

`OMNI_DEBUG_LAYOUT=1` 会把对话区高度、可见块区间与每块实测高度打到 stderr，
用来查「一屏取几块」这类排版问题。
