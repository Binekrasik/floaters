//! The workspace overview: every window of the current workspace as a card on its own output, and
//! a strip of all workspaces along the bottom.
//!
//! One number, the progress, says how far the overview is open. A swipe sets it directly; the
//! shortcut and clicks glide it to an end. Everything drawn is a function of it: windows move
//! between their place on the desktop and their card, the strip rises, the cards appear
//! and the shell's panels fade. The compositor draws all of it itself, so following a finger
//! never waits on the shell.
//!
//! The windows are in front of everything else. Only a strip that stays while the overview closes
//! onto another workspace is in front of them, as it would be hidden otherwise.
//!
//! A card can be carried to a workspace in the strip, which moves its window there. While it is
//! carried it is only its window, in front of everything on every output.
//!
//! Whether the overview is *open* is separate from its progress. An open overview takes all
//! input. A swipe that opens it, or the glide that closes it, leaves input to the desktop.
mod accent;
mod hand;
mod layout;
mod material;
mod visuals;

use crate::{
    animation::{Glide, VisualRect, WORKSPACE_SWITCH_DURATION},
    config::schema::Animations,
    input::actions::Action,
    state::State,
};
use floaters_core::{OutputId, Rect, Side, WindowId, WindowManager, WorkspaceId};
use floaters_ui::press::Press as Push;
use hand::{Hand, Pose};
use layout::{HEADER_HEIGHT, Slot, Strip, contains};
use smithay::{
    backend::input::{ButtonState, TouchSlot},
    input::keyboard::keysyms,
    utils::{Logical, Point},
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
pub(crate) use visuals::View;

/// How long the overview takes to open or close, before `animations.duration_scale`.
pub(crate) const OVERVIEW_DURATION: Duration = Duration::from_millis(300);
/// How long cards and miniatures take to make room for each other, before the same scale.
const REARRANGE_DURATION: Duration = Duration::from_millis(200);
/// How long the strip stays once the desktop has slid to the workspace picked from it.
const STRIP_LINGER: Duration = Duration::from_millis(500);
/// How far the overview is open when the shell's panels have faded, so little of the strip rises
/// behind the taskbar.
const PANELS_GONE: f64 = 0.35;
/// How far a press moves before it drags the strip or a card instead of clicking.
const DRAG_THRESHOLD: f64 = 8.0;
/// Size of a carried window relative to a miniature.
const CARRIED_SIZE: f64 = 0.8;
/// How long a dropped window takes to settle in its miniature, before the same scale.
const LANDING_DURATION: Duration = Duration::from_millis(200);
/// How close to an end of the strip a carried window scrolls it, and how fast, per second.
const SCROLL_EDGE: f64 = 64.0;
const EDGE_SCROLL_SPEED: f64 = 900.0;
/// Size of a minimized window's image as its card fades in, relative to the final one.
const MINIMIZED_SCALE: f64 = 0.9;

const BTN_LEFT: u32 = 0x110;

/// What a point in the overview is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Window(WindowId),
    Close(WindowId),
    Workspace(WorkspaceId),
    NewWorkspace,
    /// The strip between its miniatures.
    Strip,
    /// None of the above, which closes the overview.
    Outside,
}
impl Hit {
    /// What a press on this pushes down.
    fn pushed(self) -> Option<Self> {
        match self {
            Self::Window(_) | Self::Workspace(_) | Self::NewWorkspace => Some(self),
            Self::Close(_) | Self::Strip | Self::Outside => None,
        }
    }
    fn is_on_strip(self) -> bool {
        matches!(self, Self::Workspace(_) | Self::NewWorkspace | Self::Strip)
    }
}

/// One window's card, which glides to a new slot when others come or go.
#[derive(Clone, Copy, Debug)]
struct Card {
    output: OutputId,
    workspace: WorkspaceId,
    from: Slot,
    slot: Slot,
    /// From 0, at `from`, to 1, at `slot`.
    moved: Glide,
}
impl Card {
    fn slot(&self, now: Instant) -> Slot {
        self.from.toward(self.slot, self.moved.sample(now))
    }
}

/// One output's workspace strip.
struct StripView {
    strip: Strip,
    /// Left edge of each miniature from the output's, before scrolling, in the order of the row.
    miniatures: Vec<(WorkspaceId, Glide)>,
    button: Glide,
    scroll: Glide,
}
impl StripView {
    fn scroll_limit(&self) -> f64 {
        self.strip.scroll_limit(self.miniatures.len())
    }
    fn miniature(&self, place: &Glide, progress: f64, now: Instant) -> VisualRect {
        self.strip
            .card(place.sample(now) - self.scroll.sample(now), progress)
    }
    fn button(&self, progress: f64, now: Instant) -> VisualRect {
        self.strip
            .button(self.button.sample(now) - self.scroll.sample(now), progress)
    }
}

/// A button, finger or pen held down on the overview.
struct Press {
    hit: Hit,
    output: OutputId,
    start: Point<f64, Logical>,
    last: Point<f64, Logical>,
    /// Whether it moved far enough to scroll the strip, so letting go clicks nothing.
    scrolls: bool,
}

/// A window that was just dropped on a workspace, settling in its miniature.
struct Landing {
    window: WindowId,
    output: OutputId,
    from: VisualRect,
    /// From 0, at `from`, to 1, in its place.
    landed: Glide,
}

#[derive(Default)]
pub(crate) struct Overview {
    open: bool,
    progress: Glide,
    /// Whether a swipe holds the progress.
    held: bool,
    /// How far the strip is up on its own account, after a workspace was picked from it.
    strip_hold: Glide,
    /// Windows in the order of their cards: the most recently used first when the overview
    /// appeared, then newer ones.
    order: Vec<WindowId>,
    cards: HashMap<WindowId, Card>,
    strips: HashMap<OutputId, StripView>,
    /// The workspace the strips last scrolled to.
    shown_workspace: Option<WorkspaceId>,
    /// The window the keyboard would activate.
    selected: Option<WindowId>,
    hover: Option<Hit>,
    press: Option<Press>,
    /// What sinks under the press, or comes back up after one.
    push: Option<Push<Hit>>,
    /// The card being carried, or flying back.
    hand: Option<Hand>,
    landing: Option<Landing>,
    /// The finger aiming at the overview and where it is. The pointer aims while this is `None`.
    touch: Option<(TouchSlot, Point<f64, Logical>)>,
    visuals: visuals::Visuals,
    accent: accent::Accent,
}

impl Overview {
    /// Whether the overview takes input, which it does from the moment it is asked to open until
    /// it is asked to close.
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }
    /// How far the overview is open, from 0 to 1.
    pub(crate) fn progress(&self, now: Instant) -> f64 {
        self.progress.sample(now).clamp(0.0, 1.0)
    }
    /// How much of the shell's panels shows, from 0 to 1.
    pub(crate) fn panel_opacity(&self, now: Instant) -> f64 {
        (1.0 - self.progress(now) / PANELS_GONE).max(0.0)
    }
    /// How far the strip is up, from 0 to 1.
    fn strip_progress(&self, now: Instant) -> f64 {
        self.progress(now).max(self.strip_hold.sample(now))
    }
    /// Whether the strip stays up while the rest of the overview closes. It is in front of the
    /// windows and panels then.
    pub(crate) fn strip_is_held(&self, now: Instant) -> bool {
        self.strip_hold.sample(now) > self.progress(now)
    }
    /// Keeps the strip up until the desktop has slid to another workspace and a little longer.
    fn hold_strip(&mut self, settings: &Animations, now: Instant) {
        let slide = WORKSPACE_SWITCH_DURATION.mul_f64(settings.duration_scale.max(0.0));
        self.strip_hold.set(self.strip_progress(now));
        // A glide that starts later rests until then.
        self.strip_hold
            .glide(0.0, OVERVIEW_DURATION, settings, now + slide + STRIP_LINGER);
    }
    /// Whether any part of the overview may show.
    pub(crate) fn is_showing(&self) -> bool {
        !self.order.is_empty() || !self.strips.is_empty()
    }

    /// Starts following `policy`, if it isn't yet.
    fn appear(&mut self, policy: &WindowManager, settings: &Animations, now: Instant) {
        if !self.is_showing() {
            self.accent.refresh();
            self.order = policy
                .windows()
                .rev()
                .map(floaters_core::Window::id)
                .collect();
            self.selected = policy.focused();
            self.sync(policy, settings, now);
        }
    }

    /// Drops everything once the overview is closed and nothing moves it.
    fn retire(&mut self, now: Instant) {
        if !self.open
            && !self.held
            && self.is_showing()
            && !self.progress.is_gliding(now)
            && self.progress.target() <= 0.0
            && !self.strip_hold.is_gliding(now)
        {
            self.vanish();
        }
    }

    /// Forgets everything but the accent.
    fn vanish(&mut self) {
        *self = Self {
            accent: std::mem::take(&mut self.accent),
            ..Self::default()
        };
    }

    /// Follows the desktop's windows, workspaces and outputs while the overview shows.
    fn sync(&mut self, policy: &WindowManager, settings: &Animations, now: Instant) {
        self.order.retain(|id| policy.window(*id).is_some());
        for window in policy.windows() {
            if !self.order.contains(&window.id()) {
                self.order.push(window.id());
            }
        }
        if self.hand.is_some_and(|hand| {
            policy
                .window(hand.window)
                .is_none_or(|window| window.workspace() != policy.workspace())
        }) {
            self.hand = None;
        }
        self.sync_cards(policy, settings, now);
        self.sync_strips(policy, settings, now);
        let selectable = |id: &WindowId| {
            policy
                .window(*id)
                .is_some_and(|window| window.workspace() == policy.workspace())
        };
        if !self.selected.as_ref().is_some_and(selectable) {
            self.selected = policy
                .focused()
                .or_else(|| self.order.iter().copied().find(selectable));
        }
    }

    fn sync_cards(&mut self, policy: &WindowManager, settings: &Animations, now: Instant) {
        let mut cards = HashMap::with_capacity(self.order.len());
        for output in policy.outputs() {
            let Some(bounds) = policy.output_bounds(output) else {
                continue;
            };
            for &workspace in policy.workspaces() {
                let ids: Vec<_> = self
                    .order
                    .iter()
                    .copied()
                    .filter(|id| {
                        policy.window(*id).is_some_and(|window| {
                            window.output() == output && window.workspace() == workspace
                        })
                    })
                    .collect();
                for (id, slot) in ids.iter().zip(layout::window_slots(bounds, ids.len())) {
                    let mut card = Card {
                        output,
                        workspace,
                        from: slot,
                        slot,
                        moved: Glide::at(1.0),
                    };
                    if let Some(old) = self.cards.get(id).filter(|old| old.output == output) {
                        if old.slot == slot {
                            (card.from, card.moved) = (old.from, old.moved);
                        } else {
                            card.from = old.slot(now);
                            card.moved = Glide::at(0.0);
                            card.moved.glide(1.0, REARRANGE_DURATION, settings, now);
                        }
                    }
                    cards.insert(*id, card);
                }
            }
        }
        self.cards = cards;
    }

    fn sync_strips(&mut self, policy: &WindowManager, settings: &Animations, now: Instant) {
        let workspaces = policy.workspaces();
        let moved = self
            .shown_workspace
            .replace(policy.workspace())
            .is_some_and(|shown| shown != policy.workspace());
        self.strips
            .retain(|output, _| policy.output_bounds(*output).is_some());
        for output in policy.outputs() {
            let Some(bounds) = policy.output_bounds(output) else {
                continue;
            };
            let strip = Strip::new(bounds.into());
            let (places, button) = strip.places(workspaces.len());
            let revealed = places
                .get(policy.workspace_index())
                .map_or(0.0, |place| strip.scroll_to(*place, workspaces.len()));
            let old = self
                .strips
                .remove(&output)
                .filter(|view| view.strip == strip);
            let view = if let Some(mut view) = old {
                let glide = |glide: &mut Glide, target: f64| {
                    if (glide.target() - target).abs() > f64::EPSILON {
                        glide.glide(target, REARRANGE_DURATION, settings, now);
                    }
                };
                let miniatures = workspaces
                    .iter()
                    .zip(places)
                    .map(|(id, place)| {
                        let known = view.miniatures.iter().find(|(known, _)| known == id);
                        let mut moving = known.map_or(Glide::at(place), |(_, moving)| *moving);
                        glide(&mut moving, place);
                        (*id, moving)
                    })
                    .collect();
                view.miniatures = miniatures;
                glide(&mut view.button, button);
                let scroll = if moved {
                    revealed
                } else {
                    view.scroll.target().clamp(0.0, view.scroll_limit())
                };
                glide(&mut view.scroll, scroll);
                view
            } else {
                StripView {
                    strip,
                    miniatures: workspaces
                        .iter()
                        .copied()
                        .zip(places.into_iter().map(Glide::at))
                        .collect(),
                    button: Glide::at(button),
                    scroll: Glide::at(revealed),
                }
            };
            self.strips.insert(output, view);
        }
    }

    /// Whether something moves on its own at `now`.
    fn is_gliding(&self, now: Instant) -> bool {
        self.progress.is_gliding(now)
            || self.strip_hold.is_gliding(now)
            || self
                .push
                .as_ref()
                .is_some_and(|push| push.is_animating(now))
            || self.hand.is_some_and(|hand| hand.is_gliding(now))
            || self
                .landing
                .as_ref()
                .is_some_and(|landing| landing.landed.is_gliding(now))
            || self.cards.values().any(|card| card.moved.is_gliding(now))
            || self.strips.values().any(|view| {
                view.scroll.is_gliding(now)
                    || view.button.is_gliding(now)
                    || view
                        .miniatures
                        .iter()
                        .any(|(_, place)| place.is_gliding(now))
            })
    }

    /// Where a window whose place on the desktop is `rest`, and which the desktop draws at
    /// `visual`, is drawn while the overview is `progress` of the way open. Transitions that
    /// move `visual` away from `rest` keep their effect on the card.
    pub(crate) fn place(
        &self,
        window: &floaters_core::Window,
        rest: Rect,
        visual: VisualRect,
        progress: f64,
        now: Instant,
    ) -> VisualRect {
        let Some(card) = self.cards.get(&window.id()) else {
            return visual;
        };
        let rest = VisualRect::from(rest);
        let slot = card.slot(now);
        let fitted = layout::fit(rest, slot.preview);
        let scale = fitted.w / rest.w;
        let on_card = VisualRect {
            x: fitted.x + (visual.x - rest.x) * scale,
            y: fitted.y + (visual.y - rest.y) * scale,
            w: visual.w * scale,
            h: visual.h * scale,
            opacity: visual.opacity,
        };
        let on_card = self.pose(window.id(), slot.frame, now).apply(on_card);
        if window.minimized() {
            // It has no place on the desktop to come from, so it appears on its card.
            let start = VisualRect {
                x: on_card.x + on_card.w * (1.0 - MINIMIZED_SCALE) / 2.0,
                y: on_card.y + on_card.h * (1.0 - MINIMIZED_SCALE) / 2.0,
                w: on_card.w * MINIMIZED_SCALE,
                h: on_card.h * MINIMIZED_SCALE,
                opacity: 0.0,
            };
            return layout::between(start, on_card, progress);
        }
        layout::between(visual, on_card, progress)
    }

    /// How a press shrinks `hit`, whose place is `rect`.
    fn pushed(&self, hit: Hit, rect: VisualRect, now: Instant) -> Pose {
        self.push
            .as_ref()
            .filter(|push| push.target() == hit)
            .map_or(Pose::REST, |push| {
                Pose::about(rect, f64::from(push.scale(now)))
            })
    }

    /// Where a press or a hand moved the card of `window` from its place, `frame`.
    fn pose(&self, window: WindowId, frame: VisualRect, now: Instant) -> Pose {
        let push = self.pushed(Hit::Window(window), frame, now);
        match &self.hand {
            Some(hand) if hand.window == window => hand.pose(frame, now).after(push),
            _ => push,
        }
    }

    /// The window that is carried or flies back, which is in front of everything else.
    pub(crate) fn in_hand(&self) -> Option<WindowId> {
        self.hand.map(|hand| hand.window)
    }

    /// Whether a pointer or finger carries a card.
    pub(crate) fn is_carrying(&self) -> bool {
        self.hand.is_some_and(|hand| hand.is_held())
    }

    /// Pushes down what is pressed while the press is still on it, and lets everything else up.
    fn follow_press(&mut self, settings: &Animations, now: Instant) {
        let pressed = self
            .press
            .as_ref()
            .filter(|press| !press.scrolls && self.hover == Some(press.hit))
            .and_then(|press| press.hit.pushed());
        let still = !settings.enabled || settings.duration_scale <= 0.0;
        Push::track(&mut self.push, pressed, still, now);
    }

    /// Takes the card of `window` from its place at the point `at`.
    fn pick_up(
        &mut self,
        window: &floaters_core::Window,
        at: Point<f64, Logical>,
        settings: &Animations,
        now: Instant,
    ) {
        let Some(card) = self.cards.get(&window.id()) else {
            return;
        };
        let Some(view) = self.strips.get(&card.output) else {
            return;
        };
        let slot = card.slot(now);
        let shown = layout::fit(window.geometry().into(), slot.preview);
        let (w, h) = view.strip.miniature;
        let scale = (CARRIED_SIZE * (w / shown.w).min(h / shown.h)).min(1.0);
        self.hand = Some(Hand::take(
            window.id(),
            slot.frame,
            at,
            scale,
            settings,
            now,
        ));
        self.press = None;
    }

    /// The workspace, new or not, that a carried window would move to when dropped at `point`,
    /// and the output whose strip it is on.
    fn drop_target(
        &self,
        policy: &WindowManager,
        point: Point<f64, Logical>,
        now: Instant,
    ) -> Option<(Hit, OutputId)> {
        let window = policy.window(self.hand.filter(Hand::is_held)?.window)?;
        let output = output_at(policy, point)?;
        let hit = self.hit(policy, point, now)?;
        let moves = match hit {
            Hit::Workspace(id) => (id, output) != (window.workspace(), window.output()),
            Hit::NewWorkspace => policy.can_move_to_new_workspace(window.id()),
            Hit::Window(_) | Hit::Close(_) | Hit::Strip | Hit::Outside => false,
        };
        moves.then_some((hit, output))
    }

    /// Scrolls a strip on its own while a carried window is near one of its ends, so workspaces
    /// out of view can be reached.
    fn scroll_at_edges(
        &mut self,
        policy: &WindowManager,
        point: Point<f64, Logical>,
        settings: &Animations,
        now: Instant,
    ) {
        let progress = self.strip_progress(now);
        for (output, view) in &mut self.strips {
            let area = view.strip.area(progress);
            let position = view.scroll.sample(now);
            let end = if output_at(policy, point) != Some(*output) || !contains(area, point) {
                None
            } else if point.x < area.x + SCROLL_EDGE {
                Some(0.0)
            } else if point.x > area.x + area.w - SCROLL_EDGE {
                Some(view.scroll_limit())
            } else {
                None
            };
            match end {
                Some(end) if (view.scroll.target() - end).abs() > f64::EPSILON => {
                    let time = Duration::from_secs_f64((end - position).abs() / EDGE_SCROLL_SPEED);
                    view.scroll.glide(end, time, settings, now);
                }
                Some(_) => {}
                None => view.scroll.set(position),
            }
        }
    }

    fn hit(&self, policy: &WindowManager, point: Point<f64, Logical>, now: Instant) -> Option<Hit> {
        let progress = self.strip_progress(now);
        let output = output_at(policy, point)?;
        if let Some(view) = self.strips.get(&output)
            && contains(view.strip.area(progress), point)
        {
            if contains(view.button(progress, now), point) {
                return Some(Hit::NewWorkspace);
            }
            return Some(
                view.miniatures
                    .iter()
                    .find(|(_, place)| contains(view.miniature(place, progress, now), point))
                    .map_or(Hit::Strip, |(id, _)| Hit::Workspace(*id)),
            );
        }
        let card = self.cards.iter().find(|(_, card)| {
            card.output == output
                && card.workspace == policy.workspace()
                && contains(card.slot(now).frame, point)
        });
        Some(card.map_or(Hit::Outside, |(id, card)| {
            if contains(card.slot(now).close(), point) {
                Hit::Close(*id)
            } else {
                Hit::Window(*id)
            }
        }))
    }

    /// Moves the strip of `output` by `distance`, following a finger or a wheel at once.
    fn scroll(&mut self, output: OutputId, distance: f64, now: Instant) {
        if let Some(view) = self.strips.get_mut(&output) {
            let scroll = (view.scroll.sample(now) + distance).clamp(0.0, view.scroll_limit());
            view.scroll.set(scroll);
        }
    }

    /// The card next to the selected one in the direction (`dx`, `dy`), on any output.
    fn neighbour(&self, policy: &WindowManager, dx: f64, dy: f64) -> Option<WindowId> {
        let centre = |card: &Card| {
            let frame = card.slot.frame;
            (frame.x + frame.w / 2.0, frame.y + frame.h / 2.0)
        };
        let selected = self.selected?;
        let (x, y) = centre(self.cards.get(&selected)?);
        self.cards
            .iter()
            .filter(|(id, card)| **id != selected && card.workspace == policy.workspace())
            .filter_map(|(id, card)| {
                let (cx, cy) = centre(card);
                let along = (cx - x) * dx + (cy - y) * dy;
                let across = ((cx - x) * dy).abs() + ((cy - y) * dx).abs();
                // Anything within a diagonal counts, the straightest and nearest first.
                (along > 1.0 && across <= along * 2.0).then_some((*id, along + 2.0 * across))
            })
            .min_by(|(_, a), (_, b)| a.total_cmp(b))
            .map(|(id, _)| id)
    }

    /// The card after the selected one, or before it, wrapping around.
    fn next(&self, policy: &WindowManager, backwards: bool) -> Option<WindowId> {
        let ids: Vec<_> = self
            .order
            .iter()
            .copied()
            .filter(|id| {
                self.cards
                    .get(id)
                    .is_some_and(|card| card.workspace == policy.workspace())
            })
            .collect();
        let current = ids.iter().position(|id| Some(*id) == self.selected);
        let index = match (current, backwards) {
            (None, false) => 0,
            (None | Some(0), true) => ids.len().checked_sub(1)?,
            (Some(index), true) => index - 1,
            (Some(index), false) => (index + 1) % ids.len(),
        };
        ids.get(index).copied()
    }
}

fn output_at(policy: &WindowManager, point: Point<f64, Logical>) -> Option<OutputId> {
    policy.outputs().find(|output| {
        policy
            .output_bounds(*output)
            .is_some_and(|bounds| bounds.contains(point.x, point.y))
    })
}

impl State {
    /// Whether nothing modal covers the desktop, so the overview and swipes may act on it.
    pub(crate) fn desktop_accepts_gestures(&self) -> bool {
        !self.is_locked()
            && !self.secure.is_active()
            && self.screenshot.is_none()
            && self.confirm.is_none()
            && self.recovery_prompt.is_none()
            && !self.switcher.is_open()
            && !self.is_window_operation_active()
    }

    pub(crate) fn toggle_overview(&mut self) {
        if self.overview.open {
            self.close_overview();
        } else {
            self.open_overview();
        }
    }

    pub(crate) fn open_overview(&mut self) {
        if !self.desktop_accepts_gestures() {
            return;
        }
        let now = Instant::now();
        let settings = self.animations.settings();
        self.overview.appear(&self.policy, settings, now);
        self.overview.held = false;
        self.overview
            .progress
            .glide(1.0, OVERVIEW_DURATION, settings, now);
        if !self.overview.open {
            self.overview.open = true;
            self.close_shell_popups();
            self.cancel_pointer_input();
        }
        self.overview_changed(now);
    }

    pub(crate) fn close_overview(&mut self) {
        let now = Instant::now();
        let settings = self.animations.settings();
        self.overview.held = false;
        self.overview.open = false;
        self.overview.hover = None;
        self.overview.press = None;
        self.overview.touch = None;
        if let Some(hand) = &mut self.overview.hand {
            hand.let_go(settings, now);
        }
        self.overview.follow_press(settings, now);
        self.overview
            .progress
            .glide(0.0, OVERVIEW_DURATION, settings, now);
        self.overview_changed(now);
    }

    /// Closes the overview while the desktop slides to the workspace just picked from the strip,
    /// which stays up to show where that is.
    fn close_overview_onto_workspace(&mut self) {
        self.configure_windows();
        self.overview
            .hold_strip(self.animations.settings(), Instant::now());
        self.close_overview();
    }

    /// Gives input to whoever has it now and shows the change.
    fn overview_changed(&mut self, now: Instant) {
        self.reconcile_focus();
        self.motion(self.pointer_location, self.clock.now().as_millis());
        self.run_animations(now);
        self.request_redraw();
        self.mark_ipc_dirty();
    }

    /// Takes the overview away at once, along with a swipe in progress, for something modal.
    pub(crate) fn dismiss_overview(&mut self) {
        self.abandon_swipe();
        if self.overview.is_showing() {
            self.overview.vanish();
            self.overview_changed(Instant::now());
        }
    }

    /// Lets a swipe take over the overview's progress, which it returns.
    pub(crate) fn grab_overview(&mut self, now: Instant) -> f64 {
        self.close_shell_popups();
        self.overview
            .appear(&self.policy, self.animations.settings(), now);
        self.overview.held = true;
        let progress = self.overview.progress(now);
        self.overview.progress.set(progress);
        progress
    }

    pub(crate) fn drag_overview(&mut self, progress: f64) {
        self.overview.progress.set(progress.clamp(0.0, 1.0));
        self.request_redraw();
    }

    /// Follows changes to windows, workspaces and outputs.
    pub(crate) fn sync_overview(&mut self) {
        if !self.overview.is_showing() {
            return;
        }
        let now = Instant::now();
        self.overview
            .sync(&self.policy, self.animations.settings(), now);
        self.overview_motion();
        self.run_animations(now);
        self.request_redraw();
    }

    /// Advances the overview. Returns whether it still moves.
    pub(crate) fn tick_overview(&mut self, now: Instant) -> bool {
        let overview = &mut self.overview;
        overview.follow_press(self.animations.settings(), now);
        overview
            .hand
            .take_if(|hand| !hand.is_held() && !hand.is_gliding(now));
        overview
            .landing
            .take_if(|landing| !landing.landed.is_gliding(now));
        if overview.is_carrying() {
            // The strip can scroll under a resting hand.
            self.follow_overview_aim(now);
        }
        let gliding = self.overview.is_gliding(now);
        if !gliding {
            self.overview.retire(now);
        }
        gliding
    }

    pub(crate) fn overview_key(&mut self, symbol: u32, shift: bool) {
        let selected = self.overview.selected;
        let next = match symbol {
            keysyms::KEY_Escape => {
                if self.overview.is_carrying() {
                    self.cancel_overview_press();
                } else {
                    self.close_overview();
                }
                return;
            }
            keysyms::KEY_Return | keysyms::KEY_KP_Enter => {
                match selected {
                    Some(id) => self.activate_from_overview(id),
                    None => self.close_overview(),
                }
                return;
            }
            keysyms::KEY_Delete | keysyms::KEY_F4 => {
                if let Some(id) = selected {
                    self.apply_action(Action::Close, Some(id));
                }
                return;
            }
            keysyms::KEY_Tab | keysyms::KEY_ISO_Left_Tab => self.overview.next(&self.policy, shift),
            keysyms::KEY_Left => self.overview.neighbour(&self.policy, -1.0, 0.0),
            keysyms::KEY_Right => self.overview.neighbour(&self.policy, 1.0, 0.0),
            keysyms::KEY_Up => self.overview.neighbour(&self.policy, 0.0, -1.0),
            keysyms::KEY_Down => self.overview.neighbour(&self.policy, 0.0, 1.0),
            _ => None,
        };
        if next.is_some() {
            self.overview.selected = next;
            self.request_redraw();
        }
    }

    fn activate_from_overview(&mut self, id: WindowId) {
        if let Err(error) = self.policy.focus(id) {
            tracing::debug!(?error, "activate overview selection");
        }
        self.shell_focus = None;
        self.configure_windows();
        // The closing overview already moves a minimized window from its card to its place.
        self.animations.settle_window(id);
        self.close_overview();
    }

    /// Where the finger on the overview, or else the pointer, aims. A stylus out of range leaves
    /// the pointer behind without a cursor, so it aims nowhere.
    fn overview_aim(&self) -> Option<Point<f64, Logical>> {
        match self.overview.touch {
            Some((_, point)) => Some(point),
            None if self.stylus.is_away() => None,
            None => Some(self.pointer_location),
        }
    }

    fn overview_target(&self, now: Instant) -> Option<Hit> {
        self.overview.hit(&self.policy, self.overview_aim()?, now)
    }

    /// Follows the pointer or finger: moves what it holds, and highlights what it is over.
    pub(crate) fn overview_motion(&mut self) {
        if !self.overview.open {
            return;
        }
        let now = Instant::now();
        if let Some(point) = self.overview_aim() {
            self.drag_in_overview(point, now);
        }
        self.follow_overview_aim(now);
        self.overview.follow_press(self.animations.settings(), now);
        self.run_animations(now);
    }

    /// Moves what the press at `point` holds: the strip, or a card that it takes along once it
    /// has moved far enough not to be a click.
    fn drag_in_overview(&mut self, point: Point<f64, Logical>, now: Instant) {
        if self.overview.is_carrying() {
            let settings = self.animations.settings();
            self.overview
                .scroll_at_edges(&self.policy, point, settings, now);
            if let Some(hand) = &mut self.overview.hand {
                hand.carry(point);
            }
            self.request_redraw();
            return;
        }
        let Some(press) = &mut self.overview.press else {
            return;
        };
        let (dx, dy) = (point.x - press.start.x, point.y - press.start.y);
        if press.hit.is_on_strip() {
            press.scrolls |= dx.abs() >= DRAG_THRESHOLD;
            if press.scrolls {
                let (output, distance) = (press.output, press.last.x - point.x);
                press.last = point;
                self.overview.scroll(output, distance, now);
                self.request_redraw();
            }
        } else if let Hit::Window(id) = press.hit
            && dx.hypot(dy) >= DRAG_THRESHOLD
            && let Some(window) = self.policy.window(id)
        {
            let (start, settings) = (press.start, self.animations.settings());
            self.overview.pick_up(window, start, settings, now);
            if let Some(hand) = &mut self.overview.hand {
                hand.carry(point);
            }
            self.update_pointer_cursor();
            self.request_redraw();
        }
    }

    /// Highlights what the pointer or finger is over, or where it would drop what it carries.
    fn follow_overview_aim(&mut self, now: Instant) {
        let hit = if self.overview.is_carrying() {
            self.overview_drop_target(now).map(|(hit, _)| hit)
        } else {
            self.overview_target(now)
        };
        if self.overview.hover != hit {
            self.overview.hover = hit;
            self.request_redraw();
        }
    }

    fn overview_drop_target(&self, now: Instant) -> Option<(Hit, OutputId)> {
        self.overview
            .drop_target(&self.policy, self.overview_aim()?, now)
    }

    /// Drops the carried card. Its window moves to the workspace under it, or the card flies back
    /// where there is none. The overview stays open for the next one.
    fn drop_in_overview(&mut self, now: Instant) {
        let target = self.overview_drop_target(now);
        let settings = self.animations.settings();
        let Some(id) = self.overview.in_hand() else {
            return;
        };
        let from = self.policy.window(id).map(|window| {
            let rest = window.geometry();
            let progress = self.overview.progress(now);
            self.overview
                .place(window, rest, rest.into(), progress, now)
        });
        let moved = match target {
            Some((Hit::Workspace(workspace), output)) => self
                .policy
                .move_to_workspace(id, workspace, output)
                .map(|()| Some(output)),
            Some((Hit::NewWorkspace, output)) => self
                .policy
                .move_to_new_workspace(id, output)
                .map(|moved| moved.then_some(output)),
            _ => Ok(None),
        };
        match (moved, from) {
            (Ok(Some(output)), Some(from)) => {
                let mut landed = Glide::at(0.0);
                landed.glide(1.0, LANDING_DURATION, settings, now);
                self.overview.hand = None;
                self.overview.landing = Some(Landing {
                    window: id,
                    output,
                    from,
                    landed,
                });
                self.configure_windows();
            }
            (result, _) => {
                if let Err(error) = result {
                    tracing::debug!(?error, "move a window to another workspace");
                }
                if let Some(hand) = &mut self.overview.hand {
                    hand.let_go(settings, now);
                }
            }
        }
        self.follow_overview_aim(now);
        self.update_pointer_cursor();
        self.run_animations(now);
        self.request_redraw();
    }

    /// Handles a pointer button, including a stylus tip that acts as one. Returns whether the
    /// open overview took it.
    pub(crate) fn overview_button(&mut self, button: u32, state: ButtonState) -> bool {
        if !self.overview.open {
            return false;
        }
        if button == BTN_LEFT && self.overview.touch.is_none() {
            match state {
                ButtonState::Pressed => self.overview_press(),
                ButtonState::Released => self.overview_release(),
            }
        }
        true
    }

    /// Scrolls the strip under the pointer by a wheel or two fingers. Returns whether the open
    /// overview took it. Vertical movement counts too, as most wheels have no other.
    pub(crate) fn overview_scroll(&mut self, horizontal: f64, vertical: f64) -> bool {
        if !self.overview.open {
            return false;
        }
        let distance = if horizontal.abs() > vertical.abs() {
            horizontal
        } else {
            vertical
        };
        if distance.is_finite()
            && let Some(output) = output_at(&self.policy, self.pointer_location)
        {
            self.overview.scroll(output, distance, Instant::now());
            self.overview_motion();
            self.request_redraw();
        }
        true
    }

    /// Starts a tap. The first finger down holds the overview until it lifts.
    pub(crate) fn overview_touch_down(&mut self, slot: TouchSlot, point: Point<f64, Logical>) {
        if self.overview.touch.is_none() && self.overview.press.is_none() {
            self.overview.touch = Some((slot, point));
            self.overview_press();
        }
    }

    pub(crate) fn overview_touch_motion(&mut self, slot: TouchSlot, point: Point<f64, Logical>) {
        if let Some((active, position)) = &mut self.overview.touch
            && *active == slot
        {
            *position = point;
            self.overview_motion();
        }
    }

    /// Completes the tap of the finger that started it.
    pub(crate) fn overview_touch_up(&mut self, slot: TouchSlot) {
        if self.overview.touch.is_some_and(|(held, _)| held == slot) {
            self.overview_release();
            self.overview.touch = None;
            self.overview_motion();
        }
    }

    /// Forgets a press that ended without a release, such as one that became a swipe.
    pub(crate) fn cancel_overview_press(&mut self) {
        if self.overview.press.is_some()
            || self.overview.touch.is_some()
            || self.overview.is_carrying()
        {
            self.overview.press = None;
            self.overview.touch = None;
            if let Some(hand) = &mut self.overview.hand {
                hand.let_go(self.animations.settings(), Instant::now());
            }
            self.update_pointer_cursor();
            self.overview_motion();
            self.request_redraw();
        }
    }

    fn overview_press(&mut self) {
        let now = Instant::now();
        let hit = self.overview_target(now);
        self.overview.hover = hit;
        if let Some(hit) = hit
            && let Some(point) = self.overview_aim()
            && let Some(output) = output_at(&self.policy, point)
        {
            self.overview.press = Some(Press {
                hit,
                output,
                start: point,
                last: point,
                scrolls: false,
            });
        }
        self.overview.follow_press(self.animations.settings(), now);
        self.run_animations(now);
        self.request_redraw();
    }

    /// Acts on the press when it ends on what it started on.
    fn overview_release(&mut self) {
        let now = Instant::now();
        if self.overview.is_carrying() {
            self.drop_in_overview(now);
            return;
        }
        let hit = self.overview_target(now);
        let Some(press) = self.overview.press.take() else {
            return;
        };
        self.overview.follow_press(self.animations.settings(), now);
        self.run_animations(now);
        self.request_redraw();
        if press.scrolls || Some(press.hit) != hit {
            return;
        }
        match press.hit {
            Hit::Window(id) => self.activate_from_overview(id),
            Hit::Close(id) => self.apply_action(Action::Close, Some(id)),
            Hit::Workspace(id) => {
                if self.policy.workspace() == id {
                    self.close_overview();
                } else {
                    self.policy.switch_workspace(id);
                    self.close_overview_onto_workspace();
                }
            }
            Hit::NewWorkspace => {
                if self.policy.create_workspace(Side::Right) {
                    self.close_overview_onto_workspace();
                } else {
                    self.close_overview();
                }
            }
            Hit::Outside => self.close_overview(),
            Hit::Strip => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strip_outlasts_the_switch_and_then_sinks() {
        let settings = Animations::default();
        let start = Instant::now();
        let mut overview = Overview {
            progress: Glide::at(1.0),
            ..Overview::default()
        };
        assert!(
            !overview.strip_is_held(start),
            "an open strip is behind windows"
        );
        overview.hold_strip(&settings, start);
        overview
            .progress
            .glide(0.0, OVERVIEW_DURATION, &settings, start);

        let sinks = start + WORKSPACE_SWITCH_DURATION + STRIP_LINGER;
        for now in [start + OVERVIEW_DURATION / 2, sinks] {
            assert!(overview.strip_is_held(now));
            assert!((overview.strip_progress(now) - 1.0).abs() < 1e-9);
            assert!(overview.is_gliding(now), "frames keep coming");
        }
        let gone = sinks + OVERVIEW_DURATION;
        let sinking = overview.strip_progress(sinks + OVERVIEW_DURATION / 2);
        assert!(sinking > 0.0 && sinking < 1.0);
        assert!(!overview.strip_is_held(gone) && !overview.is_gliding(gone));
    }

    /// An open overview of two windows on the first of two workspaces and one on the second, all
    /// on one output.
    fn open_overview() -> (WindowManager, Overview, [WindowId; 2], Instant) {
        const OUTPUT: OutputId = OutputId(1);
        let mut policy = WindowManager::new(32);
        let area = Rect::new(0, 0, 1920, 1080).unwrap();
        policy.add_output(OUTPUT, area).unwrap();
        let open = |policy: &mut WindowManager| {
            let place = Rect::new(100, 100, 600, 400).unwrap();
            policy
                .create_window(OUTPUT, policy.workspace(), place)
                .unwrap()
        };
        let windows = [open(&mut policy), open(&mut policy)];
        assert!(policy.create_workspace(Side::Right));
        open(&mut policy);
        policy.switch_workspace(policy.workspaces()[0]);
        let now = Instant::now();
        let mut overview = Overview {
            open: true,
            progress: Glide::at(1.0),
            ..Overview::default()
        };
        overview.appear(&policy, &Animations::default(), now);
        (policy, overview, windows, now)
    }

    fn centre(rect: VisualRect) -> Point<f64, Logical> {
        (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0).into()
    }

    #[test]
    fn a_carried_card_moves_its_window_to_the_workspace_below_it() {
        let settings = Animations::default();
        let (mut policy, mut overview, windows, now) = open_overview();
        for id in windows {
            // A window that lands in the same slot over there must not keep a card here.
            let slot = overview.cards[&id].slot;
            let window = policy.window(id).unwrap();
            overview.pick_up(window, centre(slot.preview), &settings, now);
            assert!(overview.is_carrying());
            let view = &overview.strips[&OutputId(1)];
            let miniature =
                |index: usize| centre(view.miniature(&view.miniatures[index].1, 1.0, now));
            let (own, other) = (miniature(0), miniature(1));
            let button = centre(view.button(1.0, now));
            let target = |point| {
                overview
                    .drop_target(&policy, point, now)
                    .map(|(hit, _)| hit)
            };
            assert_eq!(target(own), None, "it is there already");
            assert_eq!(target(centre(slot.preview)), None);
            assert_eq!(target(button), Some(Hit::NewWorkspace));
            let workspace = policy.workspaces()[1];
            assert_eq!(target(other), Some(Hit::Workspace(workspace)));

            overview.hand = None;
            policy
                .move_to_workspace(id, workspace, OutputId(1))
                .unwrap();
            overview.sync(&policy, &settings, now);
            assert_eq!(overview.cards[&id].workspace, workspace);
        }
    }

    #[test]
    fn a_long_strip_scrolls_while_a_card_is_near_its_end() {
        let settings = Animations::default();
        let (mut policy, mut overview, _, now) = open_overview();
        let place = Rect::new(0, 0, 300, 200).unwrap();
        while overview.strips[&OutputId(1)].scroll_limit() < EDGE_SCROLL_SPEED {
            policy.switch_workspace(*policy.workspaces().last().unwrap());
            policy.create_workspace(Side::Right);
            policy
                .create_window(OutputId(1), policy.workspace(), place)
                .unwrap_or_else(|error| panic!("{error:?}"));
            policy.switch_workspace(policy.workspaces()[0]);
            overview.sync(&policy, &settings, now);
        }
        let now = now + Duration::from_secs(1);
        let scroll = |overview: &Overview, now| overview.strips[&OutputId(1)].scroll.sample(now);
        overview.scroll_at_edges(&policy, (1900.0, 1000.0).into(), &settings, now);
        let soon = now + Duration::from_millis(400);
        let scrolled = scroll(&overview, soon);
        assert!(scrolled > 0.0);
        overview.scroll_at_edges(&policy, (1910.0, 1000.0).into(), &settings, soon);
        assert!(scroll(&overview, soon + Duration::from_millis(100)) > scrolled);
        // Leaving the end stops it where it is.
        overview.scroll_at_edges(&policy, (960.0, 1000.0).into(), &settings, soon);
        assert!((scroll(&overview, soon + Duration::from_secs(1)) - scrolled).abs() < 1e-9);
    }

    #[test]
    fn a_carried_card_is_dropped_when_its_workspace_goes_out_of_view() {
        let settings = Animations::default();
        let (mut policy, mut overview, [id, _], now) = open_overview();
        let window = policy.window(id).unwrap();
        overview.pick_up(window, (500.0, 400.0).into(), &settings, now);
        assert_eq!(overview.in_hand(), Some(id));
        policy.step_workspace(1);
        overview.sync(&policy, &settings, now);
        assert_eq!(overview.in_hand(), None);
    }

    #[test]
    fn only_a_press_that_is_still_on_its_target_pushes_it() {
        let settings = Animations::default();
        let (_, mut overview, [id, _], now) = open_overview();
        let later = now + Duration::from_secs(1);
        let frame = overview.cards[&id].slot.frame;
        let press = |hit| Press {
            hit,
            output: OutputId(1),
            start: (0.0, 0.0).into(),
            last: (0.0, 0.0).into(),
            scrolls: false,
        };
        overview.press = Some(press(Hit::Window(id)));
        overview.hover = Some(Hit::Window(id));
        overview.follow_press(&settings, now);
        overview.follow_press(&settings, later);
        assert!(overview.pose(id, frame, later).scale() < 0.97);
        overview.hover = Some(Hit::Outside);
        overview.follow_press(&settings, later);
        overview.follow_press(&settings, later + Duration::from_secs(5));
        assert_eq!(overview.pose(id, frame, later), Pose::REST);

        overview.press = Some(press(Hit::Close(id)));
        overview.hover = Some(Hit::Close(id));
        overview.follow_press(&settings, later);
        assert!(overview.push.is_none(), "the close button doesn't push");
    }

    #[test]
    fn the_strip_leaves_at_once_without_animations() {
        let settings = Animations {
            enabled: false,
            ..Animations::default()
        };
        let now = Instant::now();
        let mut overview = Overview {
            progress: Glide::at(1.0),
            ..Overview::default()
        };
        overview.hold_strip(&settings, now);
        overview
            .progress
            .glide(0.0, OVERVIEW_DURATION, &settings, now);
        assert!(overview.strip_progress(now) <= 0.0);
    }
}
