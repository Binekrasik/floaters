//! The input that drags and zooms the plane with the cards.
//!
//! One finger, two fingers on a touchpad or the middle mouse button drag it. A finger that rests on
//! a card first picks that up instead. The wheel and two
//! fingers that move apart or together zoom it. Whatever takes hold of it stops it first. Three
//! fingers swipe instead, as everywhere on the desktop, and take over from fingers that held it.
use super::{Overview, State, layout::contains, output_at};
use crate::config::schema::Animations;
use floaters_core::{OutputId, WindowManager, WorkspaceId};
use smithay::{
    backend::input::{AxisSource, TouchSlot},
    utils::{Logical, Point},
};
use std::time::Instant;

/// How much one notch of the wheel zooms, and what the notch scrolls.
const NOTCH_ZOOM: f64 = 1.2;
const NOTCH: f64 = 15.0;
/// How far the plane is dragged, in logical pixels, until the strip is tucked away.
const TUCK_DISTANCE: f64 = 120.0;
/// Two fingers closer than this, in logical pixels, count as this far apart.
const NARROWEST_SPAN: f64 = 24.0;

/// What holds the plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holder {
    Button,
    Touchpad,
    Fingers,
}

/// Something that holds the plane of one workspace on one output.
#[derive(Clone, Copy, Debug)]
pub(super) struct Grasp {
    output: OutputId,
    workspace: WorkspaceId,
    holder: Holder,
    /// Where the pointer, the finger or the middle between two fingers is.
    at: Point<f64, Logical>,
    /// How far apart two fingers are.
    span: f64,
}

/// The middle between two fingers, and how far apart they are.
fn between_fingers(a: Point<f64, Logical>, b: Point<f64, Logical>) -> (Point<f64, Logical>, f64) {
    let apart = b - a;
    (
        a + apart.downscale(2.0),
        apart.x.hypot(apart.y).max(NARROWEST_SPAN),
    )
}

impl Overview {
    /// The output whose plane is at `point`, unless the strip covers it there.
    fn plane_at(
        &self,
        policy: &WindowManager,
        point: Point<f64, Logical>,
        now: Instant,
    ) -> Option<OutputId> {
        let output = output_at(policy, point)?;
        let covered = self
            .strips
            .get(&output)
            .is_some_and(|view| contains(view.strip.area(self.raised(view, now)), point));
        (!covered && self.canvases.contains_key(&(output, policy.workspace()))).then_some(output)
    }

    /// Whether the plane of `output` still moves from a throw.
    fn is_coasting(&self, policy: &WindowManager, output: OutputId, now: Instant) -> bool {
        self.canvases
            .get(&(output, policy.workspace()))
            .is_some_and(|canvas| canvas.is_moving(now))
    }

    /// Has `holder` take the plane of the current workspace on `output` at the point `at`.
    fn take_canvas(
        &mut self,
        policy: &WindowManager,
        output: OutputId,
        holder: Holder,
        (at, span): (Point<f64, Logical>, f64),
        now: Instant,
        time: u32,
    ) {
        let workspace = policy.workspace();
        if self.grasp.is_none()
            && let Some(canvas) = self.canvases.get_mut(&(output, workspace))
        {
            canvas.grab(now, time);
            self.press = None;
            self.hover = None;
            self.grasp = Some(Grasp {
                output,
                workspace,
                holder,
                at,
                span,
            });
        }
    }

    /// Moves the plane along from where it is held to `to`, magnified by `factor`. The strip gives
    /// way to the movement.
    fn drag_canvas(&mut self, to: Point<f64, Logical>, factor: f64, now: Instant, time: u32) {
        // Something carried needs the strip, to be dropped there.
        let gives_way = !self.is_carrying();
        let Some(grasp) = &mut self.grasp else {
            return;
        };
        let Some(canvas) = self.canvases.get_mut(&(grasp.output, grasp.workspace)) else {
            return;
        };
        canvas.drag(grasp.at, to, factor, time);
        let moved = to - grasp.at;
        grasp.at = to;
        if gives_way && let Some(view) = self.strips.get_mut(&grasp.output) {
            view.tuck(moved.x.hypot(moved.y) / TUCK_DISTANCE, now);
        }
    }

    /// Throws the plane with the speed it has at `time`.
    fn release_canvas(&mut self, time: u32, settings: &Animations, now: Instant) {
        if let Some(grasp) = self.grasp.take()
            && let Some(canvas) = self.canvases.get_mut(&(grasp.output, grasp.workspace))
        {
            canvas.release(time, settings, now);
        }
    }

    /// Lets go of the plane where it is.
    pub(super) fn drop_canvas(&mut self, settings: &Animations, now: Instant) {
        if let Some(grasp) = self.grasp.take()
            && let Some(canvas) = self.canvases.get_mut(&(grasp.output, grasp.workspace))
        {
            canvas.drop_hold(settings, now);
        }
    }

    /// Brings the strips back once the plane behind them is about to come to rest.
    pub(super) fn untuck_strips(&mut self, settings: &Animations, now: Instant) {
        for (output, view) in &mut self.strips {
            let rests = self
                .canvases
                .iter()
                .filter(|((shown, _), _)| shown == output)
                .all(|(_, canvas)| !canvas.is_held() && !canvas.is_travelling(now));
            if rests {
                view.untuck(settings, now);
            }
        }
    }

    /// Has the cards' pictures painted anew where zooming has come to rest. Returns whether any are.
    pub(super) fn follow_zooms(&mut self, now: Instant) -> bool {
        let mut repaints = false;
        for canvas in self.canvases.values_mut() {
            repaints |= canvas.follow_zoom(now);
        }
        repaints
    }
}

impl State {
    /// Whether the pointer drags the plane of the overview.
    pub(crate) fn drags_overview(&self) -> bool {
        self.overview
            .grasp
            .is_some_and(|grasp| grasp.holder == Holder::Button)
    }

    fn holds_overview(&self, holder: Holder) -> bool {
        self.overview
            .grasp
            .is_some_and(|grasp| grasp.holder == holder)
    }

    fn take_overview_canvas(
        &mut self,
        output: OutputId,
        holder: Holder,
        at: (Point<f64, Logical>, f64),
        now: Instant,
        time: u32,
    ) {
        self.overview
            .take_canvas(&self.policy, output, holder, at, now, time);
        self.overview.follow_press(self.animations.settings(), now);
        self.update_pointer_cursor();
        self.run_animations(now);
        self.request_redraw();
    }

    fn throw_overview_canvas(&mut self, now: Instant, time: u32) {
        self.overview
            .release_canvas(time, self.animations.settings(), now);
        self.update_pointer_cursor();
        self.follow_overview_aim(now);
        self.run_animations(now);
        self.request_redraw();
    }

    pub(super) fn hold_canvas_with_button(&mut self) {
        let (now, time) = (Instant::now(), self.clock.now().as_millis());
        let at = self.pointer_location;
        if self.overview.press.is_none()
            && !self.overview.is_carrying()
            && let Some(output) = self.overview.plane_at(&self.policy, at, now)
        {
            self.take_overview_canvas(output, Holder::Button, (at, 1.0), now, time);
        }
    }

    pub(super) fn drag_canvas_by_button(&mut self, now: Instant) {
        if self.drags_overview() {
            let time = self.clock.now().as_millis();
            self.overview
                .drag_canvas(self.pointer_location, 1.0, now, time);
            self.request_redraw();
        }
    }

    pub(super) fn release_canvas_from_button(&mut self) {
        if self.drags_overview() {
            self.throw_overview_canvas(Instant::now(), self.clock.now().as_millis());
        }
    }

    /// Handles scrolling over the overview, in logical pixels. The wheel zooms the plane and
    /// two fingers on a touchpad drag it, until they lift, which both distances being zero tells.
    /// Over the strip either scrolls that, also vertically, as most wheels have no other
    /// direction. Returns whether the open overview took it.
    pub(crate) fn overview_scroll(
        &mut self,
        source: AxisSource,
        distance: (f64, f64),
        time: u32,
    ) -> bool {
        if !self.overview.open {
            return false;
        }
        let (horizontal, vertical) = distance;
        if !horizontal.is_finite() || !vertical.is_finite() {
            return true;
        }
        let now = Instant::now();
        let at = self.pointer_location;
        let glides = matches!(source, AxisSource::Finger | AxisSource::Continuous);
        if glides && horizontal == 0.0 && vertical == 0.0 {
            if self.holds_overview(Holder::Touchpad) {
                self.throw_overview_canvas(now, time);
            }
            return true;
        }
        let plane = self.overview.plane_at(&self.policy, at, now);
        if glides && (plane.is_some() || self.holds_overview(Holder::Touchpad)) {
            if let Some(output) = plane {
                self.take_overview_canvas(output, Holder::Touchpad, (at, 1.0), now, time);
            }
            if self.holds_overview(Holder::Touchpad) {
                self.push_overview_canvas((-horizontal, -vertical).into(), 1.0, now, time);
            }
        } else if let Some(output) = plane {
            let factor = NOTCH_ZOOM.powf(-vertical / NOTCH);
            let workspace = self.policy.workspace();
            if let Some(canvas) = self.overview.canvases.get_mut(&(output, workspace)) {
                canvas.zoom_at(at, factor, self.animations.settings(), now);
            }
            self.overview_motion();
        } else if let Some(output) = output_at(&self.policy, at) {
            let along = if horizontal.abs() > vertical.abs() {
                horizontal
            } else {
                vertical
            };
            self.overview.scroll(output, along, now);
            self.overview_motion();
        }
        self.request_redraw();
        true
    }

    /// Moves the plane, held by a touchpad at the pointer, by `delta`.
    fn push_overview_canvas(
        &mut self,
        delta: Point<f64, Logical>,
        factor: f64,
        now: Instant,
        time: u32,
    ) {
        let Some(grasp) = &mut self.overview.grasp else {
            return;
        };
        // The fingers move while the pointer stays, so each movement starts from there again.
        grasp.at = self.pointer_location;
        let to = grasp.at + delta;
        self.overview.drag_canvas(to, factor, now, time);
        self.request_redraw();
    }

    /// Fingers rest on the touchpad, which stops a plane that was thrown.
    pub(crate) fn overview_rest(&mut self, time: u32) {
        let now = Instant::now();
        if self.overview.open
            && let Some(output) = self
                .overview
                .plane_at(&self.policy, self.pointer_location, now)
            && self.overview.is_coasting(&self.policy, output, now)
        {
            let at = (self.pointer_location, 1.0);
            self.take_overview_canvas(output, Holder::Touchpad, at, now, time);
            self.throw_overview_canvas(now, time);
        }
    }

    /// Two fingers start to move apart or together on a touchpad.
    pub(crate) fn overview_pinch_begin(&mut self, time: u32) {
        let now = Instant::now();
        if self.overview.open
            && let Some(output) = self
                .overview
                .plane_at(&self.policy, self.pointer_location, now)
        {
            let at = (self.pointer_location, 1.0);
            self.take_overview_canvas(output, Holder::Touchpad, at, now, time);
        }
    }

    /// They moved by `delta` and are `scale` times as far apart as when they started.
    pub(crate) fn overview_pinch_update(
        &mut self,
        delta: Point<f64, Logical>,
        scale: f64,
        time: u32,
    ) {
        let valid = delta.x.is_finite() && delta.y.is_finite() && scale.is_finite() && scale > 0.0;
        if !valid || !self.holds_overview(Holder::Touchpad) {
            return;
        }
        let Some(grasp) = &mut self.overview.grasp else {
            return;
        };
        let factor = scale / std::mem::replace(&mut grasp.span, scale);
        self.push_overview_canvas(delta, factor, Instant::now(), time);
    }

    pub(crate) fn overview_pinch_end(&mut self, time: u32) {
        if self.holds_overview(Holder::Touchpad) {
            self.throw_overview_canvas(Instant::now(), time);
        }
    }

    /// Starts a tap with the first finger, or stops the plane with it if that still moves. A second
    /// finger beside it zooms.
    pub(crate) fn overview_touch_down(
        &mut self,
        slot: TouchSlot,
        point: Point<f64, Logical>,
        time: u32,
    ) {
        let now = Instant::now();
        let plane = self.overview.plane_at(&self.policy, point, now);
        let Some((_, first)) = self.overview.touch else {
            if self.overview.press.is_some()
                || self.overview.grasp.is_some()
                || self.overview.is_carrying()
            {
                return;
            }
            self.overview.touch = Some((slot, point));
            match plane.filter(|output| self.overview.is_coasting(&self.policy, *output, now)) {
                Some(output) => {
                    self.take_overview_canvas(output, Holder::Fingers, (point, 1.0), now, time);
                }
                None => self.overview_press(),
            }
            return;
        };
        if self.overview.second_touch.is_some()
            || plane.is_none()
            || self.overview.plane_at(&self.policy, first, now) != plane
            || self.overview.is_carrying()
        {
            return;
        }
        self.overview.second_touch = Some((slot, point));
        self.hold_canvas_with_fingers(now);
    }

    /// Has the fingers that touch the overview take the plane, or follows one that joins or leaves.
    pub(super) fn hold_canvas_with_fingers(&mut self, now: Instant) {
        let Some((_, first)) = self.overview.touch else {
            return;
        };
        let at = self
            .overview
            .second_touch
            .map_or((first, 1.0), |(_, second)| between_fingers(first, second));
        if let Some(grasp) = &mut self.overview.grasp {
            (grasp.at, grasp.span) = at;
        } else if let Some(output) = self.overview.plane_at(&self.policy, first, now) {
            let time = self.clock.now().as_millis();
            self.take_overview_canvas(output, Holder::Fingers, at, now, time);
        }
    }

    pub(crate) fn overview_touch_motion(
        &mut self,
        slot: TouchSlot,
        point: Point<f64, Logical>,
        time: u32,
    ) {
        let overview = &mut self.overview;
        let Some((_, position)) = [&mut overview.touch, &mut overview.second_touch]
            .into_iter()
            .flatten()
            .find(|(held, _)| *held == slot)
        else {
            return;
        };
        *position = point;
        if !self.holds_overview(Holder::Fingers) {
            self.overview_motion();
            return;
        }
        let Some((_, first)) = self.overview.touch else {
            return;
        };
        let (to, span) = self
            .overview
            .second_touch
            .map_or((first, 1.0), |(_, second)| between_fingers(first, second));
        let Some(grasp) = &mut self.overview.grasp else {
            return;
        };
        let factor = span / std::mem::replace(&mut grasp.span, span);
        self.overview.drag_canvas(to, factor, Instant::now(), time);
        self.request_redraw();
    }

    /// Completes a tap or throws the plane when the last finger lifts. One that stays after a
    /// second one goes on dragging it.
    pub(crate) fn overview_touch_up(&mut self, slot: TouchSlot, time: u32) {
        let now = Instant::now();
        let holds = |touch: Option<(TouchSlot, _)>| touch.is_some_and(|(held, _)| held == slot);
        if holds(self.overview.second_touch) {
            self.overview.second_touch = None;
            self.hold_canvas_with_fingers(now);
        } else if holds(self.overview.touch) {
            if let Some(remaining) = self.overview.second_touch.take() {
                self.overview.touch = Some(remaining);
                self.hold_canvas_with_fingers(now);
            } else if self.holds_overview(Holder::Fingers) {
                self.overview.touch = None;
                self.throw_overview_canvas(now, time);
            } else {
                self.overview_release();
                self.overview.touch = None;
                self.overview_motion();
            }
        }
    }
}
