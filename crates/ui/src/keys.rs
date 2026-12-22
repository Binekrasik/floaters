//! `xkbcommon` key events as `ThornyUI` ones.
use smithay_client_toolkit::seat::keyboard::{self, Keysym};
use thornyui_widgets::{Key, KeyCode, KeyEvent, Modifiers};

/// The key `keysym` stands for; everything else that types a character carries it.
pub fn key(keysym: Keysym) -> Key {
    match keysym {
        Keysym::Return | Keysym::KP_Enter => Key::Enter,
        Keysym::Tab | Keysym::ISO_Left_Tab | Keysym::KP_Tab => Key::Tab,
        Keysym::space | Keysym::KP_Space => Key::Space,
        Keysym::BackSpace => Key::Backspace,
        Keysym::Delete | Keysym::KP_Delete => Key::Delete,
        Keysym::Insert | Keysym::KP_Insert => Key::Insert,
        Keysym::Escape => Key::Escape,
        Keysym::Left | Keysym::KP_Left => Key::ArrowLeft,
        Keysym::Right | Keysym::KP_Right => Key::ArrowRight,
        Keysym::Up | Keysym::KP_Up => Key::ArrowUp,
        Keysym::Down | Keysym::KP_Down => Key::ArrowDown,
        Keysym::Home | Keysym::KP_Home => Key::Home,
        Keysym::End | Keysym::KP_End => Key::End,
        Keysym::Page_Up | Keysym::KP_Page_Up => Key::PageUp,
        Keysym::Page_Down | Keysym::KP_Page_Down => Key::PageDown,
        Keysym::Menu => Key::ContextMenu,
        Keysym::Caps_Lock => Key::CapsLock,
        Keysym::Shift_L | Keysym::Shift_R => Key::Shift,
        Keysym::Control_L | Keysym::Control_R => Key::Control,
        Keysym::Alt_L | Keysym::Alt_R | Keysym::ISO_Level3_Shift => Key::Alt,
        Keysym::Super_L | Keysym::Super_R => Key::Super,
        _ => function(keysym)
            .map(Key::F)
            .or_else(|| character(keysym).map(|character| Key::Character(character.to_string())))
            .unwrap_or(Key::Other),
    }
}

/// The number of a function key from F1 to F24.
fn function(keysym: Keysym) -> Option<u8> {
    let offset = keysym.raw().checked_sub(Keysym::F1.raw())?;
    u8::try_from(offset + 1).ok().filter(|number| *number <= 24)
}

/// The printable character `keysym` types.
fn character(keysym: Keysym) -> Option<char> {
    keysym
        .key_char()
        .filter(|character| !character.is_control())
}

/// `xkbcommon`'s interpretation of a key press or release as a `ThornyUI` event.
///
/// Repeats from compositors that repeat keys themselves come without text, so a repeat types its
/// keysym's character, which already reflects the modifiers. A release types nothing.
pub fn key_event(
    event: &keyboard::KeyEvent,
    pressed: bool,
    repeat: bool,
    modifiers: Modifiers,
) -> KeyEvent {
    KeyEvent {
        key: key(event.keysym),
        pressed,
        repeat,
        text: match &event.utf8 {
            _ if !pressed => None,
            None if repeat => character(event.keysym).map(String::from),
            utf8 => utf8.clone(),
        },
        modifiers,
        code: Some(KeyCode(event.raw_code)),
    }
}

/// The active modifiers as `ThornyUI` names them.
pub const fn modifiers(modifiers: keyboard::Modifiers) -> Modifiers {
    Modifiers {
        shift: modifiers.shift,
        control: modifiers.ctrl,
        alt: modifiers.alt,
        logo: modifiers.logo,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms_map_to_keys() {
        assert_eq!(key(Keysym::Return), Key::Enter);
        assert_eq!(key(Keysym::KP_Enter), Key::Enter);
        assert_eq!(key(Keysym::Escape), Key::Escape);
        assert_eq!(key(Keysym::Caps_Lock), Key::CapsLock);
        assert_eq!(key(Keysym::a), Key::Character(String::from("a")));
        assert_eq!(key(Keysym::A), Key::Character(String::from("A")));
        assert_eq!(key(Keysym::F1), Key::F(1));
        assert_eq!(key(Keysym::F24), Key::F(24));
        assert_eq!(key(Keysym::F25), Key::Other);
        assert_eq!(key(Keysym::Hyper_L), Key::Other);
    }

    #[test]
    fn presses_and_repeats_type_and_releases_do_not() {
        let mut event = keyboard::KeyEvent {
            time: 0,
            raw_code: 30,
            keysym: Keysym::a,
            utf8: Some(String::from("a")),
        };
        let text = |event: &keyboard::KeyEvent, pressed, repeat| {
            key_event(event, pressed, repeat, Modifiers::default()).text
        };
        assert_eq!(text(&event, true, false).as_deref(), Some("a"));
        assert_eq!(text(&event, false, false), None);
        event.utf8 = None;
        assert_eq!(text(&event, true, false), None);
        assert_eq!(text(&event, true, true).as_deref(), Some("a"));
    }
}
