//! 按窗口取帧：后台观察的地基。
//!
//! 与 `screenshot.rs` 的屏幕 BitBlt 不同，这里的像素来自**窗口自己**：
//! `PrintWindow(PW_RENDERFULLCONTENT)` 让窗口把内容画进我们提供的 DC，
//! 因此被别的窗口遮挡、被切到后台都不影响结果。
//!
//! 取帧顺序为 `PrintWindow` → WGC → 屏幕 `BitBlt`。后者只在目标确实位于
//! 最上层时才有意义，命中它时会在结果里标 `background=false`，让模型知道
//! 自己看的可能不是这个窗口的内容。

use std::ffi::c_void;

use serde_json::{json, Value};

use super::super::error::ToolError;
use super::args::last_error;
use super::ffi;
use super::target::Target;

/// 取帧方式。`Auto` 是默认：先按窗口取，黑帧再退回屏幕。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMethod {
    Auto,
    PrintWindow,
    Wgc,
    BitBlt,
}

impl CaptureMethod {
    pub const VALUES: [&'static str; 4] = ["auto", "printwindow", "wgc", "bitblt"];

    pub fn parse(value: Option<&Value>) -> Result<Self, ToolError> {
        let raw = match value {
            None | Some(Value::Null) => return Ok(Self::Auto),
            Some(Value::String(text)) => text.trim().to_lowercase(),
            Some(other) => {
                return Err(ToolError::new(format!(
                    "method 必须是字符串，当前为 {}。",
                    super::args::argument_text(Some(other))
                )))
            }
        };
        match raw.as_str() {
            "auto" => Ok(Self::Auto),
            "printwindow" => Ok(Self::PrintWindow),
            "wgc" => Ok(Self::Wgc),
            "bitblt" => Ok(Self::BitBlt),
            _ => Err(ToolError::new(format!(
                "method 不支持：{raw}。可用值：{}。",
                Self::VALUES.join("、")
            ))),
        }
    }
}

/// 一张窗口帧：像素 + 坐标映射 + 来源。
#[derive(Debug, Clone)]
pub struct Captured {
    pub width: i64,
    pub height: i64,
    /// RGBA，顶向下，`width * height * 4` 字节。
    pub pixels: Vec<u8>,
    tiles: Vec<u64>,
    pub source: &'static str,
    pub fallbacks: Vec<&'static str>,
    pub target: Target,
    /// 帧的 (0,0) 对应的屏幕坐标：窗口帧是窗口左上角，屏幕帧是裁剪区左上角。
    pub origin_x: i64,
    pub origin_y: i64,
}

impl Captured {
    /// 帧像素 → 屏幕坐标。缩放比为 1 时就是加原点。
    #[allow(dead_code)] // 与 `to_frame` 成对：对外换算与测试都要用。
    pub fn to_screen(&self, x: i64, y: i64) -> (i64, i64) {
        let scale_x = self.scale_x();
        let scale_y = self.scale_y();
        (
            self.origin_x + (x as f64 / scale_x).round() as i64,
            self.origin_y + (y as f64 / scale_y).round() as i64,
        )
    }

    /// 屏幕坐标 → 帧像素。落在帧外返回 `None`，调用方据此报「点不在窗口内」。
    pub fn to_frame(&self, x: i64, y: i64) -> Option<(i64, i64)> {
        if self.width <= 0 || self.height <= 0 {
            return None;
        }
        let scale_x = self.scale_x();
        let scale_y = self.scale_y();
        let fx = ((x - self.origin_x) as f64 * scale_x).round() as i64;
        let fy = ((y - self.origin_y) as f64 * scale_y).round() as i64;
        if fx < 0 || fy < 0 || fx >= self.width || fy >= self.height {
            return None;
        }
        Some((fx, fy))
    }

    pub fn scale_x(&self) -> f64 {
        let window_width = self.target.width();
        if window_width > 0 && self.width > 0 {
            self.width as f64 / window_width as f64
        } else {
            1.0
        }
    }

    pub fn scale_y(&self) -> f64 {
        let window_height = self.target.height();
        if window_height > 0 && self.height > 0 {
            self.height as f64 / window_height as f64
        } else {
            1.0
        }
    }

    /// 取一个屏幕坐标的像素；帧外返回 `None`。
    pub fn pixel_at_screen(&self, x: i64, y: i64) -> Option<[u8; 3]> {
        let (fx, fy) = self.to_frame(x, y)?;
        let index = ((fy * self.width + fx) * 4) as usize;
        let pixel = self.pixels.get(index..index + 3)?;
        Some([pixel[0], pixel[1], pixel[2]])
    }

    /// 帧的身份：内容是否变化靠它比较，避免重复截同一画面。
    pub fn fingerprint(&self) -> u64 {
        aggregate(&self.tiles)
    }

    /// 给模型看的元数据：帧尺寸、来源、坐标映射与回退链。
    pub fn meta(&self) -> Value {
        json!({
            "width": self.width,
            "height": self.height,
            "source": self.source,
            "background": self.source != "bitblt",
            "fallbacks": self.fallbacks,
            "mapping": {
                "space": "window",
                "origin": [self.origin_x, self.origin_y],
                "client_offset": [
                    self.target.client_left - self.origin_x,
                    self.target.client_top - self.origin_y
                ],
                "scale": [self.scale_x(), self.scale_y()],
                "dpi": self.target.dpi,
            },
        })
    }
}

/// 按窗口取帧。最小化窗口直接报错：它不渲染，任何方法都只会给出陈旧画面。
pub fn capture_window(target: &Target, method: CaptureMethod) -> Result<Captured, ToolError> {
    let _dpi = ffi::DpiGuard::enter();
    if target.minimized {
        return Err(ToolError::new(
            "目标窗口已最小化：后台取帧拿不到内容，请先恢复窗口（不需要切到前台）。",
        ));
    }
    let width = target.width();
    let height = target.height();
    if width.saturating_mul(height) > 100_000_000 {
        return Err(ToolError::new("窗口像素过多。"));
    }
    if width <= 0 || height <= 0 {
        return Err(ToolError::new("目标窗口尺寸为 0，无法取帧。"));
    }

    let mut fallbacks: Vec<&'static str> = Vec::new();
    if matches!(method, CaptureMethod::Auto | CaptureMethod::PrintWindow) {
        match print_window_bitmap(target).and_then(|bmp| read_bitmap(bmp, width, height)) {
            Ok(pixels) if !looks_blank(&pixels) => {
                return Ok(build(target, pixels, "printwindow", fallbacks))
            }
            Ok(_) if method == CaptureMethod::PrintWindow => {
                return Err(ToolError::new(
                    "PrintWindow 取帧返回空白，请改用 method=auto。",
                ))
            }
            Err(e) if method == CaptureMethod::PrintWindow => return Err(e),
            _ => fallbacks.push("printwindow"),
        }
    }
    if matches!(method, CaptureMethod::Auto | CaptureMethod::Wgc) {
        match super::wgc::capture(target) {
            Ok(pixels) if !looks_blank(&pixels) => {
                return Ok(build(target, pixels, "wgc", fallbacks))
            }
            Ok(_) if method == CaptureMethod::Wgc => {
                return Err(ToolError::new("WGC 取帧返回空白。"))
            }
            Err(e) if method == CaptureMethod::Wgc => return Err(e),
            _ => fallbacks.push("wgc"),
        }
    }
    let bitmap = screen_bitmap(target.window_left, target.window_top, width, height)?;
    Ok(build(
        target,
        read_bitmap(bitmap, width, height)?,
        "bitblt",
        fallbacks,
    ))
}

fn read_bitmap(bitmap: ffi::Hbitmap, width: i64, height: i64) -> Result<Vec<u8>, ToolError> {
    let result = bitmap_pixels(bitmap, width, height);
    unsafe { ffi::DeleteObject(bitmap) };
    result
}

const TILE: usize = 32;
const OFFSET: u64 = 0xcbf29ce484222325;
const PRIME: u64 = 0x100000001b3;

pub(super) fn tile_hashes(pixels: &[u8], width: i64) -> Vec<u64> {
    let stride = width as usize * 4;
    let columns = (width as usize).div_ceil(TILE);
    let mut hashes = vec![OFFSET; columns * (pixels.len() / stride).div_ceil(TILE)];
    for (y, row) in pixels.chunks_exact(stride).enumerate() {
        for (x, part) in row.chunks(TILE * 4).enumerate() {
            let hash = &mut hashes[y / TILE * columns + x];
            *hash = part
                .iter()
                .fold(*hash, |h, b| (h ^ u64::from(*b)).wrapping_mul(PRIME));
        }
    }
    hashes
}

pub(super) fn aggregate(tiles: &[u64]) -> u64 {
    tiles
        .iter()
        .fold(OFFSET, |h, b| (h ^ b).wrapping_mul(PRIME))
}

#[derive(Debug)]
pub struct FrameDelta {
    pub changed_tiles: usize,
    pub changed_ratio: f64,
    pub region: Option<(i64, i64, i64, i64)>,
}

pub fn diff_frames(before: &Captured, after: &Captured) -> FrameDelta {
    let resized = (before.width, before.height) != (after.width, after.height);
    let cols = (after.width as usize).div_ceil(TILE);
    let (mut left, mut top, mut right, mut bottom) = (after.width, after.height, 0, 0);
    let mut count = 0;
    for (i, hash) in after.tiles.iter().enumerate() {
        if !resized && before.tiles.get(i) == Some(hash) {
            continue;
        }
        count += 1;
        let (x, y) = ((i % cols * TILE) as i64, (i / cols * TILE) as i64);
        left = left.min(x);
        top = top.min(y);
        right = right.max(x + TILE as i64);
        bottom = bottom.max(y + TILE as i64);
    }
    FrameDelta {
        changed_tiles: count,
        changed_ratio: count as f64 / after.tiles.len().max(1) as f64,
        region: (count > 0).then_some((
            left,
            top,
            right.min(after.width),
            bottom.min(after.height),
        )),
    }
}

fn build(
    target: &Target,
    pixels: Vec<u8>,
    source: &'static str,
    fallbacks: Vec<&'static str>,
) -> Captured {
    Captured {
        width: target.width(),
        height: target.height(),
        tiles: tile_hashes(&pixels, target.width()),
        pixels,
        source,
        fallbacks,
        target: target.clone(),
        origin_x: target.window_left,
        origin_y: target.window_top,
    }
}

/// 空白帧判定：全零，或单色占比超过 99.5%。
///
/// 不做「与原帧相同」的判断——那是 `verify` 的事，取帧层只负责识别「没画」。
pub fn looks_blank(pixels: &[u8]) -> bool {
    if pixels.is_empty() {
        return true;
    }
    let mut counts: [u32; 16] = [0; 16];
    let mut total: u32 = 0;
    for pixel in pixels.chunks_exact(4) {
        let bucket = ((pixel[0] >> 6) as usize) << 2
            | ((pixel[1] >> 6) as usize) << 1
            | (pixel[2] >> 6) as usize;
        counts[bucket & 0x0F] += 1;
        total += 1;
    }
    if total == 0 {
        return true;
    }
    let dominant = counts.iter().copied().max().unwrap_or(0);
    dominant as f64 / total as f64 > 0.995
}

fn print_window_bitmap(target: &Target) -> Result<ffi::Hbitmap, ToolError> {
    let width = target.width() as i32;
    let height = target.height() as i32;
    let screen_dc = unsafe { ffi::GetDC(std::ptr::null_mut()) };
    if screen_dc.is_null() {
        return Err(last_error("获取屏幕设备上下文失败"));
    }
    let mut memory_dc: ffi::Hdc = std::ptr::null_mut();
    let mut bitmap: ffi::Hbitmap = std::ptr::null_mut();
    let mut previous: ffi::Hgdiobj = std::ptr::null_mut();
    let outcome = (|| -> Result<ffi::Hbitmap, ToolError> {
        memory_dc = unsafe { ffi::CreateCompatibleDC(screen_dc) };
        if memory_dc.is_null() {
            return Err(last_error("创建取帧内存设备上下文失败"));
        }
        bitmap = unsafe { ffi::CreateCompatibleBitmap(screen_dc, width, height) };
        if bitmap.is_null() {
            return Err(last_error("创建取帧位图失败"));
        }
        previous = unsafe { ffi::SelectObject(memory_dc, bitmap) };
        if previous.is_null() {
            return Err(last_error("选择取帧位图失败"));
        }
        let ok = unsafe {
            ffi::PrintWindow(
                target.handle as ffi::Hwnd,
                memory_dc,
                ffi::PW_RENDERFULLCONTENT,
            )
        };
        if ok == 0 {
            return Err(last_error("PrintWindow 取帧失败"));
        }
        Ok(bitmap)
    })();

    match outcome {
        Ok(handle) => {
            if !memory_dc.is_null() && !previous.is_null() {
                unsafe { ffi::SelectObject(memory_dc, previous) };
            }
            if !memory_dc.is_null() {
                unsafe { ffi::DeleteDC(memory_dc) };
            }
            unsafe { ffi::ReleaseDC(std::ptr::null_mut(), screen_dc) };
            Ok(handle)
        }
        Err(error) => {
            if !bitmap.is_null() {
                unsafe { ffi::DeleteObject(bitmap) };
            }
            if !memory_dc.is_null() {
                unsafe { ffi::DeleteDC(memory_dc) };
            }
            unsafe { ffi::ReleaseDC(std::ptr::null_mut(), screen_dc) };
            Err(error)
        }
    }
}

fn screen_bitmap(x: i64, y: i64, width: i64, height: i64) -> Result<ffi::Hbitmap, ToolError> {
    let screen_dc = unsafe { ffi::GetDC(std::ptr::null_mut()) };
    if screen_dc.is_null() {
        return Err(last_error("获取屏幕设备上下文失败"));
    }
    let mut memory_dc: ffi::Hdc = std::ptr::null_mut();
    let mut bitmap: ffi::Hbitmap = std::ptr::null_mut();
    let mut previous: ffi::Hgdiobj = std::ptr::null_mut();
    let outcome = (|| -> Result<ffi::Hbitmap, ToolError> {
        memory_dc = unsafe { ffi::CreateCompatibleDC(screen_dc) };
        if memory_dc.is_null() {
            return Err(last_error("创建截图内存设备上下文失败"));
        }
        bitmap = unsafe { ffi::CreateCompatibleBitmap(screen_dc, width as i32, height as i32) };
        if bitmap.is_null() {
            return Err(last_error("创建截图位图失败"));
        }
        previous = unsafe { ffi::SelectObject(memory_dc, bitmap) };
        if previous.is_null() {
            return Err(last_error("选择截图位图失败"));
        }
        if unsafe {
            ffi::BitBlt(
                memory_dc,
                0,
                0,
                width as i32,
                height as i32,
                screen_dc,
                x as i32,
                y as i32,
                ffi::SRCCOPY | ffi::CAPTUREBLT,
            )
        } == 0
        {
            return Err(last_error("复制屏幕像素失败"));
        }
        Ok(bitmap)
    })();

    match outcome {
        Ok(handle) => {
            if !memory_dc.is_null() && !previous.is_null() {
                unsafe { ffi::SelectObject(memory_dc, previous) };
            }
            if !memory_dc.is_null() {
                unsafe { ffi::DeleteDC(memory_dc) };
            }
            unsafe { ffi::ReleaseDC(std::ptr::null_mut(), screen_dc) };
            Ok(handle)
        }
        Err(error) => {
            if !bitmap.is_null() {
                unsafe { ffi::DeleteObject(bitmap) };
            }
            if !memory_dc.is_null() {
                unsafe { ffi::DeleteDC(memory_dc) };
            }
            unsafe { ffi::ReleaseDC(std::ptr::null_mut(), screen_dc) };
            Err(error)
        }
    }
}

/// GDI 位图 → RGBA（顶向下）。与 `screenshot.rs` 同一口径：BGRA 换序并强制不透明。
fn bitmap_pixels(bitmap: ffi::Hbitmap, width: i64, height: i64) -> Result<Vec<u8>, ToolError> {
    let mut info = ffi::BitmapInfo::default();
    info.header.size = std::mem::size_of::<ffi::BitmapInfoHeader>() as u32;
    info.header.width = width as i32;
    info.header.height = -(height as i32);
    info.header.planes = 1;
    info.header.bit_count = 32;
    info.header.compression = ffi::BI_RGB;

    let mut buffer = vec![0u8; (width * height * 4).max(4) as usize];
    let screen_dc = unsafe { ffi::GetDC(std::ptr::null_mut()) };
    if screen_dc.is_null() {
        return Err(last_error("获取屏幕设备上下文失败"));
    }
    let lines = unsafe {
        ffi::GetDIBits(
            screen_dc,
            bitmap,
            0,
            height as u32,
            buffer.as_mut_ptr() as *mut c_void,
            &mut info,
            ffi::DIB_RGB_COLORS,
        )
    };
    unsafe { ffi::ReleaseDC(std::ptr::null_mut(), screen_dc) };
    if lines == 0 {
        return Err(last_error("读取取帧像素失败"));
    }
    for pixel in buffer.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    Ok(buffer)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn blank_detection_catches_uniform_frames() {
        let black = vec![0u8; 64 * 4];
        assert!(looks_blank(&black));
    }

    #[test]
    fn blank_detection_accepts_real_content() {
        let mut pixels = vec![0u8; 64 * 4];
        for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
            pixel[0] = (index * 37 % 255) as u8;
            pixel[1] = (index * 91 % 255) as u8;
            pixel[2] = (index * 13 % 255) as u8;
            pixel[3] = 255;
        }
        assert!(!looks_blank(&pixels));
    }

    #[test]
    fn capture_method_rejects_unknown_values() {
        let error = CaptureMethod::parse(Some(&json!("dwm"))).unwrap_err();
        assert!(error.message.contains("auto、printwindow、wgc、bitblt"));
    }

    pub(crate) fn sample_target() -> Target {
        let target = Target {
            handle: 1,
            title: String::new(),
            class_name: String::new(),
            process_id: 0,
            process_name: String::new(),
            process_path: String::new(),
            session_id: Some(1),
            integrity: "medium".to_string(),
            dpi: 96,
            monitor_dpi: 96,
            monitor_bounds: [0, 0, 1920, 1080],
            visible: true,
            enabled: true,
            minimized: false,
            cloaked: false,
            window_left: 100,
            window_top: 200,
            window_right: 900,
            window_bottom: 700,
            client_left: 108,
            client_top: 231,
            client_width: 784,
            client_height: 461,
        };
        target
    }

    fn fixture(pixels: Vec<u8>) -> Captured {
        build(&sample_target(), pixels, "printwindow", vec![])
    }
    #[test]
    fn frame_delta_detects_small_change() {
        let mut p = vec![0; 800 * 500 * 4];
        let before = fixture(p.clone());
        for y in 488..500 {
            for x in 788..800 {
                p[(y * 800 + x) * 4 + 2] = 1;
            }
        }
        let after = fixture(p);
        let delta = diff_frames(&before, &after);
        assert_eq!(delta.changed_tiles, 1);
        assert_eq!(delta.region, Some((768, 480, 800, 500)));
        assert_ne!(before.fingerprint(), after.fingerprint());
    }
    #[test]
    fn identical_frames_report_none() {
        let f = fixture(vec![1; 800 * 500 * 4]);
        assert!(diff_frames(&f, &f).region.is_none());
    }
    #[test]
    fn fingerprint_stable_across_calls() {
        let f = fixture(vec![2; 800 * 500 * 4]);
        assert_eq!(f.fingerprint(), fixture(f.pixels.clone()).fingerprint());
    }
    #[test]
    fn mapping_round_trips_a_point() {
        let mut frame = fixture(vec![0; 800 * 500 * 4]);
        for dpi in [96, 144, 192] {
            frame.target.monitor_dpi = dpi;
            assert_eq!(frame.to_frame(108, 231), Some((8, 31)));
            assert_eq!(frame.to_screen(8, 31), (108, 231));
        }
        assert_eq!(frame.to_frame(100, 200), Some((0, 0)));
        assert_eq!(frame.to_screen(0, 0), (100, 200));
        assert_eq!(frame.to_frame(899, 699), Some((799, 499)));
        assert_eq!(frame.to_frame(99, 200), None);
    }

    /// 真实桌面冒烟：手工执行 `cargo test -- --ignored`。
    #[test]
    #[ignore = "需要真实桌面与可见窗口"]
    fn captures_a_real_window() {
        let hwnd = (unsafe { ffi::GetForegroundWindow() }) as isize;
        if hwnd == 0 {
            return;
        }
        let target = Target::resolve(hwnd).expect("解析前台窗口");
        let captured = capture_window(&target, CaptureMethod::Auto).expect("取帧");
        assert_eq!(
            captured.pixels.len(),
            (captured.width * captured.height * 4) as usize
        );
        assert!(
            !looks_blank(&captured.pixels),
            "取帧全黑：source={} target={}x{}",
            captured.source,
            captured.width,
            captured.height
        );
    }
}
