# 桌面端 vs TUI 功能对照

初测于 2026-12-01 白天（当时结论：远未对齐），随后按 P0/P1/P2 补了两轮。下面是补完之后的实况。

## 规模

| | TUI | 桌面 |
| --- | --- | --- |
| 源码 | 52,024 行（`src/`） | 11,306 行（26 个文件，另有 `build.rs`） |
| 斜杠命令 | 20 个 + `/skill:<名>` | 25 条可用 |
| 设置页 | 24 页 | 8 个拼装栏 + 6 栏对象清单 + 25 个配置段 |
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
| 欢迎页/启动页「图标 + 标题 + 说明」自己排 | `empty().icon().description().children()` | 空态是组件：图标瓦片、居中、最大宽度都定好了 |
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
4. **等宽字体缺方块字与制表符字形**，ASCII 艺术字 logo 会被拉歪或退化成乱码；
   欢迎页改用图标 + 标题。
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
`--probe` 在握手之后还会走过配置段快照、沙盒状态、评审前置检查这三条真实读路径。

`OMNI_DEBUG_LAYOUT=1` 会把对话区高度、预算、可见块区间、估算/实测块高和正文列的
顶边/高度/底边打到 stderr，用来查「一屏取几块、末尾有没有被切」这类排版问题。

