//! The workspace overview: every window of the current workspace as a card on its own output, and
//! a strip of all workspaces along the bottom.
//!
//! One number, the progress, says how far the overview is open. A swipe sets it directly; the
//! shortcut and clicks glide it to an end. Everything drawn is a function of it: windows move
//! between their place on the desktop and their card, the strip rises, the cards appear
//! and the shell's panels fade. The compositor draws all of it itself, so following a finger
//! never waits on the shell.
//!
//! The cards of each workspace form a circle on an endless plane, which is dragged around and
//! zoomed. See [`circle`], [`canvas`] and, for the input that does it, [`gestures`]. The strip is in front of it and tucks
//! itself away while the plane is dragged. Switching workspaces, from the strip or not, leaves the
//! overview open.
//!
//! A card can be carried to a workspace in the strip, which moves its window there. While it is
//! carried it is only its window, in front of everything on every output. A button picks it up by
//! dragging it, a finger only after it rested on it for a moment, as it drags the plane otherwise.
//!
//! A workspace can be carried along the strip to another place in the row, and the button for a new
//! one gives one to carry. See [`strip`].
//!
//! Whether the overview is *open* is separate from its progress. An open overview takes all
//! input. A swipe that opens it, or the glide that closes it, leaves input to the desktop.
mod canvas;
mod circle;
mod covered;
mod gestures;
mod hand;
mod layout;
mod material;
mod outline;
mod strip;
mod visuals;

use crate::{
    animation::{Glide, VisualRect},
    config::schema::Animations,
    input::actions::Action,
    overlays::appearance::accent,
    state::State,
};
use canvas::Canvas;
use floaters_core::{OutputId, Rect, Side, WindowId, WindowManager, WorkspaceId};
use floaters_ui::{appearance::Appearance, press::Press as Push};
use gestures::Grasp;
use hand::{Carried, Hand, Pose};
use layout::{HEADER_HEIGHT, Slot, contains};
use outline::Outline;
use smithay::{
    backend::input::{ButtonState, TouchSlot},
    input::keyboard::keysyms,
    utils::{Logical, Point},
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use strip::StripView;
use thornyui::Rgba;
pub(crate) use visuals::View;

/// How long the overview takes to open or close, before `animations.duration_scale`.
pub(crate) const OVERVIEW_DURATION: Duration = Duration::from_millis(300);
/// How long cards take to make room for each other, before the same scale.
const REARRANGE_DURATION: Duration = Duration::from_millis(200);
/// How far the overview is open when the shell's panels have faded, so little of the strip rises
/// behind the taskbar.
const PANELS_GONE: f64 = 0.35;
/// How far a press moves before it drags the strip, a workspace or a card instead of clicking.
const DRAG_THRESHOLD: f64 = 8.0;
/// How long a finger rests on a card until it picks it up instead of dragging the plane.
const HOLD: Duration = Duration::from_millis(400);
/// Size of a carried window relative to a miniature.
const CARRIED_SIZE: f64 = 0.8;
/// How long a dropped window takes to settle in its miniature, before the same scale.
const LANDING_DURATION: Duration = Duration::from_millis(200);
/// Size of a minimized window's image as its card fades in, relative to the final one.
const MINIMIZED_SCALE: f64 = 0.9;
/// Below this magnification cards are too small for their icon, title and close button.
const LEGIBLE_ZOOM: f64 = 0.45;

const BTN_LEFT: u32 = 0x110;
const BTN_MIDDLE: u32 = 0x112;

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
}

/// One window's card, which glides to a new slot on the plane when others come or go.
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

/// A window that was just dropped on a workspace, settling in its miniature.
struct Landing {
    window: WindowId,
    output: OutputId,
    from: VisualRect,
    /// From 0, at `from`, to 1, in its place.
    landed: Glide,
}

/// A button, finger or pen held down on the overview.
struct Press {
    hit: Hit,
    output: OutputId,
    since: Instant,
    start: Point<f64, Logical>,
    last: Point<f64, Logical>,
    /// Whether it moved far enough to scroll the strip, so letting go clicks nothing.
    scrolls: bool,
}

#[derive(Default)]
pub(crate) struct Overview {
    open: bool,
    progress: Glide,
    /// Whether a swipe holds the progress.
    held: bool,
    /// Windows in the order of their cards: the most recently used first when the overview
    /// appeared, then newer ones.
    order: Vec<WindowId>,
    cards: HashMap<WindowId, Card>,
    /// The view over the cards of each workspace on each output.
    canvases: HashMap<(OutputId, WorkspaceId), Canvas>,
    /// What holds one of them.
    grasp: Option<Grasp>,
    strips: HashMap<OutputId, StripView>,
    /// The workspaces that have a place in the strips, left to right: all there are, and gone ones
    /// that haven't left yet.
    row: Vec<WorkspaceId>,
    outline: Outline,
    /// The workspace the strips last scrolled to.
    shown_workspace: Option<WorkspaceId>,
    /// The window the keyboard would activate.
    selected: Option<WindowId>,
    hover: Option<Hit>,
    press: Option<Press>,
    /// What sinks under the press, or comes back up after one.
    push: Option<Push<Hit>>,
    /// The card or workspace being carried, or flying back.
    hand: Option<Hand>,
    landing: Option<Landing>,
    /// Where in the row, among the other workspaces, the carried one would be dropped.
    gap: Option<usize>,
    /// The finger aiming at the overview and where it is. The pointer aims while this is `None`.
    touch: Option<(TouchSlot, Point<f64, Logical>)>,
    /// A second finger, which zooms together with the first.
    second_touch: Option<(TouchSlot, Point<f64, Logical>)>,
    visuals: visuals::Visuals,
    /// The shell's accent, which outlines the selected card and the current workspace.
    accent: Accent,
}

/// The shell's default accent until `shell.toml` was read.
#[derive(Clone, Copy)]
struct Accent(Rgba);

impl Default for Accent {
    fn default() -> Self {
        Self(accent(Appearance::default()))
    }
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
    /// Whether any part of the overview may show.
    pub(crate) fn is_showing(&self) -> bool {
        !self.order.is_empty() || !self.strips.is_empty()
    }

    pub(crate) fn set_accent(&mut self, color: Rgba) {
        self.accent = Accent(color);
    }

    /// Starts following `policy`, if it isn't yet.
    fn appear(&mut self, policy: &WindowManager, settings: &Animations, now: Instant) {
        if !self.is_showing() {
            self.order = policy
                .windows()
                .rev()
                .map(floaters_core::Window::id)
                .collect();
            self.selected = policy.focused();
            self.outline = Outline::around(policy.workspace());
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
        {
            self.vanish();
        }
    }

    /// Forgets everything but the accent.
    fn vanish(&mut self) {
        *self = Self {
            accent: self.accent,
            ..Self::default()
        };
    }

    /// Follows the desktop's windows, workspaces and outputs while the overview shows.
    fn sync(&mut self, policy: &WindowManager, settings: &Animations, now: Instant) {
        self.close_gaps(policy);
        for window in policy.windows() {
            if !self.order.contains(&window.id()) {
                self.order.push(window.id());
            }
        }
        let in_view = self.hand.is_none_or(|hand| match hand.carried {
            Carried::Workspace(id) => policy.workspaces().contains(&id),
            Carried::NewWorkspace => true,
            Carried::Window(id) => policy
                .window(id)
                .is_some_and(|window| window.workspace() == policy.workspace()),
        });
        if !in_view {
            self.hand = None;
            self.gap = None;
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

    /// Gives the place of each window that is gone or moved to another plane to the last card beside
    /// it, the farthest out, so that the others stay where they are.
    fn close_gaps(&mut self, policy: &WindowManager) {
        let plane = |id: &WindowId| self.cards.get(id).map(|card| (card.output, card.workspace));
        let remains = |id: &WindowId| {
            policy.window(*id).is_some_and(|window| {
                plane(id).is_none_or(|here| here == (window.output(), window.workspace()))
            })
        };
        let mut index = 0;
        while let Some(id) = self.order.get(index) {
            if remains(id) {
                index += 1;
                continue;
            }
            let here = plane(id);
            let last = self.order[index + 1..]
                .iter()
                .rposition(|other| remains(other) && plane(other) == here);
            if let Some(last) = last {
                self.order[index] = self.order.remove(index + 1 + last);
            } else {
                self.order.remove(index);
            }
        }
    }

    fn sync_cards(&mut self, policy: &WindowManager, settings: &Animations, now: Instant) {
        let mut cards = HashMap::with_capacity(self.order.len());
        let mut canvases = HashMap::with_capacity(self.canvases.len());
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
                let (slots, plane) = layout::plane(bounds, ids.len());
                let canvas = match self.canvases.remove(&(output, workspace)) {
                    Some(mut canvas) => {
                        canvas.arrange(plane, settings, now);
                        canvas
                    }
                    None => Canvas::new(plane),
                };
                canvases.insert((output, workspace), canvas);
                for (id, slot) in ids.iter().zip(slots) {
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
        self.canvases = canvases;
    }

    /// The view over the cards of `card`'s workspace on its output.
    fn canvas_of(&self, card: &Card) -> Option<&Canvas> {
        self.canvases.get(&(card.output, card.workspace))
    }

    /// How far the strip of `view` is up, from 0 to 1, tucked away or not.
    fn raised(&self, view: &StripView, now: Instant) -> f64 {
        view.raised(self.progress(now), now)
    }

    /// Whether something moves on its own at `now`.
    fn is_gliding(&self, now: Instant) -> bool {
        self.progress.is_gliding(now)
            || self
                .push
                .as_ref()
                .is_some_and(|push| push.is_animating(now))
            || self.hand.is_some_and(|hand| hand.is_gliding(now))
            || self.cards.values().any(|card| card.moved.is_gliding(now))
            || self.canvases.values().any(|canvas| canvas.is_moving(now))
            || self.outline.is_gliding(now)
            || self.is_held_down()
            || self
                .landing
                .as_ref()
                .is_some_and(|landing| landing.landed.is_gliding(now))
            || self.strips.values().any(|view| view.is_gliding(now))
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
        let Some(pose) = self.pose(window.id(), card, now) else {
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
        let on_card = pose.apply(on_card);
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

    /// Where the view over the cards, a press and a hand put what is on the plane at the `card` of
    /// `window`.
    fn pose(&self, window: WindowId, card: &Card, now: Instant) -> Option<Pose> {
        let view = self.canvas_of(card)?.pose(now);
        let frame = view.apply(card.slot(now).frame);
        let pushed = self.pushed(Hit::Window(window), frame, now).after(view);
        Some(match &self.hand {
            Some(hand) if hand.carried == Carried::Window(window) => {
                hand.pose(frame, now).after(pushed)
            }
            _ => pushed,
        })
    }

    /// The window that is carried or flies back, which is in front of everything else.
    pub(crate) fn in_hand(&self) -> Option<WindowId> {
        match self.hand?.carried {
            Carried::Window(id) => Some(id),
            Carried::Workspace(_) | Carried::NewWorkspace => None,
        }
    }

    /// Whether a finger rests on a card and picks it up unless it moves before.
    fn is_held_down(&self) -> bool {
        self.touch.is_some()
            && self
                .press
                .as_ref()
                .is_some_and(|press| matches!(press.hit, Hit::Window(_)))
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
        let (Some(strip), Some(canvas)) = (self.strips.get(&card.output), self.canvas_of(card))
        else {
            return;
        };
        let slot = card.slot(now);
        let view = canvas.pose(now);
        let shown = view.apply(layout::fit(window.geometry().into(), slot.preview));
        let (w, h) = strip.strip.miniature;
        let scale = (CARRIED_SIZE * (w / shown.w).min(h / shown.h)).min(1.0);
        self.hand = Some(Hand::take(
            Carried::Window(window.id()),
            card.output,
            view.apply(slot.frame),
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
        let window = policy.window(self.in_hand().filter(|_| self.is_carrying())?)?;
        let output = output_at(policy, point)?;
        let hit = self.hit(policy, point, now)?;
        let moves = match hit {
            Hit::Workspace(id) => (id, output) != (window.workspace(), window.output()),
            Hit::NewWorkspace => policy.can_create_workspace(Side::Right),
            Hit::Window(_) | Hit::Close(_) | Hit::Strip | Hit::Outside => false,
        };
        moves.then_some((hit, output))
    }

    /// Whether a pointer or finger carries a card or a workspace.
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

    fn hit(&self, policy: &WindowManager, point: Point<f64, Logical>, now: Instant) -> Option<Hit> {
        let output = output_at(policy, point)?;
        if let Some(view) = self.strips.get(&output) {
            let raised = self.raised(view, now);
            if contains(view.strip.area(raised), point) {
                if contains(view.button(raised, now), point) {
                    return Some(Hit::NewWorkspace);
                }
                return Some(
                    view.miniatures
                        .iter()
                        .filter(|miniature| policy.workspaces().contains(&miniature.workspace))
                        .find(|miniature| contains(view.place(miniature, raised, now), point))
                        .map_or(Hit::Strip, |miniature| Hit::Workspace(miniature.workspace)),
                );
            }
        }
        let canvas = self.canvases.get(&(output, policy.workspace()))?;
        let point = canvas.point_at(point, now);
        let card = self.cards.iter().find(|(_, card)| {
            card.output == output
                && card.workspace == policy.workspace()
                && contains(card.slot(now).frame, point)
        });
        Some(card.map_or(Hit::Outside, |(id, card)| {
            if canvas.zoom(now) >= LEGIBLE_ZOOM && contains(card.slot(now).close(), point) {
                Hit::Close(*id)
            } else {
                Hit::Window(*id)
            }
        }))
    }

    /// Selects `window` and moves the view until its card is in it.
    fn select(&mut self, window: WindowId, settings: &Animations, now: Instant) {
        self.selected = Some(window);
        if let Some(card) = self.cards.get(&window)
            && let Some(canvas) = self.canvases.get_mut(&(card.output, card.workspace))
        {
            canvas.reveal(card.slot.frame, settings, now);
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
        self.follow_look_in_overview();
        let settings = self.animations.settings();
        self.overview.appear(&self.policy, settings, now);
        self.overview.held = false;
        self.overview
            .progress
            .glide(1.0, OVERVIEW_DURATION, settings, now);
        if !self.overview.open {
            self.overview.open = true;
            self.close_shell_popups();
            self.give_pointer_to_overlay();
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
        self.overview.second_touch = None;
        self.overview.drop_canvas(settings, now);
        self.overview.let_go(&self.policy, settings, now);
        self.overview.follow_press(settings, now);
        self.overview
            .progress
            .glide(0.0, OVERVIEW_DURATION, settings, now);
        self.overview_changed(now);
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

    /// Reads the shell's look again when the overview is about to appear.
    fn follow_look_in_overview(&self) {
        if !self.overview.is_showing() {
            self.look.refresh();
        }
    }

    /// Lets a swipe take over the overview's progress, which it returns.
    pub(crate) fn grab_overview(&mut self, now: Instant) -> f64 {
        self.close_shell_popups();
        self.follow_look_in_overview();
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
        self.overview.sync_outline(
            &self.policy,
            self.animations.slide.offset(now),
            self.animations.settings(),
            now,
        );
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
        overview.untuck_strips(self.animations.settings(), now);
        let repaints = overview.follow_zooms(now);
        overview.sequence_outline(
            &self.policy,
            self.animations.slide.offset(now),
            self.animations.settings(),
            now,
        );
        overview.drop_gone_workspaces(&self.policy, self.animations.settings(), now);
        overview
            .landing
            .take_if(|landing| !landing.landed.is_gliding(now));
        self.pick_up_held_card(now);
        if self.overview.is_carrying() {
            // The strip can scroll under a resting hand.
            self.follow_overview_aim(now);
        }
        let gliding = self.overview.is_gliding(now);
        if !gliding {
            self.overview.retire(now);
        }
        gliding || repaints || self.overview.has_waiting_pictures()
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
        if let Some(next) = next {
            let now = Instant::now();
            self.overview.select(next, self.animations.settings(), now);
            self.run_animations(now);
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
        self.drag_canvas_by_button(now);
        if let Some(point) = self.overview_aim() {
            self.drag_in_overview(point, now);
        }
        self.follow_overview_aim(now);
        self.overview.follow_press(self.animations.settings(), now);
        self.run_animations(now);
    }

    /// Picks up the card that a finger has rested on for long enough.
    fn pick_up_held_card(&mut self, now: Instant) {
        if self.overview.is_held_down()
            && let Some((_, at)) = self.overview.touch
            && let Some(press) = &self.overview.press
            && now.saturating_duration_since(press.since) >= HOLD
            && let Hit::Window(id) = press.hit
            && let Some(window) = self.policy.window(id)
        {
            self.overview
                .pick_up(window, at, self.animations.settings(), now);
        }
    }

    /// Moves what the press at `point` holds: the strip, a card or workspace that it takes along or,
    /// for a finger, the plane, once it has moved far enough not to be a click.
    fn drag_in_overview(&mut self, point: Point<f64, Logical>, now: Instant) {
        if self.overview.is_carrying() {
            if let Some(hand) = &mut self.overview.hand {
                hand.carry(point);
            }
            self.request_redraw();
            return;
        }
        let by_finger = self.overview.touch.is_some();
        let Some(press) = &mut self.overview.press else {
            return;
        };
        let (dx, dy) = (point.x - press.start.x, point.y - press.start.y);
        let moved = dx.hypot(dy) >= DRAG_THRESHOLD;
        press.scrolls |= match press.hit {
            Hit::Strip => dx.abs() >= DRAG_THRESHOLD,
            // A finger has no wheel, so sideways it scrolls a long strip, and it pulls a
            // workspace out of the strip to carry it.
            Hit::Workspace(_) | Hit::NewWorkspace => {
                moved
                    && by_finger
                    && dx.abs() > dy.abs()
                    && self
                        .overview
                        .strips
                        .get(&press.output)
                        .is_some_and(StripView::overflows)
            }
            Hit::Window(_) | Hit::Close(_) | Hit::Outside => false,
        };
        let (hit, output, start) = (press.hit, press.output, press.start);
        if press.scrolls {
            let distance = press.last.x - point.x;
            press.last = point;
            self.overview.scroll(output, distance, now);
            self.request_redraw();
            return;
        }
        if !moved {
            return;
        }
        let settings = self.animations.settings();
        match hit {
            Hit::Workspace(_) | Hit::NewWorkspace => {
                self.overview
                    .pick_up_workspace(&self.policy, (hit, output), start, settings, now);
            }
            Hit::Window(_) | Hit::Close(_) | Hit::Outside if by_finger => {
                self.hold_canvas_with_fingers(now);
                return;
            }
            Hit::Window(id) => {
                if let Some(window) = self.policy.window(id) {
                    self.overview.pick_up(window, start, settings, now);
                }
            }
            Hit::Close(_) | Hit::Strip | Hit::Outside => return,
        }
        if let Some(hand) = &mut self.overview.hand {
            hand.carry(point);
        }
        self.update_pointer_cursor();
        self.request_redraw();
    }

    /// Highlights what the pointer or finger is over, or where it would drop the window it
    /// carries. For a workspace the others make room there.
    fn follow_overview_aim(&mut self, now: Instant) {
        let hit = if self.overview.is_carrying() {
            let aim = self.overview_aim();
            let settings = self.animations.settings();
            let rearranged = self.overview.make_room(&self.policy, aim, settings, now);
            if let Some(point) = aim {
                self.overview
                    .scroll_at_edges(&self.policy, point, settings, now);
            }
            if rearranged {
                self.request_redraw();
            }
            self.overview_drop_target(now).map(|(hit, _)| hit)
        } else if self.overview.grasp.is_some() {
            // The cards move, and not to be aimed at.
            None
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

    /// Drops what is carried where it is. The overview stays open for the next one.
    fn drop_in_overview(&mut self, now: Instant) {
        // The pointer can have come here without a motion that made room.
        self.follow_overview_aim(now);
        match self.overview.hand.map(|hand| hand.carried) {
            Some(Carried::Window(id)) => self.drop_window_in_overview(id, now),
            Some(Carried::Workspace(_) | Carried::NewWorkspace) => {
                self.drop_workspace_in_overview(now);
            }
            None => {}
        }
        self.follow_overview_aim(now);
        self.update_pointer_cursor();
        self.run_animations(now);
        self.request_redraw();
    }

    /// Puts the carried workspace into the gap in the row and shows it if it is new, or lets it
    /// fly back where there is no gap.
    fn drop_workspace_in_overview(&mut self, now: Instant) {
        let gap = self.overview.gap.take();
        let Some(hand) = &mut self.overview.hand else {
            return;
        };
        let changed = match (hand.carried, gap) {
            (Carried::Workspace(id), Some(index)) => self.policy.move_workspace(id, index),
            (Carried::NewWorkspace, Some(index)) => match self.policy.insert_workspace(index) {
                Some(id) => {
                    hand.carried = Carried::Workspace(id);
                    true
                }
                None => false,
            },
            (Carried::Window(_), _) | (_, None) => false,
        };
        self.overview
            .let_go(&self.policy, self.animations.settings(), now);
        if changed {
            self.configure_windows();
        }
    }

    /// Moves the carried window to the workspace under it, or lets its card fly back where there
    /// is none.
    fn drop_window_in_overview(&mut self, id: WindowId, now: Instant) {
        let target = self.overview_drop_target(now);
        let settings = self.animations.settings();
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
                // In a new workspace it settles together with that.
                let duration = match target {
                    Some((Hit::NewWorkspace, _)) => strip::SLIDE_IN_DURATION,
                    _ => LANDING_DURATION,
                };
                landed.glide(1.0, duration, settings, now);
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
    }

    /// Handles a pointer button, including a stylus tip that acts as one. Returns whether the
    /// open overview took it.
    pub(crate) fn overview_button(&mut self, button: u32, state: ButtonState) -> bool {
        if !self.overview.open {
            return false;
        }
        match (button, state) {
            (BTN_LEFT, _) if self.overview.touch.is_some() => {}
            (BTN_LEFT, ButtonState::Pressed) => self.overview_press(),
            (BTN_LEFT, ButtonState::Released) => self.overview_release(),
            (BTN_MIDDLE, ButtonState::Pressed) => self.hold_canvas_with_button(),
            (BTN_MIDDLE, ButtonState::Released) => self.release_canvas_from_button(),
            _ => {}
        }
        true
    }

    /// Forgets a press that ended without a release, such as one that became a swipe.
    pub(crate) fn cancel_overview_press(&mut self) {
        if self.overview.press.is_some()
            || self.overview.touch.is_some()
            || self.overview.grasp.is_some()
            || self.overview.is_carrying()
        {
            let now = Instant::now();
            let settings = self.animations.settings();
            self.overview.press = None;
            self.overview.touch = None;
            self.overview.second_touch = None;
            self.overview.drop_canvas(settings, now);
            self.overview.let_go(&self.policy, settings, now);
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
                since: now,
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
                    self.configure_windows();
                }
            }
            Hit::NewWorkspace => {
                if self.policy.create_workspace(Side::Right) {
                    self.configure_windows();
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

    /// An open overview of two windows on the first of two workspaces and one on the second, all
    /// on one output.
    pub(super) fn open_overview() -> (WindowManager, Overview, [WindowId; 2], Instant) {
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

    pub(super) fn centre(rect: VisualRect) -> Point<f64, Logical> {
        (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0).into()
    }

    #[test]
    fn the_last_card_takes_the_place_of_a_closed_one() {
        let (mut policy, mut overview, [older, newer], now) = open_overview();
        let place = Rect::new(100, 100, 600, 400).unwrap();
        let settings = Animations::default();
        let more: Vec<_> = (0..20)
            .map(|_| {
                policy
                    .create_window(OutputId(1), policy.workspaces()[0], place)
                    .unwrap()
            })
            .collect();
        overview.sync(&policy, &settings, now);
        let before: HashMap<_, _> = overview
            .cards
            .iter()
            .map(|(id, card)| (*id, card.slot))
            .collect();
        policy.remove_window(newer).unwrap();
        overview.sync(&policy, &settings, now);
        assert_eq!(overview.cards[&more[19]].slot, before[&newer]);
        for id in more[..19].iter().chain([&older]) {
            assert_eq!(overview.cards[id].slot, before[id], "the others stay");
        }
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
            let miniature = |index: usize| centre(view.place(&view.miniatures[index], 1.0, now));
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
    fn a_window_that_moves_away_leaves_its_place_to_the_last_card() {
        let (mut policy, mut overview, _, now) = open_overview();
        let place = Rect::new(100, 100, 600, 400).unwrap();
        let settings = Animations::default();
        for _ in 0..20 {
            policy
                .create_window(OutputId(1), policy.workspaces()[0], place)
                .unwrap();
        }
        overview.sync(&policy, &settings, now);
        let here: Vec<_> = overview
            .order
            .iter()
            .copied()
            .filter(|id| overview.cards[id].workspace == policy.workspaces()[0])
            .collect();
        let slots: Vec<_> = here.iter().map(|id| overview.cards[id].slot).collect();
        policy
            .move_to_workspace(here[3], policy.workspaces()[1], OutputId(1))
            .unwrap();
        overview.sync(&policy, &settings, now);
        assert_eq!(overview.cards[&here[21]].slot, slots[3]);
        for index in (0..21).filter(|index| *index != 3) {
            assert_eq!(overview.cards[&here[index]].slot, slots[index]);
        }
        assert_eq!(overview.order.last(), Some(&here[3]), "it joins at the rim");
    }

    #[test]
    fn a_carried_card_stays_under_the_pointer_while_the_plane_zooms() {
        let settings = Animations::default();
        let (policy, mut overview, [id, _], now) = open_overview();
        let later = now + Duration::from_secs(5);
        let grip = centre(overview.cards[&id].slot.frame);
        overview.pick_up(policy.window(id).unwrap(), grip, &settings, now);
        let to = Point::from((700.0, 800.0));
        if let Some(hand) = &mut overview.hand {
            hand.carry(to);
        }
        let shown = |overview: &Overview, now| {
            let card = &overview.cards[&id];
            centre(
                overview
                    .pose(id, card, now)
                    .unwrap()
                    .apply(card.slot(now).frame),
            )
        };
        let near = |a: Point<f64, Logical>| (a.x - to.x).hypot(a.y - to.y) < 0.5;
        assert!(near(shown(&overview, now)));
        for canvas in overview.canvases.values_mut() {
            canvas.zoom_at((300.0, 200.0).into(), 1.4, &settings, now);
        }
        assert!(near(shown(&overview, later)));
    }

    #[test]
    fn only_a_press_that_is_still_on_its_target_pushes_it() {
        let settings = Animations::default();
        let (_, mut overview, [id, _], now) = open_overview();
        let later = now + Duration::from_secs(1);
        let scale = |overview: &Overview, now| {
            overview
                .pose(id, &overview.cards[&id], now)
                .unwrap()
                .scale()
        };
        let press = |hit| Press {
            hit,
            output: OutputId(1),
            since: now,
            start: (0.0, 0.0).into(),
            last: (0.0, 0.0).into(),
            scrolls: false,
        };
        overview.press = Some(press(Hit::Window(id)));
        overview.hover = Some(Hit::Window(id));
        overview.follow_press(&settings, now);
        overview.follow_press(&settings, later);
        assert!(scale(&overview, later) < 0.97);
        overview.hover = Some(Hit::Outside);
        overview.follow_press(&settings, later);
        overview.follow_press(&settings, later + Duration::from_secs(5));
        assert_eq!(scale(&overview, later), 1.0);

        overview.press = Some(press(Hit::Close(id)));
        overview.hover = Some(Hit::Close(id));
        overview.follow_press(&settings, later);
        assert!(overview.push.is_none(), "the close button doesn't push");
    }
}
