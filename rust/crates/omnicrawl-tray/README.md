# omnicrawl-tray

后台常驻：任务栏托盘图标、右键退出与开机自启动登记。

## 模块分工

| 文件 | 职责 |
| --- | --- |
| `src/lib.rs` | 模块根与对外导出 |
| `src/main.rs` | 二进制入口：`run` / `--background` / `stop` / `status` |
| `src/tray.rs` | 隐藏消息窗口 + 任务栏图标 + 右键菜单（`run` 的消息循环实体） |
| `src/icon.rs` | 内嵌 ICO 的取帧与 `HICON` 生命周期（按 `SM_CXSMICON` 选尺寸，失败回落系统图标） |
| `assets/omnicrawl.ico` | 托盘图标：与桌面端 `desktop/assets/omnicrawl.ico` 同一份像素（9 个尺寸 16–256px、32 位 DIB 帧、带 alpha） |
| `assets/make_tray_icon.py` | 从桌面端 `desktop/assets/omnicrawl.ico` 同步到本目录的脚本 |
| `src/resident.rs` | PID 记录、单例复用、脱离式拉起与停止、日志落点 |
| `src/autostart.rs` | 用户级 `Run` 项的登记、撤销与查询 |
| `src/dream.rs` | 记忆整理（做梦）的定时拉起：轮询、程序与工作区解析 |
| `src/ffi.rs` | 托盘与注册表用到的 Win32 声明（不引额外绑定 crate） |
| `src/workspace_window.rs` | 双击图标/菜单「打开」时在新终端里拉起工作台 |

## 关键决策

- **不引第三方绑定 crate**：与 `omnicrawl-host` 的桌面工具同一取舍——只声明用到的符号。
  `NOTIFYICONDATAW` 的尺寸由编译期断言钉住（x64 976 / x86 956 字节）：结构差一个字段或
  对齐算错时 shell 只会拒绝，现象仅是「图标没出现」，运行期极难定位。
- **PID 记录即事实**：复用判据是「记录里的进程还活着」，不做端口探测（这里没有端口），
  也不与其它常驻服务（决策/抓取/触发接口）互相管理。
- **脱离宿主生命周期**：Windows `DETACHED_PROCESS` + `CREATE_BREAKAWAY_FROM_JOB`
  （父 Job 未开放 breakaway 时退回不带该标志的一次重试），Unix `process_group(0)`。
- **只写用户级 Run 项**：`HKCU\...\Run`，不需要管理员权限；路径带引号且必须是绝对路径。
- **硬编码的托盘消息子表**：右键菜单用 `TPM_RETURNCMD` 直接取选中 id 再分派，
  `WM_COMMAND` 分支只作兜底——`TrackPopupMenu` 的这条路径不依赖消息派发窗口。
- **托盘图标内嵌进二进制**：`build-host.mjs` 只复制可执行文件与 `rust/assets/extensions/`，
  放在旁边的 `.ico` 会随安装丢失；`include_bytes!` 让图标跟着二进制走，也避免引入资源编译器。
  运行时按 `SM_CXSMICON` 挑最贴近的一帧（DPI 变化时边长会变），全无可用帧才回落系统图标。
  这份 ICO 与桌面端托盘图标逐字节一致（单测钉住）：桌面端运行时后台托盘收起自己的图标，
  桌面端退出后再挂回同一枚图标，任务栏不会出现两个不同 logo，也不会在退出后换脸。
  桌面端启动时通过 `ensure_running_with(env, current_exe, &["--tray-daemon"], ..)` 复用/拉起后台，
  右键桌面端图标退出只结束桌面端，后台进程继续保留。
- **做梦的判定不在托盘里**：托盘只按时敲一下门（拉起 `omnicrawl-dream run`），判定要用记忆
  根与变更水位（`omnicrawl-session`），执行要用整条 Agent 栈（`omnicrawl-api`）。把判定搬进来
  就得让托盘二进制从几百 KB 涨到几十 MB，而托盘的全部价值就是「小、静、常驻」。
  没有可整理内容时被拉起的进程只读两个小 JSON 就退出。

## 平台支持

只有 Windows 有托盘与自启动实现。其它平台上：

- `run` / `--background` 明确报错（不静默成功）；
- `stop` / `status` 仍可用（读 PID 文件与 `live_pid` 的跨平台探测）；
- TUI 的「后台活跃」页两行显示「当前平台不支持」，按键不产出配置变更。

## 已知边界

- 托盘不接管内核与连接器：工作台退出后内核与连接器按各自既有语义收尾，托盘只保证
  「程序还在后台，且任务栏有可关闭的入口」；
- `status` 的「已登记」读的是登记表，与 `[background] autostart` 可能不一致
  （用户手工删过 Run 项），这是刻意的：界面与命令都以系统实际状态为准；
- 托盘日志落在 `<用户配置目录>/logs/tray.log`，只在拉起托盘时重定向；
  `--background` 形态本身没有窗口，日志是它唯一的输出去处。