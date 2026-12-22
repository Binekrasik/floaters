//! Starting captures and finishing them when the GPU is done.
use super::{
    elements::DESKTOP_CLEAR,
    handles::{CaptureTarget, Outcome, SessionId},
    session::{CaptureSession, InFlightCapture, MAX_CACHED_DMABUFS, ReadyCapture},
    shm::{PinnedShmReadback, ShmJob},
};
use crate::{scene::SceneElement, state::State};
use anyhow::{Context as _, Result};
use floaters_vulkan::{DmabufImage, OffscreenBuffer, ReadbackBuffer, VulkanRenderer};
use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf},
        renderer::{
            Bind, Color32F, Offscreen as _,
            damage::OutputDamageTracker,
            element::{
                Kind,
                texture::{TextureBuffer, TextureRenderElement},
            },
            sync::SyncPoint,
        },
    },
    reexports::{
        wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason,
        wayland_server::{
            Resource,
            protocol::{wl_buffer::WlBuffer, wl_shm},
        },
    },
    utils::{Physical, Point, Size, Transform},
};
use std::time::{Duration, Instant};

impl State {
    pub(super) fn active_renderer(&self) -> Option<&VulkanRenderer> {
        self.backend
            .as_ref()
            .map(|backend| &backend.renderer)
            .or_else(|| self.headless.as_ref().map(|backend| &backend.renderer))
            .or_else(|| self.nested.as_ref().map(|backend| &backend.renderer))
    }

    pub(super) fn capture_min_interval(&self, target: CaptureTarget) -> Duration {
        const DEFAULT_INTERVAL: Duration = Duration::from_nanos(16_666_667);
        let output_id = match target {
            CaptureTarget::Output(id) => id,
            CaptureTarget::Toplevel(id) => match self.policy.window(id) {
                Some(window) => window.output(),
                None => return DEFAULT_INTERVAL,
            },
            CaptureTarget::Cursor(_) | CaptureTarget::Dead => return Duration::ZERO,
        };
        if let Some(backend) = &self.backend
            && let Some(output) = backend.outputs.iter().find(|o| o.id == output_id)
        {
            return output.schedule.interval().max(Duration::from_millis(1));
        }
        if let Some(headless) = &self.headless
            && let Some(output) = headless.outputs.iter().find(|o| o.id == output_id)
            && let Some(mode) = output.output.current_mode()
            && let Ok(mhz) = u64::try_from(mode.refresh)
            && mhz > 0
        {
            return Duration::from_nanos(1_000_000_000_000 / mhz).max(Duration::from_millis(1));
        }
        DEFAULT_INTERVAL
    }

    fn reap_active_renderer(&mut self) {
        if let Some(backend) = &mut self.backend {
            let _ = backend.renderer.reap();
        } else if let Some(headless) = &mut self.headless {
            let _ = headless.renderer.reap();
        } else if let Some(nested) = &mut self.nested {
            let _ = nested.renderer.reap();
        }
    }

    fn capture_slot_headroom(&self, needs_display_render: bool, needs_capture_copy: bool) -> bool {
        // Reserve two display slots on the native DRM backend so fallback renders never starve scanout.
        let reserved = if self.backend.is_some() { 2 } else { 0 };
        self.active_renderer().is_some_and(|renderer| {
            let display_ok = !needs_display_render
                || renderer.available_submission_slots() >= 1usize.saturating_add(reserved);
            let capture_ok = !needs_capture_copy || renderer.available_capture_slots() >= 1;
            display_ok && capture_ok
        })
    }

    /// Completes any finished off-thread SHM jobs and signaled DMA-BUF GPU captures without
    /// blocking or copying pixels on the compositor main thread.
    fn finish_ready_captures(&mut self) -> bool {
        let mut any_finished = false;
        let now = Duration::from(self.clock.now());
        // 1. Drain completed off-thread SHM copies first (zero GPU polling or pixel work here).
        while let Some(done) = self.capture.completed_shm.pop_front() {
            any_finished = true;
            let pinned = self.capture.pinned_shm.remove(&done.job_id);
            let Some(session) = self.capture.sessions.get_mut(&done.session_id) else {
                continue;
            };
            let size = if let Some(pinned) = pinned {
                session.cache.readback = Some(pinned.readback);
                if let Some(offscreen) = pinned.offscreen {
                    session.cache.offscreen = Some((pinned.size, offscreen));
                }
                pinned.size
            } else {
                session.buffer_size
            };
            if matches!(
                session.in_flight,
                Some(InFlightCapture::ShmWorker { job_id, .. }) if job_id == done.job_id
            ) {
                session.in_flight = None;
            }
            let mut delivered = false;
            if let Some(frame) = &mut session.frame
                && frame.id == done.frame_id
                && !frame.is_done()
            {
                frame.outcome = Outcome::Delivered;
                match done.result {
                    Ok(()) => {
                        delivered = true;
                        complete_frame(session, now, size);
                    }
                    Err(error) => {
                        tracing::warn!(
                            error,
                            target = ?session.target,
                            "screen capture SHM worker completion failed"
                        );
                        frame.fail(FailureReason::Unknown);
                    }
                }
            }
            if !delivered {
                session.lifecycle.mark_dirty();
            }
        }

        // 2. Poll DMA-BUF syncs and retired guards only when a watched GPU sync-file signaled.
        if !self.capture.sync_signaled {
            if any_finished {
                self.reap_active_renderer();
            }
            return any_finished;
        }
        self.capture.sync_signaled = false;
        self.capture
            .retired_guards
            .retain(|(sync, _)| !sync.is_reached());
        let mut completed_dmabuf: Vec<SessionId> = Vec::new();
        for (&id, session) in &self.capture.sessions {
            if matches!(
                &session.in_flight,
                Some(InFlightCapture::Dmabuf { sync, .. }) if sync.is_reached()
            ) {
                completed_dmabuf.push(id);
            }
        }
        if any_finished || !completed_dmabuf.is_empty() {
            any_finished = true;
            self.reap_active_renderer();
        }
        for session_id in completed_dmabuf {
            let Some(session) = self.capture.sessions.get_mut(&session_id) else {
                continue;
            };
            let Some(InFlightCapture::Dmabuf {
                frame_id,
                size,
                guards,
                ..
            }) = session.in_flight.take()
            else {
                continue;
            };
            drop(guards);
            if let Some(frame) = &mut session.frame
                && frame.id == frame_id
                && !frame.is_done()
            {
                frame.outcome = Outcome::Delivered;
                complete_frame(session, now, size);
            } else {
                session.lifecycle.mark_dirty();
            }
        }
        any_finished
    }

    /// Services every capture frame whose source is due, submitting GPU work asynchronously on the
    /// dedicated capture queue and offloading SHM copies to the background worker thread.
    #[expect(
        clippy::too_many_lines,
        reason = "Coordinates capture readiness, slot budgeting, DMA-BUF/SHM submission and latency recording"
    )]
    ///
    /// Returns whether clients may have been sent events, which the caller has to flush.
    pub(crate) fn service_captures(&mut self) -> bool {
        if self.capture.sessions.is_empty()
            && self.capture.completed_shm.is_empty()
            && self.capture.retired_guards.is_empty()
            && !self.capture.cursor_meta_dirty
        {
            return false;
        }
        let started = Instant::now();
        let now = Duration::from_micros(self.clock.now().as_micros());
        let mut did_work = self.flush_capture_cursor_meta(now, false);
        did_work |= self.finish_ready_captures();
        self.capture.end_wlr_copies();
        self.capture.waiting_for_capacity = false;
        if !self.capture.has_ready_work(now) {
            if did_work {
                self.latency
                    .record(crate::frame::latency::Metric::CaptureCpu, started.elapsed());
            }
            return did_work;
        }
        self.reap_active_renderer();
        self.refresh_capture_constraints();
        let ready: Vec<ReadyCapture> = self
            .capture
            .sessions
            .iter()
            .filter_map(|(&session_id, session)| {
                if session.next_due_at().is_none_or(|due| due > now) {
                    return None;
                }
                let frame = session.frame.as_ref()?;
                let buffer = frame.buffer.clone()?;
                Some(ReadyCapture {
                    session_id,
                    frame_id: frame.id,
                    target: session.target,
                    crop: session.crop,
                    paint_cursors: session.paint_cursors,
                    size: session.buffer_size,
                    buffer,
                })
            })
            .collect();
        let mut any_immediate_sync = false;
        for item in ready {
            // An earlier copy of the same wlr stream takes the damage and the refresh interval.
            if self
                .capture
                .sessions
                .get(&item.session_id)
                .and_then(CaptureSession::next_due_at)
                .is_none_or(|due| due > now)
            {
                continue;
            }
            let Ok(kind) =
                self.buffer_matches_constraints(item.session_id, &item.buffer, item.size)
            else {
                if let Some(session) = self.capture.sessions.get_mut(&item.session_id)
                    && let Some(frame) = &mut session.frame
                    && frame.id == item.frame_id
                    && !frame.is_done()
                {
                    frame.fail(FailureReason::BufferConstraints);
                }
                continue;
            };
            let needs_capture_copy = matches!(
                kind,
                CaptureBufferKind::Shm(_)
                    | CaptureBufferKind::Dmabuf(_)
                    | CaptureBufferKind::CachedDmabuf(_)
            );
            let direct_output = matches!(item.target, CaptureTarget::Output(_))
                && !self.secure.is_active()
                && !self.is_locked()
                && item.crop.is_none()
                && (self.backend.is_some() || self.headless.is_some());
            if !self.capture_slot_headroom(!direct_output, needs_capture_copy) {
                self.capture.waiting_for_capacity = true;
                continue;
            }
            let cached_offscreen =
                self.capture
                    .sessions
                    .get_mut(&item.session_id)
                    .and_then(|session| {
                        session
                            .cache
                            .offscreen
                            .take()
                            .filter(|(size, _)| *size == item.size)
                            .map(|(_, buf)| buf)
                    });
            let cached_readback = self
                .capture
                .sessions
                .get_mut(&item.session_id)
                .and_then(|session| session.cache.readback.take());
            match self.start_capture(
                item.session_id,
                item.frame_id,
                item.target,
                item.paint_cursors,
                item.size,
                &item.buffer,
                kind,
                cached_offscreen,
                cached_readback,
            ) {
                Ok(started_cap) => match started_cap {
                    StartedCapture::Dmabuf(in_flight) => {
                        if let InFlightCapture::Dmabuf { ref sync, .. } = in_flight {
                            if sync.is_reached() {
                                self.capture.sync_signaled = true;
                                any_immediate_sync = true;
                            } else if let Err(error) =
                                crate::runtime::watch_sync(&self.handle, sync)
                            {
                                tracing::debug!(?error, "watch capture sync");
                            }
                        }
                        self.capture.started(item.session_id, now, in_flight);
                    }
                    StartedCapture::Shm {
                        in_flight,
                        job,
                        pinned,
                    } => {
                        let job_id = job.job_id;
                        self.capture.pinned_shm.insert(job_id, pinned);
                        if let Some(worker) = &self.capture.shm_worker
                            && let Err(error) = worker.submit(*job)
                        {
                            tracing::warn!(?error, "SHM capture worker queue full or closed");
                            if let Some(pinned) = self.capture.pinned_shm.remove(&job_id)
                                && let Some(session) =
                                    self.capture.sessions.get_mut(&item.session_id)
                            {
                                session.cache.readback = Some(pinned.readback);
                                if let Some(offscreen) = pinned.offscreen {
                                    session.cache.offscreen = Some((pinned.size, offscreen));
                                }
                            }
                            self.capture.waiting_for_capacity = true;
                            continue;
                        }
                        self.capture.started(item.session_id, now, in_flight);
                    }
                    StartedCapture::Deferred {
                        offscreen,
                        readback,
                    } => {
                        if let Some(session) = self.capture.sessions.get_mut(&item.session_id) {
                            if let Some(offscreen) = offscreen {
                                session.cache.offscreen = Some((item.size, offscreen));
                            }
                            if let Some(readback) = readback {
                                session.cache.readback = Some(readback);
                            }
                        }
                        self.capture.waiting_for_capacity = true;
                    }
                },
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        target = ?item.target,
                        "screen capture submission failed"
                    );
                    if let Some(session) = self.capture.sessions.get_mut(&item.session_id)
                        && let Some(frame) = &mut session.frame
                        && frame.id == item.frame_id
                        && !frame.is_done()
                    {
                        frame.fail(FailureReason::Unknown);
                    }
                }
            }
        }
        if any_immediate_sync {
            self.finish_ready_captures();
        }
        self.capture.end_wlr_copies();
        self.latency
            .record(crate::frame::latency::Metric::CaptureCpu, started.elapsed());
        true
    }

    fn cache_dmabuf_image(&mut self, session_id: SessionId, buffer: &WlBuffer, image: DmabufImage) {
        let Some(session) = self.capture.sessions.get_mut(&session_id) else {
            return;
        };
        session.cache.dmabufs.retain(|(buf, _)| buf.is_alive());
        if let Some(entry) = session
            .cache
            .dmabufs
            .iter_mut()
            .find(|(buf, _)| buf == buffer)
        {
            entry.1 = image;
            return;
        }
        if session.cache.dmabufs.len() >= MAX_CACHED_DMABUFS {
            session.cache.dmabufs.remove(0);
        }
        session.cache.dmabufs.push((buffer.clone(), image));
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards per-frame capture session, target, buffer and reusable Vulkan scratch allocations"
    )]
    fn start_capture(
        &mut self,
        session_id: SessionId,
        frame_id: u64,
        target: CaptureTarget,
        paint_cursors: bool,
        size: (u32, u32),
        buffer: &WlBuffer,
        kind: CaptureBufferKind,
        cached_offscreen: Option<OffscreenBuffer>,
        cached_readback: Option<ReadbackBuffer>,
    ) -> Result<StartedCapture> {
        if matches!(kind, CaptureBufferKind::Shm(_)) {
            self.ensure_shm_worker()?;
        }
        let effects_suspended = match target {
            CaptureTarget::Output(id) => self.output_effects_suspended(id),
            _ => false,
        };
        // Temporarily take the backend to obtain &mut VulkanRenderer without aliasing &mut State.
        if let Some(mut backend) = self.backend.take() {
            let result = self.start_native_capture(
                &mut backend,
                session_id,
                frame_id,
                target,
                paint_cursors,
                effects_suspended,
                size,
                buffer,
                kind,
                cached_offscreen,
                cached_readback,
            );
            self.backend = Some(backend);
            return result;
        }
        if let Some(mut headless) = self.headless.take() {
            let result = self.start_headless_capture(
                &mut headless,
                session_id,
                frame_id,
                target,
                paint_cursors,
                effects_suspended,
                size,
                buffer,
                kind,
                cached_offscreen,
                cached_readback,
            );
            self.headless = Some(headless);
            return result;
        }
        if let Some(mut nested) = self.nested.take() {
            let result = self.start_fallback_capture(
                &mut nested.renderer,
                session_id,
                frame_id,
                target,
                paint_cursors,
                effects_suspended,
                size,
                buffer,
                kind,
                cached_offscreen,
                cached_readback,
            );
            self.nested = Some(nested);
            return result;
        }
        anyhow::bail!("no active renderer available for image capture")
    }

    /// Output capture for the native DRM backend: renders the scene into a capture-owned image.
    /// Captures never read the scanout buffers: those DMA-BUFs are shared with KMS, and reading
    /// them on the capture queue showed moving windows flashing in captures.
    #[expect(
        clippy::too_many_arguments,
        reason = "Forwards native backend, session, target, buffer and reusable allocations"
    )]
    fn start_native_capture(
        &mut self,
        backend: &mut crate::backend::drm::NativeBackend,
        session_id: SessionId,
        frame_id: u64,
        target: CaptureTarget,
        paint_cursors: bool,
        effects_suspended: bool,
        size: (u32, u32),
        buffer: &WlBuffer,
        kind: CaptureBufferKind,
        cached_offscreen: Option<OffscreenBuffer>,
        cached_readback: Option<ReadbackBuffer>,
    ) -> Result<StartedCapture> {
        if backend.renderer.available_submission_slots() < 3 {
            return Ok(StartedCapture::Deferred {
                offscreen: cached_offscreen,
                readback: cached_readback,
            });
        }
        self.start_fallback_capture(
            &mut backend.renderer,
            session_id,
            frame_id,
            target,
            paint_cursors,
            effects_suspended,
            size,
            buffer,
            kind,
            cached_offscreen,
            cached_readback,
        )
    }

    /// Zero-recomposition output capture for the headless backend: copies directly from the most
    /// recently rendered swapchain `OffscreenBuffer` on the dedicated capture queue.
    #[expect(
        clippy::too_many_arguments,
        reason = "Forwards headless backend, session, target, buffer and reusable allocations"
    )]
    fn start_headless_capture(
        &mut self,
        headless: &mut crate::backend::headless::HeadlessBackend,
        session_id: SessionId,
        frame_id: u64,
        target: CaptureTarget,
        paint_cursors: bool,
        effects_suspended: bool,
        size: (u32, u32),
        buffer: &WlBuffer,
        kind: CaptureBufferKind,
        cached_offscreen: Option<OffscreenBuffer>,
        cached_readback: Option<ReadbackBuffer>,
    ) -> Result<StartedCapture> {
        if let CaptureTarget::Output(output_id) = target
            && !self.secure.is_active()
            && !self.is_locked()
            && self.session_crop(session_id).is_none()
            && (paint_cursors || !self.cursor_overlaps_output(output_id))
            && let Some(output_idx) = headless
                .outputs
                .iter()
                .position(|output| output.id == output_id)
            && headless.outputs[output_idx]
                .last_captured_buffer()
                .is_some()
        {
            match kind {
                CaptureBufferKind::Shm(format) => {
                    let mut readback = cached_readback.unwrap_or_default();
                    let (src_buf, src_sync) = headless.outputs[output_idx]
                        .last_captured_buffer()
                        .expect("checked Some");
                    let (copy_sync, byte_len) =
                        headless
                            .renderer
                            .start_readback(src_buf, &mut readback, src_sync)?;
                    return self.build_shm_worker_capture(
                        session_id,
                        frame_id,
                        size,
                        buffer,
                        Fourcc::Argb8888,
                        format,
                        &copy_sync,
                        byte_len,
                        readback,
                        cached_offscreen,
                        Vec::new(),
                    );
                }
                CaptureBufferKind::Dmabuf(dmabuf) => {
                    let target_image = headless.renderer.import_dmabuf_target(&dmabuf)?;
                    self.cache_dmabuf_image(session_id, buffer, target_image.clone());
                    return Self::copy_headless_to_dmabuf(
                        headless,
                        output_idx,
                        frame_id,
                        size,
                        target_image,
                    );
                }
                CaptureBufferKind::CachedDmabuf(target_image) => {
                    return Self::copy_headless_to_dmabuf(
                        headless,
                        output_idx,
                        frame_id,
                        size,
                        target_image,
                    );
                }
            }
        }
        if headless.renderer.available_submission_slots() < 1 {
            return Ok(StartedCapture::Deferred {
                offscreen: cached_offscreen,
                readback: cached_readback,
            });
        }
        self.start_fallback_capture(
            &mut headless.renderer,
            session_id,
            frame_id,
            target,
            paint_cursors,
            effects_suspended,
            size,
            buffer,
            kind,
            cached_offscreen,
            cached_readback,
        )
    }

    fn copy_headless_to_dmabuf(
        headless: &mut crate::backend::headless::HeadlessBackend,
        output_idx: usize,
        frame_id: u64,
        size: (u32, u32),
        mut target_image: DmabufImage,
    ) -> Result<StartedCapture> {
        let (src_buf, src_sync) = headless.outputs[output_idx]
            .last_captured_buffer()
            .context("headless output has no captured buffer")?;
        if target_image.can_transfer_dst()
            && target_image.format() == Fourcc::Argb8888
            && target_image.size() == size
        {
            let sync = headless.renderer.start_copy_offscreen_to_dmabuf(
                src_buf,
                &target_image,
                src_sync,
            )?;
            return Ok(StartedCapture::Dmabuf(InFlightCapture::Dmabuf {
                frame_id,
                size,
                sync,
                guards: Vec::new(),
            }));
        }
        if headless.renderer.available_submission_slots() < 1 {
            return Ok(StartedCapture::Deferred {
                offscreen: None,
                readback: None,
            });
        }
        let tex = src_buf.texture();
        let physical = Size::<i32, Physical>::from((
            i32::try_from(size.0).context("capture width overflow")?,
            i32::try_from(size.1).context("capture height overflow")?,
        ));
        let tex_buf =
            TextureBuffer::from_texture(&headless.renderer, tex, 1, Transform::Normal, None);
        let elements = [SceneElement::Texture(
            TextureRenderElement::from_texture_buffer(
                Point::from((0.0, 0.0)),
                &tex_buf,
                None,
                None,
                None,
                Kind::Unspecified,
            ),
        )];
        headless.renderer.mark_next_frame_background();
        let sync = render_into_dmabuf_image(
            &mut headless.renderer,
            &mut target_image,
            physical,
            &elements,
        )?;
        Ok(StartedCapture::Dmabuf(InFlightCapture::Dmabuf {
            frame_id,
            size,
            sync,
            guards: Vec::new(),
        }))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards renderer, session, target, reusable offscreen/readback handles and frame metadata"
    )]
    fn start_fallback_capture(
        &mut self,
        renderer: &mut VulkanRenderer,
        session_id: SessionId,
        frame_id: u64,
        target: CaptureTarget,
        paint_cursors: bool,
        effects_suspended: bool,
        size: (u32, u32),
        buffer: &WlBuffer,
        kind: CaptureBufferKind,
        cached_offscreen: Option<OffscreenBuffer>,
        cached_readback: Option<ReadbackBuffer>,
    ) -> Result<StartedCapture> {
        let physical = Size::<i32, Physical>::from((
            i32::try_from(size.0).context("capture width overflow")?,
            i32::try_from(size.1).context("capture height overflow")?,
        ));
        let transform = self
            .session_crop(session_id)
            .map_or(Transform::Normal, |crop| crop.transform);
        let (elements, guards, clear) = self.capture_elements(
            renderer,
            session_id,
            target,
            paint_cursors,
            effects_suspended,
            transform.transform_size(physical),
        )?;
        match kind {
            CaptureBufferKind::Dmabuf(dmabuf) => {
                let mut target_image = renderer.import_dmabuf_target(&dmabuf)?;
                self.cache_dmabuf_image(session_id, buffer, target_image.clone());
                renderer.mark_next_frame_background();
                let sync = render_into_dmabuf_image_with_clear(
                    renderer,
                    &mut target_image,
                    physical,
                    transform,
                    &elements,
                    clear,
                )?;
                Ok(StartedCapture::Dmabuf(InFlightCapture::Dmabuf {
                    frame_id,
                    size,
                    sync,
                    guards,
                }))
            }
            CaptureBufferKind::CachedDmabuf(mut target_image) => {
                renderer.mark_next_frame_background();
                let sync = render_into_dmabuf_image_with_clear(
                    renderer,
                    &mut target_image,
                    physical,
                    transform,
                    &elements,
                    clear,
                )?;
                Ok(StartedCapture::Dmabuf(InFlightCapture::Dmabuf {
                    frame_id,
                    size,
                    sync,
                    guards,
                }))
            }
            CaptureBufferKind::Shm(format) => {
                let mut offscreen = match cached_offscreen {
                    Some(existing) => existing,
                    None => {
                        renderer.create_buffer(Fourcc::Argb8888, (physical.w, physical.h).into())?
                    }
                };
                renderer.mark_next_frame_background();
                let render_sync = {
                    let mut framebuffer = renderer.bind(&mut offscreen)?;
                    let mut tracker =
                        OutputDamageTracker::new((physical.w, physical.h), 1.0, transform);
                    tracker
                        .render_output(renderer, &mut framebuffer, 0, &elements, clear)
                        .map_err(|error| anyhow::anyhow!("render offscreen capture: {error:?}"))?
                        .sync
                };
                let mut readback = cached_readback.unwrap_or_default();
                let (copy_sync, byte_len) =
                    renderer.start_readback(&offscreen, &mut readback, Some(&render_sync))?;
                self.build_shm_worker_capture(
                    session_id,
                    frame_id,
                    size,
                    buffer,
                    Fourcc::Argb8888,
                    format,
                    &copy_sync,
                    byte_len,
                    readback,
                    Some(offscreen),
                    guards,
                )
            }
        }
    }
}

fn complete_frame(session: &CaptureSession, now: Duration, size: (u32, u32)) {
    let Some(frame) = &session.frame else {
        return;
    };
    frame.resource.ready(now, size);
}

pub(super) enum CaptureBufferKind {
    Dmabuf(Dmabuf),
    CachedDmabuf(DmabufImage),
    Shm(wl_shm::Format),
}

pub(super) enum StartedCapture {
    Dmabuf(InFlightCapture),
    Shm {
        in_flight: InFlightCapture,
        job: Box<ShmJob>,
        pinned: PinnedShmReadback,
    },
    Deferred {
        offscreen: Option<OffscreenBuffer>,
        readback: Option<ReadbackBuffer>,
    },
}

fn render_into_dmabuf_image(
    renderer: &mut VulkanRenderer,
    dmabuf: &mut DmabufImage,
    size: Size<i32, Physical>,
    elements: &[SceneElement],
) -> Result<SyncPoint> {
    render_into_dmabuf_image_with_clear(
        renderer,
        dmabuf,
        size,
        Transform::Normal,
        elements,
        DESKTOP_CLEAR,
    )
}

/// Draws `elements`, laid out upright, into `dmabuf` of `size` pixels with `transform` applied.
fn render_into_dmabuf_image_with_clear(
    renderer: &mut VulkanRenderer,
    dmabuf: &mut DmabufImage,
    size: Size<i32, Physical>,
    transform: Transform,
    elements: &[SceneElement],
    clear: Color32F,
) -> Result<SyncPoint> {
    let mut framebuffer = renderer.bind_dmabuf_image(dmabuf)?;
    let mut tracker = OutputDamageTracker::new((size.w, size.h), 1.0, transform);
    Ok(tracker
        .render_output(renderer, &mut framebuffer, 0, elements, clear)
        .map_err(|error| anyhow::anyhow!("render capture into cached DMA-BUF: {error:?}"))?
        .sync)
}
