//! The view over the endless plane that the cards of one workspace lie on.
//!
//! A view is the point of the plane in the middle of the output and how much it is magnified.
//! Fingers, the wheel and a dragging mouse button hold it directly, so what they touch stays under
//! them. Let go, it keeps its speed and slows down. It can go anywhere, but it comes back until
//! the middle of the output is over the cards again, so they can't get lost.
use super::{hand::Pose, layout::Plane};
use crate::{
    animation::{Momentum, Speed, VisualRect},
    config::schema::Animations,
};
use smithay::utils::{Logical, Point};
use std::time::Instant;

/// The smallest movements that show, in logical pixels and as a share of the size.
const PRECISION: f64 = 0.2;
const ZOOM_PRECISION: f64 = 0.0004;
/// The last part of a throw, in logical pixels, which takes as long as the rest of it.
const CRAWL: f64 = 40.0;
/// The farthest that fingers pull the view past its limits: as a share of the output's size, and
/// as the logarithm of a factor.
const GIVE: f64 = 0.15;
const ZOOM_GIVE: f64 = 0.3;
/// The magnification at which cards that fit in view anyway have to stay there, and how much
/// further in the view over any cards is free to go.
const GATHERED: f64 = 0.8;
const GATHERING: f64 = 1.8;
/// Size of all cards together when they are zoomed out the furthest, relative to the output.
const FURTHEST: f64 = 0.6;

/// `value`, giving way ever less past `lowest` and `highest`, by up to `give`.
fn strain(value: f64, (lowest, highest): (f64, f64), give: f64) -> f64 {
    let limit = value.clamp(lowest, highest);
    let excess = value - limit;
    limit + give * excess / (excess.abs() + give)
}

/// The value that [`strain`] turns into `strained`.
fn relax(strained: f64, (lowest, highest): (f64, f64), give: f64) -> f64 {
    let limit = strained.clamp(lowest, highest);
    let excess = strained - limit;
    limit + give * excess / (give - excess.abs()).max(give * 0.05)
}

/// What fingers ask for while they hold the view, before it gives way at its limits.
#[derive(Clone, Debug)]
struct Hold {
    x: f64,
    y: f64,
    /// As a logarithm, like all zooms here but the ones that say otherwise.
    zoom: f64,
    speeds: [Speed; 3],
}

/// Where the middle of the output may be on the plane: in an ellipse, as the cards form a circle.
#[derive(Clone, Copy, Debug)]
struct Reach {
    middle: Point<f64, Logical>,
    radii: (f64, f64),
    /// How far fingers pull it out of there at most.
    give: f64,
}
impl Reach {
    /// `at`, with its distance from the middle changed by `change`, which also gets how far the
    /// ellipse reaches in that direction.
    fn with_distance(
        &self,
        at: Point<f64, Logical>,
        change: impl FnOnce(f64, f64) -> f64,
    ) -> Point<f64, Logical> {
        let offset = at - self.middle;
        let distance = offset.x.hypot(offset.y);
        let share = (offset.x / self.radii.0.max(0.01)).hypot(offset.y / self.radii.1.max(0.01));
        if share <= 1.0 {
            return at;
        }
        self.middle + offset.upscale(change(distance, distance / share) / distance)
    }
    /// The nearest place in it towards its middle.
    fn within(&self, at: Point<f64, Logical>) -> Point<f64, Logical> {
        self.with_distance(at, |_, limit| limit)
    }
    fn strain(&self, at: Point<f64, Logical>) -> Point<f64, Logical> {
        self.with_distance(at, |distance, limit| {
            strain(distance, (0.0, limit), self.give)
        })
    }
    fn relax(&self, at: Point<f64, Logical>) -> Point<f64, Logical> {
        self.with_distance(at, |distance, limit| {
            relax(distance, (0.0, limit), self.give)
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct Canvas {
    plane: Plane,
    /// The point of the output that zooming leaves in place.
    pin: Point<f64, Logical>,
    /// The point of the plane that is at `pin`.
    x: Momentum,
    y: Momentum,
    zoom: Momentum,
    hold: Option<Hold>,
    /// Whether it was moved from where it first was, and stays there when cards come and go.
    moved: bool,
    /// The magnification that the cards' pictures are painted for.
    painted: f64,
}

impl Canvas {
    pub(super) fn new(plane: Plane) -> Self {
        let home = plane.middle;
        Self {
            pin: plane.middle,
            x: Momentum::at(home.x, PRECISION),
            y: Momentum::at(home.y, PRECISION),
            zoom: Momentum::at(0.0, ZOOM_PRECISION),
            hold: None,
            moved: false,
            painted: 1.0,
            plane,
        }
    }

    /// Follows cards that come, go or change their places.
    pub(super) fn arrange(&mut self, plane: Plane, settings: &Animations, now: Instant) {
        if self.plane == plane {
            return;
        }
        let relocated = self.plane.middle != plane.middle;
        self.plane = plane;
        if relocated {
            *self = Self::new(self.plane);
        } else if self.hold.is_some() {
            // Whoever holds it brings it back within its new limits when they let go.
        } else if self.moved {
            self.come_to_rest(self.zoom.target(), settings, now);
        } else {
            self.go(self.plane.middle, 0.0, settings, now);
        }
    }

    /// How much the cards are magnified.
    pub(super) fn zoom(&self, now: Instant) -> f64 {
        self.zoom.sample(now).exp()
    }

    /// The magnification to paint the cards' pictures for. It only follows the zoom once that
    /// rests, as painting text takes longer than stretching it.
    pub(super) fn painted(&self) -> f64 {
        self.painted
    }

    /// The point of the plane in the middle of the output.
    fn centre(&self, now: Instant) -> Point<f64, Logical> {
        let from_pin = (self.plane.middle - self.pin).downscale(self.zoom(now));
        Point::from((self.x.sample(now), self.y.sample(now))) + from_pin
    }

    /// Where the view puts what is on the plane.
    pub(super) fn pose(&self, now: Instant) -> Pose {
        Pose::carrying(self.centre(now), self.plane.middle, self.zoom(now))
    }

    /// The point of the plane that shows at `point`.
    pub(super) fn point_at(&self, point: Point<f64, Logical>, now: Instant) -> Point<f64, Logical> {
        self.centre(now) + (point - self.plane.middle).downscale(self.zoom(now))
    }

    pub(super) fn is_held(&self) -> bool {
        self.hold.is_some()
    }

    /// Whether it moves on its own.
    pub(super) fn is_moving(&self, now: Instant) -> bool {
        self.x.is_moving(now) || self.y.is_moving(now) || self.zoom.is_moving(now)
    }

    /// Whether it still has some way to go, not counting the last crawl of a throw.
    pub(super) fn is_travelling(&self, now: Instant) -> bool {
        let left = |value: &Momentum| (value.target() - value.sample(now)).abs() * self.zoom(now);
        self.is_moving(now) && left(&self.x).max(left(&self.y)) > CRAWL
    }

    /// Lets the pictures follow the zoom when that rests. Returns whether they have to be painted.
    pub(super) fn follow_zoom(&mut self, now: Instant) -> bool {
        let zoom = self.zoom.target().exp();
        if self.is_held() || self.zoom.is_moving(now) || (self.painted - zoom).abs() < 1e-6 {
            return false;
        }
        self.painted = zoom;
        true
    }

    /// Where the middle of the output may be on the plane at `zoom`. It can be anywhere over the
    /// cards. Zooming out, more and more of them have to stay in view, until all do as soon as they
    /// fit.
    fn reach(&self, zoom: f64) -> Reach {
        let Plane { area, content, .. } = self.plane;
        let gathered = self.all_in_view().min(GATHERED.ln());
        let scattered = (gathered + GATHERING.ln()).min(0.0);
        let free = ((zoom - gathered) / (scattered - gathered)).clamp(0.0, 1.0);
        let along = |length: f64, size: f64| {
            let within = ((size / zoom.exp() - length) / 2.0).max(0.0);
            within + (length / 2.0 - within) * free
        };
        Reach {
            middle: (content.x + content.w / 2.0, content.y + content.h / 2.0).into(),
            radii: (along(content.w, area.w), along(content.h, area.h)),
            give: GIVE * area.w.min(area.h) / zoom.exp(),
        }
    }

    /// The zoom at which all cards just fit in view, or none where they do anyway.
    fn all_in_view(&self) -> f64 {
        let Plane { area, content, .. } = self.plane;
        (area.w / content.w).min(area.h / content.h).min(1.0).ln()
    }

    /// Lowest and highest zoom.
    fn zooms(&self) -> (f64, f64) {
        let Plane { area, card, .. } = self.plane;
        let closest = (area.w / card.0).min(area.h / card.1).max(1.0);
        (self.all_in_view() + FURTHEST.ln(), closest.ln())
    }

    /// Takes hold of the view where it is, which stops it.
    pub(super) fn grab(&mut self, now: Instant, time: u32) {
        if self.is_held() {
            return;
        }
        let zoom = self.zoom.sample(now);
        let centre = self.centre(now);
        let asked = self.reach(zoom).relax(centre);
        let mut hold = Hold {
            x: asked.x,
            y: asked.y,
            zoom: relax(zoom, self.zooms(), ZOOM_GIVE),
            speeds: Default::default(),
        };
        let values = [hold.x, hold.y, hold.zoom];
        for (speed, value) in hold.speeds.iter_mut().zip(values) {
            speed.begin(value, time);
        }
        self.hold = Some(hold);
        self.show_held();
    }

    /// Moves what is at `from` to `to` and magnifies it by `factor`, while the view is held.
    pub(super) fn drag(
        &mut self,
        from: Point<f64, Logical>,
        to: Point<f64, Logical>,
        factor: f64,
        time: u32,
    ) {
        let (zooms, middle) = (self.zooms(), self.plane.middle);
        let Some(hold) = &mut self.hold else {
            return;
        };
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let before = strain(hold.zoom, zooms, ZOOM_GIVE).exp();
        hold.zoom += factor.ln();
        let after = strain(hold.zoom, zooms, ZOOM_GIVE).exp();
        let shift = (from - middle).downscale(before) - (to - middle).downscale(after);
        hold.x += shift.x;
        hold.y += shift.y;
        let values = [hold.x, hold.y, hold.zoom];
        for (speed, value) in hold.speeds.iter_mut().zip(values) {
            speed.record(value, time);
        }
        self.moved = true;
        self.pin = to;
        self.show_held();
    }

    /// Shows what the hold asks for as far as the limits give way.
    fn show_held(&mut self) {
        let Some(hold) = &self.hold else {
            return;
        };
        let zoom = strain(hold.zoom, self.zooms(), ZOOM_GIVE);
        let centre = self.reach(zoom).strain((hold.x, hold.y).into());
        self.place(centre, zoom);
    }

    /// Puts the view over `centre` at once.
    fn place(&mut self, centre: Point<f64, Logical>, zoom: f64) {
        let pinned = centre + (self.pin - self.plane.middle).downscale(zoom.exp());
        self.x.set(pinned.x);
        self.y.set(pinned.y);
        self.zoom.set(zoom);
    }

    /// Lets go of the view, which keeps the speed it has at `time`.
    pub(super) fn release(&mut self, time: u32, settings: &Animations, now: Instant) {
        let Some(hold) = self.hold.take() else {
            return;
        };
        let [x, y, zoom] = hold.speeds.map(|speed| speed.at(time) * 1000.0);
        let (lowest, highest) = self.zooms();
        let level = self.zoom.coast(zoom, settings, now).clamp(lowest, highest);
        self.zoom.throw(zoom, level, settings, now);
        let freely = (
            self.x.coast(x, settings, now),
            self.y.coast(y, settings, now),
        );
        let rest = self.pinned_within(freely.into(), level);
        self.x.throw(x, rest.x, settings, now);
        self.y.throw(y, rest.y, settings, now);
    }

    /// Lets go of the view where it is.
    pub(super) fn drop_hold(&mut self, settings: &Animations, now: Instant) {
        if self.hold.take().is_some() {
            self.come_to_rest(self.zoom.target(), settings, now);
        }
    }

    /// The place for the point at the pin nearest to `pinned`, once the view is at `zoom`.
    fn pinned_within(&self, pinned: Point<f64, Logical>, zoom: f64) -> Point<f64, Logical> {
        let from_middle = (self.pin - self.plane.middle).downscale(zoom.exp());
        let centre = pinned - from_middle;
        // What needs no change isn't rounded either, as that would count as one.
        let rest = self.reach(zoom).within(centre);
        if rest == centre {
            pinned
        } else {
            rest + from_middle
        }
    }

    /// Goes to `zoom` around the pin, and to the nearest place within the limits there.
    fn come_to_rest(&mut self, zoom: f64, settings: &Animations, now: Instant) {
        let (lowest, highest) = self.zooms();
        let zoom = zoom.clamp(lowest, highest);
        self.zoom.settle(zoom, settings, now);
        let rest = self.pinned_within((self.x.target(), self.y.target()).into(), zoom);
        self.x.settle(rest.x, settings, now);
        self.y.settle(rest.y, settings, now);
    }

    /// Magnifies by `factor` around `point`.
    pub(super) fn zoom_at(
        &mut self,
        point: Point<f64, Logical>,
        factor: f64,
        settings: &Animations,
        now: Instant,
    ) {
        if self.is_held() || !factor.is_finite() || factor <= 0.0 {
            return;
        }
        if self.pin != point {
            // From here on this point stays in place.
            let pinned = self.point_at(point, now);
            self.pin = point;
            self.x.set(pinned.x);
            self.y.set(pinned.y);
        }
        self.moved = true;
        self.come_to_rest(self.zoom.target() + factor.ln(), settings, now);
    }

    /// Moves the view over `centre` at `zoom`.
    fn go(&mut self, centre: Point<f64, Logical>, zoom: f64, settings: &Animations, now: Instant) {
        let seen = self.centre(now);
        self.pin = self.plane.middle;
        self.x.set(seen.x);
        self.y.set(seen.y);
        self.zoom.settle(zoom, settings, now);
        self.x.settle(centre.x, settings, now);
        self.y.settle(centre.y, settings, now);
    }

    /// Moves the view just far enough that `card`, a rectangle on the plane, is in it.
    pub(super) fn reveal(&mut self, card: VisualRect, settings: &Animations, now: Instant) {
        if self.is_held() {
            return;
        }
        let zoom = self.zoom.target();
        let from_pin = (self.plane.middle - self.pin).downscale(zoom.exp());
        let into_view = |centre: f64, start: f64, length: f64, size: f64| {
            let reach = size / 2.0 / zoom.exp();
            let (first, last) = (start + length - reach, start + reach);
            if first <= last {
                centre.clamp(first, last)
            } else {
                start + length / 2.0
            }
        };
        let Plane { area, .. } = self.plane;
        let seen = (self.x.target() + from_pin.x, self.y.target() + from_pin.y);
        let centre: Point<f64, Logical> = (
            into_view(seen.0, card.x, card.w, area.w),
            into_view(seen.1, card.y, card.h, area.h),
        )
            .into();
        if (centre.x - seen.0).abs() > PRECISION || (centre.y - seen.1).abs() > PRECISION {
            self.moved = true;
            self.go(centre, zoom, settings, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{super::layout::plane, *};
    use floaters_core::Rect;
    use std::time::Duration;

    const LATER: Duration = Duration::from_secs(8);

    fn canvas(count: usize) -> Canvas {
        let output = Rect::new(0, 0, 1920, 1080).unwrap();
        Canvas::new(plane(output, count).1)
    }
    fn near(a: Point<f64, Logical>, b: Point<f64, Logical>) -> bool {
        (a.x - b.x).abs() < 0.5 && (a.y - b.y).abs() < 0.5
    }

    #[test]
    fn what_fingers_touch_stays_under_them() {
        let now = Instant::now();
        let mut canvas = canvas(200);
        let (from, to) = ((800.0, 300.0).into(), (900.0, 420.0).into());
        let touched = canvas.point_at(from, now);
        canvas.grab(now, 0);
        assert!(near(canvas.point_at(from, now), touched), "it doesn't jump");
        canvas.drag(from, to, 1.0, 10);
        assert!(near(canvas.point_at(to, now), touched));
        let pinched = canvas.point_at(to, now);
        canvas.drag(to, from, 1.3, 20);
        assert!(near(canvas.point_at(from, now), pinched));
        assert!((canvas.zoom(now) - 1.3).abs() < 1e-9);
    }

    #[test]
    fn a_flick_goes_on_and_a_view_let_go_at_rest_stays() {
        let settings = Animations::default();
        let now = Instant::now();
        let mut canvas = canvas(200);
        canvas.grab(now, 0);
        let at = |x: f64| Point::from((x, 400.0));
        canvas.drag(at(900.0), at(870.0), 1.0, 10);
        canvas.drag(at(870.0), at(840.0), 1.0, 20);
        let mut resting = canvas.clone();
        let released = canvas.centre(now);
        canvas.release(20, &settings, now);
        assert!(near(canvas.centre(now), released));
        assert!(canvas.centre(now + LATER).x > released.x + 300.0);
        resting.release(500, &settings, now);
        assert!(near(resting.centre(now + LATER), released));
    }

    #[test]
    fn the_cards_can_not_get_lost() {
        let settings = Animations::default();
        let now = Instant::now();
        for count in [1, 5, 300] {
            let mut canvas = canvas(count);
            canvas.grab(now, 0);
            for step in 0..200 {
                canvas.drag((0.0, 0.0).into(), (500.0, 300.0).into(), 0.9, step * 10);
            }
            let content = canvas.plane.content;
            let area = canvas.plane.area;
            let shown = canvas.pose(now).apply(content);
            assert!(
                shown.x < area.x + area.w && shown.y < area.y + area.h,
                "some of {count} cards stay in view even while pulled"
            );
            canvas.release(5000, &settings, now);
            let shown = canvas.pose(now + LATER).apply(content);
            assert!((canvas.zoom(now + LATER).ln() - canvas.zooms().0).abs() < 1e-3);
            assert!(shown.x >= area.x - 1.0 && shown.x + shown.w <= area.x + area.w + 1.0);
            assert!(shown.y >= area.y - 1.0 && shown.y + shown.h <= area.y + area.h + 1.0);
        }
    }

    #[test]
    fn zooming_out_until_all_cards_fit_brings_them_all_into_view() {
        let settings = Animations::default();
        let now = Instant::now();
        for count in [3, 300] {
            let mut canvas = canvas(count);
            canvas.reveal(plane_corner(&canvas), &settings, now);
            let corner = (200.0, 200.0).into();
            let out = canvas.all_in_view().min(GATHERED.ln());
            canvas.zoom_at(corner, out.exp(), &settings, now + LATER);
            let shown = canvas.pose(now + 2 * LATER).apply(canvas.plane.content);
            let area = canvas.plane.area;
            assert!(shown.x >= area.x - 1.0 && shown.x + shown.w <= area.x + area.w + 1.0);
            assert!(shown.y >= area.y - 1.0 && shown.y + shown.h <= area.y + area.h + 1.0);
        }
    }

    /// A card-sized rectangle in the last corner of the plane.
    fn plane_corner(canvas: &Canvas) -> VisualRect {
        let Plane { content, card, .. } = canvas.plane;
        VisualRect {
            x: content.x + content.w - card.0,
            y: content.y + content.h - card.1,
            w: card.0,
            h: card.1,
            opacity: 1.0,
        }
    }

    #[test]
    fn the_wheel_zooms_around_the_pointer_notch_by_notch() {
        let settings = Animations::default();
        let now = Instant::now();
        let mut canvas = canvas(200);
        let pointer = (1200.0, 500.0).into();
        let under = canvas.point_at(pointer, now);
        canvas.zoom_at(pointer, 1.2, &settings, now);
        let midway = now + Duration::from_millis(50);
        assert!(near(canvas.point_at(pointer, midway), under));
        let seen = canvas.zoom(midway);
        assert!(seen > 1.0 && seen < 1.2);
        canvas.zoom_at(pointer, 1.2, &settings, midway);
        assert!((canvas.zoom(midway) - seen).abs() < 1e-9);
        assert!(near(canvas.point_at(pointer, now + LATER), under));
        assert!((canvas.zoom(now + LATER) - 1.44).abs() < 1e-3);
        assert!((canvas.painted() - 1.0).abs() < 1e-9);
        assert!(!canvas.follow_zoom(midway), "it still zooms");
        assert!(canvas.follow_zoom(now + LATER));
        assert!((canvas.painted() - 1.44).abs() < 1e-3);
    }

    #[test]
    fn a_revealed_card_comes_into_view_and_one_in_view_moves_nothing() {
        let settings = Animations::default();
        let now = Instant::now();
        let output = Rect::new(0, 0, 1920, 1080).unwrap();
        let (slots, plane) = plane(output, 400);
        let mut canvas = Canvas::new(plane);
        canvas.reveal(slots[0].frame, &settings, now);
        assert!(!canvas.is_moving(now), "the first card is where it starts");
        for slot in [slots[399], slots[20], slots[200]] {
            canvas.reveal(slot.frame, &settings, now);
            let shown = canvas.pose(now + LATER).apply(slot.frame);
            let area = canvas.plane.area;
            assert!(shown.x >= area.x - 1.0 && shown.x + shown.w <= area.x + area.w + 1.0);
            assert!(shown.y >= area.y - 1.0 && shown.y + shown.h <= area.y + area.h + 1.0);
        }
    }

    #[test]
    fn straining_and_relaxing_undo_each_other() {
        let limits = (-10.0, 20.0);
        for value in [-60.0, -10.0, 3.0, 20.0, 24.0, 90.0] {
            let strained = strain(value, limits, 30.0);
            assert!(strained > -40.0 && strained < 50.0);
            assert!((relax(strained, limits, 30.0) - value).abs() < 1e-6);
        }
    }
}
