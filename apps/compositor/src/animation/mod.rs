//! Desktop window transitions run on the event-loop thread; popup and layer trees never enter this module.
//! Snapshots own render elements and buffer guards until the last exit frame retires.
mod element;
mod glide;
pub(crate) mod layer_motion;
mod momentum;
#[cfg(test)]
mod tests;
mod tiling;
mod transition;
mod workspaces;

pub(crate) use element::MotionElement;
use transition::{
    CLOSE_SCALE, Edge, MinimizeTarget, OPEN_SCALE, RESTORE_START, Transition, TransitionKind,
};
pub(crate) use transition::{VisualRect, ease};

pub(crate) use glide::Glide;
pub(crate) use momentum::{Momentum, Speed};
pub(crate) use tiling::TilingPreview;
pub(crate) use workspaces::{Reach, WORKSPACE_SWITCH_DURATION, WorkspaceSlide, with_removed};

use crate::{
    scene::{SceneElement, SurfaceBuffer},
    state::State,
};
use floaters_core::{OutputId, Placement, Rect, WindowId, WindowManager, WorkspaceId};
use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    reexports::calloop::timer::{TimeoutAction, Timer},
    utils::{Logical, Point},
};
use std::{
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};
#[derive(Default)]
pub(crate) struct Snapshot {
    pub(crate) elements: Vec<Rc<SceneElement>>,
    pub(crate) buffers: Vec<SurfaceBuffer>,
    pub(crate) rect: Option<Rect>,
}
impl Snapshot {
    /// Whether it shows a window at `rect` and holds no buffer that its surface has replaced.
    pub(crate) fn is_current(&self, rect: Rect) -> bool {
        self.rect == Some(rect)
            && self.buffers.iter().all(|guard| {
                smithay::wayland::compositor::with_states(&guard.surface, |states| {
                    states
                        .data_map
                        .get::<RendererSurfaceStateUserData>()
                        .is_some_and(|state| {
                            state.lock().is_ok_and(|state| {
                                state.buffer().is_some_and(|shown| *shown == *guard.buffer)
                            })
                        })
                })
            })
    }
    fn freeze(&self) {
        for guard in &self.buffers {
            smithay::wayland::compositor::with_states(
                &guard.surface,
                floaters_vulkan::VulkanRenderer::detach_shm_texture,
            );
        }
    }
}
struct Tracked {
    rect: Rect,
    placement: Placement,
    visible: bool,
    minimized: bool,
    workspace: WorkspaceId,
    output: OutputId,
    native_content: bool,
    transition: Option<Transition>,
    /// Where a tile is drawn while it is dragged; outranks `transition`.
    dragged: Option<VisualRect>,
}
impl Tracked {
    fn new(window: &floaters_core::Window, visible: bool) -> Self {
        Self {
            rect: window.geometry(),
            placement: window.placement(),
            visible,
            minimized: window.minimized(),
            workspace: window.workspace(),
            output: window.output(),
            native_content: false,
            transition: None,
            dragged: None,
        }
    }
    fn unchanged(&self, next: &Self) -> bool {
        self.visible == next.visible
            && self.rect == next.rect
            && self.placement == next.placement
            && self.output == next.output
            && self.workspace == next.workspace
            && self.minimized == next.minimized
    }
    fn sample(&self, now: Instant) -> VisualRect {
        self.moving(now).unwrap_or_else(|| self.rect.into())
    }
    /// Where the window is drawn while it is dragged as a tile or in transition.
    fn moving(&self, now: Instant) -> Option<VisualRect> {
        self.dragged
            .or_else(|| Some(self.transition.as_ref()?.sample(now)))
    }
}
struct Departing {
    workspace: WorkspaceId,
    id: WindowId,
    placement: Placement,
    snapshot: Snapshot,
    transition: Transition,
    output: OutputId,
}
/// Windows shown closing at once. When more close together, only the last ones fade out: windows
/// close oldest first, so those are the ones in front.
const MAX_DEPARTING: usize = 64;

#[derive(Default)]
pub(crate) struct Animations {
    settings: crate::config::schema::Animations,
    tracked: HashMap<WindowId, Tracked>,
    departing: Vec<Departing>,
    /// Snapshots of closed windows that don't fade out. Freeing them takes a while.
    unshown: Vec<Snapshot>,
    stack: Vec<WindowId>,
    pub(crate) tiling_preview: Option<TilingPreview>,
    /// The view's way from one workspace to another.
    pub(crate) slide: WorkspaceSlide,
}
impl Animations {
    /// Lets the view over the workspaces glide back to the current one.
    pub(crate) fn release_slide(&mut self, now: Instant) {
        self.slide.release(&self.settings, now);
    }

    pub(crate) fn settings(&self) -> &crate::config::schema::Animations {
        &self.settings
    }

    pub(crate) fn configure(&mut self, settings: crate::config::schema::Animations) {
        if self.settings != settings {
            self.settings = settings;
            self.departing.clear();
            for tracked in self.tracked.values_mut() {
                tracked.transition = None;
            }
            self.tiling_preview = None;
        }
    }

    pub(crate) fn sync(
        &mut self,
        policy: &WindowManager,
        windows: &mut HashMap<WindowId, crate::state::ManagedWindow>,
        minimize_targets: &HashMap<WindowId, Rect>,
        interactive: &[WindowId],
        now: Instant,
    ) {
        self.tracked.retain(|id, _| windows.contains_key(id));
        self.slide.sync(policy, &self.settings, now);
        self.departing
            .retain(|departing| policy.output_bounds(departing.output).is_some());
        for window in policy.windows() {
            let id = window.id();
            let Some(managed) = windows.get_mut(&id) else {
                continue;
            };
            let next = Tracked::new(window, policy.is_visible(id));
            if !managed.surface.animates() {
                self.track_still(id, next);
                continue;
            }
            let area = policy.output_bounds(next.output);
            let minimized = minimize_targets.get(&id).map_or_else(
                || {
                    let rect = VisualRect::from(next.rect);
                    MinimizeTarget {
                        rect: area
                            .map_or(rect.inset(OPEN_SCALE).faded(), |area| rect.minimized(area)),
                        edge: Edge::Bottom,
                    }
                },
                |rect| {
                    let rect = VisualRect::from(*rect).faded();
                    MinimizeTarget {
                        rect,
                        edge: area.map_or(Edge::Bottom, |area| Edge::nearest(area, rect)),
                    }
                },
            );
            self.sync_window(
                id,
                next,
                &mut managed.snapshot,
                minimized,
                now,
                interactive.contains(&id),
            );
        }
        self.sync_stack(policy);
        let excess = self.departing.len().saturating_sub(MAX_DEPARTING);
        self.unshown
            .extend(self.departing.drain(..excess).map(|old| old.snapshot));
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Retargeting preserves visibility, placement and snapshot ownership in one transition"
    )]
    fn sync_window(
        &mut self,
        id: WindowId,
        mut next: Tracked,
        snapshot: &mut Snapshot,
        minimized: MinimizeTarget,
        now: Instant,
        interactive: bool,
    ) {
        let MinimizeTarget {
            rect: minimized,
            edge,
        } = minimized;
        if !self.settings.enabled || self.settings.duration_scale == 0.0 {
            self.track_still(id, next);
            return;
        }
        let rect = VisualRect::from(next.rect);
        let from = if let Some(old) = self.tracked.get(&id) {
            if old.unchanged(&next) && !(interactive && old.transition.is_some()) {
                if next.minimized
                    && let Some(outgoing) =
                        self.departing.iter_mut().find(|outgoing| outgoing.id == id)
                    && outgoing.transition.to != minimized
                {
                    outgoing.transition = Transition {
                        settings: self.settings.clone(),
                        from: outgoing.transition.sample(now),
                        to: minimized,
                        started: now,
                        kind: TransitionKind::Minimize(edge),
                    };
                }
                return;
            }
            if old.visible && !next.visible && next.minimized {
                if snapshot.rect.is_some() {
                    snapshot.freeze();
                    self.departing.push(Departing {
                        workspace: old.workspace,
                        id,
                        placement: old.placement,
                        snapshot: std::mem::take(snapshot),
                        output: old.output,
                        transition: Transition {
                            settings: self.settings.clone(),
                            from: old.sample(now),
                            to: minimized,
                            started: now,
                            kind: TransitionKind::Minimize(edge),
                        },
                    });
                }
                None
            } else if next.visible && !old.visible && old.minimized {
                let outgoing = self.take_departing(id);
                Some((
                    outgoing.map_or_else(
                        || {
                            rect.geometry_toward(minimized, RESTORE_START)
                                .docked(edge, minimized)
                                .faded()
                        },
                        |outgoing| {
                            let from = outgoing.transition.sample(now);
                            // A second action can arrive before rendering has refreshed the live snapshot.
                            *snapshot = outgoing.snapshot;
                            from
                        },
                    ),
                    TransitionKind::Restore,
                ))
            } else if next.visible
                && old.visible
                && old.output == next.output
                && old.workspace == next.workspace
            {
                if interactive {
                    next.transition = old.transition.as_ref().map(|motion| {
                        let (opacity, started, kind) = if motion.kind.resizes_maximized() {
                            (motion.sample(now).opacity, now, TransitionKind::Placement)
                        } else {
                            (motion.from.opacity, motion.started, motion.kind)
                        };
                        Transition {
                            settings: self.settings.clone(),
                            from: VisualRect { opacity, ..rect },
                            to: rect,
                            started,
                            kind,
                        }
                    });
                    None
                } else if old.placement != next.placement || old.transition.is_some() {
                    let kind = TransitionKind::placement(
                        old.placement,
                        next.placement,
                        old.transition.as_ref().map(|motion| motion.kind),
                    );
                    Some((old.sample(now), kind))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            next.visible
                .then(|| (rect.inset(OPEN_SCALE).faded(), TransitionKind::Open))
        };
        if let Some((from, kind)) = from {
            next.native_content = kind.resizes_maximized();
            next.transition = Some(Transition {
                settings: self.settings.clone(),
                from,
                to: rect,
                started: now,
                kind,
            });
        }
        self.tracked.insert(id, next);
    }
    /// Tracks a window that moves without a transition. A tile being dragged stays in hand unless
    /// something else moved it.
    fn track_still(&mut self, id: WindowId, mut next: Tracked) {
        next.dragged = self
            .tracked
            .get(&id)
            .filter(|old| old.unchanged(&next))
            .and_then(|old| old.dragged);
        self.tracked.insert(id, next);
    }
    /// Draws the tiled window `id` at `visual` until [`Self::glide`] or a placement change ends it.
    pub(crate) fn drag_tile(&mut self, id: WindowId, visual: VisualRect) {
        if let Some(tracked) = self.tracked.get_mut(&id) {
            tracked.transition = None;
            tracked.dragged = Some(visual);
        }
    }
    pub(crate) fn is_dragged(&self, id: WindowId) -> bool {
        self.tracked
            .get(&id)
            .is_some_and(|tracked| tracked.dragged.is_some())
    }
    /// Starts a transition of `id` from where it is drawn to its tile. When the tile is changing
    /// too, the next [`Self::sync`] redirects the transition; `output` is the one the tile is on
    /// by then, so that changing outputs doesn't end it.
    pub(crate) fn glide(&mut self, id: WindowId, output: OutputId, now: Instant) {
        if let Some(tracked) = self.tracked.get_mut(&id) {
            let from = tracked.sample(now);
            tracked.dragged = None;
            tracked.output = output;
            tracked.native_content = false;
            tracked.transition = (self.settings.enabled && self.settings.duration_scale > 0.0)
                .then(|| Transition {
                    settings: self.settings.clone(),
                    from,
                    to: tracked.rect.into(),
                    started: now,
                    kind: TransitionKind::Placement,
                });
        }
    }
    fn take_departing(&mut self, id: WindowId) -> Option<Departing> {
        self.departing
            .iter()
            .position(|departing| departing.id == id)
            .map(|index| self.departing.remove(index))
    }
    fn sync_stack(&mut self, policy: &WindowManager) {
        let live: Vec<_> = policy.windows().map(floaters_core::Window::id).collect();
        let mut next = live.iter().copied();
        let mut stack: Vec<_> = self
            .stack
            .iter()
            .filter_map(|id| {
                if live.contains(id) {
                    next.next()
                } else if self.departing.iter().any(|departing| departing.id == *id) {
                    Some(*id)
                } else {
                    None
                }
            })
            .collect();
        stack.extend(next);
        self.stack = stack;
    }
    pub(crate) fn stack(&self) -> impl DoubleEndedIterator<Item = WindowId> + '_ {
        self.stack.iter().copied()
    }
    pub(crate) fn remove(&mut self, id: WindowId, mut snapshot: Snapshot, now: Instant) {
        let old = self.tracked.remove(&id);
        if !self.settings.enabled || self.settings.duration_scale == 0.0 {
            let outgoing = self.take_departing(id);
            self.unshown.extend(outgoing.map(|old| old.snapshot));
            self.unshown.push(snapshot);
            return;
        }
        let outgoing = self.take_departing(id);
        let Some(old) = old else {
            self.unshown.push(snapshot);
            return;
        };
        let from = if let Some(outgoing) = outgoing {
            let from = outgoing.transition.sample(now);
            snapshot = outgoing.snapshot;
            Some(from)
        } else {
            old.visible.then(|| old.sample(now))
        };
        if let Some(from) = from
            && snapshot.rect.is_some()
        {
            snapshot.freeze();
            self.departing.push(Departing {
                workspace: old.workspace,
                id,
                placement: old.placement,
                snapshot,
                output: old.output,
                transition: Transition {
                    settings: self.settings.clone(),
                    from,
                    to: from.inset(CLOSE_SCALE).faded(),
                    started: now,
                    kind: TransitionKind::Close,
                },
            });
        } else {
            self.unshown.push(snapshot);
        }
    }
    pub(crate) fn rect(&self, id: WindowId, rect: Rect, now: Instant) -> VisualRect {
        self.tracked
            .get(&id)
            .and_then(|old| old.moving(now))
            .unwrap_or_else(|| rect.into())
    }
    pub(crate) fn content_viewport(&self, id: WindowId, now: Instant) -> Option<Rect> {
        let tracked = self.tracked.get(&id)?;
        if tracked.dragged.is_some() {
            return None;
        }
        let transition = tracked.transition.as_ref()?;
        if transition.kind.resizes_maximized() && !transition.finished(now) {
            transition.sample(now).rounded_rect()
        } else {
            None
        }
    }
    pub(crate) fn keeps_native_content(&self, id: WindowId) -> bool {
        self.tracked
            .get(&id)
            .is_some_and(|window| window.native_content)
    }
    pub(crate) fn input_coordinates(
        &self,
        id: WindowId,
        rect: Rect,
        point: Point<f64, Logical>,
        now: Instant,
    ) -> (Rect, Point<f64, Logical>) {
        self.content_viewport(id, now).map_or_else(
            || (rect, self.rect(id, rect, now).untransform(rect, point)),
            |viewport| (viewport, point),
        )
    }
    /// Fast path for interactive moves: updates the single dragged window without scanning
    /// all windows or rebuilding taskbar targets. Returns `false` if a full [`Self::sync`] is needed.
    pub(crate) fn update_interactive_window(
        &mut self,
        id: WindowId,
        output: OutputId,
        workspace: floaters_core::WorkspaceId,
        placement: Placement,
        rect: Rect,
        now: Instant,
    ) -> bool {
        let Some(old) = self.tracked.get_mut(&id) else {
            return false;
        };
        if !old.visible
            || old.minimized
            || old.output != output
            || old.workspace != workspace
            || old.placement != placement
        {
            return false;
        }
        old.rect = rect;
        if let Some(motion) = &old.transition {
            let target = VisualRect::from(rect);
            let (opacity, started, kind) = if motion.kind.resizes_maximized() {
                (motion.sample(now).opacity, now, TransitionKind::Placement)
            } else {
                (motion.from.opacity, motion.started, motion.kind)
            };
            old.native_content = false;
            old.transition = Some(Transition {
                settings: self.settings.clone(),
                from: VisualRect { opacity, ..target },
                to: target,
                started,
                kind,
            });
        }
        true
    }
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        let mut active = self.slide.is_gliding(now);
        self.slide.settle(now);
        for old in self.tracked.values_mut() {
            if let Some(motion) = &old.transition {
                if motion.finished(now) {
                    old.transition = None;
                } else {
                    active = true;
                }
            }
        }
        self.departing.retain(|old| !old.transition.finished(now));
        self.stack.retain(|id| {
            self.tracked.contains_key(id) || self.departing.iter().any(|old| old.id == *id)
        });
        if let Some(preview) = &self.tiling_preview {
            if preview.finished(now) {
                if preview.returning() {
                    self.tiling_preview = None;
                }
            } else {
                active = true;
            }
        }
        active || !self.departing.is_empty()
    }
    pub(crate) fn finish(&mut self) {
        for old in self.tracked.values_mut() {
            old.transition = None;
            old.dragged = None;
        }
        self.tiling_preview = None;
        self.slide.finish();
    }
    pub(crate) fn settle_window(&mut self, id: WindowId) {
        if let Some(tracked) = self.tracked.get_mut(&id) {
            tracked.transition = None;
        }
        self.departing.retain(|departing| departing.id != id);
    }
    pub(crate) fn departing(
        &self,
        stage: &crate::scene::Stage<'_>,
        id: WindowId,
        origin: (i32, i32),
        elements: &mut Vec<SceneElement>,
        buffers: &mut Vec<SurfaceBuffer>,
    ) {
        for old in self.departing.iter().filter(|old| old.id == id) {
            let Some(rect) = old.snapshot.rect else {
                continue;
            };
            let visual = old.transition.sample(stage.now);
            let Some(visual) = stage.place(old.workspace, old.output, old.placement, visual) else {
                continue;
            };
            elements.extend(old.snapshot.elements.iter().map(|element| {
                MotionElement::new(Rc::clone(element), rect, visual, origin).into()
            }));
            buffers.extend(old.snapshot.buffers.iter().cloned());
        }
    }
}
impl State {
    pub(crate) fn sync_animations(&mut self) {
        let now = Instant::now();
        let targets = self.taskbar_targets();
        let interactive = self.interactive_windows();
        self.animations
            .sync(&self.policy, &mut self.windows, &targets, &interactive, now);
        self.free_unshown_snapshots();
        self.sync_tiling_preview_and_timer(now);
    }
    /// Fast path for interactive moves that only changed `id`'s position on its current output.
    pub(crate) fn sync_interactive_animation(&mut self, id: WindowId) {
        let now = Instant::now();
        let updated = self.policy.window(id).is_some_and(|window| {
            self.animations.update_interactive_window(
                id,
                window.output(),
                window.workspace(),
                window.placement(),
                window.geometry(),
                now,
            )
        });
        if !updated {
            self.sync_animations();
            return;
        }
        self.sync_tiling_preview_and_timer(now);
    }
    pub(crate) fn sync_tiling_preview_and_timer(&mut self, now: Instant) {
        if self.config.as_ref().is_none_or(|config| {
            config.active().animations.enabled && config.active().animations.duration_scale > 0.0
        }) {
            self.sync_tiling_preview(now);
        }
        self.run_animations(now);
    }
    /// Advances every animation of windows, workspaces, the overview and dialogs. Returns whether any
    /// still runs.
    pub(crate) fn tick_animations(&mut self, now: Instant) -> bool {
        let desktop = self.animations.tick(now);
        let overview = self.tick_overview(now);
        let dialogs = self.tick_dialogs(now);
        desktop || overview || dialogs
    }
    /// Keeps frames coming until every animation has ended.
    pub(crate) fn run_animations(&mut self, now: Instant) {
        if self.animation_timer.is_some() || !self.tick_animations(now) {
            return;
        }
        match self.handle.insert_source(
            Timer::from_duration(Duration::from_millis(8)),
            |_, (), state| {
                let active = state.tick_animations(Instant::now());
                state.request_redraw();
                if active {
                    TimeoutAction::ToDuration(Duration::from_millis(8))
                } else {
                    state.animation_timer = None;
                    state.mark_ipc_dirty();
                    TimeoutAction::Drop
                }
            },
        ) {
            Ok(token) => {
                self.animation_timer = Some(token);
                self.mark_ipc_dirty();
            }
            Err(error) => {
                self.animations.finish();
                self.animations.departing.clear();
                tracing::warn!(error=?error.error,"register window animation timer");
            }
        }
    }
    pub(crate) fn retire_window(&mut self, id: WindowId) {
        if let Some(managed) = self.windows.get_mut(&id)
            && managed.surface.animates()
        {
            self.animations
                .remove(id, std::mem::take(&mut managed.snapshot), Instant::now());
            self.free_unshown_snapshots();
        }
    }
    fn free_unshown_snapshots(&mut self) {
        let unshown = std::mem::take(&mut self.animations.unshown);
        self.free_later(
            unshown
                .into_iter()
                .map(|snapshot| Box::new(snapshot) as Box<dyn std::any::Any>),
        );
    }
}
