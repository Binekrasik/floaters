//! The workspaces in the strip: where each one is, how it slides in and out, and the space the
//! others make for one that is carried over them.
//!
//! While a workspace is carried, the others close up towards the button for a new one, which stays
//! where it is. Over the strip they leave a gap where the workspace would be dropped. Every
//! output shows the same row, so all strips do this, but only the one that the workspace was taken
//! from takes it back.
use super::{
    Hit, Overview,
    hand::{Carried, Hand},
    layout::{Strip, contains},
    output_at,
};
use crate::{
    animation::{Glide, Momentum, VisualRect, with_removed},
    config::schema::Animations,
};
use floaters_core::{OutputId, WindowManager, WorkspaceId};
use smithay::utils::{Logical, Point};
use std::time::{Duration, Instant};

/// How long workspaces take to make room for each other, before `animations.duration_scale`.
const REARRANGE_DURATION: Duration = Duration::from_millis(200);
/// How long a workspace takes from below the output to its place, before the same scale.
pub(super) const SLIDE_IN_DURATION: Duration = Duration::from_millis(350);
const SLIDE_OUT_DURATION: Duration = Duration::from_millis(250);
/// The curves of that. In, it goes past its place by 3% of the way and settles; more would take it
/// over the top of the strip. Out is the same backwards.
const SLIDE_IN_CURVE: [f64; 4] = [0.34, 1.3, 0.64, 1.0];
const SLIDE_OUT_CURVE: [f64; 4] = [0.36, 0.0, 0.66, -0.3];
/// How much of its way out a workspace still has ahead when the others close up over its place.
const NEARLY_GONE: f64 = 0.3;
/// How far below the output a workspace starts and ends, so that its outline is out of view too.
const BELOW_OUTPUT: f64 = 4.0;
/// Size of a carried workspace relative to its place, which leaves some of the gap visible.
const CARRIED_SIZE: f64 = 0.9;
/// How close to an end of the strip something carried scrolls it, and how fast, per second.
const SCROLL_EDGE: f64 = 64.0;
const EDGE_SCROLL_SPEED: f64 = 900.0;
/// Share of the way back to the button over which a refused new workspace fades into it.
const FADE_INTO_BUTTON: f64 = 0.25;

/// One workspace in the strip of one output.
pub(super) struct Miniature {
    pub(super) workspace: WorkspaceId,
    /// Its place in the row, counted from 1.
    pub(super) number: usize,
    /// Its left edge from the output's, before scrolling.
    place: Glide,
    /// From 0, below the output, to 1, in its place.
    presence: Glide,
    /// Whether the workspace is gone and it is on its way out.
    pub(super) leaves: bool,
}

/// One output's workspace strip.
pub(super) struct StripView {
    pub(super) strip: Strip,
    /// In the order of the row, then the ones that leave.
    pub(super) miniatures: Vec<Miniature>,
    button: Glide,
    pub(super) scroll: Glide,
    /// The lowest and the highest scroll position.
    scroll_range: (f64, f64),
    /// Whether something carried near an end scrolls it.
    edge_scrolls: bool,
    /// How far it made way for the plane being dragged behind it, from 0 to 1.
    tucked: Momentum,
}
impl StripView {
    fn new(strip: Strip) -> Self {
        Self {
            strip,
            miniatures: Vec::new(),
            button: Glide::default(),
            scroll: Glide::default(),
            scroll_range: (0.0, 0.0),
            edge_scrolls: false,
            tucked: Momentum::at(0.0, 0.002),
        }
    }
    /// How far it is up while the overview is `progress` of the way open. Tucked away, its top
    /// still shows.
    pub(super) fn raised(&self, progress: f64, now: Instant) -> f64 {
        progress * (1.0 - self.tucked.sample(now) * (1.0 - self.strip.peek()))
    }
    /// Tucks it away by `share` of the way more.
    pub(super) fn tuck(&mut self, share: f64, now: Instant) {
        self.tucked
            .set((self.tucked.sample(now) + share).clamp(0.0, 1.0));
    }
    /// Lets it come back, unless it is on its way.
    pub(super) fn untuck(&mut self, settings: &Animations, now: Instant) {
        if self.tucked.target() > 0.0 {
            self.tucked.settle(0.0, settings, now);
        }
    }
    /// Whether the row is longer than the strip.
    pub(super) fn overflows(&self) -> bool {
        self.scroll_range.0 < self.scroll_range.1
    }
    /// The place of `miniature`, whether it is there or not.
    pub(super) fn place(&self, miniature: &Miniature, progress: f64, now: Instant) -> VisualRect {
        self.strip.card(
            miniature.place.sample(now) - self.scroll.sample(now),
            progress,
        )
    }
    /// Where `miniature` is on its way between its place and below the output.
    pub(super) fn shown(&self, miniature: &Miniature, progress: f64, now: Instant) -> VisualRect {
        let place = self.place(miniature, progress, now);
        let area = self.strip.area(progress);
        let gone = area.y + area.h + BELOW_OUTPUT;
        VisualRect {
            y: gone + (place.y - gone) * miniature.presence.sample(now),
            ..place
        }
    }
    pub(super) fn button(&self, progress: f64, now: Instant) -> VisualRect {
        self.strip
            .button(self.button.sample(now) - self.scroll.sample(now), progress)
    }
    pub(super) fn miniature_of(&self, workspace: WorkspaceId) -> Option<&Miniature> {
        self.miniatures
            .iter()
            .find(|miniature| miniature.workspace == workspace && !miniature.leaves)
    }
    pub(super) fn is_gliding(&self, now: Instant) -> bool {
        self.scroll.is_gliding(now)
            || self.tucked.is_moving(now)
            || self.button.is_gliding(now)
            || self.miniatures.iter().any(|miniature| {
                miniature.place.is_gliding(now) || miniature.presence.is_gliding(now)
            })
    }
    /// Forgets workspaces that have finished sliding out.
    pub(super) fn drop_gone(&mut self, now: Instant) {
        self.miniatures
            .retain(|miniature| !miniature.leaves || miniature.presence.is_gliding(now));
    }
    fn scroll_to(&mut self, position: f64) {
        let (lowest, highest) = self.scroll_range;
        self.scroll.set(position.clamp(lowest, highest));
    }
    /// How many workspaces but `carried` have their middle left of `x`. It looks at where they
    /// come to rest, and they only ever move away from `x`, so the answer doesn't flicker.
    fn workspaces_left_of(&self, x: f64, carried: Option<WorkspaceId>, now: Instant) -> usize {
        let scroll = self.scroll.sample(now);
        self.miniatures
            .iter()
            .filter(|miniature| !miniature.leaves && Some(miniature.workspace) != carried)
            .filter(|miniature| {
                let rest = self.strip.card(miniature.place.target() - scroll, 1.0);
                rest.x + rest.w / 2.0 < x
            })
            .count()
    }

    /// Moves everything to where `row` has it, at once when the strip has just appeared.
    fn arrange(&mut self, row: &Row<'_>, output: OutputId, motion: &Motion<'_>) {
        let count = row.workspaces.len();
        let slots = row.slots();
        let (places, button) = self.strip.places(count, slots.len());
        let (rest_places, _) = self.strip.places(count, count);
        let mut old = std::mem::take(&mut self.miniatures);
        for (index, &workspace) in row.workspaces.iter().enumerate() {
            let slot = if row.held() == Some(workspace) {
                row.gap
            } else {
                slots.iter().position(|slot| *slot == Some(workspace))
            };
            let place = slot
                .and_then(|slot| places.get(slot))
                .or_else(|| rest_places.get(index))
                .copied()
                .unwrap_or(button);
            let known = old
                .iter()
                .position(|miniature| miniature.workspace == workspace);
            let mut miniature = match known {
                Some(known) => old.swap_remove(known),
                None => Miniature {
                    workspace,
                    number: 0,
                    place: Glide::at(place),
                    presence: Glide::at(f64::from(u8::from(row.flies_to(workspace, output)))),
                    leaves: false,
                },
            };
            // Without a gap the numbers stay, as a workspace dropped there returns to its place.
            miniature.number = 1 + row.gap.and(slot).unwrap_or(index);
            motion.rearrange(&mut miniature.place, place);
            let shows = !miniature.leaves && row.shows(workspace, output);
            motion.slide(&mut miniature.presence, shows);
            self.miniatures.push(miniature);
        }
        for mut miniature in old {
            miniature.leaves = true;
            motion.slide(&mut miniature.presence, false);
            self.miniatures.push(miniature);
        }
        motion.rearrange(&mut self.button, button);
        let first = places.first().copied().unwrap_or(button);
        self.scroll_range = (Strip::scroll_start(first), self.strip.scroll_limit(count));
    }
}

/// How a strip moves to a new arrangement.
struct Motion<'a> {
    /// Whether the strip has just appeared, so nothing in it moves.
    appears: bool,
    settings: &'a Animations,
    now: Instant,
}
impl Motion<'_> {
    fn rearrange(&self, glide: &mut Glide, target: f64) {
        if self.appears {
            glide.set(target);
        } else if (glide.target() - target).abs() > f64::EPSILON {
            glide.glide(target, REARRANGE_DURATION, self.settings, self.now);
        }
    }
    fn slide(&self, presence: &mut Glide, shows: bool) {
        let target = f64::from(u8::from(shows));
        if self.appears {
            presence.set(target);
        } else if (presence.target() - target).abs() > f64::EPSILON {
            let (duration, curve) = if shows {
                (SLIDE_IN_DURATION, SLIDE_IN_CURVE)
            } else {
                (SLIDE_OUT_DURATION, SLIDE_OUT_CURVE)
            };
            presence.glide_along(curve, target, duration, self.settings, self.now);
        }
    }
}

/// The row of workspaces around the one in hand.
struct Row<'a> {
    workspaces: &'a [WorkspaceId],
    /// The hand, if it carries a workspace or one flies back from it.
    hand: Option<Hand>,
    /// Where among the other workspaces the one in hand would be dropped.
    gap: Option<usize>,
}
impl Row<'_> {
    fn in_hand(&self) -> Option<WorkspaceId> {
        self.hand.and_then(|hand| hand.workspace())
    }
    /// The workspace that is carried, if it is in the row already.
    fn held(&self) -> Option<WorkspaceId> {
        self.hand
            .filter(Hand::is_held)
            .and_then(|hand| hand.workspace())
    }
    /// The workspaces that aren't carried, and `None` for the gap.
    fn slots(&self) -> Vec<Option<WorkspaceId>> {
        let held = self.held();
        let mut slots: Vec<_> = self
            .workspaces
            .iter()
            .filter(|id| Some(**id) != held)
            .map(|id| Some(*id))
            .collect();
        if let Some(gap) = self.gap {
            slots.insert(gap.min(slots.len()), None);
        }
        slots
    }
    /// Whether the hand brings `workspace` to the strip of `output`, so it doesn't slide in there.
    fn flies_to(&self, workspace: WorkspaceId, output: OutputId) -> bool {
        self.in_hand() == Some(workspace) && self.hand.is_some_and(|hand| hand.output == output)
    }
    /// Whether the strip of `output` shows `workspace`, in its place or in the hand.
    fn shows(&self, workspace: WorkspaceId, output: OutputId) -> bool {
        self.held() != Some(workspace) || self.flies_to(workspace, output)
    }
}

/// The workspace that is carried or flies back, as one frame shows it.
pub(super) struct CarriedMiniature {
    /// `None` for a new one, which isn't in the row yet.
    pub(super) workspace: Option<WorkspaceId>,
    pub(super) number: usize,
    /// The output it was taken from, whose windows it shows.
    pub(super) output: OutputId,
    pub(super) rect: VisualRect,
    /// How far the button has turned into a workspace, from 0 to 1.
    pub(super) shape: f64,
    /// How far it is lifted out of the strip, from 0 to 1.
    pub(super) lift: f64,
}

impl Overview {
    /// Follows the workspaces and outputs of `policy`, and what is carried over the strips.
    pub(super) fn sync_strips(
        &mut self,
        policy: &WindowManager,
        settings: &Animations,
        now: Instant,
    ) {
        let switched = self
            .shown_workspace
            .replace(policy.workspace())
            .is_some_and(|shown| shown != policy.workspace());
        self.strips
            .retain(|output, _| policy.output_bounds(*output).is_some());
        let order = policy.workspaces();
        self.row = if self.is_carrying() && self.in_hand().is_none() {
            // Places in the row have to mean the same as in the policy while one is dropped there.
            order.to_vec()
        } else {
            with_removed(order, &self.row)
        };
        let row = Row {
            workspaces: &self.row,
            hand: self.hand,
            gap: self.gap,
        };
        for output in policy.outputs() {
            let Some(bounds) = policy.output_bounds(output) else {
                continue;
            };
            let strip = Strip::new(bounds.into());
            let known = self
                .strips
                .remove(&output)
                .filter(|view| view.strip == strip);
            let motion = Motion {
                appears: known.is_none(),
                settings,
                now,
            };
            let mut view = known.unwrap_or_else(|| StripView::new(strip));
            view.arrange(&row, output, &motion);
            let revealed = view
                .miniature_of(policy.workspace())
                .filter(|_| switched || motion.appears)
                .map(|current| strip.scroll_to(current.place.target(), row.workspaces.len()));
            let (lowest, highest) = view.scroll_range;
            let scroll = revealed.unwrap_or_else(|| view.scroll.target());
            motion.rearrange(&mut view.scroll, scroll.clamp(lowest, highest));
            self.strips.insert(output, view);
        }
    }

    /// The place in the row of `workspace`, unless it is on its way out.
    pub(super) fn place_in_row(&self, workspace: WorkspaceId) -> Option<f64> {
        let view = self.strips.values().next()?;
        let index = view
            .miniatures
            .iter()
            .filter(|miniature| !miniature.leaves)
            .position(|miniature| miniature.workspace == workspace)?;
        u32::try_from(index).ok().map(f64::from)
    }

    /// Whether `workspace` is still on its way into the strips, by itself or from the hand.
    pub(super) fn is_settling(&self, workspace: WorkspaceId, now: Instant) -> bool {
        let flies = self.hand.is_some_and(|hand| {
            hand.workspace() == Some(workspace) && !hand.is_held() && hand.is_gliding(now)
        });
        flies
            || self
                .strips
                .values()
                .filter_map(|view| view.miniature_of(workspace))
                .any(|miniature| miniature.presence.is_gliding(now))
    }

    /// Starts the way out of workspaces that `policy` no longer has.
    pub(super) fn let_gone_workspaces_leave(
        &mut self,
        policy: &WindowManager,
        settings: &Animations,
        now: Instant,
    ) {
        let motion = Motion {
            appears: false,
            settings,
            now,
        };
        for miniature in self
            .strips
            .values_mut()
            .flat_map(|view| &mut view.miniatures)
            .filter(|miniature| !policy.workspaces().contains(&miniature.workspace))
        {
            miniature.leaves = true;
            motion.slide(&mut miniature.presence, false);
        }
    }

    /// Closes the row up over workspaces that are nearly out, and forgets the ones that are.
    pub(super) fn drop_gone_workspaces(
        &mut self,
        policy: &WindowManager,
        settings: &Animations,
        now: Instant,
    ) {
        let keeps_place = |workspace: &WorkspaceId| {
            !self
                .strips
                .values()
                .flat_map(|view| &view.miniatures)
                .any(|miniature| {
                    miniature.workspace == *workspace
                        && miniature.leaves
                        && miniature.presence.sample(now) <= NEARLY_GONE
                })
        };
        let before = self.row.len();
        self.row.retain(keeps_place);
        if self.row.len() < before {
            self.sync_strips(policy, settings, now);
        }
        for view in self.strips.values_mut() {
            view.drop_gone(now);
        }
    }

    /// Takes the workspace `hit` in the strip of `output`, or a new one from the button, from its
    /// place at the point `at`.
    pub(super) fn pick_up_workspace(
        &mut self,
        policy: &WindowManager,
        (hit, output): (Hit, OutputId),
        at: Point<f64, Logical>,
        settings: &Animations,
        now: Instant,
    ) {
        let Some(view) = self.strips.get(&output) else {
            return;
        };
        let raised = self.raised(view, now);
        let (carried, frame) = match hit {
            Hit::NewWorkspace => (Carried::NewWorkspace, view.button(raised, now)),
            Hit::Workspace(id) => {
                let Some(miniature) = view.miniature_of(id) else {
                    return;
                };
                let frame = view.place(miniature, raised, now);
                (Carried::Workspace(id), frame)
            }
            Hit::Window(_) | Hit::Close(_) | Hit::Strip | Hit::Outside => return,
        };
        self.hand = Some(Hand::take(
            carried,
            output,
            frame,
            at,
            CARRIED_SIZE,
            settings,
            now,
        ));
        self.press = None;
        // Its own place is the first gap, so nothing moves until it is carried elsewhere.
        self.gap = policy
            .workspaces()
            .iter()
            .position(|id| hit == Hit::Workspace(*id));
        self.sync_strips(policy, settings, now);
    }

    /// Opens a gap in the strips where the carried workspace would be dropped at `aim`, and
    /// closes the one it left. Returns whether that changed anything.
    pub(super) fn make_room(
        &mut self,
        policy: &WindowManager,
        aim: Option<Point<f64, Logical>>,
        settings: &Animations,
        now: Instant,
    ) -> bool {
        let gap = aim.and_then(|point| self.gap_at(policy, point, now));
        if self.gap == gap {
            return false;
        }
        self.gap = gap;
        self.sync_strips(policy, settings, now);
        true
    }

    fn gap_at(
        &self,
        policy: &WindowManager,
        point: Point<f64, Logical>,
        now: Instant,
    ) -> Option<usize> {
        let hand = self.hand.filter(Hand::is_held)?;
        let view = self.strips.get(&hand.output)?;
        let raised = self.raised(view, now);
        if output_at(policy, point) != Some(hand.output)
            || !contains(view.strip.area(raised), point)
        {
            return None;
        }
        let gap = view.workspaces_left_of(point.x, hand.workspace(), now);
        match hand.carried {
            Carried::Window(_) => None,
            Carried::Workspace(_) => Some(gap),
            Carried::NewWorkspace => (!contains(view.button(raised, now), point)
                && policy.can_insert_workspace(gap))
            .then_some(gap),
        }
    }

    /// Lets go of what is carried, which flies back to its place.
    pub(super) fn let_go(&mut self, policy: &WindowManager, settings: &Animations, now: Instant) {
        if let Some(hand) = &mut self.hand {
            hand.let_go(settings, now);
        }
        if self.is_showing() {
            self.gap = None;
            self.sync_strips(policy, settings, now);
        }
    }

    /// The workspace in hand, or `None` while there is a window or nothing in it.
    pub(super) fn carried_miniature(&self, now: Instant) -> Option<CarriedMiniature> {
        let hand = self.hand?;
        let view = self.strips.get(&hand.output)?;
        let raised = self.raised(view, now);
        let (hit, number, home) = match hand.carried {
            Carried::Window(_) => return None,
            Carried::Workspace(id) => {
                let miniature = view.miniature_of(id)?;
                let home = view.place(miniature, raised, now);
                (Hit::Workspace(id), miniature.number, home)
            }
            Carried::NewWorkspace => (Hit::NewWorkspace, 0, view.button(raised, now)),
        };
        let shape = hand.shape(now);
        let button_width = view.strip.button_width();
        let frame = VisualRect {
            w: button_width + (view.strip.miniature.0 - button_width) * shape,
            ..home
        };
        let pose = hand.pose(frame, now).after(self.pushed(hit, home, now));
        #[expect(clippy::cast_possible_truncation, reason = "opacities are f32")]
        let opacity = match hand.carried {
            Carried::NewWorkspace => (hand.reach(now) / FADE_INTO_BUTTON).clamp(0.0, 1.0) as f32,
            Carried::Window(_) | Carried::Workspace(_) => 1.0,
        };
        Some(CarriedMiniature {
            workspace: hand.workspace(),
            number,
            output: hand.output,
            rect: VisualRect {
                opacity,
                ..pose.apply(frame)
            },
            shape,
            lift: hand.lift(now),
        })
    }

    /// Scrolls a strip on its own while something carried is near one of its ends, so workspaces
    /// out of view can be reached.
    pub(super) fn scroll_at_edges(
        &mut self,
        policy: &WindowManager,
        point: Point<f64, Logical>,
        settings: &Animations,
        now: Instant,
    ) {
        let progress = self.progress(now);
        for (output, view) in &mut self.strips {
            let area = view.strip.area(view.raised(progress, now));
            let position = view.scroll.sample(now);
            let (lowest, highest) = view.scroll_range;
            let end = if output_at(policy, point) != Some(*output) || !contains(area, point) {
                None
            } else if point.x < area.x + SCROLL_EDGE {
                Some(lowest)
            } else if point.x > area.x + area.w - SCROLL_EDGE {
                Some(highest)
            } else {
                None
            };
            if let Some(end) = end {
                view.edge_scrolls = true;
                if (view.scroll.target() - end).abs() > f64::EPSILON {
                    let time = Duration::from_secs_f64((end - position).abs() / EDGE_SCROLL_SPEED);
                    view.scroll.glide(end, time, settings, now);
                }
            } else if std::mem::take(&mut view.edge_scrolls)
                && (lowest..=highest).contains(&position)
            {
                view.scroll.set(position);
            }
        }
    }

    /// Moves the strip of `output` by `distance`, following a finger or a wheel at once.
    pub(super) fn scroll(&mut self, output: OutputId, distance: f64, now: Instant) {
        if let Some(view) = self.strips.get_mut(&output) {
            view.scroll_to(view.scroll.sample(now) + distance);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{centre, open_overview};
    use super::*;
    use floaters_core::{Rect, Side};

    const OUTPUT: OutputId = OutputId(1);
    const SETTLED: Duration = Duration::from_secs(1);

    /// An overview of `count` workspaces with one window each, showing the first.
    fn overview(count: usize) -> (WindowManager, Overview, Vec<WorkspaceId>, Instant) {
        let (mut policy, mut overview, _, now) = open_overview();
        let place = Rect::new(0, 0, 300, 200).unwrap();
        while policy.workspaces().len() < count {
            policy.switch_workspace(*policy.workspaces().last().unwrap());
            assert!(policy.create_workspace(Side::Right));
            policy
                .create_window(OUTPUT, policy.workspace(), place)
                .unwrap();
        }
        policy.switch_workspace(policy.workspaces()[0]);
        overview.sync(&policy, &Animations::default(), now);
        let row = policy.workspaces().to_vec();
        (policy, overview, row, now + SETTLED)
    }
    fn place_of(overview: &Overview, id: WorkspaceId, now: Instant) -> Point<f64, Logical> {
        let view = &overview.strips[&OUTPUT];
        centre(view.place(view.miniature_of(id).unwrap(), 1.0, now))
    }
    fn button(overview: &Overview, now: Instant) -> Point<f64, Logical> {
        centre(overview.strips[&OUTPUT].button(1.0, now))
    }

    #[test]
    fn a_carried_workspace_opens_a_gap_where_it_would_be_dropped() {
        let settings = Animations::default();
        let (mut policy, mut overview, row, now) = overview(3);
        let start: Vec<_> = row.iter().map(|id| place_of(&overview, *id, now)).collect();
        let taken = (Hit::Workspace(row[0]), OUTPUT);
        overview.pick_up_workspace(&policy, taken, start[0], &settings, now);
        assert!(!overview.make_room(&policy, Some(start[0]), &settings, now));
        let later = now + SETTLED;
        assert_eq!(place_of(&overview, row[1], later), start[1]);

        let past_second = (start[1].x + 5.0, start[1].y).into();
        assert!(overview.make_room(&policy, Some(past_second), &settings, now));
        assert_eq!(overview.gap, Some(1));
        assert_eq!(place_of(&overview, row[1], later), start[0], "it gave way");
        assert_eq!(place_of(&overview, row[2], later), start[2]);

        // Away from the strip the others close up, and the button stays.
        let resting_button = button(&overview, now);
        let away = (start[1].x, 300.0).into();
        assert!(overview.make_room(&policy, Some(away), &settings, later));
        let later = later + SETTLED;
        assert_eq!(place_of(&overview, row[1], later), start[1]);
        assert_eq!(button(&overview, later), resting_button);

        overview.let_go(&policy, &settings, later);
        assert!(policy.move_workspace(row[0], 1));
        overview.sync(&policy, &settings, later);
        let numbers: Vec<_> = overview.strips[&OUTPUT]
            .miniatures
            .iter()
            .map(|miniature| (miniature.workspace, miniature.number))
            .collect();
        assert_eq!(numbers, [(row[1], 1), (row[0], 2), (row[2], 3)]);
    }

    #[test]
    fn a_resting_pointer_never_makes_the_gap_flicker() {
        let settings = Animations::default();
        let (mut policy, mut overview, row, now) = overview(4);
        let y = button(&overview, now).y;
        for (hit, beside_empty) in [
            (Hit::NewWorkspace, false),
            (Hit::Workspace(row[2]), false),
            (Hit::NewWorkspace, true),
        ] {
            if beside_empty {
                policy.insert_workspace(2).unwrap();
                overview.sync(&policy, &settings, now);
            }
            overview.pick_up_workspace(&policy, (hit, OUTPUT), (0.0, y).into(), &settings, now);
            for step in (0..1920_u32).chain((0..1920).rev()) {
                let point = Some((f64::from(step), y).into());
                overview.make_room(&policy, point, &settings, now);
                assert!(
                    !overview.make_room(&policy, point, &settings, now),
                    "{step}"
                );
            }
            overview.let_go(&policy, &settings, now);
        }
    }

    #[test]
    fn a_new_workspace_comes_out_of_a_button_that_stays() {
        let settings = Animations::default();
        let (mut policy, mut overview, row, now) = overview(3);
        let rest = button(&overview, now);
        overview.pick_up_workspace(&policy, (Hit::NewWorkspace, OUTPUT), rest, &settings, now);
        assert!(!overview.make_room(&policy, Some(rest), &settings, now));
        assert_eq!(overview.gap, None, "dropped on the button it goes back");
        let between = (place_of(&overview, row[1], now).x - 140.0, rest.y).into();
        assert!(overview.make_room(&policy, Some(between), &settings, now));
        assert_eq!(overview.gap, Some(1));
        for time in [0, 50, 100, 1000] {
            assert_eq!(button(&overview, now + Duration::from_millis(time)), rest);
        }

        let new = policy.insert_workspace(1).unwrap();
        let hand = overview.hand.as_mut().unwrap();
        hand.carried = Carried::Workspace(new);
        overview.let_go(&policy, &settings, now);
        let view = &overview.strips[&OUTPUT];
        let miniature = view.miniature_of(new).unwrap();
        assert_eq!(miniature.presence.sample(now), 1.0, "the hand brings it");

        // The empty workspace beside it already is the new one.
        let place = place_of(&overview, new, now + SETTLED);
        let taken = (Hit::NewWorkspace, OUTPUT);
        overview.pick_up_workspace(&policy, taken, rest, &settings, now);
        for x in [place.x - 20.0, place.x + 20.0] {
            overview.make_room(&policy, Some((x, place.y).into()), &settings, now);
            assert_eq!(overview.gap, None);
        }
    }

    #[test]
    fn workspaces_slide_in_from_below_the_output_and_back_out() {
        let settings = Animations::default();
        let (mut policy, mut overview, row, now) = overview(2);
        let new = policy.insert_workspace(1).unwrap();
        overview.sync(&policy, &settings, now);
        let shown = |overview: &Overview, now| {
            let view = &overview.strips[&OUTPUT];
            view.miniatures
                .iter()
                .find(|miniature| miniature.workspace == new)
                .map(|miniature| view.shown(miniature, 1.0, now))
        };
        let strip = overview.strips[&OUTPUT].strip;
        let area = strip.area(1.0);
        let start = shown(&overview, now).unwrap();
        assert!(start.y > area.y + area.h, "it starts below the output");
        for time in 0..350 {
            let shown = shown(&overview, now + Duration::from_millis(time)).unwrap();
            assert!(shown.y > area.y, "it stays in the strip");
            assert_eq!((shown.w, shown.h), strip.miniature);
            assert!(shown.opacity >= 1.0, "it doesn't fade");
        }

        let later = now + SETTLED;
        let place = shown(&overview, later).unwrap();
        policy.switch_workspace(row[0]);
        overview.sync(&policy, &settings, later);
        let second = place_of(&overview, row[1], later);
        overview.let_gone_workspaces_leave(&policy, &settings, later);
        assert_eq!(shown(&overview, later).unwrap().y, place.y);
        // Every step out is one of the steps in, backwards.
        for share in [0.1, 0.5, 0.9] {
            let leaving = shown(&overview, later + SLIDE_OUT_DURATION.mul_f64(share));
            let entering = {
                let mut presence = Glide::at(0.0);
                let duration = SLIDE_OUT_DURATION;
                presence.glide_along(SLIDE_IN_CURVE, 1.0, duration, &settings, now);
                presence.sample(now + duration.mul_f64(1.0 - share))
            };
            let gone = area.y + area.h + BELOW_OUTPUT;
            let expected = gone + (place.y - gone) * entering;
            assert!((leaving.unwrap().y - expected).abs() < 0.01);
        }
        let halfway = later + SLIDE_OUT_DURATION / 2;
        overview.drop_gone_workspaces(&policy, &settings, halfway);
        let settled = halfway + SETTLED;
        assert_eq!(place_of(&overview, row[1], settled), second, "not yet");
        let gone = later + SLIDE_OUT_DURATION;
        overview.drop_gone_workspaces(&policy, &settings, gone);
        assert_eq!(overview.strips[&OUTPUT].miniatures.len(), 2);
        assert!(place_of(&overview, row[1], gone + SETTLED).x < second.x);

        let off = Animations {
            enabled: false,
            ..settings
        };
        policy.insert_workspace(1).unwrap();
        overview.sync(&policy, &off, later);
        assert!(!overview.strips[&OUTPUT].is_gliding(later));
        policy.switch_workspace(row[0]);
        overview.sync(&policy, &off, later);
        overview.let_gone_workspaces_leave(&policy, &off, later);
        overview.drop_gone_workspaces(&policy, &off, later);
        assert_eq!(overview.strips[&OUTPUT].miniatures.len(), 2);
    }

    #[test]
    fn the_outline_waits_for_a_new_workspace_and_a_gone_one_for_the_outline() {
        let settings = Animations::default();
        let (mut policy, mut overview, row, mut now) = overview(2);
        let ms = Duration::from_millis;
        let new = policy.insert_workspace(1).unwrap();
        overview.sync(&policy, &settings, now);
        // The view starts one workspace to the left of the new one and glides there.
        overview.sync_outline(&policy, -1.0, &settings, now);
        now += SLIDE_IN_DURATION.saturating_sub(ms(1));
        overview.sequence_outline(&policy, 0.0, &settings, now);
        assert_eq!(overview.outline.offset(0.0, now), -1.0, "it waits");
        now += ms(1);
        overview.sequence_outline(&policy, 0.0, &settings, now);
        assert_eq!(overview.outline.offset(0.0, now), -1.0);
        assert!(overview.outline.offset(0.0, now + ms(50)) > -1.0, "it goes");
        now += SETTLED;
        assert_eq!(overview.outline.offset(0.0, now), 0.0);

        policy.switch_workspace(row[0]);
        overview.sync(&policy, &settings, now);
        overview.sync_outline(&policy, 1.0, &settings, now);
        let leaves = |overview: &Overview| {
            let view = &overview.strips[&OUTPUT];
            let gone = view.miniatures.iter().find(|one| one.workspace == new);
            gone.unwrap().leaves
        };
        overview.sequence_outline(&policy, 0.4, &settings, now);
        assert!(!leaves(&overview), "the outline is still on its way");
        assert_eq!(overview.row, [row[0], new, row[1]]);
        overview.sequence_outline(&policy, 0.0, &settings, now);
        assert!(leaves(&overview));
    }

    #[test]
    fn an_outline_that_waits_starts_from_there_when_the_view_turns_back() {
        let settings = Animations::default();
        let (mut policy, mut overview, row, now) = overview(2);
        policy.insert_workspace(1).unwrap();
        overview.sync(&policy, &settings, now);
        overview.sync_outline(&policy, -1.0, &settings, now);
        policy.switch_workspace(row[1]);
        overview.sync(&policy, &settings, now);
        overview.sync_outline(&policy, -1.5, &settings, now);
        assert_eq!(overview.outline.offset(-1.5, now), -2.0);
        assert_eq!(overview.outline.offset(0.0, now + SETTLED), 0.0);
    }

    #[test]
    fn a_long_strip_scrolls_while_a_card_is_near_its_end() {
        let settings = Animations::default();
        let (mut policy, mut overview, _, now) = open_overview();
        let place = Rect::new(0, 0, 300, 200).unwrap();
        while overview.strips[&OUTPUT].scroll_range.1 < EDGE_SCROLL_SPEED {
            policy.switch_workspace(*policy.workspaces().last().unwrap());
            policy.create_workspace(Side::Right);
            policy
                .create_window(OUTPUT, policy.workspace(), place)
                .unwrap_or_else(|error| panic!("{error:?}"));
            policy.switch_workspace(policy.workspaces()[0]);
            overview.sync(&policy, &settings, now);
        }
        let now = now + Duration::from_secs(1);
        let scroll = |overview: &Overview, now| overview.strips[&OUTPUT].scroll.sample(now);
        overview.scroll_at_edges(&policy, (1900.0, 1000.0).into(), &settings, now);
        let soon = now + Duration::from_millis(400);
        let scrolled = scroll(&overview, soon);
        assert!(scrolled > 0.0);
        overview.scroll_at_edges(&policy, (1910.0, 1000.0).into(), &settings, soon);
        assert!(scroll(&overview, soon + Duration::from_millis(100)) > scrolled);
        // Leaving the end stops it where it is.
        overview.scroll_at_edges(&policy, (960.0, 1000.0).into(), &settings, soon);
        assert!((scroll(&overview, soon + Duration::from_secs(1)) - scrolled).abs() < 1e-9);
    }
}
