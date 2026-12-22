//! OmniCrawl Desktop：cpui 画的桌面客户端，与 TUI 共用宿主接口但独立实现。
//!
//! 启动：`omnicrawl-desktop.exe`
//! 出图：`omnicrawl-desktop.exe --snapshot out.bmp [chat|sessions|settings|tasks] [--dialog]`
//! 自检：`omnicrawl-desktop.exe --probe`（起内核、等握手、打印结果后正常收尾）
//!
//! 内核（`omnicrawl_kernel`）编在这份二进制里：单文件即可运行，不需要旁边的 `omnicrawl.exe`。
//!
//! 发布构建是 **GUI 子系统**：双击不再附带一个控制台窗口。带参数运行（自检 / 出图 / 版本）
//! 时由 `startup::prepare_output` 接管父进程的控制台，输出照旧打在终端里；双击则落盘到
//! `%LOCALAPPDATA%\OmniCrawl\logs\console.log`。开发构建保留控制台，`cargo run` 直接看日志。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod agentview;
mod attach;
mod autostart;
mod backend;
mod chat;
mod chatview;
mod chrome;
mod clipboard;
mod commands;
mod configview;
mod demo;
mod diff;
mod entityview;
mod git;
mod highlight;
mod ink;
mod lightbox;
mod log;
mod logo;
mod markdown;
mod math;
mod mcpview;
mod render_md;
mod snapshot;
mod startup;
mod tabs;
mod toolcard;
mod tray;
mod ui;
mod views;
mod visual;

use cpui::Options;

use views::{SettingsTab, View};

/// 任务页「独立窗口」的标题：看门狗要按它找窗口，两处必须同一个字符串。
const TASKS_WINDOW_TITLE: &str = "OmniCrawl 任务";

/// 桌面端自己充当后台常驻进程时的隐藏参数：单文件分发里没有旁边的 `omnicrawl-tray.exe`，
/// 由桌面端把自己按这个参数再拉起来，复用 `omnicrawl_tray::run_tray` 那套后台逻辑。
const TRAY_DAEMON_FLAG: &str = "--tray-daemon";

/// 编译期由 `build.rs` 放进 `OUT_DIR` 的 `omnicrawl-brush` 执行体：
/// 桌面版单文件分发时，沙盒内的 bash 在磁盘上找不到它时释放到本地缓存再用。
const EMBEDDED_SANDBOX_BASH: &[u8] = include_bytes!(env!("OMNICRAWL_EMBEDDED_BRUSH"));

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `--tray-daemon`：桌面端作为后台常驻进程运行（由主实例的 `ensure_running_with` 拉起）。
    // 走与独立 `omnicrawl-tray` 完全相同的托盘/连接器/记忆整理逻辑，直到用户从托盘菜单退出。
    if args.first().map(String::as_str) == Some(TRAY_DAEMON_FLAG) {
        let environment = omnicrawl_config::core::runtime::ConfigEnvironment::from_process();
        omnicrawl_tray::run_tray(&environment)?;
        return Ok(());
    }
    // 单文件分发没有与主程序同目录的 omnicrawl-brush.exe：先把内嵌副本登记给宿主，
    // `find_sandboxed_bash` 仍优先用磁盘上的（npm 包/构建产物），缺失时才释放内嵌副本。
    omnicrawl_host::tools::command::install_embedded_sandbox_bash(EMBEDDED_SANDBOX_BASH);
    // 双击启动（只有界面开关、没有别的参数）走 GUI 通道：不弹控制台，stdout/stderr 落盘。
    // 其余都是命令行用法（自检 / 出图 / 版本），要接管父进程的控制台才看得见输出。
    let gui = args
        .iter()
        .all(|arg| matches!(arg.as_str(), "--minimized" | "--no-tray" | "--tasks-window"));
    startup::prepare_output(!gui);
    // 每次启动都记一行：出「一堆窗口」时能数出到底被启动了几次、分别带了什么参数。
    crate::log::line(&format!(
        "启动：pid {} GUI={gui} 参数 {:?}",
        std::process::id(),
        args
    ));
    // 沙盒运行时自动提权：Windows AppContainer 真隔离需要管理员权限（回环豁免 / ACL 授权）。
    // 未提权时用 UAC 拉起管理员实例并退出当前进程；用户拒绝则记日志后按普通权限继续。
    let sandbox_environment = omnicrawl_config::core::runtime::ConfigEnvironment::from_process();
    let sandbox_window = gui && !args.iter().any(|arg| arg == "--tasks-window");
    let needs_admin = sandbox_window
        && omnicrawl_host::sandbox::elevation::sandbox_needs_elevation(&sandbox_environment);
    // 只留一个实例：托盘里那份才是「应用」，再双击把它的窗口叫出来就好，
    // 不要多起一份内核、多占一份配置与托盘图标。`--tasks-window` 是第二个视图，允许并存。
    if sandbox_window && startup::already_running() {
        startup::focus_existing(tray::WINDOW_TITLE);
        return Ok(());
    }
    if needs_admin {
        // 管理员实例马上要起来接替本进程：先放掉本进程占着的单实例互斥体，
        // 否则新实例启动时会把还在退出的旧进程判成「已有实例」然后自己退出。
        startup::release_instance_lock();
        match omnicrawl_host::sandbox::elevation::relaunch_elevated() {
            omnicrawl_host::sandbox::elevation::Elevation::Relaunched => return Ok(()),
            omnicrawl_host::sandbox::elevation::Elevation::Failed(reason) => {
                crate::log::line(&format!(
                    "自动获取管理员权限失败，继续以普通权限运行：{reason}"
                ));
                // 提权没成，把刚让出去的单实例互斥体重新占回来（返回值此时应为 false）。
                let _ = startup::already_running();
            }
            omnicrawl_host::sandbox::elevation::Elevation::NotNeeded => {}
        }
    }
    // 崩溃也要留痕：内核线程与界面线程在同一个进程里，任何一个 panic 都只打到 stderr，
    // 而从资源管理器/开机自启拉起来时 stderr 没人看。原始 hook 保留，控制台里照旧有输出。
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        crate::log::line(&format!("崩溃：{info}"));
        hook(info);
    }));
    // 剪贴板自检：只读不写，报告这次粘进来的是什么（文件 / 位图 / 文本 / 空）。
    if args.iter().any(|arg| arg == "--clipboard-probe") {
        match clipboard::read() {
            clipboard::Payload::Files(paths) => {
                println!("剪贴板：{} 个文件", paths.len());
                for path in paths {
                    println!("  {}", path.display());
                }
            }
            clipboard::Payload::Image(path) => println!("剪贴板：位图 → {}", path.display()),
            clipboard::Payload::Text(text) => println!(
                "剪贴板：文本 {} 字，首行「{}」",
                text.chars().count(),
                text.lines().next().unwrap_or("")
            ),
            clipboard::Payload::Empty => println!("剪贴板：空或读不到"),
        }
        return Ok(());
    }
    // 版本：桌面端与内置内核现在是同一个产品，两行一起报，排查「内核是不是旧的那份」时有用。
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!(
            "OmniCrawl Desktop {}（内置内核 omnicrawl {}）",
            env!("CARGO_PKG_VERSION"),
            omnicrawl_kernel::VERSION
        );
        return Ok(());
    }
    // 内核自检：进程内内核连起两次（切会话 = 重起内核），退出码 0 表示两次都拿到了新会话。
    if args.iter().any(|arg| arg == "--kernel-selftest") {
        std::process::exit(app::kernel_selftest());
    }
    // 托盘自检：真的挂一次图标再摘掉，退出码 0 表示挂上了。
    if args.iter().any(|arg| arg == "--tray-selftest") {
        tray::start();
        let mut state = tray::state();
        for _ in 0..80 {
            if state != tray::STATE_STARTING {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
            state = tray::state();
        }
        println!("托盘状态 {state}（1=已挂载，2=失败）");
        if state == tray::STATE_READY {
            // 富交互的三条线各走一遍：自绘图标（GDI 真造句柄）、悬停提示、气泡通知。
            for (icon, phase, note) in [
                (tray::IconState::Busy, 0.10_f32, "生成中 10%"),
                (tray::IconState::Busy, 0.55, "生成中 55%"),
                (tray::IconState::Attention, 0.0, "有事等你"),
                (tray::IconState::Idle, 0.0, "就绪"),
            ] {
                tray::set_tip(&format!("OmniCrawl Desktop · 自检 · {note}"));
                let accepted = tray::set_state(icon);
                println!("图标 {icon:?} 相位 {phase:.2} 提示「{note}」 NIM_MODIFY={accepted}");
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
            let accepted = tray::notify(
                "托盘自检",
                "气泡、图标、悬停提示三条线都通了；右键菜单里的“新建会话”“停止当前回合”会排队给界面。",
                tray::Level::Info,
            );
            println!("气泡已发：托盘自检 NIM_MODIFY={accepted}");
        }
        tray::stop();
        std::process::exit(if state == tray::STATE_READY { 0 } else { 3 });
    }
    // exe 图标：把同一份像素落成多尺寸 .ico，给 build.rs 编进资源段。
    if let Some(index) = args.iter().position(|arg| arg == "--icon-ico") {
        let out = args
            .get(index + 1)
            .ok_or("--icon-ico 需要一个输出路径，例如 --icon-ico assets/omnicrawl.ico")?;
        // 16 是通知区的最小档，256 是资源管理器大图标；每档单独重画，不靠缩放。
        tray::ico::write(
            std::path::Path::new(out),
            &[16, 20, 24, 32, 40, 48, 64, 128, 256],
            tray::IconState::Idle,
        )?;
        println!("已写出 {out}");
        return Ok(());
    }
    // 图标自检：把几种状态放大拼成一张 PNG，肉眼确认画的到底是什么。
    if let Some(index) = args.iter().position(|arg| arg == "--tray-icon") {
        let out = args
            .get(index + 1)
            .ok_or("--tray-icon 需要一个输出路径，例如 --tray-icon icon.png")?;
        tray_icon_sheet(std::path::Path::new(out))?;
        println!("已写出 {out}");
        return Ok(());
    }
    // 开机自启自检：读 → 写 → 回读 → 还原，报告三段的真实结果。
    if args.iter().any(|arg| arg == "--autostart-selftest") {
        let before = autostart::enabled();
        println!("原先：{before} {}", autostart::registered_command());
        if let Err(error) = autostart::set_enabled(true) {
            println!("写入失败：{error}");
            std::process::exit(4);
        }
        let written = autostart::enabled();
        println!("写入后：{written} {}", autostart::registered_command());
        if let Err(error) = autostart::set_enabled(before) {
            println!("还原失败：{error}");
            std::process::exit(5);
        }
        println!("还原后：{}", autostart::enabled());
        std::process::exit(if written { 0 } else { 4 });
    }
    if args.iter().any(|arg| arg == "--probe") {
        // 无窗口自检：这条路径能证明「界面 → 后端 → 内核」这段接得上，出问题能直接看退出码。
        let code = app::probe();
        std::process::exit(code);
    }
    if let Some(index) = args.iter().position(|arg| arg == "--snapshot") {
        let out = args
            .get(index + 1)
            .ok_or("--snapshot 需要一个输出路径，例如 --snapshot out.bmp")?;
        let spec = args.get(index + 2).map(String::as_str).unwrap_or("chat");
        let dialog = args.iter().any(|arg| arg == "--dialog");
        let (view, tab, empty) = match spec {
            "sessions" => (View::Sessions, SettingsTab::Runtime, false),
            "tasks" => (View::Tasks, SettingsTab::Runtime, false),
            "welcome" => (View::Chat, SettingsTab::Runtime, true),
            // `settings` / `settings:<栏名>`，栏名取 `SettingsTab::key()`
            // （配置栏是 `settings:config:<段名>`，例如 `settings:config:sandbox`）。
            other => match other.strip_prefix("settings") {
                Some(rest) => {
                    let key = rest.trim_start_matches(':');
                    let tab = if key.is_empty() {
                        SettingsTab::Runtime
                    } else {
                        SettingsTab::parse(key).unwrap_or(SettingsTab::Runtime)
                    };
                    (View::Settings, tab, false)
                }
                None => (View::Chat, SettingsTab::Runtime, false),
            },
        };
        let mut app = demo::Demo::new(view, dialog, tab, empty);
        // `md`：Markdown 样张（标题/列表/任务/引用/代码/表格/分隔线/公式各来一块）。
        if spec == "md" {
            app = app.markdown();
        }
        // `think`：只留一段中英混排的思考块，用来看行距。
        if spec == "think" {
            app = app.reasoning_only();
        }
        // `subagent`：切到子代理那格标签，看只读正文那一页。
        if spec == "subagent" {
            app = app.subagent_tab();
        }
        // `preview`：生成中翻看另一条会话，看只读快照那一页（含底部说明）。
        if spec == "preview" {
            app = app.preview_tab();
        }
        // `--queue=fold|all`：排上几条待发消息，看排队列表折叠 / 展开的样子。
        if let Some(arg) = args.iter().find(|arg| arg.starts_with("--queue=")) {
            app = app.queued(&arg[8..] == "all");
        }
        // `--git`：把右侧 Git 变更面板撑起来（假状态，只看排版）。
        if args.iter().any(|arg| arg == "--git") {
            app = app.with_git();
        }
        // `--stress=40`：造 40 轮长对话，量滚动时的帧耗时（配合 `OMNI_DEBUG_LAYOUT`，
        // 超过 16ms 的帧会写进 desktop.log）。
        if let Some(arg) = args.iter().find(|arg| arg.starts_with("--stress=")) {
            let rounds = arg[9..].parse::<usize>().unwrap_or(20).clamp(1, 400);
            app = app.stress(rounds);
        }
        // `--scroll=1200`：把对话区钉在这个偏移上，拍/量「滚上去之后」的那一屏。
        if let Some(arg) = args.iter().find(|arg| arg.starts_with("--scroll=")) {
            let scroll = arg[9..].parse::<f32>().unwrap_or(0.0).max(0.0);
            app = app.scrolled(scroll);
        }
        // `--attach <文件>` 拍一张输入区挂着附件的图（图片会自动展开预览）。
        if let Some(index) = args.iter().position(|arg| arg == "--attach") {
            if let Some(path) = args.get(index + 1) {
                app = app.with_attachment(std::path::PathBuf::from(path), true);
            }
        }
        // `--compose "/se"` 往输入框里放草稿：看自动长高、命令候选与高亮。
        if let Some(index) = args.iter().position(|arg| arg == "--compose") {
            if let Some(text) = args.get(index + 1) {
                app = app.with_composer(text);
            }
        }
        // `--net` 拍网络审批弹层。
        if args.iter().any(|arg| arg == "--net") {
            app.open_net_dialog("https://pypi.org:443", 23);
        }
        // `--models` 拍 `/model` 的模型清单弹层。
        if args.iter().any(|arg| arg == "--models") {
            app = app.open_model_picker();
        }
        // `--lightbox` 拍点开的大图（拖动 / 缩放 / 复制的顶栏）；`--lightbox=3` 拍放大之后的样子。
        if let Some(arg) = args.iter().find(|arg| arg.starts_with("--lightbox")) {
            let zoom = arg
                .split_once('=')
                .and_then(|(_, value)| value.parse::<f32>().ok())
                .unwrap_or(1.0);
            app = app.open_lightbox(zoom);
        }
        // `--tall` 拍一张更高的图：一屏装得多，能看见滚出视野的上半段（思考块等）。
        // `--height=602` 拍指定高度：屏幕小的时候窗口会被压矮，得能在那个高度上看一眼。
        let height = if let Some(arg) = args.iter().find(|arg| arg.starts_with("--height=")) {
            arg[9..].parse::<u32>().unwrap_or(860).clamp(320, 4000)
        } else if args.iter().any(|arg| arg == "--tall") {
            1400
        } else {
            860
        };
        // `--light` 用浅色主题出图：深浅两版对照，才看得出文字有没有陷进背景。
        let light = args.iter().any(|arg| arg == "--light");
        app = app.appearance(if light {
            cpui::Appearance::Light
        } else {
            cpui::Appearance::Dark
        });
        snapshot::render(&mut app, 1280, height, 8, light, out)?;
        println!("已写出 {out}");
        return Ok(());
    }

    // 权重下载自检：不打界面，跑一遍 api 里那条下载路径（已就绪会立刻返回）。
    if args.iter().any(|arg| arg == "--fetch-selftest") {
        let progress = omnicrawl_onejev::ProgressHandle::new();
        println!(
            "现状：{}",
            omnicrawl_api::service::bootstrap::onejev_status()
        );
        let outcome = omnicrawl_api::service::bootstrap::fetch_onejev_model(&progress);
        let snapshot = progress.snapshot();
        println!(
            "进度快照：{} · {:?} · {}",
            snapshot.stage,
            snapshot.ratio(),
            snapshot.detail()
        );
        match outcome {
            Ok(text) => println!("完成：{text}"),
            Err(error) => println!("失败：{error}"),
        }
        return Ok(());
    }
    // 独立窗口（任务页）：cpui 一个进程一个窗口，所以是「再起一个自己」。
    // 它只是第二个视图——不挂托盘、不重复准备外部服务、窗口也小一号。
    if args.iter().any(|arg| arg == "--tasks-window") {
        // 同上：连点「独立窗口」不该叠出一堆任务窗，已经有一个就把它叫出来。
        if !startup::claim_window(TASKS_WINDOW_TITLE) {
            return Ok(());
        }
        let mut desktop = app::Desktop::new();
        desktop.set_standalone(true);
        desktop.set_view(View::Tasks);
        let (tasks_w, tasks_h) = fit_to_workarea(880.0, 640.0);
        let mut options = Options::new(TASKS_WINDOW_TITLE)
            .size(tasks_w, tasks_h)
            .min_size(560.0f32.min(tasks_w), 420.0f32.min(tasks_h))
            .fonts(font_set());
        if let Some(icon) = window_icon() {
            options = options.icon(icon);
        }
        startup::arm_window(TASKS_WINDOW_TITLE, false);
        let result = cpui::run(options, desktop);
        result?;
        return Ok(());
    }

    // 建窗前的最后一道闸：互斥体没拦住（跨权限级别启动、名字被占等）也不能叠出第二个
    // 主窗口——桌面上已有同名窗口就只唤醒它，然后退出。
    if !startup::claim_window(tray::WINDOW_TITLE) {
        return Ok(());
    }
    let mut desktop = app::Desktop::new();
    // 自启的实例用 `--minimized`：窗口建出来之后第一帧就藏进托盘。
    desktop.set_start_hidden(args.iter().any(|arg| arg == "--minimized"));
    // `--no-tray` 不挂托盘：关窗就是关窗，适合排查或脚本化场景。
    let no_tray = args.iter().any(|arg| arg == "--no-tray");
    if !no_tray {
        tray::start();
        // 桌面端启动时复用后台运行功能：已有后台托盘（例如终端工作台先开的）就直接复用，
        // 否则把自己按 `--tray-daemon` 拉起来做后台（单文件分发没有 omnicrawl-tray.exe）。
        // 桌面端与后台是两个进程：右键桌面端图标退出只结束桌面端，后台继续留守。
        match std::env::current_exe() {
            Ok(exe) => {
                let outcome = omnicrawl_tray::ensure_running_with(
                    &sandbox_environment,
                    &exe,
                    &[TRAY_DAEMON_FLAG],
                    false,
                );
                crate::log::line(&format!("后台常驻：{}", outcome.message));
            }
            Err(error) => {
                crate::log::line(&format!("后台常驻未启动：取不到当前程序路径（{error}）"));
            }
        }
    }
    // 设计尺寸 1280×860，但屏幕（尤其 125% 缩放的小屏）装不下就得缩：窗口比工作区
    // 还高时，底部那截（输入框、发送钮）会落到屏幕外，看着像「界面缺了一块」。
    let (main_w, main_h) = fit_to_workarea(1280.0, 860.0);
    let mut options = Options::new(tray::WINDOW_TITLE)
        .size(main_w, main_h)
        // 贴左上角而不是居中：窗口比工作区矮不了多少时，居中会把底边推到任务栏下面，
        // 输入区和发送钮就点不到了。
        .position(24.0, 24.0)
        .min_size(960.0f32.min(main_w), 640.0f32.min(main_h))
        .fonts(font_set());
    // 窗口图标与托盘图标同一份像素：任务栏、Alt+Tab、通知区三处长得一样。
    if let Some(icon) = window_icon() {
        options = options.icon(icon);
    }
    // 首帧看门狗：cpui 先隐藏建窗、画完首帧再显示，而 Windows 的隐藏窗口收不到 WM_PAINT。
    // 没有这一步，窗口永远不出现，双击之后只剩一个控制台（见 startup.rs）。
    startup::arm_window(
        tray::WINDOW_TITLE,
        args.iter().any(|arg| arg == "--minimized"),
    );
    let result = cpui::run(options, desktop);
    // 主循环退出后把托盘图标摘掉，否则通知区会留一个点不开的灰图标。
    tray::stop();
    result?;
    Ok(())
}

/// 把窗口尺寸夹进工作区（单位与 `Options::size` 一致：逻辑像素）。
///
/// `SystemParametersInfoW` 给的是物理像素，而 cpui / winit 的 `size` 收逻辑像素：
/// 125% 缩放下 `1280×860` 实际开出来是 1600×1075 物理，比 1080 的屏幕还高，
/// 底部那截（输入框、发送钮）就落到屏幕外面，看着像界面缺了一块。
/// 这里按系统 DPI 折回逻辑尺寸，再留 24px 边距。
#[cfg(windows)]
fn fit_to_workarea(width: f32, height: f32) -> (f32, f32) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
    // SAFETY: 只读系统参数；`RECT` 在本函数栈上，指针交给 API 填，返回后不再外传。
    unsafe {
        let mut area = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let asked = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            &mut area as *mut RECT as *mut core::ffi::c_void,
            0,
        );
        if asked == 0 {
            return (width, height);
        }
        let dpi = GetDpiForSystem() as f32;
        let scale = if dpi >= 48.0 { dpi / 96.0 } else { 1.0 };
        let usable_w = (area.right - area.left) as f32 / scale;
        let usable_h = (area.bottom - area.top) as f32 / scale;
        // 留足余量：Windows 对这种超出屏幕的窗口会二次缩，缩完的 client 比请求还小，
        // 而 cpui 的布局仍按请求尺寸算——差出来的那截就是被裁掉的输入区。
        (
            width.min(usable_w * 0.82).max(640.0),
            height.min(usable_h * 0.82).max(480.0),
        )
    }
}

#[cfg(not(windows))]
fn fit_to_workarea(width: f32, height: f32) -> (f32, f32) {
    (width, height)
}

/// 窗口图标：按 256 像素画一份给系统，任务栏（32）与 Alt+Tab / 高 DPI 都从它缩。
///
/// 像素**不再**直接读 `assets/omnicrawl.png`：那张是薯片本身（**黑底不透明**的 256 方块），
/// 拿它当窗口图标，任务栏上就是一个黑方角块，和 exe 资源里的圆角块对不上。现在统一走
/// [`tray::icon::rgba_at`]——和托盘、`--icon-ico` 写出的 `.ico`、exe 资源同一份像素，
/// 圆角、底色渐变、薯片比例只在这一处定义，改一次全都跟着变。
fn window_icon() -> Option<cpui::Bitmap> {
    const SIDE: u32 = 256;
    let pixels = tray::icon::rgba_at(SIDE, tray::IconState::Idle, 0.0);
    cpui::Bitmap::from_rgba(SIDE, SIDE, pixels)
}

/// 界面字体：HarmonyOS Sans；另加一档块字用的等宽栈（见 [`logo::LOGO_FONT`]）。
///
/// 字体文件随程序一起发布（安装目录下的 `fonts/`），不要求用户先装进系统：装到
/// `Program Files` 之后程序目录只读，但读字体不受影响。开发态没有 `fonts/`，
/// 退回仓库里的 `assets/fonts`；两个地方都没有才用系统里同名的已安装字体，
/// 再没有就是平台默认——缺字体是观感问题，不该拦住启动。
fn font_set() -> cpui::FontSet {
    let mut fonts = cpui::FontSet::default();
    // 欢迎页块字用的等宽栈，**必须第一个加**：`logo::LOGO_FONT` 就是 `Custom(0)`，也就是
    // 栈在 `FontSet::stacks` 里的第 0 项。列在这里的字体都带方块字（█ U+2588 / ▒ U+2592），
    // 而且方块与空格同宽——界面字 HarmonyOS Sans SC 缺 `▒`，缺字回退到雅黑就换字宽，
    // 8×93 的块字会歪成一片。找不到时往后一个一个试，最后落到系统的等宽默认（也是这两种之一）。
    let logo_stack = fonts.add(cpui::FontStack::monospaced(vec![
        cpui::FontSpec::Name("Cascadia Mono".into()),
        cpui::FontSpec::Name("Consolas".into()),
        cpui::FontSpec::Name("DejaVu Sans Mono".into()),
        cpui::FontSpec::Name("Menlo".into()),
    ]));
    debug_assert_eq!(
        logo_stack,
        logo::LOGO_FONT,
        "块字的等宽栈必须是第一个栈，否则 LOGO_FONT 指到别的字体上"
    );
    let mut ui: Vec<cpui::FontSpec> = Vec::new();
    // 三个字重都要给：cpui 在同族里按字重挑，少了 Bold 标题会画成常规粗细。
    for weight in ["Regular", "Medium", "Bold"] {
        if let Some(path) = harmony_font(weight) {
            ui.push(cpui::FontSpec::Path(path));
        }
    }
    if ui.is_empty() {
        ui.push(cpui::FontSpec::Name("HarmonyOS Sans SC".into()));
    }
    // 兜底：字体缺字（emoji、少见符号）时按这个顺序往下找。
    ui.push(cpui::FontSpec::Name("Microsoft YaHei UI".into()));
    ui.push(cpui::FontSpec::Name("Segoe UI".into()));
    fonts.ui = ui;
    // 汉字字形按简体中文挑，别让日文字形混进来。
    fonts.cjk_language = Some("zh-cn".into());
    fonts
}

/// 找一个字重的字体文件：程序目录下 `fonts/` 优先，开发态退回仓库 `assets/fonts`。
fn harmony_font(weight: &str) -> Option<std::path::PathBuf> {
    let name = format!("HarmonyOS_Sans_SC_{weight}.ttf");
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
    {
        let beside = dir.join("fonts").join(&name);
        if beside.exists() {
            return Some(beside);
        }
    }
    let in_repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("fonts")
        .join(name);
    in_repo.exists().then_some(in_repo)
}

/// 把托盘图标的几种状态放大拼成一张 PNG：空闲、扫掠三帧、有事等你。
///
/// 图标是算出来的像素，出问题时肉眼比日志快；`6×` 放大后锯齿与配色一眼能看出来。
fn tray_icon_sheet(out: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    use image::{imageops, ImageFormat, Rgba, RgbaImage};

    use tray::icon::{rgba, State, SIZE};

    let frames = [
        (State::Idle, 0.0_f32),
        (State::Busy, 0.0),
        (State::Busy, 0.33),
        (State::Busy, 0.66),
        // 权重下载的进度环：三段比例，肉眼看得出「填到哪」。
        (State::Progress, 0.0),
        (State::Progress, 0.25),
        (State::Progress, 0.5),
        (State::Progress, 0.75),
        (State::Progress, 1.0),
        (State::Attention, 0.0),
    ];
    let zoom = 6_u32;
    let pad = 8_u32;
    let side = SIZE * zoom;
    let width = frames.len() as u32 * side + (frames.len() as u32 + 1) * pad;
    let height = side + 2 * pad;
    let mut sheet = RgbaImage::from_pixel(width, height, Rgba([22, 26, 36, 255]));
    for (index, (state, phase)) in frames.iter().enumerate() {
        let icon = RgbaImage::from_raw(SIZE, SIZE, rgba(*state, *phase))
            .ok_or("图标像素长度对不上 32×32×4")?;
        let scaled = imageops::resize(&icon, side, side, imageops::FilterType::Nearest);
        let x = pad + index as u32 * (side + pad);
        imageops::overlay(&mut sheet, &scaled, x as i64, pad as i64);
    }
    sheet.save_with_format(out, ImageFormat::Png)?;
    Ok(())
}
