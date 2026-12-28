//! Keyboard and pointer events translated from Wayland / xkbcommon.
use floaters_ui::keys;
use smithay_client_toolkit::seat::keyboard::{self, Keysym};
use thornyui_widgets::{self as widgets, Modifiers};

/// Which pointer button was pressed or released.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PointerButton {
    Left,
    Right,
    Middle,
}

impl PointerButton {
    /// Linux input button code from `wayland-client` pointer events (`BTN_LEFT`, `BTN_RIGHT`, `BTN_MIDDLE`).
    pub(crate) const fn from_linux(button: u32) -> Option<Self> {
        match button {
            0x110 => Some(Self::Left),
            0x111 => Some(Self::Right),
            0x112 => Some(Self::Middle),
            _ => None,
        }
    }

    /// The button as `thornyui-widgets` names it.
    pub(crate) const fn widget(self) -> widgets::PointerButton {
        match self {
            Self::Left => widgets::PointerButton::Left,
            Self::Right => widgets::PointerButton::Right,
            Self::Middle => widgets::PointerButton::Middle,
        }
    }
}

/// A named key event delivered to shell views.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyEvent {
    /// Lowercase key name (`"escape"`, `"enter"`, `"tab"`, `"left"`, `"f10"`, ...), or `""`.
    pub(crate) key: &'static str,
    /// Printable UTF-8 text typed by this key, when any.
    pub(crate) text: Option<String>,
    pub(crate) modifiers: Modifiers,
    /// The same press or release as `thornyui-widgets` controls, such as text fields, take it.
    pub(crate) widget: widgets::KeyEvent,
}

/// Translates an `sctk` keyboard event into the shell's [`KeyEvent`].
pub(crate) fn from_sctk(
    event: &keyboard::KeyEvent,
    pressed: bool,
    repeat: bool,
    modifiers: Modifiers,
) -> KeyEvent {
    let widget = keys::key_event(event, pressed, repeat, modifiers);
    KeyEvent {
        key: named_key(event.keysym),
        text: widget.text.clone(),
        modifiers,
        widget,
    }
}

/// Maps xkbcommon keysyms to the key names shell navigation matches on.
const fn named_key(keysym: Keysym) -> &'static str {
    match keysym {
        Keysym::Escape => "escape",
        Keysym::Return | Keysym::KP_Enter => "enter",
        Keysym::Tab | Keysym::ISO_Left_Tab | Keysym::KP_Tab => "tab",
        Keysym::space | Keysym::KP_Space => "space",
        Keysym::BackSpace => "backspace",
        Keysym::Delete | Keysym::KP_Delete => "delete",
        Keysym::Left | Keysym::KP_Left => "left",
        Keysym::Right | Keysym::KP_Right => "right",
        Keysym::Up | Keysym::KP_Up => "up",
        Keysym::Down | Keysym::KP_Down => "down",
        Keysym::Home | Keysym::KP_Home => "home",
        Keysym::End | Keysym::KP_End => "end",
        Keysym::Page_Up | Keysym::KP_Page_Up => "pageup",
        Keysym::Page_Down | Keysym::KP_Page_Down => "pagedown",
        Keysym::F10 => "f10",
        _ => "",
    }
}

/// Pointer input delivered to a shell surface.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PointerEvent {
    Enter {
        x: f32,
        y: f32,
    },
    Leave,
    Motion {
        x: f32,
        y: f32,
    },
    Press {
        button: PointerButton,
        x: f32,
        y: f32,
    },
    Release {
        button: PointerButton,
        x: f32,
        y: f32,
    },
    /// A wheel tick or scroll gesture at `(x, y)`.
    Scroll(Scroll),
}

/// Wayland drag-and-drop events for an internal tray-icon drag.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DragEvent {
    Enter {
        surface: super::SurfaceId,
        x: f32,
        y: f32,
    },
    Motion {
        surface: super::SurfaceId,
        x: f32,
        y: f32,
    },
    Leave,
    Drop {
        surface: super::SurfaceId,
        x: f32,
        y: f32,
    },
    Ended,
}

/// One scroll event, with what `thornyui-widgets` scroll views need for their physics.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Scroll {
    pub(crate) x: f32,
    pub(crate) y: f32,
    /// Horizontal and vertical deltas; positive moves the content's view right and down.
    pub(crate) delta_x: f32,
    pub(crate) delta_y: f32,
    pub(crate) unit: widgets::ScrollUnit,
    pub(crate) source: widgets::ScrollSource,
    /// Whether a continuous gesture stopped along each axis.
    pub(crate) stop_x: bool,
    pub(crate) stop_y: bool,
    pub(crate) time_ms: u32,
}

impl Scroll {
    /// Whether the scroll moves toward later items; `None` when it moves neither way.
    pub(crate) fn down(&self) -> Option<bool> {
        (self.delta_y.abs() > f32::EPSILON).then_some(self.delta_y > 0.0)
    }

    /// The event as `thornyui-widgets` input.
    pub(crate) const fn widget(&self) -> widgets::Input {
        widgets::Input::Scroll {
            delta_x: self.delta_x,
            delta_y: self.delta_y,
            unit: self.unit,
            source: self.source,
            stop_x: self.stop_x,
            stop_y: self.stop_y,
            time_ms: self.time_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_keys_match_shell_shortcuts() {
        assert_eq!(named_key(Keysym::Escape), "escape");
        assert_eq!(named_key(Keysym::Return), "enter");
        assert_eq!(named_key(Keysym::KP_Enter), "enter");
        assert_eq!(named_key(Keysym::ISO_Left_Tab), "tab");
        assert_eq!(named_key(Keysym::F10), "f10");
        assert_eq!(named_key(Keysym::a), "");
    }
}
