//! Short scripted movements and the tracks they are built from.
use super::{EXIT_LIFT, timing};
use crate::ui::layout::BarDensity;
use std::time::{Duration, Instant};
use thornyui::{
    anim::{Curve, Direction as AnimDirection, Easing, Iterations, Keyframes},
    geometry::coordinate,
};

/// Seconds an arc takes to rise `height` logical pixels from rest, or to fall them. Under gravity
/// that grows with the square root of the height, so small hops stay quick and tall ones hang.
pub(super) fn flight(height: f32) -> f32 {
    0.085 * height.abs().max(1.0).sqrt()
}

/// How much an icon squashes as it lands from a fall of `height`.
pub(super) fn landing_give(height: f32) -> f32 {
    (0.009 * height.abs()).min(0.05)
}

pub(super) fn pending_wave(elapsed: Duration) -> f32 {
    let wave = Keyframes::new(Duration::from_millis(900))
        .at(0.0, 0.0_f32)
        .at(1.0, 1.0_f32)
        .easing(Easing::InOut(Curve::Sine))
        .iterations(Iterations::Infinite)
        .direction(AnimDirection::Alternate);
    wave.sample(elapsed)
}

/// How far each motion travels at one bar density, in logical pixels.
#[derive(Clone, Copy, Debug)]
pub(super) struct Depth {
    /// From an icon's place to just below the bar's bottom edge.
    pub(super) below: f32,
    /// How far the entrance rises above the icon's place.
    pub(super) peak: f32,
    pub(super) launch_hop: f32,
    pub(super) open_hop: f32,
    pub(super) restore_hop: f32,
    pub(super) minimize_nod: f32,
    pub(super) close_nod: f32,
}

impl Depth {
    pub(super) fn for_density(density: BarDensity) -> Self {
        let below = coordinate(density.height() + density.app_icon()) / 2.0;
        match density {
            BarDensity::Regular => Self {
                below,
                peak: 5.0,
                launch_hop: 3.0,
                open_hop: 3.0,
                restore_hop: 3.0,
                minimize_nod: 3.0,
                close_nod: 2.5,
            },
            BarDensity::Compact => Self {
                below,
                peak: 4.0,
                launch_hop: 2.5,
                open_hop: 2.5,
                restore_hop: 2.5,
                minimize_nod: 2.5,
                close_nod: 2.0,
            },
        }
    }
}

/// Where an icon is and how it is shaped, relative to its place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Pose {
    pub(super) y: f32,
    pub(super) scale_x: f32,
    pub(super) scale_y: f32,
    pub(super) opacity: f32,
}

impl Pose {
    pub(super) const REST: Self = Self {
        y: 0.0,
        scale_x: 1.0,
        scale_y: 1.0,
        opacity: 1.0,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GestureKind {
    Entrance,
    Exit,
    /// An in-place reaction to a window change.
    React,
}

/// Builds one gesture track from keyframes placed in seconds. A keyframe past the track's
/// length lands on its end, so no timing constant can leave a track unfinished.
struct Track {
    length: f32,
    frames: Keyframes<f32>,
}

impl Track {
    fn new(length: f32, delay: Duration) -> Self {
        Self {
            length,
            frames: Keyframes::new(Duration::from_secs_f32(length)).delay(delay),
        }
    }

    /// `value` at `seconds`, moving on to the next keyframe along `easing`.
    fn eased(self, seconds: f32, value: f32, easing: Easing) -> Self {
        let at = self.fraction(seconds);
        Self {
            length: self.length,
            frames: self.frames.at_eased(at, value, easing),
        }
    }

    fn at(self, seconds: f32, value: f32) -> Self {
        let at = self.fraction(seconds);
        Self {
            length: self.length,
            frames: self.frames.at(at, value),
        }
    }

    /// Where `seconds` falls along the track, from 0 to 1.
    fn fraction(&self, seconds: f32) -> f32 {
        if self.length > 0.0 {
            (seconds / self.length).clamp(0.0, 1.0)
        } else {
            1.0
        }
    }

    /// Holds `value` from `seconds` to the end.
    fn hold(self, seconds: f32, value: f32) -> Keyframes<f32> {
        let length = self.length;
        self.at(seconds, value).at(length, value).frames
    }
}

/// The scale track of a landing: unchanged until `land`, then a squash by `give` (or a stretch
/// on the other axis for a negative one) that recovers by the end.
fn landing_scale(from: f32, length: f32, land: f32, give: f32, delay: Duration) -> Keyframes<f32> {
    Track::new(length, delay)
        .eased(0.0, from, Easing::InOut(Curve::Sine))
        .eased(land, 1.0, Easing::Out(Curve::Quad))
        .eased(
            land + timing::SQUASH,
            1.0 - give,
            Easing::InOut(Curve::Sine),
        )
        .hold(length, 1.0)
}

/// A keyframed motion of an icon: its offset, squash and opacity over time.
#[derive(Clone, Debug)]
pub(super) struct Gesture {
    pub(super) kind: GestureKind,
    pub(super) start: Instant,
    y: Keyframes<f32>,
    scale_x: Keyframes<f32>,
    scale_y: Keyframes<f32>,
    opacity: Keyframes<f32>,
}

impl Gesture {
    /// The entrance from `from`, usually below the bar, after `delay`: a rise that slows into
    /// its peak, a hang, a fall onto the icon's place and a soft landing.
    pub(super) fn entrance(from: Pose, depth: Depth, delay: Duration, now: Instant) -> Self {
        use timing::{FADE, LANDING, RISE};
        let land = RISE + flight(depth.peak);
        let end = land + LANDING;
        let give = landing_give(depth.peak);
        Self {
            kind: GestureKind::Entrance,
            start: now,
            y: Track::new(end, delay)
                .eased(0.0, from.y, Easing::Out(Curve::Cubic))
                .eased(RISE, -depth.peak, Easing::In(Curve::Quad))
                .hold(land, 0.0),
            scale_y: landing_scale(from.scale_y, end, land, give, delay),
            scale_x: landing_scale(from.scale_x, end, land, -give * 0.5, delay),
            opacity: Track::new(end, delay)
                .eased(0.0, from.opacity, Easing::Out(Curve::Quad))
                .hold(FADE, 1.0),
        }
    }

    /// The exit from `from`: a small lift, then a fall out through the bar's bottom edge.
    pub(super) fn exit(from: Pose, depth: Depth, now: Instant) -> Self {
        use timing::DROP;
        let lift_height = depth.peak * EXIT_LIFT;
        let lift = flight(lift_height);
        let end = lift + DROP;
        let shrink = |from: f32| {
            Track::new(end, Duration::ZERO)
                .eased(0.0, from, Easing::Out(Curve::Quad))
                .eased(lift, 1.0, Easing::In(Curve::Quad))
                .hold(end, 0.88)
        };
        Self {
            kind: GestureKind::Exit,
            start: now,
            y: Track::new(end, Duration::ZERO)
                .eased(0.0, from.y, Easing::Out(Curve::Quad))
                .eased(lift, from.y - lift_height, Easing::In(Curve::Quad))
                .hold(end, depth.below),
            scale_x: shrink(from.scale_x),
            scale_y: shrink(from.scale_y),
            opacity: Track::new(end, Duration::ZERO)
                .at(0.0, from.opacity)
                .eased(lift, from.opacity, Easing::In(Curve::Quad))
                .hold(end, 0.0),
        }
    }

    /// A hop of `height` from `from`: up to the peak, a hang, down and a soft landing.
    pub(super) fn hop(from: Pose, height: f32, now: Instant) -> Self {
        let rise = flight(from.y + height);
        let land = rise + flight(height);
        let end = land + timing::LANDING;
        let give = landing_give(height);
        Self {
            kind: GestureKind::React,
            start: now,
            y: Track::new(end, Duration::ZERO)
                .eased(0.0, from.y, Easing::Out(Curve::Quad))
                .eased(rise, -height, Easing::In(Curve::Quad))
                .hold(land, 0.0),
            scale_y: landing_scale(from.scale_y, end, land, give, Duration::ZERO),
            scale_x: landing_scale(from.scale_x, end, land, -give * 0.5, Duration::ZERO),
            opacity: Track::new(end, Duration::ZERO)
                .eased(0.0, from.opacity, Easing::Out(Curve::Quad))
                .hold(0.1, 1.0),
        }
    }

    /// A nod of `depth` from `from`: a quick dip, squashing a little, and an unhurried return.
    pub(super) fn nod(from: Pose, depth: f32, now: Instant) -> Self {
        use timing::{NOD_DOWN, NOD_UP};
        let end = NOD_DOWN + NOD_UP;
        let squash = 1.0 - 0.012 * depth;
        let scale = |from: f32, low: f32| {
            Track::new(end, Duration::ZERO)
                .eased(0.0, from, Easing::Out(Curve::Quad))
                .eased(NOD_DOWN, low, Easing::InOut(Curve::Sine))
                .hold(end, 1.0)
        };
        Self {
            kind: GestureKind::React,
            start: now,
            y: Track::new(end, Duration::ZERO)
                .eased(0.0, from.y, Easing::Out(Curve::Quad))
                .eased(NOD_DOWN, depth, Easing::InOut(Curve::Sine))
                .hold(end, 0.0),
            scale_y: scale(from.scale_y, squash),
            scale_x: scale(from.scale_x, 2.0 - squash),
            opacity: Track::new(end, Duration::ZERO)
                .eased(0.0, from.opacity, Easing::Out(Curve::Quad))
                .hold(0.1, 1.0),
        }
    }

    /// A swell by `amount` from `from`, or a shrink for a negative one, and back.
    pub(super) fn swell(from: Pose, amount: f32, now: Instant) -> Self {
        use timing::{SWELL_BACK, SWELL_OUT};
        let end = SWELL_OUT + SWELL_BACK;
        let scale = |from: f32| {
            Track::new(end, Duration::ZERO)
                .eased(0.0, from, Easing::Out(Curve::Cubic))
                .eased(SWELL_OUT, 1.0 + amount, Easing::InOut(Curve::Sine))
                .hold(end, 1.0)
        };
        Self {
            kind: GestureKind::React,
            start: now,
            y: Track::new(end, Duration::ZERO)
                .eased(0.0, from.y, Easing::InOut(Curve::Sine))
                .hold(SWELL_OUT, 0.0),
            scale_y: scale(from.scale_y),
            scale_x: scale(from.scale_x),
            opacity: Track::new(end, Duration::ZERO)
                .eased(0.0, from.opacity, Easing::Out(Curve::Quad))
                .hold(0.1, 1.0),
        }
    }

    pub(super) fn sample(&self, now: Instant) -> Pose {
        let elapsed = now.saturating_duration_since(self.start);
        Pose {
            y: self.y.sample(elapsed),
            scale_x: self.scale_x.sample(elapsed),
            scale_y: self.scale_y.sample(elapsed),
            opacity: self.opacity.sample(elapsed),
        }
    }

    pub(super) fn is_finished(&self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.start);
        [&self.y, &self.scale_x, &self.scale_y, &self.opacity]
            .into_iter()
            .all(|track| track.is_finished(elapsed))
    }

    /// When the gesture comes to rest, counted from its start.
    pub(super) fn length(&self) -> Duration {
        self.y.total_duration().unwrap_or_default()
    }
}
