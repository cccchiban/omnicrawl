# omnicrawl-tui

内核协议 v1 的 Rust 宿主前端：全屏终端工作台（HUD + 消息流 + 输入 + 审批/提问面板）。

它是协议里既定的「宿主」角色之一（另两个是启动器与过渡期的 Python 宿主）：起内核进程，
把内核通知渲染成界面，把用户输入、审批与提问答案按帧回给内核。协议规格见
[`rust/docs/protocol-v1.md`](../../docs/protocol-v1.md)。

底栏用 Unicode 盲文点阵显示上下文用量。胶囊条最长 15 列，星点从左向右扫过。程序沿用终端当前字体。

## 模块

| 文件 | 职责 |
| --- | --- |
| `src/main.rs` | 二进制入口：选内核、握手、进出全屏、事件循环与终端恢复 |
| `src/args.rs` | 启动参数（命令行 → config.toml → 默认值）、内核路径解析 |
| `src/app.rs` | 接线层：帧 ↔ 状态机 ↔ 写回内核 |
| `src/state.rs` | 状态机：消息记录、输入框、遥测、批次挂载、鼠标拖选选区 |
| `src/clipboard.rs` | 剪切板读写（Windows 走宿主 Win32 实现：文本 `CF_UNICODETEXT`、位图 `CF_DIBV5` / `CF_DIB` → PNG；其余平台文本走 `pbcopy`/`wl-copy`/`xclip`、位图不可用） |
| `src/image_archive.rs` | 粘贴图片的落盘：发送时把 `Ctrl+V` 的剪贴板位图写进 `.omnicrawl/.agent_tmp/images/`，路径追加进提问正文；`images_directory` 也是「点击图片打开原图」的落点 |
| `src/document_path.rs` | 粘贴文档（PDF / Word / 表格等）的识别：整段就是一个存在的文档路径才转成 `[ #n .ext ]` 块 |
| `src/document_note.rs` | 粘贴文档的正文注脚：发送时把完整路径追加到提问末尾（占位符本身展开成文件名） |
| `../omnicrawl-tts/` | TTS 引擎已独立成 `omnicrawl-tts` crate：本地 Kokoro-82M ONNX 推理（`onnx` feature，宿主固定开启，需系统 espeak-ng 做音素化）、音频 I/O、音色库、模型下载与本地播放 |
| `src/commands.rs` | 斜杠命令的 TUI 宿主接线：`CommandAgent` 能力面（`TuiHostAgent`）、候选表 |
| `src/app/` | 接线层按职责拆分：`mod.rs`（`App` 与帧派发）、`input.rs`（键鼠翻译）、`image_open.rs`（点击图片交给系统默认应用）、`workspace.rs`（工作区切换）、`settings_*.rs`（设置面板回填）、`kernel*.rs`（内核编排）等 |
| `src/ui/` | 渲染：`mod.rs`（三块刷新的版本号与分块绘制）、`hud.rs`、`conversation.rs`（含会话区分块增量缓存与工具卡图片区）、`image_preview.rs`（工具附件的缩略图：后台解码 + 半块字形）、`composer.rs`（含输入框上方的命令菜单）、`panels.rs`；`settings/` 是设置面板（`mod.rs` 常量与路由、`state.rs` 状态机与键位、`render.rs` 绘制、`form.rs` 表单页字段表、`picker.rs` 模型发现状态与 token 折算） |
| `../omnicrawl-host/` | 宿主执行层已独立成 `omnicrawl-host` crate：内核进程客户端（`kernel`）、工具批次与审批策略（`host`）、工具执行体（`tools`）、审批模式（`approval`）与无头回合运行器（`turn`）；本 crate 只做界面与接线 |

## 渲染与刷新（性能）

全屏工作台的刷新按用户要求拆成**三块**（[`ui::RefreshVersions`](src/ui/mod.rs)），每块各有自己的
内容版本号；事件循环按「三块是不是都自上次绘制以来没变」决定要不要整帧跳过绘制
（`App::needs_redraw`）：

| 块 | 内容 | 脏源 |
| --- | --- | --- |
| 会话 | 消息流（含欢迎 Logo、拖选高亮）与右缘滚动条 | 记录增删改、工具卡展开、思考段显隐、Logo 入场动画 |
| 输入框 | 待决面板 + 输入区整组（任务清单 / 排队预览 / 瞬时提示 / 命令菜单 / 输入本体 / 方框上边框的运行状态） | 键盘与鼠标输入、清单与队列变化、状态行 spinner |
| 底部 | 单行 HUD（遥测 + 工作区） | 遥测刷新（文本真的变了才置脏） |

`/new` 由宿主异步发送，等待期间持续处理内核帧；后续输入排队到新建回执之后。
只有成功回执才切换会话、清空视图和遥测，失败保留旧会话；管道断开会立即识别为内核退出。
取消后等待旧回合终态，再推进 `/new` 和排队输入；期间忽略旧回合增量。帧泵每次最多处理 64 帧，给输入和绘制让路。
切换只更新工具表的会话记忆绑定，不重建 MCP 能力与执行资源；旧工具结果按批次 ID 隔离，不会回填新会话。
「模型管理 → 模型与参数 → GPT 原生压缩」默认开启，关闭后切回摘要压缩；配置键为
`[context_compaction] native_gpt`，通过 `session.settings` 热更新。

遥测随会话走：`/new`（以及 `/archive` 归档后自动新开）换到的是一份空会话，`AppState::reset_telemetry`
把 ↑/↓/† 与速率清零并重建底栏——沿用上一份会话的用量就是底栏在报旧账。`context_window`
（上下文占用条的分母）按配置口径算，与哪份会话无关，因此保留；`Ctrl+L` 只清视图不动会话，
也就不动遥测。

`/new` 会清空会话记录并直接显示静态欢迎块（Logo + 徽标）。欢迎块
始终是会话显示流的第一块（只存在于显示层，不写进 `records` / 会话历史）：发消息后新内容接在
它下方，对话变长时随记录一起向上滚成历史画面，上滑即可回看；`/new` 成功后不追加任何提示行。
子代理窗口把欢迎块关掉（`AppState::set_welcome_logo_visible(false)`）。

三块都干净时**一帧都不画**：空闲的 TUI 不再以 20fps 空转（以前每 50ms 都要把整段会话
从头渲染一遍）。模态弹层（设置 / 配置对话 / 文件选择）铺满整屏，自己每帧重画。

### 会话区的分块增量缓存

[`ConversationCache`](src/ui/conversation.rs) 按**记录**分块缓存显示行；在此之前每帧都要把
整段会话重新渲染一遍（Markdown + LaTeX 归一 + 代码高亮 + 文件 diff 预览），行数越多越慢：

- 块 `i` = 第 `i` 条记录的显示行，与 `AppState::records` 的前缀一一对应；
- 变更按下标打脏（`AppState::touch_record` / `touch_conversation`），只重算它之后的部分；
  纯追加（新消息、流式分片落在最后一条）只补算新记录；
- 会话和单条正文均不设显示行数上限。记录和显示行保留在内存中，内存用量随历史长度增长。
  恢复长会话或调整终端宽度时，需要重新排版全部记录。工具输出和思考段仍按原有规则折叠。
- `starts.partition_point` 二分定位窗口起始块，绘制时只复制当前屏幕需要的行。
  鼠标命中、选区复制和滚动条拖动都复用这份增量缓存。

整块失效（`mark_all_dirty`）只留给这些情况：记录被清空或重放、切换 `ui.show_thinking`、
切换 `ui.thinking_collapsed`、文本区宽度变化、回合结束清侧信道。时间相关的量单独驱动：回合在跑时 `AppState::tick_activity`
逐帧把运行中的工具卡重新置脏（标题里的耗时在变），空闲时什么都不做。

实测（`--release`，201 条记录 / 180 列宽 × 40 行窗口（旧版在 2000 行上限下测得，仅作量级参考），
`TestBackend` 计时；“改前”= 每次强制整块失效以复现旧行为）：

| 指标 | 改前（每帧全量重算） | 改后 |
| --- | --- | --- |
| 取会话可见窗口 | 13.1ms | 11µs |
| 整帧 `ui::render`（120×40） | 14.3ms | 0.41ms |
| 流式一片增量到达后到上屏 | 全量重算 | 0.22ms（只重算最后一条记录） |
| 空闲帧 | 每 50ms 重算一遍 | 一帧都不画 |

### 向上读历史时画面钉住

`AppState::scroll_from_bottom` 记的是「离底部多远」，所以尾部一长高，窗口就整体下移：
模型在流式输出、读者却滚上去看前文时，新到的行会把他正在读的那几行一行行往上顶，
他得一路补滑才能把一段话读完。现在按**尾部增长**补偿：

- 缓存重建时只统计尾部变长的那部分（`ConversationCache::take_tail_growth`）：流式分片、
  新记录算增长；展开上方某张卡、宽度变化、整块重排一律不算，否则读者手里的画面会被莫名往前推；
- 事件循环每轮调 `App::settle_reading_scroll()`（`src/app/lifecycle.rs`）：取走增长，交给
  `AppState::hold_reading_position` 补进滚动偏移，上界对齐「贴到最顶」；
- 偏移为 0（贴底跟随）时不动，最新输出照常往上滚；用户自己发消息、`replay_history`
  回放都会 `scroll_to_bottom`，回到跟随态。

用坐标锚点（记住屏幕上第一行的记录与行内偏移）也能钉住，但那样上方卡片一展开就会跳行；
按记录尾部的纯增量补偿，不需要记住任何界面状态。

### 工具卡里的图片预览

`read_image` 会把图片作为**视觉附件**回给宿主（与模型是否在看图无关：没开原生视觉、也没配视觉代理时附件照样进这里）。
[`ImagePreviews`](src/ui/image_preview.rs) 把这些附件渲染成工具卡正文里的缩略图：

- **只走半块字形通路**。sixel / kitty / iTerm2 都要先问终端要图形能力与像素尺寸，而
  `ratatui-image` 的探测要在 stdin 上阻塞读；Windows Terminal 走的 ConPTY 未必把应答交回子进程，
  超时的探测线程还会继续占着 stdin——那是主输入循环的命脉。半块字形用字符格的前后景色画图，
  不需要任何探测，任何终端都能出图（代价是分辨率只有半个字符格）；
- **解码在后台线程**，且先缩到 640px 的最长边：源图解码是唯一的重活（大图动辄上百毫秒），
  留在主线程会把界面卡住；
- **尺寸先算、占位先铺**。卡片按缩略图的最终行数（宽度自适应，高度上限 16 行）一次占出图片区，
  图片到达后直接覆盖上去；解码期间显示一行「正在准备图片」，不会出现「先排一次短的再把下面挤开」
  的跳变。解码失败则回落到原来的载荷正文；
- **预览数量上限 8 张**，按注册顺序淘汰最旧的：附件是 Base64 原文，逐句留在内存里会一路涨。
- **点击图片 = 用系统默认应用打开原图**（`src/app/image_open.rs`）。附件原文（不是 640px 的缩略图）
  先写进 `.omnicrawl/.agent_tmp/images/preview_<锚点>_<序号>.<ext>`，再交给系统关联：Windows
  `cmd /C start "" <路径>`、macOS `open`、Linux `xdg-open`。因此用户把「打开方式」换成任何第三方
  看图工具都直接生效，本程序不必为每个看图软件各写一条通道。同一张图只落盘一次；落盘或拉起失败
  在输入框上方提示一句，不静默。图片块原先与卡片其它部分共用「点击收起」的命中，现在归图片自己
  （要收起卡片点标题行）。

缩略图本身不在文本缓冲里，而是渲染时覆盖到占位行上：占位行只记「属于哪张卡、在块内第几行」，
滚动到块中间时由 `所见行号 − 块内偏移` 反推块顶，`SlicedImage` 的有符号坐标再做行裁切。

### 粘贴图片（`Ctrl+V`）

剪贴板里是位图时，`Ctrl+V` 把图片贴进输入框，并在光标处插入 `[ #1 Image ]` 占位符（序号按粘贴顺序递增）：

- **整块占位符**。与多行粘贴折叠同一套机制（`Composer::insert_image`）：退格 / Delete 整块删掉，
  左右键把块当一格，不会停在块中间；占位符被删掉后附件随之丢弃（`prune_pastes`），不会悄悄发出去。
- **提交时随提问一起送**。`AppState::submit` 同时交出文本与附件，`turn.submit` 带上 `images`；
  提交后输入框与附件一起清空，排队等下一轮的提问也把图片带在队列项里（`PendingSubmission`），
  撤回排队消息时按占位符原样挂回。
- **会话区显示缩略图**。图片是用户消息的一部分：`Record::User` 带着附件，正文之后铺一块缩略图区，
  与工具卡走**同一条图片通路**（同一份 [`ImagePreviews`]、同一套占位行与 `SlicedImage` 绘制），
  不另写一套渲染。`[ #n Image ]` 仍留在用户消息正文里（那是它发出去时携带的文本）。
  缩略图同样可以点击打开原图（与工具卡那张图一个动作）。
- **没开原生视觉时不插入**。`Ctrl+V` 会先读剪贴板位图，再按 `attach_vision_images` 判图片有没有去处：
  没开原生视觉也没配 `[vision]` 时**不插入占位符**，只在输入框上方提示「当前未开启原生视觉，
  粘贴的图片不会被发送」——插进去也送不出去，不如当场说清为什么（用户选定）。
- **剪贴板里是文本时不消费按键**：`Ctrl+V` 照旧走终端自己的粘贴（bracketed paste）或粘贴识别状态机。
- **发送时落盘一份**（`src/image_archive.rs`）。位图原本只在内存与 `turn.submit` 的 Base64 里，
  磁盘上没有副本；`turn.start` 通过后写进 `.omnicrawl/.agent_tmp/images/pasted_<时间戳>_<随机>.png`
  （与 `image_gen`、截图同一落点），相对路径追加进提问正文——模型想再核对原图可以直接读文件。
  复制失败不阻断发送，正文里只列真正落盘成功的那几张。粘贴进来的**图片路径**不复制
  （原文件本来就在磁盘上），因此 `PendingImage::archive` 只对剪贴板位图为真。

位图解析与 PNG 编码复用宿主已有的 Win32 实现（`omnicrawl_host::tools::windows::clipboard::
try_read_clipboard_image_png`：`CF_DIBV5` / `CF_DIB` → RGBA → PNG），本 crate 只做「读出来 → 入框」。

### 粘贴图片路径（`Event::Paste`）

粘贴内容**整段就是一个存在的图片文件路径**时，也转成同一个 `[ #n Image ]` 块（`src/image_path.rs`）：

- **只认整段**。去掉首尾空白后必须正好是一条路径，不能夹换行、控制字符或任何别的正文；
  `看一下这张图 C:\a.png`、`"C:\a.png"`、`read_image("C:\a.png")` 都按普通文本粘贴——
  这正是「粘贴代码时不要把路径片段误当图片」。
- **路径里的中文、空格与括号是允许的**（都是合法的 Windows 文件名组成部分），是否真是图片由
  文件签名裁决：扩展名不在 `png/jpg/jpeg/gif/webp` 内、文件不存在或内容不是图片都不转。
- **判定链与 `read_image` 同源**（`omnicrawl_host::tools::read_image::read_local_image`）：
  同一份签名表、同一套相对路径绑工作区与越界规则、同一套错误文案。

### 粘贴文档（`Ctrl+V` 与 `Event::Paste`）

在资源管理器里复制 PDF / Word / 表格等文档后按 `Ctrl+V`，或直接粘贴一条文档路径，
输入框里折成一块 `[ #1 .pdf ]`（序号按粘贴顺序递增，扩展名就是文件类型）：

- **整块占位符**。与图片块同一套机制（`Composer::insert_document`）：退格 / Delete 整块删掉，
  左右键把块当一格；占位符被删掉后路径记录随之丢弃（`prune_pastes`），不会悄悄发出去。
- **判定链**（`src/document_path.rs`）：粘贴内容整段必须就是一条路径（夹正文、引号、换行都不算），
  扩展名属于 `pdf/doc/docx/xls/xlsx/ppt/pptx/csv/md/txt/rtf`，且文件真实存在。相对路径按工作区解析。
  只按扩展名筛，不读文件内容——判定的是「该不该折成附件」，真伪由模型读文件时裁决。
- **提交时占位符展开成文件名**（`Composer::take` → `expanded_text`），完整路径由
  `take_documents` 单独交出：正文里因此只剩文件名，路径另由 `src/document_note.rs` 追加成
  发给模型的正文末尾「粘贴的文档：」注脚（模型只能按路径读文件，与剪贴板位图补路径是同一个理由）。
  界面记录里的正文不含这段注脚，避免路径在屏幕上重复显示；失败重试时按 `documents` 重新补上。
- **不占用附件通路**：文档不随 `turn.submit` 发字节，也不要求原生视觉；`Record::User` 只带
  `documents: Vec<String>`（路径），在正文下方逐行显示（`push_user_documents`），多个文档上下叠加。
  路径不进会话事件，重放历史时不再显示。
- **一次复制多个文档**：宿主侧 `try_read_clipboard_files` 解析 `CF_HDROP` 的整串名字（双 NUL 结尾），
  全部读出后逐个入框；只取第一个会静默丢掉后两个。

### 事件循环的等待与唤醒

三块刷新把「画不画」省下来了，但事件循环仍要决定「等多久」，这段等待直接加在
「回车 → 首字」与「首字到达 → 上屏」上（`App::poll_budget`）：

- 固定 50ms 节拍在回合进行中最多白等一整个节拍才处理刚到的帧；现在有活动
  （回合在跑、有待轮询的后台结果）时按 `ACTIVE_POLL_INTERVAL`（20ms）短睡；
- 欢迎 Logo（含下方会话徽标的解密扫描）由 `AppState::next_animation_frame` 算出下一帧的到期时刻，
  精确睡到那一刻，既不早醒空转也不掉帧；
- 终端标签页标题不再有动画，因此不参与唤醒：它只在状态标记真的变化时写一次 OSC
  （`AppState::turn_outcome` 记上一个回合的结局，进行中看 `TurnState`）；
- 空闲时还顺手做两件省内存的事（默认开启，可在配置里关掉）：`tick_mcp_idle` 回收闲置
  的 stdio MCP 子进程（`[mcp] idle_release_seconds`，默认 600 秒），`tick_session_release`
  请内核把会话历史缓冲换出（`[ui] session_release_seconds`，默认 1800 秒），下次提交时重放；
- 其余（真正空闲）睡到 `IDLE_POLL_INTERVAL`（250ms），键盘 / 鼠标 / 内核帧仍会立刻唤醒；
- 终端尺寸只在首次与收到 `Event::Resize` 时读一次：Windows 上 `terminal.size()` 是控制台
  往返，不必每帧问；
- Windows 上进程启动时把系统计时器粒度抬到 1ms（`terminal::timer_resolution`，退出恢复）：
  默认粒度约 15.6ms，睡 20ms 实际可能变成 31ms。

以前的 14.3ms/帧 已经超过 16.7ms 的单帧预算，而且是在 20fps 下持续消耗；现在整帧 0.41ms，
而且窗口成本与总行数无关。

正确性由两条回归钉住：`cache_matches_a_full_rebuild_across_every_mutation` 把真实会话里会
出现的变化（流式分片、工具卡全生命周期、展开/收起、清单、子代理窗口受理提示、回滚、
重放、清空、宽度变化…）走一遍，每一步都对拍「增量结果 == 从零重算」；
`cache_recomputes_only_the_stale_records` 用 `ConversationCache::rebuilds`（仅测试可见）
钉住「流式追加只重算一条记录、空转刷新一次都不重算」的性能约定。

## 工具执行层

工具表、参数归一化、Schema 校验与压缩复用内核已搬好的 `omnicrawl-controllers`（数据来自
`omnicrawl/agent/toolkit/tools.py`）；**执行体**与声明生成在 `omnicrawl-host` 的 `tools/` 下，下表是那张表的内容（TUI 按原路径再导出）：

| 工具 | 状态 | 说明 |
| --- | --- | --- |
| `read` | 已实现 | 行窗口、超长行截断、行号与续读 footer；`text` 片段定位已实现 |
| `read_image` | 已实现 | 本机图片读取：拒绝 URL/data URI、相对路径不得越出工作区、按签名识别 PNG/JPEG/GIF/WebP、Base64 编码为视觉附件；图片去向由路由定：原生视觉（`--native-vision` 或配置里的 `native_vision`）直送主模型，配了 `[vision]` 则交给独立视觉模型代理换成文本结论；无论哪条路由，工具卡正文都会把图片显示给用户（见「工具卡里的图片预览」） |
| `image_gen` | 已实现 | OpenAI 兼容 Image API：`/images/generations` 与 `/images/edits`（multipart 参考图），`b64_json` 落盘或按 URL 下载，保存位置支持目录 / 文件名 / 多张编号；未启用时调用给出明确错误（配置来自开关与环境变量，见已知差异） |
| `write_file` | 已实现 | overwrite / append，父目录自动创建 |
| `Edit_file` | 已实现 | count 语义、行尾风格恢复、版本指纹校验、文件锁 + 原子写、错误码 |
| `bash` / `powershell` | 已实现 | 显式解释器（Windows 上 Bash 优先 Git Bash）；默认 120 秒超时，正整数 `timeout_seconds`（示例 1800）可覆盖默认与统一工具超时，按调用独立计时，长服务用 `monitor`；超时或停止终止进程树并回收结果，调用后核查副作用、不自动重试；每条输出流最多暂存 8 MiB（超长留首尾），超长采样落盘 |
| `skill_search` | 已实现 | 按作用域（`all`/`project`/`user`/`enterprise`/`path`）与关键词检索 Skill 索引，只回元数据（`name`、`description`、`scope`、`location`、`score`、`reason`），正文仍用 `read` 打开 `location`；每次调用重扫索引；可选走决策模型重排（`skill_search_rerank`，只对带关键词的检索送审） |
| `monitor` | 已实现 | `start` / `poll` / `stop` / `list`（含 `status`/`log`/`logs`/`read` 别名）后台命令：内存环形缓冲（1000 条、单条 4000 字符切块）、游标增量轮询、最多 20 个并发任务、进程树回收；任务随宿主关闭与回合取消终止 |
| `worklog` | 已实现 | 单一入口 `worklog(action=search/read/write/append/list/delete)`，扁平参数按动作校验：Markdown + frontmatter 工作日志：路径安全（拒绝 `..` 与越界）、读写/覆盖/追加、删除并重建索引（`INDEX.md` 与 `README.md` 拒绝删除）、按字段过滤、分块向量召回与可选重排、向量不可用时回退关键词检索、`INDEX.md` 自动维护；`delete` 进入删除行为审查；默认根 `~/.OmniCrawl/worklog` |
| `memory_search` / `memory_read` / `memory_expand_related` / `memory_write` / `memory_delete` | 已实现（按配置进出表） | 按 `scope` 路由到三处记忆目录，读写与删除交给 `omnicrawl-session` 的 `MemoryStore`（`memory_delete` 删文件并摘除索引条目，未知 id 静默跳过）；`memory_enabled` 缺省开启（与 Python `entry.py` 的 `default=True` 一致），未启用的作用域回「X 级记忆系统未启用。」 |
| `web_search` | 已实现 | 十二家单一引擎 + 混合/均衡：DuckDuckGo / GitHub / arXiv / Hugging Face（抓各自站点的公开搜索页，统一走与 `fetcher` 同款的有头浏览器环境——`omnicrawl-tls` 自研栈的 TLS/HTTP2 指纹与 UA、Client Hints 同源；端点与查询参数逐字对齐、正则解析结果页含 DDG `uddg=` 跳转还原、验证码与 JS 挑战如实报错、网络错误重试）、Tavily / Exa / Firecrawl / AnySearch / TinyFish / DeepSeek / Grok / Keenable（检索接口，Bearer、`x-api-key`、`X-API-Key` 鉴权、缺凭据/鉴权失败如实报错；AnySearch 的 Key 可选，留空按 IP 走匿名额度且请求不带 `Authorization`；TinyFish 走 `GET` 检索接口、Key 必填；Keenable 填不填 Key 都能搜索——填了走 `/v1/search` 按组织限速（10 次/秒、无小时上限），留空走 `/v1/search/public` 并按 IP 限流（1000 次/小时、10 次/秒，与同出口 IP 共享公共池），匿名时请求带 `X-Keenable-Title`）与 `mixed`（混合搜索：并发查询全部可用渠道并按 URL 去重合并，接口型渠道只在配了凭据时参与、AnySearch 始终参与，单路失败如实回报但不影响其余渠道）与 `balanced`（负载均衡：复用 `mixed` 的可用渠道集合，按进程内轮转每次只请求一家，失败或空结果按候选顺序回落下一家，不并发全发）。引擎与各把 API Key 取 `[web_search]` 段；工具参数里的 `engine` 不生效，改引擎只能改设置 |
| `fetcher` | 已实现 | 多 URL 并行抓取、手动跟随 301/302/307/308 与 `<meta refresh>`、内网/本机目标直连、`insecure=true` 跳过证书校验、正文提取（`main` → `article` → `body`，剔除脚本样式）且 HTML5 容错解析 |
| `windows_window` / `windows_control` / `windows_input` / `windows_clipboard` / `windows_screenshot` | 已实现（**不进主代理工具表**） | 桌面模拟操作由专职 Computer Use 子代理全权负责，主代理只持有 `computer_use` 入口（`prompt` 必填，`inherit_context` 可选、缺省继承父对话）；这五个工具由子代理按白名单（`omnicrawl-cli/src/computer_use.rs` 的 `CHILD_TOOLS`）在自己的子回合里声明。能力：窗口枚举/详情/前台激活、控件 UI Automation（Windows PowerShell，含 `action=tree` 整窗控件树：紧凑缩进文本 + 每节点的可用 pattern、值、勾选态、禁用/离屏，一次看清语义结构）、受约束的 SendInput 键鼠、剪贴板文本读写、桌面/区域/窗口截图（GDI 抓屏 + 缩放 + PNG，>5MiB 继续缩小）并作为视觉附件回模型；会改画面的操作（`windows_input`、`windows_window` 的 activate）另附一张操作后前台窗口截图，`windows_control` 的操作改为回读 `state`（值/勾选态/可用操作），只有显式传 `screenshot=true` 才附图 |
| `advisor` | 已实现 | 零参数顾问：判定与分支裁剪复用内核 `controllers::advisor`，运行期用独立 LLM Runtime 做单轮无工具补全（系统提示词取自 `templates/advisor_system.md`），返回 plan/correction/stop 指导；只在 `--advisor-model` 给出、或 `[advisor]` 段配置启用时进表 |
| `update_todos` / `ask_user` / `pause_work` | 已实现 | 由界面侧判定与面板交互 |
| `tts_synthesize` | 已实现 | 通道在 `omnicrawl-tts`（OpenAI `audio/speech` 与 Gemini TTS、长文本切块、音频 I/O），执行体在宿主工具表 `omnicrawl-host/src/tools/registry.rs`；`[tts]` 未启用时工具不进表（与 Python 一致） |
| `subagent` | 由并行内核侧改造覆盖 | `controllers/subagents/*` 与本 crate 的 `subagent_types` 接线正在推进中，本 crate 不重复开工 |

声明由工具表生成：`read` / `Edit_file` / `write_file` 的参数契约在 Python 侧写的是**示例值**，
`tool_parameters_schema`（原在未搬的 `agent/runtime/llm_protocol.py`）按示例推断类型并加
`minProperties` 兜底，本 crate 照搬了这一层，声明与 Python 逐字对齐（有对照数据集钉住）。

搜索类工具用 `ignore` crate 遍历：读 `.gitignore` / `.ignore` / `.rgignore`（非 git 目录也读）、
保留隐藏文件、剪枝受保护路径——与随包 Go 扩展（`native/ocsearch`）声明的语义一致，纯 Rust、无外部二进制。

审批语义与 Python `_approve_tool_call` 对齐：`manual` 模式**只对 shell 命令（`bash` / `powershell`）与非只读 git 操作弹确认**，文件、搜索与后台监控类工具直接放行（`auto` 全部放行）。`auto` 不等于自动同意沙盒外执行。同一批审批完成后工具并发执行，最后按模型调用顺序回观察（顺序与数量都不能变）。`F8` 中断最早一个可停工具，工具卡 `[ 停止 ]` 停止指定调用：`bash`/`powershell` 终止进程树，其他工具仅能停止等待并提示后台可能继续；调用超时或停止后先核查副作用、不自动重试。`Esc` 整轮中断，`F6` 或点 `[ 继续 ]` 让内核从会话进度续跑（`turn.submit` 带 `resume`：按转录重建上下文、摘掉取消占位并重入模型循环，不追加提示词也不新增用户消息；断在模型请求上即原样重发，悬空的工具调用补「已中断」结果），不恢复已终止的进程。

真隔离下，宿主在执行前检查 Bash、PowerShell 和 `monitor start` 的路径及常见构建操作。主命令与诊断命令分别判断。需要在沙盒外执行时，面板显示原因、Shell 和命令。用 ↑↓ 查看长命令，Home 回到顶部。按 Y 允许一次，A 总是允许，N 或 Esc 不允许。没有交互界面、超时或取消时不执行。

“总是允许”仅限本工作区当前会话，前后台、Shell、完整命令组合和判定原因都相同时才会复用。授权覆盖命中的整条命令及其子进程。脚本内部的动态访问可能无法预判，沙盒内失败不会触发宿主重试。

取消只针对当回合：工具表的取消令牌跨回合沿用（重建工具表、切换工作区都不换），按调用派生的子令牌用于 `F8` / 卡片停止，`Esc` 整轮中断会级联取消全部子令牌；新回合提交前（`dispatch_submission` 发 `turn.submit` 之前）会调用 `CancelToken::reset` 清掉上一回合的取消标记（旧子令牌不恢复）。不复位时中断之后继续对话，每个 `bash` / `powershell` 都会在子进程刚起来时被判成「命令已取消」。

内核进程意外退出（崩溃、被外部 `taskkill`、僵死后被杀）时不再「静默自杀」：宿主收尾当前回合、
把原因写进消息流（`Record::Notice`）与运行状态行，并**停在原处**保留现场等一次按键——`Enter` /
`Esc` / `Ctrl+Q` 三者等价，其余按键被冻住（输入框不再收字、也不再往死连接发帧）。
停住而不直接退出，是因为原来 `quit = true` 之后 `main` 画完那一帧就离屏，用户既看不到原因、
也留不住现场；会话数据本就在本地，状态行会一并给出 `omnicrawl --resume <会话 id>` 的恢复写法。
（`tests/host_flow.rs` 钉住了这条：内核断开后 `quit` 仍为假、报告与指引到位、按键后才退出。）

拒绝结果与 Python 对齐：文案取 `user_cancelled_reason`（「用户取消执行：<工具>。」），回观察时带
`error_code = denied`，内核据此把这次拒绝落成会话事件（`tool_call_denied`）。

`monitor` 的后台进程归当前回合：批次派发时记下回合号，`Esc` 取消该回合时只回收本回合启动的任务
（事件里写明「当前回合已取消，后台任务已强制终止。」），宿主退出时回收全部任务。输出只在内存环形缓冲里，
不写持久化日志；模型用游标增量轮询。Windows 上后台进程同样纳入 kill-on-close Job
（`KillOnCloseJob::assign`，与 `bash` / `powershell` 路径同一实现）：宿主正常退出或崩溃时由操作系统
递归回收整棵进程树，`taskkill /T` 只在拿不到 Job（例如当前进程已在不可嵌套的 Job 里）时作退路。
遇到进程已被外部回收、管道写端仍被孤儿持有时，宿主仍会在 5 秒内把任务落成终态
（与 Python 的 `reader.join(timeout=5)` 一致），不会让回合无限期挂在 `running` 上。

## 运行

```bash
cargo build -p omnicrawl-cli              # 先有内核二进制
cargo run -p omnicrawl-tui -- --model deepseek-v4-flash --session-root ../.agent_sessions
```

| 参数 | 默认值 | 说明 |
| --- | --- | --- |
| `--kernel <路径>` | 同目录 `omnicrawl` → PATH | 内核可执行文件 |
| `--model <名称>` | config.toml 的当前模型 | 命令行没给时退回配置（`[llm.active_model]` / `[llm] model`）；两处都没有才报错 |
| `--base-url <地址>` | config.toml 的基地址 | 模型接口基地址 |
| `--api-key-env <变量名>` | `OPENAI_API_KEY` | 凭据只给环境变量名，不进帧 |
| `--session-root <目录>` | 空 | 给了就让内核自己持有会话（转录与压缩） |
| `--context-window <N>` | 空 | 底栏上下文用量上限。[海浪进度条](fonts/README.md)默认使用连续方块，可配置平滑波纹字体 |
| `--approval <manual\|review\|auto>` | config.toml 的 `[approval] mode`（没配时为 `review`） | 命令行给的模式优先；不给时读配置（对齐 Python `load_approval_mode`，含别名与默认值），配置读不出来或取值非法直接报错而不静默降级；`manual` 下非自持工具先弹确认 |
| `--command-timeout <秒>` | `120` | 命令类工具默认超时（只接受正整数，无上限）：单次调用传正整数 `timeout_seconds`（示例 1800）可覆盖默认与统一工具超时，且不受统一工具超时截断 |
| `--tool-timeout <秒>` | `600` | 统一工具超时（上限 3600）：非 shell 工具与未显式指定时限的 shell 按调用独立计时，超时只收口该调用并写成超时观察、回合继续推进，后台结果被丢弃；shell 显式 `timeout_seconds` 可覆盖它 |

按键：`Enter` 提交、`Ctrl+J` 换行、`Esc` 整轮中断（空闲时清空输入）、`F8` 中断最早一个可停工具、`F6` 从会话进度继续、`↑`/`↓`/`PageUp`/`PageDown` 滚动消息区、`Ctrl+L` 清屏、`Ctrl+C` 清空输入、`Ctrl+Q` 退出、`Ctrl+Z` 撤回输入编辑、`Ctrl+Y`（或 `Ctrl+Shift+Z`）复原；审批面板用 `Y`/`N`，提问面板用 `↑`/`↓` 选项 + `Enter` 确认（没有选项时在输入框写答案）。工具卡 `[ 停止 ]` 停止指定调用：`bash`/`powershell` 终止进程树，其他工具仅停止等待并提示；`F6` 或点 `[ 继续 ]` 从会话进度继续，不恢复已终止的进程。鼠标右键点输入框即把剪贴板内容贴到插入点。

## 界面层对映移植（进行中）

Python 的 Textual 工作台（`omnicrawl/ui/`，18,867 行）正按目录逐层对映到 `src/ui/fullscreen/`，
取代早先另写的简化页面（`src/ui/{hud,conversation,composer,panels}.rs`）。约定：目录结构对齐、
行为与视觉对齐为准；Textual 专属机制（CSS 变量表、Select 挂载竞态补丁、门面 monkeypatch）不照搬，
由组件状态、布局函数、事件分派与显式按键处理承接。设置屏（`screens/`，22 个文件）留后续批。

已落地（底座批）：

| Rust 文件 | 对映 Python | 说明 |
| --- | --- | --- |
| `src/ui/fullscreen/text.rs` | Rich `Text` | `StyledText` 分段样式文本、`char_styles`、`to_spans` |
| `src/ui/fullscreen/random.rs` | stdlib `random` | xorshift64\* 随机源（固定种子可复现） |
| `src/ui/fullscreen/terminal/theme.rs` | `terminal/theme.py` | 取色令牌同名同值 + Rich 风格串解析（含 `on <颜色>` 背景语法：`"on #272822"` 必须落到 `bg`，否则代码块会变成暗底暗字） |
| `src/ui/fullscreen/status/hud.rs` | `status/hud.py` | HUD 纯格式化（CTX 占用 / 遥测 / 工作区名；工作区名常色纯白、悬停淡黄） |
| `src/ui/fullscreen/status/indicators.rs` | `status/indicators.py` | 底部 HUD 行装配与排队预览行（组件热区留给装配层） |
| `src/ui/fullscreen/mod.rs` | | `round_half_even`（对映 Python 内建 `round`） |

已落地（渲染批 1）：

| Rust 文件 | 对映 Python | 说明 |
| --- | --- | --- |
| `src/ui/fullscreen/rendering/difflib.rs` | stdlib `difflib` | `SequenceMatcher` 等价子集（`isjunk=None` / `autojunk=False`）：最长匹配块 + 递归队列 + 相邻块合并，opcodes 与 CPython 逐段一致（7 组对照数据集钉住） |
| `src/ui/fullscreen/rendering/tool_diff.rs` | `rendering/tool_diff.py` | 工具卡标题（色点/原名/上下文/状态/耗时）、fetcher 正文过滤、文件变更预览（append/rewrite 预览 + 旁注行号 diff + 80 行截断）、`替换 N 处` 摘要与真实起始行号解析 |
| `src/ui/fullscreen/rendering/widgets.rs` | `rendering/widgets.py`（部分） | 只剩工具卡正文的缩略常量（`MAX_EXPANDED_BODY_LINES` / `HEAD_BODY_LINES` / `TAIL_BODY_LINES` / `BODY_INDENT` / `EXPAND_HINT`），供 `ui/conversation.rs` 使用。原先一并搬运的 `ToolDisclosure` / `AssistantMessage` / `ReasoningDisclosure` / `ConfirmationScreen` / `RuntimeStatus` / `TodoPlan` 组件状态机从未挂载到渲染路径（渲染由 `conversation.rs` 与 `panels.rs` 直接实现），已删除；`indent_body_lines` / `body_hint_text` 与其余零引用常量同样删除 |
| `src/ui/fullscreen/tool_labels.rs` | `ui/tool_labels.py` | 工具显示名与图标表、状态图标、耗时格式化 |

已落地（渲染批 2，工具卡与状态行）：

| Rust 文件 | 对映 Python | 说明 |
| --- | --- | --- |
| `rendering/widgets.rs`（续） | `rendering/widgets.py` | 已删除：`ToolDisclosure`、`RuntimeStatus`、`ConfirmationScreen`、`indent_body_lines` / `body_hint_text` 均无生产调用者。工具卡标题去重、首尾采样与展开/收起现在只有 `conversation.rs` 一份实现 |
| `text.rs`（续） | Rich `Text` | `split_lines` / `join_lines`（保留分段样式），供正文采样与缩进使用 |

已落地（渲染批 3，Markdown 渲染与消息组件）：

| Rust 文件 | 对映 Python | 说明 |
| --- | --- | --- |
| `rendering/markdown.rs` | Rich `Markdown`（RichMarkdown） | 用 `pulldown-cmark`（新增依赖，已确认）解析事件流并映射为样式串：标题（**按级差分级**：H1 加粗+下划线、H2 加粗、H3 及以下加粗+暗色）/段落/列表（含嵌套与任务列表 `☑`/`☐`）/围栏代码块（整块灰底 + 按语言逐 token 高亮，未知语言只加灰底）/行内代码（青字 + 灰底）/粗体/斜体/删除线/链接（下划线 + 蓝）/引用（`│ ` 前缀，**续段同样带竖线**）/分隔线（**按可用列宽铺满**）/表格（**按内容定列宽 + 表头加粗 + 表头下横线 + 列对齐 + 按窗口收紧、超宽单元格以 `…` 收尾**）；`uniform_gray` 对映 `_UniformGrayMarkdown`（保留结构、统一下压为灰阶前景）；`render_markdown_with_width` / `uniform_gray_with_width` 让调用方传入可用列宽，`hanging_indent` 给折行续行提供悬挂缩进列数，`is_code_line` 区分代码正文以免把 `• ` 当列表标记 |
| `rendering/highlight.rs` | Rich `Syntax`（monokai 主题） | 代码块逐 token 高亮：表驱动手写扫描器，色值取 monokai 原值（关键字 `#66d9ef`、函数·类型名 `#a6e22e`、字符串 `#e6db74`、数字 `#ae81ff`、注释 `#75715e` + 斜体、运算符 `#f92672`），覆盖 Rust / Python / JS·TS / JSON / TOML / YAML / Shell / SQL（含别名），块注释与 Python 三引号字符串跨行保留状态；不引入 pygments / syntect |
| `conversation.rs` / `panels.rs` | `rendering/widgets.py`（同语义） | `AssistantMessage`（全量重绘、流式分块首块补 `◇ ` 前缀）与 `ReasoningDisclosure`（增量累积、折叠 5 行、点击切换展开、收口灰阶重绘）的实际实现已由上两处承接，`widgets.rs` 不再保留这两套状态机 |

已落地（渲染批 4，启动画面与欢迎 Logo）：

| Rust 文件 | 对映 Python | 说明 |
| --- | --- | --- |
| `src/ui/splash.rs` | `ui/splash.py` | 启动画面：左侧亮黄 Logo + 右侧圆角日志框（级别标记 `- ` / `! ` / `× ` 按色重绘、内容变化整窗重绘）+ Windows XP 滑块滚动条（滑入/横穿/滑出/空档四阶段）；`StartupLogSink` 线程安全收集、`run_startup_splash` 后台准备 + 主线程渲染、非交互流同步执行、`attach_startup_log_handler` / `report_startup_log` 承接 Python 的 logging 桥 |
| `src/ui/fullscreen/rendering/welcome_logo.rs` | `rendering/welcome_logo.py` | 8 行块字 Logo（字面量与 Python 渲染结果逐字节一致、行首缩进保留）、`LOGO_STYLE` 纯白、静态 `StyledText` |
| `src/ui/fullscreen/rendering/logo_anim.rs` | `rendering/logo_anim.py` | 解密扫描入场动画：行/列错位进度、共享乱码字符集（78 字符）、0.16 闪现概率、进度 1.0 终态快路径；`LogoAnimation` 承接 `app/core.py` 的播放游标（只播一次、播满 24 帧落定静态） |

已落地（渲染批 5，LaTeX 转换）：

| Rust 文件 | 对映 Python | 说明 |
| --- | --- | --- |
| `src/ui/fullscreen/rendering/latex.rs` | `rendering/latex.py` | 行内 `$..$`、块级 `$$..$$` / `\[..\]`、`\(..\)`、数学 fenced block 与整行裸公式统一转 Unicode 近似文本：分数 / 根号 / 上下标 / 希腊字母与符号表 / 矩阵与方程组按列对齐 / 文本样式与重音 / `\mathbb` / 转义符号 / 未知命令保留原文；`$$` 与 fenced 归一化、普通代码围栏占位保护、多余美元收敛、误转义美元恢复；另提供 `split_blocks`（块级分段，供图像渲染管线）与 `has_block_formula`（快速判定）。Python 侧的四处正则（含 `(?<!\\)` / `(?!\$)` 环视）在本层是手写扫描器：语义等价、不引依赖 |

LaTeX 接线：`AssistantMessage`（全量重绘先剥离 `◇ ` 前缀再转换，数学 fenced 必须从行首开始）与 `ReasoningDisclosure`（增量与全量两条路径）在渲染前都走 `latex_to_text`，与 Python 的调用点一一对应。

已落地（输入批，斜杠命令菜单）：

| Rust 文件 | 对映 Python | 说明 |
| --- | --- | --- |
| `src/ui/fullscreen/input/mod.rs` | `input/__init__.py` | 输入区模块出口 |
| `src/ui/fullscreen/input/menu.rs` | `input/menu.py` | 命令菜单逻辑：按 `search` 子串筛选并稳定排序（前缀命中先于子串命中、同级保留统一命令源的产品顺序）、命令名后出现空白改按参数前缀筛选（已输入完整参数不再提示）、完整命令名后追加参数候选、`COMMAND_MENU_VISIBLE_OPTIONS` 可见窗口随选择位滚动、`Up`/`Down` 环绕、`Enter`/`Tab` 只补全而完整命令放行提交、渲染为 `› ` 选中行 + `  · ` 弱化描述段（空白描述折叠为空） |

斜杠命令接线：

- **候选来源**：`src/commands.rs` 的 `command_options()` 取统一命令源的 `registry().options(false)`，启动时交给输入框（`Composer::set_commands`）；输入框每次文本变化自己重刷菜单，不必在每个改动点手动同步。
- **选择键**：菜单开着时 `Up`/`Down` 在候选间移动、`Enter`/`Tab` 只补全而**完整命令放行提交**（否则 `/settings` 这类无参数命令永远打不开）；菜单收起时这些键照旧归输入框与消息区。
- **提交分派**：命中注册表即交给命令层 `dispatch()`，未命中的输入照旧当成一轮对话；生成期间按 `CommandType::immediate()`（纯界面 / 只读查询）当场执行、其余排队。
- **思考折叠**（`/thinking_collapsed on|off`）：折叠只改本机消息流的默认形态（`AppState::set_thinking_collapsed`，会话区整块重排），写回 `ui.thinking_collapsed`，启动期按该键定初值；折叠态每段思考仍只显示最新五行并可单独点击展开，`off` 则整段铺开。隐藏整段思考是另一件事：`ui.show_thinking` 只在启动期读一次，改了要下次启动才生效；`/think off` 属于思考强度、关的是模型的思考，不动这个开关。非 TUI 入口没有折叠开关时如实回一句原因。
- **能力面**（`commands::TuiHostAgent`）按「有什么报什么」实现：审批模式、模型与推理强度（写盘后随 `session.settings` 热更新内核）、思考段显隐（`ui.show_thinking`，只读启动值，改写走配置文件）、思考折叠（`/thinking_collapsed`）、后台任务查询、**会话生命周期与历史**（`/sessions`、`/archives`、`/history`、`/rename`、`/new`、`/archive`、`/resume` 各走一次内核往返）、工作区根、只读 git 探测、评审报告注入、**顾问策略**（`/advisor`：命令层写盘后由宿主同步运行期选项并重建工具表，顾问工具即时进出表）、**记忆清理**（`/memory:clean`：按项目 → 会话 → 用户清理过期记忆）、**工作区切换**（`/workspace`：见下文「工作区切换」）可用。`/skills` 与本地 API 同口径：宿主自己按工作区发现 Skill 目录。
- **工作区切换**（`/workspace <路径>`）：宿主按 Python `WorkspaceSwitchingMixin` 的主体重排运行态——解析校验目标目录 → **子 Agent 排空**（活跃任务逐个 `subagent.query cancel` 并轮询到退出，超期报 `subagent_drain_error`）→ **pending worktree 拦阻**（`subagent.query list_worktrees` + `pending_worktrees_error`）→ 本地预备新工具表（含新工作区的 MCP 连接与全新后台任务管理器）与提示词运行时（**候选装配在工作线程**，见下文「慢命令」）→ 关闭旧工作区的 MCP 与后台任务 → 暂定/恢复 `monitor` 轮询并废弃旧游标 → 提交新状态 → 下发 `session.settings`（新工具表与上下文消息）并请内核在同一会话转录 `workspace_switched`。切换是事务式的：候选装配失败时旧运行态原样保留。
- **会话状态的唯一真相在内核**：`App` 只记一个 `session_id`（握手回包的 `result.session_id` 给出，各会话命令的回执再校准）。`/resume` 换会话时先读一次会话列表，把运行中的工作区切到该会话**最后一次所在**的根（索引里的 `workspace_root` 由内核在 `workspace_switched` 时同步更新）——走的是 `/workspace` 同一条门禁与事务：回合进行中、子 Agent 未排空或有未处理 worktree 时按同一套文案拒绝，记录目录已不存在时只跳过跟随。之后切会话与 `/undo` 都向内核索取 `session.events`（回退投影后的**完整**有效事件流，`limit: None`，不再只取末尾 2000 事件；其他类型的条数限制不变）并用 `AppState::replay_events` 重建对话视图——消息、工具卡（含未收口/被拒绝的收口文案）、计划清单、SubAgent 窗口受理提示与压缩边界都按事件重建，而不是只投影 user/assistant 文本；回执里的 `history` 只在事件流读不到时兜底（`AppState::replay_history`）。默认会话根与 Python、本地 API 同址（`~/.OmniCrawl/.agent_sessions`），`--session-root` 可覆盖。握手时下发的 `session` 块带齐**记忆根与整段压缩策略**：`memory_root` 取用户数据根（`[memory] enabled` 缺省开启时），`compaction` 由 `[context_compaction]` 整段映射（触发阈值优先按当前窗口的百分比换算，`target_summary_tokens = 0` 原样传「不限预算」）—— 内核不读配置文件，不给就等于回落默认值（摘要预算 2000 token、记忆回写关闭），用户配置形同没写。
  内核按 Python 的口径把工具事件一并落进转录：每次模型请求工具先落 `tool_call_requested`（公开参数 + 本批 assistant 原文的 `assistant_content` / 思考回传字段 / `function_name`），整批执行且输出预算/视觉/压缩处理过之后落 `tool_result`（`output` 展示全文、`model_output` 模型可见输出，超长输出由会话存储落 artifact），被拒绝的调用另有 `tool_call_denied`；因此回放出的历史页能还原工具卡，`/undo` 的 `event_ids` 也自然覆盖这些事件。已知缺口只剩两处：`tool_call_approved` 仍未落盘（审批在宿主侧完成，协议里还没有宿主→内核的审批通知），以及宿主协议观察不带 `ui_artifact`，事件里按 Python 缺省写 `{}`。子代理内部的工具调用**不落父会话**（Python 的 `persist_session_events=False` 口径）。
- **异步内核往返**：命令层的接口是同步的、内核链路是异步帧，因此 `/undo`、`/compact` 与 `/review` 由宿主在进命令层之前拦下、异步下发（响应按请求 id 回填，状态行随回执收起）。`/review` 必须走异步：评审子 Agent 的工具批次要回到宿主执行，同步等待会与 `tool.batch` 互相卡死；它先在宿主侧跑 git 预检（复用命令层的 `check_review_preconditions`），回执到了先渲染报告、再发一条 `session.append` 把报告注入内核上下文（下一轮请求可见）。
- **同步往返**：只读或本地毫秒级的几条用宿主侧快速往返（`/tasks`、`/task`、`/sessions`、`/archives`、`/history`、`/rename`、`/new`、`/archive`、`/resume`）；等待期间让路的帧收进 `deferred_frames`，下次 `drain_frames` 按原顺序处理，通知不丢。
- **慢命令**（对映 Python `CommandOutcome.execution == "slow"`）：命令层的延迟执行体是同步接口，`App` 又不跨线程共享，因此宿主直接接管真正慢的两条并只把慢的那一段放进线程——`/workspace` 的候选装配（工具表 + MCP + 提示词运行时）在工作线程、提交与内核下发仍在主线程（`App::tick_slow_command` 每帧取回结果）；`/mcp` 的状态文本也在工作线程读（`format_status` 会触发 MCP 发现与连接）。两条都在后台期间把状态行改成「正在准备新工作区…」/「正在读取 MCP 状态」，并在途时拒绝第二条慢命令。其余命令（含 `/undo`、`/compact`、`/review`）走宿主的内核往返或内联延迟体。

已落地（子代理独立窗口，取代原先的进度树与 `/review` 内联对话面板）：

| Rust 文件 | 说明 |
| --- | --- |
| `src/subagent_window.rs` | 按 `batch_id` 把 `subagent.task.*` / `subagent.turn.text` / `subagent.tool.*` 追加成一个 JSONL 流水（`~/.omnicrawl/logs/subagents/<batch_id>.jsonl`），批次首次出现时用 `CREATE_NEW_CONSOLE` 拉起 `omnicrawl-tui --subagent-window <流水>` 子进程；`run_window` 是窗口进程主体，尾随流水并把事件重建成 `AppState` 的会话记录（过程文本 → `Record::Assistant`、工具 → 与主代理同形的 `ToolCard`、任务终态 → `Record::Notice`），再走**同一个** `ui::render` 渲染整页 |
| `src/state.rs` | 子代理事件全部转交 `AppState::subagent_window`；主会话只在新批次开窗时补一条 `Record::SubagentWindow` 受理提示（批次号 + 流水路径），其余事件不再进消息流。子代理的 `tool.batch` 走 `start_subagent_batch`（安静批次）：照旧执行并回填观察，但不在主会话挂工具卡，避免子代理的过程混进主代理的消息区。`AppState` 另开放 `subagent_text` / `subagent_tool_started` / `subagent_tool_completed` / `set_subagent_running` 供窗口进程重建记录 |
| `src/ui/conversation.rs` | 受理提示按 `· ` 提示行渲染，不参与点击命中 |
| `src/app.rs` / `src/main.rs` | `main.rs` 认 `--subagent-window` 子命令（不连内核、不进全屏）；`App::tick_subagent_trees` 现在只推进状态行与运行中卡片的耗时 |

窗口进程的页面构成与主代理一致：会话区（过程文本、工具卡）、输入区方框（状态行写上边框，内容为 `子代理 · <批次> · 完成/总数`）、底部单行 HUD 都由 `ui::render` 画，只换了一份 `AppState`。窗口进程不接输入，因此不启用鼠标/焦点报告，也不做控制台自愈。

窗口进程与主会话解耦：关掉窗口不影响任务，流水留在磁盘上可回看或自己重开；非 Windows 平台没有「新建控制台」语义，宿主只落流水，用户可在支持多窗口的终端里自行 `omnicrawl-tui --subagent-window <文件>`。子代理的过程流由内核侧 `stream_conversation` 开关控制（`kind: "stream_conversation"`），三个入口（同步批次、`action=spawn` 后台批次、`/review` 的 `subagent.run`）都已打开。

启动画面接线：`main.rs` 把内核进程、工具表与 MCP 能力、内核握手整体放进后台准备线程，进备用屏幕之前在普通屏幕上显示 splash；
准备失败立即收画面并把错误交给普通终端打印，准备线程 panic 同样先复位终端再原样抛出（对映 Python worker 的 `except BaseException` + `has_error()` 提前收画面）。

欢迎 Logo 接线：空会话（尚无任何记录）时 `ui/conversation.rs` 只渲染 Logo，首条记录进来即让位，清空会话后重新出现（此时动画已落定为静态字形）。

已落地（交互批：排队预览、鼠标与输入自愈）：

| Rust 文件 | 对映 Python | 说明 |
| --- | --- | --- |
| `src/ui/queue.rs` | `status/indicators.py` 的 `PendingQueue` / `QueueDelete` / `QueueToggle` | 排队预览条（标题 + FIFO 摘要行 + 行尾 `[ DELETE ]` 热区 + 展开/收起提示行）；摘要只取首行并压缩空白，**按框内真实列宽折行**（一条消息最多 3 行物理行，超出以 `…` 收尾），行数、渲染与鼠标命中读同一份排版结果，一条消息折开的每一行都是它的撤回热区 |
| `src/ui/conversation.rs` | `rendering/widgets.py` 的 `ToolDisclosure` / `ReasoningDisclosure` 点击 | 每条显示行携带 `LineHit`（提示行 / 卡片 / 思考段）；`collapsed_body` 按「有效行」首尾各 2 行采样，提示行文案 `点击展开 N 行`；`hit_test` 按窗口起止下标把区内行号换算成绝对行号 |
| `src/ui/hud.rs` | `status/hud.py` 的内容驱动分段 | 不再用固定列宽：分段贴齐、超长值 `compact_hud_value` 截断、窄屏逐段收缩（版本号优先保留），任何宽度都恰好填满一行 |
| `src/ui/fullscreen/terminal/console_heal.rs` | `terminal/handling.py` 的 `_restore_windows_vt_input_mode_if_needed` | 控制台模式自愈（只声明 `GetStdHandle`/`GetConsoleMode`/`SetConsoleMode`，不引入 `windows-sys` 到 TUI）；目标值是 crossterm 鼠标捕获的整值 `0x0098`，不是 Python 的 VT 输入位 |
| `src/main.rs` | `terminal/handling.py` 的周期看门狗 | 切备用屏幕时开鼠标与焦点报告（`Drop` 里关掉），每秒核对一次控制台模式，恢复后重发协议序列；每帧把终端区域交给 `App::set_viewport` 供命中判定；绘制完把隐藏的终端光标移到输入框插入点（输入法候选窗的落点，`settle_terminal_cursor`） |
| `src/ui/mod.rs` | | `ui::layout` + `UiAreas`：渲染与鼠标命中共用同一套区域计算 |

终端模式自愈与 Python 的**必守差异**：目标模式必须与 crossterm 自己设的值整值一致。crossterm 0.29 的 Windows 事件源走
win32 控制台记录路径（`INPUT_RECORD` 交给 `handle_key_event` / `handle_mouse_event`），**不需要** VT 输入位；它的
`EnableMouseCapture` 是把模式整体覆盖成 `0x0010 | 0x0080 | 0x0008`（`ENABLE_MOUSE_MODE` = `0x0098`）。
Python 侧要求 `ENABLE_VIRTUAL_TERMINAL_INPUT` 是因为那是 Textual 的 VT 驱动——照抄到 crossterm 上会让自愈与鼠标捕获
互相覆盖：自愈补 VT 位 → 重发鼠标捕获又抹掉 → 下一秒再次判定「被外部重置」，界面上刷满提示（曾真实报障）。
因此这里的目标值就是 `0x0098`（顺带压掉了快速编辑/回显/行输入/处理输入位），并有编译期断言与单测锁住它。
轮询间隔 1 秒；提示另做限流（`NOTICE_MIN_INTERVAL` 一分钟内只提示一次），恢复本身照常执行。
Python 的「工具子进程结束就立刻核对」相当于把这一秒的窗口收到工具结束时刻。

已知差异：

- 鼠标滚轮一格按 3 行推进（Textual 的滚轮步长）；设置面板的点击与悬停已接线（见下文「设置批」）；
- `rgba(...)` 令牌只取 RGB 分量：ratatui 无 alpha 混合，Python 侧由 Textual 与终端底色混合；
- `difflib` 等价层自实现（不引入 diff crate）：与 CPython 在 7 组对照用例上 opcodes 逐段一致，未覆盖 `isjunk` / `autojunk` 路径（Python 侧两处均传 `autojunk=False` 且无 junk 函数）；
- Markdown 渲染为**近似样式映射**：走 `pulldown-cmark` 事件流 + 本项目主题令牌，不复刻 Rich 的 Markdown 主题（各段精确色值、标题色相不同）；代码块已做逐 token 高亮（`rendering/highlight.rs`，色值取 monokai 原值），但分词是手写扫描器、不是 pygments 等价：只覆盖 8 门常见语言（其余语言保持整块灰底），且不处理 f-string 内部表达式、Rust 宏体内部、正则字面量等嵌套分词，未知 token 一律落回纯文本；
- Markdown 表格使用单线外框、列分隔线和表头分隔线。每格左右各留一格，按终端显示宽度排版，优先收窄长列并折行。空间不足时先去掉内边距，仍放不下时按行逐格显示。`ENABLE_GFM` 未开，因此 `> [!NOTE]` 这类告警框按普通引用渲染。脚注、定义列表、上下标同样未开，按普通文本落盘。
- Markdown 链接除蓝色下划线外，还把目标地址以 OSC 8 超链接序列写进已渲染的终端缓冲（按列区间注入每行链接文字的首尾格，折行与表格折行各自成段）。终端据此把链接文字当作可点击目标，Pebrel 下 CTRL+左键可直接打开浏览器；`ratatui` 的 `Span` 会过滤控制字符，因此注入发生在缓冲层而非样式文本里。
- 段内软换行（段内单换行）在两侧都是宽字符（CJK/全角）时**不补空格**：汉字之间本无词距，插一个空格会让中文正文看起来像被拆成两段。Rich 与 CommonMark 都一律补空格，这是本项目相对 Python 侧的一处**有意差异**；中英混排仍保留英文那一侧的空格，硬换行（行尾两个空格或 `\`）仍是真的换行；
- 列表项与引用块的续行按行首结构前缀做**悬挂缩进**（圆点/序号换成等宽空白、引用竖线照抄），代码块正文不吃这套缩进；
- **LaTeX 转换层已接入**（`rendering/latex.rs`）：AI 回复与思考在渲染前都走 `latex_to_text`。两处 Unicode 细节与 Python 有出入，且都只作用于启发式判定：裸公式行的 `str.isdigit()` 用 `char::is_numeric()` 近似、`str.isalpha()` 用 `char::is_alphabetic()`，`str.strip()` 用 `str::trim()`；
- 启动画面的日志桥改为显式上报：Python 给 root logger 挂 `logging.Handler`（只转发 WARNING/ERROR），Rust 无 logging 框架，由 `report_startup_log` 承担——有桥时写日志框且不落 stderr（避免打乱画面），无桥时回落 stderr（管道/测试下诊断不丢）；`logo_anim` 的随机源同样是内部 xorshift64\*；
- 终端尺寸不做环境变量回退：`shutil.get_terminal_size` 会先读 `COLUMNS`/`LINES`，Rust 直接问终端（`crossterm::terminal::size`），取不到时同样回落 80x24；
- 欢迎 Logo 动画按「起始时刻 → 经过时间」换算帧号（Python 用 Textual 定时器计次推进）：总帧数（24）与落定时刻（1.2s）一致，首帧是进度 0 的纯乱码帧（Python 首帧为 1/24）；
- 渲染入口（`src/ui/mod.rs::render`）已是工作台本体：消息流 / 任务清单 / 面板 / 底部单行 HUD / 输入卡与补全菜单各一模块，设置页与文件选择弹层另行接管整屏。
- **页面版式已按 Python 当前版对齐**（主页面，不含设置屏）：底部单行 HUD（遥测 + 工作区路径；模型与开关改在欢迎 Logo 下方的会话徽标里）、悬浮圆角输入卡（占位文案 `› 输入消息或 / 命令`）、用户消息的青色 `◆` 与续行细线、思考块暗底、无边框工具卡（`●` 状态点 + 缩进正文）与会话流内的运行状态行；设置屏与审批/提问面板沿用原样式。
- **工具卡正文与 Python 同一来源**：正文不再用「工具输出拆行」，而是走对映层 `tool_diff::tool_disclosure_body` —— `write_file`/`Edit_file` 从**参数**画出旁注行号 diff（运行中就能看到）且豁免五行折叠，`fetcher` 只留 URL/状态/标题，`read` 与记忆/工作日志类工具正文**为空且不出现提示行**，其余工具原样输出；超宽行按显示宽度**软折行**（对映 Textual 的默认 `text-wrap`，不再截断加 `…`），空行不加缩进（对映 `_indent_body_lines`），**续行保持同一结构缩进**（带旁注行号的正文折行后不落回行首、始终对齐在行号右边），缩略态点卡片不再展开（只提醒示行展开，与 Python `ToolDisclosure.on_click` 一致）。
- 工具卡的两处非视觉差异：Python 在终态后按 12 块 × 30ms 释放正文（逐行出现的观感），Rust 一次铺满；Python 渲染完会清空 `arguments`/`result_text` 省内存，Rust 保留（展开/收起需要正文源）。

## 本阶段（骨架）的边界

主窗口和子代理窗口都支持拖动会话区右侧的滚动条。按住滑块时保留原阅读位置，点击轨道可跳转，
松手时按最终落点更新。拖到顶端可查看最早的记录，拖到底端会恢复跟随最新输出。
重复收到同一行的拖动事件时，跳过布局计算和重绘。拖选复制的结果显示在
**输入框上方那一行**（`ui/mod.rs` 的 `notice` 条带，3 秒后自散，见 `NOTICE_LINE_LINGER`）。

**上下文装配失败会显式提示**：`initialize` / 切工作区推送 `context_messages` 时，如果装配失败
（例如工作区的 `AGENTS.md` 不是 UTF-8），以前是 `unwrap_or_default()` 静默丢空——模型拿不到
项目规范 / Skill / 运行环境，看起来就像「系统提示词没生效」；现在会在会话流里明确写出
「上下文装配失败：…」，并且只发系统提示词与历史。

**粘贴折叠**（对映 Python `editing.py` 的 `_compact_paste_if_needed`）：终端粘贴超过 5 行
（`PASTE_COMPACT_LINE_THRESHOLD`）时，输入框里只放一个 `[粘贴 #n +N 行]` 占位符，原文按序号存着，
**提交时还原成真实内容**（`take()` / `expanded_text()`）；行数按编辑器语义数（末尾空行也算一行），
粘贴里的 CRLF/CR 先归一化成 LF。空粘贴与 ≤ 5 行的短粘贴仍逐字插入。
刻意差异：Python 只做了「折起来 + 提交时展开」，**退格仍然是逐字符删**；Rust 把占位符当一格原子，
`Backspace` / `Delete` 碰到它就整块删掉，`←` / `→` 也整块跳（用户要求，改起来更顺手）。

**启动页**：准备完成后的停留从 0.5s 调到 **1s**（`SPLASH_HOLD_AFTER_DONE_SECONDS`），方便看清日志；
工具声明数进启动页右侧的日志框，**不写进对话流**——否则会作为 notice 记入消息流，
把首屏的 OmniCrawl 块状 Logo 顶掉。

**终端不支持 bracketed paste 时的粘贴兜底**（`src/paste.rs`）：conhost 等终端不发 bracketed paste 序列，
粘贴会退化成一串普通按键，其中的换行被当成 `Enter`——于是「第一行被提交、后面的行逐条排队」。
事件循环把**一帧内读到的按键全收进来一起判**（`poll(0)` 循环，不依赖按键间隔），
再交给 `PasteTracker`。判定以 Python 侧为准（`terminal/handling.py`）：**按键流规范化后与系统剪贴板
逐字比对**，相等才当一次粘贴——比「看起来像多行」的形状推断可靠得多。三层语义：
完整匹配 → 一次 `Event::Paste` 走折叠路径；只是剪贴板的**严格前缀** → 挂起等下一批
（大文本粘贴会被控制台按批次切开，不挂起就会在换行处被拆成多次提交）；既非前缀也非完整匹配 →
立刻按普通输入处理。挂起有双档超时（对映 Python `PASTE_PREFIX_TIMEOUT` /
`PASTE_SINGLE_LINE_PREFIX_TIMEOUT`）：只见到「首行 + 换行」时 50ms 快速回退（它也可能只是用户按了
`Enter`，否则提交像卡住），已见到第二行内容后放宽到 500ms。挂起期间按 Control 类快捷键会立刻
把已挂起的按键一并交回正常路径，Ctrl+C / Esc 不会「按了没反应」。剪贴板读不到（非 Windows、
被其它进程占用、内容不是文本）时退回形状判定：两个以上换行、或换行两侧都有文字、或无换行但
连续按键 ≥ 8 个。keyup / repeat 既不参与判定也不重放。

**设置面板里的粘贴**（`SettingsState::paste`）：面板是模态页，`Event::Paste`（bracketed paste）
必须落进正在编辑的字段，否则凭据这类长文本只能逐字符敲。语义与 Textual `Input::_on_paste` 一致：
**只取首行**（设置字段都是单行框，换行不能变成提交），字段还没进输入态时按字段类型自动进入
（开关与候选字段不接收、返回 `false`）。焦点还在左边一级列表时一律拒收：那边没有输入框。
覆盖表单页（含联网搜索九把凭据）、模型渠道表单、决策渠道表单、MCP Server 编辑器与 TTS 页；
凭据字段的缓冲仍从空起步，空提交＝不改动（要删掉已存凭据按 `Del`）。

**思考内容的流式回传**：内核按增量逐段发 `turn.reasoning_delta`（与 Python 同口径），
但增量里的思考字段名不只 `reasoning_content`——有的网关用 `reasoning`、有的用 `thinking`，
OpenRouter 走 `reasoning_details` 数组；早先只认第一个，用其它字段名的网关会把整段思考丢掉
（现象就是「有时没有流式思考」）。现在四种都认，同一帧里按优先级只取一个，不重复。

**思考段的铺开节奏**（`ReasoningReveal`，`state/selection.rs`）：到达是**按片**的，但网络会把
多片叠在同一帧里投递，逐片立刻整段重绘就会「一次蹦出好几行」。这里只记「已显现到第几个
字符」，渲染层按它截断，本帧推进一点，内容于是连续铺开。三条口径：

- **首片立刻整片可见**（`start(index, first)`）。以前首片把 `revealed` 归零，于是永远先空一帧
  再由显现器追上来——慢流（模型逐字吐）时看上去就是「卡一下才出字」，用户报的「思考未流式
  显示、而是一口气输出」正出在这里。
- **按经过时间与积压推进**（`advance(now)`）。最低速率为每秒 200 字符；积压增大时按
  `REASONING_REVEAL_CATCHUP = 100ms` 的追赶窗口加速，不再受固定单帧字符上限限制，避免
  高速模型已经输出大量思考而画面仍缓慢打字。没有经过时间就不额外推进，不足一字符的时间
  保留到下一帧，正常流仍平滑显现。
- **回合收口用 `catch_up` 而不是 `settle`**。`settle` 会一次性把 backlog 置为全文，最后一整段
  思考因此在收口那一瞬整块出现——这是「一口气输出」的第二个来源。`catch_up` 只把已到达的
  部分补到最新并保持跟踪，收口后仍有增量（工具批次之后接着生成）时照常按节奏铺开。
  真正该当场给全文并停止揭示的是**用户动作**：展开/收起、回放历史、切换思考显示/折叠开关。

**没有思考内容就不留思考块**：空增量（`turn.reasoning_delta` 里 `text` 为空）在
`AppState::append_streamed` 直接丢掉，不立记录；已经有了记录时也不追加空串。渲染这一侧还有
第二道闸：`reasoning_has_content` 按「有没有字母或数字」判断（CJK 也算字母），空串、空白，
以及 `"""` / `…` / `...` 这类占位标点都算没有内容，整条记录连它上面那行分隔空行一起不占位。
曾经的现象是一块空暗带 + 一行「⋯ 思考」，点开什么也没有——渠道在思考开始/结束时送来一片
空串（有的把占位写成三个引号）就会这样。

**流式工具调用**：模型还在写参数时，`turn.tool_call_started` 就把卡片立起来，
`turn.tool_call_arguments` 的分片逐段补进标题与正文（`write_file` / `Edit_file` 的内容预览
跟着长，**不是**等整段参数到齐再一次性画出来）；批次执行时宿主的 `tool.started` 用同一
`call_id` 就地更新这张卡片，卡片不会重复、也不会闪一下重排。参数是半截 JSON 时走容错解析
（先正常解析，失败就补未闭合的引号/对象，再退化成截到最后一个完整字段）。

**内部定调的调用也会收口**：`update_todos` / `pause_work` / `ask_user` 由批次推进逻辑在
宿主内直接写结果（`PendingBatch::advance` / `answer`），从不经过执行层，也就永远走不到
「执行完成」回调——卡片会停在 `调用中` 并且计时一直涨。宿主在每次推进批次前调
`AppState::settle_internal_batch_calls()` 把这些调用补上终态（回答后的 ask_user 是
`✓ 成功`，正文带用户的回答）；回合结束/失败时仍停在 `调用中` 的卡片统一收口为失败并补一句
「工具调用在回合结束前未收到结果。」。

**状态行的位置与配色**：运行状态画在输入区方框的**上边框**上，整行右移一格（不贴着 `╭`）；
状态文字白色加粗，只有 `[ ESC ]` 是灰色（`DarkGray`），鼠标悬停时转黄加粗。`[ ESC ]` 的
格子由渲染路径登记（`AppState::runtime_esc_area`，渲染只拿 `&AppState`，所以用 `Cell`），
鼠标点它等同按键盘 Esc（取消回合，不受「等审批」限制）。

**状态行的两条刷新约束**：状态行属于**输入块**，所以凡是写它的路径都必须走
`AppState::set_status` 置脏输入块——`turn.status` / `turn.retry_status` / `turn.protocol_wait`
以前直接给 `state.status` 赋值，三块刷新判定「没变」就让事件循环整帧跳过绘制，状态文字
停在旧值上不刷新（用户报的「模型重试后状态不自动刷新」）。另外这条提示只描述「此刻在等
什么」（正在重试第 N 次、等待协议、网关降级），模型重新出内容（`turn.delta` /
`turn.reasoning_delta`）或开始写工具参数（`turn.tool_call_started`）时就该让位回运行态，
否则它会一直停在那句话上直到回合结束（对映 Python 在每片增量里重设「正在思考 / 正在回复」）；
让位只在回合进行中发生，慢命令在空闲时写的「正在评审」不会被顶掉。

**压缩失败的提示**：`turn.tool_output_compression` 的 `failed` 阶段会带来内核备好的文案
（`压缩超时（…）/ 压缩失败…`），卡片上用**红色**显示，与灰色的正常计量提示区分。

**会话区提示（`turn.notice`）**：出网脱敏的还原告警（`检测到 N 处疑似畸形脱敏占位符…`、
`模型返回了未注册的…`）说的是**已经落到对话里**的内容，因此内核把它发成 `turn.notice` 而不是
`turn.status`，宿主写进会话流（`Record::Notice`，灰色一行），**不占用**输入框上边框的运行状态行——
否则这条提示会顶掉「正在调用」，让人以为回合停了。其余告警（网关降级重试等）仍是进行中的
状态，继续走状态行。

**一张卡片一条调用**：流式阶段立过卡片后，批次执行时**就地更新同一张卡片**
（同一 `call_id` 只保留一张），不会出现「流式那张永远停在 `调用中`」——这正是用户报的
「工具调用一直不结束 / 没完就开下一轮」的成因。回合结束时仍停在 `调用中` 的卡片会统一收口成
失败并补一句「工具调用在回合结束前未收到结果。」，不会再无限转圈。

**整批打包**：同一回合里的并发工具调用由宿主并行执行，但**等整批都回填**才打包成观察交回内核
（`PendingBatch::is_ready` = 每条都有结果），内核拿到整批后才会发下一轮模型请求；
任何一条没回来都不会提前进入下一轮。

**压缩边界**：三条链路（上下文压缩、逐批工具输出压缩、决策模型标记淘汰）共用同一句
`已压缩：N Token`（`turn.notice`），都落在会话区、画成一行灰色提示（`Record::Notice`；
上下文压缩沿用 Python 的 `compact-message` 灰字口径）。**没有净省就不出现**：内核侧按
净省 ≤ 0 返回空，实时与回放都据此跳过，因此会话区不会出现「0 Token」。**不写状态行**：状态行在
`turn.finished` 时清掉，边界只能留在对话流里。

逐批工具输出压缩与决策模型淘汰**在批次中途都不出提示**（它们发生在回合运行中，逐批抖一行
会把计量撒在工具卡后面）：两笔净省由内核按回合累加，**回合结束才出一行**。回放时上下文压缩
按 `compact_summary` 画「会话压缩摘要：」正文，合并计量按 `turn_compaction` 的 `saved_tokens`
重建同一行；旧会话没有该事件，仍退回按 `tool_call_summary` 的 `raw_chars` / `summary_chars`
折算、按 `tool_call_eviction` 的 `saved_tokens` 原样重建（事件流里那些工具事件已被投影剔除，
不再画成卡片）。

**压缩链的顺序**：淘汰与工具调用压缩都在回合**运行过程中逐批**发生（每批工具执行后、下一批
开始前对「刚变老的那一批」决策一次），回合收尾只做非工具部分的上下文压缩 → 两段拼成一条
assistant 消息。决策模型可用时由它裁决淘汰，不可用时自动回退到非决策模型的逐批压缩。

**压缩期间的状态行**：压缩边界走会话区，但「此刻正在压缩」仍要写状态行——摘要请求是压缩
路径上唯一的秒级操作，阈值触发的压缩又挂在回合收尾（`turn.finished` 之前），不报进度的话
这几秒钟界面上什么都看不到。内核在**确定要压缩、请求发出之前**发一条 `turn.status`
（`上下文压缩中…`），TUI 侧显式 `/compact` 用同一份文案，因此状态行不会在两种说法之间跳。

**工具输出压缩的卡片提示**：`turn.tool_output_compression` 的 `started` / `failed` 阶段仍画在
卡片上（`正在压缩…`、压缩超时/失败文案），`finished` 则用携带的**压缩后正文替换**卡片里的
原始输出（用户要求「压缩后替换原内容」）——不再往卡片上加「已压缩 a → b 字符」那一行，
省下的量由回合末的合并计量统一回答。
工具调用处于运行态时一律用流式阶段的半截参数做预览，进入终态后改用卡片自己的真实参数与
结果——避免出现「已经完成却还显示调用中/预览」的错位。

**压缩后的遥测刷新**：底部 HUD 的上下文占用与 ↑ 来自 `turn.token_usage`（最近一次模型请求的用量），
而压缩发生在回合收尾、模型请求之后——不刷新就会一直显示已被替换掉的旧上下文大小。两条压缩路径
都把压缩后的上下文 Token（稳定上下文 + 重建后的运行期历史）带给宿主，`AppState::refresh_after_compaction`
据此把 ↑/CTX 换成新值、把 ↓/† 清零（它们属于那一次已经过去的请求，缓存率随之回到 `CH0%`）：

| 路径 | 承载 |
| --- | --- |
| 上下文压缩（阈值 / 溢出恢复） | `turn.context_compaction.post_compaction_context_tokens` |
| 回合末工具调用压缩 | `turn.finished.post_compaction_context_tokens` |
| 显式 `/compact` | `session.compact` 回执的 `post_compaction_context_tokens` |

字段缺失（该回合没有压缩，或没有模型配置算不出稳定上下文）时遥测维持原值不动。

**标题换行**：工具卡标题（`● bash ls -la …`）超宽时**换行**而不是省略号截断，续行缩进到
参数起始列（`ls` 正下方），参数列表能对齐着读。

**用户消息**以青色 `◆` 起行，正文沿用终端前景色。文档路径与图片缩略图紧接正文，点击缩略图打开原图。拖选复制会跳过左侧的菱形和细线，保留正文缩进。

会话区用 `split_suggestion` 从原始消息末尾拆出 Skill 建议，排在附件之后。名称用 `·` 分隔，优先整项换行，超长单项才按显示列折行。实时消息和历史回放使用同一版式。

![用户消息在 66 列和 39 列下的排版](docs/user-message.png)

预览根据 Ratatui 测试缓冲区绘制，使用示例图片和深色配色。实际字体和 ANSI 颜色由终端决定。

**输入区方框**：任务清单 / 排队预览 / 瞬时提示 / 命令菜单 / 输入本体**共用一个圆角方框**
（对映 Python `#composer-wrap`），不再裸在屏幕上；运行状态 `⠋ 正在调用 [ ESC ]` 写在方框的
**上边框**上（`-------⠋ 正在调用[ESC]-------`，用 `Block::title_top`），不再作为会话流里的
一行。会话区不设显示行数上限（原 2000 行限制已解除），可从最新滚到最初且单条超长正文完整显示；底部 HUD 只跟随遥测，不再换页。

**计划清单属于这一屏的会话现场**：整视图重建（`/new` 的 `clear_conversation`、`/resume` 与
`/undo` 的 `replay_events` / `replay_history`）都必须把清单一并复位并置脏输入块——它画在
输入框上方，视图空了还挂着上一段任务的步骤就是自相矛盾（用户报的「`/new` 之后计划任务不刷新」
即此）；事件流里真有 `update_todos` 时由重放再写回来（对映 Python
`_clear_conversation_view()` 里的 `_clear_todo_plan()`）。

**输入卡**：与会话区之间**不再留空行**（CSS 的 `margin: 1 0 0 0` 已去掉，按用户要求）；
内容**紧贴左右边框**（去掉 CSS 的 `padding: 0 2` / `0 1`，只留 1 格边框）；
内容超过 5 行时右侧画与消息区同款的细线滚动条（`█` 滑块，透明轨道）；光标由自绘的**绿色粗块**
（亮绿底黑字，宽字符连占位格一起染）代替终端光标，按 `CARET_BLINK_INTERVAL`（500ms）可见/隐藏
交替闪烁，键盘与粘贴重置为可见；空输入时光标停在占位提示符 `› ` 之后，不盖住箭头。

**多行输入可用鼠标滚轮翻看**：滚轮落点在输入框正文区（`ui::composer::text_rect`，与点选同一套
命中）且内容超出 5 行时滚的是输入框——`Composer::scroll_rows` 把窗口起点存进 `scroll`
（`Some` 表示不再跟随光标），一格三行、上下都夹在 `[0, 总行数 - 5]` 内；插入点被翻出窗口时
不画粗块、也不再登记终端光标（那一行并不是插入点）。翻过之后**一编辑或一移光标就回到跟随**
（`refresh_menu` / 四个 `move_*` / 点选拖选都调 `follow_caret`），否则插入点停在窗口外、用户
敲的字看不见。内容装得下时 `scroll_rows` 返回 `false`，滚轮照旧滚消息区；落点不在正文区
（边框、会话区）也一样。

**输入框可撤回 / 复原**（`Ctrl+Z` / `Ctrl+Y`，`Ctrl+Shift+Z` 同 `Ctrl+Y`）：`Composer` 里的
`undo` / `redo` 两个栈存的是**全文 + 光标 + 三类块表（粘贴折叠 / 图片 / 文档）+ 三个块序号**的
同一份快照——只退文本会让 `[ #1 Image ]` 回到输入框却没有附件，提交时就是个空占位；序号一起回退
则保证撤回后接着粘贴的块编号不与文本里的旧块撞号。快照粒度按「组」：一段连续字符输入压一次、
一次连续退格/删除压一次、粘贴与换行各自成组（`Composer::begin_typing` / `begin_deleting` /
`begin_single_edit`），移动光标或点选即结束当前组，所以撤回一次退掉的是一整段而不是一个字母。
空操作（在空输入框上再清一次）不占一步，撤回会跳过它；`take()`（提交）清空两个栈——撤回一条
已经发出去的消息只会在下次回车时重发一遍。图片字节用 `Arc` 共享，快照克隆不复制位图。
按键放在 `handle_key` 的文本输入判定之前、`edit_composer`（提问面板的自由输入）里也接上，
大小写都收（Windows 上大写锁会让 `z` 折成 `'Z'`）。没有可撤回/可复原内容时在提示行说明。

**鼠标右键点输入框即粘贴**：落点在输入区方框（`ui::layout().composer_box`）内时走
`App::paste_from_clipboard`——顺序固定「文档 → 图片 → 文本」：`CF_HDROP`（资源管理器复制的文件）
折成 `[ #n .ext ]`，位图折成 `[ #n Image ]`（仍受原生视觉开关约束），其余才当文本按
`Composer::insert_paste` 折叠。`Ctrl+V` 仍只走附件那两步，文本交给终端自己的粘贴通路，
不会因为右键通路而粘两遍。剪贴板里没有可用内容时提示行说明一句。

**终端光标跟着插入点走**（`main::settle_terminal_cursor`）：粗块是自绘的，终端光标全程隐藏，
但输入法的候选窗与前摄文本跟的是**终端光标的位置**——不挪它就停在最后一处写屏位置（通常是
会话区末尾），打字时前摄文字飘到那边、看起来「焦点不在输入栏」。所以 `ui::composer::render`
每帧把插入点的屏幕坐标登记进 `AppState::composer_caret`（与 `[ ESC ]` 的 `runtime_esc_area`
同一套 `Cell` 登记），事件循环绘制完用它 `Terminal::set_cursor_position` 移动隐藏光标：只移动、
不显示，屏幕上不会多一个闪烁的细光标。设置面板铺满整屏时主输入框不在屏上，登记清空，光标不会
留在被盖住的位置。光标块自身的闪烁由 `AppState::tick_caret_blink` 推进（相位切换时置脏输入块
触发重绘），`App::poll_budget` 经 `AppState::next_animation_frame` 睡到下一次切换时刻。

**底部单行 HUD**：遥测行尾接工作区名（`… t/s ⁕ <工作区名> ⁕ v0.4.6`），不再轮播、也不再显示模型与开关——
它们改到欢迎 Logo 下方的会话徽标（`模型 * THINKING 档位 APPROVAL 模式 MCP n`），与块字同一段解密动画入场；
徽标里的模型名与推理档、审批模式、MCP 数量四段可点——悬停转淡黄，点击分别跳到设置面板的
模型管理 / 工具设置 / MCP 设置（各段屏幕矩形由渲染时登记，与其余鼠标命中同一套做法）。
工作区名本身也是可点的一段：常色纯白，悬停转淡黄，点击用系统文件管理器打开仓库根目录
（`explorer` / `open` / `xdg-open`）；命中区按实际画出的那一行量出，窄窗口下整段被截掉时不可点。

**设置面板样式统一**（都是与 Python CSS 的刻意差异）：右侧设置项名称一律灰色（焦点不再把名称染成
琥珀色，选中位仍有 `›` 标记）；键位提示从框内一行改成画在**面板下边框**上（`──── ↑↓ 选择 … ────`）
且为灰色；鼠标悬停不再加下划线，而是整行变黄字；页面底部那行全局帮助
（`LIST_HELP` / `render_help`）连同 `help_text()` 一并删除。

**明确不在本阶段范围**（写在这里避免误读）：

- **工具未搬完**：已实现 read / read_image / image_gen / tts_synthesize / write_file / Edit_file / bash /
  powershell / monitor / worklog / memory_* / web_search / fetcher / windows_* /
  advisor 与三个自持工具；语音合成的执行体走 `omnicrawl-tts`（云服务通道、长文本切块、音频播放），
  配置在启动期读 config.toml 的 `[tts]` / `[tts_cloud]` 段，未启用时工具不进表（与 Python 一致）；
  `subagent` 由内核侧改造覆盖；
- **入口与分发**：默认启动路径已归 `omnicrawl-host`（`omnicrawl` npm 启动器 → 平台包的
  `host/omnicrawl-host`，见 `packages/cli/scripts/build-host.mjs`）；Python 侧 Textual 工作台
  （`omnicrawl/ui/`、`main.py`）保留为迁移期对照，不再是默认入口。

**已实现**：底部单行 HUD（`上下文占用 ⁕ ↑/↓/† CH% ⁕ t/s ⁕ <工作区名>`，**不带 ` QUE n`**，见下文刻意差异；
不再轮播、也不显示版本号与模型——模型与开关改在空会话首屏的欢迎 Logo 下方：
`模型 * THINKING 推理强度 APPROVAL 审批模式 MCP n`，与块字同一段解密动画入场）、
消息流（用户 `◆` 与正文同行，续行沿左侧细线对齐、思考段暗底灰字斜体并折叠为最新五行、
助手正文 `◇` 且**走对映层 Markdown + LaTeX 渲染**（标题/加粗/列表/围栏代码高亮/行内代码青字暗底，
`$E=mc^2$` 一律先归一成 Unicode；刻意差异：`◇ ` 前缀在渲染后捕到首行行首，Python 是把它拼进
Markdown 源码，因此 Python 那边「首行就是标题」解析不出来，Rust 这边能）、**底部遥测不再显示 ` QUE n`**
（排队消息数；队列本身仍在输入框上方按需展示，队列预览行数用的还是同一组对映层常量）、无边框工具卡（`●` 状态点随状态着色 + 缩进正文，正文由对映层生成：文件变更预览 / 
隐藏类正文为空 / 超宽行折行，头尾采样限五行但文件变更工具豁免）、右侧 1 格细滚动条、
**鼠标拖选复制**（拖过的地方反显高亮，松手写系统剪切板并提示「已复制 N 行」；`Ctrl+C` 也能复制当前选区，`Esc` 只清选区；按住 Shift 拖选交给终端自己处理），
会话流内的运行状态行（Braille spinner + `[ ESC ]`））、
悬浮圆角输入卡（上方留一行、框内左右各缩进 4 格；空输入显示占位文案 `› 输入消息或 / 命令`，
五行上限、超出后随光标滚动）、任务清单条（`▣/▢` 无表头）、
审批面板与提问面板、`Esc` 取消、内核退出与终端恢复、`/undo`（请内核整轮回退，结论落消息流，
命令本身不进模型对话）。

完整的斜杠命令框架与 27 条内置命令在 `omnicrawl-commands`（Python `omnicrawl/commands/` 的 Rust 移植，
含 `CommandRegistry`、`CommandAgent` 能力 trait 与全部展示文案），本 crate 负责把能力面接上：

- 进命令层之前由宿主特判的有五条——`/undo`、`/compact`、`/review`（原因见上文「异步内核往返」）与慢命令 `/workspace`、`/mcp`（原因见下文「慢命令」）；
- `/settings` 仍是本 crate 直接打开设置面板；
- 其余命令都经统一注册表分发。命令处理器是同步接口，`App` 不实现 `Send + Sync`，因此没有另建
  线程安全命令代理：需要内核往返的命令在 `TuiHostAgent` 里就地做一次同步往返（`request_kernel`），
  列表/归档/历史这类毫秒级命令照旧内联跑完。

尚未接线（一律给出「暂不可用＋原因」，不退化成一次模型对话）：无。
已接线的更新：`/workspace` 走宿主的运行中切换（解析校验 → 子 Agent 排空与 worktree 拦阻 →
工作线程装配新工具表/MCP/提示词运行时 →
收尾旧工作区的 MCP 与后台任务 → 提交并下发 `session.settings`，再请内核在同一会话转录
`workspace_switched`）；
`/mcp` 走宿主工具表的 `McpClientManager::format_status()`（工作线程读）；
`/advisor` 由宿主同步顾问选项并重建工具表（写盘由命令层负责，宿主重建失败时回滚运行期选项）；
`/memory:clean` 由宿主按三个作用域调 `omnicrawl-session` 的过期清理，不需要新协议入口。

`/workspace` 的已接线范围是窄口径（见上文「工作区切换」）。仍缺、且已在 Python 侧有对等实现的两项：

- **切换前的子 Agent 排空与 pending worktree 阻止**：Python 先 `coordinator.cancel_and_wait`（不合作就拒绝切换、
  保持旧状态），再拒绝仍有未处理 worktree 的切换（避免新项目的父 Agent 仍能 apply 旧仓库分支）。
  Rust 侧决策层已就位（`subagent_drain_error` / `pending_worktrees_error`），但宿主还拿不到
  “当前会话的 pending worktree”清单，因此未挂。当前只拒绝“回合进行中”的切换。
- **`workspace.switch.error` 钩子**：`workspace.switch.before` / `after` 已由 `PluginHost::switch_workspace`
  发出；准备阶段失败时的 `error`（notify 类）还没有调用点。

`/plan` 已接线：`TuiHostAgent::activate_mode` → `App::command_activate_mode` 重新装配
system prompt（末尾追加 `<active_mode_prompt name="plan">`）与上下文消息，再经
`session.settings` 下发内核；内核拒绝时状态行会写明「只在本宿主生效」，不静默。

`/programming` 走同一条链路，模板是 `templates/programming.md`（编码行为准则：先思考再动手、
优先最简实现、只改必要处、以可验证目标驱动执行）。

`/solve` 同一条链路，模板是 `templates/solve.md`：用户消息即题目，回复固定两段
（`## 题目解析` 讲思路与易错点，`## 标准作答` 给可誊写的推导），需要图形时用 Python/matplotlib
出图并以窗口形式显示（后台启动，不阻塞回复）。

`/deepsearch <搜索目标>` 在这个链路上多一步：`App::dispatch_deepsearch` 先启用深度搜索模式
（模板 `templates/deepsearch.md`），再把搜索目标当作一条普通输入提交，因此回车即开始多轮检索；
不带目标时只切模式并提示用法。模式要求模型先拆分意图、粗检、定向检索、发散检索，
逐轮自查完备性后做交叉比对，默认交付带信源的 Markdown 报告文件加会话内综合回答。
命令层自身没有提交回合的通道，其它入口（连接器、本地 API）只切模式并提示把目标作为下一条消息发送。

`/speaking-style [on|off]` 走同一条链路：`off` 用 `App::command_deactivate_mode` 摘掉模式块后
重算并下发，基础提示词、顾问准则与上下文消息都保持不变。该模式在 TUI 默认关闭，由用户
显式开启；QQ 机器人连接器启动时会自动开启它（见 `assets/docs/QQBOT.md`）。

### 生成期间的 FIFO 输入队列

对映 Python `_pending_inputs`：回合进行中按 `Enter` 的消息不丢也不并发提交，而是排进队列
（`AppState::pending_inputs`），输入框上方的预览条显示总数、FIFO 摘要与行尾 `[ DELETE ]`；
回合落地（含 `Esc` 取消）后由 `drain_pending_inputs` 按序提交，模态页（设置面板）打开时不排空
（同 Python 的 `len(self.screen_stack) == 1` 守卫）。`/settings` 属于「立即命令」，生成期间也当场
打开面板、不入队；`/undo` 需要回合空闲，因此照常排队。

纯计算（摘要、行序、可撤回/可展开判定）复用 `ui/fullscreen/status/indicators.rs` 的对映层；
`ui/queue.rs` 拿到框内列宽后排出物理行（消息按栏宽折行、行尾 `[ DELETE ]`、逐行点击命中区），
预览条占几行就是这份排版结果的行数，参与 `ui::layout` 后鼠标命中与渲染因此共用同一套计算
（`ui::UiAreas`）。折行不按字数硬截：一条消息最多占 3 行物理行，再长就把末行收成 `…`。

## 设置面板（`/settings`）

`src/ui/settings/` 对映 Python 的 `ui/fullscreen/screens/`：全屏两区（左侧一级项 + 右侧二级面板）、
准星焦点边框（四角 `⇘ ⇙ ⇗ ⇖`，焦点在哪一栏就在哪一栏）、圆角边框、折叠态下拉是 3 行细边框
（聚焦/展开换白色粗边框）、展开的候选列表是白框浮层且高亮项用琥珀底色。

键位逐项对映 Python：左侧 `↑`/`↓` 移动并实时预览、`Enter`/`→` 进入右侧、`Esc` 退出；
右侧 `Esc`/`←` 先回左栏；模型管理页的参数分区行与各表单页的枚举字段共用 Textual `Select` 的键位：
`Enter`/`↑`/`↓`/`空格` 展开候选，展开后 `↑`/`↓` 移动、`Enter` 确认并立即保存、`Esc` 收起；
工具设置页 `↑`/`↓` 选行，`←`/`→`/`Enter`/`空格` 改选中行（首行「工具调用审查」按方向换档，其余行切换工具开关）；
联网搜索是左栏的独立一级项（表单页）：`↑↓`/`Tab` 换字段、`Enter` 编辑或展开候选、`Ctrl+S` 保存、`Esc` 返回；
结构化决策模型页的渠道行 `Enter`/`→` 进表单，其下方的功能开关行同样用 `←`/`→`/`Enter`/空格 就地切换。
会话区的思考段显隐由 `ui.show_thinking` 决定（启动期读一次，改了要下次启动才生效）；思考段默认折叠由 `/thinking_collapsed on|off` 切换（写 `ui.thinking_collapsed`，见下文「斜杠命令接线」）。

本批落地的一级项与二级面板：

| 一级项 | 状态 | 说明 |
| --- | --- | --- |
| 模型管理 | 已实现 | 渠道列表 + 单条渠道表单 + 「模型与参数」分区，合并了原「模型」「模型渠道」「上下文」「推理强度」四个一级项。**渠道列表**：两行行式（`› [x] 渠道名 [默认]` + `Provider / 协议  模型 ID  Base URL`），`↑↓` 选、`Enter` 编辑、`N` 新建（草稿在 `Ctrl+S` 前不落列表）、`D` 删除（至少留一条）；**渠道表单**（渠道名称 / 请求方式 / 请求协议 / Base URL / **API Key** / 模型 ID / User-Agent（可选） / 启用）：`↑↓`/`Tab` 换字段、`Enter` 文本字段进输入态 / 枚举展开候选 / 开关就地翻转、`Ctrl+S` 保存、`Esc` 丢弃并返回。保存走 `save_channel_configuration`（config.toml 与 models.toml 原子写 + 失败回滚），随后重新解析模型视图并把新渠道推给内核。**API Key 行**：只渲染掩码（`（未配置）` / `****` / `****…末 4 位`），输入态从空开始、**留空＝不改动**（误触不会抹掉已存密钥），填了就把内联 `api_key` 写进 config.toml（Python 编辑器同能力），宿主起内核时以明文随帧下发。**模型 ID 自动检测的凭据**：只取该行的明文密钥（与 config 层 `ProviderProfile::resolve_api_key` 同口径）。**模型 ID 候选列表**：检测出的候选内联展开在表单下方，超出可用行数时按选中项开窗口滚动（`window_bounds`），前后各留一行「... 前面 N 个 / ... 后面 N 个」省略提示，`↑↓` 能访问并被看见每一个候选。**「模型与参数」分区**（渠道列表之后，`↑↓` 与渠道行连成一条行序）：当前模型渠道 / 上下文长度 / 上下文阈值 / 推理强度，四项都选中即保存——首行写 `llm.active_model` 并把整条渠道推给内核（本会话即刻生效），后三行分别写 `llm.context_window_tokens`、`context_compaction.trigger_context_*` 与 `llm.reasoning_effort`。**未迁**：多列宽表单与鼠标交互（Python 的渠道编辑器强制填 API Key，Rust 允许留空——留空时启动闸门会拦下并提示补问） |
| 会话管理 | 已实现 | 列出当前工作区最近会话（标题 + 条数），`↑↓` 选、`D` **连按两次**确认删除、`R` 刷新、`Esc` 返回。删除走内核 `session.delete`（转录 + 关联 artifact + 索引条目一并移除），**不可逆**；当前会话标 `（当前）` 且拒绝删除，界面先给出原因而不是按了没反应。列表在进入该页时按需读取一次（`session.list`），删除成功后就地摘行并回执，失败原因写在状态行。**列表读取是异步的**：请求发出即返回，响应帧按 id 回填（索引动辄上千条会话，内核还要逐条判定空占位会话，同步往返会把按键到重绘整条链路卡住）；在途时不重复下发，已载入过一次后按键也不再重复读取 |
| 记忆功能 | 已实现 | 开关；写回 `memory.enabled` 并立刻重建工具表（记忆四件套整组进/出表） |
| 工具设置 | 已实现 | 首行「工具调用审查」按 `←`/`→` 在 `人工确认`/`自动审查`/`完全自动批准` 三档间循环（写回 `[approval] mode`，并对本会话立即生效）；其余行逐工具启用/关闭（只画工具英文名与 `已启用`/`已关闭`，不带括号说明），写回 config.toml 的 `tools` 段，随即重建宿主工具表（禁用的工具不进声明，模型不可见即不可调） |
| 联网搜索 | 已实现 | 左栏独立一级项（不再挂在工具设置页里）：`搜索引擎`（duckduckgo / github / arxiv / huggingface / tavily / exa / firecrawl / anysearch / tinyfish / deepseek / grok / keenable / mixed / balanced 候选；`balanced` 为多引擎负载均衡，复用 `mixed` 的可用渠道按进程内轮转每次只请求一家，失败顺序回落）+ `Tavily API Key` + `Exa API Key` + `Firecrawl API Key` + `AnySearch API Key` + `TinyFish API Key` + `GitHub Token` + `DeepSeek 接口地址` / `DeepSeek API Key` + `Grok 接口地址` / `Grok API Key` / `Grok 模型` + `Keenable API Key`，`Ctrl+S` 写回 `[web_search]` 段并立刻换掉宿主侧搜索运行期，保存后留在本页；凭据只渲染掩码（未配显示 `（未配置）`），**保持掩码＝不改动**，选中凭据行按 `Del` 清空后 `Ctrl+S` 即删除磁盘上的该把凭据（`mixed` 与 `balanced` 随之不再请求这个渠道），刚录入的明文在保存回填时立即换回掩码 |
| 抓取引擎 | 已实现（Rust 专有） | 左栏独立一级项「抓取引擎」：`抓取引擎` 候选（`local（本地直连）` / `tavily` / `exa` / `firecrawl` / `anysearch` / `tinyfish` / `deepseek` / `balanced（多引擎负载均衡）`）+ `接口失败时回落本地` 开关，`Ctrl+S` 写回 `[fetcher]` 段并立刻换掉宿主侧 `fetcher` 运行期（保存后留在本页）。本页不存凭据：抓取接口与联网搜索打的是同一批服务，API Key 仍填在「联网搜索」页，避免同一把 Key 在两页各存一份；`balanced` 只轮转有凭据的引擎，`anysearch` 无 Key 也参与（匿名额度）；回落默认开启——抓取按次计费，一次额度耗尽不该让整次抓取失败 |
| 结构化决策模型 | 已实现（Rust 专有） | 决策渠道列表 + 单条决策渠道表单（渠道名称 / 请求方式 / Base URL 或 Account ID / **API Key** / 模型 ID / 失败重试次数 / 启用），键位与「模型渠道」页一致：列表 `↑↓` 选、`Enter` 编辑、`N` 新建（草稿在 `Ctrl+S` 前不落列表）、`D` 删除（至少留一条）；表单 `↑↓`/`Tab` 换字段、`Enter` 文本字段进输入态 / 「请求方式」展开候选 / 开关就地翻转、`Ctrl+S` 保存、`Esc` 丢弃。保存走 `save_decision_model_configuration` 写 `decision_models.toml`（默认一条 Jev 渠道：`https://api.typesafe.ai` + `jev-latest`），密钥同样只渲染掩码且**留空＝不改动**。「请求方式」候选与配置域 `DECISION_MODES` 同源，四项：`jev`（官方 TypeSafe System One 接口，`POST {base_url}/v1/systemone`）、`onejev`（同一形状的本机自部署，回环地址走管道）、`chat_completions`（OpenAI 兼容，`POST {base_url}/chat/completions`，`base_url` 按 OpenAI 兼容口径填到 `/v1`，`state` + `questions` 作为 user 消息发出并从返回内容里解析 `answers`）与 `cloudflare_workers_ai`（Cloudflare Workers AI 上的决策模型：请求形状与 `jev` 一致——`model` + `state` + `questions` 进、顶层 `answers` 出——但**不显示 Base URL**：地址由官方前缀 + 表单里的 `Account ID` 拼成原生 Run 端点 `{account_id}/ai/run`，调用时追加模型 ID，写盘即折算，用户无从填错；模型名形如 `@cf/cloudflare/clef-flash`，**不要**改用 OpenAI 兼容的 `/ai/v1/chat/completions`，那条路径只服务文本生成模型）。**本页只提供配置与接入点**：决策渠道不推给内核（`initialize` 没有对映字段），接入方按 `decide_url()` / `resolve_api_key()` / `active_channel()` 取用；请求的构造与发送留给后续功能。**下方「功能开关」分区**（渠道列表之后）：`↑↓` 选行、`←`/`→`/`Enter`/空格 就地切换（选中即保存，写 `[features]` 段，不写 `Ctrl+S`）；当前五项，均默认关闭：`tool_call_review`（工具调用审查使用决策模型）开启后 `approval.mode = review` 的审查请求改走决策模型（见 `omnicrawl-host/src/review.rs` 的 `ReviewChannel`），开关变更即时重建审查运行期；`skill_search_rerank`（Skill 检索使用决策模型排序）开启后检索先取更宽候选池（最多 20 条），由决策模型按置信度排序，最多返回 10 条，决策服务不可用时回退本地排序（见 `omnicrawl-host/src/tools/decision_search.rs`；Skill 检索只在带关键词时送审，按作用域列出全部不送）；`web_search_rerank`（联网搜索使用决策模型重排序）开启后每一路渠道结果单独重排序：名次由两路加权得出——搜索原始排序与决策模型的综合置信度（是否相关 → 相关程度 → 是否符合提问目的，三级相乘），判定一个网站一个请求并发发出，每路保留前 5 条；`engine=mixed` 时总量随渠道数增长（N 路 × 5 条），无固定总量上限，只有显式 `max_results` 才收窄；某个站点判定失败按已判定站点的均值参与，全部失败或决策服务不可用时回退到「搜索原始排序加权」，搜索不会失败（见 `omnicrawl-host/src/tools/web_rank.rs`），开关变更重建工具表；`ask_user_custody`（提问由决策模型自动作答）开启后 `ask_user` 带选项的提问不再弹面板，而是把提问正文、你本回合的请求与本回合已有的顾问答复交给决策模型选一项，选中即作答并在会话流里留一条可见提示；候选项末尾固定带一项「我有自己的想法...」，需要你自己填写答案时决策模型会选它，提问退回面板由你选或输入自己的回答；没有选项的提问照旧交给你，决策服务不可用时回退人工提问（见 `omnicrawl-host/src/tools/decision_choice.rs`），开关变更即时重建托管运行期；`tool_call_prune`（旧一轮工具调用按需淘汰）开启后「刚变老」的那批调用交决策模型裁决，判为无用的整组移出上下文，最新一批永远保留，裁决不可用时全部保留原文（见 `omnicrawl-host/src/tools/decision_prune.rs`），开关变更重建淘汰运行期并把新的能力声明下发给内核。 |
| skills管理 | 已实现 | 打开「建议 Skill」后，在「建议模型」行按 `Enter` 选择跟随主模型、普通模型或决策模型，选中即保存。每次提问会发送问题、运行环境、时区、Skill 清单及介绍，每份 `SKILL.md` 最多发送前 1000 个字符。下方可多选常驻 Skill，或在列表中按 `Enter` 查看详情。 |
| 向量模型 | 已实现（Rust 专有） | 顶部两个开关 `启用嵌入模型`（写 `config.toml` 的 `[memory_embedding] enabled`）与 `启用重排序模型`（写 `[memory_rerank] enabled`），`Enter`/空格/`→` 翻转后立刻写盘并重建召回与重排运行期。开关下方分两段：`嵌入模型` 与 `重排序模型`，各是一组两行行式渠道（`› [x] 渠道名 [默认]` + `模型 ID  Base URL`）与单条渠道表单（渠道名称 / Base URL / **API Key** / 模型 ID / 向量维度 / 超时秒数 / 启用；重排渠道不显示「向量维度」）。嵌入渠道走 `POST {base_url}/embeddings` 做第一阶段粗筛召回，重排渠道走 `POST {base_url}/rerank` 做第二阶段精排，各自写 `embedding_models.toml` 的 `[channels.*]` 与 `[rerank_channels.*]`。键位与决策渠道页一致：列表 `↑↓` 选、`Enter`/`→` 编辑渠道、`N` 新建（落在游标所在那一段）、`D` 删除，表单 `↑↓`/`Tab` 换字段、`Enter` 编辑、`Ctrl+S` 保存、`Esc` 丢弃；凭据只渲染掩码且**留空＝不改动** |
| 顾问设置 / 工具输出压缩 / 消息脱敏 / 持续运转 / 隔离工作区 / 图像生成 / TTS / 视觉 / 子任务设置 / MCP | 已实现 | 各面板的落点与键位见 `src/ui/settings/mod.rs` 的模块注释与各面板实现；MCP 另有一条写端点（`PUT /settings/mcp`）可在运行期重连 |

**子任务设置页**分三段：`子任务功能`（总开关，写 `subagents.enabled` 并重建工具表）、
`能力边界`（六项布尔边界逐行就地切换）、`高级参数`（五项有界数值按档位换档）。
能力边界覆盖 `allow_background`（允许后台运行）、`allow_standard_agent`、`allow_fork`、
`allow_worktree`、`allow_shared_workspace_writes` 与 `enable_verify_agent`；高级参数是
子任务超时、模型请求并发数、验证检查超时、任务保留时间与结果摘要上限。
所有键都写 `subagents.toml`，改动即时生效（内核每次调用现读该文件；工具表随开关重建）。

TTS 页的行按服务商变：前四行（开关 / 服务商 / 自动播放 / 自动朗读回复）固定，
后面是当前服务商的接口字段——`接口地址` / `模型` / `音色` / `语气指令` / `API Key`，
OpenAI 多一行 `语速`，DeepSeek 多一行 `传输方式`（OpenAI 10 行、Gemini 9 行、DeepSeek 9 行）。
TTS 页不再有单独的「保存」行，统一用 `Ctrl+S` 保存（编辑文本行时直接按 `Ctrl+S` 会先提交输入缓冲）。
`API Key` 行直接填写明文，界面只显示掩码、进输入态从空起步（留空＝不改动磁盘原值），保存时写进当前服务商段的 `api_key`。

面板写 `[tts]`、`[tts_cloud]` 与当前服务商那一段，保存后重建工具表让新配置即时生效。三条约束值得记住：

- 切换 `服务商 provider` 只换界面显示的字段集，**另一家的配置原样保留**；音色候选也跟着换
  （OpenAI 13 个内置名、Gemini 30 个预置名）；
- `音色`、`语速` 与 `传输方式` 用 `←`/`→` 换档，其余字段（含 `API Key`）`Enter` 进输入态编辑；
  `Ctrl+S` 产出一次写盘（整页唯一保存入口）；密钥留空表示不改动磁盘原值；
- 「自动朗读回复」与「合成完成后自动播放」互不相干：前者在回合结束时直接朗读助手回复
  （走 `speak_reply`，**不经工具面、不触发审批**），后者只管 `tts_synthesize` 工具合成完的播放。

工具输出压缩页与顾问设置页的模型选择都是**两个普通下拉**（渠道 + 模型），不再有双列选择器：

- **压缩渠道 / 顾问渠道**：候选是配置里的渠道（文案 = 渠道名，取值 = 渠道 key）；
- **压缩模型 / 顾问模型**：候选 = 该渠道配置里的 `model_id` + 该渠道已发现的模型 + 当前值，
  取值是模型 ID。进这一列时若该渠道还没发现过，会先请宿主机后台拉一次模型列表
  （不卡界面），结果经 `SettingsState::set_channel_models` 回填；发现失败只在状态行写明原因，
  已选值不受影响。换渠道后模型列清空（沿用新渠道自带的模型）并重新发现一次。
- 选择只改**草稿**，写盘仍是 `Ctrl+S`；落盘时两段拼回 `profile/model_id`（模型列留空则写渠道 key，
  由内核按 `apply_model_selection` 解析成该渠道自带的模型）。
- **已知差异**：不做 models.toml 的 custom/detected 目录归一化（Python 走 `build_catalog`）；
  Python 侧的搜索框没有对映（改为直接在下拉里翻候选）。
- 未做（另一个可选项）：Python 还有的「作用域：bash / powershell / git / grep」信息行与字段
  两两并排版式，Rust 侧仍是通用表单的一行一字段。


### Provider 配置接线（`initialize.model`）

握手不再发空壳：没显式给 `--base-url` 时，`initialize.model` 的
Provider、协议、基地址、凭据变量名、生成选项（推理强度/温度/最大输出/请求超时/重试/provider_options）
与上下文窗口全部来自 `config.toml` + `models.toml` 的解析结果（`load_llm_config` / `load_channel_configuration`），
独立运行不必再靠命令行参数喂模型配置。

显式给了基地址时视为「外部渠道」：Provider/协议/生成选项/超时/重试/凭据变量名一律用命令行给的值，
内核按运行时默认语义发请求——这条规则让「传给测试回环服务端的那套参数」保持完全确定，
也避免把配置里那条渠道的协议塞给另一个端点。`--model` 始终优先（它是必填项）。

凭据交付：**明文随帧**（`KernelModelConfig.api_key`）——`prepare_startup` 与每次换渠道时把
`config.toml` 里那条渠道的 `api_key` 放进 `model` 块，内核发请求时原样使用，不再读环境变量。
走外部渠道（`--base-url`）时取 `--api-key` 命令行给的值。

`build_prompt_cache_identity` 已接线：宿主在 `handshake()` 里按稳定前缀算出七字段身份
（`omnicrawl-host::prompt_cache::build_prompt_cache_identity`）交给内核的 `initialize.model`。
哈希规则与 Python 逐字节对齐（文本 → `sha256`；结构化值 → `python_dumps_compact_sorted` 后再 sha256），
由 `tests/prompt_cache_parity.rs` 钉住（含中文、空数组、
键序与 `.strip()` 四类边界，并复核最终 `prompt_cache_key`）。

`prompt_cache_capable` 取自 `LlmConfig.prompt_cache`（自定义模型条目声明的 `capabilities.prompt_cache`）；
未声明时对应 Python 在未声明能力时的行为：内核 `should_send_prompt_cache_key` 对 GPT 系列有回退分支，
依旧会带上 key；非 GPT 且显式声明能力的 Provider 声明真时才拿到 key。
另一处差异：`active_skill_context_hash` 在握手时按空列表计算（活动 Skill 取决于用户本轮输入，
而 `prompt_cache_identity` 是会话级静态映射），Python 是逐调用计算。

应用路径分三层，**不假装即时生效**：

1. 写盘：复用 `omnicrawl-config` 的 `save_context_window_tokens` / `save_context_compaction_trigger_percent` /
   `save_tool_switch` / `save_reasoning_effort` / `save_feature_enabled`，
   不做第二套 TOML 读写；模型管理页的参数行按 Python 的口径「先写窗口、再写阈值，第二段失败就把窗口改回旧值」，
   不留「新窗口 + 旧百分比」的自相矛盾配置。
2. 宿主侧：工具开关与记忆开关立刻重建工具表（`rebuild_registry`）；重建时把旧表的 `MonitorManager` 与
   `CancelToken` 带过去，否则一次开关会把在跑的后台任务从宿主账上抹掉。
3. 内核侧：发协议 v1 的 `session.settings` 做热更新（模型与整条渠道、工具声明、上下文窗口与压缩阈值、
   推理强度）。内核拒绝（如未持有模型配置）时，状态行如实追加「内核未接受即时更新（原因），将在下次会话生效。」
   ——配置已落盘、宿主侧已生效，不回滚也不掩饰。没有对应协议字段的项（记忆开关）不发帧。

已知差异：左栏列表与工具列表超出可视高度时按选中项滚动，不做 Python 的滚动条与实际滚动动画；
右侧面板状态文本按面板各自保存（Python 是每个面板实例各存一份，效果一致）；
跨栏鼠标的悬停是**加下划线**而不是 Textual 的底色变化（面板已用琥珀色表示选中态，再叠底色会与选中态混在一起）。

**鼠标点选（设置批）**：`ui/settings/hit.rs` 定了三种可点动作——左栏一级项 `Row`、右栏行 / 字段
`PaneRow`、展开浮层的候选 `Option`。各页在画每一行之前把区域记进 `SettingsState::record_hit`，
事件层用 `hit_at` 按落点反查；这与工作台「渲染与命中共用同一套区域计算」同源，但设置页一页一种
布局，把几何记在画它的那一刻比再描述一遍更不容易失同步（后画的区域优先，所以浮层盖住面板时
命中的是浮层）。

- 左栏：单击即切页并进入右栏（等价 `↑`/`↓` + `Enter`；切页不写配置）；
- 右栏：首次点击只把该页的选中行 / 字段移到落点，**再点当前行**才等同 `Enter`——工具开关、
  枚举循环这些行被误触一次就是一次配置变更；
- 浮层候选：单击即选中并确认（浮层本来就是为这一次选择展开的），包括渠道表单的内联候选；
- 悬停：`App::handle_settings_mouse` 只记录动作，加亮在渲染末尾统一涂（按行而不是按格：中文标签
  的续格 `skip` 为真、刷新时会被跳过）；
- 滚轮每格移动一个选项，刷新后再处理下一格。左栏滚动一级列表，右栏滚动当前页，展开候选时滚动候选列表。
  编辑文本时滚轮不移动选中项。提问建议页的 Skill 详情直接滚动正文。

**工具执行**：已接入三十个真实执行体（`read` / `read_image` / `image_gen` / `tts_synthesize` /
`write_file` / `Edit_file` / `bash` / `powershell` / `monitor` / `worklog` /
`memory_*` / `web_search` / `fetcher` / `windows_*` / `advisor`）与内核自持的
三个工具（`update_todos` / `ask_user` / `pause_work`）；`manual` 模式下逐个确认，**审批完成后同批并发执行**，
结果按模型调用顺序回填。批准后真的会读写文件、真的会起进程、真的会发包。执行层的两条兜底：

- **按调用超时**：`bash` / `powershell` 默认 120 秒，正整数 `timeout_seconds` 覆盖默认与统一工具超时；非 shell 工具与未显式指定时限的 shell 按 `--tool-timeout`（默认 600 秒，上限 3600）独立计时；到点只收口该调用（`bash`/`powershell` 终止进程树）并写成超时观察、收口工具卡、提示用户，无法硬停的工具后台线程继续跑但结果被丢弃——单个卡死的工具不会把回合一挂不起；超时或停止后先核查副作用，不自动重试；
- **panic 兜底**：执行线程里的 panic 会转成一条 `tool_panicked` 失败观察，避免线程静默消失让内核
  永远等一个不会来的 `tool.batch` 响应。

**尚未实现（按优先级）**：

1. 工具层收尾：记忆工具已按配置进出表——开关与 Python 同源（`load_feature_enabled("memory", true)`，
   缺省开启）；作用域里项目级与用户级常开，**会话级不开**（内核自持会话时宿主拿不到 session id，
   强行开启只会让模型调 `scope="session"` 时拿到「未启用」）；
   视觉路径：`read_image` 始终在工具表里（与 Python `_build_tools` 一致），图片的去向由路由决定——
   打开 `--native-vision`，或配置里当前模型的 `native_vision`
   （`models.toml` 的模型条目 / 渠道 Profile，按「模型覆盖 > 渠道覆盖 > 未配置」解析）为真时
   图片直送主模型（握手随 `initialize.model.native_vision` 告知内核，内核不再走代理）；
   未配置时按模型自身声明的 `capabilities.vision` 回落（与 Python「未显式配置时回落运行时模型能力」
   同口径，能力随 `initialize.model.vision_capability` 下发，宿主不把它压成 `false`）；
   既没开也没配 `[vision]`、模型也不声明视觉能力时，图片不进请求，主模型只收到图片元数据。
   原生视觉优先于代理：两者同时可用时图片直送主模型，视觉代理不会被调用；
   顾问的已知差异：顾问看到的「工作分支」由对话记录（user/assistant 文本）投影而成（Python 用 turn 级注入的完整工作消息），
   顾问模型来自 `--advisor-*` 与 `[advisor]` 段（基地址默认回落主模型），凭据只取顾问模型所属渠道的明文
   `api_key`（渠道没写则回落主模型那份），一律读 TOML、不读环境变量，
   推理强度按 `--advisor-effort` 直接下发；
   Windows 桌面工具的已知差异：截图 PNG 由 Rust 侧编码器生成（与 Python 的 GDI+ 编码字节不同，尺寸/阈值行为一致），
   截图固定落在工作区 `.omnicrawl/.agent_tmp/images/`（Python 由工作区配置提供目录），
   `windows_control` 依赖系统 Windows PowerShell 5.1（回退 `pwsh`），UI Automation 超时 30 秒；
   图像生成的已知差异：配置来自 `--image-gen*` 开关与环境变量（Python 读 config.toml 的 image_gen 段）；
   未启用 / 缺 API Key 的文案只保留共同前缀（Python 引导去它的设置面板）；HTTP 错误报
   `图像生成请求失败：HTTP <码>：<响应体摘要>`（Python 直出 SDK 异常文本）；默认输出目录以工作区为基准
   （Python 是相对进程 cwd，正常启动下两者一致）；
   联网工具的已知差异：`fetcher` 的 `impersonate`（浏览器 TLS 指纹）已**生效**——默认传输是
   `omnicrawl-tls` 自研栈（ClientHello 扩展顺序、密码套件排列、GREASE、HTTP/2 SETTINGS 全在
   本仓库内，档案数值取自真实浏览器抓包）；Chromium 档案对真实 Edge 145 校准，
   Firefox / Safari 仍标注「未校准」；只支持 h2 与 http/1.1 两种 ALPN（服务端选别的会如实报错），
   `http://` 明文目标退到 ureq（没有 TLS 可模拟）。构建不再需要 C/C++ 工具链，见
   `rust/docs/python-free-build.md`；
   HTTP 头与 TLS 档案同源：UA、`sec-ch-ua*`（Client Hints）、`sec-fetch-dest/mode/site/user`、
   `accept`、`accept-language` 由档案族一次性给出（同版本同平台）。因此本实现**不**发
   `Connection`（HTTP/2 禁止的连接专有头；http/1.1 通路由驱动层自动补 `Connection: close`）；
   内容压缩按族声明 `accept-encoding`（`gzip, deflate, br`，只声明本实现真能解开的编码——
   `zstd` 需 C 工具链故不声明），响应体由 `decode_content` 按 `content-encoding` 还原，
   与 Python 手写头版本的逐字节差异属预期；响应体按 UTF-8 宽容解码（非 UTF-8 页面可能替换字符），
   传输层错误文案按「超时 / 连接 / 证书」三类归纳（Python 直出底层异常类名）；
   搜索侧已知差异：Windows 下 glob 展开按大小写敏感匹配（Python 的 `glob` 走 `normcase`），
   目录条目的排序在两侧可能不同（Rust 侧无法设置目录 mtime，对照数据集对这类用例只比对条目集合）；
2. ~~`monitor` 任务的界面展示~~（已完成）：`src/monitor.rs` 对映 Python 的
   `ui/fullscreen/support/monitor.py`——本界面自持日志消费游标，主循环每帧调
   `App::tick_monitor_events` 并按 `MONITOR_POLL_INTERVAL`（0.5 秒，与 Python 同值）节流，
   把增量批次按 `Monitor · id · status` + `[流] 文本` 渲染成可折叠的工具卡（`call_id`
   加 `monitor:` 前缀，与真实工具调用区分）；与 Python 的差异：**同一个任务只占一张卡**，
   后续批次的状态行原地换成最新快照、事件行追加到正文尾部（Python 每批新开一条 `tool`
   消息，长时间任务会刷出成百上千条卡片）；单任务取不到（已被回收）静默跳过且不推进
   游标，下一轮重试。工作区切换的暂停/恢复（`suspend_for_workspace_switch` /
   `resume_polling`）已随切换接线：`/workspace` 提交前暂停并废弃旧工作区游标，提交完成后恢复；后台进程的
   kill-on-close Job 已与 `command` 工具对齐（见「Windows Job Object」段）；
3. ~~`read` 的 `function_name` 定位（AST 与声明括号扫描）与 `omnicrawl://docs/` 内置文档~~
   （已完成）：`.py` 走缩进块解析（限定名、装饰器起始行、嵌套类/函数、多匹配歧义、语法
   错误回退），其它语言走声明正则等价的大括号扫描；`omnicrawl://docs/<name>.md` 直接读
   `omnicrawl-mcp` 的编译期内嵌文档表并套用同一套行窗口/片段渲染。对照数据集见
   `tests/fixtures/workspace_tools_parity.json` 的 `locators` 段（11 例）；
4. ~~FIFO 输入队列、鼠标滚轮/点击展开工具卡正文~~（已完成）：运行中 `Enter` 进队列、回合落地
   后按序提交，预览条行尾 `[ DELETE ]` 点击撤回、提示行点击展开/收起；鼠标滚轮滚动消息区、
   点击工具卡省略提示行展开完整正文、展开态点击卡片收起、点击思考段切换折叠（见上文「生成期间的
   FIFO 输入队列」）。命中判定与渲染共用 `ui::layout`，因此缩放窗口后点击位置不会错位；
5. ~~Markdown 语法高亮~~（代码块已按语言逐 token 高亮，见 `rendering/highlight.rs`；仍非 pygments 等价，差异见上文「已知差异」）；~~斜杠命令的补全菜单与命令分派~~（已完成，见上文「输入批 / 斜杠命令接线」）；子代理改走独立窗口（见上文「子代理独立窗口」）。
   斜杠命令的可用边界：`/settings`、`/quit`、`/approval*`、`/reasoning`、`/think`、`/thinking_collapsed`、`/model`、`/skills`、`/skill:<名>`、`/tasks`、`/task`、`/undo`、`/compact`、
   `/new`、`/sessions`、`/resume`、`/archive`、`/rename`、`/history`、`/review`、`/plan`、`/programming`、`/solve`、`/deepsearch`、`/workspace`、`/sandbox`、`/sandbox:set` 能真正执行；
   `/mcp` 已接线（见上文）；
   `/deepsearch <搜索目标>` 由宿主接管：先启用深度搜索模式（模式区块经 `session.settings` 下发），
   再把搜索目标当一轮提交，因此回车即开始（不带目标时只切模式）；
   `/skill:<名>` 是运行期命令（Skill 不在注册表里）：命中时先经 `session.settings` 把技能正文下发为本轮上下文、
   回合收尾再换回常规上下文，未命中时把带可用名称的说明当本轮文本；菜单候选与实际可执行的清单同源（`command_options_with_skills`）；设置面板的一级菜单全部落地
   （模型、模型渠道、上下文、工具、推理强度、记忆、顾问、工具输出压缩、视觉、
   图像生成、TTS、持续运转、隔离工作区、消息脱敏、子任务、MCP）；
6. ~~Windows 输入自愈、窄屏 HUD 弹性收缩~~（已完成）；会话与模型选择仍待做：
   自愈由 `TerminalGuard::heal_if_needed` 每秒核对一次控制台模式（目标值 = crossterm 鼠标捕获的
   `0x0098`，输出侧重开 VT 处理），恢复后重发鼠标与焦点报告序列，并对提示做一分钟限流；
   顶部的两行 HUD 已改为贴底的底部单行 HUD（见上文「已知差异」与「已实现」）：
   超长值仍经 `compact_hud_value` 保留首尾，窄屏由 HUD 行的显示宽度截断（`…` 收尾）；
7. `model.reply` 代答路径（内核自带 provider runtime 后不需要，当前显式回 `-32601`）；
8. ~~非 Windows 平台的进程树回收~~（已完成，见下）；
9. ~~Windows Job Object 的 kill-on-close~~（已完成）：`omnicrawl-host` 的
   `process_control::KillOnCloseJob` 把子进程纳入 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job，
   `bash` / `powershell`（`tools/command.rs`）与 `monitor`（`tools/monitor.rs`）两条路径都在 spawn
   后立即纳入；Job 句柄随任务存活、终态或停止时关闭，宿主崩溃时由操作系统关闭句柄递归回收，
   消除了「杀树时最内层刚出现」的孤儿窗口。Unix 侧仍是自成进程组 + `kill(-pgid, SIGKILL)`。

## 验证

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build -p omnicrawl-cli          # 端到端用例需要内核二进制
cargo test -p omnicrawl-tui
```

分片到达节奏（排障用）：内核 `ProtocolSink` 每收到一个模型分片就发一条 `turn.delta` 并立即 flush
（`Conn::send` 每帧 `write_all + flush`），宿主读线程逐行转发、界面每 50 ms 排空一次——**链路本身
不做批处理**。本地复现：起一个分片间带延迟的假 SSE 端点，直接驱动内核二进制并打印 `turn.delta`
的到达时刻（实测端点 450 ms 间隔 → 落点 94/547/1000 ms）。若界面上正文「整块一次性出现」，按下面
三条依次排查：

1. **`[desensitization] enabled = true` 时先看内核侧的脱敏装饰器**（曾真实踩过）：它一度把内层事件
   全收进 `CollectSink`、等流读完再统一还原外发，于是分片间隔 250 ms 的四段增量会在**同一毫秒**
   到达——表现就是「很久没反应，然后思考与正文一口气全蹦出来」。现在 `desensitization/live.rs` 的
   `ForwardingSink` 逐条就地还原外发，并有回归用例钉住这条语义。**用 Python 侧对照时别被迷惑**：
   Python 的 `DesensitizationRuntime.stream_turn` 本来就是 `yield from`，一直是流式的。
2. 网关把 SSE 攒成一整块；
3. 模型先长时间思考再一次性吐正文（底行 HUD 的 `t/s` 会在末尾突刺）。

另外，**启用脱敏后的第一个回合**还要付一次 gitleaks 规则表构造钱（221 条正则编译，release 约 1.4 s、
debug 约 7 s 量级）：这部分发生在发出请求**之前**，界面上是「提交后静默一段」。规则表是进程内
`OnceLock` 常量，只有第一个回合付这一次；`gitleaks.rs` 已把它并行化（串行时 release 5.6 s、
debug 27 s，实测很像是卡死）。

测试分五层：

- 模块内单测：状态聚合、输入编辑（含斜杠命令菜单的筛选、补全与参数字段）、轮播装配与底部行截断、消息流各消息类型（用户标签/思考底色/工具卡无边框 + 正文来源与折叠规律）、面板高度、路径安全、命令采样、工具执行体、命令能力面；**渲染热路径另有四条专门的回归**：
  `ui::conversation::tests::cache_matches_a_full_rebuild_across_every_mutation` 把真实会话里会出现的
  变化逐步对拍「增量显示行 == 从零重算」（哪个变更点漏打脏标记就会在这里失败）；
  `cache_recomputes_only_the_stale_records` 钉住「流式追加只重算一条记录、空转刷新一次都不重算」；
  `visible_window_copies_only_the_screenful` 钉住「取窗口只复制一屏」；
  `state::tests::the_three_blocks_are_versioned_independently` 与 `idle_reads_never_mark_any_block_dirty`
  钉住三块刷新互不牵连、只读刷新不置脏；
- `tests/workspace_tools_parity.rs`：与 Python 真实现的对照（声明逐字、read/write/edit 用例、采样、
  已记录的定位缺口）；
- `tests/latex_parity.rs`：LaTeX 转换层与 Python 真实现的逐字对照（107 例转换 + 9 例块级分段 +
  26 例块级公式快判，含 `$$`/`$$$`、未闭合块级、末尾反斜杠、超长公式一类边界）；
- `tests/tool_diff_parity.rs`：工具卡渲染层与 Python 真实现的对照（14 例标题 + 11 例正文 +
  3 例纯文本标题，每条都比对纯文本与 `(样式, 文本)` 运行段——diff 的 `+/−` 着色与
  「read / 记忆 / 工作日志正文为空」两个约束都在运行段里）；
- `tests/host_flow.rs`：脚本化假内核驱动完整宿主流程（握手、审批、真执行、提问、拒绝、慢工具超时收口、
  后台命令监控的 start/poll/stop 三批、内核退出后停在现场等按键退出、斜杠命令分派：菜单补全→`/settings` 打开面板、`/quit` 退出、
  未支持命令给出原因而不发 `turn.submit`、`/tasks` 查询内核回执、`/undo` 异步下发与回执回填）；
- `tests/render_smoke.rs`：`TestBackend` 渲染断言底部轮播/消息流（用户标签行、工具卡、计划条）/面板/输入卡与光标位置、滚动窗口与命令菜单（菜单紧贴输入卡上方）；
- `tests/settings_screen.rs`：设置面板的 `TestBackend` 回归——两栏与准星边框随焦点转移、上下文候选
  下拉（含高亮底色）、工具开关行状态文本、状态行回填与内核拒绝提示、窄屏左栏收缩、极窄极矮不 panic；
- `tests/kernel_e2e.rs`：真内核 + 本机回环模型服务端。六个用例让模型**真的请求**工具：
  `read` 和 `Edit_file` 直接执行，`bash` 运行 `rg` 与 `git status` 时走人工确认，
  另有纯文本回合；请求体里核对工具输出与已声明工具名。
