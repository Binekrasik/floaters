//! Tracks which Alt+Tab session each overlay buffer shows.
//!
//! The shell names the session on the overlay's `wl_surface` through a private protocol, on the
//! connection that commits the buffers. Each name travels as double-buffered state, so smithay
//! applies it with the commit that carries the buffer, in commit order and past any fence wait.
//! [`surface_committed`] then applies the name only to a commit that attaches a new buffer. A
//! commit that fails to present or only requests a frame callback leaves the name waiting for
//! the next buffer. Reading [`committed`] and the surface's current buffer in the same frame
//! therefore always describes the same pixels.
use super::chrome::{CommittedContent, ShrunkCard};
use crate::protocol::State;
use floaters_protocols::server::{
    floaters_switcher_content_manager_v1::{self, FloatersSwitcherContentManagerV1},
    floaters_switcher_surface_content_v1::{self, FloatersSwitcherSurfaceContentV1},
};
use smithay::{
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
        protocol::wl_surface::WlSurface,
    },
    wayland::compositor::{
        BufferAssignment, Cacheable, SurfaceAttributes, SurfaceData, with_states,
    },
};
use std::{sync::Mutex, time::Instant};

/// [`ShrunkCard::scale`] of a card drawn at its full size.
pub(super) const SHRUNK_ONE: u32 = 1 << 16;

/// Joins the two halves a 64-bit value crosses the wire in.
fn join(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// What a surface's next buffer shows, as named by the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Named {
    chrome: Option<u64>,
    selected: Option<u64>,
    shrunk: Option<ShrunkCard>,
}

/// The latest name in this surface's double-buffered state.
///
/// `current` keeps the most recent name across commits; only a commit with a buffer turns it into
/// [`CommittedContent`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LatestName(Option<Named>);

impl Cacheable for LatestName {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        Self(self.0.take())
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        if self.0.is_some() {
            into.0 = self.0;
        }
    }
}

type Committed = Mutex<Option<CommittedContent>>;

pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, FloatersSwitcherContentManagerV1, _>(2, ());
}

/// What the buffer `surface` holds shows, if the shell has named it.
pub(crate) fn committed(surface: &WlSurface) -> Option<CommittedContent> {
    with_states(surface, |states| {
        let slot = states.data_map.get::<Committed>()?;
        *slot.lock().expect("no panic holds this lock")
    })
}

/// Applies the surface's latest name when this commit attached a new buffer.
///
/// Call before smithay's buffer handler consumes the assignment. A commit that detaches the buffer
/// forgets what the surface showed, and a commit without a buffer change leaves everything alone.
pub(crate) fn surface_committed(surface: &WlSurface) {
    with_states(surface, apply_commit);
}

fn apply_commit(states: &SurfaceData) {
    let Some(slot) = states.data_map.get::<Committed>() else {
        return;
    };
    let mut attributes = states.cached_state.get::<SurfaceAttributes>();
    let Some(buffer) = attributes.current().buffer.as_ref() else {
        return;
    };
    let name = match buffer {
        BufferAssignment::NewBuffer(_) => states.cached_state.get::<LatestName>().current().0,
        BufferAssignment::Removed => None,
    };
    *slot.lock().expect("no panic holds this lock") = name.map(|name| CommittedContent {
        chrome: name.chrome,
        selected: name.selected,
        shrunk: name.shrunk,
        at: Instant::now(),
    });
}

impl GlobalDispatch<FloatersSwitcherContentManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<FloatersSwitcherContentManagerV1>,
        _global: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<FloatersSwitcherContentManagerV1, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &FloatersSwitcherContentManagerV1,
        request: floaters_switcher_content_manager_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        // Only `Destroy` remains, and it needs no work here.
        if let floaters_switcher_content_manager_v1::Request::GetSurfaceContent { id, surface } =
            request
        {
            with_states(&surface, |states| {
                states
                    .data_map
                    .insert_if_missing_threadsafe(Committed::default);
            });
            data_init.init(id, surface.downgrade());
        }
    }
}

impl Dispatch<FloatersSwitcherSurfaceContentV1, Weak<WlSurface>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &FloatersSwitcherSurfaceContentV1,
        request: floaters_switcher_surface_content_v1::Request,
        surface: &Weak<WlSurface>,
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let named = match request {
            floaters_switcher_surface_content_v1::Request::SetSession {
                chrome_hi,
                chrome_lo,
                selected_hi,
                selected_lo,
            } => Named {
                chrome: Some(join(chrome_hi, chrome_lo)),
                selected: Some(join(selected_hi, selected_lo)),
                shrunk: None,
            },
            floaters_switcher_surface_content_v1::Request::ClearSession => Named {
                chrome: None,
                selected: None,
                shrunk: None,
            },
            floaters_switcher_surface_content_v1::Request::SetShrunkCard {
                window_hi,
                window_lo,
                scale,
            } => {
                if let Ok(surface) = surface.upgrade() {
                    with_states(&surface, |states| {
                        let mut name = states.cached_state.get::<LatestName>();
                        if let Some(named) = &mut name.pending().0 {
                            named.shrunk = Some(ShrunkCard {
                                window: join(window_hi, window_lo),
                                scale: scale.clamp(1, SHRUNK_ONE),
                            });
                        }
                    });
                }
                return;
            }
            // Only `Destroy` remains, and the generated enum is non-exhaustive.
            _ => return,
        };
        // A client can destroy the wl_surface first; the name then has nowhere to go.
        if let Ok(surface) = surface.upgrade() {
            with_states(&surface, |states| {
                states.cached_state.get::<LatestName>().pending().0 = Some(named);
            });
        }
    }
}
