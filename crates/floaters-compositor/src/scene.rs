//! Front-to-back render elements, decorations and KMS presentation bookkeeping.
#[cfg(test)]
mod tests;

use crate::{
    backend::NativeOutput,
    protocol::{ManagedWindow, State},
};
use anyhow::{Context, Result, bail};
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
            OutputPresentationFeedback, send_frames_surface_tree,
            surface_presentation_feedback_flags_from_states, surface_primary_scanout_output,
            take_presentation_feedback_surface_tree, update_surface_primary_scanout_output,
            with_surfaces_surface_tree,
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

mod edges;

render_elements! {
    #[derive(Debug)]
    pub(crate) SceneElement<=VulkanRenderer>;
    Surface=RescaleRenderElement<WaylandSurfaceRenderElement<VulkanRenderer>>,
    Solid=SolidColorRenderElement,
    Texture=TextureRenderElement<floaters_vulkan::VulkanTexture>,
    Cursor=crate::cursor::MemoryCursorElement,
    Motion=crate::animations::MotionElement,
    Crop=CropRenderElement<crate::animations::MotionElement>,
    Edge=edges::EdgeStretchElement,
}
pub(crate) const TITLE_HEIGHT: i32 = 32;
pub(crate) struct Decoration {
    title: SolidColorBuffer,
    border: [SolidColorBuffer; 4],
    shadow: [SolidColorBuffer; 40],
    buttons: [SolidColorBuffer; 3],
    font: Option<ab_glyph::FontArc>,
    title_texture: Option<TextureBuffer<floaters_vulkan::VulkanTexture>>,
    cached_title: String,
    cached_width: usize,
    cached_focus: bool,
}
impl Decoration {
    pub(crate) fn new(font: Option<ab_glyph::FontArc>) -> Self {
        Self {
            font,
            title_texture: None,
            cached_title: String::new(),
            cached_width: 0,
            cached_focus: false,
            title: SolidColorBuffer::new((1, 1), [0.13, 0.15, 0.19, 1.0]),
            border: std::array::from_fn(|_| SolidColorBuffer::new((1, 1), [0.3, 0.38, 0.5, 1.0])),
            shadow: std::array::from_fn(|_| SolidColorBuffer::new((1, 1), [0.0; 4])),
            buttons: std::array::from_fn(|index| {
                SolidColorBuffer::new(
                    (1, 1),
                    if index == 2 {
                        [0.7, 0.18, 0.2, 1.0]
                    } else {
                        [0.35, 0.4, 0.48, 1.0]
                    },
                )
            }),
        }
    }
    fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        title: &str,
        rect: Rect,
        focused: bool,
        placement: Placement,
        hover: Option<crate::actions::Action>,
    ) -> Vec<SceneElement> {
        let x = rect.x();
        let y = rect.y();
        let width = i32::try_from(rect.width()).expect("validated width");
        let height = i32::try_from(rect.height()).expect("validated height");
        let mut elements = Vec::with_capacity(7);
        self.upload_title(
            renderer,
            title,
            usize::try_from(width.clamp(1, 4096)).expect("bounded title width"),
            focused,
        );
        if let Some(texture) = &self.title_texture {
            elements.push(
                TextureRenderElement::from_texture_buffer(
                    (f64::from(x), f64::from(y)),
                    texture,
                    None,
                    None,
                    None,
                    Kind::Unspecified,
                )
                .into(),
            );
        }
        for (index, buffer) in self.buttons.iter_mut().enumerate() {
            let offset = i32::try_from(index).expect("three buttons");
            let action = [
                crate::actions::Action::Minimize,
                crate::actions::Action::Maximize,
                crate::actions::Action::Close,
            ][index];
            let color = if hover == Some(action) {
                if action == crate::actions::Action::Close {
                    [0.72, 0.15, 0.19, 1.0]
                } else {
                    [0.29, 0.35, 0.45, 1.0]
                }
            } else {
                title_color(focused)
            };
            buffer.update((40, 32), color);
            elements.push(
                SolidColorRenderElement::from_buffer(
                    buffer,
                    (
                        x.saturating_add(width)
                            .saturating_sub(120)
                            .saturating_add(offset * 40),
                        y,
                    ),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                )
                .into(),
            );
        }
        self.title
            .update((width, TITLE_HEIGHT.min(height)), title_color(focused));
        elements.push(
            SolidColorRenderElement::from_buffer(&self.title, (x, y), 1.0, 1.0, Kind::Unspecified)
                .into(),
        );
        let border_color = if focused {
            [0.32, 0.46, 0.68, 1.0]
        } else {
            [0.22, 0.25, 0.31, 1.0]
        };
        for (buffer, (location, size)) in self.border.iter_mut().zip([
            (
                (x.saturating_sub(1), y.saturating_sub(1)),
                (width.saturating_add(2), 1),
            ),
            (
                (x.saturating_sub(1), y.saturating_add(height)),
                (width.saturating_add(2), 1),
            ),
            ((x.saturating_sub(1), y), (1, height)),
            ((x.saturating_add(width), y), (1, height)),
        ]) {
            buffer.update(size, border_color);
            elements.push(
                SolidColorRenderElement::from_buffer(buffer, location, 1.0, 1.0, Kind::Unspecified)
                    .into(),
            );
        }
        if placement == Placement::Floating {
            elements.extend(self.shadow_elements(rect, focused));
        }
        elements
    }
    fn upload_title(
        &mut self,
        renderer: &mut VulkanRenderer,
        title: &str,
        width: usize,
        focused: bool,
    ) {
        let texture_width = width;
        if self.cached_title != title
            || self.cached_width != texture_width
            || self.cached_focus != focused
        {
            let pixels =
                crate::text::title_pixels(self.font.as_ref(), title, texture_width, focused);
            match TextureBuffer::from_memory(
                renderer,
                &pixels,
                smithay::backend::allocator::Fourcc::Argb8888,
                (
                    i32::try_from(texture_width).expect("bounded title width"),
                    32,
                ),
                false,
                1,
                smithay::utils::Transform::Normal,
                None,
            ) {
                Ok(texture) => {
                    self.title_texture = Some(texture);
                    self.cached_title = title.into();
                    self.cached_width = texture_width;
                    self.cached_focus = focused;
                }
                Err(error) => tracing::warn!(?error, "upload title glyphs"),
            }
        }
    }
    fn shadow_elements(&mut self, rect: Rect, focused: bool) -> Vec<SceneElement> {
        let (x, y) = (rect.x(), rect.y());
        let width = i32::try_from(rect.width()).expect("validated width");
        let height = i32::try_from(rect.height()).expect("validated height");
        let mut elements = Vec::with_capacity(40);
        for (index, buffers) in self.shadow.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let band = i32::try_from(index).expect("ten shadow bands");
            let spread = 2 + band * 2;
            let strength = if focused { 0.095 } else { 0.045 };
            let alpha = strength
                * (1.0 - f32::from(u16::try_from(index).expect("ten bands")) / 10.0).powi(2);
            let outer_width = width.saturating_add(spread * 2);
            let outer_height = height.saturating_add(spread * 2);
            let left = x.saturating_sub(spread);
            let top = y.saturating_sub(spread).saturating_add(5);
            for (buffer, (location, size)) in buffers.iter_mut().zip([
                ((left, top), (outer_width, 2)),
                (
                    (left, top.saturating_add(outer_height - 2)),
                    (outer_width, 2),
                ),
                ((left, top.saturating_add(2)), (2, outer_height - 4)),
                (
                    (left.saturating_add(outer_width - 2), top.saturating_add(2)),
                    (2, outer_height - 4),
                ),
            ]) {
                buffer.update(size, [0.0, 0.0, 0.0, alpha]);
                elements.push(
                    SolidColorRenderElement::from_buffer(
                        buffer,
                        location,
                        1.0,
                        1.0,
                        Kind::Unspecified,
                    )
                    .into(),
                );
            }
        }
        elements
    }
}
fn title_color(focused: bool) -> [f32; 4] {
    if focused {
        [0.16, 0.21, 0.30, 1.0]
    } else {
        [0.14, 0.16, 0.20, 1.0]
    }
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
pub(crate) fn content_origin(
    window: &ManagedWindow,
    rect: Rect,
    placement: Placement,
) -> Point<i32, Logical> {
    content_origin_at_scale(
        window,
        rect,
        placement,
        content_scale(window, rect, placement),
    )
}
pub(crate) fn content_origin_at_scale(
    window: &ManagedWindow,
    rect: Rect,
    placement: Placement,
    scale: (f64, f64),
) -> Point<i32, Logical> {
    let geometry = surface_geometry(window.surface.wl_surface());
    let (sx, sy) = scale;
    let offset = Point::<f64, Logical>::from((
        f64::from(geometry.loc.x) * sx,
        f64::from(geometry.loc.y) * sy,
    ))
    .to_i32_round();
    (
        rect.x().saturating_sub(offset.x),
        rect.y()
            .saturating_add(title_height(&window.surface, placement))
            .saturating_sub(offset.y),
    )
        .into()
}
pub(crate) fn content_scale(
    window: &ManagedWindow,
    rect: Rect,
    placement: Placement,
) -> (f64, f64) {
    if placement == Placement::Maximized {
        return (1.0, 1.0);
    }
    let content = surface_geometry(window.surface.wl_surface());
    let height = i32::try_from(rect.height())
        .expect("validated height")
        .saturating_sub(title_height(&window.surface, placement))
        .max(1);
    (
        f64::from(rect.width()) / f64::from(content.size.w.max(1)),
        f64::from(height) / f64::from(content.size.h.max(1)),
    )
}

pub(crate) fn window_content_viewport(
    animations: &crate::animations::Animations,
    managed: &ManagedWindow,
    window: &floaters_core::Window,
    now: std::time::Instant,
) -> Option<Rect> {
    animations.content_viewport(window.id(), now).or_else(|| {
        let rect = window.geometry();
        let content = surface_geometry(managed.surface.wl_surface()).size;
        let width = i32::try_from(rect.width()).expect("validated width");
        let height = i32::try_from(rect.height())
            .expect("validated height")
            .saturating_sub(title_height(&managed.surface, window.placement()))
            .max(1);
        // A client can commit its final layout after the decoration animation has finished.
        (animations.keeps_native_content(window.id()) && content != (width, height).into())
            .then_some(rect)
    })
}

fn surface_elements(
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

fn window_snapshot(
    renderer: &mut VulkanRenderer,
    managed: &mut ManagedWindow,
    window: &floaters_core::Window,
    viewport: Option<Rect>,
    focused: bool,
    hover: Option<crate::actions::Action>,
) -> crate::animations::Snapshot {
    let rect = viewport.unwrap_or(window.geometry());
    let placement = window.placement();
    let title_height = title_height(&managed.surface, placement);
    let scale = viewport.map_or_else(|| content_scale(managed, rect, placement), |_| (1.0, 1.0));
    let mut elements = surface_elements(
        renderer,
        managed.surface.wl_surface(),
        content_origin_at_scale(managed, rect, placement, scale),
        scale,
        Kind::Unspecified,
    );
    if viewport.is_some() || placement == Placement::Maximized {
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
    if title_height > 0 {
        elements.extend(managed.decoration.elements(
            renderer,
            &managed.surface.metadata().0,
            rect,
            focused,
            placement,
            hover,
        ));
    }
    let mut buffers = Vec::new();
    retain_buffers(managed.surface.wl_surface(), &mut buffers);
    crate::animations::Snapshot {
        elements: elements.into_iter().map(std::rc::Rc::new).collect(),
        buffers,
        rect: Some(rect),
    }
}
#[derive(Clone)]
pub(crate) struct SurfaceBuffer {
    pub(crate) surface: WlSurface,
    pub(crate) buffer: Buffer,
}
fn partition_buffers(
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
fn retain_buffers(surface: &WlSurface, buffers: &mut Vec<SurfaceBuffer>) {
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
    origin: (i32, i32),
) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>)> {
    let mut elements = Vec::new();
    let mut guards = Vec::new();
    if let smithay::input::pointer::CursorImageStatus::Surface(surface) = image {
        let hotspot = with_states(surface, |states| {
            states
                .data_map
                .get::<smithay::input::pointer::CursorImageSurfaceData>()
                .and_then(|data| data.lock().ok())
                .map_or(Point::from((0, 0)), |attributes| attributes.hotspot)
        });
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
                )?
                .into(),
        );
    }
    Ok((elements, guards))
}
pub(crate) struct Scene<'a> {
    pub(crate) policy: &'a floaters_core::WindowManager,
    pub(crate) animations: &'a crate::animations::Animations,
    pub(crate) recovery_prompt: Option<&'a mut crate::responsiveness::Prompt>,
    pub(crate) title_font: Option<&'a ab_glyph::FontArc>,
    pub(crate) caption_hover: Option<(floaters_core::WindowId, crate::actions::Action)>,
    pub(crate) layers: &'a [crate::layers::Layer],
    pub(crate) windows: &'a mut std::collections::HashMap<floaters_core::WindowId, ManagedWindow>,
    pub(crate) x11_popups: &'a [crate::xwayland::X11Popup],
    pub(crate) cursor: &'a smithay::input::pointer::CursorImageStatus,
    pub(crate) cursor_theme: &'a mut crate::cursor::ThemedCursor,
    pub(crate) drag_icon: Option<&'a crate::cursor::DragIcon>,
    pub(crate) pointer_location: Point<f64, Logical>,
}
impl Scene<'_> {
    pub(crate) fn elements(
        self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        origin: (i32, i32),
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let mut scene = self;
        let mut elements = Vec::<SceneElement>::new();
        let mut surfaces = Vec::new();
        let mut guards = Vec::new();
        let (cursor_elements, cursor_guards) = cursor_elements(
            renderer,
            scene.cursor,
            scene.cursor_theme,
            scene.pointer_location,
            origin,
        )?;
        if !cursor_elements.is_empty()
            && let smithay::input::pointer::CursorImageStatus::Surface(surface) = scene.cursor
        {
            surfaces.push(surface.clone());
        }
        elements.extend(cursor_elements);
        guards.extend(cursor_guards);
        if let Some(icon) = scene.drag_icon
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
        if let Some(prompt) = scene.recovery_prompt.as_mut()
            && scene
                .policy
                .window(prompt.id)
                .is_some_and(|window| window.output() == output_id)
            && let Some(element) = prompt.element(renderer, scene.title_font, origin)
        {
            elements.push(element);
        }
        let (layer_elements, layer_surfaces, layer_guards) =
            scene.layer_elements(renderer, output_id, origin, true);
        elements.extend(layer_elements);
        surfaces.extend(layer_surfaces);
        guards.extend(layer_guards);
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
        let (window_elements, window_surfaces, window_guards) =
            scene.window_elements(renderer, output_id, origin);
        elements.extend(window_elements);
        surfaces.extend(window_surfaces);
        guards.extend(window_guards);
        let (layer_elements, layer_surfaces, layer_guards) =
            scene.layer_elements(renderer, output_id, origin, false);
        elements.extend(layer_elements);
        surfaces.extend(layer_surfaces);
        guards.extend(layer_guards);
        Ok((elements, surfaces, guards))
    }

    fn window_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        origin: (i32, i32),
    ) -> (Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>) {
        let mut elements = Vec::new();
        let mut surfaces = Vec::new();
        let mut guards = Vec::new();
        let now = std::time::Instant::now();
        for id in self.animations.stack().rev() {
            self.animations
                .departing(id, output_id, origin, now, &mut elements, &mut guards);
            let Some(window) = self.policy.window(id) else {
                continue;
            };
            if window.output() != output_id || !self.policy.is_visible(window.id()) {
                continue;
            }
            let Some(managed) = self.windows.get_mut(&window.id()) else {
                continue;
            };
            let rect = window.geometry();
            let position = content_origin(managed, rect, window.placement()) - Point::from(origin);
            for (popup, offset) in PopupManager::popups_for_surface(managed.surface.wl_surface()) {
                elements.extend(surface_elements(
                    renderer,
                    popup.wl_surface(),
                    position + offset - popup.geometry().loc,
                    (1.0, 1.0),
                    Kind::Unspecified,
                ));
                retain_buffers(popup.wl_surface(), &mut guards);
                surfaces.push(popup.wl_surface().clone());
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
            );
            let visual = self.animations.rect(window.id(), rect, now);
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
                elements.extend(preview.elements(output_id, origin, now));
            }
        }
        (elements, surfaces, guards)
    }

    fn layer_elements(
        &self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        origin: (i32, i32),
        foreground: bool,
    ) -> (Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>) {
        let mut elements = Vec::new();
        let mut surfaces = Vec::new();
        let mut guards = Vec::new();
        for kind in crate::layers::layer_kinds(foreground) {
            for entry in self.layers.iter().rev().filter(|entry| {
                entry.output == output_id
                    && entry.surface.layer() == kind
                    && crate::layers::layer_visible(entry, self.policy)
            }) {
                elements.extend(surface_elements(
                    renderer,
                    entry.surface.wl_surface(),
                    entry.location - Point::from(origin),
                    (1.0, 1.0),
                    Kind::Unspecified,
                ));
                retain_buffers(entry.surface.wl_surface(), &mut guards);
                surfaces.push(entry.surface.wl_surface().clone());
            }
        }
        (elements, surfaces, guards)
    }
}
pub(crate) fn update_surface_outputs(
    surfaces: &[WlSurface],
    output: &smithay::output::Output,
    states: &RenderElementStates,
) {
    for root in surfaces {
        let pointer_attached = matches!(
            smithay::wayland::compositor::get_role(root),
            Some(
                smithay::wayland::seat::CURSOR_IMAGE_ROLE
                    | smithay::wayland::selection::data_device::DND_ICON_ROLE
            )
        );
        with_surfaces_surface_tree(root, |surface, data| {
            update_surface_primary_scanout_output(
                surface,
                output,
                data,
                states,
                |current, current_state, next, next_state| {
                    // Pointer-attached trees can span outputs; policy surfaces belong to one output.
                    if pointer_attached {
                        default_primary_scanout_output_compare(
                            current,
                            current_state,
                            next,
                            next_state,
                        )
                    } else {
                        next
                    }
                },
            );
        });
    }
}
impl State {
    pub(crate) fn render(&mut self) -> Result<()> {
        let caption_hover = self.caption_hover();
        let Some(backend) = &mut self.backend else {
            return Ok(());
        };
        if !backend.active {
            return Ok(());
        }
        backend
            .renderer
            .reap()
            .context("retire Vulkan submissions")?;
        if backend.renderer.has_submission_capacity() {
            for output in &mut backend.outputs {
                output.schedule.capacity_available();
            }
        }
        let timings: Vec<_> = backend.renderer.take_timings().collect();
        for timing in timings {
            if let Some(output) = backend
                .outputs
                .iter_mut()
                .find(|output| output.last_submission_id == timing.id)
                && let Some(execution) = timing.execution
            {
                output
                    .latency
                    .record(crate::latency::Metric::GpuExecution, execution);
            }
        }
        let output_count = backend.outputs.len();
        for index in 0..output_count {
            self.poll_input()?;
            let now = Duration::from_micros(self.clock.now().as_micros());
            let Some(backend) = &mut self.backend else {
                break;
            };
            let Some(output) = backend.outputs.get_mut(index) else {
                continue;
            };
            output
                .rendering_buffers
                .retain(|(sync, _)| !sync.is_reached());
            if let Some(timing) = &mut output.timing
                && let Some(readiness) = timing.ready()
            {
                output
                    .latency
                    .record(crate::latency::Metric::FenceReady, readiness);
            }
            output.latency.report(now, &output.output.name());
            if !output.schedule.can_render(now) {
                continue;
            }
            if output.schedule.cursor_dirty()
                && self.drag_icon.is_none()
                && !output.schedule.desktop_due(now)
                && output.update_cursor(
                    &mut backend.renderer,
                    &self.cursor,
                    &mut self.cursor_theme,
                    self.pointer_location,
                    self.pointer_sample,
                    now,
                )?
            {
                continue;
            }
            if !backend.renderer.has_submission_capacity() {
                output.schedule.wait_for_capacity();
                continue;
            }
            if let Err(error) = output.render_scene(
                &mut backend.renderer,
                Scene {
                    policy: &self.policy,
                    animations: &self.animations,
                    recovery_prompt: self.recovery_prompt.as_mut(),
                    title_font: self.title_font.as_ref(),
                    caption_hover,
                    layers: &self.layers,
                    windows: &mut self.windows,
                    x11_popups: &self.xwayland.popups,
                    cursor: &self.cursor,
                    cursor_theme: &mut self.cursor_theme,
                    drag_icon: self.drag_icon.as_ref(),
                    pointer_location: self.pointer_location,
                },
                self.pointer_sample,
                now,
                &self.clock,
                &self.handle,
            ) {
                output.retry_session_frame(error, now)?;
            }
        }
        Ok(())
    }
    pub(crate) fn vblank(&mut self, crtc: crtc::Handle, metadata: Option<DrmEventMetadata>) {
        let Some(backend) = &mut self.backend else {
            return;
        };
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
        if let Some(timing) = &mut output.timing {
            if let Some(readiness) = timing.ready() {
                output
                    .latency
                    .record(crate::latency::Metric::FenceReady, readiness);
            }
            if let Some(timestamp) = timestamp {
                output.latency.record(
                    crate::latency::Metric::Presentation,
                    timestamp.saturating_sub(timing.sampled),
                );
                if !output.cursor_only
                    && timing.target.is_some_and(|target| {
                        timestamp > target.saturating_add(Duration::from_millis(1))
                    })
                {
                    output.latency.missed();
                }
            }
        }
        match output.scanout.frame_submitted() {
            Ok(Some(mut feedback)) => {
                let (time, seq, flags) = match metadata {
                    Some(DrmEventMetadata {
                        time: smithay::backend::drm::DrmEventTime::Monotonic(time),
                        sequence,
                    }) => (
                        smithay::utils::Time::<Monotonic>::from(time),
                        u64::from(sequence),
                        wp_presentation_feedback::Kind::Vsync
                            | wp_presentation_feedback::Kind::HwClock
                            | wp_presentation_feedback::Kind::HwCompletion,
                    ),
                    _ => (self.clock.now(), 0, wp_presentation_feedback::Kind::Vsync),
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
                output.timing = None;
                let interval = output
                    .output
                    .current_mode()
                    .and_then(|mode| u64::try_from(mode.refresh).ok())
                    .filter(|refresh| *refresh > 0)
                    .map(|refresh| Duration::from_nanos(1_000_000_000_000 / refresh));
                output.schedule.completed(timestamp, interval);
            }
            Ok(None) => {
                output.schedule.completed(None, None);
            }
            Err(error) => {
                tracing::error!(?error, "KMS completion failed");
                output.schedule.reset();
            }
        }
    }
}

impl NativeOutput {
    fn retry_session_frame(&mut self, error: anyhow::Error, now: Duration) -> Result<()> {
        if !crate::backend::session_interrupted(&error) {
            return Err(error);
        }
        tracing::warn!(?error, output = %self.output.name(), "DRM access interrupted; deferring frame during session switch");
        self.scanout.reset_buffer_ages();
        self.schedule.retry(now);
        Ok(())
    }

    fn update_cursor(
        &mut self,
        renderer: &mut VulkanRenderer,
        cursor: &smithay::input::pointer::CursorImageStatus,
        cursor_theme: &mut crate::cursor::ThemedCursor,
        pointer_location: Point<f64, Logical>,
        pointer_sample: Option<Duration>,
        now: Duration,
    ) -> Result<bool> {
        let (elements, _) = cursor_elements(
            renderer,
            cursor,
            cursor_theme,
            pointer_location,
            self.origin,
        )?;
        let update = if elements.len() == 1 && !self.cursor_plane_disabled {
            match self
                .scanout
                .queue_cursor_position(&elements[0], OutputPresentationFeedback::new(&self.output))
            {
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
                self.cursor_only = true;
                self.timing = Some(crate::latency::FrameTiming {
                    sampled: now,
                    target: self.schedule.target(now),
                    submitted: std::time::Instant::now(),
                    sync: None,
                    submission_id: 0,
                });
                self.latency.cursor(true);
                if let Some(sample) = pointer_sample {
                    self.latency.record(
                        crate::latency::Metric::PointerAge,
                        now.saturating_sub(sample),
                    );
                }
                return Ok(true);
            }
            CursorUpdate::Unchanged => {
                self.schedule.cursor_updated();
                if !self.schedule.can_render(now) {
                    return Ok(true);
                }
            }
            CursorUpdate::Deferred => return Ok(true),
            CursorUpdate::NeedsRender => {
                self.schedule.request();
                self.latency.cursor(false);
            }
        }

        Ok(false)
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Visibility, feedback and buffer lifetimes follow the same KMS submission"
    )]
    fn render_scene(
        &mut self,
        renderer: &mut VulkanRenderer,
        scene: Scene<'_>,
        pointer_sample: Option<Duration>,
        now: Duration,
        clock: &smithay::utils::Clock<Monotonic>,
        handle: &smithay::reexports::calloop::LoopHandle<'static, State>,
    ) -> Result<()> {
        let render_started = std::time::Instant::now();
        let (elements, surfaces, guards) = scene.elements(renderer, self.id, self.origin)?;
        let scene_cpu = render_started.elapsed();
        self.latency
            .record(crate::latency::Metric::SceneCpu, scene_cpu);
        let submission_before = renderer.submission_id();
        let flags = if self.cursor_plane_disabled {
            FrameFlags::DEFAULT.difference(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT)
        } else {
            FrameFlags::DEFAULT
        };
        let clear = Color32F::new(0.035, 0.045, 0.065, 1.0);
        let result = self.scanout.render_frame(renderer, &elements, clear, flags);
        let result = match result {
            Err(smithay::backend::drm::compositor::RenderFrameError::RenderFrame(
                smithay::backend::renderer::damage::Error::Rendering(
                    floaters_vulkan::Error::CommandCapacity,
                ),
            )) => {
                self.scanout.reset_buffer_ages();
                self.scanout.render_frame(renderer, &elements, clear, flags)
            }
            result => result,
        }
        .context("render output")?;
        if result.needs_sync() {
            bail!(
                "KMS primary plane cannot consume the Vulkan completion fence; nonblocking presentation requires IN_FENCE_FD"
            );
        }
        let empty = result.is_empty;
        self.schedule
            .set_cursor_plane(result.cursor_element.is_some());
        let sync = match &result.primary_element {
            PrimaryPlaneElement::Swapchain(element) if !empty => Some(element.sync.clone()),
            _ => None,
        };
        tracing::debug!(output = %self.output.name(), hardware_cursor = result.cursor_element.is_some(),
                "cursor plane assignment; fallback covers unsupported storage, size, transform or driver rejection");
        update_surface_outputs(&surfaces, &self.output, &result.states);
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
        if let Some(sync) = &sync {
            crate::runtime::watch_sync(handle, sync)?;
            self.rendering_buffers
                .push((sync.clone(), rendering_guards));
        } else if !empty {
            scanout_guards.extend(rendering_guards);
        }
        drop(result);
        if empty {
            self.schedule.empty(now);
            feedback.discarded();
        } else {
            self.scanout
                .queue_frame(feedback)
                .context("queue KMS frame")?;
            self.pending_buffers.extend(scanout_guards);
            self.cursor_only = false;
            let submitted = std::time::Instant::now();
            self.latency.record(
                crate::latency::Metric::SubmitCpu,
                render_started.elapsed().saturating_sub(scene_cpu),
            );
            if let Some(sample) = pointer_sample {
                self.latency.record(
                    crate::latency::Metric::PointerAge,
                    Duration::from_micros(clock.now().as_micros()).saturating_sub(sample),
                );
            }
            self.timing = Some(crate::latency::FrameTiming {
                sampled: now,
                target: self.schedule.target(now),
                submitted,
                sync,
                submission_id: if submission_before == renderer.submission_id() {
                    0
                } else {
                    renderer.submission_id()
                },
            });
            self.last_submission_id = self
                .timing
                .as_ref()
                .map_or(0, |timing| timing.submission_id);
            self.schedule.submitted();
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
        }
        Ok(())
    }
}
