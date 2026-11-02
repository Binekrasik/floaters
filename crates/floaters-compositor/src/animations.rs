//! Desktop window transitions run on the event-loop thread; popup and layer trees never enter this module.
//! Snapshots own render elements and buffer guards until the last exit frame retires.
use crate::{
    protocol::State,
    scene::{SceneElement, SurfaceBuffer},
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

const DURATION: Duration = Duration::from_millis(180);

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
    from: VisualRect,
    to: VisualRect,
    started: Instant,
}
impl Transition {
    fn sample(&self, now: Instant) -> VisualRect {
        let t = (now.saturating_duration_since(self.started).as_secs_f64()
            / DURATION.as_secs_f64())
        .clamp(0.0, 1.0);
        let t = 1.0 - (1.0 - t).powi(3);
        let mix = |a, b| a + (b - a) * t;
        VisualRect {
            x: mix(self.from.x, self.to.x),
            y: mix(self.from.y, self.to.y),
            w: mix(self.from.w, self.to.w),
            h: mix(self.from.h, self.to.h),
            opacity: self.from.opacity
                + (self.to.opacity - self.from.opacity)
                    * (1.0
                        - (1.0
                            - (now.saturating_duration_since(self.started).as_secs_f32()
                                / DURATION.as_secs_f32())
                            .clamp(0.0, 1.0))
                        .powi(3)),
        }
    }
    fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= DURATION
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
    transition: Option<Transition>,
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
            transition: None,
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
        self.transition
            .as_ref()
            .map_or_else(|| self.rect.into(), |motion| motion.sample(now))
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
    tracked: HashMap<WindowId, Tracked>,
    departing: Vec<Departing>,
    stack: Vec<WindowId>,
}
impl Animations {
    pub(crate) fn sync(
        &mut self,
        policy: &WindowManager,
        windows: &mut HashMap<WindowId, crate::protocol::ManagedWindow>,
        minimize_targets: &HashMap<WindowId, Rect>,
        interaction: Option<WindowId>,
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
                self.tracked.insert(id, next);
                continue;
            }
            let minimized = minimize_targets.get(&id).map_or_else(
                || {
                    let rect = VisualRect::from(next.rect);
                    policy
                        .output_bounds(next.output)
                        .map_or(rect.inset(0.92).faded(), |area| rect.minimized(area))
                },
                |rect| VisualRect::from(*rect).faded(),
            );
            self.sync_window(
                id,
                next,
                &mut managed.snapshot,
                minimized,
                now,
                interaction == Some(id),
            );
        }
        self.sync_stack(policy);
        // Repeated client map/unmap cycles cannot retain more snapshots than the desktop window limit.
        if self.departing.len() > 512 {
            self.departing.drain(..self.departing.len() - 512);
        }
    }
    fn sync_window(
        &mut self,
        id: WindowId,
        mut next: Tracked,
        snapshot: &mut Snapshot,
        minimized: VisualRect,
        now: Instant,
        interactive: bool,
    ) {
        let rect = VisualRect::from(next.rect);
        let from = if let Some(old) = self.tracked.get(&id) {
            if old.unchanged(&next) && !(interactive && old.transition.is_some()) {
                if next.minimized
                    && let Some(outgoing) =
                        self.departing.iter_mut().find(|outgoing| outgoing.id == id)
                    && outgoing.transition.to != minimized
                {
                    outgoing.transition = Transition {
                        from: outgoing.transition.sample(now),
                        to: minimized,
                        started: now,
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
                            from: old.sample(now),
                            to: minimized,
                            started: now,
                        },
                    });
                }
                None
            } else if next.visible && !old.visible && old.minimized {
                let outgoing = self.take_departing(id);
                Some(outgoing.map_or(minimized, |outgoing| {
                    let from = outgoing.transition.sample(now);
                    // A second action can arrive before rendering has refreshed the live snapshot.
                    *snapshot = outgoing.snapshot;
                    from
                }))
            } else if next.visible
                && old.visible
                && old.output == next.output
                && old.workspace == next.workspace
            {
                if interactive {
                    next.transition = old.transition.as_ref().map(|motion| Transition {
                        from: VisualRect {
                            opacity: motion.from.opacity,
                            ..rect
                        },
                        to: rect,
                        started: motion.started,
                    });
                    None
                } else if old.placement != next.placement || old.transition.is_some() {
                    Some(old.sample(now))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            next.visible.then(|| rect.inset(0.92).faded())
        };
        if let Some(from) = from {
            next.transition = Some(Transition {
                from,
                to: rect,
                started: now,
            });
        }
        self.tracked.insert(id, next);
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
                    from,
                    to: from.inset(0.88).faded(),
                    started: now,
                },
            });
        }
    }
    pub(crate) fn rect(&self, id: WindowId, rect: Rect, now: Instant) -> VisualRect {
        self.tracked
            .get(&id)
            .and_then(|old| old.transition.as_ref())
            .map_or_else(|| rect.into(), |motion| motion.sample(now))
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
        active || !self.departing.is_empty()
    }
    pub(crate) fn finish(&mut self) {
        for old in self.tracked.values_mut() {
            old.transition = None;
        }
    }
    pub(crate) fn departing(
        &self,
        id: WindowId,
        output: OutputId,
        origin: (i32, i32),
        now: Instant,
        elements: &mut Vec<SceneElement>,
        buffers: &mut Vec<SurfaceBuffer>,
    ) {
        for old in self
            .departing
            .iter()
            .filter(|old| old.id == id && old.output == output)
        {
            let Some(rect) = old.snapshot.rect else {
                continue;
            };
            let visual = old.transition.sample(now);
            elements.extend(old.snapshot.elements.iter().map(|element| {
                MotionElement::new(Rc::clone(element), rect, visual, origin).into()
            }));
            buffers.extend(old.snapshot.buffers.iter().cloned());
        }
    }
}
impl State {
    pub(crate) fn sync_animations(&mut self) {
        let targets = self.taskbar_targets();
        self.animations.sync(
            &self.policy,
            &mut self.windows,
            &targets,
            self.interaction.as_ref().map(|interaction| interaction.id),
            Instant::now(),
        );
        if self.animation_timer.is_some() || !self.animations.tick(Instant::now()) {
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
                    TimeoutAction::Drop
                }
            },
        ) {
            Ok(token) => self.animation_timer = Some(token),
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
            inner,
            source: source.into(),
            target,
            origin,
        }
    }
}
impl Element for MotionElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        // Snapshot elements use global coordinates at scale 1, including fixed physical solid geometry.
        let rect = self.inner.geometry(1.0.into()).to_f64();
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
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        if self.source == self.target {
            self.inner
                .opaque_regions(1.0.into())
                .into_iter()
                .map(|region| region.to_f64().upscale(scale).to_i32_round())
                .collect()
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
                self.pill,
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
            now += DURATION / 6;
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
        now += DURATION / 6;
        let before = desktop.visual(now);
        desktop.animations.remove(desktop.id, desktop.snapshot, now);
        let closing = desktop.animations.departing.first().unwrap();
        assert_eq!(closing.transition.sample(now), before);
        assert_eq!(closing.transition.sample(now + DURATION).opacity, 0.0);
        assert!(!desktop.animations.tick(now + DURATION));
    }

    #[test]
    fn rapid_minimize_restore_keeps_the_snapshot_without_a_render_between_actions() {
        let mut now = Instant::now();
        let mut desktop = Desktop::new(now);
        for _ in 0..20 {
            now += DURATION / 12;
            let before = desktop.visual(now);
            desktop.policy.minimize(desktop.id).unwrap();
            desktop.sync(now, false);
            assert_eq!(desktop.visual(now), before);
            assert_eq!(desktop.animations.departing.len(), 1);
            assert_eq!(desktop.animations.departing[0].transition.to, desktop.pill);

            now += DURATION / 12;
            let before = desktop.visual(now);
            desktop.policy.focus(desktop.id).unwrap();
            desktop.sync(now, false);
            assert_eq!(desktop.visual(now), before);
            assert!(desktop.animations.departing.is_empty());
            assert!(desktop.snapshot.rect.is_some());
        }
    }

    #[test]
    fn completed_minimize_restores_from_the_current_pill_and_close_interrupts_minimize() {
        let now = Instant::now();
        let mut desktop = Desktop::new(now);
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now + DURATION, false);
        assert_eq!(desktop.visual(now + DURATION * 2), desktop.pill);
        desktop.animations.tick(now + DURATION * 2);
        desktop.pill.x += 100.0;
        desktop.policy.focus(desktop.id).unwrap();
        desktop.sync(now + DURATION * 3, false);
        assert_eq!(desktop.visual(now + DURATION * 3), desktop.pill);

        // The next scene supplies the restored window's rendered content after the previous exit retired.
        desktop.snapshot.rect = Some(desktop.policy.window(desktop.id).unwrap().geometry());
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now + DURATION * 3 + DURATION / 4, false);
        let close_time = now + DURATION * 3 + DURATION / 2;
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
            before.inset(0.88).faded()
        );
    }

    #[test]
    fn moving_a_pill_retargets_an_active_minimize_without_jumping() {
        let now = Instant::now();
        let mut desktop = Desktop::new(now);
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now, false);
        let now = now + DURATION / 2;
        let before = desktop.visual(now);
        desktop.pill.x += 180.0;
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), before);
        assert_eq!(desktop.visual(now + DURATION), desktop.pill);
    }

    #[test]
    fn geometry_updates_preserve_motion_and_interactive_takeover_preserves_opacity() {
        let now = Instant::now();
        let mut desktop = Desktop::new(now);
        let now = now + DURATION / 4;
        let before = desktop.visual(now);
        let rect = Rect::new(200, 150, 500, 350).unwrap();
        desktop
            .policy
            .move_resize(desktop.id, OutputId(1), rect)
            .unwrap();
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), before);

        for step in 1..=3 {
            let now = now + DURATION / 8 * step;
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
            let from = VisualRect::from(rect).inset(0.92).faded();
            let mut tracked = Tracked::new(state.policy.window(id).unwrap(), true);
            tracked.transition = Some(Transition {
                from,
                to: rect.into(),
                started: now,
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
            from: first,
            to: last,
            started: now,
        };
        assert_eq!(motion.sample(now), first);
        assert_eq!(motion.sample(now + DURATION), last);
        let midway = motion.sample(now + DURATION / 2);
        assert!(midway.w > first.w && midway.w < last.w);
        let reverse = Transition {
            from: midway,
            to: first,
            started: now + DURATION / 2,
        };
        assert_eq!(reverse.sample(now + DURATION / 2), midway);
        assert_eq!(reverse.sample(now + DURATION * 2), first);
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
                transition: Some(Transition {
                    from: VisualRect::from(rect).inset(0.92).faded(),
                    to: rect.into(),
                    started: now,
                }),
            },
        );
        assert!(animations.tick(now));
        assert!(!animations.tick(now + DURATION));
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
                from: rect.into(),
                to: VisualRect::from(rect).faded(),
                started: now,
            },
            output: OutputId(1),
        });
        animations.sync_stack(&policy);
        assert_eq!(animations.stack().collect::<Vec<_>>(), vec![below, above]);
    }
}
