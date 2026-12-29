//! Choice between the compute and the graphics lane of an adaptive device.
//!
//! The active lane's estimate is how long after submission the GPU finished its frames on
//! average since the previous probe, or the age of its oldest pending submission when that
//! is longer. While frames are drawn, the other lane is probed every [`PROBE_INTERVAL`] with
//! a dispatch of one invocation per pixel of recent frames, up to [`MAX_PROBE_GROUPS`]
//! workgroups. Its queue wait plus its execution time predicts a frame on that lane. The
//! dispatch has the size of a frame because a small one can't be scaled up: on a busy GPU it
//! may wait 16 ms for its first wave slot, once per dispatch, or 5 µs for each workgroup.
//!
//! Both sides are timed on the GPU clock. The event loop sees completions late, often only
//! at the next flip, which would charge the active lane for time the loop slept.
//!
//! Graphics is preferred while its frames stay within [`GRAPHICS_BUDGET`] of a refresh (capped
//! at [`MAX_GRAPHICS_BUDGET`]). Past that, as when a graphics-heavy game fills the graphics
//! queue while the compute queue stays open, compute is worth using when its estimate beats
//! graphics by [`ADVANTAGE`]. Composition returns once graphics is back within budget or beats
//! compute by the same factor.
//!
//! One probe proves little, because predictions are off by up to a factor of two under load.
//! Each probe therefore adds the seconds by which it clears that bar to a balance, or takes
//! away the seconds by which it misses, and a switch needs a balance of [`SWITCH_COST`]: two
//! probes when the active lane is starved, a lasting advantage when little is at stake.
//! Every switch doubles the cost of the next one, which halves again every
//! [`COST_HALF_LIFE`], so loads that make each lane look better while the other is in use
//! settle on one.
use super::{WAIT_NS, device::Device};
use crate::Error;
use ash::vk;
use std::{
    rc::Rc,
    time::{Duration, Instant},
};

/// How often the inactive lane is probed while frames are drawn.
pub(super) const PROBE_INTERVAL: Duration = Duration::from_millis(100);
/// Invocations in one workgroup of `probe.comp`.
const GROUP_INVOCATIONS: u32 = 256;
/// Most workgroups in one probe dispatch, enough for a 1080p frame.
const MAX_PROBE_GROUPS: u32 = 8192;
/// Fraction of a refresh a frame may take on the graphics lane (capped at
/// [`MAX_GRAPHICS_BUDGET`]) before a faster compute lane is worth switching to.
const GRAPHICS_BUDGET: f64 = 0.5;
/// Upper bound in seconds on the graphics latency budget, so 60 Hz outputs do not stay
/// queued behind a graphics-bound game for 8+ ms when compute finishes in half the time.
const MAX_GRAPHICS_BUDGET: f64 = 0.004;
/// Factor by which a lane's estimate must beat the active one.
const ADVANTAGE: f64 = 1.25;
/// Minimum estimate difference, in seconds, to return to graphics for its speed.
const MARGIN: f64 = 0.001;
/// Refresh interval, in seconds, until [`Selector::set_refresh`].
const DEFAULT_REFRESH: f64 = 1.0 / 60.0;
/// Balance, in seconds, that a switch needs when none happened lately.
const SWITCH_COST: f64 = 0.01;
/// Highest balance, in seconds, that repeated switches raise the cost to.
const MAX_SWITCH_COST: f64 = 1.6;
/// Time in which a raised switch cost halves.
const COST_HALF_LIFE: Duration = Duration::from_secs(30);
/// Weight of a new frame in the smoothed work per frame.
const WORK_WEIGHT: f64 = 0.25;
/// Weight of a new probe in the estimate of the lane it measures.
const PROBE_WEIGHT: f64 = 0.5;
/// Pixels assumed per frame before any frame was drawn: one 1080p output.
const DEFAULT_WORK: f64 = 1920.0 * 1080.0;

fn blend(previous: Option<f64>, sample: f64, weight: f64) -> f64 {
    previous.map_or(sample, |previous| previous + (sample - previous) * weight)
}

/// The device clock in timestamp ticks, absent without calibrated timestamps.
pub(super) fn device_clock(device: &Device) -> Option<u64> {
    let info = [vk::CalibratedTimestampInfoEXT::default().time_domain(vk::TimeDomainEXT::DEVICE)];
    // SAFETY: The device domain is supported; the call has no other preconditions.
    unsafe { device.calibrated.as_ref()?.get_calibrated_timestamps(&info) }
        .ok()
        .and_then(|(timestamps, _)| timestamps.first().copied())
}

/// Time between two readings of the device clock or of `lane`'s timestamps, zero when `to`
/// precedes `from`.
#[expect(
    clippy::cast_precision_loss,
    reason = "GPU ticks convert to seconds at the device timestamp precision"
)]
pub(super) fn elapsed(device: &Device, lane: usize, from: u64, to: u64) -> Duration {
    let mask = u64::MAX
        .checked_shr(64 - device.lanes[lane].timestamp_bits)
        .unwrap_or(0);
    let ticks = to.wrapping_sub(from) & mask;
    if ticks > mask / 2 {
        return Duration::ZERO;
    }
    let seconds = ticks as f64 * f64::from(device.timestamp_period) / 1_000_000_000.0;
    Duration::try_from_secs_f64(seconds).unwrap_or_default()
}

/// Workgroups that cover `work` pixels, within the probe's range.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to the probe's workgroup range"
)]
fn probe_groups(work: f64) -> u32 {
    (work / f64::from(GROUP_INVOCATIONS))
        .ceil()
        .clamp(1.0, f64::from(MAX_PROBE_GROUPS)) as u32
}

/// Lane estimates and the switching decision; holds no Vulkan handles.
#[derive(Debug)]
pub(super) struct Selector {
    lanes: usize,
    active: usize,
    forced: Option<usize>,
    /// Expected submission-to-completion seconds per lane.
    estimates: [Option<f64>; 2],
    /// Submission-to-completion seconds (sum, count, peak) of the active lane's frames since
    /// the latest probe. Blending mean and peak catches bimodal graphics queue waits that still
    /// force late latching to cover the peak.
    recent: (f64, u32, f64),
    /// Pixels drawn per frame, smoothed.
    work: f64,
    /// The graphics lane, preferred while it keeps up.
    graphics: usize,
    /// The shortest refresh interval among the outputs, in seconds.
    refresh: f64,
    /// Seconds by which recent probes of the other lane cleared the bar for a switch, less
    /// those by which they missed it; never negative.
    balance: f64,
    /// The latest switch and the cost it raised the next one to.
    switched: Option<(Instant, f64)>,
}

impl Selector {
    /// Starts on the `graphics` lane of `lanes` lanes; only two lanes switch.
    pub(super) fn new(lanes: usize, graphics: usize) -> Self {
        let graphics = graphics.min(lanes.saturating_sub(1));
        Self {
            lanes,
            active: graphics,
            graphics,
            refresh: DEFAULT_REFRESH,
            forced: None,
            estimates: [None; 2],
            recent: (0.0, 0, 0.0),
            work: DEFAULT_WORK,
            balance: 0.0,
            switched: None,
        }
    }
    /// Sets the shortest refresh interval among the outputs frames are drawn for.
    pub(super) fn set_refresh(&mut self, interval: Duration) {
        self.refresh = interval.as_secs_f64();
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
    /// Records a frame of `work` pixels that the GPU finished `completion` after its
    /// submission to `lane`.
    pub(super) fn observe_frame(&mut self, lane: usize, completion: Duration, work: f64) {
        if self.probe_lane().is_some_and(|other| other != lane) {
            let seconds = completion.as_secs_f64();
            self.recent.0 += seconds;
            self.recent.1 = self.recent.1.saturating_add(1);
            self.recent.2 = self.recent.2.max(seconds);
        }
        if work > 0.0 {
            self.work = blend(Some(self.work), work, WORK_WEIGHT);
        }
    }
    /// Records a probe of `lane` that waited `wait` before it ran for `execution`, and
    /// switches to that lane when recent probes justify it. `pending` is the age of the
    /// active lane's oldest unfinished submission. Returns the new lane after a switch. The
    /// active lane's frames measure it directly, so its probes are ignored.
    pub(super) fn observe_probe(
        &mut self,
        now: Instant,
        lane: usize,
        wait: Duration,
        execution: Duration,
        pending: Option<Duration>,
    ) -> Option<usize> {
        if self.probe_lane() != Some(lane) {
            return None;
        }
        let predicted = (wait + execution).as_secs_f64();
        let candidate = blend(self.estimates[lane], predicted, PROBE_WEIGHT);
        self.estimates[lane] = Some(candidate);
        let (seconds, frames, peak) = std::mem::take(&mut self.recent);
        let finished = (frames > 0).then(|| f64::midpoint(seconds / f64::from(frames), peak));
        let pending = pending.map(|age| age.as_secs_f64());
        // Without a frame since the previous probe there is nothing new to compare.
        let active = finished.into_iter().chain(pending).reduce(f64::max)?;
        self.estimates[self.active] = Some(active);
        let excess = self.excess(active, candidate);
        let cost = self.switch_cost(now);
        // One probe pays at most half the cost, so a lone outlier never switches lanes.
        self.balance = (self.balance + excess.min(cost / 2.0)).max(0.0);
        if self.balance < cost {
            return None;
        }
        self.active = lane;
        self.balance = 0.0;
        self.switched = Some((now, (cost * 2.0).min(MAX_SWITCH_COST)));
        Some(lane)
    }
    /// Seconds by which a frame estimate of `candidate` for the inactive lane clears the bar
    /// for a switch, given `active` for the lane in use; negative when it misses.
    fn excess(&self, active: f64, candidate: f64) -> f64 {
        let limit = (self.refresh * GRAPHICS_BUDGET).min(MAX_GRAPHICS_BUDGET);
        if self.active == self.graphics {
            return active - (candidate * ADVANTAGE).max(limit);
        }
        let faster = active - (candidate * ADVANTAGE).max(candidate + MARGIN);
        faster.max(limit - candidate)
    }
    /// The balance a switch needs at `now`.
    fn switch_cost(&self, now: Instant) -> f64 {
        self.switched.map_or(SWITCH_COST, |(switched, raised)| {
            let age = now.saturating_duration_since(switched).as_secs_f64();
            (raised * (-age / COST_HALF_LIFE.as_secs_f64()).exp2()).max(SWITCH_COST)
        })
    }
    /// Pixels a recent frame drew.
    pub(super) fn work(&self) -> f64 {
        self.work
    }
    /// The latest estimates in seconds, for diagnostics.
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
        let module =
            super::pipelines::shader(device, include_bytes!("../../shaders/spirv/probe.comp.spv"))?;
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
    pipeline: Rc<ProbePipeline>,
    lane: usize,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    query: vk::QueryPool,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    descriptors: vk::DescriptorPool,
    set: vk::DescriptorSet,
    /// Submission time and, with calibrated timestamps, the device clock just before it.
    pending: Option<(Instant, Option<u64>)>,
    /// When the latest probe was submitted.
    pub(super) last: Option<Instant>,
}

impl Probe {
    /// Creates the probe of `lane`, which must have timestamps.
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
            set: vk::DescriptorSet::null(),
            pending: None,
            last: None,
        };
        let family = device.lanes[lane].family;
        let size = u64::from(MAX_PROBE_GROUPS * GROUP_INVOCATIONS) * 4;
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
        let index = super::image::memory_type(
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
        probe.set = unsafe {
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
            .dst_set(probe.set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&info)];
        // SAFETY: The set is not in use and the buffer outlives it.
        unsafe { device.raw.update_descriptor_sets(&write, &[]) };
        // SAFETY: The pool is created for this lane's queue family.
        probe.pool = unsafe {
            device.raw.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                    .queue_family_index(family),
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
        Ok(probe)
    }

    /// Records a dispatch of `groups` workgroups; no submission may be pending.
    fn record(&self, groups: u32) -> Result<(), Error> {
        // SAFETY: The previous submission completed; beginning resets the command buffer.
        unsafe {
            self.device
                .raw
                .begin_command_buffer(self.command, &vk::CommandBufferBeginInfo::default())
        }?;
        // SAFETY: Recording outside a render pass; each submission completes before the next.
        unsafe {
            self.device
                .raw
                .cmd_reset_query_pool(self.command, self.query, 0, 2);
        };
        // SAFETY: Slot zero was reset above.
        unsafe {
            self.device.raw.cmd_write_timestamp(
                self.command,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                self.query,
                0,
            );
        };
        // SAFETY: The pipeline was created on this device.
        unsafe {
            self.device.raw.cmd_bind_pipeline(
                self.command,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline.pipeline,
            );
        };
        // SAFETY: The set matches the pipeline layout.
        unsafe {
            self.device.raw.cmd_bind_descriptor_sets(
                self.command,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline.layout,
                0,
                &[self.set],
                &[],
            );
        };
        // SAFETY: Every invocation writes inside the bound buffer.
        unsafe { self.device.raw.cmd_dispatch(self.command, groups, 1, 1) };
        // SAFETY: Slot one was reset above and follows the dispatch.
        unsafe {
            self.device.raw.cmd_write_timestamp(
                self.command,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                self.query,
                1,
            );
        };
        // SAFETY: Recording is complete.
        unsafe { self.device.raw.end_command_buffer(self.command) }?;
        Ok(())
    }
    /// The lane this probe measures.
    pub(super) fn lane(&self) -> usize {
        self.lane
    }
    /// Whether a probe submission is still in flight on the GPU.
    pub(super) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
    /// Submits a dispatch the size of a frame of `work` pixels unless one is still pending.
    pub(super) fn submit(&mut self, work: f64) -> Result<(), Error> {
        if self.pending.is_some() {
            return Ok(());
        }
        self.record(probe_groups(work))?;
        let reference = device_clock(&self.device);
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
        let execution = elapsed(&self.device, self.lane, ticks[0], ticks[1]);
        let wait = reference.map_or_else(
            || observed.saturating_sub(execution),
            |reference| elapsed(&self.device, self.lane, reference, ticks[0]),
        );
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
    const REFRESH: Duration = MS.saturating_mul(6);

    /// Two lanes whose frames and probes take fixed times, driven at the probe interval.
    struct Load {
        selector: Selector,
        now: Instant,
        /// Per lane, how long its frames take while it is active.
        frames: [Duration; 2],
        /// Per lane, the frame time its probes predict while it is inactive.
        probes: [Duration; 2],
    }

    impl Load {
        fn new(active: usize, frames: [Duration; 2], probes: [Duration; 2]) -> Self {
            Self {
                selector: Selector {
                    active,
                    refresh: REFRESH.as_secs_f64(),
                    ..Selector::new(2, 1)
                },
                now: Instant::now(),
                frames,
                probes,
            }
        }
        /// Finishes a few frames, then a probe.
        fn step(&mut self) -> Option<usize> {
            let active = self.selector.active();
            for _ in 0..4 {
                self.selector
                    .observe_frame(active, self.frames[active], DEFAULT_WORK);
            }
            self.probe()
        }
        fn probe(&mut self) -> Option<usize> {
            self.now += PROBE_INTERVAL;
            let other = 1 - self.selector.active();
            self.selector
                .observe_probe(self.now, other, self.probes[other], Duration::ZERO, None)
        }
        /// Switches within `time`.
        fn switches(&mut self, time: Duration) -> usize {
            let steps = time.as_millis() / PROBE_INTERVAL.as_millis();
            (0..steps).filter(|_| self.step().is_some()).count()
        }
    }

    #[test]
    fn a_starved_lane_is_left_after_two_probes() {
        let mut load = Load::new(0, [MS * 60, MS * 7], [MS * 60, MS * 7]);
        assert_eq!(load.step(), None, "one probe proves little");
        assert_eq!(load.step(), Some(1));
        assert_eq!(load.selector.active(), 1);
        assert_eq!(load.switches(Duration::from_secs(60)), 0);
    }

    #[test]
    fn a_lone_slow_frame_keeps_the_lane() {
        let fast = Duration::from_micros(200);
        let mut load = Load::new(1, [fast; 2], [fast; 2]);
        for _ in 0..20 {
            load.selector.observe_frame(1, MS * 50, DEFAULT_WORK);
            assert_eq!(load.probe(), None);
            assert_eq!(load.probe(), None, "no frame finished since the last probe");
            assert_eq!(load.switches(MS * 1000), 0);
        }
    }

    #[test]
    fn graphics_is_kept_within_its_latency_budget() {
        // Compute looks faster, but graphics stays within half a 165 Hz refresh (3 ms).
        let mut load = Load::new(1, [MS * 2, MS * 2], [MS, MS * 2]);
        assert_eq!(load.switches(Duration::from_secs(60)), 0);
    }

    #[test]
    fn graphics_is_kept_when_compute_is_about_as_slow() {
        let mut load = Load::new(1, [MS * 28, MS * 26], [MS * 24, MS * 26]);
        assert_eq!(load.switches(Duration::from_secs(60)), 0);
    }

    #[test]
    fn slow_graphics_frames_move_to_faster_compute_and_stay() {
        let mut load = Load::new(1, [MS * 5, MS * 10], [MS * 4, MS * 10]);
        assert_eq!(load.switches(Duration::from_secs(1)), 1);
        assert_eq!(load.selector.active(), 0);
        assert_eq!(load.switches(Duration::from_secs(60)), 0);
    }

    #[test]
    fn composition_returns_to_graphics_once_it_is_within_budget() {
        let mut load = Load::new(0, [MS * 5, MS * 2], [MS * 4, MS * 2]);
        assert_eq!(load.switches(Duration::from_secs(1)), 1);
        assert_eq!(load.selector.active(), 1);
        assert_eq!(load.switches(Duration::from_secs(60)), 0);
    }

    #[test]
    fn slower_displays_keep_slightly_higher_graphics_budget() {
        // At 60 Hz the budget is capped at 4 ms; at 165 Hz it tightens to 3.03 ms.
        let mut load = Load::new(
            1,
            [Duration::from_micros(1500), Duration::from_micros(3800)],
            [Duration::from_micros(1500), Duration::from_micros(3800)],
        );
        load.selector.set_refresh(Duration::from_micros(16_667));
        assert_eq!(load.switches(Duration::from_secs(60)), 0);
        load.selector.set_refresh(REFRESH);
        assert_eq!(load.switches(Duration::from_secs(5)), 1);
    }

    #[test]
    fn lanes_that_only_look_better_unused_settle() {
        // Probes of either lane promise 1 ms, but frames on both take 20 ms.
        let mut load = Load::new(1, [MS * 20; 2], [MS; 2]);
        let first = load.switches(Duration::from_secs(10));
        assert!((1..=8).contains(&first), "{first} switches in 10 s");
        let minute = load.switches(Duration::from_secs(60));
        assert!(minute <= 8, "{minute} switches per minute");
        // The raised cost still lets a starved lane go within a second.
        let active = load.selector.active();
        load.frames[active] = MS * 180;
        load.frames[1 - active] = MS;
        assert_eq!(load.switches(Duration::from_secs(1)), 1);
        // It fades, so a later load is answered as quickly as the first one.
        load.now += COST_HALF_LIFE * 10;
        let active = load.selector.active();
        load.frames[active] = MS * 60;
        assert_eq!(load.switches(PROBE_INTERVAL * 2), 1);
    }

    #[test]
    fn probes_have_the_size_of_recent_frames() {
        assert_eq!(probe_groups(0.0), 1);
        assert_eq!(probe_groups(1280.0 * 900.0), 4500);
        assert_eq!(probe_groups(DEFAULT_WORK), 8100);
        assert_eq!(probe_groups(3840.0 * 2160.0), MAX_PROBE_GROUPS);
    }

    #[test]
    fn a_long_pending_submission_counts_before_it_completes() {
        let mut selector = Selector::new(2, 0);
        let now = Instant::now();
        let mut probe = |pending| selector.observe_probe(now, 1, MS * 7, Duration::ZERO, pending);
        assert_eq!(probe(Some(MS * 2)), None);
        assert_eq!(probe(Some(MS * 40)), None);
        assert_eq!(probe(Some(MS * 140)), Some(1));
    }

    #[test]
    fn forced_and_single_lane_selectors_never_switch_or_probe() {
        let now = Instant::now();
        let slow = Some(MS * 100);
        let mut single = Selector::new(1, 0);
        single.observe_frame(0, MS * 100, DEFAULT_WORK);
        assert_eq!(single.probe_lane(), None);
        let mut forced = Selector::new(2, 0);
        forced.force(Some(1));
        assert_eq!(forced.active(), 1);
        assert_eq!(forced.probe_lane(), None);
        for _ in 0..4 {
            for selector in [&mut single, &mut forced] {
                let switched = selector.observe_probe(now, 0, Duration::ZERO, Duration::ZERO, slow);
                assert_eq!(switched, None);
            }
        }
        forced.force(None);
        assert_eq!(forced.active(), 0);
        assert_eq!(forced.probe_lane(), Some(1));
    }
}
