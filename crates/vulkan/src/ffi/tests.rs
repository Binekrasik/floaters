//! Vulkan dispatch mocks exercise ownership and upload accounting without allocating device memory.
use super::{
    device::{CaptureQueue, Device, Instance, Lane},
    flight::{Flight, SubmitScratch},
    formats::DmaFormat,
    image::Image,
    pipelines::Pipelines,
    *,
};
use ash::{Entry, vk};
use smithay::{
    backend::{
        allocator::{Format, Fourcc, Modifier},
        renderer::sync::{Fence, Interrupted},
    },
    utils::Rectangle,
};
use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, c_char, c_void},
};

unsafe extern "system" fn get_instance_proc_addr(
    _: vk::Instance,
    _: *const c_char,
) -> vk::PFN_vkVoidFunction {
    None
}
unsafe extern "system" fn destroy_instance(_: vk::Instance, _: *const vk::AllocationCallbacks<'_>) {
}
unsafe extern "system" fn destroy_device(_: vk::Device, _: *const vk::AllocationCallbacks<'_>) {}
macro_rules! destroy {
    ($name:ident, $ty:ty) => {
        unsafe extern "system" fn $name(
            _: vk::Device,
            _: $ty,
            _: *const vk::AllocationCallbacks<'_>,
        ) {
        }
    };
}
destroy!(destroy_pool, vk::CommandPool);
destroy!(destroy_descriptors, vk::DescriptorPool);
destroy!(destroy_query, vk::QueryPool);
destroy!(destroy_fence, vk::Fence);
destroy!(destroy_view, vk::ImageView);
destroy!(destroy_image, vk::Image);
destroy!(destroy_buffer, vk::Buffer);
destroy!(free_memory, vk::DeviceMemory);
destroy!(destroy_sampler, vk::Sampler);
destroy!(destroy_layout, vk::PipelineLayout);
destroy!(destroy_descriptor_layout, vk::DescriptorSetLayout);
destroy!(destroy_pipeline, vk::Pipeline);
unsafe extern "system" fn reset_pool(
    _: vk::Device,
    _: vk::CommandPool,
    _: vk::CommandPoolResetFlags,
) -> vk::Result {
    vk::Result::SUCCESS
}
unsafe extern "system" fn reset_descriptors(
    _: vk::Device,
    _: vk::DescriptorPool,
    _: vk::DescriptorPoolResetFlags,
) -> vk::Result {
    vk::Result::SUCCESS
}
unsafe extern "system" fn reset_fences(_: vk::Device, _: u32, _: *const vk::Fence) -> vk::Result {
    vk::Result::SUCCESS
}
unsafe extern "system" fn begin(
    _: vk::CommandBuffer,
    _: *const vk::CommandBufferBeginInfo<'_>,
) -> vk::Result {
    vk::Result::SUCCESS
}
fn loader(name: &CStr) -> *const c_void {
    match name.to_bytes() {
        b"vkDestroyDevice" => (destroy_device as *const ()).cast(),
        b"vkDestroyCommandPool" => (destroy_pool as *const ()).cast(),
        b"vkDestroyDescriptorPool" => (destroy_descriptors as *const ()).cast(),
        b"vkDestroyQueryPool" => (destroy_query as *const ()).cast(),
        b"vkDestroyFence" => (destroy_fence as *const ()).cast(),
        b"vkDestroyImageView" => (destroy_view as *const ()).cast(),
        b"vkDestroyImage" => (destroy_image as *const ()).cast(),
        b"vkDestroyBuffer" => (destroy_buffer as *const ()).cast(),
        b"vkFreeMemory" => (free_memory as *const ()).cast(),
        b"vkDestroySampler" => (destroy_sampler as *const ()).cast(),
        b"vkDestroyPipelineLayout" => (destroy_layout as *const ()).cast(),
        b"vkDestroyDescriptorSetLayout" => (destroy_descriptor_layout as *const ()).cast(),
        b"vkDestroyPipeline" => (destroy_pipeline as *const ()).cast(),
        b"vkResetCommandPool" => (reset_pool as *const ()).cast(),
        b"vkResetDescriptorPool" => (reset_descriptors as *const ()).cast(),
        b"vkResetFences" => (reset_fences as *const ()).cast(),
        b"vkBeginCommandBuffer" => (begin as *const ()).cast(),
        b"vkCreateBuffer" => (create_buffer as *const ()).cast(),
        b"vkGetBufferMemoryRequirements" => (buffer_requirements as *const ()).cast(),
        b"vkAllocateMemory" => (allocate_memory as *const ()).cast(),
        b"vkBindBufferMemory" => (bind_buffer as *const ()).cast(),
        b"vkMapMemory" => (map_memory as *const ()).cast(),
        b"vkUnmapMemory" => (unmap_memory as *const ()).cast(),
        b"vkCmdPipelineBarrier" => (pipeline_barrier as *const ()).cast(),
        b"vkCmdBeginRendering" => (begin_rendering as *const ()).cast(),
        b"vkCmdEndRendering" => (end_rendering as *const ()).cast(),
        b"vkCmdSetViewport" => (viewport as *const ()).cast(),
        b"vkEndCommandBuffer" => (end as *const ()).cast(),
        b"vkQueueSubmit" => (submit as *const ()).cast(),
        b"vkCreateSemaphore" => (create_semaphore as *const ()).cast(),
        b"vkDestroySemaphore" => (destroy_semaphore as *const ()).cast(),
        b"vkGetFenceStatus" => (fence_status as *const ()).cast(),
        b"vkWaitForFences" => (wait_fences as *const ()).cast(),
        b"vkGetSemaphoreFdKHR" => (get_semaphore_fd as *const ()).cast(),
        b"vkQueuePresentKHR" => (present as *const ()).cast(),
        _ => std::ptr::null(),
    }
}
fn device() -> Rc<Device> {
    // SAFETY: The static dispatch entry points are inert test functions with the exact Vulkan ABI.
    let entry = unsafe {
        Entry::from_static_fn(ash::StaticFn {
            get_instance_proc_addr,
        })
    };
    // SAFETY: Only explicitly mocked instance functions are called by these tests.
    let raw_instance = unsafe {
        ash::Instance::load_with(
            |name| {
                if name == c"vkDestroyInstance" {
                    (destroy_instance as *const ()).cast()
                } else if name == c"vkGetDeviceProcAddr" {
                    (get_device_proc_addr as *const ()).cast()
                } else {
                    std::ptr::null()
                }
            },
            vk::Instance::null(),
        )
    };
    let instance = Rc::new(Instance {
        entry,
        raw: raw_instance,
    });
    // SAFETY: Only explicitly mocked device functions are called; no driver receives these handles.
    let raw = unsafe { ash::Device::load_with(loader, vk::Device::null()) };
    Rc::new(Device {
        instance: Rc::clone(&instance),
        raw: raw.clone(),
        physical: vk::PhysicalDevice::null(),
        lanes: vec![Lane {
            queue: vk::Queue::null(),
            family: 0,
            composition: Composition::Graphics,
            blur: false,
            timestamp_bits: 0,
            timeline: vk::Semaphore::null(),
            signaled: Cell::new(0),
        }],
        capture: CaptureQueue {
            queue: vk::Queue::null(),
            family: 0,
            timeline: vk::Semaphore::null(),
            signaled: Cell::new(0),
        },
        composition: Composition::Graphics,
        memory_priority: false,
        calibrated: None,
        window_readable: true,
        storage_alignment: 16,
        external: Some(ash::khr::external_semaphore_fd::Device::new(
            &instance.raw,
            &raw,
        )),
        memory: vk::PhysicalDeviceMemoryProperties {
            memory_type_count: 1,
            memory_types: {
                let mut types = [vk::MemoryType::default(); 32];
                types[0].property_flags =
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
                types
            },
            ..Default::default()
        },
        surface: None,
        presenter: None,
        max_dimension: 4096,
        timestamp_period: 1.0,
        name: "mock".into(),
        render_node_id: None,
        sampler_pool: vk::DescriptorPool::null(),
    })
}
fn flight(device: &Rc<Device>) -> Flight {
    Flight {
        device: Rc::clone(device),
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
        background: false,
        submitted: false,
        staging_used: 0,
        staging_bytes: 0,
        semaphore_used: 0,
    }
}
fn engine(device: &Rc<Device>) -> Engine {
    Engine {
        flights: Vec::new(),
        capture_flights: Vec::new(),
        idle: vec![vec![flight(device), flight(device)]],
        capture_idle: vec![flight(device), flight(device)],
        created: vec![2],
        capture_created: 2,
        slots: 2,
        background_next_draw: false,
        selector: adaptive::Selector::new(1, 0),
        probes: Vec::new(),
        dma_cache: Vec::new(),
        submit_scratch: SubmitScratch::default(),
        failed: false,
        pipelines: Pipelines {
            device: Rc::clone(device),
            layout: vk::PipelineLayout::null(),
            descriptor: vk::DescriptorSetLayout::null(),
            variants: Vec::new(),
            linear: vk::Sampler::null(),
            nearest: vk::Sampler::null(),
            compose: vk::Pipeline::null(),
            compose_rects: vk::Pipeline::null(),
            compose_layout: vk::PipelineLayout::null(),
            compose_descriptor: vk::DescriptorSetLayout::null(),
            blur: vec![None],
            probe: None,
        },
        device: Rc::clone(device),
        images: Vec::new(),
        formats: Vec::new(),
        pending_waits: Vec::new(),
        window: None,
        retired_windows: Vec::new(),
        acquired: None,
        submission_id: 0,
        timings: std::collections::VecDeque::new(),
        pixel_probe: None,
        pixel_samples: std::collections::VecDeque::new(),
    }
}
fn image(device: &Rc<Device>) -> Rc<Image> {
    Rc::new(Image {
        device: Rc::clone(device),
        raw: vk::Image::null(),
        memory: vk::DeviceMemory::null(),
        view: vk::ImageView::null(),
        width: 1,
        height: 1,
        format: Fourcc::Argb8888,
        layout: Cell::new(vk::ImageLayout::UNDEFINED),
        dma: None,
        dma_identity: None,
        age: Cell::new(0),
        renderable: true,
        readable: true,
        usage: vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::SAMPLED,
        pixels: RefCell::new(None),
        dirty: Cell::new(None),
        attachment: vk::ImageView::null(),
        swapchain: None,
        uses: Cell::new([0; 2]),
        capture_use: Cell::new(0),
        sampler_sets: Cell::new([vk::DescriptorSet::null(); 2]),
    })
}
#[derive(Debug)]
struct NonExportable;
impl Fence for NonExportable {
    fn is_signaled(&self) -> bool {
        false
    }
    fn wait(&self) -> Result<(), Interrupted> {
        Err(Interrupted)
    }
    fn is_exportable(&self) -> bool {
        false
    }
    fn export(&self) -> Option<OwnedFd> {
        None
    }
}
use ash::vk::Handle;
thread_local! { static MAPPED: std::cell::UnsafeCell<[u8; 4096]> = const { std::cell::UnsafeCell::new([0; 4096]) }; }
unsafe extern "system" fn get_device_proc_addr(
    _: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    // SAFETY: ash passes a NUL-terminated Vulkan function name.
    let name = unsafe { CStr::from_ptr(name) };
    let function = loader(name);
    if function.is_null() {
        None
    } else {
        // SAFETY: Vulkan's generic entry point ABI permits the loader to return any Vulkan function pointer.
        Some(unsafe { std::mem::transmute::<*const c_void, unsafe extern "system" fn()>(function) })
    }
}
unsafe extern "system" fn create_buffer(
    _: vk::Device,
    _: *const vk::BufferCreateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Buffer,
) -> vk::Result {
    // SAFETY: ash passes a writable buffer-handle output.
    unsafe { out.write(vk::Buffer::from_raw(1)) };
    vk::Result::SUCCESS
}
unsafe extern "system" fn buffer_requirements(
    _: vk::Device,
    _: vk::Buffer,
    out: *mut vk::MemoryRequirements,
) {
    // SAFETY: ash passes a writable requirements output; mocks reserve only the small mapped test region.
    unsafe {
        out.write(vk::MemoryRequirements {
            size: 4096,
            alignment: 1,
            memory_type_bits: 1,
        });
    };
}
unsafe extern "system" fn allocate_memory(
    _: vk::Device,
    _: *const vk::MemoryAllocateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::DeviceMemory,
) -> vk::Result {
    // SAFETY: ash passes a writable device-memory handle output.
    unsafe { out.write(vk::DeviceMemory::from_raw(1)) };
    vk::Result::SUCCESS
}
unsafe extern "system" fn bind_buffer(
    _: vk::Device,
    _: vk::Buffer,
    _: vk::DeviceMemory,
    _: vk::DeviceSize,
) -> vk::Result {
    vk::Result::SUCCESS
}
unsafe extern "system" fn map_memory(
    _: vk::Device,
    _: vk::DeviceMemory,
    _: vk::DeviceSize,
    _: vk::DeviceSize,
    _: vk::MemoryMapFlags,
    out: *mut *mut c_void,
) -> vk::Result {
    MAPPED.with(|memory| {
        // SAFETY: The thread-local allocation remains stable; test copies use at most 4096 bytes with one mapping.
        unsafe { out.write(memory.get().cast()) };
    });
    vk::Result::SUCCESS
}
unsafe extern "system" fn unmap_memory(_: vk::Device, _: vk::DeviceMemory) {}
unsafe extern "system" fn pipeline_barrier(
    _: vk::CommandBuffer,
    _: vk::PipelineStageFlags,
    _: vk::PipelineStageFlags,
    _: vk::DependencyFlags,
    _: u32,
    _: *const vk::MemoryBarrier<'_>,
    _: u32,
    _: *const vk::BufferMemoryBarrier<'_>,
    _: u32,
    _: *const vk::ImageMemoryBarrier<'_>,
) {
}
unsafe extern "system" fn begin_rendering(_: vk::CommandBuffer, _: *const vk::RenderingInfo<'_>) {}
unsafe extern "system" fn end_rendering(_: vk::CommandBuffer) {}
unsafe extern "system" fn viewport(_: vk::CommandBuffer, _: u32, _: u32, _: *const vk::Viewport) {}
unsafe extern "system" fn end(_: vk::CommandBuffer) -> vk::Result {
    vk::Result::SUCCESS
}
unsafe extern "system" fn submit(
    _: vk::Queue,
    _: u32,
    _: *const vk::SubmitInfo<'_>,
    _: vk::Fence,
) -> vk::Result {
    vk::Result::SUCCESS
}
unsafe extern "system" fn create_semaphore(
    _: vk::Device,
    _: *const vk::SemaphoreCreateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Semaphore,
) -> vk::Result {
    // SAFETY: ash passes a writable semaphore handle output.
    unsafe { out.write(vk::Semaphore::from_raw(1)) };
    vk::Result::SUCCESS
}
unsafe extern "system" fn destroy_semaphore(
    _: vk::Device,
    _: vk::Semaphore,
    _: *const vk::AllocationCallbacks<'_>,
) {
}
unsafe extern "system" fn get_semaphore_fd(
    _: vk::Device,
    _: *const vk::SemaphoreGetFdInfoKHR<'_>,
    out: *mut i32,
) -> vk::Result {
    // SAFETY: ash passes a writable fd output; -1 denotes an already signaled SYNC_FD payload.
    unsafe { out.write(-1) };
    vk::Result::SUCCESS
}
thread_local! { static ACQUIRE_READY: Cell<bool> = const { Cell::new(true) }; }
unsafe extern "system" fn fence_status(_: vk::Device, fence: vk::Fence) -> vk::Result {
    if fence == vk::Fence::from_raw(99) && !ACQUIRE_READY.with(Cell::get) {
        vk::Result::NOT_READY
    } else {
        vk::Result::SUCCESS
    }
}
unsafe extern "system" fn wait_fences(
    _: vk::Device,
    _: u32,
    _: *const vk::Fence,
    _: vk::Bool32,
    _: u64,
) -> vk::Result {
    vk::Result::SUCCESS
}
static PRESENT_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
unsafe extern "system" fn present(_: vk::Queue, _: *const vk::PresentInfoKHR<'_>) -> vk::Result {
    let _gate = PRESENT_GATE.lock().expect("test presentation gate");
    vk::Result::SUCCESS
}

#[test]
fn rejected_frames_recycle_both_slots_and_a_later_draw_succeeds() {
    let device = device();
    let mut engine = engine(&device);
    let target = image(&device);
    for _ in 0..4 {
        assert!(matches!(
            engine.draw(&target, &[], &[SyncPoint::from(NonExportable)]),
            Err(Error::Unsupported("frame wait needs a sync-file"))
        ));
        assert_eq!(engine.idle[0].len(), 2);
        assert!(engine.flights.is_empty());
    }
    assert!(engine.draw(&target, &[], &[]).unwrap().is_reached());
    engine.reap().unwrap();
    assert_eq!(engine.idle[0].len(), 2);
}
#[test]
fn staging_history_charges_current_bytes_and_trims_unused_allocations() {
    let device = device();
    let mut flight = flight(&device);
    for sizes in [
        [4, 4, 256 * 1024 * 1024],
        [4, 256 * 1024 * 1024, 4],
        [256 * 1024 * 1024, 4, 4],
    ] {
        flight.start().unwrap();
        for size in sizes {
            flight.staging(size).unwrap();
        }
        flight.recycle();
        assert!(
            flight
                .buffers
                .iter()
                .map(|buffer| buffer.len)
                .sum::<usize>()
                <= 512 * 1024 * 1024
        );
    }
    flight.start().unwrap();
    for _ in 0..3 {
        flight.stage(&[42; 4]).unwrap();
    }
    assert_eq!(flight.staging_bytes, 12);
    assert_eq!(
        flight
            .buffers
            .iter()
            .map(|buffer| buffer.len)
            .sum::<usize>(),
        12
    );
    flight.recycle();
    flight.start().unwrap();
    flight.stage(&[1; 4]).unwrap();
    flight.recycle();
    assert_eq!(flight.buffers.len(), 1);
}
#[test]
fn strided_upload_copies_only_dirty_rows_into_packed_staging() {
    let device = device();
    let mut flight = flight(&device);
    flight
        .stage_rows(&[1, 2, 3, 4, 99, 99, 5, 6, 7, 8], 6, 4, 2)
        .unwrap();
    MAPPED.with(|memory| {
        // SAFETY: stage_rows unmapped its exclusive view before this test reads the thread-local backing bytes.
        let contents = unsafe { &*memory.get() };
        assert_eq!(contents.get(..8).unwrap(), &[1, 2, 3, 4, 5, 6, 7, 8]);
    });
}
#[test]
fn texture_and_target_capabilities_are_independent() {
    for sampled in [false, true] {
        for renderable in [false, true] {
            let format = DmaFormat {
                planes: 1,
                format: Format {
                    code: Fourcc::Argb8888,
                    modifier: Modifier::Linear,
                },
                sampled,
                renderable,
                readable: renderable,
                texture_flags: vk::ImageUsageFlags::SAMPLED,
                target_flags: vk::ImageUsageFlags::COLOR_ATTACHMENT,
            };
            assert_eq!(format.supports(false), sampled);
            assert_eq!(format.supports(true), renderable);
        }
    }
    let device = device();
    let mut first = image(&device);
    let mut second = image(&device);
    Rc::get_mut(&mut first).unwrap().dma_identity = Some((1, 2));
    Rc::get_mut(&mut second).unwrap().dma_identity = Some((1, 2));
    assert!(first.aliases(&second));
    Rc::get_mut(&mut second).unwrap().dma_identity = Some((1, 3));
    assert!(!first.aliases(&second));
}
#[test]
fn blocking_present_runs_on_the_owned_worker_and_excludes_queue_submissions() {
    let gate = PRESENT_GATE.lock().unwrap();
    let device = device();
    let presenter =
        wsi::presenter::Presenter::new(&device.instance.raw, &device.raw, device.lanes[0].queue)
            .unwrap();
    let reply = presenter
        .present(
            vk::SwapchainKHR::null(),
            0,
            vk::Semaphore::null(),
            vk::Fence::null(),
        )
        .unwrap();
    assert!(presenter.busy());
    assert!(matches!(
        presenter.present(
            vk::SwapchainKHR::null(),
            0,
            vk::Semaphore::null(),
            vk::Fence::null()
        ),
        Err(Error::Busy)
    ));
    drop(gate);
    assert_eq!(
        reply
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap(),
        Ok(false)
    );
    drop(presenter);
}

#[test]
fn legal_decorated_window_scene_and_clipped_damage_fit_the_command_budget() {
    use smithay::backend::renderer::{Frame, Renderer};
    let device = device();
    let mut renderer = crate::VulkanRenderer {
        engine: engine(&device),
        context: smithay::backend::renderer::ContextId::new(),
        downscale: TextureFilter::Linear,
        upscale: TextureFilter::Linear,
        flags: smithay::backend::renderer::DebugFlags::empty(),
        command_scratch: Vec::new(),
    };
    let mut target = crate::VulkanFramebuffer {
        image: image(&device),
        _target: std::marker::PhantomData,
    };
    let mut frame = renderer
        .render(
            &mut target,
            (1, 1).into(),
            smithay::utils::Transform::Normal,
        )
        .unwrap();
    let clipped = vec![Rectangle::new((10, 10).into(), (1, 1).into()); 65_537];
    frame.clear([0.0; 4].into(), &clipped).unwrap();
    assert_eq!(frame.command_count, 0);
    let damage = [Rectangle::from_size((1, 1).into())];
    frame.clear([0.0; 4].into(), &damage).unwrap();
    for _ in 0..512 * 8 {
        frame
            .draw_solid(
                Rectangle::from_size((1, 1).into()),
                &damage,
                [1.0; 4].into(),
            )
            .unwrap();
    }
    assert_eq!(frame.command_count, 4097);
    assert_eq!(frame.commands.len(), 4097);
    let fragmented = vec![Rectangle::from_size((1, 1).into()); 20];
    frame
        .draw_solid(
            Rectangle::from_size((1, 1).into()),
            &fragmented,
            [1.0; 4].into(),
        )
        .unwrap();
    assert_eq!(frame.commands.len(), 4098);
    assert!(
        matches!(frame.commands.last(), Some(Draw::Quad { scissors, .. }) if scissors.len() == 20)
    );
}

#[test]
fn render_completion_does_not_recycle_an_outstanding_acquire_fence() {
    let device = device();
    let mut flight = flight(&device);
    flight.acquire_fence = vk::Fence::from_raw(99);
    flight.acquire_pending = true;
    ACQUIRE_READY.with(|ready| ready.set(false));
    assert!(!flight.complete().unwrap());
    ACQUIRE_READY.with(|ready| ready.set(true));
    assert!(flight.complete().unwrap());
}

#[test]
fn device_clock_intervals_survive_wraparound_and_never_run_backwards() {
    let mut device = device();
    let lanes = &mut Rc::get_mut(&mut device).expect("sole owner").lanes;
    lanes[0].timestamp_bits = 36;
    let last = (1u64 << 36) - 1;
    let ns = std::time::Duration::from_nanos;
    assert_eq!(adaptive::elapsed(&device, 0, 100, 350), ns(250));
    assert_eq!(adaptive::elapsed(&device, 0, last - 9, 40), ns(50));
    assert_eq!(adaptive::elapsed(&device, 0, 350, 100), ns(0));
    // The device clock has 64 bits, timestamps only those of their queue.
    assert_eq!(adaptive::elapsed(&device, 0, (7 << 36) + 100, 350), ns(250));
}
