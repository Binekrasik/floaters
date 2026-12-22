//! Copies out of images, for screenshots and screen capture.
use super::{
    Engine, WAIT_NS,
    barrier::{barrier, capture_barrier, color_layers},
    dma_sync::{export_dma_sync, import_dma_sync},
    flight::{Flight, SyncFile},
    formats::{opaque_format, pixel_len, vk_format},
    image::{HostBuffer, Image, host_readback_buffer, read_host},
};
use crate::Error;
use ash::vk;
use smithay::backend::renderer::sync::SyncPoint;
use std::{
    os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
    rc::Rc,
};

impl Engine {
    pub(crate) fn readback(&mut self, image: &Rc<Image>) -> Result<Vec<u8>, Error> {
        self.check_image(image)?;
        if image.dma.is_some() || image.swapchain.is_some() {
            return Err(Error::Unsupported("readback of native DMA-BUF"));
        }
        let len = pixel_len(image.width, image.height)?;
        if image.layout.get() == vk::ImageLayout::UNDEFINED && image.dirty.get().is_none() {
            return Err(Error::Invalid("readback of uninitialized image"));
        }
        let mut reservation = Some(self.flight()?);
        let result = self.readback_reserved(image, len, &mut reservation);
        if let Some(mut flight) = reservation {
            flight.recycle();
            self.idle[flight.lane].push(flight);
        }
        result
    }
    /// Submits a non-blocking GPU copy from `image` (device-local offscreen buffer or
    /// transfer-capable DMA-BUF) into a persistently-mapped `HOST_CACHED` readback buffer on the
    /// dedicated capture transfer queue. Returns `(sync, byte_len)`.
    pub(crate) fn start_readback(
        &mut self,
        image: &Rc<Image>,
        target: &mut Option<Rc<HostBuffer>>,
        wait: Option<&SyncPoint>,
    ) -> Result<(SyncPoint, usize), Error> {
        self.check_image(image)?;
        if image.swapchain.is_some() || !image.can_transfer_src() {
            return Err(Error::Unsupported("image cannot be read back via transfer"));
        }
        let len = pixel_len(image.width, image.height)?;
        if image.dma.is_none()
            && image.layout.get() == vk::ImageLayout::UNDEFINED
            && image.dirty.get().is_none()
        {
            return Err(Error::Invalid("readback of uninitialized image"));
        }
        let reusable = target.as_ref().is_some_and(|buf| {
            Rc::ptr_eq(&buf.device, &self.device)
                && buf.len >= len
                && buf.len <= len.saturating_mul(2)
                && Rc::strong_count(buf) == 1
        });
        let buffer = if reusable {
            Rc::clone(target.as_ref().expect("checked reusable readback buffer"))
        } else {
            let fresh = Rc::new(host_readback_buffer(&self.device, len)?);
            *target = Some(Rc::clone(&fresh));
            fresh
        };
        let mut dependencies = Vec::new();
        if let Some(sync) = wait
            && !sync.is_reached()
        {
            dependencies.push(sync.export().ok_or(Error::Unsupported(
                "GPU wait requires an exportable sync-file",
            ))?);
        }
        if let Some(dma) = &image.dma {
            dma.for_each_fd(|fd| {
                dependencies.push(export_dma_sync(fd, false)?);
                Ok(())
            })?;
        }
        let mut reservation = Some(self.capture_flight()?);
        let result = self.record_capture_readback_submit(
            image,
            &buffer,
            dependencies,
            self.device.external.is_some(),
            &mut reservation,
        );
        if let Some(mut flight) = reservation {
            flight.recycle();
            self.capture_idle.push(flight);
        }
        result.map(|sync| (sync, len))
    }
    /// Submits a non-blocking GPU image-to-image copy on the dedicated capture queue from
    /// `source` (offscreen swapchain image or DMA-BUF) directly into `target` (DMA-BUF), with zero
    /// scene re-composition or shader execution.
    pub(crate) fn start_copy_image(
        &mut self,
        source: &Rc<Image>,
        target: &Rc<Image>,
        wait: Option<&SyncPoint>,
    ) -> Result<SyncPoint, Error> {
        self.check_image(source)?;
        self.check_image(target)?;
        if source.aliases(target) {
            return Err(Error::Invalid("capture copy source aliases target"));
        }
        if source.swapchain.is_some()
            || target.swapchain.is_some()
            || !source.can_transfer_src()
            || !target.can_transfer_dst()
        {
            return Err(Error::Unsupported(
                "capture copy requires transfer-capable images",
            ));
        }
        if source.width != target.width || source.height != target.height {
            return Err(Error::Invalid("capture copy dimensions differ"));
        }
        if vk_format(source.format)? != vk_format(target.format)?
            || (opaque_format(source.format) && !opaque_format(target.format))
        {
            return Err(Error::Unsupported(
                "capture copy requires compatible pixel format",
            ));
        }
        if source.dma.is_none()
            && source.layout.get() == vk::ImageLayout::UNDEFINED
            && source.dirty.get().is_none()
        {
            return Err(Error::Invalid("capture copy of uninitialized image"));
        }
        let mut dependencies = Vec::new();
        if let Some(sync) = wait
            && !sync.is_reached()
        {
            dependencies.push(sync.export().ok_or(Error::Unsupported(
                "GPU wait requires an exportable sync-file",
            ))?);
        }
        if let Some(dma) = &source.dma {
            dma.for_each_fd(|fd| {
                dependencies.push(export_dma_sync(fd, false)?);
                Ok(())
            })?;
        }
        if let Some(dma) = &target.dma {
            dma.for_each_fd(|fd| {
                dependencies.push(export_dma_sync(fd, true)?);
                Ok(())
            })?;
        }
        let mut reservation = Some(self.capture_flight()?);
        let result = self.record_capture_copy_submit(
            source,
            target,
            dependencies,
            self.device.external.is_some(),
            &mut reservation,
        );
        if let Some(mut flight) = reservation {
            flight.recycle();
            self.capture_idle.push(flight);
        }
        result
    }
    fn record_capture_readback_submit(
        &mut self,
        image: &Rc<Image>,
        buffer: &Rc<HostBuffer>,
        dependencies: Vec<OwnedFd>,
        export: bool,
        reservation: &mut Option<Flight>,
    ) -> Result<SyncPoint, Error> {
        let flight = reservation.as_mut().expect("reserved capture readback");
        flight.images.push(Rc::clone(image));
        flight.readbacks.push(Rc::clone(buffer));
        let uploads = self.record_uploads(flight)?;
        let family = self.device.capture.family;
        let old_layout = if image.dirty.get().is_some() {
            vk::ImageLayout::TRANSFER_DST_OPTIMAL
        } else {
            image.layout.get()
        };
        capture_barrier(
            &self.device.raw,
            flight.command,
            image.raw,
            family,
            old_layout,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_READ,
            image.dma.is_some(),
            false,
        );
        let region = [vk::BufferImageCopy::default()
            .image_subresource(color_layers())
            .image_extent(vk::Extent3D {
                width: image.width,
                height: image.height,
                depth: 1,
            })];
        // SAFETY: Source and destination sizes match, and flight retains both allocations.
        unsafe {
            self.device.raw.cmd_copy_image_to_buffer(
                flight.command,
                image.raw,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buffer.raw,
                &region,
            );
        };
        if image.dma.is_some() {
            capture_barrier(
                &self.device.raw,
                flight.command,
                image.raw,
                family,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::GENERAL,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::AccessFlags::empty(),
                false,
                true,
            );
        }
        let sync = self.submit_capture(reservation, dependencies, export)?;
        for uploaded in uploads {
            uploaded.dirty.set(None);
        }
        image.layout.set(if image.dma.is_some() {
            vk::ImageLayout::GENERAL
        } else {
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL
        });
        if let Some(dma) = &image.dma {
            let fd = sync
                .export()
                .ok_or(Error::Unsupported("capture readback sync-file export"))?;
            dma.for_each_fd(|handle| import_dma_sync(handle, fd.as_raw_fd(), false))?;
        }
        Ok(sync)
    }
    #[expect(
        clippy::too_many_lines,
        reason = "source/destination barriers, image copy, submission and DMA-BUF sync import stay together"
    )]
    fn record_capture_copy_submit(
        &mut self,
        source: &Rc<Image>,
        target: &Rc<Image>,
        dependencies: Vec<OwnedFd>,
        export: bool,
        reservation: &mut Option<Flight>,
    ) -> Result<SyncPoint, Error> {
        let flight = reservation.as_mut().expect("reserved capture copy");
        flight.images.push(Rc::clone(source));
        flight.images.push(Rc::clone(target));
        let uploads = self.record_uploads(flight)?;
        let family = self.device.capture.family;
        let src_old = if source.dirty.get().is_some() {
            vk::ImageLayout::TRANSFER_DST_OPTIMAL
        } else {
            source.layout.get()
        };
        capture_barrier(
            &self.device.raw,
            flight.command,
            source.raw,
            family,
            src_old,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_READ,
            source.dma.is_some(),
            false,
        );
        capture_barrier(
            &self.device.raw,
            flight.command,
            target.raw,
            family,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_WRITE,
            target.dma.is_some(),
            false,
        );
        let region = [vk::ImageCopy::default()
            .src_subresource(color_layers())
            .dst_subresource(color_layers())
            .extent(vk::Extent3D {
                width: source.width,
                height: source.height,
                depth: 1,
            })];
        // SAFETY: Both images match in extent and compatible format, and flight retains both.
        unsafe {
            self.device.raw.cmd_copy_image(
                flight.command,
                source.raw,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                target.raw,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
        };
        if source.dma.is_some() {
            capture_barrier(
                &self.device.raw,
                flight.command,
                source.raw,
                family,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::GENERAL,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::AccessFlags::empty(),
                false,
                true,
            );
        }
        if target.dma.is_some() {
            capture_barrier(
                &self.device.raw,
                flight.command,
                target.raw,
                family,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::GENERAL,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::AccessFlags::empty(),
                false,
                true,
            );
        }
        let sync = self.submit_capture(reservation, dependencies, export)?;
        for uploaded in uploads {
            uploaded.dirty.set(None);
        }
        source.layout.set(if source.dma.is_some() {
            vk::ImageLayout::GENERAL
        } else {
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL
        });
        target.layout.set(if target.dma.is_some() {
            vk::ImageLayout::GENERAL
        } else {
            vk::ImageLayout::TRANSFER_DST_OPTIMAL
        });
        let publication = (|| -> Result<SyncPoint, Error> {
            for (img, is_write) in [(source, false), (target, true)] {
                if let Some(dma) = &img.dma {
                    let fd = sync
                        .export()
                        .ok_or(Error::Unsupported("capture copy sync-file export"))?;
                    dma.for_each_fd(|handle| import_dma_sync(handle, fd.as_raw_fd(), is_write))?;
                }
            }
            Ok(sync)
        })();
        if publication.is_err() {
            self.failed = true;
        }
        publication
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Capture queue waits, timeline signaling, submission and sync-file export stay atomic"
    )]
    fn submit_capture(
        &mut self,
        reservation: &mut Option<Flight>,
        dependencies: Vec<OwnedFd>,
        export: bool,
    ) -> Result<SyncPoint, Error> {
        let flight = reservation.as_mut().expect("reserved capture submission");
        let mut waits = Vec::with_capacity(dependencies.len());
        for fd in dependencies {
            let external = self
                .device
                .external
                .as_ref()
                .ok_or(Error::Unsupported("external semaphore sync-file import"))?;
            let semaphore = flight.semaphore()?;
            let info = vk::ImportSemaphoreFdInfoKHR::default()
                .semaphore(semaphore)
                .flags(vk::SemaphoreImportFlags::TEMPORARY)
                .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
                .fd(fd.as_raw_fd());
            // SAFETY: Valid owned sync-file transfers to Vulkan only on success.
            unsafe { external.import_semaphore_fd(&info) }?;
            let _transferred = fd.into_raw_fd();
            waits.push(semaphore);
        }
        let mut signals = Vec::new();
        if export && self.device.external.is_some() {
            signals.push(flight.semaphore()?);
        }
        let mut wait_values = vec![0u64; waits.len()];
        let mut signal_values = vec![0u64; signals.len()];
        let mut use_timeline = false;
        // Synchronize against any display lane's timeline that wrote a device-local image we read.
        for (lane_idx, lane) in self.device.lanes.iter().enumerate() {
            if lane.timeline == vk::Semaphore::null() {
                continue;
            }
            let needed = flight
                .images
                .iter()
                .filter(|image| image.dma.is_none() && image.swapchain.is_none())
                .map(|image| image.uses.get().get(lane_idx).copied().unwrap_or(0))
                .max()
                .unwrap_or(0);
            if needed == 0 {
                continue;
            }
            // SAFETY: The display lane timeline semaphore is live on this device.
            let completed = unsafe { self.device.raw.get_semaphore_counter_value(lane.timeline) }?;
            if needed > completed {
                waits.push(lane.timeline);
                wait_values.push(needed);
                use_timeline = true;
            }
        }
        let capture_timeline = self.device.capture.timeline;
        let next_capture_value = self.device.capture.signaled.get() + 1;
        if capture_timeline != vk::Semaphore::null() {
            signals.push(capture_timeline);
            signal_values.push(next_capture_value);
            use_timeline = true;
        }
        // SAFETY: Command recording is complete.
        unsafe { self.device.raw.end_command_buffer(flight.command) }?;
        let stages = vec![vk::PipelineStageFlags::TRANSFER; waits.len()];
        let commands = [flight.command];
        let mut values = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&wait_values)
            .signal_semaphore_values(&signal_values);
        let mut info = vk::SubmitInfo::default()
            .wait_semaphores(&waits)
            .wait_dst_stage_mask(&stages)
            .command_buffers(&commands)
            .signal_semaphores(&signals);
        if use_timeline {
            info = info.push_next(&mut values);
        }
        // SAFETY: Capture queue access is confined to this engine; all referenced resources are retained by flight.
        unsafe {
            self.device
                .raw
                .queue_submit(self.device.capture.queue, &[info], flight.fence)
        }?;
        flight.submitted = true;
        if capture_timeline != vk::Semaphore::null() {
            self.device.capture.signaled.set(next_capture_value);
            for image in &flight.images {
                if image.dma.is_none() && image.swapchain.is_none() {
                    image.capture_use.set(next_capture_value);
                }
            }
        }
        self.capture_flights
            .push(reservation.take().expect("submitted capture flight"));
        let exported = (|| -> Result<SyncPoint, Error> {
            if let Some(semaphore) = signals
                .first()
                .filter(|_| export && self.device.external.is_some())
            {
                let external = self
                    .device
                    .external
                    .as_ref()
                    .ok_or(Error::Unsupported("external semaphore export"))?;
                // SAFETY: Signal operation is submitted, and the semaphore was created for SYNC_FD export.
                let raw = unsafe {
                    external.get_semaphore_fd(
                        &vk::SemaphoreGetFdInfoKHR::default()
                            .semaphore(*semaphore)
                            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                    )
                }?;
                if raw < 0 {
                    Ok(SyncPoint::signaled())
                } else {
                    // SAFETY: Vulkan returns a new owned descriptor on successful export.
                    Ok(SyncPoint::from(SyncFile(unsafe {
                        OwnedFd::from_raw_fd(raw)
                    })))
                }
            } else if export {
                Err(Error::Unsupported(
                    "device has no exportable completion fence",
                ))
            } else {
                Ok(SyncPoint::signaled())
            }
        })();
        if exported.is_err() {
            self.failed = true;
        }
        exported
    }
    fn record_readback_submit(
        &mut self,
        image: &Rc<Image>,
        buffer: &Rc<HostBuffer>,
        dependencies: Vec<OwnedFd>,
        export: bool,
        reservation: &mut Option<Flight>,
    ) -> Result<SyncPoint, Error> {
        let flight = reservation.as_mut().expect("reserved readback submission");
        flight.images.push(Rc::clone(image));
        flight.readbacks.push(Rc::clone(buffer));
        let uploads = self.record_uploads(flight)?;
        let final_layout = if image.layout.get() == vk::ImageLayout::UNDEFINED {
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        } else {
            image.layout.get()
        };
        barrier(
            flight,
            image,
            if image.dirty.get().is_some() {
                vk::ImageLayout::TRANSFER_DST_OPTIMAL
            } else {
                image.layout.get()
            },
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            false,
            false,
        );
        let region = [vk::BufferImageCopy::default()
            .image_subresource(color_layers())
            .image_extent(vk::Extent3D {
                width: image.width,
                height: image.height,
                depth: 1,
            })];
        // SAFETY: Source and destination sizes match, and flight retains both allocations.
        unsafe {
            self.device.raw.cmd_copy_image_to_buffer(
                flight.command,
                image.raw,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buffer.raw,
                &region,
            );
        };
        barrier(
            flight,
            image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            final_layout,
            false,
            false,
        );
        let sync = self.submit(reservation, dependencies, export, None)?;
        image.layout.set(final_layout);
        for image in uploads {
            image.dirty.set(None);
        }
        Ok(sync)
    }
    fn readback_reserved(
        &mut self,
        image: &Rc<Image>,
        len: usize,
        reservation: &mut Option<Flight>,
    ) -> Result<Vec<u8>, Error> {
        let buffer = Rc::new(host_readback_buffer(&self.device, len)?);
        let _completion =
            self.record_readback_submit(image, &buffer, Vec::new(), false, reservation)?;
        let last = self
            .flights
            .last()
            .ok_or(Error::Invalid("missing readback submission"))?;
        // SAFETY: Diagnostic readback alone permits a bounded CPU wait for its owned transfer fence.
        unsafe {
            self.device
                .raw
                .wait_for_fences(&[last.fence], true, WAIT_NS)
        }?;
        let mut bytes = read_host(&buffer)?;
        bytes.truncate(len);
        self.retire()?;
        Ok(bytes)
    }
}
