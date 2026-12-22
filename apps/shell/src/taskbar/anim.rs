//! Taskbar button and indicator animations driven by snapshot diffs and pointer state.
//!
//! Animated values interpolate purely for rendering in [`taskbar::paint`](super::paint); hit
//! testing, accessibility trees and compositor minimize targets continue to use the discrete
//! [`BarLayout`] rectangles.
//!
//! # Motion
//!
//! Icons move along arcs timed as under gravity: a rise slows into its peak, hangs there for a
//! moment and falls back faster, and the icon gives a little as it touches down instead of
//! bouncing. Each motion is one keyframed [`Gesture`], and a new one starts from wherever the
//! last one has got to.
//!
//! A button that appears rises in from below the bar's bottom edge, hangs above its place and
//! settles into it. Its running indicator grows only after the landing. The buttons beside it
//! make room first, so the rise starts a beat after they begin to move.
//!
//! A button that goes lifts a little and falls out through the bar's bottom edge, and its
//! neighbours close the gap once it has gone.
//!
//! Window changes play a small gesture on a placed button: launching and new windows hop,
//! minimizing nods down, restoring hops, maximizing swells and restoring from maximized
//! shrinks.
//!
//! Holding any pointer button on a control shrinks its icon about the icon's own centre, and the
//! release brings it back on a nearly critically damped spring. The press is a scale apart from the
//! gestures' poses and never moves anything, so it combines with whichever gesture is playing.
use super::BarHit;
use crate::{
    model::groups::{GroupKey, TaskGroup},
    ui::layout::{BarDensity, BarLayout},
};
use floaters_ipc::Snapshot;
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};
use thornyui::{
    Rgba, Theme,
    anim::{
        Animated, Curve, Direction as AnimDirection, Easing, Iterations, Keyframes, Spring,
        Transition,
    },
    geometry::coordinate,
};

/// Neighbours sliding aside or together: soft and critically damped, so a row of buttons
/// glides into place without wobbling.
const SLIDE: Spring = Spring::from_response(0.4, 1.0);
/// How long an arriving button waits for its neighbours to make room before it rises.
const ENTRANCE_DELAY: Duration = Duration::from_millis(70);
/// How long neighbours wait before closing the gap a departing button leaves.
const CLOSE_GAP_DELAY: Duration = Duration::from_millis(100);
const HOVER_IN: Transition =
    Transition::timed(Duration::from_millis(100), Easing::Out(Curve::Cubic));
const HOVER_OUT: Transition =
    Transition::timed(Duration::from_millis(160), Easing::Out(Curve::Cubic));
const SELECTED_TRANSITION: Transition =
    Transition::timed(Duration::from_millis(160), Easing::STANDARD);
const PRESS_DOWN: Transition =
    Transition::timed(Duration::from_millis(110), Easing::Out(Curve::Cubic));
/// The release: nearly critically damped, so the icon grows back without lingering.
const PRESS_UP: Transition = Transition::spring(Spring::from_response(0.36, 0.82));
/// How much a fully pressed icon shrinks.
const PRESS_SHRINK: f32 = 0.2;
/// How much a fully pressed chrome mark shrinks.
const MARK_PRESS_SHRINK: f32 = 0.2;
/// How high Start's mark hops when Start opens, as a share of an opening window's hop.
const START_HOP: f32 = 0.75;
/// How high an exiting icon lifts before it falls, as a share of the entrance's peak.
const EXIT_LIFT: f32 = 0.4;
/// How much an icon swells when its window maximizes.
const MAXIMIZE_SWELL: f32 = 0.08;
/// How much an icon shrinks when its window leaves maximized.
const UNMAXIMIZE_SHRINK: f32 = 0.06;
const PILL_SPRING: Spring = Spring::from_response(0.34, 0.9);
const PILL_COLOR_TRANSITION: Transition =
    Transition::timed(Duration::from_millis(160), Easing::STANDARD);
const MAX_EXITING: usize = 16;

/// The timing of gestures in seconds.
mod timing {
    /// How long a landing lasts from touchdown: the squash and then its recovery.
    pub(super) const LANDING: f32 = SQUASH + SETTLE;
    /// The entrance's rise from below the bar to its peak.
    pub(super) const RISE: f32 = 0.16;
    /// How long the squash takes to recover, after it is deepest.
    pub(super) const SETTLE: f32 = 0.12;
    /// How long after touchdown the squash is deepest.
    pub(super) const SQUASH: f32 = 0.2;
    /// How long an entering icon takes to fade in as it clears the bar's edge.
    pub(super) const FADE: f32 = 0.16;
    /// The exit's fall from its small lift to below the bar.
    pub(super) const DROP: f32 = 0.16;
    /// A nod's dip, and its slower way back.
    pub(super) const NOD_DOWN: f32 = 0.15;
    pub(super) const NOD_UP: f32 = 0.16;
    /// A swell's growth, and its slower way back.
    pub(super) const SWELL_OUT: f32 = 0.12;
    pub(super) const SWELL_BACK: f32 = 0.17;
}

/// Seconds an arc takes to rise `height` logical pixels from rest, or to fall them. Under gravity
/// that grows with the square root of the height, so small hops stay quick and tall ones hang.
fn flight(height: f32) -> f32 {
    0.085 * height.abs().max(1.0).sqrt()
}

/// How much an icon squashes as it lands from a fall of `height`.
fn landing_give(height: f32) -> f32 {
    (0.009 * height.abs()).min(0.05)
}

fn pending_wave(elapsed: Duration) -> f32 {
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
struct Depth {
    /// From an icon's place to just below the bar's bottom edge.
    below: f32,
    /// How far the entrance rises above the icon's place.
    peak: f32,
    launch_hop: f32,
    open_hop: f32,
    restore_hop: f32,
    minimize_nod: f32,
    close_nod: f32,
}

impl Depth {
    fn for_density(density: BarDensity) -> Self {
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
struct Pose {
    y: f32,
    scale_x: f32,
    scale_y: f32,
    opacity: f32,
}

impl Pose {
    const REST: Self = Self {
        y: 0.0,
        scale_x: 1.0,
        scale_y: 1.0,
        opacity: 1.0,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GestureKind {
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
struct Gesture {
    kind: GestureKind,
    start: Instant,
    y: Keyframes<f32>,
    scale_x: Keyframes<f32>,
    scale_y: Keyframes<f32>,
    opacity: Keyframes<f32>,
}

impl Gesture {
    /// The entrance from `from`, usually below the bar, after `delay`: a rise that slows into
    /// its peak, a hang, a fall onto the icon's place and a soft landing.
    fn entrance(from: Pose, depth: Depth, delay: Duration, now: Instant) -> Self {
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
    fn exit(from: Pose, depth: Depth, now: Instant) -> Self {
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
    fn hop(from: Pose, height: f32, now: Instant) -> Self {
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
    fn nod(from: Pose, depth: f32, now: Instant) -> Self {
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
    fn swell(from: Pose, amount: f32, now: Instant) -> Self {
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

    fn sample(&self, now: Instant) -> Pose {
        let elapsed = now.saturating_duration_since(self.start);
        Pose {
            y: self.y.sample(elapsed),
            scale_x: self.scale_x.sample(elapsed),
            scale_y: self.scale_y.sample(elapsed),
            opacity: self.opacity.sample(elapsed),
        }
    }

    fn is_finished(&self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.start);
        [&self.y, &self.scale_x, &self.scale_y, &self.opacity]
            .into_iter()
            .all(|track| track.is_finished(elapsed))
    }

    /// When the gesture comes to rest, counted from its start.
    fn length(&self) -> Duration {
        self.y.total_duration().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowState {
    minimized: bool,
    maximized: bool,
}

/// Sampled animation state for one application button on the taskbar.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AppVisual {
    pub(crate) x: f32,
    /// How far the icon sits below its place; negative is above.
    pub(crate) y_offset: f32,
    /// The icon's width and height as fractions of its size, before the press.
    pub(crate) scale_x: f32,
    pub(crate) scale_y: f32,
    /// How much of its size a press leaves the icon, about the icon's centre.
    pub(crate) press_scale: f32,
    pub(crate) opacity: f32,
    pub(crate) hover: f32,
    pub(crate) press: f32,
    pub(crate) selected: f32,
    pub(crate) pill_width: f32,
    pub(crate) pill_color: Rgba,
    pub(crate) multi_alpha: f32,
}

/// Sampled animation state for a non-application chrome button.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ChromeVisual {
    pub(crate) hover: f32,
    pub(crate) press: f32,
    pub(crate) selected: f32,
    /// The mark's size as a fraction of its own, before the press.
    pub(crate) mark_scale: f32,
    /// How much of its size a press leaves the mark, about the mark's centre.
    pub(crate) press_scale: f32,
    /// How far the mark sits below its place; negative is above.
    pub(crate) mark_y: f32,
}

/// Snapshot of a departing application button still on its way out.
pub(crate) struct ExitingSlot<'a> {
    pub(crate) icon: &'a str,
    pub(crate) slot_width: u32,
    pub(crate) visual: AppVisual,
}

/// Inputs to [`TaskbarAnim::sync`].
#[derive(Clone, Copy)]
pub(crate) struct SyncInput<'a> {
    pub(crate) groups: &'a [TaskGroup],
    pub(crate) bar: &'a BarLayout,
    pub(crate) snapshot: &'a Snapshot,
    pub(crate) theme: &'a Theme,
    pub(crate) density: BarDensity,
    pub(crate) width: u32,
    pub(crate) start_open: bool,
    pub(crate) reduced_motion: bool,
    pub(crate) now: Instant,
}

/// One in-place reaction to a window change.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kick {
    /// Up by this many logical pixels and back.
    Hop(f32),
    /// Down by this many logical pixels and back.
    Nod(f32),
    /// Larger by this fraction, or smaller for a negative one, and back.
    Swell(f32),
}

#[derive(Clone, Debug)]
struct AppAnim {
    icon: String,
    x: Animated<f32>,
    hover: Animated<f32>,
    press: Animated<f32>,
    selected: Animated<f32>,
    pill_width: Animated<f32>,
    pill_color: Animated<Rgba>,
    multi_alpha: Animated<f32>,
    /// The entrance, exit or reaction in progress.
    gesture: Option<Gesture>,
    pending_since: Option<Instant>,
}

#[derive(Clone, Copy)]
struct SlotTarget<'a> {
    x: f32,
    pill_width: f32,
    pill_color: Rgba,
    selected: f32,
    multi_alpha: f32,
    /// How the button moves to `x`; `None` jumps there.
    slide: Option<&'a Transition>,
    now: Instant,
}

impl AppAnim {
    fn resting(
        icon: String,
        x: f32,
        pill_width: f32,
        pill_color: Rgba,
        selected: f32,
        multi_alpha: f32,
        pending_since: Option<Instant>,
    ) -> Self {
        Self {
            icon,
            x: Animated::new(x),
            hover: Animated::new(0.0),
            press: Animated::new(0.0),
            selected: Animated::new(selected),
            pill_width: Animated::new(pill_width),
            pill_color: Animated::new(pill_color),
            multi_alpha: Animated::new(multi_alpha),
            gesture: None,
            pending_since,
        }
    }

    /// A button arriving at `x` that rises in from below the bar.
    fn entering(icon: String, x: f32, depth: Depth, pending: bool, now: Instant) -> Self {
        let mut anim = Self::resting(
            icon,
            x,
            0.0,
            Rgba::TRANSPARENT,
            0.0,
            0.0,
            pending.then_some(now),
        );
        let below = Pose {
            y: depth.below,
            opacity: 0.0,
            ..Pose::REST
        };
        anim.gesture = Some(Gesture::entrance(below, depth, ENTRANCE_DELAY, now));
        anim
    }

    /// How long until the icon touches down, when it is rising in.
    fn landing(&self, now: Instant) -> Duration {
        self.gesture
            .as_ref()
            .filter(|gesture| gesture.kind == GestureKind::Entrance)
            .map_or(Duration::ZERO, |gesture| {
                let land = gesture
                    .length()
                    .saturating_sub(Duration::from_secs_f32(timing::LANDING));
                land.saturating_sub(now.saturating_duration_since(gesture.start))
            })
    }

    fn animate_into_slot(&mut self, target: SlotTarget<'_>) {
        let SlotTarget {
            x,
            pill_width,
            pill_color,
            selected,
            multi_alpha,
            slide,
            now,
        } = target;
        match slide {
            Some(slide) => self.x.animate_to(x, slide, now),
            None => self.x.snap(x),
        }
        // The highlight and indicator wait for a rising icon to land.
        let landing = self.landing(now);
        self.selected
            .animate_to(selected, &SELECTED_TRANSITION.delay(landing), now);
        let pill = Transition::spring(PILL_SPRING).delay(landing);
        self.pill_width.animate_to(pill_width, &pill, now);
        self.pill_color
            .animate_to(pill_color, &PILL_COLOR_TRANSITION.delay(landing), now);
        self.multi_alpha
            .animate_to(multi_alpha, &PILL_COLOR_TRANSITION.delay(landing), now);
    }

    fn snap_into_slot(&mut self, target: SlotTarget<'_>) {
        self.x.snap(target.x);
        self.gesture = None;
        self.selected.snap(target.selected);
        self.pill_width.snap(target.pill_width);
        self.pill_color.snap(target.pill_color);
        self.multi_alpha.snap(target.multi_alpha);
    }

    /// The icon's pose at `now` without the press, the starting point of a new gesture.
    fn pose(&self, now: Instant) -> Pose {
        self.gesture
            .as_ref()
            .map_or(Pose::REST, |gesture| gesture.sample(now))
    }

    fn start_exit(&mut self, depth: Depth, now: Instant) {
        self.pending_since = None;
        self.gesture = Some(Gesture::exit(self.pose(now), depth, now));
        let fade = Transition::timed(Duration::from_millis(140), Easing::Out(Curve::Cubic));
        self.hover.animate_to(0.0, &fade, now);
        self.press.animate_to(0.0, &fade, now);
        self.selected.animate_to(0.0, &fade, now);
        self.pill_width.animate_to(0.0, &fade, now);
        self.pill_color.animate_to(Rgba::TRANSPARENT, &fade, now);
        self.multi_alpha.animate_to(0.0, &fade, now);
    }

    /// Rises back in from wherever a departing icon has got to.
    fn revive(&mut self, depth: Depth, now: Instant) {
        self.gesture = Some(Gesture::entrance(
            self.pose(now),
            depth,
            Duration::ZERO,
            now,
        ));
    }

    /// Plays `kick` from the current pose. An entrance or exit in flight keeps going instead.
    fn kick(&mut self, kick: Kick, now: Instant) {
        if self
            .gesture
            .as_ref()
            .is_some_and(|gesture| gesture.kind != GestureKind::React && !gesture.is_finished(now))
        {
            return;
        }
        let from = self.pose(now);
        self.gesture = Some(match kick {
            Kick::Hop(height) => Gesture::hop(from, height, now),
            Kick::Nod(depth) => Gesture::nod(from, depth, now),
            Kick::Swell(amount) => Gesture::swell(from, amount, now),
        });
    }

    fn settle(&mut self, now: Instant) -> bool {
        let mut active = false;
        for value in [
            &mut self.x,
            &mut self.hover,
            &mut self.press,
            &mut self.selected,
            &mut self.pill_width,
            &mut self.multi_alpha,
        ] {
            active |= value.settle(now);
        }
        active |= self.pill_color.settle(now);
        if self
            .gesture
            .as_ref()
            .is_some_and(|gesture| gesture.kind != GestureKind::Exit && gesture.is_finished(now))
        {
            self.gesture = None;
        }
        active || self.gesture.is_some()
    }

    /// Advances a departing button; returns `false` once its exit gesture has finished.
    ///
    /// Unlike [`Self::settle`], an exit gesture is never cleared to `None`, because clearing it
    /// would make [`Self::pose`] fall back to [`Pose::REST`] and flash the departed icon back at
    /// full opacity while slower properties (such as `x` or a delayed pill spring) finish.
    fn settle_exit(&mut self, now: Instant) -> bool {
        let running = self
            .gesture
            .as_ref()
            .is_some_and(|gesture| gesture.kind == GestureKind::Exit && !gesture.is_finished(now));
        if !running {
            return false;
        }
        for value in [
            &mut self.x,
            &mut self.hover,
            &mut self.press,
            &mut self.selected,
            &mut self.pill_width,
            &mut self.multi_alpha,
        ] {
            value.settle(now);
        }
        self.pill_color.settle(now);
        true
    }

    fn snap(&mut self) {
        self.gesture = None;
        for value in [
            &mut self.x,
            &mut self.hover,
            &mut self.press,
            &mut self.selected,
            &mut self.pill_width,
            &mut self.multi_alpha,
        ] {
            value.snap(value.target());
        }
        self.pill_color.snap(self.pill_color.target());
    }

    fn sample(
        &self,
        has_windows: bool,
        theme: &Theme,
        density: BarDensity,
        reduced_motion: bool,
        now: Instant,
    ) -> AppVisual {
        let press = self.press.value(now).clamp(0.0, 1.0);
        let pose = self.pose(now);

        let mut pill_width = self.pill_width.value(now).max(0.0);
        let mut pill_color = self.pill_color.value(now);
        if let Some(since) = self.pending_since {
            let wave = if reduced_motion {
                0.5
            } else {
                pending_wave(now.saturating_duration_since(since))
            };
            if has_windows {
                pill_color.alpha *= 0.55 + 0.45 * wave;
            } else if self.landing(now).is_zero() {
                let min_w = coordinate(density.pill_inactive_width());
                let max_w = coordinate(density.pill_active_width()) * 0.85;
                pill_width = min_w + (max_w - min_w) * wave;
                pill_color = theme.accent;
                pill_color.alpha *= 0.45 + 0.55 * wave;
            }
        }

        AppVisual {
            x: self.x.value(now),
            y_offset: pose.y,
            scale_x: pose.scale_x.max(0.05),
            scale_y: pose.scale_y.max(0.05),
            press_scale: 1.0 - PRESS_SHRINK * press,
            opacity: pose.opacity.clamp(0.0, 1.0),
            hover: self.hover.value(now).clamp(0.0, 1.0),
            press,
            selected: self.selected.value(now).clamp(0.0, 1.0),
            pill_width,
            pill_color,
            multi_alpha: self.multi_alpha.value(now).clamp(0.0, 1.0),
        }
    }
}

struct ExitingApp {
    key: GroupKey,
    anim: AppAnim,
    slot_width: u32,
}

#[derive(Default)]
struct ChromeAnim {
    hover: Animated<f32>,
    press: Animated<f32>,
    selected: Animated<f32>,
    /// The mark's hop when the control opens something.
    hop: Option<Gesture>,
}

impl ChromeAnim {
    fn set_pointer(&mut self, hovered: bool, pressed: bool, reduced_motion: bool, now: Instant) {
        let hover_target = f32::from(u8::from(hovered));
        let press_target = f32::from(u8::from(pressed));
        if reduced_motion {
            self.hover.snap(hover_target);
            self.press.snap(press_target);
            return;
        }
        let hover = if hovered { &HOVER_IN } else { &HOVER_OUT };
        self.hover.animate_to(hover_target, hover, now);
        let press_transition = if pressed { &PRESS_DOWN } else { &PRESS_UP };
        self.press.animate_to(press_target, press_transition, now);
    }

    /// Selects or deselects the control; selecting it hops its mark by `hop`, unless `snap`.
    fn set_selected(&mut self, selected: bool, snap: bool, hop: f32, now: Instant) {
        let target = f32::from(u8::from(selected));
        if snap {
            self.selected.snap(target);
            self.hop = None;
            return;
        }
        if selected && self.selected.target() < 0.5 {
            let from = self
                .hop
                .as_ref()
                .map_or(Pose::REST, |gesture| gesture.sample(now));
            self.hop = Some(Gesture::hop(from, hop, now));
        }
        self.selected.animate_to(target, &SELECTED_TRANSITION, now);
    }

    fn settle(&mut self, now: Instant) -> bool {
        let mut active = false;
        for value in [&mut self.hover, &mut self.press, &mut self.selected] {
            active |= value.settle(now);
        }
        if self.hop.as_ref().is_some_and(|hop| hop.is_finished(now)) {
            self.hop = None;
        }
        active || self.hop.is_some()
    }

    fn snap(&mut self) {
        for value in [&mut self.hover, &mut self.press, &mut self.selected] {
            value.snap(value.target());
        }
        self.hop = None;
    }

    fn sample(&self, now: Instant) -> ChromeVisual {
        let press = self.press.value(now).clamp(0.0, 1.0);
        let hop = self
            .hop
            .as_ref()
            .map_or(Pose::REST, |gesture| gesture.sample(now));
        ChromeVisual {
            hover: self.hover.value(now).clamp(0.0, 1.0),
            press,
            selected: self.selected.value(now).clamp(0.0, 1.0),
            mark_scale: hop.scale_y,
            press_scale: 1.0 - MARK_PRESS_SHRINK * press,
            mark_y: hop.y,
        }
    }
}

/// Per-panel animation state for taskbar chrome and application buttons.
#[derive(Default)]
pub(crate) struct TaskbarAnim {
    initialized: bool,
    workspace: u8,
    width: u32,
    density: BarDensity,
    apps: HashMap<GroupKey, AppAnim>,
    exiting: Vec<ExitingApp>,
    start: ChromeAnim,
    search: ChromeAnim,
    overflow: ChromeAnim,
    desktop: ChromeAnim,
    /// The tray drawer's chevron; its selection turns it from pointing up to pointing down.
    chevron: ChromeAnim,
    /// The status area, selected while the sound panel is open.
    status: ChromeAnim,
    /// Tray icons by address, kept while they move or stay lit.
    tray: HashMap<String, ChromeAnim>,
    overflow_x: Option<Animated<f32>>,
    prev_windows: HashMap<u64, WindowState>,
    prev_group_windows: HashMap<GroupKey, usize>,
    prev_pending: HashSet<GroupKey>,
}

impl TaskbarAnim {
    /// Synchronizes animated targets and impulses with the panel's new layout and snapshot.
    pub(crate) fn sync(&mut self, input: SyncInput<'_>) {
        let SyncInput {
            groups,
            bar,
            snapshot,
            theme,
            density,
            width,
            start_open,
            reduced_motion,
            now,
        } = input;

        let curr_windows = snapshot_windows(snapshot);
        let snap_all = !self.initialized
            || width == 0
            || snapshot.workspace != self.workspace
            || density != self.density
            || reduced_motion;
        let depth = Depth::for_density(density);

        if snap_all || width != self.width {
            self.exiting.clear();
        } else {
            // Drop any exit gestures that already finished before this sync arrived, so a
            // returning group starts a fresh entrance instead of reviving a finished exit.
            self.exiting.retain_mut(|item| item.anim.settle_exit(now));
        }

        let visible_keys: HashSet<&GroupKey> = bar
            .apps
            .iter()
            .filter_map(|slot| groups.get(slot.group))
            .map(|group| &group.key)
            .collect();
        // Neighbours close a departing button's gap only once a visible button has dropped away.
        let departing = self
            .apps
            .iter()
            .any(|(key, anim)| !visible_keys.contains(key) && anim.pose(now).opacity > 0.0);
        let slide = if snap_all || width != self.width {
            None
        } else if departing {
            Some(Transition::spring(SLIDE).delay(CLOSE_GAP_DELAY))
        } else {
            Some(Transition::spring(SLIDE))
        };

        let mut next_apps = HashMap::with_capacity(bar.apps.len());
        let mut next_group_windows = HashMap::with_capacity(bar.apps.len());
        let mut next_pending = HashSet::new();

        for slot in &bar.apps {
            let Some(group) = groups.get(slot.group) else {
                continue;
            };
            next_group_windows.insert(group.key.clone(), group.windows.len());
            if group.pending {
                next_pending.insert(group.key.clone());
            }
            let anim = self.sync_group(
                group,
                slot.rect.x,
                &curr_windows,
                theme,
                density,
                slide.as_ref(),
                snap_all,
                now,
            );
            next_apps.insert(group.key.clone(), anim);
        }

        self.retire_departed(
            &next_apps,
            snap_all || width != self.width,
            depth,
            density.button_width(),
            now,
        );
        self.apps = next_apps;

        self.start
            .set_selected(start_open, snap_all, depth.open_hop * START_HOP, now);
        match bar.overflow {
            Some(rect) => {
                let target_x = coordinate(rect.x);
                match (&mut self.overflow_x, &slide) {
                    (Some(x), Some(slide)) => x.animate_to(target_x, slide, now),
                    (Some(x), None) => x.snap(target_x),
                    (None, _) => self.overflow_x = Some(Animated::new(target_x)),
                }
            }
            None => self.overflow_x = None,
        }

        self.initialized = width > 0;
        self.workspace = snapshot.workspace;
        self.width = width;
        self.density = density;
        self.prev_windows = curr_windows;
        self.prev_group_windows = next_group_windows;
        self.prev_pending = next_pending;
    }

    /// Starts the exit gesture for every previously visible group missing from `next_apps`,
    /// skipping groups that never became visible or when layout snapped.
    fn retire_departed(
        &mut self,
        next_apps: &HashMap<GroupKey, AppAnim>,
        snapped: bool,
        depth: Depth,
        slot_width: u32,
        now: Instant,
    ) {
        for (key, mut departed) in self.apps.drain() {
            if snapped || next_apps.contains_key(&key) || departed.pose(now).opacity <= 0.0 {
                continue;
            }
            departed.start_exit(depth, now);
            self.exiting.retain(|item| item.key != key);
            if self.exiting.len() >= MAX_EXITING {
                self.exiting.remove(0);
            }
            self.exiting.push(ExitingApp {
                key,
                anim: departed,
                slot_width,
            });
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reconciles one visible taskbar group with prior snapshot state"
    )]
    fn sync_group(
        &mut self,
        group: &TaskGroup,
        slot_x: u32,
        curr_windows: &HashMap<u64, WindowState>,
        theme: &Theme,
        density: BarDensity,
        slide: Option<&Transition>,
        snap_all: bool,
        now: Instant,
    ) -> AppAnim {
        let target_x = coordinate(slot_x);
        let (pill_width, pill_color) = target_pill(group, theme, density);
        let selected = f32::from(u8::from(group.focused));
        let multi_alpha = f32::from(u8::from(group.windows.len() > 1));
        let depth = Depth::for_density(density);
        let target = SlotTarget {
            x: target_x,
            pill_width,
            pill_color,
            selected,
            multi_alpha,
            slide,
            now,
        };

        if snap_all {
            let mut anim = self.apps.remove(&group.key).unwrap_or_else(|| {
                AppAnim::resting(
                    group.icon.clone(),
                    target_x,
                    pill_width,
                    pill_color,
                    selected,
                    multi_alpha,
                    None,
                )
            });
            anim.icon.clone_from(&group.icon);
            anim.pending_since = group.pending.then(|| anim.pending_since.unwrap_or(now));
            anim.snap_into_slot(target);
            return anim;
        }

        let mut anim = if let Some(mut existing) = self.apps.remove(&group.key) {
            existing.icon.clone_from(&group.icon);
            existing.pending_since = group.pending.then(|| existing.pending_since.unwrap_or(now));
            let prev_count = self.prev_group_windows.get(&group.key).copied();
            let was_pending = self.prev_pending.contains(&group.key);
            if let Some(kick) = group_kick(
                group,
                curr_windows,
                &self.prev_windows,
                prev_count,
                was_pending,
                depth,
            ) {
                existing.kick(kick, now);
            }
            existing
        } else if let Some(idx) = self.exiting.iter().position(|item| item.key == group.key) {
            let mut revived = self.exiting.swap_remove(idx).anim;
            revived.icon.clone_from(&group.icon);
            revived.pending_since = group.pending.then_some(now);
            revived.revive(depth, now);
            revived
        } else {
            AppAnim::entering(group.icon.clone(), target_x, depth, group.pending, now)
        };

        anim.animate_into_slot(target);
        anim
    }

    /// Updates hover and press animations across all taskbar controls.
    pub(crate) fn set_pointer(
        &mut self,
        hovered: Option<&BarHit>,
        pressed: Option<&BarHit>,
        reduced_motion: bool,
        now: Instant,
    ) {
        let active_press = |target: &BarHit| pressed == Some(target) && hovered == Some(target);
        self.start.set_pointer(
            hovered == Some(&BarHit::Start),
            active_press(&BarHit::Start),
            reduced_motion,
            now,
        );
        self.search.set_pointer(
            hovered == Some(&BarHit::Search),
            active_press(&BarHit::Search),
            reduced_motion,
            now,
        );
        self.overflow.set_pointer(
            hovered == Some(&BarHit::Overflow),
            active_press(&BarHit::Overflow),
            reduced_motion,
            now,
        );
        self.desktop.set_pointer(
            hovered == Some(&BarHit::ShowDesktop),
            active_press(&BarHit::ShowDesktop),
            reduced_motion,
            now,
        );
        self.chevron.set_pointer(
            hovered == Some(&BarHit::Chevron),
            active_press(&BarHit::Chevron),
            reduced_motion,
            now,
        );
        self.status.set_pointer(
            hovered == Some(&BarHit::Status),
            active_press(&BarHit::Status),
            reduced_motion,
            now,
        );
        if let Some(BarHit::Tray(address)) = hovered {
            self.tray.entry(address.clone()).or_default();
        }
        for (address, icon) in &mut self.tray {
            let target = BarHit::Tray(address.clone());
            icon.set_pointer(
                hovered == Some(&target),
                active_press(&target),
                reduced_motion,
                now,
            );
        }
        for (key, app) in &mut self.apps {
            let target = BarHit::App(key.clone());
            let is_hovered = hovered == Some(&target);
            let is_pressed = active_press(&target);
            let hover_target = f32::from(u8::from(is_hovered));
            let press_target = f32::from(u8::from(is_pressed));
            if reduced_motion {
                app.hover.snap(hover_target);
                app.press.snap(press_target);
            } else {
                let hover = if is_hovered { &HOVER_IN } else { &HOVER_OUT };
                app.hover.animate_to(hover_target, hover, now);
                let press_transition = if is_pressed { &PRESS_DOWN } else { &PRESS_UP };
                app.press.animate_to(press_target, press_transition, now);
            }
        }
    }

    /// Keeps Start's active tile animation in sync when Start opens or closes without a full
    /// snapshot refresh.
    pub(crate) fn set_start_open(&mut self, open: bool, reduced_motion: bool, now: Instant) {
        let hop = Depth::for_density(self.density).open_hop * START_HOP;
        self.start.set_selected(open, reduced_motion, hop, now);
    }

    /// Turns the chevron toward whether the tray drawer is open.
    pub(crate) fn set_drawer_open(&mut self, open: bool, reduced_motion: bool, now: Instant) {
        if (self.chevron.selected.target() > 0.5) != open {
            self.chevron.set_selected(open, reduced_motion, 0.0, now);
        }
    }

    /// Lights the status area while the sound panel is open above it.
    pub(crate) fn set_sound_open(&mut self, open: bool, reduced_motion: bool, now: Instant) {
        if (self.status.selected.target() > 0.5) != open {
            self.status.set_selected(open, reduced_motion, 0.0, now);
        }
    }

    /// Advances settled animations, drops finished departing buttons, and returns whether any
    /// animation is still active.
    pub(crate) fn settle(&mut self, now: Instant, reduced_motion: bool) -> bool {
        if reduced_motion {
            self.snap_all();
            return false;
        }
        let mut active = false;
        active |= self.start.settle(now);
        active |= self.search.settle(now);
        active |= self.overflow.settle(now);
        active |= self.desktop.settle(now);
        active |= self.chevron.settle(now);
        active |= self.status.settle(now);
        // An icon at rest and unlit needs no state; it starts from rest when lit again.
        self.tray.retain(|_, icon| {
            let moving = icon.settle(now);
            active |= moving;
            moving || icon.hover.target() > 0.0 || icon.press.target() > 0.0
        });
        if let Some(overflow_x) = &mut self.overflow_x {
            active |= overflow_x.settle(now);
        }
        for app in self.apps.values_mut() {
            active |= app.settle(now);
            if app.pending_since.is_some() {
                active = true;
            }
        }
        self.exiting.retain_mut(|item| item.anim.settle_exit(now));
        active |= !self.exiting.is_empty();
        active
    }

    /// Stops all active motion and snaps every property to its target.
    pub(crate) fn snap_all(&mut self) {
        self.exiting.clear();
        self.start.snap();
        self.search.snap();
        self.overflow.snap();
        self.desktop.snap();
        self.chevron.snap();
        self.status.snap();
        for icon in self.tray.values_mut() {
            icon.snap();
        }
        if let Some(overflow_x) = &mut self.overflow_x {
            overflow_x.snap(overflow_x.target());
        }
        for app in self.apps.values_mut() {
            app.snap();
        }
    }

    pub(crate) fn start_visual(&self, now: Instant) -> ChromeVisual {
        self.start.sample(now)
    }

    pub(crate) fn search_visual(&self, now: Instant) -> ChromeVisual {
        self.search.sample(now)
    }

    pub(crate) fn overflow_visual(&self, now: Instant) -> ChromeVisual {
        self.overflow.sample(now)
    }

    pub(crate) fn desktop_visual(&self, now: Instant) -> ChromeVisual {
        self.desktop.sample(now)
    }

    /// The chevron's highlight; its `selected` is how far it has turned toward pointing down.
    pub(crate) fn chevron_visual(&self, now: Instant) -> ChromeVisual {
        self.chevron.sample(now)
    }

    pub(crate) fn status_visual(&self, now: Instant) -> ChromeVisual {
        self.status.sample(now)
    }

    pub(crate) fn tray_visual(&self, address: &str, now: Instant) -> ChromeVisual {
        self.tray.get(address).map_or(
            ChromeVisual {
                mark_scale: 1.0,
                press_scale: 1.0,
                ..ChromeVisual::default()
            },
            |icon| icon.sample(now),
        )
    }

    pub(crate) fn overflow_x(&self, fallback: u32, now: Instant) -> f32 {
        self.overflow_x
            .as_ref()
            .map_or_else(|| coordinate(fallback), |x| x.value(now))
    }

    pub(crate) fn app_visual(
        &self,
        group: &TaskGroup,
        fallback_x: u32,
        theme: &Theme,
        density: BarDensity,
        reduced_motion: bool,
        now: Instant,
    ) -> AppVisual {
        if let Some(anim) = self.apps.get(&group.key) {
            return anim.sample(
                !group.windows.is_empty(),
                theme,
                density,
                reduced_motion,
                now,
            );
        }
        let (pill_width, pill_color) = target_pill(group, theme, density);
        AppVisual {
            x: coordinate(fallback_x),
            y_offset: 0.0,
            scale_x: 1.0,
            scale_y: 1.0,
            press_scale: 1.0,
            opacity: 1.0,
            hover: 0.0,
            press: 0.0,
            selected: f32::from(u8::from(group.focused)),
            pill_width,
            pill_color,
            multi_alpha: f32::from(u8::from(group.windows.len() > 1)),
        }
    }

    pub(crate) fn exiting_slots(
        &self,
        theme: &Theme,
        density: BarDensity,
        reduced_motion: bool,
        now: Instant,
    ) -> Vec<ExitingSlot<'_>> {
        self.exiting
            .iter()
            .map(|item| ExitingSlot {
                icon: &item.anim.icon,
                slot_width: item.slot_width,
                visual: item.anim.sample(false, theme, density, reduced_motion, now),
            })
            .collect()
    }
}

fn snapshot_windows(snapshot: &Snapshot) -> HashMap<u64, WindowState> {
    snapshot
        .windows
        .iter()
        .map(|window| {
            (
                window.id,
                WindowState {
                    minimized: window.minimized,
                    maximized: window.placement == "maximized",
                },
            )
        })
        .collect()
}

fn target_pill(group: &TaskGroup, theme: &Theme, density: BarDensity) -> (f32, Rgba) {
    if group.windows.is_empty() {
        let mut transparent = theme.running_mark;
        transparent.alpha = 0.0;
        (0.0, transparent)
    } else if group.focused {
        (coordinate(density.pill_active_width()), theme.accent)
    } else {
        (
            coordinate(density.pill_inactive_width()),
            theme.running_mark,
        )
    }
}

/// The reaction a placed group's button shows to what changed in its windows since the last
/// snapshot, if any.
fn group_kick(
    group: &TaskGroup,
    curr_windows: &HashMap<u64, WindowState>,
    prev_windows: &HashMap<u64, WindowState>,
    prev_count: Option<usize>,
    was_pending: bool,
    depth: Depth,
) -> Option<Kick> {
    let mut minimized = false;
    let mut unminimized = false;
    let mut maximized = false;
    let mut unmaximized = false;

    for win_id in &group.windows {
        let (Some(curr), Some(prev)) = (curr_windows.get(win_id), prev_windows.get(win_id)) else {
            continue;
        };
        match (prev.minimized, curr.minimized) {
            (false, true) => minimized = true,
            (true, false) => unminimized = true,
            _ if !curr.minimized && !prev.minimized => match (prev.maximized, curr.maximized) {
                (false, true) => maximized = true,
                (true, false) => unmaximized = true,
                _ => {}
            },
            _ => {}
        }
    }

    if minimized {
        Some(Kick::Nod(depth.minimize_nod))
    } else if unminimized {
        Some(Kick::Hop(depth.restore_hop))
    } else if maximized {
        Some(Kick::Swell(MAXIMIZE_SWELL))
    } else if unmaximized {
        Some(Kick::Swell(-UNMAXIMIZE_SHRINK))
    } else if group.pending && !was_pending {
        Some(Kick::Hop(depth.launch_hop))
    } else {
        let prev = prev_count?;
        match group.windows.len().cmp(&prev) {
            std::cmp::Ordering::Greater => Some(Kick::Hop(depth.open_hop)),
            std::cmp::Ordering::Less => Some(Kick::Nod(depth.close_nod)),
            std::cmp::Ordering::Equal => None,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::layout::{BarOptions, bar_layout};
    use floaters_ipc::{ShellIntegration, Window};
    use thornyui::theme::ThemeOptions;

    fn group(name: &str, windows: &[u64], focused: bool, pending: bool) -> TaskGroup {
        TaskGroup {
            key: GroupKey::AppId(name.to_owned()),
            desktop_id: Some(name.to_owned()),
            name: name.to_owned(),
            icon: name.to_owned(),
            windows: windows.to_vec(),
            pinned: false,
            focused,
            pending,
            missing_entry: false,
        }
    }

    fn snapshot(windows: &[(u64, &str, bool, &str)]) -> Snapshot {
        Snapshot {
            workspace: 0,
            animating: false,
            focused: windows.first().map(|w| w.0),
            windows: windows
                .iter()
                .map(|(id, app_id, minimized, placement)| Window {
                    id: *id,
                    title: app_id.to_string(),
                    app_id: (*app_id).to_owned(),
                    workspace: 0,
                    output: 1,
                    geometry: [0, 0, 400, 300],
                    minimized: *minimized,
                    placement: (*placement).to_owned(),
                    always_on_top: false,
                    icon_name: None,
                    icon_path: None,
                })
                .collect(),
            outputs: Vec::new(),
            layers: Vec::new(),
            switcher: None,
            next_switcher: None,
            next_switcher_reverse: None,
            keyboard: floaters_ipc::KeyboardLayouts::default(),
            shell: ShellIntegration::default(),
        }
    }

    fn sync_frame(
        anim: &mut TaskbarAnim,
        groups: &[TaskGroup],
        snap: &Snapshot,
        density: BarDensity,
        reduced_motion: bool,
        now: Instant,
    ) -> BarLayout {
        let theme = Theme::new(ThemeOptions::default());
        let bar = bar_layout(
            1280,
            groups.len(),
            BarOptions {
                density,
                ..BarOptions::default()
            },
        );
        anim.sync(SyncInput {
            groups,
            bar: &bar,
            snapshot: snap,
            theme: &theme,
            density,
            width: 1280,
            start_open: false,
            reduced_motion,
            now,
        });
        bar
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn secs(seconds: f32) -> Duration {
        Duration::from_secs_f32(seconds)
    }

    /// How long a timed transition takes, with its delay.
    fn timed(transition: &Transition) -> Duration {
        match transition {
            Transition::Timed {
                duration, delay, ..
            } => *duration + *delay,
            other => panic!("{other:?} is not timed"),
        }
    }

    /// Steps from `from` a frame at a time while `moving` says something still moves, and
    /// returns the first frame at rest.
    fn until_still(from: Instant, mut moving: impl FnMut(Instant) -> bool) -> Instant {
        let mut now = from;
        while moving(now) {
            now += ms(5);
            assert!(now - from < Duration::from_secs(10), "still moving");
        }
        now
    }

    /// One group, then a second one arriving at `t0 + 20 ms`.
    fn arrival(anim: &mut TaskbarAnim, t0: Instant) -> (Vec<TaskGroup>, BarLayout, BarLayout) {
        let g1 = vec![group("one", &[1], true, false)];
        let s1 = snapshot(&[(1, "one", false, "floating")]);
        let bar1 = sync_frame(anim, &g1, &s1, BarDensity::Regular, false, t0);
        let g2 = vec![
            group("one", &[1], false, false),
            group("two", &[2], true, false),
        ];
        let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
        let bar2 = sync_frame(anim, &g2, &s2, BarDensity::Regular, false, t0 + ms(20));
        (g2, bar1, bar2)
    }

    #[test]
    fn an_arrival_rises_in_hangs_at_its_peak_lands_softly_and_then_lights_its_indicator() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let (groups, _, bar) = arrival(&mut anim, t0);
        let t1 = t0 + ms(20);
        let x = bar.apps[1].rect.x;
        let depth = Depth::for_density(BarDensity::Regular);
        let visual = |anim: &TaskbarAnim, now: Instant| {
            anim.app_visual(&groups[1], x, &theme, BarDensity::Regular, false, now)
        };
        let at = |offset: Duration| visual(&anim, t1 + offset);
        let start = at(Duration::ZERO);
        assert!(
            (start.y_offset - depth.below).abs() < 0.01 && start.opacity <= 0.0,
            "waits below the bar: {start:?}"
        );
        let after = |seconds: f32| ENTRANCE_DELAY + secs(seconds);
        let peak = at(after(timing::RISE));
        assert!(
            (peak.y_offset + depth.peak).abs() < 0.01,
            "peaks above its place: {peak:?}"
        );
        let fall = flight(depth.peak);
        for hang in [timing::RISE * 0.75, timing::RISE + fall * 0.25] {
            let near = at(after(hang));
            assert!(
                near.y_offset < -depth.peak * 0.75,
                "hangs near the peak at {hang}: {near:?}"
            );
        }
        let land = timing::RISE + fall;
        let give = landing_give(depth.peak);
        let squash = at(after(land + timing::SQUASH));
        assert!(
            (squash.scale_y - (1.0 - give)).abs() < 1e-3
                && (squash.scale_x - (1.0 + give * 0.5)).abs() < 1e-3,
            "gives a little as it lands: {squash:?}"
        );
        assert!(
            at(after(land).saturating_sub(ms(10))).pill_width < 0.5,
            "no indicator before landing"
        );
        let mut lowest = f32::MIN;
        let rest_at = until_still(t1 + after(land), |now| {
            lowest = lowest.max(visual(&anim, now).y_offset);
            anim.settle(now, false)
        });
        assert!(lowest.abs() < 0.01, "lands without bouncing: {lowest}");
        let rest = visual(&anim, rest_at);
        assert!(
            rest.y_offset.abs() < 0.01 && (rest.scale_y - 1.0).abs() < 0.01,
            "{rest:?}"
        );
        assert!(
            (rest.pill_width - coordinate(BarDensity::Regular.pill_active_width())).abs() < 0.1
        );
    }

    #[test]
    fn neighbours_make_room_at_once_but_close_a_gap_only_after_the_drop() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let (groups, bar1, bar2) = arrival(&mut anim, t0);
        let t1 = t0 + ms(20);
        let first_x = |anim: &TaskbarAnim, now: Instant| {
            anim.app_visual(&groups[0], 0, &theme, BarDensity::Regular, false, now)
                .x
        };
        let moving = first_x(&anim, t1 + ms(16));
        assert!(
            moving < coordinate(bar1.apps[0].rect.x) && moving > coordinate(bar2.apps[0].rect.x),
            "slides aside straight away: {moving}"
        );

        let t2 = until_still(t1, |now| anim.settle(now, false));
        let g1 = vec![group("one", &[1], true, false)];
        let s1 = snapshot(&[(1, "one", false, "floating")]);
        sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t2);
        let waiting = first_x(&anim, t2 + CLOSE_GAP_DELAY.saturating_sub(ms(10)));
        assert!(
            (waiting - coordinate(bar2.apps[0].rect.x)).abs() < 0.01,
            "holds its place while the other drops: {waiting}"
        );
        assert!(first_x(&anim, t2 + CLOSE_GAP_DELAY + ms(16)) > waiting);

        let leaving = |offset: Duration| {
            anim.exiting_slots(&theme, BarDensity::Regular, false, t2 + offset)[0].visual
        };
        let depth = Depth::for_density(BarDensity::Regular);
        let lift = flight(depth.peak * EXIT_LIFT);
        assert!(leaving(secs(lift)).y_offset < 0.0, "lifts first");
        let late = leaving(secs(lift + timing::DROP * 0.85));
        assert!(
            late.y_offset > depth.below * 0.5 && late.opacity < 0.5,
            "{late:?}"
        );
        let gone = until_still(t2, |now| anim.settle(now, false));
        assert!(
            anim.exiting_slots(&theme, BarDensity::Regular, false, gone)
                .is_empty()
        );
    }

    #[test]
    fn revive_rises_a_departing_app_back_into_place() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g2 = vec![
            group("one", &[1], false, false),
            group("two", &[2], true, false),
        ];
        let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
        sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t0);

        let t1 = t0 + ms(20);
        let g1 = vec![group("one", &[1], true, false)];
        let s1 = snapshot(&[(1, "one", false, "floating")]);
        sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t1);
        assert_eq!(anim.exiting.len(), 1);

        // Halfway through the fall.
        let depth = Depth::for_density(BarDensity::Regular);
        let t2 = t1 + secs(flight(depth.peak * EXIT_LIFT) + timing::DROP * 0.5);
        sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t2);
        assert!(anim.exiting.is_empty());
        let resumed = anim.app_visual(&g2[1], 0, &theme, BarDensity::Regular, false, t2);
        assert!(resumed.y_offset > 0.0, "starts where the drop got to");
        let still = until_still(t2, |now| anim.settle(now, false));
        let back = anim.app_visual(&g2[1], 0, &theme, BarDensity::Regular, false, still);
        assert!((back.opacity - 1.0).abs() < 1e-3 && back.y_offset.abs() < 0.01);
    }

    #[test]
    fn window_changes_play_gestures_in_their_direction_without_bouncing() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g = vec![group("one", &[1], true, false)];
        let floating = snapshot(&[(1, "one", false, "floating")]);
        sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t0);
        let visual = |anim: &TaskbarAnim, now: Instant| {
            anim.app_visual(&g[0], 0, &theme, BarDensity::Regular, false, now)
        };
        let depth = Depth::for_density(BarDensity::Regular);

        let t_min = t0 + ms(20);
        let minimized = snapshot(&[(1, "one", true, "floating")]);
        sync_frame(&mut anim, &g, &minimized, BarDensity::Regular, false, t_min);
        let nod = visual(&anim, t_min + secs(timing::NOD_DOWN));
        assert!(
            (nod.y_offset - depth.minimize_nod).abs() < 0.01,
            "minimize nods down: {nod:?}"
        );
        assert!(
            nod.scale_y < 1.0 && nod.scale_x > 1.0,
            "and squashes a little: {nod:?}"
        );

        let t_rest = until_still(t_min, |now| anim.settle(now, false));
        sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t_rest);
        let hop = visual(&anim, t_rest + secs(flight(depth.restore_hop)));
        assert!(
            (hop.y_offset + depth.restore_hop).abs() < 0.01,
            "restore hops up to its peak: {hop:?}"
        );
        let mut below = f32::MIN;
        let t_max = until_still(t_rest, |now| {
            below = below.max(visual(&anim, now).y_offset);
            anim.settle(now, false)
        });
        assert!(
            below.abs() < 0.01,
            "and never drops past its place: {below}"
        );

        let maximized = snapshot(&[(1, "one", false, "maximized")]);
        sync_frame(&mut anim, &g, &maximized, BarDensity::Regular, false, t_max);
        let swell = visual(&anim, t_max + secs(timing::SWELL_OUT));
        assert!(
            (swell.scale_x - (1.0 + MAXIMIZE_SWELL)).abs() < 1e-3
                && (swell.scale_y - (1.0 + MAXIMIZE_SWELL)).abs() < 1e-3,
            "maximize swells: {swell:?}"
        );

        let t_unmax = until_still(t_max, |now| anim.settle(now, false));
        sync_frame(
            &mut anim,
            &g,
            &floating,
            BarDensity::Regular,
            false,
            t_unmax,
        );
        let shrink = visual(&anim, t_unmax + secs(timing::SWELL_OUT));
        assert!(
            (shrink.scale_y - (1.0 - UNMAXIMIZE_SHRINK)).abs() < 1e-3,
            "unmaximize shrinks: {shrink:?}"
        );
        until_still(t_unmax, |now| anim.settle(now, false));
    }

    #[test]
    fn a_reaction_during_the_entrance_waits_for_the_landing() {
        let t0 = Instant::now();
        let mut anim = TaskbarAnim::default();
        let (_, _, _) = arrival(&mut anim, t0);
        let key = GroupKey::AppId("two".into());
        let before = anim.apps[&key].gesture.clone().map(|gesture| gesture.kind);
        anim.apps
            .get_mut(&key)
            .unwrap()
            .kick(Kick::Hop(4.0), t0 + ms(21));
        assert_eq!(
            anim.apps[&key].gesture.as_ref().map(|gesture| gesture.kind),
            before
        );
    }

    #[test]
    fn press_only_scales_releases_without_bouncing_and_reduced_motion_snaps() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g = vec![group("one", &[], false, true)];
        let snap = snapshot(&[]);
        sync_frame(&mut anim, &g, &snap, BarDensity::Compact, false, t0);

        let key = GroupKey::AppId("one".into());
        let hit = BarHit::App(key.clone());
        anim.set_pointer(Some(&hit), Some(&hit), false, t0);
        let visual = |anim: &TaskbarAnim, now: Instant| {
            anim.app_visual(&g[0], 0, &theme, BarDensity::Compact, false, now)
        };
        let t_down = t0 + timed(&PRESS_DOWN);
        let pressed = visual(&anim, t_down);
        assert!(pressed.press > 0.95);
        assert!(
            (pressed.press_scale - (1.0 - PRESS_SHRINK)).abs() < 0.01,
            "{pressed:?}"
        );
        assert!(
            pressed.pill_width > 0.0,
            "pending pulses at the bottom pill"
        );
        assert!(pressed.pill_color.alpha > 0.3);

        anim.set_pointer(Some(&hit), None, false, t_down);
        let mut largest = 0.0_f32;
        let t_up = until_still(t_down, |now| {
            largest = largest.max(visual(&anim, now).press_scale);
            anim.apps.get_mut(&key).expect("the button").settle(now)
        });
        assert!(
            largest <= 1.0,
            "the release comes back without springing past: {largest}"
        );
        assert!((visual(&anim, t_up).press_scale - 1.0).abs() < 0.002);

        // Pending stays active while waiting for a window; reduced motion stops the frames.
        assert!(anim.settle(t_up, false));
        assert!(!anim.settle(t_up, true));
        sync_frame(
            &mut anim,
            &g,
            &snap,
            BarDensity::Compact,
            true,
            t_up + ms(100),
        );
        assert!(!anim.settle(t_up + ms(100), true));
    }

    #[test]
    fn a_press_leaves_every_gesture_where_it_was() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let density = BarDensity::Regular;
        let g = vec![group("one", &[1], true, false)];
        let state = |minimized, placement| snapshot(&[(1, "one", minimized, placement)]);
        let hit = BarHit::App(g[0].key.clone());
        let arrived = |anim: &mut TaskbarAnim| {
            sync_frame(anim, &[], &snapshot(&[]), density, false, t0);
            sync_frame(anim, &g, &state(false, "floating"), density, false, t0);
        };
        let play = |changed: Option<Snapshot>, pressed: bool| {
            let mut anim = TaskbarAnim::default();
            arrived(&mut anim);
            let mut start = t0;
            if let Some(changed) = changed {
                start = until_still(t0, |now| anim.settle(now, false));
                sync_frame(&mut anim, &g, &changed, density, false, start);
            }
            if pressed {
                anim.set_pointer(Some(&hit), Some(&hit), false, start);
                anim.set_pointer(Some(&hit), None, false, start + ms(150));
            }
            (0..80)
                .map(|frame| {
                    let now = start + ms(frame * 8);
                    let visual = anim.app_visual(&g[0], 0, &theme, density, false, now);
                    (visual.y_offset, visual.scale_x, visual.scale_y)
                })
                .collect::<Vec<_>>()
        };
        // The entrance, a nod and a swell.
        for changed in [
            None,
            Some(state(true, "floating")),
            Some(state(false, "maximized")),
        ] {
            let alone = play(changed.clone(), false);
            assert!(alone.iter().any(|pose| *pose != (0.0, 1.0, 1.0)), "plays");
            assert_eq!(play(changed, true), alone);
        }
    }

    #[test]
    fn opening_start_hops_its_mark_and_pressing_only_scales_it() {
        let t0 = Instant::now();
        let mut anim = TaskbarAnim::default();
        let g = vec![group("one", &[1], true, false)];
        let floating = snapshot(&[(1, "one", false, "floating")]);
        sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t0);
        anim.set_pointer(Some(&BarHit::Start), Some(&BarHit::Start), false, t0);
        let t_down = t0 + timed(&PRESS_DOWN);
        let depth = Depth::for_density(BarDensity::Regular);
        let pressed = anim.start_visual(t_down);
        assert!(
            (pressed.press_scale - (1.0 - MARK_PRESS_SHRINK)).abs() < 0.01
                && pressed.mark_y.abs() < f32::EPSILON
                && (pressed.mark_scale - 1.0).abs() < f32::EPSILON,
            "pressing shrinks the mark in place: {pressed:?}"
        );
        anim.set_pointer(Some(&BarHit::Start), None, false, t_down);
        anim.set_start_open(true, false, t_down);
        let hop = depth.open_hop * START_HOP;
        let mut highest = f32::MAX;
        until_still(t_down, |now| {
            highest = highest.min(anim.start_visual(now).mark_y);
            anim.settle(now, false)
        });
        assert!(
            highest < -hop * 0.6,
            "the mark hops while the press lets go: {highest}"
        );
    }

    #[test]
    fn exiting_before_entrance_finishes_retires_cleanly_without_ghosting() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let g1 = vec![group("one", &[1], true, false)];
        let s1 = snapshot(&[(1, "one", false, "floating")]);
        let g2 = vec![
            group("one", &[1], false, false),
            group("two", &[2], true, false),
        ];
        let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
        let depth = Depth::for_density(BarDensity::Regular);
        let exit_len = secs(flight(depth.peak * EXIT_LIFT) + timing::DROP);

        // Depart at several points during the entrance: before the delay expires, mid-rise,
        // near the peak, and right after landing while the pill spring is still running.
        for depart_ms in [30_u64, 110, 220, 440] {
            let mut anim = TaskbarAnim::default();
            sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t0);
            let t_enter = t0 + ms(20);
            sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t_enter);

            let t_depart = t_enter + ms(depart_ms);
            let pose_at_depart =
                anim.app_visual(&g2[1], 0, &theme, BarDensity::Regular, false, t_depart);
            sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t_depart);

            if ms(depart_ms) < ENTRANCE_DELAY {
                assert!(
                    anim.exiting.is_empty(),
                    "an icon still hidden below the bar needs no exit slot"
                );
                continue;
            }
            assert_eq!(anim.exiting.len(), 1, "depart at {depart_ms} ms");

            // While exiting from mid-rise, the icon only lifts by EXIT_LIFT from where it was,
            // never catapulting above its resting slot.
            if pose_at_depart.y_offset > depth.peak {
                let lift_at = t_depart + secs(flight(depth.peak * EXIT_LIFT));
                let lifted = anim.exiting_slots(&theme, BarDensity::Regular, false, lift_at)[0]
                    .visual
                    .y_offset;
                assert!(
                    lifted > 0.0,
                    "mid-rise exit should not jump above rest (depart {depart_ms} ms: {lifted})"
                );
            }

            // Sample every 10 ms well past the delayed pill spring (~1.3 s): opacity must never
            // jump back up, and the exiting slot must be dropped as soon as the exit gesture ends.
            let mut prev_opacity = pose_at_depart.opacity;
            for step in (10..=1500_u64).step_by(10) {
                let now = t_depart + ms(step);
                anim.settle(now, false);
                let slots = anim.exiting_slots(&theme, BarDensity::Regular, false, now);
                if now >= t_depart + exit_len {
                    assert!(
                        slots.is_empty(),
                        "exiting slot leaked past exit end at +{step} ms (depart {depart_ms} ms)"
                    );
                } else if let Some(slot) = slots.first() {
                    assert!(
                        slot.visual.opacity <= prev_opacity + 1e-3,
                        "exiting opacity jumped at +{step} ms (depart {depart_ms} ms): {} after {prev_opacity}",
                        slot.visual.opacity
                    );
                    prev_opacity = slot.visual.opacity;
                }
            }
        }
    }

    #[test]
    fn exiting_while_sliding_or_releasing_press_never_flashes_back() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g2 = vec![
            group("one", &[1], false, false),
            group("two", &[2], true, false),
        ];
        let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
        sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t0);

        // Start a slow SLIDE spring on "two" by adding "three", plus a PRESS_UP spring on "two".
        let g3 = vec![
            group("one", &[1], false, false),
            group("two", &[2], true, false),
            group("three", &[3], false, false),
        ];
        let s3 = snapshot(&[
            (1, "one", false, "floating"),
            (2, "two", false, "floating"),
            (3, "three", false, "floating"),
        ]);
        let hit_two = BarHit::App(GroupKey::AppId("two".into()));
        anim.set_pointer(Some(&hit_two), Some(&hit_two), false, t0 + ms(10));
        anim.set_pointer(Some(&hit_two), None, false, t0 + ms(60));
        sync_frame(&mut anim, &g3, &s3, BarDensity::Regular, false, t0 + ms(70));

        // Now remove "two" while both its SLIDE spring and PRESS_UP spring are still running.
        let g_no_two = vec![
            group("one", &[1], false, false),
            group("three", &[3], true, false),
        ];
        let s_no_two = snapshot(&[
            (1, "one", false, "floating"),
            (3, "three", false, "floating"),
        ]);
        let t_depart = t0 + ms(90);
        sync_frame(
            &mut anim,
            &g_no_two,
            &s_no_two,
            BarDensity::Regular,
            false,
            t_depart,
        );
        let depth = Depth::for_density(BarDensity::Regular);
        let exit_len = secs(flight(depth.peak * EXIT_LIFT) + timing::DROP);

        let after_exit = t_depart + exit_len + ms(10);
        anim.settle(after_exit, false);
        assert!(
            anim.exiting_slots(&theme, BarDensity::Regular, false, after_exit)
                .is_empty(),
            "departed icon must not outlive its exit gesture"
        );
    }

    #[test]
    fn rapid_repeated_monitor_drags_leave_no_stuck_exiting_icons() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g_without = vec![group("one", &[1], true, false)];
        let s_without = snapshot(&[(1, "one", false, "floating")]);
        let g_with = vec![
            group("one", &[1], false, false),
            group("two", &[2], true, false),
        ];
        let s_with = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
        sync_frame(
            &mut anim,
            &g_without,
            &s_without,
            BarDensity::Regular,
            false,
            t0,
        );

        let mut now = t0;
        let mut present = false;
        for step_ms in [
            40_u64, 50, 90, 60, 120, 80, 150, 70, 30, 110, 200, 90, 50, 140,
        ] {
            now += ms(step_ms);
            anim.settle(now, false);
            present = !present;
            if present {
                sync_frame(&mut anim, &g_with, &s_with, BarDensity::Regular, false, now);
            } else {
                sync_frame(
                    &mut anim,
                    &g_without,
                    &s_without,
                    BarDensity::Regular,
                    false,
                    now,
                );
            }
            assert!(anim.exiting.len() <= 1, "no duplicate exiting slots");
        }
        // End with the window gone and verify it exits cleanly and settles completely.
        if present {
            now += ms(100);
            sync_frame(
                &mut anim,
                &g_without,
                &s_without,
                BarDensity::Regular,
                false,
                now,
            );
        }
        let depth = Depth::for_density(BarDensity::Regular);
        let exit_len = secs(flight(depth.peak * EXIT_LIFT) + timing::DROP);
        let after_exit = now + exit_len + ms(10);
        anim.settle(after_exit, false);
        assert!(
            anim.exiting_slots(&theme, BarDensity::Regular, false, after_exit)
                .is_empty(),
            "all exiting slots gone after exit duration"
        );
        let rest = until_still(after_exit, |t| anim.settle(t, false));
        assert!(
            anim.exiting_slots(&theme, BarDensity::Regular, false, rest)
                .is_empty()
        );
    }

    #[test]
    fn returning_after_exit_finished_without_paint_starts_fresh_entrance() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g2 = vec![
            group("one", &[1], false, false),
            group("two", &[2], true, false),
        ];
        let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
        sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t0);

        let t_depart = t0 + ms(20);
        let g1 = vec![group("one", &[1], true, false)];
        let s1 = snapshot(&[(1, "one", false, "floating")]);
        sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t_depart);
        assert_eq!(anim.exiting.len(), 1);

        // No settle/paint runs before the exit finishes; the app returns after exit ended.
        let depth = Depth::for_density(BarDensity::Regular);
        let exit_len = secs(flight(depth.peak * EXIT_LIFT) + timing::DROP);
        let t_return = t_depart + exit_len + ms(50);
        sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t_return);
        assert!(anim.exiting.is_empty());
        // Fresh entrance waits ENTRANCE_DELAY below the bar before rising.
        let waiting = anim.app_visual(
            &g2[1],
            0,
            &theme,
            BarDensity::Regular,
            false,
            t_return + ms(10),
        );
        assert!(
            (waiting.y_offset - depth.below).abs() < 0.01 && waiting.opacity <= 0.0,
            "fresh entrance waits below the bar: {waiting:?}"
        );
    }
}
