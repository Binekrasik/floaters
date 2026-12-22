//! The rules every arrangement of enabled outputs must meet, in logical desktop pixels.
//!
//! The compositor enforces them and settings programs check them before offering a change.
//! Coordinates are `i64`, so no `i32` position plus a `u32` size overflows.

/// Shared edge, in logical pixels, that two neighbouring outputs need so the pointer can cross.
pub const MIN_SHARED_EDGE: i64 = 64;

/// The desktop area of one output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    /// Left edge.
    pub left: i64,
    /// Top edge.
    pub top: i64,
    /// First column past the right edge.
    pub right: i64,
    /// First row past the bottom edge.
    pub bottom: i64,
}

impl Area {
    /// The area of `width` by `height` pixels at `(x, y)`.
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            left: x.into(),
            top: y.into(),
            right: i64::from(x) + i64::from(width),
            bottom: i64::from(y) + i64::from(height),
        }
    }

    /// Whether the two share any pixel.
    pub const fn overlaps(self, other: Self) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }

    /// Length of the edge the two share, or 0 when they don't touch along one.
    pub fn shared_edge(self, other: Self) -> i64 {
        let span = |start: i64, end: i64, other_start: i64, other_end: i64| {
            (end.min(other_end) - start.max(other_start)).max(0)
        };
        if self.right == other.left || other.right == self.left {
            span(self.top, self.bottom, other.top, other.bottom)
        } else if self.bottom == other.top || other.bottom == self.top {
            span(self.left, self.right, other.left, other.right)
        } else {
            0
        }
    }

    /// Whether the two are neighbours the pointer can cross between.
    pub fn adjoins(self, other: Self) -> bool {
        self.shared_edge(other) >= MIN_SHARED_EDGE
    }
}

/// Whether any two of `areas` overlap.
pub fn any_overlap(areas: &[Area]) -> bool {
    areas
        .iter()
        .enumerate()
        .any(|(index, area)| areas.iter().skip(index + 1).any(|b| area.overlaps(*b)))
}

/// Whether the pointer can travel between all of `areas` through [adjoining](Area::adjoins) ones.
/// True for an empty arrangement and a single area.
pub fn is_connected(areas: &[Area]) -> bool {
    let mut unreached = areas.to_vec();
    let mut queue: Vec<Area> = unreached.pop().into_iter().collect();
    while let Some(current) = queue.pop() {
        queue.extend(unreached.extract_if(.., |area| current.adjoins(*area)));
    }
    unreached.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(x: i32, y: i32) -> Area {
        Area::new(x, y, 1920, 1080)
    }

    #[test]
    fn shared_edges_measure_contact() {
        let a = screen(0, 0);
        assert_eq!(a.shared_edge(screen(1920, 0)), 1080);
        assert_eq!(a.shared_edge(screen(1920, 1000)), 80);
        assert_eq!(a.shared_edge(screen(0, 1080)), 1920);
        assert_eq!(a.shared_edge(screen(-1920, -1080)), 0, "corner only");
        assert_eq!(a.shared_edge(screen(1921, 0)), 0, "a gap");
        assert!(a.overlaps(screen(1919, 0)));
        assert!(!a.overlaps(screen(1920, 0)));
    }

    #[test]
    fn connected_arrangements_need_64_pixels_of_edge() {
        assert!(is_connected(&[]));
        assert!(is_connected(&[screen(500, 500)]));
        assert!(is_connected(&[screen(0, 0), screen(1920, 1016)]));
        assert!(!is_connected(&[screen(0, 0), screen(1920, 1017)]));
        assert!(!is_connected(&[screen(0, 0), screen(3000, 0)]));
        // A chain is connected even though its ends don't touch.
        assert!(is_connected(&[
            screen(3840, 0),
            screen(0, 0),
            screen(1920, 0)
        ]));
    }

    #[test]
    fn overlaps_are_found_between_any_pair() {
        assert!(!any_overlap(&[screen(0, 0), screen(1920, 0)]));
        assert!(any_overlap(&[
            screen(0, 0),
            screen(1920, 0),
            screen(1000, 0)
        ]));
    }

    #[test]
    fn extreme_positions_do_not_overflow() {
        let far = Area::new(i32::MAX, i32::MAX, u32::MAX, u32::MAX);
        assert!(!far.overlaps(Area::new(i32::MIN, i32::MIN, 1, 1)));
        assert_eq!(far.shared_edge(far), 0);
    }
}
