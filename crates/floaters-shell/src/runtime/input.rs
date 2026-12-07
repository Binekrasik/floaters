//! Keyboard and pointer events translated from Wayland / xkbcommon.
use smithay_client_toolkit::seat::keyboard::{self, Keysym};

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
}

/// Active keyboard modifiers.
#[expect(
    clippy::struct_excessive_bools,
    reason = "four standard modifier flags"
)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Modifiers {
    pub(crate) shift: bool,
    pub(crate) control: bool,
    pub(crate) alt: bool,
    pub(crate) logo: bool,
}

impl From<keyboard::Modifiers> for Modifiers {
    fn from(modifiers: keyboard::Modifiers) -> Self {
        Self {
            shift: modifiers.shift,
            control: modifiers.ctrl,
            alt: modifiers.alt,
            logo: modifiers.logo,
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
}

/// Translates an `sctk` keyboard event into the shell's [`KeyEvent`].
pub(crate) fn from_sctk(
    event: &keyboard::KeyEvent,
    repeat: bool,
    modifiers: Modifiers,
) -> KeyEvent {
    let key = named_key(event.keysym);
    let text = match &event.utf8 {
        None if repeat => event
            .keysym
            .key_char()
            .filter(|character| !character.is_control())
            .map(String::from),
        utf8 => utf8.clone(),
    };
    KeyEvent {
        key,
        text,
        modifiers,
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
    /// Vertical scroll: positive means scrolling down (toward later items).
    Scroll {
        x: f32,
        down: bool,
    },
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
