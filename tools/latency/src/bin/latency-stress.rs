//! Sustained all-rounded CPU, 3D Vulkan rasterization, and async compute stress workload
//! alongside an animated Vulkan Wayland window.
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::renderer::{Bind, Frame, Renderer, Texture},
    utils::{Rectangle, Transform},
};
use std::{
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::wayland::EventLoopBuilderExtWayland,
    window::{Window, WindowId},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Bounded configuration parsed from command-line arguments.
struct Config {
    stress: bool,
    title: String,
    width: u32,
    height: u32,
    raster_draws: u32,
    raster_instances: u32,
    compute_groups: u32,
    compute_passes: u32,
    cpu_threads: usize,
}

impl Config {
    fn parse() -> Result<Self> {
        let mut stress = true;
        let mut title = String::from("Floaters stress workload");
        let mut width = 1920u32;
        let mut height = 1080u32;
        let mut raster_draws = 8u32;
        let mut raster_instances = 16u32;
        let mut compute_groups = 4096u32;
        let mut compute_passes = 6u32;
        let mut cpu_threads: Option<usize> = None;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--mode" => match args.next().as_deref() {
                    Some("light") => stress = false,
                    Some("stress") => stress = true,
                    _ => return Err("--mode requires light or stress".into()),
                },
                "--title" => {
                    title = args.next().ok_or("--title requires a string")?;
                }
                "--width" => {
                    width = args.next().ok_or("--width requires a number")?.parse()?;
                }
                "--height" => {
                    height = args.next().ok_or("--height requires a number")?.parse()?;
                }
                "--raster-draws" => {
                    raster_draws = args
                        .next()
                        .ok_or("--raster-draws requires a number")?
                        .parse()?;
                }
                "--raster-instances" => {
                    raster_instances = args
                        .next()
                        .ok_or("--raster-instances requires a number")?
                        .parse()?;
                }
                "--compute-groups" => {
                    compute_groups = args
                        .next()
                        .ok_or("--compute-groups requires a number")?
                        .parse()?;
                }
                "--compute-passes" => {
                    compute_passes = args
                        .next()
                        .ok_or("--compute-passes requires a number")?
                        .parse()?;
                }
                "--cpu-threads" => {
                    cpu_threads = Some(
                        args.next()
                            .ok_or("--cpu-threads requires a number")?
                            .parse()?,
                    );
                }
                other => return Err(format!("unknown argument {other:?}").into()),
            }
        }
        if !(64..=7680).contains(&width) || !(64..=4320).contains(&height) {
            return Err("window dimensions must be 64..=7680 x 64..=4320".into());
        }
        if !(1..=256).contains(&raster_draws) || !(1..=128).contains(&raster_instances) {
            return Err("raster-draws must be 1..=256 and raster-instances 1..=128".into());
        }
        if !(64..=32_768).contains(&compute_groups) || !(1..=64).contains(&compute_passes) {
            return Err("compute-groups must be 64..=32768 and compute-passes 1..=64".into());
        }
        let default_cpus = if stress {
            std::thread::available_parallelism().map_or(8, std::num::NonZeroUsize::get)
        } else {
            0
        };
        let cpu_threads = cpu_threads.unwrap_or(default_cpus);
        if cpu_threads > 256 {
            return Err("cpu-threads must be <= 256".into());
        }
        Ok(Self {
            stress,
            title,
            width,
            height,
            raster_draws,
            raster_instances,
            compute_groups,
            compute_passes,
            cpu_threads,
        })
    }
}

/// Multi-threaded all-rounded CPU stress (FP math, L3/DRAM cache streaming, and scheduler churn).
struct CpuStress {
    stop: Arc<AtomicBool>,
    ops: Arc<AtomicU64>,
    handles: Vec<JoinHandle<()>>,
}

impl CpuStress {
    fn start(threads: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ops = Arc::new(AtomicU64::new(0));
        let shared_lock = Arc::new(Mutex::new(0u64));
        let mut handles = Vec::with_capacity(threads);
        for worker in 0..threads {
            let stop = Arc::clone(&stop);
            let ops = Arc::clone(&ops);
            let lock = Arc::clone(&shared_lock);
            let handle = std::thread::Builder::new()
                .name(format!("cpu-stress-{worker}"))
                .spawn(move || cpu_worker(worker, &stop, &ops, &lock))
                .expect("spawn CPU stress worker");
            handles.push(handle);
        }
        Self { stop, ops, handles }
    }

    fn ops(&self) -> u64 {
        self.ops.load(Ordering::Relaxed)
    }
}

impl Drop for CpuStress {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn cpu_worker(worker: usize, stop: &AtomicBool, ops: &AtomicU64, shared_lock: &Mutex<u64>) {
    // 16 MiB per worker exceeds L2 and forces L3/DRAM traffic across all threads.
    const LEN: usize = 4 * 1024 * 1024;
    const MASK: usize = LEN - 1;
    let mut mem = vec![0.25f32; LEN];
    let mut state = (worker as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut acc = [1.0f32, 0.5, -0.25, 0.75];
    let mut iter = 0u64;

    while !stop.load(Ordering::Relaxed) {
        // 1. Floating-point 4x4 matrix / physics transform kernel.
        let mut mat = [
            [0.98f32, 0.12, -0.08, 0.04],
            [-0.11, 0.97, 0.15, -0.03],
            [0.07, -0.14, 0.99, 0.02],
            [-0.02, 0.05, -0.04, 1.0],
        ];
        for _ in 0..512 {
            let mut next = [0.0f32; 4];
            for (row_idx, row) in mat.iter().enumerate() {
                let v = row[0] * acc[0] + row[1] * acc[1] + row[2] * acc[2] + row[3] * acc[3];
                next[row_idx] = v.mul_add(0.999_5, (v * 0.13).sin() * 0.001);
            }
            acc = next;
            mat[0][1] = (mat[0][1] + 0.0001).fract();
        }
        std::hint::black_box(acc);

        // 2. Strided + pseudo-random L3/DRAM read-modify-write pass.
        let mut sum = acc[0];
        for _ in 0..8192 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let idx = usize::try_from((state >> 20) & (MASK as u64)).expect("masked index fits");
            let val = mem[idx];
            sum = sum.mul_add(0.999, val);
            mem[idx] = val.mul_add(0.99, acc[idx & 3]);
        }
        acc[0] = std::hint::black_box(sum).clamp(-4.0, 4.0);

        iter = iter.wrapping_add(1);
        ops.fetch_add(1, Ordering::Relaxed);

        // 3. Light mutex/scheduler activity every 16 iterations.
        if iter.is_multiple_of(16) {
            if let Ok(mut guard) = shared_lock.lock() {
                *guard = guard.wrapping_add(1);
            }
            std::thread::yield_now();
        }
    }
}

/// Isolated Vulkan 1.3 3D rasterization + dedicated async compute workload.
#[allow(
    unsafe_code,
    reason = "Vulkan stress pipelines are isolated in this module behind an owned Drop guard"
)]
mod gpu {
    use super::Result;
    use ash::{Entry, vk};
    use std::ffi::CStr;

    const RASTER_VERT_SPV: &[u8] = include_bytes!("../../shaders/stress_raster.vert.spv");
    const RASTER_FRAG_SPV: &[u8] = include_bytes!("../../shaders/stress_raster.frag.spv");
    const COMPUTE_SPV: &[u8] = include_bytes!("../../shaders/stress_compute.comp.spv");

    const RASTER_W: u32 = 1920;
    const RASTER_H: u32 = 1080;
    /// 2^21 vec4 elements = 32 MiB GPU storage buffer (exceeds L2 cache).
    const COMPUTE_ELEMENTS: u32 = 1 << 21;
    const IN_FLIGHT: usize = 2;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Vertex {
        pos: [f32; 3],
        normal: [f32; 3],
        uv: [f32; 2],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RasterPush {
        time: f32,
        aspect: f32,
        pass_index: u32,
        pad: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ComputePush {
        count: u32,
        stride: u32,
        step_index: u32,
        dt: f32,
    }

    struct Slot {
        pool: vk::CommandPool,
        cmd: vk::CommandBuffer,
        fence: vk::Fence,
        in_flight: bool,
    }

    pub(super) struct GpuStress {
        _entry: Entry,
        instance: ash::Instance,
        device: ash::Device,
        gfx_queue: vk::Queue,
        compute_queue: vk::Queue,
        pub(super) gfx_family: u32,
        pub(super) compute_family: u32,
        pub(super) device_name: String,

        // Rasterization resources
        vertex_buf: vk::Buffer,
        vertex_mem: vk::DeviceMemory,
        index_buf: vk::Buffer,
        index_mem: vk::DeviceMemory,
        index_count: u32,
        color_img: vk::Image,
        color_mem: vk::DeviceMemory,
        color_view: vk::ImageView,
        depth_img: vk::Image,
        depth_mem: vk::DeviceMemory,
        depth_view: vk::ImageView,
        raster_layout: vk::PipelineLayout,
        raster_pipeline: vk::Pipeline,
        gfx_slots: Vec<Slot>,
        color_initialized: bool,

        // Compute resources
        ssbo_buf: vk::Buffer,
        ssbo_mem: vk::DeviceMemory,
        compute_set_layout: vk::DescriptorSetLayout,
        compute_desc_pool: vk::DescriptorPool,
        compute_set: vk::DescriptorSet,
        compute_layout: vk::PipelineLayout,
        compute_pipeline: vk::Pipeline,
        compute_slots: Vec<Slot>,
        ssbo_initialized: bool,

        // Config and progress
        raster_draws: u32,
        raster_instances: u32,
        compute_groups: u32,
        compute_passes: u32,
        pub(super) gfx_submitted: u64,
        pub(super) gfx_completed: u64,
        pub(super) compute_submitted: u64,
        pub(super) compute_completed: u64,
        started: std::time::Instant,
    }

    impl GpuStress {
        #[expect(
            clippy::too_many_lines,
            reason = "Vulkan device, mesh, targets, and both pipelines initialize in one owned transaction"
        )]
        pub(super) fn new(
            expected_device: &str,
            raster_draws: u32,
            raster_instances: u32,
            compute_groups: u32,
            compute_passes: u32,
        ) -> Result<Self> {
            // SAFETY: Loads the system Vulkan loader once for this stress device.
            let entry = unsafe { Entry::load() }?;
            let app = vk::ApplicationInfo::default()
                .application_name(c"floaters-latency-stress")
                .api_version(vk::API_VERSION_1_3);
            let instance_info = vk::InstanceCreateInfo::default().application_info(&app);
            // SAFETY: ApplicationInfo is valid for the duration of create_instance.
            let instance = unsafe { entry.create_instance(&instance_info, None) }?;
            // SAFETY: Instance was created above and is live.
            let physicals = unsafe { instance.enumerate_physical_devices() }?;
            let mut chosen = None;
            for physical in physicals {
                // SAFETY: Physical device handle came from enumerate_physical_devices.
                let props = unsafe { instance.get_physical_device_properties(physical) };
                // SAFETY: device_name is a NUL-terminated Vulkan string.
                let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                if name == expected_device {
                    chosen = Some((physical, name));
                    break;
                }
            }
            let (physical, device_name) = chosen.ok_or_else(|| {
                format!("stress workload could not match window GPU {expected_device:?}")
            })?;
            // SAFETY: Physical device handle is valid.
            let families =
                unsafe { instance.get_physical_device_queue_family_properties(physical) };
            let gfx_family = families
                .iter()
                .position(|props| props.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                .ok_or("GPU has no graphics queue family")?;
            let compute_family = families
                .iter()
                .position(|props| {
                    props.queue_flags.contains(vk::QueueFlags::COMPUTE)
                        && !props.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                })
                .ok_or("GPU has no dedicated async compute queue family")?;
            let gfx_family = u32::try_from(gfx_family)?;
            let compute_family = u32::try_from(compute_family)?;

            let priority = [0.5f32];
            let queue_infos = [
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(gfx_family)
                    .queue_priorities(&priority),
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(compute_family)
                    .queue_priorities(&priority),
            ];
            let mut features13 = vk::PhysicalDeviceVulkan13Features::default()
                .dynamic_rendering(true)
                .synchronization2(true);
            let device_info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queue_infos)
                .push_next(&mut features13);
            // SAFETY: Queue family indices and Vulkan 1.3 features are valid for this physical device.
            let device = unsafe { instance.create_device(physical, &device_info, None) }?;
            // SAFETY: Queue index 0 was requested for both families.
            let gfx_queue = unsafe { device.get_device_queue(gfx_family, 0) };
            // SAFETY: Queue index 0 was requested for compute_family.
            let compute_queue = unsafe { device.get_device_queue(compute_family, 0) };
            // SAFETY: Physical device handle is valid.
            let mem_props = unsafe { instance.get_physical_device_memory_properties(physical) };

            // Build 32x32 3D displaced mesh (1089 vertices, 2048 triangles = 6144 indices).
            let (vertices, indices) = build_grid_mesh(32);
            let index_count = u32::try_from(indices.len())?;
            let (vertex_buf, vertex_mem) = create_host_buffer(
                &device,
                &mem_props,
                as_bytes(&vertices),
                vk::BufferUsageFlags::VERTEX_BUFFER,
            )?;
            let (index_buf, index_mem) = create_host_buffer(
                &device,
                &mem_props,
                as_bytes(&indices),
                vk::BufferUsageFlags::INDEX_BUFFER,
            )?;

            // Color + depth render targets (1920x1080).
            let (color_img, color_mem, color_view) = create_image_2d(
                &device,
                &mem_props,
                RASTER_W,
                RASTER_H,
                vk::Format::R8G8B8A8_UNORM,
                vk::ImageUsageFlags::COLOR_ATTACHMENT,
                vk::ImageAspectFlags::COLOR,
            )?;
            let (depth_img, depth_mem, depth_view) = create_image_2d(
                &device,
                &mem_props,
                RASTER_W,
                RASTER_H,
                vk::Format::D32_SFLOAT,
                vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
                vk::ImageAspectFlags::DEPTH,
            )?;

            // Raster pipeline (dynamic rendering, depth test, alpha blending).
            let (raster_layout, raster_pipeline) = create_raster_pipeline(&device)?;

            // Compute storage buffer (32 MiB) + descriptor + pipeline.
            let ssbo_bytes = u64::from(COMPUTE_ELEMENTS) * 16;
            let (ssbo_buf, ssbo_mem) = create_device_buffer(
                &device,
                &mem_props,
                ssbo_bytes,
                vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
            )?;
            let (
                compute_set_layout,
                compute_desc_pool,
                compute_set,
                compute_layout,
                compute_pipeline,
            ) = create_compute_pipeline(&device, ssbo_buf, ssbo_bytes)?;

            let gfx_slots = create_slots(&device, gfx_family, IN_FLIGHT)?;
            let compute_slots = create_slots(&device, compute_family, IN_FLIGHT)?;

            Ok(Self {
                _entry: entry,
                instance,
                device,
                gfx_queue,
                compute_queue,
                gfx_family,
                compute_family,
                device_name,
                vertex_buf,
                vertex_mem,
                index_buf,
                index_mem,
                index_count,
                color_img,
                color_mem,
                color_view,
                depth_img,
                depth_mem,
                depth_view,
                raster_layout,
                raster_pipeline,
                gfx_slots,
                color_initialized: false,
                ssbo_buf,
                ssbo_mem,
                compute_set_layout,
                compute_desc_pool,
                compute_set,
                compute_layout,
                compute_pipeline,
                compute_slots,
                ssbo_initialized: false,
                raster_draws,
                raster_instances,
                compute_groups,
                compute_passes,
                gfx_submitted: 0,
                gfx_completed: 0,
                compute_submitted: 0,
                compute_completed: 0,
                started: std::time::Instant::now(),
            })
        }

        pub(super) fn tick(&mut self) -> Result<()> {
            self.reap_and_submit_raster()?;
            self.reap_and_submit_compute()?;
            Ok(())
        }

        #[expect(
            clippy::too_many_lines,
            reason = "Dynamic rendering setup and draw recording share one command buffer"
        )]
        fn reap_and_submit_raster(&mut self) -> Result<()> {
            for slot in &mut self.gfx_slots {
                if slot.in_flight {
                    // SAFETY: Fence belongs to this device and slot is in flight.
                    let ready = unsafe { self.device.get_fence_status(slot.fence) }?;
                    if ready {
                        slot.in_flight = false;
                        self.gfx_completed += 1;
                    }
                }
            }
            let Some(slot_idx) = self.gfx_slots.iter().position(|slot| !slot.in_flight) else {
                return Ok(());
            };
            let cmd = self.gfx_slots[slot_idx].cmd;
            let pool = self.gfx_slots[slot_idx].pool;
            let fence = self.gfx_slots[slot_idx].fence;
            // SAFETY: Slot fence signaled (or never submitted), so pool and fence can be reset.
            unsafe {
                self.device
                    .reset_command_pool(pool, vk::CommandPoolResetFlags::empty())
            }?;
            // SAFETY: Slot is idle and fence is exclusively owned here.
            unsafe { self.device.reset_fences(&[fence]) }?;
            // SAFETY: Command buffer is reset and ready for one-time recording.
            unsafe {
                self.device.begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
            }?;

            if !self.color_initialized {
                transition_image(
                    &self.device,
                    cmd,
                    self.color_img,
                    vk::ImageAspectFlags::COLOR,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                );
                transition_image(
                    &self.device,
                    cmd,
                    self.depth_img,
                    vk::ImageAspectFlags::DEPTH,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                );
                self.color_initialized = true;
            }

            let color_attachment = [vk::RenderingAttachmentInfo::default()
                .image_view(self.color_view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: [0.04, 0.06, 0.1, 1.0],
                    },
                })];
            let depth_attachment = vk::RenderingAttachmentInfo::default()
                .image_view(self.depth_view)
                .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::DONT_CARE)
                .clear_value(vk::ClearValue {
                    depth_stencil: vk::ClearDepthStencilValue {
                        depth: 1.0,
                        stencil: 0,
                    },
                });
            let render_info = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D {
                        width: RASTER_W,
                        height: RASTER_H,
                    },
                })
                .layer_count(1)
                .color_attachments(&color_attachment)
                .depth_attachment(&depth_attachment);
            // SAFETY: Color and depth views are in attachment optimal layouts and live.
            unsafe { self.device.cmd_begin_rendering(cmd, &render_info) };
            // SAFETY: Raster pipeline matches the dynamic rendering formats.
            unsafe {
                self.device.cmd_bind_pipeline(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.raster_pipeline,
                );
            }
            let viewport = [vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
                min_depth: 0.0,
                max_depth: 1.0,
            }];
            let scissor = [vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D {
                    width: RASTER_W,
                    height: RASTER_H,
                },
            }];
            // SAFETY: Dynamic viewport and scissor are declared in the pipeline.
            unsafe { self.device.cmd_set_viewport(cmd, 0, &viewport) };
            // SAFETY: Scissor matches dynamic state.
            unsafe { self.device.cmd_set_scissor(cmd, 0, &scissor) };
            // SAFETY: Vertex buffer is valid and bound to binding 0.
            unsafe {
                self.device
                    .cmd_bind_vertex_buffers(cmd, 0, &[self.vertex_buf], &[0]);
            }
            // SAFETY: Index buffer contains index_count u32 indices.
            unsafe {
                self.device
                    .cmd_bind_index_buffer(cmd, self.index_buf, 0, vk::IndexType::UINT32);
            }

            let time = self.started.elapsed().as_secs_f32();
            for pass in 0..self.raster_draws {
                let push = RasterPush {
                    time,
                    aspect: 1920.0 / 1080.0,
                    pass_index: pass,
                    pad: 0,
                };
                // SAFETY: Push constant range covers 16 bytes for vertex and fragment stages.
                unsafe {
                    self.device.cmd_push_constants(
                        cmd,
                        self.raster_layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        as_bytes(std::slice::from_ref(&push)),
                    );
                }
                // SAFETY: Vertex and index buffers cover all drawn indices.
                unsafe {
                    self.device.cmd_draw_indexed(
                        cmd,
                        self.index_count,
                        self.raster_instances,
                        0,
                        0,
                        0,
                    );
                }
            }
            // SAFETY: Dynamic rendering was begun above.
            unsafe { self.device.cmd_end_rendering(cmd) };
            // SAFETY: Command buffer recording is complete.
            unsafe { self.device.end_command_buffer(cmd) }?;

            let cmds = [cmd];
            let submit = [vk::SubmitInfo::default().command_buffers(&cmds)];
            // SAFETY: Graphics queue is owned exclusively by this thread; resources outlive submission.
            unsafe { self.device.queue_submit(self.gfx_queue, &submit, fence) }?;
            self.gfx_slots[slot_idx].in_flight = true;
            self.gfx_submitted += 1;
            Ok(())
        }

        #[expect(
            clippy::too_many_lines,
            reason = "Initial SSBO fill and multi-pass compute dispatch share one command buffer"
        )]
        fn reap_and_submit_compute(&mut self) -> Result<()> {
            for slot in &mut self.compute_slots {
                if slot.in_flight {
                    // SAFETY: Fence belongs to this device and slot is in flight.
                    let ready = unsafe { self.device.get_fence_status(slot.fence) }?;
                    if ready {
                        slot.in_flight = false;
                        self.compute_completed += 1;
                    }
                }
            }
            let Some(slot_idx) = self.compute_slots.iter().position(|slot| !slot.in_flight) else {
                return Ok(());
            };
            let cmd = self.compute_slots[slot_idx].cmd;
            let pool = self.compute_slots[slot_idx].pool;
            let fence = self.compute_slots[slot_idx].fence;
            // SAFETY: Slot fence signaled (or never submitted), so pool and fence can be reset.
            unsafe {
                self.device
                    .reset_command_pool(pool, vk::CommandPoolResetFlags::empty())
            }?;
            // SAFETY: Slot is idle and fence is exclusively owned here.
            unsafe { self.device.reset_fences(&[fence]) }?;
            // SAFETY: Command buffer is reset and ready for recording.
            unsafe {
                self.device.begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
            }?;
            if !self.ssbo_initialized {
                let init_barrier = [vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
                // SAFETY: Buffer has TRANSFER_DST usage; 0x3e80_0000 is finite 0.25f32.
                unsafe {
                    self.device
                        .cmd_fill_buffer(cmd, self.ssbo_buf, 0, vk::WHOLE_SIZE, 0x3e80_0000);
                }
                // SAFETY: Makes initial SSBO fill visible to compute dispatches.
                unsafe {
                    self.device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &init_barrier,
                        &[],
                        &[],
                    );
                }
                self.ssbo_initialized = true;
            }
            // SAFETY: Compute pipeline and descriptor set are live and match.
            unsafe {
                self.device.cmd_bind_pipeline(
                    cmd,
                    vk::PipelineBindPoint::COMPUTE,
                    self.compute_pipeline,
                );
            }
            // SAFETY: Descriptor set 0 binds the 32 MiB storage buffer.
            unsafe {
                self.device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::COMPUTE,
                    self.compute_layout,
                    0,
                    &[self.compute_set],
                    &[],
                );
            }
            let barrier = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
            for pass in 0..self.compute_passes {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "Wrapping step counter modulates neighbor offsets in the compute shader"
                )]
                let step_index = (self.compute_submitted as u32)
                    .wrapping_mul(self.compute_passes)
                    .wrapping_add(pass);
                let push = ComputePush {
                    count: COMPUTE_ELEMENTS,
                    stride: 257 + (pass * 521),
                    step_index,
                    dt: 0.006,
                };
                // SAFETY: Push constant range covers 16 bytes for compute stage.
                unsafe {
                    self.device.cmd_push_constants(
                        cmd,
                        self.compute_layout,
                        vk::ShaderStageFlags::COMPUTE,
                        0,
                        as_bytes(std::slice::from_ref(&push)),
                    );
                }
                // SAFETY: Compute shader bounds-checks gl_GlobalInvocationID.x < push.count.
                unsafe { self.device.cmd_dispatch(cmd, self.compute_groups, 1, 1) };
                if pass + 1 < self.compute_passes {
                    // SAFETY: Orders consecutive compute passes on the same SSBO.
                    unsafe {
                        self.device.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::DependencyFlags::empty(),
                            &barrier,
                            &[],
                            &[],
                        );
                    }
                }
            }
            // SAFETY: Command buffer recording is complete.
            unsafe { self.device.end_command_buffer(cmd) }?;

            let cmds = [cmd];
            let submit = [vk::SubmitInfo::default().command_buffers(&cmds)];
            // SAFETY: Compute queue is owned exclusively by this thread; resources outlive submission.
            unsafe { self.device.queue_submit(self.compute_queue, &submit, fence) }?;
            self.compute_slots[slot_idx].in_flight = true;
            self.compute_submitted += 1;
            Ok(())
        }
    }

    impl Drop for GpuStress {
        fn drop(&mut self) {
            // SAFETY: Drain all in-flight graphics and compute submissions before destruction.
            let _ = unsafe { self.device.device_wait_idle() };
            for slot in self.gfx_slots.drain(..).chain(self.compute_slots.drain(..)) {
                // SAFETY: Device is idle; fence and command pool belong to this device.
                unsafe { self.device.destroy_fence(slot.fence, None) };
                // SAFETY: Device is idle; command pool owns its command buffer.
                unsafe { self.device.destroy_command_pool(slot.pool, None) };
            }
            // SAFETY: Device is idle; all handles belong to this device.
            unsafe { self.device.destroy_pipeline(self.compute_pipeline, None) };
            // SAFETY: Compute pipeline destroyed above.
            unsafe {
                self.device
                    .destroy_pipeline_layout(self.compute_layout, None);
            }
            // SAFETY: Descriptor pool owns compute_set.
            unsafe {
                self.device
                    .destroy_descriptor_pool(self.compute_desc_pool, None);
            }
            // SAFETY: Compute layout destroyed above.
            unsafe {
                self.device
                    .destroy_descriptor_set_layout(self.compute_set_layout, None);
            }
            // SAFETY: Buffer no longer referenced.
            unsafe { self.device.destroy_buffer(self.ssbo_buf, None) };
            // SAFETY: Memory allocation no longer bound.
            unsafe { self.device.free_memory(self.ssbo_mem, None) };

            // SAFETY: Device is idle; raster pipeline destroyed before layout and targets.
            unsafe { self.device.destroy_pipeline(self.raster_pipeline, None) };
            // SAFETY: Raster pipeline destroyed above.
            unsafe {
                self.device
                    .destroy_pipeline_layout(self.raster_layout, None);
            }
            // SAFETY: Image views destroyed before images.
            unsafe { self.device.destroy_image_view(self.depth_view, None) };
            // SAFETY: Depth image no longer referenced.
            unsafe { self.device.destroy_image(self.depth_img, None) };
            // SAFETY: Depth memory unbound.
            unsafe { self.device.free_memory(self.depth_mem, None) };
            // SAFETY: Color view destroyed before image.
            unsafe { self.device.destroy_image_view(self.color_view, None) };
            // SAFETY: Color image no longer referenced.
            unsafe { self.device.destroy_image(self.color_img, None) };
            // SAFETY: Color memory unbound.
            unsafe { self.device.free_memory(self.color_mem, None) };
            // SAFETY: Index buffer destroyed before memory.
            unsafe { self.device.destroy_buffer(self.index_buf, None) };
            // SAFETY: Index memory unbound.
            unsafe { self.device.free_memory(self.index_mem, None) };
            // SAFETY: Vertex buffer destroyed before memory.
            unsafe { self.device.destroy_buffer(self.vertex_buf, None) };
            // SAFETY: Vertex memory unbound.
            unsafe { self.device.free_memory(self.vertex_mem, None) };
            // SAFETY: All child device resources have been destroyed.
            unsafe { self.device.destroy_device(None) };
            // SAFETY: Device has been destroyed.
            unsafe { self.instance.destroy_instance(None) };
        }
    }

    fn as_bytes<T: Copy>(slice: &[T]) -> &[u8] {
        // SAFETY: T is Copy/repr(C) POD with no uninitialized padding read across valid byte span.
        unsafe {
            std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice))
        }
    }

    fn spirv_words(bytes: &[u8]) -> Result<Vec<u32>> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
            return Err("SPIR-V binary must be a non-empty multiple of 4 bytes".into());
        }
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&chunk| u32::from_le_bytes(chunk))
            .collect())
    }

    fn find_memory_type(
        props: &vk::PhysicalDeviceMemoryProperties,
        type_bits: u32,
        required: vk::MemoryPropertyFlags,
    ) -> Result<u32> {
        for index in 0..props.memory_type_count {
            let matches_bit = (type_bits & (1u32 << index)) != 0;
            let flags = props.memory_types[index as usize].property_flags;
            if matches_bit && flags.contains(required) {
                return Ok(index);
            }
        }
        Err("no compatible Vulkan memory type".into())
    }

    fn build_grid_mesh(segments: u32) -> (Vec<Vertex>, Vec<u32>) {
        let side = segments + 1;
        let mut vertices = Vec::with_capacity((side * side) as usize);
        let mut indices = Vec::with_capacity((segments * segments * 6) as usize);
        #[expect(
            clippy::cast_precision_loss,
            reason = "Grid coordinates are small mesh indices"
        )]
        let inv = 1.0 / segments as f32;
        for gy in 0..=segments {
            for gx in 0..=segments {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "Grid coordinates are small mesh indices"
                )]
                let tex_u = gx as f32 * inv;
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "Grid coordinates are small mesh indices"
                )]
                let tex_v = gy as f32 * inv;
                let pos_x = tex_u * 2.0 - 1.0;
                let pos_y = tex_v * 2.0 - 1.0;
                let pos_z = (pos_x * 4.0).sin() * (pos_y * 4.0).cos() * 0.28;
                let nx = -(pos_x * 4.0).cos() * (pos_y * 4.0).cos() * 0.45;
                let ny = (pos_x * 4.0).sin() * (pos_y * 4.0).sin() * 0.45;
                let nz = 1.0f32;
                let len = (nx * nx + ny * ny + nz * nz).sqrt();
                vertices.push(Vertex {
                    pos: [pos_x, pos_y, pos_z],
                    normal: [nx / len, ny / len, nz / len],
                    uv: [tex_u, tex_v],
                });
            }
        }
        for gy in 0..segments {
            for gx in 0..segments {
                let i0 = gy * side + gx;
                let i1 = i0 + 1;
                let i2 = i0 + side;
                let i3 = i2 + 1;
                indices.extend_from_slice(&[i0, i2, i1, i1, i2, i3]);
            }
        }
        (vertices, indices)
    }

    fn create_host_buffer(
        device: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        data: &[u8],
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, vk::DeviceMemory)> {
        let size = u64::try_from(data.len())?;
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: BufferCreateInfo is valid.
        let buffer = unsafe { device.create_buffer(&info, None) }?;
        // SAFETY: Buffer handle is valid.
        let req = unsafe { device.get_buffer_memory_requirements(buffer) };
        let memory_type = find_memory_type(
            mem_props,
            req.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(memory_type);
        // SAFETY: Memory type and size satisfy requirements.
        let memory = unsafe { device.allocate_memory(&alloc, None) }?;
        // SAFETY: Buffer is freshly created and offset 0 is aligned.
        unsafe { device.bind_buffer_memory(buffer, memory, 0) }?;
        // SAFETY: Host-visible coherent memory is not yet in GPU use.
        let ptr = unsafe { device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty()) }?;
        // SAFETY: Both slices cover data.len() bytes and do not overlap.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len()) };
        // SAFETY: Memory was mapped above.
        unsafe { device.unmap_memory(memory) };
        Ok((buffer, memory))
    }

    fn create_device_buffer(
        device: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        size: u64,
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, vk::DeviceMemory)> {
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: BufferCreateInfo is valid.
        let buffer = unsafe { device.create_buffer(&info, None) }?;
        // SAFETY: Buffer handle is valid.
        let req = unsafe { device.get_buffer_memory_requirements(buffer) };
        let memory_type = find_memory_type(
            mem_props,
            req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|_| {
            find_memory_type(
                mem_props,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE,
            )
        })?;
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(memory_type);
        // SAFETY: Memory type and size satisfy requirements.
        let memory = unsafe { device.allocate_memory(&alloc, None) }?;
        // SAFETY: Buffer is freshly created and offset 0 is aligned.
        unsafe { device.bind_buffer_memory(buffer, memory, 0) }?;
        Ok((buffer, memory))
    }

    fn create_image_2d(
        device: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        width: u32,
        height: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        aspect: vk::ImageAspectFlags,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView)> {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: ImageCreateInfo is valid.
        let image = unsafe { device.create_image(&info, None) }?;
        // SAFETY: Image handle is valid.
        let req = unsafe { device.get_image_memory_requirements(image) };
        let memory_type = find_memory_type(
            mem_props,
            req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(memory_type);
        // SAFETY: Memory type and size satisfy image requirements.
        let memory = unsafe { device.allocate_memory(&alloc, None) }?;
        // SAFETY: Image is freshly created and offset 0 is aligned.
        unsafe { device.bind_image_memory(image, memory, 0) }?;
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: aspect,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        // SAFETY: Bound image and format are valid.
        let view = unsafe { device.create_image_view(&view_info, None) }?;
        Ok((image, memory, view))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Vulkan graphics pipeline fixed-function state descriptors belong together"
    )]
    fn create_raster_pipeline(device: &ash::Device) -> Result<(vk::PipelineLayout, vk::Pipeline)> {
        let vert_words = spirv_words(RASTER_VERT_SPV)?;
        let frag_words = spirv_words(RASTER_FRAG_SPV)?;
        // SAFETY: Validated SPIR-V 1.3 vertex shader.
        let vert_mod = unsafe {
            device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(&vert_words),
                None,
            )
        }?;
        // SAFETY: Validated SPIR-V 1.3 fragment shader.
        let frag_mod = unsafe {
            device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(&frag_words),
                None,
            )
        }?;
        let push_ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(u32::try_from(std::mem::size_of::<RasterPush>())?)];
        // SAFETY: Push constant range is valid.
        let layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&push_ranges),
                None,
            )
        }?;

        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vert_mod)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(frag_mod)
                .name(c"main"),
        ];
        let bindings = [vk::VertexInputBindingDescription::default()
            .binding(0)
            .stride(u32::try_from(std::mem::size_of::<Vertex>())?)
            .input_rate(vk::VertexInputRate::VERTEX)];
        let attrs = [
            vk::VertexInputAttributeDescription::default()
                .binding(0)
                .location(0)
                .format(vk::Format::R32G32B32_SFLOAT)
                .offset(0),
            vk::VertexInputAttributeDescription::default()
                .binding(0)
                .location(1)
                .format(vk::Format::R32G32B32_SFLOAT)
                .offset(12),
            vk::VertexInputAttributeDescription::default()
                .binding(0)
                .location(2)
                .format(vk::Format::R32G32_SFLOAT)
                .offset(24),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(&bindings)
            .vertex_attribute_descriptions(&attrs);
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisampling = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let depth_stencil = vk::PipelineDepthStencilStateCreateInfo::default()
            .depth_test_enable(true)
            .depth_write_enable(true)
            .depth_compare_op(vk::CompareOp::LESS_OR_EQUAL);
        let blend_attachment = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let color_blending =
            vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachment);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let color_formats = [vk::Format::R8G8B8A8_UNORM];
        let mut rendering = vk::PipelineRenderingCreateInfo::default()
            .color_attachment_formats(&color_formats)
            .depth_attachment_format(vk::Format::D32_SFLOAT);
        let create_info = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterizer)
            .multisample_state(&multisampling)
            .depth_stencil_state(&depth_stencil)
            .color_blend_state(&color_blending)
            .dynamic_state(&dynamic)
            .layout(layout)
            .push_next(&mut rendering)];
        // SAFETY: All referenced pipeline state structures live across the call.
        let pipeline = unsafe {
            device.create_graphics_pipelines(vk::PipelineCache::null(), &create_info, None)
        }
        .map_err(|(_, error)| error)?[0];
        // SAFETY: Shader modules are no longer needed once pipeline creation returns.
        unsafe { device.destroy_shader_module(vert_mod, None) };
        // SAFETY: Shader modules are no longer needed once pipeline creation returns.
        unsafe { device.destroy_shader_module(frag_mod, None) };
        Ok((layout, pipeline))
    }

    fn create_compute_pipeline(
        device: &ash::Device,
        ssbo_buf: vk::Buffer,
        ssbo_bytes: u64,
    ) -> Result<(
        vk::DescriptorSetLayout,
        vk::DescriptorPool,
        vk::DescriptorSet,
        vk::PipelineLayout,
        vk::Pipeline,
    )> {
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)];
        // SAFETY: Binding array is valid.
        let set_layout = unsafe {
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )
        }?;
        let pool_sizes = [vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)];
        // SAFETY: Pool allocates one storage buffer descriptor set.
        let desc_pool = unsafe {
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&pool_sizes),
                None,
            )
        }?;
        let layouts = [set_layout];
        // SAFETY: Pool has capacity for one set matching set_layout.
        let set = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(desc_pool)
                    .set_layouts(&layouts),
            )
        }?[0];
        let buf_info = [vk::DescriptorBufferInfo::default()
            .buffer(ssbo_buf)
            .offset(0)
            .range(ssbo_bytes)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&buf_info)];
        // SAFETY: Descriptor set and buffer are valid and unused by any GPU work.
        unsafe { device.update_descriptor_sets(&write, &[]) };

        let push_ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .offset(0)
            .size(u32::try_from(std::mem::size_of::<ComputePush>())?)];
        // SAFETY: Layout references set_layout and valid push constants.
        let layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&push_ranges),
                None,
            )
        }?;
        let words = spirv_words(COMPUTE_SPV)?;
        // SAFETY: Validated SPIR-V 1.3 compute shader.
        let module = unsafe {
            device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
        }?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        let info = [vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(layout)];
        // SAFETY: Stage and layout are valid for compute pipeline creation.
        let pipeline =
            unsafe { device.create_compute_pipelines(vk::PipelineCache::null(), &info, None) }
                .map_err(|(_, error)| error)?[0];
        // SAFETY: Module is no longer needed after pipeline creation.
        unsafe { device.destroy_shader_module(module, None) };
        Ok((set_layout, desc_pool, set, layout, pipeline))
    }

    fn create_slots(device: &ash::Device, family: u32, count: usize) -> Result<Vec<Slot>> {
        let mut slots = Vec::with_capacity(count);
        for _ in 0..count {
            // SAFETY: Queue family index belongs to this device.
            let pool = unsafe {
                device.create_command_pool(
                    &vk::CommandPoolCreateInfo::default().queue_family_index(family),
                    None,
                )
            }?;
            // SAFETY: Command pool was just created.
            let cmd = unsafe {
                device.allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )
            }?[0];
            // SAFETY: Fence starts unsignaled and belongs to this device.
            let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }?;
            slots.push(Slot {
                pool,
                cmd,
                fence,
                in_flight: false,
            });
        }
        Ok(slots)
    }

    fn transition_image(
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        image: vk::Image,
        aspect: vk::ImageAspectFlags,
        old: vk::ImageLayout,
        new: vk::ImageLayout,
    ) {
        let barrier = [vk::ImageMemoryBarrier::default()
            .old_layout(old)
            .new_layout(new)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: aspect,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            })
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                    | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
            )];
        // SAFETY: Image handle is valid and command buffer is recording outside a render pass.
        unsafe {
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                    | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barrier,
            );
        }
    }
}

struct App {
    config: Config,
    window: Option<Rc<Window>>,
    renderer: Option<VulkanRenderer>,
    gpu_stress: Option<gpu::GpuStress>,
    cpu_stress: Option<CpuStress>,
    frames: u64,
    reported: Instant,
    failure: Option<Box<dyn std::error::Error>>,
}

impl App {
    fn draw(&mut self) -> Result<()> {
        if let Some(gpu_stress) = &mut self.gpu_stress {
            gpu_stress.tick()?;
        }
        let renderer = self
            .renderer
            .as_mut()
            .ok_or("window renderer unavailable")?;
        renderer.reap()?;
        if renderer.has_submission_capacity()
            && let Some(mut target) = renderer.acquire_window()?
        {
            let mut framebuffer = renderer.bind(&mut target)?;
            let width = i32::try_from(framebuffer.width())?;
            let height = i32::try_from(framebuffer.height())?;
            let size = (width, height).into();
            let full = Rectangle::from_size(size);
            let mut frame = renderer.render(&mut framebuffer, size, Transform::Normal)?;
            let bg = if self.config.stress {
                [0.08, 0.11, 0.17, 1.0]
            } else {
                [0.06, 0.14, 0.12, 1.0]
            };
            frame.clear(bg.into(), &[full])?;
            // Draw moving bars every frame so the client emits genuine visual damage at 165Hz.
            let bar_w = (width / 12).max(16);
            let span = (width - bar_w).max(1);
            let x = i32::try_from((self.frames.wrapping_mul(11)) % u64::try_from(span)?)?;
            let bar = Rectangle::new((x, height / 4).into(), (bar_w, height / 2).into());
            let accent = if self.frames.is_multiple_of(2) {
                [0.24, 0.62, 0.92, 1.0]
            } else {
                [0.92, 0.44, 0.24, 1.0]
            };
            frame.draw_solid(bar, &[full], accent.into())?;
            let _completion = frame.finish()?;
            self.frames += 1;
        }
        if self.reported.elapsed() >= Duration::from_millis(100) {
            let (gfx_sub, gfx_done, comp_sub, comp_done) =
                self.gpu_stress.as_ref().map_or((0, 0, 0, 0), |gpu| {
                    (
                        gpu.gfx_submitted,
                        gpu.gfx_completed,
                        gpu.compute_submitted,
                        gpu.compute_completed,
                    )
                });
            let cpu_ops = self.cpu_stress.as_ref().map_or(0, CpuStress::ops);
            println!(
                "stress_progress gfx_submitted={gfx_sub} gfx_completed={gfx_done} compute_submitted={comp_sub} compute_completed={comp_done} window_frames={} cpu_ops={cpu_ops}",
                self.frames
            );
            self.reported = Instant::now();
        }
        Ok(())
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let result = (|| -> Result<()> {
            let window = Rc::new(
                event_loop.create_window(
                    Window::default_attributes()
                        .with_title(self.config.title.clone())
                        .with_inner_size(winit::dpi::LogicalSize::new(
                            self.config.width,
                            self.config.height,
                        )),
                )?,
            );
            let renderer = VulkanRenderer::new_window(Rc::clone(&window))?;
            let device = renderer.device_name().to_owned();
            if self.config.stress {
                let gpu_stress = gpu::GpuStress::new(
                    &device,
                    self.config.raster_draws,
                    self.config.raster_instances,
                    self.config.compute_groups,
                    self.config.compute_passes,
                )?;
                let cpu_stress = if self.config.cpu_threads > 0 {
                    Some(CpuStress::start(self.config.cpu_threads))
                } else {
                    None
                };
                println!(
                    "stress_ready mode=stress device={:?} gfx_family={} compute_family={} cpu_threads={}",
                    gpu_stress.device_name,
                    gpu_stress.gfx_family,
                    gpu_stress.compute_family,
                    self.config.cpu_threads
                );
                self.gpu_stress = Some(gpu_stress);
                self.cpu_stress = cpu_stress;
            } else {
                println!(
                    "stress_ready mode=light device={device:?} cpu_threads={}",
                    self.config.cpu_threads
                );
            }
            self.renderer = Some(renderer);
            self.window = Some(window);
            Ok(())
        })();
        if let Err(error) = result {
            self.failure = Some(error);
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                if let Err(error) = self.draw() {
                    self.failure = Some(error);
                    event_loop.exit();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(gpu_stress) = &mut self.gpu_stress
            && let Err(error) = gpu_stress.tick()
        {
            self.failure = Some(error);
            event_loop.exit();
            return;
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(1),
        ));
    }
}

fn main() -> Result<()> {
    let config = Config::parse()?;
    let mut app = App {
        config,
        window: None,
        renderer: None,
        gpu_stress: None,
        cpu_stress: None,
        frames: 0,
        reported: Instant::now(),
        failure: None,
    };
    EventLoop::builder()
        .with_wayland()
        .build()?
        .run_app(&mut app)?;
    app.failure.map_or(Ok(()), Err)
}
