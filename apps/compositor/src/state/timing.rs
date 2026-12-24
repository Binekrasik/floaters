//! Commits held back by fences, FIFO barriers and target times.
use super::State;
use floaters_core::Placement;
use rustix::event::{PollFd, PollFlags, Timespec};
use smithay::{
    backend::allocator::dmabuf::Dmabuf,
    reexports::{
        calloop::{Interest, Mode, PostAction, generic::Generic},
        wayland_server::{
            Client, Resource, backend::DisconnectReason, protocol::wl_surface::WlSurface,
        },
    },
    wayland::compositor::{self, CompositorHandler},
};
use std::{
    os::fd::OwnedFd,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

pub(super) struct DeferredAcquireBlocker(pub(super) std::sync::Arc<std::sync::atomic::AtomicBool>);

impl smithay::wayland::compositor::Blocker for DeferredAcquireBlocker {
    fn state(&self) -> smithay::wayland::compositor::BlockerState {
        if self.0.load(std::sync::atomic::Ordering::Acquire) {
            smithay::wayland::compositor::BlockerState::Released
        } else {
            smithay::wayland::compositor::BlockerState::Pending
        }
    }
}

/// Holds back a commit until the implicit fences its buffer had when it arrived are signaled.
///
/// Polling the DMA-BUF instead would also wait for the compositor's own later frames: amdgpu
/// records every submission as a writer of every shared buffer in it, also of those it only
/// keeps mapped.
pub(super) struct ImplicitFenceBlocker(Arc<AtomicUsize>);

impl smithay::wayland::compositor::Blocker for ImplicitFenceBlocker {
    fn state(&self) -> smithay::wayland::compositor::BlockerState {
        if self.0.load(Ordering::Acquire) == 0 {
            smithay::wayland::compositor::BlockerState::Released
        } else {
            smithay::wayland::compositor::BlockerState::Pending
        }
    }
}

/// The unsignaled fences of the writes a DMA-BUF is waiting for, one per underlying buffer.
/// # Errors
/// When a plane's fences can't be exported.
pub(super) fn implicit_fences(dmabuf: &Dmabuf) -> anyhow::Result<Vec<OwnedFd>> {
    let mut seen = Vec::new();
    let mut fences = Vec::new();
    for plane in dmabuf.handles() {
        // Usually the client's rendering is done, which polling tells without a new descriptor.
        let mut idle = [PollFd::new(&plane, PollFlags::IN)];
        rustix::event::poll(&mut idle, Some(&Timespec::default()))?;
        if idle[0].revents().contains(PollFlags::IN) {
            continue;
        }
        let buffer = rustix::fs::fstat(plane)?.st_ino;
        if seen.contains(&buffer) {
            continue;
        }
        seen.push(buffer);
        let fence = floaters_vulkan::pending_writes(plane)?;
        let mut ready = [PollFd::new(&fence, PollFlags::IN)];
        if rustix::event::poll(&mut ready, Some(&Timespec::default()))? == 0 {
            fences.push(fence);
        }
    }
    Ok(fences)
}

pub(crate) struct DeferredAcquire {
    pub(super) surface: WlSurface,
    pub(super) acquire: smithay::wayland::drm_syncobj::DrmSyncPoint,
    pub(super) signal: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl State {
    /// Holds back the commit being made to `surface` until all `fences` are signaled.
    pub(super) fn wait_for_implicit_fences(&mut self, surface: &WlSurface, fences: Vec<OwnedFd>) {
        if fences.is_empty() {
            return;
        }
        let remaining = Arc::new(AtomicUsize::new(fences.len()));
        compositor::add_blocker(surface, ImplicitFenceBlocker(Arc::clone(&remaining)));
        for fence in fences {
            let client = surface.client();
            let display = self.display.clone();
            let remaining = Arc::clone(&remaining);
            let inserted = self.handle.insert_source(
                Generic::new(fence, Interest::READ, Mode::Level),
                move |_, _, state| {
                    if remaining.fetch_sub(1, Ordering::AcqRel) == 1
                        && let Some(client) = &client
                    {
                        state
                            .client_compositor_state(client)
                            .blocker_cleared(state, &display);
                    }
                    Ok(PostAction::Remove)
                },
            );
            if let Err(error) = inserted {
                tracing::error!(?error, "register implicit fence");
                if let Some(client) = surface.client() {
                    self.display
                        .backend_handle()
                        .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                }
                return;
            }
        }
    }
    /// Checks deferred explicit-sync acquire points once a pending flip finishes; signaled points
    /// release immediately without ever creating an eventfd, and still-pending points are promoted
    /// to an eventfd blocker so slow clients never stall the compositor.
    pub(crate) fn service_deferred_acquires(&mut self) {
        use smithay::backend::renderer::sync::Fence as _;
        if self.deferred_acquires.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.deferred_acquires);
        let mut cleared_clients = Vec::new();
        for entry in entries {
            if entry.acquire.is_signaled() {
                entry
                    .signal
                    .store(true, std::sync::atomic::Ordering::Release);
                if let Some(client) = entry.surface.client()
                    && !cleared_clients.iter().any(|seen: &Client| seen == &client)
                {
                    cleared_clients.push(client);
                }
                continue;
            }
            match entry.acquire.generate_blocker() {
                Ok((_blocker, source)) => {
                    let client = entry.surface.client();
                    let display = self.display.clone();
                    let signal = entry.signal;
                    let error_signal = std::sync::Arc::clone(&signal);
                    if let Err(error) = self.handle.insert_source(source, move |(), (), state| {
                        signal.store(true, std::sync::atomic::Ordering::Release);
                        if let Some(client) = &client {
                            state
                                .client_compositor_state(client)
                                .blocker_cleared(state, &display);
                        }
                        Ok(())
                    }) {
                        tracing::error!(?error, "register promoted explicit acquire fence");
                        error_signal.store(true, std::sync::atomic::Ordering::Release);
                        if let Some(client) = entry.surface.client() {
                            self.display
                                .backend_handle()
                                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                        }
                    }
                }
                Err(error) => {
                    tracing::error!(?error, "create promoted explicit acquire blocker");
                    entry
                        .signal
                        .store(true, std::sync::atomic::Ordering::Release);
                    if let Some(client) = entry.surface.client() {
                        self.display
                            .backend_handle()
                            .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                    }
                }
            }
        }
        if !cleared_clients.is_empty() {
            let display = self.display.clone();
            for client in cleared_clients {
                self.client_compositor_state(&client)
                    .blocker_cleared(self, &display);
            }
        }
    }
    /// Runs Smithay's `blocker_cleared` once per unique client in `clients`.
    pub(crate) fn finish_blocker_clears(
        &mut self,
        clients: Vec<smithay::reexports::wayland_server::Client>,
    ) {
        if clients.is_empty() {
            return;
        }
        let display = self.display.clone();
        let mut seen = std::collections::HashSet::with_capacity(clients.len());
        for client in clients {
            if seen.insert(client.id()) {
                self.client_compositor_state(&client)
                    .blocker_cleared(self, &display);
            }
        }
    }
    /// Releases wall-clock-due `wp_commit_timer_v1` blockers and fallback-expired FIFO barriers.
    pub(crate) fn service_commit_timing_and_fifo(&mut self, now: Duration) {
        let due_timers = self.commit_timing.release_due(now);
        self.finish_blocker_clears(due_timers);
        let expired_fifo = self.fifo.clear_expired(now);
        self.finish_blocker_clears(expired_fifo);
    }
    /// Releases `wp_commit_timer_v1` blockers for surfaces on `output_id` whose target presentation
    /// time is at or before `presentation_target`, so the upcoming fixed-refresh render latches
    /// them on time.
    pub(crate) fn release_commit_timing_for_output(
        &mut self,
        output_id: floaters_core::OutputId,
        presentation_target: Duration,
    ) {
        if !self.commit_timing.has_pending() {
            return;
        }
        let mut timing = std::mem::take(&mut self.commit_timing);
        let signaled = timing.release_for_presentation(presentation_target, |surface| {
            self.surface_outputs(surface).contains(&output_id)
        });
        self.commit_timing = timing;
        self.finish_blocker_clears(signaled);
    }
    /// Earliest wakeup needed for any pending FIFO fallback or `wp_commit_timer_v1` deadline.
    pub(crate) fn next_timing_deadline(&self, now: Duration) -> Option<Duration> {
        let fifo = self.fifo.next_deadline();
        let commit_timing = self.commit_timing.next_deadline(now, |surface, target| {
            let outputs = self.surface_outputs(surface);
            if let Some(backend) = &self.backend
                && backend.active
                && let Some(wakeup) = backend
                    .outputs
                    .iter()
                    .filter(|output| !output.vrr && outputs.contains(&output.id))
                    .map(|output| output.schedule.commit_timing_wakeup(target, now))
                    .min()
            {
                return wakeup;
            }
            if let Some(headless) = &self.headless
                && let Some(wakeup) = headless
                    .outputs
                    .iter()
                    .filter(|output| output.enabled() && outputs.contains(&output.id))
                    .map(|output| output.schedule.commit_timing_wakeup(target, now))
                    .min()
            {
                return wakeup;
            }
            target
        });
        fifo.into_iter().chain(commit_timing).min()
    }
    /// Whether `output_id` is currently showing a fullscreen window that requested tearing and has
    /// no compositor overlays (session lock, switcher, overview, secure prompt, screenshot, confirmation card or recovery
    /// prompt) covering it.
    pub(crate) fn output_allows_tearing(&self, output_id: floaters_core::OutputId) -> bool {
        if self.is_locked()
            || self.secure.is_active()
            || self.screenshot.is_some()
            || self.confirm.is_some()
            || self.switcher.is_open()
            || self.overview.is_showing()
            || self
                .animations
                .slide
                .is_displaced(std::time::Instant::now())
            || self.recovery_prompt.is_some()
        {
            return false;
        }
        self.policy.windows().any(|window| {
            window.output() == output_id
                && window.placement() == Placement::Fullscreen
                && self.policy.is_visible(window.id())
                && self.windows.get(&window.id()).is_some_and(|managed| {
                    crate::protocols::tearing::surface_tree_allows_tearing(
                        managed.surface.wl_surface(),
                    )
                })
        })
    }
}
