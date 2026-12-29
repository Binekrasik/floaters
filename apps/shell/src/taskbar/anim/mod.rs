//! Taskbar button and indicator animations driven by snapshot diffs and pointer state.
//!
//! Animated values interpolate purely for rendering in [`taskbar::paint`](super::paint::paint); hit
//! testing, accessibility trees and compositor minimize targets continue to use the discrete
//! [`BarLayout`] rectangles.
//!
//! # Motion
//!
//! Icons move along arcs timed as under gravity: a rise slows into its peak, hangs there for a
//! moment and falls back faster, and the icon gives a little as it touches down instead of
//! bouncing. Each motion is one keyframed [`Gesture`](crate::taskbar::anim::motion::Gesture), and a new one starts from wherever the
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
//! The controls at the bar's end, from the tray to the clock, and each icon of the status area
//! glide to their places along one curve, so they move in step. [`glide`] describes how they come
//! and go.
//!
//! Holding any pointer button on a control shrinks its icon about the icon's own centre, and the
//! release brings it back on a nearly critically damped spring. The press is a scale apart from the
//! gestures' poses and never moves anything, so it combines with whichever gesture is playing.
mod glide;
mod icon;
mod motion;
#[cfg(test)]
mod tests;

use super::BarHit;
use crate::{
    model::groups::{GroupKey, TaskGroup},
    status::{Arrangement, Mark, MarkKey, Section},
    tray::TrayIcon,
    ui::layout::{BarDensity, BarLayout},
};
use floaters_ipc::Snapshot;
pub(crate) use glide::Placement;
use glide::{GLIDE, Glides, Span};
use icon::{AppAnim, ChromeAnim, ExitingApp, SlotTarget, WindowState, group_kick, target_pill};
pub(crate) use icon::{AppVisual, ChromeVisual};
use motion::Depth;
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};
use thornyui::{
    Theme,
    anim::{Curve, Easing, Spring, Transition},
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

/// Snapshot of a departing application button still on its way out.
pub(crate) struct ExitingSlot<'a> {
    pub(crate) icon: &'a str,
    pub(crate) slot_width: u32,
    pub(crate) visual: AppVisual,
}

/// A control at the bar's end of which there is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Control {
    Chevron,
    Section(Section),
    Clock,
}

/// Inputs to [`TaskbarAnim::sync`].
#[derive(Clone, Copy)]
pub(crate) struct SyncInput<'a> {
    pub(crate) groups: &'a [TaskGroup],
    pub(crate) bar: &'a BarLayout,
    /// The address and icon of each pinned tray item, in order; `bar` may have room for fewer.
    pub(crate) tray: &'a [(String, TrayIcon)],
    pub(crate) sound: &'a Arrangement,
    pub(crate) system: &'a Arrangement,
    pub(crate) snapshot: &'a Snapshot,
    pub(crate) theme: &'a Theme,
    pub(crate) density: BarDensity,
    pub(crate) width: u32,
    pub(crate) start_open: bool,
    pub(crate) reduced_motion: bool,
    pub(crate) now: Instant,
}

/// Per-panel animation state for taskbar chrome and application buttons.
#[derive(Default)]
pub(crate) struct TaskbarAnim {
    initialized: bool,
    workspace: u32,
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
    /// The status area's sound section, selected while the sound panel is open.
    sound: ChromeAnim,
    /// The status area's other section.
    system: ChromeAnim,
    /// Tray icons by address, kept while they move or stay lit.
    tray: HashMap<String, ChromeAnim>,
    overflow_place: Glides<(), ()>,
    controls: Glides<Control, ()>,
    /// The tray icons on the bar by address.
    tray_places: Glides<String, TrayIcon>,
    sound_marks: Glides<MarkKey, Mark>,
    system_marks: Glides<MarkKey, Mark>,
    rtl: bool,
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
            ..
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
        self.overflow_place.sync(
            bar.overflow.map(|rect| ((), (), rect.into())),
            slide.as_ref(),
            now,
        );
        self.sync_end_controls(&input);

        self.initialized = width > 0;
        self.workspace = snapshot.workspace;
        self.width = width;
        self.density = density;
        self.prev_windows = curr_windows;
        self.prev_group_windows = next_group_windows;
        self.prev_pending = next_pending;
    }

    /// Sends the tray, the status area and the clock to their places. Unlike the application
    /// buttons, they are the same on every workspace, so switching doesn't put them in place.
    fn sync_end_controls(&mut self, input: &SyncInput<'_>) {
        let SyncInput {
            bar,
            tray,
            sound,
            system,
            theme,
            density,
            width,
            reduced_motion,
            now,
            ..
        } = *input;
        let rtl = theme.is_rtl();
        let same_bar =
            self.initialized && width == self.width && density == self.density && rtl == self.rtl;
        let glide = (same_bar && !reduced_motion).then_some(GLIDE);
        let motion = glide.as_ref();
        self.rtl = rtl;

        let controls = [
            (Control::Chevron, bar.chevron),
            (Control::Section(Section::Sound), bar.sound),
            (Control::Section(Section::System), bar.system),
            (Control::Clock, bar.clock),
        ];
        let shown = controls
            .into_iter()
            .filter_map(|(control, rect)| Some((control, (), rect?.into())));
        self.controls.sync(shown, motion, now);

        let icons = tray
            .iter()
            .zip(&bar.tray)
            .map(|((address, icon), rect)| (address.clone(), icon.clone(), (*rect).into()));
        self.tray_places.sync(icons, motion, now);

        for (marks, slot, arrangement) in [
            (&mut self.sound_marks, bar.sound, sound),
            (&mut self.system_marks, bar.system, system),
        ] {
            let places = slot.into_iter().flat_map(|slot| {
                arrangement.marks.iter().map(move |mark| {
                    let x = if rtl {
                        coordinate(slot.right()) - mark.start - mark.width
                    } else {
                        coordinate(slot.x) + mark.start
                    };
                    let width = mark.width;
                    (mark.key, mark.mark, Span { x, width })
                })
            });
            marks.sync(places, motion, now);
        }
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
        let sound = BarHit::Status(Section::Sound);
        self.sound.set_pointer(
            hovered == Some(&sound),
            active_press(&sound),
            reduced_motion,
            now,
        );
        // It opens nothing, so it doesn't answer a press.
        let system = BarHit::Status(Section::System);
        self.system
            .set_pointer(hovered == Some(&system), false, reduced_motion, now);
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

    /// Lights the status area's sound section while the sound panel is open above it.
    pub(crate) fn set_sound_open(&mut self, open: bool, reduced_motion: bool, now: Instant) {
        if (self.sound.selected.target() > 0.5) != open {
            self.sound.set_selected(open, reduced_motion, 0.0, now);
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
        active |= self.sound.settle(now);
        active |= self.system.settle(now);
        // An icon at rest and unlit needs no state; it starts from rest when lit again.
        self.tray.retain(|_, icon| {
            let moving = icon.settle(now);
            active |= moving;
            moving || icon.hover.target() > 0.0 || icon.press.target() > 0.0
        });
        active |= self.overflow_place.settle(now);
        active |= self.controls.settle(now);
        active |= self.tray_places.settle(now);
        active |= self.sound_marks.settle(now);
        active |= self.system_marks.settle(now);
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
        self.sound.snap();
        self.system.snap();
        for icon in self.tray.values_mut() {
            icon.snap();
        }
        self.overflow_place.snap();
        self.controls.snap();
        self.tray_places.snap();
        self.sound_marks.snap();
        self.system_marks.snap();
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

    pub(crate) fn section_visual(&self, section: Section, now: Instant) -> ChromeVisual {
        match section {
            Section::Sound => self.sound.sample(now),
            Section::System => self.system.sample(now),
        }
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

    /// Where the overflow button is drawn, also while it fades out.
    pub(crate) fn overflow_placement(&self, now: Instant) -> Option<Placement> {
        self.overflow_place.placement(&(), now)
    }

    /// Where `control` is drawn, also while it fades out.
    pub(crate) fn control_placement(&self, control: Control, now: Instant) -> Option<Placement> {
        self.controls.placement(&control, now)
    }

    /// The address, icon and place of each tray icon on the bar, the ones fading out included.
    pub(crate) fn tray_icons(
        &self,
        now: Instant,
    ) -> impl Iterator<Item = (&str, &TrayIcon, Placement)> {
        self.tray_places
            .iter(now)
            .map(|(address, icon, place)| (address.as_str(), icon, place))
    }

    /// The marks of a status section and their places, the ones fading out included.
    pub(crate) fn section_marks(
        &self,
        section: Section,
        now: Instant,
    ) -> impl Iterator<Item = (Mark, Placement)> {
        let marks = match section {
            Section::Sound => &self.sound_marks,
            Section::System => &self.system_marks,
        };
        marks.iter(now).map(|(_, mark, place)| (*mark, place))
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
            moves: false,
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
