//! 会话正文「画成什么样」的缓存。
//!
//! cpui 是即时模式：每帧都把可见的那几块重新铺一遍，滚轮动一格就要重铺一屏。
//! 之前这些活全在画的时候现做——Markdown 重新解析、工具卡的 diff 重新算、
//! 思考段重新折行，连「输出里有没有图片路径」都要再往磁盘上问一遍。块越大越贵，
//! 一屏十几块一起重算，滑动就是一顿一顿的。
//!
//! 这里按「块 id + 内容版本」把它们缓存起来：块里的字、工具状态、展开态任何一样变了
//! 才重算，其余时候直接拿来画。流式增长的那一块每来一段就换代，行为和原来一致。
//!
//! 缓存挂在 [`Chat`](crate::chat::Chat) 上：估高与绘制都要读同一份，
//! 两边的数才对得上（估高偏一点，整列就会跳一点）。

use std::collections::HashMap;

use crate::chat::{Block, Tool};
use crate::render_md::Markdown;
use crate::toolcard::{self, Card, Thought};

/// 一块缓存下来的正文形态。
enum Visual {
    /// 助手消息：解析好的 Markdown（代码块的高亮片段一并切好）。
    Markdown(Markdown),
    /// 工具卡：标题上下文、折叠后的正文行、图片路径。
    Tool(Card),
    /// 思考段：按宽度折好的行与收起时的那句摘要。
    Thinking(Thought),
}

struct Slot {
    /// 内容版本：块里的字、工具状态、展开态，任何一样变了都得重算。
    rev: u64,
    visual: Visual,
}

/// 一块正文的渲染缓存。`Chat` 持有一份，随会话一起清空。
#[derive(Default)]
pub struct VisualCache {
    slots: HashMap<u64, Slot>,
}

impl VisualCache {
    /// 助手消息的解析结果（含代码块的高亮切片）。
    pub fn markdown(&mut self, id: u64, rev: u64, text: &str) -> &Markdown {
        let slot = self.slot(id, rev, || Visual::Markdown(Markdown::parse(text)));
        match &slot.visual {
            Visual::Markdown(md) => md,
            // `slot` 保证了形态，这里只是把类型取出来。
            _ => unreachable!("这块缓存该是 Markdown"),
        }
    }

    /// 工具卡的正文形态。
    pub fn card(&mut self, id: u64, rev: u64, tool: &Tool) -> &Card {
        let slot = self.slot(id, rev, || Visual::Tool(toolcard::card(tool)));
        match &slot.visual {
            Visual::Tool(card) => card,
            _ => unreachable!("这块缓存该是工具卡"),
        }
    }

    /// 思考段的折行结果。宽度变了由 [`VisualCache::drop_thoughts`] 统一作废。
    pub fn thought(&mut self, id: u64, rev: u64, block: &Block, width: f32) -> &Thought {
        let slot = self.slot(id, rev, || {
            Visual::Thinking(toolcard::thought(block, width))
        });
        match &slot.visual {
            Visual::Thinking(thought) => thought,
            _ => unreachable!("这块缓存该是思考段"),
        }
    }

    /// 块没了（折叠空思考段时整块移除）：缓存跟着扔掉。
    pub fn forget(&mut self, id: u64) {
        self.slots.remove(&id);
    }

    /// 清空（换会话、新建会话）。
    pub fn clear(&mut self) {
        self.slots.clear();
    }

    /// 正文列宽变了：思考段是按宽度折的行，整批作废（其余几种与宽度无关）。
    pub fn drop_thoughts(&mut self) {
        self.slots
            .retain(|_, slot| !matches!(slot.visual, Visual::Thinking(_)));
    }

    /// 取一块的缓存槽：版本对了直接用，否则重算并换上版本。
    fn slot(&mut self, id: u64, rev: u64, fresh: impl FnOnce() -> Visual) -> &Slot {
        let stale = self.slots.get(&id).map(|slot| slot.rev) != Some(rev);
        if stale {
            self.slots.insert(
                id,
                Slot {
                    rev,
                    visual: fresh(),
                },
            );
        }
        self.slots.get(&id).expect("刚写进去的缓存")
    }

    /// 测试用：当前缓存了几块。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.slots.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::Chat;
    use serde_json::json;

    /// 内容没变就不重算：同一块连问两次，缓存条目数不动，解析结果也还是那一份。
    #[test]
    fn unchanged_blocks_keep_their_cache() {
        let mut chat = Chat::new();
        chat.push_assistant("第一段\n\n```rust\nlet a = 1;\n```");
        let mut cache = VisualCache::default();
        let block = &chat.blocks()[0];
        assert_eq!(
            cache
                .markdown(block.id, block.rev, block.text.as_str())
                .block_count(),
            2
        );
        assert_eq!(
            cache
                .markdown(block.id, block.rev, block.text.as_str())
                .block_count(),
            2
        );
        assert_eq!(cache.len(), 1, "同一块只该占一个槽");
    }

    /// 内容版本一变（流式增长），缓存必须重算——否则画面停在旧文本上。
    #[test]
    fn a_new_revision_is_parsed_again() {
        let mut chat = Chat::new();
        chat.append_delta("开头");
        let mut cache = VisualCache::default();
        let before = {
            let block = &chat.blocks()[0];
            cache
                .markdown(block.id, block.rev, block.text.as_str())
                .block_count()
        };
        // 追加一整段带标题的内容：解析结果必须跟着变。
        chat.append_delta("\n\n# 标题\n\n正文");
        let after = {
            let block = &chat.blocks()[0];
            cache
                .markdown(block.id, block.rev, block.text.as_str())
                .block_count()
        };
        assert!(after > before, "新版本该重新解析出更多块");
        assert_eq!(cache.len(), 1, "换版本是替换，不是新开一条");
    }

    /// 性能对照：滚轮动一格就是一帧，可见的每一块都要重铺一遍。
    ///
    /// 手动跑：`cargo test --release bench_scroll_frames -- --ignored --nocapture`
    /// 对照的是「每帧重建缓存」（= 改造前每帧现解析）与「沿用缓存」两种画法，
    /// 其余排版完全一样，所以差值就是缓存省下来的那部分。
    #[test]
    #[ignore = "性能对照，手动跑"]
    fn bench_scroll_frames() {
        use cpui::{App, Context, Offscreen, Style, Theme, Ui};
        use std::time::Instant;

        struct Scene {
            chat: Chat,
            window: (usize, usize),
        }

        impl App for Scene {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let (blocks, visuals) = self.chat.blocks_and_visuals();
                let (start, end) = self.window;
                ui.container(Style::column().w(760.0).gap(12))
                    .children(|ui| {
                        for index in start..end {
                            crate::toolcard::draw(ui, &blocks[index], visuals);
                        }
                    });
            }
        }

        let prose =
            "这是一段用来量渲染成本的正文，里面夹着中文、English words 和数字 123。".repeat(24);
        let code = (1..=40)
            .map(|n| format!("let value_{n} = compute({n}); // 第 {n} 行"))
            .collect::<Vec<_>>()
            .join("\n");
        let body = format!("## 一段带代码的回答\n\n{prose}\n\n```rust\n{code}\n```\n\n{prose}\n");

        let old_text = (1..=200)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new_text = old_text.replace("line 7\n", "line 7 changed\nline 7.5 added\n");

        let mut chat = Chat::new();
        for _ in 0..12 {
            chat.push_assistant(&body);
            chat.tool_started(
                "c",
                "Edit_file",
                json!({
                    "path": "src/main.rs",
                    "old_text": old_text,
                    "new_text": new_text,
                }),
            );
            chat.tool_finished("c", true, "已修改 src/main.rs，替换 1 处。");
        }

        // `App` 要 `'static`：每一帧把会话所有权递进去，画完再递回来。
        // 画布与 `Context`（字形缓存、字体度量）留在外面复用：它们建一次就要几十毫秒，
        // 算进每帧耗时会盖掉要对照的那部分。
        let mut target = Offscreen::new(760.0, 900.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::dark());
        let frame =
            |ctx: &mut Context, target: &mut Offscreen, chat: Chat, cold: bool| -> (f32, Chat) {
                let mut chat = chat;
                if cold {
                    chat.clear_visuals();
                }
                let window = (0, 6.min(chat.blocks().len()));
                let mut app = Scene { chat, window };
                let started = Instant::now();
                ctx.frame(target, &mut app);
                (started.elapsed().as_secs_f32() * 1000.0, app.chat)
            };

        // 先各跑两帧热身（字形缓存、文本折行的内部缓存）。
        for _ in 0..2 {
            chat = frame(&mut ctx, &mut target, chat, true).1;
            chat = frame(&mut ctx, &mut target, chat, false).1;
        }
        let rounds = 30;
        let mut cold = 0.0;
        for _ in 0..rounds {
            let (elapsed, back) = frame(&mut ctx, &mut target, chat, true);
            cold += elapsed;
            chat = back;
        }
        let mut warm = 0.0;
        for _ in 0..rounds {
            let (elapsed, back) = frame(&mut ctx, &mut target, chat, false);
            warm += elapsed;
            chat = back;
        }
        println!(
            "每帧耗时：重建缓存 {:.2}ms，沿用缓存 {:.2}ms（一屏 6 块）",
            cold / rounds as f32,
            warm / rounds as f32
        );
        assert!(warm <= cold * 1.05, "缓存不该更慢：{warm:.2} vs {cold:.2}");
    }
}
