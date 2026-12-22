//! Per-surface Wayland state: layer role, wgpu/software target, scaling, private protocols,
//! frame deduplication and AT-SPI adapter.
use super::gpu::Target;
use crate::{
    runtime::surface_protocols::{NamedSession, SessionName, SurfaceEffects},
    ui::a11y::SurfaceA11y,
};
use floaters_ui::shm::Buffers;
use smithay_client_toolkit::shell::{WaylandSurface, wlr_layer::LayerSurface};
use std::time::Instant;
use thornyui::{Rect, Rgba, Scene};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_protocols::wp::{
    fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1,
    viewporter::client::wp_viewport::WpViewport,
};

/// Physical pixels per logical pixel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Scale {
    Integer(i32),
    Fractional(u32),
}

impl Scale {
    pub(super) fn factor(self) -> f32 {
        match self {
            #[expect(
                clippy::cast_precision_loss,
                reason = "integer scales are small whole numbers"
            )]
            Self::Integer(scale) => scale.max(1) as f32,
            #[expect(
                clippy::cast_precision_loss,
                reason = "fractional scales are small multiples of 1/120"
            )]
            Self::Fractional(scale) => scale.max(1) as f32 / 120.0,
        }
    }
}

/// Scaling state last committed to the `wl_surface`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AppliedScale {
    pub(super) buffer_scale: i32,
    pub(super) destination: Option<(u32, u32)>,
}

/// Cached scenes so an unchanged frame skips GPU/CPU rendering and presentation.
pub(super) struct Frames {
    pub(super) scene: Scene,
    pub(super) spare: Scene,
    pub(super) presented: Option<(Rgba, (u32, u32))>,
}

impl Default for Frames {
    fn default() -> Self {
        Self {
            scene: Scene::new(1.0),
            spare: Scene::new(1.0),
            presented: None,
        }
    }
}

/// One open shell layer surface.
///
/// Drop order matters: `target` (the `wgpu::Surface`) MUST drop before `layer` (which owns the
/// `WlSurface`). Struct fields drop in declaration order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LastSessionName {
    #[default]
    Unset,
    Cleared,
    Set(NamedSession),
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent Wayland surface lifecycle flags"
)]
pub(super) struct Surface {
    pub(super) target: Option<Target>,
    pub(super) software: Buffers,
    pub(super) effects: Option<SurfaceEffects>,
    pub(super) session_name: Option<SessionName>,
    /// Last session name sent to the compositor, so unchanged frames skip re-sending and repainting.
    pub(super) last_session_name: LastSessionName,
    pub(super) viewport: Option<WpViewport>,
    pub(super) fractional: Option<WpFractionalScaleV1>,
    pub(super) a11y: Option<SurfaceA11y>,
    pub(super) layer: LayerSurface,
    pub(super) frames: Frames,
    pub(super) size: Option<(u32, u32)>,
    pub(super) scale: Scale,
    pub(super) applied_scale: AppliedScale,
    /// `None` means full-surface input; `Some(vec![])` means click-through.
    pub(super) input_region: Option<Vec<Rect>>,
    pub(super) input_region_applied: bool,
    pub(super) frame_pending: bool,
    pub(super) animating: bool,
    pub(super) anim_retry: Option<Instant>,
    pub(super) dirty: bool,
    pub(super) respond: bool,
    pub(super) focused: bool,
    /// The compositor is running this surface's closing transition on its last frame, which
    /// stays as it is until the surface closes.
    pub(super) dismissed: bool,
}

impl Surface {
    /// Whether the surface has a change to draw and may draw it now.
    pub(super) fn wants_draw(&self) -> bool {
        self.dirty
            && !self.dismissed
            && self.size.is_some()
            && (!self.frame_pending || self.respond)
    }

    pub(super) fn wl_surface(&self) -> &WlSurface {
        self.layer.wl_surface()
    }

    pub(super) fn physical_size(&self) -> Option<(u32, u32)> {
        let (width, height) = self.size?;
        if width == 0 || height == 0 {
            return None;
        }
        let scale = self.scale.factor();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "surface sizes are small positive integers"
        )]
        let physical = |extent: u32| ((extent as f32 * scale).round() as u32).max(1);
        Some((physical(width), physical(height)))
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.target = None;
        self.software = Buffers::default();
        self.effects = None;
        self.session_name = None;
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        if let Some(fractional) = self.fractional.take() {
            fractional.destroy();
        }
    }
}
