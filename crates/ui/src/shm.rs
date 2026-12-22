//! Buffers drawn by the CPU into shared memory, for surfaces that don't use a GPU.
use smithay_client_toolkit::shm::{
    CreatePoolError, Shm,
    slot::{ActivateSlotError, Buffer, CreateBufferError, SlotPool},
};
use thornyui::{
    Rgba, Scene,
    software::{ChannelOrder, render_into},
};
use wayland_client::{
    Proxy as _,
    protocol::{wl_shm, wl_surface},
};

/// The most buffers a surface rotates between.
const MAX_BUFFERS: usize = 3;

/// Why a frame wasn't attached.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The compositor still reads every buffer. It wakes the client when it releases one.
    #[error("the compositor holds every buffer")]
    Busy,
    /// No frame has this size in pixels.
    #[error("a frame can't be {0} by {1} pixels")]
    Size(u32, u32),
    /// Shared memory couldn't be allocated.
    #[error("allocate shared memory: {0}")]
    Pool(#[from] CreatePoolError),
    /// The buffer couldn't be created.
    #[error("create a shared memory buffer: {0}")]
    Buffer(#[from] CreateBufferError),
    /// The buffer couldn't be marked as in use.
    #[error("attach a shared memory buffer: {0}")]
    Attach(#[from] ActivateSlotError),
}

/// The buffers of one surface; empty until the first frame. Dropping it leaves the frame the
/// compositor shows intact.
#[derive(Debug, Default)]
pub struct Buffers(Option<State>);

#[derive(Debug)]
struct State {
    pool: SlotPool,
    buffers: Vec<Buffer>,
    size: (u32, u32),
}

impl Buffers {
    /// Draws `scene` over `background` at `size` pixels, attaches it to `surface` and damages all
    /// of it. The caller commits.
    ///
    /// # Errors
    /// See [`Error`]. The surface then keeps its state, and [`Error::Busy`] is worth retrying.
    pub fn attach(
        &mut self,
        shm: &Shm,
        surface: &wl_surface::WlSurface,
        size: (u32, u32),
        scene: &Scene,
        background: Rgba,
    ) -> Result<(), Error> {
        self.attach_at(shm, surface, size, (0, 0), scene, background)
    }

    /// [`attach`](Self::attach), moving the surface's content by `offset` logical pixels, as a
    /// drag icon does to sit under the pointer.
    ///
    /// # Errors
    /// As for [`attach`](Self::attach).
    pub fn attach_at(
        &mut self,
        shm: &Shm,
        surface: &wl_surface::WlSurface,
        size: (u32, u32),
        offset: (i32, i32),
        scene: &Scene,
        background: Rgba,
    ) -> Result<(), Error> {
        let layout = Layout::new(size)?;
        if self.0.as_ref().is_none_or(|buffers| buffers.size != size) {
            self.0 = Some(State {
                pool: SlotPool::new(layout.bytes, shm)?,
                buffers: Vec::new(),
                size,
            });
        }
        let Some(State { pool, buffers, .. }) = &mut self.0 else {
            return Err(Error::Busy);
        };
        let free = buffers
            .iter()
            .position(|buffer| buffer.canvas(pool).is_some());
        let index = match free {
            Some(index) => index,
            None if buffers.len() < MAX_BUFFERS => {
                let (buffer, _) = pool.create_buffer(
                    layout.width,
                    layout.height,
                    layout.stride,
                    wl_shm::Format::Argb8888,
                )?;
                buffers.push(buffer);
                buffers.len() - 1
            }
            None => return Err(Error::Busy),
        };
        let buffer = &buffers[index];
        // The slot is rounded up to 64 bytes, and the renderer takes exactly one frame's pixels.
        let canvas = buffer
            .canvas(pool)
            .and_then(|canvas| canvas.get_mut(..layout.bytes))
            .ok_or(Error::Busy)?;
        if !render_into(
            scene,
            size.0,
            size.1,
            background,
            canvas,
            ChannelOrder::Bgra,
        ) {
            return Err(Error::Size(size.0, size.1));
        }
        buffer.activate()?;
        if surface.version() >= wl_surface::REQ_OFFSET_SINCE {
            surface.attach(Some(buffer.wl_buffer()), 0, 0);
            if offset != (0, 0) {
                surface.offset(offset.0, offset.1);
            }
        } else {
            surface.attach(Some(buffer.wl_buffer()), offset.0, offset.1);
        }
        surface.damage_buffer(0, 0, layout.width, layout.height);
        Ok(())
    }
}

/// A frame of 4-byte pixels without padding between rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    width: i32,
    height: i32,
    stride: i32,
    bytes: usize,
}

impl Layout {
    fn new((width, height): (u32, u32)) -> Result<Self, Error> {
        let layout = || {
            let (width, height) = (i32::try_from(width).ok()?, i32::try_from(height).ok()?);
            let stride = width.checked_mul(4)?;
            // The protocol counts a pool's bytes in an i32 too.
            let bytes = usize::try_from(stride.checked_mul(height)?).ok()?;
            (bytes > 0).then_some(Self {
                width,
                height,
                stride,
                bytes,
            })
        };
        layout().ok_or(Error::Size(width, height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_have_a_size_shared_memory_can_hold() {
        assert_eq!(
            Layout::new((3, 5)).ok(),
            Some(Layout {
                width: 3,
                height: 5,
                stride: 12,
                bytes: 60,
            })
        );
        for size in [
            (0, 5),
            (5, 0),
            (u32::MAX, 1),
            (1 << 29, 1),
            (1 << 15, 1 << 15),
        ] {
            assert!(
                matches!(Layout::new(size), Err(Error::Size(..))),
                "{size:?}"
            );
        }
    }
}
