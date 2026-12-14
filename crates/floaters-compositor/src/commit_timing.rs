//! `wp_commit_timing_manager_v1` / `wp_commit_timer_v1`: target presentation times for commits.
//!
//! A client timestamp is expressed in the compositor's monotonic presentation clock (`wp_presentation`).
//! Commits whose target time lies in the future receive a [`Barrier`] blocker and wait until either
//! a fixed-refresh output is about to latch a frame whose presentation time is at or after the
//! target, or the monotonic clock itself reaches the target time.
use crate::protocol::State;
use smithay::{
    reexports::{
        wayland_protocols::wp::commit_timing::v1::server::{
            wp_commit_timer_v1::{self, WpCommitTimerV1},
            wp_commit_timing_manager_v1::{self, WpCommitTimingManagerV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::ClientId, protocol::wl_surface::WlSurface,
        },
    },
    wayland::compositor::{self, Barrier, add_blocker, add_pre_commit_hook, with_states},
};
use std::{cell::RefCell, time::Duration};

const NANOS_PER_SEC: u32 = 1_000_000_000;
/// Cap on pending timers tracked across all clients so a misbehaving client cannot exhaust memory.
const MAX_PENDING_TIMERS: usize = 4096;

/// Tracks pending commit-timing barriers across all clients.
#[derive(Default)]
pub(crate) struct CommitTimingState {
    pending: Vec<PendingTimer>,
}

struct PendingTimer {
    target: Duration,
    surface: Weak<WlSurface>,
    barrier: Barrier,
}

/// Advertises `wp_commit_timing_manager_v1` v1 alongside `wp_presentation`.
pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, WpCommitTimingManagerV1, _>(1, ());
}

/// Per-surface pending timestamp cleared on `wl_surface.commit`.
#[derive(Default)]
struct CommitTimerPending {
    timestamp: Option<Duration>,
}

/// Tracks the single active `wp_commit_timer_v1` object allowed per `wl_surface`.
struct CommitTimerMarker(Option<WpCommitTimerV1>);

impl CommitTimingState {
    fn register(&mut self, surface: &WlSurface, target: Duration) -> Barrier {
        self.prune_dead();
        let barrier = Barrier::new(false);
        if self.pending.len() >= MAX_PENDING_TIMERS {
            // Release the earliest entry to stay bounded without wedging the queue.
            if let Some(pos) = self
                .pending
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.target)
                .map(|(index, _)| index)
            {
                let evicted = self.pending.swap_remove(pos);
                evicted.barrier.signal();
            }
        }
        self.pending.push(PendingTimer {
            target,
            surface: surface.downgrade(),
            barrier: barrier.clone(),
        });
        barrier
    }

    fn prune_dead(&mut self) {
        self.pending
            .retain(|entry| entry.surface.is_alive() && !entry.barrier.is_signaled());
    }

    /// Signals every pending timer with `target <= cutoff` (for wall-clock progression and
    /// unrendered/VRR surfaces) and returns the affected clients.
    pub(crate) fn release_due(&mut self, cutoff: Duration) -> Vec<Client> {
        let mut signaled = Vec::new();
        self.pending.retain(|entry| {
            let Ok(surface) = entry.surface.upgrade() else {
                return false;
            };
            if entry.barrier.is_signaled() {
                return false;
            }
            if entry.target <= cutoff {
                entry.barrier.signal();
                if let Some(client) = surface.client() {
                    signaled.push(client);
                }
                false
            } else {
                true
            }
        });
        signaled
    }

    /// Signals timers whose target time is `<= presentation_target` for surfaces satisfying
    /// `matches`, so a fixed-refresh output latches those commits on the exact refresh at or
    /// after their requested presentation time.
    pub(crate) fn release_for_presentation(
        &mut self,
        presentation_target: Duration,
        matches: impl Fn(&WlSurface) -> bool,
    ) -> Vec<Client> {
        let mut signaled = Vec::new();
        self.pending.retain(|entry| {
            let Ok(surface) = entry.surface.upgrade() else {
                return false;
            };
            if entry.barrier.is_signaled() {
                return false;
            }
            if entry.target <= presentation_target && matches(&surface) {
                entry.barrier.signal();
                if let Some(client) = surface.client() {
                    signaled.push(client);
                }
                false
            } else {
                true
            }
        });
        signaled
    }

    /// Earliest wakeup time needed to service any pending commit timer, accounting for an
    /// output's fixed-refresh phase and latch lead when available.
    pub(crate) fn next_deadline(
        &self,
        now: Duration,
        wakeup_for: impl Fn(&WlSurface, Duration) -> Duration,
    ) -> Option<Duration> {
        self.pending
            .iter()
            .filter_map(|entry| {
                if entry.barrier.is_signaled() {
                    return None;
                }
                let surface = entry.surface.upgrade().ok()?;
                Some(wakeup_for(&surface, entry.target).max(now))
            })
            .min()
    }

    /// Returns whether any pending commit timers are currently queued.
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Number of pending timers, for tests.
    #[cfg(test)]
    pub(crate) fn pending_count(&self) -> usize {
        self.pending
            .iter()
            .filter(|entry| entry.surface.is_alive() && !entry.barrier.is_signaled())
            .count()
    }
}

impl GlobalDispatch<WpCommitTimingManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WpCommitTimingManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WpCommitTimingManagerV1, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WpCommitTimingManagerV1,
        request: wp_commit_timing_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_commit_timing_manager_v1::Request::GetTimer { id, surface } => {
                let (is_initial, has_active) = with_states(&surface, |states| {
                    let marker = states.data_map.get::<RefCell<CommitTimerMarker>>();
                    (
                        marker.is_none(),
                        marker.is_some_and(|m| m.borrow().0.is_some()),
                    )
                });
                if has_active {
                    let _ = data_init.init(id, surface.downgrade());
                    resource.post_error(
                        wp_commit_timing_manager_v1::Error::CommitTimerExists,
                        "the surface already has a commit timer object associated",
                    );
                    return;
                }
                if is_initial {
                    install_pre_commit_hook(&surface);
                }
                let timer = data_init.init(id, surface.downgrade());
                with_states(&surface, |states| {
                    states
                        .data_map
                        .get_or_insert(|| RefCell::new(CommitTimerMarker(None)))
                        .borrow_mut()
                        .0 = Some(timer);
                });
            }
            wp_commit_timing_manager_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

fn install_pre_commit_hook(surface: &WlSurface) {
    add_pre_commit_hook::<State, _>(surface, |state, _dh, surface| {
        let target = with_states(surface, |states| {
            states
                .data_map
                .get::<RefCell<CommitTimerPending>>()
                .and_then(|pending| pending.borrow_mut().timestamp.take())
        });
        let Some(target) = target else {
            return;
        };
        let now = Duration::from(state.clock.now());
        if target > now {
            let barrier = state.commit_timing.register(surface, target);
            add_blocker(surface, barrier);
        }
    });
}

impl Dispatch<WpCommitTimerV1, Weak<WlSurface>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WpCommitTimerV1,
        request: wp_commit_timer_v1::Request,
        data: &Weak<WlSurface>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_commit_timer_v1::Request::SetTimestamp {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let Ok(surface) = data.upgrade() else {
                    resource.post_error(
                        wp_commit_timer_v1::Error::SurfaceDestroyed,
                        "the surface associated with this commit timer has been destroyed",
                    );
                    return;
                };
                if tv_nsec >= NANOS_PER_SEC {
                    resource.post_error(
                        wp_commit_timer_v1::Error::InvalidTimestamp,
                        "tv_nsec must be less than 1_000_000_000",
                    );
                    return;
                }
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                let target = Duration::new(secs, tv_nsec);
                let duplicate = with_states(&surface, |states| {
                    let mut pending = states
                        .data_map
                        .get_or_insert(|| RefCell::new(CommitTimerPending::default()))
                        .borrow_mut();
                    if pending.timestamp.is_some() {
                        true
                    } else {
                        pending.timestamp = Some(target);
                        false
                    }
                });
                if duplicate {
                    resource.post_error(
                        wp_commit_timer_v1::Error::TimestampExists,
                        "a timestamp is already pending for this commit",
                    );
                }
            }
            wp_commit_timer_v1::Request::Destroy => {
                clear_marker(resource, data);
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(
        _state: &mut Self,
        _client: ClientId,
        resource: &WpCommitTimerV1,
        data: &Weak<WlSurface>,
    ) {
        clear_marker(resource, data);
    }
}

fn clear_marker(resource: &WpCommitTimerV1, surface: &Weak<WlSurface>) {
    if let Ok(surface) = surface.upgrade() {
        compositor::with_states(&surface, |states| {
            if let Some(marker) = states.data_map.get::<RefCell<CommitTimerMarker>>() {
                let mut marker = marker.borrow_mut();
                if marker.0.as_ref() == Some(resource) {
                    marker.0 = None;
                }
            }
        });
    }
}
