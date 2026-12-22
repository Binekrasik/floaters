//! Capturing the cursor beside a stream.
use super::{
    super::pipewire::CursorMeta, CaptureFrameTag, CaptureManager, DRM_FORMAT_ARGB8888,
    buffers::create_shm_wl_buffer,
};
use std::os::fd::OwnedFd;
use wayland_client::{
    QueueHandle,
    protocol::{wl_buffer::WlBuffer, wl_shm::WlShm},
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1,
    ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
    ext_image_copy_capture_frame_v1, ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
    ext_image_copy_capture_session_v1,
    ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
};

pub(super) struct CursorCaptureState {
    pub(super) session: ExtImageCopyCaptureCursorSessionV1,
    pub(super) capture_session: Option<ExtImageCopyCaptureSessionV1>,
    pub(super) buffer_size: Option<(u32, u32)>,
    pub(super) pending_size: Option<(u32, u32)>,
    pub(super) meta: CursorMeta,
    /// The last cursor image read, sent again when the cursor re-enters the source.
    pub(super) bitmap: Option<(u32, u32, Vec<u8>)>,
    /// A cursor frame should be queued. One frame stays queued while the stream runs, and the
    /// compositor completes it when the cursor image changes.
    pub(super) dirty: bool,
    pub(super) in_flight: Option<(ExtImageCopyCaptureFrameV1, CursorShmBuf)>,
}

pub(super) struct CursorShmBuf {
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

impl CaptureManager {
    pub(super) fn handle_cursor_capture_session_event<D>(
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

    pub(super) fn handle_cursor_frame_event<D>(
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
