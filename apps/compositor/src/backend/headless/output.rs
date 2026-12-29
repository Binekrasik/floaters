//! One offscreen output: its swapchain, simulated vblanks and rendering.
use super::output_mode;
use crate::{
    cli::HeadlessOutputSpec,
    frame::{
        latency::{Diagnostics, FrameTiming, Metric},
        scheduling::{PreparedState, Schedule},
    },
    scene::{
        RenderedScene, Scene, SceneElement, partition_buffers, scanout::Scanout,
        update_surface_outputs,
    },
    state::State,
};
use anyhow::{Context, Result};
use floaters_core::{OutputId, Rect};
use floaters_vulkan::{OffscreenBuffer, VulkanRenderer};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Color32F, Offscreen,
            damage::OutputDamageTracker,
            element::{
                Element, Id, Kind, RenderElement, RenderElementPresentationState,
                RenderElementState, RenderElementStates, UnderlyingStorage,
            },
            sync::SyncPoint,
            utils::{Buffer, CommitCounter},
        },
    },
    desktop::utils::{
        OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
        surface_primary_scanout_output, take_presentation_feedback_surface_tree,
    },
    output::Output,
    reexports::{
        calloop::LoopHandle,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    },
    utils::{Logical, Monotonic, Point, Rectangle, Scale, Time},
    wayland::{dmabuf::get_dmabuf, presentation::Refresh},
};
use std::time::{Duration, Instant};

/// How long a simulated variable refresh display holds a frame before refreshing by itself.
const LONGEST_REFRESH: Duration = Duration::from_nanos(1_000_000_000 / 48);

/// Fixed 3-buffer offscreen swapchain tracking buffer ages and ownership across
/// displayed, queued, and prepared slots.
pub(crate) struct HeadlessSwapchain<B = OffscreenBuffer> {
    pub(super) buffers: [B; 3],
    /// How many composited frames ago each buffer was drawn, 1 for the latest and 0 for never.
    ages: [usize; 3],
    pub(super) displayed: Option<usize>,
    queued: Option<usize>,
    prepared: Option<usize>,
    last_rendered: Option<usize>,
}

impl HeadlessSwapchain {
    pub(super) fn new(renderer: &mut VulkanRenderer, width: u32, height: u32) -> Result<Self> {
        let size = (i32::try_from(width)?, i32::try_from(height)?).into();
        let buffers = [
            renderer.create_buffer(Fourcc::Argb8888, size)?,
            renderer.create_buffer(Fourcc::Argb8888, size)?,
            renderer.create_buffer(Fourcc::Argb8888, size)?,
        ];
        Ok(Self::from_buffers(buffers))
    }
}

impl<B> HeadlessSwapchain<B> {
    fn from_buffers(buffers: [B; 3]) -> Self {
        Self {
            buffers,
            ages: [0; 3],
            displayed: None,
            queued: None,
            prepared: None,
            last_rendered: None,
        }
    }

    fn acquire_free(&mut self) -> Option<(usize, usize)> {
        let slot = (0..3).find(|&i| {
            self.displayed != Some(i) && self.queued != Some(i) && self.prepared != Some(i)
        })?;
        Some((slot, self.ages[slot]))
    }

    fn buffer_mut(&mut self, slot: usize) -> &mut B {
        &mut self.buffers[slot]
    }

    /// Records a frame composited into `slot`. The damage tracker counts frames as they are drawn,
    /// so the buffers age here and not once the frame shows: the next one may be drawn before that.
    fn mark_prepared(&mut self, slot: usize) {
        self.prepared = Some(slot);
        self.last_rendered = Some(slot);
        for (index, age) in self.ages.iter_mut().enumerate() {
            if index == slot {
                *age = 1;
            } else if *age > 0 {
                *age = age.saturating_add(1);
            }
        }
    }

    fn latest_buffer(&self) -> Option<&B> {
        let slot = self.last_rendered.or(self.displayed)?;
        self.buffers.get(slot)
    }

    fn discard_prepared(&mut self) {
        self.prepared = None;
    }

    fn queue_prepared(&mut self) -> Option<usize> {
        let slot = self.prepared.take()?;
        self.queued = Some(slot);
        Some(slot)
    }

    fn present_queued(&mut self) -> Option<usize> {
        let slot = self.queued.take()?;
        self.displayed = Some(slot);
        Some(slot)
    }

    pub(super) fn reset_ages(&mut self) {
        self.ages = [0; 3];
    }
}

pub(super) struct HeadlessPrepared {
    feedback: OutputPresentationFeedback,
    buffers: Vec<Buffer>,
    pub(super) timing: FrameTiming,
    ready_at: Option<Duration>,
    pub(super) pixel_rgb: Option<u32>,
    /// Whether the simulated cursor plane shows the pointer over this frame.
    hardware_cursor: bool,
}

/// The states of a frame whose primary plane shows the element `shown` in front of all others.
fn plane_states(elements: &[SceneElement], shown: &Id) -> RenderElementStates {
    let scale = Scale::from(1.0);
    let states = elements.iter().map(|element| {
        let size = element.geometry(scale).size;
        let state = if element.id() == shown {
            RenderElementState {
                visible_area: usize::try_from(i64::from(size.w) * i64::from(size.h)).unwrap_or(0),
                presentation_state: RenderElementPresentationState::ZeroCopy,
            }
        } else {
            RenderElementState {
                visible_area: 0,
                presentation_state: RenderElementPresentationState::Skipped,
            }
        };
        (element.id().clone(), state)
    });
    RenderElementStates {
        states: states.collect(),
    }
}

/// The pending flip: a desktop frame, or only a new cursor position.
pub(super) struct HeadlessQueued {
    feedback: OutputPresentationFeedback,
    buffers: Vec<Buffer>,
    pub(super) timing: FrameTiming,
    ready_at: Option<Duration>,
    pub(super) pixel_rgb: Option<u32>,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Simulated output settings and frame facts are independent"
)]
pub(crate) struct HeadlessOutput {
    pub(crate) id: OutputId,
    pub(crate) output: Output,
    pub(crate) origin: (i32, i32),
    pub(crate) schedule: Schedule,
    pub(crate) latency: Diagnostics,
    pub(crate) effects: crate::scene::effects::Effects,
    /// Presented desktop frames for the performance overlay.
    pub(crate) perf: crate::overlays::performance::History,
    pub(super) refresh_interval: Duration,
    pub(super) next_vblank: Duration,
    pub(super) vblank_seq: u64,
    pub(super) swapchain: HeadlessSwapchain,
    pub(super) damage: OutputDamageTracker,
    pub(super) backdrops: crate::scene::blur::Backdrops,
    pub(super) prepared: Option<HeadlessPrepared>,
    pub(super) queued: Option<HeadlessQueued>,
    /// Where the latest commit put the pointer on the simulated cursor plane.
    pub(super) plane_cursor: Option<(f64, f64)>,
    /// The client buffer on the simulated primary plane in the latest rendered frame, `None`
    /// when that was composited.
    pub(super) direct: Option<(Id, CommitCounter)>,
    pub(super) rendering_buffers: Vec<(SyncPoint, Vec<Buffer>)>,
    pub(super) displayed_buffers: Vec<Buffer>,
    pub(super) last_rendered: Duration,
    pub(super) last_capture_sync: Option<SyncPoint>,
    pub(super) last_capture_eligible: bool,
    pub(super) pixel_probe: Option<(u32, u32)>,
    /// Presented frames that showed the display confirmation card.
    pub(crate) card_frames: u64,
    /// Whether the presented frame shows the locked session.
    pub(crate) shows_lock: bool,
    /// Modes and simulated EDID from `--headless-output`.
    pub(super) spec: HeadlessOutputSpec,
    /// Whether the output shows part of the desktop; a disabled output has no `wl_output`.
    pub(super) enabled: bool,
    pub(super) global: Option<smithay::reexports::wayland_server::backend::GlobalId>,
    /// Content rotation.
    pub(super) transform: crate::config::schema::Transform,
    /// Overscan inset in percent of the mode on every edge.
    pub(super) overscan: u8,
    /// Physical pixels per logical pixel.
    pub(super) scale: crate::config::schema::Scale,
    /// Simulated variable refresh: a flip shows as soon as the shortest refresh allows.
    pub(super) vrr: bool,
    /// Recorded colour profile; headless outputs have no gamma table.
    pub(super) color_profile: Option<String>,
}

impl HeadlessOutput {
    pub(crate) fn mapping(&self) -> Option<crate::outputs::layout::Mapping> {
        let mode = self.output.current_mode()?;
        crate::outputs::layout::mapping(
            self.origin,
            (
                u32::try_from(mode.size.w).ok()?,
                u32::try_from(mode.size.h).ok()?,
            ),
            self.overscan,
            self.transform,
            self.scale,
        )
    }

    pub(crate) fn area(&self) -> Option<Rect> {
        if !self.enabled {
            return None;
        }
        self.mapping().map(|mapping| mapping.area)
    }

    pub(crate) fn placement(&self) -> crate::outputs::layout::ScenePlacement {
        self.mapping().map_or(
            crate::outputs::layout::ScenePlacement::unscaled(self.origin),
            |mapping| mapping.placement(),
        )
    }

    /// Most recently rendered offscreen framebuffer for zero-recomposition async output capture.
    pub(crate) fn last_captured_buffer(&self) -> Option<(&OffscreenBuffer, Option<&SyncPoint>)> {
        if !self.enabled || !self.last_capture_eligible {
            return None;
        }
        let buffer = self.swapchain.latest_buffer()?;
        Some((buffer, self.last_capture_sync.as_ref()))
    }

    fn shown_cursor(&self, pointer: Point<f64, Logical>) -> Option<(f64, f64)> {
        let area = self.mapping()?.area;
        let x = pointer.x - f64::from(area.x());
        let y = pointer.y - f64::from(area.y());
        ((0.0..f64::from(area.width())).contains(&x)
            && (0.0..f64::from(area.height())).contains(&y))
        .then_some((pointer.x, pointer.y))
    }

    fn prepared_commit_at(&self, now: Duration) -> Option<Duration> {
        let frame = self.prepared.as_ref()?;
        self.schedule.prepared_commit_at(
            PreparedState {
                ready: frame.timing.sync.as_ref().is_none_or(SyncPoint::is_reached),
                fencing: true,
                hardware_cursor: frame.hardware_cursor,
                allow_tearing: false,
            },
            now,
        )
    }

    /// When the pending flip shows, `None` while it still waits for the GPU.
    fn flip_at(&self) -> Option<Duration> {
        let queued = self.queued.as_ref()?;
        if queued.timing.sync.is_some() {
            return None;
        }
        let requested = queued
            .timing
            .committed
            .into_iter()
            .chain(queued.ready_at)
            .max()?;
        if self.vrr {
            // The display scans out for one shortest refresh after every refresh, including
            // those it makes by itself while no flip arrives.
            let previous = self.next_vblank.saturating_sub(self.refresh_interval);
            let held = requested.saturating_sub(previous).as_nanos() / LONGEST_REFRESH.as_nanos();
            let held = LONGEST_REFRESH.saturating_mul(u32::try_from(held).unwrap_or(u32::MAX));
            return Some(requested.max(self.next_vblank.saturating_add(held)));
        }
        let late = requested
            .saturating_add(self.spec.commit_deadline)
            .saturating_sub(self.next_vblank)
            .as_nanos();
        let late = u32::try_from(late.div_ceil(self.refresh_interval.as_nanos())).ok()?;
        Some(
            self.next_vblank
                .saturating_add(self.refresh_interval.saturating_mul(late)),
        )
    }

    pub(crate) fn next_wakeup(&self, now: Duration) -> Option<Duration> {
        if !self.enabled {
            return None;
        }
        self.prepared_commit_at(now)
            .into_iter()
            .chain(self.schedule.deadline(now))
            .chain(self.queued.as_ref().and_then(|queued| {
                // An unwatched fence is looked at once per refresh.
                self.flip_at()
                    .or((!queued.timing.watched_sync).then_some(self.next_vblank))
            }))
            .min()
    }

    fn observe_render_wait(&mut self, wait: Duration) {
        self.schedule.observe_render_wait(wait);
        if let Some(suspended) =
            self.effects
                .observe(wait, self.schedule.interval(), std::time::Instant::now())
        {
            tracing::info!(
                output = %self.output.name(),
                suspended,
                wait_us = u64::try_from(wait.as_micros()).unwrap_or(u64::MAX),
                "backdrop blur suspension changed with composition speed"
            );
            self.schedule.request_damage();
        }
    }

    pub(super) fn retire_buffers_and_timing(&mut self, now: Duration) {
        self.rendering_buffers
            .retain(|(sync, _)| !sync.is_reached());
        let committed = self.queued.as_mut().and_then(|frame| {
            frame.timing.ready()?;
            let wait = frame.timing.gpu_wait()?;
            frame.ready_at = Some(
                (frame.timing.sampled + frame.timing.rendered)
                    .saturating_add(wait)
                    .min(now),
            );
            Some((wait, frame.timing.fenced))
        });
        if let Some((wait, fenced)) = committed {
            if fenced {
                self.observe_render_wait(wait);
            }
            self.latency.record(Metric::FenceReady, wait);
        }
        let prepared = self.prepared.as_mut().and_then(|frame| {
            frame.timing.ready()?;
            frame.ready_at = Some(now);
            frame.timing.gpu_wait()
        });
        if let Some(wait) = prepared {
            self.observe_render_wait(wait);
            self.latency.record(Metric::FenceReady, wait);
        }
    }

    /// Wakes the event loop when the GPU finishes the prepared frame, if nothing else would.
    pub(super) fn watch_prepared(
        &mut self,
        handle: &LoopHandle<'static, State>,
        now: Duration,
    ) -> Result<()> {
        if self.schedule.pending() || self.prepared_commit_at(now).is_some() {
            return Ok(());
        }
        if let Some(frame) = &mut self.prepared
            && !frame.timing.watched_sync
            && let Some(sync) = &frame.timing.sync
        {
            crate::runtime::watch_sync(handle, sync)?;
            frame.timing.watched_sync = true;
        }
        Ok(())
    }

    /// Shows the pending flip once its refresh passed. Returns whether it showed one.
    pub(super) fn advance_vblanks(&mut self, now: Duration) -> bool {
        let flip = self.flip_at().filter(|at| *at <= now);
        if let Some(vblank_at) = flip {
            let passed = vblank_at.saturating_sub(self.next_vblank).as_nanos()
                / self.refresh_interval.as_nanos();
            self.vblank_seq = self
                .vblank_seq
                .saturating_add(u64::try_from(passed).unwrap_or(u64::MAX))
                .saturating_add(1);
            self.next_vblank = vblank_at.saturating_add(self.refresh_interval);
            self.present(vblank_at, now);
        }
        if !self.vrr && now >= self.next_vblank {
            // Keep exact refresh phase without iterating through long idle intervals.
            let elapsed = now.saturating_sub(self.next_vblank);
            let steps = u32::try_from(elapsed.as_nanos() / self.refresh_interval.as_nanos())
                .unwrap_or(u32::MAX)
                .saturating_add(1);
            self.next_vblank = self
                .next_vblank
                .saturating_add(self.refresh_interval.saturating_mul(steps));
            self.vblank_seq = self.vblank_seq.saturating_add(u64::from(steps));
        }
        flip.is_some()
    }

    /// Reports the pending flip as shown at `vblank_at`.
    fn present(&mut self, vblank_at: Duration, now: Duration) {
        let Some(mut queued) = self.queued.take() else {
            return;
        };
        let cursor_only = queued.timing.cursor_only;
        if !cursor_only {
            let _slot = self.swapchain.present_queued();
            self.displayed_buffers = queued.buffers;
        }
        self.latency.record(
            Metric::Presentation,
            vblank_at.saturating_sub(queued.timing.sampled),
        );
        let missed = !cursor_only
            && queued
                .timing
                .target
                .is_some_and(|target| vblank_at > target.saturating_add(Duration::from_millis(1)));
        if missed {
            self.latency.missed();
        }
        self.latency
            .frame(&self.output.name(), &queued.timing, vblank_at, missed);
        if let Some(rgb) = queued.pixel_rgb {
            let ready_ns = queued
                .ready_at
                .map_or(0, |at| u64::try_from(at.as_nanos()).unwrap_or(u64::MAX));
            let presented_ns = u64::try_from(vblank_at.as_nanos()).unwrap_or(u64::MAX);
            let wakeup_jitter_us =
                u64::try_from(now.saturating_sub(vblank_at).as_micros()).unwrap_or(u64::MAX);
            tracing::info!(
                output = %self.output.name(),
                submission_id = queued.timing.submission_id,
                pixel_rgb = format_args!("{rgb:06x}"),
                gpu_ready_ns = ready_ns,
                presented_ns,
                wakeup_jitter_us,
                "headless_pixel"
            );
        }
        if !cursor_only {
            self.shows_lock = queued.timing.locked;
        }
        if queued.timing.trial_card {
            self.card_frames = self.card_frames.saturating_add(1);
        }
        let time = Time::<Monotonic>::from(vblank_at);
        queued.feedback.presented(
            time,
            Refresh::fixed(self.refresh_interval),
            self.vblank_seq,
            wp_presentation_feedback::Kind::Vsync,
        );
        if !cursor_only {
            self.schedule.observe_frame_cost(
                queued
                    .timing
                    .rendered
                    .saturating_add(queued.timing.gpu_wait().unwrap_or_default())
                    .saturating_add(queued.timing.commit_cpu.unwrap_or_default()),
            );
        }
        if let Some(frame) = self
            .schedule
            .completed(Some(vblank_at), Some(self.refresh_interval))
        {
            self.perf.presented(vblank_at, frame, &queued.timing);
        }
    }

    /// Commits a cursor-only flip when the schedule asks for one. Returns whether it did.
    pub(super) fn update_cursor(
        &mut self,
        pointer: (Point<f64, Logical>, Option<Duration>),
        now: Duration,
    ) -> bool {
        if !self.schedule.cursor_due(now) {
            return false;
        }
        let shown = self.shown_cursor(pointer.0);
        if shown.is_none() {
            // Hiding the plane takes a desktop frame, as on native outputs.
            self.schedule.set_cursor_plane(false);
            self.schedule.request();
            return false;
        }
        if shown == self.plane_cursor {
            self.schedule.cursor_updated();
            return false;
        }
        if let Some(sample) = pointer.1 {
            self.latency
                .record(Metric::PointerAge, now.saturating_sub(sample));
        }
        let mut timing = FrameTiming::new(now, self.schedule.target(now), Instant::now(), None, 0);
        timing.cursor_only = true;
        timing.committed = Some(now);
        timing.cursor = shown;
        self.plane_cursor = shown;
        self.queued = Some(HeadlessQueued {
            feedback: OutputPresentationFeedback::new(&self.output),
            buffers: Vec::new(),
            timing,
            ready_at: None,
            pixel_rgb: None,
        });
        self.latency.cursor(true);
        self.schedule.cursor_submitted();
        self.schedule.flip_started(now, false);
        true
    }

    pub(super) fn advance_prepared(
        &mut self,
        pointer: (Point<f64, Logical>, Option<Duration>),
        now: Duration,
    ) {
        if self
            .prepared_commit_at(now)
            .is_none_or(|commit_at| commit_at > now)
        {
            return;
        }
        let Some(frame) = self.prepared.take() else {
            return;
        };
        if let Some(sample) = pointer.1 {
            self.latency
                .record(Metric::PointerAge, now.saturating_sub(sample));
        }
        let fenced = frame
            .timing
            .sync
            .as_ref()
            .is_some_and(|sync| !sync.is_reached());
        let commit_started = Instant::now();
        self.swapchain.queue_prepared();
        let mut timing = frame.timing;
        if frame.hardware_cursor {
            timing.cursor = self.shown_cursor(pointer.0);
            self.plane_cursor = timing.cursor;
        }
        timing.committed = Some(now);
        timing.commit_cpu = Some(commit_started.elapsed());
        timing.fenced = fenced;
        self.queued = Some(HeadlessQueued {
            feedback: frame.feedback,
            buffers: frame.buffers,
            timing,
            ready_at: frame.ready_at,
            pixel_rgb: frame.pixel_rgb,
        });
        self.schedule.set_cursor_plane(frame.hardware_cursor);
        self.schedule.submitted();
        self.schedule.flip_started(now, fenced);
    }

    pub(crate) fn cancel_prepared(&mut self) {
        if let Some(mut frame) = self.prepared.take() {
            frame.feedback.discarded();
            self.swapchain.discard_prepared();
            if self.direct.take().is_some() {
                // The plane may still show an older client buffer, so the next frame counts as new.
                self.swapchain.reset_ages();
            }
            self.schedule.cancel_render();
        }
    }

    /// The frontmost of `elements` if the simulated primary plane can show it: a DMA-BUF that
    /// fills the output 1:1 and hides everything behind it.
    fn scanout_candidate<'a>(
        &self,
        renderer: &mut VulkanRenderer,
        elements: &'a [SceneElement],
    ) -> Option<&'a SceneElement> {
        if !self.spec.direct_scanout
            || self.pixel_probe.is_some()
            || self.transform != crate::config::schema::Transform::Normal
        {
            return None;
        }
        let output = Rectangle::from_size(self.output.current_mode()?.size);
        let scale = Scale::from(1.0);
        let element = elements.first()?;
        if element.geometry(scale) != output
            || element.src().size
                != output
                    .size
                    .to_f64()
                    .to_logical(1.0)
                    .to_buffer(1.0, smithay::utils::Transform::Normal)
            || !element
                .opaque_regions(scale)
                .iter()
                .any(|region| region.contains_rect(output))
        {
            return None;
        }
        match element.underlying_storage(renderer)? {
            UnderlyingStorage::Wayland(buffer) if get_dmabuf(buffer).is_ok() => Some(element),
            _ => None,
        }
    }

    /// Renders `elements` into swapchain buffer `slot`. The sync point is `None` when nothing
    /// changed in `age` frames.
    fn composite(
        &mut self,
        renderer: &mut VulkanRenderer,
        elements: &[SceneElement],
        slot: usize,
        mut age: usize,
    ) -> Result<(RenderElementStates, Option<SyncPoint>)> {
        let clear = Color32F::new(0.035, 0.045, 0.065, 1.0);
        let mut retried = false;
        renderer.set_pixel_probe(self.pixel_probe);
        let render_result = loop {
            let result = {
                let target = self.swapchain.buffer_mut(slot);
                let mut framebuffer = renderer.bind(target)?;
                self.damage
                    .render_output(renderer, &mut framebuffer, age, elements, clear)
            };
            // An exhausted command budget and a backdrop drawn over partial damage both
            // abort before GPU submission and render cleanly when repainted in full.
            let retry = matches!(
                &result,
                Err(smithay::backend::renderer::damage::Error::Rendering(
                    floaters_vulkan::Error::CommandCapacity
                        | floaters_vulkan::Error::PartialBackdrop,
                ))
            );
            if !retry || retried {
                break result;
            }
            tracing::debug!(output = %self.output.name(), "repainting headless frame in full");
            retried = true;
            self.swapchain.reset_ages();
            age = 0;
        };
        renderer.set_pixel_probe(None);
        let result = render_result.context("render headless output")?;
        let sync = result.damage.is_some().then_some(result.sync);
        Ok((result.states, sync))
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "Scene rendering, damage retry, sync registration, and feedback share one frame transaction"
    )]
    pub(super) fn render_scene(
        &mut self,
        renderer: &mut VulkanRenderer,
        scene: Scene<'_>,
        pointer_sample: Option<Duration>,
        now: Duration,
        render_started: Instant,
        clock: &smithay::utils::Clock<Monotonic>,
        handle: &LoopHandle<'static, State>,
        capture_active: bool,
    ) -> Result<RenderedScene> {
        let Some((slot, initial_age)) = self.swapchain.acquire_free() else {
            return Ok(RenderedScene {
                drawn: false,
                surfaces: Vec::new(),
            });
        };
        let shown_cursor = self.shown_cursor(scene.pointer_location);
        let locked = scene.lock.is_some();
        let trial_card = scene.confirm.is_some() && !locked;
        let capture_eligible = self.transform == crate::config::schema::Transform::Normal
            && self.overscan == 0
            && scene.overlay.is_none()
            && scene.secure.is_none()
            && !locked;
        self.backdrops
            .begin(self.effects.suspended(), Instant::now());
        let has_drag_icon = scene.drag_icon.is_some();
        let (mut elements, surfaces, guards) =
            scene.elements(renderer, self.id, self.placement(), &mut self.backdrops)?;
        let hardware_cursor = self.spec.cursor_plane
            && !has_drag_icon
            && self.scale == crate::config::schema::Scale::ONE
            && elements
                .first()
                .is_some_and(|element| element.kind() == Kind::Cursor);
        if hardware_cursor {
            elements.remove(0);
        }
        let scene_cpu = render_started.elapsed();
        self.latency.record(Metric::SceneCpu, scene_cpu);
        let submission_before = renderer.submission_id();
        let overlap = self.schedule.pending();
        let direct = self
            .scanout_candidate(renderer, &elements)
            .map(|element| (element.id().clone(), element.current_commit()));
        let scanned_out = direct.is_some();
        let (states, sync, empty) = if let Some((id, _)) = &direct {
            (plane_states(&elements, id), None, direct == self.direct)
        } else {
            // The damage since a composited frame says nothing about what the plane showed since.
            let age = if self.direct.is_some() {
                0
            } else {
                initial_age
            };
            let (states, sync) = self.composite(renderer, &elements, slot, age)?;
            let empty = sync.is_none();
            (states, sync, empty)
        };
        self.direct = direct;
        self.schedule.set_direct_scanout(self.direct.is_some());
        self.schedule.set_waits_for_flip(self.direct.is_some());
        let submitted = Instant::now();
        update_surface_outputs(&surfaces, &self.output, &states);
        let mut feedback = OutputPresentationFeedback::new(&self.output);
        for surface in &surfaces {
            take_presentation_feedback_surface_tree(
                surface,
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| surface_presentation_feedback_flags_from_states(surface, &states),
            );
        }
        let (mut scanout_guards, rendering_guards) = partition_buffers(guards, &states);
        let mut watched_sync = false;
        if let Some(sync) = &sync {
            self.rendering_buffers
                .push((sync.clone(), rendering_guards));
            let needs_sync_wakeup = !renderer.has_submission_capacity()
                || capture_active
                || self.pixel_probe.is_some()
                || self.vrr;
            if needs_sync_wakeup {
                crate::runtime::watch_sync(handle, sync)?;
                watched_sync = true;
            }
        } else if !empty {
            scanout_guards.extend(rendering_guards);
        }
        if sync.is_none() {
            self.observe_render_wait(Duration::ZERO);
        }
        if empty {
            let moved = hardware_cursor && shown_cursor != self.plane_cursor;
            self.schedule.empty(now);
            self.schedule.set_cursor_plane(hardware_cursor);
            if moved {
                self.schedule.request_cursor_damage();
            }
            feedback.discarded();
        } else {
            if !scanned_out {
                self.swapchain.mark_prepared(slot);
                self.last_capture_sync.clone_from(&sync);
            }
            self.last_capture_eligible = capture_eligible && !scanned_out;
            self.schedule.render_started(now);
            self.latency.record(
                Metric::SubmitCpu,
                submitted
                    .saturating_duration_since(render_started)
                    .saturating_sub(scene_cpu),
            );
            if let Some(sample) = pointer_sample {
                self.latency.record(
                    Metric::PointerAge,
                    Duration::from_micros(clock.now().as_micros()).saturating_sub(sample),
                );
            }
            let submission_id = if submission_before == renderer.submission_id() {
                0
            } else {
                renderer.submission_id()
            };
            let mut timing = FrameTiming::new(
                now,
                self.schedule.target(now),
                submitted,
                sync,
                submission_id,
            );
            timing.rendered = submitted.saturating_duration_since(render_started);
            timing.cursor = shown_cursor;
            timing.overlap = overlap;
            timing.scanout = self.spec.direct_scanout.then_some(if scanned_out {
                Scanout::Direct
            } else {
                Scanout::NotAttempted
            });
            timing.trial_card = trial_card;
            timing.locked = locked;
            timing.watched_sync = watched_sync;
            self.prepared = Some(HeadlessPrepared {
                feedback,
                buffers: scanout_guards,
                timing,
                ready_at: None,
                pixel_rgb: None,
                hardware_cursor,
            });
        }
        let schedule = &mut self.schedule;
        self.backdrops
            .schedule(handle, || schedule.request_damage());
        Ok(RenderedScene {
            drawn: !empty,
            surfaces,
        })
    }
}

impl HeadlessOutput {
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    fn modes(&self) -> Vec<crate::outputs::ModeDescription> {
        self.spec
            .modes
            .iter()
            .enumerate()
            .map(|(index, (width, height, hz))| {
                let refresh = hz.saturating_mul(1000);
                crate::outputs::ModeDescription {
                    id: crate::outputs::mode_id(*width, *height, refresh),
                    width: *width,
                    height: *height,
                    refresh_mhz: refresh,
                    preferred: index == 0,
                    interlaced: false,
                }
            })
            .collect()
    }

    pub(super) fn describe(&self) -> crate::outputs::OutputDescription {
        use crate::outputs::{Support, unsupported};
        let name = self.output.name();
        let current = self.output.current_mode().map(|mode| {
            crate::outputs::mode_id(
                u32::try_from(mode.size.w).unwrap_or(0),
                u32::try_from(mode.size.h).unwrap_or(0),
                u32::try_from(mode.refresh).unwrap_or(0),
            )
        });
        let mut supports = crate::outputs::unsupported_all("Simulated outputs can't change this");
        supports.enable = Support::Confirm;
        supports.mode = Support::Confirm;
        supports.position = Support::Live;
        supports.scale = Support::Confirm;
        supports.transform = Support::Confirm;
        supports.overscan = Support::Confirm;
        supports.overscan_max = crate::config::schema::MAX_OVERSCAN;
        supports.color_profile = Support::Confirm;
        supports.color_profiles = crate::outputs::color::installed();
        supports.vrr = if self.spec.vrr {
            Support::Confirm
        } else {
            unsupported("This display doesn't support variable refresh rate")
        };
        supports.hdr = unsupported(if self.spec.hdr {
            "Floaters can't drive HDR displays yet"
        } else {
            "This display doesn't support HDR"
        });
        let (make, model, serial) = self
            .spec
            .edid
            .clone()
            .map_or((None, None, None), |(make, model, serial)| {
                (Some(make), Some(model), serial)
            });
        let label = model.clone().unwrap_or_else(|| name.clone());
        crate::outputs::OutputDescription {
            identity: floaters_ipc::outputs::Identity {
                connector: name,
                make,
                model,
                serial,
            },
            session_output: self.enabled.then_some(self.id.0),
            label,
            physical_mm: None,
            primary: false,
            current: floaters_ipc::outputs::OutputSettings {
                transform: self.transform,
                overscan: self.overscan,
                scale: self.scale.factor(),
                vrr: self.vrr,
                color_profile: self.color_profile.clone(),
                ..crate::outputs::plain_settings(self.enabled, current, self.origin)
            },
            modes: self.modes(),
            supports,
        }
    }

    /// Drops frames in flight to the old mode or to a disabled output.
    pub(super) fn discard_frames(&mut self) {
        self.cancel_prepared();
        if let Some(mut queued) = self.queued.take() {
            queued.feedback.discarded();
            self.schedule.reset();
        }
    }

    /// Switches to `mode`, whose buffers the caller allocated so a failure changes nothing.
    pub(super) fn set_mode(
        &mut self,
        mode: (u32, u32, u32),
        swapchain: HeadlessSwapchain,
    ) -> Result<()> {
        let (width, height, refresh_hz) = mode;
        self.discard_frames();
        self.swapchain = swapchain;
        self.last_capture_sync = None;
        self.last_capture_eligible = false;
        self.output.change_current_state(
            Some(output_mode(width, height, refresh_hz)?),
            None,
            None,
            None,
        );
        self.damage = OutputDamageTracker::from_output(&self.output);
        self.backdrops = crate::scene::blur::Backdrops::default();
        self.refresh_interval = Duration::from_nanos(1_000_000_000 / u64::from(refresh_hz.max(1)));
        let now =
            Duration::from_micros(smithay::utils::Clock::<Monotonic>::new().now().as_micros());
        self.next_vblank = now.saturating_add(self.refresh_interval);
        self.schedule
            .completed(Some(now), Some(self.refresh_interval));
        tracing::info!(
            output = %self.output.name(),
            width,
            height,
            refresh_hz,
            "simulated headless mode changed"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::HeadlessSwapchain;

    #[test]
    fn buffers_age_with_every_frame_drawn_even_while_an_earlier_one_waits_to_show() {
        let mut swapchain = HeadlessSwapchain::from_buffers([(); 3]);
        let mut drawn_at = [None::<usize>; 3];
        for frame in 0..9 {
            let (slot, age) = swapchain
                .acquire_free()
                .expect("two of three buffers are in use");
            assert_eq!(age, drawn_at[slot].map_or(0, |drawn| frame - drawn));
            drawn_at[slot] = Some(frame);
            swapchain.mark_prepared(slot);
            swapchain.present_queued();
            swapchain.queue_prepared();
        }
    }
}
