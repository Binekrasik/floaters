//! Vulkan compositor rendering with bounded submissions and owned GPU resources.
//!
//! The renderer is confined to its creating thread. Submitted work retains every image
//! until its fence completes. Frames collect commands before submission, so forgetting a
//! frame cannot leave Vulkan command buffers recording. Native DMA-BUF access uses GPU
//! semaphore waits and publishes sync-file fences into reservation objects.

mod blur;
mod ffi;
pub use blur::BlurSettings;
mod presentation;

pub use presentation::PresentationWindow;

/// System-wide GPU scheduling preference. Elevated priority remains subject to driver permissions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpuPriority {
    /// Ordinary application rendering.
    #[default]
    Normal,
    /// Prefer desktop composition over ordinary application work, falling back when unavailable.
    High,
}

/// Queue and pipeline that record composition for renderers without a presentation window.
///
/// Composition on an asynchronous compute queue does not wait behind other processes'
/// graphics-queue work on GPUs that run compute queues alongside the graphics queue, but
/// its shader waves get compute units only after graphics waves do. When other processes
/// saturate both queues, graphics composition finishes far sooner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Composition {
    /// Both paths on one device. Each frame goes to the compute-only or the graphics queue,
    /// whichever recent frames and periodic probes of the other queue expect to finish
    /// sooner; see [`VulkanRenderer::active_composition`]. A device that cannot run
    /// [`Composition::Compute`] falls back to [`Composition::Graphics`].
    #[default]
    Adaptive,
    /// Compute shaders on a compute-only queue. A device without a compute-only queue,
    /// format-less storage image access for every supported format, or partially bound
    /// descriptors falls back to [`Composition::Graphics`].
    Compute,
    /// The graphics pipeline on a graphics queue. Window renderers always use this.
    Graphics,
}

use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf, format::FormatSet},
        renderer::{
            Bind, Color32F, ContextId, DebugFlags, Frame, ImportDma, ImportDmaWl, ImportMem,
            ImportMemWl, Offscreen, Renderer, RendererSuper, Texture, TextureFilter,
            sync::SyncPoint,
        },
    },
    utils::{Buffer, Physical, Rectangle, Size, Transform},
};
use std::{path::Path, rc::Rc};

const MAX_COMMANDS: usize = 65_536;
const MAX_COMMANDS_U32: u32 = 65_536;

/// An actionable failure in renderer initialization, resource import, or submission.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Vulkan loader could not be loaded.
    #[error("Vulkan loader: {0}")]
    Loader(#[from] ash::LoadingError),
    /// A Vulkan operation failed.
    #[error("Vulkan: {0}")]
    Vulkan(#[from] ash::vk::Result),
    /// A kernel or descriptor operation failed.
    #[error("system I/O: {0}")]
    Io(#[from] std::io::Error),
    /// The selected device lacks required capabilities.
    #[error("unsupported Vulkan capability: {0}")]
    Unsupported(&'static str),
    /// The input dimensions, format, region, or data are invalid.
    #[error("invalid renderer input: {0}")]
    Invalid(&'static str),
    /// Submission slots or the presentation worker are busy.
    #[error("renderer submission capacity unavailable")]
    Busy,
    /// Frame damage exceeds the bounded command budget; retry with full-output damage.
    #[error("frame damage exceeds the renderer command budget")]
    CommandCapacity,
    /// A scoped backdrop received partial damage; retry the frame with full-output damage.
    #[error("scoped backdrop received partial damage")]
    PartialBackdrop,
    /// A resource belongs to another renderer.
    #[error("resource belongs to another Vulkan device")]
    WrongDevice,
    /// A Wayland shared-memory buffer could not be accessed.
    #[error("Wayland shared-memory access: {0}")]
    Shm(#[from] smithay::wayland::shm::BufferAccessError),
}

/// A texture retains its Vulkan allocation and imported DMA-BUF descriptors.
#[derive(Clone, Debug)]
pub struct VulkanTexture {
    image: Rc<ffi::Image>,
    flipped: bool,
}

impl Texture for VulkanTexture {
    fn width(&self) -> u32 {
        self.image.width()
    }
    fn height(&self) -> u32 {
        self.image.height()
    }
    fn format(&self) -> Option<Fourcc> {
        Some(self.image.format())
    }
}

/// A blurred backdrop kept in an image of its own, so later frames can show it without
/// filtering again. [`VulkanFrame::capture_backdrop`] fills it and
/// [`VulkanFrame::draw_backdrop_cache`] draws it. Clones share the image.
#[derive(Clone, Debug, Default)]
pub struct BackdropCache(Rc<CacheSlot>);
#[derive(Debug, Default)]
struct CacheSlot {
    image: std::cell::RefCell<Option<Rc<ffi::Image>>>,
    /// Whether a submitted frame captured into `image`.
    filled: std::cell::Cell<bool>,
}
impl BackdropCache {
    /// Whether a submitted frame has captured a backdrop into this cache.
    pub fn is_filled(&self) -> bool {
        self.0.filled.get()
    }
    /// Whether both handles share one cache.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// An owned offscreen image suitable for rendering and diagnostic readback.
#[derive(Debug)]
pub struct OffscreenBuffer {
    image: Rc<ffi::Image>,
}
impl OffscreenBuffer {
    /// Number of successful window presentations since this image was last rendered, or zero for unknown contents.
    pub fn age(&self) -> usize {
        self.image.age()
    }

    /// The image as a texture that later frames can sample, such as a snapshot rendered once.
    ///
    /// The texture shares the image: a frame that renders into the buffer again changes what
    /// the texture shows, and no frame may sample the buffer it renders into.
    pub fn texture(&self) -> VulkanTexture {
        VulkanTexture {
            image: Rc::clone(&self.image),
            flipped: false,
        }
    }
}

/// A retained imported DMA-BUF image kept alive across capture frames so repeated captures do not
/// re-import (`vkAllocateMemory`/`vkFreeMemory`) on every frame.
#[derive(Clone, Debug)]
pub struct DmabufImage {
    image: Rc<ffi::Image>,
}

impl DmabufImage {
    /// Image dimensions in pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.image.width(), self.image.height())
    }

    /// Declared pixel format.
    pub fn format(&self) -> Fourcc {
        self.image.format()
    }

    /// Whether this imported DMA-BUF supports GPU transfer reads (`VK_IMAGE_USAGE_TRANSFER_SRC_BIT`).
    pub fn can_transfer_src(&self) -> bool {
        self.image.can_transfer_src()
    }

    /// Whether this imported DMA-BUF supports GPU transfer writes (`VK_IMAGE_USAGE_TRANSFER_DST_BIT`).
    pub fn can_transfer_dst(&self) -> bool {
        self.image.can_transfer_dst()
    }

    /// Returns a [`VulkanTexture`] backed by this DMA-BUF when imported with `SAMPLED` usage.
    pub fn texture(&self) -> Option<VulkanTexture> {
        self.image.can_sample().then(|| VulkanTexture {
            image: Rc::clone(&self.image),
            flipped: false,
        })
    }
}

/// A reusable host-visible readback buffer (preferring `HOST_CACHED` system RAM) for non-blocking
/// GPU-to-CPU image copies started with [`VulkanRenderer::start_readback`].
#[derive(Default)]
pub struct ReadbackBuffer {
    inner: Option<Rc<ffi::HostBuffer>>,
}

impl std::fmt::Debug for ReadbackBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadbackBuffer")
            .field("allocated", &self.inner.is_some())
            .finish()
    }
}

impl ReadbackBuffer {
    /// Creates an empty readback handle whose allocation is lazily sized on first readback.
    pub const fn new() -> Self {
        Self { inner: None }
    }

    /// Maps the first `len` bytes of the completed readback buffer for reading.
    ///
    /// Call only after the [`SyncPoint`] returned by [`VulkanRenderer::start_readback`] is reached.
    ///
    /// # Errors
    /// Returns an error if no readback has been allocated yet, `len` exceeds capacity, or mapping fails.
    pub fn with_bytes<R>(&self, len: usize, f: impl FnOnce(&[u8]) -> R) -> Result<R, Error> {
        let buffer = self
            .inner
            .as_ref()
            .ok_or(Error::Invalid("readback buffer is empty"))?;
        ffi::with_host_bytes(buffer, len, f)
    }

    /// Returns the persistently mapped host-visible pointer and allocated byte capacity.
    ///
    /// Callers offloading copies to a worker thread MUST keep this [`ReadbackBuffer`] alive and
    /// unmutated (not reused in another readback) until the worker thread finishes reading, and
    /// must wait for the readback's [`SyncPoint`] before dereferencing the pointer.
    pub fn mapped_ptr(&self) -> Option<(*const u8, usize)> {
        self.inner.as_deref().and_then(ffi::HostBuffer::mapped_ptr)
    }
}

/// A framebuffer retains its allocation and borrows the target until it is released.
#[derive(Debug)]
pub struct VulkanFramebuffer<'a> {
    image: Rc<ffi::Image>,
    _target: std::marker::PhantomData<&'a mut ()>,
}
impl Texture for VulkanFramebuffer<'_> {
    fn width(&self) -> u32 {
        self.image.width()
    }
    fn height(&self) -> u32 {
        self.image.height()
    }
    fn format(&self) -> Option<Fourcc> {
        Some(self.image.format())
    }
}

/// GPU timestamp duration and observed readiness for one submission.
#[derive(Debug, Clone, Copy)]
pub struct SubmissionTiming {
    /// Monotonically increasing renderer-local submission identifier.
    pub id: u64,
    /// Execution time between GPU timestamps, absent on queues without timestamp support.
    pub execution: Option<std::time::Duration>,
    /// CPU-observed submission-to-fence duration, including time before the next poll.
    pub readiness: std::time::Duration,
    /// The path that recorded the submission: [`Composition::Compute`] or [`Composition::Graphics`].
    pub composition: Composition,
}

/// A thread-confined renderer with bounded nonblocking submission slots; see
/// [`VulkanRenderer::set_submission_slots`].
#[derive(Debug)]
pub struct VulkanRenderer {
    engine: ffi::Engine,
    context: ContextId<VulkanTexture>,
    downscale: TextureFilter,
    upscale: TextureFilter,
    flags: DebugFlags,
    /// Reusable command scratch vector moved into each `VulkanFrame` and returned on drop/finish.
    command_scratch: Vec<ffi::Draw>,
}
impl VulkanRenderer {
    /// Opens the exact DRM render node, requiring native DMA-BUF and sync-file support.
    ///
    /// # Errors
    /// Returns an error when the node cannot be matched or required Vulkan features are absent.
    pub fn new(render_node: &Path) -> Result<Self, Error> {
        Self::new_with_priority(render_node, GpuPriority::Normal)
    }
    /// Opens the DRM render node with the requested system-wide GPU scheduling preference.
    /// High priority falls back to normal when unsupported or denied, with a warning in the log.
    ///
    /// # Errors
    /// Returns an error when the node cannot be matched or required Vulkan features are absent.
    pub fn new_with_priority(render_node: &Path, priority: GpuPriority) -> Result<Self, Error> {
        Self::create(Some(render_node), priority, Composition::default())
    }
    /// Opens the DRM render node with a GPU scheduling preference and composition queue.
    /// [`Self::composition`] reports the queue selected after any fallback.
    ///
    /// # Errors
    /// Returns an error when the node cannot be matched or required Vulkan features are absent.
    pub fn new_with_options(
        render_node: &Path,
        priority: GpuPriority,
        composition: Composition,
    ) -> Result<Self, Error> {
        Self::create(Some(render_node), priority, composition)
    }
    /// Opens a Vulkan 1.3 device for offscreen rendering without native DMA-BUF requirements.
    ///
    /// # Errors
    /// Returns an error if no device supports the rendering pipeline.
    pub fn new_offscreen() -> Result<Self, Error> {
        Self::new_offscreen_with(Composition::default())
    }
    /// Opens an offscreen renderer with the requested composition queue, subject to fallback.
    ///
    /// # Errors
    /// Returns an error if no device supports the rendering pipeline.
    pub fn new_offscreen_with(composition: Composition) -> Result<Self, Error> {
        Self::create(None, GpuPriority::Normal, composition)
    }
    /// Creates a Vulkan Wayland swapchain, retaining the window until GPU and presentation work retire.
    ///
    /// # Errors
    /// Returns an error if the window backend or device lacks the required presentation capabilities.
    pub fn new_window(window: Rc<winit::window::Window>) -> Result<Self, Error> {
        Self::new_surface(window)
    }
    /// Creates a Vulkan swapchain for an owned window or layer surface.
    ///
    /// # Errors
    /// Returns an error if the target or device lacks the required presentation capabilities.
    pub fn new_surface(window: Rc<dyn PresentationWindow>) -> Result<Self, Error> {
        Self::new_surface_with_priority(window, GpuPriority::Normal)
    }
    /// Creates a swapchain with the requested system-wide GPU scheduling preference.
    /// High priority falls back to normal when unsupported or denied, with a warning in the log.
    ///
    /// # Errors
    /// Returns an error if the target or device lacks the required presentation capabilities.
    pub fn new_surface_with_priority(
        window: Rc<dyn PresentationWindow>,
        priority: GpuPriority,
    ) -> Result<Self, Error> {
        Ok(Self {
            engine: ffi::Engine::new_window(window, priority)?,
            context: ContextId::new(),
            downscale: TextureFilter::Linear,
            upscale: TextureFilter::Linear,
            flags: DebugFlags::empty(),
            command_scratch: Vec::new(),
        })
    }
    /// Acquires a window render target without blocking; returns `None` while presentation is busy.
    /// Finishing a frame drawn to this target also presents it to the parent compositor.
    ///
    /// # Errors
    /// Returns device, swapchain, or surface errors, including failures from the presentation worker.
    /// The renderer must own a presentation target with swapchain maintenance support.
    pub fn acquire_window(&mut self) -> Result<Option<OffscreenBuffer>, Error> {
        Ok(self
            .engine
            .acquire_window()?
            .map(|image| OffscreenBuffer { image }))
    }
    fn create(
        node: Option<&Path>,
        priority: GpuPriority,
        composition: Composition,
    ) -> Result<Self, Error> {
        Ok(Self {
            engine: ffi::Engine::new(node, priority, composition)?,
            context: ContextId::new(),
            downscale: TextureFilter::Linear,
            upscale: TextureFilter::Linear,
            flags: DebugFlags::empty(),
            command_scratch: Vec::new(),
        })
    }
    /// Duplicates the nested presentation worker's eventfd, absent for renderers without a window.
    /// Drain its eight-byte counter on readiness, then call [`Self::reap`] before acquiring another image.
    ///
    /// # Errors
    /// Returns an I/O error if descriptor duplication fails.
    pub fn presentation_fd(&self) -> Result<Option<std::os::fd::OwnedFd>, Error> {
        self.engine.presentation_fd()
    }
    /// Reads an offscreen target as tightly packed pixels in its declared fourcc format.
    ///
    /// This diagnostic operation waits up to five seconds for its copy fence.
    /// # Errors
    /// Returns errors for device mismatch, exhausted submission slots, or a failed/timed-out copy.
    pub fn readback(&mut self, buffer: &OffscreenBuffer) -> Result<Vec<u8>, Error> {
        self.engine.readback(&buffer.image)
    }
    /// Starts a non-blocking GPU copy from `buffer` into `target` (`HOST_CACHED` persistently
    /// mapped system RAM) on the dedicated capture queue and returns `(sync, byte_len)`. Read
    /// `target` only after `sync.is_reached()`.
    ///
    /// # Errors
    /// Returns errors for device mismatch, exhausted capture slots, or a failed copy submission.
    pub fn start_readback(
        &mut self,
        buffer: &OffscreenBuffer,
        target: &mut ReadbackBuffer,
        wait: Option<&SyncPoint>,
    ) -> Result<(SyncPoint, usize), Error> {
        self.engine
            .start_readback(&buffer.image, &mut target.inner, wait)
    }
    /// Starts a non-blocking GPU copy from an imported transfer-capable DMA-BUF `source` into
    /// `target` on the dedicated capture queue and returns `(sync, byte_len)`.
    ///
    /// # Errors
    /// Returns errors for unsupported transfer usage, exhausted capture slots, or submission failure.
    pub fn start_readback_dmabuf(
        &mut self,
        source: &DmabufImage,
        target: &mut ReadbackBuffer,
        wait: Option<&SyncPoint>,
    ) -> Result<(SyncPoint, usize), Error> {
        self.engine
            .start_readback(&source.image, &mut target.inner, wait)
    }
    /// Copies an offscreen image directly into a cached DMA-BUF capture target on the dedicated
    /// async capture queue without scene re-composition or shader dispatches.
    ///
    /// # Errors
    /// Returns errors for mismatched sizes/formats, missing transfer usage, or submission failure.
    pub fn start_copy_offscreen_to_dmabuf(
        &mut self,
        source: &OffscreenBuffer,
        target: &DmabufImage,
        wait: Option<&SyncPoint>,
    ) -> Result<SyncPoint, Error> {
        self.engine
            .start_copy_image(&source.image, &target.image, wait)
    }
    /// Copies a transfer-capable DMA-BUF (such as a composited swapchain buffer) directly into a
    /// cached DMA-BUF capture target on the dedicated async capture queue.
    ///
    /// # Errors
    /// Returns errors for mismatched sizes/formats, missing transfer usage, or submission failure.
    pub fn start_copy_dmabuf_to_dmabuf(
        &mut self,
        source: &DmabufImage,
        target: &DmabufImage,
        wait: Option<&SyncPoint>,
    ) -> Result<SyncPoint, Error> {
        self.engine
            .start_copy_image(&source.image, &target.image, wait)
    }
    /// Imports and retains a renderable DMA-BUF target so repeated captures reuse the Vulkan image
    /// and memory allocation instead of calling `vkAllocateMemory` on every frame.
    ///
    /// # Errors
    /// Returns errors when the DMA-BUF format/modifier or external memory import fails.
    pub fn import_dmabuf_target(&mut self, dmabuf: &Dmabuf) -> Result<DmabufImage, Error> {
        Ok(DmabufImage {
            image: self.engine.import_dma(dmabuf, true)?,
        })
    }
    /// Imports and retains a sampled/transfer-readable DMA-BUF source (e.g. a direct-scanout buffer).
    ///
    /// # Errors
    /// Returns errors when the DMA-BUF format/modifier or external memory import fails.
    pub fn import_dmabuf_source(&mut self, dmabuf: &Dmabuf) -> Result<DmabufImage, Error> {
        Ok(DmabufImage {
            image: self.engine.import_dma(dmabuf, false)?,
        })
    }
    /// Binds a cached [`DmabufImage`] as a framebuffer without re-importing it.
    ///
    /// # Errors
    /// Returns an error if the image belongs to another device or is not renderable.
    pub fn bind_dmabuf_image<'a>(
        &mut self,
        target: &'a mut DmabufImage,
    ) -> Result<VulkanFramebuffer<'a>, Error> {
        self.engine.check_image(&target.image)?;
        Ok(VulkanFramebuffer {
            image: Rc::clone(&target.image),
            _target: std::marker::PhantomData,
        })
    }
    /// Marks the next rendered frame as background capture work so its timing does not affect
    /// adaptive lane selection or display frame metrics.
    pub fn mark_next_frame_background(&mut self) {
        self.engine.mark_next_draw_background();
    }
    /// Polls completed submission slots without blocking.
    /// # Errors
    /// Returns the Vulkan fence status error if the device failed.
    pub fn reap(&mut self) -> Result<(), Error> {
        self.engine.reap()
    }
    /// Whether no display or capture GPU work is currently pending.
    pub fn is_idle(&self) -> bool {
        self.engine.is_idle()
    }
    /// Whether a submission slot is available after the most recent `reap`.
    pub fn has_submission_capacity(&self) -> bool {
        self.engine.has_capacity()
    }
    /// Number of immediately available display submission slots on the active queue.
    pub fn available_submission_slots(&self) -> usize {
        self.engine.available_slots()
    }
    /// Number of immediately available capture transfer slots on the dedicated capture queue.
    pub fn available_capture_slots(&self) -> usize {
        self.engine.available_capture_slots()
    }
    /// Sets how many submissions each queue may have in flight, at least two. Backends that
    /// keep one prepared and one queued frame per output pass twice their output count, so
    /// a stalled output cannot take the slots another output needs.
    pub fn set_submission_slots(&mut self, slots: usize) {
        self.engine.set_slots(slots);
    }
    /// Returns the last submitted identifier, or zero before any submission.
    pub fn submission_id(&self) -> u64 {
        self.engine.submission_id()
    }
    /// Drains at most 64 completed timing records without waiting.
    pub fn take_timings(&mut self) -> impl Iterator<Item = SubmissionTiming> + '_ {
        self.engine.take_timings()
    }
    /// Sets an optional `(x, y)` pixel coordinate to sample from subsequent offscreen submissions.
    ///
    /// When set, the submission appends a 4-byte GPU copy into host-visible memory inside the same
    /// command buffer, avoiding an extra submission or CPU fence wait. Completed samples are
    /// collected by [`Self::reap`] and drained through [`Self::take_pixel_samples`].
    pub fn set_pixel_probe(&mut self, coord: Option<(u32, u32)>) {
        self.engine.set_pixel_probe(coord);
    }
    /// Drains at most 64 completed `(submission_id, rgb24)` pixel samples without waiting.
    pub fn take_pixel_samples(&mut self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.engine.take_pixel_samples()
    }
    /// Linux DRM render-device number for DMA-BUF feedback, absent when Vulkan exposes no render node.
    pub fn render_device(&self) -> Option<u64> {
        self.engine.render_device()
    }
    /// The device name reported by Vulkan.
    pub fn device_name(&self) -> &str {
        self.engine.device_name()
    }
    /// The configured composition after any fallback from [`Composition::Adaptive`] or
    /// [`Composition::Compute`].
    pub fn composition(&self) -> Composition {
        self.engine.composition()
    }
    /// The path the next frame uses: [`Composition::Compute`] or [`Composition::Graphics`].
    /// Only [`Composition::Adaptive`] renderers change it, after [`Self::reap`].
    pub fn active_composition(&self) -> Composition {
        self.engine.active_composition()
    }
    /// Pins an adaptive renderer to one path, or returns it to automatic selection with
    /// `None`. Renderers without both paths ignore it. Meant for tests and diagnostics.
    #[doc(hidden)]
    pub fn force_composition(&mut self, composition: Option<Composition>) {
        self.engine.force_composition(composition);
    }
    /// Whether a frame with a backdrop blur must repaint its whole target.
    ///
    /// True only when graphics composition is possible and some render target this renderer accepts
    /// cannot be a transfer source: a DMA-BUF format and modifier that allow rendering but
    /// not transfer reads, or a window surface whose swapchain images allow no transfer
    /// reads. Frames that blur such a target render into a full-size scene image cleared
    /// to opaque black and copy it over the whole target. Otherwise the blur works in place
    /// and frames may repaint only their damage; see [`VulkanFrame::blur_backdrop`].
    pub fn backdrop_needs_full_damage(&self) -> bool {
        self.engine.backdrop_needs_full_damage()
    }
}

impl RendererSuper for VulkanRenderer {
    type Error = Error;
    type TextureId = VulkanTexture;
    type Framebuffer<'a> = VulkanFramebuffer<'a>;
    type Frame<'a, 'b>
        = VulkanFrame<'a, 'b>
    where
        'b: 'a;
}
impl Renderer for VulkanRenderer {
    fn context_id(&self) -> ContextId<VulkanTexture> {
        self.context.clone()
    }
    fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), Error> {
        self.downscale = filter;
        Ok(())
    }
    fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), Error> {
        self.upscale = filter;
        Ok(())
    }
    fn set_debug_flags(&mut self, flags: DebugFlags) {
        self.flags = flags;
    }
    fn debug_flags(&self) -> DebugFlags {
        self.flags
    }
    fn render<'a, 'b>(
        &'a mut self,
        framebuffer: &'a mut VulkanFramebuffer<'b>,
        output_size: Size<i32, Physical>,
        transform: Transform,
    ) -> Result<VulkanFrame<'a, 'b>, Error>
    where
        'b: 'a,
    {
        // Smithay passes the framebuffer's size and the output transform; elements arrive in
        // the transformed space, which is what the frame keeps as its size.
        if output_size.w <= 0
            || output_size.h <= 0
            || u32::try_from(output_size.w).ok() != Some(framebuffer.width())
            || u32::try_from(output_size.h).ok() != Some(framebuffer.height())
        {
            return Err(Error::Invalid("output size does not match framebuffer"));
        }
        self.engine.check_image(&framebuffer.image)?;
        let mut commands = std::mem::take(&mut self.command_scratch);
        commands.clear();
        Ok(VulkanFrame {
            renderer: self,
            framebuffer,
            size: transform.transform_size(output_size),
            transform,
            commands,
            command_count: 0,
            blur_count: 0,
            waits: Vec::new(),
            captured: Vec::new(),
        })
    }
    fn wait(&mut self, sync: &SyncPoint) -> Result<(), Error> {
        self.engine.wait(sync)
    }
    fn cleanup_texture_cache(&mut self) -> Result<(), Error> {
        self.engine.reap()
    }
}
impl Bind<OffscreenBuffer> for VulkanRenderer {
    fn bind<'a>(
        &mut self,
        target: &'a mut OffscreenBuffer,
    ) -> Result<VulkanFramebuffer<'a>, Error> {
        self.engine.check_image(&target.image)?;
        Ok(VulkanFramebuffer {
            image: Rc::clone(&target.image),
            _target: std::marker::PhantomData,
        })
    }
}
impl Offscreen<OffscreenBuffer> for VulkanRenderer {
    fn create_buffer(
        &mut self,
        format: Fourcc,
        size: Size<i32, Buffer>,
    ) -> Result<OffscreenBuffer, Error> {
        Ok(OffscreenBuffer {
            image: self.engine.create_image(format, size)?,
        })
    }
}
impl Bind<Dmabuf> for VulkanRenderer {
    fn bind<'a>(&mut self, target: &'a mut Dmabuf) -> Result<VulkanFramebuffer<'a>, Error> {
        Ok(VulkanFramebuffer {
            image: self.engine.import_dma(target, true)?,
            _target: std::marker::PhantomData,
        })
    }
    fn supported_formats(&self) -> Option<FormatSet> {
        Some(self.engine.dmabuf_formats(true))
    }
}
impl ImportDma for VulkanRenderer {
    fn dmabuf_formats(&self) -> FormatSet {
        self.engine.dmabuf_formats(false)
    }
    fn import_dmabuf(
        &mut self,
        dmabuf: &Dmabuf,
        _damage: Option<&[Rectangle<i32, Buffer>]>,
    ) -> Result<VulkanTexture, Error> {
        Ok(VulkanTexture {
            image: self.engine.import_dma(dmabuf, false)?,
            flipped: dmabuf.y_inverted(),
        })
    }
}
impl ImportDmaWl for VulkanRenderer {}
impl ImportMem for VulkanRenderer {
    fn import_memory(
        &mut self,
        data: &[u8],
        format: Fourcc,
        size: Size<i32, Buffer>,
        flipped: bool,
    ) -> Result<VulkanTexture, Error> {
        Ok(VulkanTexture {
            image: self.engine.upload_new(data, format, size)?,
            flipped,
        })
    }
    fn update_memory(
        &mut self,
        texture: &VulkanTexture,
        data: &[u8],
        region: Rectangle<i32, Buffer>,
    ) -> Result<(), Error> {
        self.engine.update(&texture.image, data, region)
    }
    fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>> {
        Box::new(
            [
                Fourcc::Argb8888,
                Fourcc::Xrgb8888,
                Fourcc::Abgr8888,
                Fourcc::Xbgr8888,
            ]
            .into_iter(),
        )
    }
}
#[derive(Default)]
struct ShmCache(std::cell::RefCell<Option<(ContextId<VulkanTexture>, VulkanTexture)>>);
impl VulkanRenderer {
    /// Detach the surface's cached SHM upload target while existing textures remain alive.
    ///
    /// The next import allocates a new target, so a remapped or reparented surface
    /// cannot overwrite pixels still used by a retained frame.
    pub fn detach_shm_texture(surface: &smithay::wayland::compositor::SurfaceData) {
        if let Some(cache) = surface.data_map.get::<ShmCache>() {
            cache.0.borrow_mut().take();
        }
    }
}
impl ImportMemWl for VulkanRenderer {
    fn import_shm_buffer(
        &mut self,
        buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
        surface: Option<&smithay::wayland::compositor::SurfaceData>,
        damage: &[Rectangle<i32, Buffer>],
    ) -> Result<VulkanTexture, Error> {
        let Some(surface) = surface else {
            return Ok(VulkanTexture {
                image: self.engine.import_shm(buffer, None, damage)?,
                flipped: false,
            });
        };
        surface.data_map.insert_if_missing(ShmCache::default);
        let mut cache = surface
            .data_map
            .get::<ShmCache>()
            .expect("SHM cache inserted")
            .0
            .borrow_mut();
        let existing = cache
            .as_ref()
            .filter(|(context, _)| context == &self.context)
            .map(|(_, texture)| &texture.image);
        let texture = VulkanTexture {
            image: self.engine.import_shm(buffer, existing, damage)?,
            flipped: false,
        };
        *cache = Some((self.context.clone(), texture.clone()));
        Ok(texture)
    }
}

/// A command collection that submits only when explicitly finished; dropping discards it.
pub struct VulkanFrame<'a, 'b> {
    renderer: &'a mut VulkanRenderer,
    framebuffer: &'a mut VulkanFramebuffer<'b>,
    size: Size<i32, Physical>,
    transform: Transform,
    commands: Vec<ffi::Draw>,
    command_count: usize,
    blur_count: usize,
    waits: Vec<SyncPoint>,
    /// Caches this frame captures into, filled once it submits.
    captured: Vec<BackdropCache>,
}
impl Frame for VulkanFrame<'_, '_> {
    type Error = Error;
    type TextureId = VulkanTexture;
    fn context_id(&self) -> ContextId<VulkanTexture> {
        self.renderer.context.clone()
    }
    fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) -> Result<(), Error> {
        let start = self.commands.len();
        let mut count = 0usize;
        for rect in at {
            if let Some(scissor) = self.scissor(*rect) {
                count += 1;
                if self.command_count.saturating_add(count) > MAX_COMMANDS {
                    self.commands.truncate(start);
                    return Err(Error::CommandCapacity);
                }
                self.commands.push(ffi::Draw::Clear {
                    color: color.components(),
                    scissor,
                });
            }
        }
        self.command_count += count;
        Ok(())
    }
    fn draw_solid(
        &mut self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        color: Color32F,
    ) -> Result<(), Error> {
        self.quad(
            None,
            Rectangle::from_size((1.0, 1.0).into()),
            dst,
            damage,
            &[],
            Transform::Normal,
            color.components(),
        )
    }
    fn render_texture_from_to(
        &mut self,
        texture: &VulkanTexture,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
        transform: Transform,
        alpha: f32,
    ) -> Result<(), Error> {
        self.renderer.engine.check_image(&texture.image)?;
        if texture.image.aliases(&self.framebuffer.image) {
            return Err(Error::Invalid("sampling the render target"));
        }
        if !alpha.is_finite() || !(0.0..=1.0).contains(&alpha) {
            return Err(Error::Invalid("alpha outside 0..=1"));
        }
        self.quad(
            Some(texture),
            src,
            dst,
            damage,
            opaque,
            transform,
            [alpha; 4],
        )
    }
    fn transformation(&self) -> Transform {
        self.transform
    }
    fn wait(&mut self, sync: &SyncPoint) -> Result<(), Error> {
        if self.waits.len() >= 4096 {
            return Err(Error::Invalid("too many frame waits"));
        }
        self.waits.push(sync.clone());
        Ok(())
    }
    fn finish(mut self) -> Result<SyncPoint, Error> {
        let sync =
            self.renderer
                .engine
                .draw(&self.framebuffer.image, &self.commands, &self.waits)?;
        for cache in &self.captured {
            cache.0.filled.set(true);
        }
        self.commands.clear();
        self.renderer.command_scratch = std::mem::take(&mut self.commands);
        Ok(sync)
    }
}
impl Drop for VulkanFrame<'_, '_> {
    fn drop(&mut self) {
        if !self.commands.is_empty() || self.commands.capacity() > 0 {
            self.commands.clear();
            self.renderer.command_scratch = std::mem::take(&mut self.commands);
        }
    }
}
impl VulkanFrame<'_, '_> {
    /// Use `filter` for texture quads recorded by `draw`, leaving later draws unchanged.
    ///
    /// # Errors
    /// Propagates the drawing error.
    pub fn draw_with_filter(
        &mut self,
        filter: TextureFilter,
        draw: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let start = self.commands.len();
        draw(self)?;
        for command in self.commands.iter_mut().skip(start) {
            if let ffi::Draw::Quad {
                filter: sampling, ..
            } = command
            {
                *sampling = filter;
            }
        }
        Ok(())
    }

    /// Clips quads recorded by `draw` to `region`, in frame coordinates, with circular corners
    /// of `radius` pixels, clamped to half its shorter side. Edge pixels blend by their
    /// coverage, so the clipped quads are not opaque at the corners. A quad already clipped
    /// keeps its clip.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for a negative or nonfinite radius, or propagates the
    /// drawing error.
    pub fn draw_with_rounded_clip(
        &mut self,
        region: Rectangle<i32, Physical>,
        radius: f32,
        draw: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let clip = self.rounded_mask(region, radius)?;
        let start = self.commands.len();
        draw(self)?;
        for command in self.commands.iter_mut().skip(start) {
            if let ffi::Draw::Quad { mask, .. } = command
                && mask.is_none()
            {
                *mask = Some(clip);
            }
        }
        Ok(())
    }

    /// Multiply the premultiplied colors of quads recorded by `draw` by `opacity`.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for nonfinite opacity or values outside `0..=1`,
    /// or propagates the drawing error. No opacity state persists between calls.
    #[expect(
        clippy::float_cmp,
        reason = "exact 1.0 check skips a no-op pass over all recorded quads"
    )]
    pub fn draw_with_opacity(
        &mut self,
        opacity: f32,
        draw: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
            return Err(Error::Invalid("opacity outside 0..=1"));
        }
        if opacity == 1.0 {
            return draw(self);
        }
        let start = self.commands.len();
        draw(self)?;
        for command in self.commands.iter_mut().skip(start) {
            if let ffi::Draw::Quad { color, .. } = command {
                for channel in color {
                    *channel *= opacity;
                }
            }
        }
        Ok(())
    }
    /// Blurs the already drawn backdrop inside `region`, in frame coordinates.
    ///
    /// The blur reads the target as it stands at this point in the frame's commands,
    /// inside `region` expanded by [`BlurSettings::reach`] and clipped to the target, and
    /// writes only inside `region`. The caller must make sure every pixel of that sample
    /// area holds its final pre-blur content here, normally by redrawing the whole sample
    /// area in this frame. Pixels the frame never draws keep their previous contents, so
    /// the rest of the target needs repainting only where it is damaged, unless
    /// [`VulkanRenderer::backdrop_needs_full_damage`] is true.
    ///
    /// The filter downsamples onto a grid aligned to target pixels, so a pixel's result
    /// depends only on the target around it, not on where `region` lies. The renderer
    /// keeps scratch images for each submission slot, grown to the largest sample area
    /// it has filtered.
    /// At most 64 backdrop regions are accepted per frame.
    ///
    /// # Errors
    /// Returns [`Error::CommandCapacity`] when the frame's backdrop or command budget is exhausted.
    pub fn blur_backdrop(
        &mut self,
        region: Rectangle<i32, Physical>,
        settings: BlurSettings,
    ) -> Result<(), Error> {
        self.push_blur(region, settings, None, None)
    }
    /// Blurs the already drawn backdrop inside `region` like [`Self::blur_backdrop`], and
    /// limits the filtered result to `region` with circular corners of `radius` pixels.
    /// Pixels outside the rounded shape keep the unfiltered backdrop; edge pixels blend by
    /// their coverage. The radius is clamped to half the shorter side of `region`, and the
    /// corners follow `region` even where it extends beyond the frame.
    ///
    /// The frame contract of [`Self::blur_backdrop`] applies: the sample area is `region`
    /// expanded by [`BlurSettings::reach`], and writes stay inside `region`.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for a negative or nonfinite radius, and
    /// [`Error::CommandCapacity`] like [`Self::blur_backdrop`].
    pub fn blur_rounded_backdrop(
        &mut self,
        region: Rectangle<i32, Physical>,
        radius: f32,
        settings: BlurSettings,
    ) -> Result<(), Error> {
        let mask = self.rounded_mask(region, radius)?;
        self.push_blur(region, settings, Some(mask), None)
    }
    /// Filters the backdrop inside `region` like [`Self::blur_rounded_backdrop`] with
    /// `radius` (zero for a rectangle), but writes the result into `cache` instead of the
    /// frame. Pixels outside the rounded shape become transparent and edge pixels keep
    /// their coverage as alpha, so drawing the cache over the unfiltered backdrop matches
    /// the in-place blur. The frame contract of [`Self::blur_backdrop`] applies, and the
    /// blur counts toward the same limit.
    ///
    /// The cache holds the part of `region` inside the frame. Quads recorded after this
    /// call in the same frame, and frames after it, see the new contents; earlier quads see
    /// the previous ones. A frame that cannot filter leaves the cache transparent.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for a negative or nonfinite radius, and
    /// [`Error::CommandCapacity`] like [`Self::blur_backdrop`].
    pub fn capture_backdrop(
        &mut self,
        region: Rectangle<i32, Physical>,
        radius: f32,
        settings: BlurSettings,
        cache: &BackdropCache,
    ) -> Result<(), Error> {
        let mask = if radius > 0.0 {
            Some(self.rounded_mask(region, radius)?)
        } else if radius == 0.0 {
            None
        } else {
            return Err(Error::Invalid("corner radius"));
        };
        let Some([_, _, width, height]) = self.scissor(region) else {
            return Ok(());
        };
        let reuse = cache
            .0
            .image
            .borrow()
            .as_ref()
            .filter(|image| image.width() == width && image.height() == height)
            .map(Rc::clone);
        let image = if let Some(image) = reuse {
            image
        } else {
            let image = self.renderer.engine.create_backdrop_image(width, height)?;
            cache.0.image.replace(Some(Rc::clone(&image)));
            cache.0.filled.set(false);
            image
        };
        self.push_blur(region, settings, mask, Some(image))?;
        if !self.captured.iter().any(|other| other.ptr_eq(cache)) {
            self.captured.push(cache.clone());
        }
        Ok(())
    }
    /// Draws `cache` stretched over the part of `region` inside the frame, with `alpha`,
    /// clipped to `damage` in frame coordinates. A cache that no submitted frame and no
    /// earlier capture in this frame filled draws nothing.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for alpha outside `0..=1`, and [`Error::CommandCapacity`]
    /// when the frame's command budget is exhausted.
    pub fn draw_backdrop_cache(
        &mut self,
        cache: &BackdropCache,
        region: Rectangle<i32, Physical>,
        alpha: f32,
        damage: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        if !cache.is_filled() && !self.captured.iter().any(|other| other.ptr_eq(cache)) {
            return Ok(());
        }
        let Some(image) = cache.0.image.borrow().clone() else {
            return Ok(());
        };
        let Some(dst) = region.intersection(Rectangle::from_size(self.size)) else {
            return Ok(());
        };
        let damage: Vec<_> = damage
            .iter()
            .map(|rect| Rectangle::new(rect.loc - dst.loc, rect.size))
            .collect();
        let texture = VulkanTexture {
            image,
            flipped: false,
        };
        let src =
            Rectangle::from_size((f64::from(texture.width()), f64::from(texture.height())).into());
        // The cache holds target pixels, so sampling it through the inverse of the frame's
        // transform puts every texel back where it was captured.
        let transform = self.transform.invert();
        self.render_texture_from_to(&texture, src, dst, &damage, &[], transform, alpha)
    }
    /// The rounded shape of `region` with `radius`, in target pixels.
    fn rounded_mask(
        &self,
        region: Rectangle<i32, Physical>,
        radius: f32,
    ) -> Result<ffi::RoundedMask, Error> {
        if !radius.is_finite() || radius < 0.0 {
            return Err(Error::Invalid("corner radius"));
        }
        let shape = self.transform.transform_rect_in(region, &self.size);
        #[expect(
            clippy::cast_precision_loss,
            reason = "frame coordinates are far below f32's exact integer range"
        )]
        let bounds = [
            shape.loc.x as f32,
            shape.loc.y as f32,
            shape.loc.x.saturating_add(shape.size.w) as f32,
            shape.loc.y.saturating_add(shape.size.h) as f32,
        ];
        Ok(ffi::RoundedMask { bounds, radius })
    }
    fn push_blur(
        &mut self,
        region: Rectangle<i32, Physical>,
        settings: BlurSettings,
        mask: Option<ffi::RoundedMask>,
        capture: Option<Rc<ffi::Image>>,
    ) -> Result<(), Error> {
        let Some(scissor) = self.scissor(region) else {
            return Ok(());
        };
        if self.blur_count >= blur::MAX_BLURS {
            return Err(Error::CommandCapacity);
        }
        self.reserve(1)?;
        self.blur_count += 1;
        self.commands.push(ffi::Draw::Blur {
            scissor,
            settings,
            mask,
            capture,
        });
        Ok(())
    }

    fn reserve(&mut self, count: usize) -> Result<(), Error> {
        if self.command_count.saturating_add(count) > MAX_COMMANDS {
            Err(Error::CommandCapacity)
        } else {
            self.command_count += count;
            Ok(())
        }
    }
    fn scissor(&self, rect: Rectangle<i32, Physical>) -> Option<[u32; 4]> {
        let clipped = rect.intersection(Rectangle::from_size(self.size))?;
        let transformed = self.transform.transform_rect_in(clipped, &self.size);
        Some([
            u32::try_from(transformed.loc.x).ok()?,
            u32::try_from(transformed.loc.y).ok()?,
            u32::try_from(transformed.size.w).ok()?,
            u32::try_from(transformed.size.h).ok()?,
        ])
    }
    /// Records a quad drawn into `damage`; `damage` and `opaque` are relative to `dst`.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors render_texture_from_to, which callers fill directly"
    )]
    fn quad(
        &mut self,
        texture: Option<&VulkanTexture>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
        src_transform: Transform,
        color: [f32; 4],
    ) -> Result<(), Error> {
        if dst.size.w <= 0 || dst.size.h <= 0 {
            return Ok(());
        }
        if ![src.loc.x, src.loc.y, src.size.w, src.size.h]
            .into_iter()
            .all(f64::is_finite)
            || src.size.w <= 0.0
            || src.size.h <= 0.0
        {
            return Err(Error::Invalid("invalid texture source rectangle"));
        }
        let target = self.transform.transform_size(self.size).to_f64();
        let mut vertices = [[0.0; 4]; 4];
        for (vertex, (x, y)) in
            vertices
                .iter_mut()
                .zip([(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)])
        {
            let pos = self.transform.transform_point_in(
                (
                    f64::from(dst.loc.x) + x * f64::from(dst.size.w),
                    f64::from(dst.loc.y) + y * f64::from(dst.size.h),
                )
                    .into(),
                &self.size.to_f64(),
            );
            let uv: smithay::utils::Point<f64, Buffer> = src_transform
                .invert()
                .transform_point_in((x, y).into(), &(1.0, 1.0).into());
            let (w, h, flipped) = texture.map_or((1.0, 1.0, false), |t| {
                (f64::from(t.width()), f64::from(t.height()), t.flipped)
            });
            let u = (src.loc.x + uv.x * src.size.w) / w;
            let mut v = (src.loc.y + uv.y * src.size.h) / h;
            if flipped {
                v = 1.0 - v;
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "bounded pixel coordinates are converted for Vulkan's f32 shader interface"
            )]
            {
                *vertex = [
                    (pos.x / target.w * 2.0 - 1.0) as f32,
                    (pos.y / target.h * 2.0 - 1.0) as f32,
                    u as f32,
                    v as f32,
                ];
            }
        }
        let filter = texture.map_or(self.renderer.upscale, |t| {
            if f64::from(dst.size.w) < src.size.w || f64::from(dst.size.h) < src.size.h {
                self.renderer.downscale
            } else {
                let _ = t;
                self.renderer.upscale
            }
        });
        let scissors = self.target_rects(dst, damage)?;
        if !scissors.is_empty() {
            let opaque = if texture.is_some() {
                self.target_rects(dst, opaque)?
            } else {
                ffi::RectList::new()
            };
            self.reserve(scissors.len())?;
            self.commands.push(ffi::Draw::Quad {
                image: texture.map(|texture| Rc::clone(&texture.image)),
                vertices,
                color,
                scissors,
                opaque,
                filter,
                mask: None,
            });
        }
        Ok(())
    }
    /// Converts `dst`-relative rectangles into target scissors, dropping empty ones.
    fn target_rects(
        &self,
        dst: Rectangle<i32, Physical>,
        rects: &[Rectangle<i32, Physical>],
    ) -> Result<ffi::RectList, Error> {
        let mut scissors = ffi::RectList::new();
        for rect in rects {
            let Some(local) = rect.intersection(Rectangle::from_size(dst.size)) else {
                continue;
            };
            let Some(x) = dst.loc.x.checked_add(local.loc.x) else {
                return Err(Error::Invalid("draw rectangle coordinate overflow"));
            };
            let Some(y) = dst.loc.y.checked_add(local.loc.y) else {
                return Err(Error::Invalid("draw rectangle coordinate overflow"));
            };
            if let Some(scissor) = self.scissor(Rectangle::new((x, y).into(), local.size)) {
                scissors.push(scissor);
                if scissors.len() > MAX_COMMANDS {
                    return Err(Error::CommandCapacity);
                }
            }
        }
        Ok(scissors)
    }
}
