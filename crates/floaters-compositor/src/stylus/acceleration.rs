//! Speed-dependent gain for stylus motion, which `stylus.acceleration` configures.
//!
//! The cursor follows the pen one to one at and above the curve's `threshold`. Below it the
//! cursor covers less ground than the pen, down to `min_gain` of the pen's motion at `floor` and
//! slower, so slow strokes get finer control. The cursor moves by the pen's scaled motion, so it
//! drifts from the pen's absolute position; each proximity entry puts it back under the pen.

use crate::config::schema::StylusAcceleration;
use smithay::utils::{Logical, Point};

/// The share of the pen's motion the cursor covers when the pen moves at `speed` logical pixels
/// per second: `min_gain` up to `floor`, a smoothstep up to 1 at `threshold`, then 1.
pub(super) fn gain(curve: &StylusAcceleration, speed: f64) -> f64 {
    if speed.is_nan() || speed >= curve.threshold {
        return 1.0;
    }
    let t = ((speed - curve.floor) / (curve.threshold - curve.floor)).clamp(0.0, 1.0);
    let eased = t * t * (3.0 - 2.0 * t);
    curve.min_gain + (1.0 - curve.min_gain) * eased
}

/// The pen's last position and smoothed speed, for scaling its next motion.
#[derive(Clone, Copy, Debug)]
pub(super) struct Accelerator {
    pen: Point<f64, Logical>,
    /// Event time of the last speed sample, in milliseconds.
    time: u32,
    /// Pen travel since the last speed sample, from events that share its millisecond.
    pending_distance: f64,
    /// Smoothed pen speed in logical pixels per second.
    speed: f64,
}

impl Accelerator {
    pub(super) fn new(pen: Point<f64, Logical>, time: u32) -> Self {
        Self {
            pen,
            time,
            pending_distance: 0.0,
            speed: 0.0,
        }
    }

    /// Records the pen at `pen` at event time `time` and returns where the cursor at `cursor`
    /// moves: by the pen's motion scaled by [`gain`] when `curve` is enabled, else onto the pen.
    pub(super) fn advance(
        &mut self,
        cursor: Point<f64, Logical>,
        pen: Point<f64, Logical>,
        time: u32,
        curve: &StylusAcceleration,
    ) -> Point<f64, Logical> {
        let delta = pen - self.pen;
        self.pen = pen;
        self.pending_distance += delta.x.hypot(delta.y);
        let elapsed = time.wrapping_sub(self.time);
        // Events within one millisecond have no measurable speed; their travel joins the next
        // sample. A clock that steps back wraps to a long gap, which reads as a pause.
        if elapsed > 0 {
            let elapsed = f64::from(elapsed);
            let sample = self.pending_distance * 1000.0 / elapsed;
            let weight = if curve.smoothing_ms > 0.0 {
                1.0 - (-elapsed / curve.smoothing_ms).exp()
            } else {
                1.0
            };
            self.speed += weight * (sample - self.speed);
            self.pending_distance = 0.0;
            self.time = time;
        }
        if !curve.enabled {
            return pen;
        }
        let gain = gain(curve, self.speed);
        (cursor.x + delta.x * gain, cursor.y + delta.y * gain).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled() -> StylusAcceleration {
        StylusAcceleration {
            enabled: true,
            ..StylusAcceleration::default()
        }
    }

    #[test]
    fn gain_slows_only_below_the_threshold() {
        let curve = enabled();
        let min = curve.min_gain;
        assert!((gain(&curve, 0.0) - min).abs() < f64::EPSILON);
        assert!((gain(&curve, curve.floor) - min).abs() < f64::EPSILON);
        assert!((gain(&curve, curve.threshold) - 1.0).abs() < f64::EPSILON);
        assert!((gain(&curve, curve.threshold * 10.0) - 1.0).abs() < f64::EPSILON);
        assert!((gain(&curve, f64::NAN) - 1.0).abs() < f64::EPSILON);
        let mut previous = gain(&curve, 0.0);
        for speed in 1..=300 {
            let next = gain(&curve, f64::from(speed));
            assert!(next >= previous, "gain falls at {speed} px/s");
            assert!((min..=1.0).contains(&next));
            previous = next;
        }
    }

    /// Moves the pen along x at `speed` logical pixels per second in 4 ms steps for `steps`
    /// events and returns the cursor's x.
    fn stroke(curve: &StylusAcceleration, speed: f64, steps: u32) -> f64 {
        let mut accelerator = Accelerator::new((0.0, 0.0).into(), 0);
        let mut cursor: Point<f64, Logical> = (0.0, 0.0).into();
        for step in 1..=steps {
            let pen = (speed * f64::from(step) * 0.004, 0.0).into();
            cursor = accelerator.advance(cursor, pen, step * 4, curve);
        }
        cursor.x
    }

    #[test]
    fn slow_strokes_cover_less_ground_and_fast_strokes_track_the_pen() {
        let curve = enabled();
        let slow = stroke(&curve, 20.0, 250);
        assert!(
            (slow - 20.0 * curve.min_gain).abs() < 0.01,
            "slow stroke ends at {slow}"
        );
        let fast = stroke(&curve, 1000.0, 250);
        assert!((fast - 1000.0).abs() < 1e-9, "fast stroke ends at {fast}");
    }

    #[test]
    fn the_curve_parameters_shape_the_stroke() {
        let curve = StylusAcceleration {
            min_gain: 0.5,
            smoothing_ms: 0.0,
            ..enabled()
        };
        let slow = stroke(&curve, 20.0, 250);
        assert!((slow - 10.0).abs() < 1e-9, "slow stroke ends at {slow}");
        let lower_threshold = StylusAcceleration {
            floor: 5.0,
            threshold: 10.0,
            ..curve
        };
        let tracked = stroke(&lower_threshold, 20.0, 250);
        assert!((tracked - 20.0).abs() < 1e-9, "stroke ends at {tracked}");
    }

    #[test]
    fn disabled_acceleration_puts_the_cursor_on_the_pen() {
        let curve = StylusAcceleration::default();
        assert!((stroke(&curve, 20.0, 250) - 20.0).abs() < 1e-9);
    }

    #[test]
    fn events_within_one_millisecond_count_toward_the_next_sample() {
        let curve = enabled();
        let mut accelerator = Accelerator::new((0.0, 0.0).into(), 0);
        let cursor = (0.0, 0.0).into();
        let _ = accelerator.advance(cursor, (1.0, 0.0).into(), 0, &curve);
        assert!(accelerator.speed.abs() < f64::EPSILON);
        let _ = accelerator.advance(cursor, (2.0, 0.0).into(), 1, &curve);
        assert!(accelerator.speed > 0.0);
        assert!(accelerator.pending_distance.abs() < f64::EPSILON);
    }
}
