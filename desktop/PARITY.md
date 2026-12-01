# 桌面端 vs TUI 功能对照

初测于 2026-12-01 白天（当时结论：远未对齐），随后按 P0/P1/P2 补了两轮。下面是补完之后的实况。

## 规模

| | TUI | 桌面 |
| --- | --- | --- |
| 源码 | 52,024 行（`src/`） | 5,400 行（18 个文件） |
| 斜杠命令 | 20 个 + `/skill:<名>` | 25 条可用 |
| 设置页 | 24 页 | 8 个拼装栏 + 25 个配置段（覆盖全部纯配置页） |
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

## 第四轮补齐（跨 crate）：24 页设置与两条命令）

| 能力 | 实现位置 |
| --- | --- |
| 通用配置读写（所有纯配置页） | `omnicrawl-config::core::settings::{load_settings_snapshot, save_setting_leaf}`：整份 `config.toml` 按段摊平，按「段 + 点分键」写单个叶子，类型漂移直接拒；`[subagents]` 走独立文件那条写回路径 |
| 配置快照与写回接口 | `AgentService::settings_sections()`（凭据脱敏成 `******`，脱敏值写回被拒）/ `set_setting_leaf()`（`[tools]` 写后即时重建工具表） |
| 设置页配置栏（25 段） | `views.rs::config_pane` + `configview.rs`：布尔点一下即翻，其余类型点「改」后在顶部输入框编辑；段名与顺序在 `configview::SECTIONS` |
| 沙盒状态 | `AgentService::sandbox_status()`：配置意图 + 可写/可读/网络名单，`/sandbox` 跳到配置栏并显示这一行 |
| `/sandbox` | 打开 `设置 · 配置·沙盒`，`enabled` / `mode` / `net.policy` 三行即时落盘 |
| `/review [范围]` | `service/review.rs::start_review()`：`subagent.run` 派生评审子代理 → `format_review_report` → `session.append` 注入上下文；前置检查（非 git / 无改动 / 无提交）先说人话，不起必然失败的回合 |
| 自检加强 | `--probe` 追加三条真实读路径：配置段行数、沙盒状态、评审前置检查 |

## 第五轮补齐（桌面端自造）：图片预览与「路径即附件」

| 能力 | 实现位置 |
| --- | --- |
| 工具卡图片预览 | `attach::preview()`：`image` 解码 → 等比缩略 → `ui.image(&Bitmap)`；cpui 没有图片控件，缩略、封顶、失败兜底都在这一层手搓。工具卡从参数与输出里捞真实存在的图片路径，最多画两张 |
| 图片解码缓存 | `attach::bitmap()`：按 `(路径, 上限)` 缓存 `Bitmap`（内部 `Arc`，取出来画只加引用计数），64 条封顶；文件 > 24 MB 不解码 |
| 拖入文件成附件 | `Ui::dropped_files()` 每帧清空，`Desktop` 每帧收一次，落到 `attach: Vec<Attachment>`（编号 `#n`、按扩展名分类、带大小与图片尺寸） |
| 粘贴识别 | `attach::parse_path()`：整段文本（去引号/尖括号/`file://` 前缀）能落到真实文件上，就转成附件并从输入框清走；混在句子里的路径不猜 |
| 附件条 | `chatview::composer`：`#n 图片 · demo.png · 4 KB · 480×280` + 「预览 / 收起 / 复制路径 / 移除」，删除后编号自动连号 |
| 拖选复制 | cpui 有 `Ui::copy_text()`（写系统剪贴板），附件条与工具卡预览都挂了「复制路径」，复制的是完整路径+文件名 |
| 图例随消息发出 | `Desktop::submit()`：正文保持原样，附件追加 `\n#1 = C:\...` 图例；命令不吃图例（`/review src` 不能被路径串味） |
| 出图入口 | `--attach <文件>`：给 `--snapshot chat` 挂一个附件，截图里能直接看预览链路 |

## 第六轮补齐（跨 crate）：托盘、开机自启、OneJev 自启动

| 能力 | 实现位置 |
| --- | --- |
| 系统托盘 | `tray.rs`：后台线程自建隐藏窗口挂 `Shell_NotifyIconW`，左键显隐、右键菜单（显示 / 隐藏 / 退出）。cpui 不给窗口句柄，主窗口靠「进程号 + 标题」枚举找到 |
| 关闭即入托盘 | `App::close_requested` → `tray::close_allowed`：托盘在就 `ShowWindow(SW_HIDE)` 并留住窗口；托盘没挂上就按老规矩关。真正退出走托盘菜单「退出」或 `Ctrl+Q` |
| 开机自启 | `autostart.rs`：写 `HKCU\...\CurrentVersion\Run` 的 `OmniCrawl Desktop`，命令行带 `--minimized`；写完立刻回读，界面显示的是注册表现状 |
| 自启进托盘 | `--minimized`：第一帧把窗口藏起来（cpui 没有「以隐藏状态建窗」的开关，首帧隐藏会闪一下） |
| 托盘/自启开关位 | 设置页「诊断」栏的「系统集成」块：托盘状态、自启开/关、自部署现状、启动日志、「立即准备外部服务」 |
| 外部服务自启动 | `omnicrawl-api::service::bootstrap`：决策接口（`omnicrawl-decision`）、抓取接口（`omnicrawl-fetch`）、OneJev 自部署（`omnicrawl-onejev`）三条各准备一次，`AgentService::autostart_services()` / `onejev_status()` 对外。口径与 TUI 的 `autostart_*` 一致：已在跑就复用，多实例共用一份 |
| 自启时机 | 内核握手后自动跑一次（`Update::Ready` → `Command::BootServices`），结果进对话流与诊断页；`--probe` 也走这条，自检能看见自部署现状 |
| 自检入口 | `--tray-selftest`（真挂一次图标再摘，退出码 0 表示挂上）、`--autostart-selftest`（读 → 写 → 回读 → 还原） |

## 第七轮补齐：托盘的富交互

| 能力 | 实现位置 |
| --- | --- |
| 自绘图标 | `tray/icon.rs`：32×32 RGBA 自己算（圆角深底 + 环 + 中心点，每像素 3×3 超采样），`CreateDIBSection` 写像素 → `CreateIconIndirect` 成 `HICON`，`NIM_MODIFY | NIF_ICON` 推给通知区。窗口图标用同一份像素（`Options::icon`） |
| 三种状态 | 空闲青色满环 / 生成中带尾巴的扫掠弧（1.4 秒一圈，18 格）/ 有事等你琥珀满环。`tray::set_state` 同状态同格直接返回，不白造句柄 |
| 悬停提示 | `NIF_TIP`：`就绪` / `生成中 · 排队 N 条` / `有新结果`；内容不变不发。`set_tip` 内部比对 |
| 气泡通知 | `NIM_MODIFY | NIF_INFO` + `szInfo/szInfoTitle/dwInfoFlags`：回合结束（用时 + tokens）、出错、审批待确认（`NIIF_WARNING`）、被要求回答、启动期外部服务结果；只在窗口藏着时冒 |
| 右键菜单直达 | 菜单加「新建会话 / 停止当前回合」，显隐两项与「停止」按现状灰度，`SetMenuDefaultItem` 把「显示」标成默认 |
| 菜单 → 界面 | 托盘线程改不了界面状态：动作进 `PENDING` 队列，用界面登记的 `Waker` 踢一帧，`Desktop::apply_tray_actions` 换成 `Command::NewSession` / `Command::Cancel` |
| 定时叫醒 | `tray::pulse(80)`：生成中排一次 80ms 后的唤醒（同一时刻只排一个），图标才转得起来；不用整页空转重绘 |
| 首次缩托盘提示 | `close_requested` 第一次藏窗口时冒一句「已缩到托盘」，之后不再打扰 |
| 图标预览 | `--tray-icon <png>`：五种状态 6× 放大拼一张，肉眼验配色/锯齿 |
| 自检 | `--tray-selftest` 刷四种状态 + 一条气泡，逐条打印 `NIM_MODIFY` 返回值；单测覆盖相位变化、配色区分、四角透明、菜单队列顺序 |
## 仍然缺（TUI 有、桌面没有）

### 表达力

1. **LaTeX 二维排版**：桌面认 `$...$` 与 `$$...$$`，但只做「等宽 + 强调色 + 单独成块」，
   不画分式、根号、矩阵。要渲染成排版图得接一个数学排版器再画到画布上。

### 输入与编辑

2. **长文本粘贴折叠**：cpui 的输入框只把粘贴当普通文本落下，界面上拿不到「这是一次粘贴」
   这个事实，所以没法像 TUI 那样折成 `[ 粘贴 #2 · 1.2k 字 ]`；现在只有「整段是路径」这一种
   粘贴会被识别。
3. **剪贴板图片直接落盘**：cpui 只有写剪贴板（`copy_text`），没有读剪贴板。粘贴图片只能
   先存成文件再把路径粘进来。
4. **图片随消息上传给模型**：IPC 的 `turn.submit` 有 `images` 字段，但 `AgentService::start_run`
   只收文本；要让图片走视觉通道得先把这层参数打通（当前一律按路径交给工具读）。

### 会话、工作区与子代理

5. **子代理独立窗口**（TUI 用 `CREATE_NEW_CONSOLE` 拉一个跟随窗口）；桌面是一个「任务」页。

### 设置与系统集成

6. **结构化表单页**（模型管理、向量模型、决策模型、渠道与 TTS 渠道增删改）：这些不是
   `config.toml` 的键值，而是 `models.toml` / 决策模型清单里的对象，需要「列表 + 增删 +
   多字段编辑」，配置栏那种一格一改的形态装不下。目前只有「模型」栏能做切换。
7. **托盘进度环的数据源**：图标已经能画「按比例填的环」，但桌面还没有驱动它的东西——
   OneJev 的权重下载仍在 TUI 里，桌面这边只显示「权重已就绪 / 未下载」。所以忙的时候
   只能画不确定进度的扫掠弧，等桌面补上下载入口再接真进度。

## 为什么这些没补

- 第 1 项缺的是数学排版器，不是「接一下就有」。
- 第 2、3、4 项都卡在同一处：cpui 不暴露「粘贴事件」，也不给读剪贴板；图片上传则要先改
  服务端的 `start_run` 参数，属于契约变更，得单独一轮。
- 第 6 项不是「多写几页」的事：要先把这些清单文件抽象成可增删的实体接口，再配一套
  对象编辑界面；现在的通用配置栏刻意只做单叶子写入，硬塞会把类型校验冲垮。
- 第 7 项缺的是「谁来推进度」，不是画法：`tray::icon` 已经能画任意比例的环，缺的是桌面端
  的 OneJev 下载入口（要接 `omnicrawl_onejev::download_model` 的进度回调，再喂给托盘）。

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
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\cfg_sandbox.bmp settings:config:sandbox
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\cfg_llm.bmp settings:config:llm
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\attach.bmp chat --attach <某个图片路径>
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\diag.bmp settings:diagnostics
.\omnicrawl-desktop.exe --probe
.\omnicrawl-desktop.exe --tray-selftest
.\omnicrawl-desktop.exe --autostart-selftest
```

`--tall` 拍 1280×1400 的高图：一屏装得多，能看见平时滚出视野的上半段（思考块等）。

`settings:config:<段名>` 拍任意配置栏，段名即 `configview::SECTIONS` 里的键。

`--tray-selftest` 与 `--autostart-selftest` 是系统集成那两条的自检：前者真挂一次托盘图标
再摘掉（退出码 0 = 挂上），后者把注册表项读→写→回读→还原走一遍（不改用户原有设置）。

跨 crate 部分另有验证：
`cd rust; cargo test -p omnicrawl-api`（42 项）、`cargo test -p omnicrawl-config`（含配置叶子写入的三条用例）。
`--probe` 在握手之后还会走过配置段快照、沙盒状态、评审前置检查这三条真实读路径。

`OMNI_DEBUG_LAYOUT=1` 会把对话区高度、可见块区间与每块实测高度打到 stderr，
用来查「一屏取几块」这类排版问题。
