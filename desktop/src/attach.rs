//! 「路径 + 文件名」识别：拖进来的文件、粘贴进输入框的路径、工具卡里的图片路径都走这里。
//!
//! cpui 的输入通道只有三处能摸到外部内容：`Ui::dropped_files()`（窗口拖入的文件）、
//! 输入框的文本（粘贴/输入都会变成文本）、工具卡自己的参数与输出。**读剪贴板没有接口**
//! （只有 `Ui::copy_text` 单向写），所以「粘贴一张图」在桌面端只能识别成「粘贴了一个图片
//! 路径」——路径与文件名就是这条链上的通用货币，本模块负责把三种来源统一成它。
//!
//! 绘制侧同理：cpui 只在 `ui.image(&Bitmap)` 上画位图，没有「图片控件 → 路径」的桥，所以
//! 这里顺带把路径解码成 `Bitmap`，并做一份进程内缓存（每帧重解码会把帧率拖死）。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use cpui::{Bitmap, IconName, Style, Ui};

/// 附件分类，只影响图标与配色，不影响行为。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Image,
    Pdf,
    Text,
    Code,
    Other,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Image => "图片",
            Kind::Pdf => "PDF",
            Kind::Text => "文本",
            Kind::Code => "代码",
            Kind::Other => "文件",
        }
    }
}

const IMAGE_EXT: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff", "avif",
];
const TEXT_EXT: &[&str] = &["txt", "md", "log", "csv", "tsv", "jsonl"];
const CODE_EXT: &[&str] = &[
    "rs", "py", "js", "ts", "tsx", "jsx", "go", "c", "h", "cc", "cpp", "hpp", "java", "kt",
    "swift", "sh", "ps1", "bat", "html", "css", "scss", "sql", "lua", "toml", "yaml", "yml",
    "json", "ini",
];

/// 输入框里挂着的附件：只描述「哪个文件」，正文仍然留在输入框里（模型拿到的就是路径）。
#[derive(Clone, Debug)]
pub struct Attachment {
    /// 展示用的编号（`#1`），按加入顺序排。
    pub index: usize,
    pub path: PathBuf,
    pub name: String,
    pub kind: Kind,
    /// 一行摘要：`PNG · 1280×860 · 236 KB`。
    pub detail: String,
    /// 是否展开图片预览。
    pub open: bool,
}

impl Attachment {
    pub fn new(index: usize, path: PathBuf) -> Attachment {
        let name = file_name(&path);
        let kind = kind_of(&path);
        let detail = describe(&path);
        Attachment {
            index,
            path,
            name,
            kind,
            detail,
            open: false,
        }
    }

    /// 附件条上的那行字：`#1 图片 · a.png · 4 KB · 480×280`。
    pub fn chip(&self) -> String {
        format!(
            "#{} {} · {} · {}",
            self.index,
            self.kind.label(),
            self.name,
            self.detail
        )
    }
}

/// 往列表里挂一个附件：重复路径不重复挂，编号按当前条数连号。
///
/// 拖入、粘贴路径、底行「＋」选文件三条入口都走这里，编号口径就只有一份。
/// 返回是否真的挂上了（路径已经在列表里时返回 `false`，调用方据此决定要不要记日志）。
pub fn add(list: &mut Vec<Attachment>, path: PathBuf) -> bool {
    if list.iter().any(|item| item.path == path) {
        return false;
    }
    let index = list.len() + 1;
    list.push(Attachment::new(index, path));
    true
}

/// 取文件名；取不到就退回整条路径。
pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

/// 按扩展名分类。
pub fn kind_of(path: &Path) -> Kind {
    match extension(path).as_str() {
        ext if IMAGE_EXT.contains(&ext) => Kind::Image,
        "pdf" => Kind::Pdf,
        ext if TEXT_EXT.contains(&ext) => Kind::Text,
        ext if CODE_EXT.contains(&ext) => Kind::Code,
        _ => Kind::Other,
    }
}

pub fn extension(path: &Path) -> String {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// 是不是能解码成位图的图片。
pub fn is_image(path: &Path) -> bool {
    kind_of(path) == Kind::Image && !matches!(extension(path).as_str(), "svg" | "avif" | "ico")
}

/// 一行摘要：大小，图片再加尺寸。
///
/// 图片不带扩展名——调用处都用 `Kind::label()`（「图片」）或图标表过态了，重复一遍太吵。
pub fn describe(path: &Path) -> String {
    let kind = kind_of(path);
    let mut parts: Vec<String> = Vec::new();
    if kind != Kind::Image {
        parts.push(extension(path).to_ascii_uppercase());
    }
    if let Ok(meta) = std::fs::metadata(path) {
        parts.push(human_size(meta.len()));
    }
    if kind == Kind::Image {
        if let Ok((w, h)) = image::image_dimensions(path) {
            parts.push(format!("{w}×{h}"));
        }
    }
    parts.retain(|part| !part.is_empty());
    parts.join(" · ")
}

/// 字节数说成人话。
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// 把一段文本整体当成路径：去掉引号/尖括号/`file://` 前缀，能落到一个真实文件上才算。
///
/// 只认「整段就是一个路径」的情况——用户从资源管理器「复制为路径」拿到的就是这种形态
/// （带双引号，空格在引号里）。混在句子里的一串字不猜，交给 [`find_paths`]。
pub fn parse_path(text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > 512 {
        return None;
    }
    // 多行不算：那是粘贴的文章，不是路径。
    if text.lines().count() > 1 {
        return None;
    }
    let stripped = text.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '<' | '>' | '(' | ')' | '[' | ']' | ' '
        )
    });
    let stripped = stripped
        .strip_prefix("file:///")
        .or_else(|| stripped.strip_prefix("file://"))
        .unwrap_or(stripped);
    let path = PathBuf::from(stripped);
    path.is_file().then_some(path)
}

/// 在一段长文本里捞出所有真实存在的图片路径（工具卡输出用）。
///
/// 先试「整段就是一个路径」，再按空白/引号切词。带空格且不加引号的路径捞不到，这是
/// 有意的：宁可漏，不要把半句话当路径去开文件。
pub fn find_image_paths(text: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if !found.contains(&path) {
            found.push(path);
        }
    };
    if let Some(path) = parse_path(text) {
        if is_image(&path) {
            push(path);
        }
    }
    for token in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '“' | '”' | ',' | ';' | '(' | ')' | '[' | ']'
            )
    }) {
        let token = token.trim_end_matches(|c: char| matches!(c, '。' | '，' | '.' | ':' | '：'));
        if token.len() < 5 || token.len() > 512 {
            continue;
        }
        if !IMAGE_EXT
            .iter()
            .any(|ext| token.to_ascii_lowercase().ends_with(&format!(".{ext}")))
        {
            continue;
        }
        let path = PathBuf::from(token);
        if path.is_file() && is_image(&path) {
            push(path);
        }
    }
    found
}

/// 从工具的 JSON 参数里找图片路径（`path` / `file` / `image` 之类的字段最容易命中）。
pub fn json_image_paths(value: &serde_json::Value) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    collect_json(value, &mut out, 0);
    out
}

fn collect_json(value: &serde_json::Value, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 || out.len() >= 2 {
        return;
    }
    match value {
        serde_json::Value::String(text) => {
            if let Some(path) = parse_path(text) {
                if is_image(&path) && !out.contains(&path) {
                    out.push(path);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json(item, out, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            for (_, item) in map {
                collect_json(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// 解码后的位图缓存。`Bitmap` 内部是 `Arc`，克隆只加引用计数，取出来画不心疼。
#[derive(Default)]
struct Cache {
    entries: HashMap<(PathBuf, u32, u32), Option<Bitmap>>,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

/// 解码一张图并缩到 `max_w` × `max_h` 以内。失败返回 `None`（调用方画「无法预览」）。
///
/// 上限挡两道：文件超过 24 MB 不读，解码后按比例缩略，避免一帧一帧往显存里塞大图。
pub fn bitmap(path: &Path, max_w: u32, max_h: u32) -> Option<Bitmap> {
    let key = (path.to_path_buf(), max_w, max_h);
    if let Some(hit) = CACHE.with(|cache| cache.borrow().entries.get(&key).cloned()) {
        return hit;
    }
    let decoded = decode(path, max_w, max_h);
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        // 缓存别无限涨：条目多了就整个清掉，重新解一遍比记 LRU 便宜。
        if cache.entries.len() > 64 {
            cache.entries.clear();
        }
        cache.entries.insert(key, decoded.clone());
    });
    decoded
}

fn decode(path: &Path, max_w: u32, max_h: u32) -> Option<Bitmap> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 24 * 1024 * 1024 {
        return None;
    }
    let image = image::open(path).ok()?;
    // `thumbnail` 是「缩到上限以内」，但上限比原图大的时候它会插值放大——小图预览糊成一片
    // 就是这么来的。先把上限压回原尺寸，只缩不放。
    let target = (
        max_w.min(image.width()).max(1),
        max_h.min(image.height()).max(1),
    );
    let thumb = image.thumbnail(target.0, target.1);
    let rgba = thumb.to_rgba8();
    let (w, h) = rgba.dimensions();
    Bitmap::from_rgba(w, h, rgba.into_raw())
}

/// 预览框的竖直内边距（上下各 8）与标题行到图片之间的间距。
const PREVIEW_PAD: f32 = 16.0;
const PREVIEW_GAP: f32 = 6.0;
/// 标题行的高度：写死是为了「估高」能算出与画出来一模一样的数。
const PREVIEW_HEAD_H: f32 = 26.0;
/// 画不出图时那行兜底小字的高度。
const PREVIEW_FALLBACK_H: f32 = 18.0;

/// 预览框整块的高度（含内边距与标题行）。
///
/// 渲染与估高共用这一个数：工具卡展开时块高如果先按估的值排一帧、下一帧再按实测值
/// 重排，整页会看着抽一下。这里按「缩略图的真实比例」把高度算死，`preview` 再按它
/// 给容器定高，两边就永远是同一个数。
pub fn preview_height(path: &Path, max_w: f32, max_h: f32, header: bool) -> f32 {
    let head = if header { PREVIEW_HEAD_H + PREVIEW_GAP } else { 0.0 };
    let image = match bitmap(path, 1024, 768) {
        Some(bitmap) => {
            let (w, h) = bitmap.size();
            // 与 `preview` 里同一个缩法：只缩不放，图小于上限就按原尺寸。
            let scale = (max_w / w as f32).min(max_h / h as f32).min(1.0);
            (h as f32 * scale).max(32.0)
        }
        None => PREVIEW_FALLBACK_H,
    };
    PREVIEW_PAD + head + image
}

/// 画一张图片预览：可选标题行（文件名 · 摘要 · 复制路径）+ 位图本体，失败给一行兜底文字。
///
/// cpui 没有「图片控件」这层封装，能用的只有 `ui.image(&Bitmap)`，所以缩略、封顶、失败
/// 兜底都得自己写。外面必须套一层容器：裸的 `image` 跟在 `row` 后面在 cpui 里量不到高度。
///
/// `header` 为假时只画图——输入区里附件条已经列过文件名了，没必要再来一遍。
pub fn preview(ui: &mut Ui<'_>, path: &Path, max_w: f32, max_h: f32, header: bool) {
    let theme = ui.theme();
    let width = max_w.min(ui.available_width().max(80.0));
    let height = preview_height(path, width, max_h, header);
    ui.container(
        Style::column()
            .w_fill()
            // 高度按 `preview_height` 定死：外面按它估块高，这里必须一模一样。
            .h(height)
            .p(8)
            .gap(6)
            .bg(theme.background)
            .rounded(theme.radius_sm),
    )
    .children(|ui| {
        if header {
            ui.row()
                .w_fill()
                .h(PREVIEW_HEAD_H)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::FileImage);
                    ui.text(file_name(path)).text_sm().mono().truncate();
                    ui.text(describe(path)).text_sm().muted();
                    ui.spacer();
                    if ui.button("复制路径").small().clicked() {
                        // cpui 只有写剪贴板这一条路（`Ui::copy_text`），读回来没有接口。
                        ui.copy_text(path.display().to_string());
                    }
                });
        }
        match bitmap(path, 1024, 768) {
            Some(bitmap) => {
                let (w, h) = bitmap.size();
                // 只缩不放：小图按原尺寸画，放大只会糊。
                let scale = (width / w as f32).min(max_h / h as f32).min(1.0);
                let shot = ui
                    .image(&bitmap)
                    .w((w as f32 * scale).max(48.0))
                    .h((h as f32 * scale).max(32.0))
                    .response();
                // 点一下就放大看：拖动、缩放、复制在 `lightbox` 那一层里做。
                // 图片控件在 cpui 里不吃指针，所以命中按它自己的矩形算，不靠 `clicked()`。
                // 大图正开着时整页被盖住，这时指针压在这张图上也不该算「点图」——否则在图上
                // 一拖就又重开一张，缩放和位移全被冲掉。
                let rect = shot.rect();
                let over = !crate::lightbox::is_open()
                    && ui
                        .input()
                        .pointer
                        .map(|(x, y)| {
                            x >= rect.x
                                && x <= rect.x + rect.w
                                && y >= rect.y
                                && y <= rect.y + rect.h
                        })
                        .unwrap_or(false);
                if over {
                    ui.set_cursor(cpui::CursorIcon::Pointer);
                    ui.tooltip(&shot, "点开看大图（可拖动、缩放、复制）");
                    if ui.input().pressed {
                        crate::lightbox::request(path);
                    }
                }
            }
            None => {
                ui.text("无法预览（格式不支持或文件过大）")
                    .text_sm()
                    .text_color(theme.muted_foreground);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_by_extension() {
        assert_eq!(kind_of(Path::new("a.PNG")), Kind::Image);
        assert_eq!(kind_of(Path::new("a.pdf")), Kind::Pdf);
        assert_eq!(kind_of(Path::new("a.rs")), Kind::Code);
        assert_eq!(kind_of(Path::new("a.md")), Kind::Text);
        assert_eq!(kind_of(Path::new("a.bin")), Kind::Other);
        assert_eq!(file_name(Path::new("G:/x/y.png")), "y.png");
    }

    #[test]
    fn size_is_human() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2 KB");
        assert_eq!(human_size(3 * 1024 * 1024), "3 MB");
    }

    #[test]
    fn parse_only_real_files() {
        // 不存在的路径不认，句子里的一串字也不认。
        assert!(parse_path("C:/绝对没有这个文件.png").is_none());
        assert!(parse_path("这是一句话").is_none());
        assert!(parse_path("").is_none());
        // 真实文件要认得：带引号、带 file:// 前缀都要剥掉。
        let file = std::env::temp_dir().join("omni_attach_probe.png");
        std::fs::write(&file, b"x").unwrap();
        let quoted = format!("\"{}\"", file.display());
        assert_eq!(parse_path(&quoted).as_deref(), Some(file.as_path()));
        let uri = format!("file:///{}", file.display());
        assert_eq!(parse_path(&uri).as_deref(), Some(file.as_path()));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn find_paths_in_text() {
        let file = std::env::temp_dir().join("omni_attach_scan.png");
        std::fs::write(&file, b"x").unwrap();
        let text = format!("已保存到 {}", file.display());
        assert_eq!(find_image_paths(&text), vec![file.clone()]);
        // 非图片扩展名不进图片列表。
        assert!(find_image_paths("看到 G:/a/b.rs 就行").is_empty());
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn chip_uses_number_and_kind() {
        let chip = Attachment::new(1, "memo.txt".into()).chip();
        assert!(chip.starts_with("#1 文本 ·"), "{chip}");
        let image = Attachment::new(2, "demo.png".into()).chip();
        assert!(image.starts_with("#2 图片 ·"), "{image}");
    }

    #[test]
    fn json_paths_from_arguments() {
        let file = std::env::temp_dir().join("omni_attach_args.png");
        std::fs::write(&file, b"x").unwrap();
        let value = serde_json::json!({
            "path": file.display().to_string(),
            "count": 1,
        });
        assert_eq!(json_image_paths(&value), vec![file.clone()]);
        let _ = std::fs::remove_file(&file);
    }
}
