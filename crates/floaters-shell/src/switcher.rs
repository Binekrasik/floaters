//! The Alt+Tab overlay: panel chrome, card titles, icons and close buttons.
//!
//! Two transparent overlay layer surfaces stay mapped per output and receive no input, one per
//! [`OverlaySlot`]. The compositor owns the session, input and live previews, and draws one of them
//! between its blurred backdrop and the previews. While no session is open the surfaces hold the
//! sessions the next Alt+Tab and Alt+Shift+Tab would open, so the compositor can show either on the
//! first frame. Each render names the session its buffer shows through [`session_name`], so the
//! compositor never mixes chrome with other previews. Only the compositor's session state decides
//! what a key or click does.
pub(crate) mod icons;
mod session_name;
mod shadow;

use crate::{layout, shell::Shell};
use floaters_ipc::{Snapshot, Switcher, SwitcherCard, Window as DesktopWindow};
use gpui::{
    AnyElement, App, Context, DisplayId, Entity, FontWeight, Img, ObjectFit, Pixels, RenderImage,
    SharedString, StyledImage as _, Subscription, TextRun, Window, div, font, img, prelude::*, px,
    rgb, rgba,
};
use session_name::SessionName;
use shadow::Shadows;
use std::sync::Arc;

/// Namespace of the overlay surface; the compositor recognizes it by this name.
pub(crate) const NAMESPACE: &str = "floaters-switcher";
/// Family of the bundled font registered at shell startup.
pub(crate) const FONT_FAMILY: &str = "Instrument Sans";

const PANEL_RADIUS: f32 = 10.0;
const PANEL_FILL: u32 = 0x2020_2040;
const PANEL_BORDER: u32 = 0x6060_6080;
const SELECTED_FILL: u32 = 0xffff_ff26;
const CARD_RADIUS: f32 = 5.0;
const CARD_PADDING: u32 = 5;
const ICON_INSET: u32 = 3;
const ICON_SIZE: u32 = 26;
const TITLE_LEFT: u32 = 39;
const TITLE_HEIGHT: u32 = 32;
const TITLE_WIDTH: u32 = 195;
/// Clearance between a title and the card's close button.
const CLOSE_CLEARANCE: u32 = 8;
const CLOSE_SIZE: u32 = 32;
const PAGE_WIDTH: u32 = 100;
const PAGE_HEIGHT: u32 = 32;
const PADDING: u32 = 5;
const TEXT_SIZE: f32 = 13.0;
/// GPUI floors the baseline to whole pixels, which lands a 32 px slot's text 1 px above centered caps.
const TITLE_BASELINE_NUDGE: u32 = 1;
const ELLIPSIS: &str = "…";
/// Longest window title drawn, counted before control characters are removed.
const MAX_TITLE_CHARS: usize = 1024;
const PANEL_SHADOW: Shadow = Shadow {
    blur: 40,
    corners: 10,
};
const PREVIEW_SHADOW: Shadow = Shadow {
    blur: 5,
    corners: 4,
};

#[derive(Clone, Copy)]
struct Shadow {
    blur: u16,
    corners: u16,
}

/// One card, with its title resolved from the desktop snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Card {
    geometry: [u32; 4],
    close: [u32; 4],
    preview: [u32; 4],
    title: SharedString,
    app_id: String,
    selected: bool,
    close_hovered: bool,
}

/// What one output's overlay draws. Compared before repainting, so unrelated desktop changes do
/// not repaint a hidden overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Model {
    output: u32,
    chrome: u64,
    selected: u64,
    panel: [u32; 4],
    page: Option<SharedString>,
    cards: Vec<Card>,
    /// Increases whenever a loaded icon can change a card's image.
    pub(crate) icon_generation: u64,
}

/// Resolves the published `switcher` against the snapshot's window titles and icons.
pub(crate) fn model(snapshot: &Snapshot, switcher: &Switcher) -> Model {
    Model {
        output: switcher.output,
        chrome: switcher.chrome,
        selected: switcher.selected,
        panel: switcher.panel,
        page: switcher.page.clone().map(SharedString::from),
        cards: switcher
            .cards
            .iter()
            .map(|card| card_model(snapshot, switcher, card))
            .collect(),
        icon_generation: 0,
    }
}

/// The sessions the next Alt+Tab and Alt+Shift+Tab would open, as the overlays draw them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Forecasts {
    forward: Option<Model>,
    /// `None` when reverse opens the same session as forward, so one drawing serves both.
    reverse: Option<Model>,
}

impl Forecasts {
    pub(crate) fn new(forward: Model, reverse: Option<Model>) -> Self {
        Self {
            reverse: reverse.filter(|reverse| *reverse != forward),
            forward: Some(forward),
        }
    }
}

/// Which opening an overlay surface prepares. Each output has one surface per slot.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) enum OverlaySlot {
    /// Draws the forward forecast, then the open session once one exists.
    Primary,
    /// Holds the reverse forecast. It repaints only while no session is open, so an open session
    /// repaints the primary surface alone.
    ReverseForecast,
}

/// What the `slot` surface on `output` shows: for the primary surface the open session or the
/// forward forecast, for the reverse surface the reverse forecast.
pub(crate) fn overlay_contents(
    snapshot: &Snapshot,
    forecasts: &Forecasts,
    output: u32,
    slot: OverlaySlot,
) -> Option<Model> {
    let on_output = |model: &&Model| model.output == output;
    match (slot, &snapshot.switcher) {
        (OverlaySlot::Primary, Some(session)) => {
            (session.output == output).then(|| model(snapshot, session))
        }
        (OverlaySlot::Primary, None) => forecasts.forward.as_ref().filter(on_output).cloned(),
        (OverlaySlot::ReverseForecast, _) => forecasts.reverse.as_ref().filter(on_output).cloned(),
    }
}

fn card_model(snapshot: &Snapshot, switcher: &Switcher, card: &SwitcherCard) -> Card {
    let window = snapshot
        .windows
        .iter()
        .find(|window| window.id == card.window);
    Card {
        geometry: card.geometry,
        close: card.close,
        preview: card.preview,
        title: card_title(window),
        app_id: window.map_or_else(String::new, |window| window.app_id.clone()),
        selected: switcher.selected == card.window,
        close_hovered: switcher.close_hover == Some(card.window),
    }
}

fn card_title(window: Option<&DesktopWindow>) -> SharedString {
    let title = window.map_or("", |window| {
        if window.title.is_empty() {
            &window.app_id
        } else {
            &window.title
        }
    });
    if title.is_empty() {
        SharedString::new_static("Untitled window")
    } else {
        single_line(title)
    }
}

/// Removes control characters a client may put in a title, which GPUI would lay out as line breaks.
fn single_line(text: &str) -> SharedString {
    text.chars()
        .take(MAX_TITLE_CHARS)
        .filter(|character| !character.is_control())
        .collect::<String>()
        .into()
}

/// The overlay view for one output and slot.
pub(crate) struct SwitcherOverlay {
    shell: Entity<Shell>,
    display: DisplayId,
    slot: OverlaySlot,
    model: Option<Model>,
    /// Absent when the compositor offers no session-name protocol; the overlay then stays unnamed.
    session_name: Option<SessionName>,
    /// Scoped to this window because GPUI's sprite atlas is per window.
    shadows: Shadows,
    _shell_changes: Subscription,
}

impl SwitcherOverlay {
    pub(crate) fn new(
        shell: Entity<Shell>,
        display: DisplayId,
        slot: OverlaySlot,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let shell_changes = cx.observe(&shell, |this, _, cx| this.refresh(cx));
        let session_name = session_name::for_window(window, cx);
        let mut overlay = Self {
            shell,
            display,
            slot,
            model: None,
            session_name,
            shadows: Shadows::default(),
            _shell_changes: shell_changes,
        };
        overlay.model = overlay.current_model(cx);
        overlay
    }

    fn current_model(&self, cx: &App) -> Option<Model> {
        self.shell
            .read(cx)
            .switcher_model(self.display, self.slot, cx)
    }

    /// Repaints only when this surface's contents changed.
    fn refresh(&mut self, cx: &mut Context<'_, Self>) {
        // The compositor can still pick this forecast until the primary surface shows the session.
        if self.slot == OverlaySlot::ReverseForecast && self.shell.read(cx).session_open() {
            return;
        }
        let model = self.current_model(cx);
        if model != self.model {
            self.model = model;
            cx.notify();
        }
    }
}

impl Render for SwitcherOverlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.name_session(window);
        let mut root = div().relative().size_full();
        if let Some(model) = self.model.clone() {
            let panel_shadow = self.shadow_image(model.panel, PANEL_SHADOW, window, cx);
            let preview_shadows: Vec<_> = model
                .cards
                .iter()
                .map(|card| self.shadow_image(card.preview, PREVIEW_SHADOW, window, cx))
                .collect();
            let shell = self.shell.read(cx);
            let mut children = vec![panel_shadow, panel(model.panel)];
            children.extend(
                model
                    .cards
                    .iter()
                    .map(|card| card_element(card, shell, window)),
            );
            children.extend(preview_shadows);
            if let Some(page) = model.page {
                children.push(page_counter(model.panel, page));
            }
            root = root.children(children);
        }
        root
    }
}

impl SwitcherOverlay {
    /// Names what this render draws, before GPUI presents it, so the name applies to its buffer.
    fn name_session(&self, window: &Window) {
        let Some(session_name) = &self.session_name else {
            return;
        };
        match &self.model {
            Some(model) => session_name.set(window, model.chrome, model.selected),
            None => session_name.clear(window),
        }
    }

    fn shadow_image(
        &mut self,
        bounds: [u32; 4],
        shadow: Shadow,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let [x, y, width, height] = bounds;
        let image = self
            .shadows
            .get(width, height, shadow.blur, shadow.corners, window, cx);
        let margin = u32::from(shadow.blur);
        // A shadow can extend past the output edge, so its origin may be negative.
        let margin_pixels = layout::pixels(margin);
        image_element(image)
            .absolute()
            .left(layout::pixels(x) - margin_pixels)
            .top(layout::pixels(y) - margin_pixels)
            .w(layout::pixels(width + margin * 2))
            .h(layout::pixels(height + margin * 2))
            .into_any_element()
    }
}

fn panel(rect: [u32; 4]) -> AnyElement {
    place(
        div()
            .bg(rgba(PANEL_FILL))
            .border_1()
            .border_color(rgba(PANEL_BORDER))
            .rounded(px(PANEL_RADIUS)),
        rect,
    )
    .into_any_element()
}

fn card_element(card: &Card, shell: &Shell, window: &Window) -> AnyElement {
    let [x, y, width, height] = card.geometry;
    let [close_x, close_y, _, _] = card.close;
    let title_x = x + CARD_PADDING + TITLE_LEFT;
    let title_width = close_x
        .saturating_sub(title_x + CLOSE_CLEARANCE)
        .min(TITLE_WIDTH);
    let icon = shell.switcher_icon(&card.app_id);
    let close = shell.switcher_close_button(card.close_hovered);
    let mut root = div();
    if card.selected {
        root = root.child(
            place(
                div().bg(rgba(SELECTED_FILL)).rounded(px(CARD_RADIUS)),
                [x, y, width, height],
            )
            .into_any_element(),
        );
    }
    root.child(place(
        image_element(icon),
        [
            x + CARD_PADDING + ICON_INSET,
            y + CARD_PADDING + ICON_INSET,
            ICON_SIZE,
            ICON_SIZE,
        ],
    ))
    .child(title(
        fit_title(&card.title, layout::pixels(title_width), |text| {
            measure_title(text, window)
        }),
        [title_x, y + CARD_PADDING, title_width, TITLE_HEIGHT],
    ))
    .child(place(
        image_element(close),
        [close_x, close_y, CLOSE_SIZE, CLOSE_SIZE],
    ))
    .into_any_element()
}

fn page_counter(panel: [u32; 4], page: SharedString) -> AnyElement {
    let [x, y, width, height] = panel;
    title(
        page,
        [
            x + width.saturating_sub(PAGE_WIDTH) / 2,
            (y + height).saturating_sub(PADDING + PAGE_HEIGHT),
            PAGE_WIDTH,
            PAGE_HEIGHT,
        ],
    )
    .into_any_element()
}

/// A single line of 13 px text in `rect`, with its cap height centered in the slot. A caller with
/// text that might not fit shortens it with [`fit_title`] first.
fn title(text: SharedString, [x, y, width, height]: [u32; 4]) -> impl IntoElement {
    place(
        div()
            .flex()
            .items_center()
            .overflow_hidden()
            .font_family(FONT_FAMILY)
            .font_weight(FontWeight::MEDIUM)
            .text_size(px(TEXT_SIZE))
            .text_color(rgb(0xff_ffff))
            .child(div().w_full().whitespace_nowrap().child(text)),
        [x, y + TITLE_BASELINE_NUDGE, width, height],
    )
}

/// The width GPUI gives `text` in the title style.
fn measure_title(text: &str, window: &Window) -> Pixels {
    let mut title_font = font(FONT_FAMILY);
    title_font.weight = FontWeight::MEDIUM;
    let run = TextRun {
        len: text.len(),
        font: title_font,
        color: gpui::white(),
        background_color: None,
        underline: None,
        strikethrough: None,
        letter_spacing: None,
    };
    window
        .text_system()
        .shape_line(SharedString::from(text.to_owned()), px(TEXT_SIZE), &[run])
        .width()
}

/// Shortens `text` to `width` with a trailing ellipsis.
///
/// GPUI's own truncation drops the whitespace before its ellipsis, which pulls the ellipsis against
/// the previous word. Whitespace stays here: the title cuts at the widest prefix that fits, whatever
/// its last character is. Text that fits comes back whole.
fn fit_title(text: &str, width: Pixels, measure: impl Fn(&str) -> Pixels) -> SharedString {
    if measure(text) <= width {
        return SharedString::from(text.to_owned());
    }
    let fits = |end: usize| {
        let mut candidate = text[..end].to_owned();
        candidate.push_str(ELLIPSIS);
        (measure(&candidate) <= width).then_some(candidate)
    };
    let ends: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .skip(1)
        .collect();
    let widest = ends.partition_point(|end| fits(*end).is_some());
    // Kerning can make widths non-monotonic near the limit, so confirm the prefix that gets kept.
    ends[..widest]
        .iter()
        .rev()
        .find_map(|end| fits(*end))
        .or_else(|| fits(0))
        .unwrap_or_default()
        .into()
}

fn place<E: Styled>(element: E, [x, y, width, height]: [u32; 4]) -> E {
    element
        .absolute()
        .left(layout::pixels(x))
        .top(layout::pixels(y))
        .w(layout::pixels(width))
        .h(layout::pixels(height))
}

fn image_element(image: Arc<RenderImage>) -> Img {
    img(image).object_fit(ObjectFit::Fill)
}

/// Rasterizes a bundled 32 px SVG to straight-alpha BGRA, the format GPUI images use.
fn svg_image(bytes: &[u8], size: u32) -> Arc<RenderImage> {
    let tree = resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default())
        .expect("bundled SVG parses");
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).expect("fixed image size");
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::identity(),
        &mut pixmap.as_mut(),
    );
    Arc::new(premultiplied_rgba_image(pixmap.take(), size, size))
}

/// Converts premultiplied RGBA, which `resvg` produces, into a GPUI image.
fn premultiplied_rgba_image(mut pixels: Vec<u8>, width: u32, height: u32) -> RenderImage {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        gpui::swap_rgba_pa_to_bgra(pixel);
    }
    bgra_image(pixels, width, height)
}

/// Wraps `width` × `height` straight-alpha BGRA bytes in a one-frame GPUI image.
fn bgra_image(pixels: Vec<u8>, width: u32, height: u32) -> RenderImage {
    let buffer = image::RgbaImage::from_raw(width, height, pixels)
        .expect("pixel count matches the image size");
    RenderImage::new(vec![image::Frame::new(buffer)])
}

/// The bundled close-button images.
pub(crate) struct CloseButtons {
    normal: Arc<RenderImage>,
    hovered: Arc<RenderImage>,
}

impl CloseButtons {
    pub(crate) fn load() -> Self {
        Self {
            normal: svg_image(include_bytes!("../assets/switcher/close.svg"), CLOSE_SIZE),
            hovered: svg_image(
                include_bytes!("../assets/switcher/close-hovered.svg"),
                CLOSE_SIZE,
            ),
        }
    }

    pub(crate) fn image(&self, hovered: bool) -> Arc<RenderImage> {
        Arc::clone(if hovered { &self.hovered } else { &self.normal })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Snapshot {
        serde_json::from_str(
            r#"{"workspace":0,"focused":1,"outputs":[],"windows":[
                {"id":1,"title":"Long title","app_id":"app.one","workspace":0,"output":1,"geometry":[0,0,1,1],"minimized":false,"placement":"floating"},
                {"id":2,"title":"","app_id":"app.two","workspace":0,"output":1,"geometry":[0,0,1,1],"minimized":true,"placement":"floating"},
                {"id":3,"title":"","app_id":"","workspace":0,"output":1,"geometry":[0,0,1,1],"minimized":false,"placement":"floating"}],
              "switcher":{"output":7,"chrome":4,"selected":2,"close_hover":3,"panel":[10,20,300,200],"page":"1 / 2","cards":[
                {"window":1,"geometry":[1,1,4,4],"close":[2,2,2,2],"preview":[3,3,1,1]},
                {"window":2,"geometry":[5,1,4,4],"close":[6,2,2,2],"preview":[7,3,1,1]},
                {"window":3,"geometry":[9,1,4,4],"close":[10,2,2,2],"preview":[11,3,1,1]}]}}"#,
        )
        .expect("test snapshot parses")
    }

    fn none() -> Forecasts {
        Forecasts::default()
    }

    #[test]
    fn the_open_session_only_appears_on_its_output() {
        assert!(overlay_contents(&snapshot(), &none(), 8, OverlaySlot::Primary).is_none());
        let model = overlay_contents(&snapshot(), &none(), 7, OverlaySlot::Primary)
            .expect("model for the session output");
        assert_eq!(model.panel, [10, 20, 300, 200]);
        assert_eq!(model.page.as_deref(), Some("1 / 2"));
    }

    #[test]
    fn card_titles_fall_back_and_flags_track_the_session() {
        let snapshot = snapshot();
        let model = model(&snapshot, snapshot.switcher.as_ref().expect("test session"));
        assert_eq!(model.cards[0].title.as_ref(), "Long title");
        assert_eq!(model.cards[0].app_id, "app.one");
        assert_eq!(model.cards[1].title.as_ref(), "app.two");
        assert_eq!(model.cards[2].title.as_ref(), "Untitled window");
        assert!(model.cards[1].selected);
        assert!(!model.cards[0].selected);
        assert!(model.cards[2].close_hovered);
        assert!(!model.cards[1].close_hovered);
    }

    #[test]
    fn the_prerendered_session_shows_only_while_none_is_open_and_on_its_output() {
        let mut snapshot = snapshot();
        let prerendered = model(&snapshot, snapshot.switcher.as_ref().expect("test session"));
        let forecasts = Forecasts::new(prerendered.clone(), None);
        snapshot.switcher.as_mut().expect("test session").chrome = 5;
        let live =
            overlay_contents(&snapshot, &forecasts, 7, OverlaySlot::Primary).expect("live session");
        assert_eq!(
            live.chrome, 5,
            "an open session wins over the prerendered one"
        );
        snapshot.switcher = None;
        assert_eq!(
            overlay_contents(&snapshot, &forecasts, 7, OverlaySlot::Primary),
            Some(prerendered.clone())
        );
        assert_eq!(
            overlay_contents(&snapshot, &forecasts, 8, OverlaySlot::Primary),
            None
        );
        assert_eq!(
            overlay_contents(&snapshot, &none(), 7, OverlaySlot::Primary),
            None
        );
    }

    #[test]
    fn the_reverse_surface_shows_only_a_forecast_that_differs_from_forward() {
        let mut snapshot = snapshot();
        let forward = model(&snapshot, snapshot.switcher.as_ref().expect("test session"));
        let mut reverse = forward.clone();
        reverse.selected = 3;

        let same = Forecasts::new(forward.clone(), Some(forward.clone()));
        snapshot.switcher = None;
        assert_eq!(
            overlay_contents(&snapshot, &same, 7, OverlaySlot::ReverseForecast),
            None,
            "the primary surface already draws this forecast"
        );

        let different = Forecasts::new(forward, Some(reverse.clone()));
        assert_eq!(
            overlay_contents(&snapshot, &different, 7, OverlaySlot::ReverseForecast),
            Some(reverse.clone())
        );
        assert_eq!(
            overlay_contents(&snapshot, &different, 8, OverlaySlot::ReverseForecast),
            None,
            "a forecast for another output is not drawn here"
        );

        snapshot.switcher = serde_json::from_str(
            r#"{"output":7,"chrome":9,"selected":1,"close_hover":null,"panel":[0,0,1,1],"page":null,"cards":[]}"#,
        )
        .expect("test session parses");
        assert_eq!(
            overlay_contents(&snapshot, &different, 7, OverlaySlot::ReverseForecast),
            Some(reverse),
            "an open session leaves the reverse forecast in place"
        );
    }

    #[test]
    fn single_line_keeps_the_first_1024_characters_before_removing_control_characters() {
        assert_eq!(
            single_line("first\nsecond\t\0"),
            SharedString::from("firstsecond")
        );
        let mut raw = "\n".repeat(MAX_TITLE_CHARS);
        raw.push_str("past the limit");
        assert_eq!(single_line(&raw), SharedString::from(""));
        let mut raw = "x".repeat(MAX_TITLE_CHARS - 1);
        raw.push('\u{7f}');
        raw.push('y');
        assert_eq!(
            single_line(&raw),
            SharedString::from("x".repeat(MAX_TITLE_CHARS - 1))
        );
    }

    #[test]
    fn a_control_only_title_keeps_its_slot_instead_of_falling_back_to_the_application() {
        let window = DesktopWindow {
            id: 1,
            title: "\n\0".to_owned(),
            app_id: "app.one".to_owned(),
            workspace: 0,
            output: 1,
            geometry: [0, 0, 1, 1],
            minimized: false,
            placement: "floating".to_owned(),
        };
        assert_eq!(card_title(Some(&window)).as_ref(), "");
        let mut untitled = window;
        untitled.title.clear();
        assert_eq!(card_title(Some(&untitled)).as_ref(), "app.one");
    }

    fn char_width(text: &str) -> Pixels {
        px(f32::from(
            u16::try_from(text.chars().count()).expect("short test text"),
        ))
    }

    #[test]
    fn a_title_that_fits_stays_whole() {
        assert_eq!(fit_title("short", px(5.0), char_width).as_ref(), "short");
    }

    #[test]
    fn a_cut_title_keeps_the_space_before_its_ellipsis() {
        assert_eq!(
            fit_title("that long", px(6.0), char_width).as_ref(),
            "that …"
        );
    }

    #[test]
    fn a_title_with_no_room_for_a_character_keeps_at_most_the_ellipsis() {
        assert_eq!(fit_title("wide", px(1.0), char_width).as_ref(), ELLIPSIS);
        assert_eq!(fit_title("wide", px(0.5), char_width).as_ref(), "");
    }

    #[test]
    fn close_buttons_match_their_fixed_size() {
        let buttons = CloseButtons::load();
        let size = buttons.image(false).size(0);
        assert_eq!(size.width.0, 32);
        assert_eq!(size.height.0, 32);
    }
}
