//! Popup placement inside the output.
use super::State;
use floaters_core::Placement;
use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, Rectangle},
    wayland::{
        compositor,
        shell::xdg::{PopupSurface, PositionerState, XDG_POPUP_ROLE, XdgPopupSurfaceData},
    },
};

impl State {
    pub(crate) fn cleanup_popups(&mut self) {
        if self.tracked_popups.is_empty() {
            return;
        }
        self.popups.cleanup();
        self.tracked_popups
            .retain(|surface| self.popups.find_popup(surface).is_some());
    }
    /// Constrains `positioner` for `surface` to its output's work area, or output bounds when the
    /// owning window is fullscreen. Coordinates stay relative to the immediate parent's XDG window
    /// geometry.
    pub(super) fn constrain_popup(
        &self,
        surface: &PopupSurface,
        positioner: PositionerState,
    ) -> Rectangle<i32, Logical> {
        let positioner = sanitize_positioner(positioner);
        let Some((root, parent_offset)) = popup_root_and_offset(surface) else {
            return positioner.get_geometry();
        };
        let Some(id) = self.window_id(&root) else {
            return positioner.get_geometry();
        };
        let (Some(managed), Some(window)) = (self.windows.get(&id), self.policy.window(id)) else {
            return positioner.get_geometry();
        };
        let toplevel_origin =
            crate::scene::window_geometry_origin(managed, window.geometry(), window.placement());
        let parent_origin: Point<i32, Logical> = (
            toplevel_origin.x.saturating_add(parent_offset.x),
            toplevel_origin.y.saturating_add(parent_offset.y),
        )
            .into();
        let output_id = if window.placement() == Placement::Floating {
            let anchor_x = f64::from(parent_origin.x)
                + f64::from(positioner.anchor_rect.loc.x)
                + f64::from(positioner.anchor_rect.size.w) * 0.5;
            let anchor_y = f64::from(parent_origin.y)
                + f64::from(positioner.anchor_rect.loc.y)
                + f64::from(positioner.anchor_rect.size.h) * 0.5;
            self.policy
                .outputs()
                .find(|output| {
                    self.policy
                        .output_bounds(*output)
                        .is_some_and(|bounds| bounds.contains(anchor_x, anchor_y))
                })
                .unwrap_or_else(|| window.output())
        } else {
            window.output()
        };
        let bounds = if window.placement() == Placement::Fullscreen {
            self.policy.output_bounds(output_id)
        } else {
            self.policy
                .work_area(output_id)
                .or_else(|| self.policy.output_bounds(output_id))
        };
        let Some(bounds) = bounds else {
            return positioner.get_geometry();
        };
        let target = Rectangle::new(
            (
                bounds
                    .x()
                    .saturating_sub(parent_origin.x)
                    .clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD),
                bounds
                    .y()
                    .saturating_sub(parent_origin.y)
                    .clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD),
            )
                .into(),
            (
                i32::try_from(bounds.width())
                    .expect("validated output width")
                    .clamp(1, MAX_POPUP_COORD),
                i32::try_from(bounds.height())
                    .expect("validated output height")
                    .clamp(1, MAX_POPUP_COORD),
            )
                .into(),
        );
        positioner.get_unconstrained_geometry(target)
    }
}
/// Keeps client-supplied positioner coordinates far from `i32` overflow in Smithay's constraint math.
const MAX_POPUP_COORD: i32 = 100_000_000;

fn sanitize_positioner(mut positioner: PositionerState) -> PositionerState {
    positioner.rect_size.w = positioner.rect_size.w.clamp(0, MAX_POPUP_COORD);
    positioner.rect_size.h = positioner.rect_size.h.clamp(0, MAX_POPUP_COORD);
    positioner.anchor_rect.loc.x = positioner
        .anchor_rect
        .loc
        .x
        .clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD);
    positioner.anchor_rect.loc.y = positioner
        .anchor_rect
        .loc
        .y
        .clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD);
    positioner.anchor_rect.size.w = positioner.anchor_rect.size.w.clamp(0, MAX_POPUP_COORD);
    positioner.anchor_rect.size.h = positioner.anchor_rect.size.h.clamp(0, MAX_POPUP_COORD);
    positioner.offset.x = positioner.offset.x.clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD);
    positioner.offset.y = positioner.offset.y.clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD);
    positioner
}

/// Walks a popup's parent chain to its root surface and returns the immediate parent's geometry
/// origin relative to that root's XDG window geometry.
fn popup_root_and_offset(surface: &PopupSurface) -> Option<(WlSurface, Point<i32, Logical>)> {
    let mut parent = surface.get_parent_surface()?;
    let mut offset: Point<i32, Logical> = (0, 0).into();
    for _ in 0..64 {
        if compositor::get_role(&parent) != Some(XDG_POPUP_ROLE) {
            return Some((parent, offset));
        }
        let (loc, next_parent) = compositor::with_states(&parent, |states| {
            let attributes = states.data_map.get::<XdgPopupSurfaceData>()?.lock().ok()?;
            let loc = attributes
                .server_pending
                .as_ref()
                .unwrap_or_else(|| attributes.current_server_state())
                .geometry
                .loc;
            Some((loc, attributes.parent.clone()?))
        })?;
        offset.x = offset.x.saturating_add(loc.x);
        offset.y = offset.y.saturating_add(loc.y);
        parent = next_parent;
    }
    None
}
