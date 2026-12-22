//! Pixel formats and what the device can do with them.
use super::{device::Device, image::target_usage};
use crate::{Composition, Error};
use ash::vk;
use smithay::backend::allocator::{Format, Fourcc, Modifier};

pub(super) const FORMATS: [Fourcc; 4] = [
    Fourcc::Argb8888,
    Fourcc::Xrgb8888,
    Fourcc::Abgr8888,
    Fourcc::Xbgr8888,
];
/// Formats without an alpha channel; their views swizzle alpha to one.
pub(super) fn opaque_format(format: Fourcc) -> bool {
    matches!(format, Fourcc::Xrgb8888 | Fourcc::Xbgr8888)
}
pub(super) struct DmaFormat {
    pub(crate) format: Format,
    /// Memory planes of the modifier. Beyond the first they hold compression metadata.
    pub(crate) planes: u32,
    pub(super) sampled: bool,
    pub(super) renderable: bool,
    /// Render targets with this modifier can be read in place by the backdrop blur.
    pub(crate) readable: bool,
    /// Usage flags supported when importing this modifier as a sampled texture.
    pub(super) texture_flags: vk::ImageUsageFlags,
    /// Usage flags supported when importing this modifier as a render target.
    pub(crate) target_flags: vk::ImageUsageFlags,
}
impl DmaFormat {
    pub(super) fn supports(&self, target: bool) -> bool {
        if target {
            self.renderable
        } else {
            self.sampled
        }
    }
}
pub(super) fn vk_format(format: Fourcc) -> Result<vk::Format, Error> {
    match format {
        Fourcc::Argb8888 | Fourcc::Xrgb8888 => Ok(vk::Format::B8G8R8A8_UNORM),
        Fourcc::Abgr8888 | Fourcc::Xbgr8888 => Ok(vk::Format::R8G8B8A8_UNORM),
        _ => Err(Error::Unsupported("RGB fourcc")),
    }
}
pub(super) fn pixel_len(width: u32, height: u32) -> Result<usize, Error> {
    usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n <= 256 * 1024 * 1024)
        .ok_or(Error::Invalid("pixel allocation exceeds 256 MiB"))
}
#[expect(
    clippy::too_many_lines,
    reason = "queries every supported DRM modifier's sampled, renderable and transfer flags in one pass"
)]
pub(super) fn query_formats(device: &Device) -> Result<Vec<DmaFormat>, Error> {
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
