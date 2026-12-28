//! The arrangement canvas: every output as a numbered rectangle in the accent colour, placed as
//! on the desktop and scaled to fit.
//!
//! Clicking an output selects it; dragging an enabled one moves it, snapping its edges to its
//! neighbours. The canvas reports the drop position and leaves the layout rules to the
//! [`Model`](crate::model::Model), so a drop that breaks them springs to wherever the model
//! settles it. Disabled outputs are hollow outlines parked to the right of the desktop; they can
//! be selected but not dragged. Arrow keys move the selection.
//!
//! The scale stays fixed while a drag lasts, so the canvas doesn't zoom under the pointer.
use crate::layout::{self, Rect};
use std::rc::Rc;
use thornyui_app::{
    Axis, Event, EventCx, Key, LayoutCx, PaintCx, PointerButton, Size, Status, Widget,
    thornyui::{
        Bounds, Quad, Rgba, Shadow,
        anim::{Spring, Transition, lerp},
        controls::focus_ring,
        rgba,
        text::FontWeight,
    },
};

/// Space kept between the outputs and the canvas edge.
const PADDING: f32 = 20.0;
/// How close, in screen pixels, a dragged edge must come to a neighbour's to snap to it.
const SNAP: f32 = 12.0;
/// How far the pointer moves before a press becomes a drag.
const DRAG_SLOP: f32 = 3.0;
/// Corner radius of an output's rectangle.
const RADIUS: f32 = 6.0;
/// How outputs glide to new places and how the selection lifts.
const MOTION: Transition = Transition::spring(Spring::from_response(0.32, 0.78));

/// Animation slots, one per output, as [`floaters_ipc::outputs::MAX_OUTPUTS`] allows.
const PLACE_SLOTS: [&str; 16] = [
    "place-0", "place-1", "place-2", "place-3", "place-4", "place-5", "place-6", "place-7",
    "place-8", "place-9", "place-10", "place-11", "place-12", "place-13", "place-14", "place-15",
];
const LIFT_SLOTS: [&str; 16] = [
    "lift-0", "lift-1", "lift-2", "lift-3", "lift-4", "lift-5", "lift-6", "lift-7", "lift-8",
    "lift-9", "lift-10", "lift-11", "lift-12", "lift-13", "lift-14", "lift-15",
];

/// One output on the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item {
    /// The number drawn on it.
    pub number: usize,
    /// Its staged logical rectangle.
    pub rect: Rect,
    /// Whether it's part of the desktop.
    pub enabled: bool,
}

type Select<M> = Rc<dyn Fn(usize) -> M>;
type Move<M> = Rc<dyn Fn(usize, [i32; 2]) -> M>;
type Arrow<M> = Rc<dyn Fn(i32, i32) -> M>;

/// The arrangement canvas; see the [module documentation](self).
pub struct Arrangement<M> {
    items: Vec<Item>,
    selected: usize,
    height: f32,
    on_select: Option<Select<M>>,
    on_move: Option<Move<M>>,
    on_arrow: Option<Arrow<M>>,
}

/// A canvas `height` logical pixels tall showing `items` with `items[selected]` lifted. It
/// takes no input until given messages.
pub fn arrangement<M>(items: Vec<Item>, selected: usize, height: f32) -> Arrangement<M> {
    Arrangement {
        items,
        selected,
        height,
        on_select: None,
        on_move: None,
        on_arrow: None,
    }
}

impl<M> Arrangement<M> {
    /// The message for a click on item `index`.
    #[must_use]
    pub fn on_select(mut self, message: impl Fn(usize) -> M + 'static) -> Self {
        self.on_select = Some(Rc::new(message));
        self
    }

    /// The message for dropping item `index` at a logical position.
    #[must_use]
    pub fn on_move(mut self, message: impl Fn(usize, [i32; 2]) -> M + 'static) -> Self {
        self.on_move = Some(Rc::new(message));
        self
    }

    /// The message for an arrow key, as a unit step such as `(1, 0)` for right.
    #[must_use]
    pub fn on_arrow(mut self, message: impl Fn(i32, i32) -> M + 'static) -> Self {
        self.on_arrow = Some(Rc::new(message));
        self
    }
}

/// How logical desktop pixels map onto the canvas.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Fit {
    /// Canvas pixels per logical pixel.
    scale: f32,
    /// Where logical `(min_x, min_y)` lands on screen.
    origin: (f32, f32),
    min: (i64, i64),
}

impl Fit {
    #[expect(
        clippy::cast_precision_loss,
        reason = "desktop coordinates are far below f32's exact integer range"
    )]
    fn bounds(&self, rect: Rect) -> Bounds {
        let x = (i64::from(rect.x) - self.min.0) as f32;
        let y = (i64::from(rect.y) - self.min.1) as f32;
        Bounds::new(
            self.origin.0 + x * self.scale,
            self.origin.1 + y * self.scale,
            rect.width as f32 * self.scale,
            rect.height as f32 * self.scale,
        )
    }

    /// The logical distance covering `pixels` on the canvas.
    fn logical(&self, pixels: f32) -> i64 {
        let value = (pixels / self.scale).round();
        if value.is_finite() {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "clamped to a range far inside i64 first"
            )]
            let logical = value.clamp(-1e12, 1e12) as i64;
            logical
        } else {
            0
        }
    }
}

/// Where each item sits in logical pixels, disabled ones parked to the right of the desktop,
/// and the fit that shows all of them inside `bounds`.
fn placements(items: &[Item], bounds: Bounds) -> (Vec<Rect>, Fit) {
    let enabled: Vec<Rect> = items.iter().filter(|i| i.enabled).map(|i| i.rect).collect();
    let span = |rects: &[Rect]| -> Option<(i64, i64, i64, i64)> {
        rects.iter().fold(None, |acc, r| {
            let (l, t) = (i64::from(r.x), i64::from(r.y));
            let (rr, b) = (l + i64::from(r.width), t + i64::from(r.height));
            Some(match acc {
                None => (l, t, rr, b),
                Some((al, at, ar, ab)) => (al.min(l), at.min(t), ar.max(rr), ab.max(b)),
            })
        })
    };
    let desktop = span(&enabled).unwrap_or((0, 0, 0, 0));
    let gap = ((desktop.2 - desktop.0).max(desktop.3 - desktop.1) / 10).max(200);
    let mut parked_y = desktop.1;
    let parked_x = if enabled.is_empty() {
        0
    } else {
        desktop.2 + gap
    };
    let rects: Vec<Rect> = items
        .iter()
        .map(|item| {
            if item.enabled {
                item.rect
            } else {
                let rect = item.rect.at(clamp_i32(parked_x), clamp_i32(parked_y));
                parked_y += i64::from(item.rect.height) + gap;
                rect
            }
        })
        .collect();
    let (left, top, right, bottom) = span(&rects).unwrap_or((0, 0, 1, 1));
    #[expect(
        clippy::cast_precision_loss,
        reason = "desktop extents are far below f32's exact integer range"
    )]
    let (width, height) = ((right - left).max(1) as f32, (bottom - top).max(1) as f32);
    let room = (
        (bounds.width - 2.0 * PADDING).max(1.0),
        (bounds.height - 2.0 * PADDING).max(1.0),
    );
    let scale = (room.0 / width).min(room.1 / height);
    let fit = Fit {
        scale,
        origin: (
            bounds.x + (bounds.width - width * scale) / 2.0,
            bounds.y + (bounds.height - height * scale) / 2.0,
        ),
        min: (left, top),
    };
    (rects, fit)
}

fn clamp_i32(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(if value < 0 { i32::MIN } else { i32::MAX })
}

/// A drag in progress, kept across rebuilds.
#[derive(Default)]
struct DragState(Option<Drag>);

struct Drag {
    item: usize,
    press: (f32, f32),
    origin: Rect,
    fit: Fit,
    moved: bool,
    current: Rect,
}

impl<M> Arrangement<M> {
    /// The item under `(x, y)`, the selected and enabled ones first as they paint on top.
    fn hit(&self, rects: &[Rect], fit: &Fit, x: f32, y: f32) -> Option<usize> {
        self.paint_order()
            .into_iter()
            .rev()
            .find(|&index| fit.bounds(rects[index]).contains(x, y))
    }

    /// Item indices bottom to top: disabled, then enabled, then the selected one.
    fn paint_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.items.len()).collect();
        order.sort_by_key(|&i| (self.items[i].enabled, i == self.selected));
        order
    }
}

impl<M: 'static> Widget<M> for Arrangement<M> {
    fn measure(&mut self, _: &mut LayoutCx<'_>, available: Size) -> Size {
        let width = if available.width.is_finite() {
            available.width
        } else {
            480.0
        };
        Size::new(width, self.height)
    }

    fn flex(&self, axis: Axis) -> f32 {
        if axis == Axis::Horizontal { 1.0 } else { 0.0 }
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        let theme = cx.theme();
        let drag = cx.state::<DragState>().and_then(|state| state.0.as_ref());
        let (mut rects, mut fit) = placements(&self.items, bounds);
        if let Some(drag) = drag {
            fit = drag.fit;
            if let Some(rect) = rects.get_mut(drag.item) {
                *rect = drag.current;
            }
        }
        let dragged = drag.filter(|d| d.moved).map(|d| d.item);
        cx.scene().push_clip(bounds);
        for index in self.paint_order() {
            let (Some(item), Some(place), Some(lift_slot)) = (
                self.items.get(index),
                PLACE_SLOTS.get(index),
                LIFT_SLOTS.get(index),
            ) else {
                continue;
            };
            // Animate relative to the canvas, so scrolling or moving the canvas doesn't move
            // the outputs inside it.
            let target = fit.bounds(rects[index]);
            let target = Bounds::new(
                target.x - bounds.x,
                target.y - bounds.y,
                target.width,
                target.height,
            );
            let motion = if dragged == Some(index) {
                Transition::Instant
            } else {
                MOTION
            };
            let shown = cx.animate(place, target, &motion);
            let moves = dragged == Some(index) || shown != target;
            let shown = Bounds::new(
                shown.x + bounds.x,
                shown.y + bounds.y,
                shown.width,
                shown.height,
            );
            let lift = cx.animate(
                lift_slot,
                f32::from(u8::from(index == self.selected)),
                &MOTION,
            );
            let lift = lift.clamp(0.0, 1.0);
            paint_item(cx, *item, shown, lift, theme.accent, moves);
        }
        cx.scene().pop_clip();
        if cx.focus_visible() {
            focus_ring(cx.scene(), bounds, theme);
        }
    }

    fn event(&mut self, cx: &mut EventCx<'_, M>, event: &Event) -> Status {
        match event {
            Event::PointerPressed {
                x,
                y,
                button: PointerButton::Left,
                ..
            } => {
                cx.request_focus();
                cx.capture_drag();
                let (rects, fit) = placements(&self.items, cx.bounds());
                let Some(index) = self.hit(&rects, &fit, *x, *y) else {
                    return Status::Handled;
                };
                if index != self.selected
                    && let Some(on_select) = &self.on_select
                {
                    cx.emit(on_select(index));
                }
                if self.items[index].enabled && self.on_move.is_some() {
                    cx.state_mut::<DragState>().0 = Some(Drag {
                        item: index,
                        press: (*x, *y),
                        origin: rects[index],
                        fit,
                        moved: false,
                        current: rects[index],
                    });
                }
                cx.request_paint();
                Status::Handled
            }
            Event::PointerMoved { x, y } => {
                let others: Vec<Rect> = self
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| item.enabled)
                    .map(|(index, item)| (index, item.rect))
                    .filter(|(index, _)| {
                        cx.state::<DragState>()
                            .and_then(|s| s.0.as_ref())
                            .is_none_or(|d| d.item != *index)
                    })
                    .map(|(_, rect)| rect)
                    .collect();
                let Some(drag) = cx.state_mut::<DragState>().0.as_mut() else {
                    return Status::Ignored;
                };
                let (dx, dy) = (x - drag.press.0, y - drag.press.1);
                drag.moved |= dx.hypot(dy) >= DRAG_SLOP;
                if drag.moved {
                    let moved = drag.origin.at(
                        clamp_i32(i64::from(drag.origin.x) + drag.fit.logical(dx)),
                        clamp_i32(i64::from(drag.origin.y) + drag.fit.logical(dy)),
                    );
                    drag.current = layout::snap(moved, &others, drag.fit.logical(SNAP));
                }
                cx.request_paint();
                Status::Handled
            }
            Event::PointerReleased {
                button: PointerButton::Left,
                ..
            } => {
                if let Some(drag) = cx.state_mut::<DragState>().0.take()
                    && drag.moved
                    && let Some(on_move) = &self.on_move
                {
                    cx.emit(on_move(drag.item, [drag.current.x, drag.current.y]));
                }
                cx.request_paint();
                Status::Handled
            }
            Event::PointerCancelled => {
                cx.state_mut::<DragState>().0 = None;
                cx.request_paint();
                Status::Handled
            }
            Event::Key(key) if key.pressed => {
                let step = match key.key {
                    Key::ArrowLeft => (-1, 0),
                    Key::ArrowRight => (1, 0),
                    Key::ArrowUp => (0, -1),
                    Key::ArrowDown => (0, 1),
                    _ => return Status::Ignored,
                };
                match &self.on_arrow {
                    Some(on_arrow) => {
                        cx.emit(on_arrow(step.0, step.1));
                        Status::Handled
                    }
                    None => Status::Ignored,
                }
            }
            _ => Status::Ignored,
        }
    }

    fn interactive(&self) -> bool {
        self.on_select.is_some()
    }

    fn focusable(&self) -> bool {
        self.on_select.is_some()
    }

    fn kind(&self) -> &'static str {
        "arrangement"
    }
}

/// Paints one output at `shown`, lifted by `lift` from 0 to 1. `moves` tells whether it is on its
/// way somewhere.
fn paint_item(
    cx: &mut PaintCx<'_>,
    item: Item,
    shown: Bounds,
    lift: f32,
    accent: Rgba,
    moves: bool,
) {
    let theme = cx.theme();
    let white = rgba(0xffff_ffff);
    let (fill, number_color) = if item.enabled {
        let rest = lerp(accent, theme.card_fill, 0.3);
        (lerp(rest, lerp(accent, white, 0.12), lift), theme.on_accent)
    } else {
        (Rgba::TRANSPARENT, theme.text_muted)
    };
    // A small gap between neighbours keeps touching outputs apart.
    let body = Bounds::new(
        shown.x + 1.0,
        shown.y + 1.0,
        (shown.width - 2.0).max(1.0),
        (shown.height - 2.0).max(1.0),
    );
    let scene = cx.scene();
    let mut quad = Quad::filled(body, fill).rounded(RADIUS);
    if !item.enabled {
        quad = quad.border(1.5, lerp(theme.text_muted, theme.text_primary, lift));
    } else if lift > 0.0 {
        quad = quad.border(2.0, theme.text_primary.with_alpha_scaled(lift));
    }
    scene.gliding(moves, |scene| {
        if lift > 0.0 && item.enabled {
            scene.shadow(Shadow {
                bounds: body,
                corner_radius: RADIUS,
                blur: 14.0 * lift,
                color: rgba(0x0000_0070).with_alpha_scaled(lift),
                hollow: true,
            });
        }
        scene.quad(quad);
    });
    let size = (body.height * 0.42).clamp(11.0, 44.0);
    let label = item.number.to_string();
    let (scene, text) = cx.scene_and_text();
    let shaped = text.shape(&label, size, FontWeight::SEMIBOLD, scene.scale());
    if shaped.width() < body.width - 4.0 && shaped.height() < body.height {
        scene.push_clip(body);
        scene.text(
            &shaped,
            body.x + (body.width - shaped.width()) / 2.0,
            body.y + (body.height - shaped.height()) / 2.0,
            number_color,
        );
        scene.pop_clip();
    }
}

/// Alpha scaling for colours, as the toolkit's private helper does.
trait AlphaScaled {
    fn with_alpha_scaled(self, level: f32) -> Self;
}

impl AlphaScaled for Rgba {
    fn with_alpha_scaled(mut self, level: f32) -> Self {
        self.alpha *= level.clamp(0.0, 1.0);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(number: usize, rect: Rect, enabled: bool) -> Item {
        Item {
            number,
            rect,
            enabled,
        }
    }

    #[test]
    fn the_fit_keeps_every_output_inside_the_canvas() {
        let items = [
            item(1, Rect::new(-2560, 0, 2560, 1440), true),
            item(2, Rect::new(0, 0, 1920, 1080), true),
            item(3, Rect::new(5000, 5000, 1280, 1024), false),
        ];
        let canvas = Bounds::new(10.0, 20.0, 500.0, 220.0);
        let (rects, fit) = placements(&items, canvas);
        assert_eq!(rects[2].x, 1920 + 448, "parked right of the desktop");
        assert_eq!(rects[2].y, 0);
        for rect in &rects {
            let shown = fit.bounds(*rect);
            assert!(shown.x >= canvas.x + PADDING - 0.5, "{shown:?}");
            assert!(shown.right() <= canvas.right() - PADDING + 0.5, "{shown:?}");
            assert!(shown.y >= canvas.y + PADDING - 0.5, "{shown:?}");
            assert!(
                shown.bottom() <= canvas.bottom() - PADDING + 0.5,
                "{shown:?}"
            );
        }
        assert_eq!(fit.logical(SNAP * fit.scale), 12);
    }

    #[test]
    fn hits_prefer_the_selected_output() {
        let items = vec![
            item(1, Rect::new(0, 0, 1920, 1080), true),
            item(2, Rect::new(1920, 0, 1920, 1080), true),
        ];
        let canvas = Bounds::new(0.0, 0.0, 400.0, 200.0);
        let widget = arrangement::<()>(items, 1, 200.0);
        let (rects, fit) = placements(&widget.items, canvas);
        let second = fit.bounds(rects[1]);
        let center = (
            second.x + second.width / 2.0,
            second.y + second.height / 2.0,
        );
        assert_eq!(widget.hit(&rects, &fit, center.0, center.1), Some(1));
        assert_eq!(widget.hit(&rects, &fit, 1.0, 1.0), None);
    }

    #[test]
    fn an_empty_canvas_has_a_finite_fit() {
        let (rects, fit) = placements(&[], Bounds::new(0.0, 0.0, 0.0, 0.0));
        assert_eq!(rects, []);
        assert!(fit.scale.is_finite() && fit.scale > 0.0);
    }
}
