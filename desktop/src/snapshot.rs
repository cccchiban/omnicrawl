//! 离屏渲染：不建窗口，把界面画到内存里再存成 BMP。
//!
//! 用途是回归验证版式（真窗口在本机抓不到屏），帧数默认跑够让间距/贴底收敛。

use std::fs::File;
use std::io::{self, Write};

use cpui::{App, Context, Offscreen, Theme};

/// 画 `frames` 帧后写到 `path`（32 位 BMP）。
///
/// `light` 为真时用浅色主题起帧：两张图对照着看，才能确认文字没有陷进背景里。
pub fn render<A: App>(
    app: &mut A,
    width: u32,
    height: u32,
    frames: usize,
    light: bool,
    path: &str,
) -> io::Result<()> {
    // 出图要和真窗口同一套字体，否则截图里看不出换了字体之后的字距与灰度。
    let mut target = Offscreen::with_fonts(width as f32, height as f32, 1.0, &crate::font_set())
        .map_err(|error| io::Error::other(error.to_string()))?;
    let mut context = Context::new(if light { Theme::light() } else { Theme::dark() });
    // 一帧之内 cpui 会自己重算到稳定，这里多跑几帧是为了让「实测块高 → 取一屏」收敛。
    for _ in 0..frames.max(1) {
        context.frame(&mut target, app);
    }
    let snapshot = target.snapshot();
    write_bmp(path, snapshot.width, snapshot.height, &snapshot.pixels)
}

/// 32 位 BMP：像素是 0xAARRGGBB，文件里要 BGRA 且自下而上。
fn write_bmp(path: &str, width: u32, height: u32, pixels: &[u32]) -> io::Result<()> {
    let stride = width as usize * 4;
    let image_size = stride * height as usize;
    let mut file = File::create(path)?;
    let mut header = Vec::with_capacity(54);
    header.extend_from_slice(b"BM");
    header.extend_from_slice(&(54u32 + image_size as u32).to_le_bytes());
    header.extend_from_slice(&0u16.to_le_bytes());
    header.extend_from_slice(&0u16.to_le_bytes());
    header.extend_from_slice(&54u32.to_le_bytes());
    header.extend_from_slice(&40u32.to_le_bytes());
    header.extend_from_slice(&(width as i32).to_le_bytes());
    // 正数高度 = 自下而上存；写的时候按行倒序。
    header.extend_from_slice(&(height as i32).to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&32u16.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&(image_size as u32).to_le_bytes());
    header.extend_from_slice(&[0u8; 16]);
    file.write_all(&header)?;

    let mut row = vec![0u8; stride];
    for y in (0..height as usize).rev() {
        let start = y * width as usize;
        for x in 0..width as usize {
            let pixel = pixels.get(start + x).copied().unwrap_or(0xff00_0000);
            let offset = x * 4;
            row[offset] = (pixel & 0x0000_00ff) as u8;
            row[offset + 1] = ((pixel >> 8) & 0x0000_00ff) as u8;
            row[offset + 2] = ((pixel >> 16) & 0x0000_00ff) as u8;
            // 截图不看透明，统一按不透明存。
            row[offset + 3] = 0xff;
        }
        file.write_all(&row)?;
    }
    Ok(())
}
