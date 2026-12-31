//! Mapped desktop windows and keyboard targets for native Wayland and X11 clients.
pub(crate) mod decorations;
pub(crate) mod initial_state;
pub(crate) mod parents;
pub(crate) mod responsiveness;
pub(crate) mod show_desktop;
pub(crate) mod tiling;
pub(crate) mod title_bar;

use crate::state::State;
use smithay::{
    backend::input::KeyState,
    input::{
        Seat,
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
    },
    reexports::wayland_server::{DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    utils::{IsAlive, Serial},
    wayland::{
        compositor::with_states,
        seat::WaylandFocus,
        shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData},
    },
    xwayland::X11Surface,
};

pub(crate) enum WindowSurface {
    Wayland(ToplevelSurface),
    X11 {
        window: X11Surface,
        surface: WlSurface,
    },
}

impl WindowSurface {
    pub(crate) fn animates(&self) -> bool {
        match self {
            Self::Wayland(_) => true,
            Self::X11 { window, .. } => animates_x11_type(window.window_type()),
        }
    }
    pub(crate) fn wl_surface(&self) -> &WlSurface {
        match self {
            Self::Wayland(window) => window.wl_surface(),
            Self::X11 { surface, .. } => surface,
        }
    }

    /// The process that owns the window. Xwayland is the client of every X11 window, so theirs are
    /// unknown.
    pub(crate) fn pid(&self, display: &DisplayHandle) -> Option<u32> {
        match self {
            Self::Wayland(window) => {
                let credentials = window
                    .wl_surface()
                    .client()?
                    .get_credentials(display)
                    .ok()?;
                u32::try_from(credentials.pid).ok()
            }
            Self::X11 { .. } => None,
        }
    }

    pub(crate) fn send_close(&self) {
        match self {
            Self::Wayland(window) => window.send_close(),
            Self::X11 { window, .. } => {
                if let Err(error) = window.close() {
                    tracing::debug!(?error, "close X11 window");
                }
            }
        }
    }

    pub(crate) fn with_title<R>(&self, f: impl FnOnce(&str) -> R) -> R {
        match self {
            Self::Wayland(window) => with_states(window.wl_surface(), |states| {
                let guard = states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .and_then(|data| data.lock().ok());
                let raw = guard
                    .as_deref()
                    .and_then(|data| data.title.as_deref())
                    .unwrap_or("");
                let end = raw
                    .char_indices()
                    .nth(128)
                    .map_or(raw.len(), |(idx, _)| idx);
                f(&raw[..end])
            }),
            Self::X11 { window, .. } => {
                let raw = window.title();
                let end = raw
                    .char_indices()
                    .nth(128)
                    .map_or(raw.len(), |(idx, _)| idx);
                f(&raw[..end])
            }
        }
    }

    pub(crate) fn metadata(&self) -> (String, String) {
        let (title, app_id) = match self {
            Self::Wayland(window) => with_states(window.wl_surface(), |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .and_then(|data| data.lock().ok())
                    .map(|data| {
                        (
                            data.title.clone().unwrap_or_default(),
                            data.app_id.clone().unwrap_or_default(),
                        )
                    })
                    .unwrap_or_default()
            }),
            Self::X11 { window, .. } => (window.title(), window.class()),
        };
        (
            title.chars().take(128).collect(),
            app_id.chars().take(128).collect(),
        )
    }

    pub(crate) fn keyboard_focus(&self) -> KeyboardFocus {
        match self {
            Self::Wayland(window) => KeyboardFocus::Wayland(window.wl_surface().clone()),
            Self::X11 { window, surface } => KeyboardFocus::X11(window.clone(), surface.clone()),
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "Seat dispatch clones focus targets; inline storage avoids allocating for each event"
)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum KeyboardFocus {
    Wayland(WlSurface),
    X11(X11Surface, WlSurface),
}

impl From<WlSurface> for KeyboardFocus {
    fn from(surface: WlSurface) -> Self {
        Self::Wayland(surface)
    }
}

impl From<smithay::desktop::PopupKind> for KeyboardFocus {
    fn from(popup: smithay::desktop::PopupKind) -> Self {
        Self::Wayland(popup.wl_surface().clone())
    }
}
impl From<KeyboardFocus> for WlSurface {
    fn from(focus: KeyboardFocus) -> Self {
        match focus {
            KeyboardFocus::Wayland(surface) | KeyboardFocus::X11(_, surface) => surface,
        }
    }
}

impl IsAlive for KeyboardFocus {
    fn alive(&self) -> bool {
        match self {
            Self::Wayland(surface) => surface.is_alive(),
            Self::X11(window, surface) => window.alive() && surface.is_alive(),
        }
    }
}

impl WaylandFocus for KeyboardFocus {
    fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        match self {
            Self::Wayland(surface) | Self::X11(_, surface) => {
                Some(std::borrow::Cow::Borrowed(surface))
            }
        }
    }
}

impl KeyboardTarget<State> for KeyboardFocus {
    fn enter(
        &self,
        seat: &Seat<State>,
        state: &mut State,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(surface) => KeyboardTarget::enter(surface, seat, state, keys, serial),
            Self::X11(window, _) => KeyboardTarget::enter(window, seat, state, keys, serial),
        }
    }
    fn leave(&self, seat: &Seat<State>, state: &mut State, serial: Serial) {
        match self {
            Self::Wayland(surface) => KeyboardTarget::leave(surface, seat, state, serial),
            Self::X11(window, _) => KeyboardTarget::leave(window, seat, state, serial),
        }
    }
    fn key(
        &self,
        seat: &Seat<State>,
        state: &mut State,
        key: KeysymHandle<'_>,
        pressed: KeyState,
        serial: Serial,
        time: u32,
    ) {
        match self {
            Self::Wayland(surface) => {
                KeyboardTarget::key(surface, seat, state, key, pressed, serial, time);
            }
            Self::X11(window, _) => {
                KeyboardTarget::key(window, seat, state, key, pressed, serial, time);
            }
        }
    }
    fn modifiers(
        &self,
        seat: &Seat<State>,
        state: &mut State,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(surface) => {
                KeyboardTarget::modifiers(surface, seat, state, modifiers, serial);
            }
            Self::X11(window, _) => {
                KeyboardTarget::modifiers(window, seat, state, modifiers, serial);
            }
        }
    }
}

fn animates_x11_type(kind: Option<smithay::xwayland::xwm::WmWindowType>) -> bool {
    use smithay::xwayland::xwm::WmWindowType;
    matches!(
        kind,
        None | Some(WmWindowType::Normal | WmWindowType::Dialog | WmWindowType::Utility)
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use smithay::xwayland::xwm::WmWindowType;
    #[test]
    fn menus_tooltips_notifications_and_other_auxiliary_types_never_animate() {
        for kind in [
            WmWindowType::DropdownMenu,
            WmWindowType::Menu,
            WmWindowType::Notification,
            WmWindowType::PopupMenu,
            WmWindowType::Splash,
            WmWindowType::Toolbar,
            WmWindowType::Tooltip,
        ] {
            assert!(!animates_x11_type(Some(kind)));
        }
        for kind in [
            None,
            Some(WmWindowType::Normal),
            Some(WmWindowType::Dialog),
            Some(WmWindowType::Utility),
        ] {
            assert!(animates_x11_type(kind));
        }
    }
}
