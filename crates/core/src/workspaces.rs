//! The ordered row of workspaces.
//!
//! Workspaces only exist while they are useful: every workspace except the current one holds at
//! least one window, so leaving an empty workspace or closing the last window of one in the
//! background removes it. That also bounds the row by the number of windows plus one.
use crate::{OutputId, PolicyError, WindowId, WindowManager, windows::Window};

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
    /// Adds a workspace with an identity of its own at `index`, at most the row's length.
    fn add(&mut self, index: usize) -> WorkspaceId {
        let id = WorkspaceId(self.next);
        self.next += 1;
        self.order.insert(index, id);
        id
    }
    /// Where a workspace added at `side` goes.
    fn end(&self, side: Side) -> usize {
        match side {
            Side::Left => 0,
            Side::Right => self.order.len(),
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
        self.can_insert_workspace(self.workspaces.end(side))
    }
    /// Whether [`Self::insert_workspace`] would add one at `index`: only between workspaces with
    /// windows, since an empty one beside it already serves as the new workspace.
    pub fn can_insert_workspace(&self, index: usize) -> bool {
        let order = &self.workspaces.order;
        let beside = [index.checked_sub(1), Some(index)];
        self.workspaces.next < u32::MAX
            && index <= order.len()
            && beside
                .into_iter()
                .flatten()
                .filter_map(|index| order.get(index))
                .all(|neighbour| !self.workspace_is_empty(*neighbour))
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
        self.insert_workspace(self.workspaces.end(side)).is_some()
    }
    /// Adds an empty workspace at `index` of [`Self::workspaces`], before the one that is there,
    /// and switches to it. Returns it, or `None` where [`Self::can_insert_workspace`] forbids it.
    /// An empty workspace that this leaves disappears, which can move the new one to the left.
    pub fn insert_workspace(&mut self, index: usize) -> Option<WorkspaceId> {
        if !self.can_insert_workspace(index) {
            return None;
        }
        let id = self.workspaces.add(index);
        self.switch_workspace(id);
        Some(id)
    }
    /// Moves `workspace` to `index` of [`Self::workspaces`], or to the right end when the row is
    /// shorter. The others keep their order, and the current workspace stays current. Returns
    /// whether the row changed.
    pub fn move_workspace(&mut self, workspace: WorkspaceId, index: usize) -> bool {
        let order = &mut self.workspaces.order;
        let Some(from) = order.iter().position(|id| *id == workspace) else {
            return false;
        };
        let to = index.min(order.len() - 1);
        order.remove(from);
        order.insert(to, workspace);
        from != to
    }
    /// Moves a window, with the window it belongs to and all their dialogs, to the top of
    /// `workspace` on `output`. The current workspace stays; when it loses its last window it is
    /// [vacated](Self::workspace_is_vacated).
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] or [`PolicyError::UnknownOutput`].
    pub fn move_to_workspace(
        &mut self,
        id: WindowId,
        workspace: WorkspaceId,
        output: OutputId,
    ) -> Result<(), PolicyError> {
        let window = self.window(id).ok_or(PolicyError::UnknownWindow)?;
        if self.work_area(output).is_none() {
            return Err(PolicyError::UnknownOutput);
        }
        if window.workspace() == workspace && window.output() == output {
            return Ok(());
        }
        self.reset_unused_split(output, workspace);
        let mut left = Vec::new();
        for relative in self.relatives(id) {
            left.extend(self.window(relative).map(Window::workspace));
            self.reassign(relative, workspace, output)?;
        }
        self.raise(id);
        self.workspace_gained_window(workspace);
        for old in left {
            if old != workspace {
                self.workspace_lost_window(old);
            }
        }
        self.repair_focus();
        Ok(())
    }
    /// Adds a workspace at the right end and [moves](Self::move_to_workspace) `id` there. Returns
    /// whether it did, which [`Self::can_create_workspace`] decides. The current workspace stays
    /// even without windows, like a new one: removing it would undo what adding one did.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] or [`PolicyError::UnknownOutput`].
    pub fn move_to_new_workspace(
        &mut self,
        id: WindowId,
        output: OutputId,
    ) -> Result<bool, PolicyError> {
        if self.window(id).is_none() {
            return Err(PolicyError::UnknownWindow);
        }
        if self.work_area(output).is_none() {
            return Err(PolicyError::UnknownOutput);
        }
        if !self.can_create_workspace(Side::Right) {
            return Ok(false);
        }
        let was_vacated = self.workspaces.vacated;
        let workspace = self.workspaces.add(self.workspaces.end(Side::Right));
        self.move_to_workspace(id, workspace, output)?;
        self.workspaces.vacated = was_vacated;
        Ok(true)
    }
    /// `id`, the window it belongs to at the top, and everything that belongs to that.
    fn relatives(&self, id: WindowId) -> Vec<WindowId> {
        self.family(self.lineage(id).last().unwrap_or(id))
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

    /// `count` workspaces with one window each, showing the last.
    fn used_workspaces(count: usize) -> (WindowManager, Vec<WorkspaceId>) {
        let mut desktop = desktop();
        open(&mut desktop);
        for _ in 1..count {
            assert!(desktop.create_workspace(Side::Right));
            open(&mut desktop);
        }
        let row = desktop.workspaces().to_vec();
        (desktop, row)
    }

    #[test]
    fn a_workspace_can_be_inserted_between_used_ones() {
        let (mut desktop, row) = used_workspaces(3);
        let new = desktop.insert_workspace(1).unwrap();
        assert_eq!(desktop.workspaces(), [row[0], new, row[1], row[2]]);
        assert_eq!(desktop.workspace(), new);
        assert!(
            desktop.insert_workspace(1).is_none() && desktop.insert_workspace(2).is_none(),
            "the empty one is there already"
        );
        assert!(desktop.insert_workspace(5).is_none(), "past the row");
        let next = desktop.insert_workspace(4).unwrap();
        assert_eq!(
            desktop.workspaces(),
            [row[0], row[1], row[2], next],
            "the empty one it left is gone"
        );
    }

    #[test]
    fn a_moved_workspace_keeps_its_windows_and_the_view() {
        let (mut desktop, row) = used_workspaces(3);
        let focused = desktop.focused();
        assert!(desktop.move_workspace(row[2], 0));
        assert_eq!(desktop.workspaces(), [row[2], row[0], row[1]]);
        assert_eq!(desktop.workspace(), row[2]);
        assert_eq!(desktop.focused(), focused);
        assert!(!desktop.move_workspace(row[0], 1), "it is there already");
        assert!(desktop.move_workspace(row[2], 9), "past the end is the end");
        assert_eq!(desktop.workspaces(), row);
        assert!(!desktop.move_workspace(WorkspaceId(99), 0));
        assert_eq!(desktop.workspaces(), row);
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
    fn a_moved_window_takes_its_dialogs_and_ends_on_top() {
        let mut desktop = desktop();
        let first = desktop.workspace();
        let resident = open(&mut desktop);
        desktop.create_workspace(Side::Right);
        let second = desktop.workspace();
        let (stays, parent, dialog) = (open(&mut desktop), open(&mut desktop), open(&mut desktop));
        desktop.set_parent(dialog, Some(parent)).unwrap();
        desktop.move_to_workspace(dialog, first, OUTPUT).unwrap();
        let of = |desktop: &WindowManager, workspace| -> Vec<_> {
            desktop
                .windows()
                .filter(|window| window.workspace() == workspace)
                .map(Window::id)
                .collect()
        };
        assert_eq!(of(&desktop, first), [resident, parent, dialog]);
        assert_eq!(of(&desktop, second), [stays]);
        assert_eq!(desktop.workspace(), second, "the view stays");
        assert_eq!(desktop.focused(), Some(stays));
    }

    #[test]
    fn moving_the_last_window_away_removes_its_workspace() {
        let mut desktop = desktop();
        let first = desktop.workspace();
        let background = open(&mut desktop);
        desktop.create_workspace(Side::Right);
        let second = desktop.workspace();
        let window = open(&mut desktop);
        desktop
            .move_to_workspace(background, second, OUTPUT)
            .unwrap();
        assert_eq!(desktop.workspaces(), [second]);
        assert!(!desktop.workspace_is_vacated());

        assert!(desktop.move_to_new_workspace(window, OUTPUT).unwrap());
        let third = desktop.window(window).unwrap().workspace();
        assert_ne!(third, first, "identities aren't reused");
        assert_eq!(desktop.workspaces(), [second, third]);
        desktop
            .move_to_workspace(background, third, OUTPUT)
            .unwrap();
        assert!(desktop.workspace_is_vacated());
        assert!(desktop.leave_vacated_workspace());
        assert_eq!(desktop.workspaces(), [third]);
        assert_eq!(desktop.focused(), Some(background));
    }

    #[test]
    fn a_lone_window_moved_to_a_new_workspace_leaves_an_empty_one_behind() {
        let mut desktop = desktop();
        let window = open(&mut desktop);
        let first = desktop.workspace();
        assert!(desktop.move_to_new_workspace(window, OUTPUT).unwrap());
        let second = desktop.window(window).unwrap().workspace();
        assert_eq!(desktop.workspaces(), [first, second]);
        assert_eq!(desktop.workspace(), first, "the view stays");
        assert!(!desktop.workspace_is_vacated());
        desktop.switch_workspace(second);
        assert_eq!(desktop.workspaces(), [second], "it goes once it is left");
    }

    #[test]
    fn an_empty_workspace_at_the_end_already_is_the_new_one() {
        let mut desktop = desktop();
        let window = open(&mut desktop);
        desktop.create_workspace(Side::Right);
        assert!(!desktop.move_to_new_workspace(window, OUTPUT).unwrap());
        assert_eq!(desktop.workspaces().len(), 2);
    }

    #[test]
    fn a_moved_window_keeps_its_placement_on_another_output() {
        const OTHER: OutputId = OutputId(2);
        let mut desktop = desktop();
        let area = Rect::new(1280, 0, 1000, 1000).unwrap();
        desktop.add_output(OTHER, area).unwrap();
        let first = desktop.workspace();
        open(&mut desktop);
        desktop.create_workspace(Side::Right);
        let window = open(&mut desktop);
        desktop.maximize(window).unwrap();
        desktop.move_to_workspace(window, first, OTHER).unwrap();
        let moved = desktop.window(window).unwrap();
        assert_eq!((moved.output(), moved.geometry()), (OTHER, area));
        assert!(area.contains(
            f64::from(moved.restore_geometry().x()),
            f64::from(moved.restore_geometry().y())
        ));
        assert!(
            desktop
                .move_to_workspace(window, first, OutputId(9))
                .is_err()
        );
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
