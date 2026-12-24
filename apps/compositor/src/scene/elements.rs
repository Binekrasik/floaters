//! Render elements for surfaces, cursors and frozen snapshots.
use super::{
    SceneElement, SurfaceBuffer, decoration, edges,
    geometry::{content_origin, content_size_matches, surface_geometry, title_height},
};
use crate::{outputs::layout::ScenePlacement, state::ManagedWindow};
use anyhow::Result;
use floaters_core::{Placement, Rect};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::renderer::{
        Color32F,
        element::{
            Kind, RenderElementStates,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            texture::{TextureBuffer, TextureRenderElement},
            utils::{CropRenderElement, RescaleRenderElement},
        },
        utils::{Buffer, RendererSurfaceStateUserData},
    },
    desktop::utils::with_surfaces_surface_tree,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, Rectangle},
};

pub(crate) fn surface_elements(
    renderer: &mut VulkanRenderer,
    surface: &WlSurface,
    position: Point<i32, Logical>,
    scale: (f64, f64),
    kind: Kind,
) -> Vec<SceneElement> {
    render_elements_from_surface_tree::<VulkanRenderer, WaylandSurfaceRenderElement<VulkanRenderer>>(renderer, surface, position.to_physical(1), 1.0, 1.0, kind).into_iter().map(|element| RescaleRenderElement::from_element(element, position.to_physical(1), scale).into()).collect()
}

pub(super) fn crop_element(
    element: std::rc::Rc<SceneElement>,
    bounds: Rect,
) -> Option<SceneElement> {
    let element = crate::animation::MotionElement::new(element, bounds, bounds.into(), (0, 0));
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
    hover: Option<crate::input::actions::Action>,
    shadows: bool,
) -> crate::animation::Snapshot {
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
    if title_height > 0 && decoration::rounded(placement) {
        elements = elements
            .into_iter()
            .map(|element| decoration::ClippedElement::new(element, rect).into())
            .collect();
    }
    let mut decorations = Vec::with_capacity(3);
    if title_height > 0 {
        let icon = title_bar_icon(managed);
        managed.surface.with_title(|title| {
            managed.decoration.push_elements(
                renderer,
                title,
                icon,
                rect,
                focused,
                placement,
                hover,
                shadows,
                &mut decorations,
            );
        });
    }
    // The outline lies over the window's outermost pixels, so it comes before the content.
    let outline =
        usize::from(title_height > 0 && decoration::outlined(placement)).min(decorations.len());
    let mut rc_elements: Vec<std::rc::Rc<SceneElement>> =
        Vec::with_capacity(elements.len() + decorations.len());
    rc_elements.extend(decorations.drain(..outline));
    rc_elements.extend(elements.into_iter().map(std::rc::Rc::new));
    rc_elements.extend(decorations);
    let mut buffers = Vec::new();
    retain_buffers(managed.surface.wl_surface(), &mut buffers);
    crate::animation::Snapshot {
        elements: rc_elements,
        buffers,
        rect: Some(rect),
    }
}
/// The icon a window's title bar shows, once it has loaded: the client's
/// `xdg_toplevel_icon_v1` icon, or the icon of its app ID's desktop entry.
pub(crate) fn title_bar_icon(managed: &ManagedWindow) -> Option<std::sync::Arc<thornyui::Image>> {
    crate::window::title_bar::icon(&icon_spec(managed), managed.decoration.icon_pixels())
}
/// The icons to try for a window, for [`title_bar::icon`](crate::window::title_bar::icon).
pub(crate) fn icon_spec(managed: &ManagedWindow) -> String {
    let (_, app_id) = managed.surface.metadata();
    let icon = crate::protocols::toplevel_icon::window_icon(managed.surface.wl_surface());
    let mut spec = String::new();
    for candidate in [icon.name, icon.path, Some(app_id)].into_iter().flatten() {
        if candidate.is_empty()
            || spec
                .split(floaters_desktop::icons::CANDIDATE_SEP)
                .any(|part| part == candidate)
        {
            continue;
        }
        if !spec.is_empty() {
            spec.push(floaters_desktop::icons::CANDIDATE_SEP);
        }
        spec.push_str(&candidate);
    }
    spec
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
pub(super) fn transitioned_surface_elements(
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
pub(super) fn blur_region(
    blur: crate::protocols::shell_surface::Blur,
    location: Point<i32, Logical>,
    size: smithay::utils::Size<i32, Logical>,
) -> Option<(Rectangle<i32, smithay::utils::Physical>, f32)> {
    use crate::protocols::shell_surface::Blur;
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
pub(super) fn render_offscreen(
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
