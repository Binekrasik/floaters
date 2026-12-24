//! Switching to a workspace by its place, and removing one whose last window closed.
use super::State;
use floaters_core::Side;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use std::time::Duration;

/// How long the current workspace stays after its last window closed. The window's closing
/// animation ends within it, and an application that replaces its window, as after a splash
/// screen, stays where it is.
const VACATED_WORKSPACE_LINGER: Duration = Duration::from_millis(250);

impl State {
    /// Leaves the current workspace soon if closing its last window vacated it.
    pub(super) fn schedule_vacated_workspace(&mut self) {
        if !self.policy.workspace_is_vacated() || self.vacated_workspace.is_some() {
            return;
        }
        let timer = Timer::from_duration(VACATED_WORKSPACE_LINGER);
        match self.handle.insert_source(timer, |_, (), state| {
            if state.swipe.is_some() {
                // The fingers decide where to go first.
                return TimeoutAction::ToDuration(VACATED_WORKSPACE_LINGER);
            }
            state.vacated_workspace = None;
            state.leave_vacated_workspace();
            TimeoutAction::Drop
        }) {
            Ok(token) => self.vacated_workspace = Some(token),
            Err(error) => {
                tracing::warn!(error = ?error.error, "register the vacated workspace timer");
                self.leave_vacated_workspace();
            }
        }
    }

    /// Switches to the workspace at `index` from the left, or to a new one past the last.
    pub(crate) fn show_workspace_at(&mut self, index: u32) {
        let target = usize::try_from(index)
            .ok()
            .and_then(|index| self.policy.workspaces().get(index).copied());
        match target {
            Some(workspace) => self.policy.switch_workspace(workspace),
            None => {
                self.policy.create_workspace(Side::Right);
            }
        }
        self.configure_windows();
    }

    pub(super) fn leave_vacated_workspace(&mut self) {
        if self.policy.leave_vacated_workspace() {
            self.configure_windows();
        }
    }
}
