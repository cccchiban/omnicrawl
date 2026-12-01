//! OmniCrawl Desktop：cpui 画的桌面客户端，与 TUI 共用宿主接口但独立实现。
//!
//! 启动：`omnicrawl-desktop.exe`
//! 出图：`omnicrawl-desktop.exe --snapshot out.bmp [chat|sessions|settings|tasks] [--dialog]`
//! 自检：`omnicrawl-desktop.exe --probe`（起内核、等握手、打印结果后正常收尾）

mod app;
mod attach;
mod autostart;
mod backend;
mod chat;
mod chatview;
mod commands;
mod configview;
mod demo;
mod diff;
mod highlight;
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
        tray::stop();
        std::process::exit(if state == tray::STATE_READY { 0 } else { 3 });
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
        snapshot::render(&mut app, 1280, height, 8, out)?;
        println!("已写出 {out}");
        return Ok(());
    }

    let mut desktop = app::Desktop::new();
    // 自启的实例用 `--minimized`：窗口建出来之后第一帧就藏进托盘。
    desktop.set_start_hidden(args.iter().any(|arg| arg == "--minimized"));
    // `--no-tray` 不挂托盘：关窗就是关窗，适合排查或脚本化场景。
    if !args.iter().any(|arg| arg == "--no-tray") {
        tray::start();
    }
    let options = Options::new(tray::WINDOW_TITLE)
        .size(1280.0, 860.0)
        .min_size(960.0, 640.0);
    let result = cpui::run(options, desktop);
    // 主循环退出后把托盘图标摘掉，否则通知区会留一个点不开的灰图标。
    tray::stop();
    result?;
    Ok(())
}
