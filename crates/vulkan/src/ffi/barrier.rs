//! Image layout transitions.
use super::{flight::Flight, image::Image};
use crate::Composition;
use ash::vk;

pub(super) fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}
pub(super) fn color_layers() -> vk::ImageSubresourceLayers {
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
pub(super) fn barrier(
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
pub(super) fn capture_barrier(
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
