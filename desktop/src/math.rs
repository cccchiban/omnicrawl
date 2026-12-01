//! 公式的二维排版：分式、根号、上下标自己算盒子、自己画线。
//!
//! cpui 没有富文本，一行只有一种字号一种颜色，`\frac{a}{b}` 原样贴出来就是一行乱码。
//! 但它给了两样东西，够用了：
//!
//! * `Ui::canvas` + `Painter`：任意坐标画文字、线段；
//! * `Painter::measure(Font, &str)`：问一句这段字多宽。
//!
//! 所以这里的做法是「先量后排，再一次性画」：量的时候把每个元素的宽高算成一张表，
//! 排的时候按基线摆好，最后只发文字与线段两种指令。分式是一条横线夹上下两块，
//! 根号是三段折线加一条上横线，上下标只是换个字号、抬或压一点基线。
//!
//! 支持的子集（够日常公式，多了也没必要在这里重写 TeX）：`\frac`、`\sqrt`（含 `\sqrt[n]`）、
//! `^` / `_`、`\text{}`、常用希腊字母与运算符、`\,` 之类的间距；多行环境
//! （`aligned` / `gathered` / `split` / `matrix` 家族 / `cases`）也在这里排：行按基线堆叠、
//! 列按 `&` 切开，对齐环境右左交替、矩阵居中，括号与花括号自己画线。认不出的命令按原文
//! 留着，认不出的环境整体退回源码（[`is_typesettable`] 判定），宁可难看也不吞字。

use cpui::{Font, FontKind, Painter, Rect, Ui};

/// 基线在文字盒顶部往下多少（与 cpui `baseline_in` 的口径对齐：`(line + cap) / 2`）。
const TOP_TO_BASELINE: f32 = 0.85;

/// 一段排版结果的盒子：宽、基线上方高度、基线下方深度。
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Ext {
    pub width: f32,
    pub ascent: f32,
    pub descent: f32,
}

impl Ext {
    fn height(&self) -> f32 {
        self.ascent + self.descent
    }
}

/// 解析后的节点树。
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Row(Vec<Node>),
    Text(String),
    Frac(Box<Node>, Box<Node>),
    Sqrt(Box<Node>, Option<Box<Node>>),
    Script {
        base: Box<Node>,
        sup: Option<Box<Node>>,
        sub: Option<Box<Node>>,
    },
    /// 多行环境：`\\` 切行、`&` 切列。
    Grid(Grid),
}

/// 一个多行环境（对齐、矩阵、分段函数）。
#[derive(Clone, Debug, PartialEq)]
pub struct Grid {
    pub rows: Vec<Vec<Node>>,
    /// 左右定界符（矩阵的括号、cases 的花括号）。
    pub delim: Delim,
    /// 列内水平对齐方式。
    pub align: ColumnAlign,
}

/// 网格两侧的定界符。`Vmatrix` 的双竖线按单竖线画（够看，且不用再写一层双线逻辑）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delim {
    None,
    Paren,
    Bracket,
    Brace,
    Bar,
}

/// 列内对齐：
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnAlign {
    /// 对齐环境：第 0 列靠右、第 1 列靠左，之后交替——`&` 两侧就是这么摆的。
    Alternate,
    /// 矩阵：每列居中。
    Center,
    /// 左对齐（`cases` 的条件列）。
    Left,
}


/// 一条绘制指令（坐标相对画布左上角）。
#[derive(Clone, Debug, PartialEq)]
enum Prim {
    Text {
        x: f32,
        top: f32,
        size: f32,
        text: String,
    },
    Line {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        width: f32,
    },
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    },
}

/// 公式能不能排：认不出的环境（`\begin{...}`）排出来只会错位，交给调用方退回源码；
/// 认识的几种（对齐、矩阵、`cases`）已经能排了。
pub fn is_typesettable(expr: &str) -> bool {
    env_names(expr)
        .iter()
        .all(|name| env_style(name).is_some())
}

/// 公式里出现的环境名，按出现顺序（`\begin{aligned}` → `aligned`）。
fn env_names(expr: &str) -> Vec<String> {
    let chars: Vec<char> = expr.chars().collect();
    let mut names = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\\' {
            let rest: String = chars[index..].iter().take(7).collect();
            if rest == "\\begin{" {
                let mut cursor = index + 7;
                let mut name = String::new();
                while cursor < chars.len() && chars[cursor] != '}' {
                    name.push(chars[cursor]);
                    cursor += 1;
                }
                names.push(name.trim().to_string());
                index = cursor;
                continue;
            }
        }
        index += 1;
    }
    names
}

/// 环境名 → 定界符与列对齐；不认识返回 `None`（调用方退回源码）。
fn env_style(name: &str) -> Option<(Delim, ColumnAlign)> {
    // `align*` / `gathered*` 这类带星号的写法按同一个环境处理。
    let base = name.trim().trim_end_matches('*');
    match base {
        "aligned" | "align" | "alignat" | "gathered" | "split" | "eqnarray" => {
            Some((Delim::None, ColumnAlign::Alternate))
        }
        "cases" | "dcases" | "rcases" => Some((Delim::Brace, ColumnAlign::Left)),
        "matrix" | "smallmatrix" => Some((Delim::None, ColumnAlign::Center)),
        "pmatrix" => Some((Delim::Paren, ColumnAlign::Center)),
        "bmatrix" => Some((Delim::Bracket, ColumnAlign::Center)),
        "Bmatrix" => Some((Delim::Brace, ColumnAlign::Center)),
        "vmatrix" | "Vmatrix" => Some((Delim::Bar, ColumnAlign::Center)),
        _ => None,
    }
}

/// 把公式画成一块居中、上下留白的小画布（块级公式）。
pub fn block(ui: &mut Ui<'_>, expr: &str) {
    let color = ui.theme().foreground;
    let node = parse(expr);
    if matches!(&node, Node::Row(items) if items.is_empty()) {
        return;
    }
    let Some(ext) = ext_of(ui, &node, BASE_SIZE) else {
        return;
    };
    // 真画布上先按真实字体宽度摊开，再一起发出去。
    let pad_y = BASE_SIZE * 0.55;
    let height = ext.height() + pad_y * 2.0;
    ui.canvas(ext.width.ceil(), height.ceil())
        .paint(|painter| {
            let mut prims = Vec::new();
            {
                // 量宽度只要不可变借用，和下面的绘制借用分开作用域就不会打架。
                let probe = &*painter;
                let width_of = |size: f32, text: &str| {
                    probe.measure(Font::new(FontKind::Math, size), text)
                };
                layout_with(&node, BASE_SIZE, 0.0, ext.ascent, &width_of, &mut prims);
            }
            emit(painter, &prims, 0.0, pad_y, color);
        });
}

/// 量一块公式：宽度与基线上下的高度。排不出来（空公式）返回 `None`。
pub fn ext_of(ui: &mut Ui<'_>, node: &Node, size: f32) -> Option<Ext> {
    let mut ext = Ext::default();
    ui.canvas(0.0, 0.0).paint(|painter| {
        ext = measure(node, size, &|size, text| {
            painter.measure(Font::new(FontKind::Math, size), text)
        });
    });
    if ext.width <= 0.0 {
        None
    } else {
        Some(ext)
    }
}

/// 量一段行内公式（只关心盒子，不画）。
pub fn inline_ext(ui: &mut Ui<'_>, expr: &str, size: f32) -> Option<Ext> {
    let node = parse(expr);
    ext_of(ui, &node, size)
}

/// 这段公式是不是「二维」的：有分式、根号、上下标或多行环境，就值得单独排一次；
/// 纯线性的 `$a+b$` 用等宽文字反而更省事，也不会把行高撑开。
pub fn has_2d(expr: &str) -> bool {
    expr.contains("\\frac")
        || expr.contains("\\dfrac")
        || expr.contains("\\tfrac")
        || expr.contains("\\sqrt")
        || expr.contains('^')
        || expr.contains('_')
        || expr.contains("\\begin")
}

/// 行内公式：画在一块宽 `width`、高 `height` 的小画布上，基线落在 `ascent` 处。
///
/// 行内混排时正文那一行有自己的基线（约 `0.85 × 字号`），调用方按两边较高的一侧
/// 定出 `ascent`，公式与文字才在同一行上坐得住。
pub fn inline(ui: &mut Ui<'_>, expr: &str, size: f32, ascent: f32, height: f32) {
    let color = ui.theme().foreground;
    let node = parse(expr);
    let Some(ext) = ext_of(ui, &node, size) else {
        return;
    };
    ui.canvas(ext.width.ceil(), height.ceil())
        .paint(|painter| {
            let mut prims = Vec::new();
            {
                let probe = &*painter;
                let width_of = |size: f32, text: &str| {
                    probe.measure(Font::new(FontKind::Math, size), text)
                };
                // 基线要落在 `ascent`：整块往上/下挪 (ascent - ext.ascent)。
                let baseline = ascent;
                layout_with(&node, size, 0.0, baseline, &width_of, &mut prims);
            }
            emit(painter, &prims, 0.0, 0.0, color);
        });
}

/// 把一堆绘制指令交给画布（`dy` 是整体纵向偏移）。
fn emit(painter: &mut Painter<'_>, prims: &[Prim], dx: f32, dy: f32, color: cpui::Color) {
    for prim in prims {
        match prim {
            Prim::Text {
                x,
                top,
                size,
                text,
            } => {
                painter.text(
                    Font::new(FontKind::Math, *size),
                    (x + dx, top + dy),
                    text.as_str(),
                    color,
                );
            }
            Prim::Line {
                x1,
                y1,
                x2,
                y2,
                width,
            } => {
                painter.line(
                    (*x1 + dx, y1 + dy),
                    (*x2 + dx, y2 + dy),
                    *width,
                    color,
                );
            }
            Prim::Rect { x, y, w, h } => {
                painter.rect(Rect::new(*x + dx, *y + dy, *w, *h), color);
            }
        }
    }
}

/// 正文里的公式用多大：比正文（14）大一点才看得清上下标。
const BASE_SIZE: f32 = 18.0;
/// 括号/上下标相对主字号的比例。
const SCRIPT_SCALE: f32 = 0.7;
/// 分式里分子分母相对主字号的比例。
const FRAC_SCALE: f32 = 0.92;

/// 量一个节点。`width_of` 负责「这段字在某个字号下多宽」。
fn measure(node: &Node, size: f32, width_of: &dyn Fn(f32, &str) -> f32) -> Ext {
    match node {
        Node::Row(items) => {
            let mut ext = Ext::default();
            for item in items {
                let child = measure(item, size, width_of);
                ext.width += child.width;
                ext.ascent = ext.ascent.max(child.ascent);
                ext.descent = ext.descent.max(child.descent);
            }
            ext
        }
        Node::Text(text) => Ext {
            width: width_of(size, text),
            ascent: size * 0.80,
            descent: size * 0.24,
        },
        Node::Frac(num, den) => {
            let inner = size * FRAC_SCALE;
            let (up, down) = (measure(num, inner, width_of), measure(den, inner, width_of));
            let gap = size * 0.16;
            let bar = (size * 0.06).max(1.0);
            Ext {
                width: up.width.max(down.width) + size * 0.24,
                ascent: up.ascent + up.descent + gap + bar / 2.0,
                descent: down.ascent + down.descent + gap + bar / 2.0,
            }
        }
        Node::Sqrt(inner, index) => {
            let body = measure(inner, size, width_of);
            let index_ext = index
                .as_ref()
                .map(|node| measure(node, size * 0.55, width_of));
            Ext {
                width: body.width
                    + size * 0.52
                    + size * 0.10
                    + index_ext.map(|ext| ext.width).unwrap_or(0.0),
                ascent: body.ascent + size * 0.22,
                descent: body.descent + size * 0.20,
            }
        }
        Node::Script { base, sup, sub } => {
            let small = size * SCRIPT_SCALE;
            let body = measure(base, size, width_of);
            let sup_ext = sup.as_ref().map(|node| measure(node, small, width_of));
            let sub_ext = sub.as_ref().map(|node| measure(node, small, width_of));
            let script_width = sup_ext
                .map(|ext| ext.width)
                .unwrap_or(0.0)
                .max(sub_ext.map(|ext| ext.width).unwrap_or(0.0));
            Ext {
                width: body.width + script_width,
                ascent: body.ascent.max(
                    sup_ext
                        .map(|ext| ext.height() + size * 0.36)
                        .unwrap_or(0.0),
                ),
                descent: body.descent.max(
                    sub_ext
                        .map(|ext| ext.height() + size * 0.18)
                        .unwrap_or(0.0),
                ),
            }
        }
        Node::Grid(grid) => {
            let metrics = grid_metrics(grid, size, width_of);
            Ext {
                width: metrics.width,
                ascent: metrics.ascent,
                descent: metrics.descent,
            }
        }
    }
}

/// 一个网格量出来的尺寸表：每列宽度、每行盒子、间距与定界符宽度。
struct GridMetrics {
    col_w: Vec<f32>,
    rows: Vec<Ext>,
    /// 列间距（`&` 两侧的呼吸）。
    gap: f32,
    /// 行间距。
    row_gap: f32,
    /// 单侧定界符占的宽度。
    delim_w: f32,
    width: f32,
    ascent: f32,
    descent: f32,
}

fn grid_metrics(grid: &Grid, size: f32, width_of: &dyn Fn(f32, &str) -> f32) -> GridMetrics {
    let cols = grid.rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut col_w = vec![0.0f32; cols];
    let mut rows: Vec<Ext> = Vec::with_capacity(grid.rows.len());
    for row in &grid.rows {
        let mut ext = Ext::default();
        for (index, cell) in row.iter().enumerate() {
            let cell_ext = measure(cell, size, width_of);
            if index < cols {
                col_w[index] = col_w[index].max(cell_ext.width);
            }
            ext.width += cell_ext.width;
            ext.ascent = ext.ascent.max(cell_ext.ascent);
            ext.descent = ext.descent.max(cell_ext.descent);
        }
        rows.push(ext);
    }
    let gap = match grid.align {
        ColumnAlign::Alternate => size * 0.62,
        ColumnAlign::Center => size * 0.56,
        ColumnAlign::Left => size * 0.50,
    };
    let row_gap = size * 0.34;
    let delim_w = match grid.delim {
        Delim::None => 0.0,
        _ => size * 0.34,
    };
    let inner = col_w.iter().sum::<f32>() + gap * cols.saturating_sub(1) as f32;
    let width = inner + delim_w * 2.0 + if delim_w > 0.0 { size * 0.18 } else { 0.0 };
    let height = rows.iter().map(Ext::height).sum::<f32>()
        + row_gap * rows.len().saturating_sub(1) as f32;
    let last_descent = rows.last().map(|ext| ext.descent).unwrap_or(0.0);
    GridMetrics {
        col_w,
        rows,
        gap,
        row_gap,
        delim_w,
        width,
        ascent: (height - last_descent).max(0.0),
        descent: last_descent,
    }
}

/// 网格两侧的定界符：自己画线，不指望字体里有那么高的括号。
fn draw_delim(out: &mut Vec<Prim>, delim: Delim, x: f32, baseline: f32, m: &GridMetrics, size: f32) {
    if delim == Delim::None {
        return;
    }
    let top = baseline - m.ascent + size * 0.06;
    let bottom = baseline + m.descent - size * 0.06;
    let mid = (top + bottom) / 2.0;
    let w = m.delim_w.max(1.0);
    let stroke = (size * 0.07).max(1.0);
    let right = x + m.width;
    match delim {
        Delim::None => {}
        Delim::Bar => {
            for at in [x + w / 2.0, right - w / 2.0] {
                out.push(Prim::Line {
                    x1: at,
                    y1: top,
                    x2: at,
                    y2: bottom,
                    width: stroke,
                });
            }
        }
        Delim::Bracket => {
            // 左边：上横、下横、竖；右边镜像。
            for (edge, inward) in [(x, w), (right, -w)] {
                let stem = edge + inward;
                out.push(Prim::Line {
                    x1: edge,
                    y1: top,
                    x2: stem,
                    y2: top,
                    width: stroke,
                });
                out.push(Prim::Line {
                    x1: edge,
                    y1: bottom,
                    x2: stem,
                    y2: bottom,
                    width: stroke,
                });
                out.push(Prim::Line {
                    x1: stem,
                    y1: top,
                    x2: stem,
                    y2: bottom,
                    width: stroke,
                });
            }
        }
        Delim::Paren => {
            // 两段折线拼一个括号：起点在开口一侧，拐到中线的最外沿。
            for (outer, inward) in [(x, w), (right, -w)] {
                let lip = outer + inward;
                out.push(Prim::Line {
                    x1: lip,
                    y1: top,
                    x2: outer,
                    y2: mid,
                    width: stroke,
                });
                out.push(Prim::Line {
                    x1: outer,
                    y1: mid,
                    x2: lip,
                    y2: bottom,
                    width: stroke,
                });
            }
        }
        Delim::Brace => {
            // 左花括号：上折 → 中尖 → 下折（`cases` 只画左边这一条）。
            let notch = x + w * 0.55;
            let tip = x + w;
            let shoulder = size * 0.14;
            out.push(Prim::Line {
                x1: x,
                y1: top,
                x2: notch,
                y2: top + shoulder,
                width: stroke,
            });
            out.push(Prim::Line {
                x1: notch,
                y1: top + shoulder,
                x2: notch,
                y2: mid - shoulder / 2.0,
                width: stroke,
            });
            out.push(Prim::Line {
                x1: notch,
                y1: mid - shoulder / 2.0,
                x2: tip,
                y2: mid,
                width: stroke,
            });
            out.push(Prim::Line {
                x1: tip,
                y1: mid,
                x2: notch,
                y2: mid + shoulder / 2.0,
                width: stroke,
            });
            out.push(Prim::Line {
                x1: notch,
                y1: mid + shoulder / 2.0,
                x2: notch,
                y2: bottom - shoulder,
                width: stroke,
            });
            out.push(Prim::Line {
                x1: notch,
                y1: bottom - shoulder,
                x2: x,
                y2: bottom,
                width: stroke,
            });
        }
    }
}


/// 真正的排版：`width_of` 由画布提供，文字宽度按真实字体量。
fn layout_with(
    node: &Node,
    size: f32,
    x: f32,
    baseline: f32,
    width_of: &dyn Fn(f32, &str) -> f32,
    out: &mut Vec<Prim>,
) -> Ext {
    match node {
        Node::Row(items) => {
            let mut cursor = x;
            let mut ext = Ext::default();
            for item in items {
                let child = layout_with(item, size, cursor, baseline, width_of, out);
                cursor += child.width;
                ext.width += child.width;
                ext.ascent = ext.ascent.max(child.ascent);
                ext.descent = ext.descent.max(child.descent);
            }
            ext
        }
        Node::Text(text) => {
            let ext = Ext {
                width: width_of(size, text),
                ascent: size * 0.80,
                descent: size * 0.24,
            };
            out.push(Prim::Text {
                x,
                top: baseline - TOP_TO_BASELINE * size,
                size,
                text: text.clone(),
            });
            ext
        }
        Node::Frac(num, den) => {
            let inner = size * FRAC_SCALE;
            let up = measure(num, inner, width_of);
            let down = measure(den, inner, width_of);
            let gap = size * 0.16;
            let bar = (size * 0.06).max(1.0);
            let width = up.width.max(down.width) + size * 0.24;
            // 分子：底边离横线 gap，水平居中。
            let up_baseline = baseline - bar / 2.0 - gap - up.descent;
            layout_with(
                num,
                inner,
                x + (width - up.width) / 2.0,
                up_baseline,
                width_of,
                out,
            );
            // 分母：顶边离横线 gap。
            let down_baseline = baseline + bar / 2.0 + gap + down.ascent;
            layout_with(
                den,
                inner,
                x + (width - down.width) / 2.0,
                down_baseline,
                width_of,
                out,
            );
            out.push(Prim::Rect {
                x,
                y: baseline - bar / 2.0,
                w: width,
                h: bar,
            });
            Ext {
                width,
                ascent: up.ascent + up.descent + gap + bar / 2.0,
                descent: down.ascent + down.descent + gap + bar / 2.0,
            }
        }
        Node::Sqrt(inner, index) => {
            let body = measure(inner, size, width_of);
            let index_ext = index
                .as_ref()
                .map(|node| measure(node, size * 0.55, width_of));
            let lead = index_ext.map(|ext| ext.width).unwrap_or(0.0) + size * 0.10;
            let stroke = (size * 0.08).max(1.2);
            let top = baseline - body.ascent - size * 0.26;
            // 起笔落在字身中部，折点和最低点都压到基线下方，钩子才包得住被开方的整块。
            let start = baseline - size * 0.06;
            let foot = baseline + body.descent + size * 0.12;
            let x0 = x + lead;
            let body_x = x0 + size * 0.52;
            // 先排被开方的那块：横线要正好盖到它的右端，宽多少得排完才知道。
            let laid = layout_with(inner, size, body_x, baseline, width_of, out);
            out.push(Prim::Line {
                x1: x0,
                y1: start,
                x2: x0 + size * 0.16,
                y2: foot,
                width: stroke,
            });
            out.push(Prim::Line {
                x1: x0 + size * 0.16,
                y1: foot,
                x2: x0 + size * 0.40,
                y2: top,
                width: stroke,
            });
            out.push(Prim::Line {
                x1: x0 + size * 0.40,
                y1: top,
                x2: body_x + laid.width + size * 0.08,
                y2: top,
                width: stroke,
            });
            if let (Some(index), Some(ext)) = (index, index_ext) {
                // 根指数坐在根号左上：略高于横线，小一号。
                let index_baseline = top - size * 0.02;
                layout_with(
                    index,
                    size * 0.55,
                    x + (lead - size * 0.10 - ext.width).max(0.0),
                    index_baseline,
                    width_of,
                    out,
                );
            }
            Ext {
                width: lead + size * 0.52 + body.width + size * 0.10,
                ascent: body.ascent + size * 0.22,
                descent: body.descent + size * 0.20,
            }
        }
        Node::Script { base, sup, sub } => {
            let body = measure(base, size, width_of);
            let body_ext = layout_with(base, size, x, baseline, width_of, out);
            let small = size * SCRIPT_SCALE;
            let mut width = body.width;
            if let Some(sup) = sup {
                let ext = measure(sup.as_ref(), small, width_of);
                // 上标：底边抬到「基线 - 0.36 主字号」之上。
                let sup_baseline = baseline - size * 0.36 - ext.descent;
                layout_with(sup.as_ref(), small, x + body.width, sup_baseline, width_of, out);
                width = width.max(body.width + ext.width);
            }
            if let Some(sub) = sub {
                let ext = measure(sub.as_ref(), small, width_of);
                let sub_baseline = baseline + size * 0.18 + ext.ascent;
                layout_with(sub.as_ref(), small, x + body.width, sub_baseline, width_of, out);
                width = width.max(body.width + ext.width);
            }
            Ext {
                width,
                ascent: body_ext.ascent.max(
                    sup.as_ref()
                        .map(|node| measure(node, small, width_of).height() + size * 0.36)
                        .unwrap_or(0.0),
                ),
                descent: body_ext.descent.max(
                    sub.as_ref()
                        .map(|node| measure(node, small, width_of).height() + size * 0.18)
                        .unwrap_or(0.0),
                ),
            }
        }
        Node::Grid(grid) => {
            let metrics = grid_metrics(grid, size, width_of);
            draw_delim(out, grid.delim, x, baseline, &metrics, size);
            let side = if metrics.delim_w > 0.0 {
                metrics.delim_w + size * 0.09
            } else {
                0.0
            };
            let left = x + side;
            let top = baseline - metrics.ascent;
            let mut row_top = top;
            for (index, row) in grid.rows.iter().enumerate() {
                let row_ext = metrics.rows[index];
                let row_baseline = row_top + row_ext.ascent;
                let mut cursor = left;
                for (column, cell) in row.iter().enumerate() {
                    let cell_ext = measure(cell, size, width_of);
                    let col_w = metrics
                        .col_w
                        .get(column)
                        .copied()
                        .unwrap_or(cell_ext.width);
                    let offset = match grid.align {
                        // 对齐环境：第 0 列靠右、第 1 列靠左，之后交替。
                        ColumnAlign::Alternate => {
                            if column % 2 == 0 {
                                col_w - cell_ext.width
                            } else {
                                0.0
                            }
                        }
                        ColumnAlign::Center => (col_w - cell_ext.width) / 2.0,
                        ColumnAlign::Left => 0.0,
                    };
                    layout_with(cell, size, cursor + offset, row_baseline, width_of, out);
                    cursor += col_w + metrics.gap;
                }
                row_top += row_ext.height() + metrics.row_gap;
            }
            Ext {
                width: metrics.width,
                ascent: metrics.ascent,
                descent: metrics.descent,
            }
        }
    }
}

/// 解析一段 TeX 子集。
pub fn parse(src: &str) -> Node {
    let tokens = tokenize(src);
    let mut cursor = 0;
    Node::Row(parse_row(&tokens, &mut cursor, Stop::None))
}

/// 一行（或一格）读到哪儿停。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// 读到结尾（最外层）。
    None,
    /// 读到配对的 `}`（花括号分组）。
    Close,
    /// 读到 `&` / `\\` / `\end` 之前（多行环境里的一格）。
    Cell,
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Char(char),
    Cmd(String),
    Open,
    Close,
    Sup,
    Sub,
    Space(f32),
}

fn tokenize(src: &str) -> Vec<Tok> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        index += 1;
        match c {
            '{' => out.push(Tok::Open),
            '}' => out.push(Tok::Close),
            '^' => out.push(Tok::Sup),
            '_' => out.push(Tok::Sub),
            '\\' => {
                let mut name = String::new();
                if index < chars.len() && chars[index].is_ascii_alphabetic() {
                    while index < chars.len() && chars[index].is_ascii_alphabetic() {
                        name.push(chars[index]);
                        index += 1;
                    }
                } else if index < chars.len() {
                    // `\,` `\;` `\!` 这类单字符命令。
                    name.push(chars[index]);
                    index += 1;
                }
                out.push(match name.as_str() {
                    "," => Tok::Space(0.16),
                    ";" => Tok::Space(0.28),
                    ":" => Tok::Space(0.22),
                    "!" => Tok::Space(-0.12),
                    "quad" => Tok::Space(1.0),
                    "qquad" => Tok::Space(2.0),
                    " " => Tok::Space(0.3),
                    other => Tok::Cmd(other.to_string()),
                });
            }
            // 空白在公式里不表意，统一当一个窄空格（`a b` 不该粘成 `ab`）。
            ' ' | '\t' | '\n' => out.push(Tok::Space(0.22)),
            other => out.push(Tok::Char(other)),
        }
    }
    out
}

fn parse_row(tokens: &[Tok], cursor: &mut usize, stop: Stop) -> Vec<Node> {
    let mut items: Vec<Node> = Vec::new();
    while *cursor < tokens.len() {
        // 多行环境里的一格：`&` / `\\` / `\end` 都是「本格到此为止」，不吞掉。
        if stop == Stop::Cell {
            match &tokens[*cursor] {
                Tok::Char('&') => break,
                Tok::Cmd(name) if name.as_str() == "\\" || name.as_str() == "end" => break,
                _ => {}
            }
        }
        match &tokens[*cursor] {
            Tok::Close if stop == Stop::Close => {
                *cursor += 1;
                break;
            }
            Tok::Close => {
                // 落单的 `}`：按字面留一个（别把用户写的字吞了）。
                *cursor += 1;
                if let Some(Node::Text(text)) = items.last_mut() {
                    text.push('}');
                } else {
                    items.push(Node::Text("}".to_string()));
                }
            }
            Tok::Open => {
                *cursor += 1;
                items.push(Node::Row(parse_row(tokens, cursor, Stop::Close)));
            }
            Tok::Sup | Tok::Sub => {
                let is_sup = matches!(tokens[*cursor], Tok::Sup);
                *cursor += 1;
                let script = parse_arg(tokens, cursor);
                attach_script(&mut items, is_sup, script);
            }
            Tok::Space(factor) => {
                let space = *factor;
                *cursor += 1;
                if space > 0.0 {
                    items.push(Node::Text("\u{2009}".repeat((space * 4.0).round().max(1.0) as usize)));
                }
            }
            Tok::Cmd(name) => {
                let name = name.clone();
                *cursor += 1;
                match name.as_str() {
                    "frac" | "dfrac" | "tfrac" => {
                        let num = parse_arg(tokens, cursor);
                        let den = parse_arg(tokens, cursor);
                        items.push(Node::Frac(Box::new(num), Box::new(den)));
                    }
                    "sqrt" => {
                        // 可选的 `[n]`：根指数。
                        let index = parse_optional_index(tokens, cursor);
                        let body = parse_arg(tokens, cursor);
                        items.push(Node::Sqrt(Box::new(body), index.map(Box::new)));
                    }
                    "text" | "mathrm" | "operatorname" => {
                        let body = parse_raw_arg(tokens, cursor);
                        items.push(Node::Text(body));
                    }
                    "begin" => {
                        // `\begin{aligned} ... \end{aligned}`：整段排成一个网格。
                        let env = parse_raw_arg(tokens, cursor);
                        items.push(parse_env(tokens, cursor, &env));
                    }
                    "end" => {
                        // 落单的 `\end{...}`：吞掉环境名，别把它当字面量贴出来。
                        let _ = parse_raw_arg(tokens, cursor);
                    }
                    "left" | "right" => {}
                    // 顶层的换行符（不在环境里）：这里没有行，只能当空格。
                    "\\" => items.push(Node::Text("\u{2009}".to_string())),
                    other => items.push(Node::Text(symbol(other))),
                }
            }
            Tok::Char(c) => {
                let c = *c;
                *cursor += 1;
                // 连续的普通字符并成一段，免得每个字母一条绘制指令。
                if let Some(Node::Text(text)) = items.last_mut() {
                    text.push(c);
                } else {
                    items.push(Node::Text(c.to_string()));
                }
            }
        }
    }
    items
}

/// 一个多行环境的内容：按 `\\` 切行、按 `&` 切列，末尾多出来的空行丢掉。
fn parse_env(tokens: &[Tok], cursor: &mut usize, env: &str) -> Node {
    let (delim, align) = env_style(env).unwrap_or((Delim::None, ColumnAlign::Center));
    let mut rows: Vec<Vec<Node>> = Vec::new();
    let mut row: Vec<Node> = Vec::new();
    loop {
        let cell = parse_row(tokens, cursor, Stop::Cell);
        row.push(Node::Row(cell));
        match tokens.get(*cursor) {
            Some(Tok::Char('&')) => {
                *cursor += 1;
            }
            Some(Tok::Cmd(name)) if name.as_str() == "\\" => {
                *cursor += 1;
                rows.push(std::mem::take(&mut row));
            }
            Some(Tok::Cmd(name)) if name.as_str() == "end" => {
                *cursor += 1;
                let _ = parse_raw_arg(tokens, cursor);
                rows.push(std::mem::take(&mut row));
                break;
            }
            _ => {
                rows.push(std::mem::take(&mut row));
                break;
            }
        }
    }
    // `a \\ b \\` 会在末尾留下一个空格子：它是排版噪音，不是内容。
    for row in rows.iter_mut() {
        for cell in row.iter_mut() {
            trim_cell(cell);
        }
    }
    while rows
        .last()
        .map(|row| row.iter().all(cell_is_empty))
        .unwrap_or(false)
    {
        rows.pop();
    }
    Node::Grid(Grid {
        rows,
        delim,
        align,
    })
}

/// 去掉一格两端的空白（`a & b` 里的空格是分隔符的呼吸，不该算进列宽）。
fn trim_cell(node: &mut Node) {
    let Node::Row(items) = node else {
        return;
    };
    let blank = |c: char| c.is_whitespace();
    if let Some(Node::Text(text)) = items.first_mut() {
        *text = text.trim_start_matches(blank).to_string();
    }
    if let Some(Node::Text(text)) = items.last_mut() {
        *text = text.trim_end_matches(blank).to_string();
    }
    items.retain(|item| !matches!(item, Node::Text(text) if text.is_empty()));
}

fn cell_is_empty(node: &Node) -> bool {
    match node {
        Node::Row(items) => items.iter().all(cell_is_empty),
        Node::Text(text) => text.trim().is_empty(),
        _ => false,
    }
}

/// 读一个参数：`{...}` 一整组，或者单个记号（`\frac12` 这种写法）。
fn parse_arg(tokens: &[Tok], cursor: &mut usize) -> Node {
    match tokens.get(*cursor) {
        Some(Tok::Open) => {
            *cursor += 1;
            Node::Row(parse_row(tokens, cursor, Stop::Close))
        }
        Some(Tok::Char(c)) => {
            let c = *c;
            *cursor += 1;
            Node::Text(c.to_string())
        }
        Some(_) => {
            *cursor += 1;
            Node::Row(Vec::new())
        }
        None => Node::Row(Vec::new()),
    }
}

/// `\text{...}` 里的内容按字面取，不再解析命令。
fn parse_raw_arg(tokens: &[Tok], cursor: &mut usize) -> String {
    if !matches!(tokens.get(*cursor), Some(Tok::Open)) {
        return String::new();
    }
    *cursor += 1;
    let mut text = String::new();
    let mut depth = 0;
    while let Some(token) = tokens.get(*cursor) {
        *cursor += 1;
        match token {
            Tok::Open => {
                depth += 1;
                text.push('{');
            }
            Tok::Close if depth == 0 => break,
            Tok::Close => {
                depth -= 1;
                text.push('}');
            }
            Tok::Char(c) => text.push(*c),
            Tok::Space(_) => text.push(' '),
            Tok::Cmd(name) => text.push_str(&symbol(name)),
            Tok::Sup => text.push('^'),
            Tok::Sub => text.push('_'),
        }
    }
    text
}

/// `\sqrt[3]{x}` 里的 `[3]`。
fn parse_optional_index(tokens: &[Tok], cursor: &mut usize) -> Option<Node> {
    if !matches!(tokens.get(*cursor), Some(Tok::Char('['))) {
        return None;
    }
    *cursor += 1;
    let mut items = Vec::new();
    let mut text = String::new();
    while let Some(token) = tokens.get(*cursor) {
        *cursor += 1;
        match token {
            Tok::Char(']') => break,
            Tok::Char(c) => text.push(*c),
            Tok::Space(_) => {}
            _ => {}
        }
    }
    if !text.is_empty() {
        items.push(Node::Text(text));
    }
    Some(Node::Row(items))
}

/// 把上下标挂到左边最近的一个原子；同一个原子第二次挂就套一层。
fn attach_script(items: &mut Vec<Node>, is_sup: bool, script: Node) {
    let Some(last) = items.pop() else {
        items.push(Node::Row(Vec::new()));
        attach_script(items, is_sup, script);
        return;
    };
    // 同一个原子第二次挂上下标：保留已有那一侧，新的补到空的那一侧。
    let mut add_sup = None;
    let mut add_sub = None;
    if is_sup {
        add_sup = Some(Box::new(script));
    } else {
        add_sub = Some(Box::new(script));
    }
    let node = match last {
        Node::Script { base, sup, sub } => Node::Script {
            base,
            sup: sup.or(add_sup.take()),
            sub: sub.or(add_sub.take()),
        },
        other => Node::Script {
            base: Box::new(other),
            sup: add_sup.take(),
            sub: add_sub.take(),
        },
    };
    items.push(node);
}

/// 命令名 → 一个字符（认不出就原样留着 `\名字`，不吞字）。
fn symbol(name: &str) -> String {
    let mapped = match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ε",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "φ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "cdot" => "·",
        "times" => "×",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "infty" => "∞",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "partial" => "∂",
        "nabla" => "∇",
        "to" | "rightarrow" => "→",
        "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "in" => "∈",
        "notin" => "∉",
        "subset" => "⊂",
        "cup" => "∪",
        "cap" => "∩",
        "forall" => "∀",
        "exists" => "∃",
        "angle" => "∠",
        "degree" => "°",
        "ldots" => "…",
        "cdots" => "⋯",
        "prime" => "′",
        "lim" => "lim",
        "max" => "max",
        "min" => "min",
        "log" => "log",
        "ln" => "ln",
        "exp" => "exp",
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "det" => "det",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "emptyset" => "∅",
        "therefore" => "∴",
        "because" => "∵",
        other => return format!("\\{other}"),
    };
    mapped.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用宽度：等宽近似，够验证布局关系，不需要真字体。
    fn width_of(size: f32, text: &str) -> f32 {
        text.chars().count() as f32 * size * 0.55
    }

    fn flat(node: &Node, size: f32) -> (Ext, Vec<Prim>) {
        let ext = measure(node, size, &width_of);
        let mut prims = Vec::new();
        layout_with(node, size, 0.0, ext.ascent, &width_of, &mut prims);
        (ext, prims)
    }

    #[test]
    fn fraction_puts_a_bar_between_two_rows() {
        let node = parse(r"\frac{a+b}{2}");
        let (ext, prims) = flat(&node, BASE_SIZE);
        assert!(ext.width > 0.0 && ext.ascent > 0.0 && ext.descent > 0.0);
        let bars: Vec<_> = prims
            .iter()
            .filter(|prim| matches!(prim, Prim::Rect { .. }))
            .collect();
        assert_eq!(bars.len(), 1, "分式只有一条横线");
        // 分子在线上、分母在线下：文字基线的上下关系要看 top 排序。
        let mut tops: Vec<f32> = prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Text { top, .. } => Some(*top),
                _ => None,
            })
            .collect();
        tops.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert!(tops.len() >= 2, "分子分母各要一段文字");
        // 分子比基线高、分母比基线低。
        let baseline = ext.ascent;
        assert!(tops[0] < baseline, "分子要在基线上方");
        assert!(*tops.last().unwrap() > baseline, "分母要在基线下方");
    }

    #[test]
    fn sqrt_draws_a_hook_and_a_rule() {
        let (ext, prims) = flat(&parse(r"\sqrt{x+1}"), BASE_SIZE);
        assert!(ext.width > 0.0 && ext.ascent > 0.0);
        let lines = prims
            .iter()
            .filter(|prim| matches!(prim, Prim::Line { .. }))
            .count();
        assert_eq!(lines, 3, "根号 = 两段折线 + 一条上横线");
        // 上横线是水平的，且在最上面。
        let rule = prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Line { y1, y2, .. } => Some((*y1, *y2)),
                _ => None,
            })
            .find(|(y1, y2)| (y1 - y2).abs() < 0.01)
            .expect("要有水平的那一段");
        assert!(rule.0 <= ext.ascent, "横线不该压到字身里");
    }

    #[test]
    fn scripts_raise_and_lower_their_base() {
        let plain = measure(&parse("x"), BASE_SIZE, &width_of);
        let with_script = measure(&parse("x_i^2"), BASE_SIZE, &width_of);
        assert!(with_script.width > plain.width, "上下标要占额外宽度");
        assert!(with_script.ascent > plain.ascent, "上标要抬高盒子");
        assert!(with_script.descent > plain.descent, "下标要压深盒子");
        // 两种写法都该识别成「一个底 + 上标 + 下标」。
        assert_eq!(parse("x_i^2"), parse("x^2_i"));
    }

    #[test]
    fn unknown_commands_survive_verbatim() {
        assert_eq!(parse(r"\foobar"), Node::Row(vec![Node::Text("\\foobar".into())]));
        // 落单的右括号按字面留着，不能整段吞掉。
        assert_eq!(parse("a}b"), Node::Row(vec![Node::Text("a}b".into())]));
    }

    #[test]
    fn greek_and_operators_map_to_glyphs() {
        assert_eq!(parse(r"\alpha \cdot \beta"), {
            Node::Row(vec![
                Node::Text("α".into()),
                Node::Text("\u{2009}".into()),
                Node::Text("·".into()),
                Node::Text("\u{2009}".into()),
                Node::Text("β".into()),
            ])
        });
    }

    #[test]
    fn text_command_keeps_its_content() {
        let (ext, prims) = flat(&parse(r"x = \text{if } y"), BASE_SIZE);
        assert!(ext.width > 0.0);
        assert!(prims.iter().any(|prim| matches!(
            prim,
            Prim::Text { text, .. } if text.contains("if ")
        )));
    }

    /// 公式外层总是 `Row`；多行环境取里面那个 `Grid`。
    fn grid_of(src: &str) -> Grid {
        let node = parse(src);
        let Node::Row(mut items) = node else {
            panic!("最外层该是 Row");
        };
        assert_eq!(items.len(), 1, "这一整段就是一个网格：{items:?}");
        match items.remove(0) {
            Node::Grid(grid) => grid,
            other => panic!("该排成网格，实际：{other:?}"),
        }
    }

    #[test]
    fn aligned_splits_rows_and_columns() {
        let grid = grid_of(r"\begin{aligned} a &= b + c \\ d &= e \end{aligned}");
        assert_eq!(grid.rows.len(), 2, "两行");
        assert_eq!(grid.rows[0].len(), 2, "`&` 切成两列");
        assert_eq!(grid.align, ColumnAlign::Alternate);
        assert_eq!(grid.delim, Delim::None);
        // 结尾没有 `\\` 时不该多留一行空的。
        let (ext, prims) = flat(&parse(r"\begin{aligned} a &= b + c \\ d &= e \end{aligned}"), BASE_SIZE);
        assert!(ext.width > 0.0 && ext.ascent > 0.0);
        let tops: Vec<f32> = prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Text { top, .. } => Some(*top),
                _ => None,
            })
            .collect();
        let first = tops.iter().cloned().fold(f32::MAX, f32::min);
        let last = tops.iter().cloned().fold(f32::MIN, f32::max);
        assert!(last - first > BASE_SIZE * 0.5, "两行要真的分开摆");
    }

    #[test]
    fn matrix_draws_its_delimiters() {
        let grid = grid_of(r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}");
        assert_eq!(grid.delim, Delim::Paren);
        assert_eq!(grid.rows.len(), 2);
        let (ext, prims) = flat(&parse(r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}"), BASE_SIZE);
        // 括号是两段折线一条边：左右各两条。
        let lines = prims
            .iter()
            .filter(|prim| matches!(prim, Prim::Line { .. }))
            .count();
        assert_eq!(lines, 4, "左右括号各两段折线");
        assert!(ext.ascent > 0.0 && ext.descent > 0.0);
    }

    #[test]
    fn cases_gets_a_brace_and_left_alignment() {
        let grid = grid_of(r"\begin{cases} x & x > 0 \\ -x & x \le 0 \end{cases}");
        assert_eq!(grid.delim, Delim::Brace);
        assert_eq!(grid.align, ColumnAlign::Left);
        let (_, prims) = flat(&parse(r"\begin{cases} x & x > 0 \\ -x & x \le 0 \end{cases}"), BASE_SIZE);
        // 花括号是六段折线，只画左边。
        assert_eq!(
            prims
                .iter()
                .filter(|prim| matches!(prim, Prim::Line { .. }))
                .count(),
            6
        );
    }

    #[test]
    fn unknown_environments_fall_back_to_source() {
        assert!(!is_typesettable(r"\begin{tikzpicture} x \end{tikzpicture}"));
        assert!(is_typesettable(r"\begin{aligned} a &= b \end{aligned}"));
        assert!(is_typesettable(r"\frac{1}{2}"));
        // 结尾的 `\\` 只留一个空行，不该额外算一行内容。
        let grid = grid_of(r"\begin{matrix} a \\ b \\ \end{matrix}");
        assert_eq!(grid.rows.len(), 2);
    }
}
