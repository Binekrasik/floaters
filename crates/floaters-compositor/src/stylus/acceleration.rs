//! Speed-dependent gain for stylus motion, which `stylus.acceleration` configures.
//!
//! The cursor follows the pen one to one at and above the curve's `threshold`. Below it the
//! cursor covers less ground than the pen, down to `min_gain` of the pen's motion at `floor` and
//! slower, so slow strokes get finer control. The cursor moves by the pen's scaled motion, so it
//! drifts from the pen's absolute position; each proximity entry puts it back under the pen.
//!
//! An absolute pen stops at the edge of the area its driver maps it to, which is usually an
//! output's edge. A cursor that trails the pen would stop short of that edge, so near the edge
//! the pen moves toward, the cursor catches up and reaches it together with the pen.

use crate::config::schema::StylusAcceleration;
use floaters_core::Rect;
use smithay::utils::{Logical, Point};

/// How far the cursor may trail the pen toward an output edge, as a share of the pen's own
/// distance to that edge. Once the trail reaches it, the cursor moves at 1 + this share of the
/// pen's motion until both reach the edge.
const EDGE_CATCH_UP: f64 = 0.5;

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
    /// `output` is the desktop area of the output under the pen, whose edges the cursor
    /// catches up to as [`reach_edges`] describes.
    pub(super) fn advance(
        &mut self,
        cursor: Point<f64, Logical>,
        pen: Point<f64, Logical>,
        time: u32,
        curve: &StylusAcceleration,
        output: Option<Rect>,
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
        let moved = (cursor.x + delta.x * gain, cursor.y + delta.y * gain).into();
        output.map_or(moved, |output| reach_edges(moved, pen, delta, output))
    }
}

/// Moves `cursor` ahead along each axis the pen moved on, so that it trails the pen by at most
/// [`EDGE_CATCH_UP`] of the pen's distance to the edge of `output` the pen moves toward.
///
/// When the pen reaches that edge the cursor does too. It only ever moves the cursor in the
/// pen's direction of motion, so the pen crossing onto another output doesn't snap it back.
fn reach_edges(
    cursor: Point<f64, Logical>,
    pen: Point<f64, Logical>,
    motion: Point<f64, Logical>,
    output: Rect,
) -> Point<f64, Logical> {
    let axis = |cursor: f64, pen: f64, motion: f64, start: i32, length: u32| {
        let start = f64::from(start);
        let end = start + f64::from(length);
        if motion > 0.0 {
            cursor.max(pen - EDGE_CATCH_UP * (end - pen).max(0.0))
        } else if motion < 0.0 {
            cursor.min(pen + EDGE_CATCH_UP * (pen - start).max(0.0))
        } else {
            cursor
        }
    };
    (
        axis(cursor.x, pen.x, motion.x, output.x(), output.width()),
        axis(cursor.y, pen.y, motion.y, output.y(), output.height()),
    )
        .into()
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
            cursor = accelerator.advance(cursor, pen, step * 4, curve, None);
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

    /// Moves the pen from `from` to `to` at 20 logical pixels per second in 4 ms steps over
    /// `output` and returns the cursor, which starts under the pen.
    fn slow_stroke_over(
        output: Rect,
        from: Point<f64, Logical>,
        to: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        let curve = enabled();
        let distance = (to.x - from.x).hypot(to.y - from.y);
        let steps = (distance / 20.0 / 0.004).ceil();
        let mut accelerator = Accelerator::new(from, 0);
        let mut cursor = from;
        let mut step = 0_u32;
        while f64::from(step) < steps {
            step += 1;
            let t = (f64::from(step) / steps).min(1.0);
            let pen = (from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t).into();
            cursor = accelerator.advance(cursor, pen, step * 4, &curve, Some(output));
        }
        cursor
    }

    #[test]
    fn the_cursor_reaches_the_edge_the_pen_reaches() {
        let output = Rect::new(-200, 100, 300, 200).unwrap();
        for (to, edge) in [
            ((100.0, 200.0), (100.0, 200.0)),
            ((-200.0, 200.0), (-200.0, 200.0)),
            ((-50.0, 100.0), (-50.0, 100.0)),
            ((-50.0, 300.0), (-50.0, 300.0)),
            ((100.0, 300.0), (100.0, 300.0)),
        ] {
            let cursor = slow_stroke_over(output, (-50.0, 200.0).into(), to.into());
            assert!(
                (cursor.x - edge.0).abs() < 1e-9 && (cursor.y - edge.1).abs() < 1e-9,
                "stroke to {to:?} ends at {cursor:?}"
            );
        }
    }

    #[test]
    fn slow_strokes_far_from_an_edge_stay_slow() {
        let output = Rect::new(0, 0, 4000, 4000).unwrap();
        let cursor = slow_stroke_over(output, (2000.0, 2000.0).into(), (2020.0, 2000.0).into());
        let min = enabled().min_gain;
        assert!(
            (cursor.x - (2000.0 + 20.0 * min)).abs() < 0.01,
            "stroke ends at {cursor:?}"
        );
    }

    #[test]
    fn catching_up_only_moves_the_cursor_along_the_pen() {
        let output = Rect::new(1000, 0, 1000, 1000).unwrap();
        // The cursor trails ahead of a pen that just crossed onto the output moving right.
        let cursor = reach_edges(
            (1040.0, 500.0).into(),
            (1001.0, 500.0).into(),
            (2.0, 0.0).into(),
            output,
        );
        assert_eq!(cursor, (1040.0, 500.0).into());
        // Trailing far behind near the right edge pulls it up to half the pen's distance.
        let cursor = reach_edges(
            (1500.0, 500.0).into(),
            (1900.0, 500.0).into(),
            (2.0, 0.0).into(),
            output,
        );
        assert_eq!(cursor, (1850.0, 500.0).into());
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
        let _ = accelerator.advance(cursor, (1.0, 0.0).into(), 0, &curve, None);
        assert!(accelerator.speed.abs() < f64::EPSILON);
        let _ = accelerator.advance(cursor, (2.0, 0.0).into(), 1, &curve, None);
        assert!(accelerator.speed > 0.0);
        assert!(accelerator.pending_distance.abs() < f64::EPSILON);
    }
}
