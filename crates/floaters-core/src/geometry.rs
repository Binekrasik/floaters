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
/// Output bounds take precedence when an output is smaller than the minimum size.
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
    pub(crate) fn constrain(self, geometry: Rect, area: Rect, edge: ResizeEdge) -> Rect {
        let width = geometry.width.clamp(
            self.min_width.min(area.width),
            self.max_width.min(area.width),
        );
        let height = geometry.height.clamp(
            self.min_height.min(area.height),
            self.max_height.min(area.height),
        );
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
        let max_x = i64::from(area.x) + i64::from(area.width) - i64::from(width);
        let max_y = i64::from(area.y) + i64::from(area.height) - i64::from(height);
        Rect {
            x: i32::try_from(x.clamp(i64::from(area.x), max_x)).expect("bounded by valid output"),
            y: i32::try_from(y.clamp(i64::from(area.y), max_y)).expect("bounded by valid output"),
            width,
            height,
        }
    }

    pub(crate) fn constrain_resize(self, geometry: Rect, area: Rect, edge: ResizeEdge) -> Rect {
        let mut left = i64::from(geometry.x);
        let mut top = i64::from(geometry.y);
        let mut right = left + i64::from(geometry.width);
        let mut bottom = top + i64::from(geometry.height);
        if edge.moves_left() {
            left = left.max(i64::from(area.x)).min(right - 1);
        } else {
            right = right
                .min(i64::from(area.x) + i64::from(area.width))
                .max(left + 1);
        }
        if edge.moves_top() {
            top = top.max(i64::from(area.y)).min(bottom - 1);
        } else {
            bottom = bottom
                .min(i64::from(area.y) + i64::from(area.height))
                .max(top + 1);
        }
        let bounded = Rect {
            x: i32::try_from(left).expect("resize stays inside requested geometry"),
            y: i32::try_from(top).expect("resize stays inside requested geometry"),
            width: u32::try_from(right - left).expect("positive width inside requested geometry"),
            height: u32::try_from(bottom - top).expect("positive height inside requested geometry"),
        };
        self.constrain(bounded, area, edge)
    }
}

/// Grabbed resize edge. Constraints preserve the opposite edge where output bounds allow it.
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
}
