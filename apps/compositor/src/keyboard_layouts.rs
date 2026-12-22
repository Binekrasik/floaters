//! Keyboard layouts: the keymap built from the system's XKB configuration, and Super+Space switching.
//!
//! Each `[keyboard]` configuration field that is unset falls back to the system: the `XKB_DEFAULT_*`
//! environment variables, then systemd-localed's `/etc/vconsole.conf`, then its
//! `/etc/X11/xorg.conf.d/00-keyboard.conf`. The layouts and variants come from one source together.
//!
//! Super+Space opens a session on the layouts in most-recently-used order with the next one
//! selected. Further Space presses move the selection, Shift+Space backwards, and releasing Super
//! makes the selection active, so a quick Super+Space toggles between the two latest layouts.
//! Escape cancels. The shell draws the session from the snapshot; the compositor owns its input.
use crate::{config::schema::Keyboard, protocol::State};
use smithay::input::keyboard::{Layout, XkbConfig};
use std::sync::PoisonError;

/// systemd-localed's console configuration, which also carries its X11 keyboard settings.
const VCONSOLE: &str = "/etc/vconsole.conf";
/// systemd-localed's X11 keyboard configuration, written alongside or instead of [`VCONSOLE`].
const XORG_KEYBOARD: &str = "/etc/X11/xorg.conf.d/00-keyboard.conf";
/// Largest system configuration file read; both are a few hundred bytes in practice.
const MAX_SYSTEM_FILE: u64 = 16_384;
/// The evdev code of the space bar, matched independently of the active layout.
const KEY_SPACE: u32 = 57;

/// XKB names one system source provides; empty strings are absent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SystemNames {
    layout: String,
    variant: String,
    model: String,
    options: String,
}

/// The system's keyboard configuration, with fields it doesn't set left `None`.
///
/// A configuration the installed XKB data rejects is logged and ignored.
pub(crate) fn system_keyboard() -> Keyboard {
    let environment = SystemNames {
        layout: std::env::var("XKB_DEFAULT_LAYOUT").unwrap_or_default(),
        variant: std::env::var("XKB_DEFAULT_VARIANT").unwrap_or_default(),
        model: std::env::var("XKB_DEFAULT_MODEL").unwrap_or_default(),
        options: std::env::var("XKB_DEFAULT_OPTIONS").unwrap_or_default(),
    };
    let vconsole =
        read_system_file(VCONSOLE).map_or_else(SystemNames::default, |text| vconsole(&text));
    let xorg =
        read_system_file(XORG_KEYBOARD).map_or_else(SystemNames::default, |text| xorg(&text));
    let keyboard = merge(&[environment, vconsole, xorg]);
    match crate::config::schema::validate_keyboard(&keyboard) {
        Ok(()) => keyboard,
        Err(diagnostic) => {
            tracing::warn!(
                ?keyboard,
                message = diagnostic.message,
                "ignore the system keyboard configuration"
            );
            Keyboard::default()
        }
    }
}

fn read_system_file(path: &str) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_SYSTEM_FILE)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// Takes each field from the first source that sets it; layouts bring their variants along.
fn merge(sources: &[SystemNames]) -> Keyboard {
    let first = |field: fn(&SystemNames) -> &str| {
        sources
            .iter()
            .map(field)
            .find(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let layouts = sources
        .iter()
        .find(|source| !source.layout.is_empty())
        .map(|source| {
            let mut variants = source.variant.split(',');
            let mut layouts = Vec::new();
            for layout in source.layout.split(',') {
                let variant = variants.next().unwrap_or("").trim();
                let layout = layout.trim();
                if layout.is_empty() {
                    continue;
                }
                if layouts.len() == crate::config::schema::MAX_KEYBOARD_LAYOUTS {
                    tracing::warn!(
                        layouts = source.layout,
                        "the system lists more keyboard layouts than a keymap holds; using the first four"
                    );
                    break;
                }
                layouts.push(if variant.is_empty() {
                    layout.to_owned()
                } else {
                    format!("{layout}({variant})")
                });
            }
            layouts
        })
        .filter(|layouts| !layouts.is_empty());
    Keyboard {
        layouts,
        model: first(|source| &source.model),
        options: first(|source| &source.options),
    }
}

/// Parses the `XKB*` assignments of a shell-style `vconsole.conf`.
fn vconsole(text: &str) -> SystemNames {
    let mut names = SystemNames::default();
    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|value| value.strip_suffix('\''))
            })
            .unwrap_or(value)
            .to_owned();
        match key.trim() {
            "XKBLAYOUT" => names.layout = value,
            "XKBVARIANT" => names.variant = value,
            "XKBMODEL" => names.model = value,
            "XKBOPTIONS" => names.options = value,
            _ => {}
        }
    }
    names
}

/// Parses the `Option "Xkb…" "value"` lines of an X.Org `InputClass` section.
fn xorg(text: &str) -> SystemNames {
    let mut names = SystemNames::default();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("Option") else {
            continue;
        };
        let mut quoted = rest.split('"').skip(1).step_by(2);
        let (Some(key), Some(value)) = (quoted.next(), quoted.next()) else {
            continue;
        };
        let value = value.to_owned();
        match key.to_ascii_lowercase().as_str() {
            "xkblayout" => names.layout = value,
            "xkbvariant" => names.variant = value,
            "xkbmodel" => names.model = value,
            "xkboptions" => names.options = value,
            _ => {}
        }
    }
    names
}

/// The keymap's layouts and the Super+Space session.
#[derive(Debug, Default)]
pub(crate) struct Layouts {
    /// The names the keymap was built from, once one was applied.
    applied: Option<Keyboard>,
    entries: Vec<floaters_ipc::KeyboardLayout>,
    /// Layout indices from the most to the least recently used.
    recent: Vec<u32>,
    session: Option<Session>,
}

#[derive(Debug)]
struct Session {
    order: Vec<u32>,
    /// Position of the selection in `order`.
    selected: usize,
    output: Option<u32>,
}

impl Layouts {
    pub(crate) fn is_open(&self) -> bool {
        self.session.is_some()
    }

    /// Whether Super+Space has more than one layout to switch between.
    pub(crate) fn switchable(&self) -> bool {
        self.entries.len() > 1
    }

    pub(crate) fn snapshot(&self, active: u32) -> floaters_ipc::KeyboardLayouts {
        floaters_ipc::KeyboardLayouts {
            layouts: self.entries.clone(),
            active,
            switcher: self.session.as_ref().and_then(|session| {
                Some(floaters_ipc::LayoutSwitcher {
                    output: session.output,
                    order: session.order.clone(),
                    selected: *session.order.get(session.selected)?,
                })
            }),
        }
    }

    /// Moves `layout` to the front of the recently used order.
    fn touch(&mut self, layout: u32) {
        self.recent.retain(|index| *index != layout);
        self.recent.insert(0, layout);
    }
}

/// A key the open layout switcher consumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwitcherKey {
    Step { backwards: bool },
    Accept,
    Cancel,
    Ignore,
}

impl SwitcherKey {
    /// What `evdev_key` does while Super+Space is open or opening, or `None` to leave it alone.
    pub(crate) fn classify(
        modifiers: &smithay::input::keyboard::ModifiersState,
        evdev_key: u32,
        symbol: u32,
        open: bool,
    ) -> Option<Self> {
        use smithay::input::keyboard::keysyms;
        if evdev_key == KEY_SPACE && modifiers.logo && !modifiers.ctrl && !modifiers.alt {
            return Some(Self::Step {
                backwards: modifiers.shift,
            });
        }
        if !open {
            return None;
        }
        Some(match symbol {
            keysyms::KEY_Escape => Self::Cancel,
            keysyms::KEY_Return | keysyms::KEY_KP_Enter => Self::Accept,
            _ => Self::Ignore,
        })
    }
}

impl State {
    /// The layout xkb reports active, which XKB group-switching options can also change.
    fn active_layout(&self) -> u32 {
        self.seat.get_keyboard().map_or(0, |keyboard| {
            keyboard.modifier_state().serialized.layout_effective
        })
    }

    pub(crate) fn keyboard_layouts_snapshot(&self) -> floaters_ipc::KeyboardLayouts {
        self.keyboard_layouts.snapshot(self.active_layout())
    }

    /// Rebuilds the keymap from `keyboard` unless it is already in use.
    ///
    /// A keymap that fails to compile keeps the previous one. A new keymap starts on its first
    /// layout, in keymap order.
    pub(crate) fn apply_keyboard(&mut self, keyboard: &Keyboard) {
        if self.keyboard_layouts.applied.as_ref() == Some(keyboard) {
            return;
        }
        let Some(handle) = self.seat.get_keyboard() else {
            return;
        };
        self.finish_keyboard_layout(false);
        let names = keyboard.layout_names();
        let layout = names
            .iter()
            .map(|(layout, _)| *layout)
            .collect::<Vec<_>>()
            .join(",");
        let variant = names
            .iter()
            .map(|(_, variant)| *variant)
            .collect::<Vec<_>>()
            .join(",");
        let config = XkbConfig {
            rules: "",
            model: keyboard.model.as_deref().unwrap_or(""),
            layout: &layout,
            variant: &variant,
            options: keyboard.options.clone(),
        };
        if let Err(error) = handle.set_xkb_config(self, config) {
            tracing::warn!(?keyboard, ?error, "keep the previous keymap");
            return;
        }
        let descriptions = handle.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap_or_else(PoisonError::into_inner);
            xkb.layouts()
                .map(|layout| xkb.layout_name(layout).to_owned())
                .collect::<Vec<_>>()
        });
        let entries = descriptions
            .into_iter()
            .enumerate()
            .map(|(index, name)| {
                let (layout, variant) = names.get(index).copied().unwrap_or_default();
                floaters_ipc::KeyboardLayout {
                    layout: layout.to_owned(),
                    variant: variant.to_owned(),
                    name,
                }
            })
            .collect::<Vec<_>>();
        tracing::info!(
            layouts = ?entries.iter().map(|entry| &entry.name).collect::<Vec<_>>(),
            "keymap built"
        );
        self.keyboard_layouts.recent =
            (0..u32::try_from(entries.len()).unwrap_or(u32::MAX)).collect();
        self.keyboard_layouts.entries = entries;
        self.keyboard_layouts.applied = Some(keyboard.clone());
        self.mark_ipc_dirty();
    }

    /// Handles a key the layout switcher consumes.
    pub(crate) fn keyboard_layout_key(&mut self, key: SwitcherKey) {
        match key {
            SwitcherKey::Step { backwards } => self.step_keyboard_layout(backwards),
            SwitcherKey::Accept => self.finish_keyboard_layout(true),
            SwitcherKey::Cancel => self.finish_keyboard_layout(false),
            SwitcherKey::Ignore => {}
        }
    }

    /// Opens the session on its first step, then moves the selection one layout.
    fn step_keyboard_layout(&mut self, backwards: bool) {
        if !self.keyboard_layouts.switchable() {
            return;
        }
        if self.keyboard_layouts.session.is_none() {
            let active = self.active_layout();
            self.keyboard_layouts.touch(active);
            self.keyboard_layouts.session = Some(Session {
                order: self.keyboard_layouts.recent.clone(),
                selected: 0,
                output: self.shortcut_output().map(|id| id.0),
            });
        }
        let Some(session) = &mut self.keyboard_layouts.session else {
            return;
        };
        let count = session.order.len();
        session.selected = if backwards {
            (session.selected + count - 1) % count
        } else {
            (session.selected + 1) % count
        };
        self.mark_ipc_dirty();
    }

    /// Makes `layout` active, as a secure prompt's layout switcher asks. An index past the
    /// keymap's layouts does nothing.
    pub(crate) fn select_keyboard_layout(&mut self, layout: u32) {
        if usize::try_from(layout)
            .map_or(true, |index| index >= self.keyboard_layouts.entries.len())
        {
            return;
        }
        self.finish_keyboard_layout(false);
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.with_xkb_state(self, |mut context| context.set_layout(Layout(layout)));
        }
        self.keyboard_layouts.touch(layout);
        self.mark_ipc_dirty();
    }

    /// Closes the session, making its selection active when `accept` is true.
    pub(crate) fn finish_keyboard_layout(&mut self, accept: bool) {
        let Some(session) = self.keyboard_layouts.session.take() else {
            return;
        };
        self.mark_ipc_dirty();
        let Some(&layout) = session.order.get(session.selected) else {
            return;
        };
        if !accept {
            return;
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.with_xkb_state(self, |mut context| context.set_layout(Layout(layout)));
        }
        self.keyboard_layouts.touch(layout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::{
        backend::input::KeyState,
        reexports::{calloop::EventLoop, wayland_server::Display},
    };

    const KEY_LEFTMETA: u32 = 125;
    const KEY_LEFTSHIFT: u32 = 42;
    const KEY_ESC: u32 = 1;

    fn press(state: &mut State, code: u32) {
        state.keyboard_input((code + 8).into(), KeyState::Pressed, 0);
    }
    fn release(state: &mut State, code: u32) {
        state.keyboard_input((code + 8).into(), KeyState::Released, 0);
    }
    fn tap(state: &mut State, code: u32) {
        press(state, code);
        release(state, code);
    }
    fn keyboard(layouts: &[&str]) -> Keyboard {
        Keyboard {
            layouts: Some(layouts.iter().map(|layout| (*layout).to_owned()).collect()),
            model: None,
            options: None,
        }
    }

    #[test]
    fn localed_files_and_the_environment_merge_field_by_field() {
        let console = vconsole(
            "# comment\nKEYMAP=cz\nXKBLAYOUT=\"us,cz\"\nXKBVARIANT=',qwerty'\nXKBOPTIONS=terminate:ctrl_alt_bksp\n",
        );
        assert_eq!(console.layout, "us,cz");
        assert_eq!(console.variant, ",qwerty");
        let x11 = xorg(
            "Section \"InputClass\"\n  Identifier \"system-keyboard\"\n  Option \"XkbLayout\" \"de\"\n  Option \"XkbModel\" \"pc105\"\nEndSection\n",
        );
        assert_eq!(x11.layout, "de");
        assert_eq!(x11.model, "pc105");
        let environment = SystemNames {
            options: "ctrl:nocaps".into(),
            ..SystemNames::default()
        };
        assert_eq!(
            merge(&[environment, console, x11]),
            Keyboard {
                layouts: Some(vec!["us".into(), "cz(qwerty)".into()]),
                model: Some("pc105".into()),
                options: Some("ctrl:nocaps".into()),
            }
        );
        assert_eq!(merge(&[]), Keyboard::default());
    }

    #[test]
    fn super_space_steps_through_recent_layouts_and_super_release_commits() -> anyhow::Result<()> {
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        state.apply_keyboard(&keyboard(&["us", "cz", "de"]));
        assert_eq!(state.keyboard_layouts_snapshot().layouts.len(), 3);
        assert_eq!(state.active_layout(), 0);

        // A quick Super+Space selects the next layout and commits on release.
        press(&mut state, KEY_LEFTMETA);
        tap(&mut state, KEY_SPACE);
        let switcher = state
            .keyboard_layouts_snapshot()
            .switcher
            .expect("open session");
        assert_eq!((switcher.order, switcher.selected), (vec![0, 1, 2], 1));
        assert_eq!(
            state.active_layout(),
            0,
            "the layout changes only on release"
        );
        release(&mut state, KEY_LEFTMETA);
        assert_eq!(state.keyboard_layouts_snapshot().switcher, None);
        assert_eq!(state.active_layout(), 1);

        // The next quick toggle returns to the previous layout.
        press(&mut state, KEY_LEFTMETA);
        tap(&mut state, KEY_SPACE);
        let switcher = state
            .keyboard_layouts_snapshot()
            .switcher
            .expect("open session");
        assert_eq!((switcher.order, switcher.selected), (vec![1, 0, 2], 0));
        release(&mut state, KEY_LEFTMETA);
        assert_eq!(state.active_layout(), 0);

        // Holding Super steps further and wraps, and Shift+Space goes back across the start.
        press(&mut state, KEY_LEFTMETA);
        tap(&mut state, KEY_SPACE);
        tap(&mut state, KEY_SPACE);
        tap(&mut state, KEY_SPACE);
        let switcher = state
            .keyboard_layouts_snapshot()
            .switcher
            .expect("open session");
        assert_eq!(switcher.selected, 0);
        press(&mut state, KEY_LEFTSHIFT);
        tap(&mut state, KEY_SPACE);
        release(&mut state, KEY_LEFTSHIFT);
        let switcher = state
            .keyboard_layouts_snapshot()
            .switcher
            .expect("open session");
        assert_eq!((switcher.order, switcher.selected), (vec![0, 1, 2], 2));
        release(&mut state, KEY_LEFTMETA);
        assert_eq!(state.active_layout(), 2);

        // Escape cancels, and the session's keys never reach clients as held keys.
        press(&mut state, KEY_LEFTMETA);
        tap(&mut state, KEY_SPACE);
        tap(&mut state, KEY_ESC);
        assert_eq!(state.keyboard_layouts_snapshot().switcher, None);
        release(&mut state, KEY_LEFTMETA);
        assert_eq!(state.active_layout(), 2);
        assert!(state.shortcut_keys.is_empty());
        Ok(())
    }

    #[test]
    fn one_layout_leaves_super_space_to_clients_and_losing_input_cancels() -> anyhow::Result<()> {
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        state.apply_keyboard(&keyboard(&["us"]));
        press(&mut state, KEY_LEFTMETA);
        press(&mut state, KEY_SPACE);
        assert_eq!(state.keyboard_layouts_snapshot().switcher, None);
        assert!(state.shortcut_keys.is_empty(), "the key is forwarded");
        release(&mut state, KEY_SPACE);
        release(&mut state, KEY_LEFTMETA);

        state.apply_keyboard(&keyboard(&["us", "cz"]));
        press(&mut state, KEY_LEFTMETA);
        tap(&mut state, KEY_SPACE);
        state.release_keyboard_input();
        assert_eq!(state.keyboard_layouts_snapshot().switcher, None);
        assert_eq!(state.active_layout(), 0);
        Ok(())
    }

    #[test]
    fn a_rejected_keymap_keeps_the_previous_layouts() -> anyhow::Result<()> {
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        state.apply_keyboard(&keyboard(&["us", "cz"]));
        state.apply_keyboard(&keyboard(&["us", "no-such-layout"]));
        let layouts = state.keyboard_layouts_snapshot().layouts;
        assert_eq!(
            layouts
                .iter()
                .map(|entry| entry.layout.as_str())
                .collect::<Vec<_>>(),
            ["us", "cz"]
        );
        Ok(())
    }
}
