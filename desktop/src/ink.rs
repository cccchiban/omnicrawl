//! 前景色在底色上的可用性。
//!
//! cpui 的主题色是「语义色」：`success` 绿、`warning` 橙、`danger` 红。深色主题里它们都够亮，
//! 浅色主题里同一个绿放在白底上对比度只有 3 左右，小字会发灰、发飘——正是「白底白字」的
//! 早期形态。这里不改主题色本身（那是按钮底色要用的），只在**当文字用时**把它往 `foreground`
//! 压，直到达到 WCAG 正文的 4.5:1。

use cpui::{Color, Theme};

/// 正文所需的对比度（WCAG AA，小字号）。
const NEEDED: f32 = 4.5;

/// 把 `color` 压到能在 `background` 上读清楚；已经够读就原样返回。
pub fn on(theme: &Theme, background: Color, color: Color) -> Color {
    let background = flatten(theme, background);
    if contrast(color, background) >= NEEDED {
        return color;
    }
    // 十档足够：最差的情况是纯色压到前景色，十步就能跨过。
    for step in 1..=10 {
        let candidate = color.mix(theme.foreground, step as f32 / 10.0);
        if contrast(candidate, background) >= NEEDED {
            return candidate;
        }
    }
    theme.foreground
}

/// 半透明的底色先按「叠在 surface 上」合成成不透明色，对比度才算得准。
fn flatten(theme: &Theme, color: Color) -> Color {
    if color.a >= 1.0 {
        return color;
    }
    // `mix` 连 alpha 一起插值，这里丢掉结果的 alpha：底色已经合成完了。
    color.mix(theme.surface, 1.0 - color.a).with_alpha(1.0)
}

/// WCAG 对比度，1–21。
pub fn contrast(a: Color, b: Color) -> f32 {
    let (a, b) = (relative(a), relative(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// WCAG 相对亮度。
fn relative(color: Color) -> f32 {
    let channel = |v: f32| match v <= 0.04045 {
        true => v / 12.92,
        false => ((v + 0.055) / 1.055).powf(2.4),
    };
    0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
}

/// 只改透明度，别让 `Color` 的其余字段跟着漂。
trait WithAlpha {
    fn with_alpha(self, alpha: f32) -> Color;
}

impl WithAlpha for Color {
    fn with_alpha(self, alpha: f32) -> Color {
        Color { a: alpha, ..self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_readable_colors_as_they_are() {
        let dark = Theme::dark();
        assert_eq!(on(&dark, dark.background, dark.success), dark.success);
        let light = Theme::light();
        assert_eq!(
            on(&light, light.background, light.foreground),
            light.foreground
        );
    }

    #[test]
    fn lifts_washed_colors_on_light() {
        let light = Theme::light();
        // 浅色主题的橙在白底上只有 2.6:1，必须被压深。
        let warned = on(&light, light.background, light.warning);
        assert!(
            contrast(warned, light.background) >= NEEDED,
            "橙色没压够：{}",
            contrast(warned, light.background)
        );
        let green = on(&light, light.muted, light.success);
        assert!(contrast(green, light.muted) >= NEEDED);
    }

    #[test]
    fn translucent_backgrounds_are_flattened() {
        let light = Theme::light();
        let tinted = light.danger.alpha(0.12);
        let flat = flatten(&light, tinted);
        assert_eq!(flat.a, 1.0);
        assert!(contrast(light.danger, flat) >= 3.0);
    }
}
