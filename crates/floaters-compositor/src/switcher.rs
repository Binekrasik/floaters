//! Immediate, compositor-owned Alt+Tab selection. The event loop owns the session and its render cache.
//! Selection never changes desktop focus until acceptance; the order stays fixed while Alt is held.
mod canvas;
mod icons;
mod layout;
mod text;
pub(crate) mod thumbnail;
mod visuals;

use crate::protocol::State;
use floaters_core::{OutputId, WindowId, WindowManager, WorkspaceId};
use smithay::{backend::input::ButtonState, input::keyboard::keysyms};

use visuals::Visuals;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Window(WindowId),
    Close(WindowId),
    Outside,
}

struct Session {
    order: Vec<WindowId>,
    selected: WindowId,
    workspace: WorkspaceId,
    output: OutputId,
    hover: Option<Hit>,
    pressed: Option<Hit>,
}

#[derive(Default)]
pub(crate) struct WindowSwitcher {
    session: Option<Session>,
    visuals: Visuals,
}

impl WindowSwitcher {
    pub(crate) fn is_open(&self) -> bool {
        self.session.is_some()
    }

    fn advance(&mut self, backwards: bool, steps: usize) {
        let Some(session) = &mut self.session else {
            return;
        };
        let count = session.order.len();
        let current = session
            .order
            .iter()
            .position(|id| *id == session.selected)
            .unwrap_or(0);
        let steps = steps % count;
        let next = if backwards {
            (current + count - steps) % count
        } else {
            (current + steps) % count
        };
        session.selected = session.order[next];
        session.hover = None;
        session.pressed = None;
    }

    fn refresh(&mut self, policy: &WindowManager) -> bool {
        let Some(session) = &mut self.session else {
            return false;
        };
        if session.workspace != policy.workspace() || policy.output_bounds(session.output).is_none()
        {
            self.session = None;
            return true;
        }
        let old_index = session
            .order
            .iter()
            .position(|id| *id == session.selected)
            .unwrap_or(0);
        let old_count = session.order.len();
        session.order.retain(|id| eligible(policy, *id));
        let mut changed = old_count != session.order.len();
        for window in policy
            .windows()
            .rev()
            .filter(|window| eligible(policy, window.id()))
        {
            if !session.order.contains(&window.id()) {
                session.order.push(window.id());
                changed = true;
            }
        }
        if session.order.is_empty() {
            self.session = None;
            return true;
        }
        let selection_removed = !session.order.contains(&session.selected);
        if selection_removed {
            session.selected = session.order[old_index.min(session.order.len() - 1)];
        }
        if changed {
            session.hover = None;
            session.pressed = None;
        }
        changed
    }

    fn layout(&self, policy: &WindowManager) -> Option<layout::Layout> {
        let session = self.session.as_ref()?;
        let area = policy.output_bounds(session.output)?;
        Some(layout::Layout::new(area, &session.order, session.selected))
    }
}

fn eligible(policy: &WindowManager, id: WindowId) -> bool {
    policy.window(id).is_some_and(|window| {
        window.workspace() == policy.workspace() && policy.output_bounds(window.output()).is_some()
    })
}

impl State {
    pub(crate) fn cycle_switcher(&mut self, backwards: bool) {
        self.refresh_switcher();
        if !self.switcher.is_open() {
            let order: Vec<_> = self
                .policy
                .windows()
                .rev()
                .filter(|window| eligible(&self.policy, window.id()))
                .map(floaters_core::Window::id)
                .collect();
            let Some(first) = order.first().copied() else {
                return;
            };
            let selected = self
                .policy
                .focused()
                .filter(|id| order.contains(id))
                .unwrap_or_else(|| {
                    if backwards {
                        first
                    } else {
                        *order.last().expect("nonempty candidates")
                    }
                });
            let output = self
                .policy
                .window(selected)
                .expect("candidate belongs to policy")
                .output();
            self.switcher.session = Some(Session {
                order,
                selected,
                output,
                workspace: self.policy.workspace(),
                hover: None,
                pressed: None,
            });
            self.cancel_pointer_input();
            self.reconcile_focus();
        }
        self.switcher.advance(backwards, 1);
        self.request_redraw();
    }

    pub(crate) fn finish_switcher(&mut self, accept: bool) {
        let Some(session) = self.switcher.session.take() else {
            return;
        };
        self.switcher.visuals.clear();
        if accept && eligible(&self.policy, session.selected) {
            if let Err(error) = self.policy.focus(session.selected) {
                tracing::debug!(?error, "activate switcher selection");
            }
            self.configure_windows();
            // A minimized selection restores at its final geometry on the first frame.
            self.animations.settle_window(session.selected);
            if !self.animations.tick(std::time::Instant::now())
                && let Some(timer) = self.animation_timer.take()
            {
                self.handle.remove(timer);
            }
        } else {
            self.reconcile_focus();
        }
        self.motion(self.pointer_location, self.clock.now().as_millis());
        self.update_pointer_cursor();
        self.request_redraw();
    }

    pub(crate) fn refresh_switcher(&mut self) {
        let was_open = self.switcher.is_open();
        if self.switcher.refresh(&self.policy) {
            if was_open && !self.switcher.is_open() {
                self.switcher.visuals.clear();
                self.reconcile_focus();
            }
            self.request_redraw();
        }
    }

    pub(crate) fn switcher_key(&mut self, symbol: u32, shift: bool) {
        match symbol {
            keysyms::KEY_Escape => self.finish_switcher(false),
            keysyms::KEY_Return | keysyms::KEY_KP_Enter => self.finish_switcher(true),
            keysyms::KEY_Tab
            | keysyms::KEY_ISO_Left_Tab
            | keysyms::KEY_Left
            | keysyms::KEY_Right => {
                self.switcher
                    .advance(shift || symbol == keysyms::KEY_Left, 1);
                self.request_redraw();
            }
            keysyms::KEY_Up | keysyms::KEY_Down => {
                let columns = self
                    .switcher
                    .layout(&self.policy)
                    .map_or(1, |layout| layout.columns);
                self.switcher.advance(symbol == keysyms::KEY_Up, columns);
                self.request_redraw();
            }
            keysyms::KEY_Delete | keysyms::KEY_F4 => {
                if let Some(session) = &self.switcher.session {
                    self.apply_action(crate::actions::Action::Close, Some(session.selected));
                }
            }
            _ => {}
        }
    }

    pub(crate) fn switcher_motion(&mut self) {
        let hit = self
            .switcher
            .layout(&self.policy)
            .and_then(|layout| layout.hit(self.pointer_location));
        if let Some(session) = &mut self.switcher.session
            && session.hover != hit
        {
            session.hover = hit;
            if let Some(Hit::Window(id) | Hit::Close(id)) = hit {
                session.selected = id;
            }
            self.request_redraw();
        }
    }

    pub(crate) fn switcher_button(&mut self, button: u32, state: ButtonState) -> bool {
        let hit = self
            .switcher
            .layout(&self.policy)
            .and_then(|layout| layout.hit(self.pointer_location));
        let Some(session) = &mut self.switcher.session else {
            return false;
        };
        if button == 0x110 {
            if state == ButtonState::Pressed {
                session.pressed = hit;
            } else if session.pressed.take() == hit {
                match hit {
                    Some(Hit::Window(id)) => {
                        session.selected = id;
                        self.finish_switcher(true);
                    }
                    Some(Hit::Close(id)) => {
                        self.apply_action(crate::actions::Action::Close, Some(id));
                    }
                    Some(Hit::Outside) => self.finish_switcher(false),
                    None => {}
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_core::Rect;

    #[test]
    fn switcher_tracks_workspace_windows_across_outputs_and_replaces_closed_selection() {
        let mut policy = WindowManager::new(16);
        let area = Rect::new(0, 0, 1280, 800).unwrap();
        policy.add_output(OutputId(1), area).unwrap();
        policy
            .add_output(OutputId(2), Rect::new(1280, 0, 1280, 800).unwrap())
            .unwrap();
        let first = policy
            .create_window(OutputId(1), WorkspaceId(0), area)
            .unwrap();
        let second = policy
            .create_window(OutputId(2), WorkspaceId(0), area)
            .unwrap();
        let other = policy
            .create_window(OutputId(1), WorkspaceId(1), area)
            .unwrap();
        policy.minimize(first).unwrap();
        let mut switcher = WindowSwitcher {
            session: Some(Session {
                order: vec![second, first],
                selected: second,
                workspace: WorkspaceId(0),
                output: OutputId(1),
                hover: None,
                pressed: None,
            }),
            ..WindowSwitcher::default()
        };
        assert!(!switcher.refresh(&policy));
        assert!(switcher.session.as_ref().unwrap().order.contains(&first));
        assert!(!switcher.session.as_ref().unwrap().order.contains(&other));
        policy.remove_window(second).unwrap();
        assert!(switcher.refresh(&policy));
        assert_eq!(switcher.session.as_ref().unwrap().selected, first);
        policy.switch_workspace(WorkspaceId(1));
        assert!(switcher.refresh(&policy));
        assert!(!switcher.is_open());
    }
}
