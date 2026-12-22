//! Converting pixels into client shared memory, partly on a worker thread.
use super::{
    constraints::SHM_FORMATS, handles::SessionId, service::StartedCapture, session::InFlightCapture,
};
use crate::{scene::SurfaceBuffer, state::State};
use anyhow::{Context as _, Result};
use floaters_vulkan::{OffscreenBuffer, ReadbackBuffer};
use smithay::{
    backend::{allocator::Fourcc, renderer::sync::SyncPoint},
    reexports::{
        calloop::{
            channel as calloop_channel,
            channel::{Channel, Event as ChannelEvent, Sender as CalloopSender},
        },
        wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm},
    },
    wayland::shm::{BufferData, with_buffer_contents_mut},
};
use std::{os::fd::OwnedFd, sync::mpsc, thread};

/// Bounded in-flight queue depth for the off-thread SHM copy worker.
const SHM_WORKER_QUEUE_CAP: usize = 32;

pub(super) struct ShmJob {
    pub(super) job_id: u64,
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

pub(super) struct ShmJobResult {
    pub(super) job_id: u64,
    pub(super) session_id: SessionId,
    pub(super) frame_id: u64,
    pub(super) result: Result<(), String>,
}

/// Owns the persistently mapped readback buffer and surface guards for an in-flight SHM worker job
/// so they are never reused or dropped while the worker thread reads them.
pub(super) struct PinnedShmReadback {
    pub(super) size: (u32, u32),
    pub(super) readback: ReadbackBuffer,
    pub(super) offscreen: Option<OffscreenBuffer>,
    _guards: Vec<SurfaceBuffer>,
}

/// Dedicated background thread that waits for capture transfer sync-files and copies/converts
/// persistently mapped `HOST_CACHED` readback pixels into client `wl_shm` pools without touching
/// the compositor main thread.
pub(super) struct ShmWorker {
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

    pub(super) fn submit(&self, job: ShmJob) -> Result<(), &'static str> {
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

impl State {
    pub(super) fn ensure_shm_worker(&mut self) -> Result<()> {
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

    #[expect(
        clippy::too_many_arguments,
        reason = "Assembles an off-thread SHM job together with its pinned host readback ownership"
    )]
    pub(super) fn build_shm_worker_capture(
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
}

pub(super) fn validate_shm_buffer(spec: BufferData, pool_len: usize, expected: (u32, u32)) -> bool {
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
