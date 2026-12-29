//! Recording and submitting one frame.
use super::{
    Draw, Engine, adaptive,
    barrier::{barrier, color_layers, color_range},
    blur, compose,
    device::Device,
    dma_sync::{export_dma_sync, import_dma_sync},
    flight::{Flight, SyncFile},
    image::{Image, target_layout},
    pipelines::PUSH_BYTES,
    wsi,
};
use crate::{Composition, Error};
use ash::vk;
use smithay::backend::{
    allocator::Fourcc,
    renderer::{TextureFilter, sync::SyncPoint},
};
use std::{
    os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
    rc::Rc,
};

impl Engine {
    pub(crate) fn draw(
        &mut self,
        target: &Rc<Image>,
        draws: &[Draw],
        waits: &[SyncPoint],
    ) -> Result<SyncPoint, Error> {
        if self.failed {
            return Err(Error::Unsupported(
                "renderer requires recreation after submission failure",
            ));
        }
        self.check_image(target)?;
        if !target.renderable {
            return Err(Error::Unsupported("image is not renderable"));
        }
        let mut acquired = if target.swapchain.is_some() {
            let acquired = self
                .acquired
                .take()
                .ok_or(Error::Invalid("window image has not been acquired"))?;
            if !Rc::ptr_eq(&acquired.image, target) {
                self.acquired = Some(acquired);
                return Err(Error::Invalid("window image is not the acquired target"));
            }
            Some(acquired)
        } else {
            None
        };
        let flight = if let Some(acquired) = &mut acquired {
            acquired
                .flight
                .take()
                .ok_or(Error::Invalid("missing reserved window submission"))?
        } else {
            self.flight()?
        };
        let background = std::mem::take(&mut self.background_next_draw);
        let mut reservation = Some(flight);
        if let Some(flight) = reservation.as_mut() {
            flight.background = background;
        }
        let result = self.draw_reserved(target, draws, waits, &mut reservation, acquired.as_ref());
        if let Some(mut flight) = reservation {
            flight.recycle();
            if let Some(mut acquired) = acquired.take() {
                acquired.flight = Some(flight);
                self.acquired = Some(acquired);
            } else {
                self.idle[flight.lane].push(flight);
            }
        }
        result
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Recording and publication share one submission transaction"
    )]
    fn draw_reserved(
        &mut self,
        target: &Rc<Image>,
        draws: &[Draw],
        waits: &[SyncPoint],
        reservation: &mut Option<Flight>,
        acquired: Option<&wsi::Acquired>,
    ) -> Result<SyncPoint, Error> {
        let flight = reservation.as_mut().expect("reserved submission");
        if acquired.is_some() {
            flight.start()?;
            // Slot zero retains the outstanding WSI acquisition signal until submission consumes it.
            flight.semaphore_used = 1;
        }
        flight.images.push(Rc::clone(target));
        for draw in draws {
            if let Draw::Quad {
                image: Some(image), ..
            } = draw
                && !flight.images.iter().any(|seen| Rc::ptr_eq(seen, image))
            {
                flight.images.push(Rc::clone(image));
            }
        }
        let uploads = self.record_uploads(flight)?;
        let composition = flight.composition;
        let target_layout = target_layout(composition);
        flight.work = draw_work(draws);
        let mut dependencies = std::mem::take(&mut self.submit_scratch.dependencies);
        dependencies.clear();
        for fd in &self.pending_waits {
            dependencies.push(fd.try_clone()?);
        }
        for wait in waits {
            if !wait.is_reached() {
                dependencies.push(
                    wait.export()
                        .ok_or(Error::Unsupported("frame wait needs a sync-file"))?,
                );
            }
        }
        for image in &flight.images {
            let is_target = Rc::ptr_eq(image, target);
            if let Some(dma) = &image.dma {
                dma.for_each_fd(|fd| {
                    dependencies.push(export_dma_sync(fd, is_target)?);
                    Ok(())
                })?;
            }
            barrier(
                flight,
                image,
                if image.dirty.get().is_some() {
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL
                } else {
                    image.layout.get()
                },
                if is_target {
                    target_layout
                } else {
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
                },
                image.dma.is_some(),
                false,
            );
        }
        if self.pipelines.blur(flight.lane).is_some()
            && draws.iter().any(|draw| matches!(draw, Draw::Blur { .. }))
        {
            self.record_blurred_scene(flight, target, draws)?;
        } else {
            blur::clear_captures(flight, draws);
            self.record_scene(flight, target, &[], draws)?;
        }
        for image in &flight.images {
            let is_target = Rc::ptr_eq(image, target);
            let layout = if is_target {
                target_layout
            } else {
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
            };
            if image.dma.is_some() {
                barrier(flight, image, layout, vk::ImageLayout::GENERAL, false, true);
            }
        }
        if target.swapchain.is_some() {
            barrier(
                flight,
                target,
                target_layout,
                vk::ImageLayout::PRESENT_SRC_KHR,
                false,
                false,
            );
        } else if target.dma.is_none()
            && let Some((px, py)) = self.pixel_probe
            && px < target.width
            && py < target.height
        {
            let raw = flight.stage(&[0; 4])?;
            let buffer = Rc::clone(
                flight
                    .buffers
                    .get(flight.staging_used - 1)
                    .ok_or(Error::Invalid("pixel probe staging slot"))?,
            );
            barrier(
                flight,
                target,
                target_layout,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                false,
                false,
            );
            let region = [vk::BufferImageCopy::default()
                .image_subresource(color_layers())
                .image_offset(vk::Offset3D {
                    x: i32::try_from(px).map_err(|_| Error::Invalid("pixel probe x overflow"))?,
                    y: i32::try_from(py).map_err(|_| Error::Invalid("pixel probe y overflow"))?,
                    z: 0,
                })
                .image_extent(vk::Extent3D {
                    width: 1,
                    height: 1,
                    depth: 1,
                })];
            // SAFETY: Pixel coordinate is in bounds, 4-byte staging slot is retained by this flight.
            unsafe {
                self.device.raw.cmd_copy_image_to_buffer(
                    flight.command,
                    target.raw,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    raw,
                    &region,
                );
            };
            barrier(
                flight,
                target,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                target_layout,
                false,
                false,
            );
            flight.pixel_probe = Some((buffer, target.format));
        }
        let submit_result = self.submit_with_fd(reservation, &mut dependencies, true, acquired);
        dependencies.clear();
        self.submit_scratch.dependencies = dependencies;
        let (sync, sync_fd) = submit_result?;
        self.probe_inactive_lane()?;
        self.pending_waits.clear();
        for image in uploads {
            image.dirty.set(None);
        }
        let publication = (|| {
            let submitted_images = &self
                .flights
                .last()
                .expect("submitted flight is at the tail")
                .images;
            for image in submitted_images {
                let is_target = Rc::ptr_eq(image, target);
                image.layout.set(if image.swapchain.is_some() {
                    vk::ImageLayout::PRESENT_SRC_KHR
                } else if image.dma.is_some() {
                    vk::ImageLayout::GENERAL
                } else if is_target {
                    target_layout
                } else {
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
                });
            }
            for image in submitted_images {
                let is_target = Rc::ptr_eq(image, target);
                if let Some(dma) = &image.dma
                    && let Some(raw_fd) = sync_fd
                {
                    dma.for_each_fd(|handle| import_dma_sync(handle, raw_fd, is_target))?;
                }
            }
            if let Some(acquired) = acquired {
                acquired.present()?;
                self.window_presented();
                acquired.image.age.set(1);
            }
            Ok(sync)
        })();
        if publication.is_err() {
            self.failed = true;
        }
        publication
    }
    /// Records `prefix`, then `draws`, with dynamic rendering into a target in
    /// `COLOR_ATTACHMENT_OPTIMAL`.
    pub(super) fn record_rendering(
        &self,
        flight: &Flight,
        target: &Image,
        prefix: &[Draw],
        draws: &[Draw],
    ) -> Result<(), Error> {
        let attachment = [vk::RenderingAttachmentInfo::default()
            .image_view(target.attachment)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let render = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D {
                    width: target.width,
                    height: target.height,
                },
            })
            .layer_count(1)
            .color_attachments(&attachment);
        // SAFETY: Target allocation and attachment layout are valid and retained by this flight.
        unsafe { self.device.raw.cmd_begin_rendering(flight.command, &render) };
        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: f32::from(
                u16::try_from(target.width)
                    .map_err(|_| Error::Invalid("viewport exceeds 65535 pixels"))?,
            ),
            height: f32::from(
                u16::try_from(target.height)
                    .map_err(|_| Error::Invalid("viewport exceeds 65535 pixels"))?,
            ),
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        // SAFETY: The graphics pipeline uses one dynamic viewport.
        unsafe {
            self.device
                .raw
                .cmd_set_viewport(flight.command, 0, &viewport);
        };
        let mut bound = vk::Pipeline::null();
        let mut bound_set = vk::DescriptorSet::null();
        for draw in prefix.iter().chain(draws) {
            self.record_draw(flight, target.format, draw, &mut bound, &mut bound_set)?;
        }
        // SAFETY: Dynamic rendering was begun above and no nested rendering exists.
        unsafe { self.device.raw.cmd_end_rendering(flight.command) };
        Ok(())
    }
    /// Records `draws` as `compose.comp` dispatches into a target in `GENERAL` layout.
    ///
    /// Sampled images must already be in `SHADER_READ_ONLY_OPTIMAL`. Batches after the
    /// first wait for the previous batch's storage writes.
    pub(super) fn record_composition(
        &self,
        flight: &mut Flight,
        target: &Image,
        draws: &[Draw],
    ) -> Result<(), Error> {
        let mut scratch = std::mem::take(&mut flight.compose);
        let result = (|| -> Result<(), Error> {
            let batches = compose::encode_with(
                draws,
                target.width,
                target.height,
                self.device.storage_alignment,
                &mut scratch,
            )?;
            if batches.is_empty() {
                return Ok(());
            }
            let buffer = flight.stage(&scratch.bytes)?;
            let mut bound = vk::Pipeline::null();
            for (index, batch) in batches.iter().enumerate() {
                let pipeline = if batch.triangles {
                    self.pipelines.compose
                } else {
                    self.pipelines.compose_rects
                };
                if pipeline != bound {
                    // SAFETY: The compute pipeline was created on this device and the command buffer is recording.
                    unsafe {
                        self.device.raw.cmd_bind_pipeline(
                            flight.command,
                            vk::PipelineBindPoint::COMPUTE,
                            pipeline,
                        );
                    };
                    bound = pipeline;
                }
                if index > 0 {
                    let ordering = [vk::ImageMemoryBarrier::default()
                        .old_layout(vk::ImageLayout::GENERAL)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .image(target.raw)
                        .subresource_range(color_range())
                        .src_access_mask(
                            vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                        )
                        .dst_access_mask(
                            vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                        )
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)];
                    // SAFETY: The retained target stays in GENERAL; this orders consecutive dispatches.
                    unsafe {
                        self.device.raw.cmd_pipeline_barrier(
                            flight.command,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &ordering,
                        );
                    };
                }
                let set = self.composition_set(flight, buffer, target, batch)?;
                // SAFETY: Set zero matches the compute pipeline's descriptor layout.
                unsafe {
                    self.device.raw.cmd_bind_descriptor_sets(
                        flight.command,
                        vk::PipelineBindPoint::COMPUTE,
                        self.pipelines.compose_layout,
                        0,
                        &[set],
                        &[],
                    );
                };
                let mut push = [0u8; 8];
                for (output, value) in push
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip([target.width, target.height])
                {
                    output.copy_from_slice(&value.to_ne_bytes());
                }
                // SAFETY: The initialized 8-byte payload matches the shader's push-constant block.
                unsafe {
                    self.device.raw.cmd_push_constants(
                        flight.command,
                        self.pipelines.compose_layout,
                        vk::ShaderStageFlags::COMPUTE,
                        0,
                        &push,
                    );
                };
                // SAFETY: Every tile record and listed command lies within the bound buffer segments.
                unsafe {
                    self.device
                        .raw
                        .cmd_dispatch(flight.command, batch.tile_count, 1, 1);
                };
            }
            Ok(())
        })();
        flight.compose = scratch;
        result
    }
    /// Allocates and writes the descriptor set for one compute batch.
    fn composition_set(
        &self,
        flight: &Flight,
        buffer: vk::Buffer,
        target: &Image,
        batch: &compose::Batch<'_>,
    ) -> Result<vk::DescriptorSet, Error> {
        flight.descriptors_used.set(true);
        let layouts = [self.pipelines.compose_descriptor];
        let alloc_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(flight.descriptors)
            .set_layouts(&layouts);
        let mut set = vk::DescriptorSet::null();
        // SAFETY: Descriptor pool and layout remain alive through this flight; `set` holds 1 output slot.
        unsafe {
            (self.device.raw.fp_v1_0().allocate_descriptor_sets)(
                self.device.raw.handle(),
                &raw const alloc_info,
                &raw mut set,
            )
            .result()
        }?;
        let segment = |range: &std::ops::Range<usize>| -> Result<_, Error> {
            Ok([vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .offset(u64::try_from(range.start).map_err(|_| Error::Invalid("buffer offset"))?)
                .range(u64::try_from(range.len()).map_err(|_| Error::Invalid("buffer range"))?)])
        };
        let commands = segment(&batch.commands)?;
        let tiles = segment(&batch.tiles)?;
        let storage = [vk::DescriptorImageInfo::default()
            .image_view(target.attachment)
            .image_layout(vk::ImageLayout::GENERAL)];
        let mut textures = [vk::DescriptorImageInfo::default(); compose::BATCH_TEXTURES];
        let tex_count = batch.textures.len().min(compose::BATCH_TEXTURES);
        for (dst, (image, filter)) in textures
            .iter_mut()
            .zip(batch.textures.iter().take(tex_count))
        {
            *dst = vk::DescriptorImageInfo::default()
                .sampler(if *filter == TextureFilter::Linear {
                    self.pipelines.linear
                } else {
                    self.pipelines.nearest
                })
                .image_view(image.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        }
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&commands),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&tiles),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&storage),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(3)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&textures[..tex_count]),
        ];
        let write_count = if tex_count > 0 { 4 } else { 3 };
        // SAFETY: The new set is not pending; the buffer, views and samplers outlive the submission.
        unsafe {
            self.device
                .raw
                .update_descriptor_sets(&writes[..write_count], &[]);
        };
        Ok(set)
    }
    fn record_draw(
        &self,
        flight: &Flight,
        format: Fourcc,
        draw: &Draw,
        bound: &mut vk::Pipeline,
        bound_set: &mut vk::DescriptorSet,
    ) -> Result<(), Error> {
        if let Draw::Clear { color, scissor } = draw {
            let rect = scissor_rect(*scissor)?;
            let attachment = [vk::ClearAttachment::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .color_attachment(0)
                .clear_value(vk::ClearValue {
                    color: vk::ClearColorValue { float32: *color },
                })];
            let regions = [vk::ClearRect::default().rect(rect).layer_count(1)];
            // SAFETY: The clipped clear rectangle is within the active color attachment.
            unsafe {
                self.device
                    .raw
                    .cmd_clear_attachments(flight.command, &attachment, &regions);
            };
            return Ok(());
        }
        let Draw::Quad {
            image,
            vertices,
            filter,
            color,
            scissors,
            mask,
            ..
        } = draw
        else {
            return Ok(());
        };
        let pipelines = self
            .pipelines
            .variants
            .iter()
            .find(|(code, _)| *code == format)
            .ok_or(Error::Unsupported("target pipeline format"))?
            .1;
        let pipeline = pipelines[usize::from(image.is_some())];
        if pipeline != *bound {
            // SAFETY: Both pipelines use this live layout and the active attachment format.
            unsafe {
                self.device.raw.cmd_bind_pipeline(
                    flight.command,
                    vk::PipelineBindPoint::GRAPHICS,
                    pipeline,
                );
            };
            *bound = pipeline;
        }
        if let Some(image) = image {
            let set = self.descriptor_set(flight, image, *filter)?;
            if set != *bound_set {
                // SAFETY: Set zero matches the pipeline descriptor layout.
                unsafe {
                    self.device.raw.cmd_bind_descriptor_sets(
                        flight.command,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.pipelines.layout,
                        0,
                        &[set],
                        &[],
                    );
                };
                *bound_set = set;
            }
        }
        let mut push = [0u8; PUSH_BYTES];
        for (output, value) in push
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(vertices.iter().flatten().chain(color.iter()))
        {
            output.copy_from_slice(&value.to_ne_bytes());
        }
        push[80..84].copy_from_slice(&u32::from(image.is_some()).to_ne_bytes());
        let (bounds, radius) = mask.map_or(([0.0; 4], -1.0), |mask| (mask.bounds, mask.radius));
        push[84..88].copy_from_slice(&radius.to_ne_bytes());
        for (output, value) in push[96..].as_chunks_mut::<4>().0.iter_mut().zip(bounds) {
            output.copy_from_slice(&value.to_ne_bytes());
        }
        // SAFETY: The initialized payload exactly matches both shaders' push-constant declaration.
        unsafe {
            self.device.raw.cmd_push_constants(
                flight.command,
                self.pipelines.layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                &push,
            );
        };
        for scissor in scissors.as_slice() {
            let rect = scissor_rect(*scissor)?;
            // SAFETY: One dynamic scissor is declared in each graphics pipeline.
            unsafe { self.device.raw.cmd_set_scissor(flight.command, 0, &[rect]) };
            // SAFETY: The vertex shader produces six vertices without accessing a vertex buffer.
            unsafe { self.device.raw.cmd_draw(flight.command, 6, 1, 0, 0) };
        }
        Ok(())
    }
    fn descriptor_set(
        &self,
        flight: &Flight,
        image: &Image,
        filter: TextureFilter,
    ) -> Result<vk::DescriptorSet, Error> {
        let slot = usize::from(filter != TextureFilter::Linear);
        let mut cached = image.sampler_sets.get();
        if cached[slot] != vk::DescriptorSet::null() {
            return Ok(cached[slot]);
        }
        let layouts = [self.pipelines.descriptor];
        let mut set = vk::DescriptorSet::null();
        let mut persistent = false;
        if self.device.sampler_pool != vk::DescriptorPool::null() {
            let alloc_info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.device.sampler_pool)
                .set_layouts(&layouts);
            // SAFETY: Device sampler pool and descriptor layout are live; `set` holds 1 output slot.
            let res = unsafe {
                (self.device.raw.fp_v1_0().allocate_descriptor_sets)(
                    self.device.raw.handle(),
                    &raw const alloc_info,
                    &raw mut set,
                )
            };
            if res == vk::Result::SUCCESS {
                persistent = true;
            }
        }
        if !persistent {
            flight.descriptors_used.set(true);
            let alloc_info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(flight.descriptors)
                .set_layouts(&layouts);
            // SAFETY: Descriptor pool and layout remain alive through this flight; `set` holds 1 output slot.
            unsafe {
                (self.device.raw.fp_v1_0().allocate_descriptor_sets)(
                    self.device.raw.handle(),
                    &raw const alloc_info,
                    &raw mut set,
                )
                .result()
            }?;
        }
        let descriptor = [vk::DescriptorImageInfo::default()
            .sampler(if filter == TextureFilter::Linear {
                self.pipelines.linear
            } else {
                self.pipelines.nearest
            })
            .image_view(image.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&descriptor)];
        // SAFETY: This newly allocated descriptor set is not pending and image/sampler outlive submission.
        unsafe { self.device.raw.update_descriptor_sets(&write, &[]) };
        if persistent {
            cached[slot] = set;
            image.sampler_sets.set(cached);
        }
        Ok(set)
    }
    pub(super) fn submit(
        &mut self,
        reservation: &mut Option<Flight>,
        mut dependencies: Vec<OwnedFd>,
        export: bool,
        acquired: Option<&wsi::Acquired>,
    ) -> Result<SyncPoint, Error> {
        let (sync, _) = self.submit_with_fd(reservation, &mut dependencies, export, acquired)?;
        Ok(sync)
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Waits, signals, submission and sync-file export form one queue submission"
    )]
    fn submit_with_fd(
        &mut self,
        reservation: &mut Option<Flight>,
        dependencies: &mut Vec<OwnedFd>,
        export: bool,
        acquired: Option<&wsi::Acquired>,
    ) -> Result<(SyncPoint, Option<i32>), Error> {
        if self
            .device
            .presenter
            .as_ref()
            .is_some_and(wsi::presenter::Presenter::busy)
        {
            return Err(Error::Busy);
        }
        let flight = reservation.as_mut().expect("reserved submission");
        self.submit_scratch.waits.clear();
        self.submit_scratch.signals.clear();
        self.submit_scratch.wait_values.clear();
        self.submit_scratch.signal_values.clear();
        self.submit_scratch.stages.clear();
        let waits = &mut self.submit_scratch.waits;
        let signals = &mut self.submit_scratch.signals;
        let wait_values = &mut self.submit_scratch.wait_values;
        let signal_values = &mut self.submit_scratch.signal_values;
        let stages = &mut self.submit_scratch.stages;
        for fd in dependencies.drain(..) {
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
            // SAFETY: This valid owned sync-file transfers to Vulkan only on success.
            unsafe { external.import_semaphore_fd(&info) }?;
            let _transferred = fd.into_raw_fd();
            waits.push(semaphore);
        }
        if export && self.device.external.is_some() {
            signals.push(flight.semaphore()?);
        }
        if let Some(acquired) = acquired {
            waits.push(acquired.available);
            signals.push(acquired.finished);
        }
        // Binary semaphores ignore their entries in the timeline value arrays.
        wait_values.resize(waits.len(), 0);
        signal_values.resize(signals.len(), 0);
        let lane = &self.device.lanes[flight.lane];
        let timeline_value = lane.signaled.get() + 1;
        let mut use_timeline = false;
        if lane.timeline != vk::Semaphore::null() {
            for (other, value) in cross_lane_waits(&self.device, flight)? {
                waits.push(self.device.lanes[other].timeline);
                wait_values.push(value);
            }
            signals.push(lane.timeline);
            signal_values.push(timeline_value);
            use_timeline = true;
        }
        if self.device.capture.timeline != vk::Semaphore::null()
            && let Some(target) = flight.images.first()
            && target.dma.is_none()
            && target.swapchain.is_none()
        {
            let needed = target.capture_use.get();
            if needed > 0 {
                // SAFETY: The capture timeline semaphore is live on this device.
                let completed = unsafe {
                    self.device
                        .raw
                        .get_semaphore_counter_value(self.device.capture.timeline)
                }?;
                if needed > completed {
                    waits.push(self.device.capture.timeline);
                    wait_values.push(needed);
                    use_timeline = true;
                }
            }
        }
        if flight.query != vk::QueryPool::null() {
            // SAFETY: Slot one is reset and all recorded commands precede this bottom-of-pipe timestamp.
            unsafe {
                self.device.raw.cmd_write_timestamp(
                    flight.command,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    flight.query,
                    1,
                );
            };
        }
        // SAFETY: Command recording is complete and no further commands are appended.
        unsafe { self.device.raw.end_command_buffer(flight.command) }?;
        stages.resize(waits.len(), vk::PipelineStageFlags::ALL_COMMANDS);
        let commands = [flight.command];
        let mut values = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(wait_values)
            .signal_semaphore_values(signal_values);
        let mut info = vk::SubmitInfo::default()
            .wait_semaphores(waits)
            .wait_dst_stage_mask(stages)
            .command_buffers(&commands)
            .signal_semaphores(signals);
        if use_timeline {
            info = info.push_next(&mut values);
        }
        flight.reference = adaptive::device_clock(&self.device);
        // SAFETY: Queue access is exclusive; all referenced resources are owned by flight.
        unsafe {
            self.device
                .raw
                .queue_submit(lane.queue, &[info], flight.fence)
        }?;
        flight.submitted = true;
        if lane.timeline != vk::Semaphore::null() {
            lane.signaled.set(timeline_value);
            for image in &flight.images {
                if image.dma.is_none() && image.swapchain.is_none() {
                    let mut uses = image.uses.get();
                    uses[flight.lane] = timeline_value;
                    image.uses.set(uses);
                }
            }
        }
        self.submission_id = self
            .submission_id
            .checked_add(1)
            .expect("submission identifier exhausted");
        flight.submission = Some((self.submission_id, std::time::Instant::now()));
        self.flights
            .push(reservation.take().expect("submitted flight"));
        let exported = (|| -> Result<(SyncPoint, Option<i32>), Error> {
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
                    Ok((SyncPoint::signaled(), None))
                } else {
                    // SAFETY: Vulkan returns a new owned descriptor on successful export.
                    // The returned `raw` stays open for the lifetime of the returned `SyncPoint`.
                    Ok((
                        SyncPoint::from(SyncFile(unsafe { OwnedFd::from_raw_fd(raw) })),
                        Some(raw),
                    ))
                }
            } else if export {
                Err(Error::Unsupported(
                    "device has no exportable completion fence",
                ))
            } else {
                Ok((SyncPoint::signaled(), None))
            }
        })();
        if exported.is_err() {
            self.failed = true;
        }
        exported
    }
}

/// Descriptor sets and descriptors one flight can allocate for a frame at the command and
/// backdrop limits.
///
/// Graphics composition allocates one sampler set per quad command, plus one per backdrop
/// for drawing its result and one for a round trip through a scene image. Compute
/// composition allocates one set per batch, and each backdrop boundary can close one more
/// partial batch. Every backdrop adds [`blur::SETS_PER_BLUR`] sets of two storage images.
pub(super) fn descriptor_budget(composition: Composition) -> (u32, Vec<vk::DescriptorPoolSize>) {
    let blurs = u32::try_from(crate::blur::MAX_BACKDROPS).expect("backdrop limit fits u32");
    let blur_sets = blurs * blur::SETS_PER_BLUR;
    let size = |ty, descriptor_count| vk::DescriptorPoolSize {
        ty,
        descriptor_count,
    };
    match composition {
        Composition::Graphics | Composition::Adaptive => {
            let samplers = super::super::MAX_COMMANDS_U32 + blurs + 1;
            (
                samplers + blur_sets,
                vec![
                    size(vk::DescriptorType::COMBINED_IMAGE_SAMPLER, samplers),
                    size(vk::DescriptorType::STORAGE_IMAGE, blur_sets * 2),
                ],
            )
        }
        Composition::Compute => {
            let batches = compose::max_batches() + blurs;
            let textures = u32::try_from(compose::BATCH_TEXTURES).expect("bounded sampler array");
            (
                batches + blur_sets,
                vec![
                    // Partially bound arrays still reserve every sampler their layout declares.
                    size(
                        vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                        batches * textures,
                    ),
                    size(vk::DescriptorType::STORAGE_BUFFER, batches * 2),
                    size(vk::DescriptorType::STORAGE_IMAGE, batches + blur_sets * 2),
                ],
            )
        }
    }
}
/// Pixels `draws` write, counting overlap: an estimate of a frame's GPU work for the
/// adaptive lane selector. A blur reads and writes its region about twice.
fn draw_work(draws: &[Draw]) -> f64 {
    let area = |scissor: &[u32; 4]| f64::from(scissor[2]) * f64::from(scissor[3]);
    draws
        .iter()
        .map(|draw| match draw {
            Draw::Clear { scissor, .. } => area(scissor),
            Draw::Quad { scissors, .. } => scissors.iter().map(area).sum(),
            Draw::Blur { scissor, .. } => 2.0 * area(scissor),
        })
        .sum()
}
/// Timeline values of other lanes' unfinished submissions that used a tracked image of
/// `flight`, which must complete before the flight touches that image.
fn cross_lane_waits(device: &Device, flight: &Flight) -> Result<Vec<(usize, u64)>, Error> {
    let mut waits = Vec::new();
    for (other, lane) in device.lanes.iter().enumerate() {
        if other == flight.lane {
            continue;
        }
        let needed = flight
            .images
            .iter()
            .filter(|image| image.dma.is_none() && image.swapchain.is_none())
            .map(|image| image.uses.get().get(other).copied().unwrap_or(0))
            .max()
            .unwrap_or(0);
        if needed == 0 {
            continue;
        }
        // SAFETY: Adaptive devices create a live timeline semaphore for every lane.
        let completed = unsafe { device.raw.get_semaphore_counter_value(lane.timeline) }?;
        if needed > completed {
            waits.push((other, needed));
        }
    }
    Ok(waits)
}
fn scissor_rect(scissor: [u32; 4]) -> Result<vk::Rect2D, Error> {
    Ok(vk::Rect2D {
        offset: vk::Offset2D {
            x: i32::try_from(scissor[0]).map_err(|_| Error::Invalid("scissor x"))?,
            y: i32::try_from(scissor[1]).map_err(|_| Error::Invalid("scissor y"))?,
        },
        extent: vk::Extent2D {
            width: scissor[2],
            height: scissor[3],
        },
    })
}
