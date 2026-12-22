//! `wp_tearing_control_manager_v1` / `wp_tearing_control_v1`: per-surface tearing hints.
//!
//! Stores the double-buffered [`PresentationHint`] on each `wl_surface`. Only fullscreen windows
//! on non-VRR DRM outputs without covering overlays or modesets are eligible to submit async
//! page flips; every other surface keeps normal vsync presentation.
use crate::protocol::State;
use smithay::{
    desktop::utils::with_surfaces_surface_tree,
    reexports::{
        wayland_protocols::wp::tearing_control::v1::server::{
            wp_tearing_control_manager_v1::{self, WpTearingControlManagerV1},
            wp_tearing_control_v1::{self, PresentationHint, WpTearingControlV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
            backend::ClientId, protocol::wl_surface::WlSurface,
        },
    },
    wayland::compositor::{self, Cacheable, with_states},
};
use std::cell::RefCell;

/// Advertises `wp_tearing_control_manager_v1` v1.
pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, WpTearingControlManagerV1, _>(1, ());
}

/// Double-buffered presentation hint for a surface.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct TearingControlCachedState {
    hint: PresentationHint,
}

impl Default for TearingControlCachedState {
    fn default() -> Self {
        Self {
            hint: PresentationHint::Vsync,
        }
    }
}

impl Cacheable for TearingControlCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// Tracks the single active `wp_tearing_control_v1` object allowed per `wl_surface`.
struct TearingMarker(Option<WpTearingControlV1>);

/// Returns whether `root` or any surface in its tree currently requests async presentation.
pub(crate) fn surface_tree_allows_tearing(root: &WlSurface) -> bool {
    let mut allowed = false;
    with_surfaces_surface_tree(root, |_surface, data| {
        if !allowed {
            allowed = data
                .cached_state
                .get::<TearingControlCachedState>()
                .current()
                .hint
                == PresentationHint::Async;
        }
    });
    allowed
}

/// Returns the committed presentation hint on `surface`, for tests.
#[cfg(test)]
pub(crate) fn presentation_hint(surface: &WlSurface) -> PresentationHint {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<TearingControlCachedState>()
            .current()
            .hint
    })
}

impl GlobalDispatch<WpTearingControlManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WpTearingControlManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WpTearingControlManagerV1, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WpTearingControlManagerV1,
        request: wp_tearing_control_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_tearing_control_manager_v1::Request::GetTearingControl { id, surface } => {
                let has_active = with_states(&surface, |states| {
                    states
                        .data_map
                        .get::<RefCell<TearingMarker>>()
                        .is_some_and(|marker| marker.borrow().0.is_some())
                });
                if has_active {
                    let _ = data_init.init(id, surface.downgrade());
                    resource.post_error(
                        wp_tearing_control_manager_v1::Error::TearingControlExists,
                        "the surface already has a tearing control object associated",
                    );
                    return;
                }
                let control = data_init.init(id, surface.downgrade());
                with_states(&surface, |states| {
                    states
                        .data_map
                        .get_or_insert(|| RefCell::new(TearingMarker(None)))
                        .borrow_mut()
                        .0 = Some(control);
                });
            }
            wp_tearing_control_manager_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl Dispatch<WpTearingControlV1, Weak<WlSurface>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WpTearingControlV1,
        request: wp_tearing_control_v1::Request,
        data: &Weak<WlSurface>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_tearing_control_v1::Request::SetPresentationHint { hint } => {
                let Ok(surface) = data.upgrade() else {
                    // Per spec, tearing control becomes inert if its wl_surface was destroyed.
                    return;
                };
                if let WEnum::Value(hint) = hint {
                    with_states(&surface, |states| {
                        states
                            .cached_state
                            .get::<TearingControlCachedState>()
                            .pending()
                            .hint = hint;
                    });
                }
            }
            wp_tearing_control_v1::Request::Destroy => {
                revert_on_destroy(resource, data);
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(
        _state: &mut Self,
        _client: ClientId,
        resource: &WpTearingControlV1,
        data: &Weak<WlSurface>,
    ) {
        revert_on_destroy(resource, data);
    }
}

fn revert_on_destroy(resource: &WpTearingControlV1, surface: &Weak<WlSurface>) {
    if let Ok(surface) = surface.upgrade() {
        compositor::with_states(&surface, |states| {
            let owned = states
                .data_map
                .get::<RefCell<TearingMarker>>()
                .is_some_and(|marker| {
                    let mut marker = marker.borrow_mut();
                    if marker.0.as_ref() == Some(resource) {
                        marker.0 = None;
                        true
                    } else {
                        false
                    }
                });
            if owned {
                // Spec: destroying the tearing control reverts the hint to vsync on next commit.
                states
                    .cached_state
                    .get::<TearingControlCachedState>()
                    .pending()
                    .hint = PresentationHint::Vsync;
            }
        });
    }
}
