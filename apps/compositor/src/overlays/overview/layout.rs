//! Where the overview puts window cards and the workspace strip on one output. Pure geometry in
//! desktop coordinates, shared by drawing and hit testing.
use super::circle;
use crate::animation::VisualRect;
use floaters_core::Rect;
use smithay::utils::{Logical, Point};

/// Space around the cards that fit in view.
const MARGIN: f64 = 32.0;
/// Space between a card's edge and what it holds.
const CARD_PADDING: f64 = 6.0;
/// Height of a card's icon, title and close button.
pub(super) const HEADER_HEIGHT: f64 = 32.0;
/// Share of the output's width that the preview of a card takes at most.
const WIDEST_PREVIEW: f64 = 0.42;
/// Share that it takes at least, of the width of a 16:9 output that fits in this one. More cards than
/// fit like that reach out of view.
const NARROWEST_PREVIEW: f64 = 0.14;
/// Fewer cards are side by side, where the view has the most space.
const FEWEST_IN_CIRCLE: u32 = 4;

/// Height of the workspace miniatures as a share of the output's, and its limits.
const MINIATURE_SHARE: f64 = 0.13;
const MINIATURE_HEIGHTS: (f64, f64) = (56.0, 160.0);
const STRIP_PADDING: f64 = 14.0;
/// Space between miniatures.
const GAP: f64 = 16.0;
/// Height of the strip that stays in view while it is tucked away: its edge and the tops of the
/// miniatures.
const PEEK: f64 = 22.0;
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

/// The plane that the cards of one workspace lie on. Where it is seen as it is, neither moved nor
/// zoomed, its coordinates are those of the desktop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Plane {
    /// The part of the output above the strip that cards show in, without the margins.
    pub(super) area: VisualRect,
    /// The middle of that part, around which the cards are laid out, the last used one first.
    pub(super) middle: Point<f64, Logical>,
    /// The rectangle around all cards.
    pub(super) content: VisualRect,
    /// Width and height of a card.
    pub(super) card: (f64, f64),
}

/// The size of a card whose preview is `width` wide and shaped like the output.
fn card_around(width: f64, aspect: f64) -> (f64, f64) {
    let around = 2.0 * CARD_PADDING;
    (
        width + around,
        (width / aspect).max(1.0) + around + HEADER_HEIGHT,
    )
}

/// The rectangle around cards of the size `card` with these middles.
fn around(places: &[(f64, f64)], card: (f64, f64)) -> VisualRect {
    let ends = |part: fn(&(f64, f64)) -> f64| {
        places
            .iter()
            .map(part)
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), at| {
                (low.min(at), high.max(at))
            })
    };
    let ((left, right), (top, bottom)) = (ends(|place| place.0), ends(|place| place.1));
    rect(
        left - card.0 / 2.0,
        top - card.1 / 2.0,
        right - left + card.0,
        bottom - top + card.1,
    )
}

/// Slots for `count` windows of `output`, and the plane they are on. The cards form a circle with
/// slightly uneven space between them. They are as large as all fit above the workspace strip, and reach out
/// of view where they would get too small for that.
pub(super) fn plane(output: Rect, count: usize) -> (Vec<Slot>, Plane) {
    let output = VisualRect::from(output);
    let area = rect(
        output.x + MARGIN,
        output.y + MARGIN,
        output.w - 2.0 * MARGIN,
        output.h - Strip::new(output).height - 2.0 * MARGIN,
    );
    let middle = Point::from((area.x + area.w / 2.0, area.y + area.h / 2.0));
    let aspect = output.w / output.h;
    let count = u32::try_from(count).unwrap_or(0);
    if count == 0 {
        let nothing = Plane {
            area,
            middle,
            content: rect(middle.x, middle.y, 1.0, 1.0),
            card: (area.w, area.h),
        };
        return (Vec::new(), nothing);
    }
    let stretch = if count < FEWEST_IN_CIRCLE {
        (area.w / area.h).powi(2)
    } else {
        1.0
    };
    let arranged = |width: f64| {
        let card = card_around(width, aspect);
        let places = circle::places(count, card, stretch);
        let content = around(&places, card);
        (places, content, card)
    };
    let fits = |content: VisualRect| content.w <= area.w && content.h <= area.h;
    let (mut width, mut widest) = (
        (output.w.min(output.h * 16.0 / 9.0) * NARROWEST_PREVIEW).max(1.0),
        (output.w * WIDEST_PREVIEW).max(1.0),
    );
    let (mut places, mut content, mut card) = arranged(width);
    // Without this the middle one is in the middle, so that more cards don't move it.
    let mut shift = (0.0, 0.0);
    if fits(content) {
        while widest - width > 1.0 {
            let between = f64::midpoint(width, widest);
            let larger = arranged(between);
            if fits(larger.1) {
                width = between;
                (places, content, card) = larger;
            } else {
                widest = between;
            }
        }
        shift = (content.x + content.w / 2.0, content.y + content.h / 2.0);
    }
    let origin = (middle.x - shift.0, middle.y - shift.1);
    let slots = places
        .iter()
        .map(|(x, y)| {
            let frame = rect(
                origin.0 + x - card.0 / 2.0,
                origin.1 + y - card.1 / 2.0,
                card.0,
                card.1,
            );
            Slot {
                frame,
                preview: rect(
                    frame.x + CARD_PADDING,
                    frame.y + CARD_PADDING + HEADER_HEIGHT,
                    width,
                    width / aspect,
                ),
            }
        })
        .collect();
    let plane = Plane {
        area,
        middle,
        content: VisualRect {
            x: origin.0 + content.x,
            y: origin.1 + content.y,
            ..content
        },
        card,
    };
    (slots, plane)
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
    /// How much of the strip stays in view while it is tucked away, as a share of its height.
    pub(super) fn peek(&self) -> f64 {
        PEEK / self.height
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
            for count in [1, 2, 3, 4, 5, 8] {
                let slots = plane(output, count).0;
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
    fn many_cards_stay_legible_and_reach_out_of_view_around_the_first() {
        for size in [(1920, 1080), (1080, 1920), (3440, 1440)] {
            let output = output(size.0, size.1);
            for count in [60, 500, 1000] {
                let (slots, plane) = plane(output, count);
                assert_eq!(slots.len(), count);
                let width = f64::from(size.0).min(f64::from(size.1) * 16.0 / 9.0);
                assert!(slots[0].preview.w >= width * NARROWEST_PREVIEW - 1e-6);
                assert!(slots.iter().all(|slot| inside(slot.frame, plane.content)));
                assert!(plane.content.w > plane.area.w || plane.content.h > plane.area.h);
                let shape = plane.content.w / plane.content.h;
                assert!((0.75..1.35).contains(&shape), "{count} form a circle");
                let first = slots[0].frame;
                assert!((first.x + first.w / 2.0 - plane.middle.x).abs() < 1e-6);
                assert!((first.y + first.h / 2.0 - plane.middle.y).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn few_cards_use_the_width_and_more_go_around_the_first() {
        let output = output(1920, 1080);
        let slots = plane(output, 2).0;
        assert!((slots[0].frame.x - slots[1].frame.x).abs() > slots[0].frame.w);
        let slots = plane(output, 8).0;
        let middle = |slot: &Slot| {
            let frame = slot.frame;
            (frame.x + frame.w / 2.0, frame.y + frame.h / 2.0)
        };
        let first = middle(&slots[0]);
        for (right, below) in [(false, false), (false, true), (true, false), (true, true)] {
            assert!(
                slots[1..]
                    .iter()
                    .map(middle)
                    .any(|(x, y)| { (x > first.0) == right && (y > first.1) == below })
            );
        }
    }

    #[test]
    fn no_windows_need_no_slots_and_tiny_outputs_stay_valid() {
        assert_eq!(plane(output(1920, 1080), 0).0.len(), 0);
        for slot in plane(output(16, 9), 40).0 {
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
