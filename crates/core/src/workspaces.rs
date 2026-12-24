//! The ordered row of workspaces.
//!
//! Workspaces only exist while they are useful: every workspace except the current one holds at
//! least one window, so leaving an empty workspace or closing the last window of one in the
//! background removes it. That also bounds the row by the number of windows plus one.
use crate::{WindowManager, windows::Window};

/// Workspace identity. It stays the same while workspaces around it come and go, so it says
/// nothing about where the workspace sits in the row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId(pub u32);

/// An end of the row of workspaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Before the first workspace.
    Left,
    /// After the last workspace.
    Right,
}

#[derive(Debug)]
pub(crate) struct Workspaces {
    /// Left to right; always contains `current`.
    order: Vec<WorkspaceId>,
    pub(crate) current: WorkspaceId,
    /// The identity the next new workspace gets.
    next: u32,
    /// Whether the current workspace lost its last window and has gained none since.
    vacated: bool,
}

impl Workspaces {
    pub(crate) fn new() -> Self {
        let first = WorkspaceId::default();
        Self {
            order: vec![first],
            current: first,
            next: first.0 + 1,
            vacated: false,
        }
    }
    /// Adds `id` at the right end unless it is in the row already.
    pub(crate) fn admit(&mut self, id: WorkspaceId) {
        if !self.order.contains(&id) {
            self.order.push(id);
            self.next = self.next.max(id.0.saturating_add(1));
        }
    }
}

impl WindowManager {
    /// Current workspace.
    pub fn workspace(&self) -> WorkspaceId {
        self.workspaces.current
    }
    /// Every workspace, left to right.
    pub fn workspaces(&self) -> &[WorkspaceId] {
        &self.workspaces.order
    }
    /// Whether no window, minimized ones included, is assigned to `workspace`.
    pub fn workspace_is_empty(&self, workspace: WorkspaceId) -> bool {
        !self.windows().any(|window| window.workspace() == workspace)
    }
    /// Whether [`Self::create_workspace`] would add one at `side`: only next to a workspace with
    /// windows, since an empty one there already serves as the new workspace.
    pub fn can_create_workspace(&self, side: Side) -> bool {
        let end = match side {
            Side::Left => self.workspaces.order.first(),
            Side::Right => self.workspaces.order.last(),
        };
        self.workspaces.next < u32::MAX && end.is_some_and(|end| !self.workspace_is_empty(*end))
    }
    /// Switches workspace and selects its topmost visible window. A workspace that isn't in the
    /// row is added at its right end.
    pub fn switch_workspace(&mut self, workspace: WorkspaceId) {
        self.enter_workspace(workspace);
        self.focused = None;
        self.repair_focus();
    }
    /// Adds an empty workspace at `side` and switches to it. Returns whether it did, which
    /// [`Self::can_create_workspace`] decides.
    pub fn create_workspace(&mut self, side: Side) -> bool {
        if !self.can_create_workspace(side) {
            return false;
        }
        let id = WorkspaceId(self.workspaces.next);
        self.workspaces.next += 1;
        match side {
            Side::Left => self.workspaces.order.insert(0, id),
            Side::Right => self.workspaces.order.push(id),
        }
        self.switch_workspace(id);
        true
    }
    /// Switches to the workspace `steps` to the right of the current one, or to the left when
    /// negative. Steps past an end create one workspace there. Returns whether the workspace
    /// changed.
    pub fn step_workspace(&mut self, steps: i32) -> bool {
        let current = self.workspace_index();
        let target = usize::try_from(steps.unsigned_abs())
            .ok()
            .and_then(|distance| {
                if steps < 0 {
                    current.checked_sub(distance)
                } else {
                    current.checked_add(distance)
                }
            })
            .and_then(|index| self.workspaces.order.get(index).copied());
        match target {
            Some(target) if target == self.workspace() => false,
            Some(target) => {
                self.switch_workspace(target);
                true
            }
            None if steps < 0 => self.create_workspace(Side::Left),
            None => self.create_workspace(Side::Right),
        }
    }
    /// The current workspace's place in [`Self::workspaces`].
    #[expect(
        clippy::missing_panics_doc,
        reason = "removing a workspace never removes the current one"
    )]
    pub fn workspace_index(&self) -> usize {
        self.workspaces
            .order
            .iter()
            .position(|id| *id == self.workspaces.current)
            .expect("the current workspace is always in the row")
    }
    /// Whether the current workspace lost its last window while others remain, so
    /// [`Self::leave_vacated_workspace`] would remove it. A new workspace that never held a
    /// window doesn't count.
    pub fn workspace_is_vacated(&self) -> bool {
        self.workspaces.vacated && self.workspaces.order.len() > 1
    }
    /// Removes a [vacated](Self::workspace_is_vacated) workspace by switching to its left
    /// neighbour, or the right one when it is the first. Returns whether it did.
    pub fn leave_vacated_workspace(&mut self) -> bool {
        if !self.workspace_is_vacated() {
            return false;
        }
        let neighbour = match self.workspace_index() {
            0 => 1,
            index => index - 1,
        };
        self.switch_workspace(self.workspaces.order[neighbour]);
        true
    }
    /// Makes `workspace` current without touching the focus.
    pub(crate) fn enter_workspace(&mut self, workspace: WorkspaceId) {
        self.workspaces.admit(workspace);
        if self.workspaces.current != workspace {
            self.workspaces.current = workspace;
            self.workspaces.vacated = false;
            self.drop_empty_workspaces();
        }
    }
    /// Updates the row after a window joined `workspace`.
    pub(crate) fn workspace_gained_window(&mut self, workspace: WorkspaceId) {
        self.workspaces.admit(workspace);
        if workspace == self.workspaces.current {
            self.workspaces.vacated = false;
        }
    }
    /// Updates the row after a window of `workspace` was removed.
    pub(crate) fn workspace_lost_window(&mut self, workspace: WorkspaceId) {
        if workspace == self.workspaces.current {
            self.workspaces.vacated = self.workspace_is_empty(workspace);
        } else {
            self.drop_empty_workspaces();
        }
    }
    fn drop_empty_workspaces(&mut self) {
        let occupied: std::collections::HashSet<_> =
            self.windows().map(Window::workspace).collect();
        let current = self.workspaces.current;
        self.workspaces
            .order
            .retain(|id| *id == current || occupied.contains(id));
        let order = &self.workspaces.order;
        self.splits
            .retain(|(_, workspace), _| order.contains(workspace));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OutputId, Rect, WindowId};

    const OUTPUT: OutputId = OutputId(1);

    fn desktop() -> WindowManager {
        let mut desktop = WindowManager::new(16);
        desktop
            .add_output(OUTPUT, Rect::new(0, 0, 1280, 720).unwrap())
            .unwrap();
        desktop
    }
    fn open(desktop: &mut WindowManager) -> WindowId {
        desktop
            .create_window(
                OUTPUT,
                desktop.workspace(),
                Rect::new(10, 10, 300, 200).unwrap(),
            )
            .unwrap()
    }

    #[test]
    fn stepping_past_an_end_creates_a_workspace_there() {
        let mut desktop = desktop();
        let first = desktop.workspace();
        open(&mut desktop);
        assert!(desktop.step_workspace(1));
        let right = desktop.workspace();
        assert_eq!(desktop.workspaces(), [first, right]);
        assert_eq!(desktop.focused(), None);
        assert!(desktop.step_workspace(-1));
        assert_eq!(desktop.workspaces(), [first], "the empty one is gone");
        assert!(desktop.step_workspace(-1));
        let left = desktop.workspace();
        assert_ne!(left, right, "identities aren't reused");
        assert_eq!(desktop.workspaces(), [left, first]);
    }

    #[test]
    fn an_empty_end_can_not_be_extended() {
        let mut desktop = desktop();
        assert!(!desktop.step_workspace(1));
        assert!(!desktop.step_workspace(-1));
        assert!(!desktop.step_workspace(0));
        open(&mut desktop);
        assert!(desktop.step_workspace(1));
        assert!(!desktop.can_create_workspace(Side::Right));
        assert!(desktop.can_create_workspace(Side::Left));
        assert!(!desktop.step_workspace(1));
        assert_eq!(desktop.workspaces().len(), 2);
    }

    #[test]
    fn workspaces_are_unlimited_as_long_as_they_are_used() {
        let mut desktop = WindowManager::new(600);
        desktop
            .add_output(OUTPUT, Rect::new(0, 0, 1280, 720).unwrap())
            .unwrap();
        for count in 1..=600 {
            open(&mut desktop);
            assert_eq!(desktop.workspaces().len(), count);
            assert!(desktop.create_workspace(Side::Right));
        }
    }

    #[test]
    fn closing_the_last_window_vacates_the_current_workspace() {
        let mut desktop = desktop();
        let first = open(&mut desktop);
        let home = desktop.workspace();
        desktop.step_workspace(1);
        assert!(
            !desktop.workspace_is_vacated(),
            "a new workspace waits for its first window"
        );
        assert!(!desktop.leave_vacated_workspace());
        let (a, b) = (open(&mut desktop), open(&mut desktop));
        desktop.remove_window(a).unwrap();
        assert!(!desktop.workspace_is_vacated());
        desktop.remove_window(b).unwrap();
        assert!(desktop.workspace_is_vacated());
        let replacement = open(&mut desktop);
        assert!(!desktop.workspace_is_vacated(), "a new window keeps it");
        desktop.remove_window(replacement).unwrap();
        assert!(desktop.leave_vacated_workspace());
        assert_eq!(desktop.workspaces(), [home]);
        assert_eq!(desktop.focused(), Some(first));
        desktop.remove_window(first).unwrap();
        assert!(
            !desktop.leave_vacated_workspace(),
            "the only workspace stays"
        );
    }

    #[test]
    fn minimized_windows_keep_their_workspace() {
        let mut desktop = desktop();
        let window = open(&mut desktop);
        let home = desktop.workspace();
        desktop.minimize(window).unwrap();
        assert!(desktop.step_workspace(1));
        assert_eq!(desktop.workspaces().first(), Some(&home));
        assert_eq!(desktop.workspaces().len(), 2);
    }

    #[test]
    fn a_background_workspace_disappears_with_its_last_window() {
        let mut desktop = desktop();
        let first = open(&mut desktop);
        desktop.step_workspace(1);
        let here = desktop.workspace();
        open(&mut desktop);
        desktop.remove_window(first).unwrap();
        assert_eq!(desktop.workspaces(), [here]);
        assert!(!desktop.workspace_is_vacated());
    }

    #[test]
    fn focusing_a_window_elsewhere_removes_the_empty_workspace_left_behind() {
        let mut desktop = desktop();
        let first = open(&mut desktop);
        let home = desktop.workspace();
        desktop.step_workspace(1);
        desktop.focus(first).unwrap();
        assert_eq!(desktop.workspaces(), [home]);
    }
}
