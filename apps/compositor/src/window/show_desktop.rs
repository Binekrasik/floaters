//! Show desktop: minimizes every visible window and remembers them, so the next press brings them
//! back. Opening or restoring a window in between forgets them, and the next press minimizes again.
use floaters_core::{Window, WindowId, WindowManager};

#[derive(Default)]
pub(crate) struct ShowDesktop {
    /// The windows the last press minimized, bottom to top; empty when the next press minimizes.
    minimized: Vec<WindowId>,
    /// The windows that have stayed unminimized since that press, on other workspaces.
    open: Vec<WindowId>,
}

impl ShowDesktop {
    /// Minimizes the visible windows, or brings back the ones the last press minimized.
    pub(crate) fn toggle(&mut self, policy: &mut WindowManager) {
        self.sync(policy);
        if !self.minimized.is_empty() {
            for id in std::mem::take(self).minimized {
                if let Err(error) = policy.focus(id) {
                    tracing::debug!(?error, "restore desktop window");
                }
            }
            return;
        }
        self.minimized = policy
            .windows()
            .map(Window::id)
            .filter(|id| policy.is_visible(*id))
            .collect();
        for id in &self.minimized {
            if let Err(error) = policy.minimize(*id) {
                tracing::debug!(?error, "show desktop");
            }
        }
        self.open = unminimized(policy).collect();
    }

    /// Forgets the minimized windows once any window has opened or been restored since. Runs after
    /// every change to the windows.
    pub(crate) fn sync(&mut self, policy: &WindowManager) {
        if self.minimized.is_empty() {
            return;
        }
        self.minimized.retain(|id| policy.window(*id).is_some());
        if unminimized(policy).any(|id| !self.open.contains(&id)) {
            *self = Self::default();
        } else {
            self.open = unminimized(policy).collect();
        }
    }
}

fn unminimized(policy: &WindowManager) -> impl Iterator<Item = WindowId> + '_ {
    policy
        .windows()
        .filter(|window| !window.minimized())
        .map(Window::id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_core::{OutputId, Rect, WorkspaceId};

    fn open(policy: &mut WindowManager, workspace: u32) -> WindowId {
        policy
            .create_window(
                OutputId(1),
                WorkspaceId(workspace),
                Rect::new(10, 20, 800, 600).unwrap(),
            )
            .unwrap()
    }

    /// Two windows on workspace 0 and one on workspace 1, with workspace 0's minimized by a press.
    fn shown() -> (ShowDesktop, WindowManager, [WindowId; 3]) {
        let mut policy = WindowManager::new(8);
        policy
            .add_output(OutputId(1), Rect::new(0, 0, 1920, 1040).unwrap())
            .unwrap();
        let windows = [
            open(&mut policy, 0),
            open(&mut policy, 0),
            open(&mut policy, 1),
        ];
        let mut desktop = ShowDesktop::default();
        press(&mut desktop, &mut policy);
        assert_eq!(minimized(&policy), windows[..2]);
        (desktop, policy, windows)
    }

    fn press(desktop: &mut ShowDesktop, policy: &mut WindowManager) {
        desktop.toggle(policy);
        desktop.sync(policy);
    }

    fn minimized(policy: &WindowManager) -> Vec<WindowId> {
        policy
            .windows()
            .filter(|window| window.minimized())
            .map(Window::id)
            .collect()
    }

    #[test]
    fn a_second_press_brings_the_windows_back() {
        let (mut desktop, mut policy, [_, second, _]) = shown();
        press(&mut desktop, &mut policy);
        assert_eq!(minimized(&policy).len(), 0);
        assert_eq!(policy.focused(), Some(second));
    }

    #[test]
    fn restoring_a_window_makes_the_next_press_minimize_it() {
        let (mut desktop, mut policy, [first, second, _]) = shown();
        policy.restore(first).unwrap();
        desktop.sync(&policy);
        press(&mut desktop, &mut policy);
        assert_eq!(minimized(&policy).len(), 2);
        press(&mut desktop, &mut policy);
        assert_eq!(minimized(&policy), [second]);
    }

    #[test]
    fn minimizing_the_restored_window_again_does_not_bring_the_others_back() {
        let (mut desktop, mut policy, [first, ..]) = shown();
        policy.restore(first).unwrap();
        desktop.sync(&policy);
        policy.minimize(first).unwrap();
        desktop.sync(&policy);
        press(&mut desktop, &mut policy);
        assert_eq!(minimized(&policy).len(), 2);
    }

    #[test]
    fn a_new_window_on_any_workspace_resets_it() {
        for workspace in [0, 1] {
            let (mut desktop, mut policy, [first, second, _]) = shown();
            policy.switch_workspace(WorkspaceId(workspace));
            let new = open(&mut policy, workspace);
            desktop.sync(&policy);
            press(&mut desktop, &mut policy);
            let minimized = minimized(&policy);
            assert!([first, second, new].iter().all(|id| minimized.contains(id)));
        }
    }

    #[test]
    fn switching_workspaces_and_closing_windows_keep_it() {
        let (mut desktop, mut policy, [first, second, other]) = shown();
        policy.switch_workspace(WorkspaceId(1));
        desktop.sync(&policy);
        policy.remove_window(other).unwrap();
        policy.remove_window(first).unwrap();
        policy.switch_workspace(WorkspaceId(0));
        desktop.sync(&policy);
        press(&mut desktop, &mut policy);
        assert_eq!(minimized(&policy).len(), 0);
        assert_eq!(policy.focused(), Some(second));
    }
}
