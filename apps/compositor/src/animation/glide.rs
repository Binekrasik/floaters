//! A number that either follows a finger or eases to rest.
use super::ease;
use crate::config::schema::Animations;
use std::time::{Duration, Instant};

/// An animated value. Whatever moves it next, a finger or another glide, continues from what is
/// on screen, so interrupting it never jumps.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Glide {
    from: f64,
    to: f64,
    run: Option<Run>,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    started: Instant,
    duration: Duration,
    curve: [f64; 4],
}

impl Glide {
    pub(crate) const fn at(value: f64) -> Self {
        Self {
            from: value,
            to: value,
            run: None,
        }
    }
    pub(crate) fn sample(&self, now: Instant) -> f64 {
        let Some(run) = self.run else {
            return self.to;
        };
        let elapsed = now.saturating_duration_since(run.started).as_secs_f64();
        let progress = ease(elapsed / run.duration.as_secs_f64(), run.curve);
        self.from + (self.to - self.from) * progress
    }
    /// Where the value rests once nothing moves it.
    pub(crate) fn target(&self) -> f64 {
        self.to
    }
    /// Moves to `value` at once, ending a glide.
    pub(crate) fn set(&mut self, value: f64) {
        *self = Self::at(value);
    }
    /// Eases from the current value to `target` over `duration`, scaled as `settings` ask, or
    /// jumps there when they turn animations off.
    pub(crate) fn glide(
        &mut self,
        target: f64,
        duration: Duration,
        settings: &Animations,
        now: Instant,
    ) {
        self.glide_along(settings.curve, target, duration, settings, now);
    }
    /// [Glides](Self::glide) along `curve` instead of the configured one. A curve whose second or
    /// last number is outside 0 to 1 takes the value past its ends on the way.
    pub(crate) fn glide_along(
        &mut self,
        curve: [f64; 4],
        target: f64,
        duration: Duration,
        settings: &Animations,
        now: Instant,
    ) {
        let from = self.sample(now);
        let duration = duration.mul_f64(settings.duration_scale.max(0.0));
        let still = (from - target).abs() < f64::EPSILON;
        if still || !settings.enabled || duration.is_zero() {
            self.set(target);
            return;
        }
        *self = Self {
            from,
            to: target,
            run: Some(Run {
                started: now,
                duration,
                curve,
            }),
        };
    }
    /// Whether a glide is still running at `now`.
    pub(crate) fn is_gliding(&self, now: Instant) -> bool {
        self.run
            .is_some_and(|run| now.saturating_duration_since(run.started) < run.duration)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_glide_can_be_caught_and_redirected_without_a_jump() {
        let settings = Animations::default();
        let start = Instant::now();
        let mut value = Glide::at(0.0);
        value.glide(1.0, SECOND, &settings, start);
        let midway = start + Duration::from_millis(100);
        let seen = value.sample(midway);
        assert!(seen > 0.0 && seen < 1.0);
        value.glide(-1.0, SECOND, &settings, midway);
        assert!((value.sample(midway) - seen).abs() < 1e-9);
        assert!(value.is_gliding(midway));
        let end = midway + SECOND;
        assert!(!value.is_gliding(end));
        assert!((value.sample(end) + 1.0).abs() < 1e-9);
    }

    #[test]
    fn disabled_animations_jump() {
        let off = Animations {
            enabled: false,
            ..Animations::default()
        };
        let now = Instant::now();
        let mut value = Glide::at(0.0);
        value.glide(3.0, SECOND, &off, now);
        assert!(!value.is_gliding(now));
        assert!((value.sample(now) - 3.0).abs() < 1e-9);
    }
}
