//! Rootless Xwayland and its XWM share the compositor event loop and Vulkan buffer path.
//! Only buffered windows enter desktop policy. Menus retain their X11 coordinates and stacking.
//!
//! X11 has one coordinate space for every output, so X11 clients see the desktop at the largest
//! output scale: X11 coordinates are logical coordinates times that scale, and smithay converts
//! between the two for the Xwayland client. A window's buffer then has the physical size it
//! covers on an output of that scale and is drawn 1:1. Clients that scale their content follow
//! `Xft.dpi`; the rest draw at 1x and look smaller, but sharp.
//!
//! X11 coordinates also start at the desktop's top left corner, not at the primary output. X11
//! can't place the pointer left of or above its root window, so an app there would lose every
//! pointer position up to the primary output's edge. Coordinates that cross between the desktop
//! and an X11 window, the root window or an output are shifted by [`XwaylandState::origin`].
use crate::{
    config::schema::Scale,
    overlays::screenshot::SelectionOwner,
    scene::Decoration,
    state::{ClientState, ManagedWindow, State},
    window::WindowSurface,
};
use anyhow::{Context, Result};
use floaters_core::{Placement, Rect, WindowId};
use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    reexports::{
        calloop::RegistrationToken,
        wayland_server::{Client, DisplayHandle, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Point, Rectangle},
    wayland::{
        compositor::{CompositorHandler as _, with_states},
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{
        X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler,
        xwm::{Reorder, ResizeEdge, WmWindowProperty, XwmId},
    },
};
use std::process::Stdio;

mod defaults;
mod screen_change;
mod work_area;

#[cfg(test)]
mod tests;

pub(crate) struct XwaylandState {
    shell: XWaylandShellState,
    pub(crate) wm: Option<X11Wm>,
    pub(crate) pending: Vec<X11Surface>,
    pub(crate) popups: Vec<X11Popup>,
    root: Option<work_area::RootProperties>,
    source: Option<RegistrationToken>,
    /// The Xwayland client, while it runs.
    pub(crate) client: Option<Client>,
    display_number: Option<u32>,
    /// The scale of X11 coordinates over logical ones; see the module documentation.
    scale: Scale,
    /// The desktop position of the X11 root window's origin.
    pub(crate) origin: Point<i32, Logical>,
}

/// An override-redirect window: a menu, tooltip or notification that its client places itself.
pub(crate) struct X11Popup {
    pub(crate) window: X11Surface,
    pub(crate) surface: WlSurface,
    /// [`XwaylandState::origin`], which the scene and hit testing can't reach from a popup.
    origin: Point<i32, Logical>,
}

impl X11Popup {
    /// Where the popup is on the desktop.
    pub(crate) fn location(&self) -> Point<i32, Logical> {
        self.window.geometry().loc + self.origin
    }

    /// X11 draws override-redirect windows whatever the window manager does, and clients unmap
    /// them when they're done, so they show on every workspace, even while their client has no
    /// visible window, as Steam's notifications do. The exception is one transient for a managed
    /// window on another workspace, such as an open menu left behind by a workspace switch.
    pub(crate) fn visible(
        &self,
        policy: &floaters_core::WindowManager,
        windows: &std::collections::HashMap<WindowId, ManagedWindow>,
    ) -> bool {
        let Some(parent) = self.window.is_transient_for() else {
            return true;
        };
        windows
            .values()
            .find(|managed| {
                matches!(&managed.surface, WindowSurface::X11 { window, .. } if window.window_id() == parent)
            })
            .and_then(|managed| policy.window(managed.id))
            .is_none_or(|window| window.workspace() == policy.workspace())
    }
}

/// The top left corner of the rectangle around every output. X11 clients can't be told a pointer
/// position left of or above their root window, so X11 coordinates start here.
fn desktop_origin(policy: &floaters_core::WindowManager) -> Point<i32, Logical> {
    policy
        .outputs()
        .filter_map(|output| policy.output_bounds(output))
        .map(|bounds| (bounds.x(), bounds.y()))
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
        .unwrap_or_default()
        .into()
}

impl XwaylandState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            shell: XWaylandShellState::new::<State>(display),
            wm: None,
            pending: Vec::new(),
            popups: Vec::new(),
            root: None,
            source: None,
            client: None,
            display_number: None,
            scale: Scale::ONE,
            origin: Point::default(),
        }
    }
}

impl State {
    pub(crate) fn start_xwayland(&mut self, enabled: bool) -> Result<Option<String>> {
        if !enabled {
            return Ok(None);
        }
        let (server, client) = match XWayland::spawn(
            &self.display,
            None,
            self.cursor_theme.settings.environment().chain(
                ["HOME", "XDG_DATA_HOME", "XDG_DATA_DIRS"]
                    .into_iter()
                    .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
            ),
            true,
            Stdio::null(),
            Stdio::inherit(),
            |data| {
                data.insert_if_missing(ClientState::default);
            },
        ) {
            Ok(instance) => instance,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(
                    "Xwayland executable not found; install Xwayland to run X11 applications"
                );
                return Ok(None);
            }
            Err(error) => return Err(error).context("start Xwayland"),
        };
        if let Some(process) = client
            .get_data::<smithay::xwayland::XWaylandClientData>()
            .and_then(smithay::xwayland::XWaylandClientData::process_id)
        {
            crate::runtime::cpu_priority::shorten_xwayland_slice(process);
        }
        let display = format!(":{}", server.display_number());
        self.xwayland.client = Some(client.clone());
        self.xwayland.display_number = Some(server.display_number());
        self.xwayland.scale = Scale::ONE;
        self.sync_x11_layout();
        let source = self.handle.insert_source(server, move |event, (), state| {
            match event {
                XWaylandEvent::Ready { x11_socket, display_number } => {
                    match X11Wm::start_wm(state.handle.clone(), x11_socket, client.clone()) {
                        Ok(wm) => {
                            state.xwayland.wm = Some(wm);
                            state.publish_x11_defaults();
                            match work_area::RootProperties::connect(display_number) {
                                Ok(root) => state.xwayland.root = Some(root),
                                Err(error) => tracing::warn!(?error, "advertise X11 work areas"),
                            }
                            state.publish_x11_work_areas();
                            tracing::info!(display = %format_args!(":{display_number}"), "Xwayland ready");
                        }
                        Err(error) => {
                            tracing::error!(%error, "start X11 window manager");
                            state.stop_xwayland();
                        }
                    }
                }
                XWaylandEvent::Error => {
                    tracing::error!("Xwayland failed during startup");
                    state.stop_xwayland();
                }
            }
        }).map_err(|error| error.error).context("register Xwayland readiness")?;
        self.xwayland.source = Some(source);
        Ok(Some(display))
    }

    fn stop_xwayland(&mut self) {
        let owns_clipboard =
            smithay::wayland::selection::data_device::current_data_device_selection_userdata(
                &self.seat,
            )
            .is_some_and(|owner| {
                matches!(*owner, SelectionOwner::X11(xwm)
                    if self.xwayland.wm.as_ref().is_some_and(|wm| wm.id() == xwm))
            });
        if owns_clipboard {
            smithay::wayland::selection::data_device::clear_data_device_selection(
                &self.display,
                &self.seat,
            );
        }
        self.xwayland.pending.clear();
        self.xwayland.popups.clear();
        self.xwayland.root = None;
        self.xwayland.client = None;
        self.xwayland.display_number = None;
        let windows: Vec<_> = self
            .windows
            .values()
            .filter(|managed| matches!(managed.surface, WindowSurface::X11 { .. }))
            .map(|managed| managed.id)
            .collect();
        for id in windows {
            self.cancel_window_pointer_input(id);
            self.remove_foreign_toplevel(id);
            self.retire_window(id);
            self.windows.remove(&id);
            if let Err(error) = self.policy.remove_window(id) {
                tracing::debug!(?error, "remove disconnected X11 window");
            }
        }
        if let Some(source) = self.xwayland.source.take() {
            self.handle.insert_idle(move |state| {
                state.handle.remove(source);
                state.xwayland.wm = None;
            });
        }
        self.configure_windows();
        self.request_redraw();
    }

    /// Keeps the X11 scale at the largest output scale and the X11 origin at the desktop's top
    /// left corner. A change moves every X11 window to its new X11 geometry and tells Xwayland
    /// the outputs' new X11 layout and the new DPI.
    pub(crate) fn sync_x11_layout(&mut self) {
        let Some(client) = self.xwayland.client.clone() else {
            return;
        };
        let scale = self
            .policy
            .outputs()
            .map(|output| self.output_scale(output))
            .max()
            .unwrap_or(Scale::ONE);
        let origin = desktop_origin(&self.policy);
        if scale == self.xwayland.scale && origin == self.xwayland.origin {
            return;
        }
        self.xwayland.scale = scale;
        self.xwayland.origin = origin;
        for popup in &mut self.xwayland.popups {
            popup.origin = origin;
        }
        self.client_compositor_state(&client)
            .set_client_scale(scale.factor());
        // wl_output's integer scale follows the client scale; the X11 layout comes from
        // xdg-output.
        for (_, _, output) in self.layer_outputs() {
            output.change_current_state(None, None, None, None);
        }
        self.update_xdg_outputs();
        for (id, managed) in &self.windows {
            if let WindowSurface::X11 { window, .. } = &managed.surface {
                let geometry = self.x11_geometry(*id).unwrap_or_else(|| window.geometry());
                if let Err(error) = window.configure(geometry) {
                    tracing::debug!(?error, "move X11 window to the new X11 layout");
                }
            }
        }
        self.publish_x11_defaults();
        self.publish_x11_work_areas();
    }

    /// Publishes cursor and DPI defaults on the X server.
    fn publish_x11_defaults(&mut self) {
        let Some(display_number) = self.xwayland.display_number else {
            return;
        };
        let Some(wm) = &mut self.xwayland.wm else {
            return;
        };
        if let Err(error) =
            defaults::publish(wm, display_number, &self.cursor_theme, self.xwayland.scale)
        {
            tracing::warn!(?error, "publish X11 defaults");
        }
    }

    /// `point` in X11 root coordinates.
    pub(crate) fn x11_point(&self, point: Point<f64, Logical>) -> (f64, f64) {
        let factor = self.xwayland.scale.factor();
        let point = point - self.xwayland.origin.to_f64();
        (point.x * factor, point.y * factor)
    }

    /// Keeps the X root window's work areas in step with the outputs and their panels.
    pub(crate) fn publish_x11_work_areas(&mut self) {
        let (scale, origin) = (self.xwayland.scale, self.xwayland.origin);
        if self.xwayland.root.is_none() {
            return;
        }
        let Some(areas) = work_area::WorkAreas::new(&self.policy, scale, origin) else {
            return;
        };
        let primary = self.policy.primary_output().and_then(|primary| {
            self.layer_outputs()
                .into_iter()
                .find_map(|(id, _, output)| (id == primary).then(|| output.name()))
        });
        let Some(root) = &mut self.xwayland.root else {
            return;
        };
        if let Err(error) = root.publish(areas, primary.as_deref()) {
            tracing::warn!(?error, "publish X11 work areas");
            self.xwayland.root = None;
        }
    }

    pub(crate) fn x11_id(&self, surface: &X11Surface) -> Option<WindowId> {
        self.windows.values().find(|managed| matches!(&managed.surface, WindowSurface::X11 { window, .. } if window == surface)).map(|managed| managed.id)
    }

    /// Whether `surface` belongs to an Xwayland window or override-redirect popup.
    pub(crate) fn is_x11_surface(&self, surface: &WlSurface) -> bool {
        let root = crate::input::touch::root_surface(surface);
        self.windows.values().any(|managed| {
            matches!(&managed.surface, WindowSurface::X11 { surface: x11, .. } if *x11 == root)
        }) || self.xwayland.popups.iter().any(|popup| popup.surface == root)
    }

    /// Grabs the X11 root pointer during a compositor window drag so Xwayland cannot deliver
    /// `EnterNotify` to covered X11 windows when a dragged window moves off the old cursor.
    pub(crate) fn grab_x11_pointer(&mut self) {
        let Some(root) = &mut self.xwayland.root else {
            return;
        };
        if let Err(error) = root.grab_pointer() {
            tracing::warn!(?error, "grab X11 pointer during window operation");
            self.xwayland.root = None;
        }
    }

    /// Releases any X11 root pointer grab, warping to `pointer_location` when `warp_if_x11`
    /// is set and an X11 surface lies under the cursor so ungrabbing lands on it rather than
    /// the pre-drag position.
    pub(crate) fn release_x11_pointer_grab(&mut self, warp_if_x11: bool) {
        let warp = if warp_if_x11
            && self
                .pointer_focus()
                .is_some_and(|(surface, _)| self.is_x11_surface(&surface))
        {
            let (x, y) = self.x11_point(self.pointer_location);
            crate::input::rounded_i32(x)
                .and_then(|value| i16::try_from(value).ok())
                .zip(crate::input::rounded_i32(y).and_then(|value| i16::try_from(value).ok()))
        } else {
            None
        };
        let Some(root) = &mut self.xwayland.root else {
            return;
        };
        if let Err(error) = root.ungrab_pointer(warp) {
            tracing::warn!(?error, "ungrab X11 pointer after window operation");
            self.xwayland.root = None;
        }
    }

    pub(crate) fn map_pending_x11(&mut self) {
        for window in self.xwayland.pending.clone() {
            self.map_x11(window);
        }
    }

    pub(crate) fn commit_x11(&mut self, surface: &WlSurface) {
        let pending = self
            .xwayland
            .pending
            .iter()
            .find(|window| window.wl_surface().as_ref() == Some(surface))
            .cloned();
        if let Some(window) = pending {
            self.map_x11(window);
        }
        if self
            .xwayland
            .popups
            .iter()
            .any(|popup| &popup.surface == surface)
        {
            self.request_redraw();
        }
    }

    fn map_x11(&mut self, window: X11Surface) {
        let Some(surface) = window.wl_surface() else {
            return;
        };
        if !buffered(&surface) || !window.is_mapped() || self.x11_id(&window).is_some() {
            return;
        }
        if window.is_override_redirect() {
            self.xwayland.pending.retain(|pending| pending != &window);
            if !self
                .xwayland
                .popups
                .iter()
                .any(|popup| popup.window == window)
            {
                let origin = self.xwayland.origin;
                self.xwayland.popups.push(X11Popup {
                    window,
                    surface,
                    origin,
                });
                self.request_redraw();
            }
            return;
        }
        let title = if window.is_decorated() {
            0
        } else {
            crate::scene::TITLE_HEIGHT
        };
        let size = window.geometry().size;
        let width = u32::try_from(size.w.max(1)).unwrap_or(800);
        let height = u32::try_from(size.h.max(1).saturating_add(title)).unwrap_or(600);
        let Some((output, geometry)) = self.policy.new_window_geometry(width, height) else {
            return;
        };
        let id = match self
            .policy
            .create_window(output, self.policy.workspace(), geometry)
        {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(?error, "cannot manage X11 window");
                return;
            }
        };
        let Some(next_id) = self.next_window_id.checked_add(1) else {
            self.running = false;
            return;
        };
        let external_id = self.next_window_id;
        self.next_window_id = next_id;
        self.xwayland.pending.retain(|pending| pending != &window);
        self.surface_outputs_dirty = true;
        self.windows.insert(
            id,
            ManagedWindow {
                id,
                external_id,
                surface: WindowSurface::X11 {
                    window: window.clone(),
                    surface,
                },
                last_frame_size: None,
                decoration: Decoration::new(),
                snapshot: crate::animation::Snapshot::default(),
                settled_behind: false,
                probe: crate::window::responsiveness::Probe::default(),
                foreign_toplevel: None,
            },
        );
        self.register_foreign_toplevel(id);
        self.update_x11_constraints(id, &window);
        if window.is_fullscreen() {
            if let Err(error) = self.policy.set_fullscreen(id, true) {
                tracing::debug!(?error);
            }
        } else if window.is_maximized()
            && let Err(error) = self.policy.maximize(id)
        {
            tracing::debug!(?error);
        }
        self.adopt_window(id);
        self.focus(id);
    }

    pub(crate) fn update_x11_constraints(&mut self, id: WindowId, window: &X11Surface) {
        let title = if window.is_decorated() {
            0
        } else {
            u32::try_from(crate::scene::TITLE_HEIGHT).expect("positive caption height")
        };
        let min = window.min_size().unwrap_or_default();
        let max = window.max_size().unwrap_or_default();
        let size = |w: i32, h: i32| (u32::try_from(w).unwrap_or(0), u32::try_from(h).unwrap_or(0));
        let constraints =
            crate::state::window_constraints(size(min.w, min.h), size(max.w, max.h), title);
        self.constrain_window(id, constraints);
    }

    /// The X11 geometry of the client area of `id`, before the X11 scale.
    fn x11_geometry(&self, id: WindowId) -> Option<Rectangle<i32, Logical>> {
        let managed = self.windows.get(&id)?;
        let policy = self.policy.window(id)?;
        let rect = policy.geometry();
        let title = crate::scene::title_height(&managed.surface, policy.placement());
        let location = Point::from((
            rect.x().saturating_sub(self.xwayland.origin.x),
            rect.y()
                .saturating_add(title)
                .saturating_sub(self.xwayland.origin.y),
        ));
        Some(Rectangle::new(
            location,
            (
                i32::try_from(rect.width()).expect("validated width"),
                i32::try_from(rect.height())
                    .expect("validated height")
                    .saturating_sub(title)
                    .max(1),
            )
                .into(),
        ))
    }

    pub(crate) fn configure_x11_window(&self, id: WindowId) {
        let Some(managed) = self.windows.get(&id) else {
            return;
        };
        let WindowSurface::X11 { window, .. } = &managed.surface else {
            return;
        };
        let (Some(policy), Some(geometry)) = (self.policy.window(id), self.x11_geometry(id)) else {
            return;
        };
        let result = (|| -> Result<()> {
            if window.geometry() != geometry {
                window.configure(geometry)?;
            }
            let active = self.policy.focused() == Some(id);
            if window.is_activated() != active {
                window.set_activated(active)?;
            }
            let fullscreen = policy.placement() == Placement::Fullscreen;
            if window.is_fullscreen() != fullscreen {
                window.set_fullscreen(fullscreen)?;
            }
            let maximized = policy.placement() == Placement::Maximized;
            if window.is_maximized() != maximized {
                window.set_maximized(maximized)?;
            }
            let minimized = policy.minimized();
            if window.is_minimized() != minimized {
                window.set_suspended(minimized)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            tracing::debug!(?error, "configure X11 window");
        }
    }

    pub(crate) fn sync_x11_stacking(&mut self) {
        let windows: Vec<_> = self
            .policy
            .windows()
            .filter_map(|policy| match &self.windows.get(&policy.id())?.surface {
                WindowSurface::X11 { window, .. } => Some(window.clone()),
                WindowSurface::Wayland(_) => None,
            })
            .collect();
        if let Some(wm) = &mut self.xwayland.wm
            && let Err(error) = wm.update_stacking_order_upwards(windows.iter())
        {
            tracing::debug!(?error, "update X11 stacking");
        }
    }

    fn remove_x11(&mut self, window: &X11Surface) {
        self.xwayland.pending.retain(|pending| pending != window);
        self.xwayland.popups.retain(|popup| &popup.window != window);
        if let Some(id) = self.x11_id(window) {
            self.cancel_window_pointer_input(id);
            self.remove_foreign_toplevel(id);
            self.retire_window(id);
            self.windows.remove(&id);
            if let Err(error) = self.policy.remove_window(id) {
                tracing::debug!(?error, "remove X11 window");
            }
        }
        self.configure_windows();
        self.request_redraw();
    }
}

fn buffered(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .is_some_and(|state| state.lock().is_ok_and(|state| state.buffer().is_some()))
    })
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland.shell
    }
    fn surface_associated(&mut self, _xwm: XwmId, _surface: WlSurface, window: X11Surface) {
        self.map_x11(window);
    }
}

impl XwmHandler for State {
    fn pong(&mut self, _: XwmId, window: X11Surface, timestamp: u32) {
        if let Some(id) = self.x11_id(&window)
            && let Some(managed) = self.windows.get_mut(&id)
        {
            managed
                .probe
                .pong(Some(timestamp), std::time::Instant::now());
        }
        self.refresh_recovery_prompt(std::time::Instant::now());
    }
    fn xwm_state(&mut self, xwm: XwmId) -> &mut X11Wm {
        self.xwayland
            .wm
            .as_mut()
            .filter(|wm| wm.id() == xwm)
            .expect("callback belongs to the running XWM")
    }
    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}
    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}
    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if self.windows.len() + self.xwayland.pending.len() + self.xwayland.popups.len()
            >= crate::state::MAX_OPEN_WINDOWS
        {
            if let Err(error) = window.close() {
                tracing::debug!(?error, "reject X11 window above limit");
            }
            return;
        }
        if let Err(error) = window.set_mapped(true) {
            tracing::warn!(?error, "map X11 window");
            return;
        }
        if !self.xwayland.pending.contains(&window) {
            self.xwayland.pending.push(window.clone());
        }
        self.map_x11(window);
    }
    fn map_window_notify(&mut self, _xwm: XwmId, window: X11Surface) {
        self.map_x11(window);
    }
    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        if self
            .xwayland
            .root
            .as_ref()
            .is_some_and(|root| root.is_shield(window.window_id()))
        {
            return;
        }
        if self.xwayland.pending.len() + self.xwayland.popups.len()
            >= crate::state::MAX_OPEN_WINDOWS
        {
            return;
        }
        if !self.xwayland.pending.contains(&window) {
            self.xwayland.pending.push(window.clone());
        }
        self.map_x11(window);
    }
    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.remove_x11(&window);
    }
    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.remove_x11(&window);
    }
    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        let mut geometry = window.geometry();
        if let Some(id) = self.x11_id(&window) {
            if let Some(policy) = self.policy.window(id)
                && policy.placement() == Placement::Floating
            {
                let rect = policy.geometry();
                let title = if window.is_decorated() {
                    0
                } else {
                    u32::try_from(crate::scene::TITLE_HEIGHT).expect("positive caption")
                };
                if let Ok(rect) = Rect::new(
                    x.map_or(rect.x(), |x| x.saturating_add(self.xwayland.origin.x)),
                    y.map_or(rect.y(), |y| {
                        y.saturating_add(self.xwayland.origin.y)
                            .saturating_sub(i32::try_from(title).expect("caption fits i32"))
                    }),
                    w.unwrap_or(rect.width()).clamp(1, 32767),
                    h.map_or(rect.height(), |h| h.saturating_add(title))
                        .clamp(1, 32767),
                ) && let Err(error) = self.policy.move_resize(id, policy.output(), rect)
                {
                    tracing::debug!(?error, "X11 configure request rejected");
                }
            }
            self.configure_windows();
            if let Err(error) = window.configure(None) {
                tracing::debug!(?error, "acknowledge X11 configure request");
            }
            return;
        }
        geometry.loc.x = x.unwrap_or(geometry.loc.x);
        geometry.loc.y = y.unwrap_or(geometry.loc.y);
        geometry.size.w = w
            .and_then(|w| i32::try_from(w).ok())
            .unwrap_or(geometry.size.w)
            .clamp(1, 32767);
        geometry.size.h = h
            .and_then(|h| i32::try_from(h).ok())
            .unwrap_or(geometry.size.h)
            .clamp(1, 32767);
        if let Err(error) = window.configure(geometry) {
            tracing::debug!(?error, "configure pending X11 window");
        }
    }
    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _geometry: Rectangle<i32, Logical>,
        above: Option<u32>,
    ) {
        if window.is_override_redirect() {
            if let Some(index) = self
                .xwayland
                .popups
                .iter()
                .position(|popup| popup.window == window)
            {
                let popup = self.xwayland.popups.remove(index);
                let index = above
                    .and_then(|above| {
                        self.xwayland
                            .popups
                            .iter()
                            .position(|popup| popup.window.window_id() == above)
                    })
                    .unwrap_or(self.xwayland.popups.len());
                self.xwayland.popups.insert(index, popup);
            }
            self.request_redraw();
        }
    }
    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
        if let Some(id) = self.x11_id(&window) {
            if property == WmWindowProperty::TransientFor {
                self.sync_parent(id);
            }
            self.sync_foreign_toplevel(id);
            self.update_x11_constraints(id, &window);
            self.configure_windows();
            self.request_redraw();
        }
    }
    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_id(&window) {
            if let Err(error) = self.policy.maximize(id) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        }
    }
    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_id(&window) {
            if let Err(error) = self.policy.restore(id) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        }
    }
    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_id(&window) {
            if let Err(error) = self.policy.set_fullscreen(id, true) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        }
    }
    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_id(&window) {
            if let Err(error) = self.policy.set_fullscreen(id, false) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        }
    }
    fn minimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_id(&window) {
            if let Err(error) = self.policy.minimize(id) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        }
    }
    fn unminimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_id(&window) {
            self.focus(id);
        }
    }
    fn resize_request(&mut self, _xwm: XwmId, window: X11Surface, button: u32, edge: ResizeEdge) {
        use floaters_core::ResizeEdge as CoreEdge;
        let edge = match edge {
            ResizeEdge::Top => CoreEdge::Top,
            ResizeEdge::Bottom => CoreEdge::Bottom,
            ResizeEdge::Left => CoreEdge::Left,
            ResizeEdge::Right => CoreEdge::Right,
            ResizeEdge::TopLeft => CoreEdge::TopLeft,
            ResizeEdge::TopRight => CoreEdge::TopRight,
            ResizeEdge::BottomLeft => CoreEdge::BottomLeft,
            ResizeEdge::BottomRight => CoreEdge::BottomRight,
        };
        self.x11_interaction(&window, button, Some(edge));
    }
    fn move_request(&mut self, _xwm: XwmId, window: X11Surface, button: u32) {
        self.x11_interaction(&window, button, None);
    }
    fn allow_selection_access(
        &mut self,
        _xwm: XwmId,
        target: smithay::wayland::selection::SelectionTarget,
    ) -> bool {
        target == smithay::wayland::selection::SelectionTarget::Clipboard
            && self
                .seat
                .get_keyboard()
                .and_then(|keyboard| keyboard.current_focus())
                .is_some_and(|focus| matches!(focus, crate::window::KeyboardFocus::X11(..)))
    }
    fn send_selection(
        &mut self,
        _xwm: XwmId,
        _target: smithay::wayland::selection::SelectionTarget,
        mime_type: String,
        fd: std::os::fd::OwnedFd,
    ) {
        // The compositor serves its own clipboard; smithay only forwards clients' offers.
        let owner =
            smithay::wayland::selection::data_device::current_data_device_selection_userdata(
                &self.seat,
            )
            .map(|owner| owner.clone());
        if let Some(SelectionOwner::Image(png)) = owner {
            crate::overlays::screenshot::send_image(&png, &mime_type, fd);
            return;
        }
        if let Err(error) =
            smithay::wayland::selection::data_device::request_data_device_client_selection(
                &self.seat, mime_type, fd,
            )
        {
            tracing::debug!(?error, "transfer Wayland clipboard to X11");
        }
    }
    fn new_selection(
        &mut self,
        xwm: XwmId,
        target: smithay::wayland::selection::SelectionTarget,
        mime_types: Vec<String>,
    ) {
        if target == smithay::wayland::selection::SelectionTarget::Clipboard {
            smithay::wayland::selection::data_device::set_data_device_selection(
                &self.display,
                &self.seat,
                mime_types,
                SelectionOwner::X11(xwm),
            );
        }
    }
    fn cleared_selection(
        &mut self,
        xwm: XwmId,
        target: smithay::wayland::selection::SelectionTarget,
    ) {
        let owned =
            smithay::wayland::selection::data_device::current_data_device_selection_userdata(
                &self.seat,
            )
            .is_some_and(|owner| matches!(*owner, SelectionOwner::X11(owner) if owner == xwm));
        if target == smithay::wayland::selection::SelectionTarget::Clipboard && owned {
            smithay::wayland::selection::data_device::clear_data_device_selection(
                &self.display,
                &self.seat,
            );
        }
    }
    fn disconnected(&mut self, _xwm: XwmId) {
        tracing::warn!("Xwayland disconnected; restart the session to restore X11 support");
        self.stop_xwayland();
    }
}

smithay::delegate_xwayland_shell!(State);
