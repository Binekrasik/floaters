//! The game's swapchain and its rendering, whose cost is a number of full-resolution copies.
#![expect(
    unsafe_code,
    reason = "every Vulkan call is unsafe; handles stay inside `Renderer`, which outlives their use"
)]
use anyhow::{Context, Result, bail, ensure};
use ash::{Entry, khr, vk};
use floaters_latency::monotonic_ns;
use std::time::Duration;
use wayland_client::{Connection, Proxy, protocol::wl_surface};

/// Frames the CPU may be ahead of the GPU, as in most engines.
const IN_FLIGHT: usize = 2;
/// Size of the images whose copies stand for the game's rendering.
const SCRATCH: vk::Extent3D = vk::Extent3D {
    width: 1920,
    height: 1080,
    depth: 1,
};

#[derive(Clone, Copy, Debug)]
pub(super) enum PresentMode {
    Mailbox,
    Immediate,
    Fifo,
}

impl std::str::FromStr for PresentMode {
    type Err = anyhow::Error;
    fn from_str(name: &str) -> Result<Self> {
        Ok(match name {
            "mailbox" => Self::Mailbox,
            "immediate" => Self::Immediate,
            "fifo" => Self::Fifo,
            _ => bail!("--present-mode needs mailbox, immediate or fifo"),
        })
    }
}

/// How the game renders.
#[derive(Clone, Copy, Debug)]
pub(super) struct Game {
    pub(super) mode: PresentMode,
    /// Scaling copies per frame.
    pub(super) passes: u32,
    /// Least time between frames, `None` to draw as fast as possible.
    pub(super) frame_time: Option<Duration>,
}

/// One presented frame.
pub(super) struct Frame {
    pub(super) number: u64,
    /// Just before the commit.
    pub(super) committed_ns: u64,
    /// When the GPU finished it.
    pub(super) ready_ns: u64,
}

struct Slot {
    commands: vk::CommandBuffer,
    acquired: vk::Semaphore,
    done: vk::Fence,
    /// Number and commit time of the frame whose completion hasn't been read yet.
    pending: Option<(u64, u64)>,
}

/// A pair of readings of the GPU's and the CPU's clock at one moment.
#[derive(Clone, Copy)]
struct Clocks {
    gpu_ticks: u64,
    cpu_ns: u64,
}

pub(super) struct Renderer {
    _entry: Entry,
    instance: ash::Instance,
    surfaces: khr::surface::Instance,
    surface: vk::SurfaceKHR,
    device: ash::Device,
    calibration: khr::calibrated_timestamps::Device,
    nanoseconds_per_tick: f64,
    swapchains: khr::swapchain::Device,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    /// Signaled when an image's rendering is done, one per image.
    rendered: Vec<vk::Semaphore>,
    queue: vk::Queue,
    pool: vk::CommandPool,
    timestamps: vk::QueryPool,
    scratch: [(vk::Image, vk::DeviceMemory); 2],
    slots: Vec<Slot>,
    next_slot: usize,
    size: vk::Extent2D,
    passes: u32,
}

fn barrier(
    image: vk::Image,
    from: vk::ImageLayout,
    to: vk::ImageLayout,
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .image(image)
        .old_layout(from)
        .new_layout(to)
        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE | vk::AccessFlags::TRANSFER_READ)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .subresource_range(color())
}

fn color() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}

impl Renderer {
    #[expect(
        clippy::too_many_lines,
        reason = "the device, swapchain and per-frame objects are created once, in order"
    )]
    pub(super) fn new(
        connection: &Connection,
        window: &wl_surface::WlSurface,
        size: (u32, u32),
        game: &Game,
    ) -> Result<Self> {
        // SAFETY: Loads the system's Vulkan loader, which has no further requirements.
        let entry = unsafe { Entry::load() }?;
        let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let extensions = [
            khr::surface::NAME.as_ptr(),
            khr::wayland_surface::NAME.as_ptr(),
        ];
        let info = vk::InstanceCreateInfo::default()
            .application_info(&application)
            .enabled_extension_names(&extensions);
        // SAFETY: The create info and what it points to live through the call.
        let instance = unsafe { entry.create_instance(&info, None) }?;
        let surfaces = khr::surface::Instance::new(&entry, &instance);
        let info = vk::WaylandSurfaceCreateInfoKHR::default()
            .display(connection.backend().display_ptr().cast())
            .surface(window.id().as_ptr().cast());
        // SAFETY: Both pointers are libwayland objects that outlive the renderer: the caller
        // keeps the connection and the surface until its thread ends.
        let surface = unsafe {
            khr::wayland_surface::Instance::new(&entry, &instance)
                .create_wayland_surface(&info, None)
        }?;
        // SAFETY: The instance is live.
        let physical = *unsafe { instance.enumerate_physical_devices() }?
            .first()
            .context("no Vulkan device")?;
        // SAFETY: The physical device belongs to the live instance.
        let families = unsafe { instance.get_physical_device_queue_family_properties(physical) };
        let family = families
            .iter()
            .position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .context("no graphics queue")?;
        let family = u32::try_from(family)?;
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let extensions = [
            khr::swapchain::NAME.as_ptr(),
            khr::calibrated_timestamps::NAME.as_ptr(),
        ];
        let info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&extensions);
        // SAFETY: The queue family exists and the create info lives through the call.
        let device = unsafe { instance.create_device(physical, &info, None) }?;
        // SAFETY: The device was created with this queue.
        let queue = unsafe { device.get_device_queue(family, 0) };
        // SAFETY: The physical device belongs to the live instance.
        let properties = unsafe { instance.get_physical_device_properties(physical) };

        // SAFETY: The physical device and surface belong to the live instance.
        let capabilities =
            unsafe { surfaces.get_physical_device_surface_capabilities(physical, surface) }?;
        // SAFETY: As above.
        let formats = unsafe { surfaces.get_physical_device_surface_formats(physical, surface) }?;
        let format = formats
            .iter()
            .find(|format| format.format == vk::Format::B8G8R8A8_UNORM)
            .or(formats.first())
            .context("no surface format")?;
        let size = vk::Extent2D {
            width: size.0,
            height: size.1,
        };
        let swapchains = khr::swapchain::Device::new(&instance, &device);
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(capabilities.min_image_count.max(3))
            .image_format(format.format)
            .image_color_space(format.color_space)
            .image_extent(size)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::TRANSFER_DST)
            .pre_transform(capabilities.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(match game.mode {
                PresentMode::Mailbox => vk::PresentModeKHR::MAILBOX,
                PresentMode::Immediate => vk::PresentModeKHR::IMMEDIATE,
                PresentMode::Fifo => vk::PresentModeKHR::FIFO,
            })
            .clipped(true);
        // SAFETY: The surface is live and has no other swapchain.
        let swapchain = unsafe { swapchains.create_swapchain(&info, None) }?;
        // SAFETY: The swapchain was just created.
        let images = unsafe { swapchains.get_swapchain_images(swapchain) }?;
        let semaphore = || {
            // SAFETY: The device is live.
            unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
        };
        let rendered = images
            .iter()
            .map(|_| semaphore())
            .collect::<Result<_, _>>()?;

        let info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(family);
        // SAFETY: The device is live and has the queue family.
        let pool = unsafe { device.create_command_pool(&info, None) }?;
        let info = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .command_buffer_count(u32::try_from(IN_FLIGHT)?);
        // SAFETY: The pool is live.
        let slots = unsafe { device.allocate_command_buffers(&info) }?
            .into_iter()
            .map(|commands| {
                Ok(Slot {
                    commands,
                    acquired: semaphore()?,
                    // SAFETY: The device is live.
                    done: unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }?,
                    pending: None,
                })
            })
            .collect::<Result<_>>()?;
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::TIMESTAMP)
            .query_count(u32::try_from(IN_FLIGHT)?);
        // SAFETY: The device is live.
        let timestamps = unsafe { device.create_query_pool(&info, None) }?;
        // SAFETY: The physical device belongs to the live instance.
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
        let scratch = [
            scratch_image(&device, &memory)?,
            scratch_image(&device, &memory)?,
        ];
        Ok(Self {
            calibration: khr::calibrated_timestamps::Device::new(&instance, &device),
            nanoseconds_per_tick: f64::from(properties.limits.timestamp_period),
            _entry: entry,
            instance,
            surfaces,
            surface,
            device,
            swapchains,
            swapchain,
            images,
            rendered,
            queue,
            pool,
            timestamps,
            scratch,
            slots,
            next_slot: 0,
            size,
            passes: game.passes,
        })
    }

    /// Draws and presents frame `number`, calling `before_commit` just before. Returns the frame
    /// that used the same slot before, which the GPU has finished by now.
    pub(super) fn draw(
        &mut self,
        number: u64,
        before_commit: impl FnOnce(),
    ) -> Result<Option<Frame>> {
        let index = self.next_slot;
        self.next_slot = (index + 1) % self.slots.len();
        let finished = self.reap(index)?;
        let slot = &self.slots[index];
        let (commands, acquired, done) = (slot.commands, slot.acquired, slot.done);
        // SAFETY: The semaphore is unsignaled, as the slot's previous submission waited for it.
        let (image, _) = unsafe {
            self.swapchains.acquire_next_image(
                self.swapchain,
                u64::MAX,
                acquired,
                vk::Fence::null(),
            )
        }
        .context("acquire a swapchain image")?;
        let image_index = usize::try_from(image)?;
        self.record(commands, self.images[image_index], index, number)?;
        let rendered = [self.rendered[image_index]];
        let (wait, stages) = ([acquired], [vk::PipelineStageFlags::TRANSFER]);
        let buffers = [commands];
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&wait)
            .wait_dst_stage_mask(&stages)
            .command_buffers(&buffers)
            .signal_semaphores(&rendered);
        // SAFETY: The commands were just recorded and the fence is unsignaled and unused.
        unsafe { self.device.queue_submit(self.queue, &[submit], done) }?;
        before_commit();
        let committed_ns = monotonic_ns();
        self.slots[index].pending = Some((number, committed_ns));
        let (chains, indices) = ([self.swapchain], [image]);
        let present = vk::PresentInfoKHR::default()
            .wait_semaphores(&rendered)
            .swapchains(&chains)
            .image_indices(&indices);
        // SAFETY: The image was acquired above and its commands signal the semaphore.
        unsafe { self.swapchains.queue_present(self.queue, &present) }.context("present")?;
        Ok(finished)
    }

    /// Waits for the remaining frames.
    pub(super) fn finish(&mut self) -> Result<Vec<Frame>> {
        let mut frames = Vec::new();
        for index in 0..self.slots.len() {
            frames.extend(self.reap((self.next_slot + index) % self.slots.len())?);
        }
        Ok(frames)
    }

    /// Waits for the frame in `slot`, if any, and reads when the GPU finished it.
    fn reap(&mut self, index: usize) -> Result<Option<Frame>> {
        let slot = &mut self.slots[index];
        let Some((number, committed_ns)) = slot.pending.take() else {
            return Ok(None);
        };
        // SAFETY: The fence belongs to the slot's submission.
        unsafe { self.device.wait_for_fences(&[slot.done], true, u64::MAX) }?;
        // SAFETY: The fence is signaled, so no submission uses it.
        unsafe { self.device.reset_fences(&[slot.done]) }?;
        let mut ticks = [0u64];
        // SAFETY: The submission that wrote the query is complete.
        unsafe {
            self.device.get_query_pool_results(
                self.timestamps,
                u32::try_from(index)?,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64,
            )
        }?;
        let now = self.clocks()?;
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a few milliseconds in ticks and nanoseconds"
        )]
        let ago =
            (now.gpu_ticks.saturating_sub(ticks[0]) as f64 * self.nanoseconds_per_tick) as u64;
        Ok(Some(Frame {
            number,
            committed_ns,
            ready_ns: now.cpu_ns.saturating_sub(ago),
        }))
    }

    fn clocks(&self) -> Result<Clocks> {
        let domains = [
            vk::CalibratedTimestampInfoKHR::default().time_domain(vk::TimeDomainKHR::DEVICE),
            vk::CalibratedTimestampInfoKHR::default()
                .time_domain(vk::TimeDomainKHR::CLOCK_MONOTONIC),
        ];
        // SAFETY: The device was created with the extension, and RADV and ANV offer both domains.
        let (values, _) = unsafe { self.calibration.get_calibrated_timestamps(&domains) }?;
        ensure!(values.len() == 2, "calibrated timestamps are missing");
        Ok(Clocks {
            gpu_ticks: values[0],
            cpu_ns: values[1],
        })
    }

    fn record(
        &self,
        commands: vk::CommandBuffer,
        target: vk::Image,
        query: usize,
        number: u64,
    ) -> Result<()> {
        const UNDEFINED: vk::ImageLayout = vk::ImageLayout::UNDEFINED;
        const SOURCE: vk::ImageLayout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
        const DESTINATION: vk::ImageLayout = vk::ImageLayout::TRANSFER_DST_OPTIMAL;
        const PRESENT: vk::ImageLayout = vk::ImageLayout::PRESENT_SRC_KHR;
        let device = &self.device;
        let transition = |barriers: &[vk::ImageMemoryBarrier<'_>]| {
            // SAFETY: The buffer is recording, and the barriers name live images.
            unsafe {
                device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    barriers,
                );
            }
        };
        let clear = |image, red| {
            let value = vk::ClearColorValue {
                float32: [red, 0.3, 0.5, 1.0],
            };
            // SAFETY: The buffer is recording, and the image is a live transfer destination.
            unsafe {
                device.cmd_clear_color_image(commands, image, DESTINATION, &value, &[color()]);
            }
        };
        let info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: The slot's previous submission is complete, so the buffer may be reset.
        unsafe { device.begin_command_buffer(commands, &info) }?;
        let query = u32::try_from(query)?;
        // SAFETY: The buffer is recording, and the pool has a query for every slot.
        unsafe { device.cmd_reset_query_pool(commands, self.timestamps, query, 1) };
        let [mut from, mut to] = self.scratch.map(|(image, _)| image);
        transition(&[barrier(from, UNDEFINED, DESTINATION)]);
        clear(from, 0.5);
        let layers = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let corner = vk::Offset3D {
            x: i32::try_from(SCRATCH.width)?,
            y: i32::try_from(SCRATCH.height)?,
            z: 1,
        };
        // Mirrored, so that the driver has to sample instead of copying memory.
        let mirrored = vk::ImageBlit::default()
            .src_subresource(layers)
            .src_offsets([vk::Offset3D::default(), corner])
            .dst_subresource(layers)
            .dst_offsets([
                vk::Offset3D {
                    x: corner.x,
                    y: corner.y,
                    z: 0,
                },
                vk::Offset3D { x: 0, y: 0, z: 1 },
            ]);
        for _ in 0..self.passes {
            transition(&[
                barrier(from, DESTINATION, SOURCE),
                barrier(to, UNDEFINED, DESTINATION),
            ]);
            // SAFETY: The buffer is recording, and both images are live and in these layouts.
            unsafe {
                device.cmd_blit_image(
                    commands,
                    from,
                    SOURCE,
                    to,
                    DESTINATION,
                    &[mirrored],
                    vk::Filter::LINEAR,
                );
            }
            (from, to) = (to, from);
        }
        transition(&[barrier(target, UNDEFINED, DESTINATION)]);
        clear(target, if number.is_multiple_of(2) { 0.2 } else { 0.8 });
        transition(&[barrier(target, DESTINATION, PRESENT)]);
        // SAFETY: The buffer is recording, and the query was reset above.
        unsafe {
            device.cmd_write_timestamp(
                commands,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                self.timestamps,
                query,
            );
        };
        // SAFETY: The buffer is recording.
        unsafe { device.end_command_buffer(commands) }?;
        ensure!(self.size.width > 0, "empty swapchain");
        Ok(())
    }
}

/// An image to copy between, with its own memory.
fn scratch_image(
    device: &ash::Device,
    memory: &vk::PhysicalDeviceMemoryProperties,
) -> Result<(vk::Image, vk::DeviceMemory)> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::R16G16B16A16_SFLOAT)
        .extent(SCRATCH)
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST);
    // SAFETY: The device is live.
    let image = unsafe { device.create_image(&info, None) }?;
    // SAFETY: The image was just created.
    let needs = unsafe { device.get_image_memory_requirements(image) };
    let kind = (0..memory.memory_type_count)
        .find(|index| {
            needs.memory_type_bits & (1 << index) != 0
                && usize::try_from(*index)
                    .ok()
                    .and_then(|index| memory.memory_types.get(index))
                    .is_some_and(|kind| {
                        kind.property_flags
                            .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                    })
        })
        .context("no device-local memory for the scratch images")?;
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(needs.size)
        .memory_type_index(kind);
    // SAFETY: The memory type exists.
    let allocation = unsafe { device.allocate_memory(&info, None) }?;
    // SAFETY: The image has no memory yet, and the allocation has the size it asked for.
    unsafe { device.bind_image_memory(image, allocation, 0) }?;
    Ok((image, allocation))
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let device = &self.device;
        // SAFETY: Everything below belongs to this renderer. Nothing uses it once the device idles.
        if unsafe { device.device_wait_idle() }.is_err() {
            return;
        }
        for slot in &self.slots {
            // SAFETY: The device is idle.
            unsafe { device.destroy_semaphore(slot.acquired, None) };
            // SAFETY: The device is idle.
            unsafe { device.destroy_fence(slot.done, None) };
        }
        for semaphore in &self.rendered {
            // SAFETY: The device is idle.
            unsafe { device.destroy_semaphore(*semaphore, None) };
        }
        for (image, memory) in self.scratch {
            // SAFETY: The device is idle.
            unsafe { device.destroy_image(image, None) };
            // SAFETY: Its only image is gone.
            unsafe { device.free_memory(memory, None) };
        }
        // SAFETY: The device is idle.
        unsafe { device.destroy_query_pool(self.timestamps, None) };
        // SAFETY: The device is idle, and this frees the command buffers with it.
        unsafe { device.destroy_command_pool(self.pool, None) };
        // SAFETY: The device is idle.
        unsafe { self.swapchains.destroy_swapchain(self.swapchain, None) };
        // SAFETY: Its swapchain is gone.
        unsafe { self.surfaces.destroy_surface(self.surface, None) };
        // SAFETY: Every object of the device is destroyed.
        unsafe { device.destroy_device(None) };
        // SAFETY: The device and the surface are gone.
        unsafe { self.instance.destroy_instance(None) };
    }
}
