//! Which windows of a workspace others hide, so that its miniature leaves them out.
use floaters_core::Rect;
use smithay::utils::{Physical, Rectangle};

/// Cells along each side of the desktop. Each is about as large as a pixel of a miniature.
const CELLS: i32 = 128;
/// How many translucent windows on top of each other hide what is behind them. At 80% opacity each,
/// 0.2% of it would shine through.
const LAYERS: usize = 4;

/// The parts of a desktop that windows cover, in cells. A cell counts once a single window covers
/// all of it.
pub(super) struct Covered {
    area: Rect,
    /// The cells of each row, one bit each, the leftmost lowest, that so many layers cover.
    rows: [[u128; LAYERS]; CELLS as usize],
}

impl Covered {
    pub(super) fn new(area: Rect) -> Self {
        Self {
            area,
            rows: [[0; LAYERS]; CELLS as usize],
        }
    }

    /// The first cell and the one after the last between `start` and `end`, measured from the
    /// desktop's edge, whose length is `length`. Cells in part inside count if `touched`.
    fn cells(start: i64, end: i64, length: u32, touched: bool) -> (u32, u32) {
        let length = i64::from(length.max(1));
        let cells = i64::from(CELLS);
        let down = |at: i64| (at * cells).div_euclid(length);
        let up = |at: i64| -(-at * cells).div_euclid(length);
        let (first, last) = if touched {
            (down(start), up(end))
        } else {
            (up(start), down(end))
        };
        let cell = |at: i64| u32::try_from(at.clamp(0, cells)).unwrap_or(0);
        (cell(first), cell(last))
    }

    /// The rows from the first to before the last of the cells of `rect`, and their columns.
    fn span(&self, rect: Rectangle<i32, Physical>, touched: bool) -> (u32, u32, u128) {
        let along = |at: i32, size: i32, origin: i32, length: u32| {
            let start = i64::from(at) - i64::from(origin);
            Self::cells(start, start + i64::from(size), length, touched)
        };
        let (left, right) = along(rect.loc.x, rect.size.w, self.area.x(), self.area.width());
        let (top, bottom) = along(rect.loc.y, rect.size.h, self.area.y(), self.area.height());
        let below = |cell: u32| 1_u128.checked_shl(cell).map_or(u128::MAX, |bit| bit - 1);
        let columns = if left < right {
            below(right) & !below(left)
        } else {
            0
        };
        (top, bottom, columns)
    }

    /// Covers `rect` with something opaque.
    pub(super) fn cover(&mut self, rect: Rectangle<i32, Physical>) {
        let (top, bottom, columns) = self.span(rect, false);
        for row in top..bottom {
            for layer in &mut self.rows[row as usize] {
                *layer |= columns;
            }
        }
    }

    /// Covers `rect` with something that may be translucent.
    pub(super) fn veil(&mut self, rect: Rectangle<i32, Physical>) {
        let (top, bottom, columns) = self.span(rect, false);
        for row in top..bottom {
            let mut added = columns;
            for layer in &mut self.rows[row as usize] {
                let deeper = *layer & added;
                *layer |= added;
                added = deeper;
            }
        }
    }

    /// Whether nothing of `rect` on the desktop shows, except maybe less than a cell along its
    /// edges. Windows that open in the same place share those, so none covers the cells there.
    pub(super) fn hides(&self, rect: Rectangle<i32, Physical>) -> bool {
        let (mut top, mut bottom, mut columns) = self.span(rect, false);
        if top >= bottom || columns == 0 {
            (top, bottom, columns) = self.span(rect, true);
        }
        (top..bottom).all(|row| self.rows[row as usize][LAYERS - 1] & columns == columns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn only_what_is_behind_opaque_things_is_hidden() {
        let mut covered = Covered::new(Rect::new(100, 0, 1920, 1080).unwrap());
        let window = rect(500, 300, 400, 300);
        assert!(!covered.hides(window));
        covered.cover(rect(400, 200, 400, 500));
        assert!(!covered.hides(window), "its right part shows");
        covered.cover(rect(780, 200, 300, 500));
        assert!(covered.hides(window), "two windows hide it together");
        assert!(!covered.hides(rect(500, 100, 400, 300)));
        assert!(!covered.hides(rect(370, 300, 100, 100)));
        covered.cover(rect(400, 200, 4, 500));
        assert!(!covered.hides(rect(1500, 900, 6, 4)), "tiny things show");
    }

    #[test]
    fn enough_translucent_windows_hide_what_is_behind_them() {
        let mut covered = Covered::new(Rect::new(0, 0, 1920, 1080).unwrap());
        let window = rect(500, 300, 400, 300);
        for _ in 1..LAYERS {
            covered.veil(rect(400, 200, 600, 500));
            assert!(!covered.hides(window));
        }
        covered.veil(rect(0, 0, 600, 1080));
        assert!(!covered.hides(window), "only its left part has enough");
        covered.veil(rect(400, 200, 600, 500));
        assert!(covered.hides(window));
    }

    #[test]
    fn the_whole_desktop_can_be_covered() {
        let area = Rect::new(-50, 20, 333, 777).unwrap();
        let mut covered = Covered::new(area);
        covered.cover(rect(-50, 20, 333, 777));
        assert!(covered.hides(rect(-50, 20, 333, 777)));
        assert!(covered.hides(rect(-500, -500, 3000, 3000)));
    }
}
