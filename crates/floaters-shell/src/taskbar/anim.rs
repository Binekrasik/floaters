//! Taskbar button and indicator animations driven by snapshot diffs and pointer state.
//!
//! Animated values interpolate purely for rendering in [`taskbar::paint`](super::paint); hit
//! testing, accessibility trees and compositor minimize targets continue to use the discrete
//! [`BarLayout`] rectangles.
//!
//! # Motion
//!
//! A button that appears jumps in from below the bar's bottom edge. It rises fast and slows
//! toward its peak, swells a little while it hangs there, drops onto its place, squashes as it
//! lands and rebounds once. Its running indicator grows only after the landing. The buttons
//! beside it make room first, so the jump starts a beat after they begin to move.
//!
//! A button that goes hops once and drops out through the bar's bottom edge, and its neighbours
//! close the gap once it has gone.
//!
//! Window changes kick a placed button on underdamped springs, with its squash and stretch on
//! the same spring so they move with it. Launching and new windows hop, minimizing nods down,
//! restoring pops up, maximizing swells and restoring from maximized shrinks. A press sinks the
//! icon and the release bounces it back past its size once.
use super::BarHit;
use crate::{
    groups::{GroupKey, TaskGroup},
    layout::{BarDensity, BarLayout},
};
use floaters_ipc::Snapshot;
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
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

/// Neighbours sliding aside or together: soft and nearly critically damped, so a row of buttons
/// settles without wobbling.
const SLIDE: Spring = Spring::from_response(0.36, 0.88);
/// How long an arriving button waits for its neighbours to make room before it jumps.
const ENTRANCE_DELAY: Duration = Duration::from_millis(70);
/// How long neighbours wait before closing the gap a departing button leaves.
const CLOSE_GAP_DELAY: Duration = Duration::from_millis(130);
const HOVER_IN: Transition =
    Transition::timed(Duration::from_millis(110), Easing::Out(Curve::Cubic));
const HOVER_OUT: Transition =
    Transition::timed(Duration::from_millis(220), Easing::Out(Curve::Cubic));
const SELECTED_TRANSITION: Transition =
    Transition::timed(Duration::from_millis(160), Easing::STANDARD);
const PRESS_DOWN: Transition =
    Transition::timed(Duration::from_millis(70), Easing::Out(Curve::Cubic));
/// The release overshoots once, so the icon springs back a little larger than it rests.
const PRESS_UP: Transition = Transition::spring(Spring::from_response(0.34, 0.42));
/// How much a fully pressed icon shrinks.
const PRESS_SHRINK: f32 = 0.12;
const PILL_SPRING: Spring = Spring::from_response(0.32, 0.62);
const PILL_COLOR_TRANSITION: Transition =
    Transition::timed(Duration::from_millis(180), Easing::STANDARD);
/// The spring of in-place reactions: underdamped, so a hop lands past its place and squashes.
const KICK: Spring = Spring::from_response(0.34, 0.4);
/// How much narrower a button gets for each unit it stretches taller.
const STRETCH_WIDTH: f32 = 0.6;
const MAX_EXITING: usize = 16;

/// The timing of the entrance jump in seconds, from the moment it starts after
/// [`ENTRANCE_DELAY`].
mod jump {
    /// Reaching the peak.
    pub(super) const RISE: f32 = 0.18;
    /// Touching down on the button's place.
    pub(super) const LAND: f32 = 0.3;
    /// The deepest squash, just after touching down.
    pub(super) const SQUASH: f32 = 0.325;
    /// The top of the small rebound.
    pub(super) const REBOUND: f32 = 0.385;
    /// At rest.
    pub(super) const END: f32 = 0.47;
    /// How long the icon takes to fade in as it clears the bar's edge.
    pub(super) const FADE: f32 = 0.08;
}

/// The timing of the exit: a short hop, then the drop.
mod drop {
    pub(super) const HOP: f32 = 0.09;
    pub(super) const FADE_FROM: f32 = 0.13;
    pub(super) const END: f32 = 0.3;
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

/// The kick velocity that swings a value on [`KICK`] out to `peak` at its furthest.
fn kick_velocity(peak: f32) -> f32 {
    static UNIT_PEAK: LazyLock<f32> = LazyLock::new(|| {
        (1..=400)
            .map(|step| {
                #[expect(clippy::cast_precision_loss, reason = "a small step count")]
                let t = step as f32 * 0.0025;
                KICK.state(0.0, 1.0, t).0.abs()
            })
            .fold(0.0, f32::max)
    });
    peak / *UNIT_PEAK
}

/// How far each motion travels at one bar density, in logical pixels.
#[derive(Clone, Copy, Debug)]
struct Depth {
    /// From an icon's place to just below the bar's bottom edge.
    below: f32,
    /// How far the entrance jump rises above the icon's place.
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
                peak: 6.0,
                launch_hop: 5.0,
                open_hop: 3.5,
                restore_hop: 4.0,
                minimize_nod: 3.0,
                close_nod: 2.0,
            },
            BarDensity::Compact => Self {
                below,
                peak: 4.0,
                launch_hop: 3.5,
                open_hop: 2.5,
                restore_hop: 3.0,
                minimize_nod: 2.0,
                close_nod: 1.5,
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

/// A keyframed motion of an icon: its offset, squash and opacity over time.
#[derive(Clone, Debug)]
struct Gesture {
    start: Instant,
    y: Keyframes<f32>,
    scale_x: Keyframes<f32>,
    scale_y: Keyframes<f32>,
    opacity: Keyframes<f32>,
}

impl Gesture {
    /// The entrance jump from `from`, usually below the bar, after `delay`.
    fn entrance(from: Pose, depth: Depth, delay: Duration, now: Instant) -> Self {
        use jump::{END, FADE, LAND, REBOUND, RISE, SQUASH};
        let at = |seconds: f32| seconds / END;
        let timeline = || Keyframes::new(Duration::from_secs_f32(END)).delay(delay);
        let peak = -depth.peak;
        Self {
            start: now,
            // A thrown object's rise decelerates into its peak; the fall takes longer than
            // gravity would, so the icon hangs at the top for a moment before it drops.
            y: timeline()
                .at_eased(0.0, from.y, Easing::Out(Curve::Quad))
                .at_eased(at(RISE), peak, Easing::In(Curve::Quad))
                .at_eased(at(LAND), 0.0, Easing::Out(Curve::Quad))
                .at_eased(at(REBOUND), peak * 0.2, Easing::InOut(Curve::Sine))
                .at(1.0, 0.0),
            // Stretched while it shoots up, swollen at the peak, squashed from touchdown.
            scale_y: timeline()
                .at_eased(0.0, from.scale_y * 1.1, Easing::Out(Curve::Quad))
                .at_eased(at(RISE), 1.06, Easing::InOut(Curve::Sine))
                .at_eased(at(LAND), 1.03, Easing::Out(Curve::Quad))
                .at_eased(at(SQUASH), 0.88, Easing::InOut(Curve::Sine))
                .at_eased(at(REBOUND), 1.03, Easing::InOut(Curve::Sine))
                .at(1.0, 1.0),
            scale_x: timeline()
                .at_eased(0.0, from.scale_x * 0.92, Easing::Out(Curve::Quad))
                .at_eased(at(RISE), 1.06, Easing::InOut(Curve::Sine))
                .at_eased(at(LAND), 0.98, Easing::Out(Curve::Quad))
                .at_eased(at(SQUASH), 1.1, Easing::InOut(Curve::Sine))
                .at_eased(at(REBOUND), 0.98, Easing::InOut(Curve::Sine))
                .at(1.0, 1.0),
            opacity: timeline()
                .at_eased(0.0, from.opacity, Easing::Out(Curve::Quad))
                .at(at(FADE), 1.0)
                .at(1.0, 1.0),
        }
    }

    /// The exit from `from`: a short hop, then a drop out through the bar's bottom edge.
    fn exit(from: Pose, depth: Depth, now: Instant) -> Self {
        use drop::{END, FADE_FROM, HOP};
        let at = |seconds: f32| seconds / END;
        let timeline = || Keyframes::new(Duration::from_secs_f32(END));
        Self {
            start: now,
            y: timeline()
                .at_eased(0.0, from.y, Easing::Out(Curve::Quad))
                .at_eased(at(HOP), from.y - depth.peak * 0.5, Easing::In(Curve::Cubic))
                .at(1.0, depth.below),
            scale_y: timeline()
                .at_eased(0.0, from.scale_y, Easing::Out(Curve::Quad))
                .at_eased(at(HOP), 1.06, Easing::In(Curve::Quad))
                .at(1.0, 0.86),
            scale_x: timeline()
                .at_eased(0.0, from.scale_x, Easing::Out(Curve::Quad))
                .at_eased(at(HOP), 0.96, Easing::In(Curve::Quad))
                .at(1.0, 0.86),
            opacity: timeline()
                .at(0.0, from.opacity)
                .at_eased(at(FADE_FROM), from.opacity, Easing::In(Curve::Quad))
                .at(1.0, 0.0),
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
        self.y
            .is_finished(now.saturating_duration_since(self.start))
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
    /// The icon's width and height as fractions of its size.
    pub(crate) scale_x: f32,
    pub(crate) scale_y: f32,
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
    /// The mark's size as a fraction of its own, which springs past 1 on release.
    pub(crate) mark_scale: f32,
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

/// One in-place reaction: how far the icon moves, stretches and swells at the kick's peak.
#[derive(Clone, Copy, Debug)]
struct Kick {
    y: f32,
    stretch: f32,
    swell: f32,
}

impl Kick {
    /// Up by `height`, stretching as it goes.
    fn hop(height: f32) -> Self {
        Self {
            y: -height,
            stretch: 0.014 * height,
            swell: 0.0,
        }
    }

    /// Down by `depth`, squashing as it goes.
    fn nod(depth: f32) -> Self {
        Self {
            y: depth,
            stretch: -0.032 * depth,
            swell: 0.0,
        }
    }

    /// Larger by `amount`, or smaller for a negative one, lifting a little as it grows.
    fn swell(amount: f32) -> Self {
        Self {
            y: -amount * 10.0,
            stretch: 0.0,
            swell: amount,
        }
    }
}

#[derive(Clone, Debug)]
struct AppAnim {
    icon: String,
    x: Animated<f32>,
    /// Kicks layered over the gesture: offset, stretch and uniform swell, each resting at zero.
    y: Animated<f32>,
    stretch: Animated<f32>,
    swell: Animated<f32>,
    hover: Animated<f32>,
    press: Animated<f32>,
    selected: Animated<f32>,
    pill_width: Animated<f32>,
    pill_color: Animated<Rgba>,
    multi_alpha: Animated<f32>,
    /// The entrance or exit in progress.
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
            y: Animated::new(0.0),
            stretch: Animated::new(0.0),
            swell: Animated::new(0.0),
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

    /// A button arriving at `x` that jumps in from below the bar.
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

    /// How long until the icon touches down, when it is jumping in.
    fn landing(&self, now: Instant) -> Duration {
        self.gesture.as_ref().map_or(Duration::ZERO, |gesture| {
            let land = gesture
                .length()
                .saturating_sub(Duration::from_secs_f32(jump::END - jump::LAND));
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
        // The highlight and indicator wait for a jumping icon to land.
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
        self.y.snap(0.0);
        self.stretch.snap(0.0);
        self.swell.snap(0.0);
        self.gesture = None;
        self.selected.snap(target.selected);
        self.pill_width.snap(target.pill_width);
        self.pill_color.snap(target.pill_color);
        self.multi_alpha.snap(target.multi_alpha);
    }

    /// The icon's pose at `now` without the press, the starting point of a new gesture.
    fn pose(&self, now: Instant) -> Pose {
        let gesture = self
            .gesture
            .as_ref()
            .map_or(Pose::REST, |gesture| gesture.sample(now));
        let stretch = self.stretch.value(now);
        let swell = 1.0 + self.swell.value(now);
        Pose {
            y: gesture.y + self.y.value(now),
            scale_x: gesture.scale_x * (1.0 - STRETCH_WIDTH * stretch) * swell,
            scale_y: gesture.scale_y * (1.0 + stretch) * swell,
            opacity: gesture.opacity,
        }
    }

    /// Replaces whatever motion is running with `gesture`, which starts from the current pose.
    fn take_over(&mut self, gesture: impl FnOnce(Pose) -> Gesture, now: Instant) {
        let pose = self.pose(now);
        self.y.snap(0.0);
        self.stretch.snap(0.0);
        self.swell.snap(0.0);
        self.gesture = Some(gesture(pose));
    }

    fn start_exit(&mut self, depth: Depth, now: Instant) {
        self.pending_since = None;
        self.take_over(|pose| Gesture::exit(pose, depth, now), now);
        let fade = Transition::timed(Duration::from_millis(120), Easing::Out(Curve::Cubic));
        self.hover.animate_to(0.0, &fade, now);
        self.press.animate_to(0.0, &fade, now);
        self.selected.animate_to(0.0, &fade, now);
        self.pill_width.animate_to(0.0, &fade, now);
        self.pill_color.animate_to(Rgba::TRANSPARENT, &fade, now);
        self.multi_alpha.animate_to(0.0, &fade, now);
    }

    /// Jumps back in from wherever a departing icon has got to.
    fn revive(&mut self, depth: Depth, now: Instant) {
        self.take_over(
            |pose| Gesture::entrance(pose, depth, Duration::ZERO, now),
            now,
        );
    }

    fn kick(&mut self, kick: Kick, now: Instant) {
        self.y.impulse(kick_velocity(kick.y), KICK, now);
        self.stretch.impulse(kick_velocity(kick.stretch), KICK, now);
        self.swell.impulse(kick_velocity(kick.swell), KICK, now);
    }

    fn settle(&mut self, now: Instant) -> bool {
        let mut active = false;
        for value in [
            &mut self.x,
            &mut self.y,
            &mut self.stretch,
            &mut self.swell,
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
            .is_some_and(|gesture| gesture.is_finished(now))
        {
            self.gesture = None;
        }
        active || self.gesture.is_some()
    }

    fn snap(&mut self) {
        self.gesture = None;
        for value in [
            &mut self.x,
            &mut self.y,
            &mut self.stretch,
            &mut self.swell,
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
        // The press may overshoot below zero as it springs back, which grows the icon past its
        // size; the tile's highlight only takes the pressed part.
        let press = self.press.value(now);
        let press_scale = 1.0 - PRESS_SHRINK * press;
        let press_drop = press.clamp(0.0, 1.0)
            * match density {
                BarDensity::Regular => 1.0,
                BarDensity::Compact => 0.5,
            };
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
            y_offset: pose.y + press_drop,
            scale_x: (pose.scale_x * press_scale).max(0.05),
            scale_y: (pose.scale_y * press_scale).max(0.05),
            opacity: pose.opacity.clamp(0.0, 1.0),
            hover: self.hover.value(now).clamp(0.0, 1.0),
            press: press.clamp(0.0, 1.0),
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
    hop: Animated<f32>,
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

    /// Selects or deselects the control; selecting it hops its mark, unless `snap`.
    fn set_selected(&mut self, selected: bool, snap: bool, hop: f32, now: Instant) {
        let target = f32::from(u8::from(selected));
        if snap {
            self.selected.snap(target);
            self.hop.snap(0.0);
            return;
        }
        if selected && self.selected.target() < 0.5 {
            self.hop.impulse(kick_velocity(-hop), KICK, now);
        }
        self.selected.animate_to(target, &SELECTED_TRANSITION, now);
    }

    fn settle(&mut self, now: Instant) -> bool {
        let mut active = false;
        for value in [
            &mut self.hover,
            &mut self.press,
            &mut self.selected,
            &mut self.hop,
        ] {
            active |= value.settle(now);
        }
        active
    }

    fn snap(&mut self) {
        for value in [
            &mut self.hover,
            &mut self.press,
            &mut self.selected,
            &mut self.hop,
        ] {
            value.snap(value.target());
        }
    }

    fn sample(&self, now: Instant) -> ChromeVisual {
        let press = self.press.value(now);
        ChromeVisual {
            hover: self.hover.value(now).clamp(0.0, 1.0),
            press: press.clamp(0.0, 1.0),
            selected: self.selected.value(now).clamp(0.0, 1.0),
            mark_scale: 1.0 - 0.1 * press,
            mark_y: self.hop.value(now),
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

        if snap_all {
            self.exiting.clear();
        }

        let visible_keys: HashSet<&GroupKey> = bar
            .apps
            .iter()
            .filter_map(|slot| groups.get(slot.group))
            .map(|group| &group.key)
            .collect();
        // Neighbours close a departing button's gap only once it has dropped away.
        let departing = self.apps.keys().any(|key| !visible_keys.contains(key));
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

        // Any group previously visible that is no longer in `bar.apps` starts leaving.
        for (key, mut departed) in self.apps.drain() {
            if snap_all || next_apps.contains_key(&key) {
                continue;
            }
            departed.start_exit(depth, now);
            if self.exiting.len() >= MAX_EXITING {
                self.exiting.remove(0);
            }
            self.exiting.push(ExitingApp {
                key,
                anim: departed,
                slot_width: density.button_width(),
            });
        }
        self.apps = next_apps;

        self.start
            .set_selected(start_open, snap_all, depth.open_hop * 0.6, now);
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
        let hop = Depth::for_density(self.density).open_hop * 0.6;
        self.start.set_selected(open, reduced_motion, hop, now);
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
        if let Some(overflow_x) = &mut self.overflow_x {
            active |= overflow_x.settle(now);
        }
        for app in self.apps.values_mut() {
            active |= app.settle(now);
            if app.pending_since.is_some() {
                active = true;
            }
        }
        self.exiting.retain_mut(|item| item.anim.settle(now));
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
        Some(Kick::nod(depth.minimize_nod))
    } else if unminimized {
        Some(Kick::hop(depth.restore_hop))
    } else if maximized {
        Some(Kick::swell(0.12))
    } else if unmaximized {
        Some(Kick::swell(-0.09))
    } else if group.pending && !was_pending {
        Some(Kick::hop(depth.launch_hop))
    } else {
        let prev = prev_count?;
        match group.windows.len().cmp(&prev) {
            std::cmp::Ordering::Greater => Some(Kick::hop(depth.open_hop)),
            std::cmp::Ordering::Less => Some(Kick::nod(depth.close_nod)),
            std::cmp::Ordering::Equal => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{BarOptions, bar_layout};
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
    fn an_arrival_jumps_in_from_below_peaks_lands_and_then_lights_its_indicator() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let (groups, _, bar) = arrival(&mut anim, t0);
        let t1 = t0 + ms(20);
        let depth = Depth::for_density(BarDensity::Regular);
        let at = |offset: Duration| {
            anim.app_visual(
                &groups[1],
                bar.apps[1].rect.x,
                &theme,
                BarDensity::Regular,
                false,
                t1 + offset,
            )
        };
        let start = at(Duration::ZERO);
        assert!(
            (start.y_offset - depth.below).abs() < 0.01 && start.opacity <= 0.0,
            "waits below the bar: {start:?}"
        );
        let jump_ms = |seconds: f32| ENTRANCE_DELAY + Duration::from_secs_f32(seconds);
        let peak = at(jump_ms(jump::RISE));
        assert!(
            (peak.y_offset + depth.peak).abs() < 0.01,
            "peaks above its place: {peak:?}"
        );
        assert!(
            peak.scale_x > 1.0 && peak.scale_y > 1.0,
            "swells at the peak"
        );
        let squash = at(jump_ms(jump::SQUASH));
        assert!(squash.scale_y < 0.9 && squash.scale_x > 1.05, "{squash:?}");
        assert!(
            at(jump_ms(jump::LAND).saturating_sub(ms(10))).pill_width < 0.5,
            "no indicator before landing"
        );
        let rest = at(ms(1500));
        assert!(rest.y_offset.abs() < 0.01 && (rest.scale_y - 1.0).abs() < 0.01);
        assert!(
            (rest.pill_width - coordinate(BarDensity::Regular.pill_active_width())).abs() < 0.1
        );
        assert!(!anim.settle(t1 + ms(1500), false));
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
        let moving = first_x(&anim, t1 + ms(40));
        assert!(
            moving < coordinate(bar1.apps[0].rect.x) && moving > coordinate(bar2.apps[0].rect.x),
            "slides aside straight away: {moving}"
        );

        let t2 = t1 + ms(1500);
        assert!(!anim.settle(t2, false));
        let g1 = vec![group("one", &[1], true, false)];
        let s1 = snapshot(&[(1, "one", false, "floating")]);
        sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t2);
        let waiting = first_x(&anim, t2 + CLOSE_GAP_DELAY.saturating_sub(ms(10)));
        assert!(
            (waiting - coordinate(bar2.apps[0].rect.x)).abs() < 0.01,
            "holds its place while the other drops: {waiting}"
        );
        assert!(first_x(&anim, t2 + CLOSE_GAP_DELAY + ms(80)) > waiting);

        let leaving = |offset: Duration| {
            anim.exiting_slots(&theme, BarDensity::Regular, false, t2 + offset)[0].visual
        };
        assert!(
            leaving(Duration::from_secs_f32(drop::HOP)).y_offset < 0.0,
            "hops first"
        );
        let late = leaving(ms(280));
        assert!(late.y_offset > 20.0 && late.opacity < 0.5, "{late:?}");
        let _ = anim.settle(t2 + ms(400), false);
        assert!(
            anim.exiting_slots(&theme, BarDensity::Regular, false, t2 + ms(400))
                .is_empty()
        );
    }

    #[test]
    fn revive_jumps_a_departing_app_back_into_place() {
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

        let t2 = t1 + ms(220);
        sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t2);
        assert!(anim.exiting.is_empty());
        let resumed = anim.app_visual(&g2[1], 0, &theme, BarDensity::Regular, false, t2);
        assert!(resumed.y_offset > 0.0, "starts where the drop got to");
        let back = anim.app_visual(&g2[1], 0, &theme, BarDensity::Regular, false, t2 + ms(900));
        assert!((back.opacity - 1.0).abs() < 1e-3 && back.y_offset.abs() < 0.01);
    }

    #[test]
    fn window_changes_kick_the_button_in_their_direction_and_squash_with_it() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g = vec![group("one", &[1], true, false)];
        let floating = snapshot(&[(1, "one", false, "floating")]);
        sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t0);
        let visual = |anim: &TaskbarAnim, now: Instant| {
            anim.app_visual(&g[0], 0, &theme, BarDensity::Regular, false, now)
        };

        let t_min = t0 + ms(20);
        let minimized = snapshot(&[(1, "one", true, "floating")]);
        sync_frame(&mut anim, &g, &minimized, BarDensity::Regular, false, t_min);
        let nod = visual(&anim, t_min + ms(60));
        assert!(nod.y_offset > 1.0, "minimize nods down: {nod:?}");
        assert!(
            nod.scale_y < 1.0 && nod.scale_x > 1.0,
            "and squashes: {nod:?}"
        );

        let t_rest = t_min + ms(900);
        sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t_rest);
        let hop = visual(&anim, t_rest + ms(60));
        assert!(hop.y_offset < -1.0, "restore pops up: {hop:?}");
        assert!(hop.scale_y > 1.0, "and stretches: {hop:?}");
        let landing = (60..500)
            .step_by(5)
            .map(|offset| visual(&anim, t_rest + ms(offset)))
            .find(|visual| visual.y_offset > 0.2);
        assert!(
            landing.is_some_and(|visual| visual.scale_y < 1.0),
            "overshoots its place and squashes there: {landing:?}"
        );

        let t_max = t_rest + ms(900);
        let maximized = snapshot(&[(1, "one", false, "maximized")]);
        sync_frame(&mut anim, &g, &maximized, BarDensity::Regular, false, t_max);
        let swell = visual(&anim, t_max + ms(60));
        assert!(
            swell.scale_x > 1.05 && swell.scale_y > 1.05,
            "maximize swells"
        );

        let t_unmax = t_max + ms(900);
        sync_frame(
            &mut anim,
            &g,
            &floating,
            BarDensity::Regular,
            false,
            t_unmax,
        );
        let shrink = visual(&anim, t_unmax + ms(60));
        assert!(shrink.scale_y < 1.0, "unmaximize shrinks: {shrink:?}");
    }

    #[test]
    fn press_release_and_pending_pulse_animate_and_reduced_motion_snaps() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g = vec![group("one", &[], false, true)];
        let snap = snapshot(&[]);
        sync_frame(&mut anim, &g, &snap, BarDensity::Compact, false, t0);

        let hit = BarHit::App(GroupKey::AppId("one".into()));
        anim.set_pointer(Some(&hit), Some(&hit), false, t0 + ms(10));
        let visual = |anim: &TaskbarAnim, now: Instant| {
            anim.app_visual(&g[0], 0, &theme, BarDensity::Compact, false, now)
        };
        let pressed = visual(&anim, t0 + ms(90));
        assert!(pressed.press > 0.9);
        assert!(pressed.scale_y < 0.95);
        assert!(
            pressed.pill_width > 0.0,
            "pending pulses at the bottom pill"
        );
        assert!(pressed.pill_color.alpha > 0.3);

        anim.set_pointer(Some(&hit), None, false, t0 + ms(100));
        let overshoot = (100..500)
            .step_by(5)
            .map(|offset| visual(&anim, t0 + ms(offset)).scale_y)
            .fold(0.0, f32::max);
        assert!(
            overshoot > 1.01,
            "the release bounces past full size: {overshoot}"
        );

        // Pending stays active while waiting for a window; reduced motion stops the frames.
        assert!(anim.settle(t0 + ms(800), false));
        assert!(!anim.settle(t0 + ms(800), true));
        sync_frame(
            &mut anim,
            &g,
            &snap,
            BarDensity::Compact,
            true,
            t0 + ms(900),
        );
        assert!(!anim.settle(t0 + ms(900), true));
    }

    #[test]
    fn kicks_reach_the_peak_they_ask_for() {
        let start = Instant::now();
        let mut value = Animated::new(0.0_f32);
        value.impulse(kick_velocity(-5.0), KICK, start);
        let furthest = (1..400)
            .map(|step| value.value(start + ms(step)))
            .fold(0.0_f32, f32::min);
        assert!((furthest + 5.0).abs() < 0.1, "{furthest}");
    }
}
