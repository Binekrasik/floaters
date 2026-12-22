//! Client buffers handed to the compositor.
use super::{
    CaptureManager, DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888,
    DRM_FORMAT_XRGB8888,
};
use std::os::fd::{AsFd, OwnedFd};
use wayland_client::{
    QueueHandle,
    protocol::{wl_buffer::WlBuffer, wl_shm, wl_shm::WlShm},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    Flags as DmabufFlags, ZwpLinuxBufferParamsV1,
};

pub(super) struct StreamWlBuffer {
    pub(super) wl_buffer: WlBuffer,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl Drop for StreamWlBuffer {
    fn drop(&mut self) {
        self.wl_buffer.destroy();
    }
}

impl CaptureManager {
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors zwp_linux_buffer_params_v1.add + create_immed parameters"
    )]
    pub(super) fn create_dmabuf_wl_buffer<D>(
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
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors wl_shm_pool.create_buffer parameters"
)]
pub(super) fn create_shm_wl_buffer<D>(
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

pub(super) fn union_rect(a: (i32, i32, u32, u32), b: (i32, i32, u32, u32)) -> (i32, i32, u32, u32) {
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
