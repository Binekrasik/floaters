//! The card that every Floaters dialog sits on: the prompts the compositor draws itself, the
//! warden's authentication and permission dialogs, and its screen sharing picker.
//!
//! It is one sheet of the taskbar's acrylic with the taskbar's edge, so the dialogs read as part of
//! the shell whichever process draws them.
use crate::acrylic::{panel, popup_shadow};
use thornyui::{Bounds, geometry::coordinate, theme::PANEL_RADIUS};
use thornyui_widgets::{Axis, Element, LayoutCx, PaintCx, Size, Widget};

/// The transparent space, in logical pixels, that a surface or picture leaves around a [`card`]
/// for its shadow.
pub const MARGIN: f32 = 28.0;

/// A dialog's card, clipping its child to the rounded corners.
pub struct Card<M> {
    child: [Element<M>; 1],
}

/// A card around `child`, sized as `child` is.
pub fn card<M>(child: impl Into<Element<M>>) -> Card<M> {
    Card {
        child: [child.into()],
    }
}

impl<M: 'static> Widget<M> for Card<M> {
    fn children(&self) -> &[Element<M>] {
        &self.child
    }

    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }

    fn measure(&mut self, cx: &mut LayoutCx<'_>, available: Size) -> Size {
        self.child[0].measure(cx, available)
    }

    fn arrange(&mut self, cx: &mut LayoutCx<'_>, bounds: Bounds) {
        self.child[0].arrange(cx, bounds);
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        let theme = cx.theme();
        let scene = cx.scene();
        popup_shadow(scene, bounds, PANEL_RADIUS);
        panel(scene, bounds, theme, theme.panel_fill, PANEL_RADIUS);
        scene.push_rounded_clip(bounds, coordinate(PANEL_RADIUS));
        self.child[0].paint(cx);
        cx.scene().pop_clip();
    }

    fn flex(&self, axis: Axis) -> f32 {
        self.child[0].flex(axis)
    }
}

impl<M: 'static> From<Card<M>> for Element<M> {
    fn from(card: Card<M>) -> Self {
        Self::new(card)
    }
}
