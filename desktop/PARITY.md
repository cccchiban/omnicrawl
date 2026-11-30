# 桌面端 vs TUI 功能对照

初测于 2026-12-01 白天（当时结论：远未对齐），当晚按 P0/P1/P2 补了一轮。下面是补完之后的实况。

## 规模

| | TUI | 桌面 |
| --- | --- | --- |
| 源码 | 52,024 行（`src/`） | 3,483 行（14 个文件） |
| 斜杠命令 | 20 个 + `/skill:<名>` | 13 条可用 + 7 条占位提示 |
| 设置页 | 24 页 | 1 页（审批模式 / 推理强度 / 运行期快照） |
| 会话管理 | 列表/切换/改名/归档/删除/回看 | 列表/新建/切换/改名/归档/回看 |

行数不是对齐指标：TUI 的体量大头是字符网格上的排版算法（latex、highlight、image_preview），
桌面把这些交给 cpui 的排版与绘制，同样的界面用不着那么多代码。

## 本轮补齐（原来缺、现在有）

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
| 命令：`/new` `/sessions` `/rename` `/compact` `/undo` `/archive` `/approval` `/effort` `/tasks` `/settings` `/clear` `/help` `/quit` | `commands.rs` |
| 会话页：列表、新建、切换、改名 | `views.rs::sessions` |
| 设置页：审批模式、推理强度、运行期快照 | `views.rs::settings` |
| 任务页：子代理任务 + 后台监控，可取消 | `views.rs::tasks` |
| 会话切换后的历史回放（尽力还原 user/assistant/tool） | `backend.rs::replay` |
| 底部遥测（token/s、工作区、版本） | `ui.rs::footer` |
| 离屏渲染验证（多视图、BMP） | `snapshot.rs`、`--snapshot` |

## 仍然缺（TUI 有、桌面没有）

### 表达力

1. **代码语法高亮**：桌面只有等宽 + 底色，TUI 有 monokai 九种语言。
2. **LaTeX**：行内 `$...$` 与块级 `$$..$$` 的二维排版，桌面不认。
3. **工具卡里的图片预览**：TUI 把图片附件画成半块字形缩略图，桌面只显示路径/文本。
4. **思考段逐字展开**：TUI 直连内核帧才拿得到推理增量，桌面走 `AgentService` 公共事件流，
   清单里没有推理与工具增量。**要做必须先在 API 侧加事件**，不是界面能补的。
5. **启动欢迎页 / Logo 动画 / 启动画面进度条**。

### 输入与编辑

6. **Ctrl+Z / Ctrl+Y 撤回栈**、**粘贴识别**（长文本、剪贴板图片落盘、文档路径折成 `[ #1 .pdf ]`）。
7. **拖选复制到系统剪贴板**：桌面用 cpui 的 `selectable()`，能选中但没有复制动作。

### 会话、工作区与子代理

8. **工作区切换**（候选项装配、失败回滚、排空子 Agent）。
9. **会话删除**（TUI 连按两次确认）；桌面 API 有 `delete_session`，界面未接。
10. **子代理独立窗口**（TUI 用 `CREATE_NEW_CONSOLE` 拉一个跟随窗口）；桌面改成一个「任务」页列表。
11. `/mcp` `/skills` `/memory:clean` `/plan` `/sandbox` `/history` `/review` `/solve` `/programming`
    这些命令桌面只有占位提示（点下去会说明为什么没接）。

### 设置与系统集成

12. **24 页设置**：模型管理、工具开关、MCP、Skills、记忆、工作日志、TTS、上下文长度……桌面只有 1 页。
13. **网络审批面板**（沙盒内进程连外网时弹「目标 + 剩余秒数 + 放行/拒绝」）。
14. **常驻托盘 / 开机自启 / OneJev 自启动**。
15. **诊断落地**到 `logs/tui.log`（桌面只写 stderr）。

## 为什么这些没补

- 第 4、13 项要动 API/内核（事件里补推理增量、外网审批事件），属于跨 crate 改动，
  一夜之内乱改风险大于收益，留着单独排。
- 第 12 项是 24 个页面的机械劳动，`AgentService` 的接口基本齐（`runtime_snapshot`、`mcp_status`、
  `model_options`、`skills`、`reload_tool_switches`），一页一页接即可，但不适合赶在深夜堆。
- 第 1、2、3 项是终端渲染特供的表达（字符网格上的二维排版）；GUI 端更合理的方向是换成
  真·富文本与图片控件，而不是照搬字符画。

## 验证方式

```powershell
$env:CARGO_TARGET_DIR='G:\compile\cargo-target'
cd desktop
cargo build --message-format short
cargo test
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\chat.bmp chat
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\sessions.bmp sessions
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\settings.bmp settings
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\tasks.bmp tasks
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\approval.bmp chat --dialog
```

`OMNI_DEBUG_LAYOUT=1` 会把对话区高度、可见块区间与每块实测高度打到 stderr，
用来查「一屏取几块」这类排版问题。
