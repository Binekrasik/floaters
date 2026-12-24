//! A card taken from its place: carried by a pointer or finger, and flying back when it is let go
//! where nothing takes it.
use crate::{
    animation::{Glide, VisualRect},
    config::schema::Animations,
};
use floaters_core::WindowId;
use smithay::utils::{Logical, Point};
use std::time::{Duration, Instant};

/// How long a card takes to shrink into the hand, before `animations.duration_scale`.
const LIFT_DURATION: Duration = Duration::from_millis(150);
/// How long a card takes to fly back to its place, before the same scale.
const RETURN_DURATION: Duration = Duration::from_millis(250);

/// Moves and scales everything on a card or miniature together.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Pose {
    scale: f64,
    x: f64,
    y: f64,
}
impl Pose {
    pub(super) const REST: Self = Self {
        scale: 1.0,
        x: 0.0,
        y: 0.0,
    };
    /// Scales by `scale` and puts what was at `from` at `to`.
    fn carrying(from: Point<f64, Logical>, to: Point<f64, Logical>, scale: f64) -> Self {
        Self {
            scale,
            x: to.x - from.x * scale,
            y: to.y - from.y * scale,
        }
    }
    /// Scales `rect` by `scale` around its centre.
    pub(super) fn about(rect: VisualRect, scale: f64) -> Self {
        let centre = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0).into();
        Self::carrying(centre, centre, scale)
    }
    /// This pose on top of `first`.
    pub(super) fn after(self, first: Self) -> Self {
        Self {
            scale: self.scale * first.scale,
            x: first.x * self.scale + self.x,
            y: first.y * self.scale + self.y,
        }
    }
    pub(super) fn shifted(self, x: f64) -> Self {
        Self {
            x: self.x + x,
            ..self
        }
    }
    pub(super) fn scale(self) -> f64 {
        self.scale
    }
    pub(super) fn apply(self, rect: VisualRect) -> VisualRect {
        VisualRect {
            x: rect.x * self.scale + self.x,
            y: rect.y * self.scale + self.y,
            w: rect.w * self.scale,
            h: rect.h * self.scale,
            opacity: rect.opacity,
        }
    }
}

/// The card being carried.
#[derive(Clone, Copy, Debug)]
pub(super) struct Hand {
    pub(super) window: WindowId,
    /// Where on the card it is held, as shares of the card's size.
    grip: (f64, f64),
    at: Point<f64, Logical>,
    /// Size in the hand relative to the card.
    scale: f64,
    /// How far the card shrank to that size, from 0 to 1.
    lift: Glide,
    /// How far the card is from its place on the way to `at`, from 0 to 1.
    reach: Glide,
    held: bool,
}
impl Hand {
    /// Takes the card of `window`, now at `frame`, by the point `at`.
    pub(super) fn take(
        window: WindowId,
        frame: VisualRect,
        at: Point<f64, Logical>,
        scale: f64,
        settings: &Animations,
        now: Instant,
    ) -> Self {
        let mut lift = Glide::at(0.0);
        lift.glide(1.0, LIFT_DURATION, settings, now);
        Self {
            window,
            grip: ((at.x - frame.x) / frame.w, (at.y - frame.y) / frame.h),
            at,
            scale,
            lift,
            reach: Glide::at(1.0),
            held: true,
        }
    }
    pub(super) fn carry(&mut self, to: Point<f64, Logical>) {
        if self.held {
            self.at = to;
        }
    }
    /// Lets the card fly back to its place.
    pub(super) fn let_go(&mut self, settings: &Animations, now: Instant) {
        self.held = false;
        self.lift.glide(0.0, RETURN_DURATION, settings, now);
        self.reach.glide(0.0, RETURN_DURATION, settings, now);
    }
    pub(super) fn is_held(&self) -> bool {
        self.held
    }
    pub(super) fn is_gliding(&self, now: Instant) -> bool {
        self.lift.is_gliding(now) || self.reach.is_gliding(now)
    }
    /// How far the card has turned into the bare window that is carried, from 0 to 1.
    pub(super) fn lift(&self, now: Instant) -> f64 {
        self.lift.sample(now)
    }
    /// Where the card is, whose place is `frame`.
    pub(super) fn pose(&self, frame: VisualRect, now: Instant) -> Pose {
        let held = Point::<f64, Logical>::from((
            frame.x + frame.w * self.grip.0,
            frame.y + frame.h * self.grip.1,
        ));
        let reach = self.reach.sample(now);
        let to = (
            held.x + (self.at.x - held.x) * reach,
            held.y + (self.at.y - held.y) * reach,
        );
        Pose::carrying(held, to.into(), 1.0 + (self.scale - 1.0) * self.lift(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_core::{OutputId, Rect, WindowManager};

    const FRAME: VisualRect = VisualRect {
        x: 100.0,
        y: 50.0,
        w: 400.0,
        h: 200.0,
        opacity: 1.0,
    };

    fn window() -> WindowId {
        let mut policy = WindowManager::new(1);
        let area = Rect::new(0, 0, 800, 600).unwrap();
        policy.add_output(OutputId(1), area).unwrap();
        policy
            .create_window(OutputId(1), policy.workspace(), area)
            .unwrap()
    }

    #[test]
    fn a_carried_card_stays_under_the_finger_and_flies_back() {
        let settings = Animations::default();
        let start = Instant::now();
        let mut hand = Hand::take(
            window(),
            FRAME,
            (200.0, 100.0).into(),
            0.25,
            &settings,
            start,
        );
        assert_eq!(hand.pose(FRAME, start), Pose::REST, "it doesn't jump");
        hand.carry((620.0, 480.0).into());
        for time in [start, start + LIFT_DURATION / 2, start + LIFT_DURATION] {
            // The point it is held by is a quarter from the card's left and top edges.
            let card = hand.pose(FRAME, time).apply(FRAME);
            assert!((card.x + card.w / 4.0 - 620.0).abs() < 1e-9);
            assert!((card.y + card.h / 4.0 - 480.0).abs() < 1e-9);
        }
        let carried = start + LIFT_DURATION;
        assert!((hand.pose(FRAME, carried).scale() - 0.25).abs() < 1e-9);

        let seen = hand.pose(FRAME, carried);
        hand.let_go(&settings, carried);
        assert_eq!(hand.pose(FRAME, carried), seen);
        hand.carry((0.0, 0.0).into());
        assert_eq!(hand.pose(FRAME, carried), seen, "nothing holds it any more");
        let back = hand.pose(FRAME, carried + RETURN_DURATION).apply(FRAME);
        assert!((back.x - FRAME.x).abs() < 1e-9 && (back.w - FRAME.w).abs() < 1e-9);
        assert!(!hand.is_gliding(carried + RETURN_DURATION));
    }

    #[test]
    fn poses_combine_in_order() {
        let push = Pose::about(FRAME, 0.96);
        let carry = Pose::carrying((100.0, 50.0).into(), (0.0, 0.0).into(), 0.5);
        let one_by_one = carry.apply(push.apply(FRAME));
        let together = carry.after(push).apply(FRAME);
        assert!((one_by_one.x - together.x).abs() < 1e-9);
        assert!((one_by_one.y - together.y).abs() < 1e-9);
        assert!((one_by_one.w - together.w).abs() < 1e-9);
    }
}
