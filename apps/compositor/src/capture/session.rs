//! Sessions, their pacing and the captures in flight.
use super::{
    constraints::DmabufConstraints,
    handles::{CaptureTarget, CursorSessionId, FrameHandle, Outcome, SessionHandle, SessionId},
    shm::{PinnedShmReadback, ShmJobResult, ShmWorker},
    wlr,
};
use crate::scene::{SurfaceBuffer, blur};
use floaters_core::{OutputId, WindowId};
use floaters_vulkan::{DmabufImage, OffscreenBuffer, ReadbackBuffer};
use smithay::{
    backend::renderer::sync::SyncPoint,
    reexports::{
        wayland_protocols::ext::image_copy_capture::v1::server::{
            ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
            ext_image_copy_capture_frame_v1::FailureReason,
        },
        wayland_server::protocol::wl_buffer::WlBuffer,
    },
    utils::{Buffer as BufferCoord, Physical, Rectangle, Transform},
};
use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

pub(super) struct PendingFrame {
    pub(super) id: u64,
    pub(super) resource: FrameHandle,
    pub(super) buffer: Option<WlBuffer>,
    pub(super) damage: Vec<Rectangle<i32, BufferCoord>>,
    pub(super) captured: bool,
    pub(super) outcome: Outcome,
    /// Whether a capture was submitted for it.
    pub(super) submitted: bool,
}

impl PendingFrame {
    pub(super) fn is_done(&self) -> bool {
        self.outcome != Outcome::Pending
    }

    /// Ends a frame that isn't done yet.
    pub(super) fn fail(&mut self, reason: FailureReason) {
        self.outcome = Outcome::Failed;
        self.resource.failed(reason);
    }
}

/// The part of an output a session captures and the orientation of its buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Crop {
    /// In the output's upright physical pixels.
    pub(super) region: Rectangle<i32, Physical>,
    /// The output's scale, which `region` follows from.
    pub(super) scale: crate::config::schema::Scale,
    /// The output's transform, which the buffer contents have applied as on the display.
    pub(super) transform: Transform,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionLifecycle {
    Active { first_frame_sent: bool, dirty: bool },
    Stopped,
}

impl SessionLifecycle {
    pub(super) fn is_stopped(self) -> bool {
        matches!(self, Self::Stopped)
    }

    pub(super) fn is_ready(self) -> bool {
        matches!(
            self,
            Self::Active {
                first_frame_sent: false,
                ..
            } | Self::Active { dirty: true, .. }
        )
    }

    pub(super) fn mark_dirty(&mut self) {
        if let Self::Active { dirty, .. } = self {
            *dirty = true;
        }
    }

    /// Notes that a capture of the current content started. Damage that arrives while it is in
    /// flight, such as locking the session, makes the next frame due.
    pub(super) fn mark_captured(&mut self) {
        if let Self::Active {
            first_frame_sent,
            dirty,
        } = self
        {
            *first_frame_sent = true;
            *dirty = false;
        }
    }
}

/// Maximum cached client DMA-BUF imports kept per capture session.
pub(super) const MAX_CACHED_DMABUFS: usize = 16;
/// Minimum interval between coalesced pointer-cursor session metadata flushes (250 Hz).
pub(super) const CURSOR_META_FLUSH_INTERVAL: Duration = Duration::from_millis(4);

pub(super) enum InFlightCapture {
    Dmabuf {
        frame_id: u64,
        size: (u32, u32),
        sync: SyncPoint,
        guards: Vec<SurfaceBuffer>,
    },
    ShmWorker {
        job_id: u64,
    },
}

/// Allocations a session reuses from one frame to the next.
#[derive(Default)]
pub(super) struct CaptureCache {
    pub(super) offscreen: Option<((u32, u32), OffscreenBuffer)>,
    pub(super) readback: Option<ReadbackBuffer>,
    /// Retained Vulkan DMA-BUF imports for client-owned capture buffers so repeated frames do not
    /// call `vkAllocateMemory`/`vkFreeMemory`.
    pub(super) dmabufs: Vec<(WlBuffer, DmabufImage)>,
    /// Persistent backdrop blur cache for fallback output renders (e.g. overlay active).
    pub(super) backdrops: blur::Backdrops,
}

impl CaptureCache {
    /// Whether it holds no buffers.
    pub(super) fn is_empty(&self) -> bool {
        self.offscreen.is_none() && self.readback.is_none() && self.dmabufs.is_empty()
    }
}

pub(super) struct CaptureSession {
    pub(super) resource: SessionHandle,
    pub(super) target: CaptureTarget,
    /// The target's [`State::capture_target_size`](crate::state::State::capture_target_size) that `buffer_size` follows from.
    pub(super) target_size: (u32, u32),
    /// `None` captures the whole target upright.
    pub(super) crop: Option<Crop>,
    pub(super) paint_cursors: bool,
    pub(super) lifecycle: SessionLifecycle,
    pub(super) buffer_size: (u32, u32),
    pub(super) min_interval: Duration,
    pub(super) last_submitted: Option<Duration>,
    pub(super) frame: Option<PendingFrame>,
    pub(super) in_flight: Option<InFlightCapture>,
    pub(super) cache: CaptureCache,
}

impl CaptureSession {
    /// A session for the whole `target`, whose first frame is due at once.
    pub(super) fn new(
        resource: SessionHandle,
        target: CaptureTarget,
        paint_cursors: bool,
        size: (u32, u32),
        min_interval: Duration,
    ) -> Self {
        Self {
            resource,
            target,
            target_size: size,
            crop: None,
            paint_cursors,
            lifecycle: SessionLifecycle::Active {
                first_frame_sent: false,
                dirty: true,
            },
            buffer_size: size,
            min_interval,
            last_submitted: None,
            frame: None,
            in_flight: None,
            cache: CaptureCache::default(),
        }
    }

    pub(super) fn next_due_at(&self) -> Option<Duration> {
        if self.in_flight.is_some()
            || !self.lifecycle.is_ready()
            || !self.resource.is_alive()
            || !self.frame.as_ref().is_some_and(|frame| {
                frame.captured && !frame.is_done() && frame.resource.is_alive()
            })
        {
            return None;
        }
        if matches!(
            self.lifecycle,
            SessionLifecycle::Active {
                first_frame_sent: false,
                ..
            }
        ) || self.min_interval.is_zero()
        {
            return Some(Duration::ZERO);
        }
        match self.last_submitted {
            Some(last) => Some(last.saturating_add(self.min_interval)),
            None => Some(Duration::ZERO),
        }
    }
}

pub(super) struct ReadyCapture {
    pub(super) session_id: SessionId,
    pub(super) frame_id: u64,
    pub(super) target: CaptureTarget,
    pub(super) crop: Option<Crop>,
    pub(super) paint_cursors: bool,
    pub(super) size: (u32, u32),
    pub(super) buffer: WlBuffer,
}

pub(super) struct CursorSession {
    pub(super) resource: ExtImageCopyCaptureCursorSessionV1,
    pub(super) target: CaptureTarget,
    pub(super) capture_session: Option<SessionId>,
    pub(super) stopped: bool,
    pub(super) entered: bool,
    pub(super) position: Option<(i32, i32)>,
    pub(super) hotspot: Option<(i32, i32)>,
}

/// All live image-copy-capture sessions and cursor sessions.
///
/// Field drop order invariant: `shm_worker` MUST remain declared before `pinned_shm` and
/// `sessions` so its `Drop` joins the worker thread before any persistently-mapped
/// `ReadbackBuffer` or `DmabufImage` is released.
#[derive(Default)]
pub(crate) struct CaptureState {
    pub(super) shm_worker: Option<ShmWorker>,
    pub(super) pinned_shm: HashMap<u64, PinnedShmReadback>,
    pub(super) completed_shm: VecDeque<ShmJobResult>,
    next_id: u64,
    pub(super) sessions: HashMap<SessionId, CaptureSession>,
    pub(super) cursor_sessions: HashMap<CursorSessionId, CursorSession>,
    /// What successive wlr-screencopy copies share, for at most [`MAX_SESSIONS`](crate::capture::MAX_SESSIONS) streams.
    pub(super) wlr_streams: HashMap<wlr::StreamKey, wlr::Stream>,
    /// Client surface guards retained from stopped/destroyed in-flight captures until their GPU
    /// sync-file signals, so buffers are never released while Vulkan still reads them.
    pub(super) retired_guards: Vec<(SyncPoint, Vec<SurfaceBuffer>)>,
    /// Set when a due capture was deferred for renderer submission headroom; cleared when any
    /// GPU fence signals so the event loop sleeps instead of busy-waiting.
    pub(super) waiting_for_capacity: bool,
    /// Set when any watched GPU sync-file signals so `has_ready_work` avoids `poll()` syscalls
    /// on unrelated high-rate input wakeups.
    pub(super) sync_signaled: bool,
    /// Deferred pointer-cursor session update flag (coalesces 2000-8000 Hz pointer motion).
    pub(super) cursor_meta_dirty: bool,
    pub(super) last_cursor_meta_flush: Option<Duration>,
    /// Cached renderer DMA-BUF constraints (queried once lazily).
    pub(super) cached_constraints: Option<DmabufConstraints>,
}

impl CaptureState {
    pub(super) fn alloc_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    /// Whether any capture session is active.
    pub(crate) fn has_sessions(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// Clears capacity deferral and marks GPU completion ready after a watched sync-file signals.
    pub(crate) fn capacity_available(&mut self) {
        self.waiting_for_capacity = false;
        self.sync_signaled = true;
    }

    pub(super) fn retire_in_flight(
        retired_guards: &mut Vec<(SyncPoint, Vec<SurfaceBuffer>)>,
        in_flight: InFlightCapture,
    ) {
        if let InFlightCapture::Dmabuf { sync, guards, .. } = in_flight
            && !sync.is_reached()
            && !guards.is_empty()
        {
            retired_guards.push((sync, guards));
        }
    }

    /// Whether any capture has completed work or is due to start immediately at `now`.
    /// Performs zero syscalls when idle or between watched GPU fence signals.
    pub(crate) fn has_ready_work(&self, now: Duration) -> bool {
        if !self.completed_shm.is_empty() {
            return true;
        }
        if self.sync_signaled {
            let completed = self.sessions.values().any(|session| {
                matches!(
                    &session.in_flight,
                    Some(InFlightCapture::Dmabuf { sync, .. }) if sync.is_reached()
                )
            });
            if completed {
                return true;
            }
        }
        if self.waiting_for_capacity || self.sessions.is_empty() {
            return false;
        }
        self.sessions
            .values()
            .any(|session| session.next_due_at().is_some_and(|due| due <= now))
    }

    /// Earliest future wakeup needed for a paced capture session or deferred cursor metadata flush.
    pub(crate) fn next_deadline(&self, now: Duration) -> Option<Duration> {
        let session_due = if self.sessions.is_empty() {
            None
        } else {
            self.sessions
                .values()
                .filter_map(CaptureSession::next_due_at)
                .filter(|due| *due > now)
                .min()
        };
        let cursor_due = if self.cursor_meta_dirty && !self.cursor_sessions.is_empty() {
            let due = self
                .last_cursor_meta_flush
                .map_or(now, |last| last.saturating_add(CURSOR_META_FLUSH_INTERVAL));
            Some(due.max(now))
        } else {
            None
        };
        match (session_due, cursor_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Notes that the capture of a session's pending frame was submitted at `now`.
    pub(super) fn started(
        &mut self,
        session_id: SessionId,
        now: Duration,
        in_flight: InFlightCapture,
    ) {
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        session.lifecycle.mark_captured();
        session.last_submitted = Some(now);
        session.in_flight = Some(in_flight);
        if let Some(frame) = &mut session.frame {
            frame.submitted = true;
        }
        if let SessionHandle::Wlr(key) = session.resource {
            self.wlr_copied(session_id, key, now);
        }
    }

    /// Marks every active capture session targeting `output` dirty.
    pub(crate) fn mark_output_dirty(&mut self, output: OutputId) {
        self.damage_wlr_streams(|key| key.output == output);
        for session in self.sessions.values_mut() {
            if session.target == CaptureTarget::Output(output) {
                session.lifecycle.mark_dirty();
            }
        }
    }

    /// Marks every active capture session targeting `window` dirty.
    pub(crate) fn mark_window_dirty(&mut self, window: WindowId) {
        for session in self.sessions.values_mut() {
            if session.target == CaptureTarget::Toplevel(window) {
                session.lifecycle.mark_dirty();
            }
        }
    }

    /// Marks every active non-cursor capture session dirty.
    pub(crate) fn mark_all_dirty(&mut self) {
        self.damage_wlr_streams(|_| true);
        for session in self.sessions.values_mut() {
            if !matches!(session.target, CaptureTarget::Cursor(_)) {
                session.lifecycle.mark_dirty();
            }
        }
    }

    /// Marks every capture session that includes cursors dirty (after pointer motion or cursor change).
    pub(crate) fn mark_cursor_dirty(&mut self, image_changed: bool) {
        self.damage_wlr_streams(|key| key.paint_cursors);
        for session in self.sessions.values_mut() {
            if session.paint_cursors
                || (image_changed && matches!(session.target, CaptureTarget::Cursor(_)))
            {
                session.lifecycle.mark_dirty();
            }
        }
    }

    /// Stops every session targeting `output`.
    pub(crate) fn output_removed(&mut self, output: OutputId) {
        self.stop_target(CaptureTarget::Output(output));
        self.wlr_streams.retain(|key, _| key.output != output);
    }

    /// Stops every session targeting `window`.
    pub(crate) fn window_removed(&mut self, window: WindowId) {
        self.stop_target(CaptureTarget::Toplevel(window));
    }

    fn stop_target(&mut self, target: CaptureTarget) {
        let mut cursor_capture_ids = Vec::new();
        for cursor in self.cursor_sessions.values_mut() {
            if !cursor.stopped && cursor.target == target {
                cursor.stopped = true;
                if cursor.entered {
                    cursor.entered = false;
                    cursor.resource.leave();
                }
                if let Some(session_id) = cursor.capture_session {
                    cursor_capture_ids.push(session_id);
                }
            }
        }
        for (id, session) in &mut self.sessions {
            if !session.lifecycle.is_stopped()
                && (session.target == target || cursor_capture_ids.contains(id))
            {
                stop_session(session, &mut self.retired_guards);
            }
        }
    }
}

pub(super) fn stop_session(
    session: &mut CaptureSession,
    retired_guards: &mut Vec<(SyncPoint, Vec<SurfaceBuffer>)>,
) {
    if session.lifecycle.is_stopped() {
        return;
    }
    session.lifecycle = SessionLifecycle::Stopped;
    if let Some(in_flight) = session.in_flight.take() {
        CaptureState::retire_in_flight(retired_guards, in_flight);
    }
    if let Some(frame) = &mut session.frame
        && frame.captured
        && !frame.is_done()
    {
        frame.fail(FailureReason::Stopped);
    }
    session.resource.stopped();
}
