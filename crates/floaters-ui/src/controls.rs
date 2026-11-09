//! Flat, rectangular shell controls.
//!
//! Each function returns a styled GPUI element the caller finishes with its own listeners and
//! children, so these never reach shell state. Interactive elements take an [`ElementId`] from the
//! caller, which must be unique within the window. Sizes are logical pixels; `scale` parameters are
//! the window's physical pixels per logical pixel, passed through to glyph rasterization.
use crate::{
    Glyph, Rect,
    geometry::coordinate,
    glyphs::glyph_image,
    text::shell_font,
    theme::{FOCUS_WIDTH, LINE_HEIGHT, TEXT_CONTROL, Theme},
};
use gpui::{
    AnyView, App, Div, ElementId, FontWeight, Img, ObjectFit, RenderImage, Rgba, SharedString,
    Stateful, StyledImage as _, Window, div, img, prelude::*, px, relative,
};
use std::sync::Arc;

/// Positions `element` at `rect` inside a relative parent.
pub fn place<E: Styled>(element: E, rect: Rect) -> E {
    element
        .absolute()
        .left(px(coordinate(rect.x)))
        .top(px(coordinate(rect.y)))
        .w(px(coordinate(rect.width)))
        .h(px(coordinate(rect.height)))
}

/// Like [`place`], moved up by `scroll` logical pixels.
///
/// The element's top may become negative, so a clipping parent cuts rows that are partly scrolled
/// out instead of pinning them to its edge.
pub fn place_scrolled<E: Styled>(element: E, rect: Rect, scroll: u32) -> E {
    element
        .absolute()
        .left(px(coordinate(rect.x)))
        .top(px(coordinate(rect.y) - coordinate(scroll)))
        .w(px(coordinate(rect.width)))
        .h(px(coordinate(rect.height)))
}

/// A flat control with an overlay on pointer hover; selection and focus are added by the caller.
pub fn flat_control(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    control_with_hover(id, theme.hover)
}

/// A flat control whose hover overlay warns of a destructive action, such as closing a window.
pub fn destructive_control(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    control_with_hover(id, theme.destructive)
}

fn control_with_hover(id: impl Into<ElementId>, hover: Rgba) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .flex()
        .items_center()
        .hover(move |style| style.bg(hover))
}

/// The 2 px inset keyboard focus outline, placed inside its focused parent.
pub fn focus_ring(theme: &Theme) -> Div {
    let width = px(coordinate(FOCUS_WIDTH));
    div()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .border(width)
        .border_color(theme.focus)
}

/// A translucent or opaque panel background covering its parent.
pub fn panel_surface(theme: &Theme, fill: Rgba, radius: u32) -> Div {
    div()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .bg(fill)
        .border_1()
        .border_color(theme.outline)
        .rounded(px(coordinate(radius)))
}

/// A monochrome glyph drawn `size` logical pixels square in `color`.
pub fn glyph(glyph: Glyph, size: u32, scale: f32, color: Rgba, cx: &mut App) -> Img {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "glyph sizes are small and scale factors positive"
    )]
    let physical = (coordinate(size) * scale).ceil() as u32;
    let image = glyph_image(glyph, physical.max(1), color, cx);
    app_icon(image, size)
}

/// An application icon or any image, fitted to a `size` logical-pixel square.
pub fn app_icon(image: Arc<RenderImage>, size: u32) -> Img {
    img(image)
        .object_fit(ObjectFit::Fill)
        .w(px(coordinate(size)))
        .h(px(coordinate(size)))
        .flex_shrink_0()
}

/// One line of text at `size` before scaling; overflow ends in an ellipsis.
pub fn label(theme: &Theme, text: impl Into<SharedString>, size: f32, color: Rgba) -> Div {
    div()
        .font(shell_font(FontWeight::NORMAL))
        .text_size(px(theme.text(size)))
        .line_height(relative(LINE_HEIGHT))
        .map(|this| {
            if theme.is_rtl() {
                this.text_right()
            } else {
                this.text_left()
            }
        })
        .text_color(color)
        .overflow_hidden()
        .truncate()
        .child(text.into())
}

/// A section heading in the primary color at `size` before scaling.
pub fn heading(theme: &Theme, text: impl Into<SharedString>, size: f32) -> Div {
    div()
        .font(shell_font(FontWeight::MEDIUM))
        .text_size(px(theme.text(size)))
        .line_height(relative(LINE_HEIGHT))
        .map(|this| {
            if theme.is_rtl() {
                this.text_right()
            } else {
                this.text_left()
            }
        })
        .text_color(theme.text_primary)
        .child(text.into())
}

/// The search field: its fill and text, with the keyboard focus outline while `focused`.
///
/// Shows `placeholder` in the secondary color while `query` is empty.
pub fn search_field(theme: &Theme, query: &str, placeholder: &str, focused: bool) -> Div {
    let (text, color) = if query.is_empty() {
        (
            SharedString::from(placeholder.to_owned()),
            theme.text_secondary,
        )
    } else {
        (SharedString::from(query.to_owned()), theme.text_primary)
    };
    let mut field = div()
        .relative()
        .flex()
        .items_center()
        .px(px(12.0))
        .bg(theme.tile_fill)
        .child(
            label(theme, text, TEXT_CONTROL, color)
                .flex_1()
                .min_w(px(0.0)),
        );
    if focused {
        field = field.child(focus_ring(theme));
    }
    field
}

/// A tooltip builder showing `text` after GPUI's 500 ms hover delay.
pub fn tooltip(
    text: impl Into<SharedString>,
    theme: &Theme,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    let theme = theme.clone();
    move |_, cx| {
        cx.new(|_| TooltipView {
            text: text.clone(),
            theme: theme.clone(),
        })
        .into()
    }
}

struct TooltipView {
    text: SharedString,
    theme: Theme,
}

impl Render for TooltipView {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<'_, Self>) -> impl IntoElement {
        let theme = &self.theme;
        div()
            .px(px(8.0))
            .py(px(4.0))
            .bg(theme.menu_fill)
            .border_1()
            .border_color(theme.outline)
            .child(label(
                theme,
                self.text.clone(),
                crate::theme::TEXT_CAPTION,
                theme.text_primary,
            ))
    }
}
