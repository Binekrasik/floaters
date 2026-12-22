//! Images the engine creates, imports and fills from client memory.
use super::{
    Engine,
    barrier::{barrier, color_layers},
    blur,
    flight::Flight,
    formats::pixel_len,
    image::{Image, Role, create_image},
};
use crate::Error;
use ash::vk;
use smithay::{
    backend::allocator::{Buffer as _, Format, Fourcc, dmabuf::Dmabuf, format::FormatSet},
    utils::{Buffer, Rectangle, Size},
};
use std::rc::{Rc, Weak};

impl Engine {
    /// The formats to advertise. Modifiers with compression metadata planes import as well, for
    /// clients that pick a modifier from their own driver, but clients aren't steered to them.
    pub(crate) fn dmabuf_formats(&self, target: bool) -> FormatSet {
        self.formats
            .iter()
            .filter(|format| format.planes == 1 && format.supports(target))
            .map(|format| format.format)
            .collect()
    }
    /// Whether DMA-BUFs of `format` import as render targets.
    pub(crate) fn renders_to(&self, format: Format) -> bool {
        self.formats
            .iter()
            .any(|known| known.format == format && known.supports(true))
    }
    pub(crate) fn create_image(
        &self,
        format: Fourcc,
        size: Size<i32, Buffer>,
    ) -> Result<Rc<Image>, Error> {
        create_image(&self.device, format, size, None, Role::Target, None)
    }
    /// An image that [`Draw::Blur`](crate::ffi::Draw::Blur) can capture a `width` by `height` region into and that
    /// quads can sample, on every lane.
    pub(crate) fn create_backdrop_image(
        &self,
        width: u32,
        height: u32,
    ) -> Result<Rc<Image>, Error> {
        blur::create_capture(&self.device, width, height)
    }
    pub(crate) fn import_dma(&mut self, dma: &Dmabuf, target: bool) -> Result<Rc<Image>, Error> {
        let Some(format) = self
            .formats
            .iter()
            .find(|format| format.format == dma.format() && format.supports(target))
        else {
            return Err(Error::Unsupported("DMA-BUF format/modifier or usage"));
        };
        let (role, dma_usage) = if !target {
            (Role::Texture, Some(format.texture_flags))
        } else if format.readable {
            (Role::Target, Some(format.target_flags))
        } else {
            (Role::UnreadableTarget, Some(format.target_flags))
        };
        if u32::try_from(dma.num_planes()) != Ok(format.planes) {
            return Err(Error::Invalid("DMA-BUF plane count for its modifier"));
        }
        if !target {
            let key = dma.weak();
            if let Some(pos) = self.dma_cache.iter().position(|(weak, _)| *weak == key) {
                let entry = self.dma_cache.remove(pos);
                let image = Rc::clone(&entry.1);
                self.dma_cache.push(entry);
                return Ok(image);
            }
        }
        for image in self.images.iter().filter_map(Weak::upgrade) {
            if image
                .dma
                .as_ref()
                .is_some_and(|existing| existing.matches(dma))
                && image.renderable == target
            {
                return Ok(image);
            }
        }
        if self.images.len() >= 4096 {
            self.retire()?;
            if self.images.len() >= 4096 {
                return Err(Error::Invalid("too many live DMA-BUF images"));
            }
        }
        let image = create_image(
            &self.device,
            dma.format().code,
            dma.size(),
            Some((dma, !target)),
            role,
            dma_usage,
        )?;
        self.images.push(Rc::downgrade(&image));
        if !target {
            if self.dma_cache.len() >= 64 {
                self.dma_cache.retain(|(weak, _)| weak.upgrade().is_some());
                if self.dma_cache.len() >= 64 {
                    self.dma_cache.remove(0);
                }
            }
            self.dma_cache.push((dma.weak(), Rc::clone(&image)));
        }
        Ok(image)
    }
    pub(crate) fn upload_new(
        &mut self,
        data: &[u8],
        format: Fourcc,
        size: Size<i32, Buffer>,
    ) -> Result<Rc<Image>, Error> {
        let image = self.create_image(format, size)?;
        self.update(&image, data, Rectangle::from_size(size))?;
        Ok(image)
    }
    pub(crate) fn update(
        &mut self,
        image: &Rc<Image>,
        data: &[u8],
        region: Rectangle<i32, Buffer>,
    ) -> Result<(), Error> {
        self.check_image(image)?;
        if image.dma.is_some() || image.swapchain.is_some() {
            return Err(Error::Unsupported("updating imported DMA-BUF memory"));
        }
        let width = i32::try_from(image.width).map_err(|_| Error::Invalid("width"))?;
        let height = i32::try_from(image.height).map_err(|_| Error::Invalid("height"))?;
        let right = region
            .loc
            .x
            .checked_add(region.size.w)
            .ok_or(Error::Invalid("upload x overflow"))?;
        let bottom = region
            .loc
            .y
            .checked_add(region.size.h)
            .ok_or(Error::Invalid("upload y overflow"))?;
        if region.loc.x < 0
            || region.loc.y < 0
            || region.size.w <= 0
            || region.size.h <= 0
            || right > width
            || bottom > height
        {
            return Err(Error::Invalid("upload region outside texture"));
        }
        let len = pixel_len(image.width, image.height)?;
        if data.len() < len {
            return Err(Error::Invalid("upload data too short"));
        }
        let mut pixels = image.pixels.borrow_mut();
        let pixels = pixels.get_or_insert_with(|| vec![0; len]);
        let stride = usize::try_from(image.width).map_err(|_| Error::Invalid("row width"))? * 4;
        let x = usize::try_from(region.loc.x).map_err(|_| Error::Invalid("region x"))? * 4;
        let count = usize::try_from(region.size.w).map_err(|_| Error::Invalid("region width"))? * 4;
        if x == 0 && count == stride {
            let start =
                usize::try_from(region.loc.y).map_err(|_| Error::Invalid("region y"))? * stride;
            let bytes =
                usize::try_from(region.size.h).map_err(|_| Error::Invalid("region h"))? * stride;
            pixels
                .get_mut(start..start + bytes)
                .ok_or(Error::Invalid("upload destination"))?
                .copy_from_slice(
                    data.get(start..start + bytes)
                        .ok_or(Error::Invalid("upload source"))?,
                );
        } else {
            for y in region.loc.y..bottom {
                let start =
                    usize::try_from(y).map_err(|_| Error::Invalid("region y"))? * stride + x;
                pixels
                    .get_mut(start..start + count)
                    .ok_or(Error::Invalid("upload destination"))?
                    .copy_from_slice(
                        data.get(start..start + count)
                            .ok_or(Error::Invalid("upload source"))?,
                    );
            }
        }
        image.dirty.set(Some(
            image
                .dirty
                .get()
                .map_or(region, |previous| previous.merge(region)),
        ));
        Ok(())
    }
    pub(super) fn record_uploads(&self, flight: &mut Flight) -> Result<Vec<Rc<Image>>, Error> {
        if !flight
            .images
            .iter()
            .any(|image| image.dirty.get().is_some())
        {
            return Ok(Vec::new());
        }
        let dirty: Vec<_> = flight
            .images
            .iter()
            .filter(|image| image.dirty.get().is_some())
            .cloned()
            .collect();
        for image in &dirty {
            let pixels = image.pixels.borrow();
            let bytes = pixels
                .as_ref()
                .ok_or(Error::Invalid("dirty image has no CPU pixels"))?;
            let region = image.dirty.get().expect("dirty image has a region");
            let stride =
                usize::try_from(image.width).map_err(|_| Error::Invalid("upload stride"))? * 4;
            let row =
                usize::try_from(region.size.w).map_err(|_| Error::Invalid("upload width"))? * 4;
            let height =
                usize::try_from(region.size.h).map_err(|_| Error::Invalid("upload height"))?;
            let offset = usize::try_from(region.loc.y).map_err(|_| Error::Invalid("upload y"))?
                * stride
                + usize::try_from(region.loc.x).map_err(|_| Error::Invalid("upload x"))? * 4;
            let source = bytes.get(offset..).ok_or(Error::Invalid("upload extent"))?;
            let staging = flight.stage_rows(source, stride, row, height)?;
            barrier(
                flight,
                image,
                image.layout.get(),
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                false,
                false,
            );
            let copy = [vk::BufferImageCopy::default()
                .image_subresource(color_layers())
                .image_offset(vk::Offset3D {
                    x: region.loc.x,
                    y: region.loc.y,
                    z: 0,
                })
                .image_extent(vk::Extent3D {
                    width: u32::try_from(region.size.w)
                        .map_err(|_| Error::Invalid("upload width"))?,
                    height: u32::try_from(region.size.h)
                        .map_err(|_| Error::Invalid("upload height"))?,
                    depth: 1,
                })];
            // SAFETY: The packed staging snapshot covers the validated region; both allocations outlive the submission.
            unsafe {
                self.device.raw.cmd_copy_buffer_to_image(
                    flight.command,
                    staging,
                    image.raw,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &copy,
                );
            };
        }
        Ok(dirty)
    }
}
pub(super) fn clipped_damage(
    damage: &[Rectangle<i32, Buffer>],
    size: Size<i32, Buffer>,
) -> Option<Rectangle<i32, Buffer>> {
    damage
        .iter()
        .filter_map(|region| {
            if region.size.w <= 0 || region.size.h <= 0 {
                return None;
            }
            let left = i64::from(region.loc.x).max(0);
            let top = i64::from(region.loc.y).max(0);
            let right = (i64::from(region.loc.x) + i64::from(region.size.w)).min(i64::from(size.w));
            let bottom =
                (i64::from(region.loc.y) + i64::from(region.size.h)).min(i64::from(size.h));
            if left >= right || top >= bottom {
                return None;
            }
            Some(Rectangle::new(
                (i32::try_from(left).ok()?, i32::try_from(top).ok()?).into(),
                (
                    i32::try_from(right - left).ok()?,
                    i32::try_from(bottom - top).ok()?,
                )
                    .into(),
            ))
        })
        .reduce(Rectangle::merge)
}

impl Engine {
    pub(crate) fn import_shm(
        &mut self,
        buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
        existing: Option<&Rc<Image>>,
        damage: &[Rectangle<i32, Buffer>],
    ) -> Result<Rc<Image>, Error> {
        use smithay::reexports::wayland_server::protocol::wl_shm;
        smithay::wayland::shm::with_buffer_contents(buffer, |pointer, length, metadata| {
            let format = match metadata.format {
                wl_shm::Format::Argb8888 => Fourcc::Argb8888,
                wl_shm::Format::Xrgb8888 => Fourcc::Xrgb8888,
                wl_shm::Format::Abgr8888 => Fourcc::Abgr8888,
                wl_shm::Format::Xbgr8888 => Fourcc::Xbgr8888,
                _ => return Err(Error::Unsupported("Wayland SHM format")),
            };
            let width = u32::try_from(metadata.width).map_err(|_| Error::Invalid("SHM width"))?;
            let height =
                u32::try_from(metadata.height).map_err(|_| Error::Invalid("SHM height"))?;
            if width == 0 || height == 0 {
                return Err(Error::Invalid("empty SHM buffer"));
            }
            let len = pixel_len(width, height)?;
            let row = usize::try_from(width)
                .map_err(|_| Error::Invalid("SHM row"))?
                .checked_mul(4)
                .ok_or(Error::Invalid("SHM row overflow"))?;
            let stride =
                usize::try_from(metadata.stride).map_err(|_| Error::Invalid("SHM stride"))?;
            if stride < row {
                return Err(Error::Invalid("SHM stride too short"));
            }
            let offset =
                usize::try_from(metadata.offset).map_err(|_| Error::Invalid("SHM offset"))?;
            let end = usize::try_from(height - 1)
                .ok()
                .and_then(|n| n.checked_mul(stride))
                .and_then(|n| n.checked_add(offset))
                .and_then(|n| n.checked_add(row))
                .ok_or(Error::Invalid("SHM extent overflow"))?;
            if end > length || pointer.is_null() || length > isize::MAX as usize {
                return Err(Error::Invalid("SHM extent outside mapping"));
            }
            let reused = existing.filter(|image| {
                image.width == width && image.height == height && image.format == format
            });
            let image = match reused {
                Some(image) => {
                    self.check_image(image)?;
                    Rc::clone(image)
                }
                None => self.create_image(format, (metadata.width, metadata.height).into())?,
            };
            let full = Rectangle::from_size((metadata.width, metadata.height).into());
            let region = if reused.is_none() {
                Some(full)
            } else {
                clipped_damage(damage, full.size)
            };
            if let Some(region) = region {
                let mut pixels = image.pixels.borrow_mut();
                let pixels = pixels.get_or_insert_with(|| vec![0; len]);
                let x =
                    usize::try_from(region.loc.x).map_err(|_| Error::Invalid("SHM region x"))? * 4;
                let count = usize::try_from(region.size.w)
                    .map_err(|_| Error::Invalid("SHM region width"))?
                    * 4;
                for y in region.loc.y..region.loc.y + region.size.h {
                    let y = usize::try_from(y).map_err(|_| Error::Invalid("SHM region y"))?;
                    let destination = pixels
                        .get_mut(y * row + x..y * row + x + count)
                        .ok_or(Error::Invalid("SHM copy destination"))?;
                    // SAFETY: The mapped extent and clipped rows are checked above; Smithay handles SIGBUS.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            pointer.wrapping_add(offset + y * stride + x),
                            destination.as_mut_ptr(),
                            count,
                        );
                    };
                }
                image.dirty.set(Some(
                    image
                        .dirty
                        .get()
                        .map_or(region, |previous| previous.merge(region)),
                ));
            }
            Ok(image)
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::clipped_damage;
    use smithay::utils::Rectangle;
    #[test]
    fn damage_clips_untrusted_coordinates_without_overflow() {
        let damage = [
            Rectangle::new((i32::MAX, 0).into(), (i32::MAX, 10).into()),
            Rectangle::new((-10, -10).into(), (12, 12).into()),
            Rectangle::new((4, 5).into(), (2, 3).into()),
        ];
        assert_eq!(
            clipped_damage(&damage, (10, 10).into()),
            Some(Rectangle::from_size((6, 8).into()))
        );
        assert_eq!(clipped_damage(&[], (10, 10).into()), None);
    }
}
