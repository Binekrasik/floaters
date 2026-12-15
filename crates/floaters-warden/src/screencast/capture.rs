//! Wayland client for `ext-foreign-toplevel-list-v1`, `ext-image-capture-source-v1`,
//! `ext-image-copy-capture-v1`, and `zwp_linux_dmabuf_v1`, bridged to `PipeWire` streams.
//!
//! Runs on the warden's main `calloop` thread alongside the UI so output/toplevel handles and
//! capture frames share one Wayland connection without extra synchronization.
use super::{
    CursorMode, OutputInfo, SOURCE_TYPE_MONITOR, SOURCE_TYPE_WINDOW, SelectedSource, SourceCatalog,
    StartedStream, WindowInfo,
    pipewire::{CursorMeta, DmabufFormat, PwEvent, PwStream},
};
use smithay_client_toolkit::output::OutputState;
use std::{
    collections::HashMap,
    os::fd::{AsFd, OwnedFd},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use wayland_client::{
    Proxy as _, QueueHandle, WEnum,
    globals::GlobalList,
    protocol::{
        wl_buffer::WlBuffer, wl_output::WlOutput, wl_pointer::WlPointer, wl_shm, wl_shm::WlShm,
    },
};
use wayland_protocols::{
    ext::{
        foreign_toplevel_list::v1::client::{
            ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
            ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
        },
        image_capture_source::v1::client::{
            ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
            ext_image_copy_capture_manager_v1::{
                ExtImageCopyCaptureManagerV1, Options as CaptureOptions,
            },
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
    },
    wp::linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{Flags as DmabufFlags, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    },
};

const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;
const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;

const MAX_ACTIVE_STREAMS: usize = 16;
const PW_EVENT_QUEUE_CAP: usize = 256;

/// Identifies whether a capture session belongs to a stream's main video or its cursor bitmap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureSessionTag {
    /// Main output or toplevel video stream.
    Main(u64),
    /// Cursor bitmap capture session for `CursorMode::Metadata`.
    Cursor(u64),
}

/// User data on `ExtImageCopyCaptureFrameV1`.
#[derive(Clone, Copy, Debug)]
pub struct CaptureFrameTag {
    /// Stream ID.
    pub stream_id: u64,
    /// True for cursor bitmap frame, false for main video frame.
    pub is_cursor: bool,
    /// Local `PipeWire` buffer ID (0 for cursor SHM buffer).
    pub buf_id: u64,
}

/// User data on `ExtForeignToplevelHandleV1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ToplevelTag(pub u64);

struct TrackedToplevel {
    handle: ExtForeignToplevelHandleV1,
    pending_identifier: String,
    pending_title: String,
    pending_app_id: String,
    committed: Option<WindowInfo>,
}

struct StreamWlBuffer {
    wl_buffer: WlBuffer,
    width: u32,
    height: u32,
}

impl Drop for StreamWlBuffer {
    fn drop(&mut self) {
        self.wl_buffer.destroy();
    }
}

struct InFlightFrame {
    frame: ExtImageCopyCaptureFrameV1,
    buf_id: u64,
    started_at: Instant,
    pts_ns: i64,
    damage: Option<(i32, i32, u32, u32)>,
}

struct CursorCaptureState {
    session: ExtImageCopyCaptureCursorSessionV1,
    capture_session: Option<ExtImageCopyCaptureSessionV1>,
    buffer_size: Option<(u32, u32)>,
    pending_size: Option<(u32, u32)>,
    meta: CursorMeta,
    /// The last cursor image read, sent again when the cursor re-enters the source.
    bitmap: Option<(u32, u32, Vec<u8>)>,
    /// A cursor frame should be queued. One frame stays queued while the stream runs, and the
    /// compositor completes it when the cursor image changes.
    dirty: bool,
    in_flight: Option<(ExtImageCopyCaptureFrameV1, CursorShmBuf)>,
}

struct CursorShmBuf {
    wl_buffer: WlBuffer,
    fd: OwnedFd,
    width: u32,
    height: u32,
}

impl Drop for CursorShmBuf {
    fn drop(&mut self) {
        self.wl_buffer.destroy();
    }
}

impl Drop for CursorCaptureState {
    fn drop(&mut self) {
        if let Some((frame, _)) = self.in_flight.take() {
            frame.destroy();
        }
        if let Some(cap) = self.capture_session.take() {
            cap.destroy();
        }
        self.session.destroy();
    }
}

struct ActiveStream {
    id: u64,
    label: String,
    source_type: u32,
    position: Option<(i32, i32)>,
    fps_mhz: u32,
    cursor_mode: CursorMode,
    source: ExtImageCaptureSourceV1,
    session: ExtImageCopyCaptureSessionV1,
    cursor: Option<CursorCaptureState>,
    pending_size: Option<(u32, u32)>,
    pending_dmabuf_dev: u64,
    pending_dmabuf_formats: Vec<DmabufFormat>,
    size: Option<(u32, u32)>,
    dmabuf_dev: u64,
    dmabuf_formats: Vec<DmabufFormat>,
    pw: Option<PwStream>,
    streaming: bool,
    frame_interval: Duration,
    next_capture_at: Option<Instant>,
    buffers: HashMap<u64, StreamWlBuffer>,
    in_flight: Option<InFlightFrame>,
    start_reply: Option<async_channel::Sender<Result<StartedStream, String>>>,
    closed_tx: async_channel::Sender<()>,
}

impl Drop for ActiveStream {
    fn drop(&mut self) {
        if let Some(in_flight) = self.in_flight.take() {
            in_flight.frame.destroy();
        }
        // Destroy PipeWire stream before dropping wl_buffers so PipeWire threads stop first.
        self.pw.take();
        self.buffers.clear();
        self.cursor.take();
        self.session.destroy();
        self.source.destroy();
        if let Some(reply) = self.start_reply.take() {
            let _ = reply.try_send(Err(String::from("capture stream stopped before starting")));
        }
        let _ = self.closed_tx.try_send(());
    }
}

/// Manages Wayland capture globals, foreign toplevel tracking, and active `PipeWire` streams.
pub struct CaptureManager {
    toplevel_list: Option<ExtForeignToplevelListV1>,
    output_source_mgr: Option<ExtOutputImageCaptureSourceManagerV1>,
    toplevel_source_mgr: Option<ExtForeignToplevelImageCaptureSourceManagerV1>,
    capture_mgr: Option<ExtImageCopyCaptureManagerV1>,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    next_id: u64,
    toplevels: HashMap<ToplevelTag, TrackedToplevel>,
    toplevel_order: Vec<ToplevelTag>,
    streams: HashMap<u64, ActiveStream>,
    pw_tx: mpsc::SyncSender<PwEvent>,
    pw_rx: mpsc::Receiver<PwEvent>,
    pw_wake: Arc<dyn Fn() + Send + Sync>,
    /// Set when the toplevel list changed and the catalog snapshot needs publishing.
    pub catalog_dirty: bool,
}

impl CaptureManager {
    /// Binds all available capture globals from `globals`.
    pub fn bind<D>(
        globals: &GlobalList,
        qh: &QueueHandle<D>,
        pw_wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self
    where
        D: wayland_client::Dispatch<ExtForeignToplevelListV1, ()>
            + wayland_client::Dispatch<ExtOutputImageCaptureSourceManagerV1, ()>
            + wayland_client::Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()>
            + wayland_client::Dispatch<ExtImageCopyCaptureManagerV1, ()>
            + wayland_client::Dispatch<ZwpLinuxDmabufV1, ()>
            + 'static,
    {
        let toplevel_list = globals
            .bind::<ExtForeignToplevelListV1, _, _>(qh, 1..=1, ())
            .ok();
        let output_source_mgr = globals
            .bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(qh, 1..=1, ())
            .ok();
        let toplevel_source_mgr = globals
            .bind::<ExtForeignToplevelImageCaptureSourceManagerV1, _, _>(qh, 1..=1, ())
            .ok();
        let capture_mgr = globals
            .bind::<ExtImageCopyCaptureManagerV1, _, _>(qh, 1..=1, ())
            .ok();
        let dmabuf = globals.bind::<ZwpLinuxDmabufV1, _, _>(qh, 1..=4, ()).ok();
        let (pw_tx, pw_rx) = mpsc::sync_channel(PW_EVENT_QUEUE_CAP);
        Self {
            toplevel_list,
            output_source_mgr,
            toplevel_source_mgr,
            capture_mgr,
            dmabuf,
            next_id: 1,
            toplevels: HashMap::new(),
            toplevel_order: Vec::new(),
            streams: HashMap::new(),
            pw_tx,
            pw_rx,
            pw_wake,
            catalog_dirty: true,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    /// Builds a fresh [`SourceCatalog`] combining `outputs` and tracked foreign toplevels.
    pub fn build_catalog(&self, outputs: &OutputState) -> SourceCatalog {
        let mut out_list = Vec::new();
        for output in outputs.outputs() {
            let Some(info) = outputs.info(&output) else {
                continue;
            };
            let current_mode = info.modes.iter().find(|mode| mode.current);
            let size = info
                .logical_size
                .or_else(|| current_mode.map(|mode| mode.dimensions))
                .map_or((0, 0), |(w, h)| {
                    (u32::try_from(w).unwrap_or(0), u32::try_from(h).unwrap_or(0))
                });
            let position = info.logical_position.unwrap_or(info.location);
            let refresh_mhz = current_mode
                .and_then(|mode| u32::try_from(mode.refresh_rate).ok())
                .unwrap_or(60_000);
            out_list.push(OutputInfo {
                global_name: info.id,
                name: info.name.clone().unwrap_or_default(),
                description: info.description.clone().unwrap_or_default(),
                position,
                size,
                refresh_mhz,
            });
        }
        let windows = self
            .toplevel_order
            .iter()
            .filter_map(|tag| self.toplevels.get(tag)?.committed.clone())
            // The picker's own window is not something to share.
            .filter(|window| window.app_id != super::PICKER_APP_ID)
            .collect();
        SourceCatalog {
            outputs: out_list,
            windows,
        }
    }

    /// Starts capturing `source` and streaming it over `PipeWire`.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "needs Wayland globals, outputs, pointer and channels to create a capture stream"
    )]
    pub fn start_stream<D>(
        &mut self,
        source: &SelectedSource,
        cursor_mode: CursorMode,
        outputs: &OutputState,
        pointer: Option<&WlPointer>,
        qh: &QueueHandle<D>,
        reply: async_channel::Sender<Result<StartedStream, String>>,
        closed_tx: async_channel::Sender<()>,
    ) where
        D: wayland_client::Dispatch<ExtImageCaptureSourceV1, ()>
            + wayland_client::Dispatch<ExtImageCopyCaptureSessionV1, CaptureSessionTag>
            + wayland_client::Dispatch<ExtImageCopyCaptureCursorSessionV1, u64>
            + 'static,
    {
        if self.streams.len() >= MAX_ACTIVE_STREAMS {
            let _ = reply.try_send(Err(String::from("too many active screencast streams")));
            return;
        }
        let Some(capture_mgr) = self.capture_mgr.clone() else {
            let _ = reply.try_send(Err(String::from(
                "compositor does not expose ext_image_copy_capture_manager_v1",
            )));
            return;
        };

        let (source_obj, source_type, label, position, fps_mhz) = match source {
            SelectedSource::Monitor(name) => {
                let Some(mgr) = &self.output_source_mgr else {
                    let _ = reply.try_send(Err(String::from(
                        "compositor does not expose ext_output_image_capture_source_manager_v1",
                    )));
                    return;
                };
                let Some((wl_output, info)) = find_output_by_name(outputs, name) else {
                    let _ = reply.try_send(Err(format!("output {name:?} is not available")));
                    return;
                };
                let src = mgr.create_source(&wl_output, qh, ());
                let pos = info.logical_position.unwrap_or(info.location);
                let fps = info
                    .modes
                    .iter()
                    .find(|mode| mode.current)
                    .and_then(|mode| u32::try_from(mode.refresh_rate).ok())
                    .unwrap_or(60_000);
                (
                    src,
                    SOURCE_TYPE_MONITOR,
                    format!("floaters-monitor-{name}"),
                    Some(pos),
                    fps,
                )
            }
            SelectedSource::Window(identifier) => {
                let Some(mgr) = &self.toplevel_source_mgr else {
                    let _ = reply.try_send(Err(String::from(
                        "compositor does not expose ext_foreign_toplevel_image_capture_source_manager_v1",
                    )));
                    return;
                };
                let Some(tracked) = self.toplevels.values().find(|entry| {
                    entry
                        .committed
                        .as_ref()
                        .is_some_and(|info| info.identifier == *identifier)
                }) else {
                    let _ = reply.try_send(Err(format!("window {identifier:?} is no longer open")));
                    return;
                };
                let src = mgr.create_source(&tracked.handle, qh, ());
                let title = tracked
                    .committed
                    .as_ref()
                    .map_or("window", |info| info.title.as_str());
                (
                    src,
                    SOURCE_TYPE_WINDOW,
                    format!("floaters-window-{title}"),
                    None,
                    60_000,
                )
            }
        };

        let stream_id = self.alloc_id();
        let options = if cursor_mode == CursorMode::Embedded {
            CaptureOptions::PaintCursors
        } else {
            CaptureOptions::empty()
        };
        let session = capture_mgr.create_session(
            &source_obj,
            options,
            qh,
            CaptureSessionTag::Main(stream_id),
        );
        let cursor = if cursor_mode == CursorMode::Metadata
            && let Some(pointer) = pointer
        {
            let cursor_sess =
                capture_mgr.create_pointer_cursor_session(&source_obj, pointer, qh, stream_id);
            let cursor_cap =
                cursor_sess.get_capture_session(qh, CaptureSessionTag::Cursor(stream_id));
            Some(CursorCaptureState {
                session: cursor_sess,
                capture_session: Some(cursor_cap),
                buffer_size: None,
                pending_size: None,
                meta: CursorMeta::default(),
                bitmap: None,
                dirty: true,
                in_flight: None,
            })
        } else {
            None
        };

        self.streams.insert(
            stream_id,
            ActiveStream {
                id: stream_id,
                label,
                source_type,
                position,
                fps_mhz,
                cursor_mode,
                source: source_obj,
                session,
                cursor,
                pending_size: None,
                pending_dmabuf_dev: 0,
                pending_dmabuf_formats: Vec::new(),
                size: None,
                dmabuf_dev: 0,
                dmabuf_formats: Vec::new(),
                pw: None,
                streaming: false,
                frame_interval: Duration::from_nanos(16_666_667),
                next_capture_at: None,
                buffers: HashMap::new(),
                in_flight: None,
                start_reply: Some(reply),
                closed_tx,
            },
        );
    }

    /// Stops and removes `stream_id`.
    pub fn stop_stream(&mut self, stream_id: u64) {
        self.streams.remove(&stream_id);
    }

    /// Handles `ext_foreign_toplevel_list_v1` events.
    pub fn handle_toplevel_list_event(&mut self, event: ext_foreign_toplevel_list_v1::Event) {
        match event {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                if let Some(tag) = toplevel.data::<ToplevelTag>().copied() {
                    self.toplevels.insert(
                        tag,
                        TrackedToplevel {
                            handle: toplevel,
                            pending_identifier: String::new(),
                            pending_title: String::new(),
                            pending_app_id: String::new(),
                            committed: None,
                        },
                    );
                    self.toplevel_order.push(tag);
                }
            }
            ext_foreign_toplevel_list_v1::Event::Finished => {
                self.toplevel_list = None;
            }
            _ => {}
        }
    }

    /// Allocates a fresh tag for a server-created `ExtForeignToplevelHandleV1`.
    pub fn next_toplevel_tag(&mut self) -> ToplevelTag {
        ToplevelTag(self.alloc_id())
    }

    /// Handles `ext_foreign_toplevel_handle_v1` events.
    pub fn handle_toplevel_event(
        &mut self,
        tag: ToplevelTag,
        event: ext_foreign_toplevel_handle_v1::Event,
    ) {
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                if let Some(entry) = self.toplevels.get_mut(&tag) {
                    entry.pending_identifier = identifier;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(entry) = self.toplevels.get_mut(&tag) {
                    entry.pending_title = title;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(entry) = self.toplevels.get_mut(&tag) {
                    entry.pending_app_id = app_id;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Done => {
                if let Some(entry) = self.toplevels.get_mut(&tag)
                    && !entry.pending_identifier.is_empty()
                {
                    entry.committed = Some(WindowInfo {
                        identifier: entry.pending_identifier.clone(),
                        title: entry.pending_title.clone(),
                        app_id: entry.pending_app_id.clone(),
                    });
                    self.catalog_dirty = true;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                if let Some(entry) = self.toplevels.remove(&tag) {
                    entry.handle.destroy();
                }
                self.toplevel_order.retain(|item| *item != tag);
                self.catalog_dirty = true;
            }
            _ => {}
        }
    }

    /// Handles `ext_image_copy_capture_session_v1` events.
    pub fn handle_session_event<D>(
        &mut self,
        tag: CaptureSessionTag,
        event: ext_image_copy_capture_session_v1::Event,
        shm: &WlShm,
        qh: &QueueHandle<D>,
    ) where
        D: wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag>
            + wayland_client::Dispatch<wayland_client::protocol::wl_shm_pool::WlShmPool, ()>
            + wayland_client::Dispatch<WlBuffer, ()>
            + 'static,
    {
        match tag {
            CaptureSessionTag::Main(stream_id) => {
                self.handle_main_session_event(stream_id, event);
            }
            CaptureSessionTag::Cursor(stream_id) => {
                self.handle_cursor_capture_session_event(stream_id, &event, shm, qh);
            }
        }
    }

    fn handle_main_session_event(
        &mut self,
        stream_id: u64,
        event: ext_image_copy_capture_session_v1::Event,
    ) {
        let mut remove = false;
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            match event {
                ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                    stream.pending_size = Some((width, height));
                    stream.pending_dmabuf_formats.clear();
                    stream.pending_dmabuf_dev = 0;
                }
                ext_image_copy_capture_session_v1::Event::DmabufDevice { device } => {
                    if let Ok(bytes) = <[u8; 8]>::try_from(device.as_slice()) {
                        stream.pending_dmabuf_dev = u64::from_ne_bytes(bytes);
                    }
                }
                ext_image_copy_capture_session_v1::Event::DmabufFormat { format, modifiers } => {
                    let mods: Vec<u64> = modifiers
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .copied()
                        .map(u64::from_ne_bytes)
                        .collect();
                    if !mods.is_empty() {
                        stream.pending_dmabuf_formats.push(DmabufFormat {
                            fourcc: format,
                            modifiers: mods,
                        });
                    }
                }
                ext_image_copy_capture_session_v1::Event::Done => {
                    let Some((width, height)) = stream.pending_size.take() else {
                        return;
                    };
                    stream.size = Some((width, height));
                    stream.dmabuf_dev = stream.pending_dmabuf_dev;
                    stream.dmabuf_formats = std::mem::take(&mut stream.pending_dmabuf_formats);
                    if let Some(pw) = &stream.pw {
                        pw.update_size(width, height, stream.dmabuf_dev, &stream.dmabuf_formats);
                    } else {
                        let fps_num = stream.fps_mhz.max(1000);
                        let fps_den = 1000;
                        match PwStream::create(
                            stream.id,
                            &stream.label,
                            width,
                            height,
                            fps_num,
                            fps_den,
                            stream.cursor_mode == CursorMode::Metadata,
                            stream.dmabuf_dev,
                            &stream.dmabuf_formats,
                            self.pw_tx.clone(),
                            Arc::clone(&self.pw_wake),
                        ) {
                            Ok(pw) => stream.pw = Some(pw),
                            Err(error) => {
                                tracing::warn!(%error, "create PipeWire stream");
                                if let Some(reply) = stream.start_reply.take() {
                                    let _ = reply.try_send(Err(format!("{error:#}")));
                                }
                                remove = true;
                            }
                        }
                    }
                }
                ext_image_copy_capture_session_v1::Event::Stopped => {
                    remove = true;
                }
                _ => {}
            }
        }
        if remove {
            self.streams.remove(&stream_id);
        }
    }

    fn handle_cursor_capture_session_event<D>(
        &mut self,
        stream_id: u64,
        event: &ext_image_copy_capture_session_v1::Event,
        shm: &WlShm,
        qh: &QueueHandle<D>,
    ) where
        D: wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag>
            + wayland_client::Dispatch<wayland_client::protocol::wl_shm_pool::WlShmPool, ()>
            + wayland_client::Dispatch<WlBuffer, ()>
            + 'static,
    {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return;
        };
        let Some(cursor) = &mut stream.cursor else {
            return;
        };
        match *event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                cursor.pending_size = Some((width, height));
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                if let Some(size) = cursor.pending_size.take() {
                    cursor.buffer_size = Some(size);
                    cursor.dirty = true;
                    pump_cursor_capture(stream_id, cursor, shm, qh);
                }
            }
            ext_image_copy_capture_session_v1::Event::Stopped => {
                cursor.capture_session = None;
            }
            _ => {}
        }
    }

    /// Handles `ext_image_copy_capture_cursor_session_v1` events.
    pub fn handle_cursor_session_event<D>(
        &mut self,
        stream_id: u64,
        event: &ext_image_copy_capture_cursor_session_v1::Event,
        shm: &WlShm,
        qh: &QueueHandle<D>,
    ) where
        D: wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag>
            + wayland_client::Dispatch<wayland_client::protocol::wl_shm_pool::WlShmPool, ()>
            + wayland_client::Dispatch<WlBuffer, ()>
            + 'static,
    {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return;
        };
        let Some(cursor) = &mut stream.cursor else {
            return;
        };
        match *event {
            ext_image_copy_capture_cursor_session_v1::Event::Enter => {
                cursor.meta.valid = true;
                cursor.meta.visible = true;
                cursor.meta.bitmap.clone_from(&cursor.bitmap);
                cursor.dirty = true;
                pump_cursor_capture(stream_id, cursor, shm, qh);
            }
            ext_image_copy_capture_cursor_session_v1::Event::Leave => {
                cursor.meta.valid = true;
                cursor.meta.visible = false;
                cursor.meta.bitmap = None;
            }
            ext_image_copy_capture_cursor_session_v1::Event::Position { x, y } => {
                cursor.meta.valid = true;
                cursor.meta.x = x;
                cursor.meta.y = y;
            }
            ext_image_copy_capture_cursor_session_v1::Event::Hotspot { x, y } => {
                cursor.meta.valid = true;
                cursor.meta.hot_x = x;
                cursor.meta.hot_y = y;
            }
            _ => {}
        }
    }

    /// Handles `ext_image_copy_capture_frame_v1` events.
    pub fn handle_frame_event<D>(
        &mut self,
        tag: CaptureFrameTag,
        event: &ext_image_copy_capture_frame_v1::Event,
        shm: &WlShm,
        qh: &QueueHandle<D>,
    ) where
        D: wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag>
            + wayland_client::Dispatch<wayland_client::protocol::wl_shm_pool::WlShmPool, ()>
            + wayland_client::Dispatch<WlBuffer, ()>
            + 'static,
    {
        if tag.is_cursor {
            self.handle_cursor_frame_event(tag.stream_id, event, shm, qh);
            return;
        }
        let mut remove = false;
        let mut pump = false;
        if let Some(stream) = self.streams.get_mut(&tag.stream_id) {
            match *event {
                ext_image_copy_capture_frame_v1::Event::Damage {
                    x,
                    y,
                    width,
                    height,
                } => {
                    if let Some(in_flight) = &mut stream.in_flight
                        && let (Ok(w), Ok(h)) = (u32::try_from(width), u32::try_from(height))
                    {
                        in_flight.damage = Some(match in_flight.damage {
                            None => (x, y, w, h),
                            Some((ax, ay, aw, ah)) => union_rect((ax, ay, aw, ah), (x, y, w, h)),
                        });
                    }
                }
                ext_image_copy_capture_frame_v1::Event::PresentationTime {
                    tv_sec_hi,
                    tv_sec_lo,
                    tv_nsec,
                } => {
                    if let Some(in_flight) = &mut stream.in_flight {
                        let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                        let ns = secs
                            .saturating_mul(1_000_000_000)
                            .saturating_add(u64::from(tv_nsec));
                        in_flight.pts_ns = i64::try_from(ns).unwrap_or(i64::MAX);
                    }
                }
                ext_image_copy_capture_frame_v1::Event::Ready => {
                    if let Some(in_flight) = stream.in_flight.take() {
                        in_flight.frame.destroy();
                        let full = stream.size.map_or((0, 0, 0, 0), |(w, h)| (0, 0, w, h));
                        let damage = in_flight.damage.unwrap_or(full);
                        let cursor_meta = stream.cursor.as_ref().map(|c| &c.meta);
                        if let Some(pw) = &stream.pw {
                            pw.queue(in_flight.buf_id, in_flight.pts_ns, damage, cursor_meta);
                        }
                        if let Some(cursor) = &mut stream.cursor {
                            // Only send cursor bitmap once per change.
                            cursor.meta.bitmap = None;
                        }
                        stream.next_capture_at = Some(in_flight.started_at + stream.frame_interval);
                        pump = true;
                    }
                }
                ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                    if let Some(in_flight) = stream.in_flight.take() {
                        in_flight.frame.destroy();
                        if let Some(pw) = &stream.pw {
                            pw.return_buffer(in_flight.buf_id);
                        }
                    }
                    match reason {
                        WEnum::Value(FailureReason::Stopped) => remove = true,
                        WEnum::Value(FailureReason::BufferConstraints) => {
                            // Updated constraints arrive via `session.done`, which triggers PipeWire renegotiation.
                        }
                        _ => pump = true,
                    }
                }
                _ => {}
            }
        }
        if remove {
            self.streams.remove(&tag.stream_id);
        } else if pump {
            self.pump_stream(tag.stream_id, qh);
        }
    }

    fn handle_cursor_frame_event<D>(
        &mut self,
        stream_id: u64,
        event: &ext_image_copy_capture_frame_v1::Event,
        shm: &WlShm,
        qh: &QueueHandle<D>,
    ) where
        D: wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag>
            + wayland_client::Dispatch<wayland_client::protocol::wl_shm_pool::WlShmPool, ()>
            + wayland_client::Dispatch<WlBuffer, ()>
            + 'static,
    {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return;
        };
        let Some(cursor) = &mut stream.cursor else {
            return;
        };
        match *event {
            ext_image_copy_capture_frame_v1::Event::Ready => {
                if let Some((frame, buf)) = cursor.in_flight.take() {
                    frame.destroy();
                    if let Some(pixels) = read_fd_bytes(&buf.fd, buf.width, buf.height) {
                        let bitmap = (buf.width, buf.height, pixels);
                        cursor.meta.valid = true;
                        cursor.meta.bitmap = Some(bitmap.clone());
                        cursor.bitmap = Some(bitmap);
                    }
                    // Queue the next frame at once; it completes on the next image change.
                    pump_cursor_capture(stream_id, cursor, shm, qh);
                }
            }
            ext_image_copy_capture_frame_v1::Event::Failed { .. } => {
                if let Some((frame, _)) = cursor.in_flight.take() {
                    frame.destroy();
                }
                if cursor.dirty {
                    pump_cursor_capture(stream_id, cursor, shm, qh);
                }
            }
            _ => {}
        }
    }

    /// Drains `PipeWire` thread events and pumps capture frames.
    pub fn drain_pipewire_events<D>(&mut self, shm: &WlShm, qh: &QueueHandle<D>)
    where
        D: wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag>
            + wayland_client::Dispatch<wayland_client::protocol::wl_shm_pool::WlShmPool, ()>
            + wayland_client::Dispatch<WlBuffer, ()>
            + wayland_client::Dispatch<ZwpLinuxBufferParamsV1, ()>
            + 'static,
    {
        let mut events = Vec::new();
        while let Ok(event) = self.pw_rx.try_recv() {
            events.push(event);
        }
        for event in events {
            match event {
                PwEvent::NodeReady {
                    stream_id,
                    node_id,
                    object_serial,
                } => self.handle_node_ready(stream_id, node_id, object_serial),
                PwEvent::Streaming {
                    stream_id,
                    streaming,
                } => {
                    if let Some(stream) = self.streams.get_mut(&stream_id) {
                        stream.streaming = streaming;
                        if !streaming {
                            stream.next_capture_at = None;
                        }
                    }
                    if streaming {
                        self.pump_stream(stream_id, qh);
                    }
                }
                PwEvent::FormatChanged {
                    stream_id,
                    is_dmabuf,
                    width,
                    height,
                    fps_num,
                    fps_den,
                } => {
                    self.handle_format_changed(
                        stream_id, is_dmabuf, width, height, fps_num, fps_den,
                    );
                }
                PwEvent::BufferAdded {
                    stream_id,
                    buf_id,
                    is_dmabuf,
                    fd,
                    width,
                    height,
                    stride,
                    offset,
                    drm_fourcc,
                    modifier,
                } => {
                    let wl_buffer = if is_dmabuf {
                        self.create_dmabuf_wl_buffer(
                            &fd, width, height, stride, offset, drm_fourcc, modifier, qh,
                        )
                    } else {
                        create_shm_wl_buffer(
                            shm, &fd, width, height, stride, offset, drm_fourcc, qh,
                        )
                    };
                    if let (Some(wl_buffer), Some(stream)) =
                        (wl_buffer, self.streams.get_mut(&stream_id))
                    {
                        stream.buffers.insert(
                            buf_id,
                            StreamWlBuffer {
                                wl_buffer,
                                width,
                                height,
                            },
                        );
                        if stream.streaming {
                            self.pump_stream(stream_id, qh);
                        }
                    }
                }
                PwEvent::BufferRemoved { stream_id, buf_id } => {
                    if let Some(stream) = self.streams.get_mut(&stream_id) {
                        stream.buffers.remove(&buf_id);
                    }
                }
                PwEvent::Process { stream_id } => {
                    self.pump_stream(stream_id, qh);
                }
                PwEvent::Error { stream_id } => {
                    self.streams.remove(&stream_id);
                }
            }
        }
    }

    fn handle_node_ready(&mut self, stream_id: u64, node_id: u32, object_serial: u64) {
        if let Some(stream) = self.streams.get_mut(&stream_id)
            && let Some(reply) = stream.start_reply.take()
        {
            let (w, h) = stream.size.unwrap_or((1, 1));
            let _ = reply.try_send(Ok(StartedStream {
                stream_id,
                node_id,
                object_serial,
                source_type: stream.source_type,
                position: stream.position,
                size: (
                    i32::try_from(w).unwrap_or(i32::MAX),
                    i32::try_from(h).unwrap_or(i32::MAX),
                ),
            }));
        }
    }

    fn handle_format_changed(
        &mut self,
        stream_id: u64,
        is_dmabuf: bool,
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
    ) {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return;
        };
        let interval_ns = if fps_num > 0 && fps_den > 0 {
            (u128::from(fps_den).saturating_mul(1_000_000_000) / u128::from(fps_num))
                .clamp(4_000_000, 1_000_000_000)
        } else {
            16_666_667
        };
        stream.frame_interval =
            Duration::from_nanos(u64::try_from(interval_ns).unwrap_or(16_666_667));
        tracing::info!(
            stream_id,
            label = %stream.label,
            is_dmabuf,
            width,
            height,
            fps_num,
            fps_den,
            "PipeWire screencast format negotiated"
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors zwp_linux_buffer_params_v1.add + create_immed parameters"
    )]
    fn create_dmabuf_wl_buffer<D>(
        &self,
        fd: &OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
        drm_fourcc: u32,
        modifier: u64,
        qh: &QueueHandle<D>,
    ) -> Option<WlBuffer>
    where
        D: wayland_client::Dispatch<ZwpLinuxBufferParamsV1, ()>
            + wayland_client::Dispatch<WlBuffer, ()>
            + 'static,
    {
        let dmabuf = self.dmabuf.as_ref()?;
        let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) else {
            return None;
        };
        let params = dmabuf.create_params(qh, ());
        let mod_hi = u32::try_from(modifier >> 32).unwrap_or(0);
        let mod_lo = u32::try_from(modifier & 0xffff_ffff).unwrap_or(0);
        params.add(fd.as_fd(), 0, offset, stride, mod_hi, mod_lo);
        let buffer = params.create_immed(w, h, drm_fourcc, DmabufFlags::empty(), qh, ());
        params.destroy();
        Some(buffer)
    }

    /// Earliest pacing sleep duration needed before the next capture frame is due.
    pub fn next_deadline(&self, now: Instant) -> Option<Duration> {
        self.streams
            .values()
            .filter(|stream| stream.streaming && stream.in_flight.is_none())
            .filter_map(|stream| stream.next_capture_at)
            .map(|due| due.saturating_duration_since(now))
            .min()
    }

    /// Pumps any streaming capture whose frame-pacing deadline has arrived.
    pub fn pump_due_streams<D>(&mut self, qh: &QueueHandle<D>)
    where
        D: wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag> + 'static,
    {
        let now = Instant::now();
        let due_ids: Vec<u64> = self
            .streams
            .iter()
            .filter_map(|(&id, stream)| {
                (stream.streaming
                    && stream.in_flight.is_none()
                    && stream.next_capture_at.is_some_and(|due| now >= due))
                .then_some(id)
            })
            .collect();
        for id in due_ids {
            self.pump_stream(id, qh);
        }
    }

    fn pump_stream<D>(&mut self, stream_id: u64, qh: &QueueHandle<D>)
    where
        D: wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag> + 'static,
    {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return;
        };
        if !stream.streaming || stream.in_flight.is_some() {
            return;
        }
        let now = Instant::now();
        if stream.next_capture_at.is_some_and(|due| now < due) {
            return;
        }
        let Some(pw) = &stream.pw else {
            return;
        };
        let Some(buf_id) = pw.dequeue() else {
            return;
        };
        let Some(wl_buf) = stream.buffers.get(&buf_id) else {
            pw.return_buffer(buf_id);
            return;
        };
        let (Ok(w), Ok(h)) = (i32::try_from(wl_buf.width), i32::try_from(wl_buf.height)) else {
            pw.return_buffer(buf_id);
            return;
        };
        let frame = stream.session.create_frame(
            qh,
            CaptureFrameTag {
                stream_id,
                is_cursor: false,
                buf_id,
            },
        );
        frame.attach_buffer(&wl_buf.wl_buffer);
        frame.damage_buffer(0, 0, w, h);
        frame.capture();
        stream.next_capture_at = None;
        stream.in_flight = Some(InFlightFrame {
            frame,
            buf_id,
            started_at: now,
            pts_ns: 0,
            damage: None,
        });
    }
}

fn find_output_by_name(
    outputs: &OutputState,
    name: &str,
) -> Option<(WlOutput, smithay_client_toolkit::output::OutputInfo)> {
    for output in outputs.outputs() {
        if let Some(info) = outputs.info(&output)
            && info.name.as_deref() == Some(name)
        {
            return Some((output, info));
        }
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors wl_shm_pool.create_buffer parameters"
)]
fn create_shm_wl_buffer<D>(
    shm: &WlShm,
    fd: &OwnedFd,
    width: u32,
    height: u32,
    stride: u32,
    offset: u32,
    drm_fourcc: u32,
    qh: &QueueHandle<D>,
) -> Option<WlBuffer>
where
    D: wayland_client::Dispatch<wayland_client::protocol::wl_shm_pool::WlShmPool, ()>
        + wayland_client::Dispatch<WlBuffer, ()>
        + 'static,
{
    let shm_format = match drm_fourcc {
        DRM_FORMAT_XRGB8888 => wl_shm::Format::Xrgb8888,
        DRM_FORMAT_ARGB8888 => wl_shm::Format::Argb8888,
        DRM_FORMAT_XBGR8888 => wl_shm::Format::Xbgr8888,
        DRM_FORMAT_ABGR8888 => wl_shm::Format::Abgr8888,
        _ => return None,
    };
    let size = stride.checked_mul(height)?;
    let (Ok(pool_size), Ok(off_i32), Ok(w_i32), Ok(h_i32), Ok(stride_i32)) = (
        i32::try_from(size.checked_add(offset)?),
        i32::try_from(offset),
        i32::try_from(width),
        i32::try_from(height),
        i32::try_from(stride),
    ) else {
        return None;
    };
    let pool = shm.create_pool(fd.as_fd(), pool_size, qh, ());
    let buffer = pool.create_buffer(off_i32, w_i32, h_i32, stride_i32, shm_format, qh, ());
    pool.destroy();
    Some(buffer)
}

fn pump_cursor_capture<D>(
    stream_id: u64,
    cursor: &mut CursorCaptureState,
    shm: &WlShm,
    qh: &QueueHandle<D>,
) where
    D: wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag>
        + wayland_client::Dispatch<wayland_client::protocol::wl_shm_pool::WlShmPool, ()>
        + wayland_client::Dispatch<WlBuffer, ()>
        + 'static,
{
    if !cursor.dirty || cursor.in_flight.is_some() {
        return;
    }
    let Some(cap) = &cursor.capture_session else {
        return;
    };
    let Some((width, height)) = cursor.buffer_size else {
        return;
    };
    if width == 0 || height == 0 || width > 128 || height > 128 {
        return;
    }
    let Some(stride) = width.checked_mul(4) else {
        return;
    };
    let Some(size) = stride.checked_mul(height) else {
        return;
    };
    let Ok(fd) = rustix::fs::memfd_create(c"floaters-cursor", rustix::fs::MemfdFlags::CLOEXEC)
    else {
        return;
    };
    if rustix::fs::ftruncate(&fd, u64::from(size)).is_err() {
        return;
    }
    let Some(wl_buffer) =
        create_shm_wl_buffer(shm, &fd, width, height, stride, 0, DRM_FORMAT_ARGB8888, qh)
    else {
        return;
    };
    let (Ok(w_i32), Ok(h_i32)) = (i32::try_from(width), i32::try_from(height)) else {
        wl_buffer.destroy();
        return;
    };
    let frame = cap.create_frame(
        qh,
        CaptureFrameTag {
            stream_id,
            is_cursor: true,
            buf_id: 0,
        },
    );
    frame.attach_buffer(&wl_buffer);
    frame.damage_buffer(0, 0, w_i32, h_i32);
    frame.capture();
    cursor.in_flight = Some((
        frame,
        CursorShmBuf {
            wl_buffer,
            fd,
            width,
            height,
        },
    ));
}

fn read_fd_bytes(fd: &OwnedFd, width: u32, height: u32) -> Option<Vec<u8>> {
    let len = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)?;
    let mut out = vec![0u8; len];
    let mut offset = 0usize;
    while offset < len {
        let n = rustix::io::pread(fd, &mut out[offset..], u64::try_from(offset).ok()?).ok()?;
        if n == 0 {
            return None;
        }
        offset += n;
    }
    Some(out)
}

fn union_rect(a: (i32, i32, u32, u32), b: (i32, i32, u32, u32)) -> (i32, i32, u32, u32) {
    let x1 = a.0.min(b.0);
    let y1 = a.1.min(b.1);
    let x2 = (i64::from(a.0) + i64::from(a.2)).max(i64::from(b.0) + i64::from(b.2));
    let y2 = (i64::from(a.1) + i64::from(a.3)).max(i64::from(b.1) + i64::from(b.3));
    (
        x1,
        y1,
        u32::try_from(x2 - i64::from(x1)).unwrap_or(u32::MAX),
        u32::try_from(y2 - i64::from(y1)).unwrap_or(u32::MAX),
    )
}
