//! Corners that stop the mouse where one screen continues into the next.
//!
//! A pointer thrown at a corner button, such as a maximized window's close button, would slip
//! onto the neighbouring screen. So the last [`REACH`] pixels of every edge, next to the screen's
//! corners, hold the pointer as an edge without a neighbour does.
use floaters_core::Rect;
use smithay::utils::{Logical, Point};

/// How far a corner reaches along both of its edges, in logical pixels.
const REACH: f64 = 30.0;

/// Where a motion crosses one of the edges it leads past.
struct Exit {
    /// The part of the motion that lies before the edge, from 0 to 1.
    time: f64,
    /// The last coordinate inside the area.
    inside: f64,
    /// The first coordinate past the edge.
    outside: f64,
}

impl Exit {
    /// The crossing of a motion between two coordinates on one axis, out of `min..=max`.
    fn find(from: f64, to: f64, (min, max): (f64, f64)) -> Option<Self> {
        let (inside, outside) = if to < min {
            (min, min - 1.0)
        } else if to > max {
            (max, max + 1.0)
        } else {
            return None;
        };
        Some(Self {
            time: ((inside - from) / (to - from)).clamp(0.0, 1.0),
            inside,
            outside,
        })
    }
}

/// Where a motion within `area`, from `from` to `to`, leads when the corners of `area` stop it.
/// It may still be outside of every screen. `is_screen` tells whether a point is on a screen.
pub(super) fn stop_at_corners(
    from: Point<f64, Logical>,
    to: Point<f64, Logical>,
    area: Rect,
    is_screen: impl Fn(Point<f64, Logical>) -> bool,
) -> Point<f64, Logical> {
    let span = |start: i32, length: u32| {
        let start = f64::from(start);
        (start, start + f64::from(length) - 1.0)
    };
    let (columns, rows) = (span(area.x(), area.width()), span(area.y(), area.height()));
    let near_corner =
        |value: f64, (min, max): (f64, f64)| value < min + REACH || value > max - REACH;
    // Where the motion is at `time` on one axis, sliding along an edge it has reached.
    let at = |time: f64, from: f64, to: f64, (min, max): (f64, f64)| {
        (from + (to - from) * time).clamp(min, max)
    };
    let sideways = Exit::find(from.x, to.x, columns).map(|exit| {
        let y = at(exit.time, from.y, to.y, rows);
        (exit, y, near_corner(y, rows))
    });
    let upright = Exit::find(from.y, to.y, rows).map(|exit| {
        let x = at(exit.time, from.x, to.x, columns);
        (exit, x, near_corner(x, columns))
    });
    // Once the pointer is on the next screen, the other edges of this one are behind it.
    if let (Some((side, y, side_stops)), Some((up, x, up_stops))) = (&sideways, &upright) {
        let leaves = if side.time <= up.time {
            !side_stops && is_screen((side.outside, *y).into())
        } else {
            !up_stops && is_screen((*x, up.outside).into())
        };
        if leaves {
            return to;
        }
    }
    let stopped = |exit: Option<(Exit, f64, bool)>, to: f64| match exit {
        Some((exit, _, true)) => exit.inside,
        _ => to,
    };
    (stopped(sideways, to.x), stopped(upright, to.y)).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1920x1080 screen with one of 1920x1200 to its right and one of 1920x1080 below it.
    fn screens() -> [Rect; 3] {
        [
            Rect::new(0, 0, 1920, 1080).unwrap(),
            Rect::new(1920, 0, 1920, 1200).unwrap(),
            Rect::new(0, 1080, 1920, 1080).unwrap(),
        ]
    }

    #[track_caller]
    fn check(screen: usize, from: (f64, f64), to: (f64, f64), expected: (f64, f64)) {
        let screens = screens();
        let stopped = stop_at_corners(from.into(), to.into(), screens[screen], |point| {
            screens.iter().any(|area| area.contains(point.x, point.y))
        });
        assert_eq!(stopped, expected.into(), "{from:?} to {to:?}");
    }

    #[test]
    fn corners_stop_the_mouse_for_30_pixels_along_both_edges() {
        for (y, stops) in [
            (0.0, true),
            (29.0, true),
            (30.0, false),
            (1049.0, false),
            (1050.0, true),
        ] {
            let x = if stops { 1919.0 } else { 1950.0 };
            check(0, (1900.0, y), (1950.0, y), (x, y));
        }
        for (x, stops) in [
            (0.0, true),
            (29.0, true),
            (30.0, false),
            (1889.0, false),
            (1890.0, true),
        ] {
            let y = if stops { 1079.0 } else { 1100.0 };
            check(0, (x, 1070.0), (x, 1100.0), (x, y));
        }
        // From the other side as well.
        check(1, (1925.0, 10.0), (1900.0, 10.0), (1920.0, 10.0));
        check(2, (10.0, 1085.0), (10.0, 1070.0), (10.0, 1080.0));
    }

    #[test]
    fn a_motion_inside_the_screen_is_left_alone() {
        check(0, (1900.0, 20.0), (1919.0, 0.0), (1919.0, 0.0));
    }

    #[test]
    fn a_mouse_thrown_at_a_corner_slides_into_it() {
        // Up along the top edge first, which ends in the corner.
        check(0, (1700.0, 50.0), (2000.0, -150.0), (1919.0, -150.0));
        // Into the corner between three screens.
        check(0, (1850.0, 1010.0), (1990.0, 1150.0), (1919.0, 1079.0));
        // The right edge first, well below the corner, onto the next screen.
        check(0, (1900.0, 500.0), (2400.0, -100.0), (2400.0, -100.0));
    }

    #[test]
    fn only_the_corners_of_the_screen_being_left_count() {
        // 1170 is near the taller screen's own corner, 1060 only near the smaller one's.
        check(1, (1930.0, 1060.0), (1910.0, 1060.0), (1910.0, 1060.0));
        check(1, (1930.0, 1175.0), (1910.0, 1175.0), (1920.0, 1175.0));
    }
}
