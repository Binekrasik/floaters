//! The widgets of the sound popups: the devices' sliders, and the applications on one device, which
//! take the devices' place as pages do in a mobile app.
use super::{BUTTON_REACH, Kind, Previous, ROW_PADDING, SPACE, SoundMessage, apps::App};
use crate::{
    model::locale::Strings,
    status::{
        self,
        audio::{Device, LOUDEST_APP, Level},
    },
    ui::{icons, stroke, symbol},
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use thornyui::{
    Bounds, FontWeight, Glyph, Icon, Image, Quad, Rect, Rgba, Scene, TextAlign, Theme,
    anim::{Curve, Easing, Transition},
    controls::{Levels, Tone, button_surface},
    geometry::coordinate,
    rgba,
    theme::CONTROL_RADIUS,
};
use thornyui_widgets::{
    Element, Event, EventCx, Key, LayoutCx, PaintCx, PointerButton, Size, Status, Widget,
    WidgetExt,
    widgets::{
        Align, Insets, Layer, Placement, SLIDER_REACH, SliderEnd, Stack, container, hstack,
        icon_button, layers, scroll_view, slider, text, vstack,
    },
};

/// Side of the device symbols, matching the regular taskbar's status icons.
const ICON: f32 = 16.0;
/// Side of the applications' icons in logical pixels.
pub(crate) const APP_ICON: u32 = 20;
/// Diameter of the disc behind a muted application's crossed out speaker, and the side of that.
const BADGE: f32 = 15.0;
const BADGE_SYMBOL: f32 = 13.0;
/// How far the badge's centre is inside the icon's bottom right corner.
const BADGE_INSET: f32 = 3.0;
/// The most applications listed without scrolling.
const MAX_APP_ROWS: u32 = 6;
/// The button from the applications back to the devices.
pub(super) const BACK: &str = "sound-apps-back";

/// The devices `kind` shows, with their levels.
pub(super) fn rows(kind: Kind, status: &status::Status) -> Vec<(Device, Level)> {
    [Device::Sink, Device::Source]
        .into_iter()
        .filter(|&device| match kind {
            Kind::Volume(shown) => shown == device,
            Kind::Panel => true,
            Kind::Apps(_) => false,
        })
        .filter_map(|device| Some((device, status.level(device)?)))
        .collect()
}

/// The size of `kind`'s popup with `rows` devices or applications.
pub(super) fn panel_size(kind: Kind, theme: &Theme, rows: usize) -> (u32, u32) {
    let rows = u32::try_from(rows).unwrap_or(u32::MAX).max(1);
    let row = row_height(theme);
    let content = match kind {
        Kind::Volume(_) | Kind::Panel => rows * row,
        // The next row shows by half when there are more, so it's clear that they scroll.
        Kind::Apps(_) if rows > MAX_APP_ROWS => row + MAX_APP_ROWS * row + row / 2,
        Kind::Apps(_) => row + rows * row,
    };
    (theme.scaled_width(kind.width()), content + 2 * ROW_PADDING)
}

/// The height of a slider with the space around its track.
fn row_height(theme: &Theme) -> u32 {
    theme.compact_control_height() + 2 * SLIDER_REACH
}

pub(super) const fn button_name(device: Device) -> &'static str {
    match device {
        Device::Sink => "sound-mute-output",
        Device::Source => "sound-mute-microphone",
    }
}

pub(super) const fn slider_name(device: Device) -> &'static str {
    match device {
        Device::Sink => "sound-output",
        Device::Source => "sound-microphone",
    }
}

/// The arrow that lists the applications on `device`.
pub(super) const fn arrow_name(device: Device) -> &'static str {
    match device {
        Device::Sink => "sound-output-apps",
        Device::Source => "sound-microphone-apps",
    }
}

pub(super) fn app_button_name(key: &str) -> String {
    format!("sound-mute-app {key}")
}

pub(super) fn app_slider_name(key: &str) -> String {
    format!("sound-app {key}")
}

/// The title of the list of applications on `device`, which its arrow is named after too.
pub(super) fn apps_title(strings: &Strings, device: Device) -> &str {
    match device {
        Device::Sink => &strings.apps_playing,
        Device::Source => &strings.apps_recording,
    }
}

/// What a device's button does now.
pub(super) fn button_label(strings: &Strings, device: Device, muted: bool) -> &str {
    match (device, muted) {
        (Device::Sink, false) => &strings.mute_output,
        (Device::Sink, true) => &strings.unmute_output,
        (Device::Source, false) => &strings.mute_microphone,
        (Device::Source, true) => &strings.unmute_microphone,
    }
}

/// What an [`IconControl`] shows.
enum Mark {
    /// One of the shell's symbols, fitted to the pixel grid.
    Symbol(Icon),
    /// An application's icon, with a crossed out speaker in its corner while it is muted.
    App { image: Arc<Image>, muted: bool },
}

/// An icon in a square as tall as a slider's track, optionally acting as a plain mute button that
/// takes presses as far above and below as the slider does.
struct IconControl {
    mark: Mark,
    on_press: Option<SoundMessage>,
}

impl IconControl {
    const fn new(mark: Mark) -> Self {
        Self {
            mark,
            on_press: None,
        }
    }

    fn on_press(mut self, message: SoundMessage) -> Self {
        self.on_press = Some(message);
        self
    }
}

impl Widget<SoundMessage> for IconControl {
    fn measure(&mut self, cx: &mut LayoutCx<'_>, available: Size) -> Size {
        let side = cx.theme().compact_control_height();
        Size::new(
            coordinate(side).min(available.width),
            coordinate(side + 2 * SLIDER_REACH),
        )
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        if self.on_press.is_some() {
            const FADE: Transition =
                Transition::timed(Duration::from_millis(150), Easing::Out(Curve::Expo));
            let state = cx.control_state();
            let lit = state.hovered || state.focused;
            let levels = Levels {
                hover: cx.animate("hover", f32::from(u8::from(lit)), &FADE),
                press: cx.animate("press", f32::from(u8::from(state.selected)), &FADE),
            };
            let theme = cx.theme();
            button_surface(
                cx.scene(),
                bounds.inset(0.0, coordinate(SLIDER_REACH)),
                theme,
                Tone::Plain,
                coordinate(CONTROL_RADIUS),
                levels,
                true,
            );
        }
        let theme = cx.theme();
        let centre = (
            bounds.x + bounds.width / 2.0,
            bounds.y + bounds.height / 2.0,
        );
        match &self.mark {
            Mark::Symbol(icon) => {
                draw_symbol(cx.scene(), *icon, ICON, centre, theme.text_primary);
            }
            Mark::App { image, muted } => {
                let icon = square(centre, coordinate(APP_ICON));
                cx.scene().image(icon, image, 1.0);
                if *muted {
                    let corner = (icon.right() - BADGE_INSET, icon.bottom() - BADGE_INSET);
                    muted_badge(cx.scene(), theme, corner);
                }
            }
        }
    }

    fn event(&mut self, cx: &mut EventCx<'_, SoundMessage>, event: &Event) -> Status {
        let Some(message) = &self.on_press else {
            return Status::Ignored;
        };
        match event {
            Event::PointerPressed {
                button: PointerButton::Left,
                ..
            } => {
                cx.request_paint();
                Status::Handled
            }
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Left,
            } => {
                if cx.bounds().contains(*x, *y) {
                    cx.emit(message.clone());
                }
                cx.request_paint();
                Status::Handled
            }
            Event::Key(key)
                if key.pressed
                    && !key.repeat
                    && !key.modifiers.command()
                    && matches!(key.key, Key::Enter | Key::Space) =>
            {
                cx.emit(message.clone());
                Status::Handled
            }
            _ => Status::Ignored,
        }
    }

    fn interactive(&self) -> bool {
        self.on_press.is_some()
    }

    fn focusable(&self) -> bool {
        self.on_press.is_some()
    }

    fn kind(&self) -> &'static str {
        if self.on_press.is_some() {
            "button"
        } else {
            "icon"
        }
    }
}

/// The box `side` logical pixels square around `centre`.
fn square(centre: (f32, f32), side: f32) -> Bounds {
    Bounds::new(centre.0 - side / 2.0, centre.1 - side / 2.0, side, side)
}

/// Draws one of the shell's symbols `side` logical pixels square around `centre`.
fn draw_symbol(scene: &mut Scene, icon: Icon, side: f32, centre: (f32, f32), color: Rgba) {
    let physical = stroke::physical_side(side, scene.scale());
    if let Some(mask) = symbol::icon(icon, physical) {
        stroke::draw(scene, &mask, centre.0, centre.1, color);
    }
}

/// The crossed out speaker around `centre`, on a disc that sets it off from any icon.
fn muted_badge(scene: &mut Scene, theme: &Theme, centre: (f32, f32)) {
    let disc = Rgba {
        alpha: 1.0,
        ..theme.menu_fill
    };
    scene.quad(Quad::filled(square(centre, BADGE), disc).rounded(BADGE / 2.0));
    draw_symbol(
        scene,
        icons::VOLUME_OFF,
        BADGE_SYMBOL,
        centre,
        theme.text_primary,
    );
}

/// A slider's value, which is never negative or above 255, as a whole number.
fn whole_percent(value: f32) -> u8 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "sliders keep their value inside their range"
    )]
    let percent = value.round() as u8;
    percent
}

/// `percent` in a column that fits `widest`, so the slider keeps its width.
fn percentage(strings: &Strings, percent: u16, widest: u16) -> Element<SoundMessage> {
    let widest = text(status::percent(strings, percent.max(widest))).color(rgba(0));
    let shown = text(status::percent(strings, percent)).align(TextAlign::End);
    layers(widest)
        .layer(Layer::new(shown, Placement::Fill))
        .key("percent")
}

/// What the user's changes leave on the devices' sliders besides the levels.
#[derive(Clone, Copy, Default)]
pub(super) struct Traces {
    pub(super) previous: Previous,
    /// The device whose handle is pushed past an end, and that end.
    pub(super) pushed: Option<(Device, SliderEnd)>,
}

/// The devices in a popup.
pub(super) struct DevicePage<'a> {
    pub(super) kind: Kind,
    pub(super) rows: &'a [(Device, Level)],
    pub(super) traces: Traces,
    /// The devices that applications are connected to, whose arrows work.
    pub(super) with_apps: &'a [Device],
}

/// The applications on one device.
pub(super) struct AppPage<'a> {
    pub(super) device: Device,
    pub(super) apps: &'a [(App, Arc<Image>)],
    /// The applications' levels from before the user began changing them, by key.
    pub(super) previous: &'a HashMap<String, u16>,
    pub(super) height: u32,
}

/// Where the pages go.
pub(super) struct Frame {
    /// The surface's size.
    pub(super) size: (u32, u32),
    /// The panel on it.
    pub(super) panel: Rect,
    /// How far the applications have come in over the devices, from 0 to 1.
    pub(super) turned: f32,
}

/// The popup's widgets: the devices, the applications on one of them, or both while one page takes
/// the other's place.
pub(super) fn view(
    devices: &DevicePage<'_>,
    apps: Option<&AppPage<'_>>,
    frame: &Frame,
    theme: &Theme,
    strings: &Strings,
) -> Element<SoundMessage> {
    let Frame {
        size,
        panel,
        turned,
    } = *frame;
    let width = coordinate(panel.width);
    // The applications wait past the panel's end and push the devices out over its start.
    let toward_end = if theme.is_rtl() { -width } else { width };
    let mut pages = Pages::default();
    if turned < 1.0 {
        let (_, height) = panel_size(devices.kind, theme, devices.rows.len());
        pages.add(
            device_page(devices, theme, strings).key("devices"),
            -turned * toward_end,
            height,
        );
    }
    if turned > 0.0
        && let Some(apps) = apps
    {
        pages.add(
            app_page(apps, theme, strings).key(("apps", slider_name(apps.device))),
            (1.0 - turned) * toward_end,
            apps.height,
        );
    }
    container(Element::new(pages))
        .padding(Insets {
            top: coordinate(panel.y),
            right: coordinate(size.0.saturating_sub(panel.right())),
            bottom: coordinate(size.1.saturating_sub(panel.bottom())),
            left: coordinate(panel.x),
        })
        .into()
}

/// Pages laid out over the whole panel, each at its own height and moved sideways, showing only
/// what is inside the panel.
#[derive(Default)]
struct Pages {
    pages: Vec<Element<SoundMessage>>,
    /// How far right of the panel each page is, and its height.
    places: Vec<(f32, f32)>,
}

impl Pages {
    fn add(&mut self, page: Element<SoundMessage>, x: f32, height: u32) {
        self.pages.push(page);
        self.places.push((x, coordinate(height)));
    }
}

impl Widget<SoundMessage> for Pages {
    fn children(&self) -> &[Element<SoundMessage>] {
        &self.pages
    }

    fn children_mut(&mut self) -> &mut [Element<SoundMessage>] {
        &mut self.pages
    }

    fn measure(&mut self, _: &mut LayoutCx<'_>, available: Size) -> Size {
        available
    }

    fn arrange(&mut self, cx: &mut LayoutCx<'_>, bounds: Bounds) {
        for (page, &(x, height)) in self.pages.iter_mut().zip(&self.places) {
            page.measure(cx, Size::new(bounds.width, height));
            page.arrange(
                cx,
                Bounds::new(bounds.x + x, bounds.y, bounds.width, height),
            );
        }
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        cx.scene().push_clip(bounds);
        for page in &self.pages {
            page.paint(cx);
        }
        cx.scene().pop_clip();
    }

    fn clips_children(&self) -> bool {
        true
    }
}

/// `row` between `start` and `end` logical pixels of space along the reading direction.
fn spaced(
    row: impl Into<Element<SoundMessage>>,
    start: u32,
    end: u32,
    theme: &Theme,
) -> Element<SoundMessage> {
    let (left, right) = if theme.is_rtl() {
        (end, start)
    } else {
        (start, end)
    };
    container(row)
        .padding(Insets {
            top: 0.0,
            right: coordinate(right),
            bottom: 0.0,
            left: coordinate(left),
        })
        .into()
}

/// An icon, a slider and the percentage beside each other.
fn slider_row(
    icon: Element<SoundMessage>,
    slider: Element<SoundMessage>,
    percentage: Element<SoundMessage>,
) -> Stack<SoundMessage> {
    let slider = hstack([slider, percentage])
        .spacing(coordinate(SPACE))
        .align(Align::Center);
    hstack([icon, container(slider).flex(1.0).into()])
        .spacing(coordinate(SPACE - BUTTON_REACH))
        .align(Align::Center)
}

/// Per device an icon, a slider and the percentage. The panel's icons are buttons, and its rows end
/// in the arrow to the applications.
fn device_page(page: &DevicePage<'_>, theme: &Theme, strings: &Strings) -> Element<SoundMessage> {
    let is_panel = page.kind == Kind::Panel;
    let lines = page.rows.iter().map(|&(device, level)| {
        let mark = Mark::Symbol(match device {
            Device::Sink => status::volume_icon(level),
            Device::Source => status::microphone_icon(level),
        });
        let icon = if is_panel {
            IconControl::new(mark)
                .on_press(SoundMessage::ToggleMute(device))
                .name(button_name(device))
        } else {
            IconControl::new(mark).key("icon")
        };
        let pushed = page.traces.pushed.filter(|&(pushed, _)| pushed == device);
        let slider = slider(0.0..=100.0, f32::from(level.percent))
            .on_change(move |percent| SoundMessage::Volume(device, whole_percent(percent)))
            .previous(page.traces.previous.get(device).map(f32::from))
            .overshoot(pushed.map(|(_, end)| end))
            .muted(level.muted)
            .name(slider_name(device));
        let mut row = slider_row(icon, slider, percentage(strings, level.percent, 100));
        if is_panel {
            let mut arrow = icon_button(arrow(theme, true)).plain().compact();
            if page.with_apps.contains(&device) {
                arrow = arrow.on_press(SoundMessage::ShowApps(device));
            }
            row = row.push(arrow.name(arrow_name(device)));
        }
        row.key(slider_name(device))
    });
    let end = if is_panel {
        SPACE - BUTTON_REACH
    } else {
        SPACE
    };
    let lines = vstack(lines).spacing(0.0).align(Align::Stretch);
    container(spaced(lines, SPACE - BUTTON_REACH, end, theme))
        .padding(Insets::symmetric(coordinate(ROW_PADDING), 0.0))
        .into()
}

/// The arrow onward, or back.
const fn arrow(theme: &Theme, onward: bool) -> Glyph {
    if onward == theme.is_rtl() {
        Glyph::ChevronLeft
    } else {
        Glyph::ChevronRight
    }
}

/// The way back with the title, then per application its icon as a mute button, a slider and the
/// percentage.
fn app_page(page: &AppPage<'_>, theme: &Theme, strings: &Strings) -> Element<SoundMessage> {
    let (row, padding) = (coordinate(row_height(theme)), coordinate(ROW_PADDING));
    let back = icon_button(arrow(theme, false))
        .plain()
        .compact()
        .on_press(SoundMessage::Back)
        .name(BACK);
    let title = text(apps_title(strings, page.device)).weight(FontWeight::SEMIBOLD);
    let title = hstack([back, title.into()])
        .spacing(coordinate(SPACE - BUTTON_REACH))
        .align(Align::Center);
    let start = SPACE - BUTTON_REACH;
    let header = container(spaced(title, start, SPACE, theme)).height(row);
    let content = if page.apps.is_empty() {
        let nothing = match page.device {
            Device::Sink => &strings.no_apps_playing,
            Device::Source => &strings.no_apps_recording,
        };
        container(text(nothing.as_str()).muted())
            .center()
            .height(row)
            .into()
    } else {
        let rows = page.apps.iter().map(|(app, image)| {
            let slider = app_row(page, app, image, strings);
            spaced(slider, start, SPACE, theme).key(app.key.as_str())
        });
        // The list reaches the panel's edge, where a row that scrolls by is cut off.
        let list = container(vstack(rows).spacing(0.0).align(Align::Stretch)).padding(Insets {
            bottom: padding,
            ..Insets::default()
        });
        scroll_view(list).key("apps")
    };
    container(
        vstack([header.into(), content])
            .spacing(0.0)
            .align(Align::Stretch),
    )
    .padding(Insets {
        top: padding,
        ..Insets::default()
    })
    .into()
}

fn app_row(
    page: &AppPage<'_>,
    app: &App,
    image: &Arc<Image>,
    strings: &Strings,
) -> Stack<SoundMessage> {
    let device = page.device;
    let icon = IconControl::new(Mark::App {
        image: Arc::clone(image),
        muted: app.level.muted,
    })
    .on_press(SoundMessage::ToggleAppMute(device, app.key.clone()))
    .name(app_button_name(&app.key));
    let key = app.key.clone();
    let slider = slider(0.0..=f32::from(LOUDEST_APP), f32::from(app.level.percent))
        .step(1.0)
        .on_change(move |percent| {
            SoundMessage::AppVolume(device, key.clone(), whole_percent(percent))
        })
        .previous(page.previous.get(&app.key).copied().map(f32::from))
        .muted(app.level.muted)
        .name(app_slider_name(&app.key));
    // Digits differ in width, and nothing up to 160 is wider than 200.
    slider_row(icon, slider, percentage(strings, app.level.percent, 200))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::locale::Locale,
        runtime::input::{PointerButton, PointerEvent},
        ui::widget_host::WidgetHost,
    };
    use thornyui::{Direction, TextSystem, ThemeOptions, images::fallback_icon};

    /// The panel's place on a surface with room around it.
    const LEFT: u32 = 20;
    const TOP: u32 = 12;

    fn level(percent: u16) -> Level {
        Level {
            percent,
            muted: false,
        }
    }

    fn apps(count: u32) -> Vec<(App, Arc<Image>)> {
        (0..count)
            .map(|index| {
                let app = App {
                    key: format!("app{index}"),
                    name: format!("App {index}"),
                    icon: String::new(),
                    level: level(80),
                    streams: vec![index],
                };
                (app, fallback_icon())
            })
            .collect()
    }

    /// A laid out panel and what it takes to click on it.
    struct Panel {
        host: WidgetHost<SoundMessage>,
        text: TextSystem,
        right: f32,
        bottom: f32,
    }

    impl Panel {
        /// The panel with `apps` on the output, `turned` that far to them.
        fn new(apps: &[(App, Arc<Image>)], turned: f32, direction: Direction) -> Self {
            let theme = Theme::new(ThemeOptions {
                direction,
                ..ThemeOptions::default()
            });
            let rows = [(Device::Sink, level(40)), (Device::Source, level(70))];
            let kind = if turned < 1.0 {
                Kind::Panel
            } else {
                Kind::Apps(Device::Sink)
            };
            let app_height = panel_size(Kind::Apps(Device::Sink), &theme, apps.len()).1;
            let (width, height) = match kind {
                Kind::Apps(_) => panel_size(kind, &theme, apps.len()),
                Kind::Volume(_) | Kind::Panel => panel_size(kind, &theme, rows.len()),
            };
            let panel = Rect::new(LEFT, TOP, width, height);
            let size = (width + 40, height + 30);
            let root = view(
                &DevicePage {
                    kind: Kind::Panel,
                    rows: &rows,
                    traces: Traces::default(),
                    with_apps: &[Device::Sink],
                },
                Some(&AppPage {
                    device: Device::Sink,
                    apps,
                    previous: &HashMap::new(),
                    height: app_height,
                }),
                &Frame {
                    size,
                    panel,
                    turned,
                },
                &theme,
                &Locale::resolve("en").strings,
            );
            let mut text = TextSystem::bundled_only();
            let mut host = WidgetHost::new(theme.clone(), true);
            host.view(root, &theme, size, 1.0, true);
            host.paint(&mut Scene::new(1.0), &mut text);
            Self {
                host,
                text,
                right: coordinate(panel.right()),
                bottom: coordinate(panel.bottom()),
            }
        }

        /// Clicks `at` of the way along the control called `name`, which has to be in the panel.
        fn click(&mut self, name: &str, at: f32) -> Vec<SoundMessage> {
            let bounds = self.host.bounds_of(name).expect("the control is laid out");
            assert!(bounds.x >= coordinate(LEFT) && bounds.right() <= self.right);
            assert!(bounds.y >= coordinate(TOP) && bounds.bottom() <= self.bottom);
            let (x, y) = (bounds.x + bounds.width * at, bounds.y + bounds.height / 2.0);
            let button = PointerButton::Left;
            for event in [
                PointerEvent::Press { button, x, y },
                PointerEvent::Release { button, x, y },
            ] {
                self.host.pointer(event, &mut self.text);
            }
            self.host.take_messages()
        }
    }

    #[test]
    fn the_panels_controls_stay_inside_it_and_name_their_device() {
        for direction in [Direction::LeftToRight, Direction::RightToLeft] {
            let mut panel = Panel::new(&apps(1), 0.0, direction);
            for device in [Device::Sink, Device::Source] {
                assert_eq!(
                    panel.click(button_name(device), 0.5),
                    [SoundMessage::ToggleMute(device)]
                );
                assert_eq!(
                    panel.click(slider_name(device), 0.5),
                    [SoundMessage::Volume(device, 50)]
                );
            }
            assert_eq!(
                panel.click(arrow_name(Device::Sink), 0.5),
                [SoundMessage::ShowApps(Device::Sink)]
            );
            assert_eq!(
                panel.click(arrow_name(Device::Source), 0.5),
                [],
                "nothing records"
            );
        }
    }

    #[test]
    fn applications_have_a_mute_button_and_a_slider_up_to_160() {
        for direction in [Direction::LeftToRight, Direction::RightToLeft] {
            let mut panel = Panel::new(&apps(2), 1.0, direction);
            assert!(panel.host.bounds_of(slider_name(Device::Sink)).is_none());
            assert_eq!(panel.click(BACK, 0.5), [SoundMessage::Back]);
            assert_eq!(
                panel.click(&app_button_name("app1"), 0.5),
                [SoundMessage::ToggleAppMute(Device::Sink, "app1".into())]
            );
            let (loud, quiet) = if direction == Direction::RightToLeft {
                (0.01, 0.99)
            } else {
                (0.99, 0.01)
            };
            for (at, percent) in [(loud, 160), (quiet, 0)] {
                assert_eq!(
                    panel.click(&app_slider_name("app1"), at),
                    [SoundMessage::AppVolume(
                        Device::Sink,
                        "app1".into(),
                        percent
                    )]
                );
            }
        }
    }

    #[test]
    fn a_long_list_scrolls_with_its_next_row_showing_by_half() {
        let count = MAX_APP_ROWS + 3;
        let panel = Panel::new(&apps(count), 1.0, Direction::LeftToRight);
        let shown = |index: u32| {
            let name = app_button_name(&format!("app{index}"));
            let whole = panel.host.bounds_of(&name).expect("it is laid out");
            let visible = panel.host.visible_bounds_of(&name);
            visible.map_or(0.0, |visible| visible.height / whole.height)
        };
        assert!(shown(MAX_APP_ROWS - 1) > 0.99);
        assert!((0.3..0.7).contains(&shown(MAX_APP_ROWS)));
        assert!(shown(MAX_APP_ROWS + 1) < 0.01);
    }

    #[test]
    fn a_turning_page_pushes_the_other_out_over_the_start() {
        let bounds = |turned, direction, name: &str| {
            let panel = Panel::new(&apps(1), turned, direction);
            panel.host.bounds_of(name).map(|bounds| bounds.x)
        };
        for (direction, onward) in [
            (Direction::LeftToRight, 1.0),
            (Direction::RightToLeft, -1.0),
        ] {
            let devices = |turned| bounds(turned, direction, slider_name(Device::Sink));
            let apps = |turned| bounds(turned, direction, BACK);
            assert_eq!(apps(0.0), None);
            assert_eq!(devices(1.0), None);
            let (rest, turning) = (devices(0.0).expect("shown"), devices(0.25).expect("shown"));
            assert!((turning - rest) * onward < -50.0, "{rest} to {turning}");
            let (rest, turning) = (apps(1.0).expect("shown"), apps(0.25).expect("shown"));
            assert!((turning - rest) * onward > 150.0, "{rest} from {turning}");
        }
    }

    #[test]
    fn nothing_but_the_way_back_is_left_once_the_last_application_is_gone() {
        let mut panel = Panel::new(&[], 1.0, Direction::LeftToRight);
        assert_eq!(panel.click(BACK, 0.5), [SoundMessage::Back]);
    }
}
