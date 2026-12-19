# Windows 桌面「后台操作」设计方案

> 状态：P0 / P2 / P3 与「策略路由链」已实现并通过真实桌面测试；P1（原生 UIA）暂缓，P4 只完成了契约与提示词同步。
> 落地差异见 §0，正文保留原始设计意图以便对照。
> 目标读者：后续实现者。
> 范围：`rust/crates/omnicrawl-host/src/tools/windows/`（`windows_window` / `windows_control` /
> `windows_input` / `windows_screenshot` / `windows_batch`）以及
> `omnicrawl-controllers/data/agent_tools.json` 中 windows 组的契约与
> `rust/assets/templates/subagents/computer-use.md` 的提示词。
> 依赖结论：所需 Win32 / COM / WinRT 符号在 `windows-sys` + 手写 FFI 范围内可得，
> 取帧可选用 `windows-capture`（WGC 封装）或自行声明 `IGraphicsCaptureItemInterop`；不引入驱动。

## 0 实施回填（与设计稿的差异）

已经落地的部分按下列事实为准，正文里与之冲突的描述是原始方案，不是现状。

**取帧（P0）**——`target.rs` + `capture.rs` + `screenshot.rs`：

- `Target::resolve` 采集标题、类名、pid、会话、完整性级别、DPI、cloaked、最小化、可见/可用，
  `capabilities()` 给出 `background_input` / `background_capture` / `blockers`。
  完整性级别用 `OpenProcess` + `OpenProcessToken` + `GetTokenInformation(TokenIntegrityLevel)`，
  取 SID 末级 RID 映射；跨会话、更高完整性、cloaked 都会体现在能力位里。
- 自动取帧依次尝试 PrintWindow、Windows.Graphics.Capture 和屏幕 BitBlt。`fallbacks` 记录失败的方法。WGC 在 MTA 线程上使用 D3D11 帧池，等待首帧最多 500ms，显式指定时报告错误。
- 按线程启用 Per-Monitor V2，坐标使用物理像素。`mapping.scale` 是输出图片与源区域的尺寸比。窗口帧号绑定句柄、进程、窗口位置、客户区和 DPI。
- 空白判定：全零或单色占比 > 99.5%。最小化窗口直接报错，不给陈旧帧。
- 返回里带 `source`、`background`、`fallbacks`、`mapping`（`space` / `origin` / `client_offset` /
  `scale` / `dpi`）。`scale` 用 `f64`，不是设计稿里的有理数；帧缩放来自区域平均，
  末像素误差在 1px 内，实测坐标换算够用。
- `method` 支持 `auto|printwindow|wgc|bitblt`；`desktop` / `region` 明确拒绝 `method`。

**动作（P2）**——`message.rs` + `input.rs`：

- `mode=message` 走 `PostMessage`：窗口内激活握手（`WM_MOUSEACTIVATE` → `WM_MOUSEMOVE`
  → `WM_SETFOCUS`，全部 `SendMessageTimeout(SMTO_ABORTIFHUNG, 120ms)`），
  鼠标按下/抬起、滚轮（lParam 用屏幕坐标、delta 在 `wParam` 高位）、`WM_KEYDOWN/UP`
  （lParam 带扫描码与 extended 位）、`WM_CHAR`（UTF-16 码元，每 32 码元 sleep 6ms）。
- **`WM_ACTIVATE` 不能发**：实测只要把它送进 `DefWindowProc`，不论 `wParam` 是
  `WA_CLICKACTIVE` 还是 `WA_ACTIVE`，系统前台都会真的切到目标窗口（探针见
  `handshake_foreground_probe` 的结论，测试已移除）。原设计稿 §7 要求发这条，
  与「前台不变」直接冲突，按实测删掉；需要真激活的目标由 `verify` 判定失败后改前台模式。
- 键盘消息优先发焦点子窗口（`GetGUIThreadInfo` + `IsChild`），取不到再退回顶层。
- 键名白名单从 12 项扩到 16 项；`MapVirtualKeyW(VK_TO_VSC)` 补扫描码。
- 失败语义：`PostMessage` 返回 `ERROR_ACCESS_DENIED` 时报「UIPI 拦截，请用同等权限重启或改前台」，
  不静默成功。
- UIA 使用常驻 PowerShell STA 进程，树节点有 `element_id`，版本 `rev` 在读树时更新。后续默认返回差分。`[computer_use] uia_worker=false` 或 `OMNICRAWL_UIA_ONESHOT=1` 切换到一次性入口，此时按名称或自动化 ID 操作。
  UIA 摘要/树节点带 `has_focus`（`tree` 行里写作 `focused`）：多标签浏览器的每个标签页
  document 都在树里且都 `offscreen=false`，只有持有键盘焦点的那个是当前画面。

**校验与批处理（P3）**——`lease.rs` + `input.rs` + `batch.rs` / `batch_plan.rs` / `batch_run.rs`：

- 输入、激活与批处理默认 `observe=status`，`image` 开启自动确认图，`none` 关闭自动观察。显式 `shot` 保留。分块比较覆盖每块 32×32 的所有像素，`verified` 只表示变化，缺少可信帧时为 null。`settle_ms` 默认 2000，稳定等待报告 `settled` 与 `waited_ms`。
- `background_input` 能力位按 `cross_session` / `cloaked` / `higher_integrity` 判负；
  「窗口不可见」不再算阻断（发消息不需要它可见，测试窗口本身就是不可见的）。
- 结果额外写 `input="message"`、`window`、`foreground_changed`、`elapsed_ms`；
  `foreground_changed` 应当是 false，它就是把「没抢前台」这件事变成可断言的事实。
- `windows_batch` 新增 `mode: auto|background|foreground`。`auto` 的判定是
  「有 `window` / `window_handle` 且脚本里没有 `focus`」；写了 `focus` 就走旧前台路径。
  后台模式下 `focus` 只表示「后续动作以这个窗口为目标」，不切前台；`expect` 从目标窗口的帧取样；
  `shot` 截目标窗口。
- `shot` 步骤真落盘：每个带 `as` 标签的 `shot` 单独取帧（`batch.rs` 通过
  `batch_run::run_with_shot_capture` 注入截图回调），结果里 `shots` 给出 label / path /
  source_bounds / image，并把每张都作为视觉附件返回；不是只记一个标签。
- 租约用 **`Local\omnicrawl.desktop.lease`**，不是设计稿的 `Global\`：同会话串行已经足够，
  `Global\` 在跨会话或被高完整性进程持有时会平白多出一类权限失败。
  `WAIT_ABANDONED` 视为成功（上一个持有者已经退出），拿不到时返回
  「另有一段桌面脚本正在执行（waiting_for_lease）」。
- `windows_window` 的 `action=bind` 只解析并回报目标事实，不激活；
  原设计的 `focus_policy` 被 `mode` 取代（`never` 语义由 `mode=message` 表达）。

**契约与提示词**：`agent_tools.json` 的 windows 组描述与 schema 已改写为后台口径；
`computer-use.md` 增加「默认后台」章节，`tool_args.rs` 的日志投影补了
`mode` / `coord` / `verify` / `method`。

**验收**：`windows::batch_run::tests::a_background_script_leaves_the_foreground_and_cursor_alone`
（`#[ignore]`，真桌面跑）建一个真实窗口，跑 50 次后台点击，断言 50 次按下全部到达、
`GetForegroundWindow` 与 `GetCursorPos` 前后不变。另有两个冒烟测试分别验证
PrintWindow 取帧非空白（`captures_a_real_window`）与消息真的进入目标队列
（`messages_reach_a_real_window_queue`）。

**明确没做**：原生 IUIAutomation、`SHQueryUserNotificationState` 全屏共存策略
（P4 剩余项）、反作弊拒绝清单、L1 `CreateDesktop` / L2 会话隔离。
所以「前台跑独占全屏游戏时的表现」只有 L0 保证（不抢前台、不动光标、PrintWindow 取帧），
没有针对 DWM 旁路的额外降级。

## 0.1 策略路由链（用户指定窗口/进程 → 专用适配器 → 消息 → 前台）

实现位置：`target.rs`（进程事实 + `app_kind`）、`strategy.rs`（探测与排序）、
`control.rs`（UIA / Office / DevTools 路由）、`com.rs` + `data/windows_com.ps1`（Excel/WPS）、
`browser.rs` + `data/windows_cdp.ps1`（Chromium DevTools）、`input.rs` / `batch_run.rs`（消息与
`needs_foreground`）。

**解析**：`Target::resolve` 在原有 HWND 事实之外，用 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`
+ `QueryFullProcessImageNameW` 取进程映像路径与文件名，再按文件名映射 `kind`：
`excel.exe` → `excel`；`wps.exe / kwps.exe / et.exe / ket.exe / wpp.exe / kwpp.exe` → `wps`；
`chrome.exe / msedge.exe / firefox.exe / iexplore.exe / brave.exe / opera.exe / vivaldi.exe /
chromium.exe / msedgewebview2.exe` → `browser`；其余 `generic`。窗口标题可以被用户改，
进程名才是路由依据。`windows_window action=list` 额外支持 `process_name_contains` 与
`process_id` 过滤：用户只给「Excel」或进程号时，先按进程筛出窗口，再把句柄传给后续工具。

**探测**：`windows_window action=strategies` 返回一份只读快照：

| 字段 | 含义 |
| --- | --- |
| `process` | `id / name / path / kind`，进程事实的唯一来源 |
| `strategies.uia` | `control::probe` 打开 UIA 根元素，返回是否可读、根摘要与子节点数 |
| `strategies.office_com` | 目标为 Excel/WPS 时，在 ROT 里找 `Excel.Application` / `KET.Application` 等 ProgID |
| `strategies.browser_devtools` | 目标为 Chromium 系时，从命令行取 `--remote-debugging-port`，GET `/json/list` |
| `strategies.message` | 复用 `capabilities.background_input` 与 `blockers` |
| `strategies.foreground` | 永远可用，但标记 `disruptive=true` |
| `order` | `semantic / cell / browser / coordinate` 四组通道的先后顺序 |
| `recommended` | `ui / cell / browser / coordinate` 各自的首选通道 |

**执行路由**：`windows_control` 的 `strategy` 取 `auto|uia|office|browser`。

- `auto`：UIA 动作走 UIA；`get_value + cell` / `set_value + cell` 走 Office COM；`browser_*` 走 DevTools。
- `get_value` 带 `cell` 时走 Office，否则按 UIA 控件定位读取 `state.value`。
- `set_value + cell` 在 `auto` 下先试 Office COM；目标不是 Office、或 COM 失败且同时给了 UIA 定位条件时，
  回退 UIA 并在结果里写 `attempts`。
- `strategy=office` 只允许 Excel/WPS 单元格动作；`strategy=browser` 只允许 `browser_*`；
  `strategy=uia` 不接受 `cell`。显式指定但目标类型不匹配时直接报错，不偷偷换通道。

**专用层边界**：

- Office COM 用 `Marshal.GetActiveObject(ProgID)` 绑定**已经在运行**的实例，不为了调用偷偷启动 Office。
  `wps.exe / kwps.exe / wpp.exe / kwpp.exe`（Writer / Presentation）虽然 `kind=wps`，但没有工作簿，
  `supports_cells=false`，策略层不会把它们推荐给单元格接口；只有 `excel.exe / et.exe / ket.exe`
  走 `Range.Value2`。32 位 Office 对 64 位 PowerShell 的 `GetActiveObject` 可能不可见，`com.rs`
  在「没有找到正在运行实例 / 80040154」时会自动改用 `SysWOW64\WindowsPowerShell\v1.0\powershell.exe`
  重试一次。
  多个 Excel 实例时拿到的是 ROT 里注册的活动实例，不保证等于当前窗口所属工作簿；跨实例精确绑定
  需要 `AccessibleObjectFromWindow` / `IRunningObjectTable` 枚举，本期不做。
- 浏览器 DevTools 要求目标在启动时开调试端口：Chrome/Edge 用
  `--remote-debugging-port=9222`（新版 Chrome 还要独立 `--user-data-dir`）；WebView2 在宿主启动前设
  `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222`。没有端口时
  `strategies` 返回 `available=false` 与 `setup` 提示，执行层报 `needs_setup` 口径的错误，
  不假装已连接。
- PowerShell 桥只负责一次调用：`windows_com.ps1` 在 STA 子进程里调 COM；`windows_cdp.ps1`
  用 `ClientWebSocket` 发 `Runtime.evaluate` 后立即退出。WebSocket 的 `VoidTaskResult` 必须
  显式吞掉，否则会混进 stdout 让宿主解析失败（已实测并修正）。

**回退与 `needs_foreground`**：

- `windows_input` 的后台分支在真正发消息前检查 `capabilities.background_input`；为 false 时直接报
  `needs_foreground`，附 `blockers`，不会静默改前台。
- `windows_batch` 的 `retarget` 同样检查；后台脚本指到跨会话/更高完整性/cloaked 窗口时整段拒绝。
- `windows_input` / `windows_batch` 的 `strategy` 只接受 `auto|message/background|foreground`；
  `uia/office/browser` 明确拒绝——鼠标键盘没有这些通道。

**验收**：`cargo test -p omnicrawl-host --lib windows:: -- --include-ignored` 90 passed；
覆盖策略排序、参数互斥、CDP 端口解析与选择器表达式生成。`windows_cdp.ps1` 另外做过两次端到端验证：
本地假 WebSocket 服务（请求 `Runtime.evaluate`、返回 `{ok:true,result:{...}}`）与
`chrome.exe --headless=new --remote-debugging-port=18927` 的真实 DevTools（`2 + 2` 返回 `4`）。
Windows 控制器契约测试（`tool_args_parity` / `windows_tools_scope` / `strict_schema_declarations` /
`tool_catalog_parity`）全部通过。

**明确没做**：WPS 文字/演示的单元格以外对象模型、浏览器 `Page.navigate` / 截图 / 网络拦截、
多 Excel 实例精确绑定、WebView2 宿主进程识别（窗口属于宿主 exe 时 `kind` 仍是 `generic`）。


## 1 目标

1. 默认执行路径从「抢前台 + `SendInput`」改为「绑定目标窗口 + 语义/消息动作 + 按窗口取帧」。
2. 用户在前台做别的事（写代码、看视频、**打游戏**）时，自动化照常跑完，且：
   - `GetForegroundWindow()` 全程不变；
   - `GetCursorPos()` 全程不变（消息模式不移动指针）；
   - 不产生全屏 flip、不触发 Alt 菜单态、不把输入队列和别人绑在一起。
3. 可度量验收：≥50 步的 `windows_batch` 脚本在「前台是一个全屏游戏」的条件下跑完，
   前台句柄与光标坐标零变化，目标控件状态确实改变。
4. 向后兼容：不传 `window_handle` 的旧调用语义不变（仍走前台路径），旧参数全部保留。

## 2 非目标

- **不做进程内注入**：不注入 DLL、不 Hook `DirectInput`/`RawInput`/`Present`，不碰反作弊进程。
- **不承诺 100% 窗口可后台**：给出能力探测与显式降级，宁可报 `needs_foreground` 也不假装成功。
- **不改沙盒语义**：沙盒开启时桌面工具照旧拒绝（见 `sandbox_windows_design.md` §9）。
- 不做多机编排、不做远程桌面协议栈。

## 3 现状与根因

### 3.1 输入路径决定了「只能前台」

```
HID 设备 → win32k Raw Input Thread(RIT, 每会话一个)
        → 前台窗口所属线程的输入队列(tagQ) → GetMessage → DispatchMessage → WndProc
```

`SendInput` 只是把事件重新塞进 RIT，落点由「当前前台窗口 + 该线程焦点」决定，
API 层没有「发给某个 HWND」的参数。这就是 `input.rs` 必须在 `batch_plan.rs` 里先 `focus`
再点击的根本原因，也是 `windows_control` 要走 PowerShell 之外唯一一条「能指定窗口」的路。

要后台，只有两条合法通道：

- **线程消息队列**：`PostMessage/SendMessage` 直接进入目标线程队列，`WndProc` 收到的消息
  与真实鼠标键在结构上一致（只差 `GetMessageExtraInfo` 的注入标记）；系统级光标、焦点、
  异步键态（`GetAsyncKeyState`）**不变**。
- **UIA 提供程序**：`InvokePattern.Invoke()` 在目标进程的 provider 里执行，等价于「用户点了这个控件」，
  不需要前台、不需要坐标。

### 3.2 `SetForegroundWindow` 的三条后门都有副作用

`window.rs::activate_window` 现在依次尝试：直接调用 → `AttachThreadInput` + `BringWindowToTop`
→ 模拟一次 `ALT` → 临时 `HWND_TOPMOST`。这三条在「不和用户抢桌面」的场景里都有实际代价：

| 手段 | 能过前台锁的原因 | 副作用 |
| --- | --- | --- |
| `AttachThreadInput` | 与前台线程共享输入队列，被视为「用户正在操作的应用」 | 队列共享期间前台线程卡帧会连带挂住我方 `SendMessage`；用户按键可能被吞；解除不及时会留下附着 |
| 模拟 `ALT` | 让系统认为本进程刚收到用户输入 | 目标/前台应用进入菜单态（Alt 高亮），可能触发快捷键；游戏失焦触发全屏 flip |
| 临时置顶 | 置顶绕过 z-order 限制 | DWM 层级抖动、独占全屏下触发显示模式切换、Alt-Tab 列表顺序变化 |

结论：这条路径不是待优化项，是必须替换项。后台模式下**一次都不调用**。

### 3.3 截图源决定了「看不见后台窗口」

`screenshot.rs::capture_screen_bitmap` 是 `GetDC(NULL)` + `BitBlt`，读的是**桌面合成结果**：

- 窗口被遮挡 → 截到的是上层窗口的像素；
- 窗口最小化 → 截到桌面；
- 另一个虚拟桌面 / 独占全屏游戏运行时 → 黑帧或陈旧帧。

`target=window` 现在只是「按窗口矩形去屏幕上裁一块」，语义上是前台截图，不是窗口截图。

## 4 三级隔离与能力边界

| 级别 | 机制 | 后台输入 | 后台取帧 | 适用 | 代价 / 风险 |
| --- | --- | --- | --- | --- | --- |
| **L0 同桌面后台**（默认） | 目标窗口 + UIA/消息 + PrintWindow/WGC | 能（消息/UIA 语义动作） | 能（按窗口取帧） | Office、浏览器、Electron、资源管理器、IDE、自绘控件 | 目标用 RawInput/DirectInput 轮询时无效；UIPI 挡住高完整性窗口 |
| **L1 隐藏桌面** | `CreateDesktop` + `STARTUPINFO.lpDesktop` 启动目标，线程 `SetThreadDesktop` 后用 `SendInput` | 能（该桌面自己的前台） | 部分（GDI 应用可 `WM_PRINT`，GPU 合成应用黑帧） | 老式 Win32 工具、需要「真输入」又不吃 GPU 的程序 | 目标窗口在用户桌面不可见；DWM 不合成非活动桌面；无法与用户共享同一份文档窗口 |
| **L2 独立会话 / VM** | 第二个登录会话（服务 + `CreateProcessAsUser`）或 Hyper-V/沙箱虚拟机 + 虚拟显示器 | 能（完整，含 RawInput） | 能（该会话有自己的 DWM 与输出） | 需要绝对隔离：反作弊游戏外挂以外的重型程序、需要独占 GPU 的渲染 | 客户端 SKU 同时只允许一个交互会话（RDP 接入会踢掉本地）；VM 无 GPU 直通时性能差；需常驻服务/管理员权限 |

**结论**：L0 覆盖「办公 + 游戏同时进行」的绝大多数需求，默认只做 L0；
L1 作为「目标必须收到真输入」的可选开关（`desktop=isolated`）；
L2 只留接口与文档，不在本期实现。

## 5 总体架构

```
                      ┌──────────── tools (windows_*) ────────────┐
                      │ 参数归一 → Target::resolve → Router::run  │
                      └───────────────┬──────────────────────────┘
                                      │
        ┌─────────────────────────────┼──────────────────────────────┐
        │                             │                              │
   target.rs                     act/ (动作)                    capture/ (观察)
   hwnd/session/IL/DPI            uia.rs      语义              wgc.rs        按窗口
   FocusPolicy                    message.rs  线程消息          printwindow.rs 按窗口
   能力探测                        input.rs    前台(旧路径)      screen.rs     按屏幕(旧路径)
                                  verify.rs   回读/帧差          mod.rs        阶梯+黑帧判定
        │                             │                              │
        └──────────── lease.rs（跨进程桌面租约，命名互斥） ────────────┘
```

一次动作的闭环（关键设计，避免「发了但没生效」的假成功）：

```
1. 解析 Target（IsWindow / 会话 / 完整性级别 / DPI / 客户区原点）
2. 选阶梯：能语义就语义 → 否则线程消息 → 最后才前台（仅 policy=soft/force）
3. 执行，并记录 before 快照（元素 state 或 目标 bbox 帧哈希）
4. 在 deadline 内轮询 after 快照
      变化 → verified=true，返回
      未变 → 升级下一级阶梯；全部失败 → 结构化错误 + 诊断（不是静默成功）
5. 归还租约；RAII 保证按下态（键/鼠标）一定被抬起
```

## 6 观察层：取帧阶梯

### 6.1 顺序与判定

| 顺序 | 方法 | 覆盖 | 失败特征 | 备注 |
| --- | --- | --- | --- | --- |
| 1 | **WGC**（`IGraphicsCaptureItemInterop::CreateForWindow`） | Win10 1903+，DWM 合成的任意窗口，含被遮挡 | 最小化 → 冻结帧；`IsSupported()=false` | 需 D3D11 设备 + 帧池；一次会话可复用 |
| 2 | **PrintWindow + `PW_RENDERFULLCONTENT(2)`** | 绝大多数 GDI/WPF/Chromium(DirectComposition) 窗口 | 返回成功但全黑（硬件保护内容、部分 UWP） | 同步、无需 D3D，作为 WGC 不可用时的主力 |
| 3 | **BitBlt 屏幕**（现状） | 窗口确实在最上层 | 遮挡/最小化/其他桌面 → 内容错 | 仅在「目标就是前台窗口」时允许 |

判定为失败的条件（任一）：全零字节、单色占比 > 99.5%、与上一帧哈希相同但期望有变化、
`DwmGetWindowAttribute(DWMWA_CLOAKED)` 为真（UWP 挂起）。失败即降级，并在结果里写
`capture.fallbacks = ["wgc","printwindow"]`。

### 6.2 统一帧结构

```rust
struct Frame {
    width: u32, height: u32,
    rgba: Vec<u8>,
    space: FrameSpace,          // Window(含边框) | Client | Screen
    mapping: PixelMapping,      // 帧像素 ↔ 客户区像素（含 DPI 缩放，用有理数）
    source: CaptureSource,      // Wgc | PrintWindow | BitBlt
    stable: bool,               // 连续两帧一致
}
```

模型侧只需要 `mapping` 与 `source`，坐标换算不再靠提示词里的「按比例还原」手算。

### 6.3 DPI 与坐标

- 进程声明 **Per-Monitor V2**（`SetProcessDpiAwarenessContext`），否则 125%/150% 缩放下
  `GetWindowRect` 与像素对不上，这是当前「截图坐标 → 点击坐标」最容易错的点。
- `GetDpiForWindow(hwnd)` 取窗口 DPI，`PhysicalToLogicalPointForPerMonitorDPI` 仅在需要逻辑坐标时用；
  内部一律物理像素。
- `mapping` 用 `(num, den)` 存缩放比，避免 `f64` 往返累积误差导致末像素偏移。

### 6.4 全屏游戏共存

`SHQueryUserNotificationState()`：

- `QUNS_RUNNING_D3D_FULL_SCREEN (3)`：DWM 合成被旁路，**停止 WGC**，只用 PrintWindow；
  拒绝任何会碰 DWM/前台的调用，并在结果里提示「目标窗口取帧可能陈旧，建议游戏切无边框」。
- `QUNS_BUSY (2)` / `QUNS_PRESENTATION_MODE (4)`：降级为低频取帧（≥500ms 间隔）。
- 全屏判定同时校验 `GetForegroundWindow()` 的窗口矩形是否覆盖其所在显示器。

## 7 动作层：阶梯与校验

| 动作 | 首选（无焦点） | 次选（无焦点） | 末选（前台，需 policy 允许） | 已知失效场景 |
| --- | --- | --- | --- | --- |
| 点按钮 | `InvokePattern.Invoke()` | `WM_MOUSEACTIVATE`→`WM_ACTIVATE(WA_CLICKACTIVE)`→`WM_LBUTTONDOWN/UP` | `SendInput` | 自绘 UI 无 provider 且忽略消息 |
| 填文本 | `ValuePattern.SetValue` | `WM_SETTEXT` | `WM_CHAR` 逐字（UTF-16 码元，代理对拆两次） | 只认真实键盘的输入框、IME 相关 |
| 勾选/选中 | `TogglePattern` / `SelectionItemPattern` | 同上消息序列 | `SendInput` | — |
| 滚动 | `ScrollPattern` / `ScrollItemPattern` | `WM_MOUSEWHEEL`（**lParam 用屏幕坐标**，delta 在 `HIWORD(wParam)`） | `SendInput` | 自定义滚动条 |
| 快捷键 | 无 | `WM_KEYDOWN/UP` 发到 `GetGUIThreadInfo().hwndFocus` | `SendInput` | 注册了全局热键的程序 |
| 拖拽 | 无 | 消息序列（move 插值 + 按下/抬起 + `WM_CAPTURECHANGED` 兜底） | `SendInput` | 需要 `SetCapture` 语义的控件 |

要点：

- **鼠标消息先做窗口内激活握手**。真实点击的系统顺序是
  `WM_MOUSEACTIVATE`（父窗口）→ `WM_ACTIVATE(WA_CLICKACTIVE)` → `WM_SETFOCUS` → `WM_LBUTTONDOWN`。
  只 `PostMessage(WM_LBUTTONDOWN)` 的窗口里，一半框架会直接忽略（认为窗口没被激活）。
  握手只影响**目标线程内部**的激活状态，不改系统前台。
  **修正（已实测）**：`WM_ACTIVATE` 这条必须去掉——它进 `DefWindowProc` 后会让系统前台
  真的切到目标窗口。当前实现只发 `WM_MOUSEACTIVATE`、`WM_MOUSEMOVE`、`WM_SETFOCUS`。
- **键盘消息要发给焦点子窗口**，不是顶层窗口。`GetGUIThreadInfo(thread_id)` 拿 `hwndFocus`；
  被 UIPI 挡住时退化为「顶层窗口 + 一次 `WM_SETFOCUS` 探测」。
- **能设值就不要打字**：`SetValue` 一次跨进程调用，打字要 N 次消息 + 等待，且会被输入法劫持。
- 消息默认异步 `PostMessage`，随后用第 5 节的校验闭环轮询；需要同步语义时用
  `SendMessageTimeout(..., SMTO_ABORTIFHUNG, 200ms)`，**绝不用无超时的 `SendMessage`**（目标卡死会挂住我们）。
- 每个动作序列用 RAII 守卫记录「已按下的键/鼠标」，异常路径补发抬起消息，避免目标停在按下态。

## 8 工具契约变更（向后兼容）

| 工具 | 新增 | 语义 |
| --- | --- | --- |
| `windows_window` | `action=bind`、`focus_policy: never|soft|force` | `bind` 只解析并记录目标，不激活；`never` 下任何需要前台的路径直接返回 `needs_foreground` |
| `windows_input` | `window_handle`、`mode: auto|uia|message|foreground`、`coord: client|screen`、`verify: bool` | 带 `window_handle` 时默认 `auto`：先消息、再前台；不带则保持旧行为 |
| `windows_screenshot` | `method: auto|wgc|printwindow|bitblt`；`target=window` 改走取帧阶梯 | 返回 `source`、`mapping`、`fallbacks` |
| `windows_control` | 原生 `IUIAutomation`（替代 PowerShell 子进程）；`element`（RuntimeId 或 `#automation_id`） | 单次操作从 ~600ms 降到个位数毫秒；元素引用可跨调用复用 |
| `windows_batch` | `mode: background|foreground`、`activate` 显式替代 `focus` | `background` 下 `expect` 从**帧**取样（不再是 `GetPixel` 屏幕），`shot` 用窗口取帧 |
| 新增（可选） | `windows_observe` | 一次返回 `tree` 摘要 + 窗口帧 + `capabilities`，减少来回 |

`agent_tools.json` 里 `description` 需要同步改写：现在的文案多处写「确认前台窗口」「操作后的前台窗口」，
是前台假设的显式体现，必须改成「目标窗口 + 后台优先 + 需要前台时明确报错」。

## 9 并发、租约与共存

- 工具是 `run_in_subprocess: true`，多个子进程可能同时操作桌面：用命名互斥
  `Global\omnicrawl.desktop.lease` 串行化「取帧 + 动作 + 校验」整段，避免两段脚本的坐标互相错位。
- 同一目标窗口的 `batch` 执行期间持有独占租约；其他调用排队并返回 `waiting_for_lease`。
- 后台模式下不 `SendInput`，因此不需要 `release_on_exit` 的全局按键清理；但仍保留
  `key_up`/`mouse_up` 的补发守卫（目标内部状态）。
- 节流：全屏游戏期间取帧 ≥500ms/次；UIA `tree` 单次节点上限不变；每轮动作后固定 1 帧校验，
  不做连续录屏。

## 10 安全与边界

- **UIPI**：低完整性进程无法向高完整性窗口发消息，也无法 UIA 操作提权窗口。
  探测目标进程完整性级别（`GetTokenInformation(TokenIntegrityLevel)`），不匹配时直接
  `needs_elevation`，不要静默失败。
- **安全桌面**：UAC 提示、锁屏在另一桌面，任何 L0 手段都无效，直接拒绝。
- **反作弊 / 受保护进程**：维护拒绝清单（进程含已知反作弊驱动模块、`PPL` 保护进程），
  命中即拒绝并说明原因；**绝不**用注入「绕过」。虚拟手柄（ViGEm）等方案仅在用户明确
  要求且知晓封号风险时作为独立能力，不并入默认链路。
- **隐私**：后台取帧可拿到用户没在前台看到的内容，`windows_screenshot` 的既有提示保留，
  并在结果里标注 `source=background`，让模型知道自己看的是后台画面。

## 11 落地计划

| 阶段 | 内容 | 产物 | 预估 |
| --- | --- | --- | --- |
| P0 | `target.rs` 能力探测 + 取帧阶梯（WGC/PrintWindow）+ `mapping` + `windows_screenshot.target=window` 切换 | 可后台截图，坐标可换算 | 2–3 天 |
| P1 | 原生 `IUIAutomation` 替换 PowerShell；元素引用与 `state` 回读；`windows_control` 提速 | 语义动作全后台、毫秒级 | 3–4 天 |
| P2 | `act/message.rs`：激活握手、鼠标/键盘/滚轮消息、焦点子窗口定位、按下态守卫 | `windows_input(mode=message)` | 3–4 天 |
| P3 | `verify` 闭环 + 阶梯升级 + `needs_foreground`/`needs_elevation` 错误；`windows_batch` 后台模式；租约 | 默认后台，前台需显式授权 | 2–3 天 |
| P4 | `SHQueryUserNotificationState` 共存策略、拒绝清单、提示词与 `agent_tools.json` 文案、验收测试 | 与游戏共存 | 1–2 天 |
| 可选 | L1 `CreateDesktop` 隔离、L2 会话代理接口 | 硬目标兜底 | 另行评估 |

实际完成情况：P0、P2、P3 已落地；P1 暂缓（UIA 保持 PowerShell）；P4 只做了契约与提示词，
全屏共存策略与拒绝清单未做；可选阶段未启动。

### 验收用例

1. 前台开一个全屏/无边框游戏（或用一个覆盖全屏的视频窗口模拟），对记事本/资源管理器/Chrome
   跑 50 步脚本：`GetForegroundWindow()` 与 `GetCursorPos()` 前后一致，文本确实写入。
2. 目标窗口被完全遮挡：`windows_screenshot(target=window)` 内容正确、非黑帧。
3. 目标窗口最小化：返回明确错误（`window_minimized`），不返回黑图。
4. 提权窗口（以管理员启动的记事本）：返回 `needs_elevation`。
5. Electron 应用：`tree` + `invoke` 生效，且前台不变。
6. 消息模式对「只认 `GetAsyncKeyState` 的程序」校验失败后，能升级或明确报错（不允许假成功）。
7. 两段脚本并发：租约生效，无交叉点击。

## 12 风险清单

| 风险 | 影响 | 处置 |
| --- | --- | --- |
| 目标框架忽略消息 | 动作无效 | 校验闭环 + 升级 + 明确报错；文档标注不支持清单 |
| WGC 在部分 GPU/驱动上初始化失败 | 无法按窗口取帧 | 降级 PrintWindow；`wgc` 做成可关闭的编译/运行开关 |
| 全屏独占游戏期间 DWM 旁路 | 后台帧陈旧 | 检测并提示切无边框；不做「强行抢前台」 |
| 客户端 SKU 单会话限制 | L2 无法与本地同时交互 | L2 只作为 VM/远程方案，文档写清 |
| 原生 UIA COM 引入 STA/线程模型复杂度 | 死锁、卡顿 | 专用 STA 线程 + 所有调用带超时；provider 卡死时重启该线程 |
| 提示词与工具契约不一致 | 模型按旧假设抢前台 | P3 同批改 `agent_tools.json` 与 `computer-use.md`，并加契约测试 |
