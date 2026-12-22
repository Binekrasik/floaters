//! One offscreen output: its swapchain, simulated vblanks and rendering.
use super::output_mode;
use crate::{
    cli::HeadlessOutputSpec,
    frame::{
        latency::{Diagnostics, FrameTiming, Metric},
        scheduling::Schedule,
    },
    scene::{Scene, partition_buffers, update_surface_outputs},
    state::State,
};
use anyhow::{Context, Result};
use floaters_core::{OutputId, Rect};
use floaters_vulkan::{OffscreenBuffer, VulkanRenderer};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Color32F, Offscreen, damage::OutputDamageTracker, sync::SyncPoint, utils::Buffer,
        },
    },
    desktop::utils::{
        OutputPresentationFeedback, send_frames_surface_tree,
        surface_presentation_feedback_flags_from_states, surface_primary_scanout_output,
        take_presentation_feedback_surface_tree,
    },
    output::Output,
    reexports::{
        calloop::LoopHandle,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    },
    utils::{Logical, Monotonic, Point, Time},
    wayland::presentation::Refresh,
};
use std::time::{Duration, Instant};

/// Fixed 3-buffer offscreen swapchain tracking buffer ages and ownership across
/// displayed, queued, and prepared slots.
pub(crate) struct HeadlessSwapchain {
    pub(super) buffers: [OffscreenBuffer; 3],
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

    pub(super) fn reset_ages(&mut self) {
        self.ages = [0; 3];
    }
}

pub(super) struct HeadlessPrepared {
    slot: usize,
    feedback: OutputPresentationFeedback,
    buffers: Vec<Buffer>,
    pub(super) timing: FrameTiming,
    ready_at: Option<Duration>,
    pub(super) pixel_rgb: Option<u32>,
}

pub(super) struct HeadlessQueued {
    #[expect(dead_code, reason = "Retains slot index for diagnostics and symmetry")]
    slot: usize,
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
    pub(super) rendering_buffers: Vec<(SyncPoint, Vec<Buffer>)>,
    pub(super) displayed_buffers: Vec<Buffer>,
    pub(super) last_rendered: Duration,
    pub(super) last_submission_id: u64,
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
    /// Simulated variable refresh; frames keep their fixed pacing.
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
        let _frame = self.prepared.as_ref()?;
        if self.schedule.pending() {
            return None;
        }
        Some(now)
    }

    pub(super) fn next_wakeup(&self, now: Duration) -> Option<Duration> {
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

    pub(super) fn retire_buffers_and_timing(&mut self, now: Duration) {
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
    pub(super) fn advance_vblanks(&mut self, now: Duration) -> bool {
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

    pub(super) fn advance_prepared(&mut self, pointer_sample: Option<Duration>, now: Duration) {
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
