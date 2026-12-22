//! Menus, and the surface a popup needs around its shadow.
use super::{OUTPUT_MARGIN, clamped_panel, start::inset_work_area};
use thornyui::{Direction, Rect};

/// A menu's position above a taskbar `anchor_x`, clamped inside the work area on both axes.
///
/// `width` and `height` are the panel size; returns the output-local panel rectangle.
pub(crate) fn menu_above(work_area: Rect, anchor_x: u32, width: u32, height: u32) -> Rect {
    clamped_panel(work_area, anchor_x, u32::MAX, width, height)
}

/// A menu's position above a floating panel whose top edge is at `above_y`, staying clear of it.
///
/// Leaves [`OUTPUT_MARGIN`] between the menu's bottom and `above_y`, clamping height into the
/// space above `above_y` when that fits so the menu scrolls instead of covering the panel beneath.
pub(crate) fn menu_above_y(
    work_area: Rect,
    anchor_x: u32,
    above_y: u32,
    width: u32,
    height: u32,
) -> Rect {
    let bounds = inset_work_area(work_area);
    let max_bottom = above_y.saturating_sub(OUTPUT_MARGIN);
    if max_bottom <= bounds.y {
        return clamped_panel(work_area, anchor_x, bounds.y, width, height);
    }
    let width = width.min(bounds.width);
    let available = max_bottom.min(bounds.bottom()).saturating_sub(bounds.y);
    let height = height.min(available).max(1);
    Rect::new(
        anchor_x.clamp(bounds.x, bounds.right() - width),
        max_bottom.min(bounds.bottom()).saturating_sub(height),
        width,
        height,
    )
}

/// A menu's position at a point, clamped inside the work area on both axes.
pub(crate) fn menu_at(work_area: Rect, x: u32, y: u32, width: u32, height: u32) -> Rect {
    clamped_panel(work_area, x, y, width, height)
}

/// Where a panel of `width` goes above a taskbar control at `anchor`, aligned to its start edge.
pub(crate) fn anchored_x(anchor: Rect, width: u32, direction: Direction) -> u32 {
    match direction {
        Direction::LeftToRight => anchor.x,
        Direction::RightToLeft => anchor.right().saturating_sub(width),
    }
}

/// A submenu's position beside `parent`, on its inline-end side when that fits.
///
/// Otherwise it flips to the other side, inward at the work area's edge.
pub(crate) fn submenu_beside(
    work_area: Rect,
    parent: Rect,
    row_y: u32,
    size: (u32, u32),
    direction: Direction,
) -> Rect {
    let bounds = inset_work_area(work_area);
    let width = size.0.min(bounds.width);
    let right = (parent.right() + width <= bounds.right()).then_some(parent.right());
    let left = (parent.x >= bounds.x + width).then(|| parent.x - width);
    let x = match direction {
        Direction::LeftToRight => right.or(left),
        Direction::RightToLeft => left.or(right),
    }
    .unwrap_or(bounds.x);
    clamped_panel(work_area, x, row_y, size.0, size.1)
}

/// Extra surface margin around a shaped panel for its shadow.
pub(crate) const SHADOW_MARGIN: u32 = 24;

/// A popup's layer surface and the panel inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PopupSurface {
    /// Output-local surface rectangle.
    pub(crate) surface: Rect,
    /// Surface-local panel rectangle.
    pub(crate) panel: Rect,
}

/// Grows `panel` (output-local) by `margin` for a shadow, clipped to `output_size`.
pub(crate) fn popup_surface(
    panel: Rect,
    margin: u32,
    output_width: u32,
    output_height: u32,
) -> PopupSurface {
    let left = margin.min(panel.x);
    let top = margin.min(panel.y);
    let right = margin.min(output_width.saturating_sub(panel.right()));
    let bottom = margin.min(output_height.saturating_sub(panel.bottom()));
    PopupSurface {
        surface: Rect::new(
            panel.x - left,
            panel.y - top,
            panel.width + left + right,
            panel.height + top + bottom,
        ),
        panel: Rect::new(left, top, panel.width, panel.height),
    }
}
