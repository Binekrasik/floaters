//! Sliding between workspaces.
//!
//! Workspaces lie side by side, one output width apart, and every output looks at the same place
//! in that row. The view rests on the current workspace; its offset from there is one number, in
//! workspaces. A swipe sets the offset directly. Anything else that changes the workspace keeps
//! the view where it is, which makes the offset the distance to the new workspace, and glides it
//! back to zero.
use super::glide::Glide;
use crate::config::schema::Animations;
use floaters_core::{Side, WindowManager, WorkspaceId};
use std::time::{Duration, Instant};

/// How long the view takes to reach another workspace, before `animations.duration_scale`. It
/// moves along `animations.curve`, like a window that is being maximized.
pub(crate) const WORKSPACE_SWITCH_DURATION: Duration = Duration::from_millis(300);

/// How far past the last reachable workspace a swipe can pull the view, in workspaces.
const OVERSHOOT: f64 = 0.12;

#[derive(Default)]
pub(crate) struct WorkspaceSlide {
    /// The row being slid over. While the view moves it keeps workspaces that were removed
    /// meanwhile, so the ones beside them stay in place.
    row: Vec<WorkspaceId>,
    /// The row without the removed ones.
    remaining: Vec<WorkspaceId>,
    current: WorkspaceId,
    offset: Glide,
}

/// How far the view can move from the current workspace, in workspaces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Reach {
    /// Zero or negative.
    pub(crate) left: f64,
    /// Zero or positive.
    pub(crate) right: f64,
}

impl Reach {
    /// The workspaces around the current one, and the new one a swipe can create past each end.
    pub(crate) fn of(policy: &WindowManager) -> Self {
        let count = |count: usize| f64::from(u32::try_from(count).unwrap_or(u32::MAX));
        let creates = |side| f64::from(u8::from(policy.can_create_workspace(side)));
        let index = policy.workspace_index();
        Self {
            left: -(count(index) + creates(Side::Left)),
            right: count(policy.workspaces().len() - 1 - index) + creates(Side::Right),
        }
    }
    /// `offset`, giving way ever less past either limit.
    pub(crate) fn resist(self, offset: f64) -> f64 {
        let limit = offset.clamp(self.left, self.right);
        let excess = offset - limit;
        limit + OVERSHOOT * excess / (excess.abs() + 0.5)
    }
}

impl WorkspaceSlide {
    /// Follows `policy`, gliding to its current workspace when that changed.
    pub(super) fn sync(&mut self, policy: &WindowManager, settings: &Animations, now: Instant) {
        let order = policy.workspaces();
        let current = policy.workspace();
        if self.row.is_empty() {
            self.current = current;
            self.row = order.to_vec();
        }
        if self.current == current && self.remaining == order {
            return;
        }
        self.row = with_removed(order, &self.row);
        if self.current != current {
            let view = self.offset.sample(now) + self.place(self.current);
            self.offset.set(view - self.place(current));
            self.offset
                .glide(0.0, WORKSPACE_SWITCH_DURATION, settings, now);
            self.current = current;
        }
        self.remaining = order.to_vec();
        self.settle(now);
    }
    /// The place of `workspace` in the row.
    fn place(&self, workspace: WorkspaceId) -> f64 {
        let index = self.row.iter().position(|id| *id == workspace);
        f64::from(u32::try_from(index.unwrap_or(0)).unwrap_or(u32::MAX))
    }
    /// How many output widths `workspace` is drawn to the right of its resting place, or `None`
    /// while it is out of view.
    pub(crate) fn displacement(&self, workspace: WorkspaceId, now: Instant) -> Option<f64> {
        if workspace != self.current && !self.row.contains(&workspace) {
            return None;
        }
        let displacement =
            self.place(workspace) - self.place(self.current) - self.offset.sample(now);
        (displacement.abs() < 1.0).then_some(displacement)
    }
    /// How far the view is from the current workspace, in workspaces.
    pub(crate) fn offset(&self, now: Instant) -> f64 {
        self.offset.sample(now)
    }
    /// Stops the view where it is for a swipe to move it on, and returns its offset.
    pub(crate) fn grab(&mut self, now: Instant) -> f64 {
        let offset = self.offset.sample(now);
        self.offset.set(offset);
        self.row.clone_from(&self.remaining);
        offset
    }
    /// Moves the view to `offset`, in workspaces from the current one.
    pub(crate) fn drag(&mut self, offset: f64) {
        self.offset.set(offset);
    }
    /// Lets the view glide back to the current workspace.
    pub(crate) fn release(&mut self, settings: &Animations, now: Instant) {
        self.offset
            .glide(0.0, WORKSPACE_SWITCH_DURATION, settings, now);
    }
    /// Whether the view glides at `now`. A swipe holding it still doesn't count.
    pub(super) fn is_gliding(&self, now: Instant) -> bool {
        self.offset.is_gliding(now)
    }
    /// Whether any workspace but the current one can show.
    pub(crate) fn is_displaced(&self, now: Instant) -> bool {
        self.offset.sample(now) != 0.0
    }
    /// Forgets removed workspaces once the view rests.
    pub(super) fn settle(&mut self, now: Instant) {
        if !self.is_displaced(now) && self.row != self.remaining {
            self.row.clone_from(&self.remaining);
        }
    }
    /// Ends a glide at once.
    pub(super) fn finish(&mut self) {
        self.offset.set(0.0);
        self.row.clone_from(&self.remaining);
    }
}

/// `order` with the workspaces of `row` that it lacks, each right of what it was right of.
pub(crate) fn with_removed(order: &[WorkspaceId], row: &[WorkspaceId]) -> Vec<WorkspaceId> {
    let mut merged = order.to_vec();
    let mut left = None;
    for id in row {
        if !order.contains(id) {
            let place = left.and_then(|left| merged.iter().position(|id| *id == left));
            merged.insert(place.map_or(0, |place| place + 1), *id);
        }
        left = Some(*id);
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_core::{OutputId, Rect, WindowId};

    const OUTPUT: OutputId = OutputId(1);

    struct Desk {
        policy: WindowManager,
        slide: WorkspaceSlide,
        now: Instant,
    }
    impl Desk {
        /// `count` workspaces with one window each, showing the first.
        fn new(count: usize) -> (Self, Vec<WorkspaceId>, Vec<WindowId>) {
            let mut policy = WindowManager::new(16);
            let area = Rect::new(0, 0, 1000, 800).unwrap();
            policy.add_output(OUTPUT, area).unwrap();
            let mut windows = Vec::new();
            for index in 0..count {
                if index > 0 {
                    assert!(policy.create_workspace(Side::Right));
                }
                windows.push(
                    policy
                        .create_window(OUTPUT, policy.workspace(), area)
                        .unwrap(),
                );
            }
            let row = policy.workspaces().to_vec();
            policy.switch_workspace(row[0]);
            let mut desk = Self {
                policy,
                slide: WorkspaceSlide::default(),
                now: Instant::now(),
            };
            desk.sync();
            (desk, row, windows)
        }
        fn sync(&mut self) {
            self.slide
                .sync(&self.policy, &Animations::default(), self.now);
        }
        fn at(&self, workspace: WorkspaceId) -> Option<f64> {
            self.slide.displacement(workspace, self.now)
        }
    }

    #[test]
    fn only_the_current_workspace_shows_at_rest() {
        let (desk, row, _) = Desk::new(3);
        assert_eq!(desk.at(row[0]), Some(0.0));
        assert_eq!((desk.at(row[1]), desk.at(row[2])), (None, None));
        assert!(!desk.slide.is_displaced(desk.now));
    }

    #[test]
    fn switching_starts_from_the_old_workspace_and_ends_on_the_new_one() {
        let (mut desk, row, _) = Desk::new(2);
        desk.policy.step_workspace(1);
        desk.sync();
        assert_eq!(desk.at(row[0]), Some(0.0));
        desk.now += WORKSPACE_SWITCH_DURATION / 4;
        let (old, new) = (desk.at(row[0]).unwrap(), desk.at(row[1]).unwrap());
        assert!((-1.0..0.0).contains(&old));
        assert!((new - old - 1.0).abs() < 1e-9, "they stay side by side");
        desk.now += WORKSPACE_SWITCH_DURATION;
        assert_eq!((desk.at(row[0]), desk.at(row[1])), (None, Some(0.0)));
    }

    #[test]
    fn the_slide_follows_the_easing_of_a_maximized_window() {
        let (mut desk, row, _) = Desk::new(2);
        desk.policy.step_workspace(1);
        desk.sync();
        let settings = Animations::default();
        for step in 1..10_u32 {
            let time = f64::from(step) / 10.0;
            let now = desk.now + WORKSPACE_SWITCH_DURATION.mul_f64(time);
            let left = desk.slide.displacement(row[1], now).unwrap();
            assert!((1.0 - left - super::super::ease(time, settings.curve)).abs() < 1e-6);
        }
    }

    #[test]
    fn a_swipe_that_ends_on_a_workspace_continues_from_the_finger() {
        let (mut desk, row, _) = Desk::new(2);
        desk.slide.grab(desk.now);
        desk.slide.drag(0.6);
        let seen = desk.at(row[1]).unwrap();
        desk.policy.step_workspace(1);
        desk.sync();
        assert!((desk.at(row[1]).unwrap() - seen).abs() < 1e-9);
    }

    #[test]
    fn a_removed_workspace_keeps_its_place_until_the_view_rests() {
        let (mut desk, row, windows) = Desk::new(3);
        desk.policy.switch_workspace(row[1]);
        desk.sync();
        desk.now += WORKSPACE_SWITCH_DURATION;
        desk.policy.remove_window(windows[1]).unwrap();
        desk.policy.switch_workspace(row[2]);
        desk.sync();
        assert_eq!(desk.policy.workspaces(), [row[0], row[2]]);
        assert_eq!(desk.at(row[0]), None, "it isn't where the removed one was");
        assert_eq!(desk.at(row[1]), Some(0.0));
        desk.now += WORKSPACE_SWITCH_DURATION;
        desk.slide.settle(desk.now);
        assert_eq!(desk.at(row[1]), None);
        assert_eq!(desk.at(row[2]), Some(0.0));
    }

    #[test]
    fn a_workspace_created_on_the_left_slides_in_from_there() {
        let (mut desk, row, _) = Desk::new(1);
        desk.policy.step_workspace(-1);
        desk.sync();
        desk.now += WORKSPACE_SWITCH_DURATION / 4;
        assert!(desk.at(row[0]).unwrap() > 0.0, "the old one leaves right");
    }

    #[test]
    fn a_workspace_inserted_between_two_slides_in_from_its_place() {
        let (mut desk, row, _) = Desk::new(3);
        let new = desk.policy.insert_workspace(1).unwrap();
        desk.sync();
        assert_eq!(desk.at(row[0]), Some(0.0));
        desk.now += WORKSPACE_SWITCH_DURATION / 4;
        let (old, inserted) = (desk.at(row[0]).unwrap(), desk.at(new).unwrap());
        assert!((inserted - old - 1.0).abs() < 1e-9, "they are neighbours");
        assert_eq!(desk.at(row[1]), None);
    }

    #[test]
    fn reordering_moves_the_neighbours_but_not_the_view() {
        let (mut desk, row, _) = Desk::new(3);
        assert!(desk.policy.move_workspace(row[0], 1));
        desk.sync();
        assert_eq!(desk.at(row[0]), Some(0.0));
        assert!(!desk.slide.is_displaced(desk.now));
        desk.slide.grab(desk.now);
        desk.slide.drag(-0.5);
        assert_eq!(desk.at(row[1]), Some(-0.5), "it is on the left now");
        assert_eq!(desk.at(row[2]), None);
    }

    #[test]
    fn a_swipe_reaches_one_new_workspace_past_a_used_end() {
        let (mut desk, _, _) = Desk::new(2);
        let reach = |desk: &Desk| {
            let reach = Reach::of(&desk.policy);
            (reach.left, reach.right)
        };
        assert_eq!(reach(&desk), (-1.0, 2.0));
        desk.policy.create_workspace(Side::Right);
        assert_eq!(reach(&desk), (-3.0, 0.0), "the empty end is the new one");
        let limits = Reach::of(&desk.policy);
        assert_eq!(limits.resist(-1.5), -1.5);
        let pulled = limits.resist(1.0);
        assert!(pulled > 0.0 && pulled < OVERSHOOT);
        assert!(limits.resist(5.0) > pulled);
    }
}
