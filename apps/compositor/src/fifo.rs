//! `wp_fifo_manager_v1` / `wp_fifo_v1`: display refresh barriers for client commits.
//!
//! Each `set_barrier` arms a double-buffered [`Barrier`] when its commit applies; a subsequent
//! `wait_barrier` blocks its commit until the previous barrier is cleared. Visible surfaces clear
//! barriers after latching a frame on their primary scanout output. Non-rendered surfaces (occluded,
//! minimized, off-workspace, behind secure/screenshot overlays, or while the session is paused) are
//! cleared on a bounded fallback interval so clients always make forward progress without waking an
//! idle compositor.
use crate::protocol::State;
use smithay::{
    desktop::utils::{surface_primary_scanout_output, with_surfaces_surface_tree},
    output::Output,
    reexports::{
        wayland_protocols::wp::fifo::v1::server::{
            wp_fifo_manager_v1::{self, WpFifoManagerV1},
            wp_fifo_v1::{self, WpFifoV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::ClientId, protocol::wl_surface::WlSurface,
        },
    },
    wayland::compositor::{
        self, Barrier, Cacheable, add_blocker, add_pre_commit_hook, is_sync_subsurface, with_states,
    },
};
use std::{cell::RefCell, time::Duration};

/// Maximum time an unrendered surface's FIFO barrier stays armed before the fallback clears it.
/// Slow enough to keep occluded games from spinning; fast enough that resizes and closes stay live.
pub(crate) const FALLBACK_INTERVAL: Duration = Duration::from_millis(100);

/// Global state tracking surfaces that currently hold an unsignaled FIFO barrier.
#[derive(Default)]
pub(crate) struct FifoState {
    active: Vec<ActiveBarrier>,
}

struct ActiveBarrier {
    surface: Weak<WlSurface>,
    set_at: Duration,
}

/// Advertises the `wp_fifo_manager_v1` v1 global.
pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, WpFifoManagerV1, _>(1, ());
}

/// Double-buffered request flags for `wp_fifo_v1`.
#[derive(Debug, Default, Copy, Clone)]
struct FifoCachedState {
    set_barrier: bool,
    wait_barrier: bool,
}

impl Cacheable for FifoCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        std::mem::take(self)
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// Double-buffered barrier state held on a surface.
#[derive(Debug, Default)]
struct FifoBarrierCachedState {
    barrier: Option<Barrier>,
}

impl Cacheable for FifoBarrierCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        Self {
            barrier: self.barrier.clone(),
        }
    }

    fn merge_into(mut self, into: &mut Self, _dh: &DisplayHandle) {
        let Some(barrier) = self.barrier.take() else {
            return;
        };
        if into.barrier.as_ref() == Some(&barrier) || barrier.is_signaled() {
            return;
        }
        if let Some(previous) = into.barrier.replace(barrier) {
            previous.signal();
        }
    }
}

/// Tracks the single active `wp_fifo_v1` object allowed per `wl_surface`.
struct FifoMarker(Option<WpFifoV1>);

impl FifoState {
    /// Records `surface` if its newly applied commit carries an unsignaled FIFO barrier.
    pub(crate) fn on_commit(&mut self, surface: &WlSurface, now: Duration) {
        let has_unsignaled = with_states(surface, |states| {
            if states.data_map.get::<RefCell<FifoMarker>>().is_none() {
                return false;
            }
            states
                .cached_state
                .get::<FifoBarrierCachedState>()
                .current()
                .barrier
                .as_ref()
                .is_some_and(|barrier| !barrier.is_signaled())
        });
        if !has_unsignaled {
            return;
        }
        if let Some(entry) = self
            .active
            .iter_mut()
            .find(|entry| entry.surface == *surface)
        {
            entry.set_at = now;
        } else {
            self.prune();
            self.active.push(ActiveBarrier {
                surface: surface.downgrade(),
                set_at: now,
            });
        }
    }

    /// Whether any surface currently holds a tracked FIFO barrier.
    pub(crate) fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    /// Removes dead surfaces and entries whose current barrier has already been cleared.
    pub(crate) fn prune(&mut self) {
        if self.active.is_empty() {
            return;
        }
        self.active.retain(|entry| {
            let Ok(surface) = entry.surface.upgrade() else {
                return false;
            };
            with_states(&surface, |states| {
                states
                    .cached_state
                    .get::<FifoBarrierCachedState>()
                    .current()
                    .barrier
                    .as_ref()
                    .is_some_and(|barrier| !barrier.is_signaled())
            })
        });
    }

    /// Next fallback wakeup for any tracked surface whose barrier is still pending, or `None`
    /// when every active barrier has already been cleared.
    pub(crate) fn next_deadline(&self) -> Option<Duration> {
        self.active
            .iter()
            .filter(|entry| {
                let Ok(surface) = entry.surface.upgrade() else {
                    return false;
                };
                with_states(&surface, |states| {
                    states
                        .cached_state
                        .get::<FifoBarrierCachedState>()
                        .current()
                        .barrier
                        .as_ref()
                        .is_some_and(|barrier| !barrier.is_signaled())
                })
            })
            .map(|entry| entry.set_at.saturating_add(FALLBACK_INTERVAL))
            .min()
    }

    /// Clears barriers that have been waiting at least [`FALLBACK_INTERVAL`] without a render.
    pub(crate) fn clear_expired(&mut self, now: Duration) -> Vec<Client> {
        let mut signaled = Vec::new();
        self.active.retain(|entry| {
            let Ok(surface) = entry.surface.upgrade() else {
                return false;
            };
            let due = now.saturating_sub(entry.set_at) >= FALLBACK_INTERVAL;
            with_states(&surface, |states| {
                let mut guard = states.cached_state.get::<FifoBarrierCachedState>();
                let current = guard.current();
                if due {
                    if let Some(barrier) = current.barrier.take()
                        && !barrier.is_signaled()
                    {
                        barrier.signal();
                        if let Some(client) = surface.client() {
                            signaled.push(client);
                        }
                    }
                    false
                } else {
                    current
                        .barrier
                        .as_ref()
                        .is_some_and(|barrier| !barrier.is_signaled())
                }
            })
        });
        signaled
    }

    /// Clears every tracked barrier immediately (for example when all outputs vanish).
    #[cfg(test)]
    pub(crate) fn clear_all(&mut self) -> Vec<Client> {
        let mut signaled = Vec::new();
        for entry in self.active.drain(..) {
            if let Ok(surface) = entry.surface.upgrade() {
                clear_surface_barrier(&surface, &mut signaled);
            }
        }
        signaled
    }
}

/// Clears barriers on `root` and its subsurface tree after a frame latches on `output`.
///
/// When `output` is `Some`, a surface is cleared only when `output` is its primary scanout
/// output so multi-output windows follow one refresh cadence and occluded surfaces fall back
/// to [`FALLBACK_INTERVAL`]. Pass `None` for cursor-only updates that bypass scene scanout
/// tracking.
pub(crate) fn clear_surface_tree(
    root: &WlSurface,
    output: Option<&Output>,
    signaled: &mut Vec<Client>,
) {
    with_surfaces_surface_tree(root, |surface, data| {
        if let Some(output) = output
            && surface_primary_scanout_output(surface, data).as_ref() != Some(output)
        {
            return;
        }
        clear_surface_barrier_data(surface, data, signaled);
    });
}

#[cfg(test)]
fn clear_surface_barrier(surface: &WlSurface, signaled: &mut Vec<Client>) {
    with_states(surface, |data| {
        clear_surface_barrier_data(surface, data, signaled);
    });
}

fn clear_surface_barrier_data(
    surface: &WlSurface,
    data: &smithay::wayland::compositor::SurfaceData,
    signaled: &mut Vec<Client>,
) {
    if data.data_map.get::<RefCell<FifoMarker>>().is_none() {
        return;
    }
    let Some(barrier) = data
        .cached_state
        .get::<FifoBarrierCachedState>()
        .current()
        .barrier
        .take()
    else {
        return;
    };
    if barrier.is_signaled() {
        return;
    }
    barrier.signal();
    if let Some(client) = surface.client() {
        signaled.push(client);
    }
}

/// Returns whether `surface` currently has an unsignaled FIFO barrier in its applied state.
#[cfg(test)]
pub(crate) fn has_active_barrier(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<FifoBarrierCachedState>()
            .current()
            .barrier
            .as_ref()
            .is_some_and(|barrier| !barrier.is_signaled())
    })
}

impl GlobalDispatch<WpFifoManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WpFifoManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WpFifoManagerV1, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WpFifoManagerV1,
        request: wp_fifo_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_fifo_manager_v1::Request::GetFifo { id, surface } => {
                let (is_initial, has_active) = with_states(&surface, |states| {
                    let marker = states.data_map.get::<RefCell<FifoMarker>>();
                    (
                        marker.is_none(),
                        marker.is_some_and(|m| m.borrow().0.is_some()),
                    )
                });
                if has_active {
                    // Initialize the new object before posting the error so the Rust backend
                    // always has object data if teardown inspects it.
                    let _ = data_init.init(id, surface.downgrade());
                    resource.post_error(
                        wp_fifo_manager_v1::Error::AlreadyExists,
                        "the surface already has a fifo object associated",
                    );
                    return;
                }
                if is_initial {
                    install_pre_commit_hook(&surface);
                }
                let fifo = data_init.init(id, surface.downgrade());
                with_states(&surface, |states| {
                    states
                        .data_map
                        .get_or_insert(|| RefCell::new(FifoMarker(None)))
                        .borrow_mut()
                        .0 = Some(fifo);
                });
            }
            wp_fifo_manager_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

fn install_pre_commit_hook(surface: &WlSurface) {
    add_pre_commit_hook::<State, _>(surface, |_state, _dh, surface| {
        let wait_barrier = with_states(surface, |states| {
            let fifo_state = *states.cached_state.get::<FifoCachedState>().pending();
            // Retrieve any previously set barrier before `set_barrier` overwrites pending state.
            let wait_barrier = fifo_state
                .wait_barrier
                .then(|| {
                    states
                        .cached_state
                        .get::<FifoBarrierCachedState>()
                        .pending()
                        .barrier
                        .take()
                })
                .flatten();
            if fifo_state.set_barrier {
                states
                    .cached_state
                    .get::<FifoBarrierCachedState>()
                    .pending()
                    .barrier = Some(Barrier::new(false));
            }
            wait_barrier
        });

        if let Some(barrier) = wait_barrier {
            // Spec: ignore wait_barrier for synchronized subsurfaces or already-cleared barriers.
            if !barrier.is_signaled() && !is_sync_subsurface(surface) {
                add_blocker(surface, barrier);
            }
        }
    });
}

impl Dispatch<WpFifoV1, Weak<WlSurface>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WpFifoV1,
        request: wp_fifo_v1::Request,
        data: &Weak<WlSurface>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_fifo_v1::Request::SetBarrier => {
                let Ok(surface) = data.upgrade() else {
                    resource.post_error(
                        wp_fifo_v1::Error::SurfaceDestroyed,
                        "the surface associated with this fifo object has been destroyed",
                    );
                    return;
                };
                with_states(&surface, |states| {
                    states
                        .cached_state
                        .get::<FifoCachedState>()
                        .pending()
                        .set_barrier = true;
                });
            }
            wp_fifo_v1::Request::WaitBarrier => {
                let Ok(surface) = data.upgrade() else {
                    resource.post_error(
                        wp_fifo_v1::Error::SurfaceDestroyed,
                        "the surface associated with this fifo object has been destroyed",
                    );
                    return;
                };
                with_states(&surface, |states| {
                    states
                        .cached_state
                        .get::<FifoCachedState>()
                        .pending()
                        .wait_barrier = true;
                });
            }
            wp_fifo_v1::Request::Destroy => {
                clear_marker(resource, data);
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(
        _state: &mut Self,
        _client: ClientId,
        resource: &WpFifoV1,
        data: &Weak<WlSurface>,
    ) {
        clear_marker(resource, data);
    }
}

fn clear_marker(resource: &WpFifoV1, surface: &Weak<WlSurface>) {
    if let Ok(surface) = surface.upgrade() {
        compositor::with_states(&surface, |states| {
            if let Some(marker) = states.data_map.get::<RefCell<FifoMarker>>() {
                let mut marker = marker.borrow_mut();
                if marker.0.as_ref() == Some(resource) {
                    marker.0 = None;
                }
            }
        });
    }
}
