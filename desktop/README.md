# OmniCrawl Desktop

用 [cpui](https://github.com/DEEIX-AI/cpui)（CPU 渲染的即时模式 GUI 框架）写的桌面客户端。
它和 `tui/` 是**两套独立实现**：共用宿主内核、工具表、提示词装配与审批策略，不共用任何界面
代码，也不经过 TUI 的状态机。

**内核就在这份二进制里**：`omnicrawl-cli` 同时编成 `omnicrawl`（进程形态）与 `omnicrawl_kernel`
（lib 形态），桌面端用后者在本进程内起内核，交给它的是一对 `std::io::pipe()` 而不是子进程的
stdin/stdout。所以发布物只有一个 `omnicrawl-desktop.exe`，不用再配一个内核 exe、也不用改 `PATH`。

沙盒内的 `bash` 同样不依赖旁路文件：Windows AppContainer 下它必须由独立进程
`omnicrawl-brush.exe` 解释，`desktop/build.rs` 会把 brush 产物编进 `omnicrawl-desktop.exe`
（`OMNICRAWL_EMBEDDED_BRUSH`），启动时登记给宿主。查找仍先看磁盘上的 PATH 与同目录
（npm 包、构建产物照旧可替换），只有桌面单文件安装这种磁盘上没有的形态才把内嵌副本释放到
`%LOCALAPPDATA%\OmniCrawl\runtime\omnicrawl-brush-<摘要>.exe` 再交给沙盒授权与执行。
`installer/build.ps1` 会先构建 `omnicrawl-brush` 再构建桌面端，安装包仍只装主程序。

## 为什么能少改东西

桌面端不复用 TUI 的 `app/`、`state/`、`ui/`，而是直接接 `omnicrawl_api::AgentService`——
它本来就是 HTTP 与连接器共用的那一层，接口形态正好贴合 GUI：

| 需求 | 接口 |
| --- | --- |
| 发一条消息 | `start_run(message) -> RunRecord` |
| 增量收事件 | `events_after(run_id, cursor) -> Vec<RunEvent>` |
| 停掉当前回合 | `cancel_run(run_id)` |
| 审批 / 提问 | `decide_confirmation(..)` / `decide_question(..)` |
| 会话 | `list_sessions` / `switch_session` / `rename_current_session` / `delete_session` / `session_events` |
| 运行期设置 | `set_runtime_approval_mode` / `apply_reasoning_effort` / `runtime_snapshot` / `activate_mode` / `deactivate_mode` |
| 设置页数据 | `model_options` / `switch_model` / `tool_switches` / `set_tool_switch` / `prompt_append` / `set_prompt_append` / `mcp_status` / `skills` / `cli_registrations` / `delete_cli_registration` / `search_prompt_history` / `list_projects` / `session_diagnostics` / `clean_memory` |
| 通用配置读写 | `settings_sections()`（整份 `config.toml` 按段摊平，凭据脱敏）/ `set_setting_leaf(段, 键, 值)` |
| 沙盒与评审 | `sandbox_status()` / `start_review(scope)` / `review_precheck(scope)` |
| 启动期外部服务 | `autostart_services()`（决策接口 / 抓取接口 / OneJev 自部署，幂等）/ `onejev_status()` |
| 子代理与监控 | `list_subagent_tasks` / `cancel_subagent_task` / `list_monitors` |
| 沙盒联网审批 | `net_approvals()`（宿主 `ApprovalStation` 的只读快照） |
| 装配与生命周期 | `AgentService::spawn_embedded(options)`（内核在进程内）/ `spawn(options, &kernel_program)`（外置，排障用）、`start_event_pump()`、`close()` |

也就是说：界面重写，后端零重写。事件名与 `docs/API.md` 的 SSE 清单完全一致。

有一处例外值得说明：**思考段与工具卡要「边生成边长」**，而公共事件流原本只在中途不透明地
积攒。这一项加了 `ServiceOptions::stream_partials`（默认关，HTTP 服务端不开，契约不变）：
打开后额外下发 `assistant.reasoning`、`tool.call_started`、`tool.call_arguments`、`tool.output`
四条事件，桌面据此逐字铺思考块、先把工具卡立起来再回填参数。

## 分层

| 文件 | 职责 |
| --- | --- |
| `backend.rs` | `AgentService` 跑在工作线程；主线程用两条通道收发 `Command` / `Update`。事件 80ms 轮询，取到东西才用 `Waker` 请求重绘。内核也在这里嵌进本进程（`embedded_kernel()`：造管道 + 起内核线程 + 把内核通知转回 api） |
| `chat.rs` | 事件流沉淀成对话块（用户/助手/提示/错误/工具卡），工具卡按 `call_id` 回填 |
| `markdown.rs` / `render_md.rs` | Markdown 子集解析与渲染（标题、列表、引用、代码块、表格、分隔线） |
| `highlight.rs` | 代码着色：把一行切成 `(文本, Kind)` 片段，注释/字符串/数字/关键字各一种颜色 |
| `diff.rs` / `toolcard.rs` | 工具卡的 diff 还原（LCS 行级）与整块绘制 |
| `commands.rs` | 斜杠命令表：解析、筛选出候选（含运行期 `/skill:<名>`）、未接的命令给出说明 |
| `chatview.rs` | 对话区（按实测块高取一屏；空对话时铺欢迎页）+ 输入区（排队/命令菜单/输入框） |
| `ui.rs` | 外壳：侧栏（四入口 + 工作区/模型/会话/用量/任务清单）、顶栏、底栏 |
| `views.rs` | 整页视图：会话（含删除）、设置（10 个拼装栏 + 配置栏）、任务 |
| `configview.rs` | 配置栏的字段表：段 → 字段（中文名 / 说明 / 控件 / 候选值），段的中文名与顺序 |
| `attach.rs` | 「路径即附件」：拖入文件/粘贴路径的识别与分类、图片解码缓存、手搓的图片预览控件（`ui.image(&Bitmap)`） |
| `tray.rs` | 系统托盘：后台线程 + 隐藏窗口 + `Shell_NotifyIconW`，左键显隐、右键菜单（直达新会话/停止回合）、气泡通知、悬停提示；顺带负责按进程号找主窗口 |
| `tray/icon.rs` | 托盘与窗口的图标：自己算 32×32 RGBA（圆角底 + 环 + 中心点），再裹成 `HICON`；空闲/生成中/有事等你三种状态 |
| `autostart.rs` | 开机自启：读写 `HKCU\...\CurrentVersion\Run`（只动当前用户，不需要管理员权限） |
| `app.rs` | 接线层：`Update` → 界面状态，用户动作 → `Command`，含快捷键、撤回栈与弹层 |
| `log.rs` | 日志落地：`logs/desktop.log` 追加写，超过 4MB 重写 |
| `demo.rs` / `snapshot.rs` | 示例数据与离屏渲染 |

## 运行

```powershell
cd desktop
cargo run
cargo run -- --minimized   # 自启实例的形态：首帧直接藏进托盘
cargo run -- --no-tray     # 不挂托盘：关窗就是关窗
```

内核就编在这份二进制里：`omnicrawl-desktop.exe` 单独一个文件就能跑，旁边不需要
`omnicrawl.exe`。配置从 `omnicrawl-config` 读（`ConfigEnvironment` → `options_from_process`），
内核走「进程内管道」——`backend::embedded_kernel()` 造一对 `std::io::pipe()`，内核线程在另一头
跑 `omnicrawl_kernel::run_streams`，宿主这头仍是一条标准的协议 v1 连接（`KernelClient`）。
启动失败不会白屏，错误会以横幅和对话块的形式显示出来。

排障时可以用 `OMNICRAWL_KERNEL` 临时换回外置内核进程：`external` 表示按
`$OMNICRAWL_BINARY` → 同目录 `omnicrawl.exe` → `PATH` 找，写别的值则当成内核可执行文件路径。
两条路共用同一段装配（握手 / 工具表 / 会话 ID 回填 / 审查基线），切换会话时的重起也走同一处。

编译产物默认落在 `target/`；本机把 `CARGO_TARGET_DIR` 指到 `G:\compile\cargo-target`，
所以仓库里不产生大文件。

### 无窗口自检

```powershell
cargo run -- --probe
```

起后端、等内核握手（最多 60 秒），打印模型与工作区后按 `Shutdown` 正常收尾。
退出码 0 = 就绪、1 = 启动失败（会打印原因）、2 = 超时。用来确认「界面 → 后端 → 内核」这段没断。
握手成功后还会额外走五条真实读路径：配置段快照（打印段数与行数）、沙盒状态一行、
评审前置检查、CLI 注册表条数与输入历史条数——这些读的都是真实配置与工作区，
握手成功不代表它们能用。
最后再按配置把外部服务准备一次（决策接口 / 抓取接口 / OneJev 自部署），并打印自部署现状。

### 系统集成自检

```powershell
cargo run -- --tray-selftest        # 真挂一次托盘图标、刷四种图标状态、冒一条气泡，再摘掉
cargo run -- --tray-icon icon.png   # 把图标五种状态 6× 放大拼成一张 PNG，肉眼验配色
cargo run -- --autostart-selftest   # 注册表项读 → 写 → 回读 → 还原
cargo run -- --kernel-selftest      # 进程内内核连起两次（切会话 = 重起内核）
```

四条都不依赖窗口，也不会改用户原有设置（自启自检结束时把原状态写回去）。
`--kernel-selftest` 是产品化之后新增的一条：内核跑在本进程里，「换会话 = 重起内核」要重新造
一对管道、重新拿一次就绪回调，界面上不好复现，用退出码验更省事（0 = 两次都拿到了新会话）。

### 离屏快照

```powershell
cargo run -- --snapshot G:\compile\shots\chat.bmp chat
cargo run -- --snapshot G:\compile\shots\chat_tall.bmp chat --tall
cargo run -- --snapshot G:\compile\shots\welcome.bmp welcome
cargo run -- --snapshot G:\compile\shots\sessions.bmp sessions
cargo run -- --snapshot G:\compile\shots\settings.bmp settings
cargo run -- --snapshot G:\compile\shots\models.bmp settings:models
cargo run -- --snapshot G:\compile\shots\tools.bmp settings:tools
cargo run -- --snapshot G:\compile\shots\prompt.bmp settings:prompt
cargo run -- --snapshot G:\compile\shots\projects.bmp settings:projects
cargo run -- --snapshot G:\compile\shots\skills.bmp settings:skills
cargo run -- --snapshot G:\compile\shots\tasks.bmp tasks
cargo run -- --snapshot G:\compile\shots\approval.bmp chat --dialog
cargo run -- --snapshot G:\compile\shots\net.bmp chat --net
cargo run -- --snapshot G:\compile\shots\cfg_sandbox.bmp settings:config:sandbox
cargo run -- --snapshot G:\compile\shots\attach.bmp chat --attach C:\Users\Administrator\AppData\Local\Temp\omni\demo_attach.png
cargo run -- --snapshot G:\compile\shots\md_light.bmp md --light --tall
```

`settings:<栏名>` 里的栏名就是设置页的十个拼装栏：`runtime`（默认）、`models`、`tools`、
`agents`、`prompt`、`mcp`、`clis`、`skills`、`projects`、`diagnostics`；配置栏写成 `settings:config:<段名>`，
例如 `settings:config:sandbox`、`settings:config:llm`。`--tall` 拍 1280×1400 的高图，
用来看一屏装不下的上半段；`--net` 把沙盒联网审批弹层支起来；`--attach <文件>` 给输入区挂
一个附件（图片自动展开预览），用来核对「路径 → 附件 → 预览」这条链；`--light` 用浅色主题出图。

`md` 是 Markdown 样张：一份回复里把标题、列表、任务项、引用、代码块、表格、分隔线、行内与
块级公式各排一遍。改配色或排版之后深浅各拍一张，哪块糊了一眼就看得出来。

不开窗口，用 `cpui::Offscreen` 把界面画进 32 位 BMP。数据来自 `demo.rs` 里写死的一段对话，
因此没有显示器、没有内核也能检查排版。`OMNI_DEBUG_LAYOUT=1` 会打印对话区高度、可见块范围与
实测块高。

## 附件与图片预览

cpui 没有图片控件，也没有「读剪贴板」的接口，所以这一块是把四件事按「路径」统一起来：

1. **拖进窗口的文件**：`Ui::dropped_files()` 每帧清空，`Desktop::ui` 每帧收一次，转成附件。
2. **粘贴的路径**：输入框只能拿到文本，于是「整段文本能落到一个真实文件上」就当成附件——
   资源管理器「复制为路径」出来的 `"C:\...\a.png"` 正好是这个形态。混在句子里的路径不猜。
3. **剪贴板里本来就是文件/图片**：`clipboard.rs` 直接问 Win32（`CF_HDROP` 取文件、
   `CF_DIB/DIBV5` 取位图补 BMP 头落成 PNG），`Ctrl+V` 时挂成附件。取到的一大段纯文本
   超过 400 字则折成 `[[粘贴 #2: 1200 字]]`，提交时还原。
4. **工具卡里的图**：从参数（`path` / `file` 之类）与输出里捞出真实存在的图片路径。

附件行显示 `[ #n 类型 ]`（方括号 + 编号 + 类型，与 TUI 的 `[ #1 Image ]` 同形），带「预览 / 收起 / 复制路径 / 移除」；图片预览是
手搓的：`image` 解码 → 等比缩略 → `Bitmap::from_rgba` → `ui.image(&Bitmap)`，解码结果按
`(路径, 上限)` 缓存，文件超过 24 MB 不读。

发送时正文不动，只在末尾补 `#1 = C:\...` 的图例；**图片本身另走视觉通道**——附件的图片编成
`TurnImageAttachment`（png/jpeg/webp 原样，bmp/gif 转 PNG，单张超 8 MB 只留路径），
经 `AgentService::start_run_with_images` 随这一轮提交，模型直接看得到，不用工具再读一次。

「拖选复制」走 `Ui::copy_text()`，复制的是完整路径 + 文件名。

## 公式排版

cpui 一行只有一种字号、一种颜色，`\frac{a}{b}` 原样贴出来就是一串乱码。但它给了
`Ui::canvas` + `Painter`（任意坐标画字与线段）和 `Painter::measure`（问一段字多宽），
够自己排了——`math.rs` 就是这套：**先量后排，再一次性画**。

- 解析：`\frac` `\dfrac`、`\sqrt{...}` / `\sqrt[n]{...}`、`^` `_`、`\text{...}`、`\,` `\;` `\quad`
  这类间距、希腊字母与常用运算符（`\alpha` `\sum` `\le` `\infty` `\to` …），认不出的命令
  原样留着，不吞字。
- 盒子：每个节点算「宽 + 基线上方 + 基线下方」。分式是横线夹两块（分子分母缩到 0.92）、
  根号是三段折线加上横线（横线长度按排好的被开方块宽收尾）、上下标缩到 0.7 并抬/压基线。
- 绘制：`$$...$$` 走 `math::block`，左侧一条细竖线当记号，不套背景框；多行环境
  （`\begin{aligned}`、矩阵、`&`）用 `math::is_typesettable` 判出来，退回等宽源码。
- 位置关系与宽度有单测（分式的线在中间、根号有三段线且横线在上、上下标抬高与压深）。

## 配色与外观

配色只有一处来源：`ui.theme()`。界面里没有硬编码的十六进制颜色（除了图标自己算的像素），
所以深色/浅色两套主题一换，整页跟着换——这也是「白底白字」不会出现的前提。

- **外观三档**：设置页「外观」一行可切「跟随系统 / 浅色 / 深色」，走 `Ui::set_appearance`；
  默认跟随系统，改 Windows 的浅色/深色这里立刻跟着变（cpui 读 `system_dark` 并跟着
  `WM_SETTINGCHANGE` 重解析）。后两档固定住，只影响本次运行。
- **语义色当文字用要过一遍 `ink`**：`theme.success` / `warning` / `danger` 是拿来当按钮底色的，
  原样放在白底上对比度只有 2.6–3.3:1，缩成 12px 就发飘。`ink::on(theme, 底色, 色)` 会把它
  往 `theme.foreground` 压，直到达到 WCAG 正文的 4.5:1；代码块、diff 的 `+/-`、工具卡状态、
  侧栏任务勾、错误条都走这一层。
- **出图核对**：`--snapshot <out> <页> --light` 出浅色版，两版并排看。

## 控件只用 cpui 的

界面里不放自己搭的控件。判断只有一条：这个位置是**一次动作**还是**一次选择**。

- 动作 → `button`；`primary` 只给「这一步要干什么」（发送、保存、允许、新建、加一条）。
- 选择 → 有选中态，且由组件自己维护：页签用 `tabs`，两三个并排用 `toggle_group`，
  从一组里挑用 `select` / `combobox`，互斥的「哪一个是当前」用 `radio`，布尔用 `switch`。
- 状态标签用 `badge`、报错用 `alert`、空态用 `empty`、键位用 `kbd`、命令行用 `menu_item`。
- 只有「盒子」自己搭：工具卡、引用块、代码块、气泡这类底纹是 `ui.container(Style…)`，
  颜色全部取 `theme`。

具体换掉了哪些、为什么换，见 `PARITY.md` 的「组件化体检」。一句话：选中态不再用
`button().primary()` 顶，也不再用手打符号（`●/○`、`▣/▢`、`↓/↑`）当图标。

单选行有个固定写法（`views::pick`）：`radio` 的标签文字不换行也不截断，长标题会顶到
右边的时间与按钮上，所以圆点交给 `radio`（标签传空串）、标题自己画一份能截断的。

## Markdown 渲染

`markdown.rs` 只做块级解析（cpui 一行一种样式，没有富文本），`render_md.rs` 把块摊成组件：

- 标题分三档：`#` 用 `title`、`##` 用 `heading`、`###` 及以下用粗体正文。
- 有序列表按「数字 + 点 + 空格」判读，缩进保留成层数；任务项 `- [x]` 换成 `▣ / ▢`。
- 行内标记只去**成对**的强调符（`**粗**`、`*斜*`、`~~删~~`），`2 * 3 * 4` 里的乘号留着；
  链接与图片只留可读文字。
- 正文续行拼接时，中文与 ASCII 之间补一个空格（否则 `环境` 和 `2.` 会粘成 `环境2.`）。
- 块之间靠上内边距分档：标题 12/8、正文与列表 4、围栏块（代码/表格/引用/公式）8。

## 标签栏（多开会话）与任务页

对话页顶部有一条浏览器式的标签栏（`tabs.rs`）：一个窗口里多开——主会话一格、子代理会话
各一格。末尾的「+」是新建会话，格上的「×」只关视图不删会话（只剩一格时不给关）。

两类标签的代价不一样：

- **主会话**：内核同一时刻只跑一个会话，点另一格要 `Command::SwitchSession` 重起内核、
  回放历史（几秒），所以切过去那一下正文是空的，等 `Switched` 回来才填。
- **子代理**：正文不进主会话事件流，是 `subagent_events_after` 单独一条按任务拼出来的只读页
  （`subagent.turn.*` / `subagent.tool.*`），不占内核，切来切去都是瞬时的；关掉标签这段
  记录就没了——它本来也只活在内存里。

「任务」页每行子代理后面有「查看会话」：点它在这条标签栏里开一格（已经开着就切过去），
不再另起窗口。过去的「独立窗口」是拉 `omnicrawl-desktop.exe --tasks-window --no-tray`
开第二个视图；那个命令行入口还在（排障用），界面上不再有按钮。

标签多于六格时只摆「当前那格收尾的六格」：选中的一定在视野里，其余标签还活着，去会话页
点回来。「+」固定在标签栏最右，不会被长标题顶出窗口。

## 托盘、开机自启与 OneJev 自启动

三条系统集成，全部走真实系统接口，界面只显示现状：

1. **托盘**（`tray.rs` + `tray/icon.rs`）：cpui 不给窗口句柄，所以后台线程自建一个隐藏窗口挂
   `Shell_NotifyIconW`，主窗口按「进程号 + 标题 `OmniCrawl Desktop`」枚举找到。
   左键单击切换显隐，右键菜单是「显示主窗口 / 新建会话 / 停止当前回合 / 隐藏到托盘 /
   退出 OmniCrawl」，显隐两项按现状灰度，没回合时「停止」也是灰的。
2. **关窗即入托盘，退出只退桌面端**：`App::close_requested` 交给我们判断——托盘挂上了就
   `SW_HIDE` 并留住窗口；托盘没挂上（`--no-tray`、挂载失败、非 Windows）就按老规矩关。
   真正退出走托盘菜单的「退出 OmniCrawl」或 `Ctrl+Q`，它只结束桌面端进程：桌面端启动时会
   复用（没有则按 `--tray-daemon` 拉起）`omnicrawl-tray` 的后台常驻进程，桌面端退出后后台
   与连接器继续留守，任务栏图标换成后台托盘挂回的同一枚 logo（两者共用
   `desktop/assets/omnicrawl.ico` 的像素）。后台托盘在桌面端运行期间会收起自己的图标，
   因此任务栏始终只看到一枚图标。
3. **开机自启**（`autostart.rs`）：写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
   的 `OmniCrawl Desktop = "<exe 绝对路径>" --minimized`，写完立刻回读，开关状态以注册表
   为准。`--minimized` 的实例在首帧把窗口藏进托盘（cpui 没有「以隐藏状态建窗」的开关）。
4. **OneJev / 外部服务自启动**：内核握手后自动调一次 `AgentService::autostart_services()`，
   把决策接口、抓取接口、OneJev 自部署各准备一次（与 TUI 的 `autostart_*` 同一套口径：
   端口上已有就复用，多实例共用一份）。结果显示在「诊断」页的「系统集成」块里。

`--probe` 也会走这条，所以无窗口自检就能看见自部署现状与启动日志；`--tray-selftest`
真挂一次图标，`--autostart-selftest` 把注册表项读→写→回读→还原走一遍。

**权重下载**在「诊断」页的「系统集成」块里：点「下载权重」→ `Command::FetchModel` →
后台线程跑 `bootstrap::fetch_onejev_model`（已就绪立刻返回，断了重跑接着下），
后端每轮读 `ProgressHandle` 快照，变了才推 `Update::ModelProgress`。同一条进度还喂给托盘：
图标切到 `State::Progress`，环从正上方顺时针填到该比例（2% 一格，免得每帧造句柄），
悬停提示写「OneJev 权重下载 42% · aoci 9B · 4.6 GB / 11.0 GB」。`--fetch-selftest`
不开界面直接跑一遍这条路。

### 托盘的富交互

图标不用系统那只通用问号，是 `tray/icon.rs` 自己画的：圆角深底 + 一个环 + 中心点，
每像素 3×3 超采样，再由 `CreateDIBSection` + `CreateIconIndirect` 裹成 `HICON`。
同一份像素按不同尺寸重画（不是缩放）：通知区要 32，窗口图标给系统的是 256
（`tray::icon::rgba_at`），任务栏、Alt+Tab、通知区长得一样。

**exe 自己的图标**（资源管理器、桌面快捷方式、双击前看到的那一个）读的是可执行文件里的
`RT_GROUP_ICON`，只有链接期能写进去，所以还要两步：

1. `omnicrawl-desktop.exe --icon-ico assets/omnicrawl.ico` 把 16/20/24/32/40/48/64/128/256
   九档落成多尺寸 `.ico`（每档单独重画，不用缩放；条目是 32 位 BMP，兼容性最好）。
2. `build.rs` 用 Windows SDK 的 `rc.exe` 把 `assets/app.rc`（图标 + 版本信息）编成 `.res`，
   交给链接器（`cargo:rustc-link-arg`）。找不到 `rc.exe` 时只 warn，不拦编译。

`.rc` 里写了 `#pragma code_page(65001)`：文件是 UTF-8，不声明的话 `rc.exe` 按本地代码页读，
中文的「文件说明」会变成乱码甚至直接报 `RC2133`。

| 状态 | 什么时候 | 画法 |
| --- | --- | --- |
| 空闲 | 没回合在跑 | 青色满环 |
| 生成中 | `running` 为真 | 一段带着尾巴的弧，1.4 秒转一圈（18 格） |
| 有事等你 | 藏着窗口时跑完 / 出错 / 要你审批 | 琥珀满环，窗口一露出来就退回空闲 |
| 下载中 | OneJev 权重在下载 | 环按比例点亮（`phase` 当比例用），剩下的留底色 |

- **气泡通知**（`NIM_MODIFY | NIF_INFO`）：回合结束（带用时与 tokens）、出错、审批待确认、
  被要求回答、启动期外部服务的结果；只在窗口藏着时冒，第一次缩到托盘也会提示一句怎么找回。
- **悬停提示**（`NIF_TIP`）：`就绪` / `生成中 · 排队 N 条` / `有新结果`，内容没变就不发。
- **菜单直达**：托盘线程改不了界面状态，所以「新建会话 / 停止当前回合」只往队列里塞一条
  `Action`，再用界面登记的 `Waker` 踢一帧，界面下一帧换成 `Command::NewSession` / `Cancel`。
- **定时叫醒**：生成中界面本来不画帧，图标就不转了；`tray::pulse(80)` 每 80ms 排一次唤醒，
  同一时刻只排一个，比让整页空转重绘省。
- **看图**：`--tray-icon out.png` 把五种状态 6× 放大拼成一张图，配色与锯齿一眼能看出来。

## 快捷键

| 键 | 作用 |
| --- | --- |
| `Ctrl+Enter` | 发送；生成期间入队 |
| `Ctrl+Z` | 撤回输入框内容（逐帧快照，最多 120 步） |
| `Ctrl+Q` | 真正退出（关窗只是藏进托盘） |
| `Esc` | 关闭弹层或返回对话页，在主对话中停止生成 |
| `↑` / `↓` | 输入框空着时翻已发送历史 |
| 输入 `/` | 出命令候选（注册表命令 + 工作区里的 `/skill:<名>`），点一条回填 |
| `↑` / `↓`（菜单开着） | 挪候选高亮；这两键归菜单，输入框光标不动 |

会话页删除是两下：点「删除」变「确认删除」，再点才真删；切到别的页面自动撤销这次待确认。

会话页按工作区分组：组头是「目录名 + 完整路径（放不下就省略，悬停看全文）+ 条数」。
组序不单独算——列表本身按更新时间倒序，某个工作区第一次出现的位置就是它最近一次活动，
所以最新的工作区自然排在最前，组内也是新的在上。组头的「新建会话」直接在那个工作区里
建（`Command::NewSessionIn` → `switch_session("", Some(root))`，换根与新建一步做完），
不用先「打开工作区」再点页面顶上的「新建」；顶上那枚仍在，落在当前工作区。

点某一行仍是「接着这条会话聊」，内核留在当前工作区——会话本身不绑工作区（与 TUI 一致），
组只是它被记录时所在的项目。真要在那个项目里干活，走组头的「新建会话」或侧栏「打开工作区」。

对话页顶部那条标签栏（见「标签栏（多开会话）与任务页」）里，末尾「+」就是新建会话：
与会话页的「新建」、`/新建`、托盘菜单同一条路（`Desktop::new_session`），点了当场清空
对话区并换一段空会话，同时在标签栏占一格。页头不再单摆一枚按钮——功能相同，位置就在
上面一行。


## 已知限制

- **没有逐像素滚动**。cpui 的滚动容器不暴露 offset，所以按实测块高从底部反向取一屏，
  往上翻靠滚轮滚。工具卡与思考段的正文不再各带滚动框（正文铺进消息流，按 TUI 的规则
  折叠），滚轮只滚对话区，翻上去就停在那里；发新消息会自动贴底（没有「回到最新」按钮）。
  块高要一帧才测出来，没量过的按内容估算。
- **cpui 的 `overflow_hidden` 会把容器高度压扁**：内容明明有多行，实际只画出一行。
  代码块、diff 预览都因此去掉了这个样式；要限高就改用定高滚动区（设置页的长文本块），
  既不溢出也能滚。
- **cpui 没有富文本 span**：一行只能一种颜色，所以语法高亮是把一行切成若干短 `ui.text`
  用 `ui.row().gap(0)` 拼起来（`gap(0)` 才不会把字距拉开）。
- **`Key` 枚举没有字母变体**（无 `Key::Z`），字母组合键走 `Shortcut::new('z').ctrl()`。
- 没有多行公式环境（`\begin{aligned}`、矩阵、`&` 对齐）：`math.rs` 只排单行子集，
  遇到这些退回「等宽源码 + 强调色」。行内 `$x^2$` 也仍是等宽着色（详见 `PARITY.md`）。
- **配置栏只做单叶子写入**：每段是一张表单（中文名 + 说明 + 开关 / 下拉 / 步进器 /
  文本框），下拉与步进器一改就写，文本与列表在那一行里出输入框、回车才写。模型管理、
  向量模型、决策模型、TTS 渠道这类「对象列表 + 增删 + 多字段」的表单还没搬。
- 设置页本身是一整块滚动区；单块长文本（MCP 状态、诊断、运行期快照）再套一层定高内滚，
  整份工具清单不会再把页面顶长、也不会漏掉尾巴。
- 输入框里 `Enter` 是换行，发送用 `Ctrl+Enter` 或点「发送」。
