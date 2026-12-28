//! The animation of one application icon and its pill, and of a taskbar button.
use super::{
    ENTRANCE_DELAY, HOVER_IN, HOVER_OUT, MARK_PRESS_SHRINK, MAXIMIZE_SWELL, PILL_COLOR_TRANSITION,
    PILL_SPRING, PRESS_DOWN, PRESS_SHRINK, PRESS_UP, SELECTED_TRANSITION, UNMAXIMIZE_SHRINK,
    motion::{Depth, Gesture, GestureKind, Pose, pending_wave},
    timing,
};
use crate::{
    model::groups::{GroupKey, TaskGroup},
    ui::layout::BarDensity,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use thornyui::{
    Rgba, Theme,
    anim::{Animated, Curve, Easing, Transition},
    geometry::coordinate,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WindowState {
    pub(super) minimized: bool,
    pub(super) maximized: bool,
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
    /// Whether the button slides along the bar or its pill changes width.
    pub(crate) moves: bool,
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

/// One in-place reaction to a window change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kick {
    /// Up by this many logical pixels and back.
    Hop(f32),
    /// Down by this many logical pixels and back.
    Nod(f32),
    /// Larger by this fraction, or smaller for a negative one, and back.
    Swell(f32),
}

#[derive(Clone, Debug)]
pub(super) struct AppAnim {
    pub(super) icon: String,
    x: Animated<f32>,
    pub(super) hover: Animated<f32>,
    pub(super) press: Animated<f32>,
    selected: Animated<f32>,
    pill_width: Animated<f32>,
    pill_color: Animated<Rgba>,
    multi_alpha: Animated<f32>,
    /// The entrance, exit or reaction in progress.
    pub(super) gesture: Option<Gesture>,
    pub(super) pending_since: Option<Instant>,
}

#[derive(Clone, Copy)]
pub(super) struct SlotTarget<'a> {
    pub(super) x: f32,
    pub(super) pill_width: f32,
    pub(super) pill_color: Rgba,
    pub(super) selected: f32,
    pub(super) multi_alpha: f32,
    /// How the button moves to `x`; `None` jumps there.
    pub(super) slide: Option<&'a Transition>,
    pub(super) now: Instant,
}

impl AppAnim {
    pub(super) fn resting(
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
    pub(super) fn entering(
        icon: String,
        x: f32,
        depth: Depth,
        pending: bool,
        now: Instant,
    ) -> Self {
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

    pub(super) fn animate_into_slot(&mut self, target: SlotTarget<'_>) {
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

    pub(super) fn snap_into_slot(&mut self, target: SlotTarget<'_>) {
        self.x.snap(target.x);
        self.gesture = None;
        self.selected.snap(target.selected);
        self.pill_width.snap(target.pill_width);
        self.pill_color.snap(target.pill_color);
        self.multi_alpha.snap(target.multi_alpha);
    }

    /// The icon's pose at `now` without the press, the starting point of a new gesture.
    pub(super) fn pose(&self, now: Instant) -> Pose {
        self.gesture
            .as_ref()
            .map_or(Pose::REST, |gesture| gesture.sample(now))
    }

    pub(super) fn start_exit(&mut self, depth: Depth, now: Instant) {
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
    pub(super) fn revive(&mut self, depth: Depth, now: Instant) {
        self.gesture = Some(Gesture::entrance(
            self.pose(now),
            depth,
            Duration::ZERO,
            now,
        ));
    }

    /// Plays `kick` from the current pose. An entrance or exit in flight keeps going instead.
    pub(super) fn kick(&mut self, kick: Kick, now: Instant) {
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

    pub(super) fn settle(&mut self, now: Instant) -> bool {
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
    pub(super) fn settle_exit(&mut self, now: Instant) -> bool {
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

    pub(super) fn snap(&mut self) {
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

    pub(super) fn sample(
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
        let mut moves = self.x.is_animating(now)
            || self.pill_width.is_animating(now)
            || self.multi_alpha.is_animating(now);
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
                moves |= !reduced_motion;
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
            moves,
        }
    }
}

pub(super) struct ExitingApp {
    pub(super) key: GroupKey,
    pub(super) anim: AppAnim,
    pub(super) slot_width: u32,
}

#[derive(Default)]
pub(super) struct ChromeAnim {
    pub(super) hover: Animated<f32>,
    pub(super) press: Animated<f32>,
    pub(super) selected: Animated<f32>,
    /// The mark's hop when the control opens something.
    hop: Option<Gesture>,
}

impl ChromeAnim {
    pub(super) fn set_pointer(
        &mut self,
        hovered: bool,
        pressed: bool,
        reduced_motion: bool,
        now: Instant,
    ) {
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
    pub(super) fn set_selected(&mut self, selected: bool, snap: bool, hop: f32, now: Instant) {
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

    pub(super) fn settle(&mut self, now: Instant) -> bool {
        let mut active = false;
        for value in [&mut self.hover, &mut self.press, &mut self.selected] {
            active |= value.settle(now);
        }
        if self.hop.as_ref().is_some_and(|hop| hop.is_finished(now)) {
            self.hop = None;
        }
        active || self.hop.is_some()
    }

    pub(super) fn snap(&mut self) {
        for value in [&mut self.hover, &mut self.press, &mut self.selected] {
            value.snap(value.target());
        }
        self.hop = None;
    }

    pub(super) fn sample(&self, now: Instant) -> ChromeVisual {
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

pub(super) fn target_pill(group: &TaskGroup, theme: &Theme, density: BarDensity) -> (f32, Rgba) {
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
pub(super) fn group_kick(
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
