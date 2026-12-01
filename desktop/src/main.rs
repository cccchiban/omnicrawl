//! OmniCrawl Desktop：cpui 画的桌面客户端，与 TUI 共用宿主接口但独立实现。
//!
//! 启动：`omnicrawl-desktop.exe`
//! 出图：`omnicrawl-desktop.exe --snapshot out.bmp [chat|sessions|settings|tasks] [--dialog]`
//! 自检：`omnicrawl-desktop.exe --probe`（起内核、等握手、打印结果后正常收尾）

mod app;
mod attach;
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
mod ui;
mod views;

use cpui::Options;

use views::{SettingsTab, View};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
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

    let desktop = app::Desktop::new();
    let options = Options::new("OmniCrawl Desktop")
        .size(1280.0, 860.0)
        .min_size(960.0, 640.0);
    cpui::run(options, desktop)?;
    Ok(())
}
