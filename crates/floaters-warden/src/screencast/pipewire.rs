//! Safe Rust wrapper around the `PipeWire` video source shim (`pipewire_shim.c`).
//!
//! Threading: `PipeWire` runs its own `pw_thread_loop`. Events cross to the caller via a bounded
//! sender plus wake callback. [`PwStream::drop`] stops and joins the `PipeWire` loop before dropping
//! the boxed callback context, so callbacks never observe freed memory.
#![expect(
    unsafe_code,
    reason = "isolated FFI boundary to the libpipewire-0.3 / GBM C shim"
)]
use std::{
    ffi::{CString, c_char, c_int, c_void},
    os::fd::{FromRawFd, OwnedFd},
    ptr,
    sync::{Arc, Once},
};

/// An advertised DMA-BUF format and its DRM modifiers.
#[derive(Clone, Debug)]
pub struct DmabufFormat {
    /// DRM fourcc code.
    pub fourcc: u32,
    /// DRM format modifiers.
    pub modifiers: Vec<u64>,
}

/// Cursor metadata attached to a `PipeWire` video buffer when cursor mode is `Metadata`.
#[derive(Clone, Debug, Default)]
pub struct CursorMeta {
    /// Whether cursor metadata should be written to the buffer.
    pub valid: bool,
    /// Whether the cursor is currently visible inside the captured source.
    pub visible: bool,
    /// Cursor hotspot X relative to the captured buffer.
    pub x: i32,
    /// Cursor hotspot Y relative to the captured buffer.
    pub y: i32,
    /// Cursor hotspot offset X within the cursor bitmap.
    pub hot_x: i32,
    /// Cursor hotspot offset Y within the cursor bitmap.
    pub hot_y: i32,
    /// Optional updated BGRA cursor bitmap `(width, height, pixels)`.
    pub bitmap: Option<(u32, u32, Vec<u8>)>,
}

/// Events emitted from the `PipeWire` thread to the Wayland capture runtime.
#[derive(Debug)]
pub enum PwEvent {
    /// The `PipeWire` node is created and has an ID and serial.
    NodeReady {
        /// Identifier of the local stream.
        stream_id: u64,
        /// `PipeWire` node ID for the portal `streams` response.
        node_id: u32,
        /// `PipeWire` `object.serial` for `pipewire-serial`.
        object_serial: u64,
    },
    /// The stream started or paused streaming.
    Streaming {
        /// Identifier of the local stream.
        stream_id: u64,
        /// Whether a consumer is actively receiving frames.
        streaming: bool,
    },
    /// `PipeWire` negotiated the video format, buffer mode, and framerate cap.
    FormatChanged {
        /// Identifier of the local stream.
        stream_id: u64,
        /// True when `SPA_DATA_DmaBuf` was negotiated, false for `SPA_DATA_MemFd`.
        is_dmabuf: bool,
        /// Negotiated width in pixels.
        width: u32,
        /// Negotiated height in pixels.
        height: u32,
        /// Negotiated framerate numerator.
        fps_num: u32,
        /// Negotiated framerate denominator.
        fps_den: u32,
    },
    /// `PipeWire` allocated a buffer whose `fd` should be wrapped as a Wayland `wl_buffer`.
    BufferAdded {
        /// Identifier of the local stream.
        stream_id: u64,
        /// Local buffer ID for dequeue/queue.
        buf_id: u64,
        /// True for `SPA_DATA_DmaBuf`, false for `SPA_DATA_MemFd`.
        is_dmabuf: bool,
        /// Duplicated file descriptor owned by the Wayland side.
        fd: OwnedFd,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Row stride in bytes.
        stride: u32,
        /// Plane offset in bytes.
        offset: u32,
        /// DRM fourcc code.
        drm_fourcc: u32,
        /// DRM format modifier (meaningful when `is_dmabuf` is true).
        modifier: u64,
    },
    /// `PipeWire` destroyed a previously added buffer.
    BufferRemoved {
        /// Identifier of the local stream.
        stream_id: u64,
        /// Local buffer ID.
        buf_id: u64,
    },
    /// `PipeWire` asked the producer to pump the next frame.
    Process {
        /// Identifier of the local stream.
        stream_id: u64,
    },
    /// `PipeWire` reported an unrecoverable stream or core error.
    Error {
        /// Identifier of the local stream.
        stream_id: u64,
    },
}

#[repr(C)]
struct FwPwStream {
    _private: [u8; 0],
}

#[repr(C)]
struct FwPwDmabufFormat {
    drm_fourcc: u32,
    modifiers: *const u64,
    modifier_count: u32,
}

#[repr(C)]
struct FwPwCursorMeta {
    valid: bool,
    visible: bool,
    x: i32,
    y: i32,
    hot_x: i32,
    hot_y: i32,
    has_bitmap: bool,
    bitmap_width: u32,
    bitmap_height: u32,
    bitmap_bgra: *const u8,
    bitmap_len: u32,
}

#[repr(C)]
#[expect(
    clippy::struct_field_names,
    reason = "matches the C struct fw_pw_callbacks field names"
)]
struct FwPwCallbacks {
    on_node_ready: extern "C" fn(*mut c_void, u32, u64),
    on_streaming: extern "C" fn(*mut c_void, bool),
    on_format_changed: extern "C" fn(*mut c_void, bool, u32, u32, u32, u32),
    on_buffer_added: extern "C" fn(*mut c_void, u64, bool, c_int, u32, u32, u32, u32, u32, u64),
    on_buffer_removed: extern "C" fn(*mut c_void, u64),
    on_process: extern "C" fn(*mut c_void),
    on_error: extern "C" fn(*mut c_void),
}

unsafe extern "C" {
    fn fw_pw_global_init();
    fn fw_pw_stream_create(
        name: *const c_char,
        width: u32,
        height: u32,
        framerate_num: u32,
        framerate_den: u32,
        enable_cursor_meta: bool,
        drm_device: u64,
        dmabuf_formats: *const FwPwDmabufFormat,
        dmabuf_format_count: u32,
        callbacks: FwPwCallbacks,
        userdata: *mut c_void,
    ) -> *mut FwPwStream;
    fn fw_pw_stream_update_size(
        s: *mut FwPwStream,
        width: u32,
        height: u32,
        drm_device: u64,
        dmabuf_formats: *const FwPwDmabufFormat,
        dmabuf_format_count: u32,
    );
    fn fw_pw_stream_dequeue(s: *mut FwPwStream) -> u64;
    fn fw_pw_stream_queue(
        s: *mut FwPwStream,
        buf_id: u64,
        pts_ns: i64,
        damage_x: i32,
        damage_y: i32,
        damage_w: u32,
        damage_h: u32,
        cursor: *const FwPwCursorMeta,
    ) -> c_int;
    fn fw_pw_stream_return(s: *mut FwPwStream, buf_id: u64) -> c_int;
    fn fw_pw_stream_destroy(s: *mut FwPwStream);
}

struct CallbackContext {
    stream_id: u64,
    sender: std::sync::mpsc::SyncSender<PwEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl CallbackContext {
    fn emit(&self, event: PwEvent) {
        let _ = self.sender.try_send(event);
        (self.wake)();
    }
}

extern "C" fn cb_node_ready(userdata: *mut c_void, node_id: u32, object_serial: u64) {
    // SAFETY: `userdata` is a valid `CallbackContext` owned by `PwStream` until after
    // `pw_thread_loop_stop` joins the thread that invokes this callback.
    let ctx = unsafe { &*(userdata.cast::<CallbackContext>()) };
    ctx.emit(PwEvent::NodeReady {
        stream_id: ctx.stream_id,
        node_id,
        object_serial,
    });
}

extern "C" fn cb_streaming(userdata: *mut c_void, streaming: bool) {
    // SAFETY: same lifetime guarantee as `cb_node_ready`.
    let ctx = unsafe { &*(userdata.cast::<CallbackContext>()) };
    ctx.emit(PwEvent::Streaming {
        stream_id: ctx.stream_id,
        streaming,
    });
}

extern "C" fn cb_format_changed(
    userdata: *mut c_void,
    is_dmabuf: bool,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
) {
    // SAFETY: same lifetime guarantee as `cb_node_ready`.
    let ctx = unsafe { &*(userdata.cast::<CallbackContext>()) };
    ctx.emit(PwEvent::FormatChanged {
        stream_id: ctx.stream_id,
        is_dmabuf,
        width,
        height,
        fps_num,
        fps_den,
    });
}

extern "C" fn cb_buffer_added(
    userdata: *mut c_void,
    buf_id: u64,
    is_dmabuf: bool,
    fd: c_int,
    width: u32,
    height: u32,
    stride: u32,
    offset: u32,
    drm_fourcc: u32,
    modifier: u64,
) {
    // SAFETY: same lifetime guarantee as `cb_node_ready`.
    let ctx = unsafe { &*(userdata.cast::<CallbackContext>()) };
    if fd < 0 {
        return;
    }
    // SAFETY: `pipewire_shim.c` duplicates the fd exclusively for this callback via `F_DUPFD_CLOEXEC`.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(fd) };
    ctx.emit(PwEvent::BufferAdded {
        stream_id: ctx.stream_id,
        buf_id,
        is_dmabuf,
        fd: owned_fd,
        width,
        height,
        stride,
        offset,
        drm_fourcc,
        modifier,
    });
}

extern "C" fn cb_buffer_removed(userdata: *mut c_void, buf_id: u64) {
    // SAFETY: same lifetime guarantee as `cb_node_ready`.
    let ctx = unsafe { &*(userdata.cast::<CallbackContext>()) };
    ctx.emit(PwEvent::BufferRemoved {
        stream_id: ctx.stream_id,
        buf_id,
    });
}

extern "C" fn cb_process(userdata: *mut c_void) {
    // SAFETY: same lifetime guarantee as `cb_node_ready`.
    let ctx = unsafe { &*(userdata.cast::<CallbackContext>()) };
    ctx.emit(PwEvent::Process {
        stream_id: ctx.stream_id,
    });
}

extern "C" fn cb_error(userdata: *mut c_void) {
    // SAFETY: same lifetime guarantee as `cb_node_ready`.
    let ctx = unsafe { &*(userdata.cast::<CallbackContext>()) };
    ctx.emit(PwEvent::Error {
        stream_id: ctx.stream_id,
    });
}

/// An active `PipeWire` video source stream.
///
/// Dropping this stops and joins the `PipeWire` thread loop before releasing callback state.
pub struct PwStream {
    raw: *mut FwPwStream,
    // Dropped strictly after `fw_pw_stream_destroy` in `Drop`.
    ctx: *mut CallbackContext,
}

impl PwStream {
    /// Creates and connects a `PipeWire` video capture stream.
    ///
    /// # Errors
    /// Returns an error if `PipeWire` cannot be reached or stream creation fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "stream creation parameters mirror the C PipeWire shim"
    )]
    pub fn create(
        stream_id: u64,
        name: &str,
        width: u32,
        height: u32,
        framerate_num: u32,
        framerate_den: u32,
        enable_cursor_meta: bool,
        drm_device: u64,
        dmabuf_formats: &[DmabufFormat],
        sender: std::sync::mpsc::SyncSender<PwEvent>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> anyhow::Result<Self> {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            // SAFETY: `pw_init(NULL, NULL)` is called once before any PipeWire object is created.
            unsafe { fw_pw_global_init() };
        });
        let c_name = CString::new(name).unwrap_or_else(|_| CString::from(c"floaters-screencast"));
        let ffi_formats: Vec<FwPwDmabufFormat> = dmabuf_formats
            .iter()
            .map(|fmt| FwPwDmabufFormat {
                drm_fourcc: fmt.fourcc,
                modifiers: fmt.modifiers.as_ptr(),
                modifier_count: u32::try_from(fmt.modifiers.len()).unwrap_or(u32::MAX),
            })
            .collect();
        let ctx = Box::into_raw(Box::new(CallbackContext {
            stream_id,
            sender,
            wake,
        }));
        let callbacks = FwPwCallbacks {
            on_node_ready: cb_node_ready,
            on_streaming: cb_streaming,
            on_format_changed: cb_format_changed,
            on_buffer_added: cb_buffer_added,
            on_buffer_removed: cb_buffer_removed,
            on_process: cb_process,
            on_error: cb_error,
        };
        // SAFETY: `c_name`, `ffi_formats` and each modifier slice stay alive for the duration of
        // `fw_pw_stream_create` (which copies them); `ctx` stays alive until `Drop`.
        let raw = unsafe {
            fw_pw_stream_create(
                c_name.as_ptr(),
                width,
                height,
                framerate_num,
                framerate_den,
                enable_cursor_meta,
                drm_device,
                if ffi_formats.is_empty() {
                    ptr::null()
                } else {
                    ffi_formats.as_ptr()
                },
                u32::try_from(ffi_formats.len()).unwrap_or(0),
                callbacks,
                ctx.cast::<c_void>(),
            )
        };
        if raw.is_null() {
            // SAFETY: creation failed, so no PipeWire thread holds `ctx`.
            unsafe { drop(Box::from_raw(ctx)) };
            anyhow::bail!("connect PipeWire video stream (is PipeWire running?)");
        }
        Ok(Self { raw, ctx })
    }

    /// Updates stream dimensions and DMA-BUF formats after source resize.
    pub fn update_size(
        &self,
        width: u32,
        height: u32,
        drm_device: u64,
        dmabuf_formats: &[DmabufFormat],
    ) {
        let ffi_formats: Vec<FwPwDmabufFormat> = dmabuf_formats
            .iter()
            .map(|fmt| FwPwDmabufFormat {
                drm_fourcc: fmt.fourcc,
                modifiers: fmt.modifiers.as_ptr(),
                modifier_count: u32::try_from(fmt.modifiers.len()).unwrap_or(u32::MAX),
            })
            .collect();
        // SAFETY: `self.raw` is valid for the lifetime of `self`; `ffi_formats` is copied inside.
        unsafe {
            fw_pw_stream_update_size(
                self.raw,
                width,
                height,
                drm_device,
                if ffi_formats.is_empty() {
                    ptr::null()
                } else {
                    ffi_formats.as_ptr()
                },
                u32::try_from(ffi_formats.len()).unwrap_or(0),
            );
        }
    }

    /// Dequeues a free buffer ID from `PipeWire`, or `None` if no buffer is available yet.
    pub fn dequeue(&self) -> Option<u64> {
        // SAFETY: `self.raw` is valid and locks its own thread loop internally.
        let id = unsafe { fw_pw_stream_dequeue(self.raw) };
        (id != 0).then_some(id)
    }

    /// Queues a filled buffer back into `PipeWire` with timestamp, damage and optional cursor metadata.
    pub fn queue(
        &self,
        buf_id: u64,
        pts_ns: i64,
        damage: (i32, i32, u32, u32),
        cursor: Option<&CursorMeta>,
    ) -> bool {
        let cursor_ffi = cursor.map(|meta| {
            let (has_bitmap, bitmap_width, bitmap_height, bitmap_bgra, bitmap_len) =
                match &meta.bitmap {
                    Some((w, h, bytes)) => (
                        true,
                        *w,
                        *h,
                        bytes.as_ptr(),
                        u32::try_from(bytes.len()).unwrap_or(0),
                    ),
                    None => (false, 0, 0, ptr::null(), 0),
                };
            FwPwCursorMeta {
                valid: meta.valid,
                visible: meta.visible,
                x: meta.x,
                y: meta.y,
                hot_x: meta.hot_x,
                hot_y: meta.hot_y,
                has_bitmap,
                bitmap_width,
                bitmap_height,
                bitmap_bgra,
                bitmap_len,
            }
        });
        let cursor_ptr = cursor_ffi.as_ref().map_or(ptr::null(), ptr::from_ref);
        // SAFETY: `self.raw` is valid; `cursor_ptr` and its bitmap slice live through this call.
        let rc = unsafe {
            fw_pw_stream_queue(
                self.raw, buf_id, pts_ns, damage.0, damage.1, damage.2, damage.3, cursor_ptr,
            )
        };
        rc == 0
    }

    /// Returns a dequeued buffer to `PipeWire` without queuing a frame (e.g. after capture failure).
    pub fn return_buffer(&self, buf_id: u64) {
        // SAFETY: `self.raw` is valid.
        let _ = unsafe { fw_pw_stream_return(self.raw, buf_id) };
    }
}

impl Drop for PwStream {
    fn drop(&mut self) {
        // SAFETY: stops and joins the PipeWire thread loop before destroying `self.ctx`.
        unsafe {
            fw_pw_stream_destroy(self.raw);
        }
        // SAFETY: the PipeWire thread loop is stopped and joined, so no callback can dereference `ctx`.
        unsafe {
            drop(Box::from_raw(self.ctx));
        }
    }
}
