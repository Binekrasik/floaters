//! Where the overview puts window cards and the workspace strip on one output. Pure geometry in
//! desktop coordinates, shared by drawing and hit testing.
use crate::animation::VisualRect;
use floaters_core::Rect;
use smithay::utils::{Logical, Point};

/// Space around the cards and between them.
const MARGIN: f64 = 32.0;
const GAP: f64 = 16.0;
/// Space between a card's edge and what it holds.
const CARD_PADDING: f64 = 6.0;
/// Height of a card's icon, title and close button.
pub(super) const HEADER_HEIGHT: f64 = 32.0;
/// Share of the output's width that the preview of a card takes at most.
const WIDEST_PREVIEW: f64 = 0.42;

/// Height of the workspace miniatures as a share of the output's, and its limits.
const MINIATURE_SHARE: f64 = 0.13;
const MINIATURE_HEIGHTS: (f64, f64) = (56.0, 160.0);
const STRIP_PADDING: f64 = 14.0;
/// Height of the name below a miniature.
pub(super) const LABEL_HEIGHT: f64 = 24.0;

/// Whether `point` lies in `rect`.
pub(super) fn contains(rect: VisualRect, point: Point<f64, Logical>) -> bool {
    point.x >= rect.x && point.y >= rect.y && point.x < rect.x + rect.w && point.y < rect.y + rect.h
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> VisualRect {
    VisualRect {
        x,
        y,
        w: w.max(1.0),
        h: h.max(1.0),
        opacity: 1.0,
    }
}

/// `from` moved `progress` of the way to `to`.
pub(crate) fn between(from: VisualRect, to: VisualRect, progress: f64) -> VisualRect {
    let mix = |from: f64, to: f64| from + (to - from) * progress;
    #[expect(clippy::cast_possible_truncation, reason = "opacities are f32")]
    let opacity = mix(f64::from(from.opacity), f64::from(to.opacity)) as f32;
    VisualRect {
        x: mix(from.x, to.x),
        y: mix(from.y, to.y),
        w: mix(from.w, to.w),
        h: mix(from.h, to.h),
        opacity,
    }
}

/// The largest rectangle shaped like `source` that is centred in `cell`, never enlarged.
pub(crate) fn fit(source: VisualRect, cell: VisualRect) -> VisualRect {
    let scale = (cell.w / source.w).min(cell.h / source.h).min(1.0);
    let (w, h) = (source.w * scale, source.h * scale);
    rect(
        cell.x + (cell.w - w) / 2.0,
        cell.y + (cell.h - h) / 2.0,
        w,
        h,
    )
}

/// The place of one window in the overview.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Slot {
    /// The whole card.
    pub(super) frame: VisualRect,
    /// Where the window itself is fitted.
    pub(super) preview: VisualRect,
}
impl Slot {
    /// The slot `progress` of the way to `next`.
    pub(super) fn toward(self, next: Self, progress: f64) -> Self {
        Self {
            frame: between(self.frame, next.frame, progress),
            preview: between(self.preview, next.preview, progress),
        }
    }
    /// The row with the window's icon, title and close button.
    pub(super) fn header(self) -> VisualRect {
        rect(
            self.frame.x + CARD_PADDING,
            self.frame.y + CARD_PADDING,
            self.frame.w - 2.0 * CARD_PADDING,
            HEADER_HEIGHT,
        )
    }
    pub(super) fn close(self) -> VisualRect {
        let header = self.header();
        rect(
            header.x + header.w - HEADER_HEIGHT,
            header.y,
            HEADER_HEIGHT,
            HEADER_HEIGHT,
        )
    }
}

/// How `count` cards of one size are arranged.
#[derive(Clone, Copy, Debug)]
struct Grid {
    columns: u32,
    rows: u32,
    preview_width: f64,
}

/// Slots for `count` windows of `output`, above its workspace strip, as large as they all fit.
/// Rows fill from the left, and a last row that isn't full is centred.
pub(super) fn window_slots(output: Rect, count: usize) -> Vec<Slot> {
    let Ok(count) = u32::try_from(count) else {
        return Vec::new();
    };
    let output = VisualRect::from(output);
    let area = rect(
        output.x + MARGIN,
        output.y + MARGIN,
        output.w - 2.0 * MARGIN,
        output.h - Strip::new(output).height - 2.0 * MARGIN,
    );
    let aspect = output.w / output.h;
    let around = 2.0 * CARD_PADDING;
    let grid = (1..=count)
        .map(|columns| {
            let rows = count.div_ceil(columns);
            let share = |length: f64, parts: u32| {
                (length - GAP * f64::from(parts - 1)) / f64::from(parts) - around
            };
            let preview_width = share(area.w, columns)
                .min((share(area.h, rows) - HEADER_HEIGHT) * aspect)
                .min(output.w * WIDEST_PREVIEW);
            Grid {
                columns,
                rows,
                preview_width,
            }
        })
        .max_by(|a, b| a.preview_width.total_cmp(&b.preview_width));
    let Some(grid) = grid else {
        return Vec::new();
    };
    let preview = (
        grid.preview_width.max(1.0),
        (grid.preview_width / aspect).max(1.0),
    );
    let card = (preview.0 + around, preview.1 + around + HEADER_HEIGHT);
    let span = |size: f64, parts: u32| size * f64::from(parts) + GAP * f64::from(parts - 1);
    let top = area.y + (area.h - span(card.1, grid.rows)) / 2.0;
    (0..count)
        .map(|index| {
            let (row, column) = (index / grid.columns, index % grid.columns);
            let in_row = (count - row * grid.columns).min(grid.columns);
            let left = area.x + (area.w - span(card.0, in_row)) / 2.0;
            let x = left + f64::from(column) * (card.0 + GAP);
            let y = top + f64::from(row) * (card.1 + GAP);
            Slot {
                frame: rect(x, y, card.0, card.1),
                preview: rect(
                    x + CARD_PADDING,
                    y + CARD_PADDING + HEADER_HEIGHT,
                    preview.0,
                    preview.1,
                ),
            }
        })
        .collect()
}

/// The workspace strip along the bottom of an output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Strip {
    output: VisualRect,
    pub(super) height: f64,
    /// Size of a workspace's miniature, shaped like the output.
    pub(super) miniature: (f64, f64),
}
impl Strip {
    pub(super) fn new(output: VisualRect) -> Self {
        let height = (output.h * MINIATURE_SHARE)
            .clamp(MINIATURE_HEIGHTS.0, MINIATURE_HEIGHTS.1)
            .min(output.h / 3.0);
        Self {
            output,
            height: STRIP_PADDING + height + LABEL_HEIGHT + STRIP_PADDING / 2.0,
            miniature: ((height * output.w / output.h).max(1.0), height.max(1.0)),
        }
    }
    /// The whole strip once it is `progress` of the way up from below the output.
    pub(super) fn area(&self, progress: f64) -> VisualRect {
        rect(
            self.output.x,
            self.output.y + self.output.h - self.height * progress,
            self.output.w,
            self.height,
        )
    }
    /// The miniature whose left edge is `x` pixels from the output's while the strip is
    /// `progress` of the way up.
    pub(super) fn card(&self, x: f64, progress: f64) -> VisualRect {
        rect(
            self.output.x + x,
            self.area(progress).y + STRIP_PADDING,
            self.miniature.0,
            self.miniature.1,
        )
    }
    /// The button for a new workspace, as [`Self::card`].
    pub(super) fn button(&self, x: f64, progress: f64) -> VisualRect {
        VisualRect {
            w: self.button_width(),
            ..self.card(x, progress)
        }
    }
    pub(super) fn button_width(&self) -> f64 {
        self.miniature.1.min(self.miniature.0)
    }
    /// Left edges of `slots` miniatures and then the button, relative to the output's, before
    /// scrolling. The button is where it belongs beside `workspaces` miniatures, which are centred
    /// with it while they fit, and the slots end there.
    pub(super) fn places(&self, workspaces: usize, slots: usize) -> (Vec<f64>, f64) {
        let along = |count: usize| {
            (self.miniature.0 + GAP) * f64::from(u32::try_from(count).unwrap_or(u32::MAX))
        };
        let start = ((self.output.w - self.length(workspaces)) / 2.0).max(MARGIN);
        let button = start + along(workspaces);
        let places = (0..slots)
            .map(|slot| button - along(slots - slot))
            .collect();
        (places, button)
    }
    fn length(&self, workspaces: usize) -> f64 {
        let count = f64::from(u32::try_from(workspaces).unwrap_or(u32::MAX));
        count * (self.miniature.0 + GAP) + self.button_width()
    }
    /// The scroll position that shows a row from its start at `first`; zero while that fits, and
    /// negative otherwise.
    pub(super) fn scroll_start(first: f64) -> f64 {
        (first - MARGIN).min(0.0)
    }
    /// How far the strip scrolls until its end shows; zero while everything fits.
    pub(super) fn scroll_limit(&self, workspaces: usize) -> f64 {
        (self.length(workspaces) + 2.0 * MARGIN - self.output.w).max(0.0)
    }
    /// The scroll position that centres the miniature at `place`, within the limits.
    pub(super) fn scroll_to(&self, place: f64, workspaces: usize) -> f64 {
        (place + (self.miniature.0 - self.output.w) / 2.0).clamp(0.0, self.scroll_limit(workspaces))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(width: u32, height: u32) -> Rect {
        Rect::new(100, -50, width, height).unwrap()
    }
    fn inside(inner: VisualRect, outer: VisualRect) -> bool {
        const ROUNDING: f64 = 1e-6;
        inner.x >= outer.x - ROUNDING
            && inner.y >= outer.y - ROUNDING
            && inner.x + inner.w <= outer.x + outer.w + ROUNDING
            && inner.y + inner.h <= outer.y + outer.h + ROUNDING
    }
    fn overlap(a: VisualRect, b: VisualRect) -> bool {
        a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
    }

    #[test]
    fn cards_fit_above_the_strip_without_overlapping() {
        for size in [(1920, 1080), (1080, 1920), (1280, 720), (3440, 1440)] {
            let output = output(size.0, size.1);
            let strip = Strip::new(output.into()).area(1.0);
            for count in [1, 2, 3, 5, 8, 13, 30] {
                let slots = window_slots(output, count);
                assert_eq!(slots.len(), count);
                for (index, slot) in slots.iter().enumerate() {
                    assert!(inside(slot.frame, output.into()), "{size:?} {count}");
                    assert!(inside(slot.preview, slot.frame));
                    assert!(inside(slot.header(), slot.frame));
                    assert!(inside(slot.close(), slot.header()));
                    assert!(!overlap(slot.header(), slot.preview));
                    assert!(!overlap(slot.frame, strip));
                    assert!(
                        slots[index + 1..]
                            .iter()
                            .all(|other| !overlap(slot.frame, other.frame))
                    );
                }
            }
        }
    }

    #[test]
    fn no_windows_need_no_slots_and_tiny_outputs_stay_valid() {
        assert_eq!(window_slots(output(1920, 1080), 0).len(), 0);
        for slot in window_slots(output(16, 9), 40) {
            assert!(slot.preview.w >= 1.0 && slot.preview.h >= 1.0);
        }
    }

    #[test]
    fn windows_keep_their_shape_and_are_never_enlarged() {
        let cell = rect(0.0, 0.0, 400.0, 300.0);
        let wide = fit(rect(5.0, 5.0, 1600.0, 400.0), cell);
        assert_eq!((wide.w, wide.h), (400.0, 100.0));
        assert_eq!((wide.x, wide.y), (0.0, 100.0));
        let small = fit(rect(5.0, 5.0, 100.0, 80.0), cell);
        assert_eq!((small.w, small.h), (100.0, 80.0));
    }

    #[test]
    fn a_short_strip_is_centred_and_a_long_one_scrolls_to_its_button() {
        let area = VisualRect::from(output(1920, 1080));
        let strip = Strip::new(area);
        let (places, button) = strip.places(2, 2);
        let left = places[0];
        let right = area.w - (button + strip.button_width());
        assert!((left - right).abs() < 1e-6);
        assert_eq!(strip.scroll_limit(2), 0.0);

        let (places, button) = strip.places(30, 30);
        let limit = strip.scroll_limit(30);
        assert!(limit > 0.0);
        let end = strip.button(button - limit, 1.0);
        assert!(inside(end, strip.area(1.0)));
        assert_eq!(strip.scroll_to(places[0], 30), 0.0);
        assert_eq!(strip.scroll_to(places[29], 30), limit);
        let middle = strip.card(places[15] - strip.scroll_to(places[15], 30), 1.0);
        assert!((middle.x + middle.w / 2.0 - (area.x + area.w / 2.0)).abs() < 1e-6);
    }

    #[test]
    fn the_button_stays_while_workspaces_make_room() {
        let strip = Strip::new(output(1920, 1080).into());
        for count in [1, 3, 30] {
            let (rest, button) = strip.places(count, count);
            let (closed, same) = strip.places(count, count - 1);
            assert_eq!((closed.as_slice(), same), (&rest[1..], button));
            let (open, same) = strip.places(count, count + 1);
            assert_eq!((&open[1..], same), (rest.as_slice(), button));
            let first = strip.card(open[0] - Strip::scroll_start(open[0]), 1.0);
            assert!(inside(first, strip.area(1.0)));
        }
    }

    #[test]
    fn a_closed_strip_is_below_the_output() {
        let area = VisualRect::from(output(1920, 1080));
        assert_eq!(Strip::new(area).area(0.0).y, area.y + area.h);
    }
}
