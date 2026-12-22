//! Rectangle arithmetic for moves and resizes.
use floaters_core::{Rect, ResizeEdge};
use smithay::utils::{Logical, Point};

#[expect(
    clippy::cast_possible_truncation,
    reason = "rounded finite value is checked against the i32 range"
)]
pub(crate) fn rounded_i32(value: f64) -> Option<i32> {
    let rounded = value.round();
    if rounded.is_finite() && rounded >= f64::from(i32::MIN) && rounded <= f64::from(i32::MAX) {
        Some(rounded as i32)
    } else {
        None
    }
}

pub(super) fn distance(point: Point<f64, Logical>, area: Rect) -> f64 {
    let x = point.x.clamp(
        f64::from(area.x()),
        f64::from(area.x()) + f64::from(area.width()) - 1.0,
    );
    let y = point.y.clamp(
        f64::from(area.y()),
        f64::from(area.y()) + f64::from(area.height()) - 1.0,
    );
    (point.x - x).hypot(point.y - y)
}

pub(crate) fn interaction_geometry(
    rect: Rect,
    dx: i32,
    dy: i32,
    edge: Option<ResizeEdge>,
) -> Option<Rect> {
    let Some(edge) = edge else {
        return Rect::new(
            rect.x().checked_add(dx)?,
            rect.y().checked_add(dy)?,
            rect.width(),
            rect.height(),
        )
        .ok();
    };
    let mut left = i64::from(rect.x());
    let mut top = i64::from(rect.y());
    let mut right = left + i64::from(rect.width());
    let mut bottom = top + i64::from(rect.height());
    if matches!(
        edge,
        ResizeEdge::Left | ResizeEdge::TopLeft | ResizeEdge::BottomLeft
    ) {
        left = (left + i64::from(dx)).min(right - 1);
    }
    if matches!(
        edge,
        ResizeEdge::Right | ResizeEdge::TopRight | ResizeEdge::BottomRight
    ) {
        right = (right + i64::from(dx)).max(left + 1);
    }
    if matches!(
        edge,
        ResizeEdge::Top | ResizeEdge::TopLeft | ResizeEdge::TopRight
    ) {
        top = (top + i64::from(dy)).min(bottom - 1);
    }
    if matches!(
        edge,
        ResizeEdge::Bottom | ResizeEdge::BottomLeft | ResizeEdge::BottomRight
    ) {
        bottom = (bottom + i64::from(dy)).max(top + 1);
    }
    Rect::new(
        i32::try_from(left).ok()?,
        i32::try_from(top).ok()?,
        u32::try_from(right - left).ok()?,
        u32::try_from(bottom - top).ok()?,
    )
    .ok()
}

pub(crate) fn restored_drag_geometry(
    geometry: Rect,
    restored: Rect,
    pointer: Point<f64, Logical>,
) -> Option<Rect> {
    let anchor =
        ((pointer.x - f64::from(geometry.x())) / f64::from(geometry.width())).clamp(0.0, 1.0);
    let offset_y =
        (pointer.y - f64::from(geometry.y())).clamp(0.0, f64::from(restored.height() - 1));
    Rect::new(
        rounded_i32(pointer.x - anchor * f64::from(restored.width()))?,
        rounded_i32(pointer.y - offset_y)?,
        restored.width(),
        restored.height(),
    )
    .ok()
}
