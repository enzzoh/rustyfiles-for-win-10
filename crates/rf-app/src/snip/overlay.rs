//! The overlay window of one monitor: the frozen picture of that monitor, dimmed, with the clear rectangle of the drag (or of the
//! window or the monitor under the pointer) cut out of the dim, an outline in the system accent and its size in pixels beside it.
//!
//! The view only feeds events into the shared model and draws what the model says; every decision is `rf_win::snip::model`'s. The
//! picture is drawn once, full size, and the dim is laid over it as strips around the clear rectangle (`plan::dim_strips`), so nothing
//! is drawn twice and nothing is clipped with tricks.

use std::sync::Arc;

use gpui::*;
use rf_core::desktop::geom::Rect;
use rf_win::snip::geom::{self, Monitor, Pt};
use rf_win::snip::model::{self, Outcome};

use super::{State, plan};

/// How dark the dim is: black at this opacity over the frozen picture.
const DIM: f32 = 0.5;

pub struct OverlayView {
    ix: usize,
    state: Entity<State>,
    image: Arc<RenderImage>,
    accent: Hsla,
    _sub: Subscription,
}

impl OverlayView {
    pub fn new(ix: usize, state: Entity<State>, image: Arc<RenderImage>, cx: &mut Context<Self>) -> Self {
        let m = state.read(cx).model.monitors()[ix];
        let mut shown = (model::Mode::Region, None);
        let sub = cx.observe(&state, move |_, state, cx| {
            let model = &state.read(cx).model;
            let next = (model.mode(), plan::visible_target(&m, model.highlight(), &model.limit()));
            if next != shown {
                shown = next;
                cx.notify();
            }
        });
        let accent = rgb(rf_win::accent::color()).into();
        OverlayView { ix, state, image, accent, _sub: sub }
    }

    /// The window is going: its picture leaves the toolkit's atlas now (a screen is tens of megabytes).
    pub fn release_picture(&mut self, window: &mut Window) {
        let _ = window.drop_image(self.image.clone());
    }

    fn pressed(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let m = self.state.read(cx).model.monitors()[self.ix];
        let p = geom::to_screen(&m, (pos.x.into(), pos.y.into()));
        self.state.update(cx, |s, cx| {
            s.moves.take();
            s.drag_foreground = rf_win::snip::place::foreground();
            s.model.press(p);
            cx.notify();
        });
    }

    fn cancelled(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |s, _| {
            s.moves.take();
            s.model.cancel();
        });
        cx.defer(super::cancel);
    }
}

fn show_pointer(state: &Entity<State>, p: Pt, cx: &mut App) {
    if state.read(cx).model.pointer() == Some(p) {
        return;
    }
    state.update(cx, |s, cx| {
        let before = s.model.highlight();
        s.model.pointer_moved(p);
        if s.model.highlight() != before {
            cx.notify();
        }
    });
}

/// Sample just before drawing. The live position can already be ahead of queued Windows messages.
/// After button-up, only use the last point that belonged to the drag.
fn show_drag_frame(state: &Entity<State>, cx: &mut App) {
    let s = state.read(cx);
    let Some(last) = s.moves.take() else { return };
    if !s.model.dragging() {
        return;
    }
    let p = if rf_win::snip::place::primary_down() {
        rf_win::snip::place::cursor().unwrap_or(last)
    } else {
        last
    };
    show_pointer(state, p, cx);
}

/// The original window can keep capture outside its bounds. Listen during the capture phase,
/// including on the toolbar when Windows sends it part of an existing drag.
pub(super) fn pointer_events(state: Entity<State>, surface: Monitor, toolbar: bool) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, window, _| {
            let moves = state.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                let model = &moves.read(cx).model;
                if toolbar && !model.dragging() {
                    return;
                }
                if model.dragging() && ev.pressed_button != Some(MouseButton::Left) && !rf_win::snip::place::primary_down() {
                    return;
                }
                let p = geom::to_screen(&surface, (ev.position.x.into(), ev.position.y.into()));
                if model.dragging() {
                    if moves.read(cx).moves.queue(p) {
                        let state = moves.clone();
                        window.on_next_frame(move |_, cx| show_drag_frame(&state, cx));
                    }
                } else if model.mode() != model::Mode::Region {
                    show_pointer(&moves, p, cx);
                }
            });
            window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
                if phase != DispatchPhase::Capture || ev.button != MouseButton::Left || (toolbar && !state.read(cx).model.dragging()) {
                    return;
                }
                let p = geom::to_screen(&surface, (ev.position.x.into(), ev.position.y.into()));
                let outcome = state.update(cx, |s, cx| {
                    // Never wait for a frame or replace the precise button-up point with a sample.
                    s.moves.take();
                    let outcome = s.model.release(p);
                    // A successful release closes the windows. Repainting the empty selection first flashes a dim frame.
                    if outcome == Outcome::Pending {
                        cx.notify();
                    }
                    outcome
                });
                if let Outcome::Take(region) = outcome {
                    cx.defer(move |cx| super::take(region, cx));
                }
            });
        },
    )
    .absolute()
    .size_full()
}

impl Render for OverlayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let size = window.viewport_size();
        let (w, h) = (f32::from(size.width), f32::from(size.height));
        let (m, target, limit, mode) = {
            let st = self.state.read(cx);
            (st.model.monitors()[self.ix], st.model.highlight(), st.model.limit(), st.model.mode())
        };
        let hole = target.map(|r| geom::to_local(&m, r));
        let dim: Hsla = hsla(0.0, 0.0, 0.0, DIM);

        let mut root = div()
            .id(("snip-overlay", self.ix))
            .font_family(super::ui_font(cx))
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(black())
            .cursor_crosshair()
            .child(img(self.image.clone()).absolute().top_0().left_0().size_full().object_fit(ObjectFit::Fill));
        for (x, y, sw, sh) in plan::dim_strips(w, h, hole) {
            root = root.child(div().absolute().left(px(x)).top(px(y)).w(px(sw)).h(px(sh)).bg(dim));
        }
        if let Some((x, y, hw, hh)) = hole.and_then(|r| plan::clip_to(r, w, h)) {
            // the outline: thicker in the window mode (it points at a thing) than around a region
            let outline = div().absolute().left(px(x)).top(px(y)).w(px(hw)).h(px(hh)).border_color(self.accent);
            root = root.child(if mode == model::Mode::Window { outline.border_4() } else { outline.border_1() });
        }
        if let Some(r) = target {
            // the label goes to the overlay that holds its corner
            if let Some((at, width)) = plan::label_on(&m, r, &limit) {
                let text = plan::size_text(r.width(), r.height());
                let (lx, ly, ..) = geom::to_local(&m, Rect::new(at.0, at.1, at.0 + 1, at.1 + 1));
                root = root.child(
                    div()
                        .absolute()
                        .left(px(lx))
                        .top(px(ly))
                        .h(px(plan::LABEL_H))
                        .w(px(width))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.))
                        .bg(hsla(0.0, 0.0, 0.0, 0.78))
                        .text_color(hsla(0.0, 0.0, 1.0, 0.95))
                        .text_size(px(12.5))
                        .child(text),
                );
            }
        }
        root.child(pointer_events(self.state.clone(), m, false))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    this.pressed(ev.position, cx);
                }),
            )
            .on_mouse_down(MouseButton::Right, cx.listener(|this, _: &MouseDownEvent, _, cx| this.cancelled(cx)))
    }
}
