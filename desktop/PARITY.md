# 桌面端 vs TUI 功能对照

初测于 2026-12-01 白天（当时结论：远未对齐），随后按 P0/P1/P2 补了两轮。下面是补完之后的实况。

## 规模

| | TUI | 桌面 |
| --- | --- | --- |
| 源码 | 52,024 行（`src/`） | 4,362 行（16 个文件） |
| 斜杠命令 | 20 个 + `/skill:<名>` | 17 条可用 + 3 条占位提示 |
| 设置页 | 24 页 | 6 栏（运行期 / 模型 / MCP / Skills / 项目 / 诊断） |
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
| 设置页拆成 6 栏，可按栏拉数据 | `views.rs::settings` + `Command::Load*` |
| 记忆清理（结果条数回显） | `Command::CleanMemory` |
| 诊断快照（按栏展示 `session_diagnostics` 的键值） | `Command::LoadDiagnostics` |
| 日志落地到 `logs/desktop.log`（超过 4MB 重写） | `log.rs` |
| 命令补到 17 条：`/mcp` `/skills` `/history` `/memory:clean` `/diagnostics` | `commands.rs` |

## 仍然缺（TUI 有、桌面没有）

### 表达力

1. **LaTeX**：行内 `$...$` 与块级 `$$..$$` 的二维排版，桌面不认。
2. **工具卡里的图片预览**：TUI 把图片附件画成半块字形缩略图，桌面只显示路径/文本。
3. **思考段逐字展开**：TUI 直连内核帧才拿得到推理增量，桌面走 `AgentService` 公共事件流，
   清单里没有推理与工具增量。**要做必须先在 API 侧加事件**，不是界面能补的。

### 输入与编辑

4. **粘贴识别**（长文本折叠、剪贴板图片落盘、文档路径折成 `[ #1 .pdf ]`）。
5. **拖选复制到系统剪贴板**：桌面用 cpui 的 `selectable()`，能选中但没有复制动作。

### 会话、工作区与子代理

6. **工作区切换**：`AgentService` 的 `workspace_root()` 在 spawn 时就固定了，没有切换接口；
   TUI 是自己装配宿主再重建，桌面要补得先加 API。
7. **模型切换**：需要拿 `LlmConfig` 整份改，接口未开，设置页「模型」栏只读展示。
8. **工具开关**：`reload_tool_switches` 有了，但没有「把全部工具列出来并带当前开关」的接口。
9. **子代理独立窗口**（TUI 用 `CREATE_NEW_CONSOLE` 拉一个跟随窗口）；桌面改成一个「任务」页列表。
10. `/plan` `/sandbox` `/resume` `/review` `/solve` `/programming` 仍是占位提示。

### 设置与系统集成

11. **24 页设置**：桌面 6 栏覆盖了模型/MCP/Skills/项目/诊断，还缺工具开关、记忆浏览、
    工作日志、TTS、上下文长度等纯配置页。
12. **网络审批面板**（沙盒内进程连外网时弹「目标 + 剩余秒数 + 放行/拒绝」）。
13. **常驻托盘 / 开机自启 / OneJev 自启动**。

## 为什么这些没补

- 第 3、12 项要动 API/内核（事件里补推理增量、外网审批事件），属于跨 crate 改动，
  一趟改完风险大于收益，留着单独排。
- 第 6、7、8 项不是界面问题，是 `AgentService` 没开对应写接口：桌面端坚持复用宿主接口，
  不绕过宿主直连内核，所以这三项宁可先只读展示。
- 第 11 项是纯机械劳动，接口基本齐（`runtime_snapshot`、`mcp_status`、`model_options`、
  `skills`、`list_projects`、`session_diagnostics`、`clean_memory`），一页一页接即可。
- 第 1、2 项是终端渲染特供的表达（字符网格上的二维排版与半块字符画）；GUI 端更合理的方向是
  换成真·富文本与图片控件，而不是照搬字符画。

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
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\welcome.bmp welcome
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\sessions.bmp sessions
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\settings.bmp settings
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\projects.bmp settings:projects
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\skills.bmp settings:skills
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\tasks.bmp tasks
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\approval.bmp chat --dialog
.\omnicrawl-desktop.exe --probe
```

`OMNI_DEBUG_LAYOUT=1` 会把对话区高度、可见块区间与每块实测高度打到 stderr，
用来查「一屏取几块」这类排版问题。
