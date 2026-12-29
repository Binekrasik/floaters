//! A number that fingers can throw.
use crate::config::schema::Animations;
use std::{collections::VecDeque, time::Instant};

/// How fast a thrown value slows down, per second. It travels its speed divided by this.
const FRICTION: f64 = 3.2;
/// How fast a value is pulled to a place it has to be at, per second.
const PULL: f64 = 15.0;

/// A value that a finger holds, or that moves on by itself. Let go, it keeps its speed and slows
/// down, or bounces back to the nearest place it may rest at. Whatever takes it next continues
/// from what is on screen.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Momentum {
    /// The value while it is held or rests, or else where it was let go.
    value: f64,
    /// The smallest difference that shows, below which it has arrived.
    precision: f64,
    run: Option<Run>,
}

/// The way of a critically damped spring to `target`, which slows down like a sliding thing when the
/// speed is what takes it there.
#[derive(Clone, Copy, Debug)]
struct Run {
    started: Instant,
    /// Per second.
    speed: f64,
    target: f64,
    /// Per second.
    rate: f64,
}

impl Momentum {
    pub(crate) const fn at(value: f64, precision: f64) -> Self {
        Self {
            value,
            precision,
            run: None,
        }
    }

    /// The distance to the target and its change per second, before damping, and the damping.
    fn spring(&self, run: &Run, now: Instant) -> (f64, f64, f64) {
        let elapsed = now.saturating_duration_since(run.started).as_secs_f64();
        let offset = self.value - run.target;
        let drift = run.speed + run.rate * offset;
        (offset + drift * elapsed, drift, (-run.rate * elapsed).exp())
    }

    fn arrived(&self, run: &Run, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(run.started).as_secs_f64();
        let offset = self.value - run.target;
        let drift = run.speed + run.rate * offset;
        elapsed * run.rate > 1.0
            && (offset.abs() + drift.abs() * elapsed) * (-run.rate * elapsed).exp() < self.precision
    }

    pub(crate) fn sample(&self, now: Instant) -> f64 {
        match &self.run {
            None => self.value,
            Some(run) if self.arrived(run, now) => run.target,
            Some(run) => {
                let (offset, _, damping) = self.spring(run, now);
                run.target + offset * damping
            }
        }
    }

    /// The change per second at `now`.
    fn speed(&self, now: Instant) -> f64 {
        match &self.run {
            Some(run) if !self.arrived(run, now) => {
                let (offset, drift, damping) = self.spring(run, now);
                (drift - run.rate * offset) * damping
            }
            _ => 0.0,
        }
    }

    /// Where the value rests once nothing moves it.
    pub(crate) fn target(&self) -> f64 {
        self.run.map_or(self.value, |run| run.target)
    }

    pub(crate) fn is_moving(&self, now: Instant) -> bool {
        self.run.is_some_and(|run| !self.arrived(&run, now))
    }

    /// Puts it at `value` and holds it there.
    pub(crate) fn set(&mut self, value: f64) {
        *self = Self::at(value, self.precision);
    }

    /// Where it comes to rest by itself when it is let go with `speed`, per second.
    pub(crate) fn coast(&self, speed: f64, settings: &Animations, now: Instant) -> f64 {
        let scale = if settings.enabled {
            settings.duration_scale.max(0.0)
        } else {
            0.0
        };
        self.sample(now) + speed * scale / FRICTION
    }

    /// Lets go of it with `speed`, per second, to come to rest at `target`: where it would by
    /// itself, see [`Self::coast`], or where it has to be instead.
    pub(crate) fn throw(&mut self, speed: f64, target: f64, settings: &Animations, now: Instant) {
        let from = self.sample(now);
        let scale = settings.duration_scale.max(0.0);
        let freely = self.coast(speed, settings, now);
        let ahead = (target - from) * speed.signum();
        let rate = if (target - freely).abs() < f64::EPSILON {
            FRICTION
        } else if ahead > 0.0 {
            // As much pull as slows it down from the start instead of speeding it up first.
            (2.0 * speed.abs() * scale / ahead).clamp(FRICTION, PULL)
        } else {
            PULL
        };
        self.run_to(target, speed, rate, settings, now);
    }

    /// Moves it to `target`, from the speed it has.
    pub(crate) fn settle(&mut self, target: f64, settings: &Animations, now: Instant) {
        self.run_to(target, self.speed(now), PULL, settings, now);
    }

    fn run_to(&mut self, target: f64, speed: f64, rate: f64, settings: &Animations, now: Instant) {
        let from = self.sample(now);
        if !settings.enabled || settings.duration_scale <= 0.0 {
            self.set(target);
            return;
        }
        self.value = from;
        self.run = Some(Run {
            started: now,
            speed,
            target,
            rate: rate / settings.duration_scale,
        });
    }
}

/// The movement that counts towards the speed at which fingers lift, in milliseconds.
const SPEED_WINDOW: u32 = 100;
/// Fingers that rest this long before they lift, in milliseconds, have no speed.
const REST: u32 = 60;

/// How fast something that fingers hold moves.
#[derive(Clone, Debug, Default)]
pub(crate) struct Speed {
    /// Recent positions with their event times in milliseconds, oldest first.
    recent: VecDeque<(u32, f64)>,
}

impl Speed {
    /// Starts anew from `position`.
    pub(crate) fn begin(&mut self, position: f64, time: u32) {
        self.recent.clear();
        self.recent.push_back((time, position));
    }
    pub(crate) fn record(&mut self, position: f64, time: u32) {
        self.recent.push_back((time, position));
        while self.recent.len() > 2
            && self
                .recent
                .front()
                .is_some_and(|(at, _)| time.wrapping_sub(*at) > SPEED_WINDOW)
        {
            self.recent.pop_front();
        }
    }
    /// The change per millisecond when the fingers lift at `time`.
    pub(crate) fn at(&self, time: u32) -> f64 {
        let (Some((first, from)), Some((last, to))) = (self.recent.front(), self.recent.back())
        else {
            return 0.0;
        };
        let elapsed = last.wrapping_sub(*first);
        if elapsed == 0 || time.wrapping_sub(*last) > REST {
            return 0.0;
        }
        (to - from) / f64::from(elapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn path(value: &Momentum, start: Instant) -> Vec<f64> {
        (0..400)
            .map(|step| value.sample(start + Duration::from_millis(step * 10)))
            .collect()
    }

    #[test]
    fn a_thrown_value_keeps_its_speed_and_only_slows_down() {
        let settings = Animations::default();
        let start = Instant::now();
        let mut value = Momentum::at(100.0, 0.1);
        value.throw(
            1000.0,
            value.coast(1000.0, &settings, start),
            &settings,
            start,
        );
        assert!(
            (value.sample(start) - 100.0).abs() < 1e-9,
            "it doesn't jump"
        );
        let path = path(&value, start);
        assert!(
            (path[1] - path[0] - 10.0).abs() < 0.5,
            "it goes on as fast as it was"
        );
        for steps in path.windows(3) {
            assert!(steps[1] >= steps[0], "it doesn't turn back");
            assert!(steps[2] - steps[1] <= steps[1] - steps[0] + 0.11);
        }
        assert!((value.target() - 100.0 - 1000.0 / FRICTION).abs() < 1e-9);
        assert!(!value.is_moving(start + Duration::from_secs(4)));
    }

    #[test]
    fn it_ends_within_its_limits_without_speeding_up_on_the_way() {
        let settings = Animations::default();
        let start = Instant::now();
        for limit in [20.0, 100.0, 250.0, 310.0] {
            let mut value = Momentum::at(0.0, 0.1);
            value.throw(1000.0, limit, &settings, start);
            assert_eq!(value.target(), limit);
            let path = path(&value, start);
            let fastest = path
                .windows(2)
                .map(|step| (step[1] - step[0]).abs())
                .fold(0.0, f64::max);
            assert!(
                fastest <= 10.1,
                "limit {limit} pulls it at {fastest} per step"
            );
            assert_eq!(*path.last().unwrap(), limit);
        }
        let mut outside = Momentum::at(80.0, 0.1);
        outside.throw(0.0, 50.0, &settings, start);
        assert_eq!(outside.target(), 50.0);
    }

    #[test]
    fn a_new_target_keeps_the_speed() {
        let settings = Animations::default();
        let start = Instant::now();
        let mut value = Momentum::at(0.0, 0.001);
        value.settle(1.0, &settings, start);
        let midway = start + Duration::from_millis(60);
        let (seen, speed) = (value.sample(midway), value.speed(midway));
        assert!(seen > 0.0 && seen < 1.0 && speed > 0.0);
        value.settle(2.0, &settings, midway);
        assert!((value.sample(midway) - seen).abs() < 1e-9);
        assert!((value.speed(midway) - speed).abs() < 1e-9);
    }

    #[test]
    fn disabled_animations_jump_to_the_end() {
        let off = Animations {
            enabled: false,
            ..Animations::default()
        };
        let now = Instant::now();
        let mut value = Momentum::at(0.0, 0.1);
        assert_eq!(value.coast(1000.0, &off, now), 0.0);
        value.throw(1000.0, 40.0, &off, now);
        assert_eq!(value.sample(now), 40.0);
        assert!(!value.is_moving(now));
    }

    #[test]
    fn fingers_that_rest_before_they_lift_have_no_speed() {
        let mut speed = Speed::default();
        speed.begin(0.0, 0);
        speed.record(30.0, 10);
        speed.record(60.0, 20);
        assert!((speed.at(25) - 3.0).abs() < 1e-9);
        assert_eq!(speed.at(20 + REST + 1), 0.0);
    }
}
