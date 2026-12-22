//! Shader modules and the graphics and compute pipelines.
use super::{
    adaptive, blur, compose,
    device::Device,
    formats::{FORMATS, vk_format},
};
use crate::{Composition, Error};
use ash::vk;
use smithay::backend::allocator::Fourcc;
use std::rc::Rc;

/// Size of the quad shaders' push constants: four vertices, the color, the texture flag, the
/// clip radius and, at offset 96, the clip rectangle.
pub(super) const PUSH_BYTES: usize = 112;

pub(super) struct Pipelines {
    pub(super) device: Rc<Device>,
    pub(crate) layout: vk::PipelineLayout,
    pub(super) descriptor: vk::DescriptorSetLayout,
    pub(super) variants: Vec<(Fourcc, [vk::Pipeline; 2])>,
    pub(crate) linear: vk::Sampler,
    pub(crate) nearest: vk::Sampler,
    /// Null on devices without a compute lane.
    pub(super) compose: vk::Pipeline,
    /// `compose.comp` without triangle coverage, for batches of rectangles; null with `compose`.
    pub(super) compose_rects: vk::Pipeline,
    pub(crate) compose_layout: vk::PipelineLayout,
    pub(super) compose_descriptor: vk::DescriptorSetLayout,
    /// Per lane; absent when the lane's queue family cannot run compute shaders.
    pub(super) blur: Vec<Option<blur::Pipelines>>,
    /// Present on adaptive devices whose lanes have timestamps.
    pub(super) probe: Option<Rc<adaptive::ProbePipeline>>,
}
impl Pipelines {
    /// The backdrop blur for flights of `lane`.
    pub(super) fn blur(&self, lane: usize) -> Option<&blur::Pipelines> {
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

pub(super) struct Shader {
    device: Rc<Device>,
    pub(super) raw: vk::ShaderModule,
}
impl Drop for Shader {
    fn drop(&mut self) {
        // SAFETY: Shader modules can be destroyed after pipeline creation and are uniquely owned.
        unsafe { self.device.raw.destroy_shader_module(self.raw, None) };
    }
}
pub(super) fn shader(device: &Rc<Device>, bytes: &[u8]) -> Result<Shader, Error> {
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
pub(super) fn create_pipelines(device: &Rc<Device>) -> Result<Pipelines, Error> {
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
