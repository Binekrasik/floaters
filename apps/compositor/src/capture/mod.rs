//! `ext-image-capture-source-v1` and `ext-image-copy-capture-v1`: display, toplevel and cursor
//! capture into client-submitted `wl_shm` or `zwp_linux_dmabuf_v1` buffers. [`wlr`] offers display
//! capture through `wlr-screencopy-unstable-v1` as well, on the same sessions and render path.
//!
//! Ownership and threading: owned by [`State`] on the single calloop thread. Sessions and cursor
//! sessions are stored in maps keyed by monotonic IDs and capped at [`MAX_SESSIONS`].
//!
//! Security: while secure mode is active, output captures draw the blurred desktop snapshot (or
//! clear color) without the prompt surface so passwords are never leaked into a stream.
use crate::{
    outputs::layout::ScenePlacement,
    scene::{Scene, SceneElement, SurfaceBuffer, blur},
    state::State,
};
use anyhow::{Context as _, Result};
use floaters_core::{OutputId, Rect, WindowId};
use floaters_vulkan::{DmabufImage, OffscreenBuffer, ReadbackBuffer, VulkanRenderer};
use smithay::{
    backend::{
        allocator::{Buffer as _, Fourcc, dmabuf::Dmabuf},
        renderer::{
            Bind, Color32F, ImportDma, Offscreen as _,
            damage::OutputDamageTracker,
            element::{
                Kind,
                texture::{TextureBuffer, TextureRenderElement},
            },
            sync::SyncPoint,
        },
    },
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::{
        calloop::channel::{
            self as calloop_channel, Channel, Event as ChannelEvent, Sender as CalloopSender,
        },
        wayland_protocols::ext::{
            image_capture_source::v1::server::{
                ext_foreign_toplevel_image_capture_source_manager_v1::{
                    self, ExtForeignToplevelImageCaptureSourceManagerV1,
                },
                ext_image_capture_source_v1::{self, ExtImageCaptureSourceV1},
                ext_output_image_capture_source_manager_v1::{
                    self, ExtOutputImageCaptureSourceManagerV1,
                },
            },
            image_copy_capture::v1::server::{
                ext_image_copy_capture_cursor_session_v1::{
                    self, ExtImageCopyCaptureCursorSessionV1,
                },
                ext_image_copy_capture_frame_v1::{
                    self, ExtImageCopyCaptureFrameV1, FailureReason,
                },
                ext_image_copy_capture_manager_v1::{
                    self, ExtImageCopyCaptureManagerV1, Options as CaptureOptions,
                },
                ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
            },
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_output, wl_shm},
        },
    },
    utils::{Buffer as BufferCoord, Logical, Physical, Point, Rectangle, Size, Transform},
    wayland::{
        dmabuf::get_dmabuf,
        foreign_toplevel_list::ForeignToplevelHandle,
        shm::{BufferData, with_buffer_contents, with_buffer_contents_mut},
    },
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    os::fd::OwnedFd,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

mod wlr;

const VERSION: u32 = 1;
/// Upper bound on concurrent capture sessions to keep untrusted clients bounded.
const MAX_SESSIONS: usize = 64;
/// Upper bound on client-supplied damage rectangles per frame before collapsing to full damage.
const MAX_DAMAGE_RECTS: usize = 128;
/// Background color matching the compositor's desktop clear color.
const DESKTOP_CLEAR: Color32F = Color32F::new(0.035, 0.045, 0.065, 1.0);
/// What output and toplevel captures show while the session is locked.
const LOCKED_CLEAR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);
/// Transparent clear color for isolated toplevel and cursor captures.
const TRANSPARENT_CLEAR: Color32F = Color32F::new(0.0, 0.0, 0.0, 0.0);
/// SHM formats advertised to capture clients.
const SHM_FORMATS: [wl_shm::Format; 4] = [
    wl_shm::Format::Argb8888,
    wl_shm::Format::Xrgb8888,
    wl_shm::Format::Abgr8888,
    wl_shm::Format::Xbgr8888,
];

/// Registers the image capture source and copy-capture Wayland globals.
pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, ExtOutputImageCaptureSourceManagerV1, _>(VERSION, ManagerData);
    display.create_global::<State, ExtForeignToplevelImageCaptureSourceManagerV1, _>(
        VERSION,
        ManagerData,
    );
    display.create_global::<State, ExtImageCopyCaptureManagerV1, _>(VERSION, ManagerData);
    wlr::init(display);
}

/// Global and manager user data.
pub(crate) struct ManagerData;

/// What an [`ExtImageCaptureSourceV1`] refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureTarget {
    Output(OutputId),
    Toplevel(WindowId),
    Cursor(CursorSessionId),
    Dead,
}

/// User data on [`ExtImageCaptureSourceV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct SourceData(pub(crate) CaptureTarget);

/// Monotonic capture session identifier. `SessionId(0)` is reserved for inert error resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SessionId(u64);

/// Monotonic pointer cursor session identifier. `CursorSessionId(0)` is inert.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CursorSessionId(u64);

/// User data on [`ExtImageCopyCaptureSessionV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct SessionData(SessionId);

/// User data on [`ExtImageCopyCaptureFrameV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameData {
    session: SessionId,
    frame_id: u64,
}

/// User data on [`ExtImageCopyCaptureCursorSessionV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CursorSessionData(CursorSessionId);

/// The protocol object a [`CaptureSession`] answers through.
enum SessionHandle {
    Ext(ExtImageCopyCaptureSessionV1),
    /// wlr-screencopy has no session object; each of its copies is a session with one frame.
    Wlr(wlr::StreamKey),
}

impl SessionHandle {
    fn is_alive(&self) -> bool {
        match self {
            Self::Ext(session) => session.is_alive(),
            Self::Wlr(_) => true,
        }
    }

    fn stopped(&self) {
        match self {
            Self::Ext(session) => session.stopped(),
            Self::Wlr(_) => {}
        }
    }
}

/// The protocol object a [`PendingFrame`] answers through.
enum FrameHandle {
    Ext(ExtImageCopyCaptureFrameV1),
    Wlr(wlr::Frame),
}

impl FrameHandle {
    fn is_alive(&self) -> bool {
        match self {
            Self::Ext(frame) => frame.is_alive(),
            Self::Wlr(frame) => frame.is_alive(),
        }
    }

    fn failed(&self, reason: FailureReason) {
        match self {
            Self::Ext(frame) => frame.failed(reason),
            Self::Wlr(frame) => frame.failed(),
        }
    }

    /// Reports a finished copy of `size` pixels, all of them damaged.
    fn ready(&self, now: Duration, size: (u32, u32)) {
        let secs = now.as_secs();
        let sec_hi = u32::try_from(secs >> 32).unwrap_or(0);
        let sec_lo = u32::try_from(secs & 0xffff_ffff).unwrap_or(0);
        let nsec = now.subsec_nanos();
        match self {
            Self::Ext(frame) => {
                frame.transform(wl_output::Transform::Normal);
                frame.damage(
                    0,
                    0,
                    i32::try_from(size.0).unwrap_or(i32::MAX),
                    i32::try_from(size.1).unwrap_or(i32::MAX),
                );
                frame.presentation_time(sec_hi, sec_lo, nsec);
                frame.ready();
            }
            Self::Wlr(frame) => frame.ready((sec_hi, sec_lo, nsec), size),
        }
    }
}

/// What became of a frame a client asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Pending,
    Delivered,
    Failed,
}

struct PendingFrame {
    id: u64,
    resource: FrameHandle,
    buffer: Option<WlBuffer>,
    damage: Vec<Rectangle<i32, BufferCoord>>,
    captured: bool,
    outcome: Outcome,
    /// Whether a capture was submitted for it.
    submitted: bool,
}

impl PendingFrame {
    fn is_done(&self) -> bool {
        self.outcome != Outcome::Pending
    }

    /// Ends a frame that isn't done yet.
    fn fail(&mut self, reason: FailureReason) {
        self.outcome = Outcome::Failed;
        self.resource.failed(reason);
    }
}

/// The part of an output a session captures and the orientation of its buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Crop {
    /// In the output's upright physical pixels.
    region: Rectangle<i32, Physical>,
    /// The output's scale, which `region` follows from.
    scale: crate::config::schema::Scale,
    /// The output's transform, which the buffer contents have applied as on the display.
    transform: Transform,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionLifecycle {
    Active { first_frame_sent: bool, dirty: bool },
    Stopped,
}

impl SessionLifecycle {
    fn is_stopped(self) -> bool {
        matches!(self, Self::Stopped)
    }

    fn is_ready(self) -> bool {
        matches!(
            self,
            Self::Active {
                first_frame_sent: false,
                ..
            } | Self::Active { dirty: true, .. }
        )
    }

    fn mark_dirty(&mut self) {
        if let Self::Active { dirty, .. } = self {
            *dirty = true;
        }
    }

    /// Notes that a capture of the current content started. Damage that arrives while it is in
    /// flight, such as locking the session, makes the next frame due.
    fn mark_captured(&mut self) {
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
const MAX_CACHED_DMABUFS: usize = 16;
/// Bounded in-flight queue depth for the off-thread SHM copy worker.
const SHM_WORKER_QUEUE_CAP: usize = 32;
/// Minimum interval between coalesced pointer-cursor session metadata flushes (250 Hz).
const CURSOR_META_FLUSH_INTERVAL: Duration = Duration::from_millis(4);

struct ShmJob {
    job_id: u64,
    session_id: SessionId,
    frame_id: u64,
    sync_fd: Option<OwnedFd>,
    /// Raw pointer into a persistently mapped `ReadbackBuffer` pinned in `CaptureState::pinned_shm`
    /// until the corresponding [`ShmJobResult`] returns to the main thread.
    src_ptr: usize,
    src_len: usize,
    src_fourcc: Fourcc,
    dst_buffer: WlBuffer,
    dst_format: wl_shm::Format,
    size: (u32, u32),
}

struct ShmJobResult {
    job_id: u64,
    session_id: SessionId,
    frame_id: u64,
    result: Result<(), String>,
}

/// Owns the persistently mapped readback buffer and surface guards for an in-flight SHM worker job
/// so they are never reused or dropped while the worker thread reads them.
struct PinnedShmReadback {
    size: (u32, u32),
    readback: ReadbackBuffer,
    offscreen: Option<OffscreenBuffer>,
    _guards: Vec<SurfaceBuffer>,
}

/// Dedicated background thread that waits for capture transfer sync-files and copies/converts
/// persistently mapped `HOST_CACHED` readback pixels into client `wl_shm` pools without touching
/// the compositor main thread.
struct ShmWorker {
    tx: Option<mpsc::SyncSender<ShmJob>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ShmWorker {
    fn spawn(done_tx: CalloopSender<ShmJobResult>) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<ShmJob>(SHM_WORKER_QUEUE_CAP);
        let handle = thread::Builder::new()
            .name(String::from("floaters-cap-shm"))
            .spawn(move || shm_worker_loop(&rx, &done_tx))
            .context("spawn SHM capture copy worker")?;
        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    fn submit(&self, job: ShmJob) -> Result<(), &'static str> {
        match &self.tx {
            Some(tx) => tx.try_send(job).map_err(|err| match err {
                mpsc::TrySendError::Full(_) => "SHM worker queue full",
                mpsc::TrySendError::Disconnected(_) => "SHM worker disconnected",
            }),
            None => Err("SHM worker stopped"),
        }
    }
}

impl Drop for ShmWorker {
    fn drop(&mut self) {
        // Close channel first so the worker exits its recv loop, then join before any pinned
        // `ReadbackBuffer` or `VulkanRenderer` drops.
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn shm_worker_loop(rx: &mpsc::Receiver<ShmJob>, done_tx: &CalloopSender<ShmJobResult>) {
    while let Ok(job) = rx.recv() {
        let result = run_shm_job(&job).map_err(|error| format!("{error:#}"));
        let _ = done_tx.send(ShmJobResult {
            job_id: job.job_id,
            session_id: job.session_id,
            frame_id: job.frame_id,
            result,
        });
    }
}

#[expect(
    unsafe_code,
    reason = "reads a pinned persistently-mapped ReadbackBuffer after its GPU sync-file signals"
)]
fn run_shm_job(job: &ShmJob) -> Result<()> {
    if let Some(fd) = &job.sync_fd {
        let timeout = rustix::event::Timespec {
            tv_sec: 2,
            tv_nsec: 0,
        };
        let mut fds = [rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN)];
        loop {
            match rustix::event::poll(&mut fds, Some(&timeout)) {
                Ok(0) => anyhow::bail!("timed out waiting for capture GPU transfer"),
                Ok(_) => {
                    if fds[0].revents().contains(rustix::event::PollFlags::IN) {
                        break;
                    }
                    anyhow::bail!("capture GPU transfer sync-file returned unexpected revents");
                }
                Err(rustix::io::Errno::INTR) => {}
                Err(err) => return Err(err).context("poll capture sync-file"),
            }
        }
    }
    let ptr = job.src_ptr as *const u8;
    anyhow::ensure!(!ptr.is_null(), "null readback pointer");
    // SAFETY: `CaptureState::pinned_shm` keeps the persistently mapped `ReadbackBuffer` alive and
    // unmutated until `ShmJobResult` returns to the main thread, and `ShmWorker::drop` joins this
    // thread before `pinned_shm` or `VulkanRenderer` can drop. GPU writes completed when `sync_fd`
    // signaled above.
    let pixels = unsafe { std::slice::from_raw_parts(ptr, job.src_len) };
    write_shm_pixels(
        &job.dst_buffer,
        job.src_fourcc,
        job.dst_format,
        job.size,
        pixels,
    )
}

enum InFlightCapture {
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
struct CaptureCache {
    offscreen: Option<((u32, u32), OffscreenBuffer)>,
    readback: Option<ReadbackBuffer>,
    /// Retained Vulkan DMA-BUF imports for client-owned capture buffers so repeated frames do not
    /// call `vkAllocateMemory`/`vkFreeMemory`.
    dmabufs: Vec<(WlBuffer, DmabufImage)>,
    /// Persistent backdrop blur cache for fallback output renders (e.g. overlay active).
    backdrops: blur::Backdrops,
}

impl CaptureCache {
    /// Whether it holds no buffers.
    fn is_empty(&self) -> bool {
        self.offscreen.is_none() && self.readback.is_none() && self.dmabufs.is_empty()
    }
}

struct CaptureSession {
    resource: SessionHandle,
    target: CaptureTarget,
    /// The target's [`State::capture_target_size`] that `buffer_size` follows from.
    target_size: (u32, u32),
    /// `None` captures the whole target upright.
    crop: Option<Crop>,
    paint_cursors: bool,
    lifecycle: SessionLifecycle,
    buffer_size: (u32, u32),
    min_interval: Duration,
    last_submitted: Option<Duration>,
    frame: Option<PendingFrame>,
    in_flight: Option<InFlightCapture>,
    cache: CaptureCache,
}

impl CaptureSession {
    /// A session for the whole `target`, whose first frame is due at once.
    fn new(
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

    fn next_due_at(&self) -> Option<Duration> {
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

struct ReadyCapture {
    session_id: SessionId,
    frame_id: u64,
    target: CaptureTarget,
    crop: Option<Crop>,
    paint_cursors: bool,
    size: (u32, u32),
    buffer: WlBuffer,
}

struct CursorSession {
    resource: ExtImageCopyCaptureCursorSessionV1,
    target: CaptureTarget,
    capture_session: Option<SessionId>,
    stopped: bool,
    entered: bool,
    position: Option<(i32, i32)>,
    hotspot: Option<(i32, i32)>,
}

/// All live image-copy-capture sessions and cursor sessions.
///
/// Field drop order invariant: `shm_worker` MUST remain declared before `pinned_shm` and
/// `sessions` so its `Drop` joins the worker thread before any persistently-mapped
/// `ReadbackBuffer` or `DmabufImage` is released.
#[derive(Default)]
pub(crate) struct CaptureState {
    shm_worker: Option<ShmWorker>,
    pinned_shm: HashMap<u64, PinnedShmReadback>,
    completed_shm: VecDeque<ShmJobResult>,
    next_id: u64,
    sessions: HashMap<SessionId, CaptureSession>,
    cursor_sessions: HashMap<CursorSessionId, CursorSession>,
    /// What successive wlr-screencopy copies share, for at most [`MAX_SESSIONS`] streams.
    wlr_streams: HashMap<wlr::StreamKey, wlr::Stream>,
    /// Client surface guards retained from stopped/destroyed in-flight captures until their GPU
    /// sync-file signals, so buffers are never released while Vulkan still reads them.
    retired_guards: Vec<(SyncPoint, Vec<SurfaceBuffer>)>,
    /// Set when a due capture was deferred for renderer submission headroom; cleared when any
    /// GPU fence signals so the event loop sleeps instead of busy-waiting.
    waiting_for_capacity: bool,
    /// Set when any watched GPU sync-file signals so `has_ready_work` avoids `poll()` syscalls
    /// on unrelated high-rate input wakeups.
    sync_signaled: bool,
    /// Deferred pointer-cursor session update flag (coalesces 2000-8000 Hz pointer motion).
    cursor_meta_dirty: bool,
    last_cursor_meta_flush: Option<Duration>,
    /// Cached renderer DMA-BUF constraints (queried once lazily).
    cached_constraints: Option<DmabufConstraints>,
}

impl CaptureState {
    fn alloc_id(&mut self) -> u64 {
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

    fn retire_in_flight(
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
    fn started(&mut self, session_id: SessionId, now: Duration, in_flight: InFlightCapture) {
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

fn stop_session(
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

/// Advertised DMA-BUF render node `dev_t` and `(fourcc, modifiers)` list.
struct DmabufConstraints {
    device: u64,
    formats: Vec<(u32, Vec<u64>)>,
}

fn dmabuf_constraints_for(renderer: &VulkanRenderer) -> Option<DmabufConstraints> {
    let device = renderer.render_device()?;
    let target_formats = <VulkanRenderer as Bind<Dmabuf>>::supported_formats(renderer)?;
    let sampled_formats = renderer.dmabuf_formats();
    let mut grouped: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
    for format in target_formats.iter() {
        // Advertise formats that are both importable via zwp_linux_dmabuf_v1 and renderable via
        // Bind<Dmabuf> so create_immed and capture binding both succeed.
        if !sampled_formats.contains(format) {
            continue;
        }
        let code = format.code as u32;
        let modifier = u64::from(format.modifier);
        let entry = grouped.entry(code).or_default();
        if !entry.contains(&modifier) {
            entry.push(modifier);
        }
    }
    if grouped.is_empty() {
        return None;
    }
    Some(DmabufConstraints {
        device,
        formats: grouped.into_iter().collect(),
    })
}

fn send_constraints(
    session: &ExtImageCopyCaptureSessionV1,
    size: (u32, u32),
    dmabuf: Option<&DmabufConstraints>,
) {
    session.buffer_size(size.0, size.1);
    for format in SHM_FORMATS {
        session.shm_format(format);
    }
    if let Some(dmabuf) = dmabuf {
        session.dmabuf_device(dmabuf.device.to_ne_bytes().to_vec());
        for (fourcc, modifiers) in &dmabuf.formats {
            let mut bytes = Vec::with_capacity(modifiers.len().saturating_mul(8));
            for modifier in modifiers {
                bytes.extend_from_slice(&modifier.to_ne_bytes());
            }
            session.dmabuf_format(*fourcc, bytes);
        }
    }
    session.done();
}

impl State {
    fn active_renderer(&self) -> Option<&VulkanRenderer> {
        self.backend
            .as_ref()
            .map(|backend| &backend.renderer)
            .or_else(|| self.headless.as_ref().map(|backend| &backend.renderer))
            .or_else(|| self.nested.as_ref().map(|backend| &backend.renderer))
    }

    /// Resolves a Wayland [`Output`] to the compositor's [`OutputId`].
    pub(crate) fn output_id_for_output(&self, output: &Output) -> Option<OutputId> {
        if let Some(backend) = &self.backend {
            return backend
                .outputs
                .iter()
                .find(|native| &native.output == output)
                .map(|native| native.id);
        }
        if let Some(headless) = &self.headless {
            return headless
                .outputs
                .iter()
                .find(|headless| headless.enabled() && &headless.output == output)
                .map(|headless| headless.id);
        }
        if let Some(nested) = &self.nested {
            return (&nested.output == output).then_some(nested.id);
        }
        #[cfg(test)]
        if let Some((id, _, test_output)) = &self.test_layer_output
            && test_output == output
        {
            return Some(*id);
        }
        None
    }

    fn capture_min_interval(&self, target: CaptureTarget) -> Duration {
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

    fn output_effects_suspended(&self, output_id: OutputId) -> bool {
        self.backend.as_ref().is_some_and(|backend| {
            backend
                .outputs
                .iter()
                .find(|output| output.id == output_id)
                .is_some_and(|output| output.effects.suspended())
        })
    }

    fn ensure_shm_worker(&mut self) -> Result<()> {
        if self.capture.shm_worker.is_some() {
            return Ok(());
        }
        let (done_tx, done_rx): (CalloopSender<ShmJobResult>, Channel<ShmJobResult>) =
            calloop_channel::channel();
        self.handle
            .insert_source(done_rx, |event, (), state| {
                if let ChannelEvent::Msg(result) = event {
                    state.capture.completed_shm.push_back(result);
                }
            })
            .map_err(|error| error.error)
            .context("register SHM capture completion channel")?;
        self.capture.shm_worker = Some(ShmWorker::spawn(done_tx)?);
        Ok(())
    }

    fn ensure_dmabuf_constraints(&mut self) {
        if self.capture.cached_constraints.is_none() {
            self.capture.cached_constraints =
                self.active_renderer().and_then(dmabuf_constraints_for);
        }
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

    fn cursor_overlaps_output(&self, output_id: OutputId) -> bool {
        if matches!(self.cursor, CursorImageStatus::Hidden) {
            return false;
        }
        let Some(bounds) = self.policy.output_bounds(output_id) else {
            return false;
        };
        let pointer = self.pointer_location.to_i32_round::<i32>();
        let (cursor_size, hotspot) = self.current_cursor_size_and_hotspot();
        let cursor_rect: Rectangle<i32, Logical> = Rectangle::new(
            (
                pointer.x.saturating_sub(hotspot.0),
                pointer.y.saturating_sub(hotspot.1),
            )
                .into(),
            (
                i32::try_from(cursor_size.0).unwrap_or(i32::MAX),
                i32::try_from(cursor_size.1).unwrap_or(i32::MAX),
            )
                .into(),
        );
        let output_rect: Rectangle<i32, Logical> = Rectangle::new(
            (bounds.x(), bounds.y()).into(),
            (
                i32::try_from(bounds.width()).unwrap_or(i32::MAX),
                i32::try_from(bounds.height()).unwrap_or(i32::MAX),
            )
                .into(),
        );
        output_rect.overlaps(cursor_rect)
    }

    fn capture_target_size(&self, target: CaptureTarget) -> Option<(u32, u32)> {
        match target {
            CaptureTarget::Output(id) => {
                let size =
                    self.output_capture_placement(id)?
                        .rect(Rectangle::<i32, Physical>::from_size(
                            (
                                i32::try_from(self.policy.output_bounds(id)?.width()).ok()?,
                                i32::try_from(self.policy.output_bounds(id)?.height()).ok()?,
                            )
                                .into(),
                        ));
                Some((
                    u32::try_from(size.size.w).ok()?,
                    u32::try_from(size.size.h).ok()?,
                ))
            }
            CaptureTarget::Toplevel(id) => {
                if !self.windows.contains_key(&id) {
                    return None;
                }
                let geometry = self.policy.window(id)?.geometry();
                Some((geometry.width(), geometry.height()))
            }
            CaptureTarget::Cursor(cursor_id) => {
                let cursor = self.capture.cursor_sessions.get(&cursor_id)?;
                if cursor.stopped {
                    return None;
                }
                Some(self.current_cursor_size_and_hotspot().0)
            }
            CaptureTarget::Dead => None,
        }
    }

    fn current_cursor_size_and_hotspot(&self) -> ((u32, u32), (i32, i32)) {
        match &self.cursor {
            CursorImageStatus::Surface(surface) => {
                let bbox = smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0));
                let hotspot = crate::cursor::hotspot(surface);
                let width = u32::try_from(bbox.size.w).unwrap_or(0).max(1);
                let height = u32::try_from(bbox.size.h).unwrap_or(0).max(1);
                ((width, height), (hotspot.x, hotspot.y))
            }
            CursorImageStatus::Named(_) => self.cursor_theme.current_size_and_hotspot(),
            CursorImageStatus::Hidden => ((1, 1), (0, 0)),
        }
    }

    /// Marks cursor capture sessions dirty after pointer motion or cursor image changes.
    ///
    /// Pure pointer motion (`!image_changed`) only sets a coalescing flag so 2000-8000 Hz mouse
    /// input performs zero allocations and zero Wayland writes; [`Self::flush_capture_cursor_meta`]
    /// flushes updates at most every [`CURSOR_META_FLUSH_INTERVAL`].
    pub(crate) fn sync_capture_cursors(&mut self, image_changed: bool) {
        self.capture.mark_cursor_dirty(image_changed);
        if self.capture.cursor_sessions.is_empty() {
            return;
        }
        self.capture.cursor_meta_dirty = true;
        if image_changed {
            let now = Duration::from_micros(self.clock.now().as_micros());
            self.flush_capture_cursor_meta(now, true);
            self.refresh_capture_constraints();
        }
    }

    fn flush_capture_cursor_meta(&mut self, now: Duration, force: bool) -> bool {
        if (!self.capture.cursor_meta_dirty && !force) || self.capture.cursor_sessions.is_empty() {
            return false;
        }
        if !force
            && self
                .capture
                .last_cursor_meta_flush
                .is_some_and(|last| now.saturating_sub(last) < CURSOR_META_FLUSH_INTERVAL)
        {
            return false;
        }
        self.capture.cursor_meta_dirty = false;
        self.capture.last_cursor_meta_flush = Some(now);
        let pointer = self.pointer_location.to_i32_round::<i32>();
        // A locked session doesn't tell captures where the pointer is.
        let cursor_visible = !self.is_locked() && !matches!(self.cursor, CursorImageStatus::Hidden);
        let (cursor_size, hotspot) = self.current_cursor_size_and_hotspot();
        let cursor_rect: Rectangle<i32, Logical> = Rectangle::new(
            (
                pointer.x.saturating_sub(hotspot.0),
                pointer.y.saturating_sub(hotspot.1),
            )
                .into(),
            (
                i32::try_from(cursor_size.0).unwrap_or(i32::MAX),
                i32::try_from(cursor_size.1).unwrap_or(i32::MAX),
            )
                .into(),
        );
        let policy = &self.policy;
        let windows = &self.windows;
        for cursor in self.capture.cursor_sessions.values_mut() {
            if cursor.stopped {
                continue;
            }
            let bounds = match cursor.target {
                CaptureTarget::Output(id) => policy.output_bounds(id),
                CaptureTarget::Toplevel(id) => windows
                    .contains_key(&id)
                    .then(|| policy.window(id).map(floaters_core::Window::geometry))
                    .flatten(),
                CaptureTarget::Cursor(_) | CaptureTarget::Dead => None,
            };
            let Some(bounds) = bounds else {
                continue;
            };
            let target_rect: Rectangle<i32, Logical> = Rectangle::new(
                (bounds.x(), bounds.y()).into(),
                (
                    i32::try_from(bounds.width()).unwrap_or(i32::MAX),
                    i32::try_from(bounds.height()).unwrap_or(i32::MAX),
                )
                    .into(),
            );
            let inside = cursor_visible && target_rect.overlaps(cursor_rect);
            let local_pos = (
                pointer.x.saturating_sub(bounds.x()),
                pointer.y.saturating_sub(bounds.y()),
            );
            if inside {
                if !cursor.entered {
                    cursor.entered = true;
                    cursor.position = None;
                    cursor.hotspot = None;
                    cursor.resource.enter();
                }
                if cursor.position != Some(local_pos) {
                    cursor.position = Some(local_pos);
                    cursor.resource.position(local_pos.0, local_pos.1);
                }
                if cursor.hotspot != Some(hotspot) {
                    cursor.hotspot = Some(hotspot);
                    cursor.resource.hotspot(hotspot.0, hotspot.1);
                }
            } else if cursor.entered {
                cursor.entered = false;
                cursor.position = None;
                cursor.hotspot = None;
                cursor.resource.leave();
            }
        }
        true
    }

    /// Re-sends constraints to sessions whose target size changed, and stops sessions whose
    /// target no longer exists. Performs zero allocations in the common unchanged case.
    pub(crate) fn refresh_capture_constraints(&mut self) {
        if self.capture.sessions.is_empty() {
            return;
        }
        let mut needs_update = false;
        for session in self.capture.sessions.values() {
            if session.lifecycle.is_stopped() {
                continue;
            }
            let min_interval = self.capture_min_interval(session.target);
            if self.capture_target_size(session.target) != Some(session.target_size)
                || min_interval != session.min_interval
                || !self.crop_is_current(session)
            {
                needs_update = true;
                break;
            }
        }
        if !needs_update {
            return;
        }
        self.ensure_dmabuf_constraints();
        let ids: Vec<SessionId> = self.capture.sessions.keys().copied().collect();
        for id in ids {
            let Some((target, old_size, renegotiates, current, stopped)) =
                self.capture.sessions.get(&id).map(|session| {
                    (
                        session.target,
                        session.target_size,
                        matches!(session.resource, SessionHandle::Ext(_)),
                        self.crop_is_current(session),
                        session.lifecycle.is_stopped(),
                    )
                })
            else {
                continue;
            };
            if stopped {
                continue;
            }
            let min_interval = self.capture_min_interval(target);
            let new_size = self
                .capture_target_size(target)
                .filter(|size| current && (renegotiates || *size == old_size));
            match new_size {
                None => {
                    if let Some(session) = self.capture.sessions.get_mut(&id) {
                        stop_session(session, &mut self.capture.retired_guards);
                    }
                }
                Some(new_size) if new_size != old_size => {
                    let constraints = self.capture.cached_constraints.as_ref();
                    if let Some(session) = self.capture.sessions.get_mut(&id) {
                        session.target_size = new_size;
                        session.buffer_size = new_size;
                        session.min_interval = min_interval;
                        session.cache.dmabufs.clear();
                        session.lifecycle.mark_dirty();
                        if let SessionHandle::Ext(resource) = &session.resource {
                            send_constraints(resource, new_size, constraints);
                        }
                    }
                }
                Some(_) => {
                    if let Some(session) = self.capture.sessions.get_mut(&id) {
                        session.min_interval = min_interval;
                    }
                }
            }
        }
    }

    fn buffer_matches_constraints(
        &mut self,
        session_id: SessionId,
        buffer: &WlBuffer,
        expected: (u32, u32),
    ) -> Result<CaptureBufferKind, ()> {
        if let Some(session) = self.capture.sessions.get(&session_id)
            && let Some((_, cached)) = session
                .cache
                .dmabufs
                .iter()
                .find(|(buf, img)| buf == buffer && img.size() == expected)
        {
            return Ok(CaptureBufferKind::CachedDmabuf(cached.clone()));
        }
        if let Ok(dmabuf) = get_dmabuf(buffer) {
            let size = dmabuf.size();
            let matches_size = u32::try_from(size.w).ok() == Some(expected.0)
                && u32::try_from(size.h).ok() == Some(expected.1);
            if !matches_size {
                return Err(());
            }
            let supported = self
                .active_renderer()
                .is_some_and(|renderer| renderer.supports_dmabuf_target(dmabuf.format()));
            if !supported {
                return Err(());
            }
            return Ok(CaptureBufferKind::Dmabuf(dmabuf.clone()));
        }
        let shm = with_buffer_contents(buffer, |_, len, spec| {
            validate_shm_buffer(spec, len, expected).then_some(spec.format)
        });
        match shm {
            Ok(Some(format)) => Ok(CaptureBufferKind::Shm(format)),
            _ => Err(()),
        }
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

    fn session_crop(&self, session_id: SessionId) -> Option<Crop> {
        self.capture.sessions.get(&session_id)?.crop
    }

    /// How a capture of the output `id` maps the scene: at the output's scale, with the
    /// desktop area's corner at the frame's corner.
    fn output_capture_placement(&self, id: OutputId) -> Option<ScenePlacement> {
        let bounds = self.policy.output_bounds(id)?;
        Some(ScenePlacement {
            origin: (bounds.x(), bounds.y()),
            scale: self.output_scale(id),
            offset: (0, 0),
        })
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

    #[expect(
        clippy::too_many_arguments,
        reason = "Assembles an off-thread SHM job together with its pinned host readback ownership"
    )]
    fn build_shm_worker_capture(
        &mut self,
        session_id: SessionId,
        frame_id: u64,
        size: (u32, u32),
        buffer: &WlBuffer,
        src_fourcc: Fourcc,
        dst_format: wl_shm::Format,
        copy_sync: &SyncPoint,
        byte_len: usize,
        readback: ReadbackBuffer,
        offscreen: Option<OffscreenBuffer>,
        guards: Vec<SurfaceBuffer>,
    ) -> Result<StartedCapture> {
        let (ptr, cap) = readback
            .mapped_ptr()
            .context("readback buffer is not persistently mapped")?;
        anyhow::ensure!(byte_len <= cap, "readback byte_len exceeds mapped capacity");
        let sync_fd = if copy_sync.is_reached() {
            None
        } else {
            Some(
                copy_sync
                    .export()
                    .context("SHM capture sync-file export unavailable")?,
            )
        };
        let job_id = self.capture.alloc_id();
        let job = Box::new(ShmJob {
            job_id,
            session_id,
            frame_id,
            sync_fd,
            src_ptr: ptr as usize,
            src_len: byte_len,
            src_fourcc,
            dst_buffer: buffer.clone(),
            dst_format,
            size,
        });
        let pinned = PinnedShmReadback {
            size,
            readback,
            offscreen,
            _guards: guards,
        };
        Ok(StartedCapture::Shm {
            in_flight: InFlightCapture::ShmWorker { job_id },
            job,
            pinned,
        })
    }

    fn capture_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        session_id: SessionId,
        target: CaptureTarget,
        paint_cursors: bool,
        effects_suspended: bool,
        physical: Size<i32, Physical>,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        if self.is_locked() {
            // Neither the desktop nor the lock screen leaves a locked session. Captures go on
            // with a blank picture and show real frames again once the session is unlocked.
            let blank = match target {
                CaptureTarget::Cursor(_) => TRANSPARENT_CLEAR,
                CaptureTarget::Output(_) | CaptureTarget::Toplevel(_) => LOCKED_CLEAR,
                CaptureTarget::Dead => anyhow::bail!("capture source is no longer available"),
            };
            return Ok((Vec::new(), Vec::new(), blank));
        }
        match target {
            CaptureTarget::Output(output_id) => self.output_capture_elements(
                renderer,
                session_id,
                output_id,
                paint_cursors,
                effects_suspended,
                physical,
            ),
            CaptureTarget::Toplevel(window_id) => {
                self.toplevel_capture_elements(renderer, window_id, paint_cursors)
            }
            CaptureTarget::Cursor(_) => self.cursor_capture_elements(renderer),
            CaptureTarget::Dead => anyhow::bail!("capture source is no longer available"),
        }
    }

    fn output_capture_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        session_id: SessionId,
        output_id: OutputId,
        paint_cursors: bool,
        effects_suspended: bool,
        physical: Size<i32, Physical>,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        let bounds = self
            .policy
            .output_bounds(output_id)
            .context("capture output has no bounds")?;
        let mut placement = self
            .output_capture_placement(output_id)
            .context("capture output has no bounds")?;
        if let Some(crop) = self.session_crop(session_id) {
            placement.offset = (-crop.region.loc.x, -crop.region.loc.y);
        }
        if self.secure.is_active() {
            // Never expose the security prompt in a screencast; show the blurred desktop
            // backdrop alone without the prompt surface.
            let mut elements = Vec::new();
            if let Some(mut secure) = self.secure.scene() {
                elements.push(secure.backdrop(
                    output_id,
                    (
                        i32::try_from(bounds.width()).unwrap_or(i32::MAX),
                        i32::try_from(bounds.height()).unwrap_or(i32::MAX),
                    ),
                ));
            }
            return Ok((
                crate::scene::scaled::wrap(elements, placement),
                Vec::new(),
                DESKTOP_CLEAR,
            ));
        }
        let caption_hover = self.caption_hover();
        let layer_blur: &crate::config::schema::LayerBlur = self
            .config
            .as_ref()
            .map_or(&*crate::config::schema::DEFAULT_LAYER_BLUR, |config| {
                &config.active().layer_blur
            });
        let mut backdrops = self
            .capture
            .sessions
            .get_mut(&session_id)
            .map(|session| std::mem::take(&mut session.cache.backdrops))
            .unwrap_or_default();
        let mut scene = Scene {
            policy: &self.policy,
            animations: &self.animations,
            switcher: &mut self.switcher,
            recovery_prompt: self.recovery_prompt.as_mut(),
            confirm: self.confirm.as_mut(),
            title_font: self.title_font.as_ref(),
            caption_hover,
            layers: &self.layers,
            layer_blur,
            effects_suspended,
            preview: &mut self.preview,
            windows: &mut self.windows,
            has_popups: !self.tracked_popups.is_empty(),
            x11_popups: &self.xwayland.popups,
            cursor: &self.cursor,
            cursor_theme: &mut self.cursor_theme,
            drag_icon: self.drag_icon.as_ref(),
            pointer_location: self.pointer_location,
            stylus: &mut self.stylus,
            overlay: None,
            lock: None,
            secure: None,
            screenshot: None,
        };
        backdrops.place(placement);
        let result = scene.desktop_elements(
            renderer,
            output_id,
            placement,
            &mut backdrops,
            paint_cursors,
        );
        let elements_result = result.map(|(desktop, _surfaces, guards)| {
            let desktop = crate::scene::scaled::wrap(desktop, placement);
            let elements = backdrops.finish(
                desktop,
                blur::BackdropMode::FullDamage,
                Some(Rectangle::from_size(physical)),
            );
            (elements, guards, DESKTOP_CLEAR)
        });
        if let Some(session) = self.capture.sessions.get_mut(&session_id) {
            session.cache.backdrops = backdrops;
        }
        elements_result
    }

    fn toplevel_capture_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        window_id: WindowId,
        paint_cursors: bool,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        let window = self
            .policy
            .window(window_id)
            .context("capture toplevel missing from policy")?;
        let rect = window.geometry();
        let focused = self.policy.focused() == Some(window_id);
        let caption_hover = self
            .caption_hover()
            .filter(|(id, _)| *id == window_id)
            .map(|(_, action)| action);
        let managed = self
            .windows
            .get_mut(&window_id)
            .context("capture toplevel missing")?;
        let snapshot = crate::scene::window_snapshot(
            renderer,
            managed,
            window,
            Some(rect),
            focused,
            caption_hover,
            false,
        );
        let mut elements = Vec::new();
        let mut guards = snapshot.buffers;
        if paint_cursors {
            let (cursor_elems, cursor_guards) = crate::scene::cursor_elements(
                renderer,
                &self.cursor,
                &mut self.cursor_theme,
                self.pointer_location,
                crate::outputs::layout::ScenePlacement::unscaled((rect.x(), rect.y())),
            )?;
            elements.extend(cursor_elems);
            guards.extend(cursor_guards);
        }
        let target_rect = Rect::new(0, 0, rect.width(), rect.height())
            .context("invalid toplevel capture bounds")?;
        for element in &snapshot.elements {
            elements.push(
                crate::animation::MotionElement::new(
                    std::rc::Rc::clone(element),
                    rect,
                    target_rect.into(),
                    (0, 0),
                )
                .into(),
            );
        }
        Ok((elements, guards, TRANSPARENT_CLEAR))
    }

    fn cursor_capture_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        let (_, hotspot) = self.current_cursor_size_and_hotspot();
        // Place pointer at hotspot so cursor's top-left aligns with (0, 0).
        let location = Point::<f64, Logical>::from((f64::from(hotspot.0), f64::from(hotspot.1)));
        let (elements, guards) = crate::scene::cursor_elements(
            renderer,
            &self.cursor,
            &mut self.cursor_theme,
            location,
            crate::outputs::layout::ScenePlacement::unscaled((0, 0)),
        )?;
        Ok((elements, guards, TRANSPARENT_CLEAR))
    }
}

fn complete_frame(session: &CaptureSession, now: Duration, size: (u32, u32)) {
    let Some(frame) = &session.frame else {
        return;
    };
    frame.resource.ready(now, size);
}

enum CaptureBufferKind {
    Dmabuf(Dmabuf),
    CachedDmabuf(DmabufImage),
    Shm(wl_shm::Format),
}

enum StartedCapture {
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

fn validate_shm_buffer(spec: BufferData, pool_len: usize, expected: (u32, u32)) -> bool {
    if !SHM_FORMATS.contains(&spec.format) {
        return false;
    }
    let (Ok(w), Ok(h), Ok(stride), Ok(offset)) = (
        u32::try_from(spec.width),
        u32::try_from(spec.height),
        usize::try_from(spec.stride),
        usize::try_from(spec.offset),
    ) else {
        return false;
    };
    if (w, h) != expected {
        return false;
    }
    let Some(row_bytes) = usize::try_from(w).ok().and_then(|w| w.checked_mul(4)) else {
        return false;
    };
    if stride < row_bytes {
        return false;
    }
    let Some(height_usize) = usize::try_from(h).ok() else {
        return false;
    };
    let Some(required) = height_usize
        .checked_sub(1)
        .and_then(|rows| rows.checked_mul(stride))
        .and_then(|bytes| bytes.checked_add(row_bytes))
        .and_then(|bytes| bytes.checked_add(offset))
    else {
        return false;
    };
    required <= pool_len
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PixelOrder {
    Bgra,
    Rgba,
}

fn src_pixel_order(fourcc: Fourcc) -> Result<PixelOrder> {
    match fourcc {
        Fourcc::Argb8888 | Fourcc::Xrgb8888 => Ok(PixelOrder::Bgra),
        Fourcc::Abgr8888 | Fourcc::Xbgr8888 => Ok(PixelOrder::Rgba),
        other => anyhow::bail!("unsupported readback source fourcc {other:?}"),
    }
}

fn dst_pixel_layout(format: wl_shm::Format) -> Result<(PixelOrder, bool)> {
    match format {
        wl_shm::Format::Argb8888 => Ok((PixelOrder::Bgra, false)),
        wl_shm::Format::Xrgb8888 => Ok((PixelOrder::Bgra, true)),
        wl_shm::Format::Abgr8888 => Ok((PixelOrder::Rgba, false)),
        wl_shm::Format::Xbgr8888 => Ok((PixelOrder::Rgba, true)),
        other => anyhow::bail!("unsupported SHM format {other:?}"),
    }
}

/// Copies tightly packed 32-bit `src_bytes` into `buffer` on the background worker thread,
/// converting channels as needed for `dst_format`.
#[expect(
    unsafe_code,
    reason = "wl_shm pools expose raw pointers because clients can mutate shared memory concurrently"
)]
fn write_shm_pixels(
    buffer: &WlBuffer,
    src_fourcc: Fourcc,
    dst_format: wl_shm::Format,
    size: (u32, u32),
    src_bytes: &[u8],
) -> Result<()> {
    let width = usize::try_from(size.0).context("width")?;
    let height = usize::try_from(size.1).context("height")?;
    let row_bytes = width.checked_mul(4).context("row bytes overflow")?;
    let expected_len = row_bytes
        .checked_mul(height)
        .context("image bytes overflow")?;
    anyhow::ensure!(src_bytes.len() >= expected_len, "readback buffer too small");
    let src_order = src_pixel_order(src_fourcc)?;
    let (dst_order, force_opaque) = dst_pixel_layout(dst_format)?;
    let same_order = src_order == dst_order;
    let passthrough =
        same_order && (!force_opaque || matches!(src_fourcc, Fourcc::Xrgb8888 | Fourcc::Xbgr8888));
    let copy_result = with_buffer_contents_mut(buffer, |ptr, pool_len, spec| -> Result<()> {
        anyhow::ensure!(
            validate_shm_buffer(spec, pool_len, size),
            "SHM buffer geometry no longer matches constraints"
        );
        let offset = usize::try_from(spec.offset).context("offset")?;
        let stride = usize::try_from(spec.stride).context("stride")?;
        if passthrough && stride == row_bytes {
            // SAFETY: `validate_shm_buffer` verified `offset + expected_len <= pool_len` inside
            // Smithay's SIGBUS-guarded `with_buffer_contents_mut` callback.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src_bytes.as_ptr(),
                    ptr.wrapping_add(offset),
                    expected_len,
                );
            }
        } else {
            // L1-resident scratch keeps SIMD auto-vectorization hot without heap allocation.
            const CHUNK_PIXELS: usize = 1024;
            let mut scratch = [0u32; CHUNK_PIXELS];
            for y in 0..height {
                let src_start = y * row_bytes;
                let src = &src_bytes[src_start..src_start + row_bytes];
                let dst_row = ptr.wrapping_add(offset + y * stride);
                if passthrough {
                    // SAFETY: `validate_shm_buffer` verified every row stays within `pool_len`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(src.as_ptr(), dst_row, row_bytes);
                    }
                    continue;
                }
                let src_pixels = src.as_chunks::<4>().0;
                let mut x = 0usize;
                for chunk in src_pixels.chunks(CHUNK_PIXELS) {
                    let dst_chunk = &mut scratch[..chunk.len()];
                    if same_order {
                        // Fast vectorizable alpha-set (`Xrgb8888`/`Xbgr8888` from `Argb8888`/`Abgr8888`).
                        for (dst, px) in dst_chunk.iter_mut().zip(chunk) {
                            *dst = u32::from_ne_bytes(*px) | 0xff00_0000;
                        }
                    } else if force_opaque {
                        for (dst, px) in dst_chunk.iter_mut().zip(chunk) {
                            *dst = u32::from_ne_bytes([px[2], px[1], px[0], 255]);
                        }
                    } else {
                        for (dst, px) in dst_chunk.iter_mut().zip(chunk) {
                            *dst = u32::from_ne_bytes([px[2], px[1], px[0], px[3]]);
                        }
                    }
                    let byte_count = chunk.len() * 4;
                    // SAFETY: `x + chunk.len() <= width` and `dst_row` has `row_bytes` valid bytes.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            dst_chunk.as_ptr().cast::<u8>(),
                            dst_row.wrapping_add(x * 4),
                            byte_count,
                        );
                    }
                    x += chunk.len();
                }
            }
        }
        Ok(())
    });
    match copy_result {
        Ok(inner) => inner,
        Err(error) => anyhow::bail!("access SHM buffer: {error:?}"),
    }
}

// --- Wayland protocol dispatch implementations ---

impl GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtOutputImageCaptureSourceManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &ExtOutputImageCaptureSourceManagerV1,
        request: ext_output_image_capture_source_manager_v1::Request,
        _data: &ManagerData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_output_image_capture_source_manager_v1::Request::CreateSource {
            source,
            output,
        } = request
        {
            let target = Output::from_resource(&output)
                .and_then(|output| state.output_id_for_output(&output))
                .map_or(CaptureTarget::Dead, CaptureTarget::Output);
            data_init.init(source, SourceData(target));
        }
    }
}

impl GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtForeignToplevelImageCaptureSourceManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &ExtForeignToplevelImageCaptureSourceManagerV1,
        request: ext_foreign_toplevel_image_capture_source_manager_v1::Request,
        _data: &ManagerData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_foreign_toplevel_image_capture_source_manager_v1::Request::CreateSource {
            source,
            toplevel_handle,
        } = request
        {
            let target = ForeignToplevelHandle::from_resource(&toplevel_handle)
                .filter(|handle| !handle.is_closed())
                .and_then(|handle| handle.user_data().get::<WindowId>().copied())
                .filter(|id| state.windows.contains_key(id))
                .map_or(CaptureTarget::Dead, CaptureTarget::Toplevel);
            data_init.init(source, SourceData(target));
        }
    }
}

impl Dispatch<ExtImageCaptureSourceV1, SourceData> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ExtImageCaptureSourceV1,
        _request: ext_image_capture_source_v1::Request,
        _data: &SourceData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl GlobalDispatch<ExtImageCopyCaptureManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtImageCopyCaptureManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        manager: &ExtImageCopyCaptureManagerV1,
        request: ext_image_copy_capture_manager_v1::Request,
        _data: &ManagerData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_image_copy_capture_manager_v1::Request::CreateSession {
                session,
                source,
                options,
            } => {
                let paint_cursors = match options {
                    WEnum::Value(opts)
                        if (opts.bits() & !CaptureOptions::PaintCursors.bits()) == 0 =>
                    {
                        opts.contains(CaptureOptions::PaintCursors)
                    }
                    _ => {
                        data_init.init(session, SessionData(SessionId(0)));
                        manager.post_error(
                            ext_image_copy_capture_manager_v1::Error::InvalidOption,
                            "invalid capture session option bits",
                        );
                        return;
                    }
                };
                let target = source
                    .data::<SourceData>()
                    .map_or(CaptureTarget::Dead, |data| data.0);
                let target_size = state.capture_target_size(target);
                if state.capture.sessions.len() >= MAX_SESSIONS || target_size.is_none() {
                    let resource = data_init.init(session, SessionData(SessionId(0)));
                    resource.stopped();
                    return;
                }
                let size = target_size.expect("checked Some");
                let id = SessionId(state.capture.alloc_id());
                let resource = data_init.init(session, SessionData(id));
                state.ensure_dmabuf_constraints();
                send_constraints(&resource, size, state.capture.cached_constraints.as_ref());
                let min_interval = state.capture_min_interval(target);
                state.capture.sessions.insert(
                    id,
                    CaptureSession::new(
                        SessionHandle::Ext(resource),
                        target,
                        paint_cursors,
                        size,
                        min_interval,
                    ),
                );
            }
            ext_image_copy_capture_manager_v1::Request::CreatePointerCursorSession {
                session,
                source,
                pointer: _,
            } => {
                let target = source
                    .data::<SourceData>()
                    .map_or(CaptureTarget::Dead, |data| data.0);
                let alive = state.capture_target_size(target).is_some();
                if state.capture.cursor_sessions.len() >= MAX_SESSIONS || !alive {
                    data_init.init(session, CursorSessionData(CursorSessionId(0)));
                    return;
                }
                let id = CursorSessionId(state.capture.alloc_id());
                let resource = data_init.init(session, CursorSessionData(id));
                state.capture.cursor_sessions.insert(
                    id,
                    CursorSession {
                        resource,
                        target,
                        capture_session: None,
                        stopped: false,
                        entered: false,
                        position: None,
                        hotspot: None,
                    },
                );
                let now = Duration::from_micros(state.clock.now().as_micros());
                state.flush_capture_cursor_meta(now, true);
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, CursorSessionData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        cursor_resource: &ExtImageCopyCaptureCursorSessionV1,
        request: ext_image_copy_capture_cursor_session_v1::Request,
        data: &CursorSessionData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_image_copy_capture_cursor_session_v1::Request::GetCaptureSession { session } =
            request
        {
            let Some(cursor) = state.capture.cursor_sessions.get(&data.0) else {
                let resource = data_init.init(session, SessionData(SessionId(0)));
                resource.stopped();
                return;
            };
            if cursor.capture_session.is_some() {
                data_init.init(session, SessionData(SessionId(0)));
                cursor_resource.post_error(
                    ext_image_copy_capture_cursor_session_v1::Error::DuplicateSession,
                    "get_capture_session already called on this cursor session",
                );
                return;
            }
            if cursor.stopped || state.capture.sessions.len() >= MAX_SESSIONS {
                let resource = data_init.init(session, SessionData(SessionId(0)));
                resource.stopped();
                return;
            }
            let size = state.current_cursor_size_and_hotspot().0;
            let session_id = SessionId(state.capture.alloc_id());
            let resource = data_init.init(session, SessionData(session_id));
            state.ensure_dmabuf_constraints();
            send_constraints(&resource, size, state.capture.cached_constraints.as_ref());
            if let Some(cursor) = state.capture.cursor_sessions.get_mut(&data.0) {
                cursor.capture_session = Some(session_id);
            }
            state.capture.sessions.insert(
                session_id,
                CaptureSession::new(
                    SessionHandle::Ext(resource),
                    CaptureTarget::Cursor(data.0),
                    false,
                    size,
                    Duration::ZERO,
                ),
            );
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ExtImageCopyCaptureCursorSessionV1,
        data: &CursorSessionData,
    ) {
        if let Some(cursor) = state.capture.cursor_sessions.remove(&data.0)
            && let Some(session_id) = cursor.capture_session
            && let Some(session) = state.capture.sessions.get_mut(&session_id)
        {
            stop_session(session, &mut state.capture.retired_guards);
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, SessionData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        session_resource: &ExtImageCopyCaptureSessionV1,
        request: ext_image_copy_capture_session_v1::Request,
        data: &SessionData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_image_copy_capture_session_v1::Request::CreateFrame { frame } = request {
            let Some(session) = state.capture.sessions.get(&data.0) else {
                // Inert / already-stopped session: create an inert frame that will fail on capture.
                data_init.init(
                    frame,
                    FrameData {
                        session: SessionId(0),
                        frame_id: 0,
                    },
                );
                return;
            };
            if session.frame.is_some() {
                data_init.init(
                    frame,
                    FrameData {
                        session: SessionId(0),
                        frame_id: 0,
                    },
                );
                session_resource.post_error(
                    ext_image_copy_capture_session_v1::Error::DuplicateFrame,
                    "previous frame object must be destroyed before creating another",
                );
                return;
            }
            let frame_id = state.capture.alloc_id();
            let resource = data_init.init(
                frame,
                FrameData {
                    session: data.0,
                    frame_id,
                },
            );
            if let Some(session) = state.capture.sessions.get_mut(&data.0) {
                session.frame = Some(PendingFrame {
                    id: frame_id,
                    resource: FrameHandle::Ext(resource),
                    buffer: None,
                    damage: Vec::new(),
                    captured: false,
                    outcome: Outcome::Pending,
                    submitted: false,
                });
            }
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ExtImageCopyCaptureSessionV1,
        data: &SessionData,
    ) {
        if let Some(mut session) = state.capture.sessions.remove(&data.0) {
            if let Some(in_flight) = session.in_flight.take() {
                CaptureState::retire_in_flight(&mut state.capture.retired_guards, in_flight);
            }
            if let Some(frame) = &mut session.frame
                && frame.captured
                && !frame.is_done()
            {
                frame.fail(FailureReason::Stopped);
            }
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, FrameData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        frame_resource: &ExtImageCopyCaptureFrameV1,
        request: ext_image_copy_capture_frame_v1::Request,
        data: &FrameData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        if matches!(request, ext_image_copy_capture_frame_v1::Request::Destroy) {
            return;
        }
        let Some(session) = state.capture.sessions.get_mut(&data.session) else {
            if matches!(request, ext_image_copy_capture_frame_v1::Request::Capture) {
                frame_resource.failed(FailureReason::Stopped);
            }
            return;
        };
        let Some(frame) = session
            .frame
            .as_mut()
            .filter(|frame| frame.id == data.frame_id)
        else {
            return;
        };
        match request {
            ext_image_copy_capture_frame_v1::Request::AttachBuffer { buffer } => {
                if frame.captured {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "cannot attach buffer after capture",
                    );
                    return;
                }
                frame.buffer = Some(buffer);
            }
            ext_image_copy_capture_frame_v1::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                if frame.captured {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "cannot damage buffer after capture",
                    );
                    return;
                }
                if x < 0 || y < 0 || width <= 0 || height <= 0 {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::InvalidBufferDamage,
                        "damage coordinates must be non-negative with positive size",
                    );
                    return;
                }
                if frame.damage.len() < MAX_DAMAGE_RECTS {
                    frame
                        .damage
                        .push(Rectangle::new((x, y).into(), (width, height).into()));
                }
            }
            ext_image_copy_capture_frame_v1::Request::Capture => {
                if frame.captured {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "capture already sent for this frame",
                    );
                    return;
                }
                if frame.buffer.is_none() {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::NoBuffer,
                        "capture sent without attach_buffer",
                    );
                    return;
                }
                frame.captured = true;
                if session.lifecycle.is_stopped() {
                    frame.fail(FailureReason::Stopped);
                    return;
                }
                let buffer = frame.buffer.clone().expect("checked Some");
                let size = session.buffer_size;
                let ready_now = session.lifecycle.is_ready();
                if state
                    .buffer_matches_constraints(data.session, &buffer, size)
                    .is_err()
                {
                    if let Some(session) = state.capture.sessions.get_mut(&data.session)
                        && let Some(frame) = &mut session.frame
                        && frame.id == data.frame_id
                    {
                        frame.fail(FailureReason::BufferConstraints);
                    }
                    return;
                }
                if ready_now {
                    // Wake nested backend immediately; DRM and headless check `has_ready_work`.
                    if let Some(nested) = &mut state.nested {
                        nested.window.request_redraw();
                    }
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ExtImageCopyCaptureFrameV1,
        data: &FrameData,
    ) {
        if let Some(session) = state.capture.sessions.get_mut(&data.session)
            && session
                .frame
                .as_ref()
                .is_some_and(|frame| frame.id == data.frame_id)
        {
            session.frame = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_buffer_validation_rejects_overflows_and_mismatches() {
        let valid = BufferData {
            offset: 0,
            width: 100,
            height: 50,
            stride: 400,
            format: wl_shm::Format::Argb8888,
        };
        assert!(validate_shm_buffer(valid, 100 * 50 * 4, (100, 50)));
        assert!(validate_shm_buffer(
            BufferData {
                format: wl_shm::Format::Xbgr8888,
                stride: 512,
                offset: 64,
                ..valid
            },
            64 + 49 * 512 + 400,
            (100, 50),
        ));
        // Pool too small by one byte.
        assert!(!validate_shm_buffer(valid, 100 * 50 * 4 - 1, (100, 50)));
        // Dimension mismatch.
        assert!(!validate_shm_buffer(valid, 100 * 50 * 4, (101, 50)));
        // Stride too narrow.
        assert!(!validate_shm_buffer(
            BufferData {
                stride: 396,
                ..valid
            },
            100 * 50 * 4,
            (100, 50),
        ));
        // Negative offset / unsupported format.
        assert!(!validate_shm_buffer(
            BufferData {
                offset: -4,
                ..valid
            },
            100 * 50 * 4,
            (100, 50),
        ));
        assert!(!validate_shm_buffer(
            BufferData {
                format: wl_shm::Format::Rgb565,
                ..valid
            },
            100 * 50 * 4,
            (100, 50),
        ));
    }

    #[test]
    fn session_lifecycle_tracks_first_frame_and_dirty_state() {
        let mut lifecycle = SessionLifecycle::Active {
            first_frame_sent: false,
            dirty: false,
        };
        assert!(lifecycle.is_ready(), "first frame captures even when clean");
        lifecycle.mark_captured();
        assert!(!lifecycle.is_ready(), "subsequent frame waits for damage");
        // Also while the started capture is still in flight.
        lifecycle.mark_dirty();
        assert!(lifecycle.is_ready(), "damage wakes the next capture");
        lifecycle = SessionLifecycle::Stopped;
        assert!(lifecycle.is_stopped());
        assert!(!lifecycle.is_ready());
    }
}
