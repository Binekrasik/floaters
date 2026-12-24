//! Three-finger swipes on touchpads and touchscreens.
//!
//! A swipe isn't recognized and then played back. Once its axis is clear, the fingers hold the
//! animation itself: sideways the view over the workspaces, up and down the overview. It follows
//! them both ways, also when they catch it while it still moves. Lifting them lets it go to
//! where it was heading.
use crate::{animation::Reach, state::State};
use floaters_core::WorkspaceId;
use smithay::utils::{Logical, Point};
use std::{collections::VecDeque, time::Instant};

/// Fingers in a swipe.
pub(crate) const FINGERS: usize = 3;

/// Touchpad distance that moves the view by one workspace, and the one that opens the overview,
/// in libinput's unaccelerated units, which are the same on every touchpad.
const TOUCHPAD_WORKSPACE: f64 = 400.0;
const TOUCHPAD_OVERVIEW: f64 = 300.0;
/// Share of a touchscreen's height that opens the overview. Sideways the view stays under the
/// fingers, so a workspace is as far as the screen is wide.
const TOUCHSCREEN_OVERVIEW: f64 = 0.35;
/// How far the fingers move before the axis is decided. The animation starts from there, so
/// nothing jumps.
const TOUCHPAD_SLOP: f64 = 8.0;
const TOUCHSCREEN_SLOP: f64 = 12.0;
/// The movement that counts towards the speed at which the fingers lift, in milliseconds.
const SPEED_WINDOW: u32 = 100;
/// Fingers that rest this long before they lift, in milliseconds, have no speed.
const REST: u32 = 60;
/// How far ahead the speed carries the animation when it is let go, in milliseconds.
const PROJECTION: f64 = 150.0;

/// What the fingers move on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Surface {
    Touchpad,
    /// A screen of this logical size.
    Touchscreen {
        width: f64,
        height: f64,
    },
}
impl Surface {
    fn slop(self) -> f64 {
        match self {
            Self::Touchpad => TOUCHPAD_SLOP,
            Self::Touchscreen { .. } => TOUCHSCREEN_SLOP,
        }
    }
    fn workspace_distance(self) -> f64 {
        match self {
            Self::Touchpad => TOUCHPAD_WORKSPACE,
            Self::Touchscreen { width, .. } => width.max(1.0),
        }
    }
    fn overview_distance(self) -> f64 {
        match self {
            Self::Touchpad => TOUCHPAD_OVERVIEW,
            Self::Touchscreen { height, .. } => (height * TOUCHSCREEN_OVERVIEW).max(1.0),
        }
    }
}

/// What the fingers hold.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    /// Nothing until the axis is clear.
    Undecided,
    /// The view over the workspaces, whose offset counts from `current`.
    Workspaces { current: WorkspaceId },
    /// The overview, which was open before or not.
    Overview { was_open: bool },
}

/// A swipe in progress.
#[derive(Debug)]
pub(crate) struct Swipe {
    surface: Surface,
    held: Held,
    /// Movement while undecided.
    travel: Point<f64, Logical>,
    /// The position of what is held, in workspaces or as the overview's progress, as the
    /// fingers ask for it. It can lie past what is possible.
    position: f64,
    /// Recent positions with their event times in milliseconds, oldest first.
    recent: VecDeque<(u32, f64)>,
}

impl Swipe {
    fn new(surface: Surface) -> Self {
        Self {
            surface,
            held: Held::Undecided,
            travel: Point::default(),
            position: 0.0,
            recent: VecDeque::new(),
        }
    }
    fn hold(&mut self, held: Held, position: f64, time: u32) {
        self.held = held;
        self.position = position;
        self.recent.clear();
        self.recent.push_back((time, position));
    }
    fn advance(&mut self, distance: f64, time: u32) {
        self.position += distance;
        self.recent.push_back((time, self.position));
        while self.recent.len() > 2
            && self
                .recent
                .front()
                .is_some_and(|(at, _)| time.wrapping_sub(*at) > SPEED_WINDOW)
        {
            self.recent.pop_front();
        }
    }
    /// Where the held thing would drift to if it were let go at `time`.
    fn projected(&self, time: u32) -> f64 {
        let (Some((first, from)), Some((last, to))) = (self.recent.front(), self.recent.back())
        else {
            return self.position;
        };
        let elapsed = last.wrapping_sub(*first);
        if elapsed == 0 || time.wrapping_sub(*last) > REST {
            return self.position;
        }
        self.position + (to - from) / f64::from(elapsed) * PROJECTION
    }
    /// The workspace, counted from the current one, where the view comes to rest. However fast
    /// the fingers are, it goes no further than the next one in their direction.
    fn landing(&self, reach: Reach, time: u32) -> i32 {
        let position = self.position.clamp(reach.left, reach.right);
        let landing = self
            .projected(time)
            .clamp(position.floor(), position.ceil())
            .round();
        crate::input::rounded_i32(landing).unwrap_or(0)
    }
}

impl State {
    /// Fingers start a swipe, unless something modal covers the desktop.
    pub(crate) fn swipe_begin(&mut self, surface: Surface) {
        self.super_tap = None;
        self.abandon_swipe();
        if self.desktop_accepts_gestures() {
            self.swipe = Some(Swipe::new(surface));
        }
    }

    /// The fingers move by `delta`, in the units of their surface, at `time` in milliseconds.
    pub(crate) fn swipe_update(&mut self, delta: Point<f64, Logical>, time: u32) {
        if !delta.x.is_finite() || !delta.y.is_finite() {
            return;
        }
        if !self.desktop_accepts_gestures() {
            self.abandon_swipe();
            return;
        }
        let Some(swipe) = &mut self.swipe else {
            return;
        };
        match swipe.held {
            Held::Undecided => {
                swipe.travel += delta;
                let (x, y) = (swipe.travel.x.abs(), swipe.travel.y.abs());
                if x.hypot(y) >= swipe.surface.slop() {
                    self.take_hold(x > y, time);
                }
            }
            Held::Workspaces { current } => {
                if current != self.policy.workspace() {
                    // Something else switched the workspace, and the view is on its way there.
                    self.swipe = None;
                    return;
                }
                swipe.advance(-delta.x / swipe.surface.workspace_distance(), time);
                let offset = Reach::of(&self.policy).resist(swipe.position);
                self.animations.slide.drag(offset);
                self.request_redraw();
            }
            Held::Overview { .. } => {
                swipe.advance(-delta.y / swipe.surface.overview_distance(), time);
                let progress = swipe.position;
                self.drag_overview(progress);
            }
        }
    }

    /// Puts what the swipe moves along its axis into the fingers, as it is at this moment.
    fn take_hold(&mut self, sideways: bool, time: u32) {
        let now = Instant::now();
        let (held, position) = if sideways {
            self.close_shell_popups();
            let current = self.policy.workspace();
            (
                Held::Workspaces { current },
                self.animations.slide.grab(now),
            )
        } else {
            let was_open = self.overview.is_open();
            (Held::Overview { was_open }, self.grab_overview(now))
        };
        if let Some(swipe) = &mut self.swipe {
            swipe.hold(held, position, time);
        }
    }

    /// The fingers lift at `time`, or the device takes the swipe back when `cancelled`.
    pub(crate) fn swipe_end(&mut self, cancelled: bool, time: u32) {
        if cancelled || !self.desktop_accepts_gestures() {
            self.abandon_swipe();
            return;
        }
        let Some(swipe) = self.swipe.take() else {
            return;
        };
        match swipe.held {
            Held::Undecided => {}
            Held::Workspaces { current } => {
                if current != self.policy.workspace() {
                    return;
                }
                let steps = swipe.landing(Reach::of(&self.policy), time);
                if self.policy.step_workspace(steps) {
                    self.configure_windows();
                } else {
                    self.release_slide();
                }
            }
            Held::Overview { .. } => {
                if swipe.projected(time) >= 0.5 {
                    self.open_overview();
                } else {
                    self.close_overview();
                }
            }
        }
    }

    /// Lets what a swipe holds return to where it was.
    pub(crate) fn abandon_swipe(&mut self) {
        let Some(swipe) = self.swipe.take() else {
            return;
        };
        match swipe.held {
            Held::Undecided => {}
            Held::Workspaces { .. } => self.release_slide(),
            Held::Overview { was_open: true } => self.open_overview(),
            Held::Overview { was_open: false } => self.close_overview(),
        }
    }

    fn release_slide(&mut self) {
        let now = Instant::now();
        self.animations.release_slide(now);
        self.run_animations(now);
        self.request_redraw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REACH: Reach = Reach {
        left: -1.0,
        right: 2.0,
    };

    /// A swipe holding the workspaces that moved through `path`, given as times and positions.
    fn swipe(path: &[(u32, f64)]) -> Swipe {
        let mut swipe = Swipe::new(Surface::Touchpad);
        let held = Held::Workspaces {
            current: WorkspaceId(0),
        };
        swipe.hold(held, path[0].1, path[0].0);
        for step in path.windows(2) {
            swipe.advance(step[1].1 - step[0].1, step[1].0);
        }
        swipe
    }

    #[test]
    fn a_slow_swipe_lands_on_the_nearest_workspace() {
        let slow = |end| swipe(&[(0, 0.0), (1000, end / 2.0), (2000, end)]).landing(REACH, 2000);
        assert_eq!(slow(0.4), 0);
        assert_eq!(slow(0.6), 1);
        assert_eq!(slow(-0.6), -1);
        assert_eq!(slow(1.7), 2);
    }

    #[test]
    fn a_flick_lands_on_the_next_workspace_in_its_direction() {
        let flick = swipe(&[(0, 0.0), (20, 0.1), (40, 0.2)]);
        assert_eq!(flick.landing(REACH, 40), 1);
        let back = swipe(&[(0, 0.8), (20, 0.7), (40, 0.55)]);
        assert_eq!(back.landing(REACH, 40), 0, "it was on its way back");
        let hard = swipe(&[(0, 0.0), (10, 0.3)]);
        assert_eq!(hard.landing(REACH, 10), 1, "speed never skips one");
    }

    #[test]
    fn resting_before_lifting_forgets_the_speed() {
        let flick = swipe(&[(0, 0.0), (20, 0.1), (40, 0.2)]);
        assert_eq!(flick.landing(REACH, 40 + REST + 1), 0);
    }

    #[test]
    fn a_swipe_stays_within_reach() {
        let far = swipe(&[(0, 0.0), (100, 5.0)]);
        assert_eq!(far.landing(REACH, 100), 2);
        let nowhere = Reach {
            left: 0.0,
            right: 0.0,
        };
        assert_eq!(far.landing(nowhere, 100), 0);
    }
}
