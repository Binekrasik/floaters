//! Decoration geometry is shared by painting and input, in logical pixels.
use crate::input::actions::Action;
use floaters_core::{Placement, Rect, ResizeEdge};
use smithay::input::pointer::CursorIcon;

pub(crate) const BUTTON_WIDTH: i32 = crate::window::title_bar::BUTTON_WIDTH;
pub(crate) const BUTTONS_WIDTH: i32 = BUTTON_WIDTH * 3;
/// Width of the server-side resize border inside a window's edges.
const BORDER: f64 = 5.0;
/// Width of the invisible band outside a floating window's edges where touch and stylus
/// presses start a resize.
pub(crate) const COARSE_MARGIN: f64 = 14.0;
/// Distance from a corner, along either edge, within which touch and stylus resize diagonally.
const COARSE_CORNER: f64 = 24.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Hit {
    Resize(ResizeEdge),
    Caption(Action),
    TitleBar,
}

impl Hit {
    pub(crate) fn cursor(self) -> CursorIcon {
        match self {
            Self::Resize(edge) => resize_cursor(edge),
            Self::Caption(_) | Self::TitleBar => CursorIcon::Default,
        }
    }
}

pub(crate) fn resize_cursor(edge: ResizeEdge) -> CursorIcon {
    match edge {
        ResizeEdge::Top => CursorIcon::NResize,
        ResizeEdge::Bottom => CursorIcon::SResize,
        ResizeEdge::Left => CursorIcon::WResize,
        ResizeEdge::Right => CursorIcon::EResize,
        ResizeEdge::TopLeft => CursorIcon::NwResize,
        ResizeEdge::TopRight => CursorIcon::NeResize,
        ResizeEdge::BottomLeft => CursorIcon::SwResize,
        ResizeEdge::BottomRight => CursorIcon::SeResize,
    }
}

pub(crate) fn hit(rect: Rect, placement: Placement, title: i32, x: f64, y: f64) -> Option<Hit> {
    if title == 0 || !rect.contains(x, y) {
        return None;
    }
    if placement == Placement::Floating
        && let Some(edge) = border_edge(rect, x, y)
    {
        return Some(Hit::Resize(edge));
    }
    if let Some(action) = caption_action(rect, x, y) {
        return Some(Hit::Caption(action));
    }
    (y < f64::from(rect.y() + title)).then_some(Hit::TitleBar)
}

pub(crate) fn caption_action(rect: Rect, x: f64, y: f64) -> Option<Action> {
    if !rect.contains(x, y) || y >= f64::from(rect.y() + crate::scene::TITLE_HEIGHT) {
        return None;
    }
    let local = x - f64::from(rect.x()) - f64::from(rect.width()) + f64::from(BUTTONS_WIDTH);
    if local < 0.0 {
        None
    } else if local < f64::from(BUTTON_WIDTH) {
        Some(Action::Minimize)
    } else if local < f64::from(BUTTON_WIDTH * 2) {
        Some(Action::Maximize)
    } else {
        Some(Action::Close)
    }
}
pub(crate) fn border_edge(rect: Rect, x: f64, y: f64) -> Option<ResizeEdge> {
    if !rect.contains(x, y) {
        return None;
    }
    edge_within(rect, x, y, BORDER)
}

/// The edge a touch or stylus press resizes: the server-side border, or an invisible band
/// [`COARSE_MARGIN`] wide outside `rect`, with corners reaching [`COARSE_CORNER`] along each
/// edge.
pub(crate) fn coarse_edge(rect: Rect, x: f64, y: f64) -> Option<ResizeEdge> {
    let left = f64::from(rect.x());
    let top = f64::from(rect.y());
    let right = left + f64::from(rect.width());
    let bottom = top + f64::from(rect.height());
    if x < left - COARSE_MARGIN
        || x >= right + COARSE_MARGIN
        || y < top - COARSE_MARGIN
        || y >= bottom + COARSE_MARGIN
        || (x >= left + BORDER && x < right - BORDER && y >= top + BORDER && y < bottom - BORDER)
    {
        return None;
    }
    edge_within(rect, x, y, COARSE_CORNER)
}

/// The edge nearest to a point within `reach` of `rect`'s edges, with reach capped at half
/// the window so opposite edges never overlap.
fn edge_within(rect: Rect, x: f64, y: f64, reach: f64) -> Option<ResizeEdge> {
    let horizontal = reach.min(f64::from(rect.width()) / 2.0);
    let vertical = reach.min(f64::from(rect.height()) / 2.0);
    let left = x < f64::from(rect.x()) + horizontal;
    let right = x >= f64::from(rect.x()) + f64::from(rect.width()) - horizontal;
    let top = y < f64::from(rect.y()) + vertical;
    let bottom = y >= f64::from(rect.y()) + f64::from(rect.height()) - vertical;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(ResizeEdge::TopLeft),
        (_, true, true, _) => Some(ResizeEdge::TopRight),
        (true, _, _, true) => Some(ResizeEdge::BottomLeft),
        (_, true, _, true) => Some(ResizeEdge::BottomRight),
        (true, _, _, _) => Some(ResizeEdge::Left),
        (_, true, _, _) => Some(ResizeEdge::Right),
        (_, _, true, _) => Some(ResizeEdge::Top),
        (_, _, _, true) => Some(ResizeEdge::Bottom),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caption_controls_and_border_hits_respect_window_bounds() {
        let rect = Rect::new(50, 60, 400, 300).unwrap();
        assert_eq!(caption_action(rect, 449.0, 75.0), Some(Action::Close));
        assert_eq!(caption_action(rect, 390.0, 75.0), Some(Action::Maximize));
        assert_eq!(caption_action(rect, 335.0, 75.0), Some(Action::Minimize));
        assert_eq!(caption_action(rect, 449.0, 100.0), None);
        assert_eq!(caption_action(rect, 450.0, 75.0), None);
        assert_eq!(border_edge(rect, 51.0, 61.0), Some(ResizeEdge::TopLeft));
        assert_eq!(border_edge(rect, 52.0, 200.0), Some(ResizeEdge::Left));
        assert_eq!(border_edge(rect, 100.0, 200.0), None);
    }

    #[test]
    fn coarse_edges_reach_outside_the_window_with_wide_corners() {
        let rect = Rect::new(50, 60, 400, 300).unwrap();
        // The band reaches COARSE_MARGIN beyond each edge and no further.
        assert_eq!(coarse_edge(rect, 37.0, 200.0), Some(ResizeEdge::Left));
        assert_eq!(coarse_edge(rect, 35.0, 200.0), None);
        assert_eq!(coarse_edge(rect, 463.0, 200.0), Some(ResizeEdge::Right));
        assert_eq!(coarse_edge(rect, 464.0, 200.0), None);
        assert_eq!(coarse_edge(rect, 250.0, 47.0), Some(ResizeEdge::Top));
        assert_eq!(coarse_edge(rect, 250.0, 373.0), Some(ResizeEdge::Bottom));
        // Corners extend COARSE_CORNER along both edges, inside and outside the window.
        assert_eq!(coarse_edge(rect, 40.0, 80.0), Some(ResizeEdge::TopLeft));
        assert_eq!(coarse_edge(rect, 70.0, 52.0), Some(ResizeEdge::TopLeft));
        assert_eq!(coarse_edge(rect, 52.0, 82.0), Some(ResizeEdge::TopLeft));
        assert_eq!(
            coarse_edge(rect, 460.0, 350.0),
            Some(ResizeEdge::BottomRight)
        );
        assert_eq!(coarse_edge(rect, 40.0, 90.0), Some(ResizeEdge::Left));
        // The window's interior beyond the border stays with the window.
        assert_eq!(coarse_edge(rect, 56.0, 200.0), None);
        assert_eq!(coarse_edge(rect, 250.0, 200.0), None);
        // On a tiny window, opposite edges split at the middle instead of overlapping.
        let tiny = Rect::new(0, 0, 20, 20).unwrap();
        assert_eq!(coarse_edge(tiny, 9.0, -3.0), Some(ResizeEdge::TopLeft));
        assert_eq!(coarse_edge(tiny, 11.0, -3.0), Some(ResizeEdge::TopRight));
    }
}
