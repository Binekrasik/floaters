//! `ThornyUI` dialogs that the compositor draws and drives itself.
//!
//! These have to work while the shell and every client hang, so they live on the event loop
//! instead of in a client. A [`Dialog`] hosts a widget tree without a window: it feeds the tree
//! input, draws it with the CPU at each output's scale into a texture, and blurs the desktop behind
//! its card like the taskbar's. The texture is only drawn again when the tree changes.
use crate::{
    config::schema::Scale,
    outputs::layout::ScenePlacement,
    scene::{
        SceneElement,
        blur::{BackdropKey, Backdrops},
        texture_in,
    },
    window::title_bar,
};
use floaters_core::Rect;
use floaters_ui::{
    appearance::Appearance,
    dialog::{MARGIN, card},
};
use floaters_vulkan::{BlurSettings, VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::element::{Kind, texture::TextureBuffer},
    },
    utils::{Logical, Physical, Point, Rectangle, Transform},
};
use std::time::Instant;
use thornyui::{Theme, geometry::coordinate, theme::PANEL_RADIUS};
use thornyui_widgets::{
    Element, Input, Size, Ui, Unhandled, WidgetExt as _,
    widgets::{Align, Insets, button, container, heading, hstack, multiline_text, spacer, vstack},
};

/// Space between a card's edges and its content.
const PADDING: f32 = 24.0;
/// The least space between a card and its output's left and right edges.
const OUTPUT_GAP: u32 = 8;
/// Room to lay a card out in, taller than any card gets.
const ROOM: f32 = 4096.0;
const CARD: &str = "card";

/// Builds a dialog's content for a theme.
pub(crate) type View<M> = Box<dyn Fn(&Theme) -> Element<M>>;

/// A dialog's widgets and the pictures drawn of them. Sizes are logical pixels.
pub(crate) struct Dialog<M> {
    ui: Ui<M>,
    view: View<M>,
    appearance: Appearance,
    /// Whether the desktop behind the card is blurred, which lets the card be translucent.
    blurred: bool,
    /// The card's preferred width, and the one that fits its output.
    preferred: u32,
    width: u32,
    height: u32,
    pictures: Vec<Picture>,
}

/// The dialog as one output scale shows it.
struct Picture {
    scale: Scale,
    texture: TextureBuffer<VulkanTexture>,
    pixels: (i32, i32),
}

impl<M: Clone + 'static> Dialog<M> {
    /// A dialog with a card `width` wide where its output has the room.
    pub(crate) fn new(appearance: Appearance, width: u32, view: View<M>) -> Self {
        let blurred = true;
        let mut dialog = Self {
            ui: Ui::new(appearance.glass(blurred)),
            view,
            appearance,
            blurred,
            preferred: width,
            width,
            height: 0,
            pictures: Vec::new(),
        };
        dialog.ui.set_reduce_motion(appearance.reduced_motion);
        dialog.rebuild();
        dialog
    }

    /// Replaces the content. Widgets that stay in their place keep their hover and focus.
    pub(crate) fn show(&mut self, view: View<M>) {
        self.view = view;
        self.rebuild();
    }

    pub(crate) fn set_appearance(&mut self, appearance: Appearance) {
        if self.appearance != appearance {
            self.appearance = appearance;
            self.ui.set_reduce_motion(appearance.reduced_motion);
            self.rebuild();
        }
    }

    fn set_blurred(&mut self, blurred: bool) {
        if self.blurred != blurred {
            self.blurred = blurred;
            self.rebuild();
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "card sizes are positive and at most a few thousand pixels"
    )]
    fn rebuild(&mut self) {
        let theme = self.appearance.glass(self.blurred);
        let content = (self.view)(&theme);
        self.ui.set_theme(theme);
        let framed = container(container(card(content)).width(self.width as f32))
            .padding(MARGIN)
            .name(CARD);
        // The spacer takes the rest of the room, so the card keeps its natural height.
        self.ui.set_root(vstack([framed, spacer().into()]).into());
        self.ui
            .resize(Size::new(self.width as f32 + 2.0 * MARGIN, ROOM), 1.0);
        title_bar::with_text(|text| self.ui.layout(text));
        self.height = self.ui.find_named(CARD).map_or(0, |(_, bounds)| {
            (bounds.height - 2.0 * MARGIN).ceil().max(0.0) as u32
        });
    }

    /// Fits the card to an output's `area` and returns where it goes, centred.
    pub(crate) fn place(&mut self, area: Rect) -> Option<Rect> {
        let width = self
            .preferred
            .min(area.width().saturating_sub(2 * OUTPUT_GAP))
            .max(1);
        if self.width != width {
            self.width = width;
            self.rebuild();
        }
        let height = self.height();
        let centred = |start: i32, room: u32, size: u32| {
            start.checked_add(i32::try_from(room.saturating_sub(size) / 2).ok()?)
        };
        Rect::new(
            centred(area.x(), area.width(), width)?,
            centred(area.y(), area.height(), height)?,
            width,
            height,
        )
        .ok()
    }

    /// The card's height.
    pub(crate) fn height(&self) -> u32 {
        self.height.max(1)
    }

    /// Passes `input` to the widgets. Returns the messages it caused and what no widget took.
    pub(crate) fn input(&mut self, input: Input) -> (Vec<M>, Option<Unhandled>) {
        let unhandled = title_bar::with_text(|text| self.ui.input(input, text));
        (self.ui.take_messages(), unhandled)
    }

    /// Whether the dialog has to be drawn again.
    pub(crate) fn is_stale(&self) -> bool {
        self.ui.needs_paint()
    }

    /// Advances animations to `now`. Returns whether another frame is needed.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        title_bar::with_text(|text| self.ui.animate_at(now, text));
        self.ui.needs_paint() || self.ui.is_animating()
    }

    /// The dialog with its card at `rect`, front to back. `blur` is how the desktop behind the
    /// card blurs, and the key of that blur; without it the card is opaque.
    pub(crate) fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        rect: Rect,
        placement: ScenePlacement,
        blur: Option<(BackdropKey, BlurSettings)>,
        backdrops: &mut Backdrops,
    ) -> Vec<SceneElement> {
        self.set_blurred(blur.is_some());
        let place = Rectangle::<i32, Physical>::new(
            (
                rect.x().saturating_sub(placement.origin.0),
                rect.y().saturating_sub(placement.origin.1),
            )
                .into(),
            (
                i32::try_from(rect.width()).unwrap_or(i32::MAX),
                i32::try_from(rect.height()).unwrap_or(i32::MAX),
            )
                .into(),
        );
        let mut elements = Vec::new();
        let margin = whole_margin();
        let size = (self.width + 2 * margin, self.height() + 2 * margin);
        let margin = i32::try_from(margin).unwrap_or(0);
        let corner = Point::<i32, Physical>::from((
            place.loc.x.saturating_sub(margin),
            place.loc.y.saturating_sub(margin),
        ));
        if let Some(picture) = self.picture(renderer, placement.scale, size)
            && let (Ok(width), Ok(height)) = (i32::try_from(size.0), i32::try_from(size.1))
        {
            elements.push(
                texture_in(
                    corner.to_f64(),
                    &picture.texture,
                    picture.pixels,
                    (width, height),
                    Kind::Unspecified,
                )
                .into(),
            );
        }
        if let Some((key, settings)) = blur {
            elements.extend(
                backdrops
                    .element_drawn_in(
                        key,
                        corner,
                        Rectangle::new((margin, margin).into(), place.size),
                        coordinate(PANEL_RADIUS),
                        settings,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
        }
        elements
    }

    /// The picture for `scale`, drawn if the widgets changed since the last one.
    fn picture(
        &mut self,
        renderer: &mut VulkanRenderer,
        scale: Scale,
        (width, height): (u32, u32),
    ) -> Option<&Picture> {
        if self.ui.needs_paint() {
            self.pictures.clear();
        }
        let known = self
            .pictures
            .iter()
            .position(|picture| picture.scale == scale);
        let index = if let Some(index) = known {
            index
        } else {
            let factor = scale.factor();
            let ui = &mut self.ui;
            let data = title_bar::paint(width, height, factor, |painter, scene| {
                // The output's scale, so text is shaped for the pixels it lands on.
                ui.resize(ui.size(), scene.scale());
                ui.paint(scene, painter.text());
            });
            let (w, h) = title_bar::physical_size(width, height, factor);
            let pixels = (i32::try_from(w).ok()?, i32::try_from(h).ok()?);
            let texture = TextureBuffer::from_memory(
                renderer,
                &data,
                Fourcc::Argb8888,
                pixels,
                false,
                1,
                Transform::Normal,
                None,
            )
            .inspect_err(|error| tracing::warn!(?error, "upload a dialog"))
            .ok()?;
            self.pictures.push(Picture {
                scale,
                texture,
                pixels,
            });
            self.pictures.len() - 1
        };
        self.pictures.get(index)
    }

    /// The logical bounds of the element named `name`, relative to the card.
    #[cfg(test)]
    pub(crate) fn find(&self, name: &str) -> Option<thornyui::Bounds> {
        let (_, bounds) = self.ui.find_named(name)?;
        Some(thornyui::Bounds::new(
            bounds.x - MARGIN,
            bounds.y - MARGIN,
            bounds.width,
            bounds.height,
        ))
    }
}

/// [`MARGIN`] in whole pixels.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a small positive constant"
)]
const fn whole_margin() -> u32 {
    MARGIN as u32
}

/// `position` as the widgets of a dialog with its card at `rect` see it.
#[expect(
    clippy::cast_possible_truncation,
    reason = "positions on outputs are well inside f32"
)]
pub(crate) fn local(rect: Rect, position: Point<f64, Logical>) -> (f32, f32) {
    (
        (position.x - f64::from(rect.x())) as f32 + MARGIN,
        (position.y - f64::from(rect.y())) as f32 + MARGIN,
    )
}

/// How a dialog button looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Plain,
    /// What Enter does.
    Primary,
    /// Ends something for good.
    Destructive,
}

/// A button labelled `label` that sends `message`, named after its label.
pub(crate) fn action<M: Clone + 'static>(label: &str, tone: Tone, message: M) -> Element<M> {
    let labelled = button(label).on_press(message);
    match tone {
        Tone::Plain => labelled,
        Tone::Primary => labelled.primary(),
        Tone::Destructive => labelled.destructive(),
    }
    .name(label)
}

/// The arrangement all dialogs share: a title, a line or two of explanation, what else the dialog
/// shows, and the buttons at the end.
pub(crate) fn arrangement<M: Clone + 'static>(
    theme: &Theme,
    title: &str,
    body: &str,
    content: Option<Element<M>>,
    buttons: Vec<Element<M>>,
) -> Element<M> {
    let mut rows: Vec<Element<M>> = vec![
        heading(3, title).multiline().max_lines(2).into(),
        multiline_text(body).color(theme.text_secondary).into(),
    ];
    rows.extend(content.map(|content| {
        container(content)
            .padding(Insets {
                top: 8.0,
                right: 0.0,
                bottom: 0.0,
                left: 0.0,
            })
            .into()
    }));
    if !buttons.is_empty() {
        let row = std::iter::once(spacer().into()).chain(buttons);
        rows.push(
            container(hstack(row))
                .padding(Insets {
                    top: 16.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .into(),
        );
    }
    container(vstack(rows).align(Align::Stretch))
        .padding(PADDING)
        .into()
}
