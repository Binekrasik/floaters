//! Arrangement math for enabled outputs in logical desktop pixels.
//!
//! A layout is valid when no two rectangles overlap and every rectangle reaches every other one
//! through shared edges at least [`MIN_SHARED_EDGE`] pixels long, the rule the compositor enforces
//! so the pointer can travel between all outputs. Everything here is pure and works on any
//! input: arithmetic runs in `i64` and results saturate to `i32`, so hostile positions from IPC
//! can't overflow.
use floaters_ipc::outputs::Transform;

/// Shortest common edge two neighbouring outputs need.
pub const MIN_SHARED_EDGE: i64 = 64;
/// Largest overscan percentage the math accepts; larger values are clamped.
const MAX_OVERSCAN: u8 = 40;

/// An output's place on the desktop, in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width, at least 1.
    pub width: i32,
    /// Height, at least 1.
    pub height: i32,
}

impl Rect {
    /// A `width` × `height` rectangle at `(x, y)`; sizes below 1 become 1.
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width: width.max(1),
            height: height.max(1),
        }
    }

    /// The same size with its corner at `(x, y)`.
    #[must_use]
    pub const fn at(self, x: i32, y: i32) -> Self {
        Self { x, y, ..self }
    }

    fn left(self) -> i64 {
        i64::from(self.x)
    }

    fn top(self) -> i64 {
        i64::from(self.y)
    }

    fn right(self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    fn bottom(self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    fn center(self) -> (i64, i64) {
        (
            self.left() + i64::from(self.width) / 2,
            self.top() + i64::from(self.height) / 2,
        )
    }

    /// The same size with its corner at `(x, y)`, saturated to `i32`.
    fn placed(self, x: i64, y: i64) -> Self {
        self.at(saturate(x), saturate(y))
    }
}

fn saturate(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(if value < 0 { i32::MIN } else { i32::MAX })
}

/// The logical size of an output showing a `width` × `height` mode: the mode less `overscan`
/// percent on every edge, turned by `transform`, divided by `scale`.
///
/// A scale that isn't finite and positive counts as 1. The result is at least 1 × 1.
pub fn logical_size(
    width: u32,
    height: u32,
    overscan: u8,
    transform: Transform,
    scale: f64,
) -> (i32, i32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let overscan = f64::from(overscan.min(MAX_OVERSCAN)) / 100.0;
    let shrink = |side: u32| {
        let side = f64::from(side);
        side - 2.0 * (side * overscan).round()
    };
    let (w, h) = (shrink(width), shrink(height));
    let (w, h) = match transform {
        Transform::Normal | Transform::Rotate180 => (w, h),
        Transform::Rotate90 | Transform::Rotate270 => (h, w),
    };
    (to_side(w / scale), to_side(h / scale))
}

/// Rounds a finite, non-negative length to a side of 1 to `i32::MAX`.
fn to_side(length: f64) -> i32 {
    let rounded = length.round().clamp(1.0, f64::from(i32::MAX));
    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamped to the i32 range above; NaN clamps to 1"
    )]
    let side = rounded as i32;
    side.max(1)
}

/// Whether `a` and `b` share any area.
pub fn overlaps(a: Rect, b: Rect) -> bool {
    a.left() < b.right() && b.left() < a.right() && a.top() < b.bottom() && b.top() < a.bottom()
}

/// How long the edge `a` and `b` share is, or 0 when they don't touch along an edge.
pub fn shared_edge(a: Rect, b: Rect) -> i64 {
    let span = |start_a: i64, end_a: i64, start_b: i64, end_b: i64| {
        (end_a.min(end_b) - start_a.max(start_b)).max(0)
    };
    if a.right() == b.left() || b.right() == a.left() {
        span(a.top(), a.bottom(), b.top(), b.bottom())
    } else if a.bottom() == b.top() || b.bottom() == a.top() {
        span(a.left(), a.right(), b.left(), b.right())
    } else {
        0
    }
}

/// Whether `a` and `b` are neighbours the pointer can cross between.
fn adjoins(a: Rect, b: Rect) -> bool {
    shared_edge(a, b) >= MIN_SHARED_EDGE
}

/// Whether `rects` neither overlap nor fall apart into groups the pointer can't cross between.
/// An empty layout and a single rectangle are valid.
pub fn is_valid(rects: &[Rect]) -> bool {
    for (i, a) in rects.iter().enumerate() {
        if rects.iter().skip(i + 1).any(|b| overlaps(*a, *b)) {
            return false;
        }
    }
    is_connected(rects)
}

fn is_connected(rects: &[Rect]) -> bool {
    let Some(first) = rects.first() else {
        return true;
    };
    let mut reached = vec![false; rects.len()];
    reached[0] = true;
    let mut queue = vec![*first];
    while let Some(current) = queue.pop() {
        for (index, other) in rects.iter().enumerate() {
            if !reached[index] && adjoins(current, *other) {
                reached[index] = true;
                queue.push(*other);
            }
        }
    }
    reached.into_iter().all(|reached| reached)
}

/// Moves every rectangle by the same amount so `rects[anchor]` sits at `(0, 0)`.
///
/// # Panics
/// Panics when `anchor` is out of bounds.
pub fn normalise(rects: &mut [Rect], anchor: usize) {
    let origin = rects[anchor];
    let (dx, dy) = (origin.left(), origin.top());
    for rect in rects {
        *rect = rect.placed(rect.left() - dx, rect.top() - dy);
    }
}

/// `moving` pulled onto the nearest edge of `others` within `threshold` pixels, separately along
/// each axis, so a dragged output lines up with its neighbours.
pub fn snap(moving: Rect, others: &[Rect], threshold: i64) -> Rect {
    let nearest = |start: i64, size: i64, edges: &mut dyn Iterator<Item = i64>| {
        edges
            .flat_map(|edge| [edge - start, edge - (start + size)])
            .filter(|delta| delta.abs() <= threshold)
            .min_by_key(|delta| delta.abs())
            .unwrap_or(0)
    };
    let dx = nearest(
        moving.left(),
        i64::from(moving.width),
        &mut others.iter().flat_map(|o| [o.left(), o.right()]),
    );
    let dy = nearest(
        moving.top(),
        i64::from(moving.height),
        &mut others.iter().flat_map(|o| [o.top(), o.bottom()]),
    );
    moving.placed(moving.left() + dx, moving.top() + dy)
}

/// Places `moving` along the outside of `other`, sliding along each side to the spots worth
/// trying: as close to where it is as the shared-edge rule allows, flush with either corner, and
/// just past each rectangle in `around`.
fn candidates(moving: Rect, other: Rect, around: &[Rect]) -> Vec<Rect> {
    let (w, h) = (i64::from(moving.width), i64::from(moving.height));
    let mut spots = Vec::new();
    // Along the left and right sides: x is fixed, y slides.
    let low = other.top() - h + MIN_SHARED_EDGE;
    let high = other.bottom() - MIN_SHARED_EDGE;
    if low <= high {
        let ys = [moving.top(), other.top(), other.bottom() - h]
            .into_iter()
            .chain(around.iter().flat_map(|r| [r.bottom(), r.top() - h]))
            .map(|y| y.clamp(low, high));
        for y in ys {
            spots.push(moving.placed(other.right(), y));
            spots.push(moving.placed(other.left() - w, y));
        }
    }
    // Along the top and bottom sides: y is fixed, x slides.
    let low = other.left() - w + MIN_SHARED_EDGE;
    let high = other.right() - MIN_SHARED_EDGE;
    if low <= high {
        let xs = [moving.left(), other.left(), other.right() - w]
            .into_iter()
            .chain(around.iter().flat_map(|r| [r.right(), r.left() - w]))
            .map(|x| x.clamp(low, high));
        for x in xs {
            spots.push(moving.placed(x, other.bottom()));
            spots.push(moving.placed(x, other.top() - h));
        }
    }
    spots
}

fn distance(a: Rect, b: Rect) -> i64 {
    let (dx, dy) = (a.left() - b.left(), a.top() - b.top());
    dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
}

/// The spot nearest to `moving` where it overlaps nothing in `placed` and adjoins one of them,
/// or `None` when `placed` is empty.
fn nearest_spot(moving: Rect, placed: &[Rect]) -> Option<Rect> {
    let fits = |spot: Rect| {
        placed.iter().all(|r| !overlaps(spot, *r)) && placed.iter().any(|r| adjoins(spot, *r))
    };
    let found = placed
        .iter()
        .flat_map(|other| candidates(moving, *other, placed))
        .filter(|spot| fits(*spot))
        .min_by_key(|spot| distance(*spot, moving));
    // Right of the rectangle reaching furthest right, flush with its top, overlaps nothing and
    // shares that rectangle's full height; it covers sizes too small for the sliding spots.
    found.or_else(|| {
        let rightmost = placed.iter().max_by_key(|r| r.right())?;
        Some(moving.placed(rightmost.right(), rightmost.top()))
    })
}

/// Moves rectangles until the layout is valid, keeping `rects[anchor]` in place and moving the
/// others as little as it can.
///
/// Rectangles join the anchor in order of distance from it. Each that overlaps the ones already
/// placed, or adjoins none of them, moves to the nearest spot that does.
///
/// # Panics
/// Panics when `anchor` is out of bounds.
pub fn repair(rects: &mut [Rect], anchor: usize) {
    let origin = rects[anchor].center();
    let mut order: Vec<usize> = (0..rects.len()).filter(|&i| i != anchor).collect();
    order.sort_by_key(|&i| {
        let (x, y) = rects[i].center();
        let (dx, dy) = (x - origin.0, y - origin.1);
        (
            dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy)),
            i,
        )
    });
    let mut placed = vec![rects[anchor]];
    for index in order {
        let rect = rects[index];
        let fits =
            placed.iter().all(|r| !overlaps(rect, *r)) && placed.iter().any(|r| adjoins(rect, *r));
        if !fits && let Some(spot) = nearest_spot(rect, &placed) {
            rects[index] = spot;
        }
        placed.push(rects[index]);
    }
}

/// The layout after the user drops `rects[moved]` where it is now.
///
/// A drop that leaves the layout valid stays. Otherwise the dropped rectangle springs to the
/// nearest spot that makes the whole layout valid, as Windows does. When no such spot exists, for
/// example because the dropped one was the only bridge between two groups, the others are
/// [repaired](repair) around `anchor` instead.
///
/// # Panics
/// Panics when `moved` or `anchor` is out of bounds.
pub fn settle(rects: &[Rect], moved: usize, anchor: usize) -> Vec<Rect> {
    let mut layout = rects.to_vec();
    if is_valid(&layout) {
        return layout;
    }
    let moving = rects[moved];
    let others: Vec<Rect> = rects
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != moved)
        .map(|(_, r)| *r)
        .collect();
    let best = others
        .iter()
        .flat_map(|other| candidates(moving, *other, &others))
        .filter(|spot| {
            let mut trial = rects.to_vec();
            trial[moved] = *spot;
            is_valid(&trial)
        })
        .min_by_key(|spot| distance(*spot, moving));
    match best {
        Some(spot) => layout[moved] = spot,
        None => repair(&mut layout, anchor),
    }
    layout
}

#[cfg(test)]
mod tests {
    use super::*;

    const FHD: (i32, i32) = (1920, 1080);

    fn rect(x: i32, y: i32, (w, h): (i32, i32)) -> Rect {
        Rect::new(x, y, w, h)
    }

    #[test]
    fn logical_size_applies_overscan_rotation_and_scale() {
        assert_eq!(logical_size(1920, 1080, 0, Transform::Normal, 1.0), FHD);
        assert_eq!(
            logical_size(1920, 1080, 0, Transform::Rotate90, 1.0),
            (1080, 1920)
        );
        assert_eq!(
            logical_size(2560, 1440, 0, Transform::Rotate180, 2.0),
            (1280, 720)
        );
        // 5 % of 1920 is 96 on each side, 5 % of 1080 is 54.
        assert_eq!(
            logical_size(1920, 1080, 5, Transform::Normal, 1.0),
            (1728, 972)
        );
        assert_eq!(
            logical_size(3840, 2160, 0, Transform::Rotate270, 1.5),
            (1440, 2560)
        );
    }

    #[test]
    fn logical_size_survives_hostile_values() {
        assert_eq!(
            logical_size(1920, 1080, 0, Transform::Normal, f64::NAN),
            FHD
        );
        assert_eq!(logical_size(1920, 1080, 0, Transform::Normal, -2.0), FHD);
        assert_eq!(logical_size(0, 0, 255, Transform::Normal, 1e-300), (1, 1));
        let (w, h) = logical_size(u32::MAX, u32::MAX, 0, Transform::Normal, 1e-9);
        assert_eq!((w, h), (i32::MAX, i32::MAX));
    }

    #[test]
    fn shared_edges_measure_contact() {
        let a = rect(0, 0, FHD);
        assert_eq!(shared_edge(a, rect(1920, 0, FHD)), 1080);
        assert_eq!(shared_edge(a, rect(1920, 1000, FHD)), 80);
        assert_eq!(shared_edge(a, rect(0, 1080, FHD)), 1920);
        assert_eq!(shared_edge(a, rect(-1920, -1080, FHD)), 0, "corner only");
        assert_eq!(shared_edge(a, rect(1921, 0, FHD)), 0, "a gap");
        assert!(overlaps(a, rect(1919, 0, FHD)));
        assert!(!overlaps(a, rect(1920, 0, FHD)));
    }

    #[test]
    fn validity_needs_no_overlap_and_64_pixels_of_edge() {
        assert!(is_valid(&[]));
        assert!(is_valid(&[rect(500, 500, FHD)]));
        assert!(is_valid(&[rect(0, 0, FHD), rect(1920, 0, FHD)]));
        assert!(is_valid(&[rect(0, 0, FHD), rect(1920, 1016, FHD)]));
        assert!(!is_valid(&[rect(0, 0, FHD), rect(1920, 1017, FHD)]));
        assert!(!is_valid(&[rect(0, 0, FHD), rect(1000, 0, FHD)]));
        assert!(!is_valid(&[rect(0, 0, FHD), rect(3000, 0, FHD)]));
        // A chain is connected even though its ends don't touch.
        assert!(is_valid(&[
            rect(0, 0, FHD),
            rect(1920, 0, FHD),
            rect(3840, 0, FHD)
        ]));
    }

    #[test]
    fn normalise_moves_the_anchor_to_the_origin() {
        let mut rects = [rect(1920, 100, FHD), rect(0, 0, FHD)];
        normalise(&mut rects, 0);
        assert_eq!(rects, [rect(0, 0, FHD), rect(-1920, -100, FHD)]);
        let mut extreme = [rect(i32::MIN, 0, FHD), rect(i32::MAX, 0, FHD)];
        normalise(&mut extreme, 0);
        assert_eq!(extreme[1].x, i32::MAX, "saturates instead of wrapping");
    }

    #[test]
    fn snapping_pulls_edges_within_the_threshold() {
        let others = [rect(0, 0, FHD)];
        assert_eq!(
            snap(rect(1930, 7, FHD), &others, 12),
            rect(1920, 0, FHD),
            "left edge to right edge, top to top"
        );
        assert_eq!(snap(rect(1950, 40, FHD), &others, 12), rect(1950, 40, FHD));
        // The right edge snaps too: a 1280-wide output ending at 1915 snaps to 1920.
        assert_eq!(
            snap(rect(635, 1085, (1280, 1024)), &others, 12),
            rect(640, 1080, (1280, 1024))
        );
    }

    #[test]
    fn a_valid_drop_stays() {
        let rects = [rect(0, 0, FHD), rect(1920, 300, FHD)];
        assert_eq!(settle(&rects, 1, 0), rects);
    }

    #[test]
    fn a_detached_drop_springs_to_the_nearest_side() {
        let rects = [rect(0, 0, FHD), rect(2100, 200, FHD)];
        assert_eq!(
            settle(&rects, 1, 0),
            [rect(0, 0, FHD), rect(1920, 200, FHD)]
        );
        let below = [rect(0, 0, FHD), rect(300, 1300, FHD)];
        assert_eq!(settle(&below, 1, 0)[1], rect(300, 1080, FHD));
    }

    #[test]
    fn an_overlapping_drop_moves_out() {
        let rects = [rect(0, 0, FHD), rect(1800, 50, FHD)];
        assert_eq!(settle(&rects, 1, 0)[1], rect(1920, 50, FHD));
    }

    #[test]
    fn a_drop_past_the_corner_keeps_64_pixels_of_edge() {
        let rects = [rect(0, 0, FHD), rect(1920, 1070, FHD)];
        let settled = settle(&rects, 1, 0);
        assert!(is_valid(&settled), "{settled:?}");
        assert_eq!(settled[1], rect(1920, 1016, FHD));
    }

    #[test]
    fn a_drop_avoids_a_third_output() {
        // The slot right of the first output is taken; the nearest free spot is past the third.
        let rects = [
            rect(0, 0, FHD),
            rect(1920, 0, FHD),
            rect(1900, 100, (1280, 1024)),
        ];
        let settled = settle(&rects, 2, 0);
        assert!(is_valid(&settled), "{settled:?}");
        assert_eq!(&settled[..2], &rects[..2]);
    }

    #[test]
    fn removing_a_bridge_repairs_the_rest() {
        // Output 1 bridges 0 and 2; dragging it far away leaves 2 stranded with no single spot
        // for 1 that reconnects everything... except bridging again, which settle finds.
        let rects = [rect(0, 0, FHD), rect(9000, 9000, FHD), rect(3840, 0, FHD)];
        let settled = settle(&rects, 1, 0);
        assert!(is_valid(&settled), "{settled:?}");
        assert_eq!(settled[0], rects[0], "the anchor stays");
    }

    #[test]
    fn repair_follows_size_changes() {
        // The primary grew from 1920 to 2560 wide and now overlaps its right neighbour.
        let mut rects = [
            rect(0, 0, (2560, 1440)),
            rect(1920, 0, FHD),
            rect(3840, 0, FHD),
        ];
        repair(&mut rects, 0);
        assert!(is_valid(&rects), "{rects:?}");
        assert_eq!(rects[0], rect(0, 0, (2560, 1440)));
        assert_eq!(rects[1], rect(2560, 0, FHD));
        assert_eq!(rects[2], rect(4480, 0, FHD));
    }

    #[test]
    fn repair_reattaches_shrunk_neighbours() {
        // Rotating the middle output leaves a gap that would strand the right one.
        let mut rects = [
            rect(0, 0, FHD),
            rect(1920, 0, (1080, 1920)),
            rect(3840, 0, FHD),
        ];
        repair(&mut rects, 0);
        assert!(is_valid(&rects), "{rects:?}");
        assert_eq!(rects[1], rect(1920, 0, (1080, 1920)));
        assert_eq!(rects[2].x, 3000);
    }

    #[test]
    fn repair_handles_many_stacked_outputs() {
        let mut rects = vec![rect(0, 0, FHD); 16];
        repair(&mut rects, 3);
        assert!(is_valid(&rects), "{rects:?}");
        assert_eq!(rects[3], rect(0, 0, FHD));
    }
}
