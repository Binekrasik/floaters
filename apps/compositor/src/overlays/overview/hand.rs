//! A card or workspace taken from its place: carried by a pointer or finger, and flying back when it
//! is let go where nothing takes it.
use crate::{
    animation::{Glide, VisualRect},
    config::schema::Animations,
};
use floaters_core::{OutputId, WindowId, WorkspaceId};
use smithay::utils::{Logical, Point};
use std::time::{Duration, Instant};

/// How long a card takes to shrink into the hand, before `animations.duration_scale`.
const LIFT_DURATION: Duration = Duration::from_millis(150);
/// How long a card takes to fly back to its place, before the same scale.
const RETURN_DURATION: Duration = Duration::from_millis(250);
/// How long the button for a new workspace takes to turn into one, before the same scale.
const MORPH_DURATION: Duration = Duration::from_millis(200);

/// Moves and scales everything on a card, a miniature or the plane together.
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
    pub(super) fn carrying(from: Point<f64, Logical>, to: Point<f64, Logical>, scale: f64) -> Self {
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

/// What a hand took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Carried {
    /// The card of this window.
    Window(WindowId),
    /// The miniature of this workspace.
    Workspace(WorkspaceId),
    /// A workspace that is created where it is dropped.
    NewWorkspace,
}

/// The card or workspace being carried, called the card here.
#[derive(Clone, Copy, Debug)]
pub(super) struct Hand {
    pub(super) carried: Carried,
    /// The output it was taken from.
    pub(super) output: OutputId,
    /// Where on the card it is held, as shares of the card's size.
    grip: (f64, f64),
    at: Point<f64, Logical>,
    /// Size in the hand relative to the card.
    scale: f64,
    /// How far the card shrank to that size, from 0 to 1.
    lift: Glide,
    /// How far the card is from its place on the way to `at`, from 0 to 1.
    reach: Glide,
    /// How far the button has turned into a new workspace, from 0 to 1.
    shape: Glide,
    held: bool,
}
impl Hand {
    /// Takes `carried` from `output`, where it is now at `frame`, by the point `at`.
    pub(super) fn take(
        carried: Carried,
        output: OutputId,
        frame: VisualRect,
        at: Point<f64, Logical>,
        scale: f64,
        settings: &Animations,
        now: Instant,
    ) -> Self {
        let mut lift = Glide::at(0.0);
        lift.glide(1.0, LIFT_DURATION, settings, now);
        let mut shape = Glide::at(1.0);
        if carried == Carried::NewWorkspace {
            shape.set(0.0);
            shape.glide(1.0, MORPH_DURATION, settings, now);
        }
        Self {
            carried,
            output,
            grip: ((at.x - frame.x) / frame.w, (at.y - frame.y) / frame.h),
            at,
            scale,
            lift,
            reach: Glide::at(1.0),
            shape,
            held: true,
        }
    }
    pub(super) fn carry(&mut self, to: Point<f64, Logical>) {
        if self.held {
            self.at = to;
        }
    }
    /// The workspace in it, unless that is still to be created.
    pub(super) fn workspace(&self) -> Option<WorkspaceId> {
        match self.carried {
            Carried::Workspace(id) => Some(id),
            Carried::Window(_) | Carried::NewWorkspace => None,
        }
    }
    /// Lets the card fly back to its place. A new workspace turns back into the button.
    pub(super) fn let_go(&mut self, settings: &Animations, now: Instant) {
        self.held = false;
        self.lift.glide(0.0, RETURN_DURATION, settings, now);
        self.reach.glide(0.0, RETURN_DURATION, settings, now);
        if self.carried == Carried::NewWorkspace {
            self.shape.glide(0.0, RETURN_DURATION, settings, now);
        }
    }
    pub(super) fn is_held(&self) -> bool {
        self.held
    }
    pub(super) fn is_gliding(&self, now: Instant) -> bool {
        self.lift.is_gliding(now) || self.reach.is_gliding(now) || self.shape.is_gliding(now)
    }
    /// How far the card is from its place, from 0 to 1.
    pub(super) fn reach(&self, now: Instant) -> f64 {
        self.reach.sample(now)
    }
    /// How far the button has turned into a new workspace, from 0 to 1.
    pub(super) fn shape(&self, now: Instant) -> f64 {
        self.shape.sample(now)
    }
    /// How far the card has turned into what is carried, from 0 to 1.
    pub(super) fn lift(&self, now: Instant) -> f64 {
        self.lift.sample(now)
    }
    /// Where the card is, whose place is `frame`.
    pub(super) fn pose(&self, frame: VisualRect, now: Instant) -> Pose {
        let held = Point::<f64, Logical>::from((
            frame.x + frame.w * self.grip.0,
            frame.y + frame.h * self.grip.1,
        ));
        let reach = self.reach(now);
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

    const FRAME: VisualRect = VisualRect {
        x: 100.0,
        y: 50.0,
        w: 400.0,
        h: 200.0,
        opacity: 1.0,
    };

    #[test]
    fn a_carried_card_stays_under_the_finger_and_flies_back() {
        let settings = Animations::default();
        let start = Instant::now();
        let mut hand = Hand::take(
            Carried::Workspace(WorkspaceId(1)),
            OutputId(1),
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
    fn a_new_workspace_grows_from_the_button_and_keeps_its_shape_once_it_exists() {
        let settings = Animations::default();
        let start = Instant::now();
        let at = (200.0, 100.0).into();
        let new = Carried::NewWorkspace;
        let mut refused = Hand::take(new, OutputId(1), FRAME, at, 0.9, &settings, start);
        assert_eq!(refused.shape(start), 0.0);
        let carried = start + MORPH_DURATION;
        assert_eq!(refused.shape(carried), 1.0);
        let mut accepted = refused;
        refused.let_go(&settings, carried);
        assert_eq!(refused.shape(carried + RETURN_DURATION), 0.0);
        accepted.carried = Carried::Workspace(WorkspaceId(7));
        accepted.let_go(&settings, carried);
        assert_eq!(accepted.shape(carried + RETURN_DURATION), 1.0);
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
