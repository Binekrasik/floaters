//! Where a window and its content sit in the desktop and in surface coordinates.
use super::{SHADOW_REACH, TITLE_HEIGHT};
use crate::state::ManagedWindow;
use floaters_core::{Placement, Rect};
use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, Rectangle},
    wayland::{compositor::with_states, shell::xdg::SurfaceCachedState},
};

/// Whether a window assigned to `assigned` and drawn at `visual` shows on `output`. It always
/// shows on its own output, and on any other output that it or its shadow overlaps.
pub(crate) fn shows_on(
    policy: &floaters_core::WindowManager,
    assigned: floaters_core::OutputId,
    visual: crate::animation::VisualRect,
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
    animations: &crate::animation::Animations,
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
