//! User actions share policy, whether requested by a shortcut, decoration, or shell.
use crate::protocol::State;
use floaters_core::{Placement, Snap, WindowId, WindowManager, WorkspaceId};
use smithay::input::keyboard::{ModifiersState, keysyms};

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
    Workspace(i8),
    ShowDesktop,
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
    if modifiers.alt && symbol == keysyms::KEY_Tab {
        return Some(Action::Cycle(modifiers.shift));
    }
    if modifiers.logo {
        if modifiers.ctrl {
            return match symbol {
                keysyms::KEY_Left => Some(Action::Workspace(-1)),
                keysyms::KEY_Right => Some(Action::Workspace(1)),
                _ => None,
            };
        }
        return match symbol {
            keysyms::KEY_Left => Some(Action::Snap(Snap::Left)),
            keysyms::KEY_Right => Some(Action::Snap(Snap::Right)),
            keysyms::KEY_Up => Some(Action::Maximize),
            keysyms::KEY_Down => Some(Action::Restore),
            keysyms::KEY_d | keysyms::KEY_D => Some(Action::ShowDesktop),
            _ => None,
        };
    }
    None
}
#[derive(Default)]
pub(crate) struct WindowCycle {
    order: Vec<WindowId>,
    workspace: WorkspaceId,
}
impl WindowCycle {
    pub(crate) fn clear(&mut self) {
        self.order.clear();
    }
    fn next(&mut self, policy: &WindowManager, backwards: bool) -> Option<WindowId> {
        if self.workspace != policy.workspace() {
            self.clear();
        }
        self.workspace = policy.workspace();
        self.order.retain(|id| {
            policy.window(*id).is_some_and(|window| {
                window.workspace() == self.workspace
                    && policy.output_bounds(window.output()).is_some()
            })
        });
        if self.order.is_empty() {
            self.order = policy
                .windows()
                .rev()
                .filter(|window| {
                    window.workspace() == self.workspace
                        && policy.output_bounds(window.output()).is_some()
                })
                .map(floaters_core::Window::id)
                .collect();
        }
        let count = self.order.len();
        if count == 0 {
            return None;
        }
        let current = policy
            .focused()
            .and_then(|id| self.order.iter().position(|candidate| *candidate == id));
        let next = match (current, backwards) {
            (Some(index), true) => {
                if index == 0 {
                    count - 1
                } else {
                    index - 1
                }
            }
            (Some(index), false) => (index + 1) % count,
            (None, false) => 0,
            (None, true) => count - 1,
        };
        self.order.get(next).copied()
    }
}
impl State {
    pub(crate) fn apply_action(&mut self, action: Action, target: Option<WindowId>) {
        match action {
            Action::Exit => {
                self.running = false;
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
            Action::Cycle(backwards) => {
                if let Some(id) = self.window_cycle.next(&self.policy, backwards) {
                    self.focus(id);
                }
                if !self
                    .seat
                    .get_keyboard()
                    .is_some_and(|keyboard| keyboard.modifier_state().alt)
                {
                    self.window_cycle.clear();
                }
                return;
            }
            Action::Workspace(direction) => {
                let current = self.policy.workspace().0;
                self.policy.switch_workspace(WorkspaceId(if direction < 0 {
                    current.saturating_sub(1)
                } else {
                    current.saturating_add(1)
                }));
                self.configure_windows();
                return;
            }
            Action::ShowDesktop => {
                if self.desktop_windows.is_empty() {
                    self.desktop_windows = self
                        .policy
                        .windows()
                        .filter(|window| self.policy.is_visible(window.id()))
                        .map(floaters_core::Window::id)
                        .collect();
                    for id in &self.desktop_windows {
                        if let Err(error) = self.policy.minimize(*id) {
                            tracing::debug!(?error, "show desktop");
                        }
                    }
                } else {
                    for id in std::mem::take(&mut self.desktop_windows) {
                        if let Err(error) = self.policy.focus(id) {
                            tracing::debug!(?error, "restore desktop window");
                        }
                    }
                }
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
            Action::Exit
            | Action::SwitchVt(_)
            | Action::Cycle(_)
            | Action::Workspace(_)
            | Action::ShowDesktop => return,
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
    #[test]
    fn holding_alt_cycles_through_three_windows_even_as_focus_raises_them() {
        let mut policy = WindowManager::new(8);
        let output = floaters_core::OutputId(1);
        let rect = floaters_core::Rect::new(0, 0, 800, 600).unwrap();
        policy.add_output(output, rect).unwrap();
        let first = policy.create_window(output, WorkspaceId(0), rect).unwrap();
        let second = policy.create_window(output, WorkspaceId(0), rect).unwrap();
        let third = policy.create_window(output, WorkspaceId(0), rect).unwrap();
        policy.focus(third).unwrap();
        let mut cycle = WindowCycle::default();
        assert_eq!(cycle.next(&policy, false), Some(second));
        policy.focus(second).unwrap();
        assert_eq!(cycle.next(&policy, false), Some(first));
        policy.focus(first).unwrap();
        assert_eq!(cycle.next(&policy, false), Some(third));
        policy.remove_window(third).unwrap();
        assert_ne!(cycle.next(&policy, false), Some(third));
    }
}
