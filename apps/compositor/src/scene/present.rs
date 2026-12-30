//! Rendering scenes and presenting them on DRM outputs.
use super::{
    RenderedScene,
    compose::Scene,
    elements::{cursor_elements, partition_buffers},
    plane_tests::{Neighbours, OutputState},
    scanout, update_surface_outputs,
};
use crate::{
    backend::drm::NativeOutput,
    frame::{kms_call::KmsTimer, scheduling::PreparedState},
    outputs::layout::ScenePlacement,
    state::State,
};
use anyhow::{Context, Result};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::{
        drm::{
            DrmEventMetadata,
            compositor::{CursorUpdate, FrameFlags, PrimaryPlaneElement},
        },
        renderer::Color32F,
    },
    desktop::utils::{
        OutputPresentationFeedback, send_dmabuf_feedback_surface_tree, send_frames_surface_tree,
        surface_presentation_feedback_flags_from_states, surface_primary_scanout_output,
        take_presentation_feedback_surface_tree,
    },
    reexports::{
        drm::control::crtc,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    },
    utils::{Logical, Monotonic, Point, Rectangle},
    wayland::presentation::Refresh,
};
use std::time::Duration;

impl State {
    #[expect(
        clippy::too_many_lines,
        reason = "admission, cursor updates and the scene of every output share one pass"
    )]
    pub(crate) fn render(&mut self) -> Result<bool> {
        let now = Duration::from(self.clock.now());
        let any_desktop_due = self.backend.as_ref().is_some_and(|backend| {
            backend.active
                && backend
                    .outputs
                    .iter()
                    .any(|output| output.schedule.desktop_due(now))
        });
        if !self.deferred_acquires.is_empty() && (any_desktop_due || !self.has_pending_flip()) {
            self.service_deferred_acquires();
        }
        self.service_commit_timing_and_fifo(now);
        let Some(backend) = &mut self.backend else {
            return Ok(false);
        };
        if !backend.active {
            return Ok(false);
        }
        backend.retire_submissions()?;
        let now = Duration::from_micros(self.clock.now().as_micros());
        let output_count = backend.outputs.len();
        let any_due = backend.outputs.iter().any(|output| {
            output.prepared_commit_at(now).is_some_and(|at| at <= now)
                || output.schedule.can_render(now)
                || (self.drag_icon.is_some() && output.schedule.cursor_dirty())
                || output.latency.enabled
                || !output.rendering_buffers.is_empty()
                || output.prepared.is_some()
                || output.timing.is_some()
        });
        if !any_due {
            self.fifo.prune();
            return Ok(false);
        }
        self.sync_decoration_scales();
        let Some(backend) = &self.backend else {
            return Ok(false);
        };
        let mut did_work = false;
        let multi_order = (output_count > 1).then(|| {
            crate::frame::scheduling::admission_order(backend.outputs.iter().enumerate().map(
                |(index, output)| (index, output.last_rendered, output.schedule.deadline(now)),
            ))
        });
        let mut caption_hover: Option<
            Option<(floaters_core::WindowId, crate::input::actions::Action)>,
        > = None;
        let mut fifo_signaled = Vec::new();
        for step in 0..output_count {
            let index = multi_order.as_ref().map_or(step, |order| order[step]);
            self.poll_input_if_ready()?;
            // Rendering the previous output may have taken until this or another one's commit.
            did_work |= self.commit_due()?;
            let now = Duration::from_micros(self.clock.now().as_micros());
            let (output_id, allow_tearing) = {
                let Some(backend) = &self.backend else {
                    break;
                };
                let Some(output) = backend.outputs.get(index) else {
                    continue;
                };
                (
                    output.id,
                    !output.vrr && !output.modeset_pending && self.output_allows_tearing(output.id),
                )
            };
            let pre_release_target = {
                let Some(backend) = &mut self.backend else {
                    break;
                };
                let Some(output) = backend.outputs.get_mut(index) else {
                    continue;
                };
                output.schedule.set_tearing(allow_tearing);
                output
                    .schedule
                    .set_variable_refresh(output.scanout.vrr_enabled());
                output.retire_buffers_and_timing();
                if self.drag_icon.is_some() && output.schedule.cursor_dirty() {
                    output.schedule.set_cursor_plane(false);
                    output.schedule.request();
                }
                if !output.vrr && !allow_tearing && output.schedule.desktop_due(now) {
                    output.schedule.target(now)
                } else {
                    None
                }
            };
            if let Some(target) = pre_release_target {
                self.release_commit_timing_for_output(output_id, target);
            }
            let Some(backend) = &mut self.backend else {
                break;
            };
            let primary = crate::overlays::performance::primary(
                backend.outputs.iter().map(|output| output.origin),
            );
            let neighbours = Neighbours {
                lit: output_count > 1,
                flipping: backend
                    .outputs
                    .iter()
                    .enumerate()
                    .any(|(other, output)| other != index && output.schedule.pending()),
            };
            let Some(output) = backend.outputs.get_mut(index) else {
                continue;
            };
            if output.latency.enabled {
                output.latency.report(now, &output.output.name());
            }
            if !output.schedule.desktop_due(now) {
                continue;
            }
            if !backend.renderer.has_submission_capacity() {
                output.schedule.wait_for_capacity();
                continue;
            }
            // A client buffer alone on the output leaves no caption to highlight, so looking up what
            // is under the pointer waits until the frame is on its way.
            let hover_waits =
                caption_hover.is_none() && output.scanout_status == scanout::Scanout::Direct;
            let hover = if hover_waits {
                None
            } else {
                *caption_hover.get_or_insert_with(|| self.refresh_hover())
            };
            let Some(backend) = &mut self.backend else {
                break;
            };
            let Some(output) = backend.outputs.get_mut(index) else {
                continue;
            };
            output.last_rendered = now;
            let render_started = std::time::Instant::now();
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
                    overview: &mut self.overview,
                    recovery_prompt: self.recovery_prompt.as_mut(),
                    confirm: self.confirm.as_mut(),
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
                now,
                render_started,
                &self.handle,
                allow_tearing,
                neighbours,
                capture_active,
            );
            let scene = match rendered {
                Ok(scene) => scene,
                Err(error) => {
                    output.cancel_prepared();
                    output.retry_session_frame(error, now)?;
                    continue;
                }
            };
            let shown_on = output.output.clone();
            let still_direct = output.scanout_status == scanout::Scanout::Direct;
            did_work |= self.commit_due()?;
            // A drawn frame is the ground truth for changed output contents; drags and
            // animations repaint without reporting damage to captures.
            if scene.drawn {
                self.capture.mark_output_dirty(output_id);
            }
            super::answer_frames(
                &scene.surfaces,
                &shown_on,
                self.clock.now(),
                has_fifo,
                &mut fifo_signaled,
            );
            if hover_waits && self.refresh_hover().is_some() && !still_direct {
                self.request_output_redraw(output_id);
            }
        }
        did_work |= self.commit_due()?;
        self.sync_surface_outputs();
        let now = Duration::from_micros(self.clock.now().as_micros());
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                output.watch_prepared(&self.handle, now)?;
            }
        }
        self.finish_blocker_clears(fifo_signaled);
        self.fifo.prune();
        Ok(did_work)
    }
    /// Commits the prepared frames and cursor positions that are due, with the latest pointer
    /// position. Returns whether any were. Cheap when none is, so the event loop calls it before
    /// any work that could take longer than the commits' lead.
    pub(crate) fn commit_due(&mut self) -> Result<bool> {
        let now = Duration::from_micros(self.clock.now().as_micros());
        let due = self.backend.as_ref().is_some_and(|backend| {
            backend.active && backend.outputs.iter().any(|output| output.commit_due(now))
        });
        if !due {
            return Ok(false);
        }
        self.poll_input()?;
        let Some(backend) = &mut self.backend else {
            return Ok(false);
        };
        backend.retire_submissions()?;
        let mut fifo_signaled = Vec::new();
        for output in &mut backend.outputs {
            let now = Duration::from_micros(self.clock.now().as_micros());
            output.retire_buffers_and_timing();
            output.advance_prepared(
                &mut backend.renderer,
                &self.cursor,
                &mut self.cursor_theme,
                (self.pointer_location, self.pointer_sample),
                self.drag_icon.is_some(),
                now,
                &mut fifo_signaled,
            )?;
            if self.drag_icon.is_none() && output.schedule.cursor_due(now) {
                output.update_cursor(
                    &mut backend.renderer,
                    &self.cursor,
                    &mut self.cursor_theme,
                    self.pointer_location,
                    self.pointer_sample,
                    now,
                    &mut fifo_signaled,
                )?;
            }
        }
        // The event loop stood still meanwhile, so every output was late.
        let stalls = backend
            .outputs
            .iter_mut()
            .map(|output| std::mem::take(&mut output.kms_stalled));
        if stalls.fold(false, |any, stalled| any | stalled) {
            for output in &mut backend.outputs {
                output.schedule.excuse_misses();
            }
        }
        self.finish_blocker_clears(fifo_signaled);
        Ok(true)
    }
    pub(crate) fn vblank(&mut self, crtc: crtc::Handle, metadata: Option<DrmEventMetadata>) {
        self.non_drag_event = true;
        let Some(backend) = &mut self.backend else {
            return;
        };
        if !backend.renderer.is_idle() {
            let _ = backend.retire_submissions();
        }
        let Some(output) = backend
            .outputs
            .iter_mut()
            .find(|output| output.scanout.crtc() == crtc)
        else {
            return;
        };
        let timestamp = metadata.and_then(|metadata| match metadata.time {
            smithay::backend::drm::DrmEventTime::Monotonic(time) => Some(time),
            smithay::backend::drm::DrmEventTime::Realtime(_) => None,
        });
        // Display timestamps identify vblank timing, not whether this ordered page-flip event completed our commit.
        if !output.schedule.pending() {
            return;
        }
        output.observe_committed_readiness();
        let tearing_flip = std::mem::take(&mut output.tearing_flip);
        if let Some(timing) = &mut output.timing
            && let Some(timestamp) = timestamp
        {
            output.latency.record(
                crate::frame::latency::Metric::Presentation,
                timestamp.saturating_sub(timing.sampled),
            );
            let missed = !output.cursor_only
                && !tearing_flip
                && timing.target.is_some_and(|target| {
                    timestamp > target.saturating_add(Duration::from_millis(1))
                });
            if missed {
                output.latency.missed();
            }
            output
                .latency
                .frame(&output.output.name(), timing, timestamp, missed);
        }
        match output.scanout.frame_submitted() {
            Ok(Some(feedback)) => {
                present_vblank_feedback(output, feedback, metadata, tearing_flip, self.clock.now());
            }
            Ok(None) => {
                output.schedule.completed(None, None);
            }
            Err(error) => {
                tracing::error!(?error, "KMS completion failed");
                output.cancel_prepared();
                output.schedule.reset();
            }
        }
        self.service_deferred_acquires();
    }
}

fn present_vblank_feedback(
    output: &mut NativeOutput,
    mut feedback: OutputPresentationFeedback,
    metadata: Option<DrmEventMetadata>,
    tearing_flip: bool,
    fallback_now: smithay::utils::Time<Monotonic>,
) {
    let timestamp = metadata.and_then(|metadata| match metadata.time {
        smithay::backend::drm::DrmEventTime::Monotonic(time) => Some(time),
        smithay::backend::drm::DrmEventTime::Realtime(_) => None,
    });
    let vsync_flag = if tearing_flip {
        wp_presentation_feedback::Kind::empty()
    } else {
        wp_presentation_feedback::Kind::Vsync
    };
    let (time, seq, flags) = match metadata {
        Some(DrmEventMetadata {
            time: smithay::backend::drm::DrmEventTime::Monotonic(time),
            sequence,
        }) => (
            smithay::utils::Time::<Monotonic>::from(time),
            u64::from(sequence),
            vsync_flag
                | wp_presentation_feedback::Kind::HwClock
                | wp_presentation_feedback::Kind::HwCompletion,
        ),
        _ => (fallback_now, 0, vsync_flag),
    };
    let refresh = output
        .output
        .current_mode()
        .and_then(|mode| u64::try_from(mode.refresh).ok())
        .filter(|rate| *rate > 0)
        .map_or(Refresh::Unknown, |rate| {
            Refresh::fixed(Duration::from_nanos(1_000_000_000_000 / rate))
        });
    feedback.presented(time, refresh, seq, flags);
    if !output.cursor_only {
        output.displayed_buffers = std::mem::take(&mut output.pending_buffers);
    }
    let timing = output.timing.take();
    if !output.cursor_only
        && let Some(timing) = &timing
    {
        output.shows_lock = timing.locked;
    }
    if timing.as_ref().is_some_and(|timing| timing.trial_card) {
        output.card_frames = output.card_frames.saturating_add(1);
    }
    if !output.cursor_only
        && let Some(cost) = timing
            .as_ref()
            .and_then(crate::frame::latency::FrameTiming::cost)
    {
        output.schedule.observe_frame_cost(cost);
    }
    let interval = output
        .output
        .current_mode()
        .and_then(|mode| u64::try_from(mode.refresh).ok())
        .filter(|refresh| *refresh > 0)
        .map(|refresh| Duration::from_nanos(1_000_000_000_000 / refresh));
    if let Some(frame) = output
        .schedule
        .completed((!tearing_flip).then_some(timestamp).flatten(), interval)
        && let (Some(timestamp), Some(timing)) = (timestamp, &timing)
    {
        output.perf.presented(timestamp, frame, timing);
    }
}

impl crate::backend::drm::NativeBackend {
    fn retire_submissions(&mut self) -> Result<()> {
        if let Some(interval) = self
            .outputs
            .iter()
            .map(|output| output.schedule.interval())
            .min()
        {
            self.renderer.set_refresh_interval(interval);
        }
        let lane_before = self.renderer.active_composition();
        if !self.renderer.is_idle() {
            self.renderer.reap().context("retire Vulkan submissions")?;
        }
        if self.renderer.active_composition() != lane_before {
            for output in &mut self.outputs {
                output.schedule.composition_lane_changed();
            }
        }
        if self.renderer.has_submission_capacity() {
            for output in &mut self.outputs {
                output.schedule.capacity_available();
            }
        }
        for timing in self.renderer.take_timings() {
            let Some(execution) = timing.execution else {
                continue;
            };
            for output in &mut self.outputs {
                let frame = output
                    .prepared
                    .as_mut()
                    .map(|frame| &mut frame.timing)
                    .into_iter()
                    .chain(output.timing.as_mut())
                    .find(|frame| frame.submission_id == timing.id);
                if let Some(frame) = frame {
                    frame.gpu = Some(execution);
                    frame.completion = timing.completion;
                    output
                        .latency
                        .record(crate::frame::latency::Metric::GpuExecution, execution);
                    break;
                }
            }
        }
        self.retired_buffers.retain(|(sync, _)| !sync.is_reached());
        Ok(())
    }
}

impl NativeOutput {
    /// When to queue the prepared frame, `None` while a flip is pending, the frame has to wait
    /// for the GPU or none is prepared; see
    /// [`crate::frame::scheduling::Schedule::prepared_commit_at`].
    pub(crate) fn prepared_commit_at(&self, now: Duration) -> Option<Duration> {
        let frame = self.prepared.as_ref()?;
        self.schedule.prepared_commit_at(
            PreparedState {
                ready: frame
                    .timing
                    .sync
                    .as_ref()
                    .is_none_or(smithay::backend::renderer::sync::SyncPoint::is_reached),
                fencing: self.scanout.supports_fencing(),
                hardware_cursor: frame.hardware_cursor,
                allow_tearing: frame.allow_tearing,
            },
            now,
        )
    }

    /// Feeds one frame's render wait to the overlap policy and to effect suspension.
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

    /// The pointer position as `(x, y)` when it lies on this output, for cursor cadence tracking.
    fn shown_cursor(&self, pointer: Point<f64, Logical>) -> Option<(f64, f64)> {
        let area = self.mapping()?.area;
        let x = pointer.x - f64::from(area.x());
        let y = pointer.y - f64::from(area.y());
        ((0.0..f64::from(area.width())).contains(&x)
            && (0.0..f64::from(area.height())).contains(&y))
        .then_some((pointer.x, pointer.y))
    }
    /// Records the committed frame's readiness once its fence is first seen signaled.
    fn observe_committed_readiness(&mut self) {
        let Some(timing) = &mut self.timing else {
            return;
        };
        if timing.ready().is_none() {
            return;
        }
        let fenced = timing.fenced;
        let wait = timing.gpu_wait().unwrap_or_default();
        if fenced {
            self.observe_render_wait(wait);
        }
        self.latency
            .record(crate::frame::latency::Metric::FenceReady, wait);
    }
    fn retire_buffers_and_timing(&mut self) {
        self.rendering_buffers
            .retain(|(sync, _)| !sync.is_reached());
        self.observe_committed_readiness();
        let prepared = self.prepared.as_mut().and_then(|frame| {
            frame.timing.ready()?;
            frame.timing.gpu_wait()
        });
        if let Some(wait) = prepared {
            self.observe_render_wait(wait);
            self.latency
                .record(crate::frame::latency::Metric::FenceReady, wait);
        }
    }
    /// Whether the prepared frame or a new cursor position should go to KMS by `now`.
    fn commit_due(&self, now: Duration) -> bool {
        self.schedule.cursor_due(now) || self.prepared_commit_at(now).is_some_and(|at| at <= now)
    }
    /// Wakes the event loop when the GPU finishes the prepared frame, if nothing else would:
    /// it has no commit time until then.
    fn watch_prepared(
        &mut self,
        handle: &smithay::reexports::calloop::LoopHandle<'static, State>,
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

    #[expect(
        clippy::too_many_arguments,
        reason = "internal per-output prepared-frame submission helper"
    )]
    fn advance_prepared(
        &mut self,
        renderer: &mut VulkanRenderer,
        cursor: &smithay::input::pointer::CursorImageStatus,
        cursor_theme: &mut crate::cursor::ThemedCursor,
        pointer: (Point<f64, Logical>, Option<Duration>),
        drag_icon: bool,
        now: Duration,
        fifo_signaled: &mut Vec<smithay::reexports::wayland_server::Client>,
    ) -> Result<()> {
        if self
            .prepared_commit_at(now)
            .is_some_and(|commit_at| commit_at <= now)
        {
            if self
                .prepared
                .as_ref()
                .is_some_and(|frame| frame.hardware_cursor)
            {
                let (elements, _) = cursor_elements(
                    renderer,
                    cursor,
                    cursor_theme,
                    pointer.0,
                    ScenePlacement::unscaled(self.placement().origin),
                )?;
                let refreshed = !drag_icon
                    && elements.len() == 1
                    && self.scanout.refresh_prepared_cursor(renderer, &elements[0]);
                if refreshed {
                    let shown = self.shown_cursor(pointer.0);
                    if let Some(frame) = &mut self.prepared {
                        frame.timing.cursor = shown;
                    }
                    self.send_cursor_frames(cursor, now, fifo_signaled);
                } else {
                    // A cursor that hid is removed from the prepared plane. One that the plane
                    // cannot show, or that now travels with a drag icon, stays as prepared
                    // until the next frame composites it: an outdated cursor beats a blank frame.
                    if elements.is_empty() {
                        self.scanout.clear_prepared_cursor();
                        if let Some(frame) = &mut self.prepared {
                            frame.hardware_cursor = false;
                        }
                    }
                    self.schedule.request_damage();
                }
            }
            if let Some(frame) = &mut self.prepared {
                frame.timing.pointer = pointer.1;
            }
            if let Err(error) = self.submit_prepared(now) {
                self.retry_session_frame(error, now)?;
            }
        }
        Ok(())
    }

    pub(crate) fn cancel_prepared(&mut self) {
        if let Some(mut frame) = self.prepared.take() {
            frame.feedback.discarded();
            self.scanout.discard_prepared_frame();
            self.schedule.cancel_render();
        }
    }

    fn submit_prepared(&mut self, now: Duration) -> Result<()> {
        let Some(frame) = self.prepared.take() else {
            return Ok(());
        };
        let fenced = frame
            .timing
            .sync
            .as_ref()
            .is_some_and(|sync| !sync.is_reached());
        let allow_tearing = frame.allow_tearing && !self.vrr && !self.modeset_pending;
        let kms_timer = KmsTimer::start();
        let tearing_used = match self
            .scanout
            .queue_frame_with_tearing(frame.feedback, allow_tearing)
        {
            Ok(tearing_used) => tearing_used,
            Err(error) => {
                self.scanout.discard_prepared_frame();
                self.schedule.cancel_render();
                return Err(anyhow::Error::new(error).context("queue ready KMS frame"));
            }
        };
        let call = kms_timer.stop();
        self.tearing_flip = tearing_used;
        self.pending_buffers = frame.buffers;
        let modeset = std::mem::take(&mut self.modeset_pending);
        if modeset {
            if self.vrr_hold == crate::backend::drm::VrrHold::Modeset {
                self.vrr_hold = crate::backend::drm::VrrHold::Until(
                    std::time::Instant::now() + std::time::Duration::from_secs(1),
                );
                self.schedule.request_damage();
            }
            tracing::info!(
                output = %self.output.name(),
                elapsed_us = u64::try_from(call.total.as_micros()).unwrap_or(u64::MAX),
                "modeset committed"
            );
        }
        let mut timing = frame.timing;
        timing.committed = Some(now);
        timing.commit_cpu = Some(call.total);
        timing.commit_cost = (!modeset).then_some(call.cost);
        timing.fenced = fenced;
        timing.aim_at_commit(self.schedule.commit_target(now));
        self.timing = Some(timing);
        self.cursor_only = false;
        self.schedule.set_cursor_plane(frame.hardware_cursor);
        self.schedule.submitted();
        self.schedule.flip_started(now, fenced);
        self.kms_stalled |= call.stalled();
        Ok(())
    }

    fn retry_session_frame(&mut self, error: anyhow::Error, now: Duration) -> Result<()> {
        if !crate::backend::drm::session_interrupted(&error) {
            return Err(error);
        }
        tracing::warn!(?error, output = %self.output.name(), "DRM access interrupted; deferring frame during session switch");
        self.scanout.reset_buffer_ages();
        self.schedule.retry(now);
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal per-output cursor-plane update helper"
    )]
    fn update_cursor(
        &mut self,
        renderer: &mut VulkanRenderer,
        cursor: &smithay::input::pointer::CursorImageStatus,
        cursor_theme: &mut crate::cursor::ThemedCursor,
        pointer_location: Point<f64, Logical>,
        pointer_sample: Option<Duration>,
        now: Duration,
        fifo_signaled: &mut Vec<smithay::reexports::wayland_server::Client>,
    ) -> Result<bool> {
        let (elements, _) = cursor_elements(
            renderer,
            cursor,
            cursor_theme,
            pointer_location,
            ScenePlacement::unscaled(self.placement().origin),
        )?;
        let kms_timer = KmsTimer::start();
        // Scaled outputs draw the cursor with the scene rather than on the cursor plane.
        let update = if elements.len() == 1
            && !self.cursor_plane_disabled
            && self.scale == crate::config::schema::Scale::ONE
        {
            match self.scanout.queue_cursor_position(
                renderer,
                &elements[0],
                OutputPresentationFeedback::new(&self.output),
            ) {
                Ok(update) => update,
                Err(error) => {
                    let error = anyhow::Error::new(error).context("update KMS cursor");
                    if crate::backend::drm::session_interrupted(&error) {
                        self.retry_session_frame(error, now)?;
                        return Ok(true);
                    }
                    tracing::warn!(?error, output = %self.output.name(), "cursor plane update rejected; using composition");
                    self.cursor_plane_disabled = true;
                    CursorUpdate::NeedsRender
                }
            }
        } else {
            CursorUpdate::NeedsRender
        };
        match update {
            CursorUpdate::Queued => {
                let call = kms_timer.stop();
                self.schedule.cursor_submitted();
                self.schedule.flip_started(now, false);
                self.kms_stalled |= call.stalled();
                self.cursor_only = true;
                let mut timing = crate::frame::latency::FrameTiming::new(
                    now,
                    self.schedule.target(now),
                    std::time::Instant::now(),
                    None,
                    0,
                );
                timing.cursor_only = true;
                timing.committed = Some(now);
                timing.commit_cpu = Some(call.total);
                timing.cursor = self.shown_cursor(pointer_location);
                timing.pointer = pointer_sample;
                self.timing = Some(timing);
                self.latency.cursor(true);
                self.send_cursor_frames(cursor, now, fifo_signaled);
                return Ok(true);
            }
            CursorUpdate::Unchanged => {
                self.schedule.cursor_updated();
                self.send_cursor_frames(cursor, now, fifo_signaled);
                if !self.schedule.can_render(now) {
                    return Ok(true);
                }
            }
            CursorUpdate::Deferred => return Ok(true),
            CursorUpdate::NeedsRender => {
                self.schedule.set_cursor_plane(false);
                self.schedule.request();
                self.latency.cursor(false);
            }
        }

        Ok(false)
    }
    /// Answers the frame callbacks of a client cursor surface that a cursor-only update
    /// showed, so cursor commits need no desktop frame.
    fn send_cursor_frames(
        &self,
        cursor: &smithay::input::pointer::CursorImageStatus,
        now: Duration,
        fifo_signaled: &mut Vec<smithay::reexports::wayland_server::Client>,
    ) {
        if let smithay::input::pointer::CursorImageStatus::Surface(surface) = cursor {
            send_frames_surface_tree(surface, &self.output, now, None, |_, _| {
                Some(self.output.clone())
            });
            crate::protocols::fifo::clear_surface_tree(surface, None, fifo_signaled);
        }
    }
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "Scene feedback and buffer guards follow the same prepared frame"
    )]
    fn render_scene(
        &mut self,
        renderer: &mut VulkanRenderer,
        scene: Scene<'_>,
        now: Duration,
        render_started: std::time::Instant,
        handle: &smithay::reexports::calloop::LoopHandle<'static, State>,
        allow_tearing: bool,
        neighbours: Neighbours,
        capture_active: bool,
    ) -> Result<RenderedScene> {
        let shown_cursor = self.shown_cursor(scene.pointer_location);
        let locked = scene.lock.is_some();
        let trial_card = scene.confirm.is_some() && !locked;
        let has_drag_icon = scene.drag_icon.is_some();
        self.backdrops
            .begin(self.effects.suspended(), std::time::Instant::now());
        let (elements, surfaces, guards) =
            scene.elements(renderer, self.id, self.placement(), &mut self.backdrops)?;
        let scene_cpu = render_started.elapsed();
        self.latency
            .record(crate::frame::latency::Metric::SceneCpu, scene_cpu);
        let submission_before = renderer.submission_id();
        // Fullscreen clients commonly present XRGB buffers while the swapchain is ARGB; KMS
        // test commits decide whether the primary plane accepts a buffer's format.
        if let crate::backend::drm::VrrHold::Until(at) = self.vrr_hold
            && at <= std::time::Instant::now()
        {
            self.vrr_hold = crate::backend::drm::VrrHold::Released;
            if self.vrr {
                match self.scanout.use_vrr(true) {
                    Ok(()) => {
                        tracing::info!(output = %self.output.name(), "variable refresh rate resumed after the modeset");
                    }
                    Err(error) => {
                        tracing::warn!(?error, output = %self.output.name(), "variable refresh rate refused after the modeset");
                        self.vrr = false;
                    }
                }
            }
        }
        let mut flags = output_frame_flags(
            self.cursor_plane_disabled,
            has_drag_icon,
            self.transform,
            neighbours.allow_overlays(self.scanout.vrr_enabled()),
        );
        let overlap = self.schedule.pending();
        let state = OutputState {
            own_flip: overlap,
            other_flips: neighbours.flipping,
            scanned_out: self.scanout_status == scanout::Scanout::Direct,
        };
        if !self.plane_tests.allowed(state, now) {
            flags |= FrameFlags::POSTPONE_PLANE_TESTS;
        }
        let clear = Color32F::new(0.035, 0.045, 0.065, 1.0);
        let mut retried = false;
        let result = loop {
            let result = self.scanout.render_frame(renderer, &elements, clear, flags);
            // An exhausted command budget and a backdrop drawn over partial damage both
            // abort before GPU submission and render cleanly when repainted in full.
            let retry = matches!(
                &result,
                Err(
                    smithay::backend::drm::compositor::RenderFrameError::RenderFrame(
                        smithay::backend::renderer::damage::Error::Rendering(
                            floaters_vulkan::Error::CommandCapacity
                                | floaters_vulkan::Error::PartialBackdrop,
                        ),
                    )
                )
            );
            if !retry || retried {
                break result;
            }
            tracing::debug!(output = %self.output.name(), "repainting frame in full");
            retried = true;
            self.scanout.reset_buffer_ages();
        }
        .context("render output")?;
        let submitted = std::time::Instant::now();
        let empty = result.is_empty;
        let hardware_cursor = result.cursor_element.is_some();
        let sync = match &result.primary_element {
            PrimaryPlaneElement::Swapchain(element) if !empty => Some(element.sync.clone()),
            _ => None,
        };
        let scanout = (!empty).then(|| {
            let output = self
                .output
                .current_mode()
                .map_or_else(Rectangle::default, |mode| Rectangle::from_size(mode.size));
            scanout::Scanout::classify(
                &elements,
                output,
                &result.states,
                matches!(result.primary_element, PrimaryPlaneElement::Element(_)),
                |element| {
                    smithay::backend::renderer::element::RenderElement::underlying_storage(
                        element, renderer,
                    )
                    .is_some()
                },
            )
        });
        tracing::debug!(output = %self.output.name(), hardware_cursor = result.cursor_element.is_some(),
                "cursor plane assignment; fallback covers unsupported storage, size, transform or driver rejection");
        update_surface_outputs(&surfaces, &self.output, &result.states);
        if let Some(feedback) = &self.dmabuf_feedback {
            for surface in &surfaces {
                send_dmabuf_feedback_surface_tree(
                    surface,
                    &self.output,
                    surface_primary_scanout_output,
                    |surface, _| {
                        smithay::backend::renderer::element::utils::select_dmabuf_feedback(
                            surface,
                            &result.states,
                            &feedback.render,
                            &feedback.scanout,
                        )
                    },
                );
            }
        }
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
                || allow_tearing
                || !self.scanout.supports_fencing();
            if needs_sync_wakeup {
                crate::runtime::watch_sync(handle, sync)?;
                watched_sync = true;
            }
        } else if !empty {
            scanout_guards.extend(rendering_guards);
        }
        let overlays = result.overlay_elements.len();
        drop(result);
        if sync.is_none() {
            self.observe_render_wait(Duration::ZERO);
        }
        if let Some(scanout) = scanout
            && scanout != self.scanout_status
        {
            tracing::info!(
                output = %self.output.name(),
                scanout = scanout.name(),
                previous = self.scanout_status.name(),
                "direct scanout status changed"
            );
            self.scanout_status = scanout;
        }
        self.plane_tests
            .frame_drawn(self.scanout.postponed_plane_test(), now);
        self.schedule
            .set_direct_scanout(self.scanout_status == scanout::Scanout::Direct);
        self.schedule.set_waits_for_flip(
            self.scanout_status == scanout::Scanout::Direct || self.plane_tests.overdue(now),
        );
        if empty {
            self.schedule.empty(now);
            feedback.discarded();
        } else {
            self.schedule.render_started(now);
            self.latency.record(
                crate::frame::latency::Metric::SubmitCpu,
                submitted
                    .saturating_duration_since(render_started)
                    .saturating_sub(scene_cpu),
            );
            let mut timing = crate::frame::latency::FrameTiming::new(
                now,
                self.schedule.target(now),
                submitted,
                sync,
                if submission_before == renderer.submission_id() {
                    0
                } else {
                    renderer.submission_id()
                },
            );
            timing.rendered = submitted.saturating_duration_since(render_started);
            timing.cursor = shown_cursor;
            timing.overlap = overlap;
            timing.scanout = scanout;
            timing.overlays = Some(overlays);
            timing.trial_card = trial_card;
            timing.locked = locked;
            timing.watched_sync = watched_sync;
            self.prepared = Some(crate::backend::drm::PreparedDesktop {
                feedback,
                buffers: scanout_guards,
                timing,
                hardware_cursor,
                allow_tearing,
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

/// Plane scanout flags for a native DRM desktop frame.
pub(super) fn output_frame_flags(
    cursor_plane_disabled: bool,
    has_drag_icon: bool,
    transform: crate::config::schema::Transform,
    allow_overlays: bool,
) -> FrameFlags {
    let mut flags = FrameFlags::DEFAULT | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY;
    if !allow_overlays {
        flags.remove(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT);
    }
    // Composite the cursor with a drag icon so both move in one primary-plane frame instead of
    // putting the cursor on the cursor plane and dropping it in `advance_prepared`.
    if cursor_plane_disabled || has_drag_icon {
        flags.remove(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
    }
    // Rotated outputs composite windows, as plane rotation support varies by driver. The cursor
    // plane shows an image that is already rotated.
    if transform != crate::config::schema::Transform::Normal {
        flags.remove(
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT
                | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
                | FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT,
        );
    }
    flags
}
