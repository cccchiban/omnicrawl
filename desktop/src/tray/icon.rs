//! 托盘图标：像素自己算，句柄自己裹。
//!
//! cpui 只肯给窗口一张 `Bitmap`，而通知区要的是 `HICON`。两边其实同源，所以这里
//! 只做一件事——算一份 32×32 的 RGBA（直通 alpha，不预乘）：
//!
//! * 窗口图标：`rgba(...)` → `Bitmap::from_rgba(...)`；
//! * 托盘图标：`rgba(...)` → `CreateDIBSection` 拷贝 → `CreateIconIndirect` 成 `HICON`。
//!
//! 图案是一块圆角深色底 + 一个环：空闲时整环常亮，生成中是一段绕圈扫掠的亮点，
//! 有事等人时换成琥珀色满环。32 像素上画不下字，所以状态只用形状与颜色表达。

/// 图标边长（像素）。通知区会按 DPI 缩到 16/20/24，32 是通用起点。
pub const SIZE: u32 = 32;

/// 图标要表达的三种状态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// 空闲：整环常亮。
    Idle,
    /// 生成中：一段绕圈的亮点（`phase` 决定转到哪）。
    Busy,
    /// 有事等你：琥珀满环（回合结束、出错、任务完结）。
    Attention,
    /// 下载中：`phase` 当进度用（0 到 1），环按比例点亮，剩下的留底色。
    Progress,
}

/// 环的半径与半宽。
const RING_RADIUS: f32 = 10.6;
const RING_HALF: f32 = 1.75;
/// 中心圆点半径。
const DOT_RADIUS: f32 = 2.9;
/// 扫掠尾巴占整圈的比例（忙时）。
const TAIL: f32 = 0.34;

const BG_TOP: [f32; 3] = [0.055, 0.078, 0.137];
const BG_BOTTOM: [f32; 3] = [0.102, 0.145, 0.235];
const RING_BASE: [f32; 3] = [0.129, 0.180, 0.278];
const ACCENT: [f32; 3] = [0.133, 0.827, 0.933];
const AMBER: [f32; 3] = [0.961, 0.620, 0.043];

/// 每个像素 3×3 超采样，边缘才不锯齿。
const SAMPLES: u32 = 3;

/// 算出整张图标的 RGBA（`SIZE × SIZE × 4`，直通 alpha）。
///
/// `phase` 只在 `Busy` 时有用：0 到 1 的循环相位，决定亮点转到哪一格。
pub fn rgba(state: State, phase: f32) -> Vec<u8> {
    rgba_at(SIZE, state, phase)
}

/// 同 [`rgba`]，但按 `size` 画：ICO 里要塞 16/24/48/256 几档，放大缩小都会糊。
/// 几何按 32 像素的比例缩放，其余一律不变。
pub fn rgba_at(size: u32, state: State, phase: f32) -> Vec<u8> {
    let mut out = vec![0_u8; (size * size * 4) as usize];
    let scale = size as f32 / SIZE as f32;
    // 3×3 超采样按预乘累加，最后再除回来，否则透明边缘会发灰。
    let step = 1.0 / SAMPLES as f32;
    for y in 0..size {
        for x in 0..size {
            let (mut premul, mut alpha) = ([0.0_f32; 3], 0.0_f32);
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = x as f32 + (sx as f32 + 0.5) * step;
                    let py = y as f32 + (sy as f32 + 0.5) * step;
                    let pixel = shade(px, py, size as f32, scale, state, phase);
                    for channel in 0..3 {
                        premul[channel] += pixel[channel] * pixel[3];
                    }
                    alpha += pixel[3];
                }
            }
            let index = ((y * size + x) * 4) as usize;
            let count = (SAMPLES * SAMPLES) as f32;
            if alpha > 0.0 {
                for channel in 0..3 {
                    out[index + channel] = ((premul[channel] / alpha) * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
            out[index + 3] = ((alpha / count) * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// 单个采样点的颜色（直通 alpha），逐层「over」叠上去。
///
/// `size` 是画布边长，`scale` 是相对 32 像素的比例（半径、圆角都按它缩）。
fn shade(x: f32, y: f32, size: f32, scale: f32, state: State, phase: f32) -> [f32; 4] {
    let mut out = [0.0_f32; 4];
    let ring_radius = RING_RADIUS * scale;
    let ring_half = (RING_HALF * scale).max(0.6);
    let dot_radius = DOT_RADIUS * scale;

    // 底：圆角方块，自带上浅下深的渐变，放到深色任务栏上才有边界。
    let cover = coverage(sd_round_rect(
        x,
        y,
        0.5 * scale,
        0.5 * scale,
        size - 0.5 * scale,
        size - 0.5 * scale,
        7.5 * scale,
    ));
    if cover <= 0.0 {
        return out;
    }
    let t = ((y - 0.5 * scale) / (size - scale).max(1.0)).clamp(0.0, 1.0);
    over(&mut out, mix(BG_TOP, BG_BOTTOM, t), cover);

    let dx = x - size / 2.0;
    let dy = y - size / 2.0;
    let distance = (dx * dx + dy * dy).sqrt();

    // 环：三段状态共用同一圈，只是配色与「亮多少角度」不同。
    let band = coverage((distance - ring_radius).abs() - ring_half);
    if band > 0.0 {
        match state {
            State::Idle => over(&mut out, ACCENT, band * 0.92),
            State::Attention => over(&mut out, AMBER, band * 0.96),
            State::Progress => {
                over(&mut out, RING_BASE, band);
                // 从正上方顺时针填到 fraction：环本身就是进度条。
                let angle = (dy.atan2(dx) + std::f32::consts::FRAC_PI_2)
                    .rem_euclid(std::f32::consts::TAU)
                    / std::f32::consts::TAU;
                if angle <= phase.clamp(0.0, 1.0) {
                    over(&mut out, ACCENT, band * 0.95);
                }
            }
            State::Busy => {
                over(&mut out, RING_BASE, band);
                // 从正上方顺时针走：尾巴越靠后越淡，像一颗划过去的亮点。
                let angle = (dy.atan2(dx) + std::f32::consts::FRAC_PI_2).rem_euclid(std::f32::consts::TAU)
                    / std::f32::consts::TAU;
                let head = (angle - phase).rem_euclid(1.0);
                if head < TAIL {
                    let fade = 1.0 - head / TAIL;
                    over(&mut out, ACCENT, band * (0.30 + 0.70 * fade));
                }
            }
        }
    }

    // 中心点：给环一个落脚处，缩到 16 像素时也不至于只剩一个空圈。
    let dot = coverage(distance - dot_radius);
    if dot > 0.0 {
        let color = if state == State::Attention { AMBER } else { ACCENT };
        over(&mut out, color, dot * 0.95);
    }

    out
}

/// 把 `src` 按 `alpha` 叠到 `dst` 上（直通 alpha 的 over）。
fn over(dst: &mut [f32; 4], src: [f32; 3], alpha: f32) {
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    let out_alpha = a + dst[3] * (1.0 - a);
    if out_alpha <= 0.0 {
        return;
    }
    for channel in 0..3 {
        dst[channel] = (src[channel] * a + dst[channel] * dst[3] * (1.0 - a)) / out_alpha;
    }
    dst[3] = out_alpha;
}

fn mix(from: [f32; 3], to: [f32; 3], t: f32) -> [f32; 3] {
    [
        from[0] + (to[0] - from[0]) * t,
        from[1] + (to[1] - from[1]) * t,
        from[2] + (to[2] - from[2]) * t,
    ]
}

/// 有符号距离场：负值在形状里，正值在外面。`r` 是圆角半径。
fn sd_round_rect(x: f32, y: f32, left: f32, top: f32, right: f32, bottom: f32, r: f32) -> f32 {
    let half_x = (right - left) / 2.0 - r;
    let half_y = (bottom - top) / 2.0 - r;
    let dx = (x - (left + right) / 2.0).abs() - half_x;
    let dy = (y - (top + bottom) / 2.0).abs() - half_y;
    let ox = dx.max(0.0);
    let oy = dy.max(0.0);
    (ox * ox + oy * oy).sqrt() + dx.max(dy).min(0.0) - r
}

/// 距离场 → 覆盖率：一个像素宽的过渡，够平滑了。
fn coverage(sd: f32) -> f32 {
    (0.5 - sd).clamp(0.0, 1.0)
}

#[cfg(windows)]
pub use win::hicon;

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::null_mut;

    use windows_sys::Win32::Graphics::Gdi::{
        CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateIconIndirect, ICONINFO, HICON,
    };

    use super::{rgba, State, SIZE};

    /// 把某一帧的图案做成 `HICON`。失败返回空指针——调用方照旧用旧图标。
    ///
    /// 颜色位图走 `CreateDIBSection`（32 位、自上而下），像素直接写就有 alpha；
    /// 掩码位图对 32 位图标只是形式，喂一片全零即可。
    pub fn hicon(state: State, phase: f32) -> HICON {
        let pixels = rgba(state, phase);
        let mut header: BITMAPINFO = unsafe { std::mem::zeroed() };
        header.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        header.bmiHeader.biWidth = SIZE as i32;
        // 负高度 = 自上而下，正好和 RGBA 的行走方向一致。
        header.bmiHeader.biHeight = -(SIZE as i32);
        header.bmiHeader.biPlanes = 1;
        header.bmiHeader.biBitCount = 32;
        header.bmiHeader.biCompression = BI_RGB;

        unsafe {
            let screen = GetDC(null_mut());
            let mut bits: *mut c_void = null_mut();
            let color = CreateDIBSection(screen, &header, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            ReleaseDC(null_mut(), screen);
            if color.is_null() || bits.is_null() {
                if !color.is_null() {
                    DeleteObject(color);
                }
                return null_mut();
            }

            // RGBA → BGRA；全透明的像素连 RGB 一起抹掉，免得缩小时边缘发黑。
            let buffer = std::slice::from_raw_parts_mut(bits as *mut u8, pixels.len());
            for index in (0..pixels.len()).step_by(4) {
                let (r, g, b, a) = (
                    pixels[index],
                    pixels[index + 1],
                    pixels[index + 2],
                    pixels[index + 3],
                );
                if a == 0 {
                    buffer[index..index + 4].fill(0);
                } else {
                    buffer[index] = b;
                    buffer[index + 1] = g;
                    buffer[index + 2] = r;
                    buffer[index + 3] = a;
                }
            }

            // 单色掩码每行按 2 字节对齐：32 像素 = 4 字节一行，全零即可。
            let mask_bits = vec![0_u8; 4 * SIZE as usize];
            let mask = CreateBitmap(SIZE as i32, SIZE as i32, 1, 1, mask_bits.as_ptr() as *const c_void);
            if mask.is_null() {
                DeleteObject(color);
                return null_mut();
            }

            let info = ICONINFO {
                fIcon: 1,
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: mask,
                hbmColor: color,
            };
            let icon = CreateIconIndirect(&info);
            // `CreateIconIndirect` 已经把位图复制进图标里了，这里可以立刻释放。
            DeleteObject(color);
            DeleteObject(mask);
            icon
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 三种状态都要画满整张图，且都有不透明的像素。
    #[test]
    fn every_state_paints_something() {
        for state in [State::Idle, State::Busy, State::Attention, State::Progress] {
            let pixels = rgba(state, 0.25);
            assert_eq!(pixels.len(), (SIZE * SIZE * 4) as usize);
            let opaque = pixels.chunks(4).filter(|px| px[3] > 200).count();
            // 圆角方块约占 0.85，透明角落留得住。
            assert!(opaque > 600, "{state:?} 只有 {opaque} 个实心像素");
            assert!(opaque < (SIZE * SIZE) as usize, "{state:?} 不该铺满整格");
        }
    }

    /// 四角透明、正中不透明：圆角与中心点都在。
    #[test]
    fn corners_are_transparent_and_center_is_solid() {
        let pixels = rgba(State::Idle, 0.0);
        let at = |x: u32, y: u32| pixels[((y * SIZE + x) * 4 + 3) as usize];
        assert_eq!(at(0, 0), 0);
        assert_eq!(at(SIZE - 1, SIZE - 1), 0);
        assert!(at(SIZE / 2, SIZE / 2) > 200);
    }

    /// 相位不同，忙时的图案就该不同（转起来了）；空闲则与相位无关。
    #[test]
    fn phase_moves_the_busy_highlight_only() {
        assert_eq!(rgba(State::Idle, 0.0), rgba(State::Idle, 0.5));
        assert_ne!(rgba(State::Busy, 0.0), rgba(State::Busy, 0.5));
    }

    /// 琥珀环与青色环必须真的不同色，别把「有事等你」画成「空闲」。
    #[test]
    fn attention_differs_from_idle() {
        assert_ne!(rgba(State::Attention, 0.0), rgba(State::Idle, 0.0));
    }
}
