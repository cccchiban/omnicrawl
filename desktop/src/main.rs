//! OmniCrawl Desktop：cpui 画的桌面客户端，与 TUI 共用宿主接口但独立实现。
//!
//! 启动：`omnicrawl-desktop.exe`
//! 出图：`omnicrawl-desktop.exe --snapshot out.bmp [chat|sessions|settings|tasks] [--dialog]`
//! 自检：`omnicrawl-desktop.exe --probe`（起内核、等握手、打印结果后正常收尾）
//!
//! 内核（`omnicrawl_kernel`）编在这份二进制里：单文件即可运行，不需要旁边的 `omnicrawl.exe`。

mod app;
mod attach;
mod autostart;
mod backend;
mod chat;
mod chatview;
mod clipboard;
mod math;
mod commands;
mod configview;
mod demo;
mod entityview;
mod diff;
mod highlight;
mod ink;
mod log;
mod markdown;
mod render_md;
mod snapshot;
mod toolcard;
mod tray;
mod ui;
mod views;

use cpui::Options;

use views::{SettingsTab, View};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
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
    if let Some(index) = args.iter().position(|arg| arg == "--tray-icon") {        let out = args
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
        // `--attach <文件>` 拍一张输入区挂着附件的图（图片会自动展开预览）。
        if let Some(index) = args.iter().position(|arg| arg == "--attach") {
            if let Some(path) = args.get(index + 1) {
                app = app.with_attachment(std::path::PathBuf::from(path), true);
            }
        }
        // `--net` 拍网络审批弹层。
        if args.iter().any(|arg| arg == "--net") {
            app.open_net_dialog("https://pypi.org:443", 23);
        }
        // `--tall` 拍一张更高的图：一屏装得多，能看见滚出视野的上半段（思考块等）。
        let height = if args.iter().any(|arg| arg == "--tall") {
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
        println!("现状：{}", omnicrawl_api::service::bootstrap::onejev_status());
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
        let mut desktop = app::Desktop::new();
        desktop.set_standalone(true);
        desktop.set_view(View::Tasks);
        let mut options = Options::new("OmniCrawl 任务")
            .size(880.0, 640.0)
            .min_size(560.0, 420.0);
        if let Some(icon) = window_icon() {
            options = options.icon(icon);
        }
        let result = cpui::run(options, desktop);
        result?;
        return Ok(());
    }

    let mut desktop = app::Desktop::new();
    // 自启的实例用 `--minimized`：窗口建出来之后第一帧就藏进托盘。
    desktop.set_start_hidden(args.iter().any(|arg| arg == "--minimized"));
    // `--no-tray` 不挂托盘：关窗就是关窗，适合排查或脚本化场景。
    if !args.iter().any(|arg| arg == "--no-tray") {
        tray::start();
    }
    let mut options = Options::new(tray::WINDOW_TITLE)
        .size(1280.0, 860.0)
        .min_size(960.0, 640.0);
    // 窗口图标与托盘图标同一份像素：任务栏、Alt+Tab、通知区三处长得一样。
    if let Some(icon) = window_icon() {
        options = options.icon(icon);
    }
    let result = cpui::run(options, desktop);
    // 主循环退出后把托盘图标摘掉，否则通知区会留一个点不开的灰图标。
    tray::stop();
    result?;
    Ok(())
}

/// 窗口图标：按 256 像素画一份给系统，任务栏（32）与 Alt+Tab / 高 DPI 都从它缩。
fn window_icon() -> Option<cpui::Bitmap> {
    const SIDE: u32 = 256;
    cpui::Bitmap::from_rgba(
        SIDE,
        SIDE,
        tray::icon::rgba_at(SIDE, tray::IconState::Idle, 0.0),
    )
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
