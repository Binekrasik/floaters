//! What is under a point: a surface, a border, a caption button or nothing.
use super::geometry::distance;
use crate::{
    input::actions::Action,
    scene::{
        content_origin, content_size_matches, surface_geometry, title_height,
        window_content_viewport, window_geometry_origin,
    },
    state::State,
};
use floaters_core::{Placement, Rect, ResizeEdge, WindowId};
use smithay::{
    desktop::{PopupManager, WindowSurfaceType, utils::under_from_surface_tree},
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point},
};

pub(crate) enum SurfaceTarget {
    Surface {
        focus: (WlSurface, Point<f64, Logical>),
        window: Option<WindowId>,
    },
    Decoration(WindowId, crate::window::decorations::Hit),
}

/// A hit test at the pointer position that a caller may already have done.
#[derive(Clone, Copy)]
pub(super) enum PointerHit<'a> {
    /// Not done; whoever needs it looks.
    Unknown,
    Known(Option<&'a SurfaceTarget>),
}

pub(super) fn caption_hover_from(target: Option<&SurfaceTarget>) -> Option<(WindowId, Action)> {
    match target {
        Some(SurfaceTarget::Decoration(id, crate::window::decorations::Hit::Caption(action))) => {
            Some((*id, *action))
        }
        _ => None,
    }
}

pub(crate) fn resize_edge(edge: xdg_toplevel::ResizeEdge) -> Option<ResizeEdge> {
    match edge {
        xdg_toplevel::ResizeEdge::Top => Some(ResizeEdge::Top),
        xdg_toplevel::ResizeEdge::Bottom => Some(ResizeEdge::Bottom),
        xdg_toplevel::ResizeEdge::Left => Some(ResizeEdge::Left),
        xdg_toplevel::ResizeEdge::Right => Some(ResizeEdge::Right),
        xdg_toplevel::ResizeEdge::TopLeft => Some(ResizeEdge::TopLeft),
        xdg_toplevel::ResizeEdge::TopRight => Some(ResizeEdge::TopRight),
        xdg_toplevel::ResizeEdge::BottomLeft => Some(ResizeEdge::BottomLeft),
        xdg_toplevel::ResizeEdge::BottomRight => Some(ResizeEdge::BottomRight),
        _ => None,
    }
}

impl State {
    pub(crate) fn caption_hover(&self) -> Option<(WindowId, Action)> {
        caption_hover_from(self.pointer_target().as_ref())
    }
    pub(crate) fn pointer_focus(&self) -> Option<(WlSurface, Point<f64, Logical>)> {
        match self.pointer_target()? {
            SurfaceTarget::Surface { focus, .. } => Some(focus),
            SurfaceTarget::Decoration(..) => None,
        }
    }

    pub(super) fn pointer_target(&self) -> Option<SurfaceTarget> {
        self.target_at(self.pointer_location)
    }

    pub(crate) fn target_at(&self, position: Point<f64, Logical>) -> Option<SurfaceTarget> {
        if self.is_locked() {
            return self.lock_target_at(position);
        }
        if self.secure.is_active() {
            return self.secure_target_at(position);
        }
        if self.recovery_prompt.is_some()
            || self.confirm.is_some()
            || self.switcher.is_open()
            || self.overview.is_open()
            || self.screenshot.is_some()
        {
            return None;
        }
        if let Some(focus) = self.layer_focus_at(position, true) {
            return Some(SurfaceTarget::Surface {
                focus,
                window: None,
            });
        }
        if let Some(focus) = self.x11_popup_focus_at(position) {
            return Some(SurfaceTarget::Surface {
                focus,
                window: None,
            });
        }
        let dragged_toplevel = self.dragged_toplevel();
        let now = std::time::Instant::now();
        for window in self
            .policy
            .windows()
            .rev()
            .filter(|window| self.policy.is_visible(window.id()))
            .filter(|window| dragged_toplevel != Some(window.id()))
        {
            let Some(managed) = self.windows.get(&window.id()) else {
                continue;
            };
            if !self.tracked_popups.is_empty()
                && let Some(focus) = window_popup_at(managed, window, position)
            {
                return Some(SurfaceTarget::Surface {
                    focus,
                    window: Some(window.id()),
                });
            }
            let viewport = window_content_viewport(&self.animations, managed, window, now);
            let (rect, window_point) =
                self.animations
                    .input_coordinates(window.id(), window.geometry(), position, now);
            // Input margins that clients keep around their geometry would cover the next tile's edge.
            if matches!(
                window.placement(),
                Placement::Maximized | Placement::Snapped(_)
            ) && !rect.contains(window_point.x, window_point.y)
            {
                continue;
            }
            let origin = content_origin(managed, rect, window.placement());
            if let Some(hit) = self.decoration_at(window, managed, rect, window_point) {
                return Some(SurfaceTarget::Decoration(window.id(), hit));
            }
            if viewport.is_some()
                || window.placement() == floaters_core::Placement::Maximized
                || !content_size_matches(managed, rect, window.placement())
            {
                if !rect.contains(window_point.x, window_point.y) {
                    continue;
                }
                let content = surface_geometry(managed.surface.wl_surface());
                if !content.to_f64().contains(window_point - origin.to_f64()) {
                    return None;
                }
            }
            if let Some((surface, location)) = under_from_surface_tree(
                managed.surface.wl_surface(),
                window_point,
                origin,
                WindowSurfaceType::ALL,
            ) {
                return Some(SurfaceTarget::Surface {
                    focus: (surface, position - (window_point - location.to_f64())),
                    window: Some(window.id()),
                });
            }
            if rect.contains(window_point.x, window_point.y) {
                return None;
            }
        }
        self.layer_focus_at(position, false)
            .map(|focus| SurfaceTarget::Surface {
                focus,
                window: None,
            })
    }

    /// What the compositor owns at `point` of a window drawn at `rect`. Clients aren't told which
    /// of their tiled edges can move, so the edges between tiles belong to the compositor whoever
    /// draws the decorations.
    fn decoration_at(
        &self,
        window: &floaters_core::Window,
        managed: &crate::state::ManagedWindow,
        rect: Rect,
        point: Point<f64, Logical>,
    ) -> Option<crate::window::decorations::Hit> {
        if self.pointer_constraint.is_some() {
            return None;
        }
        let placement = window.placement();
        if matches!(placement, Placement::Snapped(_))
            && let Some(edge) = crate::window::decorations::border_edge(rect, point.x, point.y)
                .and_then(|edge| self.policy.resizable_edge(window.id(), edge))
        {
            return Some(crate::window::decorations::Hit::Resize(edge));
        }
        let title = title_height(&managed.surface, placement);
        crate::window::decorations::hit(rect, placement, title, point.x, point.y)
    }

    /// The target of a touch or stylus press at `position`.
    ///
    /// Fingers and pens are less precise than a mouse, so floating windows also resize from an
    /// invisible band outside their edges, and server-side borders resize diagonally further
    /// from each corner. The band of a window yields to anything stacked above it.
    pub(crate) fn coarse_target_at(&self, position: Point<f64, Logical>) -> Option<SurfaceTarget> {
        if self.is_locked() {
            return self.lock_target_at(position);
        }
        if self.secure.is_active() {
            return self.secure_target_at(position);
        }
        let target = self.target_at(position);
        let now = std::time::Instant::now();
        match target {
            Some(SurfaceTarget::Decoration(id, crate::window::decorations::Hit::Resize(edge))) => {
                let edge = self
                    .policy
                    .window(id)
                    .and_then(|window| {
                        let (rect, point) =
                            self.animations
                                .input_coordinates(id, window.geometry(), position, now);
                        crate::window::decorations::coarse_edge(rect, point.x, point.y)
                            .and_then(|edge| self.policy.resizable_edge(id, edge))
                    })
                    .unwrap_or(edge);
                return Some(SurfaceTarget::Decoration(
                    id,
                    crate::window::decorations::Hit::Resize(edge),
                ));
            }
            Some(SurfaceTarget::Decoration(..)) => return target,
            Some(SurfaceTarget::Surface { .. }) | None => {}
        }
        if self.recovery_prompt.is_some()
            || self.switcher.is_open()
            || self.overview.is_open()
            || self.screenshot.is_some()
            || self.layer_focus_at(position, true).is_some()
            || self.x11_popup_focus_at(position).is_some()
        {
            return target;
        }
        let dragged_toplevel = self.dragged_toplevel();
        for window in self
            .policy
            .windows()
            .rev()
            .filter(|window| self.policy.is_visible(window.id()))
            .filter(|window| dragged_toplevel != Some(window.id()))
        {
            let Some(managed) = self.windows.get(&window.id()) else {
                continue;
            };
            let (rect, point) =
                self.animations
                    .input_coordinates(window.id(), window.geometry(), position, now);
            if rect.contains(point.x, point.y)
                || (!self.tracked_popups.is_empty()
                    && window_popup_at(managed, window, position).is_some())
            {
                break;
            }
            if window.placement() == Placement::Floating
                && let Some(edge) = crate::window::decorations::coarse_edge(rect, point.x, point.y)
            {
                return Some(SurfaceTarget::Decoration(
                    window.id(),
                    crate::window::decorations::Hit::Resize(edge),
                ));
            }
        }
        target
    }

    pub(crate) fn surface_origin_for(&self, target: &WlSurface) -> Option<Point<f64, Logical>> {
        let mut offset: Point<i32, Logical> = (0, 0).into();
        let mut root = target.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            let delta = smithay::wayland::compositor::with_states(&root, |states| {
                states
                    .cached_state
                    .get::<smithay::wayland::compositor::SubsurfaceCachedState>()
                    .current()
                    .location
            });
            offset += delta;
            root = parent;
        }
        if self.is_locked() {
            return self
                .lock_surface_origin(&root)
                .map(|origin| origin + offset.to_f64());
        }
        if let Some(origin) = self.layer_surface_origin(&root) {
            return Some(origin + offset.to_f64());
        }
        if let Some(popup) = self
            .xwayland
            .popups
            .iter()
            .find(|popup| popup.surface == root && popup.visible(&self.policy, &self.windows))
        {
            return Some((popup.location() + offset).to_f64());
        }
        for window in self
            .policy
            .windows()
            .filter(|window| self.policy.is_visible(window.id()))
        {
            let Some(managed) = self.windows.get(&window.id()) else {
                continue;
            };
            let now = std::time::Instant::now();
            let (rect, _) = self.animations.input_coordinates(
                window.id(),
                window.geometry(),
                (0.0, 0.0).into(),
                now,
            );
            let origin = content_origin(managed, rect, window.placement());
            if managed.surface.wl_surface() == &root {
                return Some((origin + offset).to_f64());
            }
            if !self.tracked_popups.is_empty() {
                let popup_origin = window_geometry_origin(managed, rect, window.placement());
                for (popup, popup_offset) in
                    PopupManager::popups_for_surface(managed.surface.wl_surface())
                {
                    if popup.wl_surface() == &root {
                        return Some(
                            (popup_origin + popup_offset - popup.geometry().loc + offset).to_f64(),
                        );
                    }
                }
            }
        }
        None
    }

    fn x11_popup_focus_at(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.xwayland
            .popups
            .iter()
            .rev()
            .filter(|popup| popup.visible(&self.policy, &self.windows))
            .find_map(|popup| {
                under_from_surface_tree(
                    &popup.surface,
                    position,
                    popup.location(),
                    WindowSurfaceType::ALL,
                )
                .map(|(surface, location)| (surface, location.to_f64()))
            })
    }

    fn nearest_output_area(&self, position: Point<f64, Logical>) -> Option<Rect> {
        #[cfg(test)]
        if let Some((_, area)) = self.test_output_area {
            return Some(area);
        }
        let mut best: Option<(f64, Rect)> = None;
        let mut consider = |area: Rect| {
            let dist = distance(position, area);
            if best.is_none_or(|(best_dist, _)| dist.total_cmp(&best_dist).is_lt()) {
                best = Some((dist, area));
            }
        };
        if let Some(backend) = &self.backend {
            for (_, area) in backend.areas() {
                consider(area);
            }
        } else if let Some(headless) = &self.headless {
            for (_, area) in headless.areas() {
                consider(area);
            }
        } else if let Some(nested) = &self.nested {
            consider(nested.area());
        }
        best.map(|(_, area)| area)
    }

    /// Where a mouse motion to `to` leads when the corners of the screen the pointer is on stop
    /// it; see [`super::corners`].
    pub(super) fn stop_at_corners(&self, to: Point<f64, Logical>) -> Point<f64, Logical> {
        let from = self.pointer_location;
        match self.nearest_output_area(from) {
            Some(area) if !area.contains(to.x, to.y) => {
                super::corners::stop_at_corners(from, to, area, |point| {
                    self.output_at(point).is_some()
                })
            }
            _ => to,
        }
    }

    pub(crate) fn clamp_pointer_position(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<Point<f64, Logical>> {
        if !position.x.is_finite() || !position.y.is_finite() {
            return None;
        }
        let area = self.nearest_output_area(position)?;
        Some(
            (
                position.x.clamp(
                    f64::from(area.x()),
                    f64::from(area.x()) + f64::from(area.width()) - 1.0,
                ),
                position.y.clamp(
                    f64::from(area.y()),
                    f64::from(area.y()) + f64::from(area.height()) - 1.0,
                ),
            )
                .into(),
        )
    }

    /// The edge an interaction started with `edge` resizes, where `Some(None)` is a move. `None`
    /// means the window can't be resized there.
    #[expect(
        clippy::option_option,
        reason = "the inner option is the move or resize of an interaction"
    )]
    pub(crate) fn interaction_edge(
        &self,
        id: WindowId,
        edge: Option<ResizeEdge>,
    ) -> Option<Option<ResizeEdge>> {
        match edge {
            Some(edge) => self.policy.resizable_edge(id, edge).map(Some),
            None => Some(None),
        }
    }

    /// Windows whose geometry follows the pointer: the dragged one, or every tile beside the
    /// divider being moved.
    pub(crate) fn interactive_windows(&self) -> Vec<WindowId> {
        let Some(id) = self
            .interaction
            .as_ref()
            .map(|interaction| interaction.id)
            .or_else(|| self.touch.resized_tile())
        else {
            return Vec::new();
        };
        let resizing = self
            .interaction
            .as_ref()
            .is_none_or(|interaction| interaction.edge.is_some());
        let tiles = if resizing {
            self.policy.tile_group(id)
        } else {
            Vec::new()
        };
        if tiles.is_empty() { vec![id] } else { tiles }
    }
}

/// The popup surface of `window` under `position` and its global origin.
fn window_popup_at(
    managed: &crate::state::ManagedWindow,
    window: &floaters_core::Window,
    position: Point<f64, Logical>,
) -> Option<(WlSurface, Point<f64, Logical>)> {
    let origin = window_geometry_origin(managed, window.geometry(), window.placement());
    PopupManager::popups_for_surface(managed.surface.wl_surface()).find_map(|(popup, offset)| {
        under_from_surface_tree(
            popup.wl_surface(),
            position,
            origin + offset - popup.geometry().loc,
            WindowSurfaceType::ALL,
        )
        .map(|(surface, location)| (surface, location.to_f64()))
    })
}
