//! 点开的大图：拖动平移、滚轮缩放、复制图片或路径。
//!
//! 为什么单独一层而不是塞进对话框：cpui 的 `ui.dialog` 宽度写死 512，看截图只能看个梗概。
//! 这里铺满整窗（遮罩 + 顶栏 + 图区），图本身用 `overlay(Place::Center)` 摆在正中，
//! 平移就是给图加位移、缩放就是改它的绘制尺寸——都是 `ui.image` 自带的参数，不碰底图。
//!
//! 点哪张图是 `attach::preview` 登记过来的（那些函数只画界面、拿不到 App 的状态），
//! 用的是和托盘菜单同一套「全局排队、主循环取走」的做法。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use cpui::{Bitmap, CursorIcon, IconName, Place, Style, Ui};

/// 点了哪张图：`attach::preview` 只管登记，弹不弹、什么时候弹由 `App` 决定。
static REQUEST: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 大图是不是正开着。开着的这一层会盖住整个窗口，但底下那页的 `attach::preview` 照样每帧跑、
/// 照样看得见指针，所以它得知道别再把「按下」当成「点图」，不然在图上拖一下又重开一次。
static OPEN: AtomicBool = AtomicBool::new(false);

/// 大图开着吗（给下层判断要不要让开）。
pub fn is_open() -> bool {
    OPEN.load(Ordering::Relaxed)
}

/// 登记一次「想放大看这张图」。同一帧点两张只留后一张。
pub fn request(path: &Path) {
    if let Ok(mut slot) = REQUEST.lock() {
        *slot = Some(path.to_path_buf());
    }
}

/// 取走登记的请求（没有就 `None`）。
pub fn take_request() -> Option<PathBuf> {
    REQUEST.lock().ok().and_then(|mut slot| slot.take())
}

/// 缩放范围：0.2 倍还能看见整张在往哪缩，16 倍足够把一行小字怼到脸大。
/// 这里的倍数是相对「适合窗口」那一档，不是相对原图像素。
pub const ZOOM_MIN: f32 = 0.2;
pub const ZOOM_MAX: f32 = 16.0;

/// 缩放一档：`scroll` 是这一帧的滚轮像素（Windows 一格 ±120，向上为负）。
pub fn zoom_by(scroll: f32) -> f32 {
    // 一格 ≈ 20%：再灵敏一点就是「一划飞出窗口」，再钝就是「划半天不动」。
    (1.0 - scroll * 0.0018).clamp(0.5, 2.0)
}

/// 夹进上下限。
pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(ZOOM_MIN, ZOOM_MAX)
    } else {
        1.0
    }
}

/// 「适合窗口」的比例：只缩不放（小图按原尺寸显示，放大只会糊）。
pub fn fit_scale(size: (f32, f32), room: (f32, f32)) -> f32 {
    if size.0 <= 0.0 || size.1 <= 0.0 {
        return 1.0;
    }
    (room.0 / size.0).min(room.1 / size.1).min(1.0).max(0.01)
}

/// 以指针为锚点缩放后的新位移。
///
/// 把指针换算成「相对图像中心的归一化坐标」（`-1..1`），换完比例再按新尺寸放回去，
/// 这样指针底下那一点不会跑——不然一放大，图就从指的地方溜走了。
pub fn anchored_offset(
    offset: (f32, f32),
    drawn_before: (f32, f32),
    drawn_after: (f32, f32),
    pointer: (f32, f32),
    center: (f32, f32),
) -> (f32, f32) {
    if drawn_before.0 <= 0.0 || drawn_before.1 <= 0.0 {
        return offset;
    }
    let anchor = (
        (pointer.0 - center.0 - offset.0) / (drawn_before.0 / 2.0),
        (pointer.1 - center.1 - offset.1) / (drawn_before.1 / 2.0),
    );
    (
        pointer.0 - center.0 - anchor.0 * (drawn_after.0 / 2.0),
        pointer.1 - center.1 - anchor.1 * (drawn_after.1 / 2.0),
    )
}

/// 拖动的边界：图比窗口大时能拖到边贴边，比窗口小时最多挪出去 40 像素——
/// 松手还看得见，不会把图拖丢。
pub fn clamp_offset(offset: (f32, f32), drawn: (f32, f32), window: (f32, f32)) -> (f32, f32) {
    let room = |drawn: f32, window: f32| ((drawn - window) / 2.0).max(0.0) + 40.0;
    (
        offset
            .0
            .clamp(-room(drawn.0, window.0), room(drawn.0, window.0)),
        offset
            .1
            .clamp(-room(drawn.1, window.1), room(drawn.1, window.1)),
    )
}

/// 一张已经打开的大图。
pub struct Lightbox {
    path: PathBuf,
    /// 原图（按 4096 封顶解码，够放大看清像素，又不至于把显存吃满）。
    bitmap: Bitmap,
    /// 位图像素尺寸。
    size: (f32, f32),
    /// 相对「适合窗口」的倍数，1 = 整张刚好放进窗口。
    zoom: f32,
    /// 相对居中的位移（屏幕像素）。
    offset: (f32, f32),
    /// 上一帧的指针位置，按住拖动时用来算位移。
    drag: Option<(f32, f32)>,
    /// 复制之后的回执，画在顶栏里。
    note: String,
}

impl Lightbox {
    /// 解码一张图并打开。读不出来就返回 `None`（调用方保持原样，不弹空框）。
    pub fn open(path: &Path) -> Option<Lightbox> {
        let bitmap = crate::attach::bitmap(path, 4096, 4096)?;
        let (w, h) = bitmap.size();
        OPEN.store(true, Ordering::Relaxed);
        Some(Lightbox {
            path: path.to_path_buf(),
            bitmap,
            size: (w as f32, h as f32),
            zoom: 1.0,
            offset: (0.0, 0.0),
            drag: None,
            note: String::new(),
        })
    }

    /// 直接设一档缩放（出图与测试用；界面上改的是滚轮与按钮）。
    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = clamp_zoom(zoom);
    }
}

impl Drop for Lightbox {
    fn drop(&mut self) {
        OPEN.store(false, Ordering::Relaxed);
    }
}

/// 画这一层。返回 `false` 表示这一帧该关掉了（点了关闭）。
///
/// 三块的次序是有讲究的：
///
/// 1. 舞台（`overflow_hidden`）先占满剩下的地方，图按「居中 + 位移」摆进去，超出窗口的部分被裁掉；
/// 2. 顶栏压在舞台上面（有自己的底色），放大到图铺满窗口时按钮也点得到；
/// 3. 顶栏上面还有一条窗口标题栏——`Place::At` 把整层从标题栏底下开始铺，别把窗口按钮盖了。
pub fn show(ui: &mut Ui<'_>, light: &mut Lightbox) -> bool {
    let theme = ui.theme();
    let (win_w, win_h) = ui.window_size();
    // 顶栏高度：算「适合窗口」时得从可用高度里扣掉，不然图会顶到按钮底下。
    const BAR: f32 = 44.0;
    let title_h = crate::ui::TITLEBAR_HEIGHT;
    let area_h = (win_h - title_h - BAR).max(80.0);
    let room = ((win_w - 40.0).max(120.0), (area_h - 40.0).max(120.0));
    let fit = fit_scale(light.size, room);
    let drawn = (
        light.size.0 * fit * light.zoom,
        light.size.1 * fit * light.zoom,
    );
    let percent = (fit * light.zoom * 100.0).round() as i32;
    let mut keep = true;

    ui.overlay(Place::At(0.0, title_h))
        .style(
            Style::column()
                .size(win_w, win_h - title_h)
                .overflow_hidden()
                .bg(theme.background),
        )
        .children(|ui| {
            // 顶栏先摆：舞台的 `.fill()` 会把剩下的高度全占走，后摆的话它就没地方了。
            ui.row()
                .w_fill()
                .h(BAR)
                .py(8)
                .px(12)
                .gap(10)
                .items_center()
                .bg(theme.background)
                .children(|ui| {
                    ui.icon(IconName::FileImage);
                    ui.text(crate::attach::file_name(&light.path))
                        .text_sm()
                        .mono()
                        .truncate()
                        .tooltip(light.path.display().to_string());
                    ui.text(format_args!(
                        "{} × {} · {percent}%",
                        light.size.0 as u32, light.size.1 as u32
                    ))
                    .text_sm()
                    .muted();
                    if !light.note.is_empty() {
                        ui.text(light.note.as_str()).text_sm().muted();
                    }
                    ui.spacer();
                    if ui.button("适合窗口").small().clicked() {
                        light.zoom = 1.0;
                        light.offset = (0.0, 0.0);
                    }
                    // 1:1 = 一个像素对一个像素：把「适合」那一档换算回原图像素。
                    if ui.button("1:1").small().clicked() {
                        light.zoom = clamp_zoom(1.0 / fit);
                        light.offset = (0.0, 0.0);
                    }
                    if ui.button("复制图片").small().icon(IconName::Copy).clicked() {
                        light.note = if crate::clipboard::write_image(&light.path) {
                            "已复制图片".to_string()
                        } else {
                            "复制失败：这张图读不出来".to_string()
                        };
                    }
                    if ui.button("复制路径").small().clicked() {
                        ui.copy_text(light.path.display().to_string());
                        light.note = "已复制路径".to_string();
                    }
                    if ui.button("关闭").small().primary().clicked() {
                        keep = false;
                    }
                });

            // 舞台：整块铺满、裁剪；图按左上角定位，位置 = 居中 + 位移。
            ui.container(Style::column().fill().overflow_hidden())
                .children(|ui| {
                    let left = (win_w - drawn.0) / 2.0 + light.offset.0;
                    let img_top = (area_h - drawn.1) / 2.0 + light.offset.1;
                    let shot = ui
                        .image(&light.bitmap)
                        .w(drawn.0.max(16.0))
                        .h(drawn.1.max(16.0))
                        .offset(left, img_top)
                        .response();

                    // 命中判定按图自己的矩形来：缩放后图可能比窗口还大。
                    let rect = shot.rect();
                    // 缩放锚点：舞台的正中（窗口高度减掉标题栏与顶栏的那一半）。
                    let center = (win_w / 2.0, title_h + BAR + area_h / 2.0);
                    let pointer = ui.input().pointer;
                    let over = pointer
                        .map(|(x, y)| {
                            x >= rect.x
                                && x <= rect.x + rect.w
                                && y >= rect.y
                                && y <= rect.y + rect.h
                        })
                        .unwrap_or(false);

                    if over && ui.input().scroll != 0.0 {
                        let before = light.zoom;
                        light.zoom = clamp_zoom(before * zoom_by(ui.input().scroll));
                        if light.zoom != before {
                            let after = (
                                light.size.0 * fit * light.zoom,
                                light.size.1 * fit * light.zoom,
                            );
                            if let Some(at) = pointer {
                                light.offset =
                                    anchored_offset(light.offset, drawn, after, at, center);
                            }
                        }
                    }

                    if ui.input().down {
                        if light.drag.is_none() && over {
                            light.drag = pointer;
                        }
                        if let (Some(last), Some(now)) = (light.drag, pointer) {
                            light.offset.0 += now.0 - last.0;
                            light.offset.1 += now.1 - last.1;
                            light.drag = Some(now);
                            ui.set_cursor(CursorIcon::Grabbing);
                        } else if pointer.is_none() {
                            // 指针拖出窗口：别拿出去之前的位置当起点，回来时图会瞬移一大截。
                            light.drag = None;
                        }
                    } else {
                        light.drag = None;
                        if over {
                            ui.set_cursor(CursorIcon::Grab);
                        }
                    }
                    // 拖不出视野：图边贴住窗口边再多给一点余量，松手还能找回来。
                    light.offset = clamp_offset(light.offset, drawn, (win_w, area_h));
                });
        });

    keep
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_is_bounded_and_direction_is_right() {
        // 滚轮向上（负）放大，向下缩小。
        assert!(zoom_by(-120.0) > 1.0);
        assert!(zoom_by(120.0) < 1.0);
        // 一格的变化幅度温和，不会一划就飞。
        assert!(zoom_by(-120.0) < 1.5);
        assert_eq!(clamp_zoom(100.0), ZOOM_MAX);
        assert_eq!(clamp_zoom(0.0001), ZOOM_MIN);
        assert_eq!(clamp_zoom(f32::NAN), 1.0);
    }

    #[test]
    fn fit_never_enlarges_small_images() {
        // 小图：不放大。
        assert_eq!(fit_scale((100.0, 80.0), (1000.0, 800.0)), 1.0);
        // 大图：按较窄的那一边缩到窗口里。
        let fit = fit_scale((2000.0, 1000.0), (1000.0, 1000.0));
        assert!((fit - 0.5).abs() < 1e-6);
    }

    #[test]
    fn drag_stays_within_reach() {
        // 图比窗口大：能拖到边贴边（(1200-800)/2 = 200），再加 40 的余量。
        assert_eq!(
            clamp_offset((5000.0, -5000.0), (1200.0, 900.0), (800.0, 600.0)),
            (240.0, -190.0)
        );
        // 图比窗口小：最多挪出去 40，松手还看得见。
        assert_eq!(
            clamp_offset((-999.0, 999.0), (400.0, 300.0), (800.0, 600.0)),
            (-40.0, 40.0)
        );
    }

    #[test]
    fn zooming_keeps_the_point_under_the_pointer() {
        // 图 400×400 摆在 (500,400) 的窗口中心，指针在图的正中偏右 100px。
        let center = (500.0, 400.0);
        let pointer = (600.0, 400.0);
        let drawn = (400.0, 400.0);
        let after = (800.0, 800.0);
        let new = anchored_offset((0.0, 0.0), drawn, after, pointer, center);
        // 放大一倍后，原来指针下那一点（归一化 0.5）应该还在指针下：
        // center + offset + 0.5 * 新的半宽 = pointer。
        let landed = center.0 + new.0 + 0.5 * (after.0 / 2.0);
        assert!((landed - pointer.0).abs() < 1e-3, "落点 {landed}");
        assert_eq!(new.1, 0.0);
    }
}
