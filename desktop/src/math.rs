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
//! `^` / `_`、`\text{}`、常用希腊字母与运算符、`\,` 之类的间距。认不出的命令按原文留着，
//! 宁可难看也不吞字。

use cpui::{Font, FontKind, Rect, Ui};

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

/// 公式能不能排：多行环境（`\begin{...}`）、对齐符 `&` 这些不在子集里，
/// 排出来只会错位，交给调用方退回「原样当源码显示」。
pub fn is_typesettable(expr: &str) -> bool {
    !expr.contains("\\begin") && !expr.contains('&') && !expr.contains("\\\\")
}

/// 把公式画成一块居中、上下留白的小画布。行内 `$...$` 仍走等宽文本（见 `render_md`）。
pub fn block(ui: &mut Ui<'_>, expr: &str) {
    let color = ui.theme().foreground;
    let node = parse(expr);
    if matches!(&node, Node::Row(items) if items.is_empty()) {
        return;
    }
    // 第一遍：只量。画布尺寸得先知道，cpui 的 canvas 不接受「事后撑大」。
    let mut ext = Ext::default();
    ui.canvas(0.0, 0.0).paint(|painter| {
        ext = measure(&node, BASE_SIZE, &|size, text| {
            painter.measure(Font::new(FontKind::Math, size), text)
        });
    });
    if ext.width <= 0.0 {
        return;
    }
    // 第二遍：真画布上先按真实字体宽度摊开，再一起发出去。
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
            for prim in &prims {
                match prim {
                    Prim::Text {
                        x,
                        top,
                        size,
                        text,
                    } => {
                        painter.text(
                            Font::new(FontKind::Math, *size),
                            (*x, top + pad_y),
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
                            (*x1, y1 + pad_y),
                            (*x2, y2 + pad_y),
                            *width,
                            color,
                        );
                    }
                    Prim::Rect { x, y, w, h } => {
                        painter.rect(Rect::new(*x, *y + pad_y, *w, *h), color);
                    }
                }
            }
        });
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
    }
}

/// 解析一段 TeX 子集。
pub fn parse(src: &str) -> Node {
    let tokens = tokenize(src);
    let mut cursor = 0;
    Node::Row(parse_row(&tokens, &mut cursor, false))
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

fn parse_row(tokens: &[Tok], cursor: &mut usize, stop_at_close: bool) -> Vec<Node> {
    let mut items: Vec<Node> = Vec::new();
    while *cursor < tokens.len() {
        match &tokens[*cursor] {
            Tok::Close if stop_at_close => {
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
                items.push(Node::Row(parse_row(tokens, cursor, true)));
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
                    "left" | "right" => {}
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

/// 读一个参数：`{...}` 一整组，或者单个记号（`\frac12` 这种写法）。
fn parse_arg(tokens: &[Tok], cursor: &mut usize) -> Node {
    match tokens.get(*cursor) {
        Some(Tok::Open) => {
            *cursor += 1;
            Node::Row(parse_row(tokens, cursor, true))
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
}
