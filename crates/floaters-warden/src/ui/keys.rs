//! Turns `xkbcommon` key events into `thornyui` ones, and reads layout names from the keymap.
use smithay_client_toolkit::seat::keyboard::{self, Keysym};
use thornyui_app::{Key, KeyEvent, Modifiers, PointerButton, event::KeyCode};

/// Linux input codes of the pointer buttons.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// The keys a dialog reacts to; everything that types a character carries it.
pub(super) fn key(keysym: Keysym) -> Key {
    match keysym {
        Keysym::Return | Keysym::KP_Enter => Key::Enter,
        Keysym::Tab | Keysym::ISO_Left_Tab | Keysym::KP_Tab => Key::Tab,
        Keysym::space | Keysym::KP_Space => Key::Space,
        Keysym::BackSpace => Key::Backspace,
        Keysym::Delete | Keysym::KP_Delete => Key::Delete,
        Keysym::Escape => Key::Escape,
        Keysym::Left | Keysym::KP_Left => Key::ArrowLeft,
        Keysym::Right | Keysym::KP_Right => Key::ArrowRight,
        Keysym::Up | Keysym::KP_Up => Key::ArrowUp,
        Keysym::Down | Keysym::KP_Down => Key::ArrowDown,
        Keysym::Home | Keysym::KP_Home => Key::Home,
        Keysym::End | Keysym::KP_End => Key::End,
        Keysym::Caps_Lock => Key::CapsLock,
        Keysym::Shift_L | Keysym::Shift_R => Key::Shift,
        Keysym::Control_L | Keysym::Control_R => Key::Control,
        Keysym::Alt_L | Keysym::Alt_R | Keysym::ISO_Level3_Shift => Key::Alt,
        Keysym::Super_L | Keysym::Super_R => Key::Super,
        _ => match keysym.key_char() {
            Some(character) if !character.is_control() => Key::Character(character.to_string()),
            _ => Key::Other,
        },
    }
}

/// A `thornyui` key event from `xkbcommon`'s interpretation of a key.
///
/// Repeats from compositors that repeat keys themselves come without text, so a repeat types
/// its keysym's character, which already reflects the modifiers.
pub(super) fn key_event(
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
            None if repeat => event
                .keysym
                .key_char()
                .filter(|character| !character.is_control())
                .map(String::from),
            utf8 => utf8.clone(),
        },
        modifiers,
        code: Some(KeyCode(event.raw_code)),
    }
}

pub(super) const fn modifiers(modifiers: keyboard::Modifiers) -> Modifiers {
    Modifiers {
        shift: modifiers.shift,
        control: modifiers.ctrl,
        alt: modifiers.alt,
        logo: modifiers.logo,
    }
}

pub(super) const fn pointer_button(code: u32) -> PointerButton {
    match code {
        BTN_LEFT => PointerButton::Left,
        BTN_RIGHT => PointerButton::Right,
        BTN_MIDDLE => PointerButton::Middle,
        _ => PointerButton::Other,
    }
}

/// The names of the layouts in an xkb keymap, in group order.
pub(super) fn layout_names(keymap: &str) -> Vec<String> {
    let context = xkbcommon::xkb::Context::new(xkbcommon::xkb::CONTEXT_NO_FLAGS);
    let Some(keymap) = xkbcommon::xkb::Keymap::new_from_string(
        &context,
        keymap.to_owned(),
        xkbcommon::xkb::KEYMAP_FORMAT_TEXT_V1,
        xkbcommon::xkb::KEYMAP_COMPILE_NO_FLAGS,
    ) else {
        return Vec::new();
    };
    (0..keymap.num_layouts())
        .map(|layout| keymap.layout_get_name(layout).to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms_map_to_dialog_keys() {
        assert_eq!(key(Keysym::Return), Key::Enter);
        assert_eq!(key(Keysym::Escape), Key::Escape);
        assert_eq!(key(Keysym::a), Key::Character(String::from("a")));
        assert_eq!(key(Keysym::Hyper_L), Key::Other);
    }

    #[test]
    fn releases_type_nothing() {
        let event = keyboard::KeyEvent {
            time: 0,
            raw_code: 30,
            keysym: Keysym::a,
            utf8: Some(String::from("a")),
        };
        assert_eq!(
            key_event(&event, false, false, Modifiers::default()).text,
            None
        );
        assert_eq!(
            key_event(&event, true, false, Modifiers::default())
                .text
                .as_deref(),
            Some("a")
        );
    }
}
