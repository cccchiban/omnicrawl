//! 剪贴板直读：cpui 只给 `Ui::copy_text`（单向写），读这一侧没有接口，所以继续对着 Win32 做。
//!
//! 三种内容，按「越具体越优先」取一种：
//!
//! 1. `CF_HDROP`：资源管理器里复制的文件 → 路径直接当附件（和拖进来等价）；
//! 2. `CF_DIB` / `CF_DIBV5`：截图工具、复制图片留下的设备无关位图 → 补一个 BMP 文件头落盘，
//!    再用 `image` 转成 PNG。模型的视觉通道只吃 png/jpeg/webp，裸 DIB 谁都不认；
//! 3. `CF_UNICODETEXT`：纯文本 → 交给「长文本折叠」（`Desktop::pending_paste`）。
//!
//! 位图那条路只写文件、不碰屏幕：剪贴板里的 DIB 是没有文件头的裸像素块，补 14 字节文件头
//! 就是合法 BMP，`bmp_file()` 是纯函数，单测直接喂假 DIB 验证。

use std::path::PathBuf;

/// 剪贴板里这次到底有什么。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Payload {
    /// 复制的是文件（可能多个）。
    Files(Vec<PathBuf>),
    /// 复制的是位图，已经落成 PNG。
    Image(PathBuf),
    /// 复制的是文本。
    Text(String),
    /// 空、或者读不到（被别的程序占着）。
    Empty,
}

#[cfg(windows)]
pub use imp::read;

#[cfg(not(windows))]
pub fn read() -> Payload {
    Payload::Empty
}

/// 给裸 DIB 补一个 BMP 文件头。`None` 表示这段字节不像 DIB（太短、头字段不合法）。
///
/// BMP 文件头 14 字节：`BM` + 文件大小 + 两个保留字 + 像素偏移；后面原样跟 DIB。
/// 偏移 = 14 + `biSize` + 调色板大小，调色板只在小位深（≤8bpp）或 `BI_BITFIELDS` 时存在。
pub fn bmp_file(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let read_u32 = |at: usize| -> Option<u32> {
        dib.get(at..at + 4)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    let read_u16 = |at: usize| -> Option<u16> {
        dib.get(at..at + 2)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
    };
    let header_size = read_u32(0)? as usize;
    if header_size < 40 || header_size > dib.len() {
        return None;
    }
    let bit_count = read_u16(14)?;
    let compression = read_u32(16)?;
    let colors_used = read_u32(32).unwrap_or(0) as usize;

    // 调色板：小位深按色数算，16/32 位的 BI_BITFIELDS 只有三个掩码（12 字节）。
    let palette = if bit_count <= 8 {
        let colors = if colors_used != 0 {
            colors_used
        } else {
            1_usize << bit_count
        };
        colors * 4
    } else if compression == 3 {
        12
    } else {
        0
    };
    let offset = 14 + header_size + palette;
    let total = 14 + dib.len();
    if offset > total {
        return None;
    }

    let mut file = Vec::with_capacity(total);
    file.extend_from_slice(b"BM");
    file.extend_from_slice(&(total as u32).to_le_bytes());
    file.extend_from_slice(&0_u32.to_le_bytes());
    file.extend_from_slice(&(offset as u32).to_le_bytes());
    file.extend_from_slice(dib);
    Some(file)
}

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;
    use std::ptr::null_mut;
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
    use windows_sys::Win32::UI::Shell::{DragQueryFileW, HDROP};

    use super::{bmp_file, Payload};

    /// 拿剪贴板：别的程序可能正开着，重试几次比直接放弃体面。
    unsafe fn lock() -> bool {
        for _ in 0..8 {
            if OpenClipboard(null_mut()) != 0 {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    /// 读一次剪贴板。调用方只关心「这次粘的是什么」，读不到一律 `Empty`。
    pub fn read() -> Payload {
        unsafe {
            if !lock() {
                return Payload::Empty;
            }
            let payload = read_locked();
            CloseClipboard();
            payload
        }
    }

    unsafe fn read_locked() -> Payload {
        if IsClipboardFormatAvailable(CF_HDROP as u32) != 0 {
            let files = read_files();
            if !files.is_empty() {
                return Payload::Files(files);
            }
        }
        if IsClipboardFormatAvailable(CF_DIBV5 as u32) != 0
            || IsClipboardFormatAvailable(CF_DIB as u32) != 0
        {
            if let Some(path) = read_image() {
                return Payload::Image(path);
            }
        }
        if IsClipboardFormatAvailable(CF_UNICODETEXT as u32) != 0 {
            if let Some(text) = read_text() {
                if !text.trim().is_empty() {
                    return Payload::Text(text);
                }
            }
        }
        Payload::Empty
    }

    /// 把 `HANDLE` 内容拷成一段字节。剪贴板里的句柄都归系统，不能锁住不放。
    unsafe fn bytes(handle: HANDLE) -> Option<Vec<u8>> {
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        if size == 0 {
            return None;
        }
        let pointer = GlobalLock(handle);
        if pointer.is_null() {
            return None;
        }
        let slice = std::slice::from_raw_parts(pointer as *const u8, size);
        let copy = slice.to_vec();
        GlobalUnlock(handle);
        Some(copy)
    }

    unsafe fn read_files() -> Vec<PathBuf> {
        let handle = GetClipboardData(CF_HDROP as u32);
        if handle.is_null() {
            return Vec::new();
        }
        let drop = handle as HDROP;
        // 0xFFFFFFFF 取数量，是 `DragQueryFileW` 的约定。
        let count = DragQueryFileW(drop, 0xFFFF_FFFF, null_mut(), 0);
        let mut paths = Vec::new();
        for index in 0..count {
            let length = DragQueryFileW(drop, index, null_mut(), 0) as usize;
            if length == 0 {
                continue;
            }
            let mut buffer = vec![0_u16; length + 1];
            let written = DragQueryFileW(drop, index, buffer.as_mut_ptr(), buffer.len() as u32);
            if written == 0 {
                continue;
            }
            let path = String::from_utf16_lossy(&buffer[..written as usize]);
            paths.push(PathBuf::from(path));
        }
        paths
    }

    unsafe fn read_text() -> Option<String> {
        let handle = GetClipboardData(CF_UNICODETEXT as u32);
        let raw = bytes(handle)?;
        // 宽字符串：按 u16 解读，遇到 0 收尾。
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        if units.is_empty() {
            return None;
        }
        Some(String::from_utf16_lossy(&units))
    }

    /// DIB → 临时 PNG。文件名带毫秒时间戳，连拍不会互相覆盖。
    unsafe fn read_image() -> Option<PathBuf> {
        let handle = GetClipboardData(CF_DIB as u32);
        let mut dib = bytes(handle);
        if dib.is_none() {
            if IsClipboardFormatAvailable(CF_DIBV5 as u32) != 0 {
                dib = bytes(GetClipboardData(CF_DIBV5 as u32));
            }
        }
        let dib = dib?;
        let file = bmp_file(&dib)?;
        let image = image::load_from_memory_with_format(&file, image::ImageFormat::Bmp).ok()?;
        // 不少程序复制的 32 位 DIB 的 alpha 全是 0：直接存会得到一张全透明 PNG。
        let image = opaque_if_blank(image);
        let path = clip_path();
        image.save(&path).ok()?;
        Some(path)
    }

    /// 整张图 alpha 全 0 就当作不透明——32 位 DIB 常见这个坑。
    fn opaque_if_blank(image: image::DynamicImage) -> image::DynamicImage {
        let rgba = image.to_rgba8();
        let blank = rgba.pixels().all(|pixel| pixel.0[3] == 0);
        if !blank {
            return image::DynamicImage::ImageRgba8(rgba);
        }
        let mut fixed = rgba;
        for pixel in fixed.pixels_mut() {
            pixel.0[3] = 255;
        }
        image::DynamicImage::ImageRgba8(fixed)
    }

    fn clip_path() -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join("omni");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("clip-{stamp}.png"))
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一份最小 DIB：40 字节头 + 两个像素（24 位，行按 4 字节对齐）。
    fn tiny_dib() -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40_u32.to_le_bytes()); // biSize
        dib.extend_from_slice(&1_i32.to_le_bytes()); // biWidth
        dib.extend_from_slice(&1_i32.to_le_bytes()); // biHeight
        dib.extend_from_slice(&1_u16.to_le_bytes()); // biPlanes
        dib.extend_from_slice(&24_u16.to_le_bytes()); // biBitCount
        dib.extend_from_slice(&0_u32.to_le_bytes()); // biCompression = BI_RGB
        dib.extend_from_slice(&4_u32.to_le_bytes()); // biSizeImage
        dib.extend_from_slice(&0_i32.to_le_bytes()); // x 每米
        dib.extend_from_slice(&0_i32.to_le_bytes()); // y 每米
        dib.extend_from_slice(&0_u32.to_le_bytes()); // biClrUsed
        dib.extend_from_slice(&0_u32.to_le_bytes()); // biClrImportant
        dib.extend_from_slice(&[0x10, 0x20, 0x30, 0x00]); // 一个像素 + 行对齐
        dib
    }

    #[test]
    fn bmp_header_points_at_the_pixels() {
        let dib = tiny_dib();
        let file = bmp_file(&dib).expect("合法 DIB 应该能补头");
        assert_eq!(&file[..2], b"BM");
        assert_eq!(file.len(), 14 + dib.len());
        let size = u32::from_le_bytes([file[2], file[3], file[4], file[5]]) as usize;
        assert_eq!(size, file.len());
        let offset = u32::from_le_bytes([file[10], file[11], file[12], file[13]]) as usize;
        assert_eq!(offset, 14 + 40);
    }

    #[test]
    fn bmp_bytes_decode_as_an_image() {
        let file = bmp_file(&tiny_dib()).expect("合法 DIB");
        let image = image::load_from_memory_with_format(&file, image::ImageFormat::Bmp)
            .expect("补过头就该是合法 BMP");
        assert_eq!((image.width(), image.height()), (1, 1));
    }

    #[test]
    fn paletted_dib_reserves_palette_in_offset() {
        let mut dib = tiny_dib();
        // 改成 8 位、256 色：偏移要往后挪 1024 字节的调色板，末尾也得真有这块。
        dib[14] = 8;
        dib[15] = 0;
        dib.extend(std::iter::repeat(0_u8).take(1024));
        let file = bmp_file(&dib).expect("8 位 DIB");
        let offset = u32::from_le_bytes([file[10], file[11], file[12], file[13]]) as usize;
        assert_eq!(offset, 14 + 40 + 1024);
    }

    #[test]
    fn short_or_bogus_input_is_rejected() {
        assert!(bmp_file(&[0_u8; 12]).is_none());
        let mut dib = tiny_dib();
        dib[0] = 200; // biSize 比整段还大
        dib[1] = 0;
        dib[2] = 0;
        dib[3] = 0;
        assert!(bmp_file(&dib).is_none());
    }
}
