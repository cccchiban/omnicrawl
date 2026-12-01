//! 把算出来的图标包成 Windows `.ico`。
//!
//! 托盘与任务栏用的是运行期算出来的 `HICON`（见 `tray::icon`），但资源管理器里那个
//! 「双击的图标」读的是 exe 里的 `RT_GROUP_ICON`——那是链接期就要有的文件，只能先把
//! 同一份像素落成 `.ico`，再由 `build.rs` 用 `rc.exe` 编进可执行文件。
//!
//! 每一档都写成 32 位 BMP（`BITMAPINFOHEADER` + BGRA 自下而上 + 1bpp 掩码），
//! 不用 PNG 压缩的条目：老一点的工具（图标缓存、某些安装器）认不全。

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use super::icon::{rgba_at, State};

/// 写一份多尺寸 `.ico`。`sizes` 里每档单独重画，不靠缩放。
pub fn write(path: &Path, sizes: &[u32], state: State) -> io::Result<()> {
    let mut images: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for size in sizes {
        images.push((*size, dib(*size, &rgba_at(*size, state, 0.0))));
    }

    let mut out = Vec::new();
    // ICONDIR：保留位 0、类型 1（图标）、条目数。
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    // 图片数据紧跟在目录之后。
    let mut offset = 6 + 16 * images.len() as u32;
    for (size, data) in &images {
        let side = if *size >= 256 { 0 } else { *size as u8 };
        out.push(side);
        out.push(side);
        out.push(0); // 调色板数：真彩为 0
        out.push(0); // 保留
        out.extend_from_slice(&1u16.to_le_bytes()); // 平面数
        out.extend_from_slice(&32u16.to_le_bytes()); // 位深
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in &images {
        out.extend_from_slice(data);
    }

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut file = fs::File::create(path)?;
    file.write_all(&out)
}

/// 一档图片：`BITMAPINFOHEADER`（高度写两倍，含掩码）+ BGRA 自下而上 + 1bpp 掩码。
fn dib(size: u32, rgba: &[u8]) -> Vec<u8> {
    let side = size as usize;
    let mask_stride = side.div_ceil(32) * 4;
    let pixels = side * side * 4;
    let mask = mask_stride * side;
    let mut out = Vec::with_capacity(40 + pixels + mask);

    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(side as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&((side as i32) * 2).to_le_bytes()); // biHeight：颜色 + 掩码
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&((pixels + mask) as u32).to_le_bytes()); // biSizeImage
    for _ in 0..4 {
        out.extend_from_slice(&0u32.to_le_bytes()); // 分辨率与调色板
    }

    // 颜色位图：自下而上，BGRA；全透明像素连 RGB 一起清零，缩小时边缘才不会发黑。
    for y in (0..side).rev() {
        for x in 0..side {
            let index = (y * side + x) * 4;
            let (r, g, b, a) = (
                rgba[index],
                rgba[index + 1],
                rgba[index + 2],
                rgba[index + 3],
            );
            if a == 0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                out.extend_from_slice(&[b, g, r, a]);
            }
        }
    }

    // 掩码：32 位图标按 alpha 走，掩码只作形式，全零。
    out.extend(std::iter::repeat_n(0_u8, mask));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ico_has_a_directory_and_every_image() {
        let mut out = Vec::new();
        {
            let dir = std::env::temp_dir().join("omnicrawl-ico-test");
            let path = dir.join("icon.ico");
            write(&path, &[16, 32, 48], State::Idle).unwrap();
            out = fs::read(&path).unwrap();
            let _ = fs::remove_dir_all(&dir);
        }
        // ICONDIR：类型 1、三条。
        assert_eq!(&out[0..4], &[0, 0, 1, 0]);
        assert_eq!(u16::from_le_bytes([out[4], out[5]]), 3);
        // 第一条的偏移要跳过目录本身。
        let offset = u32::from_le_bytes([out[18], out[19], out[20], out[21]]);
        assert_eq!(offset, 6 + 16 * 3);
        // 头一个字节是 BITMAPINFOHEADER 的长度。
        assert_eq!(u32::from_le_bytes([out[54], out[55], out[56], out[57]]), 40);
    }
}
