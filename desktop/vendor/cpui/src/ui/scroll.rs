//! Scroll areas and scrollbars, shared by `Ui::scroll`, virtual lists, tables and popups.

use super::{Kind, Ui};
use crate::context::ScrollState;
use crate::element::Content;
use crate::id::Id;
use crate::layout::Pin;
use crate::style::Style;

/// Logical pixels, as are the two below.
const BAR: f32 = 6.0;
const BAR_INSET: f32 = 2.0;
const BAR_MIN: f32 = 24.0;

/// The thumb's offset and length and the track length; `None` if the content fits.
fn thumb_of(state: &ScrollState) -> Option<(f32, f32, f32)> {
    let (view, extent) = (state.viewport, state.extent);
    let side = if state.horizontal {
        state.frame.w
    } else {
        state.frame.h
    };
    let track = side - 2.0 * BAR_INSET;
    if extent <= view || view <= 0.0 || track <= 0.0 {
        return None;
    }
    let len = (track * view / extent).max(BAR_MIN).min(track);
    let top = (track - len) * (state.offset / (extent - view)).clamp(0.0, 1.0);
    Some((top, len, track))
}

impl<'a> Ui<'a> {
    /// `follow_end` keeps the area's end in view: it opens at the newest content and follows it
    /// while it grows, until the wheel or the scrollbar scrolls back towards the start.
    pub(crate) fn scroll_area<R>(
        &mut self,
        style: Style,
        follow_end: bool,
        f: impl FnOnce(&mut Ui<'a>) -> R,
    ) -> R {
        let id = self.next_id(Kind::Scroll);
        let mut state = self.scroll_state(id);
        if follow_end && !state.pinned {
            // A fresh area opens at its end, not at its top.
            state.follow = true;
            // `follow` must survive into the layout pass below (it reads the stored state), or
            // the first frame lands at the top instead of the end.
            self.ctx.scroll.entry(id).or_default().follow = true;
        }
        state.pinned = follow_end;
        // Record that this area was already pinned: the flag lives in the persisted state, and
        // without it every frame looks "fresh" and re-enables `follow`, so a box scrolled back
        // snaps to its end again on the very next frame.
        self.ctx.scroll.entry(id).or_default().pinned = follow_end;
        let node = self.open(
            Style {
                clip: true,
                ..style
            },
            Content::Box,
        );
        // The end is a frame behind on the first pass of a growing area; `after_layout` pins it
        // again with the measured extent and asks for another pass, so it lands in the same frame.
        let offset = if state.pinned && state.follow {
            (state.extent - state.viewport).max(0.0)
        } else {
            state.offset
        };
        self.ctx.tree.nodes[node as usize].scroll = offset;
        self.ctx.scrollers.push((id, node));
        let result = self.nested(id, f);
        self.scrollbar(id, state);
        self.ctx.tree.close();
        result
    }

    /// Last frame's state of scroll area `id`, first applying a scrollbar drag.
    pub(super) fn scroll_state(&mut self, id: Id) -> ScrollState {
        let thumb = id.with("thumb");
        let ctx = &mut *self.ctx;
        let Some(state) = ctx.scroll.get_mut(&id) else {
            return ScrollState::default();
        };
        let (Some((start, len, track)), Some((x, y))) = (thumb_of(state), ctx.input.pointer) else {
            return *state;
        };
        let at = if state.horizontal {
            x - state.frame.x - BAR_INSET
        } else {
            y - state.frame.y - BAR_INSET
        };
        if ctx.input.pressed && ctx.hot == Some(thumb) {
            state.grab = at - start;
        } else if ctx.active == Some(thumb) && track > len {
            let t = ((at - state.grab) / (track - len)).clamp(0.0, 1.0);
            state.offset = t * (state.extent - state.viewport);
            // Dragging the thumb takes over from following the end.
            state.follow = false;
        }
        *state
    }

    /// Places the scrollbar of the open area `id`, shown on overflow while hovered, dragged or
    /// swiped.
    pub(super) fn scrollbar(&mut self, id: Id, state: ScrollState) {
        let Some((start, len, _)) = thumb_of(&state) else {
            return;
        };
        let thumb = id.with("thumb");
        // Read directly rather than through `respond`: like `scroll_state`, a disabled scope
        // still scrolls.
        let ctx = &mut *self.ctx;
        let (hovered, pressed) = (ctx.hot == Some(thumb), ctx.active == Some(thumb));
        let shown = ctx.hot_scroll.contains(&Some(id)) || pressed || ctx.scrolling() == Some(id);
        let alpha = ctx.animate(thumb, 0, if shown { 1.0 } else { 0.0 });
        if alpha <= 0.0 {
            return;
        }
        let strength = if hovered || pressed { 0.5 } else { 0.3 };
        let color = self.ctx.theme.foreground.alpha(strength * alpha);
        let style = Style::default().bg(color).rounded(BAR / 2.0);
        let (size, pin) = if state.horizontal {
            let pin = Pin::Bottom {
                left: BAR_INSET + start,
                bottom: BAR_INSET,
            };
            ((len, BAR), pin)
        } else {
            let pin = Pin::Right {
                right: BAR_INSET,
                top: BAR_INSET + start,
            };
            ((BAR, len), pin)
        };
        let node = self.ctx.tree.pinned(style, size, pin);
        self.ctx.elements.push(Content::Box);
        self.ctx.widgets.push((thumb, node));
        self.ctx.grabbers.push(thumb);
    }
}
