//! Images and host buffers, with the memory that backs them.
use super::{
    barrier::color_range,
    device::Device,
    formats::{opaque_format, pixel_len, vk_format},
    wsi,
};
use crate::{Composition, Error};
use ash::vk;
use smithay::{
    backend::allocator::{Buffer as _, Fourcc, dmabuf::Dmabuf},
    utils::{Buffer, Rectangle, Size},
};
use std::{
    cell::{Cell, RefCell},
    io::{Seek as _, SeekFrom},
    os::{
        fd::{AsRawFd, IntoRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    rc::Rc,
};

/// How an imported DMA-BUF image retains its backing file descriptors.
pub(super) enum DmaRef {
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
    pub(super) fn matches(&self, other: &Dmabuf) -> bool {
        match self {
            Self::Strong(dma) => dma == other,
            Self::Cached { weak, .. } => weak == &other.weak(),
        }
    }
    pub(super) fn for_each_fd(
        &self,
        mut f: impl FnMut(i32) -> Result<(), Error>,
    ) -> Result<(), Error> {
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

pub(crate) struct Image {
    pub(super) device: Rc<Device>,
    pub(crate) raw: vk::Image,
    pub(crate) memory: vk::DeviceMemory,
    pub(crate) view: vk::ImageView,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: Fourcc,
    pub(crate) layout: Cell<vk::ImageLayout>,
    pub(super) dma: Option<DmaRef>,
    pub(crate) dma_identity: Option<(u64, u64)>,
    pub(crate) age: Cell<usize>,
    pub(crate) renderable: bool,
    /// A render target graphics composition can copy a backdrop out of: a transfer source.
    /// Compute composition reads every render target in place; see [`Image::readable_by`].
    pub(super) readable: bool,
    /// Effective Vulkan image usage flags (`TRANSFER_SRC`, `TRANSFER_DST`, `SAMPLED`, etc.).
    pub(crate) usage: vk::ImageUsageFlags,
    pub(crate) pixels: RefCell<Option<Vec<u8>>>,
    pub(crate) dirty: Cell<Option<Rectangle<i32, Buffer>>>,
    pub(crate) attachment: vk::ImageView,
    pub(super) swapchain: Option<Rc<wsi::Swapchain>>,
    /// Per lane, the timeline value of the latest submission that used this image. Only
    /// device-local images that no implicit DMA-BUF synchronization covers are tracked.
    pub(crate) uses: Cell<[u64; 2]>,
    /// Latest capture-queue timeline value that read this device-local image.
    pub(crate) capture_use: Cell<u64>,
    /// Lazily allocated persistent graphics sampler descriptor sets `[Linear, Nearest]` from
    /// `device.sampler_pool`, freed in `Image::drop` once all referencing flights have completed.
    pub(crate) sampler_sets: Cell<[vk::DescriptorSet; 2]>,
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
    pub(crate) fn width(&self) -> u32 {
        self.width
    }
    pub(crate) fn height(&self) -> u32 {
        self.height
    }
    pub(crate) fn format(&self) -> Fourcc {
        self.format
    }
    pub(crate) fn can_transfer_src(&self) -> bool {
        self.usage.contains(vk::ImageUsageFlags::TRANSFER_SRC)
    }
    pub(crate) fn can_transfer_dst(&self) -> bool {
        self.usage.contains(vk::ImageUsageFlags::TRANSFER_DST)
    }
    pub(crate) fn can_sample(&self) -> bool {
        self.usage.contains(vk::ImageUsageFlags::SAMPLED)
    }
    pub(crate) fn aliases(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
            || self
                .dma_identity
                .is_some_and(|identity| Some(identity) == other.dma_identity)
    }
    pub(crate) fn age(&self) -> usize {
        self.age.get()
    }
    /// Whether the backdrop blur can read this render target in place under `composition`.
    pub(super) fn readable_by(&self, composition: Composition) -> bool {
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

pub(crate) struct HostBuffer {
    pub(super) device: Rc<Device>,
    pub(crate) raw: vk::Buffer,
    memory: vk::DeviceMemory,
    pub(crate) len: usize,
    /// Persistently mapped pointer for readback buffers (`HOST_VISIBLE | HOST_COHERENT`),
    /// avoiding per-frame `vkMapMemory`/`vkUnmapMemory` syscalls.
    mapped: Option<std::ptr::NonNull<u8>>,
}
impl HostBuffer {
    pub(crate) fn mapped_ptr(&self) -> Option<(*const u8, usize)> {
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
fn dimensions(device: &Device, size: Size<i32, Buffer>) -> Result<(u32, u32), Error> {
    let width = u32::try_from(size.w).map_err(|_| Error::Invalid("negative width"))?;
    let height = u32::try_from(size.h).map_err(|_| Error::Invalid("negative height"))?;
    if width == 0 || height == 0 || width > device.max_dimension || height > device.max_dimension {
        return Err(Error::Invalid("image dimensions outside device limits"));
    }
    pixel_len(width, height)?;
    Ok((width, height))
}
pub(super) fn memory_type(
    device: &Device,
    bits: u32,
    flags: vk::MemoryPropertyFlags,
) -> Result<u32, Error> {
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
    reason = "RAII image ownership stays visible through external-memory binding and view creation"
)]
pub(super) fn create_image(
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
pub(super) enum Role {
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
pub(super) fn target_usage(composition: Composition) -> vk::ImageUsageFlags {
    match composition {
        Composition::Graphics => vk::ImageUsageFlags::COLOR_ATTACHMENT,
        Composition::Compute => vk::ImageUsageFlags::STORAGE,
        Composition::Adaptive => {
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::STORAGE
        }
    }
}
/// Image layout of a render target while a lane recording `composition` writes it.
pub(super) fn target_layout(composition: Composition) -> vk::ImageLayout {
    match composition {
        Composition::Graphics | Composition::Adaptive => vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        Composition::Compute => vk::ImageLayout::GENERAL,
    }
}
pub(super) fn host_buffer(device: &Rc<Device>, len: usize) -> Result<HostBuffer, Error> {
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
pub(super) fn host_readback_buffer(device: &Rc<Device>, len: usize) -> Result<HostBuffer, Error> {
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
pub(super) fn write_host_rows(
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
pub(crate) fn with_host_bytes<R>(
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
pub(super) fn read_host(buffer: &HostBuffer) -> Result<Vec<u8>, Error> {
    with_host_bytes(buffer, buffer.len, <[u8]>::to_vec)
}
pub(super) fn read_host_pixel(buffer: &HostBuffer) -> Result<[u8; 4], Error> {
    if buffer.len < 4 {
        return Err(Error::Invalid("pixel probe buffer smaller than one pixel"));
    }
    with_host_bytes(buffer, 4, |slice| [slice[0], slice[1], slice[2], slice[3]])
}
