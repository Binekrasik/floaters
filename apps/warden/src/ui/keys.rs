//! Turns `xkbcommon` key events into `thornyui` ones, and reads layout names from the keymap.
use super::dialog::Layout;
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

/// The layouts of an xkb keymap, in group order, with the short names the layout switcher shows.
pub(super) fn layouts(keymap: &str) -> Vec<Layout> {
    let context = xkbcommon::xkb::Context::new(xkbcommon::xkb::CONTEXT_NO_FLAGS);
    let Some(compiled) = xkbcommon::xkb::Keymap::new_from_string(
        &context,
        keymap.to_owned(),
        xkbcommon::xkb::KEYMAP_FORMAT_TEXT_V1,
        xkbcommon::xkb::KEYMAP_COMPILE_NO_FLAGS,
    ) else {
        return Vec::new();
    };
    let codes = symbol_codes(keymap);
    (0..compiled.num_layouts())
        .map(|index| {
            let name = compiled.layout_get_name(index).to_owned();
            let code = usize::try_from(index)
                .ok()
                .and_then(|index| codes.get(index).cloned())
                .flatten()
                .unwrap_or_else(|| name_code(&name));
            Layout { name, code }
        })
        .collect()
}

/// The layout codes in the `xkb_symbols` name of a keymap built from RMLVO names, by group.
///
/// libxkbcommon writes the name as the symbols include, `pc+us+cz(qwerty):2+inet(evdev)`, or
/// with underscores, `pc_us_cz(qwerty)_2_inet(evdev)`; both give `[Some("US"), Some("CZ")]`.
/// A group the name doesn't mention is `None`.
fn symbol_codes(keymap: &str) -> Vec<Option<String>> {
    let Some(name) = keymap.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("xkb_symbols")?.trim();
        rest.strip_prefix('"')?.split('"').next()
    }) else {
        return Vec::new();
    };
    // Split at +, _ and : outside a variant's parentheses.
    let mut tokens = Vec::new();
    let (mut depth, mut start) = (0_u32, 0);
    for (index, character) in name.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '+' | '_' | ':' if depth == 0 => {
                tokens.push(&name[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    tokens.push(&name[start..]);
    // A number after a symbol file is the group it fills; without one it fills the first.
    let mut files: Vec<(&str, usize)> = Vec::new();
    for token in tokens {
        match (token.parse::<usize>(), files.last_mut()) {
            (Ok(group), Some(last)) => last.1 = group,
            (Ok(_), None) => {}
            (Err(_), _) => files.push((token.split('(').next().unwrap_or(token), 1)),
        }
    }
    let mut codes: Vec<Option<String>> = Vec::new();
    for (layout, group) in files {
        // These add keys or behavior to every layout rather than being one.
        if layout.is_empty() || NOT_LAYOUTS.contains(&layout) || !(1..=4).contains(&group) {
            continue;
        }
        if codes.len() < group {
            codes.resize(group, None);
        }
        if codes[group - 1].is_none() {
            codes[group - 1] = Some(layout.to_uppercase());
        }
    }
    codes
}

/// Symbol files a keymap name mentions that aren't layouts.
const NOT_LAYOUTS: [&str; 22] = [
    "pc",
    "inet",
    "group",
    "compose",
    "level3",
    "level5",
    "altwin",
    "ctrl",
    "capslock",
    "terminate",
    "keypad",
    "kpdl",
    "srvr_ctrl",
    "nbsp",
    "japan",
    "korean",
    "eurosign",
    "rupeesign",
    "shift",
    "lv3",
    "caps",
    "grp",
];

/// A short name from a layout's name, such as `EN` for "English (US)", when the keymap doesn't
/// say.
fn name_code(name: &str) -> String {
    let code: String = name
        .chars()
        .filter(char::is_ascii_alphabetic)
        .take(2)
        .collect::<String>()
        .to_uppercase();
    if code.is_empty() {
        String::from("?")
    } else {
        code
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_take_short_names_from_the_keymap() {
        let context = xkbcommon::xkb::Context::new(xkbcommon::xkb::CONTEXT_NO_FLAGS);
        let Some(keymap) = xkbcommon::xkb::Keymap::new_from_names(
            &context,
            "",
            "pc105",
            "us,cz",
            ",qwerty",
            Some(String::from("grp:alt_shift_toggle")),
            xkbcommon::xkb::KEYMAP_COMPILE_NO_FLAGS,
        ) else {
            // No xkeyboard-config data on this machine.
            return;
        };
        let text = keymap.get_as_string(xkbcommon::xkb::KEYMAP_FORMAT_TEXT_V1);
        let codes: Vec<String> = layouts(&text)
            .into_iter()
            .map(|layout| layout.code)
            .collect();
        assert_eq!(codes, ["US", "CZ"]);
        let us_cz = [Some(String::from("US")), Some(String::from("CZ"))];
        for name in [
            "pc+us+cz(qwerty):2+inet(evdev)",
            "pc_us_cz(qwerty)_2_inet(evdev)",
        ] {
            let keymap = format!("xkb_keymap {{\nxkb_symbols \"{name}\" {{\n");
            assert_eq!(symbol_codes(&keymap), us_cz, "{name}");
        }
        assert_eq!(name_code("English (US)"), "EN");
        assert_eq!(name_code("\u{65e5}\u{672c}\u{8a9e}"), "?");
    }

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
