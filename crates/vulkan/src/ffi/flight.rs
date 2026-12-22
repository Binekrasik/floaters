//! One submission slot: its command buffer, fence and staging memory.
use super::{
    WAIT_NS, adaptive, blur, compose,
    device::Device,
    draw::descriptor_budget,
    image::{HostBuffer, Image, host_buffer, read_host_pixel, write_host_rows},
};
use crate::{Composition, Error, SubmissionTiming};
use ash::vk;
use smithay::backend::{
    allocator::Fourcc,
    renderer::sync::{Fence, Interrupted},
};
use std::{
    cell::Cell,
    os::fd::{AsRawFd, OwnedFd},
    rc::Rc,
};

/// Reusable submission scratch buffers on [`Engine`](crate::ffi::Engine) to avoid per-frame `Vec` allocations.
#[derive(Default)]
pub(super) struct SubmitScratch {
    pub(crate) waits: Vec<vk::Semaphore>,
    pub(crate) signals: Vec<vk::Semaphore>,
    pub(crate) wait_values: Vec<u64>,
    pub(crate) signal_values: Vec<u64>,
    pub(crate) stages: Vec<vk::PipelineStageFlags>,
    pub(crate) dependencies: Vec<OwnedFd>,
}

pub(super) struct Flight {
    pub(crate) device: Rc<Device>,
    /// Index of the lane whose queue runs this flight.
    pub(crate) lane: usize,
    pub(crate) composition: Composition,
    /// Pixels the recorded frame draws, an estimate of its GPU work.
    pub(crate) work: f64,
    pub(super) pool: vk::CommandPool,
    pub(crate) command: vk::CommandBuffer,
    pub(crate) fence: vk::Fence,
    pub(crate) acquire_fence: vk::Fence,
    pub(crate) acquire_pending: bool,
    pub(crate) query: vk::QueryPool,
    pub(crate) submission: Option<(u64, std::time::Instant)>,
    /// The device clock just before a display submission of an adaptive device, absent
    /// without calibrated timestamps.
    pub(super) reference: Option<u64>,
    pub(crate) descriptors: vk::DescriptorPool,
    /// Whether `descriptors` had any sets allocated since the last reset.
    pub(crate) descriptors_used: Cell<bool>,
    pub(crate) semaphores: Vec<vk::Semaphore>,
    pub(crate) images: Vec<Rc<Image>>,
    pub(crate) buffers: Vec<Rc<HostBuffer>>,
    pub(crate) readbacks: Vec<Rc<HostBuffer>>,
    pub(super) pixel_probe: Option<(Rc<HostBuffer>, Fourcc)>,
    pub(crate) blur: blur::Scratch,
    pub(crate) compose: compose::Scratch,
    /// True when this submission belongs to background capture work and must not affect
    /// adaptive lane selection or display timing reports.
    pub(crate) background: bool,
    pub(crate) submitted: bool,
    pub(super) staging_used: usize,
    pub(super) staging_bytes: usize,
    pub(super) semaphore_used: usize,
}
impl Flight {
    pub(super) fn new(device: Rc<Device>, lane: usize) -> Result<Self, Error> {
        let composition = device.lanes[lane].composition;
        let mut flight = Self {
            device,
            lane,
            composition,
            work: 0.0,
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            acquire_fence: vk::Fence::null(),
            acquire_pending: false,
            query: vk::QueryPool::null(),
            submission: None,
            reference: None,
            descriptors: vk::DescriptorPool::null(),
            descriptors_used: Cell::new(false),
            semaphores: Vec::new(),
            images: Vec::new(),
            buffers: Vec::new(),
            readbacks: Vec::new(),
            pixel_probe: None,
            blur: blur::Scratch::default(),
            compose: compose::Scratch::default(),
            background: false,
            submitted: false,
            staging_used: 0,
            staging_bytes: 0,
            semaphore_used: 0,
        };
        // SAFETY: This thread owns the device and a valid graphics queue family is selected.
        flight.pool = unsafe {
            flight.device.raw.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(flight.device.lanes[lane].family),
                None,
            )
        }?;
        // SAFETY: The command pool is live and owned by this flight.
        flight.command = unsafe {
            flight.device.raw.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(flight.pool)
                    .command_buffer_count(1),
            )
        }?
        .into_iter()
        .next()
        .ok_or(Error::Invalid("Vulkan returned no command buffer"))?;
        // SAFETY: The device is live and the fence has no initial payload.
        flight.fence = unsafe {
            flight
                .device
                .raw
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }?;
        // SAFETY: This separate fence tracks completion of the WSI acquire signal, including abandoned frames.
        flight.acquire_fence = unsafe {
            flight
                .device
                .raw
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }?;
        if flight.device.lanes[lane].timestamp_bits > 0 {
            // SAFETY: This flight owns two timestamp slots on a queue supporting timestamps.
            flight.query = unsafe {
                flight.device.raw.create_query_pool(
                    &vk::QueryPoolCreateInfo::default()
                        .query_type(vk::QueryType::TIMESTAMP)
                        .query_count(2),
                    None,
                )
            }?;
        }
        let (max_sets, sizes) = descriptor_budget(composition);
        // SAFETY: The bounded descriptor pool is owned by this flight.
        flight.descriptors = unsafe {
            flight.device.raw.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(max_sets)
                    .pool_sizes(&sizes),
                None,
            )
        }?;
        Ok(flight)
    }
    /// Allocates a lightweight transfer-only flight bound to `device.capture.family`.
    pub(super) fn new_capture(device: Rc<Device>) -> Result<Self, Error> {
        let family = device.capture.family;
        let mut flight = Self {
            device,
            lane: 0,
            composition: Composition::Graphics,
            work: 0.0,
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            acquire_fence: vk::Fence::null(),
            acquire_pending: false,
            query: vk::QueryPool::null(),
            submission: None,
            reference: None,
            descriptors: vk::DescriptorPool::null(),
            descriptors_used: Cell::new(false),
            semaphores: Vec::new(),
            images: Vec::new(),
            buffers: Vec::new(),
            readbacks: Vec::new(),
            pixel_probe: None,
            blur: blur::Scratch::default(),
            compose: compose::Scratch::default(),
            background: true,
            submitted: false,
            staging_used: 0,
            staging_bytes: 0,
            semaphore_used: 0,
        };
        // SAFETY: This thread owns the device and the capture queue family is valid.
        flight.pool = unsafe {
            flight.device.raw.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(family),
                None,
            )
        }?;
        // SAFETY: The command pool is live and owned by this flight.
        flight.command = unsafe {
            flight.device.raw.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(flight.pool)
                    .command_buffer_count(1),
            )
        }?
        .into_iter()
        .next()
        .ok_or(Error::Invalid("Vulkan returned no command buffer"))?;
        // SAFETY: The device is live and the fence has no initial payload.
        flight.fence = unsafe {
            flight
                .device
                .raw
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }?;
        Ok(flight)
    }
    pub(super) fn start(&mut self) -> Result<(), Error> {
        // SAFETY: Only completed flights are reused, and no command buffer is pending.
        unsafe {
            self.device
                .raw
                .reset_command_pool(self.pool, vk::CommandPoolResetFlags::empty())
        }?;
        if self.descriptors != vk::DescriptorPool::null() && self.descriptors_used.replace(false) {
            // SAFETY: Descriptor sets from the completed submission are no longer referenced.
            unsafe {
                self.device
                    .raw
                    .reset_descriptor_pool(self.descriptors, vk::DescriptorPoolResetFlags::empty())
            }?;
        }
        // SAFETY: The previous fence payload is complete and has no other host users.
        unsafe { self.device.raw.reset_fences(&[self.fence]) }?;
        self.staging_used = 0;
        self.staging_bytes = 0;
        self.semaphore_used = 0;
        self.pixel_probe = None;
        self.work = 0.0;
        // SAFETY: Reset returned this command buffer to its initial state.
        unsafe {
            self.device.raw.begin_command_buffer(
                self.command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
        }?;
        if self.query != vk::QueryPool::null() {
            // SAFETY: The previous use completed; the command buffer is recording outside a render pass.
            unsafe {
                self.device
                    .raw
                    .cmd_reset_query_pool(self.command, self.query, 0, 2);
            };
            // SAFETY: Slot zero belongs to this recording and is reset before the timestamp.
            unsafe {
                self.device.raw.cmd_write_timestamp(
                    self.command,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    self.query,
                    0,
                );
            };
        }
        Ok(())
    }
    pub(super) fn staging(&mut self, len: usize) -> Result<&HostBuffer, Error> {
        let total = self
            .staging_bytes
            .checked_add(len)
            .ok_or(Error::Invalid("staging size overflow"))?;
        if total > 512 * 1024 * 1024 {
            return Err(Error::Invalid("frame uploads exceed 512 MiB"));
        }
        if self.staging_used == self.buffers.len() {
            self.buffers.push(Rc::new(host_buffer(&self.device, len)?));
        }
        let slot = self
            .buffers
            .get_mut(self.staging_used)
            .ok_or(Error::Invalid("staging slot"))?;
        if slot.len < len || slot.len > len.saturating_mul(2) {
            *slot = Rc::new(host_buffer(&self.device, len)?);
        }
        self.staging_used += 1;
        self.staging_bytes = total;
        Ok(slot)
    }
    pub(super) fn stage(&mut self, bytes: &[u8]) -> Result<vk::Buffer, Error> {
        let buffer = self.staging(bytes.len())?;
        write_host_rows(buffer, bytes, bytes.len(), bytes.len(), 1)?;
        Ok(buffer.raw)
    }
    pub(super) fn stage_rows(
        &mut self,
        bytes: &[u8],
        stride: usize,
        row: usize,
        height: usize,
    ) -> Result<vk::Buffer, Error> {
        let len = row
            .checked_mul(height)
            .ok_or(Error::Invalid("staging size overflow"))?;
        let buffer = self.staging(len)?;
        write_host_rows(buffer, bytes, stride, row, height)?;
        Ok(buffer.raw)
    }
    pub(super) fn recycle(&mut self) {
        self.submitted = false;
        self.background = false;
        self.pixel_probe = None;
        self.images.clear();
        self.readbacks.clear();
        self.buffers.truncate(self.staging_used);
        let mut retained = 0usize;
        self.buffers.retain(|buffer| {
            retained = retained.saturating_add(buffer.len);
            retained <= 512 * 1024 * 1024
        });
    }
    pub(super) fn semaphore(&mut self) -> Result<vk::Semaphore, Error> {
        if self.semaphore_used == self.semaphores.len() {
            let mut external = vk::ExportSemaphoreCreateInfo::default()
                .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
            let info = vk::SemaphoreCreateInfo::default();
            let info = if self.device.external.is_some() {
                info.push_next(&mut external)
            } else {
                info
            };
            // SAFETY: Binary semaphore is exclusively owned by this completed/new flight.
            let semaphore = unsafe { self.device.raw.create_semaphore(&info, None) }?;
            self.semaphores.push(semaphore);
        }
        let semaphore = *self
            .semaphores
            .get(self.semaphore_used)
            .ok_or(Error::Invalid("semaphore slot"))?;
        self.semaphore_used += 1;
        Ok(semaphore)
    }
    /// The timing of a completed submission, and how long after its submission the GPU
    /// finished it. The latter is what the adaptive selector compares with its probes: the
    /// GPU clock times it, because the event loop sleeps through the completion of frames
    /// that KMS waits for by fence and often sees them only after the flip. Without
    /// calibrated timestamps it falls back to the observed readiness.
    pub(super) fn timing(&self) -> Result<Option<(SubmissionTiming, std::time::Duration)>, Error> {
        let Some((id, submitted)) = self.submission else {
            return Ok(None);
        };
        let readiness = submitted.elapsed();
        let mut completion = readiness;
        let execution = if self.query == vk::QueryPool::null() {
            None
        } else {
            let mut ticks = [0u64; 2];
            // SAFETY: The submission fence signaled, so both timestamp writes completed; no query is in use.
            unsafe {
                self.device.raw.get_query_pool_results(
                    self.query,
                    0,
                    &mut ticks,
                    vk::QueryResultFlags::TYPE_64,
                )
            }?;
            if let Some(reference) = self.reference {
                completion = adaptive::elapsed(&self.device, self.lane, reference, ticks[1]);
            }
            Some(adaptive::elapsed(
                &self.device,
                self.lane,
                ticks[0],
                ticks[1],
            ))
        };
        let timing = SubmissionTiming {
            id,
            execution,
            readiness,
            composition: self.composition,
        };
        Ok(Some((timing, completion)))
    }
    pub(super) fn pixel_sample(&self) -> Result<Option<(u64, u32)>, Error> {
        let (Some((id, _)), Some((buffer, format))) = (self.submission, &self.pixel_probe) else {
            return Ok(None);
        };
        let bytes = read_host_pixel(buffer)?;
        let rgb = match format {
            Fourcc::Abgr8888 | Fourcc::Xbgr8888 => {
                (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2])
            }
            _ => (u32::from(bytes[2]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[0]),
        };
        Ok(Some((id, rgb)))
    }
    pub(super) fn complete(&self) -> Result<bool, Error> {
        // SAFETY: The fence is live and host access is confined to this engine.
        let rendered = unsafe { self.device.raw.get_fence_status(self.fence) }?;
        let acquired = !self.acquire_pending || {
            // SAFETY: WSI acquisition has an independent fence that must complete before resetting or destruction.
            unsafe { self.device.raw.get_fence_status(self.acquire_fence) }?
        };
        Ok(rendered && acquired)
    }
}
impl Drop for Flight {
    fn drop(&mut self) {
        if self.acquire_pending {
            // SAFETY: Shutdown drains the WSI signal before destroying its semaphore and acquire fence.
            let _acquired = unsafe {
                self.device
                    .raw
                    .wait_for_fences(&[self.acquire_fence], true, u64::MAX)
            };
        }
        if self.submitted {
            // SAFETY: Shutdown or error cleanup owns this fence; this wait protects retained resources.
            let waited = unsafe {
                self.device
                    .raw
                    .wait_for_fences(&[self.fence], true, WAIT_NS)
            };
            if waited.is_err() {
                // SAFETY: Device loss or a timeout requires a final shutdown drain before resource destruction.
                let _shutdown = unsafe { self.device.raw.device_wait_idle() };
            }
        }
        for semaphore in self.semaphores.drain(..) {
            // SAFETY: This flight has completed and uniquely owns every semaphore.
            unsafe { self.device.raw.destroy_semaphore(semaphore, None) };
        }
        // SAFETY: Null handles are permitted; all descriptor sets are no longer in use.
        unsafe {
            self.device
                .raw
                .destroy_descriptor_pool(self.descriptors, None);
        };
        // SAFETY: Command buffers have completed, and destroying their pool frees them.
        unsafe { self.device.raw.destroy_command_pool(self.pool, None) };
        // SAFETY: Query writes completed before flight resources are destroyed; null handles are permitted.
        unsafe { self.device.raw.destroy_query_pool(self.query, None) };
        // SAFETY: The fence is no longer used by a submission.
        unsafe { self.device.raw.destroy_fence(self.fence, None) };
        // SAFETY: This flight drained its outstanding acquisition signal before destroying submission resources.
        unsafe { self.device.raw.destroy_fence(self.acquire_fence, None) };
    }
}

/// Exported sync-file owns its kernel fence independently of the Vulkan device.
#[derive(Debug)]
pub(super) struct SyncFile(pub(super) OwnedFd);
impl SyncFile {
    fn poll(&self, timeout: i32) -> Result<bool, std::io::Error> {
        let mut fd = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll receives one initialized stack entry and does not retain its pointer.
        let count = unsafe { libc::poll(&raw mut fd, 1, timeout) };
        if count < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(count > 0 && fd.revents & libc::POLLIN != 0)
    }
}
impl Fence for SyncFile {
    fn is_signaled(&self) -> bool {
        self.poll(0).unwrap_or(false)
    }
    fn wait(&self) -> Result<(), Interrupted> {
        if self.poll(5000).map_err(|_| Interrupted)? {
            Ok(())
        } else {
            Err(Interrupted)
        }
    }
    fn is_exportable(&self) -> bool {
        true
    }
    fn export(&self) -> Option<OwnedFd> {
        self.0.try_clone().ok()
    }
}
