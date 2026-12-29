//! Toplevel, popup, decoration and activation requests.
use super::State;
use crate::window::WindowSurface;
use smithay::{
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, find_popup_root_surface,
    },
    input::{Seat, pointer::Focus},
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode, shell::server::xdg_toplevel,
        },
        wayland_server::protocol::{wl_seat, wl_surface::WlSurface},
    },
    utils::{Logical, Point, Serial},
    wayland::{
        foreign_toplevel_list::{ForeignToplevelListHandler, ForeignToplevelListState},
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            decoration::XdgDecorationHandler,
        },
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
        },
    },
};
use std::time::{Duration, Instant};

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.shell
    }
    fn client_pong(&mut self, client: smithay::wayland::shell::xdg::ShellClient) {
        for managed in self.windows.values_mut() {
            if matches!(&managed.surface, WindowSurface::Wayland(surface) if surface.client() == client)
            {
                managed.probe.pong(None, Instant::now());
            }
        }
        self.refresh_recovery_prompt(Instant::now());
    }
    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        if self
            .windows
            .len()
            .saturating_add(self.pending_windows.len())
            >= super::MAX_OPEN_WINDOWS
        {
            surface.send_close();
            return;
        }
        self.pending_windows.push(surface);
    }
    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let geometry = self.constrain_popup(&surface, positioner);
        surface.with_pending_state(|pending| pending.geometry = geometry);
        if let Err(error) = self.popups.track_popup(PopupKind::Xdg(surface.clone())) {
            tracing::debug!(?error, "popup disappeared");
        } else {
            self.tracked_popups.push(surface.wl_surface().clone());
        }
        if let Err(error) = surface.send_configure() {
            tracing::debug!(?error, "popup configure rejected");
        }
    }
    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        if Seat::<Self>::from_resource(&seat) != Some(self.seat.clone()) {
            return;
        }
        let popup = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&popup) else {
            return;
        };
        // A grab takes the keyboard, so none may start over a lock screen or prompt.
        if self.is_locked() || self.secure.is_active() || self.recovery_prompt.is_some() {
            if let Err(error) = PopupManager::dismiss_popup(&root, &popup) {
                tracing::debug!(?error, "dismiss popup that may not grab input");
            }
            return;
        }
        if !self.authorized_serial(serial, &root) {
            return;
        }
        let seat = self.seat.clone();
        match self
            .popups
            .grab_popup::<Self>(root.into(), popup, &seat, serial)
        {
            Ok(grab) => {
                self.popup_grab = Some(grab.clone());
                if let Some(keyboard) = seat.get_keyboard() {
                    keyboard.set_focus(self, grab.current_grab(), serial);
                    keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
                }
                if let Some(pointer) = seat.get_pointer() {
                    pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Clear);
                }
            }
            Err(error) => tracing::debug!(?error, "popup grab rejected"),
        }
    }
    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        let geometry = self.constrain_popup(&surface, positioner);
        surface.with_pending_state(|pending| {
            pending.geometry = geometry;
            pending.positioner = positioner;
        });
        surface.send_repositioned(token);
    }
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if let Err(error) = self.policy.maximize(id) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        } else {
            self.request_initial_state(&surface, |state| state.maximized = true);
        }
    }
    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if let Err(error) = self.policy.restore(id) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        } else {
            self.request_initial_state(&surface, |state| state.maximized = false);
        }
    }
    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        output: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
    ) {
        let output = output.and_then(|output| self.requested_output(&output));
        if let Some(id) = self.window_id(surface.wl_surface()) {
            self.fullscreen_window(id, output);
            self.configure_windows();
        } else {
            self.request_initial_state(&surface, |state| {
                state.fullscreen = true;
                state.output = output;
            });
        }
    }
    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if let Err(error) = self.policy.set_fullscreen(id, false) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        } else {
            self.request_initial_state(&surface, |state| {
                state.fullscreen = false;
                state.output = None;
            });
        }
    }
    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if let Err(error) = self.policy.minimize(id) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        }
    }
    fn show_window_menu(
        &mut self,
        surface: ToplevelSurface,
        _seat: wl_seat::WlSeat,
        _serial: Serial,
        location: Point<i32, Logical>,
    ) {
        let Some(id) = self.window_id(surface.wl_surface()) else {
            return;
        };
        let at = self
            .surface_origin_for(surface.wl_surface())
            .map_or(self.pointer_location, |origin| origin + location.to_f64());
        self.publish_window_menu(id, at);
    }
    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        if Seat::<Self>::from_resource(&seat) == Some(self.seat.clone()) {
            self.start_client_interaction(surface.wl_surface(), serial, None);
        }
    }
    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        if Seat::<Self>::from_resource(&seat) == Some(self.seat.clone())
            && let Some(edge) = crate::input::resize_edge(edges)
        {
            self.start_client_interaction(surface.wl_surface(), serial, Some(edge));
        }
    }
    fn parent_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            self.sync_parent(id);
            self.configure_windows();
        }
    }
    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            self.sync_foreign_toplevel(id);
        }
    }
    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            self.sync_foreign_toplevel(id);
        }
    }
    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.toplevel_drags.detach(surface.wl_surface());
        self.pending_windows.retain(|pending| pending != &surface);
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if !self.toplevel_drags.is_active() {
                self.cancel_window_pointer_input(id);
            }
            self.cancel_window_touch(id);
            self.cancel_surface_stylus(surface.wl_surface());
            self.remove_foreign_toplevel(id);
            self.retire_window(id);
            self.windows.remove(&id);
            if let Err(error) = self.policy.remove_window(id) {
                tracing::error!(?error);
            }
            self.configure_windows();
        }
    }
}
impl ForeignToplevelListHandler for State {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.foreign_toplevel_list
    }
}
impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, surface: ToplevelSurface) {
        self.request_mode(surface, Mode::ServerSide);
    }
    fn request_mode(&mut self, surface: ToplevelSurface, mode: Mode) {
        surface.with_pending_state(|pending| pending.decoration_mode = Some(mode));
        if self.window_id(surface.wl_surface()).is_none() {
            // A maximized size leaves room for the title bar.
            self.request_initial_state(&surface, |_| {});
        } else if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }
    fn unset_mode(&mut self, surface: ToplevelSurface) {
        self.request_mode(surface, Mode::ServerSide);
    }
}
impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.activation
    }
    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        data.serial.as_ref().is_some_and(|(serial, seat)| {
            Seat::<Self>::from_resource(seat) == Some(self.seat.clone())
                && data.surface.as_ref().is_some_and(|surface| {
                    self.authorized_serial(*serial, surface)
                        && self
                            .seat
                            .get_keyboard()
                            .and_then(|keyboard| keyboard.current_focus())
                            .and_then(|focus| {
                                smithay::wayland::seat::WaylandFocus::wl_surface(&focus)
                                    .map(std::borrow::Cow::into_owned)
                            })
                            .as_ref()
                            == Some(surface)
                })
        })
    }
    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        self.activation.remove_token(&token);
        // Nothing may take focus from a lock screen or prompt.
        if !self.is_locked()
            && !self.secure.is_active()
            && data.timestamp.elapsed() < Duration::from_secs(5)
            && let Some(id) = self.window_id(&surface)
        {
            self.focus(id);
        }
    }
}
