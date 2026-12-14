//! Per-frame choice between the compute and the graphics lane of an adaptive device.
//!
//! The active lane's estimate follows its frames' submission-to-completion times and the
//! age of its oldest pending submission. While frames are drawn, the other lane is probed
//! every [`PROBE_INTERVAL`] with a dispatch of [`PROBE_INVOCATIONS`] invocations. Its queue
//! wait plus its execution time per invocation, scaled to the work of recent frames,
//! predicts a frame on that lane. Execution time is what reveals compute-unit starvation:
//! on RX 5500 XT under combined graphics and compute load from other processes, one
//! workgroup still completes in 0.04 ms while each workgroup of a large dispatch waits
//! about 5 µs for a wave slot, so a 1080p dispatch takes 42 ms.
//!
//! A lane switch needs the other lane's estimate below half the active one and at least
//! [`MARGIN`] lower, and at most one switch happens per [`HOLD`].
use super::{Device, WAIT_NS};
use crate::Error;
use ash::vk;
use std::{
    rc::Rc,
    time::{Duration, Instant},
};

/// How often the inactive lane is probed while frames are drawn.
pub(super) const PROBE_INTERVAL: Duration = Duration::from_millis(100);
/// Workgroups in one probe dispatch, each of 256 invocations as in `probe.comp`.
const PROBE_GROUPS: u32 = 16;
/// Invocations in one probe dispatch.
pub(super) const PROBE_INVOCATIONS: f64 = 4096.0;
/// Minimum time between lane switches.
const HOLD: Duration = Duration::from_millis(250);
/// Minimum estimate difference, in seconds, for a lane switch.
const MARGIN: f64 = 0.001;
/// Weight of a new frame sample in a lane estimate.
const FRAME_WEIGHT: f64 = 0.25;
/// Weight of a new probe sample in a lane estimate.
const PROBE_WEIGHT: f64 = 0.5;
/// Pixels assumed per frame before any frame was drawn: one 1080p output.
const DEFAULT_WORK: f64 = 1920.0 * 1080.0;

fn blend(previous: Option<f64>, sample: f64, weight: f64) -> f64 {
    previous.map_or(sample, |previous| previous + (sample - previous) * weight)
}

/// Lane estimates and the switching decision; holds no Vulkan handles.
#[derive(Debug)]
pub(super) struct Selector {
    lanes: usize,
    active: usize,
    forced: Option<usize>,
    /// Expected submission-to-completion seconds per lane.
    estimates: [Option<f64>; 2],
    /// Pixels drawn per frame, smoothed.
    work: f64,
    switched: Option<Instant>,
}

impl Selector {
    /// Starts on `initial` of `lanes` lanes; only two lanes switch.
    pub(super) fn new(lanes: usize, initial: usize) -> Self {
        Self {
            lanes,
            active: initial.min(lanes.saturating_sub(1)),
            forced: None,
            estimates: [None; 2],
            work: DEFAULT_WORK,
            switched: None,
        }
    }
    /// The lane the next frame uses.
    pub(super) fn active(&self) -> usize {
        self.forced.unwrap_or(self.active)
    }
    /// Pins the selector to `lane`, or returns it to automatic selection.
    pub(super) fn force(&mut self, lane: Option<usize>) {
        self.forced = lane.filter(|lane| *lane < self.lanes);
    }
    /// The lane to probe, absent unless two lanes switch automatically.
    pub(super) fn probe_lane(&self) -> Option<usize> {
        (self.lanes == 2 && self.forced.is_none()).then_some(1 - self.active)
    }
    /// Records a completed frame of `work` pixels on `lane`.
    pub(super) fn observe_frame(&mut self, lane: usize, readiness: Duration, work: f64) {
        if let Some(estimate) = self.estimates.get_mut(lane) {
            *estimate = Some(blend(*estimate, readiness.as_secs_f64(), FRAME_WEIGHT));
        }
        if work > 0.0 {
            self.work = blend(Some(self.work), work, FRAME_WEIGHT);
        }
    }
    /// Records a probe of `lane` that waited `wait` before it ran for `execution`. The
    /// active lane's frames measure it directly, so its probes are ignored.
    pub(super) fn observe_probe(&mut self, lane: usize, wait: Duration, execution: Duration) {
        if lane == self.active {
            return;
        }
        let predicted =
            wait.as_secs_f64() + execution.as_secs_f64() / PROBE_INVOCATIONS * self.work;
        if let Some(estimate) = self.estimates.get_mut(lane) {
            *estimate = Some(blend(*estimate, predicted, PROBE_WEIGHT));
        }
    }
    /// Switches lanes when the other one is expected to finish frames much sooner.
    /// `pending` is the age of the active lane's oldest unfinished submission. Returns the
    /// new lane after a switch.
    pub(super) fn update(&mut self, now: Instant, pending: Option<Duration>) -> Option<usize> {
        if self.lanes != 2 || self.forced.is_some() {
            return None;
        }
        if self
            .switched
            .is_some_and(|switched| now.saturating_duration_since(switched) < HOLD)
        {
            return None;
        }
        let other = 1 - self.active;
        let active = self.estimates[self.active]
            .unwrap_or(0.0)
            .max(pending.map_or(0.0, |age| age.as_secs_f64()));
        let candidate = self.estimates[other]?;
        if candidate * 2.0 < active && active - candidate > MARGIN {
            self.active = other;
            self.switched = Some(now);
            Some(other)
        } else {
            None
        }
    }
    /// Smoothed estimates in seconds, for diagnostics.
    pub(super) fn estimates(&self) -> [Option<f64>; 2] {
        self.estimates
    }
}

/// The compute pipeline every lane's probe dispatches.
pub(super) struct ProbePipeline {
    device: Rc<Device>,
    descriptor: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

impl ProbePipeline {
    pub(super) fn new(device: &Rc<Device>) -> Result<Self, Error> {
        let mut probe = Self {
            device: Rc::clone(device),
            descriptor: vk::DescriptorSetLayout::null(),
            layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
        };
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)];
        // SAFETY: The binding declares no immutable samplers.
        probe.descriptor = unsafe {
            device.raw.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )
        }?;
        let layouts = [probe.descriptor];
        // SAFETY: The descriptor layout is live.
        probe.layout = unsafe {
            device.raw.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts),
                None,
            )
        }?;
        let module = super::shader(device, include_bytes!("../../shaders/probe.comp.spv"))?;
        let info = [vk::ComputePipelineCreateInfo::default()
            .stage(
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::COMPUTE)
                    .module(module.raw)
                    .name(c"main"),
            )
            .layout(probe.layout)];
        // SAFETY: The shader interface matches the layout.
        let created = unsafe {
            device
                .raw
                .create_compute_pipelines(vk::PipelineCache::null(), &info, None)
        };
        probe.pipeline = match created {
            Ok(created) => created
                .into_iter()
                .next()
                .ok_or(Error::Invalid("no probe pipeline"))?,
            Err((partial, error)) => {
                for pipeline in partial {
                    // SAFETY: Partially constructed pipelines have never been submitted.
                    unsafe { device.raw.destroy_pipeline(pipeline, None) };
                }
                return Err(error.into());
            }
        };
        Ok(probe)
    }
}

impl Drop for ProbePipeline {
    fn drop(&mut self) {
        // SAFETY: Probes retain this pipeline and drain their submissions before it drops.
        unsafe { self.device.raw.destroy_pipeline(self.pipeline, None) };
        // SAFETY: The pipeline using this layout is destroyed; null handles are permitted.
        unsafe { self.device.raw.destroy_pipeline_layout(self.layout, None) };
        // SAFETY: Its pipeline layout and every probe descriptor pool are destroyed.
        unsafe {
            self.device
                .raw
                .destroy_descriptor_set_layout(self.descriptor, None);
        };
    }
}

/// One lane's reusable probe submission.
pub(super) struct Probe {
    device: Rc<Device>,
    /// Keeps the pipeline the recorded command buffer binds alive until the probe drops.
    #[expect(
        dead_code,
        reason = "retained for the recorded command buffer, never read"
    )]
    pipeline: Rc<ProbePipeline>,
    lane: usize,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    query: vk::QueryPool,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    descriptors: vk::DescriptorPool,
    /// Submission time and, with calibrated timestamps, the device clock just before it.
    pending: Option<(Instant, Option<u64>)>,
    /// When the latest probe was submitted.
    pub(super) last: Option<Instant>,
}

impl Probe {
    /// Records the probe once for repeated submission on `lane`, which must have timestamps.
    #[expect(
        clippy::too_many_lines,
        reason = "RAII ownership of the probe's buffer, descriptors and command stays in one constructor"
    )]
    pub(super) fn new(
        device: &Rc<Device>,
        pipeline: &Rc<ProbePipeline>,
        lane: usize,
    ) -> Result<Self, Error> {
        let mut probe = Self {
            device: Rc::clone(device),
            pipeline: Rc::clone(pipeline),
            lane,
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            query: vk::QueryPool::null(),
            buffer: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            descriptors: vk::DescriptorPool::null(),
            pending: None,
            last: None,
        };
        let family = device.lanes[lane].family;
        let size = u64::from(PROBE_GROUPS) * 256 * 4;
        // SAFETY: The buffer is exclusively used by this lane's probe.
        probe.buffer = unsafe {
            device.raw.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
        }?;
        // SAFETY: The buffer is live and unbound.
        let requirements = unsafe { device.raw.get_buffer_memory_requirements(probe.buffer) };
        let index = super::memory_type(
            device,
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;
        // SAFETY: The memory type satisfies the buffer's requirements.
        probe.memory = unsafe {
            device.raw.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(index),
                None,
            )
        }?;
        // SAFETY: The allocation satisfies the requirements at offset zero.
        unsafe { device.raw.bind_buffer_memory(probe.buffer, probe.memory, 0) }?;
        let sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: 1,
        }];
        // SAFETY: The pool is owned by this probe.
        probe.descriptors = unsafe {
            device.raw.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )
        }?;
        let layouts = [pipeline.descriptor];
        // SAFETY: Pool and layout are live.
        let set = unsafe {
            device.raw.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(probe.descriptors)
                    .set_layouts(&layouts),
            )
        }?
        .into_iter()
        .next()
        .ok_or(Error::Invalid("no probe descriptor set"))?;
        let info = [vk::DescriptorBufferInfo::default()
            .buffer(probe.buffer)
            .range(size)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&info)];
        // SAFETY: The set is not in use and the buffer outlives it.
        unsafe { device.raw.update_descriptor_sets(&write, &[]) };
        // SAFETY: The pool is created for this lane's queue family.
        probe.pool = unsafe {
            device.raw.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(family),
                None,
            )
        }?;
        // SAFETY: The pool is live and owned by this probe.
        probe.command = unsafe {
            device.raw.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(probe.pool)
                    .command_buffer_count(1),
            )
        }?
        .into_iter()
        .next()
        .ok_or(Error::Invalid("no probe command buffer"))?;
        // SAFETY: The device is live; the fence starts unsignaled.
        probe.fence = unsafe {
            device
                .raw
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }?;
        // SAFETY: Two timestamp slots on a lane with timestamp support.
        probe.query = unsafe {
            device.raw.create_query_pool(
                &vk::QueryPoolCreateInfo::default()
                    .query_type(vk::QueryType::TIMESTAMP)
                    .query_count(2),
                None,
            )
        }?;
        // SAFETY: The new command buffer is in its initial state.
        unsafe {
            device
                .raw
                .begin_command_buffer(probe.command, &vk::CommandBufferBeginInfo::default())
        }?;
        // SAFETY: Recording outside a render pass; each submission completes before the next.
        unsafe {
            device
                .raw
                .cmd_reset_query_pool(probe.command, probe.query, 0, 2);
        };
        // SAFETY: Slot zero was reset above.
        unsafe {
            device.raw.cmd_write_timestamp(
                probe.command,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                probe.query,
                0,
            );
        };
        // SAFETY: The pipeline was created on this device.
        unsafe {
            device.raw.cmd_bind_pipeline(
                probe.command,
                vk::PipelineBindPoint::COMPUTE,
                pipeline.pipeline,
            );
        };
        // SAFETY: The set matches the pipeline layout.
        unsafe {
            device.raw.cmd_bind_descriptor_sets(
                probe.command,
                vk::PipelineBindPoint::COMPUTE,
                pipeline.layout,
                0,
                &[set],
                &[],
            );
        };
        // SAFETY: Every invocation writes inside the bound buffer.
        unsafe { device.raw.cmd_dispatch(probe.command, PROBE_GROUPS, 1, 1) };
        // SAFETY: Slot one was reset above and follows the dispatch.
        unsafe {
            device.raw.cmd_write_timestamp(
                probe.command,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                probe.query,
                1,
            );
        };
        // SAFETY: Recording is complete.
        unsafe { device.raw.end_command_buffer(probe.command) }?;
        Ok(probe)
    }

    /// The lane this probe measures.
    pub(super) fn lane(&self) -> usize {
        self.lane
    }
    /// Whether a probe submission is still in flight on the GPU.
    pub(super) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
    /// Submits the probe unless one is still pending.
    pub(super) fn submit(
        &mut self,
        calibrated: Option<&ash::ext::calibrated_timestamps::Device>,
    ) -> Result<(), Error> {
        if self.pending.is_some() {
            return Ok(());
        }
        let reference = calibrated.and_then(|calibrated| {
            let info = [
                vk::CalibratedTimestampInfoEXT::default().time_domain(vk::TimeDomainEXT::DEVICE)
            ];
            // SAFETY: The device domain is supported; the call has no other preconditions.
            unsafe { calibrated.get_calibrated_timestamps(&info) }
                .ok()
                .and_then(|(timestamps, _)| timestamps.first().copied())
        });
        let commands = [self.command];
        let submit = [vk::SubmitInfo::default().command_buffers(&commands)];
        // SAFETY: The engine owns queue access; the previous probe completed and its fence was reset.
        unsafe {
            self.device
                .raw
                .queue_submit(self.device.lanes[self.lane].queue, &submit, self.fence)
        }?;
        let now = Instant::now();
        self.pending = Some((now, reference));
        self.last = Some(now);
        Ok(())
    }

    /// Returns the queue wait and execution time of a completed probe.
    #[expect(
        clippy::cast_precision_loss,
        reason = "GPU ticks convert to seconds at the device timestamp precision"
    )]
    pub(super) fn poll(&mut self) -> Result<Option<(Duration, Duration)>, Error> {
        let Some((submitted, reference)) = self.pending else {
            return Ok(None);
        };
        // SAFETY: The fence is live and only this engine uses it.
        if !unsafe { self.device.raw.get_fence_status(self.fence) }? {
            return Ok(None);
        }
        let observed = submitted.elapsed();
        self.pending = None;
        // SAFETY: The submission completed, so the fence has no pending users.
        unsafe { self.device.raw.reset_fences(&[self.fence]) }?;
        let mut ticks = [0u64; 2];
        // SAFETY: The fence signaled, so both timestamp writes completed.
        unsafe {
            self.device.raw.get_query_pool_results(
                self.query,
                0,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64,
            )
        }?;
        let bits = self.device.lanes[self.lane].timestamp_bits;
        let mask = u64::MAX.checked_shr(64 - bits).unwrap_or(0);
        let period = f64::from(self.device.timestamp_period);
        let seconds = |ticks: u64| ticks as f64 * period / 1_000_000_000.0;
        let execution = Duration::from_secs_f64(seconds(ticks[1].wrapping_sub(ticks[0]) & mask));
        let wait = match reference {
            Some(reference) => {
                let delay = ticks[0].wrapping_sub(reference) & mask;
                // A reference after the start timestamp wraps to a huge delay: no wait.
                if delay > mask / 2 {
                    Duration::ZERO
                } else {
                    Duration::from_secs_f64(seconds(delay))
                }
            }
            None => observed.saturating_sub(execution),
        };
        Ok(Some((wait, execution)))
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        if self.pending.is_some() {
            // SAFETY: Shutdown drains the probe before destroying what it uses.
            let waited = unsafe {
                self.device
                    .raw
                    .wait_for_fences(&[self.fence], true, WAIT_NS)
            };
            if waited.is_err() {
                // SAFETY: A lost device or timeout requires a final drain before destruction.
                let _shutdown = unsafe { self.device.raw.device_wait_idle() };
            }
        }
        // SAFETY: The command buffer completed; destroying its pool frees it.
        unsafe { self.device.raw.destroy_command_pool(self.pool, None) };
        // SAFETY: No submission uses the fence.
        unsafe { self.device.raw.destroy_fence(self.fence, None) };
        // SAFETY: No submission uses the query pool.
        unsafe { self.device.raw.destroy_query_pool(self.query, None) };
        // SAFETY: Its only set is no longer in use.
        unsafe {
            self.device
                .raw
                .destroy_descriptor_pool(self.descriptors, None);
        };
        // SAFETY: No submission uses the buffer.
        unsafe { self.device.raw.destroy_buffer(self.buffer, None) };
        // SAFETY: The buffer is destroyed and this allocation is uniquely owned.
        unsafe { self.device.raw.free_memory(self.memory, None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_slow_active_lane_switches_to_a_probed_faster_lane_once_per_hold() {
        let start = Instant::now();
        let mut selector = Selector::new(2, 0);
        for _ in 0..8 {
            selector.observe_frame(0, MS * 60, DEFAULT_WORK);
        }
        assert_eq!(
            selector.update(start, None),
            None,
            "the other lane is unknown"
        );
        selector.observe_probe(1, MS * 7, Duration::from_micros(1));
        assert_eq!(selector.update(start, None), Some(1));
        assert_eq!(selector.active(), 1);
        // The old lane looks fast again at once, but the hold keeps the new lane.
        for _ in 0..8 {
            selector.observe_probe(0, Duration::ZERO, Duration::from_nanos(10));
        }
        for _ in 0..8 {
            selector.observe_frame(1, MS * 7, DEFAULT_WORK);
        }
        assert_eq!(selector.update(start + MS * 100, None), None);
        assert_eq!(selector.update(start + MS * 300, None), Some(0));
    }

    #[test]
    fn similar_lanes_and_small_gains_keep_the_active_lane() {
        let start = Instant::now();
        let mut selector = Selector::new(2, 1);
        for _ in 0..8 {
            selector.observe_frame(1, Duration::from_micros(800), DEFAULT_WORK);
        }
        selector.observe_probe(0, Duration::from_micros(50), Duration::from_nanos(1));
        assert_eq!(selector.update(start, None), None, "gain below the margin");
        for _ in 0..8 {
            selector.observe_frame(1, MS * 5, DEFAULT_WORK);
            selector.observe_probe(0, MS * 3, Duration::ZERO);
        }
        assert_eq!(selector.update(start, None), None, "not twice as fast");
    }

    #[test]
    fn probe_execution_scales_with_frame_work_to_reveal_starved_compute() {
        let mut selector = Selector::new(2, 1);
        for _ in 0..16 {
            selector.observe_frame(1, MS * 7, DEFAULT_WORK);
        }
        // 0.25 ms for 4096 invocations predicts over 100 ms for a 1080p frame.
        selector.observe_probe(0, Duration::from_micros(40), Duration::from_micros(250));
        let estimate = selector.estimates()[0].expect("probed");
        assert!(estimate > 0.1, "{estimate}");
        assert_eq!(selector.update(Instant::now(), None), None);
    }

    #[test]
    fn a_long_pending_submission_counts_before_it_completes() {
        let mut selector = Selector::new(2, 0);
        for _ in 0..8 {
            selector.observe_frame(0, Duration::from_micros(800), DEFAULT_WORK);
        }
        selector.observe_probe(1, MS * 7, Duration::from_micros(1));
        let now = Instant::now();
        assert_eq!(selector.update(now, Some(MS * 2)), None);
        assert_eq!(selector.update(now, Some(MS * 40)), Some(1));
    }

    #[test]
    fn forced_and_single_lane_selectors_never_switch_or_probe() {
        let mut single = Selector::new(1, 0);
        single.observe_frame(0, MS * 100, DEFAULT_WORK);
        assert_eq!(single.probe_lane(), None);
        assert_eq!(single.update(Instant::now(), Some(MS * 100)), None);
        let mut forced = Selector::new(2, 0);
        forced.force(Some(1));
        assert_eq!(forced.active(), 1);
        assert_eq!(forced.probe_lane(), None);
        forced.observe_probe(0, Duration::ZERO, Duration::ZERO);
        assert_eq!(forced.update(Instant::now(), Some(MS * 100)), None);
        forced.force(None);
        assert_eq!(forced.active(), 0);
        assert_eq!(forced.probe_lane(), Some(1));
    }
}
