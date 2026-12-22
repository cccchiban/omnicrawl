//! 托盘图标：从编进二进制的多尺寸 ICO 里取一帧交给 shell。
//!
//! `IDI_APPLICATION` 是系统的通用程序图标，任务栏里和一堆别的后台程序长得一样。这里
//! 把 `assets/omnicrawl.ico` 内嵌进二进制（而不是放在载荷目录旁边——`build-host.mjs`
//! 只复制可执行文件），运行时按 `SM_CXSMICON` 挑出最贴近任务栏实际尺寸的那一帧。
//!
//! 这份 ICO 与桌面端托盘图标是同一份像素（`desktop/assets/omnicrawl.ico`，由
//! `desktop/src/tray/icon.rs` 绘制）：桌面端运行时任务栏显示桌面端自绘的图标，桌面端退出后
//! 后台托盘接手同一枚图标，用户看到的是同一个 logo 无缝留守。改图标时先更新桌面端那份，
//! 再运行 `assets/make_tray_icon.py` 同步到这里。
//!
//! 拿不到可用帧或建图标失败时回落到系统图标：托盘没有终端可回显，装饰性的失败不该
//! 让后台起不来。

use crate::ffi;

/// 图标字节：9 帧、32 位 DIB、带 alpha（与桌面端 `desktop/assets/omnicrawl.ico` 逐字节一致）。
const ICO: &[u8] = include_bytes!("../assets/omnicrawl.ico");

/// `ICONDIR` 的头部长度，之后每帧一条 16 字节的目录项。
const HEADER: usize = 6;
const ENTRY: usize = 16;

/// 一个可用的图标句柄，以及它是否该由我们释放。
///
/// 系统共享的 `IDI_APPLICATION` 不能被 `DestroyIcon`；自己建出来的必须释放，否则
/// 每次 `run` 都留下一个 4 字节的句柄。
pub struct TrayIcon {
    handle: isize,
    owned: bool,
}

impl TrayIcon {
    /// 建一个托盘图标：优先自带的 ICO，失败则退回系统图标。
    pub fn load() -> Self {
        // 任务栏图标边长随 DPI 变（100% 是 16，150% 是 24）；取不到时按 16 算。
        let target = unsafe { ffi::GetSystemMetrics(ffi::SM_CXSMICON) };
        let target = if target > 0 { target as u16 } else { 16 };
        frame(target).and_then(create).unwrap_or_else(system_icon)
    }

    pub fn handle(&self) -> isize {
        self.handle
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if self.owned && self.handle != 0 {
            unsafe {
                ffi::DestroyIcon(self.handle);
            }
        }
    }
}

fn system_icon() -> TrayIcon {
    TrayIcon {
        handle: unsafe { ffi::LoadIconW(0, ffi::IDI_APPLICATION) },
        owned: false,
    }
}

fn create(frame: Frame) -> Option<TrayIcon> {
    let handle = unsafe {
        ffi::CreateIconFromResourceEx(
            ICO.as_ptr().add(frame.offset),
            frame.length as u32,
            ffi::ICON_RESOURCE_ICON,
            frame.version,
            0,
            0,
            0,
        )
    };
    (handle != 0).then_some(TrayIcon {
        handle,
        owned: true,
    })
}

struct Frame {
    offset: usize,
    length: usize,
    version: u32,
}

/// 在 ICO 目录里挑一帧：等于目标尺寸的优先，否则取不小于目标的最小一帧，再否则取
/// 最大的一帧（小尺寸下宁可略糊，也不要把图标缩成看不见的一小团）。
fn frame(target: u16) -> Option<Frame> {
    let count = u16::from_le_bytes([*ICO.get(4)?, *ICO.get(5)?]) as usize;
    let mut best: Option<(u16, Frame)> = None;
    for index in 0..count {
        let start = HEADER + index * ENTRY;
        let entry = ICO.get(start..start + ENTRY)?;
        // 目录里的宽高是字节：0 表示 256。
        let side = match entry[0] {
            0 => 256u16,
            value => value as u16,
        };
        let length = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        if offset + length > ICO.len() {
            continue;
        }
        if side == target {
            return Some(Frame {
                offset,
                length,
                version: version(&ICO[offset..offset + length]),
            });
        }
        let better = match best {
            None => true,
            Some((current, _)) => {
                let current_fits = current >= target;
                let fits = side >= target;
                match (current_fits, fits) {
                    // 都够大：取更小的那个，避免把图标往下缩。
                    (true, true) => side < current,
                    // 只有新的够大；或者两个都不够大时取更大的。
                    (true, false) => false,
                    (false, true) => true,
                    (false, false) => side > current,
                }
            }
        };
        if better {
            best = Some((
                side,
                Frame {
                    offset,
                    length,
                    version: version(&ICO[offset..offset + length]),
                },
            ));
        }
    }
    best.map(|(_, frame)| frame)
}

/// 帧的版本号：PNG 压缩的帧要报 `0x00030000`，DIB 帧报 `0x00020000`。
fn version(frame: &[u8]) -> u32 {
    const PNG: [u8; 4] = [0x89, b'P', b'N', b'G'];
    if frame.len() >= 4 && frame[..4] == PNG {
        ffi::ICON_VERSION_PNG
    } else {
        ffi::ICON_VERSION_DIB
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 自带 ICO 的目录：与桌面端 `desktop/assets/omnicrawl.ico` 逐字节一致（9 档尺寸）。
    #[test]
    fn the_bundled_icon_lists_every_dpi_size() {
        let count = u16::from_le_bytes([ICO[4], ICO[5]]);
        assert_eq!(count as usize, 9, "帧数变了，检查桌面端 --icon-ico 的尺寸表");
        assert_eq!(&ICO[..4], &[0, 0, 1, 0], "应当是以图标开头的合法 ICO");
    }

    #[test]
    fn the_bundled_icon_matches_the_desktop_tray_icon() {
        // 桌面端与后台托盘共用同一个 logo：桌面端资源更新后这里必须同步。
        let desktop = include_bytes!("../../../../desktop/assets/omnicrawl.ico");
        assert_eq!(ICO, desktop, "托盘图标应与桌面端 desktop/assets/omnicrawl.ico 一致");
    }

    #[test]
    fn the_exact_size_wins() {
        let picked = frame(24).expect("24 那一帧应当存在");
        let mut offset = HEADER;
        for _ in 0..ICO[4] as usize {
            let side = ICO[offset] as usize;
            let entry_offset =
                u32::from_le_bytes(ICO[offset + 12..offset + 16].try_into().unwrap()) as usize;
            if side == 24 {
                assert_eq!(picked.offset, entry_offset);
            }
            offset += ENTRY;
        }
    }

    #[test]
    fn a_missing_size_falls_back_to_the_next_one_up() {
        // 没有 28 这一帧：应当取 32，而不是把 24 放大。
        let target = frame(28).expect("总要有一帧");
        assert_eq!(target.length, frame_with_side(32).length);
    }

    #[test]
    fn a_size_beyond_the_largest_frame_takes_the_largest() {
        // 极大缩放下 SM_CXSMICON 超过最大帧（256）时只能取最大的那一帧。
        let target = frame(512).expect("总要有一帧");
        assert_eq!(target.length, frame_with_side(256).length);
    }

    fn frame_with_side(side: u16) -> Frame {
        let mut offset = HEADER;
        for _ in 0..u16::from_le_bytes([ICO[4], ICO[5]]) {
            // 目录里的宽高是字节：0 表示 256。
            let entry_side = match ICO[offset] {
                0 => 256u16,
                value => value as u16,
            };
            if entry_side == side {
                let length =
                    u32::from_le_bytes(ICO[offset + 8..offset + 12].try_into().unwrap()) as usize;
                let start =
                    u32::from_le_bytes(ICO[offset + 12..offset + 16].try_into().unwrap()) as usize;
                return Frame {
                    offset: start,
                    length,
                    version: version(&ICO[start..start + length]),
                };
            }
            offset += ENTRY;
        }
        panic!("没有 {side}px 这一帧");
    }

    #[test]
    fn dib_frames_are_reported_as_dib() {
        let target = frame(16).expect("有一帧");
        assert_eq!(target.version, ffi::ICON_VERSION_DIB);
    }
}
