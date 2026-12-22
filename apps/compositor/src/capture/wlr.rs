//! `wlr-screencopy-unstable-v1`: display capture for clients without `ext-image-copy-capture-v1`,
//! hyprlock among them.
//!
//! A frame announces its buffer parameters when it is created and captures once, on `copy` or
//! `copy_with_damage`. Each copy is a [`CaptureSession`] with a single frame, so it shares the
//! render path, the submission limits and the locked and secure mode handling of every other
//! capture. The session ends with the copy; what it leaves for the next one (damage, pacing and
//! allocations) is kept in a [`Stream`].
//!
//! Buffers are in the orientation of the display's mode, and `wl_output.transform` tells clients
//! how to turn them upright.
use super::{
    MAX_SESSIONS,
    handles::{CaptureTarget, FrameHandle, Outcome, SessionHandle, SessionId},
    session::{CaptureCache, CaptureSession, CaptureState, Crop, PendingFrame, SessionLifecycle},
    shm::validate_shm_buffer,
};
use crate::state::State;
use floaters_core::OutputId;
use smithay::{
    backend::allocator::{Buffer as _, Fourcc},
    output::Output,
    reexports::{
        wayland_protocols_wlr::screencopy::v1::server::{
            zwlr_screencopy_frame_v1::{self, Flags, ZwlrScreencopyFrameV1},
            zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_output::WlOutput, wl_shm},
        },
    },
    utils::{Logical, Physical, Rectangle, Size, Transform},
    wayland::{dmabuf::get_dmabuf, shm::with_buffer_contents},
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const VERSION: u32 = 3;

/// Registers the wlr-screencopy global.
pub(super) fn init(display: &DisplayHandle) {
    display.create_global::<State, ZwlrScreencopyManagerV1, _>(VERSION, ());
}

/// Monotonic manager identifier, also the user data of [`ZwlrScreencopyManagerV1`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ManagerId(u64);

/// The stream a copy belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct StreamKey {
    manager: ManagerId,
    pub(super) output: OutputId,
    pub(super) paint_cursors: bool,
}

/// What successive copies of one output through one manager share.
pub(super) struct Stream {
    /// Whether the output changed since the last copy.
    damaged: bool,
    last_copy: Option<Duration>,
    cache: CaptureCache,
}

impl Default for Stream {
    fn default() -> Self {
        Self {
            damaged: true,
            last_copy: None,
            cache: CaptureCache::default(),
        }
    }
}

impl CaptureState {
    /// The stream of `key` for a copy through a live manager. `None` at [`MAX_SESSIONS`] streams,
    /// so clients can't grow them without bound; the copy then goes without one.
    fn open_wlr_stream(&mut self, key: StreamKey) -> Option<&mut Stream> {
        if !self.wlr_streams.contains_key(&key) && self.wlr_streams.len() >= MAX_SESSIONS {
            return None;
        }
        Some(self.wlr_streams.entry(key).or_default())
    }

    /// Notes a change on the streams `affected` selects.
    pub(super) fn damage_wlr_streams(&mut self, affected: impl Fn(&StreamKey) -> bool) {
        for (key, stream) in &mut self.wlr_streams {
            if affected(key) {
                stream.damaged = true;
            }
        }
    }

    /// The waiting sessions of `key`, except `session`.
    fn wlr_siblings(
        &mut self,
        session: SessionId,
        key: StreamKey,
    ) -> impl Iterator<Item = &mut CaptureSession> {
        self.sessions.iter_mut().filter_map(move |(id, sibling)| {
            let same = matches!(sibling.resource, SessionHandle::Wlr(other) if other == key);
            (same && *id != session && sibling.in_flight.is_none()).then_some(sibling)
        })
    }

    /// Notes that `session` copies the current content of `key` at `now`. Copies queued behind
    /// it wait a refresh, and for new damage when they asked for that.
    pub(super) fn wlr_copied(&mut self, session: SessionId, key: StreamKey, now: Duration) {
        if let Some(stream) = self.wlr_streams.get_mut(&key) {
            stream.damaged = false;
            stream.last_copy = Some(now);
        }
        for sibling in self.wlr_siblings(session, key) {
            sibling.last_submitted = Some(now);
            let waits = matches!(
                &sibling.frame,
                Some(PendingFrame { resource: FrameHandle::Wlr(frame), .. }) if frame.with_damage
            );
            if let SessionLifecycle::Active { dirty, .. } = &mut sibling.lifecycle {
                *dirty &= !waits;
            }
        }
    }

    /// Submits and answers the due copies without a renderer. Returns how many there were.
    #[cfg(test)]
    pub(crate) fn answer_due_copies(&mut self, now: Duration, delivered: bool) -> usize {
        use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;

        let mut answered = 0;
        while let Some(id) = self
            .sessions
            .iter()
            .find_map(|(id, session)| (session.next_due_at()? <= now).then_some(*id))
        {
            self.started(
                id,
                now,
                super::session::InFlightCapture::ShmWorker { job_id: 0 },
            );
            if let Some(session) = self.sessions.get_mut(&id) {
                session.in_flight = None;
                let size = session.buffer_size;
                if let Some(frame) = &mut session.frame {
                    if delivered {
                        frame.outcome = Outcome::Delivered;
                        frame.resource.ready(now, size);
                    } else {
                        frame.fail(FailureReason::Unknown);
                    }
                }
            }
            self.end_wlr_copies();
            answered += 1;
        }
        answered
    }

    /// Ends every wlr copy that was answered, without waiting for the client to destroy its
    /// frame object.
    pub(super) fn end_wlr_copies(&mut self) {
        while let Some(id) = self.sessions.iter().find_map(|(id, session)| {
            let answered = session.in_flight.is_none()
                && session.frame.as_ref().is_some_and(PendingFrame::is_done);
            (matches!(session.resource, SessionHandle::Wlr(_)) && answered).then_some(*id)
        }) {
            self.end_wlr_copy(id);
        }
    }

    /// Ends the copy `id`, handing its allocations, and its damage if the client never got the
    /// picture, to the next one of its stream.
    fn end_wlr_copy(&mut self, id: SessionId) {
        let Some(mut session) = self.sessions.remove(&id) else {
            return;
        };
        if let Some(in_flight) = session.in_flight.take() {
            Self::retire_in_flight(&mut self.retired_guards, in_flight);
        }
        let SessionHandle::Wlr(key) = session.resource else {
            return;
        };
        let lost = session
            .frame
            .is_some_and(|frame| frame.submitted && frame.outcome != Outcome::Delivered);
        if let Some(stream) = self.wlr_streams.get_mut(&key) {
            if stream.cache.is_empty() {
                stream.cache = session.cache;
            }
            stream.damaged |= lost;
        }
        if lost {
            for sibling in self.wlr_siblings(id, key) {
                sibling.lifecycle.mark_dirty();
            }
        }
    }
}

/// A frame object whose copy was requested.
pub(super) struct Frame {
    resource: ZwlrScreencopyFrameV1,
    /// Whether the client asked with `copy_with_damage`, which wants the damage reported.
    with_damage: bool,
}

impl Frame {
    pub(super) fn is_alive(&self) -> bool {
        self.resource.is_alive()
    }

    pub(super) fn failed(&self) {
        self.resource.failed();
    }

    pub(super) fn ready(&self, (sec_hi, sec_lo, nsec): (u32, u32, u32), size: (u32, u32)) {
        self.resource.flags(Flags::empty());
        if self.with_damage {
            self.resource.damage(0, 0, size.0, size.1);
        }
        self.resource.ready(sec_hi, sec_lo, nsec);
    }
}

/// What a frame captures, settled when the client creates it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct View {
    output: OutputId,
    /// The output's whole size in upright physical pixels.
    output_size: (u32, u32),
    crop: Crop,
    buffer_size: (u32, u32),
}

impl View {
    /// `None` when the view is the whole output upright, which captures can copy without
    /// drawing the scene again.
    fn crop(&self) -> Option<Crop> {
        let whole = self.crop.transform == Transform::Normal
            && self.crop.region.loc == (0, 0).into()
            && self.buffer_size == self.output_size;
        (!whole).then_some(self.crop)
    }
}

/// User data of [`ZwlrScreencopyFrameV1`].
pub(crate) struct FrameData {
    manager: Weak<ZwlrScreencopyManagerV1>,
    session: SessionId,
    stream: Option<(StreamKey, View)>,
    copied: AtomicBool,
}

/// Whether `buffer` is one that `frame` announced at `size` pixels, in any stride.
fn fits(frame: &ZwlrScreencopyFrameV1, buffer: &WlBuffer, size: (u32, u32)) -> bool {
    if let Ok(dmabuf) = get_dmabuf(buffer) {
        return frame.version() >= zwlr_screencopy_frame_v1::EVT_LINUX_DMABUF_SINCE
            && dmabuf.format().code == Fourcc::Xrgb8888
            && (dmabuf.width(), dmabuf.height()) == size;
    }
    with_buffer_contents(buffer, |_, length, spec| {
        spec.format == wl_shm::Format::Xrgb8888 && validate_shm_buffer(spec, length, size)
    })
    .unwrap_or(false)
}

impl State {
    fn output_transform(&self, id: OutputId) -> Option<Transform> {
        #[cfg(test)]
        if let Some((_, _, output)) = &self.test_layer_output {
            return Some(output.current_transform());
        }
        let output = if let Some(backend) = &self.backend {
            &backend
                .outputs
                .iter()
                .find(|output| output.id == id)?
                .output
        } else if let Some(headless) = &self.headless {
            &headless
                .outputs
                .iter()
                .find(|output| output.id == id)?
                .output
        } else {
            &self.nested.as_ref()?.output
        };
        Some(output.current_transform())
    }

    /// Whether the output of a wlr copy still has the transform and scale its buffer was made
    /// for.
    pub(super) fn crop_is_current(&self, session: &CaptureSession) -> bool {
        let (SessionHandle::Wlr(_), CaptureTarget::Output(output)) =
            (&session.resource, session.target)
        else {
            return true;
        };
        let transform = self.output_transform(output);
        match session.crop {
            None => transform == Some(Transform::Normal),
            Some(crop) => {
                transform == Some(crop.transform) && self.output_scale(output) == crop.scale
            }
        }
    }

    /// The view of `output`, or of the `region` of it in logical output coordinates. `None` for
    /// an output that is gone or a region outside of it.
    fn wlr_view(&self, output: &WlOutput, region: Option<Rectangle<i32, Logical>>) -> Option<View> {
        let id = self.output_id_for_output(&Output::from_resource(output)?)?;
        let bounds = self.policy.output_bounds(id)?;
        let whole = Rectangle::from_size(
            (
                i32::try_from(bounds.width()).ok()?,
                i32::try_from(bounds.height()).ok()?,
            )
                .into(),
        );
        let visible = match region {
            Some(region) => clip(region, whole)?,
            None => whole,
        };
        let region = self.output_capture_placement(id)?.rect(visible);
        let transform = self.output_transform(id)?;
        let buffer: Size<i32, Physical> = transform.transform_size(region.size);
        if buffer.is_empty() {
            return None;
        }
        Some(View {
            output: id,
            output_size: self.capture_target_size(CaptureTarget::Output(id))?,
            crop: Crop {
                region,
                scale: self.output_scale(id),
                transform,
            },
            buffer_size: (u32::try_from(buffer.w).ok()?, u32::try_from(buffer.h).ok()?),
        })
    }

    /// Announces the buffers `frame` accepts.
    fn announce_wlr_buffers(&mut self, frame: &ZwlrScreencopyFrameV1, (width, height): (u32, u32)) {
        frame.buffer(
            wl_shm::Format::Xrgb8888,
            width,
            height,
            width.saturating_mul(4),
        );
        if frame.version() < zwlr_screencopy_frame_v1::EVT_BUFFER_DONE_SINCE {
            return;
        }
        self.ensure_dmabuf_constraints();
        let format = Fourcc::Xrgb8888 as u32;
        if self
            .capture
            .cached_constraints
            .as_ref()
            .is_some_and(|known| known.formats.iter().any(|(code, _)| *code == format))
        {
            frame.linux_dmabuf(format, width, height);
        }
        frame.buffer_done();
    }

    /// Queues the copy of `view` into `buffer`. Returns whether it was accepted.
    fn start_wlr_copy(
        &mut self,
        frame: &ZwlrScreencopyFrameV1,
        data: &FrameData,
        (key, view): (StreamKey, View),
        buffer: WlBuffer,
        with_damage: bool,
    ) -> bool {
        let id = data.session;
        // A stream opened after its manager's destructor ran would never be dropped.
        let manager_alive = data.manager.upgrade().is_ok();
        let target = CaptureTarget::Output(view.output);
        if self.capture.sessions.len() >= MAX_SESSIONS
            || self.capture_target_size(target) != Some(view.output_size)
            || self
                .buffer_matches_constraints(id, &buffer, view.buffer_size)
                .is_err()
        {
            return false;
        }
        let mut session = CaptureSession::new(
            SessionHandle::Wlr(key),
            target,
            key.paint_cursors,
            view.output_size,
            self.capture_min_interval(target),
        );
        session.buffer_size = view.buffer_size;
        session.crop = view.crop();
        if !self.crop_is_current(&session) {
            return false;
        }
        let mut damaged = true;
        // Without a stream every copy is due, but no sooner than a refresh from now.
        session.last_submitted = Some(Duration::from_micros(self.clock.now().as_micros()));
        if manager_alive && let Some(stream) = self.capture.open_wlr_stream(key) {
            damaged = stream.damaged;
            session.last_submitted = stream.last_copy;
            session.cache = std::mem::take(&mut stream.cache);
        }
        // Not the first frame as far as pacing goes: a client that asks in a loop gets at most
        // one copy per refresh.
        session.lifecycle = SessionLifecycle::Active {
            first_frame_sent: true,
            dirty: damaged || !with_damage,
        };
        session.frame = Some(PendingFrame {
            id: id.0,
            resource: FrameHandle::Wlr(Frame {
                resource: frame.clone(),
                with_damage,
            }),
            buffer: Some(buffer),
            damage: Vec::new(),
            captured: true,
            outcome: Outcome::Pending,
            submitted: false,
        });
        self.capture.sessions.insert(id, session);
        if let Some(nested) = &mut self.nested {
            nested.window.request_redraw();
        }
        true
    }
}

/// The part of `region` inside `whole`, whose origin is zero. `None` when nothing is.
fn clip(
    region: Rectangle<i32, Logical>,
    whole: Rectangle<i32, Logical>,
) -> Option<Rectangle<i32, Logical>> {
    let left = region.loc.x.max(0);
    let top = region.loc.y.max(0);
    let right = region.loc.x.saturating_add(region.size.w).min(whole.size.w);
    let bottom = region.loc.y.saturating_add(region.size.h).min(whole.size.h);
    (left < right && top < bottom)
        .then(|| Rectangle::new((left, top).into(), (right - left, bottom - top).into()))
}

impl GlobalDispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn bind(
        state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _global: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let id = ManagerId(state.capture.alloc_id());
        data_init.init(resource, id);
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ManagerId> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        manager: &ManagerId,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let (frame, overlay_cursor, output, region) = match request {
            zwlr_screencopy_manager_v1::Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => (frame, overlay_cursor, output, None),
            zwlr_screencopy_manager_v1::Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => (
                frame,
                overlay_cursor,
                output,
                // Smithay refuses to build a rectangle of negative size.
                Some(Rectangle::new(
                    (x, y).into(),
                    (width.max(0), height.max(0)).into(),
                )),
            ),
            _ => return,
        };
        let view = state.wlr_view(&output, region);
        let stream = view.map(|view| {
            let key = StreamKey {
                manager: *manager,
                output: view.output,
                paint_cursors: overlay_cursor != 0,
            };
            (key, view)
        });
        let frame = data_init.init(
            frame,
            FrameData {
                manager: resource.downgrade(),
                session: SessionId(state.capture.alloc_id()),
                stream,
                copied: AtomicBool::new(false),
            },
        );
        match view {
            Some(view) => state.announce_wlr_buffers(&frame, view.buffer_size),
            None => frame.failed(),
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _manager: &ZwlrScreencopyManagerV1,
        id: &ManagerId,
    ) {
        // Its frames stay valid and finish without a stream.
        state
            .capture
            .wlr_streams
            .retain(|key, _| key.manager != *id);
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, FrameData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        frame: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        data: &FrameData,
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let (buffer, with_damage) = match request {
            zwlr_screencopy_frame_v1::Request::Copy { buffer } => (buffer, false),
            zwlr_screencopy_frame_v1::Request::CopyWithDamage { buffer } => (buffer, true),
            _ => return,
        };
        if data.copied.swap(true, Ordering::Relaxed) {
            frame.post_error(
                zwlr_screencopy_frame_v1::Error::AlreadyUsed,
                "a frame can be copied only once",
            );
            return;
        }
        // Without a stream the frame failed when it was created.
        let Some(stream) = data.stream else {
            return;
        };
        if !fits(frame, &buffer, stream.1.buffer_size) {
            frame.post_error(
                zwlr_screencopy_frame_v1::Error::InvalidBuffer,
                "the buffer doesn't have the announced size and format",
            );
            return;
        }
        // The display may have changed since the announcement, and the protocol has no way to
        // announce which DMA-BUF modifiers work, so neither is the client's error.
        if !state.start_wlr_copy(frame, data, stream, buffer, with_damage) {
            frame.failed();
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _frame: &ZwlrScreencopyFrameV1,
        data: &FrameData,
    ) {
        // Answered copies ended already; this one was cancelled.
        state.capture.end_wlr_copy(data.session);
    }
}
