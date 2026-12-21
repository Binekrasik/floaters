//! Validated logical geometry and client resize constraints.
//! Public constructors reject invalid dimensions before desktop policy consumes them.

use crate::PolicyError;

/// Positive rectangle in logical desktop coordinates, with representable right and bottom edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}
impl Rect {
    /// Validates dimensions and both far edges.
    ///
    /// # Errors
    /// Returns [`PolicyError::InvalidGeometry`] for zero dimensions or overflowing edges.
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Result<Self, PolicyError> {
        let w = i32::try_from(width).map_err(|_| PolicyError::InvalidGeometry)?;
        let h = i32::try_from(height).map_err(|_| PolicyError::InvalidGeometry)?;
        if w == 0 || h == 0 || x.checked_add(w).is_none() || y.checked_add(h).is_none() {
            return Err(PolicyError::InvalidGeometry);
        }
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }
    /// Left edge in logical pixels.
    pub fn x(self) -> i32 {
        self.x
    }
    /// Top edge in logical pixels.
    pub fn y(self) -> i32 {
        self.y
    }
    /// Width in logical pixels.
    pub fn width(self) -> u32 {
        self.width
    }
    /// Height in logical pixels.
    pub fn height(self) -> u32 {
        self.height
    }
    /// Tests a point without overflowing edge arithmetic.
    pub fn contains(self, x: f64, y: f64) -> bool {
        x >= f64::from(self.x)
            && y >= f64::from(self.y)
            && x < f64::from(self.x) + f64::from(self.width)
            && y < f64::from(self.y) + f64::from(self.height)
    }
    /// Whether the two rectangles share an area at least `least` wide and high.
    #[must_use]
    pub fn overlaps_by(self, other: Self, least: u32) -> bool {
        let shared = |a: i32, a_len: u32, b: i32, b_len: u32| {
            let end = (i64::from(a) + i64::from(a_len)).min(i64::from(b) + i64::from(b_len));
            end - i64::from(a.max(b)) >= i64::from(least.max(1))
        };
        shared(self.x, self.width, other.x, other.width)
            && shared(self.y, self.height, other.y, other.height)
    }
    /// Restricts size and position to a work area.
    #[must_use]
    #[expect(
        clippy::missing_panics_doc,
        reason = "private rectangle invariants prove conversions fit"
    )]
    pub fn constrained_to(self, area: Self) -> Self {
        let width = self.width.min(area.width);
        let height = self.height.min(area.height);
        let max_x = i64::from(area.x) + i64::from(area.width) - i64::from(width);
        let max_y = i64::from(area.y) + i64::from(area.height) - i64::from(height);
        Self {
            x: i32::try_from(i64::from(self.x).clamp(i64::from(area.x), max_x))
                .expect("bounded by valid area"),
            y: i32::try_from(i64::from(self.y).clamp(i64::from(area.y), max_y))
                .expect("bounded by valid area"),
            width,
            height,
        }
    }
}

/// Client size limits for floating geometry in logical pixels.
///
/// Floating windows may extend beyond output bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeConstraints {
    min_width: u32,
    min_height: u32,
    max_width: u32,
    max_height: u32,
}
impl Default for SizeConstraints {
    fn default() -> Self {
        Self {
            min_width: 1,
            min_height: 1,
            max_width: i32::MAX.unsigned_abs(),
            max_height: i32::MAX.unsigned_abs(),
        }
    }
}
impl SizeConstraints {
    /// Parses minimum and optional maximum dimensions. Zero minima mean one pixel.
    ///
    /// # Errors
    /// Returns [`PolicyError::InvalidSizeConstraints`] when a maximum is below its minimum
    /// or any dimension exceeds [`i32::MAX`].
    pub fn new(
        min_width: u32,
        min_height: u32,
        max_width: Option<u32>,
        max_height: Option<u32>,
    ) -> Result<Self, PolicyError> {
        let bound = i32::MAX.unsigned_abs();
        let constraints = Self {
            min_width: min_width.max(1),
            min_height: min_height.max(1),
            max_width: max_width.unwrap_or(bound),
            max_height: max_height.unwrap_or(bound),
        };
        if constraints.min_width > constraints.max_width
            || constraints.min_height > constraints.max_height
            || constraints.max_width > bound
            || constraints.max_height > bound
        {
            return Err(PolicyError::InvalidSizeConstraints);
        }
        Ok(constraints)
    }
    /// Minimum width and height.
    pub(crate) fn minimum(self) -> (u32, u32) {
        (self.min_width, self.min_height)
    }
    pub(crate) fn constrain(self, geometry: Rect, edge: ResizeEdge) -> Rect {
        let width = geometry.width.clamp(self.min_width, self.max_width);
        let height = geometry.height.clamp(self.min_height, self.max_height);
        let x = if edge.moves_left() {
            i64::from(geometry.x) + i64::from(geometry.width) - i64::from(width)
        } else {
            i64::from(geometry.x)
        };
        let y = if edge.moves_top() {
            i64::from(geometry.y) + i64::from(geometry.height) - i64::from(height)
        } else {
            i64::from(geometry.y)
        };
        let max_x = i64::from(i32::MAX) - i64::from(width);
        let max_y = i64::from(i32::MAX) - i64::from(height);
        Rect {
            x: i32::try_from(x.clamp(i64::from(i32::MIN), max_x))
                .expect("bounded by coordinate range"),
            y: i32::try_from(y.clamp(i64::from(i32::MIN), max_y))
                .expect("bounded by coordinate range"),
            width,
            height,
        }
    }

    pub(crate) fn fit_to(self, geometry: Rect, area: Rect) -> Rect {
        let limits = Self {
            min_width: self.min_width.min(area.width),
            min_height: self.min_height.min(area.height),
            max_width: self.max_width.min(area.width),
            max_height: self.max_height.min(area.height),
        };
        limits
            .constrain(geometry, ResizeEdge::BottomRight)
            .constrained_to(area)
    }
}

/// Grabbed resize edge. Size limits preserve the opposite edge where coordinates remain representable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeEdge {
    /// Upper edge.
    Top,
    /// Lower edge.
    Bottom,
    /// Left edge.
    Left,
    /// Right edge.
    Right,
    /// Upper left corner.
    TopLeft,
    /// Upper right corner.
    TopRight,
    /// Lower left corner.
    BottomLeft,
    /// Lower right corner.
    BottomRight,
}
impl ResizeEdge {
    fn moves_left(self) -> bool {
        matches!(self, Self::Left | Self::TopLeft | Self::BottomLeft)
    }
    fn moves_top(self) -> bool {
        matches!(self, Self::Top | Self::TopLeft | Self::TopRight)
    }
    /// Whether the edge includes the left, right, top and bottom side.
    pub(crate) fn sides(self) -> [bool; 4] {
        [
            self.moves_left(),
            matches!(self, Self::Right | Self::TopRight | Self::BottomRight),
            self.moves_top(),
            matches!(self, Self::Bottom | Self::BottomLeft | Self::BottomRight),
        ]
    }
    /// The edge made of the given left, right, top and bottom sides, or `None` without any.
    /// Left wins over right and top over bottom.
    pub(crate) fn from_sides(sides: [bool; 4]) -> Option<Self> {
        match sides {
            [true, _, true, _] => Some(Self::TopLeft),
            [true, _, _, true] => Some(Self::BottomLeft),
            [true, ..] => Some(Self::Left),
            [_, true, true, _] => Some(Self::TopRight),
            [_, true, _, true] => Some(Self::BottomRight),
            [_, true, ..] => Some(Self::Right),
            [_, _, true, _] => Some(Self::Top),
            [_, _, _, true] => Some(Self::Bottom),
            [false, false, false, false] => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_limits_keep_geometry_representable_at_coordinate_extremes() {
        let constraints = SizeConstraints::new(100, 100, Some(200), Some(200)).unwrap();
        for coordinate in [i32::MIN, i32::MAX - 1] {
            for edge in [ResizeEdge::TopLeft, ResizeEdge::BottomRight] {
                let requested = Rect::new(coordinate, coordinate, 1, 1).unwrap();
                let constrained = constraints.constrain(requested, edge);
                assert_eq!(constrained.width(), 100);
                assert_eq!(constrained.height(), 100);
                assert_eq!(
                    Rect::new(constrained.x(), constrained.y(), 100, 100).unwrap(),
                    constrained
                );
                assert_eq!(constraints.constrain(constrained, edge), constrained);
            }
        }
    }
}
