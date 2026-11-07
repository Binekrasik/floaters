//! Layer surfaces presented from CPU-painted pixels through `wl_shm`.
//!
//! The shell paints every frame on the CPU, so it submits no GPU work: the compositor
//! uploads the shared memory on its own composition queue. Each surface keeps at most
//! [`MAX_BUFFERS`] buffers, damages only the rectangle that differs from the previous
//! commit, skips commits that change no pixels, and waits for the frame callback of its
//! last commit before committing again.
use anyhow::{Context, Result, bail};
use smithay_client_toolkit::{
    shell::{WaylandSurface, wlr_layer::LayerSurface},
    shm::{
        Shm,
        slot::{Buffer, SlotPool},
    },
};
use std::cell::Cell;
use wayland_client::{
    Proxy, QueueHandle,
    protocol::{wl_output::WlOutput, wl_shm},
};

/// Buffers per surface; a third covers a compositor that still holds the previous two.
const MAX_BUFFERS: usize = 3;

pub(crate) struct LayerWindow {
    pub(crate) layer: LayerSurface,
    pub(crate) size: Cell<(u32, u32)>,
}

pub(crate) struct Surface {
    pool: Option<SlotPool>,
    buffers: Vec<Buffer>,
    /// Pixels and size of the last commit, the base for the next commit's damage.
    presented: Option<((u32, u32), Vec<u8>)>,
    /// Whether the last commit's frame callback is outstanding.
    frame_pending: bool,
    pub(crate) window: LayerWindow,
    pub(crate) output: WlOutput,
    pub(crate) dirty: bool,
    pub(crate) taskbar_layout: Option<floaters_ipc::TaskbarLayout>,
}

impl Surface {
    pub(crate) fn new(layer: LayerSurface, output: WlOutput) -> Self {
        Self {
            pool: None,
            buffers: Vec::new(),
            presented: None,
            frame_pending: false,
            window: LayerWindow {
                layer,
                size: Cell::new((0, 0)),
            },
            output,
            dirty: true,
            taskbar_layout: None,
        }
    }

    pub(crate) fn configure(&mut self, size: (u32, u32)) -> Result<()> {
        if size.0 == 0
            || size.1 == 0
            || size.0 > 16_384
            || size.1 > 4096
            || u64::from(size.0) * u64::from(size.1) > 8_388_608
        {
            bail!("shell surface size exceeds 16384 by 4096 or 8 million pixels: {size:?}");
        }
        self.window.size.set(size);
        // A configure must be answered with a commit even when the pixels are unchanged.
        self.presented = None;
        self.dirty = true;
        Ok(())
    }

    /// Whether a new frame may be committed now. Painting a frame that cannot be committed
    /// would be wasted work; the frame callback wakes the event loop when it can.
    pub(crate) fn can_draw(&self) -> bool {
        !self.frame_pending
    }

    /// Records the compositor's frame callback for this surface's last commit.
    pub(crate) fn frame_done(&mut self) {
        self.frame_pending = false;
    }

    /// Commits `pixels`, premultiplied ARGB8888 rows of the configured size. Returns false
    /// when every buffer is still held by the compositor and the caller must retry.
    pub(crate) fn draw(
        &mut self,
        pixels: &[u8],
        shm: &Shm,
        queue: &QueueHandle<crate::Shell>,
    ) -> Result<bool> {
        let size = self.window.size.get();
        let stride = size.0.checked_mul(4).context("shell row size")?;
        let length = usize::try_from(u64::from(stride) * u64::from(size.1))?;
        if pixels.len() != length {
            bail!("shell canvas has {} bytes, expected {length}", pixels.len());
        }
        let damage = match &self.presented {
            Some((presented, previous)) if *presented == size => {
                let Some(damage) = changed_rect(previous, pixels, size) else {
                    self.dirty = false;
                    return Ok(true);
                };
                damage
            }
            _ => [0, 0, size.0, size.1],
        };
        let pool = match &mut self.pool {
            Some(pool) => pool,
            None => self.pool.insert(
                SlotPool::new(length.saturating_mul(2), shm).context("create shell pixel pool")?,
            ),
        };
        let (width, height, stride) = (
            i32::try_from(size.0)?,
            i32::try_from(size.1)?,
            i32::try_from(stride)?,
        );
        self.buffers.retain(|buffer| {
            buffer.height() == height && buffer.stride() == stride && buffer.wl_buffer().is_alive()
        });
        let index = if let Some(index) = self
            .buffers
            .iter()
            .position(|buffer| buffer.canvas(pool).is_some())
        {
            index
        } else if self.buffers.len() < MAX_BUFFERS {
            let (buffer, _) = pool
                .create_buffer(width, height, stride, wl_shm::Format::Argb8888)
                .context("create shell pixel buffer")?;
            self.buffers.push(buffer);
            self.buffers.len() - 1
        } else {
            return Ok(false);
        };
        let buffer = &self.buffers[index];
        buffer
            .canvas(pool)
            .context("released shell buffer has no canvas")?
            .copy_from_slice(pixels);
        let surface = self.window.layer.wl_surface();
        buffer
            .attach_to(surface)
            .context("attach shell pixel buffer")?;
        let [x, y, w, h] = damage.map(|value| i32::try_from(value).unwrap_or(i32::MAX));
        surface.damage_buffer(x, y, w, h);
        surface.frame(queue, surface.clone());
        surface.commit();
        self.frame_pending = true;
        match &mut self.presented {
            Some((presented, previous)) if *presented == size => previous.copy_from_slice(pixels),
            _ => self.presented = Some((size, pixels.to_vec())),
        }
        self.dirty = false;
        Ok(true)
    }
}

/// The smallest `[x, y, width, height]` covering every pixel that differs between two
/// frames of `size`, or `None` when they are identical.
fn changed_rect(previous: &[u8], current: &[u8], size: (u32, u32)) -> Option<[u32; 4]> {
    let row = usize::try_from(size.0).ok()?.checked_mul(4)?;
    if row == 0 {
        return None;
    }
    let mut bounds: Option<[usize; 4]> = None;
    for (y, (before, after)) in previous
        .chunks_exact(row)
        .zip(current.chunks_exact(row))
        .enumerate()
    {
        if before == after {
            continue;
        }
        let first = before.iter().zip(after).position(|(a, b)| a != b)? / 4;
        let last = before.iter().zip(after).rposition(|(a, b)| a != b)? / 4;
        bounds = Some(match bounds {
            None => [first, y, last, y],
            Some([left, top, right, _]) => [left.min(first), top, right.max(last), y],
        });
    }
    let [left, top, right, bottom] = bounds?;
    Some([
        u32::try_from(left).ok()?,
        u32::try_from(top).ok()?,
        u32::try_from(right - left + 1).ok()?,
        u32::try_from(bottom - top + 1).ok()?,
    ])
}

#[cfg(test)]
mod tests {
    use super::changed_rect;

    #[test]
    fn damage_covers_exactly_the_changed_pixels() {
        let size = (5, 4);
        let previous = vec![0u8; 5 * 4 * 4];
        assert_eq!(changed_rect(&previous, &previous, size), None);
        let mut current = previous.clone();
        // Pixel (1, 1), alpha byte only, and pixel (3, 2), first byte only.
        current[(5 + 1) * 4 + 3] = 9;
        current[(2 * 5 + 3) * 4] = 9;
        assert_eq!(changed_rect(&previous, &current, size), Some([1, 1, 3, 2]));
        current[(3 * 5 + 4) * 4 + 1] = 9;
        assert_eq!(changed_rect(&previous, &current, size), Some([1, 1, 4, 3]));
    }
}
