//! Decoration geometry is shared by painting and input, in logical pixels.
use crate::actions::Action;
use floaters_core::{Placement, Rect, ResizeEdge};
use smithay::input::pointer::CursorIcon;

pub(crate) const BUTTON_WIDTH: i32 = 40;
pub(crate) const BUTTONS_WIDTH: i32 = 120;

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
    let left = x < f64::from(rect.x()) + 5.0;
    let right = x >= f64::from(rect.x()) + f64::from(rect.width()) - 5.0;
    let top = y < f64::from(rect.y()) + 5.0;
    let bottom = y >= f64::from(rect.y()) + f64::from(rect.height()) - 5.0;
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
}
