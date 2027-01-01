//! Front-to-back render elements, decorations and KMS presentation bookkeeping.
pub(crate) mod blur;
mod compose;
mod decoration;
mod edges;
pub(crate) mod effects;
mod elements;
mod geometry;
pub(crate) mod plane_tests;
mod present;
pub(crate) mod scaled;
pub(crate) mod scanout;
mod stage;
#[cfg(test)]
mod tests;

pub(crate) use compose::Scene;
pub(crate) use elements::{
    cursor_elements, icon_spec, partition_buffers, retain_buffers, surface_elements, texture_in,
    title_bar_icon, window_snapshot,
};
pub(crate) use geometry::{
    content_origin, content_size_matches, reaches, shows_on, surface_geometry, title_height,
    window_content_viewport, window_geometry_origin,
};

pub(crate) use stage::Stage;

use anyhow::Result;
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::renderer::{
        element::{
            RenderElementStates, default_primary_scanout_output_compare, render_elements,
            solid::SolidColorRenderElement,
            surface::WaylandSurfaceRenderElement,
            texture::TextureRenderElement,
            utils::{CropRenderElement, RescaleRenderElement},
        },
        utils::Buffer,
    },
    desktop::utils::{
        send_frames_surface_tree, surface_primary_scanout_output,
        update_surface_primary_scanout_output, with_surfaces_surface_tree,
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
};

pub(crate) use decoration::{Decoration, FrameElement, corner_reach};

render_elements! {
    #[derive(Debug)]
    pub(crate) SceneElement<=VulkanRenderer>;
    Surface=RescaleRenderElement<WaylandSurfaceRenderElement<VulkanRenderer>>,
    Solid=SolidColorRenderElement,
    Texture=TextureRenderElement<floaters_vulkan::VulkanTexture>,
    Cursor=crate::cursor::MemoryCursorElement,
    StylusCursor=crate::input::stylus::StylusCursorElement,
    Motion=crate::animation::MotionElement,
    Crop=CropRenderElement<crate::animation::MotionElement>,
    Preview=crate::overlays::switcher::thumbnail::RoundedPreview,
    Edge=edges::EdgeStretchElement,
    Backdrop=blur::BackdropElement,
    Scoped=blur::ScopedElement,
    Unoccluded=blur::UnoccludedElement,
    Outline=decoration::OutlineElement,
    Shadow=decoration::ShadowElement,
    Frame=decoration::FrameElement,
    Clipped=decoration::ClippedElement,
    Scaled=scaled::ScaledElement,
}

pub(crate) const TITLE_HEIGHT: i32 = 34;

/// How far a window's shadow reaches past its rectangle, in logical pixels.
const SHADOW_REACH: f64 = decoration::SHADOW_REACH as f64;
#[derive(Clone)]
pub(crate) struct SurfaceBuffer {
    pub(crate) surface: WlSurface,
    pub(crate) buffer: Buffer,
}
/// What rendering one output's scene produced.
pub(crate) struct RenderedScene {
    /// Whether anything changed, so that a frame is prepared.
    pub(crate) drawn: bool,
    /// Roots of the surface trees in the scene, for [`answer_frames`].
    pub(crate) surfaces: Vec<WlSurface>,
}

/// Lets clients draw their next frame once the one on `output` took their content: answers the
/// frame callbacks of `surfaces` and, with `has_fifo`, clears their FIFO barriers. Nothing that
/// is being shown depends on this, so it comes after a frame that is due went to the display.
pub(crate) fn answer_frames(
    surfaces: &[WlSurface],
    output: &smithay::output::Output,
    now: smithay::utils::Time<smithay::utils::Monotonic>,
    has_fifo: bool,
    fifo_signaled: &mut Vec<smithay::reexports::wayland_server::Client>,
) {
    for surface in surfaces {
        send_frames_surface_tree(surface, output, now, None, surface_primary_scanout_output);
        if has_fifo {
            crate::protocols::fifo::clear_surface_tree(surface, Some(output), fifo_signaled);
        }
    }
}

/// Picks each surface's primary output from where it was presented. A surface shown on several
/// outputs keeps the one where most of it is visible, which then sends its frame callbacks.
pub(crate) fn update_surface_outputs(
    surfaces: &[WlSurface],
    output: &smithay::output::Output,
    states: &RenderElementStates,
) {
    for root in surfaces {
        with_surfaces_surface_tree(root, |surface, data| {
            update_surface_primary_scanout_output(
                surface,
                output,
                data,
                states,
                default_primary_scanout_output_compare,
            );
        });
    }
}
