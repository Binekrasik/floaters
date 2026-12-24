//! Keyboard focus and input serials.
use super::State;
use crate::window::KeyboardFocus;
use floaters_core::WindowId;
use smithay::{
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{SERIAL_COUNTER, Serial},
};
use std::time::{Duration, Instant};

impl State {
    pub(crate) fn focus(&mut self, id: WindowId) {
        if let Err(error) = self.policy.focus(id) {
            tracing::debug!(?error, "focus rejected");
            return;
        }
        self.shell_focus = None;
        self.configure_windows();
    }
    pub(crate) fn reconcile_focus(&mut self) {
        let focused = if self.is_locked() {
            self.session_lock.focus().cloned().map(KeyboardFocus::from)
        } else if self.secure.is_active() {
            self.secure.surface().cloned().map(KeyboardFocus::from)
        } else if self.recovery_prompt.is_some()
            || self.switcher.is_open()
            || self.overview.is_open()
        {
            None
        } else {
            self.exclusive_layer_focus()
                .map(KeyboardFocus::from)
                .or_else(|| {
                    self.policy
                        .focused()
                        .and_then(|id| self.windows.get(&id))
                        .map(|window| window.surface.keyboard_focus())
                })
        };
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.current_focus() != focused
        {
            keyboard.set_focus(self, focused, SERIAL_COUNTER.next_serial());
        }
    }
    pub(crate) fn record_input_serial(&mut self, serial: Serial, surface: Option<WlSurface>) {
        let Some(client) = surface.and_then(|surface| surface.client()) else {
            return;
        };
        if self.input_serials.len() == 64 {
            self.input_serials.pop_front();
        }
        self.input_serials
            .push_back((serial, client.id(), Instant::now()));
    }
    pub(crate) fn authorized_serial(&self, serial: Serial, surface: &WlSurface) -> bool {
        let Some(client) = surface.client() else {
            return false;
        };
        self.input_serials.iter().any(|(seen, owner, created)| {
            *seen == serial && *owner == client.id() && created.elapsed() < Duration::from_secs(5)
        })
    }
}
