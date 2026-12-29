//! Surface commits and buffers.
use super::{
    State,
    clients::ClientState,
    configure::{record_commit_ack_serial, take_commit_ack_serial},
    timing::{DeferredAcquire, DeferredAcquireBlocker, implicit_fences},
};
use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        renderer::{ImportDma, utils::on_commit_buffer_handler},
    },
    input::{SeatHandler, pointer::CursorImageStatus},
    reexports::{
        calloop::Interest,
        wayland_server::{
            Client, Resource,
            backend::DisconnectReason,
            protocol::{wl_buffer, wl_surface::WlSurface},
        },
    },
    wayland::{
        buffer::BufferHandler,
        compositor,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
            SurfaceAttributes,
        },
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf},
        drm_syncobj::{DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState},
        shm::{ShmHandler, ShmState},
    },
};
use std::time::Duration;

impl State {
    pub(crate) fn dmabuf_global(
        &mut self,
        renderer: &floaters_vulkan::VulkanRenderer,
    ) -> anyhow::Result<()> {
        use anyhow::Context;
        use smithay::wayland::dmabuf::DmabufFeedbackBuilder;
        let device = renderer
            .render_device()
            .context("Vulkan device has no DRM render node")?;
        let feedback =
            DmabufFeedbackBuilder::new(device, renderer.dmabuf_formats().iter().copied())
                .build()
                .context("build DMA-BUF device feedback")?;
        self.dmabuf
            .create_global_with_default_feedback::<Self>(&self.display, &feedback);
        Ok(())
    }
}
/// Surfaces one client may have. Programs that draw their own window frames use around ten for each
/// window.
const MAX_CLIENT_SURFACES: usize = 16 * super::MAX_OPEN_WINDOWS;
/// Surfaces of all clients together.
const MAX_SURFACES: usize = 4 * MAX_CLIENT_SURFACES;

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}
impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(data) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            &data.compositor_state
        } else {
            &client
                .get_data::<ClientState>()
                .expect("listener inserts ClientState")
                .compositor
        }
    }
    #[expect(
        clippy::too_many_lines,
        reason = "surface creation installs explicit-sync and DMA-BUF commit hooks alongside accounting"
    )]
    fn new_surface(&mut self, surface: &WlSurface) {
        self.surface_count = self.surface_count.saturating_add(1);
        compositor::add_pre_commit_hook::<Self, _>(surface, |_, _, surface| {
            record_commit_ack_serial(surface);
        });
        if let Some(client) = surface.client() {
            let count = client
                .get_data::<ClientState>()
                .map(|data| &data.surfaces)
                .or_else(|| {
                    client
                        .get_data::<smithay::xwayland::XWaylandClientData>()
                        .and_then(|data| data.user_data().get::<ClientState>())
                        .map(|data| &data.surfaces)
                })
                .expect("client has surface accounting")
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if count >= MAX_CLIENT_SURFACES || self.surface_count > MAX_SURFACES {
                tracing::warn!(
                    surfaces = count,
                    total = self.surface_count,
                    "disconnecting a client with too many surfaces"
                );
                self.display
                    .backend_handle()
                    .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                return;
            }
        }
        compositor::add_pre_commit_hook::<Self, _>(surface, |state, _, surface| {
            use smithay::backend::renderer::sync::Fence as _;
            let (acquire, dmabuf) = compositor::with_states(surface, |states| {
                let acquire = states
                    .cached_state
                    .get::<DrmSyncobjCachedState>()
                    .pending()
                    .acquire_point
                    .clone();
                if acquire.is_some() {
                    return (acquire, None);
                }
                let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                let dmabuf = match attributes.pending().buffer.as_ref() {
                    Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer).ok().cloned(),
                    _ => None,
                };
                (None, dmabuf)
            });
            if let Some(acquire) = acquire {
                if acquire.is_signaled() {
                    return;
                }
                if state.defers_acquires() {
                    let signal = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    compositor::add_blocker(
                        surface,
                        DeferredAcquireBlocker(std::sync::Arc::clone(&signal)),
                    );
                    state.deferred_acquires.push(DeferredAcquire {
                        surface: surface.clone(),
                        acquire,
                        signal,
                    });
                    return;
                }
                match acquire.generate_blocker() {
                    Ok((blocker, source)) => {
                        let client = surface.client();
                        let display = state.display.clone();
                        match state.handle.insert_source(source, move |(), (), state| {
                            if let Some(client) = &client {
                                state
                                    .client_compositor_state(client)
                                    .blocker_cleared(state, &display);
                            }
                            Ok(())
                        }) {
                            Ok(_) => compositor::add_blocker(surface, blocker),
                            Err(error) => {
                                tracing::error!(?error, "register explicit acquire fence");
                                if let Some(client) = surface.client() {
                                    state.display.backend_handle().kill_client(
                                        client.id(),
                                        DisconnectReason::ConnectionClosed,
                                    );
                                }
                            }
                        }
                    }
                    Err(error) => {
                        tracing::error!(?error, "create explicit acquire blocker");
                        if let Some(client) = surface.client() {
                            state
                                .display
                                .backend_handle()
                                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                        }
                    }
                }
                return;
            }
            let Some(dmabuf) = dmabuf else {
                return;
            };
            if let Ok(fences) = implicit_fences(&dmabuf) {
                state.wait_for_implicit_fences(surface, fences);
                return;
            }
            // Drivers without sync files, whose buffers can only be polled.
            if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
                let client = surface.client();
                let display = state.display.clone();
                match state.handle.insert_source(source, move |(), _, state| {
                    if let Some(client) = &client {
                        state
                            .client_compositor_state(client)
                            .blocker_cleared(state, &display);
                    }
                    Ok(())
                }) {
                    Ok(_) => compositor::add_blocker(surface, blocker),
                    Err(error) => {
                        tracing::error!(?error, "register DMA-BUF readiness");
                        if let Some(client) = surface.client() {
                            state
                                .display
                                .backend_handle()
                                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                        }
                    }
                }
            }
        });
    }
    fn destroyed(&mut self, surface: &WlSurface) {
        self.surface_count = self.surface_count.saturating_sub(1);
        self.lock_surface_destroyed(surface);
        self.cancel_surface_touch(surface);
        self.cancel_surface_stylus(surface);
        if self
            .drag_icon
            .as_ref()
            .is_some_and(|icon| &icon.surface == surface)
        {
            self.drag_icon = None;
            self.request_cursor_update(self.cursor_bounds);
        }
        if matches!(&self.client_cursor, CursorImageStatus::Surface(cursor) if cursor == surface) {
            self.cursor_image(&self.seat.clone(), CursorImageStatus::default_named());
        }
        if let Some(client) = surface.client()
            && let Some(data) = client.get_data::<ClientState>().or_else(|| {
                client
                    .get_data::<smithay::xwayland::XWaylandClientData>()
                    .and_then(|data| data.user_data().get::<ClientState>())
            })
        {
            data.surfaces
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn new_subsurface(&mut self, surface: &WlSurface, parent: &WlSurface) {
        let mut depth = 0;
        let mut ancestor = Some(parent.clone());
        while let Some(surface) = ancestor {
            depth += 1;
            if depth > 64 {
                break;
            }
            ancestor = compositor::get_parent(&surface);
        }
        let mut descendants = vec![(surface.clone(), depth)];
        let mut valid = true;
        while let Some((surface, depth)) = descendants.pop() {
            if depth > 64 {
                valid = false;
                break;
            }
            compositor::with_states(
                &surface,
                floaters_vulkan::VulkanRenderer::detach_shm_texture,
            );
            descendants.extend(
                compositor::get_children(&surface)
                    .into_iter()
                    .map(|child| (child, depth + 1)),
            );
        }
        if valid {
            return;
        }
        if let Some(client) = surface.client() {
            self.display
                .backend_handle()
                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
        }
    }
    fn commit(&mut self, surface: &WlSurface) {
        let requested_ack = take_commit_ack_serial(surface);
        // Names the overlay's content while the buffer assignment is still visible.
        crate::overlays::switcher::content::surface_committed(surface);
        // Smithay consumes buffer assignments; callback-only commits keep no-op pacing.
        let buffer_changed = compositor::with_states(surface, |states| {
            states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer
                .is_some()
        });
        on_commit_buffer_handler::<Self>(surface);
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        let window = self.window_id(&root);
        self.sync_committed_surface(surface, &root, window);
        self.fifo
            .on_commit(surface, Duration::from(self.clock.now()));
        if window.is_none() && (self.commit_lock_surface(surface) || self.commit_layer(surface)) {
            return;
        }
        if !self.tracked_popups.is_empty() {
            self.popups.commit(surface);
        }
        self.map_or_unmap(surface);
        if let Some(toplevel) = self
            .pending_windows
            .iter()
            .find(|toplevel| toplevel.wl_surface() == surface)
            && !toplevel.is_initial_configure_sent()
        {
            // Decoration preferences and size constraints arrive before the initial bufferless commit.
            toplevel.send_configure();
        }
        self.commit_x11(surface);
        if let Some(id) = self.window_id(surface) {
            if buffer_changed {
                self.capture.mark_window_dirty(id);
            }
            if crate::protocols::toplevel_icon::take_icon_changed(surface) {
                self.mark_ipc_dirty();
            }
            self.update_constraints(id);
            self.sync_committed_geometry(id, requested_ack);
        }
        if let Some(managed) = window.and_then(|id| self.windows.get_mut(&id)) {
            managed.settled_behind = false;
        }
        let drag_commit = self
            .drag_icon
            .as_ref()
            .is_some_and(|icon| icon.surface == root);
        if drag_commit && let Some(icon) = &mut self.drag_icon {
            if surface == &icon.surface {
                let delta = compositor::with_states(surface, |states| {
                    states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_delta
                        .take()
                })
                .unwrap_or_default();
                icon.offset.x = icon.offset.x.saturating_add(delta.x);
                icon.offset.y = icon.offset.y.saturating_add(delta.y);
            }
            self.request_cursor_update(self.cursor_bounds);
        } else if matches!(&self.cursor, CursorImageStatus::Surface(cursor) if cursor == &root) {
            // Native hardware cursors answer frame callbacks from cursor-only updates, which
            // run even when the plane image and position are unchanged.
            self.request_cursor_update(self.cursor_bounds);
            if let Some(headless) = &mut self.headless {
                for output in &mut headless.outputs {
                    if output.schedule.cursor_dirty() {
                        output.schedule.request();
                    }
                }
            }
        } else if !self.stylus_cursor_committed(&root) {
            // The commit may have mapped or unmapped the window.
            let shown = window
                .and_then(|id| self.policy.window(id))
                .map(|window| self.window_outputs(window));
            let outputs = shown.unwrap_or_else(|| self.committed_outputs(surface));
            if outputs.is_empty() {
                return;
            }
            for id in outputs {
                self.request_output_frame(id, buffer_changed);
            }
            // A preview on another output shows this window's content too.
            if buffer_changed && self.previews_shown() {
                self.request_redraw();
            }
        }
    }
}
impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}
impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf
    }
    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self
            .backend
            .as_mut()
            .is_some_and(|backend| backend.import_client_buffer(&dmabuf))
            || self
                .headless
                .as_mut()
                .is_some_and(|backend| backend.renderer.import_dmabuf(&dmabuf, None).is_ok())
            || self
                .nested
                .as_mut()
                .is_some_and(|backend| backend.renderer.import_dmabuf(&dmabuf, None).is_ok())
        {
            if let Err(error) = notifier.successful::<Self>() {
                tracing::warn!(?error, "client vanished during DMA-BUF import");
            }
        } else {
            notifier.failed();
        }
    }
}
impl DrmSyncobjHandler for State {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.syncobj.as_mut()
    }
}
