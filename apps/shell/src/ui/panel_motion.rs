//! The glide of a popup's panel to another place and size, for window previews and the sound popups.
//!
//! A layer surface can't be moved in step with its contents, so for the length of the glide the
//! surface covers the panel's old and new places and the shell draws the panel moving inside it.
//! The owner keeps the [`PanelMotion`] beside the popup's placement, repaints while it
//! [`is_moving`](PanelMotion::is_moving), and adopts [`PanelMotion::settled`] after [`DURATION`].
use crate::ui::layout::PopupSurface;
use std::time::{Duration, Instant};
use thornyui::{Rect, anim::Easing};

/// How long the panel takes.
pub(crate) const DURATION: Duration = Duration::from_millis(200);
/// Starts at speed and settles gently.
const EASING: Easing = Easing::cubic_bezier(0.2, 0.0, 0.0, 1.0);

/// A panel on its way to a new place.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PanelMotion {
    /// The panel as drawn when the glide began, local to the surface covering both places.
    from: Rect,
    started: Instant,
    /// The surface and panel once the glide ends.
    pub(crate) settled: PopupSurface,
}

impl PanelMotion {
    /// Starts a glide to `settled` from a popup at `placement` whose panel is drawn at `drawn`,
    /// which lies elsewhere when it is already gliding. Also returns the placement for the length
    /// of the glide: the surface covering both places, with the panel where it is going.
    pub(crate) fn start(
        placement: PopupSurface,
        drawn: Rect,
        settled: PopupSurface,
        now: Instant,
    ) -> (Self, PopupSurface) {
        let surface = union_rect(placement.surface, settled.surface);
        let within = |panel, from| offset_rect(offset_rect(panel, from, true), surface, false);
        let motion = Self {
            from: within(drawn, placement.surface),
            started: now,
            settled,
        };
        let panel = within(settled.panel, settled.surface);
        (motion, PopupSurface { surface, panel })
    }

    /// Whether the panel is still moving at `now`.
    pub(crate) fn is_moving(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) < DURATION
    }

    /// The panel as drawn at `now` on its way to `target`, the panel of the glide's placement.
    pub(crate) fn panel_at(&self, target: Rect, now: Instant) -> Rect {
        lerp_rect(self.from, target, self.progress(now))
    }

    /// How far the panel has come at `now`, from 0 to 1.
    pub(crate) fn progress(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started);
        EASING.apply((elapsed.as_secs_f32() / DURATION.as_secs_f32()).min(1.0))
    }
}

/// `rect` moved from `surface`-local into output coordinates, or back when `outward` is false.
fn offset_rect(rect: Rect, surface: Rect, outward: bool) -> Rect {
    if outward {
        Rect::new(
            surface.x + rect.x,
            surface.y + rect.y,
            rect.width,
            rect.height,
        )
    } else {
        Rect::new(
            rect.x.saturating_sub(surface.x),
            rect.y.saturating_sub(surface.y),
            rect.width,
            rect.height,
        )
    }
}

/// The smallest rectangle holding both `a` and `b`.
fn union_rect(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(
        x,
        y,
        a.right().max(b.right()) - x,
        a.bottom().max(b.bottom()) - y,
    )
}

/// The rectangle a fraction `t` of the way from `from` to `to`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the result lies between two rectangles of on-screen u32 coordinates"
)]
fn lerp_rect(from: Rect, to: Rect, t: f32) -> Rect {
    let mix = |a: u32, b: u32| (a as f32 + (b as f32 - a as f32) * t).round().max(0.0) as u32;
    Rect::new(
        mix(from.x, to.x),
        mix(from.y, to.y),
        mix(from.width, to.width),
        mix(from.height, to.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panel_glides_between_its_places_and_turns_around_where_it_is() {
        let place = |x| PopupSurface {
            surface: Rect::new(x, 100, 260, 90),
            panel: Rect::new(20, 12, 220, 44),
        };
        let start = Instant::now();
        let on_screen =
            |placement: PopupSurface, panel| offset_rect(panel, placement.surface, true);
        let (motion, placement) = PanelMotion::start(place(50), place(50).panel, place(90), start);
        assert_eq!(placement.surface, Rect::new(50, 100, 300, 90));
        let at = |after| on_screen(placement, motion.panel_at(placement.panel, start + after));
        assert_eq!(at(Duration::ZERO), Rect::new(70, 112, 220, 44));
        assert_eq!(at(DURATION), Rect::new(110, 112, 220, 44));
        assert!(motion.is_moving(start) && !motion.is_moving(start + DURATION));

        let turn = start + DURATION / 4;
        let drawn = motion.panel_at(placement.panel, turn);
        assert!((71..110).contains(&on_screen(placement, drawn).x));
        let (back, covering) = PanelMotion::start(placement, drawn, place(50), turn);
        assert_eq!(
            on_screen(covering, back.panel_at(covering.panel, turn)),
            on_screen(placement, drawn),
            "no jump"
        );
        let end = back.panel_at(covering.panel, turn + DURATION);
        assert_eq!(on_screen(covering, end), Rect::new(70, 112, 220, 44));
    }
}
