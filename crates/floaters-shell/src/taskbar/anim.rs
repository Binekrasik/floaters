//! Taskbar button and indicator animations driven by snapshot diffs and pointer state.
//!
//! Animated values interpolate purely for rendering in [`taskbar::paint`](super::paint); hit
//! testing, accessibility trees and compositor minimize targets continue to use the discrete
//! [`BarLayout`] rectangles.
use super::BarHit;
use crate::{
    groups::{GroupKey, TaskGroup},
    layout::{BarDensity, BarLayout},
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

const SLIDE: Transition = Transition::timed(Duration::from_millis(200), Easing::STANDARD);
const ENTER_OPACITY: Transition = Transition::timed(Duration::from_millis(180), Easing::DECELERATE);
const ENTER_SPRING: Transition = Transition::spring(Spring::from_response(0.28, 0.82));
const EXIT_TRANSITION: Transition =
    Transition::timed(Duration::from_millis(160), Easing::ACCELERATE);
const HOVER_TRANSITION: Transition =
    Transition::timed(Duration::from_millis(120), Easing::Out(Curve::Cubic));
const SELECTED_TRANSITION: Transition =
    Transition::timed(Duration::from_millis(150), Easing::STANDARD);
const PRESS_DOWN: Transition =
    Transition::timed(Duration::from_millis(80), Easing::Out(Curve::Cubic));
const PRESS_UP: Transition = Transition::spring(Spring::from_response(0.24, 0.72));
const PILL_WIDTH_TRANSITION: Transition = Transition::spring(Spring::from_response(0.26, 0.85));
const PILL_COLOR_TRANSITION: Transition =
    Transition::timed(Duration::from_millis(180), Easing::STANDARD);

const ACTION_RESPONSE: f32 = 0.24;
const ACTION_SPRING: Spring = Spring::from_response(ACTION_RESPONSE, 0.78);
const ENTER_SCALE: f32 = 0.45;
const MAX_EXITING: usize = 16;

fn impulse_velocity(peak: f32) -> f32 {
    peak * std::f32::consts::E * (2.0 * std::f32::consts::PI / ACTION_RESPONSE)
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

#[derive(Clone, Copy, Debug)]
struct ImpulseDepth {
    enter_drop: f32,
    min_drop: f32,
    max_lift: f32,
    unmax_dip: f32,
    launch_hop: f32,
    open_lift: f32,
    close_dip: f32,
}

impl ImpulseDepth {
    const fn for_density(density: BarDensity) -> Self {
        match density {
            BarDensity::Regular => Self {
                enter_drop: 10.0,
                min_drop: 3.5,
                max_lift: 2.5,
                unmax_dip: 1.8,
                launch_hop: 3.0,
                open_lift: 2.5,
                close_dip: 1.8,
            },
            BarDensity::Compact => Self {
                enter_drop: 6.0,
                min_drop: 2.0,
                max_lift: 1.5,
                unmax_dip: 1.0,
                launch_hop: 1.8,
                open_lift: 1.5,
                close_dip: 1.0,
            },
        }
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
    pub(crate) y_offset: f32,
    pub(crate) icon_scale: f32,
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
}

/// Snapshot of a departing application button still fading out.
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

#[derive(Clone, Debug)]
struct AppAnim {
    icon: String,
    x: Animated<f32>,
    y_offset: Animated<f32>,
    scale: Animated<f32>,
    scale_pulse: Animated<f32>,
    opacity: Animated<f32>,
    hover: Animated<f32>,
    press: Animated<f32>,
    selected: Animated<f32>,
    pill_width: Animated<f32>,
    pill_color: Animated<Rgba>,
    multi_alpha: Animated<f32>,
    pending_since: Option<Instant>,
}

#[derive(Clone, Copy)]
struct SlotTarget {
    x: f32,
    pill_width: f32,
    pill_color: Rgba,
    selected: f32,
    multi_alpha: f32,
    snap_x: bool,
    snap_all: bool,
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
            y_offset: Animated::new(0.0),
            scale: Animated::new(1.0),
            scale_pulse: Animated::new(0.0),
            opacity: Animated::new(1.0),
            hover: Animated::new(0.0),
            press: Animated::new(0.0),
            selected: Animated::new(selected),
            pill_width: Animated::new(pill_width),
            pill_color: Animated::new(pill_color),
            multi_alpha: Animated::new(multi_alpha),
            pending_since,
        }
    }

    fn entering(icon: String, x: f32, drop: f32, pending_since: Option<Instant>) -> Self {
        Self {
            icon,
            x: Animated::new(x),
            y_offset: Animated::new(drop),
            scale: Animated::new(ENTER_SCALE),
            scale_pulse: Animated::new(0.0),
            opacity: Animated::new(0.0),
            hover: Animated::new(0.0),
            press: Animated::new(0.0),
            selected: Animated::new(0.0),
            pill_width: Animated::new(0.0),
            pill_color: Animated::new(Rgba::TRANSPARENT),
            multi_alpha: Animated::new(0.0),
            pending_since,
        }
    }

    fn animate_into_slot(&mut self, target: SlotTarget) {
        let SlotTarget {
            x,
            pill_width,
            pill_color,
            selected,
            multi_alpha,
            snap_x,
            snap_all,
            now,
        } = target;
        if snap_all {
            self.x.snap(x);
            self.y_offset.snap(0.0);
            self.scale.snap(1.0);
            self.scale_pulse.snap(0.0);
            self.opacity.snap(1.0);
            self.selected.snap(selected);
            self.pill_width.snap(pill_width);
            self.pill_color.snap(pill_color);
            self.multi_alpha.snap(multi_alpha);
            return;
        }
        if snap_x {
            self.x.snap(x);
        } else {
            self.x.animate_to(x, &SLIDE, now);
        }
        self.y_offset.animate_to(0.0, &ENTER_SPRING, now);
        self.scale.animate_to(1.0, &ENTER_SPRING, now);
        self.opacity.animate_to(1.0, &ENTER_OPACITY, now);
        self.selected
            .animate_to(selected, &SELECTED_TRANSITION, now);
        self.pill_width
            .animate_to(pill_width, &PILL_WIDTH_TRANSITION, now);
        self.pill_color
            .animate_to(pill_color, &PILL_COLOR_TRANSITION, now);
        self.multi_alpha
            .animate_to(multi_alpha, &PILL_COLOR_TRANSITION, now);
    }

    fn start_exit(&mut self, drop: f32, now: Instant) {
        self.pending_since = None;
        self.y_offset.animate_to(drop, &EXIT_TRANSITION, now);
        self.scale.animate_to(ENTER_SCALE, &EXIT_TRANSITION, now);
        self.opacity.animate_to(0.0, &EXIT_TRANSITION, now);
        self.hover.animate_to(0.0, &EXIT_TRANSITION, now);
        self.press.animate_to(0.0, &EXIT_TRANSITION, now);
        self.selected.animate_to(0.0, &EXIT_TRANSITION, now);
        self.pill_width.animate_to(0.0, &EXIT_TRANSITION, now);
        self.pill_color
            .animate_to(Rgba::TRANSPARENT, &EXIT_TRANSITION, now);
        self.multi_alpha.animate_to(0.0, &EXIT_TRANSITION, now);
    }

    fn apply_impulse(&mut self, y_peak: f32, scale_peak: f32, now: Instant) {
        self.y_offset
            .impulse(impulse_velocity(y_peak), ACTION_SPRING, now);
        self.scale_pulse
            .impulse(impulse_velocity(scale_peak), ACTION_SPRING, now);
    }

    fn settle(&mut self, now: Instant) -> bool {
        let mut active = false;
        active |= self.x.settle(now);
        active |= self.y_offset.settle(now);
        active |= self.scale.settle(now);
        active |= self.scale_pulse.settle(now);
        active |= self.opacity.settle(now);
        active |= self.hover.settle(now);
        active |= self.press.settle(now);
        active |= self.selected.settle(now);
        active |= self.pill_width.settle(now);
        active |= self.pill_color.settle(now);
        active |= self.multi_alpha.settle(now);
        active
    }

    fn snap(&mut self) {
        self.x.snap(self.x.target());
        self.y_offset.snap(self.y_offset.target());
        self.scale.snap(self.scale.target());
        self.scale_pulse.snap(self.scale_pulse.target());
        self.opacity.snap(self.opacity.target());
        self.hover.snap(self.hover.target());
        self.press.snap(self.press.target());
        self.selected.snap(self.selected.target());
        self.pill_width.snap(self.pill_width.target());
        self.pill_color.snap(self.pill_color.target());
        self.multi_alpha.snap(self.multi_alpha.target());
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
        let presence_scale = self.scale.value(now).max(0.05);
        let pulse = self.scale_pulse.value(now);
        let press_scale = 1.0 - 0.14 * press;
        let icon_scale = (presence_scale * (1.0 + pulse) * press_scale).max(0.05);
        let press_drop = press
            * match density {
                BarDensity::Regular => 1.0,
                BarDensity::Compact => 0.5,
            };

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
            } else {
                let min_w = coordinate(density.pill_inactive_width());
                let max_w = coordinate(density.pill_active_width()) * 0.85;
                pill_width = min_w + (max_w - min_w) * wave;
                pill_color = theme.accent;
                pill_color.alpha *= 0.45 + 0.55 * wave;
            }
        }

        AppVisual {
            x: self.x.value(now),
            y_offset: self.y_offset.value(now) + press_drop,
            icon_scale,
            opacity: self.opacity.value(now).clamp(0.0, 1.0),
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
        self.hover.animate_to(hover_target, &HOVER_TRANSITION, now);
        let press_transition = if pressed { &PRESS_DOWN } else { &PRESS_UP };
        self.press.animate_to(press_target, press_transition, now);
    }

    fn set_selected(&mut self, selected: bool, snap: bool, now: Instant) {
        let target = f32::from(u8::from(selected));
        if snap {
            self.selected.snap(target);
        } else {
            self.selected.animate_to(target, &SELECTED_TRANSITION, now);
        }
    }

    fn settle(&mut self, now: Instant) -> bool {
        let mut active = false;
        active |= self.hover.settle(now);
        active |= self.press.settle(now);
        active |= self.selected.settle(now);
        active
    }

    fn snap(&mut self) {
        self.hover.snap(self.hover.target());
        self.press.snap(self.press.target());
        self.selected.snap(self.selected.target());
    }

    fn sample(&self, now: Instant) -> ChromeVisual {
        ChromeVisual {
            hover: self.hover.value(now).clamp(0.0, 1.0),
            press: self.press.value(now).clamp(0.0, 1.0),
            selected: self.selected.value(now).clamp(0.0, 1.0),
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
        let snap_x = snap_all || width != self.width;
        let depth = ImpulseDepth::for_density(density);

        if snap_all {
            self.exiting.clear();
        }

        let mut visible_keys = HashSet::with_capacity(bar.apps.len());
        let mut next_apps = HashMap::with_capacity(bar.apps.len());
        let mut next_group_windows = HashMap::with_capacity(bar.apps.len());
        let mut next_pending = HashSet::new();

        for slot in &bar.apps {
            let Some(group) = groups.get(slot.group) else {
                continue;
            };
            visible_keys.insert(group.key.clone());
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
                depth,
                snap_x,
                snap_all,
                now,
            );
            next_apps.insert(group.key.clone(), anim);
        }

        // Any group previously visible that is no longer in `bar.apps` starts exiting.
        for (key, mut departed) in self.apps.drain() {
            if snap_all || visible_keys.contains(&key) {
                continue;
            }
            departed.start_exit(depth.enter_drop, now);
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

        self.start.set_selected(start_open, snap_all, now);
        match bar.overflow {
            Some(rect) => {
                let target_x = coordinate(rect.x);
                match &mut self.overflow_x {
                    Some(x) if snap_x => x.snap(target_x),
                    Some(x) => x.animate_to(target_x, &SLIDE, now),
                    None => self.overflow_x = Some(Animated::new(target_x)),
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
        depth: ImpulseDepth,
        snap_x: bool,
        snap_all: bool,
        now: Instant,
    ) -> AppAnim {
        let target_x = coordinate(slot_x);
        let (pill_width, pill_color) = target_pill(group, theme, density);
        let selected = f32::from(u8::from(group.focused));
        let multi_alpha = f32::from(u8::from(group.windows.len() > 1));

        let mut anim = if let Some(mut existing) = self.apps.remove(&group.key) {
            existing.icon.clone_from(&group.icon);
            existing.pending_since = group.pending.then(|| existing.pending_since.unwrap_or(now));
            if !snap_all {
                let prev_count = self.prev_group_windows.get(&group.key).copied();
                let was_pending = self.prev_pending.contains(&group.key);
                apply_group_impulse(
                    &mut existing,
                    group,
                    curr_windows,
                    &self.prev_windows,
                    prev_count,
                    was_pending,
                    depth,
                    now,
                );
            }
            existing
        } else if let Some(idx) = self.exiting.iter().position(|item| item.key == group.key) {
            let mut revived = self.exiting.swap_remove(idx).anim;
            revived.icon.clone_from(&group.icon);
            revived.pending_since = group.pending.then_some(now);
            revived
        } else if snap_all {
            AppAnim::resting(
                group.icon.clone(),
                target_x,
                pill_width,
                pill_color,
                selected,
                multi_alpha,
                group.pending.then_some(now),
            )
        } else {
            AppAnim::entering(
                group.icon.clone(),
                target_x,
                depth.enter_drop,
                group.pending.then_some(now),
            )
        };

        anim.animate_into_slot(SlotTarget {
            x: target_x,
            pill_width,
            pill_color,
            selected,
            multi_alpha,
            snap_x,
            snap_all,
            now,
        });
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
                app.hover.animate_to(hover_target, &HOVER_TRANSITION, now);
                let press_transition = if is_pressed { &PRESS_DOWN } else { &PRESS_UP };
                app.press.animate_to(press_target, press_transition, now);
            }
        }
    }

    /// Keeps Start's active tile animation in sync when Start opens or closes without a full
    /// snapshot refresh.
    pub(crate) fn set_start_open(&mut self, open: bool, reduced_motion: bool, now: Instant) {
        self.start.set_selected(open, reduced_motion, now);
    }

    /// Advances settled animations, drops finished exiting ghosts, and returns whether any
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
            icon_scale: 1.0,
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

#[expect(
    clippy::too_many_arguments,
    reason = "diffing old and new window states for one group"
)]
fn apply_group_impulse(
    anim: &mut AppAnim,
    group: &TaskGroup,
    curr_windows: &HashMap<u64, WindowState>,
    prev_windows: &HashMap<u64, WindowState>,
    prev_count: Option<usize>,
    was_pending: bool,
    depth: ImpulseDepth,
    now: Instant,
) {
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
        anim.apply_impulse(depth.min_drop, -0.12, now);
    } else if unminimized {
        anim.apply_impulse(-depth.min_drop, 0.09, now);
    } else if maximized {
        anim.apply_impulse(-depth.max_lift, 0.12, now);
    } else if unmaximized {
        anim.apply_impulse(depth.unmax_dip, -0.08, now);
    } else if group.pending && !was_pending {
        anim.apply_impulse(-depth.launch_hop, 0.08, now);
    } else if let Some(prev) = prev_count {
        if group.windows.len() > prev {
            anim.apply_impulse(-depth.open_lift, 0.08, now);
        } else if group.windows.len() < prev {
            anim.apply_impulse(depth.close_dip, -0.06, now);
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

    #[test]
    fn entering_and_leaving_apps_animate_and_sibling_slides() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();

        let g1 = vec![group("one", &[1], true, false)];
        let s1 = snapshot(&[(1, "one", false, "floating")]);
        let bar1 = sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t0);
        // Initial sync snaps immediately.
        assert!(!anim.settle(t0, false));
        let start_x = bar1.apps[0].rect.x;

        // Add second app at t1: first app slides left, second app enters from below.
        let t1 = t0 + Duration::from_millis(20);
        let g2 = vec![
            group("one", &[1], false, false),
            group("two", &[2], true, false),
        ];
        let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
        let bar2 = sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t1);
        assert!(anim.settle(t1, false));

        let mid = t1 + Duration::from_millis(80);
        let v1 = anim.app_visual(
            &g2[0],
            bar2.apps[0].rect.x,
            &theme,
            BarDensity::Regular,
            false,
            mid,
        );
        assert!(v1.x < coordinate(start_x) && v1.x > coordinate(bar2.apps[0].rect.x));
        let v2 = anim.app_visual(
            &g2[1],
            bar2.apps[1].rect.x,
            &theme,
            BarDensity::Regular,
            false,
            mid,
        );
        assert!(v2.opacity > 0.0 && v2.opacity < 1.0);
        assert!(v2.icon_scale > ENTER_SCALE && v2.icon_scale < 1.05);

        // Remove second app: enters exiting list and fades out, then clears after settle.
        let t2 = t1 + Duration::from_millis(800);
        assert!(!anim.settle(t2, false));
        let bar3 = sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t2);
        let _ = bar3;
        let exiting = anim.exiting_slots(
            &theme,
            BarDensity::Regular,
            false,
            t2 + Duration::from_millis(60),
        );
        assert_eq!(exiting.len(), 1);
        assert!(exiting[0].visual.opacity < 1.0 && exiting[0].visual.opacity > 0.0);

        let _ = anim.settle(t2 + Duration::from_millis(200), false);
        assert!(
            anim.exiting_slots(
                &theme,
                BarDensity::Regular,
                false,
                t2 + Duration::from_millis(200)
            )
            .is_empty()
        );
        assert!(!anim.settle(t2 + Duration::from_millis(800), false));
    }

    #[test]
    fn revive_recovers_an_exiting_app() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g2 = vec![
            group("one", &[1], false, false),
            group("two", &[2], true, false),
        ];
        let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
        sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t0);

        let t1 = t0 + Duration::from_millis(20);
        let g1 = vec![group("one", &[1], true, false)];
        let s1 = snapshot(&[(1, "one", false, "floating")]);
        sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t1);
        assert_eq!(anim.exiting.len(), 1);

        let t2 = t1 + Duration::from_millis(40);
        sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t2);
        assert!(anim.exiting.is_empty());
        let v2 = anim.app_visual(
            &g2[1],
            0,
            &theme,
            BarDensity::Regular,
            false,
            t2 + Duration::from_millis(300),
        );
        assert!((v2.opacity - 1.0).abs() < 1e-3);
    }

    #[test]
    fn minimize_restore_and_maximize_produce_directional_impulses() {
        let t0 = Instant::now();
        let theme = Theme::new(ThemeOptions::default());
        let mut anim = TaskbarAnim::default();
        let g = vec![group("one", &[1], true, false)];
        let floating = snapshot(&[(1, "one", false, "floating")]);
        sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t0);

        let t_min = t0 + Duration::from_millis(20);
        let minimized = snapshot(&[(1, "one", true, "floating")]);
        sync_frame(&mut anim, &g, &minimized, BarDensity::Regular, false, t_min);
        let v_min = anim.app_visual(
            &g[0],
            0,
            &theme,
            BarDensity::Regular,
            false,
            t_min + Duration::from_millis(35),
        );
        assert!(
            v_min.y_offset > 1.0,
            "minimize dips down: {}",
            v_min.y_offset
        );
        assert!(
            v_min.icon_scale < 1.0,
            "minimize squashes: {}",
            v_min.icon_scale
        );

        let t_rest = t_min + Duration::from_millis(400);
        sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t_rest);
        let v_rest = anim.app_visual(
            &g[0],
            0,
            &theme,
            BarDensity::Regular,
            false,
            t_rest + Duration::from_millis(35),
        );
        assert!(
            v_rest.y_offset < -1.0,
            "unminimize lifts up: {}",
            v_rest.y_offset
        );
        assert!(
            v_rest.icon_scale > 1.0,
            "unminimize pops: {}",
            v_rest.icon_scale
        );

        let t_max = t_rest + Duration::from_millis(400);
        let maximized = snapshot(&[(1, "one", false, "maximized")]);
        sync_frame(&mut anim, &g, &maximized, BarDensity::Regular, false, t_max);
        let v_max = anim.app_visual(
            &g[0],
            0,
            &theme,
            BarDensity::Regular,
            false,
            t_max + Duration::from_millis(35),
        );
        assert!(v_max.y_offset < -0.8, "maximize lifts: {}", v_max.y_offset);
        assert!(
            v_max.icon_scale > 1.0,
            "maximize expands: {}",
            v_max.icon_scale
        );

        let t_unmax = t_max + Duration::from_millis(400);
        sync_frame(
            &mut anim,
            &g,
            &floating,
            BarDensity::Regular,
            false,
            t_unmax,
        );
        let v_unmax = anim.app_visual(
            &g[0],
            0,
            &theme,
            BarDensity::Regular,
            false,
            t_unmax + Duration::from_millis(35),
        );
        assert!(
            v_unmax.y_offset > 0.5,
            "unmaximize settles: {}",
            v_unmax.y_offset
        );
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
        anim.set_pointer(
            Some(&hit),
            Some(&hit),
            false,
            t0 + Duration::from_millis(10),
        );
        let pressed = anim.app_visual(
            &g[0],
            0,
            &theme,
            BarDensity::Compact,
            false,
            t0 + Duration::from_millis(90),
        );
        assert!(pressed.press > 0.9);
        assert!(pressed.icon_scale < 0.95);
        assert!(
            pressed.pill_width > 0.0,
            "pending pulses at the bottom pill"
        );
        assert!(pressed.pill_color.alpha > 0.3);

        // Pending stays active while waiting for window, reduced_motion disables animation frames.
        assert!(anim.settle(t0 + Duration::from_millis(500), false));
        assert!(!anim.settle(t0 + Duration::from_millis(500), true));
        sync_frame(
            &mut anim,
            &g,
            &snap,
            BarDensity::Compact,
            true,
            t0 + Duration::from_millis(600),
        );
        assert!(!anim.settle(t0 + Duration::from_millis(600), true));
    }
}
