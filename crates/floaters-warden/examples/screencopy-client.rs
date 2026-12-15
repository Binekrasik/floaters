//! Custom Wayland screencopy verification client for Floaters.
//!
//! Connects to `WAYLAND_DISPLAY`, verifies `wl_output` v4, `zwp_linux_dmabuf_v1`,
//! `ext-foreign-toplevel-list-v1`, `ext-image-capture-source-v1`, and
//! `ext-image-copy-capture-v1`, captures the primary output (SHM or DMA-BUF) or a named
//! toplevel window, optionally saves a PPM image, and prints JSON diagnostics to stdout.
#![expect(
    unsafe_code,
    reason = "example client uses mmap and GBM FFI to verify SHM and DMA-BUF capture buffers"
)]
use anyhow::{Context as _, Result, bail};
use std::{
    collections::HashMap,
    ffi::c_void,
    fs::File,
    io::Write as _,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};
use wayland_client::{
    Connection, Dispatch, Proxy as _, QueueHandle, WEnum,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::{self, WlOutput},
        wl_pointer::WlPointer,
        wl_registry,
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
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
            ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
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

const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    OutputShm,
    OutputDmabuf,
    WindowShm,
    Cursor,
}

struct OutputRecord {
    proxy: WlOutput,
    name: String,
    description: String,
    width: i32,
    height: i32,
}

struct ToplevelRecord {
    proxy: ExtForeignToplevelHandleV1,
    identifier: String,
    title: String,
    app_id: String,
    done: bool,
}

#[derive(Default)]
struct CaptureConstraints {
    size: Option<(u32, u32)>,
    shm_formats: Vec<u32>,
    dmabuf_device: Option<u64>,
    dmabuf_formats: Vec<(u32, Vec<u64>)>,
    done: bool,
    stopped: bool,
}

#[derive(Default)]
struct FrameResult {
    ready: bool,
    failed: Option<u32>,
    pts_ns: Option<u64>,
    damage: Vec<(i32, i32, i32, i32)>,
}

struct ClientState {
    outputs: HashMap<u32, OutputRecord>,
    output_order: Vec<u32>,
    toplevels: HashMap<u64, ToplevelRecord>,
    constraints: CaptureConstraints,
    frame: FrameResult,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClientState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, u32> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        key: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(record) = state.outputs.get_mut(key) {
            match event {
                wl_output::Event::Name { name } => record.name = name,
                wl_output::Event::Description { description } => record.description = description,
                wl_output::Event::Mode { width, height, .. } => {
                    record.width = width;
                    record.height = height;
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event
            && let Some(&tag) = toplevel.data::<u64>()
        {
            state.toplevels.insert(
                tag,
                ToplevelRecord {
                    proxy: toplevel,
                    identifier: String::new(),
                    title: String::new(),
                    app_id: String::new(),
                    done: false,
                },
            );
        }
    }

    wayland_client::event_created_child!(ClientState, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            NEXT.fetch_add(1, Ordering::Relaxed)
        })
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, u64> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        tag: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(rec) = state.toplevels.get_mut(tag) {
            match event {
                ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                    rec.identifier = identifier;
                }
                ext_foreign_toplevel_handle_v1::Event::Title { title } => rec.title = title,
                ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => rec.app_id = app_id,
                ext_foreign_toplevel_handle_v1::Event::Done => rec.done = true,
                ext_foreign_toplevel_handle_v1::Event::Closed => {
                    state.toplevels.remove(tag);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                state.constraints.size = Some((width, height));
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat { format } => {
                state.constraints.shm_formats.push(u32::from(format));
            }
            ext_image_copy_capture_session_v1::Event::DmabufDevice { device } => {
                if let Ok(bytes) = <[u8; 8]>::try_from(device.as_slice()) {
                    state.constraints.dmabuf_device = Some(u64::from_ne_bytes(bytes));
                }
            }
            ext_image_copy_capture_session_v1::Event::DmabufFormat { format, modifiers } => {
                let mods = modifiers
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .copied()
                    .map(u64::from_ne_bytes)
                    .collect();
                state.constraints.dmabuf_formats.push((format, mods));
            }
            ext_image_copy_capture_session_v1::Event::Done => state.constraints.done = true,
            ext_image_copy_capture_session_v1::Event::Stopped => state.constraints.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => state.frame.damage.push((x, y, width, height)),
            ext_image_copy_capture_frame_v1::Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                state.frame.pts_ns = Some(secs * 1_000_000_000 + u64::from(tv_nsec));
            }
            ext_image_copy_capture_frame_v1::Event::Ready => state.frame.ready = true,
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                state.frame.failed = Some(match reason {
                    WEnum::Value(val) => val as u32,
                    WEnum::Unknown(raw) => raw,
                });
            }
            _ => {}
        }
    }
}

macro_rules! noop_dispatch {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Dispatch<$ty, ()> for ClientState {
                fn event(
                    _: &mut Self,
                    _: &$ty,
                    _: <$ty as wayland_client::Proxy>::Event,
                    (): &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {}
            }
        )*
    };
}

noop_dispatch!(
    WlShm,
    WlShmPool,
    WlBuffer,
    ExtOutputImageCaptureSourceManagerV1,
    ExtForeignToplevelImageCaptureSourceManagerV1,
    ExtImageCaptureSourceV1,
    ExtImageCopyCaptureManagerV1,
    ZwpLinuxDmabufV1,
    ZwpLinuxBufferParamsV1,
    WlSeat,
    WlPointer,
    ExtImageCopyCaptureCursorSessionV1,
);

// Minimal GBM/libdrm FFI for DMA-BUF capture verification.
#[repr(C)]
struct GbmDevice {
    _private: [u8; 0],
}
#[repr(C)]
struct GbmBo {
    _private: [u8; 0],
}
#[repr(C)]
struct DrmDevice {
    nodes: *mut *mut libc::c_char,
    available_nodes: libc::c_int,
}

#[link(name = "drm")]
unsafe extern "C" {
    fn drmGetDeviceFromDevId(
        dev_id: libc::dev_t,
        flags: u32,
        device: *mut *mut DrmDevice,
    ) -> libc::c_int;
    fn drmFreeDevice(device: *mut *mut DrmDevice);
}

#[link(name = "gbm")]
unsafe extern "C" {
    fn gbm_create_device(fd: libc::c_int) -> *mut GbmDevice;
    fn gbm_device_destroy(gbm: *mut GbmDevice);
    fn gbm_bo_create_with_modifiers(
        gbm: *mut GbmDevice,
        width: u32,
        height: u32,
        format: u32,
        modifiers: *const u64,
        count: libc::c_uint,
    ) -> *mut GbmBo;
    fn gbm_bo_get_fd(bo: *mut GbmBo) -> libc::c_int;
    fn gbm_bo_get_stride(bo: *mut GbmBo) -> u32;
    fn gbm_bo_get_offset(bo: *mut GbmBo, plane: libc::c_int) -> u32;
    fn gbm_bo_get_modifier(bo: *mut GbmBo) -> u64;
    fn gbm_bo_map(
        bo: *mut GbmBo,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        flags: u32,
        stride: *mut u32,
        map_data: *mut *mut c_void,
    ) -> *mut c_void;
    fn gbm_bo_unmap(bo: *mut GbmBo, map_data: *mut c_void);
    fn gbm_bo_destroy(bo: *mut GbmBo);
}

const GBM_BO_TRANSFER_READ: u32 = 1;

fn save_ppm(path: &PathBuf, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
    let mut file = File::create(path)?;
    write!(file, "P6\n{width} {height}\n255\n")?;
    let mut rgb = Vec::with_capacity(usize::try_from(width * height * 3)?);
    for px in bgra.as_chunks::<4>().0 {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    file.write_all(&rgb)?;
    Ok(())
}

fn stream_duration(seconds: Option<f64>) -> Option<std::time::Duration> {
    seconds.map(std::time::Duration::from_secs_f64)
}

/// Keeps one pointer-cursor frame queued, as the `ScreenCast` portal does in cursor metadata
/// mode, and prints a JSON line with the size and a pixel hash of each completed frame until
/// `duration` passes.
fn stream_cursor(
    conn: &Connection,
    queue: &mut wayland_client::EventQueue<ClientState>,
    state: &mut ClientState,
    shm: &WlShm,
    session: &ExtImageCopyCaptureSessionV1,
    duration: Option<std::time::Duration>,
) -> Result<()> {
    use std::hash::{Hash as _, Hasher as _};
    let qh = queue.handle();
    let deadline = duration.map(|duration| std::time::Instant::now() + duration);
    while !state.constraints.done && !state.constraints.stopped {
        queue.blocking_dispatch(state)?;
    }
    loop {
        anyhow::ensure!(!state.constraints.stopped, "cursor session stopped");
        let (width, height) = state.constraints.size.context("missing buffer_size")?;
        let stride = width * 4;
        let len = usize::try_from(stride * height)?;
        let fd = rustix::fs::memfd_create(c"cursor-test", rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, u64::try_from(len)?)?;
        let pool = shm.create_pool(fd.as_fd(), i32::try_from(len)?, &qh, ());
        let buffer = pool.create_buffer(
            0,
            i32::try_from(width)?,
            i32::try_from(height)?,
            i32::try_from(stride)?,
            wl_shm::Format::Argb8888,
            &qh,
            (),
        );
        state.frame = FrameResult::default();
        let frame = session.create_frame(&qh, ());
        frame.attach_buffer(&buffer);
        frame.damage_buffer(0, 0, i32::try_from(width)?, i32::try_from(height)?);
        frame.capture();
        while !state.frame.ready && state.frame.failed.is_none() {
            conn.flush()?;
            let timeout = match deadline {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return Ok(());
                    }
                    i32::try_from(left.as_millis()).unwrap_or(i32::MAX)
                }
                None => -1,
            };
            if let Some(guard) = queue.prepare_read() {
                let mut readable = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `readable` is one initialized pollfd that outlives the call.
                if unsafe { libc::poll(&raw mut readable, 1, timeout) } > 0 {
                    guard.read()?;
                }
            }
            queue.dispatch_pending(state)?;
        }
        frame.destroy();
        // A new cursor size fails the frame with `buffer_constraints` (1); retry at the new size.
        if let Some(reason) = state.frame.failed.filter(|&reason| reason != 1) {
            bail!("cursor frame failed: {reason}");
        }
        if state.frame.ready {
            let mut pixels = vec![0u8; len];
            let mut offset = 0usize;
            while offset < len {
                let n = rustix::io::pread(&fd, &mut pixels[offset..], u64::try_from(offset)?)?;
                anyhow::ensure!(n > 0, "short pread");
                offset += n;
            }
            let mut hasher = std::hash::DefaultHasher::new();
            pixels.hash(&mut hasher);
            println!(
                "{}",
                serde_json::json!({"width": width, "height": height, "hash": hasher.finish()})
            );
            std::io::stdout().flush()?;
        }
        buffer.destroy();
        pool.destroy();
    }
}

/// Pixels of the probe's magenta (B, G, R, A byte order) in `pixels`.
fn count_magenta(pixels: &[u8]) -> u64 {
    let count = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[2] > 200 && px[1] < 60 && px[0] > 120)
        .count();
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// Magenta pixel count and the smallest x and y among them in a frame `width` pixels wide.
fn magenta_extent(pixels: &[u8], width: u32) -> [u64; 3] {
    let width = usize::try_from(width).unwrap_or(usize::MAX).max(1);
    let mut extent = [0, u64::MAX, u64::MAX];
    for (index, px) in pixels.as_chunks::<4>().0.iter().enumerate() {
        if px[2] > 200 && px[1] < 60 && px[0] > 120 {
            extent[0] += 1;
            extent[1] = extent[1].min(u64::try_from(index % width).unwrap_or(u64::MAX));
            extent[2] = extent[2].min(u64::try_from(index / width).unwrap_or(u64::MAX));
        }
    }
    extent
}

#[expect(
    clippy::too_many_lines,
    reason = "self-contained CLI verification example"
)]
fn main() -> Result<()> {
    let mut mode = Mode::OutputShm;
    let mut title_filter: Option<String> = None;
    let mut save_path: Option<PathBuf> = None;
    let mut duration_secs: Option<f64> = None;
    let mut paint_cursors = false;
    let mut shm_format = wl_shm::Format::Argb8888;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mode" => {
                mode = match args.next().as_deref() {
                    Some("output-shm") => Mode::OutputShm,
                    Some("output-dmabuf") => Mode::OutputDmabuf,
                    Some("window-shm") => Mode::WindowShm,
                    Some("cursor") => Mode::Cursor,
                    other => bail!("unknown --mode {other:?}"),
                };
            }
            "--title" => title_filter = Some(args.next().context("--title needs a value")?),
            "--save" => {
                save_path = Some(PathBuf::from(args.next().context("--save needs a path")?));
            }
            "--duration" => {
                duration_secs = Some(
                    args.next()
                        .context("--duration needs seconds")?
                        .parse::<f64>()
                        .context("invalid --duration")?,
                );
            }
            "--paint-cursors" => paint_cursors = true,
            "--shm-format" => {
                shm_format = match args.next().as_deref() {
                    Some("argb8888") => wl_shm::Format::Argb8888,
                    Some("xrgb8888") => wl_shm::Format::Xrgb8888,
                    Some("abgr8888") => wl_shm::Format::Abgr8888,
                    Some("xbgr8888") => wl_shm::Format::Xbgr8888,
                    other => bail!("unknown --shm-format {other:?}"),
                };
            }
            other => bail!("unknown arg {other:?}"),
        }
    }

    let conn = Connection::connect_to_env().context("connect to WAYLAND_DISPLAY")?;
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn)?;
    let qh = queue.handle();

    let shm = globals
        .bind::<WlShm, _, _>(&qh, 1..=1, ())
        .context("wl_shm")?;
    let dmabuf = globals
        .bind::<ZwpLinuxDmabufV1, _, _>(&qh, 1..=4, ())
        .context("zwp_linux_dmabuf_v1")?;
    let _toplevel_list = globals
        .bind::<ExtForeignToplevelListV1, _, _>(&qh, 1..=1, ())
        .context("ext_foreign_toplevel_list_v1")?;
    let output_src_mgr = globals
        .bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(&qh, 1..=1, ())
        .context("ext_output_image_capture_source_manager_v1")?;
    let toplevel_src_mgr = globals
        .bind::<ExtForeignToplevelImageCaptureSourceManagerV1, _, _>(&qh, 1..=1, ())
        .context("ext_foreign_toplevel_image_capture_source_manager_v1")?;
    let capture_mgr = globals
        .bind::<ExtImageCopyCaptureManagerV1, _, _>(&qh, 1..=1, ())
        .context("ext_image_copy_capture_manager_v1")?;

    let mut state = ClientState {
        outputs: HashMap::new(),
        output_order: Vec::new(),
        toplevels: HashMap::new(),
        constraints: CaptureConstraints::default(),
        frame: FrameResult::default(),
    };

    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            anyhow::ensure!(
                global.version >= 4,
                "expected wl_output v4, got v{}",
                global.version
            );
            let output: WlOutput = globals.registry().bind(global.name, 4, &qh, global.name);
            state.outputs.insert(
                global.name,
                OutputRecord {
                    proxy: output,
                    name: String::new(),
                    description: String::new(),
                    width: 0,
                    height: 0,
                },
            );
            state.output_order.push(global.name);
        }
    }

    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let source = match mode {
        Mode::OutputShm | Mode::OutputDmabuf | Mode::Cursor => {
            let first = *state.output_order.first().context("no wl_output found")?;
            let out = state.outputs.get(&first).context("primary output")?;
            anyhow::ensure!(!out.name.is_empty(), "wl_output v4 missing name");
            output_src_mgr.create_source(&out.proxy, &qh, ())
        }
        Mode::WindowShm => {
            let want = title_filter.as_deref().unwrap_or("");
            let rec = state
                .toplevels
                .values()
                .find(|t| t.done && (want.is_empty() || t.title.contains(want)))
                .with_context(|| format!("no foreign toplevel matching {want:?}"))?;
            anyhow::ensure!(!rec.identifier.is_empty(), "toplevel missing identifier");
            toplevel_src_mgr.create_source(&rec.proxy, &qh, ())
        }
    };

    if mode == Mode::Cursor {
        let seat = globals
            .bind::<WlSeat, _, _>(&qh, 1..=7, ())
            .context("wl_seat")?;
        let pointer = seat.get_pointer(&qh, ());
        let cursor = capture_mgr.create_pointer_cursor_session(&source, &pointer, &qh, ());
        let session = cursor.get_capture_session(&qh, ());
        return stream_cursor(
            &conn,
            &mut queue,
            &mut state,
            &shm,
            &session,
            stream_duration(duration_secs),
        );
    }

    let options = if paint_cursors {
        CaptureOptions::PaintCursors
    } else {
        CaptureOptions::empty()
    };
    let session = capture_mgr.create_session(&source, options, &qh, ());
    while !state.constraints.done && !state.constraints.stopped {
        queue.blocking_dispatch(&mut state)?;
    }
    anyhow::ensure!(!state.constraints.stopped, "capture session stopped early");
    let (width, height) = state.constraints.size.context("missing buffer_size")?;
    anyhow::ensure!(
        !state.constraints.shm_formats.is_empty(),
        "missing shm_format"
    );
    anyhow::ensure!(
        state.constraints.dmabuf_device.is_some(),
        "missing dmabuf_device"
    );
    anyhow::ensure!(
        !state.constraints.dmabuf_formats.is_empty(),
        "missing dmabuf_format"
    );

    let stream_duration = stream_duration(duration_secs);
    let stream_start = std::time::Instant::now();
    let mut frames_captured = 0u64;
    // Magenta pixel count and top-left corner of each streamed SHM frame, to spot frames that
    // lose moving content or show it out of order.
    let mut frame_magenta: Vec<[u64; 3]> = Vec::new();

    let pixels: Vec<u8> = match mode {
        Mode::Cursor => bail!("cursor captures stream from stream_cursor"),
        Mode::OutputShm | Mode::WindowShm => {
            let stride = width * 4;
            let len = usize::try_from(stride * height)?;
            let fd = rustix::fs::memfd_create(c"screencopy-test", rustix::fs::MemfdFlags::CLOEXEC)?;
            rustix::fs::ftruncate(&fd, u64::try_from(len)?)?;
            let pool = shm.create_pool(fd.as_fd(), i32::try_from(len)?, &qh, ());
            let buffer = pool.create_buffer(
                0,
                i32::try_from(width)?,
                i32::try_from(height)?,
                i32::try_from(stride)?,
                shm_format,
                &qh,
                (),
            );
            loop {
                state.frame = FrameResult::default();
                let frame = session.create_frame(&qh, ());
                frame.attach_buffer(&buffer);
                frame.damage_buffer(0, 0, i32::try_from(width)?, i32::try_from(height)?);
                frame.capture();
                conn.flush()?;
                while !state.frame.ready && state.frame.failed.is_none() {
                    queue.blocking_dispatch(&mut state)?;
                }
                anyhow::ensure!(
                    state.frame.ready,
                    "SHM frame failed: {:?}",
                    state.frame.failed
                );
                frames_captured += 1;
                frame.destroy();
                if stream_duration.is_some() {
                    let mut buf = vec![0u8; len];
                    let mut offset = 0usize;
                    while offset < len {
                        let n = rustix::io::pread(&fd, &mut buf[offset..], u64::try_from(offset)?)?;
                        anyhow::ensure!(n > 0, "short pread");
                        offset += n;
                    }
                    frame_magenta.push(magenta_extent(&buf, width));
                }
                if stream_duration.is_none_or(|d| stream_start.elapsed() >= d) {
                    break;
                }
            }
            let mut buf = vec![0u8; len];
            let mut offset = 0usize;
            while offset < len {
                let n = rustix::io::pread(&fd, &mut buf[offset..], u64::try_from(offset)?)?;
                anyhow::ensure!(n > 0, "short pread");
                offset += n;
            }
            buffer.destroy();
            pool.destroy();
            buf
        }
        Mode::OutputDmabuf => {
            let dev_t = state.constraints.dmabuf_device.context("dmabuf_device")?;
            let mut drm_dev: *mut DrmDevice = ptr::null_mut();
            // SAFETY: libdrm returns an allocated device struct freed below with `drmFreeDevice`.
            let rc = unsafe { drmGetDeviceFromDevId(dev_t, 0, &raw mut drm_dev) };
            anyhow::ensure!(
                rc == 0 && !drm_dev.is_null(),
                "drmGetDeviceFromDevId failed"
            );
            // SAFETY: `drm_dev` is non-null and initialized by `drmGetDeviceFromDevId`.
            let (nodes, avail) = unsafe {
                let dev = &*drm_dev;
                (dev.nodes, dev.available_nodes)
            };
            let node_slot = if (avail & (1 << 2)) != 0 {
                nodes.wrapping_add(2)
            } else {
                nodes
            };
            // SAFETY: `node_slot` points to an entry in libdrm's node array (`DRM_NODE_RENDER` or `DRM_NODE_PRIMARY`).
            let path_ptr = unsafe { *node_slot };
            // SAFETY: libdrm guarantees available node entries are NUL-terminated C strings.
            let render_path = unsafe { std::ffi::CStr::from_ptr(path_ptr) }.to_owned();
            // SAFETY: paired with `drmGetDeviceFromDevId`.
            unsafe { drmFreeDevice(&raw mut drm_dev) };
            let drm_fd = rustix::fs::open(
                render_path.as_c_str(),
                rustix::fs::OFlags::RDWR | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )?;
            // SAFETY: `drm_fd` is an open DRM render node fd.
            let gbm = unsafe { gbm_create_device(drm_fd.as_raw_fd()) };
            anyhow::ensure!(!gbm.is_null(), "gbm_create_device failed");
            let fourcc = if state
                .constraints
                .dmabuf_formats
                .iter()
                .any(|(f, _)| *f == DRM_FORMAT_ARGB8888)
            {
                DRM_FORMAT_ARGB8888
            } else {
                DRM_FORMAT_XRGB8888
            };
            let linear = [DRM_FORMAT_MOD_LINEAR];
            // SAFETY: `gbm` is valid; allocates a linear renderable BO so we can map and inspect pixels.
            let bo = unsafe {
                gbm_bo_create_with_modifiers(gbm, width, height, fourcc, linear.as_ptr(), 1)
            };
            anyhow::ensure!(!bo.is_null(), "gbm_bo_create_with_modifiers(LINEAR) failed");
            // SAFETY: `bo` is non-null and owned by this function.
            let bo_fd_raw = unsafe { gbm_bo_get_fd(bo) };
            // SAFETY: `bo` is non-null.
            let stride = unsafe { gbm_bo_get_stride(bo) };
            // SAFETY: `bo` is non-null.
            let offset = unsafe { gbm_bo_get_offset(bo, 0) };
            // SAFETY: `bo` is non-null.
            let modifier = unsafe { gbm_bo_get_modifier(bo) };
            anyhow::ensure!(bo_fd_raw >= 0, "gbm_bo_get_fd failed");
            // SAFETY: `gbm_bo_get_fd` returns a newly owned prime fd.
            let bo_fd = unsafe { OwnedFd::from_raw_fd(bo_fd_raw) };
            let params = dmabuf.create_params(&qh, ());
            params.add(
                bo_fd.as_fd(),
                0,
                offset,
                stride,
                u32::try_from(modifier >> 32).unwrap_or(0),
                u32::try_from(modifier & 0xffff_ffff).unwrap_or(0),
            );
            let buffer = params.create_immed(
                i32::try_from(width)?,
                i32::try_from(height)?,
                fourcc,
                DmabufFlags::empty(),
                &qh,
                (),
            );
            params.destroy();
            loop {
                state.frame = FrameResult::default();
                let frame = session.create_frame(&qh, ());
                frame.attach_buffer(&buffer);
                frame.damage_buffer(0, 0, i32::try_from(width)?, i32::try_from(height)?);
                frame.capture();
                conn.flush()?;
                while !state.frame.ready && state.frame.failed.is_none() {
                    queue.blocking_dispatch(&mut state)?;
                }
                anyhow::ensure!(
                    state.frame.ready,
                    "DMA-BUF frame failed: {:?}",
                    state.frame.failed
                );
                frames_captured += 1;
                frame.destroy();
                if stream_duration.is_none_or(|d| stream_start.elapsed() >= d) {
                    break;
                }
            }
            let mut map_stride = 0u32;
            let mut map_data: *mut c_void = ptr::null_mut();
            // SAFETY: `bo` is linear and GPU rendering completed before `ready`.
            let mapped = unsafe {
                gbm_bo_map(
                    bo,
                    0,
                    0,
                    width,
                    height,
                    GBM_BO_TRANSFER_READ,
                    &raw mut map_stride,
                    &raw mut map_data,
                )
            };
            anyhow::ensure!(!mapped.is_null(), "gbm_bo_map failed");
            let row_bytes = usize::try_from(width * 4)?;
            let mut out_bytes = vec![0u8; usize::try_from(width * height * 4)?];
            for y in 0..usize::try_from(height)? {
                let src = mapped
                    .cast::<u8>()
                    .wrapping_add(y * usize::try_from(map_stride)?);
                let dst = out_bytes.as_mut_ptr().wrapping_add(y * row_bytes);
                // SAFETY: mapped buffer has at least `height * map_stride` readable bytes and
                // `out_bytes` has `height * row_bytes` non-overlapping writable bytes.
                unsafe {
                    ptr::copy_nonoverlapping(src, dst, row_bytes);
                }
            }
            // SAFETY: paired with `gbm_bo_map`.
            unsafe { gbm_bo_unmap(bo, map_data) };
            // SAFETY: paired with `gbm_bo_create_with_modifiers`.
            unsafe { gbm_bo_destroy(bo) };
            // SAFETY: paired with `gbm_create_device`.
            unsafe { gbm_device_destroy(gbm) };
            buffer.destroy();
            out_bytes
        }
    };
    let elapsed_s = stream_start.elapsed().as_secs_f64().max(1e-6);

    if let Some(path) = &save_path {
        save_ppm(path, width, height, &pixels)?;
    }

    let magenta = count_magenta(&pixels);
    let total = u64::from(width) * u64::from(height);
    let output_names: Vec<&str> = state
        .output_order
        .iter()
        .filter_map(|k| state.outputs.get(k).map(|o| o.name.as_str()))
        .collect();
    let toplevel_titles: Vec<&str> = state
        .toplevels
        .values()
        .filter(|t| t.done)
        .map(|t| t.title.as_str())
        .collect();

    println!(
        "{}",
        serde_json::json!({
            "width": width,
            "height": height,
            "outputs": output_names,
            "toplevels": toplevel_titles,
            "shm_formats": state.constraints.shm_formats.len(),
            "dmabuf_formats": state.constraints.dmabuf_formats.len(),
            "pts_ns": state.frame.pts_ns,
            "frames_captured": frames_captured,
            "capture_fps": f64::from(u32::try_from(frames_captured).unwrap_or(u32::MAX)) / elapsed_s,
            "magenta_pixels": magenta,
            "frame_magenta": frame_magenta,
            "total_pixels": total,
        })
    );

    session.destroy();
    source.destroy();
    Ok(())
}
