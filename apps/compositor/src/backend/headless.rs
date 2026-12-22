//! Simulated multi-output headless backend using the native Vulkan renderer and 165Hz-capable
//! vblank scheduler without requiring a physical DRM display or nested parent compositor.
//!
//! Each simulated output owns a 3-buffer [`OffscreenBuffer`] swapchain, [`OutputDamageTracker`],
//! [`Schedule`], and independent monotonic vblank clock. Rendering runs on the real DRM render node
//! with the configured [`Composition`](floaters_vulkan::Composition) queue (`compute` or `graphics`),
//! real DMA-BUF import, exportable sync-file wakeups, and optional zero-stall 1x1 GPU pixel
//! readback verification.
use crate::{
    cli::{HeadlessOutputSpec, Options},
    frame::{
        latency::{Diagnostics, FrameTiming, Metric},
        scheduling::{Schedule, admission_order},
    },
    scene::{Scene, partition_buffers, update_surface_outputs},
    state::{State, client_data},
};
use anyhow::{Context, Result};
use floaters_core::{OutputId, Rect};
use floaters_vulkan::{OffscreenBuffer, VulkanRenderer};
use serde::Deserialize;
use smithay::{
    backend::{
        allocator::Fourcc,
        drm::{DrmDeviceFd, DrmNode, NodeType},
        input::{ButtonState, KeyState},
        renderer::{
            Bind, Color32F, Offscreen, damage::OutputDamageTracker, sync::SyncPoint, utils::Buffer,
        },
    },
    desktop::utils::{
        OutputPresentationFeedback, send_frames_surface_tree,
        surface_presentation_feedback_flags_from_states, surface_primary_scanout_output,
        take_presentation_feedback_surface_tree,
    },
    input::pointer::RelativeMotionEvent,
    output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::{
            EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken, generic::Generic,
        },
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{Display, DisplayHandle},
    },
    utils::{DeviceFd, Logical, Monotonic, Point, Time, Transform},
    wayland::{
        drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd},
        presentation::Refresh,
        socket::ListeningSocketSource,
    },
};
use std::{
    fs::File,
    io::{ErrorKind, Read},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{FileTypeExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Maximum line length accepted on the private simulated-input socket.
const MAX_INPUT_LINE: usize = 4096;
/// Maximum input messages drained per epoll readiness callback to keep dispatch bounded.
const MAX_INPUT_BATCH: usize = 256;
/// Maximum concurrent simulated-input clients.
const MAX_INPUT_CLIENTS: usize = 4;

/// Fixed 3-buffer offscreen swapchain tracking buffer ages and ownership across
/// displayed, queued, and prepared slots.
pub(crate) struct HeadlessSwapchain {
    buffers: [OffscreenBuffer; 3],
    ages: [usize; 3],
    displayed: Option<usize>,
    queued: Option<usize>,
    prepared: Option<usize>,
    last_rendered: Option<usize>,
}

impl HeadlessSwapchain {
    fn new(renderer: &mut VulkanRenderer, width: u32, height: u32) -> Result<Self> {
        let size = (i32::try_from(width)?, i32::try_from(height)?).into();
        let buffers = [
            renderer.create_buffer(Fourcc::Argb8888, size)?,
            renderer.create_buffer(Fourcc::Argb8888, size)?,
            renderer.create_buffer(Fourcc::Argb8888, size)?,
        ];
        Ok(Self {
            buffers,
            ages: [0; 3],
            displayed: None,
            queued: None,
            prepared: None,
            last_rendered: None,
        })
    }

    fn acquire_free(&mut self) -> Option<(usize, usize)> {
        let slot = (0..3).find(|&i| {
            self.displayed != Some(i) && self.queued != Some(i) && self.prepared != Some(i)
        })?;
        Some((slot, self.ages[slot]))
    }

    fn buffer_mut(&mut self, slot: usize) -> &mut OffscreenBuffer {
        &mut self.buffers[slot]
    }

    fn mark_prepared(&mut self, slot: usize) {
        self.prepared = Some(slot);
        self.last_rendered = Some(slot);
    }

    fn latest_buffer(&self) -> Option<&OffscreenBuffer> {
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
        for (index, age) in self.ages.iter_mut().enumerate() {
            if index == slot {
                *age = 1;
            } else if *age > 0 {
                *age = age.saturating_add(1);
            }
        }
        Some(slot)
    }

    fn reset_ages(&mut self) {
        self.ages = [0; 3];
    }
}

struct HeadlessPrepared {
    slot: usize,
    feedback: OutputPresentationFeedback,
    buffers: Vec<Buffer>,
    timing: FrameTiming,
    ready_at: Option<Duration>,
    pixel_rgb: Option<u32>,
}

struct HeadlessQueued {
    #[expect(dead_code, reason = "Retains slot index for diagnostics and symmetry")]
    slot: usize,
    feedback: OutputPresentationFeedback,
    buffers: Vec<Buffer>,
    timing: FrameTiming,
    ready_at: Option<Duration>,
    pixel_rgb: Option<u32>,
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
    refresh_interval: Duration,
    next_vblank: Duration,
    vblank_seq: u64,
    swapchain: HeadlessSwapchain,
    damage: OutputDamageTracker,
    backdrops: crate::scene::blur::Backdrops,
    prepared: Option<HeadlessPrepared>,
    queued: Option<HeadlessQueued>,
    rendering_buffers: Vec<(SyncPoint, Vec<Buffer>)>,
    displayed_buffers: Vec<Buffer>,
    last_rendered: Duration,
    last_submission_id: u64,
    last_capture_sync: Option<SyncPoint>,
    last_capture_eligible: bool,
    pixel_probe: Option<(u32, u32)>,
    /// Presented frames that showed the display confirmation card.
    pub(crate) card_frames: u64,
    /// Whether the presented frame shows the locked session.
    pub(crate) shows_lock: bool,
    /// Modes and simulated EDID from `--headless-output`.
    spec: HeadlessOutputSpec,
    /// Whether the output shows part of the desktop; a disabled output has no `wl_output`.
    enabled: bool,
    global: Option<smithay::reexports::wayland_server::backend::GlobalId>,
    /// Content rotation.
    transform: crate::config::schema::Transform,
    /// Overscan inset in percent of the mode on every edge.
    overscan: u8,
    /// Physical pixels per logical pixel.
    scale: crate::config::schema::Scale,
    /// Simulated variable refresh; frames keep their fixed pacing.
    vrr: bool,
    /// Recorded colour profile; headless outputs have no gamma table.
    color_profile: Option<String>,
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
        let _frame = self.prepared.as_ref()?;
        if self.schedule.pending() {
            return None;
        }
        Some(now)
    }

    fn next_wakeup(&self, now: Duration) -> Option<Duration> {
        if !self.enabled {
            return None;
        }
        self.prepared_commit_at(now)
            .into_iter()
            .chain(self.schedule.deadline(now))
            .chain(self.queued.is_some().then_some(self.next_vblank))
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

    fn retire_buffers_and_timing(&mut self, now: Duration) {
        self.rendering_buffers
            .retain(|(sync, _)| !sync.is_reached());
        let committed = self.queued.as_mut().and_then(|frame| {
            let readiness = frame.timing.ready()?;
            let (ready_at, wait) = if frame.timing.fenced && !frame.timing.watched_sync {
                let gpu = frame.timing.gpu.unwrap_or_default();
                let estimate = frame
                    .timing
                    .sampled
                    .saturating_add(frame.timing.rendered)
                    .saturating_add(gpu)
                    .min(now);
                (estimate, frame.timing.gpu.unwrap_or(readiness))
            } else {
                (now, readiness)
            };
            frame.ready_at = Some(ready_at);
            Some((wait, readiness, frame.timing.fenced))
        });
        if let Some((wait, readiness, fenced)) = committed {
            if fenced {
                self.observe_render_wait(wait);
            }
            self.latency.record(Metric::FenceReady, readiness);
        }
        let prepared = self.prepared.as_mut().and_then(|frame| {
            let readiness = frame.timing.ready()?;
            frame.ready_at = Some(now);
            Some(readiness)
        });
        if let Some(readiness) = prepared {
            self.observe_render_wait(readiness);
            self.latency.record(Metric::FenceReady, readiness);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "vblank advancement, timing reporting and feedback presentation share one transaction"
    )]
    fn advance_vblanks(&mut self, now: Duration) -> bool {
        if now < self.next_vblank {
            return false;
        }
        if self.queued.is_none() {
            // Keep exact refresh phase without iterating through long idle intervals.
            let elapsed = now.saturating_sub(self.next_vblank);
            let steps = u32::try_from(elapsed.as_nanos() / self.refresh_interval.as_nanos())
                .unwrap_or(u32::MAX)
                .saturating_add(1);
            self.next_vblank = self
                .next_vblank
                .saturating_add(self.refresh_interval.saturating_mul(steps));
            self.vblank_seq = self.vblank_seq.saturating_add(u64::from(steps));
            return false;
        }
        let mut presented = false;
        while now >= self.next_vblank {
            let vblank_at = self.next_vblank;
            self.next_vblank = self.next_vblank.saturating_add(self.refresh_interval);
            self.vblank_seq = self.vblank_seq.saturating_add(1);
            let can_present = self.queued.as_ref().is_some_and(|queued| {
                let committed_in_time = queued
                    .timing
                    .committed
                    .is_some_and(|committed| committed <= vblank_at);
                let fence_ready = queued.timing.sync.is_none()
                    && queued.ready_at.is_none_or(|ready| ready <= vblank_at);
                committed_in_time && fence_ready
            });
            if !can_present {
                continue;
            }
            let Some(mut queued) = self.queued.take() else {
                continue;
            };
            let _slot = self.swapchain.present_queued();
            self.displayed_buffers = queued.buffers;
            self.latency.record(
                Metric::Presentation,
                vblank_at.saturating_sub(queued.timing.sampled),
            );
            let missed = queued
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
            self.shows_lock = queued.timing.locked;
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
            let wait = if queued.timing.fenced && !queued.timing.watched_sync {
                queued
                    .timing
                    .gpu
                    .or(queued.timing.readiness)
                    .unwrap_or_default()
            } else {
                queued.timing.readiness.unwrap_or_default()
            };
            self.schedule.observe_frame_cost(
                queued
                    .timing
                    .rendered
                    .saturating_add(wait)
                    .saturating_add(queued.timing.commit_cpu.unwrap_or_default()),
            );
            if let Some(frame) = self
                .schedule
                .completed(Some(vblank_at), Some(self.refresh_interval))
            {
                self.perf.presented(vblank_at, frame, &queued.timing);
            }
            presented = true;
            break;
        }
        // Catch up any remaining past vblanks if nothing is queued anymore.
        if self.queued.is_none() && now >= self.next_vblank {
            let elapsed = now.saturating_sub(self.next_vblank);
            let steps = u32::try_from(elapsed.as_nanos() / self.refresh_interval.as_nanos())
                .unwrap_or(u32::MAX)
                .saturating_add(1);
            self.next_vblank = self
                .next_vblank
                .saturating_add(self.refresh_interval.saturating_mul(steps));
            self.vblank_seq = self.vblank_seq.saturating_add(u64::from(steps));
        }
        presented
    }

    fn advance_prepared(&mut self, pointer_sample: Option<Duration>, now: Duration) {
        if self
            .prepared_commit_at(now)
            .is_none_or(|commit_at| commit_at > now)
        {
            return;
        }
        let Some(frame) = self.prepared.take() else {
            return;
        };
        if let Some(sample) = pointer_sample {
            self.latency
                .record(Metric::PointerAge, now.saturating_sub(sample));
        }
        let fenced = frame
            .timing
            .sync
            .as_ref()
            .is_some_and(|sync| !sync.is_reached());
        let commit_started = Instant::now();
        let slot = self.swapchain.queue_prepared().unwrap_or(frame.slot);
        let mut timing = frame.timing;
        timing.committed = Some(now);
        timing.commit_cpu = Some(commit_started.elapsed());
        timing.fenced = fenced;
        self.queued = Some(HeadlessQueued {
            slot,
            feedback: frame.feedback,
            buffers: frame.buffers,
            timing,
            ready_at: frame.ready_at,
            pixel_rgb: frame.pixel_rgb,
        });
        self.schedule.set_cursor_plane(false);
        self.schedule.submitted();
        self.schedule.flip_started(now);
    }

    pub(crate) fn cancel_prepared(&mut self) {
        if let Some(mut frame) = self.prepared.take() {
            frame.feedback.discarded();
            self.swapchain.discard_prepared();
            self.schedule.cancel_render();
        }
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "Scene rendering, damage retry, sync registration, and feedback share one frame transaction"
    )]
    fn render_scene(
        &mut self,
        renderer: &mut VulkanRenderer,
        scene: Scene<'_>,
        pointer_sample: Option<Duration>,
        now: Duration,
        render_started: Instant,
        clock: &smithay::utils::Clock<Monotonic>,
        handle: &LoopHandle<'static, State>,
        capture_active: bool,
        has_fifo: bool,
        fifo_signaled: &mut Vec<smithay::reexports::wayland_server::Client>,
    ) -> Result<bool> {
        let Some((slot, initial_age)) = self.swapchain.acquire_free() else {
            return Ok(false);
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
        let (elements, surfaces, guards) =
            scene.elements(renderer, self.id, self.placement(), &mut self.backdrops)?;
        let scene_cpu = render_started.elapsed();
        self.latency.record(Metric::SceneCpu, scene_cpu);
        let submission_before = renderer.submission_id();
        let overlap = self.schedule.pending();
        let clear = Color32F::new(0.035, 0.045, 0.065, 1.0);
        let mut age = initial_age;
        let mut retried = false;
        renderer.set_pixel_probe(self.pixel_probe);
        let render_result = loop {
            let result = {
                let target = self.swapchain.buffer_mut(slot);
                let mut framebuffer = renderer.bind(target)?;
                self.damage
                    .render_output(renderer, &mut framebuffer, age, &elements, clear)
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
        let submitted = Instant::now();
        let empty = result.damage.is_none();
        let sync = (!empty).then(|| result.sync.clone());
        update_surface_outputs(&surfaces, &self.output, &result.states);
        let mut feedback = OutputPresentationFeedback::new(&self.output);
        for surface in &surfaces {
            take_presentation_feedback_surface_tree(
                surface,
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(surface, &result.states)
                },
            );
        }
        let (mut scanout_guards, rendering_guards) = partition_buffers(guards, &result.states);
        let mut watched_sync = false;
        if let Some(sync) = &sync {
            self.rendering_buffers
                .push((sync.clone(), rendering_guards));
            let needs_sync_wakeup = !renderer.has_submission_capacity()
                || capture_active
                || self.pixel_probe.is_some()
                || self.latency.enabled
                || self.latency.frames;
            if needs_sync_wakeup {
                crate::runtime::watch_sync(handle, sync)?;
                watched_sync = true;
            }
        } else if !empty {
            scanout_guards.extend(rendering_guards);
        }
        drop(result);
        if sync.is_none() {
            self.observe_render_wait(Duration::ZERO);
        }
        if empty {
            self.schedule.empty(now);
            feedback.discarded();
        } else {
            self.swapchain.mark_prepared(slot);
            self.last_capture_sync.clone_from(&sync);
            self.last_capture_eligible = capture_eligible;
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
            timing.trial_card = trial_card;
            timing.locked = locked;
            timing.watched_sync = watched_sync;
            self.last_submission_id = timing.submission_id;
            self.prepared = Some(HeadlessPrepared {
                slot,
                feedback,
                buffers: scanout_guards,
                timing,
                ready_at: None,
                pixel_rgb: None,
            });
        }
        let now_time = clock.now();
        for surface in surfaces {
            send_frames_surface_tree(
                &surface,
                &self.output,
                now_time,
                None,
                surface_primary_scanout_output,
            );
            if has_fifo {
                crate::protocols::fifo::clear_surface_tree(
                    &surface,
                    Some(&self.output),
                    fifo_signaled,
                );
            }
        }
        let schedule = &mut self.schedule;
        self.backdrops
            .schedule(handle, || schedule.request_damage());
        Ok(!empty)
    }
}

pub(crate) struct HeadlessBackend {
    pub(crate) renderer: VulkanRenderer,
    pub(crate) outputs: Vec<HeadlessOutput>,
    input_clients: usize,
    next_input_id: u64,
    input_tokens: Vec<(u64, RegistrationToken)>,
    display: DisplayHandle,
}

fn output_mode(width: u32, height: u32, refresh_hz: u32) -> Result<OutputMode> {
    Ok(OutputMode {
        size: (i32::try_from(width)?, i32::try_from(height)?).into(),
        refresh: i32::try_from(refresh_hz.saturating_mul(1000))?,
    })
}

impl HeadlessBackend {
    #[expect(
        clippy::too_many_lines,
        reason = "Each simulated output's mode, schedule, swapchain and global start together"
    )]
    fn new(
        device: Option<&Path>,
        specs: &[HeadlessOutputSpec],
        composition: floaters_vulkan::Composition,
        display: &DisplayHandle,
        now: Duration,
    ) -> Result<(Self, PathBuf)> {
        let render_path = select_render_node(device)?;
        let mut renderer = VulkanRenderer::new_with_options(
            &render_path,
            floaters_vulkan::GpuPriority::High,
            composition,
        )
        .context("initialize headless Vulkan renderer")?;
        let mut outputs = Vec::with_capacity(specs.len());
        let mut x = 0i32;
        let count = specs.len().max(1);
        for (index, spec) in specs.iter().enumerate() {
            let (width, height, refresh_hz) = spec.preferred();
            let name = format!("Headless-{}", index + 1);
            let (make, model) = spec.edid.as_ref().map_or_else(
                || {
                    (
                        "Floaters".to_owned(),
                        format!("Simulated {width}x{height}@{refresh_hz}Hz"),
                    )
                },
                |(make, model, _)| (make.clone(), model.clone()),
            );
            let output = Output::new(
                name.clone(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make,
                    model,
                },
            );
            let mode = output_mode(width, height, refresh_hz)?;
            output.change_current_state(
                Some(mode),
                Some(Transform::Normal),
                None,
                Some((x, 0).into()),
            );
            output.set_preferred(mode);
            let global = output.create_global::<State>(display);
            let damage = OutputDamageTracker::from_output(&output);
            let swapchain = HeadlessSwapchain::new(&mut renderer, width, height)?;
            let refresh_interval = Duration::from_nanos(1_000_000_000 / u64::from(refresh_hz));
            // Stagger multi-output vblank phases deterministically across the refresh interval.
            let phase = Duration::from_nanos(
                u64::try_from(refresh_interval.as_nanos()).unwrap_or(0)
                    * u64::try_from(index).unwrap_or(0)
                    / u64::try_from(count).unwrap_or(1),
            );
            let next_vblank = now.saturating_add(refresh_interval).saturating_add(phase);
            let mut schedule = Schedule::default();
            schedule.set_cursor_plane(false);
            schedule.completed(
                Some(next_vblank.saturating_sub(refresh_interval)),
                Some(refresh_interval),
            );
            schedule.request();
            let id = OutputId(u32::try_from(index + 1)?);
            tracing::info!(
                ?id,
                connector = %name,
                origin_x = x,
                width,
                height,
                refresh_hz,
                phase_us = u64::try_from(phase.as_micros()).unwrap_or(u64::MAX),
                composition = ?renderer.composition(),
                device = renderer.device_name(),
                "simulated headless output ready"
            );
            outputs.push(HeadlessOutput {
                id,
                output,
                origin: (x, 0),
                schedule,
                latency: Diagnostics::default(),
                effects: crate::scene::effects::Effects::default(),
                perf: crate::overlays::performance::History::default(),
                refresh_interval,
                next_vblank,
                vblank_seq: 0,
                swapchain,
                damage,
                backdrops: crate::scene::blur::Backdrops::default(),
                prepared: None,
                queued: None,
                rendering_buffers: Vec::new(),
                displayed_buffers: Vec::new(),
                last_rendered: Duration::ZERO,
                last_submission_id: 0,
                last_capture_sync: None,
                last_capture_eligible: false,
                pixel_probe: None,
                card_frames: 0,
                shows_lock: false,
                spec: spec.clone(),
                enabled: true,
                global: Some(global),
                transform: crate::config::schema::Transform::Normal,
                overscan: 0,
                scale: crate::config::schema::Scale::ONE,
                vrr: false,
                color_profile: None,
            });
            x = x.saturating_add(i32::try_from(width)?);
        }
        // Each output holds at most one prepared and one queued frame, plus headroom for async captures.
        renderer.set_submission_slots(outputs.len().saturating_mul(2).saturating_add(4));
        Ok((
            Self {
                renderer,
                outputs,
                input_clients: 0,
                next_input_id: 1,
                input_tokens: Vec::new(),
                display: display.clone(),
            },
            render_path,
        ))
    }

    pub(crate) fn areas(&self) -> impl Iterator<Item = (OutputId, Rect)> + '_ {
        self.outputs
            .iter()
            .filter_map(|output| Some((output.id, output.area()?)))
    }

    fn retire_submissions(&mut self) -> Result<()> {
        if !self.renderer.is_idle() {
            self.renderer
                .reap()
                .context("retire headless Vulkan submissions")?;
        }
        if self.renderer.has_submission_capacity() {
            for output in &mut self.outputs {
                output.schedule.capacity_available();
            }
        }
        for timing in self.renderer.take_timings() {
            for output in &mut self.outputs {
                let frame = output
                    .prepared
                    .as_mut()
                    .map(|frame| &mut frame.timing)
                    .into_iter()
                    .chain(output.queued.as_mut().map(|frame| &mut frame.timing))
                    .find(|frame| frame.submission_id == timing.id);
                if let Some(frame) = frame {
                    if let Some(execution) = timing.execution {
                        output.latency.record(Metric::GpuExecution, execution);
                        frame.gpu = Some(execution);
                    }
                    break;
                }
            }
        }
        for (submission_id, rgb) in self.renderer.take_pixel_samples() {
            for output in &mut self.outputs {
                if let Some(prepared) = &mut output.prepared
                    && prepared.timing.submission_id == submission_id
                {
                    prepared.pixel_rgb = Some(rgb);
                    break;
                }
                if let Some(queued) = &mut output.queued
                    && queued.timing.submission_id == submission_id
                {
                    queued.pixel_rgb = Some(rgb);
                    break;
                }
            }
        }
        Ok(())
    }

    fn set_pixel_probe(&mut self, output_name: &str, x: u32, y: u32) {
        for output in &mut self.outputs {
            if output.output.name() == output_name
                && let Some(mode) = output.output.current_mode()
                && i64::from(x) < i64::from(mode.size.w)
                && i64::from(y) < i64::from(mode.size.h)
            {
                output.pixel_probe = Some((x, y));
                tracing::info!(
                    output = %output.output.name(),
                    x,
                    y,
                    "headless pixel probe armed"
                );
            }
        }
    }

    fn clear_pixel_probe(&mut self) {
        for output in &mut self.outputs {
            output.pixel_probe = None;
        }
    }
}

fn select_render_node(requested: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = requested {
        let node = DrmNode::from_path(path).context("identify requested DRM device")?;
        if let Some(Ok(render)) = node.node_with_type(NodeType::Render) {
            return render
                .dev_path()
                .context("requested DRM device has no render node path");
        }
        return Ok(path.to_owned());
    }
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .context("enumerate /dev/dri render nodes")?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    nodes
        .into_iter()
        .next()
        .context("no /dev/dri/renderD* device found for headless Vulkan rendering")
}

/// Removes the private input socket when the headless compositor exits.
struct InputSocketGuard {
    path: PathBuf,
}

impl Drop for InputSocketGuard {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(?error, "remove headless input socket");
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InputMessage {
    Motion {
        x: f64,
        y: f64,
        #[serde(default)]
        sent_ns: Option<u64>,
    },
    RelativeMotion {
        dx: f64,
        dy: f64,
        #[serde(default)]
        sent_ns: Option<u64>,
    },
    Button {
        code: u32,
        pressed: bool,
    },
    Key {
        code: u32,
        pressed: bool,
    },
    PixelProbe {
        output: String,
        x: u32,
        y: u32,
    },
    PixelProbeClear,
    PlaceWindow {
        window: u64,
        output: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

fn apply_input_message(state: &mut State, message: InputMessage) {
    let now_us = state.clock.now().as_micros();
    let now = Duration::from_micros(now_us);
    let time = state.clock.now().as_millis();
    match message {
        InputMessage::Motion { x, y, sent_ns } if x.is_finite() && y.is_finite() => {
            let sample = sent_ns.map_or(now, Duration::from_nanos);
            state.pointer_sample = Some(sample);
            state
                .latency
                .record(Metric::InputDispatch, now.saturating_sub(sample));
            state.motion((x, y).into(), time);
        }
        InputMessage::RelativeMotion { dx, dy, sent_ns } if dx.is_finite() && dy.is_finite() => {
            let sample = sent_ns.map_or(now, Duration::from_nanos);
            state.pointer_sample = Some(sample);
            state
                .latency
                .record(Metric::InputDispatch, now.saturating_sub(sample));
            let delta = (dx, dy).into();
            state.relative_motion(&RelativeMotionEvent {
                delta,
                delta_unaccel: delta,
                utime: now_us,
            });
            state.motion(state.pointer_location + delta, time);
        }
        InputMessage::Button { code, pressed } if (0x110..=0x117).contains(&code) => {
            state.button(
                code,
                if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
                time,
            );
        }
        InputMessage::Key { code, pressed } if code <= 767 => {
            state.keyboard_input(
                (code + 8).into(),
                if pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
                time,
            );
        }
        InputMessage::PixelProbe { output, x, y } => {
            if let Some(headless) = &mut state.headless {
                headless.set_pixel_probe(&output, x, y);
            }
        }
        InputMessage::PixelProbeClear => {
            if let Some(headless) = &mut state.headless {
                headless.clear_pixel_probe();
            }
        }
        InputMessage::PlaceWindow {
            window,
            output,
            x,
            y,
            width,
            height,
        } => {
            let target = state
                .windows
                .values()
                .find(|entry| entry.external_id == window)
                .map(|entry| entry.id);
            if let (Some(id), Ok(geometry)) = (target, Rect::new(x, y, width, height)) {
                let old_output = state
                    .policy
                    .window(id)
                    .map_or(OutputId(output), floaters_core::Window::output);
                if state
                    .policy
                    .move_resize(id, OutputId(output), geometry)
                    .is_ok()
                {
                    state.configure_interaction(id, old_output);
                    state.request_redraw();
                }
            }
        }
        _ => tracing::warn!("ignoring invalid headless input message"),
    }
}

fn listen_input_socket(
    handle: &LoopHandle<'static, State>,
    path: PathBuf,
) -> Result<InputSocketGuard> {
    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_socket())
        && UnixStream::connect(&path)
            .is_err_and(|error| error.kind() == ErrorKind::ConnectionRefused)
    {
        std::fs::remove_file(&path).context("remove inactive headless input socket")?;
    }
    let listener = UnixListener::bind(&path).context("bind headless input socket")?;
    let guard = InputSocketGuard { path };
    std::fs::set_permissions(&guard.path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let loop_handle = handle.clone();
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            move |_, listener, state| {
                for _ in 0..MAX_INPUT_CLIENTS {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                        Err(error) => {
                            tracing::warn!(?error, "accept headless input client");
                            break;
                        }
                    };
                    let under_limit = state
                        .headless
                        .as_ref()
                        .is_some_and(|headless| headless.input_clients < MAX_INPUT_CLIENTS);
                    if !under_limit {
                        continue;
                    }
                    if !rustix::net::sockopt::socket_peercred(&stream)
                        .is_ok_and(|cred| cred.uid == rustix::process::getuid())
                    {
                        continue;
                    }
                    if let Err(error) = stream.set_nonblocking(true) {
                        tracing::warn!(?error, "configure headless input client");
                        continue;
                    }
                    let client_id = if let Some(headless) = &mut state.headless {
                        headless.input_clients = headless.input_clients.saturating_add(1);
                        let id = headless.next_input_id;
                        headless.next_input_id = headless.next_input_id.wrapping_add(1);
                        id
                    } else {
                        continue;
                    };
                    let mut pending = Vec::new();
                    match loop_handle.insert_source(
                        Generic::new(stream, Interest::READ, Mode::Level),
                        move |_, stream, state| {
                            let action = drain_input_client(stream, &mut pending, state);
                            if matches!(action, PostAction::Remove)
                                && let Some(headless) = &mut state.headless
                            {
                                headless.input_clients = headless.input_clients.saturating_sub(1);
                                headless.input_tokens.retain(|(id, _)| *id != client_id);
                            }
                            Ok(action)
                        },
                    ) {
                        Ok(token) => {
                            if let Some(headless) = &mut state.headless {
                                headless.input_tokens.push((client_id, token));
                            }
                        }
                        Err(error) => {
                            tracing::warn!(error = ?error.error, "register headless input client");
                            if let Some(headless) = &mut state.headless {
                                headless.input_clients = headless.input_clients.saturating_sub(1);
                            }
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| error.error)
        .context("register headless input listener")?;
    tracing::info!(path = %guard.path.display(), "event-driven headless input socket listening");
    Ok(guard)
}

#[expect(
    clippy::too_many_lines,
    reason = "input framing, drag motion coalescing and batch flush stay together"
)]
fn drain_input_client(
    mut stream: &UnixStream,
    pending: &mut Vec<u8>,
    state: &mut State,
) -> PostAction {
    let mut scratch = [0u8; 16384];
    let mut eof = false;
    loop {
        match stream.read(&mut scratch) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(count) => {
                pending.extend_from_slice(&scratch[..count]);
                if pending.len() > MAX_INPUT_LINE * 32 {
                    tracing::warn!("headless input client exceeded buffer bound; disconnecting");
                    return PostAction::Remove;
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => {
                tracing::debug!(?error, "read headless input client");
                return PostAction::Remove;
            }
        }
    }
    let mut processed = 0usize;
    let mut offset = 0usize;
    let mut disconnect = false;
    let mut saw_drag_motion = false;
    let mut saw_non_drag = false;
    let mut pending_abs_motion: Option<(f64, f64, Option<u64>)> = None;
    let mut pending_rel_motion: Option<(f64, f64, Option<u64>)> = None;
    let flush_motion = |state: &mut State,
                        abs: &mut Option<(f64, f64, Option<u64>)>,
                        rel: &mut Option<(f64, f64, Option<u64>)>| {
        if let Some((x, y, sent_ns)) = abs.take() {
            apply_input_message(state, InputMessage::Motion { x, y, sent_ns });
        }
        if let Some((dx, dy, sent_ns)) = rel.take() {
            apply_input_message(state, InputMessage::RelativeMotion { dx, dy, sent_ns });
        }
    };
    while processed < MAX_INPUT_BATCH {
        let Some(rel_newline) = pending[offset..].iter().position(|&byte| byte == b'\n') else {
            break;
        };
        let line_end = offset + rel_newline;
        let line_len = rel_newline + 1;
        if line_len > MAX_INPUT_LINE {
            tracing::warn!("headless input line exceeds bound; disconnecting");
            disconnect = true;
            break;
        }
        let trimmed = &pending[offset..line_end];
        offset = line_end + 1;
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_slice::<InputMessage>(trimmed) {
            Ok(message) => {
                if state.is_window_operation_active() {
                    match message {
                        InputMessage::Motion { x, y, sent_ns }
                            if x.is_finite() && y.is_finite() =>
                        {
                            if pending_rel_motion.is_some() {
                                flush_motion(
                                    state,
                                    &mut pending_abs_motion,
                                    &mut pending_rel_motion,
                                );
                            }
                            pending_abs_motion = Some((x, y, sent_ns));
                            saw_drag_motion = true;
                            processed += 1;
                            continue;
                        }
                        InputMessage::RelativeMotion { dx, dy, sent_ns }
                            if dx.is_finite() && dy.is_finite() =>
                        {
                            if pending_abs_motion.is_some() {
                                flush_motion(
                                    state,
                                    &mut pending_abs_motion,
                                    &mut pending_rel_motion,
                                );
                            }
                            if let Some((adx, ady, last_ns)) = &mut pending_rel_motion {
                                *adx += dx;
                                *ady += dy;
                                *last_ns = sent_ns;
                            } else {
                                pending_rel_motion = Some((dx, dy, sent_ns));
                            }
                            saw_drag_motion = true;
                            processed += 1;
                            continue;
                        }
                        _ => {}
                    }
                }
                flush_motion(state, &mut pending_abs_motion, &mut pending_rel_motion);
                apply_input_message(state, message);
                saw_non_drag = true;
                processed += 1;
            }
            Err(error) => {
                tracing::warn!(?error, "invalid headless input JSON");
            }
        }
    }
    flush_motion(state, &mut pending_abs_motion, &mut pending_rel_motion);
    if offset > 0 {
        pending.drain(..offset);
    }
    if disconnect {
        return PostAction::Remove;
    }
    state.input_pending = pending.contains(&b'\n');
    if saw_non_drag {
        state.non_drag_event = true;
        state.drag_motion_only = false;
    } else if saw_drag_motion && !state.non_drag_event {
        state.drag_motion_only = true;
    }
    if eof && pending.is_empty() {
        PostAction::Remove
    } else {
        PostAction::Continue
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Headless compositor initialization and main loop share local calloop/display ownership"
)]
pub(crate) fn run(options: &Options) -> Result<()> {
    let mut event_loop =
        EventLoop::<State>::try_new().context("create headless compositor event loop")?;
    let handle = event_loop.handle();
    crate::runtime::lifecycle::stop_on_termination(&handle)?;
    let mut display = Display::<State>::new().context("create headless Wayland display")?;
    let mut state = State::new_with_safe_mode(
        display.handle(),
        "floaters-headless",
        handle.clone(),
        options.safe_mode,
    )?;
    smithay::wayland::presentation::PresentationState::new::<State>(
        &display.handle(),
        u32::try_from(state.clock.id() as i32).expect("monotonic clock ID is positive"),
    );
    crate::protocols::commit_timing::init(&display.handle());
    let specs = if options.headless_outputs.is_empty() {
        vec![HeadlessOutputSpec::single(1920, 1080, 60)]
    } else {
        options.headless_outputs.clone()
    };
    let now = Duration::from_micros(state.clock.now().as_micros());
    let (mut backend, render_path) = HeadlessBackend::new(
        options.device.as_deref(),
        &specs,
        options.composition,
        &display.handle(),
        now,
    )?;
    state.dmabuf_global(&backend.renderer)?;
    if let Ok(file) = File::options().read(true).write(true).open(&render_path) {
        let drm_fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
        if supports_syncobj_eventfd(&drm_fd) {
            state.syncobj = Some(DrmSyncobjState::new::<State>(&display.handle(), drm_fd));
        }
    }
    state.latency.enabled = options.latency_trace;
    state.latency.frames = options.frame_trace;
    for output in &mut backend.outputs {
        output.latency.enabled = options.latency_trace;
        output.latency.frames = options.frame_trace;
    }
    let areas: Vec<_> = backend.areas().collect();
    state.headless = Some(backend);
    crate::overlays::performance::enable(&mut state, &handle, options.perf_overlay)?;
    for (id, area) in areas {
        state.policy.add_output(id, area)?;
    }
    state.refresh_layers()?;
    state.configure_windows();
    state.start_configuration(options)?;
    state.test_input = options.test_input;

    let listener = options
        .socket
        .as_deref()
        .map_or_else(
            ListeningSocketSource::new_auto,
            ListeningSocketSource::with_name,
        )
        .context("bind headless Wayland socket")?;
    let _ipc = crate::ipc::listen(&handle, listener.socket_name())?;
    let _input_socket = options
        .input_socket
        .clone()
        .map(|path| listen_input_socket(&handle, path))
        .transpose()?;
    let x11_display = state.start_xwayland(options.xwayland)?;
    state.companion = Some(crate::session::companion::Companion::start(
        options.shell,
        listener.socket_name(),
        x11_display.as_deref(),
        &state.cursor_theme.settings,
    )?);
    state.locker = Some(crate::session::locker::Locker::new(
        listener.socket_name(),
        &state.cursor_theme.settings,
    ));
    if options.logind {
        state.logind = Some(crate::session::logind::start(&handle)?);
    }
    if options.warden {
        state.start_warden(crate::session::warden::Warden::new(
            "access,screencast,askpass",
            options.test_prompt,
        )?)?;
    }
    tracing::info!(
        socket = ?listener.socket_name(),
        outputs = specs.len(),
        "headless compositor ready"
    );
    handle
        .insert_source(listener, |stream, (), state| {
            if let Err(error) = state.display.insert_client(stream, client_data()) {
                tracing::warn!(?error, "accept headless client");
            } else {
                state.clients_readable = true;
            }
        })
        .map_err(|error| error.error)
        .context("register headless Wayland listener")?;
    let poll_fd = display
        .backend()
        .poll_fd()
        .try_clone_to_owned()
        .context("duplicate headless Wayland poll fd")?;
    handle
        .insert_source(
            Generic::new(poll_fd, Interest::READ, Mode::Level),
            |_, _, state| {
                state.clients_readable = true;
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| error.error)
        .context("register headless Wayland readiness")?;
    let _cpu_priority = crate::frame::scheduling::prioritize_event_loop();

    let mut timeout = Some(Duration::ZERO);
    let mut clients_pending = false;
    let mut next_deadline: Option<Duration> = None;
    let mut input_paused = false;
    while state.running {
        state.drag_motion_only = false;
        state.non_drag_event = false;
        event_loop
            .dispatch(timeout, &mut state)
            .context("dispatch headless events")?;
        if input_paused {
            if let Some(headless) = &state.headless {
                for (_, token) in &headless.input_tokens {
                    let _ = state.handle.enable(token);
                }
            }
            input_paused = false;
            if state.running {
                event_loop
                    .dispatch(Some(Duration::ZERO), &mut state)
                    .context("drain coalesced headless input")?;
            }
        }
        if !state.running {
            break;
        }
        if state.drag_motion_only
            && !state.non_drag_event
            && !state.clients_readable
            && !clients_pending
            && !state.input_pending
            && !state.capture.has_sessions()
            && !state.switcher.is_open()
            && let Some(deadline) = next_deadline
        {
            let now = Duration::from_micros(state.clock.now().as_micros());
            if now < deadline {
                timeout = Some(deadline.saturating_sub(now));
                continue;
            }
        }
        let dispatched_clients = if state.clients_readable || clients_pending {
            state.clients_readable = false;
            clients_pending = crate::runtime::dispatch_clients(&mut display, &mut state)?;
            true
        } else {
            false
        };
        if !state.running {
            break;
        }
        state.poll_configuration_if_due();
        state.cleanup_popups();
        if dispatched_clients {
            display
                .flush_clients()
                .context("flush client events before headless rendering")?;
        }
        let rendered = state.render_headless()?;
        state.confirm_lock();
        // Also without sessions: a copy whose client is gone still has to be reaped.
        let captured = state.service_captures();
        if state.switcher.is_open() {
            state.follow_switcher_chrome();
        }
        if rendered || captured || !dispatched_clients {
            display
                .flush_clients()
                .context("flush headless frame events")?;
        }
        let now = Duration::from_micros(state.clock.now().as_micros());
        let deadline = state
            .headless
            .as_ref()
            .into_iter()
            .flat_map(|backend| &backend.outputs)
            .filter_map(|output| output.next_wakeup(now))
            .chain(state.capture.next_deadline(now))
            .chain(state.next_timing_deadline(now))
            .min();
        next_deadline = deadline;
        timeout = if clients_pending || state.input_pending || state.capture.has_ready_work(now) {
            Some(Duration::ZERO)
        } else if state.is_window_operation_active()
            && let Some(headless) = &state.headless
            && !headless.input_tokens.is_empty()
            && let Some(deadline) = deadline
            && deadline > now.saturating_add(Duration::from_micros(600))
        {
            for (_, token) in &headless.input_tokens {
                let _ = state.handle.disable(token);
            }
            input_paused = true;
            let wake_at = deadline
                .saturating_sub(Duration::from_micros(400))
                .min(now.saturating_add(Duration::from_millis(2)));
            Some(wake_at.saturating_sub(now))
        } else {
            deadline.map(|deadline| deadline.saturating_sub(now))
        };
    }
    Ok(())
}

impl State {
    #[expect(
        clippy::too_many_lines,
        reason = "headless admission, output loop, scene render and immediate commit share one pass"
    )]
    pub(crate) fn render_headless(&mut self) -> Result<bool> {
        let now = Duration::from(self.clock.now());
        self.service_commit_timing_and_fifo(now);
        let Some(backend) = &mut self.headless else {
            return Ok(false);
        };
        backend.retire_submissions()?;
        let now = Duration::from_micros(self.clock.now().as_micros());
        let mut has_pixel_probe = false;
        for output in &mut backend.outputs {
            output.retire_buffers_and_timing(now);
            has_pixel_probe |= output.pixel_probe.is_some();
        }
        // Reap once more only when a pixel probe is active and GPU work is still pending.
        if has_pixel_probe && !backend.renderer.is_idle() {
            backend.retire_submissions()?;
        }
        let mut did_work = false;
        for output in &mut backend.outputs {
            did_work |= output.advance_vblanks(now);
            if output.latency.enabled {
                output.latency.report(now, &output.output.name());
            }
            output.advance_prepared(self.pointer_sample, now);
        }
        if !self.deferred_acquires.is_empty() && (did_work || !self.has_pending_flip()) {
            self.service_deferred_acquires();
        }
        let Some(backend) = &mut self.headless else {
            return Ok(did_work);
        };
        let now = Duration::from_micros(self.clock.now().as_micros());
        let any_due = backend
            .outputs
            .iter()
            .any(|output| output.enabled && output.schedule.can_render(now));
        if !any_due {
            self.fifo.prune();
            return Ok(did_work);
        }
        self.sync_surface_outputs();
        let Some(backend) = &self.headless else {
            return Ok(did_work);
        };
        let output_count = backend.outputs.len();
        let multi_order = (output_count > 1).then(|| {
            admission_order(backend.outputs.iter().enumerate().map(|(index, output)| {
                (index, output.last_rendered, output.schedule.deadline(now))
            }))
        });
        let mut caption_hover: Option<
            Option<(floaters_core::WindowId, crate::input::actions::Action)>,
        > = None;
        let mut fifo_signaled = Vec::new();
        for step in 0..output_count {
            let index = multi_order.as_ref().map_or(step, |order| order[step]);
            let now = Duration::from_micros(self.clock.now().as_micros());
            let pre_release = {
                let Some(backend) = &self.headless else {
                    break;
                };
                let Some(output) = backend.outputs.get(index) else {
                    continue;
                };
                (output.enabled
                    && output.schedule.can_render(now)
                    && output.schedule.desktop_due(now))
                .then_some((output.id, output.next_vblank))
            };
            if let Some((output_id, next_vblank)) = pre_release {
                self.release_commit_timing_for_output(output_id, next_vblank);
            }
            let Some(backend) = &mut self.headless else {
                break;
            };
            let primary = crate::overlays::performance::primary(
                backend.outputs.iter().map(|output| output.origin),
            );
            let Some(output) = backend.outputs.get_mut(index) else {
                continue;
            };
            if !output.enabled
                || !output.schedule.can_render(now)
                || !output.schedule.desktop_due(now)
            {
                continue;
            }
            if !backend.renderer.has_submission_capacity() {
                output.schedule.wait_for_capacity();
                continue;
            }
            let hover = *caption_hover.get_or_insert_with(|| self.caption_hover());
            let Some(backend) = &mut self.headless else {
                break;
            };
            let Some(output) = backend.outputs.get_mut(index) else {
                continue;
            };
            output.last_rendered = now;
            let render_started = Instant::now();
            let overlay = match self.overlay.as_mut() {
                Some(overlay) if index == primary => overlay.element(
                    &mut backend.renderer,
                    self.title_font.as_ref(),
                    &output.perf,
                    output.schedule.interval(),
                    now,
                ),
                _ => None,
            };
            let capture_active = self.capture.has_sessions();
            let has_fifo = !self.fifo.is_empty();
            did_work = true;
            let output_id = output.id;
            let rendered = output.render_scene(
                &mut backend.renderer,
                Scene {
                    policy: &self.policy,
                    animations: &self.animations,
                    switcher: &mut self.switcher,
                    recovery_prompt: self.recovery_prompt.as_mut(),
                    confirm: self.confirm.as_mut(),
                    title_font: self.title_font.as_ref(),
                    caption_hover: hover,
                    layers: &self.layers,
                    effects_suspended: output.effects.suspended(),
                    layer_blur: self
                        .config
                        .as_ref()
                        .map_or(&crate::config::schema::DEFAULT_LAYER_BLUR, |config| {
                            &config.active().layer_blur
                        }),
                    preview: &mut self.preview,
                    windows: &mut self.windows,
                    has_popups: !self.tracked_popups.is_empty(),
                    x11_popups: &self.xwayland.popups,
                    cursor: &self.cursor,
                    cursor_theme: &mut self.cursor_theme,
                    drag_icon: self.drag_icon.as_ref(),
                    pointer_location: self.pointer_location,
                    stylus: &mut self.stylus,
                    lock: self.session_lock.scene(),
                    secure: self.secure.scene(),
                    screenshot: self.screenshot.as_mut(),
                    overlay,
                },
                self.pointer_sample,
                now,
                render_started,
                &self.clock,
                &self.handle,
                capture_active,
                has_fifo,
                &mut fifo_signaled,
            );
            match rendered {
                Err(error) => {
                    output.cancel_prepared();
                    return Err(error);
                }
                // A drawn frame is the ground truth for changed output contents; drags and
                // animations repaint without reporting damage to captures.
                Ok(true) => self.capture.mark_output_dirty(output_id),
                Ok(false) => {}
            }
            let commit_now = Duration::from_micros(self.clock.now().as_micros());
            output.advance_prepared(self.pointer_sample, commit_now);
        }
        self.finish_blocker_clears(fifo_signaled);
        self.fifo.prune();
        Ok(did_work)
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

    fn describe(&self) -> crate::outputs::OutputDescription {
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
    fn discard_frames(&mut self) {
        self.cancel_prepared();
        if let Some(mut queued) = self.queued.take() {
            queued.feedback.discarded();
            self.schedule.reset();
        }
    }

    /// Switches to `mode`, whose buffers the caller allocated so a failure changes nothing.
    fn set_mode(&mut self, mode: (u32, u32, u32), swapchain: HeadlessSwapchain) -> Result<()> {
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

impl HeadlessBackend {
    /// Writes the last presented frame of `output_name` to a new PNG file at `path`.
    ///
    /// Waits up to five seconds for the GPU copy, so only `--test-input` sessions offer it.
    ///
    /// # Errors
    /// Fails for an unknown or disabled output, an output that has presented nothing yet, a
    /// relative or existing `path`, and readback, encoding or write errors.
    pub(crate) fn capture(&mut self, output_name: &str, path: &Path) -> Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        if !path.is_absolute() {
            anyhow::bail!("capture path must be absolute");
        }
        let output = self
            .outputs
            .iter()
            .find(|output| output.output.name() == output_name && output.enabled)
            .context("unknown or disabled output")?;
        let slot = output
            .swapchain
            .displayed
            .context("the output has not presented a frame yet")?;
        let mode = output.output.current_mode().context("output has no mode")?;
        let size = resvg::tiny_skia::IntSize::from_wh(
            u32::try_from(mode.size.w)?,
            u32::try_from(mode.size.h)?,
        )
        .context("invalid capture size")?;
        let buffer = output
            .swapchain
            .buffers
            .get(slot)
            .context("displayed slot out of range")?;
        let mut pixels = self.renderer.readback(buffer).context("read back output")?;
        // ARGB8888 is B, G, R, A in memory; tiny-skia expects premultiplied R, G, B, A.
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let png = resvg::tiny_skia::Pixmap::from_vec(pixels, size)
            .context("pixel buffer size")?
            .encode_png()
            .context("encode PNG")?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        file.write_all(&png)?;
        file.sync_all()?;
        tracing::info!(output = output_name, path = %path.display(), "captured headless output");
        Ok(())
    }
}

impl crate::outputs::OutputBackend for HeadlessBackend {
    fn describe(&self) -> Vec<crate::outputs::OutputDescription> {
        self.outputs.iter().map(HeadlessOutput::describe).collect()
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Validation, buffer allocation and the per-output changes share one rollback-free order"
    )]
    fn apply(
        &mut self,
        plan: &crate::outputs::Plan,
    ) -> Result<(), floaters_ipc::config::Diagnostic> {
        let rejected =
            |message: &str| crate::config::schema::error("unsupported", "outputs.rules", message);
        for planned in &plan.outputs {
            if let Some(path) = &planned.color_profile {
                crate::outputs::color::ramp(std::path::Path::new(path), 256).map_err(|error| {
                    crate::config::schema::error(
                        "device_failed",
                        "outputs.rules.color_profile",
                        error,
                    )
                })?;
            }
        }
        let mut changes = Vec::new();
        for planned in &plan.outputs {
            let Some(index) = self
                .outputs
                .iter()
                .position(|output| output.output.name() == planned.connector)
            else {
                continue;
            };
            let output = &self.outputs[index];
            let mode = match &planned.mode {
                Some(wanted) if planned.enabled => Some(
                    output
                        .spec
                        .modes
                        .iter()
                        .copied()
                        .find(|(width, height, hz)| {
                            crate::outputs::mode_id(*width, *height, hz.saturating_mul(1000))
                                == wanted.id
                        })
                        .ok_or_else(|| rejected("The simulated output doesn't offer that mode"))?,
                ),
                _ => None,
            };
            let switch_to = mode.filter(|(width, height, hz)| {
                output.output.current_mode().is_none_or(|current| {
                    (current.size.w, current.size.h, current.refresh)
                        != (
                            i32::try_from(*width).unwrap_or(0),
                            i32::try_from(*height).unwrap_or(0),
                            i32::try_from(hz.saturating_mul(1000)).unwrap_or(0),
                        )
                })
            });
            let swapchain = match switch_to {
                Some((width, height, _)) => Some(
                    HeadlessSwapchain::new(&mut self.renderer, width, height).map_err(|error| {
                        crate::config::schema::error(
                            "device_failed",
                            "outputs.rules.mode",
                            error.to_string(),
                        )
                    })?,
                ),
                None => None,
            };
            changes.push((index, planned, switch_to.zip(swapchain)));
        }
        for (index, planned, mode) in changes {
            let output = &mut self.outputs[index];
            if output.enabled != planned.enabled {
                output.enabled = planned.enabled;
                if planned.enabled {
                    // What it showed before it was turned off says nothing about this session.
                    output.shows_lock = false;
                    output.global = Some(output.output.create_global::<State>(&self.display));
                    output.schedule.request();
                } else {
                    output.discard_frames();
                    if let Some(global) = output.global.take() {
                        self.display.remove_global::<State>(global);
                    }
                }
                tracing::info!(output = %planned.connector, enabled = planned.enabled, "simulated headless output toggled");
            }
            if let Some((mode, swapchain)) = mode
                && let Err(error) = output.set_mode(mode, swapchain)
            {
                tracing::error!(?error, output = %planned.connector, "simulated mode change");
            }
            if output.origin != planned.position {
                output.origin = planned.position;
                output
                    .output
                    .change_current_state(None, None, None, Some(planned.position.into()));
            }
            if output.color_profile != planned.color_profile {
                output.color_profile.clone_from(&planned.color_profile);
                tracing::info!(output = %planned.connector, profile = ?planned.color_profile, "simulated colour profile recorded");
            }
            if output.vrr != planned.vrr {
                output.vrr = planned.vrr;
                tracing::info!(output = %planned.connector, vrr = planned.vrr, "simulated variable refresh rate changed");
            }
            if output.transform != planned.transform
                || output.overscan != planned.overscan
                || output.scale != planned.scale
            {
                output.discard_frames();
                output.transform = planned.transform;
                output.overscan = planned.overscan;
                output.scale = planned.scale;
                output.output.change_current_state(
                    None,
                    Some(crate::outputs::layout::smithay_transform(planned.transform)),
                    Some(crate::outputs::layout::smithay_scale(planned.scale)),
                    None,
                );
                output.damage = OutputDamageTracker::from_output(&output.output);
                output.backdrops = crate::scene::blur::Backdrops::default();
                output.last_capture_sync = None;
                output.last_capture_eligible = false;
                output.swapchain.reset_ages();
            }
            output.schedule.request_damage();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_message_parses_motion_and_probe_commands() {
        let motion: InputMessage =
            serde_json::from_str(r#"{"type":"motion","x":2000.5,"y":120.0,"sent_ns":42}"#).unwrap();
        assert!(matches!(
            motion,
            InputMessage::Motion {
                x,
                y,
                sent_ns: Some(42)
            } if (x - 2000.5).abs() < f64::EPSILON && (y - 120.0).abs() < f64::EPSILON
        ));
        let probe: InputMessage =
            serde_json::from_str(r#"{"type":"pixel_probe","output":"Headless-2","x":40,"y":80}"#)
                .unwrap();
        assert!(matches!(
            probe,
            InputMessage::PixelProbe {
                ref output,
                x: 40,
                y: 80
            } if output == "Headless-2"
        ));
    }
}
