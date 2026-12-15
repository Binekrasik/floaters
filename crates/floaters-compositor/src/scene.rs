//! Front-to-back render elements, decorations and KMS presentation bookkeeping.
#[cfg(test)]
mod tests;

use crate::outputs::layout::ScenePlacement;
use crate::{
    backend::NativeOutput,
    protocol::{ManagedWindow, State},
};
use anyhow::{Context, Result};
use floaters_core::{Placement, Rect};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::{
        drm::{
            DrmEventMetadata,
            compositor::{CursorUpdate, FrameFlags, PrimaryPlaneElement},
        },
        renderer::{
            Color32F,
            element::{
                Kind, RenderElementStates, default_primary_scanout_output_compare, render_elements,
                solid::{SolidColorBuffer, SolidColorRenderElement},
                surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
                texture::{TextureBuffer, TextureRenderElement},
                utils::{CropRenderElement, RescaleRenderElement},
            },
            utils::{Buffer, RendererSurfaceStateUserData},
        },
    },
    desktop::{
        PopupManager,
        utils::{
            OutputPresentationFeedback, send_dmabuf_feedback_surface_tree,
            send_frames_surface_tree, surface_presentation_feedback_flags_from_states,
            surface_primary_scanout_output, take_presentation_feedback_surface_tree,
            update_surface_primary_scanout_output, with_surfaces_surface_tree,
        },
    },
    reexports::{
        drm::control::crtc,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Monotonic, Point, Rectangle},
    wayland::{compositor::with_states, presentation::Refresh, shell::xdg::SurfaceCachedState},
};
use std::time::Duration;

pub(crate) mod blur;
mod edges;
pub(crate) mod effects;
pub(crate) mod scaled;
pub(crate) mod scanout;

render_elements! {
    #[derive(Debug)]
    pub(crate) SceneElement<=VulkanRenderer>;
    Surface=RescaleRenderElement<WaylandSurfaceRenderElement<VulkanRenderer>>,
    Solid=SolidColorRenderElement,
    Texture=TextureRenderElement<floaters_vulkan::VulkanTexture>,
    Cursor=crate::cursor::MemoryCursorElement,
    StylusCursor=crate::stylus::StylusCursorElement,
    Motion=crate::animations::MotionElement,
    Crop=CropRenderElement<crate::animations::MotionElement>,
    Preview=crate::switcher::thumbnail::RoundedPreview,
    Edge=edges::EdgeStretchElement,
    Backdrop=blur::BackdropElement,
    Scoped=blur::ScopedElement,
    Unoccluded=blur::UnoccludedElement,
    Border=BorderElement,
    Shadow=ShadowElement,
    Scaled=scaled::ScaledElement,
}

/// Draws a 1 px window border (four edge strips) as a single render element.
#[derive(Debug)]
pub(crate) struct BorderElement {
    id: smithay::backend::renderer::element::Id,
    commit: smithay::backend::renderer::utils::CommitCounter,
    rect: Rectangle<i32, smithay::utils::Physical>,
    color: Color32F,
}

impl smithay::backend::renderer::element::Element for BorderElement {
    fn id(&self) -> &smithay::backend::renderer::element::Id {
        &self.id
    }
    fn current_commit(&self) -> smithay::backend::renderer::utils::CommitCounter {
        self.commit
    }
    fn src(&self) -> Rectangle<f64, smithay::utils::Buffer> {
        Rectangle::from_size((f64::from(self.rect.size.w), f64::from(self.rect.size.h)).into())
    }
    fn geometry(
        &self,
        scale: smithay::utils::Scale<f64>,
    ) -> Rectangle<i32, smithay::utils::Physical> {
        if scale == smithay::utils::Scale::from(1.0) {
            self.rect
        } else {
            self.rect.to_f64().upscale(scale).to_i32_round()
        }
    }
    fn alpha(&self) -> f32 {
        self.color.a()
    }
    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl smithay::backend::renderer::element::RenderElement<VulkanRenderer> for BorderElement {
    fn draw(
        &self,
        frame: &mut <VulkanRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        _src: Rectangle<f64, smithay::utils::Buffer>,
        dst: Rectangle<i32, smithay::utils::Physical>,
        damage: &[Rectangle<i32, smithay::utils::Physical>],
        _opaque_regions: &[Rectangle<i32, smithay::utils::Physical>],
    ) -> std::result::Result<(), floaters_vulkan::Error> {
        use smithay::backend::renderer::Frame as _;
        let w = dst.size.w;
        let h = dst.size.h;
        if w <= 0 || h <= 0 {
            return Ok(());
        }
        let mut clipped = Vec::with_capacity(damage.len());
        let strips = [
            Rectangle::new((0, 0).into(), (w, 1).into()),
            Rectangle::new((0, h.saturating_sub(1)).into(), (w, 1).into()),
            Rectangle::new((0, 1).into(), (1, h.saturating_sub(2)).into()),
            Rectangle::new(
                (w.saturating_sub(1), 1).into(),
                (1, h.saturating_sub(2)).into(),
            ),
        ];
        for local in strips {
            if local.size.w <= 0 || local.size.h <= 0 {
                continue;
            }
            clipped.clear();
            for rect in damage {
                if let Some(mut hit) = rect.intersection(local) {
                    hit.loc.x -= local.loc.x;
                    hit.loc.y -= local.loc.y;
                    clipped.push(hit);
                }
            }
            if !clipped.is_empty() {
                let target = Rectangle::new(
                    (
                        dst.loc.x.saturating_add(local.loc.x),
                        dst.loc.y.saturating_add(local.loc.y),
                    )
                        .into(),
                    local.size,
                );
                frame.draw_solid(target, &clipped, self.color)?;
            }
        }
        Ok(())
    }
}

/// Generates a 44x44 premultiplied ARGB8888 9-slice drop-shadow texture (20 px border + 4 px
/// constant center strip) matching the ten concentric 2 px quadratic rings.
fn shadow_nine_slice_pixels(focused: bool) -> Vec<u8> {
    const SIZE: usize = 44;
    let strength = if focused { 0.095_f32 } else { 0.045_f32 };
    let mut pixels = vec![0u8; SIZE * SIZE * 4];
    for py in 0..SIZE {
        let dy = if py < 20 {
            20 - py
        } else if py >= 24 {
            py - 23
        } else {
            0
        };
        for px in 0..SIZE {
            let dx = if px < 20 {
                20 - px
            } else if px >= 24 {
                px - 23
            } else {
                0
            };
            let dist = dx.max(dy);
            if dist == 0 {
                continue;
            }
            let index = (dist - 1) / 2;
            let alpha = strength
                * (1.0 - f32::from(u16::try_from(index).expect("ten bands")) / 10.0).powi(2);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "alpha is clamped to 0..=1 so alpha * 255 fits in u8"
            )]
            let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
            pixels[(py * SIZE + px) * 4 + 3] = a;
        }
    }
    pixels
}

/// Draws ten concentric 2 px drop-shadow rings around a floating window as a single render element,
/// using a cached 44x44 9-slice texture (at most 8 quads) when available.
#[derive(Debug)]
pub(crate) struct ShadowElement {
    id: smithay::backend::renderer::element::Id,
    commit: smithay::backend::renderer::utils::CommitCounter,
    rect: Rectangle<i32, smithay::utils::Physical>,
    focused: bool,
    texture: Option<floaters_vulkan::VulkanTexture>,
}

impl smithay::backend::renderer::element::Element for ShadowElement {
    fn id(&self) -> &smithay::backend::renderer::element::Id {
        &self.id
    }
    fn current_commit(&self) -> smithay::backend::renderer::utils::CommitCounter {
        self.commit
    }
    fn src(&self) -> Rectangle<f64, smithay::utils::Buffer> {
        Rectangle::from_size((f64::from(self.rect.size.w), f64::from(self.rect.size.h)).into())
    }
    fn geometry(
        &self,
        scale: smithay::utils::Scale<f64>,
    ) -> Rectangle<i32, smithay::utils::Physical> {
        if scale == smithay::utils::Scale::from(1.0) {
            self.rect
        } else {
            self.rect.to_f64().upscale(scale).to_i32_round()
        }
    }
    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl smithay::backend::renderer::element::RenderElement<VulkanRenderer> for ShadowElement {
    #[expect(
        clippy::too_many_lines,
        reason = "nine-slice texture draw and solid-ring fallback share one element implementation"
    )]
    fn draw(
        &self,
        frame: &mut <VulkanRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        _src: Rectangle<f64, smithay::utils::Buffer>,
        dst: Rectangle<i32, smithay::utils::Physical>,
        damage: &[Rectangle<i32, smithay::utils::Physical>],
        _opaque_regions: &[Rectangle<i32, smithay::utils::Physical>],
    ) -> std::result::Result<(), floaters_vulkan::Error> {
        use smithay::backend::renderer::Frame as _;
        if dst.size.w <= 0 || dst.size.h <= 0 || self.rect.size.w <= 0 || self.rect.size.h <= 0 {
            return Ok(());
        }
        let mut clipped = Vec::with_capacity(damage.len());
        if let Some(texture) = &self.texture {
            let unscaled = dst.size == self.rect.size;
            let (bw, bh) = if unscaled {
                (20.min(dst.size.w / 2), 20.min(dst.size.h / 2))
            } else {
                let sx = f64::from(dst.size.w) / f64::from(self.rect.size.w);
                let sy = f64::from(dst.size.h) / f64::from(self.rect.size.h);
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "scaled 20 px border is bounded by dst size"
                )]
                (
                    ((20.0 * sx).round() as i32).clamp(0, dst.size.w / 2),
                    ((20.0 * sy).round() as i32).clamp(0, dst.size.h / 2),
                )
            };
            let iw = dst.size.w.saturating_sub(bw * 2);
            let ih = dst.size.h.saturating_sub(bh * 2);
            let patches: [(
                Rectangle<f64, smithay::utils::Buffer>,
                Rectangle<i32, smithay::utils::Physical>,
            ); 8] = [
                (
                    Rectangle::new((0.0, 0.0).into(), (20.0, 20.0).into()),
                    Rectangle::new((0, 0).into(), (bw, bh).into()),
                ),
                (
                    Rectangle::new((24.0, 0.0).into(), (20.0, 20.0).into()),
                    Rectangle::new((dst.size.w - bw, 0).into(), (bw, bh).into()),
                ),
                (
                    Rectangle::new((0.0, 24.0).into(), (20.0, 20.0).into()),
                    Rectangle::new((0, dst.size.h - bh).into(), (bw, bh).into()),
                ),
                (
                    Rectangle::new((24.0, 24.0).into(), (20.0, 20.0).into()),
                    Rectangle::new((dst.size.w - bw, dst.size.h - bh).into(), (bw, bh).into()),
                ),
                (
                    Rectangle::new((21.0, 0.0).into(), (2.0, 20.0).into()),
                    Rectangle::new((bw, 0).into(), (iw, bh).into()),
                ),
                (
                    Rectangle::new((21.0, 24.0).into(), (2.0, 20.0).into()),
                    Rectangle::new((bw, dst.size.h - bh).into(), (iw, bh).into()),
                ),
                (
                    Rectangle::new((0.0, 21.0).into(), (20.0, 2.0).into()),
                    Rectangle::new((0, bh).into(), (bw, ih).into()),
                ),
                (
                    Rectangle::new((24.0, 21.0).into(), (20.0, 2.0).into()),
                    Rectangle::new((dst.size.w - bw, bh).into(), (bw, ih).into()),
                ),
            ];
            for (src_patch, local) in patches {
                if local.size.w <= 0 || local.size.h <= 0 {
                    continue;
                }
                clipped.clear();
                for rect in damage {
                    if let Some(mut hit) = rect.intersection(local) {
                        hit.loc.x -= local.loc.x;
                        hit.loc.y -= local.loc.y;
                        clipped.push(hit);
                    }
                }
                if !clipped.is_empty() {
                    let target = Rectangle::new(
                        (
                            dst.loc.x.saturating_add(local.loc.x),
                            dst.loc.y.saturating_add(local.loc.y),
                        )
                            .into(),
                        local.size,
                    );
                    frame.render_texture_from_to(
                        texture,
                        src_patch,
                        target,
                        &clipped,
                        &[],
                        smithay::utils::Transform::Normal,
                        1.0,
                    )?;
                }
            }
            return Ok(());
        }
        let strength = if self.focused { 0.095_f32 } else { 0.045_f32 };
        let unscaled = dst.size == self.rect.size;
        let sx = f64::from(dst.size.w) / f64::from(self.rect.size.w);
        let sy = f64::from(dst.size.h) / f64::from(self.rect.size.h);
        for index in 0..10_i32 {
            let inset = 18 - index * 2;
            let alpha = strength
                * (1.0 - f32::from(u16::try_from(index).expect("ten bands")) / 10.0).powi(2);
            let color: Color32F = [0.0, 0.0, 0.0, alpha].into();
            let outer_w = self.rect.size.w.saturating_sub(inset * 2);
            let outer_h = self.rect.size.h.saturating_sub(inset * 2);
            let strips = [
                Rectangle::new((inset, inset).into(), (outer_w, 2).into()),
                Rectangle::new(
                    (inset, inset.saturating_add(outer_h - 2)).into(),
                    (outer_w, 2).into(),
                ),
                Rectangle::new((inset, inset + 2).into(), (2, outer_h - 4).into()),
                Rectangle::new(
                    (inset.saturating_add(outer_w - 2), inset + 2).into(),
                    (2, outer_h - 4).into(),
                ),
            ];
            for strip in strips {
                let local = if unscaled {
                    strip
                } else {
                    Rectangle::new(
                        (
                            (f64::from(strip.loc.x) * sx).round(),
                            (f64::from(strip.loc.y) * sy).round(),
                        )
                            .into(),
                        (
                            (f64::from(strip.size.w) * sx).round(),
                            (f64::from(strip.size.h) * sy).round(),
                        )
                            .into(),
                    )
                    .to_i32_round()
                };
                if local.size.w <= 0 || local.size.h <= 0 {
                    continue;
                }
                clipped.clear();
                for rect in damage {
                    if let Some(mut hit) = rect.intersection(local) {
                        hit.loc.x -= local.loc.x;
                        hit.loc.y -= local.loc.y;
                        clipped.push(hit);
                    }
                }
                if !clipped.is_empty() {
                    let target = Rectangle::new(
                        (
                            dst.loc.x.saturating_add(local.loc.x),
                            dst.loc.y.saturating_add(local.loc.y),
                        )
                            .into(),
                        local.size,
                    );
                    frame.draw_solid(target, &clipped, color)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) const TITLE_HEIGHT: i32 = 32;

/// Whether a window placed like this has a border. Maximized and fullscreen windows fill their
/// output, where a border would only show on the neighbouring one.
fn bordered(placement: Placement) -> bool {
    !matches!(placement, Placement::Maximized | Placement::Fullscreen)
}
type DecorationCacheKey = (
    Rect,
    bool,
    Placement,
    Option<crate::actions::Action>,
    bool,
    u64,
);

pub(crate) struct Decoration {
    settings: crate::config::schema::Decorations,
    font: Option<ab_glyph::FontArc>,
    title_texture: Option<TextureBuffer<floaters_vulkan::VulkanTexture>>,
    cached_title: String,
    cached_width: usize,
    cached_height: usize,
    cached_focus: bool,
    cached_hover: Option<crate::actions::Action>,
    cached_title_bg: [f32; 4],
    /// Physical pixels per logical pixel of the window's output, which the title bar is
    /// rasterized at.
    scale: crate::config::schema::Scale,
    cached_scale: crate::config::schema::Scale,
    /// Size of the title texture in pixels.
    cached_pixels: (i32, i32),
    border_id: smithay::backend::renderer::element::Id,
    border_commit: smithay::backend::renderer::utils::CommitCounter,
    cached_border: (i32, i32, [f32; 4]),
    shadow_id: smithay::backend::renderer::element::Id,
    shadow_commit: smithay::backend::renderer::utils::CommitCounter,
    cached_shadow: (i32, i32, bool),
    shadow_textures: [Option<floaters_vulkan::VulkanTexture>; 2],
    cached_rc: Option<(DecorationCacheKey, Vec<std::rc::Rc<SceneElement>>)>,
    title_generation: u64,
}
impl Decoration {
    pub(crate) fn new(font: Option<ab_glyph::FontArc>) -> Self {
        Self {
            settings: crate::config::schema::Decorations::default(),
            font,
            title_texture: None,
            cached_title: String::new(),
            cached_width: 0,
            cached_height: 0,
            cached_focus: false,
            cached_hover: None,
            cached_title_bg: [0.0; 4],
            scale: crate::config::schema::Scale::ONE,
            cached_scale: crate::config::schema::Scale::ONE,
            cached_pixels: (0, 0),
            border_id: smithay::backend::renderer::element::Id::new(),
            border_commit: smithay::backend::renderer::utils::CommitCounter::default(),
            cached_border: (0, 0, [0.0; 4]),
            shadow_id: smithay::backend::renderer::element::Id::new(),
            shadow_commit: smithay::backend::renderer::utils::CommitCounter::default(),
            cached_shadow: (0, 0, false),
            shadow_textures: [None, None],
            cached_rc: None,
            title_generation: 0,
        }
    }
    /// Rasterizes the title bar for an output of `scale` from the next frame on.
    pub(crate) fn set_scale(&mut self, scale: crate::config::schema::Scale) {
        self.scale = scale;
    }
    pub(crate) fn configure(&mut self, settings: crate::config::schema::Decorations) {
        if self.settings != settings {
            self.settings = settings;
            self.cached_rc = None;
        }
    }
    fn title_color(&self, focused: bool) -> [f32; 4] {
        if focused {
            self.settings.title_active
        } else {
            self.settings.title_inactive
        }
    }
    /// Appends cached `Rc<SceneElement>`s for the title bar, border and (with `shadows`) drop
    /// shadow into `out`, avoiding per-frame `Rc` and `Vec` allocations when decoration state is unchanged.
    #[expect(
        clippy::too_many_arguments,
        reason = "decoration state of one window in one frame"
    )]
    fn push_rc_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        title: &str,
        rect: Rect,
        focused: bool,
        placement: Placement,
        hover: Option<crate::actions::Action>,
        shadows: bool,
        out: &mut Vec<std::rc::Rc<SceneElement>>,
    ) {
        let width = i32::try_from(rect.width()).expect("validated width");
        let height = i32::try_from(rect.height()).expect("validated height");
        let title_height = TITLE_HEIGHT.min(height).max(1);
        self.upload_title(
            renderer,
            title,
            usize::try_from(width.clamp(1, 4096)).expect("bounded title width"),
            usize::try_from(title_height).expect("bounded title height"),
            focused,
            hover,
        );
        let key = (
            rect,
            focused,
            placement,
            hover,
            shadows,
            self.title_generation,
        );
        if let Some((cached_key, cached_elements)) = &self.cached_rc
            && *cached_key == key
        {
            out.extend(cached_elements.iter().cloned());
            return;
        }
        let mut built = Vec::with_capacity(3);
        let x = rect.x();
        let y = rect.y();
        if let Some(texture) = &self.title_texture {
            built.push(std::rc::Rc::new(
                texture_in(
                    (f64::from(x), f64::from(y)),
                    texture,
                    self.cached_pixels,
                    (self.cached_width_logical(), self.cached_height_logical()),
                    Kind::Unspecified,
                )
                .into(),
            ));
        }
        let border_color = if focused {
            self.settings.border_active
        } else {
            self.settings.border_inactive
        };
        let border_key = (width, height, border_color);
        if self.cached_border != border_key {
            self.cached_border = border_key;
            self.border_commit.increment();
        }
        if bordered(placement) {
            built.push(std::rc::Rc::new(
                BorderElement {
                    id: self.border_id.clone(),
                    commit: self.border_commit,
                    rect: Rectangle::new(
                        (x.saturating_sub(1), y.saturating_sub(1)).into(),
                        (width.saturating_add(2), height.saturating_add(2)).into(),
                    ),
                    color: border_color.into(),
                }
                .into(),
            ));
        }
        if shadows && placement == Placement::Floating {
            let shadow_key = (width, height, focused);
            if self.cached_shadow != shadow_key {
                self.cached_shadow = shadow_key;
                self.shadow_commit.increment();
            }
            let slot = usize::from(focused);
            if self.shadow_textures[slot].is_none() {
                use smithay::backend::renderer::ImportMem as _;
                let pixels = shadow_nine_slice_pixels(focused);
                match renderer.import_memory(
                    &pixels,
                    smithay::backend::allocator::Fourcc::Argb8888,
                    (44, 44).into(),
                    false,
                ) {
                    Ok(texture) => self.shadow_textures[slot] = Some(texture),
                    Err(error) => tracing::warn!(?error, "upload shadow nine-slice texture"),
                }
            }
            let texture = self.shadow_textures[slot].clone();
            built.push(std::rc::Rc::new(
                ShadowElement {
                    id: self.shadow_id.clone(),
                    commit: self.shadow_commit,
                    rect: Rectangle::new(
                        (x.saturating_sub(20), y.saturating_sub(20)).into(),
                        (width.saturating_add(40), height.saturating_add(40)).into(),
                    ),
                    focused,
                    texture,
                }
                .into(),
            ));
        }
        out.extend(built.iter().cloned());
        self.cached_rc = Some((key, built));
    }
    /// Title bar, border and (with `shadows`) drop shadow of a window at `rect`.
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "decoration state of one window in one frame"
    )]
    fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        title: &str,
        rect: Rect,
        focused: bool,
        placement: Placement,
        hover: Option<crate::actions::Action>,
        shadows: bool,
    ) -> Vec<SceneElement> {
        let x = rect.x();
        let y = rect.y();
        let width = i32::try_from(rect.width()).expect("validated width");
        let height = i32::try_from(rect.height()).expect("validated height");
        let mut elements = Vec::with_capacity(3);
        let title_height = TITLE_HEIGHT.min(height).max(1);
        self.upload_title(
            renderer,
            title,
            usize::try_from(width.clamp(1, 4096)).expect("bounded title width"),
            usize::try_from(title_height).expect("bounded title height"),
            focused,
            hover,
        );
        if let Some(texture) = &self.title_texture {
            elements.push(
                texture_in(
                    (f64::from(x), f64::from(y)),
                    texture,
                    self.cached_pixels,
                    (self.cached_width_logical(), self.cached_height_logical()),
                    Kind::Unspecified,
                )
                .into(),
            );
        }
        let border_color = if focused {
            self.settings.border_active
        } else {
            self.settings.border_inactive
        };
        let border_key = (width, height, border_color);
        if self.cached_border != border_key {
            self.cached_border = border_key;
            self.border_commit.increment();
        }
        if bordered(placement) {
            elements.push(
                BorderElement {
                    id: self.border_id.clone(),
                    commit: self.border_commit,
                    rect: Rectangle::new(
                        (x.saturating_sub(1), y.saturating_sub(1)).into(),
                        (width.saturating_add(2), height.saturating_add(2)).into(),
                    ),
                    color: border_color.into(),
                }
                .into(),
            );
        }
        if shadows && placement == Placement::Floating {
            elements.extend(self.shadow_elements(rect, focused));
        }
        elements
    }
    fn cached_width_logical(&self) -> i32 {
        i32::try_from(self.cached_width).unwrap_or(i32::MAX)
    }
    fn cached_height_logical(&self) -> i32 {
        i32::try_from(self.cached_height).unwrap_or(i32::MAX)
    }
    fn upload_title(
        &mut self,
        renderer: &mut VulkanRenderer,
        title: &str,
        width: usize,
        height: usize,
        focused: bool,
        hover: Option<crate::actions::Action>,
    ) {
        let bg = self.title_color(focused);
        if self.cached_title != title
            || self.cached_width != width
            || self.cached_height != height
            || self.cached_focus != focused
            || self.cached_hover != hover
            || self.cached_title_bg.map(f32::to_bits) != bg.map(f32::to_bits)
            || self.cached_scale != self.scale
        {
            let placement = ScenePlacement {
                origin: (0, 0),
                scale: self.scale,
                offset: (0, 0),
            };
            let physical = placement.rect(Rectangle::<i32, smithay::utils::Logical>::from_size(
                (
                    i32::try_from(width).expect("bounded title width"),
                    i32::try_from(height).expect("bounded title height"),
                )
                    .into(),
            ));
            let (physical_width, physical_height) = (
                usize::try_from(physical.size.w)
                    .unwrap_or(1)
                    .clamp(1, 4096 * 3),
                usize::try_from(physical.size.h).unwrap_or(1).max(1),
            );
            #[expect(
                clippy::cast_possible_truncation,
                reason = "output scales are at most 3"
            )]
            let factor = self.scale.factor() as f32;
            let pixels = crate::text::title_bar_pixels(
                self.font.as_ref(),
                title,
                physical_width,
                physical_height,
                focused,
                bg,
                hover,
                factor,
            );
            match TextureBuffer::from_memory(
                renderer,
                &pixels,
                smithay::backend::allocator::Fourcc::Xrgb8888,
                (
                    i32::try_from(physical_width).expect("bounded title width"),
                    i32::try_from(physical_height).expect("bounded title height"),
                ),
                false,
                1,
                smithay::utils::Transform::Normal,
                None,
            ) {
                Ok(texture) => {
                    self.title_texture = Some(texture);
                    self.cached_title = title.into();
                    self.cached_width = width;
                    self.cached_height = height;
                    self.cached_focus = focused;
                    self.cached_hover = hover;
                    self.cached_title_bg = bg;
                    self.cached_scale = self.scale;
                    self.cached_pixels = (
                        i32::try_from(physical_width).expect("bounded title width"),
                        i32::try_from(physical_height).expect("bounded title height"),
                    );
                    self.title_generation = self.title_generation.wrapping_add(1);
                }
                Err(error) => tracing::warn!(?error, "upload title glyphs"),
            }
        }
    }
    #[cfg(test)]
    fn shadow_elements(&mut self, rect: Rect, focused: bool) -> Vec<SceneElement> {
        let width = i32::try_from(rect.width()).expect("validated width");
        let height = i32::try_from(rect.height()).expect("validated height");
        let key = (width, height, focused);
        if self.cached_shadow != key {
            self.cached_shadow = key;
            self.shadow_commit.increment();
        }
        vec![
            ShadowElement {
                id: self.shadow_id.clone(),
                commit: self.shadow_commit,
                rect: Rectangle::new(
                    (rect.x().saturating_sub(20), rect.y().saturating_sub(20)).into(),
                    (width.saturating_add(40), height.saturating_add(40)).into(),
                ),
                focused,
                texture: None,
            }
            .into(),
        ]
    }
}
/// How far a window's shadow reaches past its rectangle, in logical pixels.
const SHADOW_REACH: f64 = 20.0;

/// Whether a window assigned to `assigned` and drawn at `visual` shows on `output`. It always
/// shows on its own output, and on any other output that it or its shadow overlaps.
pub(crate) fn shows_on(
    policy: &floaters_core::WindowManager,
    assigned: floaters_core::OutputId,
    visual: crate::animations::VisualRect,
    output: floaters_core::OutputId,
) -> bool {
    if assigned == output {
        return true;
    }
    let Some(bounds) = policy.output_bounds(output) else {
        return false;
    };
    let (x, y) = (f64::from(bounds.x()), f64::from(bounds.y()));
    let (w, h) = (f64::from(bounds.width()), f64::from(bounds.height()));
    visual.x - SHADOW_REACH < x + w
        && visual.x + visual.w + SHADOW_REACH > x
        && visual.y - SHADOW_REACH < y + h
        && visual.y + visual.h + SHADOW_REACH > y
}

/// Whether a window with geometry `rect`, its title bar or its shadow overlaps `area`.
pub(crate) fn reaches(rect: floaters_core::Rect, area: floaters_core::Rect) -> bool {
    let reach = SHADOW_REACH + f64::from(TITLE_HEIGHT);
    let (x, y) = (f64::from(rect.x()), f64::from(rect.y()));
    let (w, h) = (f64::from(rect.width()), f64::from(rect.height()));
    let (ax, ay) = (f64::from(area.x()), f64::from(area.y()));
    let (aw, ah) = (f64::from(area.width()), f64::from(area.height()));
    x - reach < ax + aw && x + w + reach > ax && y - reach < ay + ah && y + h + reach > ay
}

pub(crate) fn title_height(surface: &crate::window::WindowSurface, placement: Placement) -> i32 {
    let decorated = match surface {
        crate::window::WindowSurface::Wayland(surface) => surface.current_state().decoration_mode == Some(smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode::ServerSide),
        crate::window::WindowSurface::X11 { window, .. } => !window.is_decorated(),
    };
    if placement == Placement::Fullscreen || !decorated {
        0
    } else {
        TITLE_HEIGHT
    }
}
pub(crate) fn surface_geometry(surface: &WlSurface) -> Rectangle<i32, Logical> {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<SurfaceCachedState>()
            .current()
            .geometry
    })
    .unwrap_or_else(|| smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0)))
}
/// Global origin of `window`'s XDG window geometry, from which its popups are positioned.
pub(crate) fn window_geometry_origin(
    window: &ManagedWindow,
    rect: Rect,
    placement: Placement,
) -> Point<i32, Logical> {
    (
        rect.x(),
        rect.y()
            .saturating_add(title_height(&window.surface, placement)),
    )
        .into()
}
pub(crate) fn content_origin(
    window: &ManagedWindow,
    rect: Rect,
    placement: Placement,
) -> Point<i32, Logical> {
    let geometry = surface_geometry(window.surface.wl_surface());
    let origin = window_geometry_origin(window, rect, placement);
    (
        origin.x.saturating_sub(geometry.loc.x),
        origin.y.saturating_sub(geometry.loc.y),
    )
        .into()
}
pub(crate) fn content_size_matches(
    window: &ManagedWindow,
    rect: Rect,
    placement: Placement,
) -> bool {
    let content = surface_geometry(window.surface.wl_surface());
    let width = i32::try_from(rect.width()).expect("validated width");
    let height = i32::try_from(rect.height())
        .expect("validated height")
        .saturating_sub(title_height(&window.surface, placement))
        .max(1);
    content.size == (width, height).into()
}

pub(crate) fn window_content_viewport(
    animations: &crate::animations::Animations,
    managed: &ManagedWindow,
    window: &floaters_core::Window,
    now: std::time::Instant,
) -> Option<Rect> {
    animations.content_viewport(window.id(), now).or_else(|| {
        let rect = window.geometry();
        // A client can commit its final layout after the decoration animation has finished.
        (animations.keeps_native_content(window.id())
            && !content_size_matches(managed, rect, window.placement()))
        .then_some(rect)
    })
}

pub(crate) fn surface_elements(
    renderer: &mut VulkanRenderer,
    surface: &WlSurface,
    position: Point<i32, Logical>,
    scale: (f64, f64),
    kind: Kind,
) -> Vec<SceneElement> {
    render_elements_from_surface_tree::<VulkanRenderer, WaylandSurfaceRenderElement<VulkanRenderer>>(renderer, surface, position.to_physical(1), 1.0, 1.0, kind).into_iter().map(|element| RescaleRenderElement::from_element(element, position.to_physical(1), scale).into()).collect()
}

fn crop_element(element: std::rc::Rc<SceneElement>, bounds: Rect) -> Option<SceneElement> {
    let element = crate::animations::MotionElement::new(element, bounds, bounds.into(), (0, 0));
    CropRenderElement::from_element(
        element,
        1.0,
        Rectangle::new(
            (bounds.x(), bounds.y()).into(),
            (
                i32::try_from(bounds.width()).expect("validated content width"),
                i32::try_from(bounds.height()).expect("validated content height"),
            )
                .into(),
        ),
    )
    .map(Into::into)
}

/// Elements of one window; `shadows` is false while the output suspends optional effects.
pub(crate) fn window_snapshot(
    renderer: &mut VulkanRenderer,
    managed: &mut ManagedWindow,
    window: &floaters_core::Window,
    viewport: Option<Rect>,
    focused: bool,
    hover: Option<crate::actions::Action>,
    shadows: bool,
) -> crate::animations::Snapshot {
    let rect = viewport.unwrap_or(window.geometry());
    let placement = window.placement();
    let title_height = title_height(&managed.surface, placement);
    let mut elements = surface_elements(
        renderer,
        managed.surface.wl_surface(),
        content_origin(managed, rect, placement),
        (1.0, 1.0),
        Kind::Unspecified,
    );
    if viewport.is_some()
        || placement == Placement::Maximized
        || !content_size_matches(managed, rect, placement)
    {
        let content = u32::try_from(title_height)
            .ok()
            .and_then(|title| rect.height().checked_sub(title))
            .and_then(|height| {
                Rect::new(
                    rect.x(),
                    rect.y().saturating_add(title_height),
                    rect.width(),
                    height,
                )
                .ok()
            });
        elements = content.map_or_else(Vec::new, |bounds| {
            edges::native_content_elements(
                elements,
                bounds,
                surface_geometry(managed.surface.wl_surface()).size,
            )
        });
    }
    let mut rc_elements: Vec<std::rc::Rc<SceneElement>> =
        Vec::with_capacity(elements.len() + if title_height > 0 { 3 } else { 0 });
    rc_elements.extend(elements.into_iter().map(std::rc::Rc::new));
    if title_height > 0 {
        managed.surface.with_title(|title| {
            managed.decoration.push_rc_elements(
                renderer,
                title,
                rect,
                focused,
                placement,
                hover,
                shadows,
                &mut rc_elements,
            );
        });
    }
    let mut buffers = Vec::new();
    retain_buffers(managed.surface.wl_surface(), &mut buffers);
    crate::animations::Snapshot {
        elements: rc_elements,
        buffers,
        rect: Some(rect),
    }
}
#[derive(Clone)]
pub(crate) struct SurfaceBuffer {
    pub(crate) surface: WlSurface,
    pub(crate) buffer: Buffer,
}
pub(crate) fn partition_buffers(
    guards: Vec<SurfaceBuffer>,
    states: &RenderElementStates,
) -> (Vec<Buffer>, Vec<Buffer>) {
    let mut scanout = Vec::new();
    let mut rendering = Vec::new();
    for guard in guards {
        if let Some(state) = states.element_render_state(&guard.surface) {
            match state.presentation_state {
                smithay::backend::renderer::element::RenderElementPresentationState::ZeroCopy => scanout.push(guard.buffer),
                smithay::backend::renderer::element::RenderElementPresentationState::Rendering { .. } => rendering.push(guard.buffer),
                smithay::backend::renderer::element::RenderElementPresentationState::Skipped => {}
            }
        }
    }
    (scanout, rendering)
}
pub(crate) fn retain_buffers(surface: &WlSurface, buffers: &mut Vec<SurfaceBuffer>) {
    with_surfaces_surface_tree(surface, |surface, states| {
        if let Some(renderer_state) = states.data_map.get::<RendererSurfaceStateUserData>()
            && let Ok(renderer_state) = renderer_state.lock()
            && let Some(buffer) = renderer_state.buffer()
        {
            buffers.push(SurfaceBuffer {
                surface: surface.clone(),
                buffer: buffer.clone(),
            });
        }
    });
}
pub(crate) fn cursor_elements(
    renderer: &mut VulkanRenderer,
    image: &smithay::input::pointer::CursorImageStatus,
    cursor_theme: &mut crate::cursor::ThemedCursor,
    pointer_location: Point<f64, Logical>,
    placement: ScenePlacement,
) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>)> {
    let origin = placement.origin;
    let mut elements = Vec::new();
    let mut guards = Vec::new();
    if let smithay::input::pointer::CursorImageStatus::Surface(surface) = image {
        let hotspot = crate::cursor::hotspot(surface);
        if crate::cursor::bounds(image, cursor_theme, pointer_location).is_none() {
            return Ok((elements, guards));
        }
        let pointer = pointer_location.to_i32_round::<i32>();
        let Some(x) = pointer
            .x
            .checked_sub(origin.0)
            .and_then(|x| x.checked_sub(hotspot.x))
        else {
            return Ok((elements, guards));
        };
        let Some(y) = pointer
            .y
            .checked_sub(origin.1)
            .and_then(|y| y.checked_sub(hotspot.y))
        else {
            return Ok((elements, guards));
        };
        let location = (x, y).into();
        elements.extend(surface_elements(
            renderer,
            surface,
            location,
            (1.0, 1.0),
            Kind::Cursor,
        ));
        retain_buffers(surface, &mut guards);
    } else if !matches!(*image, smithay::input::pointer::CursorImageStatus::Hidden) {
        elements.push(
            cursor_theme
                .element(
                    renderer,
                    (
                        pointer_location.x - f64::from(origin.0),
                        pointer_location.y - f64::from(origin.1),
                    )
                        .into(),
                    placement,
                )?
                .into(),
        );
    }
    Ok((elements, guards))
}
/// An element at `location` that shows all of a `buffer` of `pixels` in `size` logical pixels,
/// so a texture rasterized at an output's scale lands 1:1 on its physical pixels.
pub(crate) fn texture_in(
    location: impl Into<Point<f64, smithay::utils::Physical>>,
    buffer: &TextureBuffer<floaters_vulkan::VulkanTexture>,
    pixels: (i32, i32),
    size: (i32, i32),
    kind: Kind,
) -> TextureRenderElement<floaters_vulkan::VulkanTexture> {
    TextureRenderElement::from_texture_buffer(
        location,
        buffer,
        None,
        Some(Rectangle::from_size(
            (f64::from(pixels.0), f64::from(pixels.1)).into(),
        )),
        Some(size.into()),
        kind,
    )
}
/// Elements of a surface tree at `alpha`, for layers mid transition.
fn transitioned_surface_elements(
    renderer: &mut VulkanRenderer,
    surface: &WlSurface,
    position: Point<i32, Logical>,
    alpha: f32,
) -> Vec<SceneElement> {
    render_elements_from_surface_tree::<VulkanRenderer, WaylandSurfaceRenderElement<VulkanRenderer>>(
        renderer,
        surface,
        position.to_physical(1),
        1.0,
        alpha,
        Kind::Unspecified,
    )
    .into_iter()
    .map(|element| {
        RescaleRenderElement::from_element(element, position.to_physical(1), (1.0, 1.0)).into()
    })
    .collect()
}

/// The backdrop of a surface at `location`, clipped to its bounds, and the radius in pixels.
fn blur_region(
    blur: crate::shell_surface::Blur,
    location: Point<i32, Logical>,
    size: smithay::utils::Size<i32, Logical>,
) -> Option<(Rectangle<i32, smithay::utils::Physical>, f32)> {
    use crate::shell_surface::Blur;
    let (surface_width, surface_height) =
        (u32::try_from(size.w).ok()?, u32::try_from(size.h).ok()?);
    let (x, y, width, height, radius) = match blur {
        Blur::Disabled => return None,
        Blur::Surface => (0, 0, surface_width, surface_height, 0),
        Blur::Region {
            x,
            y,
            width,
            height,
            radius,
        } => (
            x.min(surface_width),
            y.min(surface_height),
            width.min(surface_width.saturating_sub(x)),
            height.min(surface_height.saturating_sub(y)),
            radius,
        ),
    };
    if width == 0 || height == 0 {
        return None;
    }
    let x = location.x.checked_add(i32::try_from(x).ok()?)?;
    let y = location.y.checked_add(i32::try_from(y).ok()?)?;
    let (width, height) = (i32::try_from(width).ok()?, i32::try_from(height).ok()?);
    x.checked_add(width)?;
    y.checked_add(height)?;
    let region = Rectangle::new((x, y).into(), (width, height).into());
    let radius = i32::try_from(radius)
        .unwrap_or(i32::MAX)
        .min(width.min(height) / 2);
    #[expect(
        clippy::cast_precision_loss,
        reason = "corner radii are bounded by surface dimensions"
    )]
    let radius = radius as f32;
    Some((region, radius))
}

/// Renders front-to-back `elements` into a new `size` buffer with `clear` background and waits
/// for the GPU, so the clients' buffers they read are free again afterwards.
pub(crate) fn render_offscreen_clear(
    renderer: &mut VulkanRenderer,
    size: smithay::utils::Size<i32, smithay::utils::Physical>,
    elements: &[SceneElement],
    clear: Color32F,
) -> Result<floaters_vulkan::OffscreenBuffer> {
    use smithay::backend::renderer::{
        Bind as _, Offscreen as _, Renderer as _, damage::OutputDamageTracker,
    };
    let mut target: floaters_vulkan::OffscreenBuffer = renderer.create_buffer(
        smithay::backend::allocator::Fourcc::Argb8888,
        (size.w, size.h).into(),
    )?;
    let sync = {
        let mut framebuffer = renderer.bind(&mut target)?;
        let mut tracker =
            OutputDamageTracker::new((size.w, size.h), 1.0, smithay::utils::Transform::Normal);
        tracker
            .render_output(renderer, &mut framebuffer, 0, elements, clear)
            .map_err(|error| anyhow::anyhow!("render offscreen: {error:?}"))?
            .sync
    };
    renderer.wait(&sync)?;
    Ok(target)
}

/// Renders front-to-back `elements` into a new `size` buffer and waits for the GPU, so the
/// clients' buffers they read are free again afterwards.
fn render_offscreen(
    renderer: &mut VulkanRenderer,
    size: smithay::utils::Size<i32, smithay::utils::Physical>,
    elements: &[SceneElement],
) -> Result<floaters_vulkan::OffscreenBuffer> {
    render_offscreen_clear(
        renderer,
        size,
        elements,
        Color32F::new(0.035, 0.045, 0.065, 1.0),
    )
}

pub(crate) struct Scene<'a> {
    pub(crate) policy: &'a floaters_core::WindowManager,
    pub(crate) animations: &'a crate::animations::Animations,
    pub(crate) switcher: &'a mut crate::switcher::WindowSwitcher,
    pub(crate) recovery_prompt: Option<&'a mut crate::responsiveness::Prompt>,
    /// The display confirmation card, drawn above everything on every output.
    pub(crate) confirm: Option<&'a mut crate::confirm::Card>,
    pub(crate) title_font: Option<&'a ab_glyph::FontArc>,
    pub(crate) caption_hover: Option<(floaters_core::WindowId, crate::actions::Action)>,
    pub(crate) layers: &'a [crate::layers::Layer],
    pub(crate) layer_blur: &'a crate::config::schema::LayerBlur,
    /// Whether the output suspends window shadows. Its backdrops learn about suspended live
    /// blur from [`blur::Backdrops::begin`].
    pub(crate) effects_suspended: bool,
    pub(crate) preview: &'a mut crate::preview::Previews,
    pub(crate) windows: &'a mut std::collections::HashMap<floaters_core::WindowId, ManagedWindow>,
    pub(crate) has_popups: bool,
    pub(crate) x11_popups: &'a [crate::xwayland::X11Popup],
    pub(crate) cursor: &'a smithay::input::pointer::CursorImageStatus,
    pub(crate) cursor_theme: &'a mut crate::cursor::ThemedCursor,
    pub(crate) drag_icon: Option<&'a crate::cursor::DragIcon>,
    pub(crate) pointer_location: Point<f64, Logical>,
    pub(crate) stylus: &'a mut crate::stylus::StylusState,
    /// The performance overlay, on the primary output while `--perf-overlay` is set.
    pub(crate) overlay: Option<SceneElement>,
    /// Secure mode, which replaces everything above with the prompt alone.
    pub(crate) secure: Option<crate::secure::SecureScene<'a>>,
    /// A screenshot selection, which replaces the desktop with its frozen picture.
    pub(crate) screenshot: Option<&'a mut crate::screenshot::Screenshot>,
}
impl Scene<'_> {
    /// Front-to-back elements of `output_id`, with backdrop damage and occlusion applied
    /// through the output's `backdrops`.
    pub(crate) fn elements(
        mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        backdrops.place(placement);
        if let Some(mut secure) = self.secure.take() {
            if secure.needs_backdrop(output_id) {
                let snapshot = self.secure_snapshot(renderer, output_id, placement);
                secure.set_snapshot(output_id, snapshot);
            }
            return self.secure_elements(renderer, output_id, placement, backdrops, secure);
        }
        if let Some(shot) = self.screenshot.take() {
            return self.screenshot_elements(renderer, output_id, placement, backdrops, shot);
        }
        let (elements, surfaces, guards) =
            self.desktop_elements(renderer, output_id, placement, backdrops, true)?;
        let elements = scaled::wrap(elements, placement);
        let output = self.output_rect(output_id, placement);
        let elements = backdrops.finish(elements, blur::BackdropMode::of(renderer), output);
        Ok((elements, surfaces, guards))
    }

    /// The scene-local rectangle of `output_id`: its logical size at the origin.
    fn output_local(
        &self,
        output_id: floaters_core::OutputId,
    ) -> Option<Rectangle<i32, smithay::utils::Physical>> {
        self.policy.output_bounds(output_id).and_then(|bounds| {
            Some(Rectangle::from_size(
                (
                    i32::try_from(bounds.width()).ok()?,
                    i32::try_from(bounds.height()).ok()?,
                )
                    .into(),
            ))
        })
    }

    /// The desktop area of `output_id` in the physical pixels of a frame drawn with `placement`.
    fn output_rect(
        &self,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
    ) -> Option<Rectangle<i32, smithay::utils::Physical>> {
        let local = self.output_local(output_id)?;
        Some(if placement.is_identity() {
            local
        } else {
            placement.rect(local)
        })
    }

    /// The screenshot overlay of `output_id` above its frozen picture, freezing it first when this
    /// is the output's first frame since the shortcut.
    fn screenshot_elements(
        mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
        shot: &mut crate::screenshot::Screenshot,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let origin = placement.origin;
        if shot.needs_frame(output_id) {
            let frozen = self.screenshot_freeze(renderer, output_id, placement);
            shot.freeze(output_id, frozen);
        }
        let bounds = self
            .policy
            .output_bounds(output_id)
            .context("the output has no bounds")?;
        let (mut elements, mut surfaces, mut guards) = self.cursors(renderer, placement)?;
        let (overlay, frozen) = shot.elements(output_id, bounds, self.pointer_location, origin);
        elements.extend(overlay);
        if !frozen {
            let (desktop, desktop_surfaces, desktop_guards) =
                self.desktop_elements(renderer, output_id, placement, backdrops, false)?;
            elements.extend(desktop);
            surfaces.extend(desktop_surfaces);
            guards.extend(desktop_guards);
        }
        let elements = scaled::wrap(elements, placement);
        let output = self.output_rect(output_id, placement);
        let elements = backdrops.finish(elements, blur::BackdropMode::of(renderer), output);
        Ok((elements, surfaces, guards))
    }

    /// The desktop of `output_id` without cursors, rendered into a texture and read back for a
    /// screenshot. Rendering failures leave the picture empty, and the log reports them.
    fn screenshot_freeze(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
    ) -> crate::screenshot::Frozen {
        let result = (|| -> Result<crate::screenshot::Frozen> {
            // The picture starts at the desktop area's corner, whatever the overscan.
            let placement = ScenePlacement {
                offset: (0, 0),
                ..placement
            };
            let output = self
                .output_rect(output_id, placement)
                .context("the output has no bounds")?;
            let logical = self
                .output_local(output_id)
                .context("the output has no bounds")?
                .size;
            let mut backdrops = blur::Backdrops::default();
            backdrops.place(placement);
            let (desktop, _surfaces, guards) =
                self.desktop_elements(renderer, output_id, placement, &mut backdrops, false)?;
            let desktop = scaled::wrap(desktop, placement);
            let elements = backdrops.finish(desktop, blur::BackdropMode::FullDamage, Some(output));
            let target = render_offscreen(renderer, output.size, &elements)?;
            drop(guards);
            let pixels = renderer.readback(&target)?;
            Ok(crate::screenshot::Frozen::new(
                Some(TextureBuffer::from_texture(
                    renderer,
                    target.texture(),
                    1,
                    smithay::utils::Transform::Normal,
                    Some(vec![Rectangle::from_size(
                        (output.size.w, output.size.h).into(),
                    )]),
                )),
                pixels,
                u32::try_from(output.size.w)?,
                u32::try_from(output.size.h)?,
                (logical.w, logical.h),
            ))
        })();
        result.unwrap_or_else(|error| {
            tracing::warn!(%error, "screenshot: freeze the output");
            crate::screenshot::Frozen::new(None, Vec::new(), 0, 0, (0, 0))
        })
    }

    /// The desktop of `output_id` without cursors, blurred and darkened, rendered once into a
    /// texture for secure mode's backdrop. `None` when rendering fails, which the log reports.
    ///
    /// The rendering waits for the GPU, so the clients' buffers it read are free again when
    /// their guards drop.
    fn secure_snapshot(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
    ) -> Option<(TextureBuffer<floaters_vulkan::VulkanTexture>, (i32, i32))> {
        let result = (|| -> Result<(TextureBuffer<floaters_vulkan::VulkanTexture>, (i32, i32))> {
            // The snapshot starts at the desktop area's corner, whatever the overscan.
            let placement = ScenePlacement {
                offset: (0, 0),
                ..placement
            };
            let output = self
                .output_rect(output_id, placement)
                .context("the output has no bounds")?;
            let size = output.size;
            let mut backdrops = blur::Backdrops::default();
            backdrops.place(placement);
            let (desktop, _surfaces, guards) =
                self.desktop_elements(renderer, output_id, placement, &mut backdrops, false)?;
            let desktop = scaled::wrap(desktop, placement);
            // The snapshot's own backdrop is already in physical pixels.
            backdrops.place(ScenePlacement::unscaled(placement.origin));
            let dim = SolidColorBuffer::new(
                (size.w, size.h),
                [0.0, 0.0, 0.0, crate::secure::SNAPSHOT_DIM],
            );
            let (blur_size, passes) = crate::secure::SNAPSHOT_BLUR;
            let settings = floaters_vulkan::BlurSettings::new(
                blur_size,
                passes,
                crate::secure::SNAPSHOT_SATURATION,
                1.0,
                [0.0; 3],
            )?;
            let mut elements: Vec<SceneElement> = vec![
                SolidColorRenderElement::from_buffer(&dim, (0, 0), 1.0, 1.0, Kind::Unspecified)
                    .into(),
            ];
            elements.extend(
                backdrops
                    .element(
                        blur::BackdropKey::SecureSnapshot,
                        output,
                        0.0,
                        settings,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
            elements.extend(desktop);
            let elements = backdrops.finish(elements, blur::BackdropMode::FullDamage, Some(output));
            let target = render_offscreen(renderer, size, &elements)?;
            drop(guards);
            Ok((
                TextureBuffer::from_texture(
                    renderer,
                    target.texture(),
                    1,
                    smithay::utils::Transform::Normal,
                    Some(vec![Rectangle::from_size((size.w, size.h).into())]),
                ),
                (size.w, size.h),
            ))
        })();
        match result {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                tracing::warn!(%error, "secure mode: draw the opaque backdrop instead of a snapshot");
                None
            }
        }
    }

    /// Front-to-back elements of the pointer's cursor and the stylus cursor. The stylus shows the
    /// client's tool cursor surface or the dot, composited either way, so the mouse cursor keeps
    /// the hardware cursor plane.
    fn cursors(
        &mut self,
        renderer: &mut VulkanRenderer,
        placement: ScenePlacement,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let origin = placement.origin;
        let mut surfaces = Vec::new();
        let (mut elements, mut guards) = cursor_elements(
            renderer,
            self.cursor,
            self.cursor_theme,
            self.pointer_location,
            placement,
        )?;
        if !elements.is_empty()
            && let smithay::input::pointer::CursorImageStatus::Surface(surface) = self.cursor
        {
            surfaces.push(surface.clone());
        }
        if let Some((surface, location)) = self.stylus.cursor_surface() {
            if let (Some(x), Some(y)) = (
                location.x.checked_sub(origin.0),
                location.y.checked_sub(origin.1),
            ) {
                elements.extend(surface_elements(
                    renderer,
                    &surface,
                    (x, y).into(),
                    (1.0, 1.0),
                    Kind::Unspecified,
                ));
                retain_buffers(&surface, &mut guards);
                surfaces.push(surface);
            }
        } else if let Some(dot) =
            self.stylus
                .element(renderer, origin, std::time::Instant::now())?
        {
            elements.push(dot);
        }
        Ok((elements, surfaces, guards))
    }

    /// The desktop: windows, layers, popups, the switcher and, with `pointer`, the cursors, the
    /// drag icon and the performance overlay. The caller applies backdrops with
    /// [`blur::Backdrops::finish`].
    #[expect(
        clippy::too_many_lines,
        reason = "desktop scene assembly orders cursors, switcher, layers, popups and windows"
    )]
    pub(crate) fn desktop_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
        pointer: bool,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let origin = placement.origin;
        let scene = self;
        let (mut elements, mut surfaces, mut guards) = if pointer {
            scene.cursors(renderer, placement)?
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        if pointer {
            elements.extend(scene.overlay.take());
        }
        if let Some(card) = scene.confirm.as_mut()
            && let Some(area) = scene.policy.output_bounds(output_id)
            && let Some(element) = card.element(renderer, scene.title_font, area, origin)
        {
            elements.push(element);
        }
        if pointer
            && let Some(icon) = scene.drag_icon
            && let Some(location) = icon.location(scene.pointer_location, origin)
            && icon.bounds(scene.pointer_location).is_some()
        {
            elements.extend(surface_elements(
                renderer,
                &icon.surface,
                location,
                (1.0, 1.0),
                Kind::Unspecified,
            ));
            retain_buffers(&icon.surface, &mut guards);
            surfaces.push(icon.surface.clone());
        }
        let needs_early_windows = scene.switcher.is_open()
            || scene.layers.iter().any(|entry| {
                entry.output == output_id
                    && entry.mapped
                    && entry.surface.namespace() == crate::layers::PICKER_NAMESPACE
            });
        let early_windows = needs_early_windows
            .then(|| scene.window_elements(renderer, output_id, origin, backdrops));
        scene.switcher_elements(
            renderer,
            output_id,
            origin,
            backdrops,
            &mut elements,
            &mut surfaces,
            &mut guards,
        );
        if let Some(prompt) = scene.recovery_prompt.as_mut()
            && prompt.output == output_id
            && let Some(element) = prompt.element(renderer, scene.title_font, origin)
        {
            elements.push(element);
        }
        scene.layer_elements(
            renderer,
            output_id,
            origin,
            true,
            backdrops,
            &mut elements,
            &mut surfaces,
            &mut guards,
        );
        for popup in scene
            .x11_popups
            .iter()
            .rev()
            .filter(|popup| popup.visible(scene.policy, scene.windows))
        {
            let geometry = popup.window.geometry();
            elements.extend(surface_elements(
                renderer,
                &popup.surface,
                geometry.loc - Point::from(origin),
                (1.0, 1.0),
                Kind::Unspecified,
            ));
            retain_buffers(&popup.surface, &mut guards);
            surfaces.push(popup.surface.clone());
        }
        if let Some((window_elements, window_surfaces, window_guards)) = early_windows {
            elements.extend(window_elements);
            surfaces.extend(window_surfaces);
            guards.extend(window_guards);
        } else {
            scene.push_window_elements(
                renderer,
                output_id,
                origin,
                backdrops,
                &mut elements,
                &mut surfaces,
                &mut guards,
            );
        }
        scene.layer_elements(
            renderer,
            output_id,
            origin,
            false,
            backdrops,
            &mut elements,
            &mut surfaces,
            &mut guards,
        );
        Ok((elements, surfaces, guards))
    }

    /// What an output shows in secure mode, front to back: the compositor's default cursor, the
    /// prompt surface where the user moved it, and the backdrop. Client cursor surfaces aren't
    /// drawn, since a client could draw something misleading in them.
    fn secure_elements(
        self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
        mut secure: crate::secure::SecureScene<'_>,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let origin = placement.origin;
        let mut surfaces = Vec::new();
        let (mut elements, mut guards) = cursor_elements(
            renderer,
            &smithay::input::pointer::CursorImageStatus::default_named(),
            self.cursor_theme,
            self.pointer_location,
            placement,
        )?;
        if let Some(prompt) = &secure.prompt
            && let Some(entry) = self.layers.iter().find(|entry| {
                entry.output == output_id && entry.mapped && entry.surface.wl_surface() == prompt
            })
        {
            let location = crate::secure::prompt_location(entry, secure.offset, self.policy);
            elements.extend(surface_elements(
                renderer,
                prompt,
                location - Point::from(origin),
                (1.0, 1.0),
                Kind::Unspecified,
            ));
            retain_buffers(prompt, &mut guards);
            surfaces.push(prompt.clone());
        }
        if let Some(output) = self.output_local(output_id) {
            elements.push(secure.backdrop(output_id, (output.size.w, output.size.h)));
        }
        let elements = scaled::wrap(elements, placement);
        let output = self.output_rect(output_id, placement);
        let elements = backdrops.finish(elements, blur::BackdropMode::of(renderer), output);
        Ok((elements, surfaces, guards))
    }

    /// Appends the Alt+Tab previews and shell overlay, then the blurred backdrop beneath them.
    #[expect(
        clippy::too_many_arguments,
        reason = "appends to the three parallel scene lists built by the caller"
    )]
    fn switcher_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        origin: (i32, i32),
        backdrops: &mut blur::Backdrops,
        elements: &mut Vec<SceneElement>,
        surfaces: &mut Vec<WlSurface>,
        guards: &mut Vec<SurfaceBuffer>,
    ) {
        let (switcher_elements, switcher_surfaces, switcher_buffers) = self.switcher.elements(
            renderer,
            self.policy,
            self.windows,
            self.layers,
            output_id,
            origin,
        );
        elements.extend(switcher_elements);
        if let Some(settings) = self.layer_blur.settings()
            && let Some((bounds, radius)) = self.switcher.backdrop(output_id, origin)
        {
            elements.extend(
                backdrops
                    .element(blur::BackdropKey::Switcher, bounds, radius, settings, 1.0)
                    .map(SceneElement::from),
            );
        }
        surfaces.extend(switcher_surfaces);
        guards.extend(switcher_buffers);
    }

    fn window_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        origin: (i32, i32),
        backdrops: &mut blur::Backdrops,
    ) -> (Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>) {
        let mut elements = Vec::new();
        let mut surfaces = Vec::new();
        let mut guards = Vec::new();
        self.push_window_elements(
            renderer,
            output_id,
            origin,
            backdrops,
            &mut elements,
            &mut surfaces,
            &mut guards,
        );
        (elements, surfaces, guards)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "appends directly into the caller's scene element, surface and buffer lists"
    )]
    fn push_window_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        origin: (i32, i32),
        backdrops: &mut blur::Backdrops,
        elements: &mut Vec<SceneElement>,
        surfaces: &mut Vec<WlSurface>,
        guards: &mut Vec<SurfaceBuffer>,
    ) {
        let now = std::time::Instant::now();
        for id in self.animations.stack().rev() {
            self.animations
                .departing(self.policy, id, output_id, origin, now, elements, guards);
            let Some(window) = self.policy.window(id) else {
                continue;
            };
            let rect = window.geometry();
            let visual = self.animations.rect(window.id(), rect, now);
            if !self.policy.is_visible(window.id())
                || !shows_on(self.policy, window.output(), visual, output_id)
            {
                continue;
            }
            let Some(managed) = self.windows.get_mut(&window.id()) else {
                continue;
            };
            if self.has_popups {
                let popup_origin =
                    window_geometry_origin(managed, rect, window.placement()) - Point::from(origin);
                for (popup, offset) in
                    PopupManager::popups_for_surface(managed.surface.wl_surface())
                {
                    elements.extend(surface_elements(
                        renderer,
                        popup.wl_surface(),
                        popup_origin + offset - popup.geometry().loc,
                        (1.0, 1.0),
                        Kind::Unspecified,
                    ));
                    retain_buffers(popup.wl_surface(), guards);
                    surfaces.push(popup.wl_surface().clone());
                }
            }
            let viewport = window_content_viewport(self.animations, managed, window, now);
            let snapshot = window_snapshot(
                renderer,
                managed,
                window,
                viewport,
                self.policy.focused() == Some(managed.id),
                self.caption_hover
                    .filter(|(id, _)| *id == window.id())
                    .map(|(_, action)| action),
                !self.effects_suspended,
            );
            let source = snapshot.rect.expect("live snapshot has window bounds");
            let visual = if viewport.is_some() {
                crate::animations::VisualRect {
                    opacity: visual.opacity,
                    ..source.into()
                }
            } else {
                visual
            };
            elements.extend(snapshot.elements.iter().map(|element| {
                crate::animations::MotionElement::new(
                    std::rc::Rc::clone(element),
                    source,
                    visual,
                    origin,
                )
                .into()
            }));
            guards.extend(snapshot.buffers.iter().cloned());
            managed.snapshot = snapshot;
            surfaces.push(managed.surface.wl_surface().clone());
            if let Some(preview) = &self.animations.tiling_preview
                && preview.id == id
            {
                elements.extend(preview.elements(
                    output_id,
                    origin,
                    now,
                    self.layer_blur.settings(),
                    backdrops,
                ));
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "appends directly into the caller's scene element, surface and buffer lists"
    )]
    fn layer_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        origin: (i32, i32),
        foreground: bool,
        backdrops: &mut blur::Backdrops,
        elements: &mut Vec<SceneElement>,
        surfaces: &mut Vec<WlSurface>,
        guards: &mut Vec<SurfaceBuffer>,
    ) {
        let settings = self.layer_blur.settings();
        let motion = self.animations.settings();
        let now = std::time::Instant::now();
        let mut previous_preview_ids = if foreground && !self.preview.ids.is_empty() {
            std::mem::take(&mut self.preview.ids)
        } else {
            std::collections::HashMap::new()
        };
        for kind in crate::layers::layer_kinds(foreground) {
            for entry in self.layers.iter().rev().filter(|entry| {
                entry.output == output_id
                    && !entry.is_prompt
                    && entry.layer_kind == kind
                    && crate::layers::layer_visible(entry, self.policy)
            }) {
                let visual = entry.visual(motion, now);
                let location = entry.location + Point::from((0, visual.y_offset));
                // Previews sit above the picker's own surface; the list is front to back.
                if entry.surface.namespace() == crate::layers::PICKER_NAMESPACE {
                    for (window, slot, opacity) in crate::preview::picker_slots(entry, location) {
                        let Some(id) = self
                            .windows
                            .values()
                            .find(|candidate| candidate.external_id == window)
                            .map(|candidate| candidate.id)
                        else {
                            continue;
                        };
                        crate::switcher::thumbnail::push_live_thumbnail(
                            renderer,
                            self.policy,
                            self.windows,
                            id,
                            slot,
                            origin,
                            visual.alpha * opacity,
                            &mut previous_preview_ids,
                            &mut self.preview.ids,
                            elements,
                            surfaces,
                            guards,
                        );
                    }
                }
                elements.extend(transitioned_surface_elements(
                    renderer,
                    entry.surface.wl_surface(),
                    location - Point::from(origin),
                    visual.alpha,
                ));
                if let Some(settings) = settings
                    && visual.blur > 0.02
                    && self
                        .layer_blur
                        .namespaces
                        .iter()
                        .any(|namespace| namespace == entry.surface.namespace())
                {
                    let surface_effects = crate::shell_surface::effects(entry.surface.wl_surface());
                    if surface_effects.blur != crate::shell_surface::Blur::Disabled {
                        let bbox = entry.surface.bbox();
                        let local = location + bbox.loc - Point::from(origin);
                        if let Some((region, radius)) =
                            blur_region(surface_effects.blur, local, bbox.size)
                        {
                            let key = blur::BackdropKey::Layer(
                                smithay::reexports::wayland_server::Resource::id(
                                    entry.surface.wl_surface(),
                                ),
                            );
                            elements.extend(
                                backdrops
                                    .element(key, region, radius, settings, visual.blur)
                                    .map(SceneElement::from),
                            );
                        }
                    }
                }
                retain_buffers(entry.surface.wl_surface(), guards);
                surfaces.push(entry.surface.wl_surface().clone());
            }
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
impl State {
    #[expect(
        clippy::too_many_lines,
        reason = "admission, cursor updates and the scene of every output share one pass"
    )]
    pub(crate) fn render(&mut self) -> Result<bool> {
        if !self.deferred_acquires.is_empty() && !self.has_pending_flip() {
            self.service_deferred_acquires();
        }
        let now = Duration::from(self.clock.now());
        self.service_commit_timing_and_fifo(now);
        let Some(backend) = &mut self.backend else {
            return Ok(false);
        };
        if !backend.active {
            return Ok(false);
        }
        backend.retire_submissions()?;
        let now = Duration::from_micros(self.clock.now().as_micros());
        let output_count = backend.outputs.len();
        let any_due = backend.outputs.iter().any(|output| {
            output.prepared_commit_at(now).is_some_and(|at| at <= now)
                || output.schedule.can_render(now)
                || (self.drag_icon.is_some() && output.schedule.cursor_dirty())
                || output.latency.enabled
                || !output.rendering_buffers.is_empty()
                || output.prepared.is_some()
                || output.timing.is_some()
        });
        if !any_due {
            self.fifo.prune();
            return Ok(false);
        }
        self.sync_surface_outputs();
        let Some(backend) = &self.backend else {
            return Ok(false);
        };
        let mut did_work = false;
        let multi_order = (output_count > 1).then(|| {
            crate::scheduling::admission_order(backend.outputs.iter().enumerate().map(
                |(index, output)| (index, output.last_rendered, output.schedule.deadline(now)),
            ))
        });
        let mut caption_hover: Option<Option<(floaters_core::WindowId, crate::actions::Action)>> =
            None;
        let mut fifo_signaled = Vec::new();
        for step in 0..output_count {
            let index = multi_order.as_ref().map_or(step, |order| order[step]);
            if self.input_pending {
                self.poll_input()?;
            }
            let now = Duration::from_micros(self.clock.now().as_micros());
            let (output_id, allow_tearing) = {
                let Some(backend) = &self.backend else {
                    break;
                };
                let Some(output) = backend.outputs.get(index) else {
                    continue;
                };
                (
                    output.id,
                    !output.vrr && !output.modeset_pending && self.output_allows_tearing(output.id),
                )
            };
            let pre_release_target = {
                let Some(backend) = &mut self.backend else {
                    break;
                };
                let Some(output) = backend.outputs.get_mut(index) else {
                    continue;
                };
                output.schedule.set_tearing(allow_tearing);
                if !output.vrr && !allow_tearing && output.schedule.desktop_due(now) {
                    output.schedule.target(now)
                } else {
                    None
                }
            };
            if let Some(target) = pre_release_target {
                self.release_commit_timing_for_output(output_id, target);
            }
            let Some(backend) = &mut self.backend else {
                break;
            };
            let primary =
                crate::overlay::primary(backend.outputs.iter().map(|output| output.origin));
            let Some(output) = backend.outputs.get_mut(index) else {
                continue;
            };
            output.retire_buffers_and_timing(now);
            if self.drag_icon.is_some() && output.schedule.cursor_dirty() {
                output.schedule.set_cursor_plane(false);
                output.schedule.request();
            }
            if output.latency.enabled {
                output.latency.report(now, &output.output.name());
            }
            output.advance_prepared(
                &mut backend.renderer,
                &self.cursor,
                &mut self.cursor_theme,
                (self.pointer_location, self.pointer_sample),
                self.drag_icon.is_some(),
                now,
                &mut fifo_signaled,
            )?;
            if !output.schedule.can_render(now) {
                continue;
            }
            if output.schedule.cursor_due(now)
                && self.drag_icon.is_none()
                && (!output.schedule.desktop_due(now) || output.prepared.is_some())
                && output.update_cursor(
                    &mut backend.renderer,
                    &self.cursor,
                    &mut self.cursor_theme,
                    self.pointer_location,
                    self.pointer_sample,
                    now,
                    &mut fifo_signaled,
                )?
            {
                did_work = true;
                continue;
            }
            if !output.schedule.desktop_due(now) {
                continue;
            }
            if !backend.renderer.has_submission_capacity() {
                output.schedule.wait_for_capacity();
                continue;
            }
            let hover = *caption_hover.get_or_insert_with(|| self.caption_hover());
            let Some(backend) = &mut self.backend else {
                break;
            };
            let Some(output) = backend.outputs.get_mut(index) else {
                continue;
            };
            output.last_rendered = now;
            let render_started = std::time::Instant::now();
            let overlay = match self.overlay.as_mut() {
                Some(overlay) if index == primary => overlay.element(
                    &mut backend.renderer,
                    self.title_font.as_ref(),
                    &output.perf,
                    output.schedule.interval(),
                    now,
                ),
                _ => None,
            };
            let capture_active = self.capture.has_sessions();
            let has_fifo = !self.fifo.is_empty();
            did_work = true;
            if let Err(error) = output.render_scene(
                &mut backend.renderer,
                Scene {
                    policy: &self.policy,
                    animations: &self.animations,
                    switcher: &mut self.switcher,
                    recovery_prompt: self.recovery_prompt.as_mut(),
                    confirm: self.confirm.as_mut(),
                    title_font: self.title_font.as_ref(),
                    caption_hover: hover,
                    layers: &self.layers,
                    effects_suspended: output.effects.suspended(),
                    layer_blur: self
                        .config
                        .as_ref()
                        .map_or(&crate::config::schema::DEFAULT_LAYER_BLUR, |config| {
                            &config.active().layer_blur
                        }),
                    preview: &mut self.preview,
                    windows: &mut self.windows,
                    has_popups: !self.tracked_popups.is_empty(),
                    x11_popups: &self.xwayland.popups,
                    cursor: &self.cursor,
                    cursor_theme: &mut self.cursor_theme,
                    drag_icon: self.drag_icon.as_ref(),
                    pointer_location: self.pointer_location,
                    stylus: &mut self.stylus,
                    secure: self.secure.scene(),
                    screenshot: self.screenshot.as_mut(),
                    overlay,
                },
                self.pointer_sample,
                now,
                render_started,
                &self.clock,
                &self.handle,
                allow_tearing,
                capture_active,
                has_fifo,
                &mut fifo_signaled,
            ) {
                output.cancel_prepared();
                output.retry_session_frame(error, now)?;
            } else {
                let commit_now = Duration::from_micros(self.clock.now().as_micros());
                output.advance_prepared(
                    &mut backend.renderer,
                    &self.cursor,
                    &mut self.cursor_theme,
                    (self.pointer_location, self.pointer_sample),
                    self.drag_icon.is_some(),
                    commit_now,
                    &mut fifo_signaled,
                )?;
            }
        }
        self.finish_blocker_clears(fifo_signaled);
        self.fifo.prune();
        Ok(did_work)
    }
    pub(crate) fn vblank(&mut self, crtc: crtc::Handle, metadata: Option<DrmEventMetadata>) {
        self.non_drag_event = true;
        let Some(backend) = &mut self.backend else {
            return;
        };
        if !backend.renderer.is_idle() {
            let _ = backend.retire_submissions();
        }
        let Some(output) = backend
            .outputs
            .iter_mut()
            .find(|output| output.scanout.crtc() == crtc)
        else {
            return;
        };
        let timestamp = metadata.and_then(|metadata| match metadata.time {
            smithay::backend::drm::DrmEventTime::Monotonic(time) => Some(time),
            smithay::backend::drm::DrmEventTime::Realtime(_) => None,
        });
        // Display timestamps identify vblank timing, not whether this ordered page-flip event completed our commit.
        if !output.schedule.pending() {
            return;
        }
        output.observe_committed_readiness();
        let tearing_flip = std::mem::take(&mut output.tearing_flip);
        if let Some(timing) = &mut output.timing
            && let Some(timestamp) = timestamp
        {
            output.latency.record(
                crate::latency::Metric::Presentation,
                timestamp.saturating_sub(timing.sampled),
            );
            let missed = !output.cursor_only
                && !tearing_flip
                && timing.target.is_some_and(|target| {
                    timestamp > target.saturating_add(Duration::from_millis(1))
                });
            if missed {
                output.latency.missed();
            }
            output
                .latency
                .frame(&output.output.name(), timing, timestamp, missed);
        }
        match output.scanout.frame_submitted() {
            Ok(Some(feedback)) => {
                present_vblank_feedback(output, feedback, metadata, tearing_flip, self.clock.now());
            }
            Ok(None) => {
                output.schedule.completed(None, None);
            }
            Err(error) => {
                tracing::error!(?error, "KMS completion failed");
                output.cancel_prepared();
                output.schedule.reset();
            }
        }
        self.service_deferred_acquires();
    }
}

fn present_vblank_feedback(
    output: &mut NativeOutput,
    mut feedback: OutputPresentationFeedback,
    metadata: Option<DrmEventMetadata>,
    tearing_flip: bool,
    fallback_now: smithay::utils::Time<Monotonic>,
) {
    let timestamp = metadata.and_then(|metadata| match metadata.time {
        smithay::backend::drm::DrmEventTime::Monotonic(time) => Some(time),
        smithay::backend::drm::DrmEventTime::Realtime(_) => None,
    });
    let vsync_flag = if tearing_flip {
        wp_presentation_feedback::Kind::empty()
    } else {
        wp_presentation_feedback::Kind::Vsync
    };
    let (time, seq, flags) = match metadata {
        Some(DrmEventMetadata {
            time: smithay::backend::drm::DrmEventTime::Monotonic(time),
            sequence,
        }) => (
            smithay::utils::Time::<Monotonic>::from(time),
            u64::from(sequence),
            vsync_flag
                | wp_presentation_feedback::Kind::HwClock
                | wp_presentation_feedback::Kind::HwCompletion,
        ),
        _ => (fallback_now, 0, vsync_flag),
    };
    let refresh = output
        .output
        .current_mode()
        .and_then(|mode| u64::try_from(mode.refresh).ok())
        .filter(|rate| *rate > 0)
        .map_or(Refresh::Unknown, |rate| {
            Refresh::fixed(Duration::from_nanos(1_000_000_000_000 / rate))
        });
    feedback.presented(time, refresh, seq, flags);
    if !output.cursor_only {
        output.displayed_buffers = std::mem::take(&mut output.pending_buffers);
    }
    let timing = output.timing.take();
    if timing.as_ref().is_some_and(|timing| timing.trial_card) {
        output.card_frames = output.card_frames.saturating_add(1);
    }
    if !output.cursor_only
        && let Some(timing) = &timing
    {
        let wait = if timing.fenced && !timing.watched_sync {
            timing.gpu.or(timing.readiness).unwrap_or_default()
        } else {
            timing.readiness.unwrap_or_default()
        };
        output.schedule.observe_frame_cost(
            timing
                .rendered
                .saturating_add(wait)
                .saturating_add(timing.commit_cpu.unwrap_or_default()),
        );
    }
    let interval = output
        .output
        .current_mode()
        .and_then(|mode| u64::try_from(mode.refresh).ok())
        .filter(|refresh| *refresh > 0)
        .map(|refresh| Duration::from_nanos(1_000_000_000_000 / refresh));
    if let Some(frame) = output
        .schedule
        .completed((!tearing_flip).then_some(timestamp).flatten(), interval)
        && let (Some(timestamp), Some(timing)) = (timestamp, &timing)
    {
        output.perf.presented(timestamp, frame, timing);
    }
}

impl crate::backend::NativeBackend {
    fn retire_submissions(&mut self) -> Result<()> {
        if !self.renderer.is_idle() {
            self.renderer.reap().context("retire Vulkan submissions")?;
        }
        if self.renderer.has_submission_capacity() {
            for output in &mut self.outputs {
                output.schedule.capacity_available();
            }
        }
        for timing in self.renderer.take_timings() {
            if let Some(output) = self
                .outputs
                .iter_mut()
                .find(|output| output.last_submission_id == timing.id)
                && let Some(execution) = timing.execution
            {
                output
                    .latency
                    .record(crate::latency::Metric::GpuExecution, execution);
                let frame = output
                    .prepared
                    .as_mut()
                    .map(|frame| &mut frame.timing)
                    .into_iter()
                    .chain(output.timing.as_mut())
                    .find(|frame| frame.submission_id == timing.id);
                if let Some(frame) = frame {
                    frame.gpu = Some(execution);
                }
            }
        }
        self.retired_buffers.retain(|(sync, _)| !sync.is_reached());
        Ok(())
    }
}

impl NativeOutput {
    /// When to queue the prepared frame, `None` while a flip is pending or no frame is
    /// prepared. A finished frame goes at once unless it carries the hardware cursor: going
    /// early would not show it sooner, so it waits for
    /// [`crate::scheduling::Schedule::commit_at`] and samples the cursor at the same phase as
    /// cursor-only flips. An unfinished frame goes with its render fence at that same point
    /// when KMS accepts fences. Until then it waits in userspace, where its hardware cursor can
    /// still be refreshed; after it, a userspace wakeup and commit could miss the refresh the
    /// GPU itself would make. While frames take longer than a refresh,
    /// [`crate::scheduling::Schedule::hold_fenced_commit`] keeps them in userspace until they
    /// are ready.
    pub(crate) fn prepared_commit_at(&self, now: Duration) -> Option<Duration> {
        let frame = self.prepared.as_ref()?;
        if self.schedule.pending() {
            return None;
        }
        let ready = frame
            .timing
            .sync
            .as_ref()
            .is_none_or(smithay::backend::renderer::sync::SyncPoint::is_reached);
        if !frame.hardware_cursor || frame.allow_tearing {
            if ready || (self.scanout.supports_fencing() && !self.schedule.hold_fenced_commit()) {
                return Some(now);
            }
            return None;
        }
        if !ready && (!self.scanout.supports_fencing() || self.schedule.hold_fenced_commit()) {
            return None;
        }
        Some(self.schedule.commit_at(frame.timing.target, now))
    }

    /// Feeds one frame's render wait to the overlap policy and to effect suspension.
    fn observe_render_wait(&mut self, wait: Duration) {
        self.schedule.observe_render_wait(wait);
        if let Some(suspended) =
            self.effects
                .observe(wait, self.schedule.interval(), std::time::Instant::now())
        {
            tracing::info!(
                output = %self.output.name(),
                suspended,
                wait_us = u64::try_from(wait.as_micros()).unwrap_or(u64::MAX),
                "backdrop blur suspension changed with composition speed"
            );
            self.schedule.request_damage();
        }
    }

    /// The pointer position as `(x, y)` when it lies on this output, for cursor cadence tracking.
    fn shown_cursor(&self, pointer: Point<f64, Logical>) -> Option<(f64, f64)> {
        let area = self.mapping()?.area;
        let x = pointer.x - f64::from(area.x());
        let y = pointer.y - f64::from(area.y());
        ((0.0..f64::from(area.width())).contains(&x)
            && (0.0..f64::from(area.height())).contains(&y))
        .then_some((pointer.x, pointer.y))
    }
    /// Records the committed frame's readiness once its fence is first seen signaled.
    fn observe_committed_readiness(&mut self) {
        let committed = self.timing.as_mut().and_then(|timing| {
            let readiness = timing.ready()?;
            let wait = if timing.fenced && !timing.watched_sync {
                timing.gpu.unwrap_or(readiness)
            } else {
                readiness
            };
            Some((wait, readiness, timing.fenced))
        });
        if let Some((wait, readiness, fenced)) = committed {
            if fenced {
                self.observe_render_wait(wait);
            }
            self.latency
                .record(crate::latency::Metric::FenceReady, readiness);
        }
    }
    fn retire_buffers_and_timing(&mut self, now: Duration) {
        self.rendering_buffers
            .retain(|(sync, _)| !sync.is_reached());
        self.observe_committed_readiness();
        let prepared = self
            .prepared
            .as_mut()
            .and_then(|frame| frame.timing.ready());
        if let Some(readiness) = prepared {
            if self
                .prepared_commit_at(now)
                .is_some_and(|commit_at| commit_at > now)
            {
                self.schedule.held();
            }
            self.observe_render_wait(readiness);
            self.latency
                .record(crate::latency::Metric::FenceReady, readiness);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal per-output prepared-frame submission helper"
    )]
    fn advance_prepared(
        &mut self,
        renderer: &mut VulkanRenderer,
        cursor: &smithay::input::pointer::CursorImageStatus,
        cursor_theme: &mut crate::cursor::ThemedCursor,
        pointer: (Point<f64, Logical>, Option<Duration>),
        drag_icon: bool,
        now: Duration,
        fifo_signaled: &mut Vec<smithay::reexports::wayland_server::Client>,
    ) -> Result<()> {
        if self
            .prepared_commit_at(now)
            .is_some_and(|commit_at| commit_at <= now)
        {
            if self
                .prepared
                .as_ref()
                .is_some_and(|frame| frame.hardware_cursor)
            {
                let (elements, _) = cursor_elements(
                    renderer,
                    cursor,
                    cursor_theme,
                    pointer.0,
                    ScenePlacement::unscaled(self.placement().origin),
                )?;
                let refreshed = !drag_icon
                    && elements.len() == 1
                    && self.scanout.refresh_prepared_cursor(renderer, &elements[0]);
                if refreshed {
                    let shown = self.shown_cursor(pointer.0);
                    if let Some(frame) = &mut self.prepared {
                        frame.timing.cursor = shown;
                    }
                    self.send_cursor_frames(cursor, now, fifo_signaled);
                } else {
                    // A cursor that hid, left this output or now travels with a drag icon is
                    // removed. One the plane cannot show stays as prepared until the next
                    // frame renders it: an outdated image beats a refresh without a cursor.
                    if drag_icon || elements.is_empty() {
                        self.scanout.clear_prepared_cursor();
                        if let Some(frame) = &mut self.prepared {
                            frame.hardware_cursor = false;
                        }
                    }
                    self.schedule.request_damage();
                }
            }
            if let Some(sample) = pointer.1 {
                self.latency.record(
                    crate::latency::Metric::PointerAge,
                    now.saturating_sub(sample),
                );
            }
            if let Err(error) = self.submit_prepared(now) {
                self.retry_session_frame(error, now)?;
            }
        }
        Ok(())
    }

    pub(crate) fn cancel_prepared(&mut self) {
        if let Some(mut frame) = self.prepared.take() {
            frame.feedback.discarded();
            self.scanout.discard_prepared_frame();
            self.schedule.cancel_render();
        }
    }

    fn submit_prepared(&mut self, now: Duration) -> Result<()> {
        let Some(frame) = self.prepared.take() else {
            return Ok(());
        };
        let fenced = frame
            .timing
            .sync
            .as_ref()
            .is_some_and(|sync| !sync.is_reached());
        let allow_tearing = frame.allow_tearing && !self.vrr && !self.modeset_pending;
        let commit_started = std::time::Instant::now();
        let tearing_used = match self
            .scanout
            .queue_frame_with_tearing(frame.feedback, allow_tearing)
        {
            Ok(tearing_used) => tearing_used,
            Err(error) => {
                self.scanout.discard_prepared_frame();
                self.schedule.cancel_render();
                return Err(anyhow::Error::new(error).context("queue ready KMS frame"));
            }
        };
        self.tearing_flip = tearing_used;
        self.pending_buffers = frame.buffers;
        if std::mem::take(&mut self.modeset_pending) {
            if self.vrr_hold == crate::backend::VrrHold::Modeset {
                self.vrr_hold = crate::backend::VrrHold::Until(
                    std::time::Instant::now() + std::time::Duration::from_secs(1),
                );
                self.schedule.request_damage();
            }
            tracing::info!(
                output = %self.output.name(),
                elapsed_us = u64::try_from(commit_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                "modeset committed"
            );
        }
        let mut timing = frame.timing;
        timing.committed = Some(now);
        timing.commit_cpu = Some(commit_started.elapsed());
        timing.fenced = fenced;
        self.timing = Some(timing);
        self.cursor_only = false;
        self.schedule.set_cursor_plane(frame.hardware_cursor);
        self.schedule.submitted();
        self.schedule.flip_started(now);
        Ok(())
    }

    fn retry_session_frame(&mut self, error: anyhow::Error, now: Duration) -> Result<()> {
        if !crate::backend::session_interrupted(&error) {
            return Err(error);
        }
        tracing::warn!(?error, output = %self.output.name(), "DRM access interrupted; deferring frame during session switch");
        self.scanout.reset_buffer_ages();
        self.schedule.retry(now);
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal per-output cursor-plane update helper"
    )]
    fn update_cursor(
        &mut self,
        renderer: &mut VulkanRenderer,
        cursor: &smithay::input::pointer::CursorImageStatus,
        cursor_theme: &mut crate::cursor::ThemedCursor,
        pointer_location: Point<f64, Logical>,
        pointer_sample: Option<Duration>,
        now: Duration,
        fifo_signaled: &mut Vec<smithay::reexports::wayland_server::Client>,
    ) -> Result<bool> {
        let (elements, _) = cursor_elements(
            renderer,
            cursor,
            cursor_theme,
            pointer_location,
            ScenePlacement::unscaled(self.placement().origin),
        )?;
        // Rotated and scaled outputs draw the cursor with the scene rather than on the cursor
        // plane.
        let update = if elements.len() == 1
            && !self.cursor_plane_disabled
            && self.transform == crate::config::schema::Transform::Normal
            && self.scale == crate::config::schema::Scale::ONE
        {
            match self.scanout.queue_cursor_position(
                renderer,
                &elements[0],
                OutputPresentationFeedback::new(&self.output),
            ) {
                Ok(update) => update,
                Err(error) => {
                    let error = anyhow::Error::new(error).context("update KMS cursor");
                    if crate::backend::session_interrupted(&error) {
                        self.retry_session_frame(error, now)?;
                        return Ok(true);
                    }
                    tracing::warn!(?error, output = %self.output.name(), "cursor plane update rejected; using composition");
                    self.cursor_plane_disabled = true;
                    CursorUpdate::NeedsRender
                }
            }
        } else {
            CursorUpdate::NeedsRender
        };
        match update {
            CursorUpdate::Queued => {
                self.schedule.cursor_submitted();
                self.schedule.flip_started(now);
                self.cursor_only = true;
                let mut timing = crate::latency::FrameTiming::new(
                    now,
                    self.schedule.target(now),
                    std::time::Instant::now(),
                    None,
                    0,
                );
                timing.cursor_only = true;
                timing.committed = Some(now);
                timing.cursor = self.shown_cursor(pointer_location);
                self.timing = Some(timing);
                self.latency.cursor(true);
                if let Some(sample) = pointer_sample {
                    self.latency.record(
                        crate::latency::Metric::PointerAge,
                        now.saturating_sub(sample),
                    );
                }
                self.send_cursor_frames(cursor, now, fifo_signaled);
                return Ok(true);
            }
            CursorUpdate::Unchanged => {
                self.schedule.cursor_updated();
                self.send_cursor_frames(cursor, now, fifo_signaled);
                if !self.schedule.can_render(now) {
                    return Ok(true);
                }
            }
            CursorUpdate::Deferred => return Ok(true),
            CursorUpdate::NeedsRender => {
                self.schedule.set_cursor_plane(false);
                self.schedule.request();
                self.latency.cursor(false);
            }
        }

        Ok(false)
    }
    /// Answers the frame callbacks of a client cursor surface that a cursor-only update
    /// showed, so cursor commits need no desktop frame.
    fn send_cursor_frames(
        &self,
        cursor: &smithay::input::pointer::CursorImageStatus,
        now: Duration,
        fifo_signaled: &mut Vec<smithay::reexports::wayland_server::Client>,
    ) {
        if let smithay::input::pointer::CursorImageStatus::Surface(surface) = cursor {
            send_frames_surface_tree(surface, &self.output, now, None, |_, _| {
                Some(self.output.clone())
            });
            crate::fifo::clear_surface_tree(surface, None, fifo_signaled);
        }
    }
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "Scene feedback and buffer guards follow the same prepared frame"
    )]
    fn render_scene(
        &mut self,
        renderer: &mut VulkanRenderer,
        scene: Scene<'_>,
        pointer_sample: Option<Duration>,
        now: Duration,
        render_started: std::time::Instant,
        clock: &smithay::utils::Clock<Monotonic>,
        handle: &smithay::reexports::calloop::LoopHandle<'static, State>,
        allow_tearing: bool,
        capture_active: bool,
        has_fifo: bool,
        fifo_signaled: &mut Vec<smithay::reexports::wayland_server::Client>,
    ) -> Result<()> {
        let shown_cursor = self.shown_cursor(scene.pointer_location);
        let trial_card = scene.confirm.is_some();
        let capture_eligible = self.transform == crate::config::schema::Transform::Normal
            && self.overscan == 0
            && scene.overlay.is_none()
            && scene.secure.is_none();
        self.backdrops
            .begin(self.effects.suspended(), std::time::Instant::now());
        let (elements, surfaces, guards) =
            scene.elements(renderer, self.id, self.placement(), &mut self.backdrops)?;
        let scene_cpu = render_started.elapsed();
        self.latency
            .record(crate::latency::Metric::SceneCpu, scene_cpu);
        let submission_before = renderer.submission_id();
        // Fullscreen clients commonly present XRGB buffers while the swapchain is ARGB; KMS
        // test commits decide whether the primary plane accepts a buffer's format.
        if let crate::backend::VrrHold::Until(at) = self.vrr_hold
            && at <= std::time::Instant::now()
        {
            self.vrr_hold = crate::backend::VrrHold::Released;
            if self.vrr {
                match self.scanout.use_vrr(true) {
                    Ok(()) => {
                        tracing::info!(output = %self.output.name(), "variable refresh rate resumed after the modeset");
                    }
                    Err(error) => {
                        tracing::warn!(?error, output = %self.output.name(), "variable refresh rate refused after the modeset");
                        self.vrr = false;
                    }
                }
            }
        }
        let flags = FrameFlags::DEFAULT | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY;
        let flags = if self.cursor_plane_disabled {
            flags.difference(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT)
        } else {
            flags
        };
        // Rotated outputs composite everything; plane rotation support varies by driver.
        let flags = if self.transform == crate::config::schema::Transform::Normal {
            flags
        } else {
            flags.difference(
                FrameFlags::ALLOW_SCANOUT
                    | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
                    | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY,
            )
        };
        let overlap = self.schedule.pending();
        let clear = Color32F::new(0.035, 0.045, 0.065, 1.0);
        let mut retried = false;
        let result = loop {
            let result = self.scanout.render_frame(renderer, &elements, clear, flags);
            // An exhausted command budget and a backdrop drawn over partial damage both
            // abort before GPU submission and render cleanly when repainted in full.
            let retry = matches!(
                &result,
                Err(
                    smithay::backend::drm::compositor::RenderFrameError::RenderFrame(
                        smithay::backend::renderer::damage::Error::Rendering(
                            floaters_vulkan::Error::CommandCapacity
                                | floaters_vulkan::Error::PartialBackdrop,
                        ),
                    )
                )
            );
            if !retry || retried {
                break result;
            }
            tracing::debug!(output = %self.output.name(), "repainting frame in full");
            retried = true;
            self.scanout.reset_buffer_ages();
        }
        .context("render output")?;
        let submitted = std::time::Instant::now();
        let empty = result.is_empty;
        let hardware_cursor = result.cursor_element.is_some();
        let sync = match &result.primary_element {
            PrimaryPlaneElement::Swapchain(element) if !empty => Some(element.sync.clone()),
            _ => None,
        };
        if !empty {
            if capture_active && capture_eligible && result.overlay_elements.is_empty() {
                self.update_primary_capture(
                    renderer,
                    &result.primary_element,
                    sync.as_ref(),
                    !hardware_cursor,
                );
            } else {
                self.last_primary = None;
            }
        }
        let scanout = (!empty).then(|| {
            let output = self
                .output
                .current_mode()
                .map_or_else(Rectangle::default, |mode| Rectangle::from_size(mode.size));
            scanout::Scanout::classify(
                &elements,
                output,
                &result.states,
                matches!(result.primary_element, PrimaryPlaneElement::Element(_)),
                |element| {
                    smithay::backend::renderer::element::RenderElement::underlying_storage(
                        element, renderer,
                    )
                    .is_some()
                },
            )
        });
        tracing::debug!(output = %self.output.name(), hardware_cursor = result.cursor_element.is_some(),
                "cursor plane assignment; fallback covers unsupported storage, size, transform or driver rejection");
        update_surface_outputs(&surfaces, &self.output, &result.states);
        if let Some(feedback) = &self.dmabuf_feedback {
            for surface in &surfaces {
                send_dmabuf_feedback_surface_tree(
                    surface,
                    &self.output,
                    surface_primary_scanout_output,
                    |surface, _| {
                        smithay::backend::renderer::element::utils::select_dmabuf_feedback(
                            surface,
                            &result.states,
                            &feedback.render,
                            &feedback.scanout,
                        )
                    },
                );
            }
        }
        let mut feedback = OutputPresentationFeedback::new(&self.output);
        for surface in &surfaces {
            take_presentation_feedback_surface_tree(
                surface,
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(surface, &result.states)
                },
            );
        }
        let (mut scanout_guards, rendering_guards) = partition_buffers(guards, &result.states);
        let mut watched_sync = false;
        if let Some(sync) = &sync {
            self.rendering_buffers
                .push((sync.clone(), rendering_guards));
            let needs_sync_wakeup = !renderer.has_submission_capacity()
                || capture_active
                || allow_tearing
                || !self.scanout.supports_fencing()
                || self.schedule.hold_fenced_commit()
                || self.latency.enabled
                || self.latency.frames;
            if needs_sync_wakeup {
                crate::runtime::watch_sync(handle, sync)?;
                watched_sync = true;
            }
        } else if !empty {
            scanout_guards.extend(rendering_guards);
        }
        drop(result);
        if sync.is_none() {
            self.observe_render_wait(Duration::ZERO);
        }
        if let Some(scanout) = scanout
            && scanout != self.scanout_status
        {
            tracing::info!(
                output = %self.output.name(),
                scanout = scanout.name(),
                previous = self.scanout_status.name(),
                "direct scanout status changed"
            );
            self.scanout_status = scanout;
        }
        if empty {
            self.schedule.empty(now);
            feedback.discarded();
        } else {
            self.schedule.render_started(now);
            self.latency.record(
                crate::latency::Metric::SubmitCpu,
                submitted
                    .saturating_duration_since(render_started)
                    .saturating_sub(scene_cpu),
            );
            if let Some(sample) = pointer_sample {
                self.latency.record(
                    crate::latency::Metric::PointerAge,
                    Duration::from_micros(clock.now().as_micros()).saturating_sub(sample),
                );
            }
            let mut timing = crate::latency::FrameTiming::new(
                now,
                self.schedule.target(now),
                submitted,
                sync,
                if submission_before == renderer.submission_id() {
                    0
                } else {
                    renderer.submission_id()
                },
            );
            timing.rendered = submitted.saturating_duration_since(render_started);
            timing.cursor = shown_cursor;
            timing.overlap = overlap;
            timing.scanout = scanout;
            timing.trial_card = trial_card;
            timing.watched_sync = watched_sync;
            self.last_submission_id = timing.submission_id;
            self.prepared = Some(crate::backend::PreparedDesktop {
                feedback,
                buffers: scanout_guards,
                timing,
                hardware_cursor,
                allow_tearing,
            });
        }
        let now = clock.now();
        for surface in surfaces {
            send_frames_surface_tree(
                &surface,
                &self.output,
                now,
                None,
                surface_primary_scanout_output,
            );
            if has_fifo {
                crate::fifo::clear_surface_tree(&surface, Some(&self.output), fifo_signaled);
            }
        }
        let schedule = &mut self.schedule;
        self.backdrops
            .schedule(handle, || schedule.request_damage());
        Ok(())
    }

    fn update_primary_capture<B, F>(
        &mut self,
        renderer: &mut VulkanRenderer,
        primary: &PrimaryPlaneElement<'_, B, F, SceneElement>,
        sync: Option<&smithay::backend::renderer::sync::SyncPoint>,
        cursor_embedded: bool,
    ) where
        B: smithay::backend::allocator::Buffer
            + smithay::backend::allocator::dmabuf::AsDmabuf
            + smithay::reexports::drm::buffer::Buffer,
        F: smithay::backend::drm::Framebuffer,
    {
        match primary {
            PrimaryPlaneElement::Swapchain(element) => {
                let bo = element.buffer();
                let handle = smithay::reexports::drm::buffer::Buffer::handle(bo);
                let cached = self
                    .primary_cache
                    .iter()
                    .find(|(cached_handle, _)| *cached_handle == handle)
                    .map(|(_, image)| image.clone());
                let image = cached.or_else(|| {
                    let dmabuf = bo.export().ok()?;
                    let imported = renderer.import_dmabuf_target(&dmabuf).ok()?;
                    if self.primary_cache.len() >= 8 {
                        self.primary_cache.remove(0);
                    }
                    self.primary_cache.push((handle, imported.clone()));
                    Some(imported)
                });
                self.last_primary = image.map(|image| crate::backend::PrimaryCaptureSource {
                    image,
                    sync: sync.cloned(),
                    cursor_embedded,
                });
            }
            PrimaryPlaneElement::Element(element) => {
                let image = smithay::backend::renderer::element::RenderElement::underlying_storage(
                    *element, renderer,
                )
                .and_then(|storage| match storage {
                    smithay::backend::renderer::element::UnderlyingStorage::Wayland(buffer) => {
                        smithay::wayland::dmabuf::get_dmabuf(buffer)
                            .ok()
                            .and_then(|dmabuf| renderer.import_dmabuf_source(dmabuf).ok())
                    }
                    smithay::backend::renderer::element::UnderlyingStorage::Memory(_) => None,
                });
                self.last_primary = image.map(|image| crate::backend::PrimaryCaptureSource {
                    image,
                    sync: None,
                    cursor_embedded,
                });
            }
        }
    }
}
