//! Immediate, compositor-owned Alt+Tab selection. The event loop owns the session and its render cache.
//! Selection never changes desktop focus until acceptance; the order stays fixed while Alt is held.
//!
//! Keys move the selection, which releasing Alt activates. The mouse, the stylus and fingers only
//! hover and press cards, and activate one by completing a click or tap on it.
//!
//! The session, input and live previews live here so switching never waits on the shell. The shell
//! draws the panel chrome on an overlay layer surface from the state published in [`Snapshot`], and
//! that surface sits between the blurred backdrop and the previews. While no session is open the
//! snapshot also publishes the sessions the next Alt+Tab and Alt+Shift+Tab would open, so a matching
//! overlay is already drawn when it is needed; [`chrome`] keeps the previews in step with what the
//! chosen overlay's buffer shows, which the shell names through [`content`].
//!
//! [`Snapshot`]: floaters_ipc::Snapshot
pub(crate) mod chrome;
pub(crate) mod content;
mod layout;
pub(crate) mod thumbnail;
mod visuals;

use crate::state::State;
use floaters_core::{OutputId, WindowId, WindowManager, WorkspaceId};
use smithay::{
    backend::input::{ButtonState, TouchSlot},
    input::keyboard::keysyms,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point},
};
use std::time::Instant;

use visuals::Visuals;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Window(WindowId),
    Close(WindowId),
    Outside,
}

impl Hit {
    /// The window whose card was hit, on its close button or elsewhere.
    fn window(self) -> Option<WindowId> {
        match self {
            Self::Window(id) | Self::Close(id) => Some(id),
            Self::Outside => None,
        }
    }
}

struct Session {
    order: Vec<WindowId>,
    selected: WindowId,
    workspace: WorkspaceId,
    output: OutputId,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    /// The finger aiming at the panel and where it is. The pointer aims while this is `None`.
    touch: Option<(TouchSlot, Point<f64, Logical>)>,
    opened_at: Instant,
    selected_at: Instant,
}

impl Session {
    /// The session an Alt+Tab would open now, before the first step of the cycle. It shows on
    /// `output` when that output exists, otherwise on the selected window's output.
    fn opening(policy: &WindowManager, backwards: bool, output: Option<OutputId>) -> Option<Self> {
        let order: Vec<_> = policy
            .windows()
            .rev()
            .filter(|window| eligible(policy, window.id()))
            .map(floaters_core::Window::id)
            .collect();
        let first = order.first().copied()?;
        let selected = policy
            .focused()
            .filter(|id| order.contains(id))
            .unwrap_or_else(|| {
                if backwards {
                    first
                } else {
                    *order.last().expect("nonempty candidates")
                }
            });
        let output = output
            .filter(|output| policy.output_bounds(*output).is_some())
            .unwrap_or_else(|| {
                policy
                    .window(selected)
                    .expect("candidate belongs to policy")
                    .output()
            });
        let now = Instant::now();
        Some(Self {
            order,
            selected,
            workspace: policy.workspace(),
            output,
            hover: None,
            pressed: None,
            touch: None,
            opened_at: now,
            selected_at: now,
        })
    }

    fn advance(&mut self, backwards: bool, steps: usize) {
        let count = self.order.len();
        let current = self
            .order
            .iter()
            .position(|id| *id == self.selected)
            .unwrap_or(0);
        let steps = steps % count;
        let next = if backwards {
            (current + count - steps) % count
        } else {
            (current + steps) % count
        };
        self.select(self.order[next]);
        self.pressed = None;
    }

    fn select(&mut self, id: WindowId) {
        if self.selected != id {
            self.selected = id;
            self.selected_at = Instant::now();
        }
    }

    fn layout(&self, policy: &WindowManager) -> Option<layout::Layout> {
        let area = policy.output_bounds(self.output)?;
        Some(layout::Layout::new(area, &self.order, self.selected))
    }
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

    /// The output showing the session, if any.
    #[cfg(test)]
    pub(crate) fn output(&self) -> Option<OutputId> {
        self.session.as_ref().map(|session| session.output)
    }

    /// The overlay surface the last built frame drew, if any.
    pub(crate) fn drawn_overlay(&self) -> Option<&WlSurface> {
        self.visuals.drawn_overlay().filter(|_| self.is_open())
    }

    fn advance(&mut self, backwards: bool, steps: usize) {
        if let Some(session) = &mut self.session {
            session.advance(backwards, steps);
        }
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
            session.select(session.order[old_index.min(session.order.len() - 1)]);
        }
        if changed {
            let order = &session.order;
            session.hover = session
                .hover
                .filter(|hit| hit.window().is_none_or(|id| order.contains(&id)));
            session.pressed = None;
        }
        changed
    }

    fn layout(&self, policy: &WindowManager) -> Option<layout::Layout> {
        self.session.as_ref()?.layout(policy)
    }

    /// What the pointer at `point` targets on screen.
    ///
    /// Hits follow the last drawn layout because a layout that is held or still catching up is
    /// what the user clicks on. A card whose window has left the session no longer has a target.
    fn visible_hit(&self, policy: &WindowManager, point: Point<f64, Logical>) -> Option<Hit> {
        let session = self.session.as_ref()?;
        let hit = match self.visuals.drawn_layout() {
            Some(layout) => layout.hit(point),
            None => session.layout(policy)?.hit(point),
        }?;
        hit.window()
            .is_none_or(|id| session.order.contains(&id))
            .then_some(hit)
    }

    /// Whether a frame must follow to catch the shell committing or stalling.
    pub(crate) fn chrome_waiting(&self) -> bool {
        self.is_open() && self.visuals.chrome_waiting()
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
            let output = self.shortcut_output();
            let Some(session) = Session::opening(&self.policy, backwards, output) else {
                return;
            };
            self.switcher.session = Some(session);
            self.close_shell_popups();
            self.give_pointer_to_overlay();
            self.reconcile_focus();
        }
        self.switcher.advance(backwards, 1);
        self.request_redraw();
        self.mark_ipc_dirty();
    }

    pub(crate) fn finish_switcher(&mut self, accept: bool) {
        let Some(session) = self.switcher.session.take() else {
            return;
        };
        self.switcher.visuals.clear();
        self.release_hidden_switcher_frames();
        if accept && eligible(&self.policy, session.selected) {
            if let Err(error) = self.policy.focus(session.selected) {
                tracing::debug!(?error, "activate switcher selection");
            }
            self.configure_windows();
            // A minimized selection restores at its final geometry on the first frame.
            self.animations.settle_window(session.selected);
            if !self.tick_animations(std::time::Instant::now())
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
        self.mark_ipc_dirty();
    }

    pub(crate) fn refresh_switcher(&mut self) {
        let was_open = self.switcher.is_open();
        if self.switcher.refresh(&self.policy) {
            if was_open && !self.switcher.is_open() {
                self.switcher.visuals.clear();
                self.release_hidden_switcher_frames();
                self.reconcile_focus();
            }
            self.request_redraw();
            self.mark_ipc_dirty();
        }
    }

    /// Keeps frames coming, and an overlay's callbacks answered, while its chrome is behind.
    pub(crate) fn follow_switcher_chrome(&mut self) {
        if self.switcher.visuals.take_drawn_changed() {
            self.switcher_motion();
        }
        if self.switcher.chrome_waiting() {
            self.release_hidden_switcher_frames();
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
                self.mark_ipc_dirty();
            }
            keysyms::KEY_Up | keysyms::KEY_Down => {
                let columns = self
                    .switcher
                    .layout(&self.policy)
                    .map_or(1, |layout| layout.columns);
                self.switcher.advance(symbol == keysyms::KEY_Up, columns);
                self.request_redraw();
                self.mark_ipc_dirty();
            }
            keysyms::KEY_Delete | keysyms::KEY_F4 => {
                if let Some(session) = &self.switcher.session {
                    self.apply_action(crate::input::actions::Action::Close, Some(session.selected));
                }
            }
            _ => {}
        }
    }

    /// What the finger on the panel, or else the pointer, targets.
    ///
    /// A stylus out of range leaves the pointer where it last was without showing a cursor, so it
    /// targets nothing.
    fn switcher_target(&self) -> Option<Hit> {
        let point = match self.switcher.session.as_ref()?.touch {
            Some((_, point)) => point,
            None if self.stylus.is_away() => return None,
            None => self.pointer_location,
        };
        self.switcher.visible_hit(&self.policy, point)
    }

    /// Aims the hover at what is under the pointer or finger.
    ///
    /// The selection stays put: only keys and clicks move it, so a pointer resting on the grid
    /// never changes which window releasing Alt activates.
    pub(crate) fn switcher_motion(&mut self) {
        let hit = self.switcher_target();
        if let Some(session) = &mut self.switcher.session
            && session.hover != hit
        {
            session.hover = hit;
            self.request_redraw();
            self.mark_ipc_dirty();
        }
    }

    /// Handles a pointer button, including a stylus tip that acts as one. Returns whether the open
    /// session took it.
    pub(crate) fn switcher_button(&mut self, button: u32, state: ButtonState) -> bool {
        let Some(session) = &self.switcher.session else {
            return false;
        };
        if button == 0x110 && session.touch.is_none() {
            match state {
                ButtonState::Pressed => self.switcher_press(),
                ButtonState::Released => self.switcher_release(),
            }
        }
        true
    }

    /// Starts a tap. The first finger down holds the panel until it lifts; further ones are ignored.
    pub(crate) fn switcher_touch_down(&mut self, slot: TouchSlot, point: Point<f64, Logical>) {
        if let Some(session) = &mut self.switcher.session
            && session.touch.is_none()
            && session.pressed.is_none()
        {
            session.touch = Some((slot, point));
            self.switcher_press();
        }
    }

    pub(crate) fn switcher_touch_motion(&mut self, slot: TouchSlot, point: Point<f64, Logical>) {
        if let Some(session) = &mut self.switcher.session
            && let Some((active, position)) = &mut session.touch
            && *active == slot
        {
            *position = point;
            self.switcher_motion();
        }
    }

    /// Completes the tap of the finger that started it, and gives the hover back to the pointer.
    pub(crate) fn switcher_touch_up(&mut self, slot: TouchSlot) {
        let holds_panel = |session: &Session| session.touch.is_some_and(|(held, _)| held == slot);
        if !self.switcher.session.as_ref().is_some_and(holds_panel) {
            return;
        }
        self.switcher_release();
        if let Some(session) = &mut self.switcher.session {
            session.touch = None;
            self.switcher_motion();
        }
    }

    /// Forgets a press that ended without a release, such as a cancelled touch or a stylus that
    /// left the tablet.
    pub(crate) fn cancel_switcher_press(&mut self) {
        if let Some(session) = &mut self.switcher.session {
            session.touch = None;
            session.pressed = None;
            self.request_redraw();
            self.mark_ipc_dirty();
            self.switcher_motion();
        }
    }

    fn switcher_press(&mut self) {
        let hit = self.switcher_target();
        if let Some(session) = &mut self.switcher.session {
            session.hover = hit;
            session.pressed = hit;
            self.request_redraw();
            self.mark_ipc_dirty();
        }
    }

    /// Acts on the press when it ends on the target it started on.
    fn switcher_release(&mut self) {
        let hit = self.switcher_target();
        let Some(session) = &mut self.switcher.session else {
            return;
        };
        let pressed = session.pressed.take();
        if pressed == hit
            && let Some(Hit::Window(id)) = hit
        {
            session.select(id);
        }
        self.request_redraw();
        self.mark_ipc_dirty();
        if pressed != hit {
            return;
        }
        match hit {
            Some(Hit::Window(_)) => self.finish_switcher(true),
            Some(Hit::Close(id)) => {
                self.apply_action(crate::input::actions::Action::Close, Some(id));
            }
            Some(Hit::Outside) => self.finish_switcher(false),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_core::Rect;

    /// A two-output desktop whose two windows are both minimized, so nothing holds focus.
    fn unfocused_desktop() -> (WindowManager, WindowId, WindowId) {
        let mut policy = WindowManager::new(16);
        let left = Rect::new(0, 0, 1280, 800).unwrap();
        let right = Rect::new(1280, 0, 1280, 800).unwrap();
        policy.add_output(OutputId(1), left).unwrap();
        policy.add_output(OutputId(2), right).unwrap();
        let on_left = policy
            .create_window(OutputId(1), WorkspaceId(0), left)
            .unwrap();
        let on_right = policy
            .create_window(OutputId(2), WorkspaceId(0), right)
            .unwrap();
        policy.minimize(on_left).unwrap();
        policy.minimize(on_right).unwrap();
        assert_eq!(policy.focused(), None);
        (policy, on_left, on_right)
    }

    #[test]
    fn with_no_focus_the_two_directions_open_on_opposite_windows_and_outputs() {
        let (policy, on_left, on_right) = unfocused_desktop();
        let order: Vec<_> = policy
            .windows()
            .rev()
            .map(floaters_core::Window::id)
            .collect();
        assert_eq!(order, [on_right, on_left]);

        let mut forward = Session::opening(&policy, false, None).unwrap();
        assert_eq!(forward.output, OutputId(1), "the bottom window's output");
        forward.advance(false, 1);
        assert_eq!(
            forward.selected, on_right,
            "the cycle wraps to the top window"
        );

        let mut backward = Session::opening(&policy, true, None).unwrap();
        assert_eq!(backward.output, OutputId(2), "the top window's output");
        backward.advance(true, 1);
        assert_eq!(
            backward.selected, on_left,
            "the cycle wraps to the bottom window"
        );
    }

    #[test]
    fn with_focus_both_directions_open_on_the_focused_output() {
        let (mut policy, on_left, on_right) = unfocused_desktop();
        policy.focus(on_left).unwrap();
        for backwards in [false, true] {
            let mut session = Session::opening(&policy, backwards, None).unwrap();
            assert_eq!(session.output, OutputId(1));
            session.advance(backwards, 1);
            assert_eq!(
                session.selected, on_right,
                "two windows: both ways reach the other"
            );
        }
    }

    #[test]
    fn a_given_output_wins_over_the_focused_window_unless_it_is_gone() {
        let (mut policy, on_left, _) = unfocused_desktop();
        policy.focus(on_left).unwrap();
        for backwards in [false, true] {
            let session = Session::opening(&policy, backwards, Some(OutputId(2))).unwrap();
            assert_eq!(session.output, OutputId(2), "the pointer's output");
            let session = Session::opening(&policy, backwards, Some(OutputId(9))).unwrap();
            assert_eq!(session.output, OutputId(1), "a missing output falls back");
        }
    }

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
                touch: None,
                opened_at: Instant::now(),
                selected_at: Instant::now(),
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
