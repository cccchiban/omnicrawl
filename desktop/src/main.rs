//! OmniCrawl Desktop：cpui 画的桌面客户端，与 TUI 共用宿主接口但独立实现。
//!
//! 启动：`omnicrawl-desktop.exe`
//! 出图：`omnicrawl-desktop.exe --snapshot out.bmp [chat|sessions|settings|tasks] [--dialog]`

mod app;
mod backend;
mod chat;
mod chatview;
mod commands;
mod demo;
mod diff;
mod markdown;
mod render_md;
mod snapshot;
mod toolcard;
mod ui;
mod views;

use cpui::Options;

use views::View;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(index) = args.iter().position(|arg| arg == "--snapshot") {
        let out = args
            .get(index + 1)
            .ok_or("--snapshot 需要一个输出路径，例如 --snapshot out.bmp")?;
        let view = match args.get(index + 2).map(String::as_str) {
            Some("sessions") => View::Sessions,
            Some("settings") => View::Settings,
            Some("tasks") => View::Tasks,
            _ => View::Chat,
        };
        let dialog = args.iter().any(|arg| arg == "--dialog");
        let mut app = demo::Demo::new(view, dialog);
        snapshot::render(&mut app, 1280, 860, 8, out)?;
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
