//! Mapping and unmapping windows, and following what clients commit.
use super::{
    ManagedWindow, State,
    clients::{ClientState, Role},
    configure::SentSizes,
};
use crate::{scene::Decoration, window::WindowSurface};
use floaters_core::{Rect, SizeConstraints, WindowId};
use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Serial, Size},
    wayland::{
        compositor,
        shell::xdg::{SurfaceCachedState, XdgToplevelSurfaceData},
    },
};

impl State {
    pub(crate) fn window_id(&self, surface: &WlSurface) -> Option<WindowId> {
        self.windows
            .values()
            .find(|window| window.surface.wl_surface() == surface)
            .map(|window| window.id)
    }
    pub(crate) fn remap_pending_windows(&mut self) {
        self.map_pending_x11();
        let pending = self.pending_windows.clone();
        for window in pending {
            self.map_or_unmap(window.wl_surface());
        }
    }
    pub(crate) fn map_or_unmap(&mut self, surface: &WlSurface) {
        let mapped = compositor::with_states(surface, |states| {
            states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .is_some_and(|state| state.lock().is_ok_and(|state| state.buffer().is_some()))
        });
        if !mapped {
            self.unmap_window(surface);
            return;
        }
        let Some(index) = self
            .pending_windows
            .iter()
            .position(|window| window.wl_surface() == surface)
        else {
            return;
        };
        let pending = &self.pending_windows[index];
        let cached = compositor::with_states(pending.wl_surface(), |states| {
            *states.cached_state.get::<SurfaceCachedState>().current()
        });
        let bbox = smithay::desktop::utils::bbox_from_surface_tree(pending.wl_surface(), (0, 0));
        let size = cached.geometry.unwrap_or(bbox).size;
        let title = crate::scene::title_height(
            &WindowSurface::Wayland(pending.clone()),
            floaters_core::Placement::Floating,
        );
        let width = u32::try_from(size.w.max(1)).unwrap_or(800);
        let height = u32::try_from(size.h.max(1).saturating_add(title)).unwrap_or(600);
        let Some((output, geometry)) = self.policy.new_window_geometry(width, height) else {
            return;
        };
        let surface = self.pending_windows.remove(index);
        match self
            .policy
            .create_window(output, self.policy.workspace(), geometry)
        {
            Ok(id) => {
                let Some(next_id) = self.next_window_id.checked_add(1) else {
                    surface.send_close();
                    self.running = false;
                    return;
                };
                let external_id = self.next_window_id;
                self.next_window_id = next_id;
                let wl_surface = surface.wl_surface().clone();
                // The warden's windows (the ScreenCast source picker) answer a request another
                // application is waiting on, so they stay above ordinary windows.
                if surface
                    .wl_surface()
                    .client()
                    .and_then(|client| client.get_data::<ClientState>().map(ClientState::role))
                    == Some(Role::Prompter)
                    && let Err(error) = self.policy.set_always_on_top(id, true)
                {
                    tracing::warn!(?error, "keep the warden window on top");
                }
                self.surface_outputs_dirty = true;
                self.windows.insert(
                    id,
                    ManagedWindow {
                        id,
                        external_id,
                        surface: WindowSurface::Wayland(surface),
                        last_frame_size: None,
                        decoration: Decoration::new(),
                        snapshot: crate::animation::Snapshot::default(),
                        settled_behind: false,
                        probe: crate::window::responsiveness::Probe::default(),
                        foreign_toplevel: None,
                    },
                );
                self.register_foreign_toplevel(id);
                self.update_constraints(id);
                self.apply_initial_state(id, &wl_surface);
                self.adopt_window(id);
                self.update_toplevel_drag();
                self.focus(id);
            }
            Err(error) => {
                tracing::warn!(?error, "cannot manage toplevel");
                surface.send_close();
            }
        }
    }
    /// Drops the window of a toplevel whose buffer went away, and waits for the client to map it anew.
    fn unmap_window(&mut self, surface: &WlSurface) {
        let Some(id) = self.window_id(surface) else {
            return;
        };
        self.toplevel_drags.detach(surface);
        if !self.toplevel_drags.is_active() {
            self.cancel_window_pointer_input(id);
        }
        self.cancel_window_touch(id);
        self.cancel_surface_stylus(surface);
        match self.forget_window(id).expect("mapped window") {
            WindowSurface::Wayland(surface) => {
                self.request_initial_state(&surface, |requested| {
                    *requested = crate::window::initial_state::InitialState::default();
                });
                self.pending_windows.push(surface);
            }
            WindowSurface::X11 { window, .. } => self.xwayland.pending.push(window),
        }
    }
    /// Drops everything `id` was known by, and returns what it showed. The remaining windows are
    /// arranged later in this turn of the event loop.
    pub(crate) fn forget_window(&mut self, id: WindowId) -> Option<WindowSurface> {
        self.remove_foreign_toplevel(id);
        self.retire_window(id);
        let ManagedWindow {
            surface,
            decoration,
            snapshot,
            ..
        } = self.windows.remove(&id)?;
        if let Err(error) = self.policy.remove_window(id) {
            tracing::error!(?error, "remove window from policy");
        }
        self.free_later([Box::new((decoration, snapshot)) as _]);
        self.outdate_layout();
        Some(surface)
    }
    pub(crate) fn register_foreign_toplevel(&mut self, id: WindowId) {
        let Some((title, app_id)) = self
            .windows
            .get(&id)
            .map(|managed| managed.surface.metadata())
        else {
            return;
        };
        let handle = self
            .foreign_toplevel_list
            .new_toplevel::<Self>(title, app_id);
        handle.user_data().insert_if_missing(|| id);
        if let Some(managed) = self.windows.get_mut(&id) {
            managed.foreign_toplevel = Some(handle);
        }
    }
    pub(crate) fn sync_foreign_toplevel(&mut self, id: WindowId) {
        let Some(managed) = self.windows.get(&id) else {
            return;
        };
        let Some(handle) = &managed.foreign_toplevel else {
            return;
        };
        let (title, app_id) = managed.surface.metadata();
        let changed = handle.title() != title || handle.app_id() != app_id;
        if changed {
            handle.send_title(&title);
            handle.send_app_id(&app_id);
            handle.send_done();
            self.mark_ipc_dirty();
        }
    }
    pub(crate) fn remove_foreign_toplevel(&mut self, id: WindowId) {
        self.capture.window_removed(id);
        if let Some(handle) = self
            .windows
            .get_mut(&id)
            .and_then(|managed| managed.foreign_toplevel.take())
        {
            self.foreign_toplevel_list.remove_toplevel(&handle);
        }
    }
    pub(crate) fn update_constraints(&mut self, id: WindowId) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        if let WindowSurface::X11 {
            window: surface, ..
        } = &window.surface
        {
            let surface = surface.clone();
            self.update_x11_constraints(id, &surface);
            return;
        }
        let cached = compositor::with_states(window.surface.wl_surface(), |states| {
            *states.cached_state.get::<SurfaceCachedState>().current()
        });
        let title = u32::try_from(crate::scene::title_height(
            &window.surface,
            self.policy
                .window(id)
                .expect("managed window has policy")
                .placement(),
        ))
        .expect("nonnegative title height");
        let constraints = window_constraints(
            (
                u32::try_from(cached.min_size.w).unwrap_or(0),
                u32::try_from(cached.min_size.h).unwrap_or(0),
            ),
            (
                u32::try_from(cached.max_size.w).unwrap_or(0),
                u32::try_from(cached.max_size.h).unwrap_or(0),
            ),
            title,
        );
        self.constrain_window(id, constraints);
    }
    /// Gives `id` the size limits its client set, which can resize it at once.
    pub(crate) fn constrain_window(
        &mut self,
        id: WindowId,
        constraints: Result<SizeConstraints, floaters_core::PolicyError>,
    ) {
        let geometry = |policy: &floaters_core::WindowManager| {
            policy.window(id).map(floaters_core::Window::geometry)
        };
        let before = geometry(&self.policy);
        if let Err(error) =
            constraints.and_then(|constraints| self.policy.set_size_constraints(id, constraints))
        {
            tracing::debug!(?error, "client size constraints rejected");
        }
        if geometry(&self.policy) != before {
            self.scene_changed();
        }
    }
    /// `requested_ack` is the configure serial the client had acknowledged when it sent the
    /// commit now being applied, from [`record_commit_ack_serial`](crate::state::configure::record_commit_ack_serial).
    #[expect(
        clippy::option_option,
        reason = "None means no record; Some(None) means the commit preceded every acknowledgement"
    )]
    pub(super) fn sync_committed_geometry(
        &mut self,
        id: WindowId,
        requested_ack: Option<Option<Serial>>,
    ) {
        let Some(managed) = self.windows.get_mut(&id) else {
            return;
        };
        let WindowSurface::Wayland(surface) = &managed.surface else {
            return;
        };
        let Some(window) = self.policy.window(id) else {
            return;
        };
        let size = crate::scene::surface_geometry(surface.wl_surface()).size;
        let title = crate::scene::title_height(&managed.surface, window.placement());
        // A client switching to its own decorations keeps its size and loses the title bar, so
        // the frame changes with the title as well as with the client's size.
        let frame = Size::from((size.w, size.h.saturating_add(title)));
        // A rendering thread can commit a frame drawn for the configure the client's latest
        // acknowledgement superseded. Skip such frames, without recording them, until the
        // client commits the newest configured size.
        let stale = compositor::with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get::<SentSizes>()
                .is_some_and(|sizes| sizes.is_stale(size))
        });
        if stale {
            return;
        }
        let resizing = self
            .interaction
            .as_ref()
            .is_some_and(|grab| grab.is_resizing(id))
            || self.touch.is_resizing(id);
        if window.placement() != floaters_core::Placement::Floating || resizing {
            managed.last_frame_size = Some(frame);
            return;
        }
        // An old buffer must not undo geometry requested by an outstanding compositor configure,
        // nor one the client acknowledged while this commit waited on a blocker.
        let settled = compositor::with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .is_some_and(|data| {
                    data.lock().is_ok_and(|attributes| {
                        requested_ack.is_none_or(|serial| serial == attributes.configure_serial)
                            && attributes.pending_configures().is_empty()
                            && !attributes.has_pending_changes()
                            && !attributes
                                .current
                                .states
                                .contains(xdg_toplevel::State::Resizing)
                    })
                })
        });
        if !settled {
            return;
        }
        // An acknowledgement can precede the rendering thread's commit with the configured size.
        if managed.last_frame_size.replace(frame) == Some(frame) {
            return;
        }
        let (Ok(width), Ok(height)) = (u32::try_from(frame.w), u32::try_from(frame.h)) else {
            return;
        };
        let geometry = window.geometry();
        let output = window.output();
        let client_sized = crate::window::initial_state::client_sizes_window(window);
        let Some(committed) =
            self.committed_floating_rect(id, output, geometry, (width, height), client_sized)
        else {
            return;
        };
        if client_sized && let Err(error) = self.policy.confirm_floating_size(id) {
            tracing::debug!(?error, "confirm floating size");
        }
        if committed == geometry {
            if client_sized {
                self.configure_window(id);
            }
            return;
        }
        match self.policy.move_resize(id, output, committed) {
            Ok(()) => {
                if let Some(applied) = self.policy.window(id).map(floaters_core::Window::geometry) {
                    if let Some(grab) = &mut self.interaction {
                        grab.reanchor(id, applied, self.pointer_location);
                    }
                    self.touch.update_move_geometry(id, applied);
                }
                self.configure_windows();
            }
            Err(error) => tracing::debug!(?error, "client geometry rejected"),
        }
    }
    fn committed_floating_rect(
        &self,
        id: WindowId,
        output: floaters_core::OutputId,
        geometry: Rect,
        (width, height): (u32, u32),
        client_sized: bool,
    ) -> Option<Rect> {
        let drag_anchor = if self
            .interaction
            .as_ref()
            .is_some_and(|grab| grab.is_moving(id))
        {
            Some(self.pointer_location)
        } else {
            self.touch.move_position(id)
        };
        if let Some(pointer) = drag_anchor {
            if client_sized
                && let Ok(restored) = Rect::new(0, 0, width, height)
                && let Some(anchored) =
                    crate::input::restored_drag_geometry(geometry, restored, pointer)
            {
                return Some(anchored);
            }
            return Rect::new(geometry.x(), geometry.y(), width, height).ok();
        }
        if client_sized && self.dragged_toplevel() != Some(id) {
            return self
                .policy
                .work_area(output)
                .and_then(|area| crate::window::initial_state::centred(area, (width, height)));
        }
        Rect::new(geometry.x(), geometry.y(), width, height).ok()
    }
}

/// Smallest window, title bar included, for a client that sets no minimum of its own: room for
/// the icon and the three title bar buttons, and a strip of content.
pub(crate) const DEFAULT_MIN_SIZE: (u32, u32) = (180, 74);

/// The policy constraints for a client's content minimum `min` and maximum `max`, where 0 means
/// unset, under a title bar `title` pixels high. An unset minimum falls back to
/// [`DEFAULT_MIN_SIZE`], lowered to the client's maximum when that is smaller.
pub(crate) fn window_constraints(
    min: (u32, u32),
    max: (u32, u32),
    title: u32,
) -> Result<SizeConstraints, floaters_core::PolicyError> {
    let max_width = Some(max.0).filter(|size| *size > 0);
    let max_height = Some(max.1)
        .filter(|size| *size > 0)
        .map(|size| size.saturating_add(title));
    let minimum = |client: u32, fallback: u32, max: Option<u32>| {
        if client > 0 {
            client
        } else {
            max.map_or(fallback, |max| fallback.min(max))
        }
    };
    let min_height = if min.1 > 0 {
        min.1.saturating_add(title)
    } else {
        0
    };
    SizeConstraints::new(
        minimum(min.0, DEFAULT_MIN_SIZE.0, max_width),
        minimum(min_height, DEFAULT_MIN_SIZE.1, max_height),
        max_width,
        max_height,
    )
}
