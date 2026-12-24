//! Key bindings, layout keys and key repeat.
use crate::{input::actions::Action, state::State};
use smithay::{
    backend::input::KeyState,
    input::keyboard::FilterResult,
    reexports::calloop::timer::{TimeoutAction, Timer},
    utils::SERIAL_COUNTER,
};
use std::time::Duration;

/// How long a volume key is held before it repeats.
const KEY_REPEAT_DELAY: Duration = Duration::from_millis(400);
/// Time between repeats of a held volume key.
const KEY_REPEAT_INTERVAL: Duration = Duration::from_millis(80);

/// The shortcut for a key. Locking also works on layouts whose L key types another script.
fn key_action(
    modifiers: &smithay::input::keyboard::ModifiersState,
    key: &smithay::input::keyboard::KeysymHandle<'_>,
) -> Option<Action> {
    crate::input::actions::shortcut(modifiers, key.modified_sym().raw()).or_else(|| {
        // Locking takes Super, and translating every other key would delay it for nothing.
        if !modifiers.logo {
            return None;
        }
        key.raw_latin_sym_or_raw_current_sym()
            .and_then(|symbol| crate::input::actions::shortcut(modifiers, symbol.raw()))
            .filter(|action| *action == Action::Lock)
    })
}

impl State {
    /// Handles a key from any backend: runs shortcuts and forwards the rest to clients.
    ///
    /// XKB turns Caps Lock on when its key goes down but off only when it comes back up. A press
    /// that turns it off is therefore followed by its release right away, and the real release is
    /// dropped. Clients and Xwayland run their own XKB state, so they see the same early release.
    #[expect(
        clippy::too_many_lines,
        reason = "the keyboard filter and its shortcut, tap and modal handling share one closure"
    )]
    pub(crate) fn keyboard_input(
        &mut self,
        keycode: smithay::backend::input::Keycode,
        state: KeyState,
        time: u32,
    ) {
        if self.early_releases.remove(&keycode) && state == KeyState::Released {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.record_input_serial(
            serial,
            keyboard.current_focus().and_then(|focus| {
                smithay::wayland::seat::WaylandFocus::wl_surface(&focus)
                    .map(std::borrow::Cow::into_owned)
            }),
        );
        let suppressed = state == KeyState::Released && self.shortcut_keys.remove(&keycode);
        let tapped_super = state == KeyState::Released && self.super_tap == Some(keycode);
        if state == KeyState::Released {
            self.super_tap = None;
        }
        // The lock screen or a secure prompt gets every key; whatever waits beneath gets none.
        let locked = self.is_locked();
        let isolated = locked || self.secure.is_active();
        let modal = !isolated && (self.recovery_prompt.is_some() || self.confirm.is_some());
        let shooting = !isolated && self.screenshot.is_some();
        let mut screenshot_cancel = false;
        let exit_prompt = self.exit_prompt_open();
        let card = self.confirm.is_some() && !exit_prompt;
        let mut wait = false;
        let mut confirm_exit = false;
        let mut card_choice = None;
        let mut configuration_recovery = false;
        let switcher_open = self.switcher.is_open();
        let mut switcher_key = None;
        let overview_open = self.overview.is_open();
        let mut overview_key = None;
        let layouts_open = self.keyboard_layouts.is_open();
        let mut layout_key = None;
        let mut volume_key = false;
        let caps_was_on = keyboard.modifier_state().caps_lock;
        let mut turns_caps_off = false;
        let action = keyboard.input(
            self,
            keycode,
            state,
            serial,
            time,
            |data, modifiers, key| {
                if state == KeyState::Released {
                    return if suppressed {
                        FilterResult::Intercept(None)
                    } else {
                        FilterResult::Forward
                    };
                }
                turns_caps_off = caps_was_on
                    && key.modified_sym().raw() == smithay::input::keyboard::keysyms::KEY_Caps_Lock;
                if isolated {
                    // Only VT and keyboard layout switching work over the lock screen or a
                    // prompt, and locking over a prompt; every other key goes to the lock
                    // screen or the prompt, which holds keyboard focus.
                    let action = key_action(modifiers, &key);
                    if matches!(action, Some(Action::SwitchVt(_))) && data.native_session.is_some()
                        || !locked && action == Some(Action::Lock)
                    {
                        return FilterResult::Intercept(action);
                    }
                    if data.keyboard_layouts.switchable() {
                        layout_key = key.raw_code().raw().checked_sub(8).and_then(|evdev| {
                            crate::input::keyboard_layouts::SwitcherKey::classify(
                                modifiers,
                                evdev,
                                key.modified_sym().raw(),
                                layouts_open,
                            )
                        });
                        if layout_key.is_some() {
                            return FilterResult::Intercept(None);
                        }
                    }
                    data.super_tap = None;
                    return FilterResult::Forward;
                }
                if crate::input::actions::is_recovery_shortcut(modifiers, key.modified_sym().raw())
                {
                    configuration_recovery = true;
                    return FilterResult::Intercept(None);
                }
                // The volume keys work over everything but a secure prompt.
                // XKB keycodes are evdev codes offset by 8.
                let volume = key
                    .raw_code()
                    .raw()
                    .checked_sub(8)
                    .and_then(crate::input::actions::volume_shortcut)
                    .filter(|_| data.taskbar_mapped());
                if volume.is_some() {
                    data.super_tap = None;
                    volume_key = true;
                    return FilterResult::Intercept(volume);
                }
                let action = key_action(modifiers, &key).filter(|action| {
                    !matches!(action, Action::SwitchVt(_)) || data.native_session.is_some()
                });
                let action = action
                    .filter(|action| !matches!(action, Action::Shell(_)) || data.taskbar_mapped())
                    .or_else(|| {
                        data.taskbar_mapped()
                            .then(|| {
                                // XKB keycodes are evdev codes offset by 8.
                                let evdev = key.raw_code().raw().checked_sub(8)?;
                                crate::input::actions::digit_shortcut(modifiers, evdev)
                            })
                            .flatten()
                    });
                // A tap only counts when Super went down alone and nothing else interrupts it.
                data.super_tap = (state == KeyState::Pressed
                    && !modal
                    && !switcher_open
                    && !overview_open
                    && matches!(
                        key.modified_sym().raw(),
                        smithay::input::keyboard::keysyms::KEY_Super_L
                            | smithay::input::keyboard::keysyms::KEY_Super_R
                    )
                    && !(modifiers.ctrl || modifiers.alt || modifiers.shift)
                    && data.super_tap.is_none()
                    && data.shortcut_keys.is_empty())
                .then_some(keycode);
                if modal {
                    if matches!(
                        action,
                        Some(Action::Exit | Action::SwitchVt(_) | Action::Lock)
                    ) {
                        return FilterResult::Intercept(action);
                    }
                    let symbol = key.modified_sym().raw();
                    if card {
                        card_choice = match symbol {
                            smithay::input::keyboard::keysyms::KEY_Escape => {
                                Some(crate::overlays::confirm::Choice::Revert)
                            }
                            smithay::input::keyboard::keysyms::KEY_Return
                            | smithay::input::keyboard::keysyms::KEY_KP_Enter => {
                                Some(crate::overlays::confirm::Choice::Keep)
                            }
                            _ => None,
                        };
                    } else if exit_prompt {
                        wait = symbol == smithay::input::keyboard::keysyms::KEY_Escape;
                        confirm_exit = matches!(
                            symbol,
                            smithay::input::keyboard::keysyms::KEY_Return
                                | smithay::input::keyboard::keysyms::KEY_KP_Enter
                        );
                    } else {
                        wait = matches!(
                            symbol,
                            smithay::input::keyboard::keysyms::KEY_Escape
                                | smithay::input::keyboard::keysyms::KEY_Return
                        );
                    }
                    return FilterResult::Intercept(None);
                }
                if shooting {
                    if matches!(
                        action,
                        Some(Action::Exit | Action::SwitchVt(_) | Action::Lock)
                    ) {
                        return FilterResult::Intercept(action);
                    }
                    screenshot_cancel =
                        key.modified_sym().raw() == smithay::input::keyboard::keysyms::KEY_Escape;
                    return FilterResult::Intercept(None);
                }
                if switcher_open {
                    if matches!(
                        action,
                        Some(
                            Action::Exit
                                | Action::SwitchVt(_)
                                | Action::Lock
                                | Action::Workspace(_)
                                | Action::Overview
                                | Action::Screenshot
                        )
                    ) {
                        return FilterResult::Intercept(action);
                    }
                    switcher_key = Some((key.modified_sym().raw(), modifiers.shift));
                    return FilterResult::Intercept(None);
                }
                if overview_open {
                    if matches!(
                        action,
                        Some(
                            Action::Exit
                                | Action::SwitchVt(_)
                                | Action::Lock
                                | Action::Workspace(_)
                                | Action::Overview
                                | Action::Screenshot
                        )
                    ) {
                        return FilterResult::Intercept(action);
                    }
                    overview_key = Some((key.modified_sym().raw(), modifiers.shift));
                    return FilterResult::Intercept(None);
                }
                if layouts_open || data.keyboard_layouts.switchable() {
                    if layouts_open
                        && matches!(
                            action,
                            Some(Action::Exit | Action::SwitchVt(_) | Action::Lock)
                        )
                    {
                        return FilterResult::Intercept(action);
                    }
                    // XKB keycodes are evdev codes offset by 8.
                    layout_key = key.raw_code().raw().checked_sub(8).and_then(|evdev| {
                        crate::input::keyboard_layouts::SwitcherKey::classify(
                            modifiers,
                            evdev,
                            key.modified_sym().raw(),
                            layouts_open,
                        )
                    });
                    if layout_key.is_some() {
                        return FilterResult::Intercept(None);
                    }
                }
                action.map_or(FilterResult::Forward, |action| {
                    FilterResult::Intercept(Some(action))
                })
            },
        );
        if configuration_recovery {
            self.shortcut_keys.insert(keycode);
            if let Some(config) = &mut self.config {
                config.request_emergency_reset();
            }
        }
        if (modal || shooting) && state == KeyState::Pressed {
            self.shortcut_keys.insert(keycode);
        }
        if screenshot_cancel && state == KeyState::Pressed {
            self.cancel_screenshot();
        }
        if let Some((symbol, shift)) = switcher_key {
            self.shortcut_keys.insert(keycode);
            self.switcher_key(symbol, shift);
        }
        if let Some((symbol, shift)) = overview_key {
            self.shortcut_keys.insert(keycode);
            self.overview_key(symbol, shift);
        }
        if let Some(key) = layout_key {
            self.shortcut_keys.insert(keycode);
            self.keyboard_layout_key(key);
        }
        if wait {
            self.recovery_wait();
        }
        if confirm_exit {
            self.confirm_exit();
        }
        if state == KeyState::Pressed
            && let Some(choice) = card_choice
        {
            self.confirm_choice(choice);
        }
        if state == KeyState::Pressed
            && let Some(Some(action)) = action
        {
            self.shortcut_keys.insert(keycode);
            if volume_key {
                self.repeat_while_held(keycode, action);
            }
            self.apply_action(action, None);
        }
        if !keyboard.modifier_state().alt {
            self.finish_switcher(true);
        }
        if !keyboard.modifier_state().logo {
            self.finish_keyboard_layout(true);
        }
        if tapped_super && self.taskbar_mapped() {
            self.publish_super_tap();
        }
        if turns_caps_off {
            self.keyboard_input(keycode, KeyState::Released, time);
            self.early_releases.insert(keycode);
        }
    }

    /// Runs `action` again and again until `keycode` is released or another volume key takes over.
    fn repeat_while_held(&mut self, keycode: smithay::backend::input::Keycode, action: Action) {
        if let Some(token) = self.key_repeat.take() {
            self.handle.remove(token);
        }
        let timer = Timer::from_duration(KEY_REPEAT_DELAY);
        match self.handle.insert_source(timer, move |_, (), state| {
            if !state.shortcut_keys.contains(&keycode) {
                state.key_repeat = None;
                return TimeoutAction::Drop;
            }
            state.apply_action(action, None);
            TimeoutAction::ToDuration(KEY_REPEAT_INTERVAL)
        }) {
            Ok(token) => self.key_repeat = Some(token),
            Err(error) => {
                tracing::warn!(error = ?error.error, "register volume key repeat timer");
            }
        }
    }

    pub(crate) fn release_keyboard_input(&mut self) {
        self.super_tap = None;
        self.finish_switcher(false);
        self.finish_keyboard_layout(false);
        if let Some(keyboard) = self.seat.get_keyboard() {
            let time = self.clock.now().as_millis();
            for keycode in keyboard.pressed_keys() {
                self.keyboard_input(keycode, KeyState::Released, time);
            }
        }
        self.shortcut_keys.clear();
        self.early_releases.clear();
    }
}
