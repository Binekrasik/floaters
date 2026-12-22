//! In-place backdrop blur. Each `Draw::Blur` splits the frame's draws into segments.
//! At a boundary the blur reads the sample area (the region expanded by
//! [`crate::BlurSettings::reach`], clipped to the canvas) as the earlier segments left it,
//! filters it in scratch images sized to that area, and writes only inside the region.
//!
//! The filter is a chain of compute dispatches: box downsampling by two per level onto
//! grids aligned to absolute canvas pixels (or one copy when the plan's factor is 1), a
//! horizontal and a vertical Gaussian on the last grid, and a bilinear upsample that
//! applies the color adjustment and the rounded mask. Aligning the grids to the canvas
//! makes every output pixel a function of the canvas alone, so a region that moves by one
//! pixel shows the same filtered pixels where it overlaps its old position.
//!
//! Under compute composition the canvas is the target, a storage image in `GENERAL`
//! layout, which the first and last dispatches read and write directly. Under graphics
//! composition the sample area is copied out of the target first, and the last dispatch
//! writes a premultiplied RGBA8 result that a quad draws at the start of the next segment. A
//! graphics target that cannot be a transfer source is drawn through a full-size scene
//! image instead, which the frame then copies over the whole target.
//!
//! A blur with a capture image writes its result there instead of the canvas, premultiplied
//! by the mask's coverage like the graphics result, so quads in this frame or later ones can
//! draw it. A lane without blur pipelines clears its captures to transparent.
//!
//! Each flight owns its scratch images, grows them on demand and keeps them for reuse.
use super::{
    Composition, Draw, Engine, Error, RoundedMask,
    barrier::{barrier, color_layers},
    device::Device,
    flight::Flight,
    image::{Image, Role, create_image, memory_type, target_layout},
    pipelines::shader,
};
use ash::vk;
use smithay::backend::{allocator::Fourcc, renderer::TextureFilter};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

/// Descriptor sets one backdrop allocates at most: four downsampling levels for the
/// largest factor of 16, two Gaussian axes and the upsample.
pub(super) const SETS_PER_BLUR: u32 = 7;
/// Workgroup edge length of the downsampling and upsampling shaders.
const GROUP: u32 = 8;
/// Largest push-constant block among the blur shaders, `blur_up.glsl`'s 84 bytes, rounded up.
const PUSH_BYTES: u32 = 96;
/// Low-resolution images keep 16-bit channels so repeated filtering does not band.
const LOW_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
/// Size-compatible with every target format, so a copy moves target texels bit for bit;
/// also the format of the graphics result, which an 8-bit target receives anyway.
const COPY_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

/// Compute pipelines sharing one layout: binding 0 is the input storage image, binding 1
/// the output. Compute devices downsample from and upsample into the target; graphics
/// devices downsample from an RGBA8 copy and upsample into an RGBA8 result image.
/// `down_low` downsamples one low-resolution level into the next.
pub(super) struct Pipelines {
    device: Rc<Device>,
    descriptor: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    down: vk::Pipeline,
    down_low: vk::Pipeline,
    gauss: vk::Pipeline,
    up: vk::Pipeline,
    /// Compute devices: the graphics upsample, which writes captures. Null on graphics
    /// devices, whose `up` already does.
    capture: vk::Pipeline,
}
impl Drop for Pipelines {
    fn drop(&mut self) {
        for pipeline in [self.down, self.down_low, self.gauss, self.up, self.capture] {
            // SAFETY: Engine drops flights before pipelines; null handles are permitted.
            unsafe { self.device.raw.destroy_pipeline(pipeline, None) };
        }
        // SAFETY: The pipelines using this layout are destroyed; null handles are permitted.
        unsafe { self.device.raw.destroy_pipeline_layout(self.layout, None) };
        // SAFETY: Its pipeline layout and all descriptor pools are destroyed.
        unsafe {
            self.device
                .raw
                .destroy_descriptor_set_layout(self.descriptor, None);
        };
    }
}
impl Pipelines {
    /// Creates the filter for flights recording `composition`.
    pub(super) fn new(device: &Rc<Device>, composition: Composition) -> Result<Self, Error> {
        let mut pipelines = Self {
            device: Rc::clone(device),
            descriptor: vk::DescriptorSetLayout::null(),
            layout: vk::PipelineLayout::null(),
            down: vk::Pipeline::null(),
            down_low: vk::Pipeline::null(),
            gauss: vk::Pipeline::null(),
            up: vk::Pipeline::null(),
            capture: vk::Pipeline::null(),
        };
        let stage = vk::ShaderStageFlags::COMPUTE;
        let bindings = [0, 1].map(|index| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(index)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)
                .stage_flags(stage)
        });
        // SAFETY: The bindings declare no immutable samplers.
        pipelines.descriptor = unsafe {
            device.raw.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )
        }?;
        let layouts = [pipelines.descriptor];
        let constants = [vk::PushConstantRange::default()
            .stage_flags(stage)
            .size(PUSH_BYTES)];
        // SAFETY: The descriptor layout is live and 96 bytes is within the guaranteed 128-byte limit.
        pipelines.layout = unsafe {
            device.raw.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&constants),
                None,
            )
        }?;
        let (down, up): (&[u8], &[u8]) = match composition {
            Composition::Compute => (
                include_bytes!("../../shaders/spirv/blur_down_target.comp.spv"),
                include_bytes!("../../shaders/spirv/blur_up_target.comp.spv"),
            ),
            Composition::Graphics | Composition::Adaptive => (
                include_bytes!("../../shaders/spirv/blur_down_copy.comp.spv"),
                include_bytes!("../../shaders/spirv/blur_up_copy.comp.spv"),
            ),
        };
        pipelines.down = compute_pipeline(device, pipelines.layout, down)?;
        pipelines.down_low = compute_pipeline(
            device,
            pipelines.layout,
            include_bytes!("../../shaders/spirv/blur_down_low.comp.spv"),
        )?;
        pipelines.gauss = compute_pipeline(
            device,
            pipelines.layout,
            include_bytes!("../../shaders/spirv/blur_gauss.comp.spv"),
        )?;
        pipelines.up = compute_pipeline(device, pipelines.layout, up)?;
        if composition == Composition::Compute {
            pipelines.capture = compute_pipeline(
                device,
                pipelines.layout,
                include_bytes!("../../shaders/spirv/blur_up_copy.comp.spv"),
            )?;
        }
        Ok(pipelines)
    }

    /// The upsample that writes a premultiplied RGBA8 capture.
    fn capture(&self) -> vk::Pipeline {
        if self.capture == vk::Pipeline::null() {
            self.up
        } else {
            self.capture
        }
    }
}

/// Creates a compute pipeline from checked-in SPIR-V; target variants need format-less
/// storage access, which compute composition enables.
fn compute_pipeline(
    device: &Rc<Device>,
    layout: vk::PipelineLayout,
    code: &[u8],
) -> Result<vk::Pipeline, Error> {
    let module = shader(device, code)?;
    let info = [vk::ComputePipelineCreateInfo::default()
        .stage(
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module.raw)
                .name(c"main"),
        )
        .layout(layout)];
    // SAFETY: The shader interface matches the layout; the variant matches the device's features.
    let created = unsafe {
        device
            .raw
            .create_compute_pipelines(vk::PipelineCache::null(), &info, None)
    };
    match created {
        Ok(created) => created
            .into_iter()
            .next()
            .ok_or(Error::Invalid("no compute pipeline")),
        Err((partial, error)) => {
            for pipeline in partial {
                // SAFETY: Partially constructed pipelines have never been submitted.
                unsafe { device.raw.destroy_pipeline(pipeline, None) };
            }
            Err(error.into())
        }
    }
}

/// One flight's reusable blur images. Images only grow, and a replaced image stays in
/// the flight's retained images until its submission completes.
#[derive(Default)]
pub(super) struct Scratch {
    /// Graphics composition: RGBA8 copy of the sample area at full resolution.
    source: Option<Rc<Image>>,
    /// Downsampled levels and Gaussian passes alternate between both.
    low: [Option<Rc<Image>>; 2],
    /// Graphics composition: the region's premultiplied RGBA8 result.
    result: Option<Rc<Image>>,
    /// Graphics composition with an unreadable target: the frame's scene.
    scene: Option<Rc<Image>>,
}
impl Scratch {
    /// Recorded transitions only happen if the submission runs, and every earlier
    /// submission of this flight has completed, so each frame starts from `UNDEFINED`.
    fn forget_layouts(&self) {
        for image in [
            &self.source,
            &self.low[0],
            &self.low[1],
            &self.result,
            &self.scene,
        ]
        .into_iter()
        .flatten()
        {
            image.layout.set(vk::ImageLayout::UNDEFINED);
        }
    }
}

/// A sample area or region `[x0, y0, x1, y1)` in canvas pixels.
type Bounds = [u32; 4];

/// What one downsampling level reads.
struct Level {
    /// Storage view of the source, in `GENERAL` layout.
    view: vk::ImageView,
    /// Grid position of the source's texel (0, 0).
    offset: [u32; 2],
    /// Texels `[x0, y0, x1, y1)` the level may read, in grid units.
    bounds: Bounds,
    pipeline: vk::Pipeline,
    /// Swaps red and blue, for a copy of a BGRA target.
    swap: bool,
}

/// One `Draw::Blur` resolved against its canvas.
#[derive(Clone, Copy)]
struct Backdrop<'a> {
    /// The region as `[x, y, w, h]`, clipped to the canvas.
    scissor: [u32; 4],
    region: Bounds,
    /// The region expanded by the filter's reach, clipped to the canvas.
    area: Bounds,
    plan: crate::blur::Plan,
    /// First low texel of the area in grid units of `plan.factor` canvas pixels.
    low_origin: [u32; 2],
    /// Low texels covering the area.
    low_size: [u32; 2],
    settings: crate::BlurSettings,
    mask: Option<RoundedMask>,
    /// Receives the result instead of the canvas.
    capture: Option<&'a Rc<Image>>,
}

impl Engine {
    /// Records `prefix`, then `draws`, into `target`, which is in its composition layout.
    pub(super) fn record_scene(
        &self,
        flight: &mut Flight,
        target: &Image,
        prefix: &[Draw],
        draws: &[Draw],
    ) -> Result<(), Error> {
        let layout = target_layout(flight.composition);
        barrier(flight, target, layout, layout, false, false);
        match flight.composition {
            Composition::Graphics | Composition::Adaptive => {
                self.record_rendering(flight, target, prefix, draws)
            }
            Composition::Compute => {
                if !prefix.is_empty() {
                    self.record_composition(flight, target, prefix)?;
                    barrier(flight, target, layout, layout, false, false);
                }
                self.record_composition(flight, target, draws)
            }
        }
    }

    /// Records `draws` into `target` with every `Draw::Blur` applied in place where it
    /// appears. Requires the blur pipelines.
    pub(super) fn record_blurred_scene(
        &self,
        flight: &mut Flight,
        target: &Rc<Image>,
        draws: &[Draw],
    ) -> Result<(), Error> {
        let pipelines = self
            .pipelines
            .blur(flight.lane)
            .ok_or(Error::Unsupported("backdrop blur needs compute shaders"))?;
        flight.blur.forget_layouts();
        let writable = target_layout(flight.composition);
        let full = [0, 0, target.width, target.height];
        let mut prefix = Vec::new();
        let canvas = if target.readable_by(flight.composition) {
            Rc::clone(target)
        } else {
            let scene = ensure_scene(flight, target)?;
            transition(flight, &scene, writable);
            // The scene starts undefined; clearing it with the first segment lets the
            // rasterizer handle the clear with the scene.
            prefix.push(Draw::Clear {
                color: [0.0, 0.0, 0.0, 1.0],
                scissor: full,
            });
            scene
        };
        let mut start = 0;
        for (index, draw) in draws.iter().enumerate() {
            let Draw::Blur {
                scissor,
                settings,
                mask,
                capture,
            } = draw
            else {
                continue;
            };
            self.record_scene(flight, &canvas, &prefix, &draws[start..index])?;
            prefix.clear();
            let area = bounds(*scissor, settings.reach(), &canvas);
            let plan = settings.plan();
            let (low_origin, low_size) = level(area, plan.factor);
            let backdrop = Backdrop {
                scissor: *scissor,
                region: bounds(*scissor, 0, &canvas),
                area,
                plan,
                low_origin,
                low_size,
                settings: *settings,
                mask: *mask,
                capture: capture.as_ref(),
            };
            prefix.extend(self.record_blur(flight, pipelines, &canvas, &backdrop)?);
            start = index + 1;
        }
        self.record_scene(flight, &canvas, &prefix, &draws[start..])?;
        if !Rc::ptr_eq(&canvas, target) {
            transition(flight, &canvas, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            self.record_scene(flight, target, &[], &[quad(&canvas, full, target, true)])?;
        }
        Ok(())
    }

    /// Filters the sample area of `backdrop` in `canvas` and writes the region, or the
    /// capture. Under graphics composition without a capture, returns the quad that draws
    /// the result.
    fn record_blur(
        &self,
        flight: &mut Flight,
        pipelines: &Pipelines,
        canvas: &Rc<Image>,
        backdrop: &Backdrop<'_>,
    ) -> Result<Option<Draw>, Error> {
        // Orders the segments' writes to the canvas, and the previous backdrop's use of
        // the scratch images, before this backdrop.
        memory_barrier(
            flight,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::MEMORY_WRITE,
            vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
        );
        let low = self.record_filter(flight, pipelines, canvas, backdrop)?;
        self.record_upsample(flight, pipelines, canvas, backdrop, &low)
    }

    /// Downsamples the sample area and runs both Gaussian axes; returns the low image
    /// holding the result.
    fn record_filter(
        &self,
        flight: &mut Flight,
        pipelines: &Pipelines,
        canvas: &Image,
        backdrop: &Backdrop<'_>,
    ) -> Result<Rc<Image>, Error> {
        let Backdrop { plan, low_size, .. } = *backdrop;
        let [filtered, spare] = self.record_downsample(flight, pipelines, canvas, backdrop)?;
        let falloff = 1.0 / (2.0 * plan.deviation * plan.deviation);
        // A workgroup filters 64 texels of one row or column.
        let passes = [
            (
                [1, 0],
                &filtered,
                &spare,
                [low_size[0].div_ceil(64), low_size[1]],
            ),
            (
                [0, 1],
                &spare,
                &filtered,
                [low_size[1].div_ceil(64), low_size[0]],
            ),
        ];
        for (axis, input, output, groups) in passes {
            let push = Push::default()
                .ints(&low_size)
                .ints(&axis)
                .ints(&[plan.radius])
                .floats(&[falloff, plan.weight(0)])
                .finish()?;
            let (gauss, input, output) = (pipelines.gauss, input.view, output.view);
            self.dispatch(flight, pipelines, gauss, input, output, &push, groups)?;
            compute_barrier(flight);
        }
        Ok(filtered)
    }

    /// Downsamples the sample area by two per level, or copies it once for a factor of 1.
    /// Returns the image holding the last level, then the other low image.
    fn record_downsample(
        &self,
        flight: &mut Flight,
        pipelines: &Pipelines,
        canvas: &Image,
        backdrop: &Backdrop<'_>,
    ) -> Result<[Rc<Image>; 2], Error> {
        let Backdrop { area, plan, .. } = *backdrop;
        let mut source = match flight.composition {
            Composition::Compute => Level {
                view: canvas.attachment,
                offset: [0, 0],
                bounds: area,
                pipeline: pipelines.down,
                swap: false,
            },
            Composition::Graphics | Composition::Adaptive => {
                let copy = ensure(
                    &mut flight.blur.source,
                    &mut flight.images,
                    &self.device,
                    COPY_FORMAT,
                    [area[2] - area[0], area[3] - area[1]],
                    vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_DST,
                )?;
                self.copy_area(flight, canvas, &copy, area)?;
                Level {
                    view: copy.view,
                    offset: [area[0], area[1]],
                    bounds: area,
                    pipeline: pipelines.down,
                    swap: matches!(canvas.format, Fourcc::Argb8888 | Fourcc::Xrgb8888),
                }
            }
        };
        let step = plan.factor.min(2);
        // The first level has the most texels, so both images can hold any level.
        let (_, size) = level(area, step);
        let usage = vk::ImageUsageFlags::STORAGE;
        let [first, second] = &mut flight.blur.low;
        let first = ensure(
            first,
            &mut flight.images,
            &self.device,
            LOW_FORMAT,
            size,
            usage,
        )?;
        let second = ensure(
            second,
            &mut flight.images,
            &self.device,
            LOW_FORMAT,
            size,
            usage,
        )?;
        transition(flight, &first, vk::ImageLayout::GENERAL);
        transition(flight, &second, vk::ImageLayout::GENERAL);
        let mut images = [first, second];
        let mut factor = step;
        loop {
            let (origin, size) = level(area, factor);
            let push = Push::default()
                .ints(&source.bounds)
                .ints(&[origin[0] * step, origin[1] * step])
                .ints(&source.offset)
                .ints(&size)
                .ints(&[step, u32::from(source.swap)])
                .finish()?;
            let groups = size.map(|texels| texels.div_ceil(GROUP));
            let output = images[0].view;
            self.dispatch(
                flight,
                pipelines,
                source.pipeline,
                source.view,
                output,
                &push,
                groups,
            )?;
            compute_barrier(flight);
            if factor >= plan.factor {
                break;
            }
            source = Level {
                view: output,
                offset: origin,
                bounds: [
                    origin[0],
                    origin[1],
                    origin[0] + size[0],
                    origin[1] + size[1],
                ],
                pipeline: pipelines.down_low,
                swap: false,
            };
            images.swap(0, 1);
            factor *= 2;
        }
        Ok(images)
    }

    /// Upsamples `low` over the region, adjusting color and applying the mask. Writes a
    /// capture when the backdrop has one. Otherwise writes the canvas directly under compute
    /// composition; under graphics composition, writes the result image and returns the
    /// quad that draws it.
    fn record_upsample(
        &self,
        flight: &mut Flight,
        pipelines: &Pipelines,
        canvas: &Image,
        backdrop: &Backdrop<'_>,
        low: &Image,
    ) -> Result<Option<Draw>, Error> {
        let Backdrop {
            scissor,
            region,
            plan,
            low_origin,
            low_size,
            settings,
            mask,
            capture,
            ..
        } = *backdrop;
        let size = [region[2] - region[0], region[3] - region[1]];
        let (output, offset, result, up) = match (capture, flight.composition) {
            (Some(capture), _) => {
                if capture.width < size[0] || capture.height < size[1] {
                    return Err(Error::Invalid(
                        "backdrop capture is smaller than its region",
                    ));
                }
                if !flight.images.iter().any(|image| Rc::ptr_eq(image, capture)) {
                    flight.images.push(Rc::clone(capture));
                }
                transition(flight, capture, vk::ImageLayout::GENERAL);
                let offset = [region[0], region[1]];
                (capture.view, offset, None, pipelines.capture())
            }
            (None, Composition::Compute) => (canvas.attachment, [0, 0], None, pipelines.up),
            (None, Composition::Graphics | Composition::Adaptive) => {
                let result = ensure(
                    &mut flight.blur.result,
                    &mut flight.images,
                    &self.device,
                    COPY_FORMAT,
                    size,
                    vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::SAMPLED,
                )?;
                transition(flight, &result, vk::ImageLayout::GENERAL);
                (
                    result.view,
                    [region[0], region[1]],
                    Some(result),
                    pipelines.up,
                )
            }
        };
        let bias = settings.color_bias;
        let push = Push::default()
            .ints(&region)
            .floats(&mask.map_or([0.0; 4], |mask| mask.bounds))
            .floats(&[
                bias[0],
                bias[1],
                bias[2],
                mask.map_or(-1.0, |mask| mask.radius),
            ])
            .ints(&low_origin)
            .ints(&low_size)
            .ints(&offset)
            .ints(&[plan.factor])
            .floats(&[settings.saturation, settings.contrast])
            .finish()?;
        let groups = size.map(|pixels| pixels.div_ceil(GROUP));
        self.dispatch(flight, pipelines, up, low.view, output, &push, groups)?;
        if let Some(capture) = capture {
            transition(flight, capture, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        }
        Ok(result.map(|result| {
            transition(flight, &result, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            quad(&result, scissor, canvas, false)
        }))
    }

    /// Copies `area` of a graphics `canvas` to the origin of `source`, leaving `source`
    /// in `GENERAL` layout and `canvas` back in `COLOR_ATTACHMENT_OPTIMAL`.
    fn copy_area(
        &self,
        flight: &Flight,
        canvas: &Image,
        source: &Image,
        area: Bounds,
    ) -> Result<(), Error> {
        let attachment = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
        let read = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
        barrier(flight, canvas, attachment, read, false, false);
        transition(flight, source, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let region = [vk::ImageCopy::default()
            .src_subresource(color_layers())
            .src_offset(vk::Offset3D {
                x: i32::try_from(area[0]).map_err(|_| Error::Invalid("blur area x"))?,
                y: i32::try_from(area[1]).map_err(|_| Error::Invalid("blur area y"))?,
                z: 0,
            })
            .dst_subresource(color_layers())
            .extent(vk::Extent3D {
                width: area[2] - area[0],
                height: area[3] - area[1],
                depth: 1,
            })];
        // SAFETY: Both images are retained, in the named layouts, and the area lies inside
        // both; their 32-bit formats are size-compatible.
        unsafe {
            self.device.raw.cmd_copy_image(
                flight.command,
                canvas.raw,
                read,
                source.raw,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
        };
        barrier(flight, canvas, read, attachment, false, false);
        transition(flight, source, vk::ImageLayout::GENERAL);
        Ok(())
    }

    /// Records one blur dispatch of `groups` workgroups, reading `input` and writing
    /// `output`, both storage views in `GENERAL` layout.
    #[expect(
        clippy::too_many_arguments,
        reason = "each dispatch names its pipeline, both images and its payload"
    )]
    fn dispatch(
        &self,
        flight: &Flight,
        pipelines: &Pipelines,
        pipeline: vk::Pipeline,
        input: vk::ImageView,
        output: vk::ImageView,
        push: &[u8],
        groups: [u32; 2],
    ) -> Result<(), Error> {
        flight.descriptors_used.set(true);
        let layouts = [pipelines.descriptor];
        // SAFETY: Descriptor pool and layout remain alive through this flight.
        let set = unsafe {
            self.device.raw.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(flight.descriptors)
                    .set_layouts(&layouts),
            )
        }?
        .into_iter()
        .next()
        .ok_or(Error::Invalid("no descriptor set"))?;
        let images = [input, output].map(|view| {
            [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)]
        });
        let writes = [0, 1].map(|binding| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(u32::try_from(binding).expect("two bindings"))
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&images[binding])
        });
        // SAFETY: The new set is not pending, and both views outlive the submission.
        unsafe { self.device.raw.update_descriptor_sets(&writes, &[]) };
        // SAFETY: The pipeline was created on this device and the command buffer is recording.
        unsafe {
            self.device.raw.cmd_bind_pipeline(
                flight.command,
                vk::PipelineBindPoint::COMPUTE,
                pipeline,
            );
        };
        // SAFETY: Set zero matches the shared blur layout of the bound pipeline.
        unsafe {
            self.device.raw.cmd_bind_descriptor_sets(
                flight.command,
                vk::PipelineBindPoint::COMPUTE,
                pipelines.layout,
                0,
                &[set],
                &[],
            );
        };
        // SAFETY: The payload fits the layout's push range and matches the shader's block.
        unsafe {
            self.device.raw.cmd_push_constants(
                flight.command,
                pipelines.layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                push,
            );
        };
        // SAFETY: Shaders bound-check every invocation against the pushed sizes.
        unsafe {
            self.device
                .raw
                .cmd_dispatch(flight.command, groups[0], groups[1], 1);
        };
        Ok(())
    }
}

/// Push-constant bytes in the order a shader's block declares them; every member is a
/// 32-bit scalar or a vector of them, laid out without padding.
#[derive(Default)]
struct Push {
    bytes: Vec<u8>,
    overflow: bool,
}
impl Push {
    /// Appends shader `int`s; a value above `i32::MAX` makes [`Self::finish`] fail.
    fn ints(mut self, values: &[u32]) -> Self {
        for value in values {
            let value = i32::try_from(*value).unwrap_or_else(|_| {
                self.overflow = true;
                0
            });
            self.bytes.extend_from_slice(&value.to_ne_bytes());
        }
        self
    }
    fn floats(mut self, values: &[f32]) -> Self {
        for value in values {
            self.bytes.extend_from_slice(&value.to_ne_bytes());
        }
        self
    }
    fn finish(self) -> Result<Vec<u8>, Error> {
        if self.overflow || self.bytes.len() > PUSH_BYTES as usize {
            return Err(Error::Invalid("blur push constants"));
        }
        Ok(self.bytes)
    }
}

/// Origin and size, in grid units of `factor` canvas pixels, of the texels whose blocks
/// cover `area`.
fn level(area: Bounds, factor: u32) -> ([u32; 2], [u32; 2]) {
    let origin = [area[0] / factor, area[1] / factor];
    (
        origin,
        [
            area[2].div_ceil(factor) - origin[0],
            area[3].div_ceil(factor) - origin[1],
        ],
    )
}

/// `scissor` `[x, y, w, h]` expanded by `margin` on every side and clipped to `canvas`.
fn bounds([x, y, w, h]: [u32; 4], margin: u32, canvas: &Image) -> Bounds {
    [
        x.saturating_sub(margin),
        y.saturating_sub(margin),
        x.saturating_add(w).saturating_add(margin).min(canvas.width),
        y.saturating_add(h)
            .saturating_add(margin)
            .min(canvas.height),
    ]
}

/// Transitions a scratch image from its tracked layout.
fn transition(flight: &Flight, image: &Image, layout: vk::ImageLayout) {
    let old = image.layout.get();
    if old != layout {
        barrier(flight, image, old, layout, false, false);
        image.layout.set(layout);
    }
}

fn memory_barrier(
    flight: &Flight,
    source: vk::PipelineStageFlags,
    destination: vk::PipelineStageFlags,
    written: vk::AccessFlags,
    accessed: vk::AccessFlags,
) {
    let barrier = [vk::MemoryBarrier::default()
        .src_access_mask(written)
        .dst_access_mask(accessed)];
    // SAFETY: The command buffer is recording outside a render pass.
    unsafe {
        flight.device.raw.cmd_pipeline_barrier(
            flight.command,
            source,
            destination,
            vk::DependencyFlags::empty(),
            &barrier,
            &[],
            &[],
        );
    };
}

/// Makes one blur dispatch's storage writes visible to the next and orders its reads
/// before the next one's writes.
fn compute_barrier(flight: &Flight) {
    memory_barrier(
        flight,
        vk::PipelineStageFlags::COMPUTE_SHADER,
        vk::PipelineStageFlags::COMPUTE_SHADER,
        vk::AccessFlags::SHADER_WRITE,
        vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
    );
}

/// A quad drawing the top-left `[w, h]` of `image` 1:1 over `scissor` `[x, y, w, h]` of
/// `canvas`, with premultiplied blending; `opaque` marks it as replacing the canvas.
fn quad(image: &Rc<Image>, scissor: [u32; 4], canvas: &Image, opaque: bool) -> Draw {
    let [left, top, width, height] = scissor;
    let ndc = |value: u32, extent: u32| ratio(value, extent) * 2.0 - 1.0;
    let (x0, y0) = (ndc(left, canvas.width), ndc(top, canvas.height));
    let (x1, y1) = (
        ndc(left + width, canvas.width),
        ndc(top + height, canvas.height),
    );
    let (u, v) = (ratio(width, image.width), ratio(height, image.height));
    Draw::Quad {
        image: Some(Rc::clone(image)),
        vertices: [
            [x0, y0, 0.0, 0.0],
            [x1, y0, u, 0.0],
            [x0, y1, 0.0, v],
            [x1, y1, u, v],
        ],
        color: [1.0; 4],
        scissors: {
            let mut list = super::RectList::new();
            list.push(scissor);
            list
        },
        opaque: {
            let mut list = super::RectList::new();
            if opaque {
                list.push(scissor);
            }
            list
        },
        filter: TextureFilter::Nearest,
        mask: None,
    }
}

/// `value / extent` for pixel coordinates within a Vulkan image.
fn ratio(value: u32, extent: u32) -> f32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "image coordinates are far below f32's exact integer range"
    )]
    let ratio = (f64::from(value) / f64::from(extent.max(1))) as f32;
    ratio
}

/// Returns the image in `slot`, replacing it with one of at least `size` texels when it
/// is smaller. A replaced image moves to `retained`, which outlives the submission.
fn ensure(
    slot: &mut Option<Rc<Image>>,
    retained: &mut Vec<Rc<Image>>,
    device: &Rc<Device>,
    format: vk::Format,
    size: [u32; 2],
    usage: vk::ImageUsageFlags,
) -> Result<Rc<Image>, Error> {
    if let Some(image) = slot.as_ref()
        && image.width >= size[0]
        && image.height >= size[1]
    {
        return Ok(Rc::clone(image));
    }
    let (width, height) = slot.as_ref().map_or((size[0], size[1]), |image| {
        (image.width.max(size[0]), image.height.max(size[1]))
    });
    let image = create_scratch(device, format, width.max(1), height.max(1), usage, false)?;
    retained.extend(slot.replace(Rc::clone(&image)));
    Ok(image)
}

/// The flight's scene image for a round trip: same size and format as `target`.
fn ensure_scene(flight: &mut Flight, target: &Image) -> Result<Rc<Image>, Error> {
    if let Some(scene) = flight.blur.scene.as_ref()
        && scene.width == target.width
        && scene.height == target.height
        && scene.format == target.format
    {
        return Ok(Rc::clone(scene));
    }
    let size = (
        i32::try_from(target.width).map_err(|_| Error::Invalid("scene width"))?,
        i32::try_from(target.height).map_err(|_| Error::Invalid("scene height"))?,
    );
    let scene = create_image(
        &flight.device,
        target.format,
        size.into(),
        None,
        Role::Target,
        None,
    )?;
    flight
        .images
        .extend(flight.blur.scene.replace(Rc::clone(&scene)));
    Ok(scene)
}

/// Allocates a device-local scratch image with one view. It reports the nominal fourcc
/// `Abgr8888`; nothing outside this module reads the format of a scratch image.
/// A premultiplied RGBA8 capture image, shared by every lane of the device.
pub(super) fn create_capture(
    device: &Rc<Device>,
    width: u32,
    height: u32,
) -> Result<Rc<Image>, Error> {
    let usage = vk::ImageUsageFlags::STORAGE
        | vk::ImageUsageFlags::SAMPLED
        | vk::ImageUsageFlags::TRANSFER_DST;
    create_scratch(
        device,
        COPY_FORMAT,
        width.max(1),
        height.max(1),
        usage,
        true,
    )
}

/// Clears the captures of `draws` to transparent, for a lane that cannot filter them.
pub(super) fn clear_captures(flight: &mut Flight, draws: &[Draw]) {
    for draw in draws {
        let Draw::Blur {
            capture: Some(capture),
            ..
        } = draw
        else {
            continue;
        };
        if !flight.images.iter().any(|image| Rc::ptr_eq(image, capture)) {
            flight.images.push(Rc::clone(capture));
        }
        let destination = vk::ImageLayout::TRANSFER_DST_OPTIMAL;
        transition(flight, capture, destination);
        let clear = vk::ClearColorValue { float32: [0.0; 4] };
        // SAFETY: The capture is retained by this flight, in TRANSFER_DST_OPTIMAL layout,
        // and was created with transfer-destination usage.
        unsafe {
            flight.device.raw.cmd_clear_color_image(
                flight.command,
                capture.raw,
                destination,
                &clear,
                &[super::barrier::color_range()],
            );
        };
        transition(flight, capture, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }
}

/// An image in `format` that is `shared` across the families of the device's lanes, or
/// owned by the one lane recording it.
fn create_scratch(
    device: &Rc<Device>,
    format: vk::Format,
    width: u32,
    height: u32,
    usage: vk::ImageUsageFlags,
    shared: bool,
) -> Result<Rc<Image>, Error> {
    if width > device.max_dimension || height > device.max_dimension {
        return Err(Error::Invalid("blur scratch exceeds device limits"));
    }
    let mut image = Image {
        device: Rc::clone(device),
        raw: vk::Image::null(),
        memory: vk::DeviceMemory::null(),
        view: vk::ImageView::null(),
        width,
        height,
        format: Fourcc::Abgr8888,
        layout: Cell::new(vk::ImageLayout::UNDEFINED),
        dma: None,
        dma_identity: None,
        age: Cell::new(0),
        renderable: false,
        readable: false,
        usage: vk::ImageUsageFlags::SAMPLED,
        pixels: RefCell::new(None),
        dirty: Cell::new(None),
        attachment: vk::ImageView::null(),
        swapchain: None,
        uses: Cell::new([0; 2]),
        capture_use: Cell::new(0),
        sampler_sets: Cell::new([vk::DescriptorSet::null(); 2]),
    };
    let mut families: Vec<u32> = device.lanes.iter().map(|lane| lane.family).collect();
    families.sort_unstable();
    families.dedup();
    let concurrent = shared && families.len() > 1;
    let mut info = vk::ImageCreateInfo::default()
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
        .sharing_mode(if concurrent {
            vk::SharingMode::CONCURRENT
        } else {
            vk::SharingMode::EXCLUSIVE
        })
        .initial_layout(vk::ImageLayout::UNDEFINED);
    if concurrent {
        info = info.queue_family_indices(&families);
    }
    // SAFETY: Dimensions are within device limits; these formats support storage and
    // sampling with optimal tiling on every Vulkan device.
    image.raw = unsafe { device.raw.create_image(&info, None) }?;
    // SAFETY: The image is live and unbound.
    let requirements = unsafe { device.raw.get_image_memory_requirements(image.raw) };
    let index = memory_type(
        device,
        requirements.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )
    .or_else(|_| {
        memory_type(
            device,
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        )
    })?;
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image.raw);
    let mut priority = vk::MemoryPriorityAllocateInfoEXT::default().priority(1.0);
    let mut allocate = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(index)
        .push_next(&mut dedicated);
    if device.memory_priority {
        allocate = allocate.push_next(&mut priority);
    }
    // SAFETY: The memory type satisfies the image's requirements.
    image.memory = unsafe { device.raw.allocate_memory(&allocate, None) }?;
    // SAFETY: The dedicated allocation satisfies the requirements at offset zero.
    unsafe { device.raw.bind_image_memory(image.raw, image.memory, 0) }?;
    // SAFETY: The view covers the image's only mip level and layer in its own format.
    image.view = unsafe {
        device.raw.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image.raw)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(super::barrier::color_range()),
            None,
        )
    }?;
    Ok(Rc::new(image))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlurSettings, GpuPriority};

    /// Renders a checkerboard and two blurs into a target, readable or not, and reads it back.
    fn render(engine: &mut Engine, texture: &Rc<Image>, readable: bool) -> Vec<u8> {
        let mut target = engine
            .create_image(Fourcc::Argb8888, (48, 40).into())
            .expect("target");
        Rc::get_mut(&mut target).expect("unshared target").readable = readable;
        let settings = BlurSettings::new(8.0, 3, 1.2, 0.9, [0.05, 0.0, -0.05]).expect("settings");
        let draws = [
            quad(texture, [0, 0, 48, 40], &target, true),
            Draw::Blur {
                scissor: [4, 30, 10, 10],
                settings,
                mask: None,
                capture: None,
            },
            // Larger than the first sample area, so the frame grows its scratch images.
            Draw::Blur {
                scissor: [10, 6, 30, 20],
                settings,
                mask: Some(RoundedMask {
                    bounds: [10.0, 6.0, 40.0, 26.0],
                    radius: 6.0,
                }),
                capture: None,
            },
        ];
        let _sync = engine.draw(&target, &draws, &[]).expect("draw");
        engine.readback(&target).expect("readback")
    }

    #[test]
    #[ignore = "requires a Vulkan device with exportable synchronization"]
    fn unreadable_graphics_targets_blur_through_a_scene_image() {
        let mut engine =
            Engine::new(None, GpuPriority::Normal, Composition::Graphics).expect("engine");
        let pixels: Vec<u8> = (0..48 * 40)
            .flat_map(|i: u32| {
                if (i % 48 / 3 + i / 48 / 3).is_multiple_of(2) {
                    [20, 70, 230, 255]
                } else {
                    [220, 160, 30, 255]
                }
            })
            .collect();
        let texture = engine
            .upload_new(&pixels, Fourcc::Argb8888, (48, 40).into())
            .expect("texture");
        for _ in 0..3 {
            let in_place = render(&mut engine, &texture, true);
            let round_trip = render(&mut engine, &texture, false);
            assert_ne!(in_place, pixels, "the blur changes the scene");
            assert_eq!(in_place, round_trip);
        }
    }
}
