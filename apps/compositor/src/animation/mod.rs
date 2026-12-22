//! Desktop window transitions run on the event-loop thread; popup and layer trees never enter this module.
//! Snapshots own render elements and buffer guards until the last exit frame retires.
pub(crate) mod layer_motion;
mod tiling;

pub(crate) use tiling::TilingPreview;

use crate::{
    scene::{SceneElement, SurfaceBuffer},
    state::State,
};
use floaters_core::{OutputId, Placement, Rect, WindowId, WindowManager, WorkspaceId};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    reexports::calloop::timer::{TimeoutAction, Timer},
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Transform},
};
use std::{
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

#[cfg(test)]
const WINDOW_EASING: [f64; 4] = [0.143, 0.737, 0.397, 1.0];
const MINIMIZE_END: [f64; 4] = [1.0, 1.0, 0.48, 0.49];
const RESTORE_START: [f64; 4] = [1.0, 1.0, 0.22, 0.21];
const OPEN_SCALE: f64 = 0.9;
const CLOSE_SCALE: f64 = 0.9;
const FADE_IN_DURATION: Duration = Duration::from_millis(83);

/// The output edge a minimize target sits against, such as the edge a taskbar is docked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}
impl Edge {
    /// The edge of `area` nearest `target`'s centre.
    fn nearest(area: Rect, target: VisualRect) -> Self {
        let (x, y) = (target.x + target.w / 2.0, target.y + target.h / 2.0);
        [
            (Self::Top, y - f64::from(area.y())),
            (
                Self::Bottom,
                f64::from(area.y()) + f64::from(area.height()) - y,
            ),
            (Self::Left, x - f64::from(area.x())),
            (
                Self::Right,
                f64::from(area.x()) + f64::from(area.width()) - x,
            ),
        ]
        .into_iter()
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map_or(Self::Bottom, |(edge, _)| edge)
    }
}

/// Where a window minimizes to: a taskbar entry and the output edge it sits against.
#[derive(Clone, Copy, Debug, PartialEq)]
struct MinimizeTarget {
    rect: VisualRect,
    edge: Edge,
}

#[derive(Clone, Copy)]
enum TransitionKind {
    Open,
    Close,
    Minimize(Edge),
    Restore,
    Maximize,
    MaximizedResizeRetarget,
    RestoreMaximized,
    Placement,
}
impl TransitionKind {
    fn placement(from: Placement, to: Placement, ongoing: Option<Self>) -> Self {
        if from != to && to == Placement::Maximized {
            Self::Maximize
        } else if from != to && from == Placement::Maximized {
            Self::RestoreMaximized
        } else if from == to && ongoing.is_some_and(Self::resizes_maximized) {
            Self::MaximizedResizeRetarget
        } else {
            Self::Placement
        }
    }
    fn duration(self) -> Duration {
        match self {
            Self::Open | Self::Minimize(_) => Duration::from_millis(167),
            Self::Close => Duration::from_millis(120),
            Self::Placement | Self::MaximizedResizeRetarget => Duration::from_millis(200),
            Self::Restore | Self::RestoreMaximized => Duration::from_millis(250),
            Self::Maximize => Duration::from_millis(300),
        }
    }
    fn fade_duration(self) -> Duration {
        match self {
            Self::Open | Self::Placement | Self::MaximizedResizeRetarget => FADE_IN_DURATION,
            Self::Close
            | Self::Minimize(_)
            | Self::Restore
            | Self::Maximize
            | Self::RestoreMaximized => self.duration(),
        }
    }
    fn resizes_maximized(self) -> bool {
        matches!(
            self,
            Self::Maximize | Self::MaximizedResizeRetarget | Self::RestoreMaximized
        )
    }
}

/// The configured easing at `time` in 0..=1.
pub(crate) fn ease(time: f64, curve: [f64; 4]) -> f64 {
    cubic_bezier(time, curve)
}

fn cubic_bezier(time: f64, [x1, y1, x2, y2]: [f64; 4]) -> f64 {
    if time <= 0.0 || time >= 1.0 {
        return time.clamp(0.0, 1.0);
    }
    let coordinate = |t: f64, p1, p2| {
        3.0 * (1.0 - t).powi(2) * t * p1 + 3.0 * (1.0 - t) * t * t * p2 + t.powi(3)
    };
    let (mut low, mut high) = (0.0, 1.0);
    // Time is the curve's x coordinate; using time directly as its parameter changes the easing.
    for _ in 0..24 {
        let mid = f64::midpoint(low, high);
        if coordinate(mid, x1, x2) < time {
            low = mid;
        } else {
            high = mid;
        }
    }
    coordinate(f64::midpoint(low, high), y1, y2)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct VisualRect {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) w: f64,
    pub(crate) h: f64,
    pub(crate) opacity: f32,
}
impl From<Rect> for VisualRect {
    fn from(rect: Rect) -> Self {
        Self {
            x: f64::from(rect.x()),
            y: f64::from(rect.y()),
            w: f64::from(rect.width()),
            h: f64::from(rect.height()),
            opacity: 1.0,
        }
    }
}
impl VisualRect {
    pub(crate) fn rounded_rect(self) -> Option<Rect> {
        let coordinates = [self.x, self.y, self.w.max(1.0), self.h.max(1.0)];
        if coordinates.iter().any(|value| {
            !value.is_finite()
                || value.round() < f64::from(i32::MIN)
                || value.round() > f64::from(i32::MAX)
        }) {
            return None;
        }
        let rect = Rectangle::<f64, Logical>::new(
            (self.x, self.y).into(),
            (self.w.max(1.0), self.h.max(1.0)).into(),
        )
        .to_i32_round::<i32>();
        Rect::new(
            rect.loc.x,
            rect.loc.y,
            u32::try_from(rect.size.w).ok()?,
            u32::try_from(rect.size.h).ok()?,
        )
        .ok()
    }
    pub(crate) fn untransform(self, rect: Rect, point: Point<f64, Logical>) -> Point<f64, Logical> {
        (
            f64::from(rect.x()) + (point.x - self.x) * f64::from(rect.width()) / self.w,
            f64::from(rect.y()) + (point.y - self.y) * f64::from(rect.height()) / self.h,
        )
            .into()
    }
    fn inset(self, factor: f64) -> Self {
        Self {
            x: self.x + self.w * (1.0 - factor) / 2.0,
            y: self.y + self.h * (1.0 - factor) / 2.0,
            w: self.w * factor,
            h: self.h * factor,
            opacity: self.opacity,
        }
    }
    fn faded(mut self) -> Self {
        self.opacity = 0.0;
        self
    }
    /// This rect moved so the middle of its side facing `edge` meets the middle of the side of
    /// `target` facing away from it, as a window shrinks into its taskbar entry.
    fn docked(self, edge: Edge, target: Self) -> Self {
        let (x, y) = (target.x + target.w / 2.0, target.y + target.h / 2.0);
        let (x, y) = match edge {
            Edge::Bottom => (x - self.w / 2.0, target.y - self.h),
            Edge::Top => (x - self.w / 2.0, target.y + target.h),
            Edge::Left => (target.x + target.w, y - self.h / 2.0),
            Edge::Right => (target.x - self.w, y - self.h / 2.0),
        };
        Self { x, y, ..self }
    }
    fn geometry_toward(self, target: Self, [x, y, w, h]: [f64; 4]) -> Self {
        if x >= 1.0 && y >= 1.0 && w >= 1.0 && h >= 1.0 {
            return Self {
                opacity: self.opacity,
                ..target
            };
        }
        let mix = |from, to, progress| from + (to - from) * progress;
        Self {
            x: mix(self.x, target.x, x),
            y: mix(self.y, target.y, y),
            w: mix(self.w, target.w, w),
            h: mix(self.h, target.h, h),
            opacity: self.opacity,
        }
    }
    fn minimized(self, area: Rect) -> Self {
        Self {
            x: self.x + self.w * 0.4,
            y: f64::from(area.y()) + f64::from(area.height()) - 8.0,
            w: self.w * 0.2,
            h: self.h * 0.2,
            opacity: 0.0,
        }
    }
}
struct Transition {
    settings: crate::config::schema::Animations,
    from: VisualRect,
    to: VisualRect,
    started: Instant,
    kind: TransitionKind,
}
impl Transition {
    fn sample(&self, now: Instant) -> VisualRect {
        let elapsed = now.saturating_duration_since(self.started);
        if self.settings.duration_scale == 0.0 {
            return self.to;
        }
        let time = (elapsed.as_secs_f64()
            / (self.kind.duration().as_secs_f64() * self.settings.duration_scale))
            .clamp(0.0, 1.0);
        let progress = cubic_bezier(time, self.settings.curve);
        let fade_time = elapsed.as_secs_f64()
            / (self.kind.fade_duration().as_secs_f64() * self.settings.duration_scale);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Opacity uses f32 precision for progress bounded to 0..=1."
        )]
        let fade = cubic_bezier(fade_time, self.settings.curve) as f32;
        let target = if let TransitionKind::Minimize(edge) = self.kind {
            self.from
                .geometry_toward(self.to, MINIMIZE_END)
                .docked(edge, self.to)
        } else {
            self.to
        };
        let opacity = if fade >= 1.0 {
            self.to.opacity
        } else {
            self.from.opacity + (self.to.opacity - self.from.opacity) * fade
        };
        VisualRect {
            opacity,
            ..self.from.geometry_toward(target, [progress; 4])
        }
    }
    fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started)
            >= self.kind.duration().mul_f64(self.settings.duration_scale)
    }
}
#[derive(Default)]
pub(crate) struct Snapshot {
    pub(crate) elements: Vec<Rc<SceneElement>>,
    pub(crate) buffers: Vec<SurfaceBuffer>,
    pub(crate) rect: Option<Rect>,
}
impl Snapshot {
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
    snapshot: Snapshot,
    transition: Transition,
    output: OutputId,
}
#[derive(Default)]
pub(crate) struct Animations {
    settings: crate::config::schema::Animations,
    tracked: HashMap<WindowId, Tracked>,
    departing: Vec<Departing>,
    stack: Vec<WindowId>,
    pub(crate) tiling_preview: Option<TilingPreview>,
}
impl Animations {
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
        self.departing.retain(|departing| {
            policy.output_bounds(departing.output).is_some()
                && departing.workspace == policy.workspace()
        });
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
        // Repeated client map/unmap cycles cannot retain more snapshots than the desktop window limit.
        if self.departing.len() > 512 {
            self.departing.drain(..self.departing.len() - 512);
        }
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
            self.take_departing(id);
            return;
        }
        let outgoing = self.take_departing(id);
        let Some(old) = old else { return };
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
        let mut active = false;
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
    }
    pub(crate) fn settle_window(&mut self, id: WindowId) {
        if let Some(tracked) = self.tracked.get_mut(&id) {
            tracked.transition = None;
        }
        self.departing.retain(|departing| departing.id != id);
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "appends to the two parallel scene lists built by the caller"
    )]
    pub(crate) fn departing(
        &self,
        policy: &WindowManager,
        id: WindowId,
        output: OutputId,
        origin: (i32, i32),
        now: Instant,
        elements: &mut Vec<SceneElement>,
        buffers: &mut Vec<SurfaceBuffer>,
    ) {
        for old in self.departing.iter().filter(|old| old.id == id) {
            let Some(rect) = old.snapshot.rect else {
                continue;
            };
            let visual = old.transition.sample(now);
            if !crate::scene::shows_on(policy, old.output, visual, output) {
                continue;
            }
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
        if self.animation_timer.is_some() || !self.animations.tick(now) {
            return;
        }
        match self.handle.insert_source(
            Timer::from_duration(Duration::from_millis(8)),
            |_, (), state| {
                let active = state.animations.tick(Instant::now());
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
        }
    }
}

// The shared immutable elements keep a departing client's last committed textures and buffers alive.
#[derive(Debug)]
pub(crate) struct MotionElement {
    id: Id,
    inner: Rc<SceneElement>,
    source: VisualRect,
    target: VisualRect,
    origin: (i32, i32),
}
impl MotionElement {
    pub(crate) fn new(
        inner: Rc<SceneElement>,
        source: Rect,
        target: VisualRect,
        origin: (i32, i32),
    ) -> Self {
        Self {
            id: inner.id().clone(),
            inner,
            source: source.into(),
            target,
            origin,
        }
    }
    pub(crate) fn with_id(mut self, id: Id) -> Self {
        self.id = id;
        self
    }
}
impl Element for MotionElement {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }
    #[expect(
        clippy::float_cmp,
        reason = "exact identity check avoids floating-point transform on non-animating windows"
    )]
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        // Snapshot elements use global coordinates at scale 1, including fixed physical solid geometry.
        let mut rect = self.inner.geometry(1.0.into());
        if self.source == self.target && scale.x == 1.0 && scale.y == 1.0 {
            rect.loc.x -= self.origin.0;
            rect.loc.y -= self.origin.1;
            return rect;
        }
        let rect = rect.to_f64();
        Rectangle::new(
            (
                (self.target.x + (rect.loc.x - self.source.x) * self.target.w / self.source.w
                    - f64::from(self.origin.0))
                    * scale.x,
                (self.target.y + (rect.loc.y - self.source.y) * self.target.h / self.source.h
                    - f64::from(self.origin.1))
                    * scale.y,
            )
                .into(),
            (
                rect.size.w * self.target.w / self.source.w * scale.x,
                rect.size.h * self.target.h / self.source.h * scale.y,
            )
                .into(),
        )
        .to_i32_round()
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        if self.source == self.target && scale == Scale::from(1.0) {
            self.inner.damage_since(scale, commit)
        } else {
            std::iter::once(Rectangle::from_size(self.geometry(scale).size)).collect()
        }
    }
    #[expect(
        clippy::float_cmp,
        reason = "exact scale 1.0 fast path avoids allocating a copy of opaque regions"
    )]
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        if self.target.opacity < 1.0 {
            return OpaqueRegions::default();
        }
        let regions = self.inner.opaque_regions(1.0.into());
        if self.source == self.target {
            if scale.x == 1.0 && scale.y == 1.0 {
                return regions;
            }
            regions
                .into_iter()
                .map(|region| region.to_f64().upscale(scale).to_i32_round())
                .collect()
        } else if regions.iter().any(|region| {
            region.contains_rect(Rectangle::from_size(self.inner.geometry(1.0.into()).size))
        }) {
            // Full opacity survives resizing; partial regions need filtering-aware bounds.
            std::iter::once(Rectangle::from_size(self.geometry(scale).size)).collect()
        } else {
            OpaqueRegions::default()
        }
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha() * self.target.opacity
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}
impl RenderElement<floaters_vulkan::VulkanRenderer> for MotionElement {
    fn draw(
        &self,
        frame: &mut <floaters_vulkan::VulkanRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), floaters_vulkan::Error> {
        frame.draw_with_opacity(self.target.opacity, |frame| {
            self.inner.draw(frame, src, dst, damage, opaque)
        })
    }
    fn underlying_storage(
        &self,
        renderer: &mut floaters_vulkan::VulkanRenderer,
    ) -> Option<UnderlyingStorage<'_>> {
        if self.source == self.target {
            self.inner.underlying_storage(renderer)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTLE_TIME: Duration = Duration::from_millis(300);

    struct Desktop {
        policy: WindowManager,
        animations: Animations,
        id: WindowId,
        snapshot: Snapshot,
        pill: VisualRect,
    }
    impl Desktop {
        fn new(now: Instant) -> Self {
            let mut policy = WindowManager::new(4);
            policy
                .add_output(OutputId(1), Rect::new(0, 0, 1280, 800).unwrap())
                .unwrap();
            let rect = Rect::new(100, 100, 400, 300).unwrap();
            let id = policy
                .create_window(OutputId(1), WorkspaceId(0), rect)
                .unwrap();
            let mut desktop = Self {
                policy,
                animations: Animations::default(),
                id,
                snapshot: Snapshot {
                    rect: Some(rect),
                    ..Snapshot::default()
                },
                pill: VisualRect::from(Rect::new(260, 756, 180, 44).unwrap()).faded(),
            };
            desktop.sync(now, false);
            desktop
        }
        fn sync(&mut self, now: Instant, interactive: bool) {
            self.animations.sync_window(
                self.id,
                Tracked::new(
                    self.policy.window(self.id).unwrap(),
                    self.policy.is_visible(self.id),
                ),
                &mut self.snapshot,
                MinimizeTarget {
                    rect: self.pill,
                    edge: Edge::Bottom,
                },
                now,
                interactive,
            );
        }
        fn visual(&self, now: Instant) -> VisualRect {
            self.animations
                .departing
                .iter()
                .find(|outgoing| outgoing.id == self.id)
                .map_or_else(
                    || {
                        self.animations.rect(
                            self.id,
                            self.policy.window(self.id).unwrap().geometry(),
                            now,
                        )
                    },
                    |outgoing| outgoing.transition.sample(now),
                )
        }
    }

    #[test]
    fn window_transitions_use_a_monotonic_bezier_for_geometry_and_opacity() {
        assert!((cubic_bezier(0.125, [0.0, 0.0, 0.0, 1.0]) - 0.5).abs() < 0.000_001);
        assert_eq!(cubic_bezier(0.0, WINDOW_EASING), 0.0);
        assert_eq!(cubic_bezier(1.0, WINDOW_EASING), 1.0);
        let mut previous = 0.0;
        for step in 1..=100 {
            let value = cubic_bezier(f64::from(step) / 100.0, WINDOW_EASING);
            assert!((previous..=1.0).contains(&value));
            previous = value;
        }
        let now = Instant::now();
        for kind in [
            TransitionKind::Open,
            TransitionKind::Close,
            TransitionKind::Minimize(Edge::Bottom),
            TransitionKind::Restore,
            TransitionKind::Maximize,
            TransitionKind::MaximizedResizeRetarget,
            TransitionKind::RestoreMaximized,
            TransitionKind::Placement,
        ] {
            let motion = Transition {
                settings: crate::config::schema::Animations::default(),
                from: VisualRect::from(Rect::new(100, 100, 400, 300).unwrap()).faded(),
                to: Rect::new(500, 600, 200, 100).unwrap().into(),
                started: now,
                kind,
            };
            assert_eq!(motion.sample(now), motion.from);
            let end = motion.sample(now + kind.duration());
            for (quarter, expected) in [(1, 0.684_427_385), (2, 0.902_234_471), (3, 0.981_301_256)]
            {
                let visual = motion.sample(now + kind.duration() / 4 * quarter);
                let progress = (visual.x - motion.from.x) / (end.x - motion.from.x);
                assert!((progress - expected).abs() < 0.000_001);
            }
            let fading = motion.sample(now + kind.fade_duration() / 2);
            assert!((fading.opacity - 0.902_234_5).abs() < 0.000_001);
        }
    }

    #[test]
    fn opening_finishes_fading_before_geometry_settles() {
        let now = Instant::now();
        let rect = VisualRect::from(Rect::new(100, 100, 400, 300).unwrap());
        let kind = TransitionKind::Open;
        let motion = Transition {
            settings: crate::config::schema::Animations::default(),
            from: rect.inset(0.8).faded(),
            to: rect,
            started: now,
            kind,
        };
        assert_eq!(
            motion.sample(now.checked_sub(Duration::from_millis(1)).unwrap()),
            motion.from
        );
        let fading = motion.sample(now + FADE_IN_DURATION / 2);
        assert!(fading.opacity > 0.0 && fading.opacity < 1.0);
        let opaque = motion.sample(now + FADE_IN_DURATION);
        assert_eq!(opaque.opacity, 1.0);
        assert!(opaque.w < rect.w);
        let before_end = now
            + kind
                .duration()
                .checked_sub(Duration::from_nanos(1))
                .unwrap();
        assert!(!motion.finished(before_end));
        assert_eq!(motion.sample(now + kind.duration()), rect);
        assert!(motion.finished(now + kind.duration()));
    }

    #[test]
    fn minimize_reaches_taskbar_at_the_same_scale_and_releases_its_snapshot_immediately() {
        let now = Instant::now();
        let mut desktop = Desktop::new(now);
        let now = now + SETTLE_TIME;
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now, false);
        let duration = TransitionKind::Minimize(Edge::Bottom).duration();
        assert_eq!(duration, Duration::from_millis(167));
        let midway = desktop.visual(now + duration / 2);
        assert!(midway.opacity > 0.0 && midway.opacity < 1.0);
        let centre = |visual: VisualRect| visual.x + visual.w / 2.0;
        assert!(centre(midway) > 300.0 && centre(midway) < centre(desktop.pill));
        for milliseconds in 0..=167 {
            let visual = desktop.visual(now + Duration::from_millis(milliseconds));
            assert!(visual.y + visual.h <= desktop.pill.y + 0.000_001);
        }
        let hidden = desktop.visual(now + duration);
        assert_eq!(hidden.opacity, 0.0);
        assert!((centre(hidden) - centre(desktop.pill)).abs() < 0.000_001);
        assert!((hidden.y + hidden.h - desktop.pill.y).abs() < 0.000_001);
        for (actual, expected) in [hidden.w, hidden.h].into_iter().zip([294.4, 174.56]) {
            assert!((actual - expected).abs() < 0.000_001);
        }
        let before_end = now + duration.checked_sub(Duration::from_nanos(1)).unwrap();
        assert!(desktop.animations.tick(before_end));
        assert!(!desktop.animations.tick(now + duration));
        assert!(desktop.animations.departing.is_empty());
    }

    #[test]
    fn maximize_and_restore_maximized_stay_opaque_with_their_own_durations() {
        let mut now = Instant::now();
        let mut desktop = Desktop::new(now);
        now += SETTLE_TIME;
        desktop.animations.tick(now);
        for maximize in [true, false] {
            let from = desktop.visual(now);
            if maximize {
                desktop.policy.maximize(desktop.id).unwrap();
            } else {
                desktop.policy.restore(desktop.id).unwrap();
            }
            let to = VisualRect::from(desktop.policy.window(desktop.id).unwrap().geometry());
            desktop.sync(now, false);
            assert_eq!(desktop.visual(now), from);
            let duration = desktop.animations.tracked[&desktop.id]
                .transition
                .as_ref()
                .unwrap()
                .kind
                .duration();
            assert_eq!(duration.as_millis(), if maximize { 300 } else { 250 });
            let midway = desktop.visual(now + duration / 2);
            let width_progress = (midway.w - from.w) / (to.w - from.w);
            assert!((0.90..0.91).contains(&width_progress));
            for step in 0..=100 {
                let visual = desktop.visual(now + duration / 100 * step);
                assert_eq!(visual.opacity, 1.0);
                assert!(visual.w >= from.w.min(to.w) && visual.w <= from.w.max(to.w));
                assert!(visual.h >= from.h.min(to.h) && visual.h <= from.h.max(to.h));
            }
            now += duration;
            assert_eq!(desktop.visual(now), to);
            assert!(!desktop.animations.tick(now));
        }
    }

    #[test]
    fn maximize_and_restore_animate_viewports_without_changing_the_final_policy_size() {
        let mut now = Instant::now();
        let mut desktop = Desktop::new(now);
        now += SETTLE_TIME;
        desktop.animations.tick(now);
        let floating = desktop.policy.window(desktop.id).unwrap().geometry();
        let maximized = Rect::new(0, 0, 1280, 800).unwrap();
        for (from, to) in [(floating, maximized), (maximized, floating)] {
            if to == maximized {
                desktop.policy.maximize(desktop.id).unwrap();
            } else {
                desktop.policy.restore(desktop.id).unwrap();
            }
            desktop.sync(now, false);
            assert_eq!(
                desktop.animations.content_viewport(desktop.id, now),
                Some(from)
            );
            let midway = now + Duration::from_millis(33);
            let viewport = desktop
                .animations
                .content_viewport(desktop.id, midway)
                .unwrap();
            assert!(viewport.width() > floating.width() && viewport.width() < maximized.width());
            assert_eq!(desktop.policy.window(desktop.id).unwrap().geometry(), to);
            let point = (200.0, 160.0).into();
            assert_eq!(
                desktop
                    .animations
                    .input_coordinates(desktop.id, to, point, midway),
                (viewport, point)
            );
            now += SETTLE_TIME;
            assert!(
                desktop
                    .animations
                    .content_viewport(desktop.id, now)
                    .is_none()
            );
            desktop.animations.tick(now);
        }
    }

    #[test]
    fn retargeting_restore_maximized_keeps_its_native_content_viewport() {
        let mut now = Instant::now();
        let mut desktop = Desktop::new(now);
        now += SETTLE_TIME;
        desktop.animations.tick(now);
        desktop.policy.maximize(desktop.id).unwrap();
        desktop.sync(now, false);
        now += SETTLE_TIME;
        desktop.animations.tick(now);
        desktop.policy.restore(desktop.id).unwrap();
        desktop.sync(now, false);
        for x in [150, 200] {
            now += Duration::from_millis(16);
            let before = desktop.visual(now);
            let rect = Rect::new(x, 200, 500, 350).unwrap();
            desktop
                .policy
                .move_resize(desktop.id, OutputId(1), rect)
                .unwrap();
            desktop.sync(now, false);
            assert_eq!(desktop.visual(now), before);
            let viewport = desktop
                .animations
                .content_viewport(desktop.id, now)
                .unwrap();
            let point = (250.0, 260.0).into();
            assert_eq!(
                desktop
                    .animations
                    .input_coordinates(desktop.id, rect, point, now),
                (viewport, point)
            );
            let finished = now + Duration::from_millis(200);
            assert_eq!(desktop.visual(finished), rect.into());
            assert!(
                desktop
                    .animations
                    .content_viewport(desktop.id, finished)
                    .is_none()
            );
        }
    }

    #[test]
    fn dragging_during_both_maximize_transitions_takes_over_geometry_without_fading_out() {
        for maximize in [true, false] {
            for delay in [Duration::from_millis(30), Duration::from_millis(100)] {
                let now = Instant::now();
                let mut desktop = Desktop::new(now);
                let mut now = now + SETTLE_TIME;
                desktop.animations.tick(now);
                if !maximize {
                    desktop.policy.maximize(desktop.id).unwrap();
                    desktop.sync(now, false);
                    now += SETTLE_TIME;
                    desktop.animations.tick(now);
                }
                if maximize {
                    desktop.policy.maximize(desktop.id).unwrap();
                } else {
                    desktop.policy.restore(desktop.id).unwrap();
                }
                desktop.sync(now, false);
                let now = now + delay;
                desktop.policy.restore(desktop.id).unwrap();
                for step in 0..=3 {
                    let time = now + FADE_IN_DURATION / 4 * step;
                    let rect =
                        Rect::new(200 + i32::try_from(step).unwrap() * 10, 150, 400, 300).unwrap();
                    desktop
                        .policy
                        .move_resize(desktop.id, OutputId(1), rect)
                        .unwrap();
                    desktop.sync(time, true);
                    assert_eq!(desktop.visual(time), rect.into());
                    assert!(
                        desktop
                            .animations
                            .content_viewport(desktop.id, time)
                            .is_none()
                    );
                    assert!(!desktop.animations.keeps_native_content(desktop.id));
                }
            }
        }
    }

    #[test]
    fn work_area_changes_keep_maximize_content_and_input_at_native_scale() {
        let now = Instant::now();
        let mut desktop = Desktop::new(now);
        let now = now + SETTLE_TIME;
        desktop.animations.tick(now);
        desktop.policy.maximize(desktop.id).unwrap();
        desktop.sync(now, false);
        let mut now = now + Duration::from_millis(16);
        for height in [756, 800] {
            let before = desktop.visual(now);
            desktop
                .policy
                .add_output_with_work_area(
                    OutputId(1),
                    Rect::new(0, 0, 1280, 800).unwrap(),
                    Rect::new(0, 0, 1280, height).unwrap(),
                )
                .unwrap();
            desktop.sync(now, false);
            assert_eq!(desktop.visual(now), before);
            let viewport = desktop
                .animations
                .content_viewport(desktop.id, now)
                .expect("work-area retarget retains native-size maximize content");
            let rect = desktop.policy.window(desktop.id).unwrap().geometry();
            let point = (200.0, 160.0).into();
            assert_eq!(
                desktop
                    .animations
                    .input_coordinates(desktop.id, rect, point, now),
                (viewport, point)
            );
            now += Duration::from_millis(16);
        }
        assert!(
            desktop
                .animations
                .content_viewport(desktop.id, now + Duration::from_millis(200))
                .is_none()
        );
    }

    #[test]
    fn restore_eases_fade_and_geometry_together() {
        let now = Instant::now();
        let mut desktop = Desktop::new(now);
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now + SETTLE_TIME, false);
        desktop.animations.tick(now + SETTLE_TIME * 2);
        desktop.policy.focus(desktop.id).unwrap();
        let now = now + SETTLE_TIME * 3;
        desktop.sync(now, false);
        let from = desktop.visual(now);
        let to = VisualRect::from(desktop.policy.window(desktop.id).unwrap().geometry());
        assert!((from.y + from.h - desktop.pill.y).abs() < 0.000_001);
        assert!((from.w - 351.6).abs() < 0.000_001);
        assert!((from.h - 246.24).abs() < 0.000_001);
        for elapsed_ms in [0, 16, 33, 50, 83, 125, 166, 215, 249, 250] {
            let visual = desktop.visual(now + Duration::from_millis(elapsed_ms));
            assert!(visual.y + visual.h <= desktop.pill.y + 0.000_001);
            let width_progress = (visual.w - from.w) / (to.w - from.w);
            assert!((width_progress - f64::from(visual.opacity)).abs() < 0.000_001);
            if elapsed_ms < 250 {
                assert!(visual.opacity < 1.0);
                assert_ne!(visual, to);
            } else {
                assert_eq!(visual, to);
            }
        }
    }

    #[test]
    fn moved_windows_restore_from_the_current_taskbar_entry() {
        let mut now = Instant::now();
        let mut desktop = Desktop::new(now);
        for (x, y, w, h) in [(600, 150, 500, 350), (50, 200, 300, 250)] {
            now += SETTLE_TIME;
            desktop.animations.tick(now);
            let rect = Rect::new(x, y, w, h).unwrap();
            desktop
                .policy
                .move_resize(desktop.id, OutputId(1), rect)
                .unwrap();
            desktop.sync(now, true);
            desktop.snapshot.rect = Some(rect);
            desktop.policy.minimize(desktop.id).unwrap();
            desktop.sync(now, false);
            now += SETTLE_TIME;
            desktop.animations.tick(now);
            desktop.pill.x += 40.0;
            desktop.policy.focus(desktop.id).unwrap();
            desktop.sync(now, false);
            let from = desktop.visual(now);
            assert!(
                (from.x + from.w / 2.0 - desktop.pill.x - desktop.pill.w / 2.0).abs() < 0.000_001
            );
            assert!((from.y + from.h - desktop.pill.y).abs() < 0.000_001);
            assert!(from.w < f64::from(w) && from.h < f64::from(h));
            assert_eq!(from.opacity, 0.0);
            assert_eq!(desktop.visual(now + SETTLE_TIME), rect.into());
        }
    }

    #[test]
    fn snapping_and_fullscreen_stay_opaque_and_reach_the_full_bounds() {
        use floaters_core::Snap;
        let mut now = Instant::now();
        let mut desktop = Desktop::new(now);
        now += SETTLE_TIME;
        desktop.animations.tick(now);
        for placement in [
            Placement::Snapped(Snap::Left),
            Placement::Fullscreen,
            Placement::Floating,
        ] {
            match placement {
                Placement::Floating => desktop.policy.restore(desktop.id).unwrap(),
                Placement::Maximized => desktop.policy.maximize(desktop.id).unwrap(),
                Placement::Snapped(snap) => desktop.policy.snap(desktop.id, snap).unwrap(),
                Placement::Fullscreen => desktop.policy.set_fullscreen(desktop.id, true).unwrap(),
            }
            desktop.sync(now, false);
            for step in 0..=4 {
                assert_eq!(desktop.visual(now + SETTLE_TIME / 4 * step).opacity, 1.0);
            }
            now += SETTLE_TIME;
            assert_eq!(
                desktop.visual(now),
                desktop.policy.window(desktop.id).unwrap().geometry().into()
            );
            assert!(!desktop.animations.tick(now));
        }
    }

    #[test]
    fn opening_placement_and_close_transitions_share_current_geometry_and_opacity() {
        use floaters_core::Snap;
        let mut now = Instant::now();
        let mut desktop = Desktop::new(now);
        for placement in [
            Placement::Maximized,
            Placement::Snapped(Snap::Left),
            Placement::Snapped(Snap::BottomRight),
            Placement::Fullscreen,
            Placement::Floating,
            Placement::Fullscreen,
            Placement::Maximized,
        ] {
            now += SETTLE_TIME / 6;
            let before = desktop.visual(now);
            match placement {
                Placement::Floating => desktop.policy.restore(desktop.id).unwrap(),
                Placement::Maximized => desktop.policy.maximize(desktop.id).unwrap(),
                Placement::Snapped(snap) => desktop.policy.snap(desktop.id, snap).unwrap(),
                Placement::Fullscreen => desktop.policy.set_fullscreen(desktop.id, true).unwrap(),
            }
            desktop.sync(now, false);
            assert_eq!(desktop.visual(now), before, "retargeting to {placement:?}");
        }
        now += SETTLE_TIME / 6;
        let before = desktop.visual(now);
        desktop.animations.remove(desktop.id, desktop.snapshot, now);
        let closing = desktop.animations.departing.first().unwrap();
        assert_eq!(closing.transition.sample(now), before);
        assert_eq!(closing.transition.sample(now + SETTLE_TIME).opacity, 0.0);
        assert!(!desktop.animations.tick(now + SETTLE_TIME));
    }

    #[test]
    fn rapid_minimize_restore_keeps_the_snapshot_without_a_render_between_actions() {
        let mut now = Instant::now();
        let mut desktop = Desktop::new(now);
        for _ in 0..20 {
            now += SETTLE_TIME / 12;
            let before = desktop.visual(now);
            desktop.policy.minimize(desktop.id).unwrap();
            desktop.sync(now, false);
            assert_eq!(desktop.visual(now), before);
            assert_eq!(desktop.animations.departing.len(), 1);
            assert_eq!(desktop.animations.departing[0].transition.to, desktop.pill);

            now += SETTLE_TIME / 12;
            let before = desktop.visual(now);
            desktop.policy.focus(desktop.id).unwrap();
            desktop.sync(now, false);
            assert_eq!(desktop.visual(now), before);
            assert!(desktop.animations.departing.is_empty());
            assert!(desktop.snapshot.rect.is_some());
        }
    }

    #[test]
    fn completed_minimize_and_restore_use_their_own_paths_and_close_interrupts_minimize() {
        let now = Instant::now();
        let mut desktop = Desktop::new(now);
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now + SETTLE_TIME, false);
        let rect = VisualRect::from(desktop.policy.window(desktop.id).unwrap().geometry());
        let minimized = desktop.visual(now + SETTLE_TIME * 2);
        assert_eq!(minimized.opacity, 0.0);
        desktop.animations.tick(now + SETTLE_TIME * 2);
        desktop.pill.x += 100.0;
        desktop.policy.focus(desktop.id).unwrap();
        desktop.sync(now + SETTLE_TIME * 3, false);
        assert_eq!(
            desktop.visual(now + SETTLE_TIME * 3),
            rect.geometry_toward(desktop.pill, RESTORE_START)
                .docked(Edge::Bottom, desktop.pill)
                .faded()
        );

        assert!(desktop.visual(now + SETTLE_TIME * 3).w > minimized.w);

        // The next scene supplies the restored window's rendered content after the previous exit retired.
        desktop.snapshot.rect = Some(desktop.policy.window(desktop.id).unwrap().geometry());
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now + SETTLE_TIME * 3 + SETTLE_TIME / 4, false);
        let close_time = now + SETTLE_TIME * 3 + SETTLE_TIME / 2;
        let before = desktop.visual(close_time);
        desktop
            .animations
            .remove(desktop.id, desktop.snapshot, close_time);
        assert_eq!(desktop.animations.departing.len(), 1);
        assert_eq!(
            desktop.animations.departing[0]
                .transition
                .sample(close_time),
            before
        );
        assert_eq!(
            desktop.animations.departing[0].transition.to,
            before.inset(CLOSE_SCALE).faded()
        );
    }

    #[test]
    fn minimizing_meets_the_target_at_the_middle_of_the_side_facing_its_edge() {
        let area = Rect::new(0, 0, 1280, 800).unwrap();
        let window = VisualRect::from(Rect::new(400, 200, 400, 300).unwrap());
        for (target, edge, meeting) in [
            (
                Rect::new(600, 760, 40, 40).unwrap(),
                Edge::Bottom,
                (620.0, 760.0),
            ),
            (Rect::new(600, 0, 40, 40).unwrap(), Edge::Top, (620.0, 40.0)),
            (
                Rect::new(0, 500, 40, 40).unwrap(),
                Edge::Left,
                (40.0, 520.0),
            ),
            (
                Rect::new(1240, 500, 40, 40).unwrap(),
                Edge::Right,
                (1240.0, 520.0),
            ),
        ] {
            let target = VisualRect::from(target);
            assert_eq!(Edge::nearest(area, target), edge);
            let docked = window.docked(edge, target);
            let middle = match edge {
                Edge::Bottom => (docked.x + docked.w / 2.0, docked.y + docked.h),
                Edge::Top => (docked.x + docked.w / 2.0, docked.y),
                Edge::Left => (docked.x, docked.y + docked.h / 2.0),
                Edge::Right => (docked.x + docked.w, docked.y + docked.h / 2.0),
            };
            assert_eq!(middle, meeting);
            assert_eq!((docked.w, docked.h), (window.w, window.h));
        }
    }

    #[test]
    fn moving_a_pill_retargets_an_active_minimize_without_jumping() {
        let now = Instant::now();
        let mut desktop = Desktop::new(now);
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now, false);
        let now = now + SETTLE_TIME / 2;
        let before = desktop.visual(now);
        desktop.pill.x += 180.0;
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), before);
        let hidden = desktop.visual(now + SETTLE_TIME);
        assert!(
            (hidden.x + hidden.w / 2.0 - desktop.pill.x - desktop.pill.w / 2.0).abs() < 0.000_001
        );
        assert!((hidden.y + hidden.h - desktop.pill.y).abs() < 0.000_001);
        assert!(hidden.w < before.w && hidden.h < before.h);
        assert_eq!(hidden.opacity, 0.0);
    }

    #[test]
    fn geometry_updates_preserve_motion_and_interactive_takeover_preserves_opacity() {
        let now = Instant::now();
        let mut desktop = Desktop::new(now);
        let now = now + SETTLE_TIME / 4;
        let before = desktop.visual(now);
        let rect = Rect::new(200, 150, 500, 350).unwrap();
        desktop
            .policy
            .move_resize(desktop.id, OutputId(1), rect)
            .unwrap();
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), before);

        for step in 1..=3 {
            let now = now + SETTLE_TIME / 8 * step;
            let opacity = desktop.visual(now).opacity;
            let rect = Rect::new(300 + i32::try_from(step).unwrap(), 200, 300, 250).unwrap();
            desktop
                .policy
                .move_resize(desktop.id, OutputId(1), rect)
                .unwrap();
            desktop.sync(now, true);
            assert_eq!(
                desktop.visual(now),
                VisualRect {
                    opacity,
                    ..rect.into()
                }
            );
        }
    }

    #[test]
    fn pointer_coordinates_follow_the_animated_window() {
        let rect = Rect::new(100, 200, 400, 300).unwrap();
        let visual = VisualRect {
            x: 300.0,
            y: 100.0,
            w: 200.0,
            h: 75.0,
            opacity: 0.5,
        };
        assert_eq!(
            visual.untransform(rect, (350.0, 105.0).into()),
            (200.0, 220.0).into()
        );
        assert_eq!(
            visual.untransform(rect, (500.0, 175.0).into()),
            (500.0, 500.0).into()
        );
    }

    #[test]
    fn pointer_presses_preserve_all_live_transitions() -> anyhow::Result<()> {
        use smithay::{
            backend::input::ButtonState,
            reexports::{calloop::EventLoop, wayland_server::Display},
        };
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let now = Instant::now();
        state
            .policy
            .add_output(OutputId(1), Rect::new(0, 0, 1280, 800)?)?;
        let mut windows = Vec::new();
        for x in [100, 600] {
            let rect = Rect::new(x, 100, 400, 300)?;
            let id = state
                .policy
                .create_window(OutputId(1), WorkspaceId(0), rect)?;
            let from = VisualRect::from(rect).inset(OPEN_SCALE).faded();
            let mut tracked = Tracked::new(state.policy.window(id).unwrap(), true);
            tracked.transition = Some(Transition {
                settings: crate::config::schema::Animations::default(),
                from,
                to: rect.into(),
                started: now,
                kind: TransitionKind::Open,
            });
            state.animations.tracked.insert(id, tracked);
            windows.push((id, rect, from));
        }
        state.button(0x110, ButtonState::Pressed, 1);
        state.button(0x110, ButtonState::Released, 2);
        for (id, rect, from) in windows {
            assert_eq!(state.animations.rect(id, rect, now), from);
        }
        Ok(())
    }

    #[test]
    fn interrupted_transition_starts_at_current_visual_geometry() {
        let now = Instant::now();
        let first = VisualRect::from(Rect::new(100, 100, 400, 300).unwrap());
        let last = VisualRect::from(Rect::new(0, 0, 1000, 800).unwrap());
        let motion = Transition {
            settings: crate::config::schema::Animations::default(),
            from: first,
            to: last,
            started: now,
            kind: TransitionKind::Placement,
        };
        assert_eq!(motion.sample(now), first);
        assert_eq!(motion.sample(now + SETTLE_TIME), last);
        let midway = motion.sample(now + motion.kind.duration() / 2);
        assert!(midway.w > first.w && midway.w < last.w);
        let reverse = Transition {
            settings: crate::config::schema::Animations::default(),
            from: midway,
            to: first,
            started: now + SETTLE_TIME / 2,
            kind: TransitionKind::Placement,
        };
        assert_eq!(reverse.sample(now + SETTLE_TIME / 2), midway);
        assert_eq!(reverse.sample(now + SETTLE_TIME * 2), first);
    }
    #[test]
    fn transformed_elements_keep_geometry_and_idle_occlusion_correct() {
        use smithay::backend::renderer::element::solid::{
            SolidColorBuffer, SolidColorRenderElement,
        };
        let source = Rect::new(100, 200, 400, 300).unwrap();
        let buffer = SolidColorBuffer::new((400, 300), [1.0; 4]);
        let element = Rc::new(SceneElement::from(SolidColorRenderElement::from_buffer(
            &buffer,
            (100, 200),
            1.0,
            1.0,
            Kind::Unspecified,
        )));
        let mut target = VisualRect::from(source);
        let idle = MotionElement::new(Rc::clone(&element), source, target, (80, 100));
        assert_eq!(
            idle.geometry(2.0.into()),
            Rectangle::new((40, 200).into(), (800, 600).into())
        );
        assert!(!idle.opaque_regions(1.0.into()).is_empty());
        target.x = 300.0;
        target.w = 200.0;
        target.opacity = 0.5;
        let moving = MotionElement::new(element, source, target, (80, 100));
        assert_eq!(
            moving.geometry(1.0.into()),
            Rectangle::new((220, 100).into(), (200, 300).into())
        );
        assert_eq!(moving.alpha(), 0.5);
        assert!(moving.opaque_regions(1.0.into()).is_empty());
    }

    #[test]
    fn opaque_motion_keeps_covered_clients_out_of_composition() {
        use smithay::backend::renderer::{
            damage::OutputDamageTracker,
            element::solid::{SolidColorBuffer, SolidColorRenderElement},
        };
        let bounds = Rect::new(0, 0, 1200, 800).unwrap();
        let foreground = SolidColorBuffer::new((1200, 800), [1.0; 4]);
        let background = SolidColorBuffer::new((1200, 800), [0.5; 4]);
        let foreground = Rc::new(SceneElement::from(SolidColorRenderElement::from_buffer(
            &foreground,
            (0, 0),
            1.0,
            1.0,
            Kind::Unspecified,
        )));
        let background = Rc::new(SceneElement::from(SolidColorRenderElement::from_buffer(
            &background,
            (0, 0),
            1.0,
            1.0,
            Kind::Unspecified,
        )));
        let target = Rect::new(80, 60, 600, 400).unwrap();
        let elements = [
            MotionElement::new(foreground, bounds, target.into(), (0, 0)),
            MotionElement::new(background, bounds, bounds.into(), (0, 0)),
        ];
        let mut tracker = OutputDamageTracker::new((1200, 800), 1.0, Transform::Normal);
        let (_, states) = tracker.damage_output(0, &elements).unwrap();
        let background_pixels = states
            .element_render_state(elements[1].id().clone())
            .unwrap()
            .visible_area;
        assert_eq!(background_pixels, 1200 * 800 - 600 * 400);
        assert_eq!(
            elements[0].opaque_regions(1.0.into()).as_ref(),
            &[Rectangle::from_size((600, 400).into())]
        );
    }
    #[test]
    fn completed_transitions_release_snapshots_and_stop_ticks() {
        let now = Instant::now();
        let rect = Rect::new(0, 0, 200, 100).unwrap();
        let mut animations = Animations::default();
        let mut policy = WindowManager::new(1);
        policy.add_output(OutputId(1), rect).unwrap();
        let id = policy
            .create_window(OutputId(1), floaters_core::WorkspaceId(0), rect)
            .unwrap();
        animations.tracked.insert(
            id,
            Tracked {
                rect,
                placement: Placement::Floating,
                visible: true,
                minimized: false,
                workspace: WorkspaceId(0),
                output: OutputId(1),
                native_content: false,
                dragged: None,
                transition: Some(Transition {
                    settings: crate::config::schema::Animations::default(),
                    from: VisualRect::from(rect).inset(OPEN_SCALE).faded(),
                    to: rect.into(),
                    started: now,
                    kind: TransitionKind::Open,
                }),
            },
        );
        assert!(animations.tick(now));
        assert!(!animations.tick(now + SETTLE_TIME));
    }
    #[test]
    fn departing_window_keeps_its_place_below_overlapping_live_windows() {
        let now = Instant::now();
        let rect = Rect::new(0, 0, 400, 300).unwrap();
        let mut policy = WindowManager::new(3);
        policy.add_output(OutputId(1), rect).unwrap();
        let below = policy
            .create_window(OutputId(1), WorkspaceId(0), rect)
            .unwrap();
        let above = policy
            .create_window(OutputId(1), WorkspaceId(0), rect)
            .unwrap();
        let mut animations = Animations {
            stack: vec![below, above],
            ..Animations::default()
        };
        policy.remove_window(below).unwrap();
        animations.departing.push(Departing {
            workspace: WorkspaceId(0),
            id: below,
            snapshot: Snapshot::default(),
            transition: Transition {
                settings: crate::config::schema::Animations::default(),
                from: rect.into(),
                to: VisualRect::from(rect).faded(),
                started: now,
                kind: TransitionKind::Close,
            },
            output: OutputId(1),
        });
        animations.sync_stack(&policy);
        assert_eq!(animations.stack().collect::<Vec<_>>(), vec![below, above]);
    }
}
