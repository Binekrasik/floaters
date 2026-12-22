//! Vulkan and Linux FFI boundary. Only this module touches driver handles or raw memory.
//!
//! Device, image, and submission owners keep resources alive across queued GPU access.
//! Engine excludes queue submissions while its owned presentation worker is active.
//! Shutdown waits for completion; ordinary GPU and swapchain retirement only polls.
#![allow(
    unsafe_code,
    reason = "Vulkan and DMA-BUF FFI are isolated behind owned, validated resources"
)]

mod adaptive;
mod blur;
mod compose;
mod priority;
mod wsi;

use crate::PresentationWindow;
use crate::{Composition, Error, GpuPriority, SubmissionTiming};
use ash::{Entry, vk};
use raw_window_handle::HasDisplayHandle;
use smithay::{
    backend::{
        allocator::{Buffer as _, Format, Fourcc, Modifier, dmabuf::Dmabuf, format::FormatSet},
        renderer::{
            TextureFilter,
            sync::{Fence, Interrupted, SyncPoint},
        },
    },
    utils::{Buffer, Rectangle, Size},
};
use std::{
    cell::{Cell, RefCell},
    ffi::CStr,
    io::{Seek as _, SeekFrom},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::Path,
    rc::{Rc, Weak},
};

const WAIT_NS: u64 = 5_000_000_000;
/// Size of the quad shaders' push constants: four vertices, the color, the texture flag, the
/// clip radius and, at offset 96, the clip rectangle.
const PUSH_BYTES: usize = 112;
const FORMATS: [Fourcc; 4] = [
    Fourcc::Argb8888,
    Fourcc::Xrgb8888,
    Fourcc::Abgr8888,
    Fourcc::Xbgr8888,
];
/// Formats without an alpha channel; their views swizzle alpha to one.
fn opaque_format(format: Fourcc) -> bool {
    matches!(format, Fourcc::Xrgb8888 | Fourcc::Xbgr8888)
}

/// A rectangle `[x0, y0, x1, y1)` in target pixels with circular corners of `radius`
/// pixels, which the shaders clamp to half the shorter side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RoundedMask {
    pub(super) bounds: [f32; 4],
    pub(super) radius: f32,
}

/// Inline-optimized list of `[x, y, w, h]` target rectangles so typical quads (1-4 rects)
/// allocate zero heap memory per frame.
#[derive(Debug)]
pub(super) enum RectList {
    Inline { items: [[u32; 4]; 4], len: u8 },
    Heap(Vec<[u32; 4]>),
}
impl RectList {
    pub(super) const fn new() -> Self {
        Self::Inline {
            items: [[0; 4]; 4],
            len: 0,
        }
    }
    pub(super) fn push(&mut self, rect: [u32; 4]) {
        match self {
            Self::Inline { items, len } => {
                let index = usize::from(*len);
                if index < items.len() {
                    items[index] = rect;
                    *len += 1;
                } else {
                    let mut heap = Vec::with_capacity(8);
                    heap.extend_from_slice(items);
                    heap.push(rect);
                    *self = Self::Heap(heap);
                }
            }
            Self::Heap(heap) => heap.push(rect),
        }
    }
    pub(super) fn as_slice(&self) -> &[[u32; 4]] {
        match self {
            Self::Inline { items, len } => &items[..usize::from(*len)],
            Self::Heap(heap) => heap.as_slice(),
        }
    }
    pub(super) fn len(&self) -> usize {
        self.as_slice().len()
    }
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
impl std::ops::Deref for RectList {
    type Target = [[u32; 4]];
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

#[derive(Debug)]
pub(super) enum Draw {
    Blur {
        scissor: [u32; 4],
        settings: crate::BlurSettings,
        /// Clips the filtered contribution inside `scissor` to a rounded shape.
        mask: Option<RoundedMask>,
        /// Receives the filtered region, premultiplied by the mask's coverage, instead of
        /// the canvas. The image has the size of `scissor`.
        capture: Option<Rc<Image>>,
    },
    Clear {
        color: [f32; 4],
        scissor: [u32; 4],
    },
    Quad {
        image: Option<Rc<Image>>,
        vertices: [[f32; 4]; 4],
        color: [f32; 4],
        scissors: RectList,
        /// `[x, y, w, h]` target rectangles where the source is opaque before `color` applies.
        opaque: RectList,
        filter: TextureFilter,
        /// Clips the quad to a rounded shape; edge pixels blend by their coverage.
        mask: Option<RoundedMask>,
    },
}

struct Instance {
    entry: Entry,
    raw: ash::Instance,
}
impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: Device owners retain this instance and all devices have been destroyed.
        unsafe { self.raw.destroy_instance(None) };
    }
}
/// One queue and the composition path its submissions record.
struct Lane {
    queue: vk::Queue,
    family: u32,
    /// [`Composition::Compute`] records `compose.comp` on a compute-only queue;
    /// [`Composition::Graphics`] records the graphics pipeline.
    composition: Composition,
    /// Whether the queue family runs compute shaders, which the backdrop blur needs.
    blur: bool,
    timestamp_bits: u32,
    /// Counts this lane's submissions on adaptive devices, so the other lane can wait for
    /// the ones that used an image before it touches the image; null on single-lane devices.
    timeline: vk::Semaphore,
    /// Value of this lane's latest timeline signal.
    signaled: Cell<u64>,
}
/// Dedicated async queue for capture transfers so screen capture does not contend with display
/// composition on the GPU.
struct CaptureQueue {
    queue: vk::Queue,
    family: u32,
    /// Timeline semaphore tracking capture reads on device-local images so a display lane reusing
    /// that image waits on the GPU if a capture copy is still in flight; null when unsupported.
    timeline: vk::Semaphore,
    signaled: Cell<u64>,
}

struct Device {
    instance: Rc<Instance>,
    raw: ash::Device,
    physical: vk::PhysicalDevice,
    /// One lane, or for [`Composition::Adaptive`] a compute lane followed by a graphics lane.
    lanes: Vec<Lane>,
    /// Dedicated lower-priority queue for capture transfers (falls back to `lanes[0]` on single-queue GPUs).
    capture: CaptureQueue,
    /// The configured composition after fallback.
    composition: Composition,
    /// Whether `VK_EXT_memory_priority` is enabled for compositor allocations.
    memory_priority: bool,
    /// Present when `VK_EXT_calibrated_timestamps` reads the device clock for lane probes.
    calibrated: Option<ash::ext::calibrated_timestamps::Device>,
    /// Whether swapchain images of the window surface can be transfer sources, which
    /// graphics composition needs to blur them in place.
    window_readable: bool,
    /// Storage-buffer offset alignment for compute command segments, a power of two.
    storage_alignment: usize,
    external: Option<ash::khr::external_semaphore_fd::Device>,
    memory: vk::PhysicalDeviceMemoryProperties,
    surface: Option<Rc<wsi::Surface>>,
    presenter: Option<wsi::presenter::Presenter>,
    max_dimension: u32,
    timestamp_period: f32,
    name: String,
    render_node_id: Option<libc::dev_t>,
    /// Persistent `FREE_DESCRIPTOR_SET` pool for per-image cached graphics sampler descriptor sets,
    /// avoiding per-frame `vkResetDescriptorPool`/`vkAllocateDescriptorSets`/`vkUpdateDescriptorSets`.
    sampler_pool: vk::DescriptorPool,
}
impl Device {
    /// Whether some lane records `composition`.
    fn supports(&self, composition: Composition) -> bool {
        self.lanes
            .iter()
            .any(|lane| lane.composition == composition)
    }
    /// The lane recording `composition`.
    fn lane_of(&self, composition: Composition) -> Option<usize> {
        self.lanes
            .iter()
            .position(|lane| lane.composition == composition)
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        self.presenter.take();
        if self.sampler_pool != vk::DescriptorPool::null() {
            // SAFETY: Every Image holding a set from this pool has already dropped before Device::drop.
            unsafe { self.raw.destroy_descriptor_pool(self.sampler_pool, None) };
        }
        // SAFETY: Engine drained every capture submission before dropping the device; null handles are permitted.
        unsafe { self.raw.destroy_semaphore(self.capture.timeline, None) };
        for lane in &self.lanes {
            // SAFETY: Engine drained every submission that signals or waits on this semaphore; null handles are permitted.
            unsafe { self.raw.destroy_semaphore(lane.timeline, None) };
        }
        // SAFETY: Every resource retains this device and Engine drains submissions before its final reference is dropped.
        unsafe { self.raw.destroy_device(None) };
    }
}
impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// How an imported DMA-BUF image retains its backing file descriptors.
enum DmaRef {
    /// Target or uncached DMA-BUF import: keeps a strong `Dmabuf` alive as long as the image lives.
    Strong(Dmabuf),
    /// Cached client-texture DMA-BUF import: holds a `WeakDmabuf` so destroying the client's
    /// `wl_buffer` drops the `Dmabuf` immediately instead of being pinned by the cache, plus
    /// duplicated plane fds for sync-file export/import while a submission retains the image.
    Cached {
        weak: smithay::backend::allocator::dmabuf::WeakDmabuf,
        fds: Vec<OwnedFd>,
    },
}
impl DmaRef {
    fn matches(&self, other: &Dmabuf) -> bool {
        match self {
            Self::Strong(dma) => dma == other,
            Self::Cached { weak, .. } => weak == &other.weak(),
        }
    }
    fn for_each_fd(&self, mut f: impl FnMut(i32) -> Result<(), Error>) -> Result<(), Error> {
        match self {
            Self::Strong(dma) => {
                for fd in dma.handles() {
                    f(fd.as_raw_fd())?;
                }
            }
            Self::Cached { fds, .. } => {
                for fd in fds {
                    f(fd.as_raw_fd())?;
                }
            }
        }
        Ok(())
    }
}

/// Reusable submission scratch buffers on [`Engine`] to avoid per-frame `Vec` allocations.
#[derive(Default)]
struct SubmitScratch {
    waits: Vec<vk::Semaphore>,
    signals: Vec<vk::Semaphore>,
    wait_values: Vec<u64>,
    signal_values: Vec<u64>,
    stages: Vec<vk::PipelineStageFlags>,
    dependencies: Vec<OwnedFd>,
}

pub(super) struct Image {
    device: Rc<Device>,
    raw: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    width: u32,
    height: u32,
    format: Fourcc,
    layout: Cell<vk::ImageLayout>,
    dma: Option<DmaRef>,
    dma_identity: Option<(u64, u64)>,
    age: Cell<usize>,
    renderable: bool,
    /// A render target graphics composition can copy a backdrop out of: a transfer source.
    /// Compute composition reads every render target in place; see [`Image::readable_by`].
    readable: bool,
    /// Effective Vulkan image usage flags (`TRANSFER_SRC`, `TRANSFER_DST`, `SAMPLED`, etc.).
    usage: vk::ImageUsageFlags,
    pixels: RefCell<Option<Vec<u8>>>,
    dirty: Cell<Option<Rectangle<i32, Buffer>>>,
    attachment: vk::ImageView,
    swapchain: Option<Rc<wsi::Swapchain>>,
    /// Per lane, the timeline value of the latest submission that used this image. Only
    /// device-local images that no implicit DMA-BUF synchronization covers are tracked.
    uses: Cell<[u64; 2]>,
    /// Latest capture-queue timeline value that read this device-local image.
    capture_use: Cell<u64>,
    /// Lazily allocated persistent graphics sampler descriptor sets `[Linear, Nearest]` from
    /// `device.sampler_pool`, freed in `Image::drop` once all referencing flights have completed.
    sampler_sets: Cell<[vk::DescriptorSet; 2]>,
}
impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Image")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}
impl Image {
    pub(super) fn width(&self) -> u32 {
        self.width
    }
    pub(super) fn height(&self) -> u32 {
        self.height
    }
    pub(super) fn format(&self) -> Fourcc {
        self.format
    }
    pub(super) fn can_transfer_src(&self) -> bool {
        self.usage.contains(vk::ImageUsageFlags::TRANSFER_SRC)
    }
    pub(super) fn can_transfer_dst(&self) -> bool {
        self.usage.contains(vk::ImageUsageFlags::TRANSFER_DST)
    }
    pub(super) fn can_sample(&self) -> bool {
        self.usage.contains(vk::ImageUsageFlags::SAMPLED)
    }
    pub(super) fn aliases(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
            || self
                .dma_identity
                .is_some_and(|identity| Some(identity) == other.dma_identity)
    }
    pub(super) fn age(&self) -> usize {
        self.age.get()
    }
    /// Whether the backdrop blur can read this render target in place under `composition`.
    fn readable_by(&self, composition: Composition) -> bool {
        self.renderable && (composition == Composition::Compute || self.readable)
    }
}
impl Drop for Image {
    fn drop(&mut self) {
        if self.device.sampler_pool != vk::DescriptorPool::null() {
            let sets = self.sampler_sets.get();
            let mut to_free = [vk::DescriptorSet::null(); 2];
            let mut count = 0usize;
            for set in sets {
                if set != vk::DescriptorSet::null() {
                    to_free[count] = set;
                    count += 1;
                }
            }
            if count > 0 {
                // SAFETY: Every flight referencing this Image kept an Rc<Image> until its fence signaled,
                // so no pending GPU submission references these descriptor sets.
                let _ = unsafe {
                    self.device
                        .raw
                        .free_descriptor_sets(self.device.sampler_pool, &to_free[..count])
                };
            }
        }
        // SAFETY: Submission owners retain images until their fences signal; the view belongs to this device.
        unsafe { self.device.raw.destroy_image_view(self.view, None) };
        // SAFETY: The distinct attachment view has no remaining GPU users.
        unsafe { self.device.raw.destroy_image_view(self.attachment, None) };
        // SAFETY: No GPU use remains and the image was created on this device.
        if self.swapchain.is_none() {
            // SAFETY: Allocated images are owned here; WSI images belong to their retained swapchain.
            unsafe { self.device.raw.destroy_image(self.raw, None) };
        }
        // SAFETY: The image is destroyed, and this allocation is uniquely owned.
        unsafe { self.device.raw.free_memory(self.memory, None) };
    }
}

pub(super) struct HostBuffer {
    device: Rc<Device>,
    raw: vk::Buffer,
    memory: vk::DeviceMemory,
    len: usize,
    /// Persistently mapped pointer for readback buffers (`HOST_VISIBLE | HOST_COHERENT`),
    /// avoiding per-frame `vkMapMemory`/`vkUnmapMemory` syscalls.
    mapped: Option<std::ptr::NonNull<u8>>,
}
impl HostBuffer {
    pub(super) fn mapped_ptr(&self) -> Option<(*const u8, usize)> {
        self.mapped.map(|ptr| (ptr.as_ptr().cast_const(), self.len))
    }
}
impl Drop for HostBuffer {
    fn drop(&mut self) {
        if self.mapped.is_some() {
            // SAFETY: Mapping is owned exclusively by this buffer and all GPU transfers retired before drop.
            unsafe { self.device.raw.unmap_memory(self.memory) };
        }
        // SAFETY: Submission owners retain this buffer until the transfer fence signals.
        unsafe { self.device.raw.destroy_buffer(self.raw, None) };
        // SAFETY: The uniquely owned buffer has been destroyed.
        unsafe { self.device.raw.free_memory(self.memory, None) };
    }
}

struct Flight {
    device: Rc<Device>,
    /// Index of the lane whose queue runs this flight.
    lane: usize,
    composition: Composition,
    /// Pixels the recorded frame draws, an estimate of its GPU work.
    work: f64,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    acquire_fence: vk::Fence,
    acquire_pending: bool,
    query: vk::QueryPool,
    submission: Option<(u64, std::time::Instant)>,
    /// The device clock just before a display submission of an adaptive device, absent
    /// without calibrated timestamps.
    reference: Option<u64>,
    descriptors: vk::DescriptorPool,
    /// Whether `descriptors` had any sets allocated since the last reset.
    descriptors_used: Cell<bool>,
    semaphores: Vec<vk::Semaphore>,
    images: Vec<Rc<Image>>,
    buffers: Vec<Rc<HostBuffer>>,
    readbacks: Vec<Rc<HostBuffer>>,
    pixel_probe: Option<(Rc<HostBuffer>, Fourcc)>,
    blur: blur::Scratch,
    compose: compose::Scratch,
    /// True when this submission belongs to background capture work and must not affect
    /// adaptive lane selection or display timing reports.
    background: bool,
    submitted: bool,
    staging_used: usize,
    staging_bytes: usize,
    semaphore_used: usize,
}
impl Flight {
    fn new(device: Rc<Device>, lane: usize) -> Result<Self, Error> {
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
    fn new_capture(device: Rc<Device>) -> Result<Self, Error> {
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
    fn start(&mut self) -> Result<(), Error> {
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
    fn staging(&mut self, len: usize) -> Result<&HostBuffer, Error> {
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
    fn stage(&mut self, bytes: &[u8]) -> Result<vk::Buffer, Error> {
        let buffer = self.staging(bytes.len())?;
        write_host_rows(buffer, bytes, bytes.len(), bytes.len(), 1)?;
        Ok(buffer.raw)
    }
    fn stage_rows(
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
    fn recycle(&mut self) {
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
    fn semaphore(&mut self) -> Result<vk::Semaphore, Error> {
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
    fn timing(&self) -> Result<Option<(SubmissionTiming, std::time::Duration)>, Error> {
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
    fn pixel_sample(&self) -> Result<Option<(u64, u32)>, Error> {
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
    fn complete(&self) -> Result<bool, Error> {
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

struct Pipelines {
    device: Rc<Device>,
    layout: vk::PipelineLayout,
    descriptor: vk::DescriptorSetLayout,
    variants: Vec<(Fourcc, [vk::Pipeline; 2])>,
    linear: vk::Sampler,
    nearest: vk::Sampler,
    /// Null on devices without a compute lane.
    compose: vk::Pipeline,
    /// `compose.comp` without triangle coverage, for batches of rectangles; null with `compose`.
    compose_rects: vk::Pipeline,
    compose_layout: vk::PipelineLayout,
    compose_descriptor: vk::DescriptorSetLayout,
    /// Per lane; absent when the lane's queue family cannot run compute shaders.
    blur: Vec<Option<blur::Pipelines>>,
    /// Present on adaptive devices whose lanes have timestamps.
    probe: Option<Rc<adaptive::ProbePipeline>>,
}
impl Pipelines {
    /// The backdrop blur for flights of `lane`.
    fn blur(&self, lane: usize) -> Option<&blur::Pipelines> {
        self.blur.get(lane).and_then(Option::as_ref)
    }
}
impl Drop for Pipelines {
    fn drop(&mut self) {
        for pipeline in self.variants.drain(..).flat_map(|(_, pair)| pair) {
            // SAFETY: Engine drops flights before pipelines.
            unsafe { self.device.raw.destroy_pipeline(pipeline, None) };
        }
        // SAFETY: Engine drops flights before pipelines; null handles are permitted.
        unsafe { self.device.raw.destroy_pipeline(self.compose, None) };
        // SAFETY: Engine drops flights before pipelines; null handles are permitted.
        unsafe { self.device.raw.destroy_pipeline(self.compose_rects, None) };
        // SAFETY: The compute pipeline using this layout is destroyed; null handles are permitted.
        unsafe {
            self.device
                .raw
                .destroy_pipeline_layout(self.compose_layout, None);
        };
        // SAFETY: Its pipeline layout and all descriptor pools are destroyed; null handles are permitted.
        unsafe {
            self.device
                .raw
                .destroy_descriptor_set_layout(self.compose_descriptor, None);
        };
        // SAFETY: Engine has drained submissions and uniquely owns each handle.
        unsafe { self.device.raw.destroy_sampler(self.linear, None) };
        // SAFETY: Engine has drained submissions and uniquely owns each handle.
        unsafe { self.device.raw.destroy_sampler(self.nearest, None) };
        // SAFETY: Pipelines are destroyed and no submitted commands refer to the layout.
        unsafe { self.device.raw.destroy_pipeline_layout(self.layout, None) };
        // SAFETY: Pipeline layout and all descriptor pools are destroyed.
        unsafe {
            self.device
                .raw
                .destroy_descriptor_set_layout(self.descriptor, None);
        };
    }
}

/// Exported sync-file owns its kernel fence independently of the Vulkan device.
#[derive(Debug)]
struct SyncFile(OwnedFd);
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

const CAPTURE_SLOTS: usize = 8;

pub(super) struct Engine {
    /// Submitted flights of every display lane.
    flights: Vec<Flight>,
    /// Submitted transfer flights on the dedicated capture queue (dropped before `device`).
    capture_flights: Vec<Flight>,
    /// Per lane, completed flights ready for reuse.
    idle: Vec<Vec<Flight>>,
    /// Completed capture transfer flights ready for reuse.
    capture_idle: Vec<Flight>,
    /// Per lane, flights created so far.
    created: Vec<usize>,
    /// Capture transfer flights created so far.
    capture_created: usize,
    /// Flights each lane may create.
    slots: usize,
    /// When set, the next [`Self::draw`] call is background capture work and does not feed
    /// display timings or adaptive lane selection.
    background_next_draw: bool,
    selector: adaptive::Selector,
    /// Per lane, the probe the selector measures inactive lanes with; empty when the
    /// device does not adapt.
    probes: Vec<adaptive::Probe>,
    /// Strong cache of recently imported client DMA-BUF textures, keyed by `WeakDmabuf`.
    /// Entries drop automatically on `retire()` once the client destroys its `wl_buffer`.
    /// Declared before `device` so all cached Vulkan images drop before the Vulkan device.
    dma_cache: Vec<(smithay::backend::allocator::dmabuf::WeakDmabuf, Rc<Image>)>,
    submit_scratch: SubmitScratch,
    failed: bool,
    pipelines: Pipelines,
    device: Rc<Device>,
    images: Vec<Weak<Image>>,
    formats: Vec<DmaFormat>,
    pending_waits: Vec<OwnedFd>,
    window: Option<wsi::WindowState>,
    retired_windows: Vec<wsi::WindowState>,
    acquired: Option<wsi::Acquired>,
    submission_id: u64,
    timings: std::collections::VecDeque<SubmissionTiming>,
    pixel_probe: Option<(u32, u32)>,
    pixel_samples: std::collections::VecDeque<(u64, u32)>,
}
struct DmaFormat {
    format: Format,
    /// Memory planes of the modifier. Beyond the first they hold compression metadata.
    planes: u32,
    sampled: bool,
    renderable: bool,
    /// Render targets with this modifier can be read in place by the backdrop blur.
    readable: bool,
    /// Usage flags supported when importing this modifier as a sampled texture.
    texture_flags: vk::ImageUsageFlags,
    /// Usage flags supported when importing this modifier as a render target.
    target_flags: vk::ImageUsageFlags,
}
impl DmaFormat {
    fn supports(&self, target: bool) -> bool {
        if target {
            self.renderable
        } else {
            self.sampled
        }
    }
}
impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("device", &self.device)
            .field("in_flight", &self.flights.len())
            .finish_non_exhaustive()
    }
}
impl Engine {
    pub(super) fn new(
        node: Option<&Path>,
        priority: GpuPriority,
        composition: Composition,
    ) -> Result<Self, Error> {
        Self::create(node, None, priority, composition)
    }
    pub(super) fn new_window(
        window: Rc<dyn PresentationWindow>,
        priority: GpuPriority,
    ) -> Result<Self, Error> {
        Self::create(None, Some(window), priority, Composition::Graphics)
    }
    fn create(
        node: Option<&Path>,
        window: Option<Rc<dyn PresentationWindow>>,
        priority: GpuPriority,
        composition: Composition,
    ) -> Result<Self, Error> {
        let device = create_device(node, window, priority, composition)?;
        let pipelines = create_pipelines(&device)?;
        let formats = if node.is_some() || device.surface.is_some() {
            query_formats(&device)?
        } else {
            Vec::new()
        };
        let lanes = device.lanes.len();
        let mut idle = Vec::with_capacity(lanes);
        let mut created = Vec::with_capacity(lanes);
        for lane in 0..lanes {
            idle.push(vec![
                Flight::new(Rc::clone(&device), lane)?,
                Flight::new(Rc::clone(&device), lane)?,
            ]);
            created.push(2);
        }
        let probes = match &pipelines.probe {
            Some(pipeline) => (0..lanes)
                .map(|lane| adaptive::Probe::new(&device, pipeline, lane))
                .collect::<Result<_, _>>()?,
            None => Vec::new(),
        };
        // Adaptive devices start on the graphics lane, which costs less GPU time when the
        // graphics queue is not saturated.
        let initial = device.lane_of(Composition::Graphics).unwrap_or(0);
        Ok(Self {
            flights: Vec::new(),
            capture_flights: Vec::new(),
            idle,
            capture_idle: Vec::new(),
            created,
            capture_created: 0,
            slots: 2,
            background_next_draw: false,
            selector: adaptive::Selector::new(if probes.is_empty() { 1 } else { lanes }, initial),
            probes,
            dma_cache: Vec::new(),
            submit_scratch: SubmitScratch::default(),
            failed: false,
            pipelines,
            device,
            images: Vec::new(),
            formats,
            pending_waits: Vec::new(),
            window: None,
            retired_windows: Vec::new(),
            acquired: None,
            submission_id: 0,
            timings: std::collections::VecDeque::with_capacity(64),
            pixel_probe: None,
            pixel_samples: std::collections::VecDeque::with_capacity(64),
        })
    }
    pub(super) fn presentation_fd(&self) -> Result<Option<OwnedFd>, Error> {
        self.device
            .presenter
            .as_ref()
            .map(wsi::presenter::Presenter::wakeup_fd)
            .transpose()
    }
    pub(super) fn render_device(&self) -> Option<libc::dev_t> {
        self.device.render_node_id
    }
    pub(super) fn device_name(&self) -> &str {
        &self.device.name
    }
    pub(super) fn composition(&self) -> Composition {
        self.device.composition
    }
    pub(super) fn active_composition(&self) -> Composition {
        self.device.lanes[self.selector.active()].composition
    }
    pub(super) fn force_composition(&mut self, composition: Option<Composition>) {
        self.selector
            .force(composition.and_then(|composition| self.device.lane_of(composition)));
    }
    pub(super) fn set_slots(&mut self, slots: usize) {
        self.slots = slots.max(2);
    }
    /// Whether some accepted render target is unreadable for the blur, which then takes a
    /// round trip through a full-size scene image.
    pub(super) fn backdrop_needs_full_damage(&self) -> bool {
        self.device
            .lane_of(Composition::Graphics)
            .is_some_and(|lane| self.pipelines.blur(lane).is_some())
            && (self
                .formats
                .iter()
                .any(|format| format.renderable && !format.readable)
                || (self.device.surface.is_some() && !self.device.window_readable))
    }
    pub(super) fn check_image(&self, image: &Image) -> Result<(), Error> {
        if Rc::ptr_eq(&self.device, &image.device) {
            Ok(())
        } else {
            Err(Error::WrongDevice)
        }
    }
    /// Retires completed submissions and lets an adaptive device switch lanes, so a later
    /// [`Self::has_capacity`] answers for the lane the next frame uses.
    pub(super) fn reap(&mut self) -> Result<(), Error> {
        if self.is_idle() {
            return Ok(());
        }
        self.retire()?;
        self.adapt()
    }
    /// Whether no display flights, capture flights, probes or retired swapchains need polling.
    pub(super) fn is_idle(&self) -> bool {
        self.flights.is_empty()
            && self.capture_flights.is_empty()
            && self.retired_windows.is_empty()
            && self.probes.iter().all(|probe| !probe.is_pending())
    }
    /// Retires completed submissions without changing lanes.
    fn retire(&mut self) -> Result<(), Error> {
        let mut i = 0;
        while i < self.flights.len() {
            if self.flights[i].complete()? {
                let mut finished = self.flights.swap_remove(i);
                if !finished.background
                    && let Some((timing, completion)) = finished.timing()?
                {
                    self.selector
                        .observe_frame(finished.lane, completion, finished.work);
                    if self.timings.len() == 64 {
                        self.timings.pop_front();
                    }
                    self.timings.push_back(timing);
                }
                if !finished.background
                    && let Some(sample) = finished.pixel_sample()?
                {
                    if self.pixel_samples.len() == 64 {
                        self.pixel_samples.pop_front();
                    }
                    self.pixel_samples.push_back(sample);
                }
                finished.recycle();
                self.idle[finished.lane].push(finished);
            } else {
                i += 1;
            }
        }
        let mut c = 0;
        while c < self.capture_flights.len() {
            if self.capture_flights[c].complete()? {
                let mut finished = self.capture_flights.swap_remove(c);
                finished.recycle();
                self.capture_idle.push(finished);
            } else {
                c += 1;
            }
        }
        self.images.retain(|image| image.strong_count() > 0);
        self.dma_cache.retain(|(weak, _)| weak.upgrade().is_some());
        if let Err(error) = self.reap_windows() {
            self.failed = true;
            return Err(error);
        }
        Ok(())
    }
    /// Feeds completed probes to the selector and switches lanes when it decides to.
    fn adapt(&mut self) -> Result<(), Error> {
        let active = self.selector.active();
        let pending = self
            .flights
            .iter()
            .filter(|flight| !flight.background && flight.lane == active)
            .filter_map(|flight| flight.submission.map(|(_, submitted)| submitted.elapsed()))
            .max();
        for probe in &mut self.probes {
            let Some((wait, execution)) = probe.poll()? else {
                continue;
            };
            let now = std::time::Instant::now();
            if let Some(lane) =
                self.selector
                    .observe_probe(now, probe.lane(), wait, execution, pending)
            {
                let [compute, graphics] = self
                    .selector
                    .estimates()
                    .map(|estimate| estimate.map(|seconds| (seconds * 1e6).round()));
                tracing::info!(
                    composition = ?self.device.lanes[lane].composition,
                    compute_us = ?compute,
                    graphics_us = ?graphics,
                    pending_us = ?pending.map(|age| age.as_micros()),
                    "adaptive composition switched lanes"
                );
                break;
            }
        }
        Ok(())
    }
    /// Probes the inactive lane when its last probe is older than the probe interval.
    fn probe_inactive_lane(&mut self) -> Result<(), Error> {
        let Some(lane) = self.selector.probe_lane() else {
            return Ok(());
        };
        let Some(probe) = self.probes.get_mut(lane) else {
            return Ok(());
        };
        if probe
            .last
            .is_some_and(|last| last.elapsed() < adaptive::PROBE_INTERVAL)
        {
            return Ok(());
        }
        probe.submit()
    }
    pub(super) fn has_capacity(&self) -> bool {
        self.available_slots() > 0
    }
    pub(super) fn available_slots(&self) -> usize {
        if self.failed
            || self
                .device
                .presenter
                .as_ref()
                .is_some_and(wsi::presenter::Presenter::busy)
        {
            return 0;
        }
        let lane = self.selector.active();
        self.idle[lane]
            .len()
            .saturating_add(self.slots.saturating_sub(self.created[lane]))
    }
    pub(super) fn available_capture_slots(&self) -> usize {
        if self.failed {
            return 0;
        }
        self.capture_idle
            .len()
            .saturating_add(CAPTURE_SLOTS.saturating_sub(self.capture_created))
    }
    pub(super) fn mark_next_draw_background(&mut self) {
        self.background_next_draw = true;
    }
    pub(super) fn submission_id(&self) -> u64 {
        self.submission_id
    }
    pub(super) fn take_timings(&mut self) -> impl Iterator<Item = SubmissionTiming> + '_ {
        self.timings.drain(..)
    }
    pub(super) fn set_pixel_probe(&mut self, coord: Option<(u32, u32)>) {
        self.pixel_probe = coord;
    }
    pub(super) fn take_pixel_samples(&mut self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.pixel_samples.drain(..)
    }
    fn flight(&mut self) -> Result<Flight, Error> {
        if self
            .device
            .presenter
            .as_ref()
            .is_some_and(wsi::presenter::Presenter::busy)
        {
            return Err(Error::Busy);
        }
        if self.failed {
            return Err(Error::Unsupported(
                "renderer requires recreation after submission failure",
            ));
        }
        self.retire()?;
        let lane = self.selector.active();
        let mut flight = match self.idle[lane].pop() {
            Some(flight) => flight,
            None if self.created[lane] < self.slots => {
                let flight = Flight::new(Rc::clone(&self.device), lane)?;
                self.created[lane] += 1;
                flight
            }
            None => return Err(Error::Busy),
        };
        if let Err(error) = flight.start() {
            self.idle[lane].push(flight);
            return Err(error);
        }
        Ok(flight)
    }
    fn capture_flight(&mut self) -> Result<Flight, Error> {
        if self.failed {
            return Err(Error::Unsupported(
                "renderer requires recreation after submission failure",
            ));
        }
        self.retire()?;
        let mut flight = match self.capture_idle.pop() {
            Some(flight) => flight,
            None if self.capture_created < CAPTURE_SLOTS => {
                let flight = Flight::new_capture(Rc::clone(&self.device))?;
                self.capture_created += 1;
                flight
            }
            None => return Err(Error::Busy),
        };
        if let Err(error) = flight.start() {
            self.capture_idle.push(flight);
            return Err(error);
        }
        flight.background = true;
        Ok(flight)
    }
    pub(super) fn wait(&mut self, sync: &SyncPoint) -> Result<(), Error> {
        if sync.is_reached() {
            return Ok(());
        }
        if self.pending_waits.len() >= 4096 {
            return Err(Error::Invalid("too many queued sync waits"));
        }
        self.pending_waits
            .push(sync.export().ok_or(Error::Unsupported(
                "GPU wait requires an exportable sync-file",
            ))?);
        Ok(())
    }
    /// The formats to advertise. Modifiers with compression metadata planes import as well, for
    /// clients that pick a modifier from their own driver, but clients aren't steered to them.
    pub(super) fn dmabuf_formats(&self, target: bool) -> FormatSet {
        self.formats
            .iter()
            .filter(|format| format.planes == 1 && format.supports(target))
            .map(|format| format.format)
            .collect()
    }
    /// Whether DMA-BUFs of `format` import as render targets.
    pub(super) fn renders_to(&self, format: Format) -> bool {
        self.formats
            .iter()
            .any(|known| known.format == format && known.supports(true))
    }
    pub(super) fn create_image(
        &self,
        format: Fourcc,
        size: Size<i32, Buffer>,
    ) -> Result<Rc<Image>, Error> {
        create_image(&self.device, format, size, None, Role::Target, None)
    }
    /// An image that [`Draw::Blur`] can capture a `width` by `height` region into and that
    /// quads can sample, on every lane.
    pub(super) fn create_backdrop_image(
        &self,
        width: u32,
        height: u32,
    ) -> Result<Rc<Image>, Error> {
        blur::create_capture(&self.device, width, height)
    }
    pub(super) fn import_dma(&mut self, dma: &Dmabuf, target: bool) -> Result<Rc<Image>, Error> {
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
    pub(super) fn upload_new(
        &mut self,
        data: &[u8],
        format: Fourcc,
        size: Size<i32, Buffer>,
    ) -> Result<Rc<Image>, Error> {
        let image = self.create_image(format, size)?;
        self.update(&image, data, Rectangle::from_size(size))?;
        Ok(image)
    }
    pub(super) fn update(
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
    fn record_uploads(&self, flight: &mut Flight) -> Result<Vec<Rc<Image>>, Error> {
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
    pub(super) fn draw(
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
    fn record_rendering(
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
    fn record_composition(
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
    fn submit(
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
    pub(super) fn readback(&mut self, image: &Rc<Image>) -> Result<Vec<u8>, Error> {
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
    pub(super) fn start_readback(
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
    pub(super) fn start_copy_image(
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

/// Descriptor sets and descriptors one flight can allocate for a frame at the command and
/// backdrop limits.
///
/// Graphics composition allocates one sampler set per quad command, plus one per backdrop
/// for drawing its result and one for a round trip through a scene image. Compute
/// composition allocates one set per batch, and each backdrop boundary can close one more
/// partial batch. Every backdrop adds [`blur::SETS_PER_BLUR`] sets of two storage images.
fn descriptor_budget(composition: Composition) -> (u32, Vec<vk::DescriptorPoolSize>) {
    let blurs = u32::try_from(crate::blur::MAX_BLURS).expect("backdrop limit fits u32");
    let blur_sets = blurs * blur::SETS_PER_BLUR;
    let size = |ty, descriptor_count| vk::DescriptorPoolSize {
        ty,
        descriptor_count,
    };
    match composition {
        Composition::Graphics | Composition::Adaptive => {
            let samplers = super::MAX_COMMANDS_U32 + blurs + 1;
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
fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}
fn color_layers() -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .layer_count(1)
}
/// Stage and access scope of `layout`; shader reads belong to the compute stage on compute lanes.
fn layout_scope(
    layout: vk::ImageLayout,
    composition: Composition,
) -> (vk::PipelineStageFlags, vk::AccessFlags) {
    match layout {
        vk::ImageLayout::UNDEFINED => (
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::AccessFlags::empty(),
        ),
        vk::ImageLayout::TRANSFER_DST_OPTIMAL => (
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_WRITE,
        ),
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL => (
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_READ,
        ),
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => (
            match composition {
                Composition::Graphics | Composition::Adaptive => {
                    vk::PipelineStageFlags::FRAGMENT_SHADER
                }
                Composition::Compute => vk::PipelineStageFlags::COMPUTE_SHADER,
            },
            vk::AccessFlags::SHADER_READ,
        ),
        // On a compute lane this layout comes from the graphics lane, whose writes the
        // timeline wait before the submission already made visible to all commands.
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL if composition == Composition::Compute => (
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::empty(),
        ),
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL => (
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        ),
        vk::ImageLayout::PRESENT_SRC_KHR => (
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            vk::AccessFlags::empty(),
        ),
        _ => (
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
        ),
    }
}
fn barrier(
    flight: &Flight,
    image: &Image,
    old: vk::ImageLayout,
    new: vk::ImageLayout,
    acquire: bool,
    release: bool,
) {
    let composition = flight.composition;
    let family = flight.device.lanes[flight.lane].family;
    let (source_stage, source_access) = layout_scope(old, composition);
    let (destination_stage, destination_access) = layout_scope(new, composition);
    let external = acquire || release;
    let barrier = [vk::ImageMemoryBarrier::default()
        .old_layout(old)
        .new_layout(new)
        .image(image.raw)
        .subresource_range(color_range())
        .src_access_mask(if acquire {
            vk::AccessFlags::empty()
        } else {
            source_access
        })
        .dst_access_mask(if release {
            vk::AccessFlags::empty()
        } else {
            destination_access
        })
        .src_queue_family_index(if acquire {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else if release {
            family
        } else {
            vk::QUEUE_FAMILY_IGNORED
        })
        .dst_queue_family_index(if release {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else if acquire {
            family
        } else {
            vk::QUEUE_FAMILY_IGNORED
        })];
    // SAFETY: Images are retained; queue-family transfers pair with DMA-BUF external producer/consumer ownership.
    unsafe {
        flight.device.raw.cmd_pipeline_barrier(
            flight.command,
            if external {
                vk::PipelineStageFlags::ALL_COMMANDS
            } else {
                source_stage
            },
            if external {
                vk::PipelineStageFlags::ALL_COMMANDS
            } else {
                destination_stage
            },
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &barrier,
        );
    };
}
#[expect(
    clippy::too_many_arguments,
    reason = "records one transfer-queue image layout/ownership barrier with explicit stage and access masks"
)]
fn capture_barrier(
    device: &ash::Device,
    command: vk::CommandBuffer,
    image: vk::Image,
    family: u32,
    old: vk::ImageLayout,
    new: vk::ImageLayout,
    dst_stage: vk::PipelineStageFlags,
    dst_access: vk::AccessFlags,
    acquire: bool,
    release: bool,
) {
    let external = acquire || release;
    let src_stage = if old == vk::ImageLayout::TRANSFER_SRC_OPTIMAL
        || old == vk::ImageLayout::TRANSFER_DST_OPTIMAL
    {
        vk::PipelineStageFlags::TRANSFER
    } else {
        vk::PipelineStageFlags::ALL_COMMANDS
    };
    let src_access = if acquire {
        vk::AccessFlags::empty()
    } else if old == vk::ImageLayout::TRANSFER_SRC_OPTIMAL {
        vk::AccessFlags::TRANSFER_READ
    } else if old == vk::ImageLayout::TRANSFER_DST_OPTIMAL {
        vk::AccessFlags::TRANSFER_WRITE
    } else {
        vk::AccessFlags::empty()
    };
    let barrier = [vk::ImageMemoryBarrier::default()
        .old_layout(old)
        .new_layout(new)
        .image(image)
        .subresource_range(color_range())
        .src_access_mask(src_access)
        .dst_access_mask(if release {
            vk::AccessFlags::empty()
        } else {
            dst_access
        })
        .src_queue_family_index(if acquire {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else if release {
            family
        } else {
            vk::QUEUE_FAMILY_IGNORED
        })
        .dst_queue_family_index(if release {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else if acquire {
            family
        } else {
            vk::QUEUE_FAMILY_IGNORED
        })];
    // SAFETY: Caller retains `image` through the capture flight; masks match transfer-capable queues.
    unsafe {
        device.cmd_pipeline_barrier(
            command,
            if external {
                vk::PipelineStageFlags::ALL_COMMANDS
            } else {
                src_stage
            },
            if external {
                vk::PipelineStageFlags::ALL_COMMANDS
            } else {
                dst_stage
            },
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &barrier,
        );
    };
}
fn vk_format(format: Fourcc) -> Result<vk::Format, Error> {
    match format {
        Fourcc::Argb8888 | Fourcc::Xrgb8888 => Ok(vk::Format::B8G8R8A8_UNORM),
        Fourcc::Abgr8888 | Fourcc::Xbgr8888 => Ok(vk::Format::R8G8B8A8_UNORM),
        _ => Err(Error::Unsupported("RGB fourcc")),
    }
}
fn pixel_len(width: u32, height: u32) -> Result<usize, Error> {
    usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n <= 256 * 1024 * 1024)
        .ok_or(Error::Invalid("pixel allocation exceeds 256 MiB"))
}
fn dimensions(device: &Device, size: Size<i32, Buffer>) -> Result<(u32, u32), Error> {
    let width = u32::try_from(size.w).map_err(|_| Error::Invalid("negative width"))?;
    let height = u32::try_from(size.h).map_err(|_| Error::Invalid("negative height"))?;
    if width == 0 || height == 0 || width > device.max_dimension || height > device.max_dimension {
        return Err(Error::Invalid("image dimensions outside device limits"));
    }
    pixel_len(width, height)?;
    Ok((width, height))
}
fn memory_type(device: &Device, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32, Error> {
    (0..device.memory.memory_type_count)
        .find(|i| {
            bits & (1 << i) != 0
                && device.memory.memory_types[*i as usize]
                    .property_flags
                    .contains(flags)
        })
        .ok_or(Error::Unsupported("compatible Vulkan memory type"))
}
#[expect(
    clippy::too_many_lines,
    reason = "Device creation keeps queried feature chains and their enabled values together"
)]
fn create_device(
    node: Option<&Path>,
    window: Option<Rc<dyn PresentationWindow>>,
    priority: GpuPriority,
    composition: Composition,
) -> Result<Rc<Device>, Error> {
    // SAFETY: ash loads the process Vulkan loader and owns its library lifetime in Instance.
    let entry = unsafe { Entry::load() }?;
    let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let mut required = window
        .as_ref()
        .map(|window| {
            let display = window
                .display_handle()
                .map_err(|_| Error::Unsupported("window display handle"))?;
            Ok::<_, Error>(ash_window::enumerate_required_extensions(display.as_raw())?)
        })
        .transpose()?
        .unwrap_or(&[])
        .to_vec();
    if window.is_some() {
        required.push(ash::khr::get_surface_capabilities2::NAME.as_ptr());
        required.push(ash::ext::surface_maintenance1::NAME.as_ptr());
    }
    // SAFETY: Required extensions come from the retained window's display backend.
    let raw = unsafe {
        entry.create_instance(
            &vk::InstanceCreateInfo::default()
                .application_info(&application)
                .enabled_extension_names(&required),
            None,
        )
    }?;
    let instance = Rc::new(Instance { entry, raw });
    let surface = window
        .map(|window| wsi::Surface::new(Rc::clone(&instance), window))
        .transpose()?;
    // SAFETY: Instance remains live through physical-device enumeration.
    let devices = unsafe { instance.raw.enumerate_physical_devices() }?;
    let requested = node.map(std::fs::metadata).transpose()?.map(|m| m.rdev());
    for physical in devices {
        // SAFETY: Physical device was enumerated by this instance.
        let properties = unsafe { instance.raw.get_physical_device_properties(physical) };
        if properties.api_version < vk::API_VERSION_1_3 {
            continue;
        }
        // SAFETY: Physical device is live and has no extension layer filter.
        let extensions = unsafe { instance.raw.enumerate_device_extension_properties(physical) }?;
        let has = |name: &CStr| {
            extensions.iter().any(|e| {
                // SAFETY: Vulkan extension_name is a NUL-terminated fixed-size C array.
                (unsafe { CStr::from_ptr(e.extension_name.as_ptr()) }) == name
            })
        };
        let names = [
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
            ash::ext::image_drm_format_modifier::NAME,
            ash::khr::external_semaphore_fd::NAME,
            ash::ext::queue_family_foreign::NAME,
            ash::ext::physical_device_drm::NAME,
        ];
        if (surface.is_some() || requested.is_some()) && !names.iter().all(|name| has(name)) {
            continue;
        }
        if surface.is_some()
            && (!has(ash::khr::swapchain::NAME) || !has(ash::ext::swapchain_maintenance1::NAME))
        {
            continue;
        }
        if !has(ash::khr::external_semaphore_fd::NAME) {
            continue;
        }
        let mut semaphore = vk::ExternalSemaphoreProperties::default();
        // SAFETY: The handle type is defined and the physical device is live.
        unsafe {
            instance
                .raw
                .get_physical_device_external_semaphore_properties(
                    physical,
                    &vk::PhysicalDeviceExternalSemaphoreInfo::default()
                        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                    &mut semaphore,
                );
        };
        if !semaphore.external_semaphore_features.contains(
            vk::ExternalSemaphoreFeatureFlags::IMPORTABLE
                | vk::ExternalSemaphoreFeatureFlags::EXPORTABLE,
        ) {
            continue;
        }
        let render_device = if has(ash::ext::physical_device_drm::NAME) {
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            // SAFETY: The extension is present, the physical device is live and the output chain is initialized.
            unsafe {
                instance
                    .raw
                    .get_physical_device_properties2(physical, &mut props);
            }
            if drm.has_render != 0 {
                u32::try_from(drm.render_major)
                    .ok()
                    .zip(u32::try_from(drm.render_minor).ok())
                    .map(|(major, minor)| libc::makedev(major, minor))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(dev) = requested {
            if render_device != Some(dev) {
                continue;
            }
            let mut semaphore = vk::ExternalSemaphoreProperties::default();
            // SAFETY: This output query uses a defined external semaphore handle type.
            unsafe {
                instance
                    .raw
                    .get_physical_device_external_semaphore_properties(
                        physical,
                        &vk::PhysicalDeviceExternalSemaphoreInfo::default()
                            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                        &mut semaphore,
                    );
            };
            if !semaphore.external_semaphore_features.contains(
                vk::ExternalSemaphoreFeatureFlags::IMPORTABLE
                    | vk::ExternalSemaphoreFeatureFlags::EXPORTABLE,
            ) {
                continue;
            }
        }
        let mut dynamic = vk::PhysicalDeviceDynamicRenderingFeatures::default();
        let mut indexing = vk::PhysicalDeviceDescriptorIndexingFeatures::default();
        let mut timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
        let mut priority_features = vk::PhysicalDeviceMemoryPriorityFeaturesEXT::default();
        let mut features = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut dynamic)
            .push_next(&mut indexing)
            .push_next(&mut timeline);
        let memory_priority_extension = has(ash::ext::memory_priority::NAME);
        if memory_priority_extension {
            features = features.push_next(&mut priority_features);
        }
        let mut maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default();
        if surface.is_some() {
            features = features.push_next(&mut maintenance);
        }
        // SAFETY: Feature output chain is valid for Vulkan 1.3.
        unsafe {
            instance
                .raw
                .get_physical_device_features2(physical, &mut features);
        };
        let base = features.features;
        if dynamic.dynamic_rendering == 0 {
            continue;
        }
        if surface.is_some() && maintenance.swapchain_maintenance1 == 0 {
            continue;
        }
        // SAFETY: Queue families belong to this physical device.
        let families = unsafe {
            instance
                .raw
                .get_physical_device_queue_family_properties(physical)
        };
        let compute_family = if surface.is_none() && composition != Composition::Graphics {
            compute_family(
                &instance.raw,
                physical,
                &families,
                &base,
                indexing.descriptor_binding_partially_bound != 0,
            )
        } else {
            None
        };
        // The backdrop blur runs compute shaders, so prefer a family that also has them.
        let graphics = |flags: vk::QueueFlags| {
            families
                .iter()
                .enumerate()
                .position(|(index, f)| {
                    f.queue_count > 0
                        && f.queue_flags.contains(flags)
                        && surface.as_ref().is_none_or(|s| {
                            u32::try_from(index).is_ok_and(|index| s.supports(physical, index))
                        })
                })
                .and_then(|i| u32::try_from(i).ok())
        };
        let graphics_family = graphics(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            .or_else(|| graphics(vk::QueueFlags::GRAPHICS));
        let adaptive = composition == Composition::Adaptive && timeline.timeline_semaphore != 0;
        let (lane_families, selected) = match (compute_family, graphics_family) {
            (Some(compute), Some(graphics)) if adaptive => (
                vec![
                    (compute, Composition::Compute),
                    (graphics, Composition::Graphics),
                ],
                Composition::Adaptive,
            ),
            (Some(family), _) if composition == Composition::Compute => {
                (vec![(family, Composition::Compute)], Composition::Compute)
            }
            (_, Some(family)) => (vec![(family, Composition::Graphics)], Composition::Graphics),
            (Some(family), None) => (vec![(family, Composition::Compute)], Composition::Compute),
            (None, None) => continue,
        };
        let family_flags = |family: u32| {
            usize::try_from(family)
                .ok()
                .and_then(|family| families.get(family))
        };
        let window_readable = surface.as_ref().is_none_or(|surface| {
            surface.supports_usage(physical, vk::ImageUsageFlags::TRANSFER_SRC)
        });
        if surface.is_none() {
            tracing::info!(
                composition = ?selected,
                requested = ?composition,
                families = ?lane_families.iter().map(|(family, _)| *family).collect::<Vec<_>>(),
                "Vulkan composition queue"
            );
        }
        let memory_priority = memory_priority_extension && priority_features.memory_priority != 0;
        let calibrated =
            lane_families.len() == 2 && has(ash::ext::calibrated_timestamps::NAME) && {
                let domains =
                    ash::ext::calibrated_timestamps::Instance::new(&instance.entry, &instance.raw);
                // SAFETY: The extension is present and the physical device is live.
                unsafe { domains.get_physical_device_calibrateable_time_domains(physical) }
                    .is_ok_and(|domains| domains.contains(&vk::TimeDomainEXT::DEVICE))
            };
        let priority_extension = priority::extension(priority, has);
        let mut ext: Vec<_> =
            if requested.is_some() || (surface.is_some() && names.iter().all(|name| has(name))) {
                names.iter().map(|name| name.as_ptr()).collect()
            } else {
                vec![ash::khr::external_semaphore_fd::NAME.as_ptr()]
            };
        if surface.is_some() {
            ext.push(ash::khr::swapchain::NAME.as_ptr());
            ext.push(ash::ext::swapchain_maintenance1::NAME.as_ptr());
        }
        if let Some(extension) = priority_extension {
            ext.push(extension.as_ptr());
        }
        if memory_priority {
            ext.push(ash::ext::memory_priority::NAME.as_ptr());
        }
        if calibrated {
            ext.push(ash::ext::calibrated_timestamps::NAME.as_ptr());
        }
        let mut enabled =
            vk::PhysicalDeviceDynamicRenderingFeatures::default().dynamic_rendering(true);
        let mut enabled_maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default()
            .swapchain_maintenance1(true);
        let compute_features = vk::PhysicalDeviceFeatures::default()
            .shader_storage_image_read_without_format(true)
            .shader_storage_image_write_without_format(true)
            .shader_sampled_image_array_dynamic_indexing(true);
        let mut enabled_indexing = vk::PhysicalDeviceDescriptorIndexingFeatures::default()
            .descriptor_binding_partially_bound(true);
        let mut enabled_timeline =
            vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
        let mut enabled_priority =
            vk::PhysicalDeviceMemoryPriorityFeaturesEXT::default().memory_priority(true);
        let mut info = vk::DeviceCreateInfo::default()
            .enabled_extension_names(&ext)
            .push_next(&mut enabled);
        if surface.is_some() {
            info = info.push_next(&mut enabled_maintenance);
        }
        if selected != Composition::Graphics {
            info = info
                .enabled_features(&compute_features)
                .push_next(&mut enabled_indexing);
        }
        let use_timeline = timeline.timeline_semaphore != 0;
        if use_timeline {
            info = info.push_next(&mut enabled_timeline);
        }
        if memory_priority {
            info = info.push_next(&mut enabled_priority);
        }
        // Pick a dedicated lower-priority queue for async capture transfers so screen capture
        // never contends with display composition queues on the GPU.
        let transfer_only_family = families
            .iter()
            .enumerate()
            .find(|(_, family)| {
                family.queue_count > 0
                    && !family.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && (family.queue_flags.contains(vk::QueueFlags::COMPUTE)
                        || family.queue_flags.contains(vk::QueueFlags::TRANSFER))
            })
            .and_then(|(index, _)| u32::try_from(index).ok());
        let mut queue_requests: Vec<priority::QueueRequest> = Vec::new();
        let mut capture_spec: Option<(u32, u32, bool)> = None;
        for (family, _) in &lane_families {
            if let Some(tf) = transfer_only_family
                && tf == *family
                && family_flags(*family).is_some_and(|props| props.queue_count >= 2)
                && capture_spec.is_none()
            {
                queue_requests.push(priority::QueueRequest {
                    family: *family,
                    priorities: &[1.0, 0.25],
                    high_global: true,
                });
                capture_spec = Some((*family, 1, true));
            } else {
                queue_requests.push(priority::QueueRequest {
                    family: *family,
                    priorities: &[1.0],
                    high_global: true,
                });
            }
        }
        if capture_spec.is_none()
            && let Some(tf) = transfer_only_family
            && !lane_families.iter().any(|(family, _)| *family == tf)
        {
            queue_requests.push(priority::QueueRequest {
                family: tf,
                priorities: &[0.25],
                high_global: false,
            });
            capture_spec = Some((tf, 0, true));
        }
        let (capture_family, capture_index, capture_dedicated) =
            capture_spec.unwrap_or((lane_families[0].0, 0, false));
        let raw = priority::create(
            &instance.raw,
            physical,
            &info,
            &queue_requests,
            priority,
            priority_extension,
        )?;
        let mut lanes = Vec::with_capacity(lane_families.len());
        for (family, lane_composition) in &lane_families {
            let properties = family_flags(*family);
            let timeline = if selected == Composition::Adaptive && use_timeline {
                let mut kind = vk::SemaphoreTypeCreateInfo::default()
                    .semaphore_type(vk::SemaphoreType::TIMELINE)
                    .initial_value(0);
                // SAFETY: Timeline semaphores are enabled; Device::drop destroys this one.
                match unsafe {
                    raw.create_semaphore(
                        &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
                        None,
                    )
                } {
                    Ok(semaphore) => semaphore,
                    Err(error) => {
                        for lane in &lanes {
                            let lane: &Lane = lane;
                            // SAFETY: No submission used the semaphores created so far.
                            unsafe { raw.destroy_semaphore(lane.timeline, None) };
                        }
                        // SAFETY: Nothing else was created on the new device.
                        unsafe { raw.destroy_device(None) };
                        return Err(error.into());
                    }
                }
            } else {
                vk::Semaphore::null()
            };
            lanes.push(Lane {
                // SAFETY: Queue zero of every lane family was requested at device creation.
                queue: unsafe { raw.get_device_queue(*family, 0) },
                family: *family,
                composition: *lane_composition,
                blur: properties
                    .is_some_and(|family| family.queue_flags.contains(vk::QueueFlags::COMPUTE)),
                timestamp_bits: properties.map_or(0, |family| family.timestamp_valid_bits),
                timeline,
                signaled: Cell::new(0),
            });
        }
        let capture_timeline = if use_timeline {
            let mut kind = vk::SemaphoreTypeCreateInfo::default()
                .semaphore_type(vk::SemaphoreType::TIMELINE)
                .initial_value(0);
            // SAFETY: Timeline semaphores are enabled; Device::drop destroys this one.
            match unsafe {
                raw.create_semaphore(
                    &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
                    None,
                )
            } {
                Ok(semaphore) => semaphore,
                Err(error) => {
                    for lane in &lanes {
                        // SAFETY: No submission used the lane semaphores.
                        unsafe { raw.destroy_semaphore(lane.timeline, None) };
                    }
                    // SAFETY: Nothing else was created on the new device.
                    unsafe { raw.destroy_device(None) };
                    return Err(error.into());
                }
            }
        } else {
            vk::Semaphore::null()
        };
        let capture = CaptureQueue {
            // SAFETY: `(capture_family, capture_index)` was requested in `queue_requests`.
            queue: unsafe { raw.get_device_queue(capture_family, capture_index) },
            family: capture_family,
            timeline: capture_timeline,
            signaled: Cell::new(0),
        };
        if surface.is_none() {
            tracing::info!(
                capture_family,
                capture_index,
                dedicated = capture_dedicated,
                "Vulkan async capture queue"
            );
        }
        // SAFETY: Physical device memory properties are immutable.
        let memory = unsafe { instance.raw.get_physical_device_memory_properties(physical) };
        // SAFETY: Vulkan device_name is a NUL-terminated fixed-size C array.
        let name = unsafe { CStr::from_ptr(properties.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let external = Some(ash::khr::external_semaphore_fd::Device::new(
            &instance.raw,
            &raw,
        ));
        let calibrated =
            calibrated.then(|| ash::ext::calibrated_timestamps::Device::new(&instance.raw, &raw));
        let sampler_pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 2048,
        }];
        // SAFETY: The newly created Vulkan device is live; pool is destroyed in Device::drop.
        let sampler_pool = unsafe {
            raw.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(2048)
                    .pool_sizes(&sampler_pool_sizes),
                None,
            )
        }
        .unwrap_or(vk::DescriptorPool::null());
        let mut device = Device {
            instance,
            raw,
            physical,
            lanes,
            capture,
            composition: selected,
            memory_priority,
            calibrated,
            window_readable,
            storage_alignment: usize::try_from(
                properties.limits.min_storage_buffer_offset_alignment,
            )
            .ok()
            .filter(|alignment| alignment.is_power_of_two())
            .unwrap_or(256)
            .max(16),
            external,
            memory,
            surface,
            presenter: None,
            max_dimension: properties.limits.max_image_dimension2_d,
            timestamp_period: properties.limits.timestamp_period,
            name,
            render_node_id: render_device,
            sampler_pool,
        };
        if device.surface.is_some() {
            device.presenter = Some(wsi::presenter::Presenter::new(
                &device.instance.raw,
                &device.raw,
                device.lanes[0].queue,
            )?);
        }
        return Ok(Rc::new(device));
    }
    Err(Error::Unsupported(
        "no Vulkan 1.3 graphics device matches requested DRM node and synchronization capabilities",
    ))
}
/// A compute-only queue family usable by `compose.comp`, or `None` when the device lacks
/// format-less storage access for every composited format, partially bound descriptors,
/// or dynamically indexed sampler arrays.
fn compute_family(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    families: &[vk::QueueFamilyProperties],
    features: &vk::PhysicalDeviceFeatures,
    partially_bound: bool,
) -> Option<u32> {
    if features.shader_storage_image_read_without_format == 0
        || features.shader_storage_image_write_without_format == 0
        || features.shader_sampled_image_array_dynamic_indexing == 0
        || !partially_bound
    {
        return None;
    }
    let required = vk::FormatFeatureFlags2::STORAGE_IMAGE
        | vk::FormatFeatureFlags2::STORAGE_READ_WITHOUT_FORMAT
        | vk::FormatFeatureFlags2::STORAGE_WRITE_WITHOUT_FORMAT
        | vk::FormatFeatureFlags2::SAMPLED_IMAGE;
    let formats_supported = FORMATS.iter().all(|code| {
        vk_format(*code).is_ok_and(|format| {
            let mut features3 = vk::FormatProperties3::default();
            let mut properties = vk::FormatProperties2::default().push_next(&mut features3);
            // SAFETY: Vulkan 1.3 devices accept FormatProperties3 in the output chain.
            unsafe {
                instance.get_physical_device_format_properties2(physical, format, &mut properties);
            };
            features3.optimal_tiling_features.contains(required)
        })
    });
    if !formats_supported {
        return None;
    }
    families
        .iter()
        .position(|family| {
            family.queue_count > 0
                && family.queue_flags.contains(vk::QueueFlags::COMPUTE)
                && !family.queue_flags.contains(vk::QueueFlags::GRAPHICS)
        })
        .and_then(|index| u32::try_from(index).ok())
}
#[expect(
    clippy::too_many_lines,
    reason = "RAII image ownership stays visible through external-memory binding and view creation"
)]
fn create_image(
    device: &Rc<Device>,
    format: Fourcc,
    size: Size<i32, Buffer>,
    dma_arg: Option<(&Dmabuf, bool)>,
    role: Role,
    dma_usage: Option<vk::ImageUsageFlags>,
) -> Result<Rc<Image>, Error> {
    let dma = dma_arg.map(|(dma, _)| dma);
    let cached_dma = dma_arg.is_some_and(|(_, cached)| cached);
    let (width, height) = dimensions(device, size)?;
    let renderable = role != Role::Texture;
    let native = vk_format(format)?;
    let dma_identity = dma
        .map(|dma| {
            let fd = dma
                .handles()
                .next()
                .ok_or(Error::Invalid("missing DMA-BUF descriptor"))?;
            let metadata = std::fs::File::from(fd.try_clone_to_owned()?).metadata()?;
            Ok::<_, Error>((metadata.dev(), metadata.ino()))
        })
        .transpose()?;
    let dma_ref = match dma {
        None => None,
        Some(dma) if cached_dma => {
            let fds = dma
                .handles()
                .map(|fd| fd.try_clone_to_owned())
                .collect::<Result<Vec<_>, _>>()?;
            Some(DmaRef::Cached {
                weak: dma.weak(),
                fds,
            })
        }
        Some(dma) => Some(DmaRef::Strong(dma.clone())),
    };
    let mut image = Image {
        device: Rc::clone(device),
        raw: vk::Image::null(),
        memory: vk::DeviceMemory::null(),
        view: vk::ImageView::null(),
        width,
        height,
        format,
        layout: Cell::new(if dma.is_some() {
            vk::ImageLayout::GENERAL
        } else {
            vk::ImageLayout::UNDEFINED
        }),
        dma: dma_ref,
        dma_identity,
        age: Cell::new(0),
        renderable,
        readable: false,
        usage: vk::ImageUsageFlags::empty(),
        pixels: RefCell::new(None),
        dirty: Cell::new(None),
        attachment: vk::ImageView::null(),
        swapchain: None,
        uses: Cell::new([0; 2]),
        capture_use: Cell::new(0),
        sampler_sets: Cell::new([vk::DescriptorSet::null(); 2]),
    };
    let target_usage = target_usage(device.composition);
    let usage = if dma.is_some() {
        if let Some(flags) = dma_usage {
            flags
        } else {
            match role {
                Role::Texture => vk::ImageUsageFlags::SAMPLED,
                Role::Target if device.supports(Composition::Graphics) => {
                    target_usage | vk::ImageUsageFlags::TRANSFER_SRC
                }
                Role::Target | Role::UnreadableTarget => target_usage,
            }
        }
    } else {
        target_usage
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
    };
    image.readable = renderable && usage.contains(vk::ImageUsageFlags::TRANSFER_SRC);
    image.usage = usage;
    // Device-local images move between display lanes and the async capture queue without
    // queue-family ownership transfers; timeline semaphores order their use.
    let mut families: Vec<u32> = device.lanes.iter().map(|lane| lane.family).collect();
    if !families.contains(&device.capture.family) {
        families.push(device.capture.family);
    }
    let concurrent = dma.is_none() && families.len() > 1;
    let mut info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(native)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(if dma.is_some() {
            vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
        } else {
            vk::ImageTiling::OPTIMAL
        })
        .usage(usage)
        .sharing_mode(if concurrent {
            vk::SharingMode::CONCURRENT
        } else {
            vk::SharingMode::EXCLUSIVE
        })
        .initial_layout(vk::ImageLayout::UNDEFINED);
    if concurrent {
        info = info.queue_family_indices(&families);
    }
    let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut layouts = Vec::new();
    let mut planes_size = None;
    let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default();
    if let Some(dma) = dma {
        if dma.num_planes() > 1 {
            planes_size = Some(shared_planes_size(dma)?);
        }
        let stride = dma
            .strides()
            .next()
            .ok_or(Error::Invalid("missing DMA-BUF stride"))?;
        if stride
            < width
                .checked_mul(4)
                .ok_or(Error::Invalid("DMA-BUF row overflow"))?
        {
            return Err(Error::Invalid("DMA-BUF stride is too short"));
        }
        layouts.extend(dma.offsets().zip(dma.strides()).map(|(offset, stride)| {
            vk::SubresourceLayout {
                offset: u64::from(offset),
                size: 0,
                row_pitch: u64::from(stride),
                array_pitch: 0,
                depth_pitch: 0,
            }
        }));
        modifier = modifier
            .drm_format_modifier(dma.format().modifier.into())
            .plane_layouts(&layouts);
        info = info.push_next(&mut external).push_next(&mut modifier);
    }
    // SAFETY: Dimensions, plane layout, usage and external format support are validated before driver import.
    image.raw = unsafe { device.raw.create_image(&info, None) }?;
    // SAFETY: Image is live and unbound; memory requirements are immutable.
    let requirements = unsafe { device.raw.get_image_memory_requirements(image.raw) };
    if planes_size.is_some_and(|size| size < requirements.size) {
        return Err(Error::Invalid("DMA-BUF planes reach past their allocation"));
    }
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image.raw);
    let mut import = vk::ImportMemoryFdInfoKHR::default();
    let mut owned = None;
    let mut bits = requirements.memory_type_bits;
    if let Some(dma) = dma {
        let fd = dma
            .handles()
            .next()
            .ok_or(Error::Invalid("missing DMA-BUF handle"))?
            .try_clone_to_owned()?;
        let external = ash::khr::external_memory_fd::Device::new(&device.instance.raw, &device.raw);
        let mut props = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: The queried fd is an open DMA-BUF; the function does not consume it.
        unsafe {
            external.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd.as_raw_fd(),
                &mut props,
            )
        }?;
        bits &= props.memory_type_bits;
        import = import
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(fd.as_raw_fd());
        owned = Some(fd);
    }
    let mut priority = vk::MemoryPriorityAllocateInfoEXT::default().priority(1.0);
    let mut allocate = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type(device, bits, vk::MemoryPropertyFlags::empty())?)
        .push_next(&mut dedicated);
    if dma.is_some() {
        allocate = allocate.push_next(&mut import);
    } else if device.memory_priority {
        // Keeps compositor textures and targets resident when applications fill VRAM.
        allocate = allocate.push_next(&mut priority);
    }
    // SAFETY: Memory type intersects image and fd requirements; successful import consumes the duplicate fd.
    image.memory = unsafe { device.raw.allocate_memory(&allocate, None) }?;
    if let Some(fd) = owned {
        let _transferred = fd.into_raw_fd();
    }
    // SAFETY: Allocation satisfies image memory requirements and dedicated binding offset is zero.
    unsafe { device.raw.bind_image_memory(image.raw, image.memory, 0) }?;
    let alpha = if opaque_format(format) {
        vk::ComponentSwizzle::ONE
    } else {
        vk::ComponentSwizzle::IDENTITY
    };
    // SAFETY: Image format is compatible and this view covers its only color mip/layer.
    image.view = unsafe {
        device.raw.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image.raw)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(native)
                .components(vk::ComponentMapping::default().a(alpha))
                .subresource_range(color_range()),
            None,
        )
    }?;
    if renderable {
        // SAFETY: Attachment views use identity swizzles and cover the only mip and layer.
        image.attachment = unsafe {
            device.raw.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image.raw)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(native)
                    .subresource_range(color_range()),
                None,
            )
        }?;
    }
    Ok(Rc::new(image))
}
/// The size of the one allocation that holds all planes of `dma`, as a non-disjoint image needs.
fn shared_planes_size(dma: &Dmabuf) -> Result<u64, Error> {
    let mut allocation = None;
    let mut size = 0;
    for (handle, offset) in dma.handles().zip(dma.offsets()) {
        // Every descriptor of a DMA-BUF shares its inode, whose size is that of the allocation.
        let file = std::fs::File::from(handle.try_clone_to_owned()?);
        let metadata = file.metadata()?;
        let identity = (metadata.dev(), metadata.ino());
        if *allocation.get_or_insert(identity) != identity {
            return Err(Error::Unsupported("DMA-BUF planes in separate allocations"));
        }
        size = (&file).seek(SeekFrom::End(0))?;
        (&file).rewind()?;
        if u64::from(offset) >= size {
            return Err(Error::Invalid("DMA-BUF plane offset past its allocation"));
        }
    }
    Ok(size)
}
/// How composition uses an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// A client DMA-BUF that composition only samples.
    Texture,
    /// Drawn into; the backdrop blur can read it in place.
    Target,
    /// Drawn into by graphics composition from a DMA-BUF whose modifier allows no transfer
    /// reads, so frames that blur it take a round trip through a scene image.
    UnreadableTarget,
}
/// Usage a render target needs: color attachment for the graphics pipeline, storage for `compose.comp`.
/// Adaptive composition needs both.
fn target_usage(composition: Composition) -> vk::ImageUsageFlags {
    match composition {
        Composition::Graphics => vk::ImageUsageFlags::COLOR_ATTACHMENT,
        Composition::Compute => vk::ImageUsageFlags::STORAGE,
        Composition::Adaptive => {
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::STORAGE
        }
    }
}
/// Image layout of a render target while a lane recording `composition` writes it.
fn target_layout(composition: Composition) -> vk::ImageLayout {
    match composition {
        Composition::Graphics | Composition::Adaptive => vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        Composition::Compute => vk::ImageLayout::GENERAL,
    }
}
fn host_buffer(device: &Rc<Device>, len: usize) -> Result<HostBuffer, Error> {
    let mut buffer = host_buffer_with_flags(
        device,
        len,
        vk::BufferUsageFlags::TRANSFER_SRC
            | vk::BufferUsageFlags::TRANSFER_DST
            | vk::BufferUsageFlags::STORAGE_BUFFER,
        false,
    )?;
    // Persistently map staging buffers so per-frame uploads and compute composition do not
    // invoke vkMapMemory/vkUnmapMemory (which tear down PTEs and cause TTM page faults every frame).
    // SAFETY: The host-coherent allocation is exclusively owned and unmapped in `HostBuffer::drop`.
    let pointer = unsafe {
        device.raw.map_memory(
            buffer.memory,
            0,
            vk::WHOLE_SIZE,
            vk::MemoryMapFlags::empty(),
        )
    }?;
    buffer.mapped = Some(
        std::ptr::NonNull::new(pointer.cast::<u8>())
            .ok_or(Error::Invalid("Vulkan returned null mapped pointer"))?,
    );
    Ok(buffer)
}
/// Allocates a persistently-mapped host-coherent readback buffer preferring `HOST_CACHED` system
/// RAM over uncached write-combined memory, so CPU reads after `cmd_copy_image_to_buffer` run at
/// RAM bandwidth without per-frame `vkMapMemory`/`vkUnmapMemory`.
fn host_readback_buffer(device: &Rc<Device>, len: usize) -> Result<HostBuffer, Error> {
    let mut buffer = host_buffer_with_flags(device, len, vk::BufferUsageFlags::TRANSFER_DST, true)?;
    // SAFETY: The host-coherent allocation is exclusively owned and unmapped in `HostBuffer::drop`.
    let pointer = unsafe {
        device.raw.map_memory(
            buffer.memory,
            0,
            vk::WHOLE_SIZE,
            vk::MemoryMapFlags::empty(),
        )
    }?;
    buffer.mapped = Some(
        std::ptr::NonNull::new(pointer.cast::<u8>())
            .ok_or(Error::Invalid("Vulkan returned null mapped pointer"))?,
    );
    Ok(buffer)
}
fn host_buffer_with_flags(
    device: &Rc<Device>,
    len: usize,
    usage: vk::BufferUsageFlags,
    prefer_cached: bool,
) -> Result<HostBuffer, Error> {
    let size = u64::try_from(len).map_err(|_| Error::Invalid("host buffer size"))?;
    let mut buffer = HostBuffer {
        device: Rc::clone(device),
        raw: vk::Buffer::null(),
        memory: vk::DeviceMemory::null(),
        len,
        mapped: None,
    };
    // SAFETY: Size has been bounded by the image allocation limit.
    buffer.raw = unsafe {
        device.raw.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(size)
                .usage(usage)
                .sharing_mode(vk::SharingMode::EXCLUSIVE),
            None,
        )
    }?;
    // SAFETY: Buffer is live and unbound.
    let requirements = unsafe { device.raw.get_buffer_memory_requirements(buffer.raw) };
    let base = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
    let index = if prefer_cached {
        memory_type(
            device,
            requirements.memory_type_bits,
            base | vk::MemoryPropertyFlags::HOST_CACHED,
        )
        .or_else(|_| memory_type(device, requirements.memory_type_bits, base))?
    } else {
        memory_type(device, requirements.memory_type_bits, base)?
    };
    // SAFETY: Allocation uses a supported host-coherent memory type and sufficient size.
    buffer.memory = unsafe {
        device.raw.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(requirements.size)
                .memory_type_index(index),
            None,
        )
    }?;
    // SAFETY: The allocation meets all requirements and offset zero is aligned.
    unsafe { device.raw.bind_buffer_memory(buffer.raw, buffer.memory, 0) }?;
    Ok(buffer)
}
fn write_host_rows(
    buffer: &HostBuffer,
    source: &[u8],
    stride: usize,
    row: usize,
    height: usize,
) -> Result<(), Error> {
    let len = row
        .checked_mul(height)
        .ok_or(Error::Invalid("staging size overflow"))?;
    let extent = height
        .checked_sub(1)
        .and_then(|rows| rows.checked_mul(stride))
        .and_then(|offset| offset.checked_add(row))
        .ok_or(Error::Invalid("staging source extent"))?;
    if row == 0 || row > stride || len > buffer.len || extent > source.len() {
        return Err(Error::Invalid("staging copy exceeds allocation"));
    }
    if let Some(mapped) = buffer.mapped {
        // SAFETY: The persistently mapped allocation covers `len` bytes, is not pending GPU access,
        // and cannot alias the retained CPU source.
        let destination = unsafe { std::slice::from_raw_parts_mut(mapped.as_ptr(), len) };
        if stride == row {
            destination.copy_from_slice(&source[..len]);
        } else {
            for (output, input) in destination.chunks_exact_mut(row).zip(source.chunks(stride)) {
                output.copy_from_slice(&input[..row]);
            }
        }
        return Ok(());
    }
    // SAFETY: This allocation is host-visible, unmapped and not pending GPU access.
    let pointer = unsafe {
        buffer.device.raw.map_memory(
            buffer.memory,
            0,
            vk::WHOLE_SIZE,
            vk::MemoryMapFlags::empty(),
        )
    }?;
    // SAFETY: The mapped allocation covers len initialized bytes and cannot alias the retained CPU source.
    let destination = unsafe { std::slice::from_raw_parts_mut(pointer.cast::<u8>(), len) };
    if stride == row {
        destination.copy_from_slice(&source[..len]);
    } else {
        for (output, input) in destination.chunks_exact_mut(row).zip(source.chunks(stride)) {
            output.copy_from_slice(&input[..row]);
        }
    }
    // SAFETY: Mapping is live and no reference to it escapes.
    unsafe { buffer.device.raw.unmap_memory(buffer.memory) };
    Ok(())
}
pub(super) fn with_host_bytes<R>(
    buffer: &HostBuffer,
    len: usize,
    f: impl FnOnce(&[u8]) -> R,
) -> Result<R, Error> {
    if len > buffer.len {
        return Err(Error::Invalid("readback length exceeds buffer capacity"));
    }
    if let Some(mapped) = buffer.mapped {
        // SAFETY: The persistently mapped host-coherent allocation covers `len` bytes and GPU
        // transfers completed before the caller invokes `with_host_bytes`.
        let slice = unsafe { std::slice::from_raw_parts(mapped.as_ptr().cast_const(), len) };
        return Ok(f(slice));
    }
    // SAFETY: The host-visible coherent allocation is no longer pending GPU writes once its sync signaled.
    let pointer = unsafe {
        buffer.device.raw.map_memory(
            buffer.memory,
            0,
            vk::WHOLE_SIZE,
            vk::MemoryMapFlags::empty(),
        )
    }?;
    // SAFETY: The mapped allocation covers `len` initialized bytes and is unmapped before returning.
    let slice = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), len) };
    let result = f(slice);
    // SAFETY: Mapping is live and `slice` is no longer borrowed.
    unsafe { buffer.device.raw.unmap_memory(buffer.memory) };
    Ok(result)
}
fn read_host(buffer: &HostBuffer) -> Result<Vec<u8>, Error> {
    with_host_bytes(buffer, buffer.len, <[u8]>::to_vec)
}
fn read_host_pixel(buffer: &HostBuffer) -> Result<[u8; 4], Error> {
    if buffer.len < 4 {
        return Err(Error::Invalid("pixel probe buffer smaller than one pixel"));
    }
    with_host_bytes(buffer, 4, |slice| [slice[0], slice[1], slice[2], slice[3]])
}
#[expect(
    clippy::too_many_lines,
    reason = "queries every supported DRM modifier's sampled, renderable and transfer flags in one pass"
)]
fn query_formats(device: &Device) -> Result<Vec<DmaFormat>, Error> {
    let mut formats = Vec::new();
    for code in FORMATS {
        let native = vk_format(code)?;
        let mut modifiers = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut props = vk::FormatProperties2::default().push_next(&mut modifiers);
        // SAFETY: Device supports DRM modifier queries, and the initial query retrieves only the count.
        unsafe {
            device.instance.raw.get_physical_device_format_properties2(
                device.physical,
                native,
                &mut props,
            );
        };
        if modifiers.drm_format_modifier_count > 4096 {
            return Err(Error::Unsupported("excessive driver modifier count"));
        }
        let mut list = vec![
            vk::DrmFormatModifierPropertiesEXT::default();
            modifiers.drm_format_modifier_count as usize
        ];
        let mut modifiers = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut list);
        let mut props = vk::FormatProperties2::default().push_next(&mut modifiers);
        // SAFETY: The output array has the queried capacity and remains live during the call.
        unsafe {
            device.instance.raw.get_physical_device_format_properties2(
                device.physical,
                native,
                &mut props,
            );
        };
        for modifier in list {
            let sampled = modifier.drm_format_modifier_tiling_features.contains(
                vk::FormatFeatureFlags::SAMPLED_IMAGE
                    | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR,
            ) && supports_dma_usage(
                device,
                native,
                modifier.drm_format_modifier,
                vk::ImageUsageFlags::SAMPLED,
            );
            // Compute lanes already require format-less storage access for this format with
            // optimal tiling; the modifier must also allow storage images.
            let graphics_features = vk::FormatFeatureFlags::COLOR_ATTACHMENT
                | vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND;
            let render_features = match device.composition {
                Composition::Graphics => graphics_features,
                Composition::Compute => vk::FormatFeatureFlags::STORAGE_IMAGE,
                Composition::Adaptive => graphics_features | vk::FormatFeatureFlags::STORAGE_IMAGE,
            };
            let render = modifier
                .drm_format_modifier_tiling_features
                .contains(render_features)
                && supports_dma_usage(
                    device,
                    native,
                    modifier.drm_format_modifier,
                    target_usage(device.composition),
                );
            // Graphics composition copies a blurred backdrop's sample area out of the target.
            let readable = render
                && match device.composition {
                    Composition::Compute => true,
                    Composition::Graphics | Composition::Adaptive => {
                        modifier
                            .drm_format_modifier_tiling_features
                            .contains(vk::FormatFeatureFlags::TRANSFER_SRC)
                            && supports_dma_usage(
                                device,
                                native,
                                modifier.drm_format_modifier,
                                target_usage(device.composition)
                                    | vk::ImageUsageFlags::TRANSFER_SRC,
                            )
                    }
                };
            let mut texture_flags = vk::ImageUsageFlags::SAMPLED;
            if sampled
                && modifier
                    .drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::TRANSFER_SRC)
                && supports_dma_usage(
                    device,
                    native,
                    modifier.drm_format_modifier,
                    texture_flags | vk::ImageUsageFlags::TRANSFER_SRC,
                )
            {
                texture_flags |= vk::ImageUsageFlags::TRANSFER_SRC;
            }
            let mut target_flags = target_usage(device.composition);
            if render {
                if modifier
                    .drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::TRANSFER_SRC)
                    && supports_dma_usage(
                        device,
                        native,
                        modifier.drm_format_modifier,
                        target_flags | vk::ImageUsageFlags::TRANSFER_SRC,
                    )
                {
                    target_flags |= vk::ImageUsageFlags::TRANSFER_SRC;
                }
                if modifier
                    .drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::TRANSFER_DST)
                    && supports_dma_usage(
                        device,
                        native,
                        modifier.drm_format_modifier,
                        target_flags | vk::ImageUsageFlags::TRANSFER_DST,
                    )
                {
                    target_flags |= vk::ImageUsageFlags::TRANSFER_DST;
                }
                if sampled
                    && supports_dma_usage(
                        device,
                        native,
                        modifier.drm_format_modifier,
                        target_flags | vk::ImageUsageFlags::SAMPLED,
                    )
                {
                    target_flags |= vk::ImageUsageFlags::SAMPLED;
                }
            }
            if sampled || render {
                formats.push(DmaFormat {
                    format: Format {
                        code,
                        modifier: Modifier::from(modifier.drm_format_modifier),
                    },
                    planes: modifier.drm_format_modifier_plane_count,
                    sampled,
                    renderable: render,
                    readable,
                    texture_flags,
                    target_flags,
                });
            }
        }
    }
    Ok(formats)
}
fn supports_dma_usage(
    device: &Device,
    format: vk::Format,
    modifier: u64,
    usage: vk::ImageUsageFlags,
) -> bool {
    let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(usage)
        .push_next(&mut drm)
        .push_next(&mut external);
    let mut external_props = vk::ExternalImageFormatProperties::default();
    let mut props = vk::ImageFormatProperties2::default().push_next(&mut external_props);
    // SAFETY: All query extension structures are supported and valid for this physical device.
    let result = unsafe {
        device
            .instance
            .raw
            .get_physical_device_image_format_properties2(device.physical, &info, &mut props)
    };
    result.is_ok()
        && external_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
}

struct Shader {
    device: Rc<Device>,
    raw: vk::ShaderModule,
}
impl Drop for Shader {
    fn drop(&mut self) {
        // SAFETY: Shader modules can be destroyed after pipeline creation and are uniquely owned.
        unsafe { self.device.raw.destroy_shader_module(self.raw, None) };
    }
}
fn shader(device: &Rc<Device>, bytes: &[u8]) -> Result<Shader, Error> {
    let words = ash::util::read_spv(&mut std::io::Cursor::new(bytes))?;
    // SAFETY: Checked-in shader binaries are compiled from adjacent GLSL sources and read as aligned words.
    let raw = unsafe {
        device
            .raw
            .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
    }?;
    Ok(Shader {
        device: Rc::clone(device),
        raw,
    })
}
#[expect(
    clippy::too_many_lines,
    reason = "The shared pipeline layout, shaders and fixed states are created as one RAII unit"
)]
fn create_pipelines(device: &Rc<Device>) -> Result<Pipelines, Error> {
    let mut pipelines = Pipelines {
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
        blur: Vec::new(),
        probe: None,
    };
    let binding = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
    // SAFETY: Binding declarations contain no immutable sampler pointers.
    pipelines.descriptor = unsafe {
        device.raw.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding),
            None,
        )
    }?;
    let layouts = [pipelines.descriptor];
    let constants = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
        .size(u32::try_from(PUSH_BYTES).expect("small push constant block"))];
    // SAFETY: Descriptor layout is live and the guaranteed push constant limit is at least 128 bytes.
    pipelines.layout = unsafe {
        device.raw.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&layouts)
                .push_constant_ranges(&constants),
            None,
        )
    }?;
    for filter in [vk::Filter::LINEAR, vk::Filter::NEAREST] {
        // SAFETY: No optional sampler features are requested, and normalized coordinates are used.
        let sampler = unsafe {
            device.raw.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(filter)
                    .min_filter(filter)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .max_lod(0.0),
                None,
            )
        }?;
        if filter == vk::Filter::LINEAR {
            pipelines.linear = sampler;
        } else {
            pipelines.nearest = sampler;
        }
    }
    let vertex = shader(device, include_bytes!("../../shaders/spirv/quad.vert.spv"))?;
    let fragments = [
        shader(device, include_bytes!("../../shaders/spirv/solid.frag.spv"))?,
        shader(device, include_bytes!("../../shaders/spirv/quad.frag.spv"))?,
    ];
    for code in FORMATS {
        let mut pair = [vk::Pipeline::null(); 2];
        for (index, fragment) in fragments.iter().enumerate() {
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(vertex.raw)
                    .name(c"main"),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(fragment.raw)
                    .name(c"main"),
            ];
            let input = vk::PipelineVertexInputStateCreateInfo::default();
            let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
                .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let viewport = vk::PipelineViewportStateCreateInfo::default()
                .viewport_count(1)
                .scissor_count(1);
            let raster = vk::PipelineRasterizationStateCreateInfo::default()
                .polygon_mode(vk::PolygonMode::FILL)
                .cull_mode(vk::CullModeFlags::NONE)
                .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
                .line_width(1.0);
            let samples = vk::PipelineMultisampleStateCreateInfo::default()
                .rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let attachments = [vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::ONE)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD)
                .color_write_mask(vk::ColorComponentFlags::RGBA)];
            let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
            let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
            let dynamic =
                vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
            let formats = [vk_format(code)?];
            let mut rendering =
                vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
            let info = [vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&input)
                .input_assembly_state(&assembly)
                .viewport_state(&viewport)
                .rasterization_state(&raster)
                .multisample_state(&samples)
                .color_blend_state(&blend)
                .dynamic_state(&dynamic)
                .layout(pipelines.layout)
                .push_next(&mut rendering)];
            // SAFETY: Shader interfaces, dynamic rendering attachment formats and pipeline layout agree.
            let created = unsafe {
                device
                    .raw
                    .create_graphics_pipelines(vk::PipelineCache::null(), &info, None)
            };
            match created {
                Ok(created) => {
                    pair[index] = created
                        .into_iter()
                        .next()
                        .ok_or(Error::Invalid("no graphics pipeline"))?;
                }
                Err((partial, error)) => {
                    for pipeline in partial.into_iter().chain(pair) {
                        // SAFETY: These partially constructed pipelines have never been submitted.
                        unsafe { device.raw.destroy_pipeline(pipeline, None) };
                    }
                    return Err(error.into());
                }
            }
        }
        pipelines.variants.push((code, pair));
    }
    if device.supports(Composition::Compute) {
        create_compose_pipeline(device, &mut pipelines)?;
    }
    for lane in &device.lanes {
        pipelines.blur.push(if lane.blur {
            Some(blur::Pipelines::new(device, lane.composition)?)
        } else {
            tracing::warn!(
                "the Vulkan queue family has no compute support; backdrop blur is disabled"
            );
            None
        });
    }
    if device.lanes.len() == 2 && device.lanes.iter().all(|lane| lane.timestamp_bits > 0) {
        pipelines.probe = Some(Rc::new(adaptive::ProbePipeline::new(device)?));
    }
    Ok(pipelines)
}
/// Creates `compose.comp` with its descriptor layout: command and tile buffers, the storage
/// target, and a partially bound array of [`compose::BATCH_TEXTURES`] samplers.
fn create_compose_pipeline(device: &Rc<Device>, pipelines: &mut Pipelines) -> Result<(), Error> {
    let stage = vk::ShaderStageFlags::COMPUTE;
    let binding = |index: u32, ty: vk::DescriptorType, count: u32| {
        vk::DescriptorSetLayoutBinding::default()
            .binding(index)
            .descriptor_type(ty)
            .descriptor_count(count)
            .stage_flags(stage)
    };
    let bindings = [
        binding(0, vk::DescriptorType::STORAGE_BUFFER, 1),
        binding(1, vk::DescriptorType::STORAGE_BUFFER, 1),
        binding(2, vk::DescriptorType::STORAGE_IMAGE, 1),
        binding(
            3,
            vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            u32::try_from(compose::BATCH_TEXTURES).expect("sampler array length fits u32"),
        ),
    ];
    let flags = [
        vk::DescriptorBindingFlags::empty(),
        vk::DescriptorBindingFlags::empty(),
        vk::DescriptorBindingFlags::empty(),
        vk::DescriptorBindingFlags::PARTIALLY_BOUND,
    ];
    let mut binding_flags =
        vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(&flags);
    // SAFETY: Partially bound descriptors were enabled for compute devices; no immutable samplers are used.
    pipelines.compose_descriptor = unsafe {
        device.raw.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .bindings(&bindings)
                .push_next(&mut binding_flags),
            None,
        )
    }?;
    let layouts = [pipelines.compose_descriptor];
    let constants = [vk::PushConstantRange::default().stage_flags(stage).size(8)];
    // SAFETY: The descriptor layout is live and 8 bytes is within the guaranteed push-constant limit.
    pipelines.compose_layout = unsafe {
        device.raw.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&layouts)
                .push_constant_ranges(&constants),
            None,
        )
    }?;
    let module = shader(
        device,
        include_bytes!("../../shaders/spirv/compose.comp.spv"),
    )?;
    // Constant 0 is HAS_TRIANGLES, a 32-bit boolean.
    let entries = [vk::SpecializationMapEntry {
        constant_id: 0,
        offset: 0,
        size: 4,
    }];
    let without_triangles = 0u32.to_ne_bytes();
    let specialization = vk::SpecializationInfo::default()
        .map_entries(&entries)
        .data(&without_triangles);
    let info = [
        vk::ComputePipelineCreateInfo::default()
            .stage(
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(stage)
                    .module(module.raw)
                    .name(c"main"),
            )
            .layout(pipelines.compose_layout),
        vk::ComputePipelineCreateInfo::default()
            .stage(
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(stage)
                    .module(module.raw)
                    .name(c"main")
                    .specialization_info(&specialization),
            )
            .layout(pipelines.compose_layout),
    ];
    // SAFETY: The shader interface matches the layout, and format-less storage access is enabled.
    let created = unsafe {
        device
            .raw
            .create_compute_pipelines(vk::PipelineCache::null(), &info, None)
    };
    match created {
        Ok(created) => {
            let mut created = created.into_iter();
            pipelines.compose = created
                .next()
                .ok_or(Error::Invalid("no compute pipeline"))?;
            pipelines.compose_rects = created
                .next()
                .ok_or(Error::Invalid("no compute pipeline"))?;
        }
        Err((partial, error)) => {
            for pipeline in partial {
                // SAFETY: Partially constructed pipelines have never been submitted.
                unsafe { device.raw.destroy_pipeline(pipeline, None) };
            }
            return Err(error.into());
        }
    }
    Ok(())
}

#[repr(C)]
struct DmaSync {
    flags: u32,
    fd: i32,
}
fn export_dma_sync(dma: i32, write: bool) -> Result<OwnedFd, Error> {
    let mut argument = DmaSync {
        flags: if write { 3 } else { 1 },
        fd: -1,
    };
    // SAFETY: DMA_BUF_IOCTL_EXPORT_SYNC_FILE takes this initialized UAPI struct and returns one owned sync-file.
    let result = unsafe { libc::ioctl(dma, 0xc008_6202_u64, &raw mut argument) };
    if result < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if argument.fd < 0 {
        return Err(Error::Invalid("kernel returned invalid sync-file"));
    }
    // SAFETY: Successful ioctl returned a fresh owned file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(argument.fd) })
}
fn import_dma_sync(dma: i32, sync: i32, write: bool) -> Result<(), Error> {
    let mut argument = DmaSync {
        flags: if write { 2 } else { 1 },
        fd: sync,
    };
    // SAFETY: DMA_BUF_IOCTL_IMPORT_SYNC_FILE borrows both descriptors and reads this UAPI struct.
    if unsafe { libc::ioctl(dma, 0x4008_6203_u64, &raw mut argument) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
fn clipped_damage(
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
    pub(super) fn import_shm(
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
mod damage_tests {
    use super::*;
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

#[cfg(test)]
mod tests;
