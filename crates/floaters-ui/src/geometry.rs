//! A logical-pixel rectangle shared by layout and hit testing.
use gpui::{Bounds, Pixels, px};

/// A rectangle in logical pixels. Every value is whole and non-negative.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width; zero means an empty rectangle.
    pub width: u32,
    /// Height; zero means an empty rectangle.
    pub height: u32,
}

impl Rect {
    /// A rectangle from its edges and size.
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// The right edge, saturating at `u32::MAX`.
    pub const fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    /// The bottom edge, saturating at `u32::MAX`.
    pub const fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    /// Whether the rectangle has no area.
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Whether the point lies inside the rectangle; the right and bottom edges are outside.
    pub fn contains(self, x: f32, y: f32) -> bool {
        !self.is_empty()
            && x >= coordinate(self.x)
            && y >= coordinate(self.y)
            && x < coordinate(self.right())
            && y < coordinate(self.bottom())
    }

    /// The rectangle moved by `(dx, dy)` and clipped to non-negative space.
    #[must_use]
    pub fn offset(self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x.saturating_add_signed(dx),
            y: self.y.saturating_add_signed(dy),
            ..self
        }
    }

    /// The part of this rectangle inside `bounds`, empty at the nearest edge when they do not meet.
    #[must_use]
    pub fn clamped_to(self, bounds: Self) -> Self {
        let x = self.x.clamp(bounds.x, bounds.right());
        let y = self.y.clamp(bounds.y, bounds.bottom());
        Self {
            x,
            y,
            width: self.right().clamp(x, bounds.right()) - x,
            height: self.bottom().clamp(y, bounds.bottom()) - y,
        }
    }

    /// This rectangle reflected across a container `width` wide, for right-to-left layouts.
    #[must_use]
    pub const fn mirrored(self, width: u32) -> Self {
        Self {
            x: width.saturating_sub(self.right()),
            ..self
        }
    }

    /// The rectangle as GPUI bounds.
    pub fn to_bounds(self) -> Bounds<Pixels> {
        Bounds::new(
            gpui::point(px(coordinate(self.x)), px(coordinate(self.y))),
            gpui::size(px(coordinate(self.width)), px(coordinate(self.height))),
        )
    }
}

/// Converts a whole layout value to `f32`, exact for every coordinate a layout produces.
#[expect(
    clippy::cast_precision_loss,
    reason = "layout values stay far below f32's 2^24 exact integer range"
)]
pub fn coordinate(value: u32) -> f32 {
    value as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment_excludes_the_far_edges() {
        let rect = Rect::new(10, 20, 30, 40);
        assert!(rect.contains(10.0, 20.0));
        assert!(rect.contains(39.5, 59.5));
        assert!(!rect.contains(40.0, 30.0));
        assert!(!rect.contains(20.0, 60.0));
        assert!(!Rect::new(10, 20, 0, 40).contains(10.0, 20.0));
    }

    #[test]
    fn clamping_keeps_a_rectangle_inside_on_both_axes() {
        let bounds = Rect::new(10, 20, 30, 40);
        assert_eq!(
            Rect::new(0, 0, 100, 100).clamped_to(bounds),
            bounds,
            "shrinks to fit"
        );
        assert_eq!(
            Rect::new(15, 25, 5, 5).clamped_to(bounds),
            Rect::new(15, 25, 5, 5),
            "stays when already inside"
        );
        let outside = Rect::new(100, 100, 5, 5).clamped_to(bounds);
        assert!(outside.is_empty());
        assert!(outside.right() <= bounds.right() && outside.bottom() <= bounds.bottom());
    }

    #[test]
    fn mirroring_reflects_across_the_container() {
        assert_eq!(
            Rect::new(0, 3, 44, 9).mirrored(200),
            Rect::new(156, 3, 44, 9)
        );
        assert_eq!(Rect::new(192, 0, 8, 9).mirrored(200), Rect::new(0, 0, 8, 9));
    }

    #[test]
    fn offset_never_goes_negative() {
        assert_eq!(Rect::new(3, 4, 5, 6).offset(-10, 2), Rect::new(0, 6, 5, 6));
    }
}
