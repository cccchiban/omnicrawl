//! cpui 行为回归测试（`desktop/vendor/cpui` 与桌面端用法）。
//!
//! 0.3.0 起，原先前五处本地补丁里有四处已被上游收编，这里改为钉上游的对应能力：
//! 1. 输入法组字时，光标落在行尾空格之后不能切片越界（进程崩溃）；
//! 2. 行尾空格要能画出来、光标能停进去；
//! 3. `Ui::take_key` 把键从这一帧的输入里摘走，多行输入框不该再拿它们挪光标；
//! 4. `Container::stick_to_end` 把定高滚动框钉在末尾，往回滚停在原处；
//! 5. `TextInput::multiline(最少).max_rows(最多)` 按真实折行行数长高。
//!
//! 上游 0.3.0 仍未修的本地补丁见 `vendor/cpui/src` 里的 OmniCrawl 注释；`whole_frame`
//! （从最小化回来那一帧整幅重画）的回归测试在 `vendor/cpui/src/app/view.rs` 自己的单测里
//! （`cargo test` 于 `desktop/vendor/cpui`，`coming_back_from_minimized_paints_whole`）。

use cpui::{App, Context, Key, Offscreen, Theme, Ui};

struct Probe {
    text: String,
}

impl App for Probe {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.textarea(&mut self.text).multiline(2).autofocus();
    }
}

fn offscreen(text: &str) -> (Offscreen, Context, Probe) {
    let target = Offscreen::new(600.0, 200.0, 1.0).unwrap();
    let ctx = Context::new(Theme::dark());
    let app = Probe {
        text: text.to_string(),
    };
    (target, ctx, app)
}

/// 组字时按空格 / Shift+字母：光标在行尾空格之后，不能切片越界。
#[test]
fn preedit_after_trailing_space_does_not_panic() {
    let (mut target, mut ctx, mut app) = offscreen("hello ");
    ctx.frame(&mut target, &mut app);
    ctx.input.preedit = "ni".to_string();
    ctx.input.preedit_cursor = Some((2, 2));
    ctx.frame(&mut target, &mut app);
    assert!(!target.snapshot().pixels.is_empty());
}

/// 句尾的空格要占位：文本不同，画面就该不同（空格宽度 + 光标右移）。
#[test]
fn trailing_space_is_visible() {
    // 只跑两帧：光标有闪烁周期，第三帧可能正落在「灭」的那一边。
    let mut draws = |text: &str| {
        let (mut target, mut ctx, mut app) = offscreen(text);
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        target.snapshot().pixels.clone()
    };
    let bare = draws("ab");
    let spaced = draws("ab ");
    let diff = bare.iter().zip(&spaced).filter(|(a, b)| a != b).count();
    assert!(diff > 0, "句尾空格没有画出来，也没有推开光标");
}

/// `Ui::take_key`：浮层（命令候选菜单）把 ↑↓ 收走之后，多行输入框不该再拿它们挪光标。
///
/// 这是 0.2.0 收编的原本地补丁：`take_key` 把键从这一帧的输入里摘掉。
#[test]
fn taken_arrow_keys_leave_the_caret_alone() {
    struct Probe {
        text: String,
        take: bool,
    }

    impl App for Probe {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            // 模拟候选菜单：开着时 ↑↓ 归它。
            if self.take {
                ui.take_key(Key::Up);
                ui.take_key(Key::Down);
            }
            ui.textarea(&mut self.text).multiline(3).autofocus();
        }
    }

    let shot = |take: bool, press: bool| {
        let mut target = Offscreen::new(400.0, 160.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let mut app = Probe {
            text: "ab\ncd".to_string(),
            take,
        };
        // 第一帧落布局，光标停在文末（第二行）；第二帧按 ↑。
        ctx.frame(&mut target, &mut app);
        if press {
            ctx.input.keys = vec![Key::Up];
        }
        ctx.frame(&mut target, &mut app);
        target.snapshot().pixels.clone()
    };

    let rest = shot(false, false);
    // 键被收走：画面与「根本没按键」那一帧一样，光标留在第二行。
    assert_eq!(shot(true, true), rest, "↑ 被收走时光标不该跟着上移");
    // 没被收走：光标挪到第一行，画面必然不同——上一条断言才有意义。
    assert_ne!(shot(false, true), rest, "↑ 没被收走时该把光标挪走");
}

/// `TextInput::multiline(最少).max_rows(最多)`：多行输入框按真实折行行数长高。
///
/// 原 `multiline_fit(2, 10)` 被上游 `max_rows` 收编（0.2.0）。
#[test]
fn multiline_fit_follows_the_wrapped_rows() {
    struct Fit {
        text: String,
        rows: Option<u32>,
        height: f32,
    }

    impl App for Fit {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let area = match self.rows {
                Some(rows) => ui.textarea(&mut self.text).multiline(rows),
                None => ui.textarea(&mut self.text).multiline(2).max_rows(10),
            };
            self.height = area.response().rect().h;
        }
    }

    let height = |text: &str, rows: Option<u32>| {
        let mut target = Offscreen::new(600.0, 600.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let mut app = Fit {
            text: text.to_string(),
            rows,
            height: 0.0,
        };
        // 头一帧只量宽，第二帧才按真实宽度折行。
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        app.height
    };

    // 一行正文：只留两行（最小值），和固定两行一样高。
    assert_eq!(height("一行", None), height("一行", Some(2)));
    // 四千字：封顶十行，和固定十行一样高。
    let long = "字".repeat(4000);
    assert_eq!(height(&long, None), height(&long, Some(10)));
    // 中等长度：比两行高、比十行矮——行数是真的按宽度折出来的。
    let middle = "字".repeat(120);
    let (fit, two, ten) = (
        height(&middle, None),
        height(&middle, Some(2)),
        height(&middle, Some(10)),
    );
    assert!(fit > two && fit < ten, "fit={fit} two={two} ten={ten}");
}

/// `Container::stick_to_end`：定高的滚动框开在末尾（最新几行），
/// 往回滚能翻到以前的内容，而且**停在翻上去的位置**——不能下一帧又被拽回末尾。
///
/// 原 `Ui::scroll_end` / `Container::follow_end` 被上游 `stick_to_end` 收编（0.2.0）。
#[test]
fn stick_to_end_opens_at_the_end_and_scrolls_back() {
    struct Stream {
        follow: bool,
    }

    impl App for Stream {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let mut area = ui.scroll();
            if self.follow {
                area = area.stick_to_end();
            }
            // 二十行正文塞进七十二像素的框里，只有末尾几行看得见。
            area.w(400.0).h(72).children(|ui| {
                for n in 0..20 {
                    ui.text(format_args!("第 {n} 行"));
                }
            });
        }
    }

    // 返回（滚轮之前, 滚轮之后, 再画一帧）三张画面。`wheel` 为负表示往上滚（往回看）。
    let shot = |follow: bool, wheel: f32| {
        let mut target = Offscreen::new(400.0, 120.0, 1.0).unwrap();
        let mut theme = Theme::dark();
        // 关掉过渡：悬停出来的滚动条在两帧之间不应自己淡入，画面差异才只剩内容位移。
        theme.motion = 0.0;
        let mut ctx = Context::new(theme);
        let mut app = Stream { follow };
        ctx.frame(&mut target, &mut app);
        // 指针一直压在框里：滚轮才归它（见 `Context::route_scroll`）。
        ctx.input.pointer = Some((20.0, 20.0));
        ctx.frame(&mut target, &mut app);
        let before = target.snapshot().pixels.clone();
        ctx.input.pointer = Some((20.0, 20.0));
        ctx.input.scroll = wheel;
        ctx.frame(&mut target, &mut app);
        let scrolled = target.snapshot().pixels.clone();
        // 滚轮归零后再画一帧：跟随的框如果每帧都把 follow 重新打开，这里就会弹回末尾。
        ctx.input.scroll = 0.0;
        ctx.frame(&mut target, &mut app);
        (before, scrolled, target.snapshot().pixels.clone())
    };

    let (at_end, _, _) = shot(true, 0.0);
    let (at_top, _, _) = shot(false, 0.0);
    assert_ne!(at_end, at_top, "钉在末尾的框该从最新那几行开始画");

    let (at_end, back, settled) = shot(true, -40.0);
    assert_ne!(back, at_end, "往回滚该翻到更早的几行");
    assert_eq!(settled, back, "松手后要停在翻上去的位置，不能弹回末尾");
    // 滚轮落在普通（不跟随）的框里、已经在顶上时，画面不该动。
    let (top, _, still) = shot(false, -40.0);
    assert_eq!(still, top, "不跟随的框在顶上时，往回滚没有东西可翻");
}
