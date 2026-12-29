//! User actions share policy, whether requested by a shortcut, decoration, or shell.
use crate::{
    session::{brightness::Adjustment, media},
    state::State,
};
use floaters_core::{Placement, Snap, WindowId};
use smithay::{
    input::keyboard::{ModifiersState, keysyms},
    utils::{Logical, Point},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Exit,
    SwitchVt(u8),
    Close,
    Minimize,
    Maximize,
    Restore,
    Fullscreen,
    Snap(Snap),
    Cycle(bool),
    /// Switches to the workspace this many places to the right, creating one past an end.
    Workspace(i32),
    /// Opens or closes the workspace overview.
    Overview,
    ShowDesktop,
    /// Toggles keeping the window above windows that are not kept on top.
    AlwaysOnTop,
    /// A shortcut handed to the shell; not taken while no taskbar is mapped.
    Shell(floaters_ipc::ShellShortcut),
    /// Starts a rectangle screenshot.
    Screenshot,
    /// Locks the session and starts the lock screen.
    Lock,
    /// Controls a media player.
    Media(media::Command),
    /// Changes the light of the screen or the keyboard.
    Brightness(Adjustment),
}

impl Action {
    /// Whether the action runs again and again while its key is held.
    pub(crate) fn repeats(self) -> bool {
        use floaters_ipc::ShellShortcut::{VolumeDown, VolumeUp};
        match self {
            Self::Shell(shortcut) => matches!(shortcut, VolumeUp | VolumeDown),
            Self::Brightness(adjustment) => adjustment != Adjustment::KeyboardToggle,
            _ => false,
        }
    }
}

/// The shell's Super+digit shortcut for an evdev key, which stays layout-independent.
pub(crate) fn digit_shortcut(modifiers: &ModifiersState, evdev_key: u32) -> Option<Action> {
    if !modifiers.logo || modifiers.ctrl || modifiers.alt || modifiers.shift {
        return None;
    }
    // KEY_1 through KEY_9 are the evdev codes 2 through 10.
    let index = evdev_key.checked_sub(2).filter(|index| *index < 9)?;
    Some(Action::Shell(floaters_ipc::ShellShortcut::ActivateApp {
        index: u8::try_from(index).ok()?,
    }))
}

/// The volume, media or brightness action of a key, with any modifiers held.
///
/// Headphone buttons and wheels send the same keys as a keyboard. Keys are told apart by their
/// evdev code, which doesn't depend on the layout.
pub(crate) fn media_shortcut(evdev_key: u32, symbol: u32) -> Option<Action> {
    use floaters_ipc::ShellShortcut::{MicrophoneMute, VolumeDown, VolumeMute, VolumeUp};
    // Names and values from linux/input-event-codes.h.
    const KEY_MUTE: u32 = 113;
    const KEY_VOLUMEDOWN: u32 = 114;
    const KEY_VOLUMEUP: u32 = 115;
    const KEY_NEXTSONG: u32 = 163;
    const KEY_PLAYPAUSE: u32 = 164;
    const KEY_PREVIOUSSONG: u32 = 165;
    const KEY_STOPCD: u32 = 166;
    const KEY_PLAYCD: u32 = 200;
    const KEY_PAUSECD: u32 = 201;
    const KEY_PLAY: u32 = 207;
    const KEY_BRIGHTNESSDOWN: u32 = 224;
    const KEY_BRIGHTNESSUP: u32 = 225;
    const KEY_KBDILLUMTOGGLE: u32 = 228;
    const KEY_KBDILLUMDOWN: u32 = 229;
    const KEY_KBDILLUMUP: u32 = 230;
    const KEY_MICMUTE: u32 = 248;
    Some(match evdev_key {
        KEY_MUTE => Action::Shell(VolumeMute),
        KEY_VOLUMEDOWN => Action::Shell(VolumeDown),
        KEY_VOLUMEUP => Action::Shell(VolumeUp),
        KEY_MICMUTE => Action::Shell(MicrophoneMute),
        KEY_PLAYPAUSE | KEY_PLAYCD | KEY_PLAY => Action::Media(media::Command::PlayPause),
        KEY_PAUSECD => Action::Media(media::Command::Pause),
        KEY_STOPCD => Action::Media(media::Command::Stop),
        KEY_NEXTSONG => Action::Media(media::Command::Next),
        KEY_PREVIOUSSONG => Action::Media(media::Command::Previous),
        KEY_BRIGHTNESSDOWN => Action::Brightness(Adjustment::ScreenDown),
        KEY_BRIGHTNESSUP => Action::Brightness(Adjustment::ScreenUp),
        KEY_KBDILLUMTOGGLE => Action::Brightness(Adjustment::KeyboardToggle),
        KEY_KBDILLUMDOWN => Action::Brightness(Adjustment::KeyboardDown),
        KEY_KBDILLUMUP => Action::Brightness(Adjustment::KeyboardUp),
        // Many laptops send F20 for it, which XKB translates.
        _ if symbol == keysyms::KEY_XF86AudioMicMute => Action::Shell(MicrophoneMute),
        _ => return None,
    })
}

/// Publishes `shortcut` for the shell on the output it applies to, bounded to the newest
/// [`floaters_ipc::MAX_RECENT_SHORTCUTS`] events.
fn publish_shell_shortcut(state: &mut State, shortcut: floaters_ipc::ShellShortcut) {
    let output = state.shortcut_output().map(|id| id.0);
    publish_shell_event(state, output, shortcut);
}

fn publish_shell_event(
    state: &mut State,
    output: Option<u32>,
    shortcut: floaters_ipc::ShellShortcut,
) {
    let sequence = state.next_shortcut_sequence;
    state.next_shortcut_sequence = state.next_shortcut_sequence.saturating_add(1);
    state
        .shell_shortcuts
        .push_back(floaters_ipc::ShortcutEvent {
            sequence,
            output,
            shortcut,
        });
    if state.shell_shortcuts.len() > floaters_ipc::MAX_RECENT_SHORTCUTS {
        state.shell_shortcuts.pop_front();
    }
    state.mark_ipc_dirty();
}

impl State {
    /// The output under the pointer.
    pub(crate) fn pointer_output(&self) -> Option<floaters_core::OutputId> {
        self.output_at(self.pointer_location).map(|(id, _)| id)
    }

    /// The output Start, the taskbar shortcuts and keyboard-opened overlays act on: the one
    /// under the pointer, or the focused window's when the pointer is on none.
    pub(crate) fn shortcut_output(&self) -> Option<floaters_core::OutputId> {
        self.pointer_output().or_else(|| {
            self.policy
                .focused()
                .and_then(|id| self.policy.window(id))
                .map(floaters_core::Window::output)
        })
    }

    /// Whether something here can carry out the `action` of a media key. Applications get the key
    /// otherwise.
    pub(crate) fn takes_media_key(&self, action: Action) -> bool {
        match action {
            Action::Shell(_) => self.taskbar_mapped(),
            Action::Media(_) => self.media.is_some(),
            Action::Brightness(_) => self.logind.is_some(),
            _ => false,
        }
    }

    /// Tells the shell that a volume key it got was let go of.
    pub(crate) fn publish_volume_release(&mut self) {
        publish_shell_shortcut(self, floaters_ipc::ShellShortcut::VolumeReleased);
    }

    pub(crate) fn publish_super_tap(&mut self) {
        publish_shell_shortcut(self, floaters_ipc::ShellShortcut::Start);
    }

    /// Asks the shell to open `id`'s window menu at desktop point `at`. A point outside every
    /// output asks for nothing.
    pub(crate) fn publish_window_menu(&mut self, id: WindowId, at: Point<f64, Logical>) {
        let Some(window) = self.windows.get(&id).map(|window| window.external_id) else {
            return;
        };
        let Some((output, area)) = self
            .output_areas()
            .into_iter()
            .find(|(_, area)| area.contains(at.x, at.y))
        else {
            return;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a point inside the output is within its i32 extent"
        )]
        let (x, y) = (
            (at.x - f64::from(area.x())).floor() as i32,
            (at.y - f64::from(area.y())).floor() as i32,
        );
        publish_shell_event(
            self,
            Some(output.0),
            floaters_ipc::ShellShortcut::WindowMenu { window, x, y },
        );
    }
}

/// Whether the keys are Ctrl+Alt+Shift+Backspace, which reverts a display trial or resets the
/// settings. Layouts with the `terminate` option report the key as `Terminate_Server`.
pub(crate) fn is_recovery_shortcut(modifiers: &ModifiersState, symbol: u32) -> bool {
    modifiers.ctrl
        && modifiers.alt
        && modifiers.shift
        && matches!(
            symbol,
            keysyms::KEY_BackSpace | keysyms::KEY_Terminate_Server
        )
}

pub(crate) fn shortcut(modifiers: &ModifiersState, symbol: u32) -> Option<Action> {
    if modifiers.ctrl && modifiers.alt {
        let first = match symbol {
            keysyms::KEY_F1..=keysyms::KEY_F12 => Some(keysyms::KEY_F1),
            keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12 => {
                Some(keysyms::KEY_XF86Switch_VT_1)
            }
            _ => None,
        };
        if let Some(first) = first {
            return Some(Action::SwitchVt(
                u8::try_from(symbol - first + 1).expect("VT key range is 1 through 12"),
            ));
        }
    }
    if modifiers.ctrl
        && modifiers.alt
        && matches!(symbol, keysyms::KEY_Delete | keysyms::KEY_Escape)
    {
        return Some(Action::Exit);
    }
    if modifiers.alt && symbol == keysyms::KEY_F11 {
        return Some(Action::Fullscreen);
    }
    if modifiers.alt && symbol == keysyms::KEY_F4 {
        return Some(Action::Close);
    }
    if modifiers.alt && matches!(symbol, keysyms::KEY_Tab | keysyms::KEY_ISO_Left_Tab) {
        return Some(Action::Cycle(modifiers.shift));
    }
    if modifiers.logo {
        // Alt may be down: the shortcut also works while Alt+Tab shows.
        if modifiers.shift && !modifiers.ctrl && matches!(symbol, keysyms::KEY_s | keysyms::KEY_S) {
            return Some(Action::Screenshot);
        }
        if modifiers.ctrl || modifiers.shift {
            match symbol {
                keysyms::KEY_Left => return Some(Action::Workspace(-1)),
                keysyms::KEY_Right => return Some(Action::Workspace(1)),
                keysyms::KEY_Tab | keysyms::KEY_ISO_Left_Tab if !modifiers.ctrl => {
                    return Some(Action::Overview);
                }
                _ => {}
            }
        }
        if modifiers.ctrl {
            return None;
        }
        if !modifiers.shift && !modifiers.alt && matches!(symbol, keysyms::KEY_l | keysyms::KEY_L) {
            return Some(Action::Lock);
        }
        return match symbol {
            keysyms::KEY_Left => Some(Action::Snap(Snap::Left)),
            keysyms::KEY_Right => Some(Action::Snap(Snap::Right)),
            keysyms::KEY_Up => Some(Action::Maximize),
            keysyms::KEY_Down => Some(Action::Restore),
            keysyms::KEY_d | keysyms::KEY_D => Some(Action::ShowDesktop),
            keysyms::KEY_t | keysyms::KEY_T => {
                Some(Action::Shell(floaters_ipc::ShellShortcut::Taskbar))
            }
            _ => None,
        };
    }
    None
}
impl State {
    /// Applies `action`. A locked session only takes [`Action::SwitchVt`] and [`Action::Lock`].
    pub(crate) fn apply_action(&mut self, action: Action, target: Option<WindowId>) {
        if self.is_locked() && !matches!(action, Action::SwitchVt(_) | Action::Lock) {
            return;
        }
        match action {
            Action::Lock => {
                self.lock_and_start_locker();
                return;
            }
            Action::Exit => {
                self.request_exit(std::time::Instant::now());
                return;
            }
            Action::SwitchVt(vt) => {
                use smithay::backend::session::Session;
                if let Some(session) = &mut self.native_session
                    && let Err(error) = session.change_vt(i32::from(vt))
                {
                    tracing::warn!(vt, ?error, "switch virtual terminal");
                }
                return;
            }
            Action::Shell(shortcut) => {
                publish_shell_shortcut(self, shortcut);
                return;
            }
            Action::Media(command) => {
                if let Some(media) = &self.media {
                    media.send(command);
                }
                return;
            }
            Action::Brightness(adjustment) => {
                if let Some(logind) = &self.logind {
                    logind.adjust_brightness(adjustment);
                }
                return;
            }
            Action::Screenshot => {
                self.start_screenshot();
                return;
            }
            Action::Cycle(backwards) => {
                self.cycle_switcher(backwards);
                if !self
                    .seat
                    .get_keyboard()
                    .is_some_and(|keyboard| keyboard.modifier_state().alt)
                {
                    self.finish_switcher(true);
                }
                // A cycle without Alt held closes at once and never shows the overlay.
                if self.switcher.is_open() {
                    self.ensure_switcher_shell();
                }
                return;
            }
            Action::Workspace(steps) => {
                self.finish_switcher(false);
                if self.policy.step_workspace(steps) {
                    self.configure_windows();
                }
                return;
            }
            Action::Overview => {
                self.finish_switcher(false);
                self.toggle_overview();
                return;
            }
            Action::ShowDesktop => {
                self.show_desktop.toggle(&mut self.policy);
                self.configure_windows();
                return;
            }
            _ => {}
        }
        self.apply_window_action(action, target);
    }

    fn apply_window_action(&mut self, action: Action, target: Option<WindowId>) {
        let Some(id) = target.or(self.policy.focused()) else {
            return;
        };
        let result = match action {
            Action::Close => {
                if let Some(window) = self.windows.get(&id) {
                    window.surface.send_close();
                }
                return;
            }
            Action::Minimize => self.policy.minimize(id),
            Action::Maximize => {
                if self
                    .policy
                    .window(id)
                    .is_some_and(|window| window.placement() == Placement::Maximized)
                {
                    self.policy.restore(id)
                } else {
                    self.policy.maximize(id)
                }
            }
            Action::Restore => {
                if self
                    .policy
                    .window(id)
                    .is_some_and(|window| window.placement() == Placement::Floating)
                {
                    self.policy.minimize(id)
                } else {
                    self.policy.restore(id)
                }
            }
            Action::Fullscreen => {
                let fullscreen = self
                    .policy
                    .window(id)
                    .is_some_and(|window| window.placement() == Placement::Fullscreen);
                self.policy.set_fullscreen(id, !fullscreen)
            }
            Action::Snap(snap) => self.policy.snap(id, snap),
            Action::AlwaysOnTop => {
                let on = self
                    .policy
                    .window(id)
                    .is_some_and(floaters_core::Window::always_on_top);
                self.policy.set_always_on_top(id, !on)
            }
            Action::Exit
            | Action::SwitchVt(_)
            | Action::Cycle(_)
            | Action::Workspace(_)
            | Action::Overview
            | Action::ShowDesktop
            | Action::Shell(_)
            | Action::Screenshot
            | Action::Lock
            | Action::Media(_)
            | Action::Brightness(_) => return,
        };
        if let Err(error) = result {
            tracing::debug!(?error, "window action rejected");
        }
        self.configure_windows();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn media_keys_are_found_by_their_xkb_codes() {
        use floaters_ipc::ShellShortcut::{MicrophoneMute, VolumeDown, VolumeMute, VolumeUp};
        for (keycode, repeats, action) in [
            (121, false, Action::Shell(VolumeMute)),
            (122, true, Action::Shell(VolumeDown)),
            (123, true, Action::Shell(VolumeUp)),
            (256, false, Action::Shell(MicrophoneMute)),
            (171, false, Action::Media(media::Command::Next)),
            (172, false, Action::Media(media::Command::PlayPause)),
            (173, false, Action::Media(media::Command::Previous)),
            (174, false, Action::Media(media::Command::Stop)),
            (208, false, Action::Media(media::Command::PlayPause)),
            (209, false, Action::Media(media::Command::Pause)),
            (232, true, Action::Brightness(Adjustment::ScreenDown)),
            (233, true, Action::Brightness(Adjustment::ScreenUp)),
            (236, false, Action::Brightness(Adjustment::KeyboardToggle)),
            (237, true, Action::Brightness(Adjustment::KeyboardDown)),
            (238, true, Action::Brightness(Adjustment::KeyboardUp)),
        ] {
            assert_eq!(media_shortcut(keycode - 8, 0), Some(action), "{keycode}");
            assert_eq!(action.repeats(), repeats, "{keycode}");
        }
        assert_eq!(
            media_shortcut(190, keysyms::KEY_XF86AudioMicMute),
            Some(Action::Shell(MicrophoneMute))
        );
        assert_eq!(media_shortcut(190, keysyms::KEY_F20), None);
        assert!(!Action::Close.repeats());
    }
    #[test]
    fn digit_shortcuts_need_super_alone_and_cover_one_through_nine() {
        let logo = ModifiersState {
            logo: true,
            ..ModifiersState::default()
        };
        for (evdev, index) in (2u32..=10).zip(0u8..) {
            assert_eq!(
                digit_shortcut(&logo, evdev),
                Some(Action::Shell(floaters_ipc::ShellShortcut::ActivateApp {
                    index
                }))
            );
        }
        // KEY_ESC is below KEY_1 and KEY_0 is above KEY_9.
        assert_eq!(digit_shortcut(&logo, 1), None);
        assert_eq!(digit_shortcut(&logo, 11), None);
        let with_shift = ModifiersState {
            shift: true,
            ..logo
        };
        assert_eq!(digit_shortcut(&with_shift, 2), None);
        assert_eq!(digit_shortcut(&ModifiersState::default(), 2), None);
    }
    #[test]
    fn virtual_terminal_shortcuts_accept_function_keys_and_xkb_vt_symbols() {
        for first in [keysyms::KEY_F1, keysyms::KEY_XF86Switch_VT_1] {
            for vt in 1u8..=12 {
                let symbol = first + u32::from(vt) - 1;
                let modifiers = ModifiersState {
                    ctrl: true,
                    alt: true,
                    ..ModifiersState::default()
                };
                assert_eq!(shortcut(&modifiers, symbol), Some(Action::SwitchVt(vt)));
                assert!(!matches!(
                    shortcut(
                        &ModifiersState {
                            alt: false,
                            ..modifiers
                        },
                        symbol
                    ),
                    Some(Action::SwitchVt(_))
                ));
                assert!(!matches!(
                    shortcut(
                        &ModifiersState {
                            ctrl: false,
                            ..modifiers
                        },
                        symbol
                    ),
                    Some(Action::SwitchVt(_))
                ));
            }
        }
    }
    #[test]
    fn super_shift_moves_between_workspaces_and_opens_the_overview() {
        let held = |ctrl, shift| ModifiersState {
            logo: true,
            ctrl,
            shift,
            ..ModifiersState::default()
        };
        for modifiers in [held(false, true), held(true, false)] {
            assert_eq!(
                shortcut(&modifiers, keysyms::KEY_Left),
                Some(Action::Workspace(-1))
            );
            assert_eq!(
                shortcut(&modifiers, keysyms::KEY_Right),
                Some(Action::Workspace(1))
            );
        }
        for tab in [keysyms::KEY_Tab, keysyms::KEY_ISO_Left_Tab] {
            assert_eq!(shortcut(&held(false, true), tab), Some(Action::Overview));
            assert_eq!(shortcut(&held(false, false), tab), None);
        }
        assert_eq!(
            shortcut(&held(false, false), keysyms::KEY_Left),
            Some(Action::Snap(Snap::Left))
        );
        assert_eq!(
            shortcut(&held(false, true), keysyms::KEY_Up),
            Some(Action::Maximize)
        );
    }
    #[test]
    fn recovery_needs_shift_with_ctrl_and_alt() {
        let mut modifiers = ModifiersState {
            ctrl: true,
            alt: true,
            ..ModifiersState::default()
        };
        for symbol in [keysyms::KEY_BackSpace, keysyms::KEY_Terminate_Server] {
            modifiers.shift = false;
            assert!(!is_recovery_shortcut(&modifiers, symbol));
            modifiers.shift = true;
            assert!(is_recovery_shortcut(&modifiers, symbol));
        }
        assert!(!is_recovery_shortcut(&modifiers, keysyms::KEY_Delete));
    }
    #[test]
    fn emergency_exit_needs_both_modifiers_and_accepts_delete() {
        let mut modifiers = ModifiersState::default();
        assert_eq!(shortcut(&modifiers, keysyms::KEY_Delete), None);
        modifiers.ctrl = true;
        assert_eq!(shortcut(&modifiers, keysyms::KEY_Delete), None);
        modifiers.alt = true;
        assert_eq!(
            shortcut(&modifiers, keysyms::KEY_Delete),
            Some(Action::Exit)
        );
        assert_eq!(
            shortcut(&modifiers, keysyms::KEY_Escape),
            Some(Action::Exit)
        );
    }
}
