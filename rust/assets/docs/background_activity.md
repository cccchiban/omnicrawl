# 后台活跃

常驻后台与开机自启动：让 OmniCrawl 在工作台关掉之后继续运行，并在登录时静默拉起。

## 定位

终端工作台的进程生命周期原来是「开终端 → 用 → 关终端 → 进程退出」。有两件事因此做不到：

- 关掉工作台之后还要有东西留在后台（连接器、本地接口、Agent 的常驻能力）；
- 开机之后不需要人工敲命令就能进入可用状态。

这两件事都由一个**独立的托盘进程**承担，配置入口只有一个：设置面板的「后台活跃」页（左栏第二项）。

## 两个开关

| 开关 | 配置键 | 关掉工作台后 | 开机时 |
| --- | --- | --- | --- |
| 常驻后台 | `[background] resident` | 托盘进程继续运行，任务栏留有图标；已配置的 Telegram / 飞书 / QQ 等连接器继续在后台运行 | — |
| 开机自启动 | `[background] autostart` | — | 静默拉起同一个托盘进程（无窗口） |

两项都**默认关闭**：它们会在本机留下进程与自启动项，不该由升级悄悄打开。

## 托盘进程

`omnicrawl-tray`，四个入口：

```text
omnicrawl-tray run            前台跑一个托盘进程（已有后台在跑时直接返回）
omnicrawl-tray --background   静默形态（开机自启动登记的就是这一条）
omnicrawl-tray stop           停止常驻后台
omnicrawl-tray status         打印运行状态与自启动登记状态
```

也可以经宿主转发：`omnicrawl-host tray <run|stop|status>`。

行为边界：

- **单实例**：PID 记录（`~/.OmniCrawl/tray.pid`）认定「后台是否已在跑」，重复拉起的进程直接返回，
  任务栏不会出现两个图标；
- **任务栏菜单**：右键弹出「打开 OmniCrawl / 退出 OmniCrawl」。退出结束托盘进程并清掉 PID 记录；
  双击图标在新终端窗口里拉起工作台（Windows Terminal 优先，退回 `cmd /c start`）；
- **与桌面端共用一枚图标**：托盘图标与桌面端托盘图标是同一份像素
  （`desktop/assets/omnicrawl.ico`，由 `make_tray_icon.py` 同步）。桌面端运行时它自己已经挂了
  图标，后台托盘会收起自己的图标、只做连接器托管与记忆整理；桌面端退出后后台再把图标挂回去，
  任务栏看到的是同一枚 logo 无缝留守；
- **桌面端启动时复用后台**：桌面端启动时调用 `ensure_running_with` 复用已在跑的后台，否则用
  同一个可执行文件的 `--tray-daemon` 形态拉起后台（单文件分发没有旁边的 `omnicrawl-tray.exe`）。
  右键桌面端图标「退出 OmniCrawl」只结束桌面端，后台进程与它的连接器继续保留；
- **脱离生命周期**：托盘由工作台以脱离方式创建（Windows `DETACHED_PROCESS` + 脱离宿主 Job，
  Unix 自成进程组），工作台退出（含崩溃）不会带走它；
- **托管消息连接器**：托盘运行期间按 `config.toml` 拉起已配置的 Telegram / 飞书 / QQ 等
  连接器（子进程 `omnicrawl-host connector <平台>`），并每 2 秒巡检一次——连接器意外退出会
  重新拉起；平台单例锁暂时被工作台占用时静默跳过，工作台退出后自动接管。托盘退出时一并
  终止这些连接器并释放单例锁；
- **不接管别的常驻服务**：决策接口、抓取接口、触发接口各有自己的 `ensure_running` 复用语义，
  托盘只保证「程序还在后台」，不重写它们的生命周期。

## 开机自启动的登记

只写**用户级** `Run` 项，不需要管理员权限：

```text
HKCU\Software\Microsoft\Windows\CurrentVersion\Run
  OmniCrawl = "<托盘程序绝对路径>" --background
```

- 路径带引号：`Run` 项由系统直接拼接执行，路径含空格（用户目录常见）不加引号会被截断；
- 写的是**绝对路径**：开机时的工作目录与用户当前目录无关，相对路径拉不起来；
- 开关状态以**登记表**为准，不以 `[background] autostart` 为准：用户手工删掉那条 Run 项后，
  界面上就该显示「已关闭」，否则磁盘配置与实际能力不符；
- 登记失败即视为设置未完成：写盘会被回滚，不显示一个系统层面并不存在的承诺。

## 与工作台的关系

- 启动时若 `[background] resident` 为真，工作台准备阶段就拉起托盘（已有一份则复用），
  失败只记一行启动日志，不阻断启动；
- 工作台**退出时不停托盘**——这正是该功能的全部意义；只有用户在设置里关掉过 `resident`
  （配置已是 false）时才顺手收拾一次残留进程；
- 托盘已在运行时，工作台入口不再重复拉起连接器（连接器由托盘统一托管）；连接器输出写进
  `~/.OmniCrawl/logs/<平台>.log`，托盘自身的回收与巡检告警写进 `logs/tray.log`；
- 设置面板该页每次按键都会重读 PID 记录与登记表：用户手工结束托盘之后，「常驻后台」那一行
  会从「已开启（后台运行中）」变成「已开启（后台未运行）」，不装作后台还在。

## 托盘顺带做的事：连接器托管

托盘是工作台关掉之后仍然在运行的那一方，因此由它持有后台连接器的生命周期：

- 启动时用 `omnicrawl-connectors` 的 `ConnectorProcessManager` 拉起所有配置齐全的平台
  （Telegram 需 `bot_token` 与 `allowed_user_ids`，飞书与 QQ 需 `app_id` 与 `app_secret`；
  配置齐全的 MQTT 同样沿这条通道运行）；
- 之后周期巡检（`reconcile`）：仍在运行的平台不重复拉起；退出的平台清掉旧记录并重启；
  单例锁被其它宿主占住时静默跳过，对方退出后下一轮自动接管；
- 连接器子进程绑定在托盘的 kill-on-close Job 上，托盘退出（菜单退出或 `omnicrawl-tray stop`）
  时连同后代一起回收，平台单例锁随之释放。

## 托盘顺带做的事：记忆整理

托盘是工作台关掉之后唯一还在运行的那一方，因此也只有它能观察到「用户已经离开」这个时刻。
它每 600 秒拉起一次 `omnicrawl-dream run`，由那个进程自己判断该不该整理：

| 条件 | 判据 |
| --- | --- |
| 记忆开关与做梦开关都开着 | `[memory] enabled` / `[memory] dream` |
| 有 24 小时内未整理的记忆变更 | 各存储根的 `.dream-state.json` |
| 工作台已关闭 | `~/.OmniCrawl/workspace.pid` 的进程已退出（工作台启动时写、退出时清） |

没有可整理内容时被拉起的进程只读两个小 JSON 就退出。细节见
`omnicrawl://docs/memory_system_design.md` 的「做梦」一节。

托盘**不链接** 这条链路的判定与执行（判定要用会话存储、执行要用整条 Agent 栈）：只负责按点
拉起 `omnicrawl-dream`，自己只做轮询。

## 平台支持

托盘与自启动登记都只有 **Windows** 有实现。其它平台上这两行显示「当前平台不支持」，
按键不产出配置变更，也不静默成功。托盘二进制仍在载荷里（`HOST_FILES` 与
`HOST_EXECUTABLES` 都登记了它），在那些平台上 `run` 会明确报错。

## 实现落点

| 位置 | 职责 |
| --- | --- |
| `rust/crates/omnicrawl-config/src/features/background.rs` | `[background]` 段的读写（只碰配置，不碰进程与注册表） |
| `rust/crates/omnicrawl-tray/src/tray.rs` | 隐藏消息窗口 + 任务栏图标 + 右键菜单 |
| `rust/crates/omnicrawl-tray/src/icon.rs` | 从内嵌 ICO 取一帧交给 shell（按 `SM_CXSMICON` 选尺寸，失败回落系统图标） |
| `rust/crates/omnicrawl-tray/assets/omnicrawl.ico` + `make_tray_icon.py` | 托盘图标（与桌面端 `desktop/assets/omnicrawl.ico` 同一份像素，脚本负责同步） |
| `rust/crates/omnicrawl-tray/src/resident.rs` | PID 记录、单例复用、脱离式拉起与停止 |
| `rust/crates/omnicrawl-tray/src/autostart.rs` | 用户级 `Run` 项的登记、撤销与查询 |
| `rust/crates/omnicrawl-tray/src/dream.rs` | 记忆整理的定时拉起（轮询、程序与工作区解析） |
| `rust/crates/omnicrawl-tray/src/connectors.rs` | 后台连接器托管：同目录宿主解析、启动时拉起与周期巡检 |
| `rust/crates/omnicrawl-connectors/src/autostart.rs` | 连接器监督器（`start` / `reconcile` / `close` 与平台单例锁） |
| `rust/crates/omnicrawl-tray/src/ffi.rs` | 托盘与注册表用到的 Win32 声明（不引额外绑定 crate） |
| `rust/crates/omnicrawl-tray/src/workspace_window.rs` | 双击图标时在新终端里拉起工作台 |
| `rust/crates/omnicrawl-workspace/src/workspace_marker.rs` | 工作台运行标记（`workspace.pid`，整理判据的另一半） |
| `rust/crates/omnicrawl-dream/` | 做梦的判定与执行（独立二进制，托盘只拉起它） |
| `rust/crates/omnicrawl-tui/src/ui/settings/state/background.rs` | 界面状态与两行的展示文本 |
| `rust/crates/omnicrawl-tui/src/app/background.rs` | 宿主侧：读初值、写盘并让两个开关立刻生效 |

`NOTIFYICONDATAW` 的尺寸由编译期断言钉住（x64 976 字节、x86 956 字节）：结构差一个字段或
对齐算错时，shell 只会拒绝而现象仅是「图标没出现」，运行期很难定位。

## 托盘图标

`IDI_APPLICATION` 是系统通用程序图标，托盘原来用它，任务栏里和别的后台程序长得一样。
现在图标由 `icon.rs` 从编进二进制的 ICO 里取，且与桌面端托盘图标是**同一份像素**
（`desktop/assets/omnicrawl.ico`，9 档 16–256px、32 位 DIB、带 alpha）：

- **内嵌而非随载荷**：`build-host.mjs` 只复制可执行文件与 `rust/assets/extensions/`，
  放在旁边文件会丢失；`include_bytes!` 让图标跟着二进制走，也不需要资源编译器；
- **按 `SM_CXSMICON` 选帧**：任务栏图标边长随 DPI 变（100% 是 16，150% 是 24）。
  取不到目标尺寸时优先「不小于目标里最小的那帧」，再退回最大帧；
- **帧是 32 位 DIB**：PNG 帧的尺寸支持依赖 shell 实现细节，DIB 任何版本都能喂给
  `CreateIconFromResourceEx`；AND mask 全零，透明度只由 alpha 决定；
- **自建的句柄要释放**：系统共享的 `IDI_APPLICATION` 不能 `DestroyIcon`，自建的不释放就
  每次 `run` 漏一个句柄——`TrayIcon` 用 `owned` 区分两者，窗口销毁后再释放；
- **拿不到就回落**：图标是装饰，解析或建句柄失败时退回系统图标，不让后台起不来。

桌面端的图标由 `desktop/src/tray/icon.rs` 绘制，用
`omnicrawl-desktop.exe --icon-ico desktop/assets/omnicrawl.ico` 落盘；`omnicrawl-tray` 的
`assets/make_tray_icon.py` 只做一件事：把这份桌面端图标原样复制到托盘资源里（有单测比对两份
文件逐字节一致）。改图标时先改桌面端那份并重新生成，再跑同步脚本。

注意 Win11 会把新出现的图标默认放进溢出面板（`^` 里的那个格子），这是 shell 的策略，
不是图标没挂上；需要常显时由用户在任务栏设置里把它提升出来。