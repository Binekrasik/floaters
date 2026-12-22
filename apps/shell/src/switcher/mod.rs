//! The Alt+Tab overlay: panel chrome, card titles, icons and close buttons.
//!
//! Two transparent overlay layer surfaces stay mapped per output and receive no input, one per
//! [`OverlaySlot`]. The compositor owns the session, input and live previews, and draws one of them
//! between its blurred backdrop and the previews. While no session is open the surfaces hold the
//! sessions the next Alt+Tab and Alt+Shift+Tab would open, so the compositor can show either on the
//! first frame. The selected card has an accent outline; the hover fill follows the pointer, stylus or
//! finger, and the card under a press shrinks. Each render names the session its buffer shows through [`crate::runtime::surface_protocols`],
//! so the compositor never mixes chrome with other previews and shrinks a pressed card's preview along
//! with it. Only the compositor's session state
//! decides what a key or click does.
pub(crate) mod icons;

use crate::{
    app::Shell,
    runtime::{PaintOutput, SessionNameUpdate, surface_protocols::NamedSession},
    ui::{glass, layout},
};
use floaters_ipc::{Snapshot, Switcher, SwitcherCard, Window as DesktopWindow};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use thornyui::{
    Bounds, FontWeight, Image, Quad, Scene, TextSystem,
    anim::{Animated, Curve, Easing, Spring, Transition},
    controls::drop_shadow,
    geometry::coordinate,
    rgba,
    text::{fit_text, single_line},
    theme::LINE_HEIGHT,
};

/// Namespace of the overlay surface; the compositor recognizes it by this name.
pub(crate) const NAMESPACE: &str = "floaters-switcher";

const PANEL_RADIUS: f32 = 10.0;
const PANEL_FILL: u32 = 0x2020_2040;
const HOVER_FILL: u32 = 0xffff_ff26;
const CARD_RADIUS: f32 = 6.0;
/// Width of the outline around the selected card, drawn in the gap outside its bounds.
const OUTLINE_WIDTH: f32 = 2.0;
/// How much a fully pressed card shrinks.
const PRESS_SHRINK: f32 = 0.04;
const PRESS_DOWN: Transition =
    Transition::timed(Duration::from_millis(110), Easing::Out(Curve::Cubic));
const PRESS_UP: Transition = Transition::spring(Spring::from_response(0.34, 0.82));
/// The size the compositor counts a card's scale in fractions of.
const SCALE_ONE: f32 = 65536.0;
const CARD_PADDING: u32 = 5;
const ICON_INSET: u32 = 3;
pub(crate) const ICON_SIZE: u32 = 26;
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
const PANEL_SHADOW_BLUR: f32 = 40.0;
const PANEL_SHADOW_RADIUS: f32 = 10.0;
const PREVIEW_SHADOW_BLUR: f32 = 5.0;
const PREVIEW_SHADOW_RADIUS: f32 = 4.0;

/// One card, with its title resolved from the desktop snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Card {
    geometry: [u32; 4],
    close: [u32; 4],
    preview: [u32; 4],
    title: String,
    app_id: String,
    icon: String,
    window: u64,
    selected: bool,
    hovered: bool,
    close_hovered: bool,
}

/// What one output's overlay draws. Compared before repainting, so unrelated desktop changes do
/// not repaint a hidden overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Model {
    output: u32,
    pub(crate) chrome: u64,
    pub(crate) selected: u64,
    pub(crate) pressed: Option<u64>,
    panel: [u32; 4],
    page: Option<String>,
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
        pressed: switcher.pressed,
        panel: switcher.panel,
        page: switcher.page.clone(),
        cards: switcher
            .cards
            .iter()
            .map(|card| card_model(snapshot, switcher, card))
            .collect(),
        icon_generation: 0,
    }
}

/// A card sinking under a press, or coming back after one that did not end in a click.
pub(crate) struct CardPress {
    window: u64,
    /// 0 at rest, 1 fully pressed.
    level: Animated<f32>,
}

impl CardPress {
    /// Moves `press` toward what `pressed` asks for, and drops it once its card is at rest.
    pub(crate) fn track(
        press: &mut Option<Self>,
        pressed: Option<u64>,
        reduced_motion: bool,
        now: Instant,
    ) {
        if let Some(window) = pressed
            && press.as_ref().is_none_or(|press| press.window != window)
        {
            *press = Some(Self {
                window,
                level: Animated::new(0.0),
            });
        }
        let Some(active) = press else {
            return;
        };
        let (target, transition) = match (pressed, reduced_motion) {
            (Some(_), false) => (1.0, &PRESS_DOWN),
            (None, false) => (0.0, &PRESS_UP),
            (Some(_), true) => (1.0, &Transition::Instant),
            (None, true) => (0.0, &Transition::Instant),
        };
        active.level.animate_to(target, transition, now);
        if !active.level.settle(now) && pressed.is_none() {
            *press = None;
        }
    }

    /// The card's size in 65536ths. The release spring overshoots, but a card never exceeds its
    /// layout, where it would cover its neighbours' outline.
    fn scale(&self, now: Instant) -> u32 {
        let scale = 1.0 - PRESS_SHRINK * self.level.value(now).clamp(0.0, 1.0);
        layout::whole_pixels(scale * SCALE_ONE)
    }
}

/// Maps a card's layout onto the surface: shrunk around the card's centre, or unchanged at scale 1.
#[derive(Clone, Copy)]
struct Placement {
    centre: (f32, f32),
    scale: f32,
}

impl Placement {
    fn new(card: &Card, shrunk: Option<(u64, u32)>) -> Self {
        let bounds = rect_bounds(card.geometry);
        Self {
            centre: (
                bounds.x + bounds.width / 2.0,
                bounds.y + bounds.height / 2.0,
            ),
            scale: shrunk
                .filter(|(window, _)| *window == card.window)
                .map_or(1.0, |(_, scale)| coordinate(scale) / SCALE_ONE),
        }
    }

    fn place(self, bounds: Bounds) -> Bounds {
        Bounds::new(
            self.centre.0 + (bounds.x - self.centre.0) * self.scale,
            self.centre.1 + (bounds.y - self.centre.1) * self.scale,
            bounds.width * self.scale,
            bounds.height * self.scale,
        )
    }

    fn rect(self, rect: [u32; 4]) -> Bounds {
        self.place(rect_bounds(rect))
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
        icon: window.map_or_else(String::new, |window| icons::window_icon(window, None)),
        window: card.window,
        selected: switcher.selected == card.window,
        hovered: switcher.hover == Some(card.window),
        close_hovered: switcher.close_hover == Some(card.window),
    }
}

fn card_title(window: Option<&DesktopWindow>) -> String {
    let title = window.map_or("", |window| {
        if window.title.is_empty() {
            &window.app_id
        } else {
            &window.title
        }
    });
    if title.is_empty() {
        "Untitled window".to_owned()
    } else {
        single_line(title)
    }
}

/// Paints the Alt+Tab overlay for `model` into `scene` and names the session for the commit.
pub(crate) fn paint(
    shell: &Shell,
    model: Option<&Model>,
    press: Option<&CardPress>,
    now: Instant,
    scene: &mut Scene,
    text: &mut TextSystem,
) -> PaintOutput {
    let shrunk = press.map(|press| (press.window, press.scale(now)));
    let session_name = match model {
        Some(model) => SessionNameUpdate::Set(NamedSession {
            chrome: model.chrome,
            selected: model.selected,
            shrunk,
        }),
        None => SessionNameUpdate::Clear,
    };
    if let Some(model) = model {
        let panel_bounds = rect_bounds(model.panel);
        drop_shadow(scene, panel_bounds, PANEL_SHADOW_RADIUS, PANEL_SHADOW_BLUR);
        // The overlay is dark in every scheme, over the compositor's own blurred backdrop, and
        // matches the compositor's tiling indicator. The grain averages out to that fill.
        scene.quad(
            Quad::filled(panel_bounds, glass::under_grain(rgba(PANEL_FILL))).rounded(PANEL_RADIUS),
        );
        glass::grain(scene, panel_bounds, PANEL_RADIUS);
        scene.quad(
            Quad::filled(panel_bounds, rgba(0))
                .border(1.0, rgba(glass::DARK_EDGE))
                .rounded(PANEL_RADIUS),
        );
        for card in &model.cards {
            paint_card(card, Placement::new(card, shrunk), shell, scene, text);
        }
        for card in &model.cards {
            drop_shadow(
                scene,
                Placement::new(card, shrunk).rect(card.preview),
                PREVIEW_SHADOW_RADIUS,
                PREVIEW_SHADOW_BLUR,
            );
        }
        if let Some(page) = &model.page {
            let [x, y, width, height] = model.panel;
            let bounds = rect_bounds([
                x + width.saturating_sub(PAGE_WIDTH) / 2,
                (y + height).saturating_sub(PADDING + PAGE_HEIGHT),
                PAGE_WIDTH,
                PAGE_HEIGHT,
            ]);
            paint_title(scene, text, page, bounds, TEXT_SIZE, true);
        }
    }
    PaintOutput {
        session_name,
        animating: press.is_some_and(|press| press.level.is_animating(now)),
        ..PaintOutput::default()
    }
}

fn paint_card(
    card: &Card,
    placement: Placement,
    shell: &Shell,
    scene: &mut Scene,
    text: &mut TextSystem,
) {
    let [x, y, _, _] = card.geometry;
    let [close_x, close_y, _, _] = card.close;
    let title_x = x + CARD_PADDING + TITLE_LEFT;
    let title_width = close_x
        .saturating_sub(title_x + CLOSE_CLEARANCE)
        .min(TITLE_WIDTH);
    if card.hovered {
        scene.quad(
            Quad::filled(placement.rect(card.geometry), rgba(HOVER_FILL)).rounded(CARD_RADIUS),
        );
    }
    if card.selected {
        let bounds = rect_bounds(card.geometry);
        let outline = Bounds::new(
            bounds.x - OUTLINE_WIDTH,
            bounds.y - OUTLINE_WIDTH,
            bounds.width + OUTLINE_WIDTH * 2.0,
            bounds.height + OUTLINE_WIDTH * 2.0,
        );
        scene.quad(
            Quad::filled(placement.place(outline), rgba(0))
                .border(OUTLINE_WIDTH, shell.accent())
                .rounded(CARD_RADIUS + OUTLINE_WIDTH),
        );
    }
    let icon = shell.switcher_icon(&card.icon);
    scene.image(
        placement.rect([
            x + CARD_PADDING + ICON_INSET,
            y + CARD_PADDING + ICON_INSET,
            ICON_SIZE,
            ICON_SIZE,
        ]),
        &icon,
        1.0,
    );
    let fitted = fit_text(&card.title, coordinate(title_width), |candidate| {
        text.measure(candidate, TEXT_SIZE, FontWeight::MEDIUM)
    });
    paint_title(
        scene,
        text,
        &fitted,
        placement.rect([title_x, y + CARD_PADDING, title_width, TITLE_HEIGHT]),
        TEXT_SIZE * placement.scale,
        false,
    );
    let close = shell.switcher_close_button(card.close_hovered);
    scene.image(
        placement.rect([close_x, close_y, CLOSE_SIZE, CLOSE_SIZE]),
        &close,
        1.0,
    );
}

fn paint_title(
    scene: &mut Scene,
    text: &mut TextSystem,
    content: &str,
    bounds: Bounds,
    size: f32,
    centered: bool,
) {
    if content.is_empty() {
        return;
    }
    let shaped = text.shape(content, size, FontWeight::MEDIUM, scene.scale());
    let x = if centered {
        bounds.x + (bounds.width - shaped.width()) / 2.0
    } else {
        bounds.x
    };
    let y = bounds.y + (bounds.height - size * LINE_HEIGHT) / 2.0;
    scene.push_clip(bounds);
    scene.text(&shaped, x, y, rgba(0xffff_ffff));
    scene.pop_clip();
}

fn rect_bounds([x, y, width, height]: [u32; 4]) -> Bounds {
    Bounds::new(
        coordinate(x),
        coordinate(y),
        coordinate(width),
        coordinate(height),
    )
}

/// The bundled close-button images.
pub(crate) struct CloseButtons {
    normal: Arc<Image>,
    hovered: Arc<Image>,
}

impl CloseButtons {
    pub(crate) fn load() -> Self {
        Self {
            normal: Arc::new(
                thornyui::images::svg_image(
                    include_bytes!("../../assets/switcher/close.svg"),
                    CLOSE_SIZE,
                )
                .expect("bundled close SVG parses"),
            ),
            hovered: Arc::new(
                thornyui::images::svg_image(
                    include_bytes!("../../assets/switcher/close-hovered.svg"),
                    CLOSE_SIZE,
                )
                .expect("bundled close-hovered SVG parses"),
            ),
        }
    }

    pub(crate) fn image(&self, hovered: bool) -> Arc<Image> {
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
              "switcher":{"output":7,"chrome":4,"selected":2,"hover":1,"pressed":1,"close_hover":3,"panel":[10,20,300,200],"page":"1 / 2","cards":[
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
        assert_eq!(model.cards[0].title, "Long title");
        assert_eq!(model.cards[0].app_id, "app.one");
        assert_eq!(model.cards[1].title, "app.two");
        assert_eq!(model.cards[2].title, "Untitled window");
        assert!(model.cards[1].selected);
        assert!(!model.cards[0].selected);
        assert!(model.cards[2].close_hovered);
        assert!(!model.cards[1].close_hovered);
        assert!(model.cards[0].hovered);
        assert!(!model.cards[1].hovered, "the selection is not a hover");
        assert_eq!(model.pressed, Some(1));
    }

    #[test]
    fn a_press_shrinks_its_card_and_a_cancelled_one_returns_to_rest() {
        let start = Instant::now();
        let later = |ms| start + Duration::from_millis(ms);
        let mut press = None;
        CardPress::track(&mut press, Some(1), false, start);
        let scale = |press: &Option<CardPress>, now| press.as_ref().map(|press| press.scale(now));
        assert_eq!(scale(&press, start), Some(65536));
        CardPress::track(&mut press, Some(1), false, later(500));
        assert_eq!(scale(&press, later(500)), Some(62915), "4% smaller");
        assert!(
            press
                .as_ref()
                .is_some_and(|press| !press.level.is_animating(later(500)))
        );

        CardPress::track(&mut press, None, false, later(500));
        assert!(press.is_some(), "the card springs back");
        for ms in (500..3000).step_by(8) {
            assert!(scale(&press, later(ms)).is_none_or(|scale| scale <= 65536));
            CardPress::track(&mut press, None, false, later(ms));
        }
        assert!(press.is_none());

        CardPress::track(&mut press, Some(1), true, start);
        assert_eq!(scale(&press, start), Some(62915), "reduced motion jumps");
        CardPress::track(&mut press, None, true, start);
        assert!(press.is_none());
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
            always_on_top: false,
            icon_name: None,
            icon_path: None,
        };
        assert_eq!(card_title(Some(&window)), "");
        let mut untitled = window;
        untitled.title.clear();
        assert_eq!(card_title(Some(&untitled)), "app.one");
    }

    #[test]
    fn close_buttons_match_their_fixed_size() {
        let buttons = CloseButtons::load();
        let image = buttons.image(false);
        assert_eq!((image.width(), image.height()), (32, 32));
    }
}
