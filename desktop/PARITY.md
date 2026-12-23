# 桌面端 vs TUI 功能对照

初测于 2026-12-01 白天（当时结论：远未对齐），随后按 P0/P1/P2 补了两轮。下面是补完之后的实况。

## 规模

| | TUI | 桌面 |
| --- | --- | --- |
| 源码 | 52,024 行（`src/`） | 11,306 行（26 个文件，另有 `build.rs`） |
| 斜杠命令 | 20 个 + `/skill:<名>` | 25 条 + `/skill:<名>`（按工作区实际装载） |
| 设置页 | 24 页 | 10 个拼装栏 + 6 栏对象清单 + 25 个配置段 |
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
| 会话页：按工作区分组（最新在前），组内新建、切换、改名 | `views.rs::sessions` |
| 任务页：子代理任务 + 后台监控，可取消 | `views.rs::tasks` |
| 会话切换后的历史回放（尽力还原 user/assistant/tool） | `backend.rs::replay` |
| 底部遥测（token/s、工作区、版本） | `ui.rs::footer` |
| 离屏渲染验证（多视图、BMP） | `snapshot.rs`、`--snapshot` |

## 第二轮补齐

| 能力 | 实现位置 |
| --- | --- |
| 代码语法高亮（注释/字符串/数字/关键字） | `highlight.rs` + `render_md.rs::code_line` |
| 空会话欢迎页（内核装配期也直接显示，进度走侧栏状态） | `chatview.rs::welcome` |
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
| 模型切换 | `AgentService::switch_model(id)`（同网关沿用端点，配了渠道走渠道凭据；模型名自带 `/` 时按当前 Profile 归一，不当成 Profile 前缀）+ 设置页「模型」栏 |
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
| 附件条 | `chatview::composer`：`[ #n 图片 ]` / `[ #n PDF ]`（方括号 + 编号 + 类型，与 TUI 的 `[ #1 Image ]` 同形）+ 「预览 / 收起 / 复制路径 / 移除」，删除后编号自动连号 |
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
## 第八轮补齐：一次把剩下的做齐

| 能力 | 实现位置 |
| --- | --- |
| 剪贴板直读 | `clipboard.rs`：Win32 `OpenClipboard` + 「越具体越优先」取一种（`CF_HDROP` → `CF_DIB/V5` → `CF_UNICODETEXT`）。位图补 14 字节 BMP 头落成 PNG（`bmp_file` 纯函数，带单测），32 位 DIB 的 alpha 全 0 按不透明修正。`Ctrl+V` 里调 `read()`：文件/图片挂成附件，纯文本交回输入框 |
| 长文本粘贴折叠 | `app.rs`：超过 400 字折成 `[[粘贴 #2: 1200 字]]`，原文存 `pastes`，提交时 `expand_pastes` 按编号还原。因为输入框自己会落字，所以是「留几帧等它落完再替换」（`settle_paste`），不是拦粘贴事件 |
| 图片随消息上传 | `TurnRunner::submit_with_images` → `AgentService::start_run_with_images` → 桌面 `Command::Submit(text, images)`；附件的图片按 `TurnImageAttachment` 编码（png/jpeg/webp 原样，bmp/gif 转 PNG，>8 MB 只留路径）。排队消息也带着图片一起走 |
| 公式二维排版 | `math.rs`：自写 TeX 子集解析（`\frac` `\sqrt[n]` `^` `_` `\text` 希腊字母与运算符），先量后排再画——`Painter::measure` 量宽、`Painter::text` 按基线摆、线段画分式横线与根号。`$$...$$` 走它；多行环境退回源码 |
| 任务独立窗口 | 原先是「任务」页「独立窗口」按钮 → 另起本进程 `--tasks-window`（cpui 一进程一窗口）。**现在改成同窗口标签页**：`tabs.rs` + `TasksAction::Open`，每行「查看会话」开一格只读标签；`--tasks-window` 命令行入口保留排障用，界面不再有按钮 |
| 托盘进度环 | `tray/icon.rs` 加 `State::Progress`（环按比例点亮，2% 一格），`tray::set_progress(fraction)`；数据源是桌面自己的 OneJev 下载 |
| 权重下载入口 | `bootstrap::fetch_onejev_model` + `Command::FetchModel`：后台线程跑 `download_model`，后端每轮取 `ProgressHandle` 快照，变了才推 `Update::ModelProgress`。设置·诊断页有进度条，托盘图标同步画环 |
| 旧键回读 | `omnicrawl-config`：`[knowledge]` → `[worklog]` 改名后，新段没写开关时回落读旧段，老配置里显式关掉的不会被当成开启 |
| 自检 | `--clipboard-probe`（打印剪贴板里取到了什么）、`--fetch-selftest`（跑一遍下载路径）、`--tray-icon`（拼图现在含 5 帧进度环） |

## 第九轮补齐：把「仍然缺」清空

上一版列的三项（多行环境、行内二维公式、结构化表单页）这一轮一起做了，两处在 `desktop`，
一处在 `omnicrawl-config` + `omnicrawl-api`。

| 能力 | 实现位置 |
| --- | --- |
| 公式多行环境 | `math.rs`：`\begin{aligned│align│gathered│split}`、`matrix` 家族、`cases` 先按 `\\` 切行、`&` 切列再排；对齐环境右左交替、矩阵居中、`cases` 左对齐；括号／方括号／花括号／竖线都是自己画的线（字体里没有那么高的括号）。`is_typesettable` 改成「只认认识的环境」——认不出就整段退回源码 |
| 行内公式二维排版 | `render_md::inline` + `math::inline`：先把要排的公式量一遍，取「正文基线」与公式较高一侧定出这一行共用的基线；文字段用上内边距下沉、公式段画在自己的画布上，两边才坐得住。纯线性 `$a+b$` 仍走等宽着色，不为一行拆出好几个画布 |
| 对象清单接口 | `omnicrawl-config::entities`：字段表（`FieldSpec`）+ 读清单（`EntityRow`：值按字段顺序、凭据只回 `******`）+ `upsert`（改键=改名）/`remove`/`activate`，覆盖六份清单：模型库、渠道、向量、重排序、决策、TTS。凭据写回时还是 `******` 就沿用原值 |
| 对象清单端点 | `routes/settings.rs`：`GET/PUT /settings/entities/{集合}`、`DELETE /settings/entities/{集合}/{键}`、`POST …/activate`；服务层 `AgentService::entity_view / save_entity / delete_entity / activate_entity`（写操作同样过 `ensure_mutation_allowed`） |
| 对象栏界面 | `entityview.rs` + `SettingsTab::Entities`：一栏一份清单，点「改」在顶部开表单（布尔点开关、选项点标签、其余输入框、凭据提示已配置），「设为当前」「删」直接可用；「新建」按名字派生键，改键即改名 |
| 示例与出图 | `demo.rs::demo_entities`（渠道两条）+ `--dialog` 顺手打开表单，`settings:entities:<集合>` 直接可截 |
| 单测 | `omnicrawl-config`：字段表唯一性与选项非空、模型增改删（含改名）、TTS 切服务商与改字段、渠道写入后凭据脱敏且最后一条不许删 |



## 顺手修的三处视图问题（做上面那些界面时露出来的）

不是 TUI 有的功能，是这一轮把设置页加长、公式块加高之后暴露出来的：

| 问题 | 原因 | 处理 |
| --- | --- | --- |
| 设置页下半截看不到也点不到 | 根容器是普通列，cpui 里超出视窗的部分直接被裁，没有滚动条 | 换成 `ui.scroll().fill()`；标签两行 + 六栏对象清单 + 表单之后一屏本来也装不下 |
| 对话末尾那条被切掉一半 | 取一屏的预算只减了 8px，没算正文列上下各 20px 的内边距（还有顶部翻页按钮那一行） | 正文列改成 `justify_end`：跟随时整列压底，估算偏差只会切到最上面那块的头，末尾永远是完整的 |
| 翻页按钮会跟着正文被切 | 按钮原本是正文列的第一个孩子 | 挪到正文列外面，固定在视窗顶部；视窗高度改按外层容器算（拿 `.fill()` 的正文列自己算会和预算互相追着涨） |


## 交互体检：按钮 / 弹层 / 输入控件

按「每个按钮是否真有去处、每个二次界面是否能看全、每个输入控件样式是否说得过去」过了一遍。

**按钮与接口**：全仓 49 个按钮，逐个核过点击后的动作枚举；`SessionsAction / SettingsAction / TasksAction`
三个枚举都是穷尽 `match`，所以编译过就没有「点了没反应」的分支。后端侧 `Command` 的 40 余个变体
在 `backend.rs` 里也都有实现（`SetToolSwitch / SetPromptAppend / SetConfig / LoadEntity / SaveEntity /
DeleteEntity / ActivateEntity / FetchModel / BootServices …`），没有落到 `_ => 未实现` 的。

**这一轮改掉的问题**

| 问题 | 处理 |
| --- | --- |
| 对象行「删」一下就真删，会话页却要连点两次 | 改成两步：第一次变红底「确认删除」，第二次才发 `DeleteEntity`；切栏、刷新、开表单都会把待确认清掉 |
| 表单「保存」在十几个字段的最底下，要滚一段才点得到；提交中还能连点 | 保存/取消提到表头右侧，提交中按钮 `.loading(busy)` 转圈并挡住重复提交 |
| 工具开关、配置布尔、对象布尔都用「开启/关闭」按钮，和旁边的状态圆点对不上 | 统一换成 `ui.switch`：拨到哪边就是哪边的值，`changed()` 才写回，按钮文案不再有歧义 |
| 开机自启按钮写「关闭」，容易被读成「关掉这一行」 | 改成「取消自启 / 开启自启」，按钮说明的是按下去会发生什么 |
| 提示词附加段是单行输入框，写长了只看得到半句 | 换成 5 行 `textarea` |
| 配置行编辑提示「回车保存」，但根本没绑回车 | 绑上 `Key::Enter` 提交，文案改成「新值，回车或点保存」 |
| 凭据字段是普通输入框，掩码 `******` 明文摆在框里 | 换成 `.password().revealable()`：默认圆点，点眼睛才显形 |
| 模型栏说明写「点亮一个模型即切换」，实际要按「切换」 | 文案按真实交互改写 |
| `--dialog` 在设置页也拉起审批弹层，把对象表单整块盖住 | 演示弹层只在对话页开；对象栏加 `--dialog` 时只开表单，并把首行按成「确认删除」供核对样式 |

**弹层核对**：审批（工具执行）、沙盒联网、提问三类都走 `ui.dialog`，cpui 的模态面板自带滚动，
超长 diff 预览与长选项列表不会被裁；三个弹层的按钮都右对齐、主操作是 primary，拒绝是普通按钮。
沙盒联网那条没有取消键——它的语义就是「不放行就一直等」，Esc 关掉下一帧会重新弹出。

**输入区**：底部会话输入框的外框是自绘的（底色 + 1px 描边 + 半径 22px），编辑仍由 cpui 的
`ui.textarea`（3 行多行文本框）承担：外框内边距留 0，让组件那圈 6px 圆角的细边与外框重合，
组件多出来的下边框再用一条 1px 底色盖掉，看着就是无边框输入区（cpui 0.1 没有给单个输入框
去掉外框的公开接口）。底行左边是键位提示、右边是发送圆钮，圆钮生成中换成停止。排队提示与
附件行仍在输入框上方，命令候选菜单仍在下方展开。


## 还剩的边界（不是功能缺口）

- **认不出的 TeX 环境仍退回源码**：`array`、`tikz`、自定义宏这些没进子集；`Vmatrix` 的双竖线
  画成单竖线。判定在 `math::is_typesettable`，退的是「难看」，不是「吞字」。
- **行内公式不分行**：固定 15px，超长会顺着正文折行（`$...$` 里不含换行时不会自己断）；
  表格单元格里的公式仍按源码贴出。
- **对象栏一次存一条**：没有字段级差异与撤销；`models.toml` 的 `tags`、`provider_options`
  这类自由表不渲染（改别的字段时原样保留）。
- **TTS 是固定的三家**：只能改参数与「当前用哪家」，不能新增第四家——与 TUI 同构。

## 配色、外观与 Markdown 体检

这一轮把「白底白字 / 黑底黑字」「主题切不切得动」「Markdown 画没画对」「图标是哪一张」
四件事逐项过了一遍。

**文字与底色**：全仓没有硬编码颜色（只有图标像素自己算 RGB），一律从 `ui.theme()` 取，
所以不存在「某处写死了白字」的洞。真正的隐患是**语义色当文字用**：`success` / `warning`
在浅色主题下放在白底只有 2.6–3.3:1，缩到 12px 会发飘，看上去像「快看不见了」。新增
`ink.rs`（WCAG 相对亮度 + 对比度 + 往 `foreground` 压到 4.5:1），把这些位置统一过一遍：

| 位置 | 底色 | 处理 |
| --- | --- | --- |
| 代码块语法高亮（字符串/数字/关键字/注释） | `theme.muted` | `highlight::color` 内部过 `ink::on` |
| 工具卡状态「完成 / 失败」 | `theme.muted` | 同上 |
| diff 的 `+N / -N` 与 `+ / -` 行 | `theme.background` | 同上 |
| 「出错了」标题 | `danger.alpha(0.1)` | 先合成底色，再压对比度 |
| 顶部错误条 | `danger.alpha(0.12)` | 同上 |
| 侧栏任务勾（`▣`） | `theme.surface` | 同上 |

**主题切换**：cpui 自带深浅两套主题，默认 `Appearance::System`，跟着 Windows 走
（`WM_SETTINGCHANGE` → `system_dark` 重解析，还会做一次 0.12s 的淡入）。原来界面里没有
入口，这一轮在设置页加了「外观」一行：跟随系统 / 浅色 / 深色，走 `Ui::set_appearance`；
只在真的换档时才写回，避免每帧重置主题动画。快照加了 `--light`，深浅两版并排看。

**Markdown 的四处真错**（都在 `markdown.rs`，都用单测钉住了）：

| 症状 | 原因 | 处理 |
| --- | --- | --- |
| 有序列表被并成一句话：`1.准备环境2.跑测试3.收尾` | `ordered()` 先剥空格再剥点，`1. 文本` 永远匹配不上，整段退化成段落 | 顺序改成「先点、再空格」，并把缩进层数一起带出来 |
| `*斜体*`、`~~删除~~`、`![图](a.png)` 把标记原样显示 | 只处理了成对的 `**` / `__` | 改成「先找成对强调符再剥」，图片/链接只留可读文字；`2 * 3` 这种被空格夹住的乘号不动 |
| 任务项显示成 `- [x] 做完了` | 没有认 `[ ] / [x]` | 换成 `▣ / ▢`（与侧栏同一套字形） |
| 子列表与父列表平齐 | 判读时先 `trim()`，缩进被抹掉 | 用原始行判读，缩进按两格一层 |

另外补了两处排版：块之间按类型给上内边距（标题 12/8、正文与列表 4、围栏块 8），
`#` 用 `title`、`##` 用 `heading`、`###` 及以下用粗体正文，标题层级不再挤成一片。

**图标**：托盘与任务栏一直是自绘像素，但 **exe 文件本身没有图标资源**——资源管理器、
桌面快捷方式显示的是系统默认空白图。这一轮补上：`--icon-ico` 落一份九档 `.ico`
（每档重画，不缩放），`build.rs` 用 SDK 的 `rc.exe` 编进 `RT_GROUP_ICON` 与
`VERSIONINFO`；窗口图标也从 32 改成 256 一份给系统缩。`.rc` 是 UTF-8，必须写
`#pragma code_page(65001)`，否则中文「文件说明」会让 `rc.exe` 直接报 `RC2133`。


- 没重写 TeX：只补 `\\` / `&` 两条切分规则加一套网格量排（列宽取各行最大、行按基线堆叠），
  复杂环境一律退回源码，省得排出一个「看起来对、其实错位」的公式。
- 行内混排只对「含二维构造」的公式开画布：每个公式一个 canvas，数量一多行距就散，纯线性
  的 `$a+b$` 交给等宽反而更稳。
- 表单页用「字段表 + 字符串值」的通用形态：界面不写死任何字段，代价是数字/布尔也要过一次
  字符串解析，好处是六份清单共用一套表单、一套校验、一套错误文案。

## 推理强度补齐六档

| 问题 | 原因 | 处理 |
| --- | --- | --- |
| 设置页与 `/effort` 最高只到 `high` | 两处档位都是手写的 `low / medium / high`，比内核的 `VALID_REASONING_EFFORTS` 少了 `xhigh` / `max` | 面板按 `EFFORT_LEVELS` 补齐六档（关闭 / 低 / 中 / 高 / 超高 / 最大，文案同 TUI 设置页），`/effort none / low / medium / high / xhigh / max` 同步放开；`disabled` / 空串在面板上折到「关闭」，否则一整排一个都不点亮 |
| 选完档位切走再切回来就跳回旧档 | `SetEffort` 只下发内核、不写盘，而 `reasoning_effort()` 是从 `config.toml` 读的 | 按 TUI `/reasoning` 的顺序走：先下发内核，成功再写 `config.toml`；两边都做完后回读一次设置，界面那排档位与磁盘/运行期同源 |

折算走 `omnicrawl_config::models::llm::normalize_reasoning_effort`，别名表只在配置域维护
一份；桌面这边的 `effort_level()` 只负责把折算结果对到六个候选上，单测钉住六档与
`X-High` / `maximum` / `disabled` / 空串的落点。

写盘失败（例如 `config.toml` 只读）只回一句「已临时设为 …，但写入 config.toml 失败」，
不假装设置成功——与 TUI 同一套文案口径。

## 组件化体检：把「自己搭的控件」换回 cpui 的

判断标准只有一条：**这个位置表达的是一件事，还是一次选择。**

- 一次动作 → `button`（`primary` 只给「这一步要干什么」：发送、保存、允许、新建）。
- 一次选择 → 必须有选中态，且由组件自己维护：页签 `tabs`、少量并排 `toggle_group`、
  从一组里挑 `select` / `combobox`、互斥的「哪一个是当前」用 `radio`、布尔状态用 `switch`。

按这条线走了一遍，换掉的东西都在下面（都截图核对过深浅两版）：

| 原来 | 现在 | 为什么算问题 |
| --- | --- | --- |
| 侧栏四个 `button().primary()` 当导航 | `sidebar_item`（自带悬停底纹与焦点环） | 主按钮是「做一件事」，导航是「换一页」，两者底色一模一样会误读 |
| 设置页 39 个互斥按钮铺四行（8 栏 + 6 份对象 + 25 段配置） | 两行 `tabs` + 一个 `combobox`（能打字筛配置段） | 一整面按钮墙，且选中态靠 `primary` 蹭，滚动两屏才找得到「诊断」 |
| 会话/模型/项目/对象清单的 `●/○` + 「切换」按钮 | `radio` | 同一个意思写了两遍；`●/○` 是字体字符，换字体就歪 |
| 「当前」靠 `●/○` 之外再写一个「当前」字 | 只留 radio 的实心圆 | 同上，冗余 |
| 外观三选一用互斥按钮 | `select` | cpui 自己的文档例子就是用 `select` 选外观 |
| 审批模式 / 推理强度用互斥按钮 | `toggle_group().small()` | 档位少（3 档 / 6 档）、要一直看得见当前档；六档并排约 200px，设置页装得下 |
| 「开启自启 / 取消自启」按钮 | `switch` | 按钮只说得清动作，说不清现在是什么状态 |
| 对象表单的 120px 标签列 + 手写提示行 | `form` + `field().description()` | 标签宽度按最长的那一行自动对齐，点标签能聚焦，提示语挂在控件下面 |
| 选项字段是「一排按钮」 | `select` | 选项一多就横向溢出表单 |
| 报错红字（`ink::on` 压对比度） | `alert().danger()` | 底色/边框/图标/可读字色都在组件里，不用每处再算一遍 |
| 工具卡「准备中/执行中/完成/失败」彩色小字 | `badge().tone(...)` | 状态是标签不是正文，色阶由 `Tone` 给 |
| 命令候选「按钮 + 旁白」 | `menu_item().description().icon()` | 菜单行本来就该是「名字 + 一行说明」，还有悬停与方向键 |
| 侧栏任务清单 `▣/▢` | `icon(SquareCheck / Circle)` | 手打符号依赖字体覆盖，换字号就错位 |
| 附件行的「预览/复制路径/移除」三个文字按钮 | `button().ghost().icon_only().tooltip()` | 三个词把文件名挤成省略号；图标按钮宽度固定，提示挂在 tooltip |
| 「↓ 回到最新 / ↑ 更早的 N 块」 | `button().icon(ChevronDown / ChevronUp)` | 箭头靠字体画，基线不跟按钮文字对齐 |
| Markdown 表格（补空格对齐的等宽文本） | `table` + `TableColumn` | 中文按两格算的近似一旦遇到混排就错列；真表格还有列头与行分隔 |
| Markdown 任务项 `▣/▢` | `icon(SquareCheck / Circle)` | 同上 |
| 欢迎页/启动页「块字 logo + 说明 + 键位提示」自己排 | 图标瓦片那套 `empty()` 用不上：它的内栏 `max_w(400)` 装不下 93 列的块字，改为 `logo::draw` + 自排的列 |
| 键位提示「Ctrl+Enter」纯文本 | `kbd` | 键帽是组件，深浅两版都有底色 |
| 页脚分隔用了 `*` | `·` | 那不是符号问题，是打错了：`38 t/s * D:\…` 看着像乘法 |

**仍然自己搭的部分**（不是漏，是这两类东西 cpui 不提供「控件」，只提供「盒子」）：

- 底纹盒：工具卡、引用块、代码块、用户气泡、`text_box` —— `ui.container(Style…)` 就是
  cpui 给的定制盒子接口，配色全取 `theme`，深浅两版都跟着走。
- 内容物：diff 的 `+/-` 与 `+N/-N`、语法高亮的 token —— 它们是正文内容不是控件，
  颜色过 `ink::on` 保证在各自底色上够读（见上一节）。

改完的连带影响：`SettingsData.tab` 只读给内容栏用，页签/下拉改的是本地副本，动作回到
`app` 后才落到 `tab` 上——否则会出现「新标题 + 旧数据」的一帧。

## 产品化：把内核装进桌面端（跨 crate）

到上一轮为止，桌面端仍然只是「宿主的另一张脸」：`AgentService` 内部按路径拉起
`omnicrawl.exe`，发布时得把两个 exe 摆在一起，还得指望 `PATH` 或同目录能找到内核。这一轮把它
改成单文件产品——内核编进同一份二进制，靠一对进程内管道通信。

改动分三层，每层只动「内核从哪来」这一件事，回合循环、协议、工具表一概不动：

| crate | 改动 |
| --- | --- |
| `omnicrawl-cli` | 加 `src/lib.rs`（`[lib] name = "omnicrawl_kernel"`），把 15 个 `mod` 从 `main.rs` 挪过去；`run_stdio()` 拆成 `run_stdio()`（薄壳）+ `run_streams(reader, writer, notice)`；`spawn_reader` 收一个读端；`main.rs` 只剩参数解析 |
| `omnicrawl-api` | 新增 `KernelLaunch`（`Arc<dyn Fn(sink) -> Result<KernelClient, String>>`）与 `ServiceOptions::kernel_launch`；`KernelSpawn.program: PathBuf` 换成 `launch`；`AgentService::spawn` 内部自造「按路径拉进程」的工厂，新入口 `spawn_embedded(options)` 用调用方给的工厂，两者共用 `start()` |
| `desktop` | `backend::embedded_kernel()`：两条 `std::io::pipe()` + 一个名为 `kernel` 的线程跑 `run_streams`，宿主侧 `KernelClient::from_streams`；`kernel_source()` 决定内嵌还是外置（`OMNICRAWL_KERNEL`）；`Cargo.toml` 加 `omnicrawl-kernel = { package = "omnicrawl-cli", … }` |

三处最容易踩的地方：

1. **会话 ID 本来只经 stderr 报出**。子进程模式下 api 用 `spawn_with_stderr` 抓
   `[kernel] 会话已就绪：<id>`；进程内没有「子进程 stderr」这回事。所以内核多了一条
   `Notice` 回调（`Conn::notice`），进程模式的实现就是 `eprintln!`（行为不变），嵌入模式由宿主
   接住再转给 api 的同一个 `parse_session_ready`。启动横幅也走这条路，控制台里一行不少。
2. **重起内核有两处**：`AgentService::start` 与 `service/sessions.rs::switch_session`。后者原来直接
   `KernelClient::spawn_with_stderr(&spawner.program, …)`，现在改成 `(spawner.launch)(sink)`，
   否则「切换会话 / 换工作区」在嵌入模式下会悄悄退回找 exe。`--kernel-selftest` 就是钉这条：
   连建两次会话，每次都要新起一个内核线程。
3. **`std::io::pipe()` 先给读端再给写端**（`(PipeReader, PipeWriter)`）。第一次写反了，编译器直接
   指出 `PipeWriter: Read` 不成立——这类错按类型走比按记忆走快。

内嵌的副作用与取舍：内核日志以前落在子进程 stderr（api 的泵收走），现在写的是桌面进程自己的
stderr，GUI 启动时等于丢掉，所以 `notice` 里额外补一份到 `logs/desktop.log`；进程内省掉一次
进程创建与两跳管道继承，启动快一截，exe 体积则要装下整个内核（这是产品化的代价，换来的是
「一个文件能用」）。外置路径保留为 `OMNICRAWL_KERNEL=external`（或直接写内核 exe 路径），
它是「内核坏了还是接线坏了」最快的二分手段。

## cpui 的坑（踩过，记下来）

1. **`Style::overflow_hidden()` 会把容器压扁**：多行文本套上它只剩一行。代码块、diff 预览、
   设置页文本框都因此去掉该样式，改用「只取前 N 行」控制长度。
2. **没有富文本 span / inline run**：一行只能一种颜色。所以语法高亮只能把一行切成若干短
   `ui.text` 用 `ui.row().gap(0)` 拼起来，字距靠 `gap(0)` 才正常。
3. **`Key` 枚举没有字母变体**（无 `Key::Z`），字母组合键用 `Shortcut::new('z').ctrl()`。
4. **界面等宽字体缺方块字字形**：HarmonyOS Sans SC 没有 `▒`（U+2592），缺字回退到雅黑后
   字宽一变，ASCII 艺术字会被拉歪。所以块字 logo 单独走一个等宽栈（Cascadia Mono /
   Consolas，方块与空格同宽），见 `logo.rs`；另外多行文本的行距是 `max(字号 × 1.5, 行高)`，
   块字要**一行一个文本节点**摆进 `gap(0)` 的列里才拼得上。
5. **`table` 每行的格子数必须等于列数**：少一个不会补齐，debug 下直接
   `debug_assert_eq!` 断言崩掉。Markdown 表格因此先把列数取成「表头与各行里最宽的一行」，
   短行补空串。
6. **`select` 的当前值不在选项里就显示空白**（没有占位符），`combobox` 才有
   `placeholder`。所以「可能不属于这一组」的选择用 `combobox`，页签用 `tabs`
   （不属于本组就是不点亮，不会留一块空白）。
7. **`empty().children()` 里的东西是横排的**：那是「动作区」，`children` 只塞一行。
   要竖排就把一个 `column` 当唯一子项放进去。
8. **`toggle_group` 按已选中的那一项会把它松开**（`Option` 变 `None`）：被 `None`
   当成「没点」，界面继续按旧值画，不会出现「一个都没选」的档位。
9. **`radio` 的标签文字既不换行也不截断**：长标题会一直顶到右边的按钮上，套一层
   `max_w` / `w` 的容器也压不住（文字按自然宽度量）。所以单选行的写法是「圆点交给
   `radio`（标签传空串），标题自己画一份 `.truncate()`」，见 `views::pick`。
10. **`key_pressed` 只是「查」，挡不住 textarea 读键**：编辑器自己遍历 `input.keys` 挪光标
   （↑↓ 是上一行 / 下一行），`claim_keys` 只影响后来问 `key_pressed` 的人。所以浮层要把键
   真正收走，得从这一帧的输入里删掉——用 `Ui::take_key`（0.2.0 起上游收编；命令候选菜单
   用它收 ↑↓，见 `chatview::composer` 与 `tests/cpui_patches.rs`）。

## 斜杠命令两处修复（2026-12-03）

| 问题 | 原因 | 改法 |
| --- | --- | --- |
| 菜单里没有 `/skill:<名>` | 候选只从 `commands::LIST` 来，Skill 是运行时扫描出来的，桌面端只在设置页读它 | `commands::palette(prefix, skills)`：注册表命令在前，工作区 Skill 以 `/skill:<名>`（描述取自 Skill 自己的 description）接在后面；`Ready` 时补一条 `Command::LoadSkills` |
| 打不出 `/skill:`（落到「未知命令」） | `submit` 把一切 `/` 开头的都交给 `run_command`，而注册表里没有运行期 Skill | `commands::is_skill_command` 放行：`/skill:<名> [任务]` 照常当一轮对话发出去，由内核的 `TurnRunner` 在提交前装技能正文（与 TUI 同一条路） |
| 候选 ↑↓ 时输入框光标也跟着动 | 菜单读键调整高亮，但 textarea 同一帧也读 `input.keys` 挪光标 | `Ui::take_key` 把 ↑↓ 从这一帧的输入里摘掉（只在菜单开着时；关着仍归输入框） |

另外：`/skill:` 这一轮算普通对话，附件图例照挂（`/review src` 那种命令才不吃图例）。

## 输入区对齐 Codex 客户端（第十轮）

照 openai/codex 的 bottom pane 重排了输入区：候选 popup 贴着输入框上沿，输入框随内容
长高，附件做成芯片排成可换行的流。发送键与字数收进输入框自己的底行（框内右下角的
灰色圆角方钮），空闲状态下框里不再重复写「Enter 发送」那行键位提示——占位文字已经
交代了 `/` 命令与拖入附件。

| 能力 | 实现位置 |
| --- | --- |
| 输入框 2–10 行自动长高（中文按 2 格估折行） | `chatview.rs::composer_rows` |
| 命令候选浮在框上方、`↑↓` 移动、`Enter` 补全、`Esc` 关闭 | `chatview.rs::composer` + `PaletteState` |
| 补全吃掉的 Enter 不再触发发送 | `app.rs::enter_submit`（`PaletteState::ate_enter`） |
| 输入框里已是同一条命令时，`Enter` 直接发送／执行（不再做同名补全） | `chatview.rs::is_same_command` |
| 补全后补的那个空格不算「输入变了」，候选不会立刻又摊开 | `chatview.rs::input_changed` |
| Esc：先关候选 → 再取消回合 → 再回对话页 | `app.rs::shortcuts` |
| 附件芯片（可换行，带预览 / 移除） | `chatview.rs::composer`（`flow`） |
| 框内底行：菜单 / 生成中才给键位提示，右侧字数 | `chatview.rs::composer` |
| 灰色圆角方发送键（30×30），生成中换红色停止 | `ui.rs::send_button` |
| 排队压成一行（条数 + 第一条） | `chatview.rs::composer` |

没搬的三样，都是 cpui 的输入框不暴露接口：`@` 文件引用（要文件索引）、Tab 补全
（与焦点遍历抢键）、`Ctrl+R` 反向历史搜索（要接管输入框的搜索态）。

## 会话流对齐 DeepSeek Harness（第十一轮）

> 本轮的正文渲染已被第十四轮取代：正文不再进定高滚动框，`facet_of` / `summary_of` /
> `body_cap` / `thinking_body_height` 这些符号也随之删掉，保留下表只作为「单行步骤」
> 这一层的来路。

照 DSH 的会话区把「工具调用 / 思考」从卡片改成单行步骤流：一步一行灰字
「图标 · 类别 · 参数摘要」，右侧只留状态、改动量与折叠箭头；点整行展开参数、diff 与输出。
原来的浅底圆角卡片、`badge`、`收起 / 详情` 按钮全部去掉——用户明确排斥卡片式，
长会话里一叠卡片也挡住了「这一步做了什么」的主线。

| 能力 | 实现位置 |
| --- | --- |
| 单行步骤：图标 + 中文类别 + `·` + 参数摘要 + 折叠箭头 | `toolcard.rs::step_row` |
| 工具名 → 类别 + cpui 原生 `IconName` | `toolcard.rs::facet_of` |
| 参数摘要按工具挑关键字段（命令 / 路径 / 查询 / URL…） | `toolcard.rs::summary_of` |
| 状态：准备中 / 执行中 / 失败；成功不占字 | `toolcard.rs::tool_row` 行尾 |
| 改动量 +N −N（零不写，按底色压过对比度） | `toolcard.rs::tool_row`（`ink::on`） |
| 展开：无边框缩进块，定高滚动框；普通工具只露最新五行、框内往回滚，编辑类的改动预览露十行；不溢出按内容收高 | `toolcard.rs::tool_row`、`body_cap` |
| 思考段：一行「思考 · 第一句」，默认展开、只露最新五行，框内往回滚看以前的推理 | `toolcard.rs::thinking_row`、`thinking_body_height` |
| 默认展开、点行切换（工具卡与思考段都摊开，正文框定高不撑高会话） | `chat.rs`（`Tool::expanded` / `Block::expanded`、`toggle_block`） |
| 块高估算跟着改（步骤行 22，展开 = 步骤行 + 正文框 + 预览） | `chat.rs::estimate_tool` → `toolcard.rs::expanded_height` |
| 切换展开态时当场把该块高度换成新状态的估算值（下一帧一帧到位，不抖） | `chat.rs::toggle_block`、`chat::tests::toggle_reaches_final_layout_in_one_frame` |
| 估高与实测必须同源（正文框高度、预览框高度都由画的那一方给） | `toolcard.rs::body_height` / `expanded_height`、`attach.rs::preview_height` |

图标映射（全部 cpui 原生，无图片资源）：`bash`→Terminal、`read`→FileText、
`read_image`→FileImage、`write_file`→FilePlus、`edit_file`→Edit、`glob/find`→Folder、
`grep`→Regex、`web_search`→Globe、`web_fetch`→Download、`subagent_*`→Users、
`skill`→Sparkle、`memory_*`→Database、`worklog_*`→History、`monitor`→Timer、
`screenshot`→Camera、`ask_user`→MessageCircle、`todo_*`→ClipboardCheck、其余→Wrench。

没搬的两样：DSH 右侧的 `Turn / Step` 轨迹面板（要拆回合与步骤的独立数据），
以及结果里的「Payload / Result / Schema / Timing」分页（本项目的工具结果只有
参数与输出两段）。图片预览从「常驻卡片」改成「展开才画」，收起的一行不该被预览撑高。

样张：`--snapshot ... chat --height=1500`（工具卡默认展开，一张图就能验收单行摘要与摊开的
diff / 输出正文），`--light` 出一版浅色，深/浅两份对着看对比度。

正文框「钉在末尾」用的是 `Container::stick_to_end`（0.2.0 起上游收编，原先地补丁是
`Ui::scroll_end` / `Container::follow_end`）：滚动框开在最新内容上、跟着长，滚轮往回翻就
停在原处，滚回末尾又接着跟。回归用例在 `tests/cpui_patches.rs`。

（第十四轮把正文框整个换掉了：正文铺进消息流、按 TUI 折叠，见下一节。）

## 工具调用展示对齐 TUI（第十四轮）

三件事一起爆出来的：`Edit_file` 的改动预览只剩一坨转义 JSON、普通工具的输出看不全、
滚轮往回翻的下一帧又被拽回末尾。前两个是渲染口径，第三个是补丁里的状态没落盘。

根因有两条，都在「看不到全部内容」上：

1. diff 只认 `old_string` / `new_string`，而内核的 `Edit_file` 收的是 `old_text` / `new_text`。
   真机上 `for_tool` 永远取不到新旧文本，整张卡退化成「参数 JSON + 输出」，再被
   `DIFF_BODY_ROWS = 10` 的定高框切掉大半。
2. 早先本地补丁的 `follow_end` 把 `pinned` 写在 `scroll_area` 的**局部** `state` 上，没写回 `ctx.scroll`。
   于是每一帧都认为「这是新框」，把 `follow` 重新打开，滚轮翻上去后下一帧又算回末尾——
   也就是「一滚就跳回最新五行」。新版已改用上游的 `stick_to_end`。

改法：正文不再有自己的滚动框，一律铺进消息流，折叠规则照 TUI 的
`ui/fullscreen/rendering/tool_diff.rs`。

| 能力 | 实现位置 |
| --- | --- |
| 标题一行：状态色图标 + 正式工具名 + 参数上下文 + `+N −N` + `· ✓ 成功` | `toolcard.rs::step_row` / `tool_row` |
| 正式工具名（`Edit_file` / `bash` / `read`…，MCP 保留命名空间） | `toolcard.rs::display_name` |
| 参数上下文按工具挑：命令全文、路径 + 行号、检索目标、任务描述… | `toolcard.rs::title_context` |
| 状态：成功 / 失败 / 调用中（参数还在流里也是「调用中」） | `toolcard.rs::status_of` |
| 改文件：`@@ snippet @@` + 旁注行号 diff（真实文件行号，从结果里的上下文块推）+ `结果：替换 N 处` | `toolcard.rs::file_change_rows`、`diff.rs::edit_start_line` |
| 写文件：`@@ rewrite / append · showing new content only @@` + 带行号的新内容 | `toolcard.rs::file_change_rows` |
| 文件变更正文**不折叠**（收起态也整段给，最多 80 行 + 截断提示） | `toolcard.rs::body_layout`、`MAX_DIFF_LINES` |
| 其他工具：收起态首 2 行 + `点击展开 N 行` + 尾 2 行，点开铺全文 | `toolcard.rs::split_body` / `hint_row` |
| `read` / 记忆 / 工作记录不铺正文（标题已带路径与行号，对映 TUI 的 `HIDDEN_BODY_TOOLS`） | `toolcard.rs::hidden_body` |
| `fetcher` 只留汇总 / URL / 状态 / 标题，网页正文不铺 | `toolcard.rs::fetch_rows` |
| 思考段收起态只露**最新**五行 + `⋯ 思考已折叠，仅显示最新 5 行（共 N 行）` | `toolcard.rs::thinking_row` |
| 正文行距：单行盒 14 / 16，行与行再让 4px，折行按 18 | `BODY_ROW_GAP` / `MONO_LINE_H` / `TEXT_LINE_H` |
| 默认收起（工具卡与思考段都是），点标题或省略提示行切换 | `chat.rs`（`Tool::expanded` / `Block::expanded`）、`toolcard` 的 `Drawn::toggle` |
| 块高估算是同一套口径（标题 22 + 正文逐行折行数 + 行距 + 图片） | `toolcard.rs::block_height`、`chat.rs::estimate_tool` |
| 修复 `follow_end`：`pinned` 落进 `ctx.scroll`，往回翻就停在原处（0.2.0 起改用上游 `stick_to_end`） | `vendor/cpui/src/ui/scroll.rs`、`tests/cpui_patches.rs` |

不再有「定高正文框」，`Chat` 那套 `bodies` / `over_body`（滚轮归属判断）一并删掉：
滚轮落在对话区里就只滚对话区，不存在「框吃一格、对话区也吃一格」的双跳。

几处有意的取舍：

- 长输出展开最多铺 2000 行（`MAX_OUTPUT_LINES`），单行最多 400 字符（压缩过的 JS 不撑爆一行）；
  超出的写一行说明，不静默吞掉。
- TUI 的 `工具：Edit_file` 首行没搬：标题已经在同一处写了工具名，再重复一行只是噪声。
- TUI 标题末尾的耗时（`· 457ms`）没搬：桌面的 `Tool` 不记开始时间，等它有了时间戳再加。

样张：`--snapshot ... chat --scroll=640`（一眼看到「Edit_file 整段 diff + 结果」「bash 收起态
首尾两行 + 展开提示」「write_file 调用中」「read_image 预览」四态），`--light` 再出一版核对配色。

## 会话页按工作区分组（第十二轮）

会话多起来之后，列表是一根平铺的时间线：不同项目的会话交错排，看不出「这段是哪个项目的」。
现在按工作区归组，组头一行「目录名 + 完整路径 + N 条会话 + 新建会话」，组间一条分隔线。
仍然是扁平行 + 分隔线（不做卡片），组头的路径放不下就省略、悬停看全文。

组序不额外算时间：`list_sessions` 本来就按 `updated_at` 倒序，某个工作区第一次出现的
位置就是它最近一次活动——所以最新的工作区自然在最前，组内也已经是新的在上。

| 能力 | 实现位置 |
| --- | --- |
| 分组：按 `workspace` 首次出现归拢，组内顺序不动 | `views.rs::group_by_workspace` |
| 组头：目录名（semibold）+ 路径（`truncate` + `w_fill`，tooltip）+ 条数 | `views.rs::sessions` |
| 目录名：取最后一段；根目录与空串各有退路 | `views.rs::workspace_label` |
| 会话页可滚（多组不溢出、超一屏也能点到） | `views.rs::sessions`（`ui.scroll()`） |
| 组内新建：`NewInWorkspace(path)` | `views.rs::SessionsAction` → `app.rs::new_session_in` |
| 「换根 + 新建」一步做完 | `backend.rs::Command::NewSessionIn` → `switch_session("", Some(root))` |
| 换根后的收尾与「打开工作区」一致：会话列表、项目、模型、工作区 | `backend.rs`（`sessions_update` + `Update::Projects` + `Update::Ready`） |
| `SessionRow.workspace` 不再是预留字段 | `backend.rs:167`（去掉 `dead_code`） |
| 样张：两个工作区、时间交错 | `demo.rs`（`--snapshot sessions`） |

顶部那枚「新建」仍在，落在当前工作区；组头那颗才是「在那个工作区里建」，不要求先切根。

## 配置段改成设置页（第十三轮）

配置栏原来是「点分键 + 值 + 改」：`defaults.reasoning_effort` 这种键名直接铺在界面上，
值是一串文本，改一个数字要先知道它是不是数字。现在每段是一张表单：左边中文名、下面一句
说明，右边按值的语义给控件；`config.toml` 的全套键仍然一个不少。

| 能力 | 实现位置 |
| --- | --- |
| 段 → 字段表的元数据（25 段、中文名 / 说明 / 控件 / 候选值） | `configview.rs::SECTIONS`、`SectionSpec`、`Field`、`Control` |
| 控件：开关 / 下拉 / 整数步进 / 小数步进 / 文本 / 列表 / 凭据 / 只读 / 固定说明 | `views.rs::setting_row` |
| 表单排版（标签列对齐、点标签聚焦控件） | cpui 的 `ui.form()` + `ui.field()` |
| 下拉 / 步进器直接落盘（无草稿） | `views::SettingsAction::ConfigValue` → `app.rs` → `Command::SetConfig` |
| 文本 / 列表仍走行内草稿：回车或「保存」才写，且输入框就在这一行 | `views.rs::edit_value`、`SettingsAction::{ConfigEdit,ConfigSave,ConfigCancel}` |
| 凭据只报「已配置 / 未配置」：草稿从空串起，留空点取消=不改 | `views.rs::secret_row` |
| MCP：基础开关在上，`servers.<名>.*` 每台服务器一段（开关 / 传输 / 命令 / 参数 / 地址 / 超时 / 风险） | `views.rs::mcp_servers`、`configview::MCP_SERVER_FIELDS` |
| MCP 的 `env` / `headers`：只显示「N 项（在 config.toml 维护）」 | `views.rs::mcp_servers` |
| 字段表没收录的键：落到「其他设置（原文键名）」，开关 / 文本仍按值类型给 | `views.rs::raw_row` |
| 段说明：沙盒用后端回报的实际能力，其余用段自带说明 | `views.rs::config_pane` |
| 渠道与模型不在这里重复：`llm` 段的 `profiles.*` 隐藏并指路「渠道 / 模型库」 | `configview::elsewhere` |

只渲染 `config.toml` 里**实际存在**的键：后端写回时按现值类型定型（`to_toml_value`），
凭空造一个不存在的数字 / 布尔键会被写成字符串，等于把配置写坏。字段表里多出来的定义
（比如本机没开的 `bash` 工具）就不显示。

段落顺序与下拉选项都来自同一张字段表，所以新增一个配置项只要在 `configview.rs` 里补一行，
界面、候选值、说明一起到位。

## 同步本轮改动（2026-12-24）：CLI 设置、沙盒新字段、工具合并与提示历史

| 能力 | 实现位置 |
| --- | --- |
| CLI 设置栏（与 TUI 的 `cli_registry.toml` 对齐） | `AgentService::cli_registrations()` / `delete_cli_registration()` + `Command::LoadClis` / `DeleteCli` + 设置页「CLI 设置」栏（删除两下确认）；`/clis`、`/cli` 直达 |
| 删除后即时刷新上下文 | `delete_cli_registration` 删完重建提示词装配，当前会话下一回合不再把已删 CLI 当可用项（与 TUI 删除路径同效） |
| 沙盒配置新字段 | `configview::SECTIONS` 的 `sandbox` 段补齐 `fs.deny`、`fs.read_only`、`net.allow_private`、`net.socks5`、`harden`，`sandbox_status()` 的新增说明原样进配置栏顶部 |
| 工具合并后的展示 | `toolcard` 的 `memory` / `subagent` 按 `action` 生成标题上下文，`memory` 正文隐藏（与 TUI `tool_diff` 同口径）；旧工具名保留兼容 |
| 工具开关字段表 | `configview` 的 `tools` 段同步到 21 个现行开关（`Edit_file`、`subagent`、`memory`、`config_edit` 等）；演示配置与子代理示例同步 |
| 跨会话输入历史 | 首次 `Ready` 时经 `Command::LoadInputHistory` 读 `search_prompt_history("", 100)`，旧 → 新回填输入框上键历史（与 TUI `seed_composer_history` 同口径，封顶 200 条） |
| 自检加强 | `--probe` 追加两条读路径：CLI 注册表条数、输入历史条数 |

## 验证方式

```powershell
$env:CARGO_TARGET_DIR='G:\compile\cargo-target'
cd desktop
cargo build --message-format short
cargo test
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\chat.bmp chat
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\chat_tall.bmp chat --tall
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\chat_tools.bmp chat --scroll=640
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\chat_tools_light.bmp chat --scroll=640 --light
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
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\palette.bmp chat --compose "/skill:"
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\diag.bmp settings:diagnostics
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\entities.bmp settings:entities:channels
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\entities_form.bmp settings:entities:channels --dialog
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\entities_tts.bmp settings:entities:tts
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\md_dark.bmp md --tall
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\md_light.bmp md --tall --light
.\omnicrawl-desktop.exe --snapshot G:\compile\shots\settings_light.bmp settings --light
.\omnicrawl-desktop.exe --icon-ico assets\omnicrawl.ico
.\omnicrawl-desktop.exe --probe
.\omnicrawl-desktop.exe --kernel-selftest
.\omnicrawl-desktop.exe --tray-selftest
.\omnicrawl-desktop.exe --autostart-selftest
```

`--tall` 拍 1280×1400 的高图：一屏装得多，能看见平时滚出视野的上半段（思考块等）。

`--compose "/se"` 往输入框里放草稿：拍自动长高、候选菜单与高亮；和 `--attach` 一起用，
能同时看到芯片与候选。

`settings:config:<段名>` 拍任意配置栏，段名即 `configview::SECTIONS` 里的键。
`settings:entities:<集合>` 拍任意对象栏，集合名取 `entityview::COLLECTIONS`
（`models` / `channels` / `embeddings` / `rerank` / `decisions` / `tts`）；加 `--dialog`
顺手把「改一条」的表单打开。

`md` 是 Markdown 样张（标题/列表/任务项/引用/代码/表格/分隔线/公式各一块），`--light`
用浅色主题出图；两者配一起就是「配色有没有陷进背景」的回归图。
`--icon-ico <路径>` 重新生成 `assets/omnicrawl.ico`：改了图标像素之后跑一次，再 `cargo build`
就会重新编进 exe。

`--snapshot chat` 的样张里现在带三段公式：分式/根号/上下标、`aligned` 两行对齐、
`pmatrix` 矩阵与 `cases` 分段函数；开头还有一行行内公式（`$x_i^2 + \frac{1}{2}y$`），
用来对照「公式和正文是不是坐在同一条基线上」。

`--tray-selftest` 与 `--autostart-selftest` 是系统集成那两条的自检：前者真挂一次托盘图标
再摘掉（退出码 0 = 挂上），后者把注册表项读→写→回读→还原走一遍（不改用户原有设置）。

跨 crate 部分另有验证：
`cd rust; cargo test -p omnicrawl-api`（含实体端点所在的 settings 路由组）、
`cargo test -p omnicrawl-config entities`（字段表、模型增改删、TTS 切服务商、渠道凭据脱敏
四条用例，全部在临时目录里跑，不碰真实配置）。
`--probe` 在握手之后还会走过配置段快照、沙盒状态、评审前置检查、CLI 注册表与输入历史这五条真实读路径。

`OMNI_DEBUG_LAYOUT=1` 会把对话区高度、预算、可见块区间、估算/实测块高和正文列的
顶边/高度/底边打到 stderr，用来查「一屏取几块、末尾有没有被切」这类排版问题。

