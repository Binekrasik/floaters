//! Regular-desktop source picker window for `org.freedesktop.impl.portal.ScreenCast`.
//!
//! The window draws its own decorations as a native `thornyui` system popup card: no application
//! title bar, a header that moves the window when dragged, the close button in the top-right
//! corner where the title bar would sit, a screen/window selector built from `thornyui` controls,
//! and a footer with "Close" and "Select" buttons. The card's drop shadow falls in a transparent
//! margin outside the window geometry.
use super::widgets::frame;
use crate::screencast::{PickerAnswer, SelectedSource, SourceCatalog};
use std::{cell::RefCell, rc::Rc};
use thornyui_app::{
    App, AppContext, AppEvent, Axis, Element, Event, EventCx, Key, LayoutCx, PaintCx,
    PointerButton, Size, Status, Widget, WidgetExt as _, WindowId,
    thornyui::{Bounds, FontWeight, Theme, ThemeOptions, Transparency, rgba, theme::ColorScheme},
    widgets::{
        Align, Insets, WindowControl, button, checkbox, container, drag_area, hstack,
        multiline_text, radio, scroll_view, spacer, text, vstack, window_button,
    },
};

/// Logical width of the picker card, which is the window geometry's width.
pub const CARD_WIDTH: f32 = 480.0;
/// Transparent margin around the card for its drop shadow, outside the window geometry.
pub const MARGIN: f32 = 28.0;
/// Total Wayland surface logical width.
pub const PICKER_WIDTH: f32 = CARD_WIDTH + 2.0 * MARGIN;
/// Element name whose measured height sets the Wayland surface height.
pub const PICKER_CARD: &str = "screencast-picker-card";
/// Named elements for automated verification and focus.
pub const SELECT_BUTTON: &str = "screencast-select";
/// Named close button in the footer.
pub const CLOSE_BUTTON: &str = "screencast-close";

const PADDING: f32 = 24.0;
const CLOSE_WIDTH: f32 = 46.0;
const CLOSE_HEIGHT: f32 = 36.0;
const FOOTER_SHADE: u32 = 0x0000_0033;
const LIST_MAX_HEIGHT: f32 = 280.0;

/// Which category tab is shown when both screens and windows are allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerTab {
    /// Connected displays (`wl_output`).
    Screens,
    /// Mapped toplevel windows (`ext-foreign-toplevel-list-v1`).
    Windows,
}

/// Output handoff from [`PickerApp`] to the Wayland runtime.
pub type PickerOutbox = Rc<RefCell<Option<PickerAnswer>>>;

/// Messages handled by [`PickerApp`].
#[derive(Clone, Debug)]
pub enum PickerMessage {
    /// Updated catalog of live displays and windows.
    Catalog(SourceCatalog),
    /// Switched between Screens and Windows tabs.
    Tab(PickerTab),
    /// Selected or toggled a source.
    Toggle(SelectedSource),
    /// Toggled the "Remember this selection" checkbox.
    Persist(bool),
    /// Confirmed the selection ("Select" button or Enter).
    Confirm,
    /// Dismissed the dialog ("Close" button, top-right close button, or Escape).
    Cancel,
}

/// Configuration for one picker dialog instance.
#[derive(Clone, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "maps directly to the ScreenCast SelectSources boolean flags"
)]
pub struct PickerConfig {
    /// Requester name shown as subtitle, if known.
    pub requester_name: String,
    /// Allow selecting monitors.
    pub allow_monitors: bool,
    /// Allow selecting windows.
    pub allow_windows: bool,
    /// Allow selecting more than one source.
    pub multiple: bool,
    /// Whether the requester asked to persist the selection.
    pub persist_requested: bool,
}

impl PickerConfig {
    /// The dialog's heading and window title, which names what the requester may capture.
    #[must_use]
    pub const fn title(&self) -> &'static str {
        match (self.allow_monitors, self.allow_windows) {
            (true, true) => "Share screen or window",
            (true, false) => "Share your screen",
            (false, true) => "Share a window",
            (false, false) => "Share content",
        }
    }
}

/// `thornyui_app::App` for the `ScreenCast` source picker window.
pub struct PickerApp {
    config: PickerConfig,
    catalog: SourceCatalog,
    tab: PickerTab,
    selected: Vec<SelectedSource>,
    persist: bool,
    theme: Theme,
    outbox: PickerOutbox,
    answered: bool,
}

impl PickerApp {
    /// Creates a new picker dialog populated with `catalog`.
    pub fn new(config: PickerConfig, catalog: SourceCatalog, outbox: PickerOutbox) -> Self {
        let tab = if config.allow_monitors {
            PickerTab::Screens
        } else {
            PickerTab::Windows
        };
        let mut app = Self {
            persist: config.persist_requested,
            config,
            catalog,
            tab,
            selected: Vec::new(),
            theme: Theme::new(ThemeOptions {
                scheme: ColorScheme::Dark,
                transparency: Transparency::Opaque,
                ..ThemeOptions::default()
            }),
            outbox,
            answered: false,
        };
        app.select_default_if_empty();
        app
    }

    fn select_default_if_empty(&mut self) {
        if !self.selected.is_empty() {
            return;
        }
        if self.tab == PickerTab::Screens && self.config.allow_monitors {
            if let Some(first) = self.catalog.outputs.first() {
                self.selected
                    .push(SelectedSource::Monitor(first.name.clone()));
            }
        } else if self.tab == PickerTab::Windows
            && self.config.allow_windows
            && let Some(first) = self.catalog.windows.first()
        {
            self.selected
                .push(SelectedSource::Window(first.identifier.clone()));
        }
    }

    fn prune_stale_selections(&mut self) {
        self.selected.retain(|source| match source {
            SelectedSource::Monitor(name) => self
                .catalog
                .outputs
                .iter()
                .any(|output| output.name == *name),
            SelectedSource::Window(id) => self
                .catalog
                .windows
                .iter()
                .any(|window| window.identifier == *id),
        });
        self.select_default_if_empty();
    }

    fn finish(&mut self, answer: PickerAnswer) {
        if self.answered {
            return;
        }
        self.answered = true;
        *self.outbox.borrow_mut() = Some(answer);
    }

    fn header(&self) -> Element<PickerMessage> {
        let mut titles = vec![Element::from(
            text(self.config.title())
                .size(18.0)
                .weight(FontWeight::SEMIBOLD),
        )];
        if !self.config.requester_name.is_empty() {
            titles.push(
                text(format!(
                    "{} wants to capture your desktop",
                    self.config.requester_name
                ))
                .size(12.0)
                .color(self.theme.text_secondary)
                .into(),
            );
        }
        let row = hstack([Element::from(vstack(titles).spacing(2.0)), spacer().into()]);
        // Dragging anywhere on the header but the close button moves the window.
        let title = drag_area(container(row).padding(Insets {
            top: 20.0,
            right: 0.0,
            bottom: 8.0,
            left: PADDING,
        }));
        let close = container(window_button(WindowControl::Close))
            .width(CLOSE_WIDTH)
            .height(CLOSE_HEIGHT);
        hstack([Element::from(title), close.into()]).into()
    }

    fn tabs(&self) -> Option<Element<PickerMessage>> {
        if !(self.config.allow_monitors && self.config.allow_windows) {
            return None;
        }
        let mut screens = button(format!("Screens ({})", self.catalog.outputs.len()))
            .on_press(PickerMessage::Tab(PickerTab::Screens));
        let mut windows = button(format!("Windows ({})", self.catalog.windows.len()))
            .on_press(PickerMessage::Tab(PickerTab::Windows));
        if self.tab == PickerTab::Screens {
            screens = screens.primary();
        } else {
            windows = windows.primary();
        }
        Some(
            hstack([
                Element::from(screens),
                Element::from(windows),
                spacer().into(),
            ])
            .spacing(8.0)
            .into(),
        )
    }

    fn source_list(&self) -> Element<PickerMessage> {
        let mut rows: Vec<Element<PickerMessage>> = Vec::new();
        match self.tab {
            PickerTab::Screens => {
                if self.catalog.outputs.is_empty() {
                    rows.push(
                        multiline_text("No displays are currently available.")
                            .color(self.theme.text_secondary)
                            .into(),
                    );
                } else {
                    for output in &self.catalog.outputs {
                        let source = SelectedSource::Monitor(output.name.clone());
                        let selected = self.selected.contains(&source);
                        rows.push(self.source_row(
                            output.label(),
                            output.detail(),
                            source,
                            selected,
                        ));
                    }
                }
            }
            PickerTab::Windows => {
                if self.catalog.windows.is_empty() {
                    rows.push(
                        multiline_text("No application windows are open.")
                            .color(self.theme.text_secondary)
                            .into(),
                    );
                } else {
                    for window in &self.catalog.windows {
                        let source = SelectedSource::Window(window.identifier.clone());
                        let selected = self.selected.contains(&source);
                        rows.push(self.source_row(
                            window.label(),
                            window.detail(),
                            source,
                            selected,
                        ));
                    }
                }
            }
        }
        let list = vstack(rows).spacing(6.0).align(Align::Stretch);
        let item_count = match self.tab {
            PickerTab::Screens => self.catalog.outputs.len(),
            PickerTab::Windows => self.catalog.windows.len(),
        };
        if item_count > 5 {
            container(scroll_view(list)).height(LIST_MAX_HEIGHT).into()
        } else {
            list.into()
        }
    }

    fn source_row(
        &self,
        label: String,
        detail: String,
        source: SelectedSource,
        selected: bool,
    ) -> Element<PickerMessage> {
        let row_message = PickerMessage::Toggle(source.clone());
        let control: Element<PickerMessage> = if self.config.multiple {
            let toggle_source = source.clone();
            checkbox(label, selected)
                .on_toggle(move |_| PickerMessage::Toggle(toggle_source.clone()))
                .into()
        } else {
            radio(label, selected)
                .on_select(PickerMessage::Toggle(source))
                .into()
        };
        let mut content = vec![control];
        if !detail.is_empty() {
            content.push(
                container(text(detail).size(12.0).color(self.theme.text_secondary))
                    .padding(Insets {
                        top: 0.0,
                        right: 0.0,
                        bottom: 0.0,
                        left: 26.0,
                    })
                    .into(),
            );
        }
        let mut box_row = container(vstack(content).spacing(2.0).align(Align::Stretch))
            .padding(Insets::symmetric(8.0, 10.0))
            .radius(6.0)
            .border(
                1.0,
                if selected {
                    self.theme.accent
                } else {
                    self.theme.control_border
                },
            );
        if selected {
            box_row = box_row.background(self.theme.selected);
        }
        Element::new(RowClick {
            child: vec![box_row.into()],
            on_click: row_message,
        })
    }

    fn footer(&self) -> Element<PickerMessage> {
        let close_btn = button("Close")
            .on_press(PickerMessage::Cancel)
            .name(CLOSE_BUTTON);
        let mut select_btn = button("Select").primary();
        if !self.selected.is_empty() {
            select_btn = select_btn.on_press(PickerMessage::Confirm);
        }
        let select_btn = select_btn.name(SELECT_BUTTON);
        container(hstack([Element::from(spacer()), close_btn, select_btn]).spacing(8.0))
            .padding(Insets::symmetric(16.0, PADDING))
            .background(rgba(FOOTER_SHADE))
            .into()
    }
}

impl App for PickerApp {
    type Message = PickerMessage;

    fn update(&mut self, message: PickerMessage, _cx: &mut AppContext<'_, PickerMessage>) {
        match message {
            PickerMessage::Catalog(catalog) => {
                self.catalog = catalog;
                self.prune_stale_selections();
            }
            PickerMessage::Tab(tab) => {
                self.tab = tab;
                if !self.config.multiple {
                    self.selected.clear();
                    self.select_default_if_empty();
                }
            }
            PickerMessage::Toggle(source) => {
                if self.config.multiple {
                    if let Some(pos) = self.selected.iter().position(|item| item == &source) {
                        self.selected.remove(pos);
                    } else {
                        self.selected.push(source);
                    }
                } else {
                    self.selected.clear();
                    self.selected.push(source);
                }
            }
            PickerMessage::Persist(persist) => self.persist = persist,
            PickerMessage::Confirm => {
                if !self.selected.is_empty() {
                    let answer = PickerAnswer::Selected {
                        sources: self.selected.clone(),
                        persist: self.persist,
                    };
                    self.finish(answer);
                }
            }
            PickerMessage::Cancel => self.finish(PickerAnswer::Cancelled),
        }
    }

    fn view(&self, _window: WindowId) -> Element<PickerMessage> {
        let mut body: Vec<Element<PickerMessage>> = Vec::new();
        if let Some(tabs) = self.tabs() {
            body.push(tabs);
        }
        body.push(self.source_list());
        if self.config.persist_requested {
            body.push(
                checkbox("Remember this selection", self.persist)
                    .on_toggle(PickerMessage::Persist)
                    .into(),
            );
        }
        let card = frame(
            vstack([
                self.header(),
                container(vstack(body).spacing(12.0).align(Align::Stretch))
                    .padding(Insets {
                        top: 8.0,
                        right: PADDING,
                        bottom: 20.0,
                        left: PADDING,
                    })
                    .into(),
                self.footer(),
            ])
            .align(Align::Stretch),
        );
        let card = container(container(card).width(CARD_WIDTH))
            .padding(MARGIN)
            .name(PICKER_CARD);
        vstack([card, spacer().into()]).into()
    }

    fn event(&self, _window: WindowId, event: &AppEvent) -> Option<PickerMessage> {
        match event {
            AppEvent::Key(key) if key.pressed && !key.repeat => match key.key {
                Key::Escape => Some(PickerMessage::Cancel),
                Key::Enter => Some(PickerMessage::Confirm),
                _ => None,
            },
            _ => None,
        }
    }

    fn theme(&self, _window: WindowId) -> Theme {
        self.theme.clone()
    }

    fn close_requested(&mut self, _window: WindowId) -> bool {
        self.finish(PickerAnswer::Cancelled);
        false
    }
}

/// Makes the full row card clickable when a pointer click lands on padding or the detail line
/// rather than the inner `radio`/`checkbox` control.
struct RowClick<M> {
    child: Vec<Element<M>>,
    on_click: M,
}

impl<M: Clone + 'static> Widget<M> for RowClick<M> {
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
        self.child[0].paint(cx);
    }

    fn event(&mut self, cx: &mut EventCx<'_, M>, event: &Event) -> Status {
        match event {
            Event::PointerPressed {
                button: PointerButton::Left,
                ..
            } => Status::Handled,
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Left,
            } if cx.bounds().contains(*x, *y) => {
                cx.emit(self.on_click.clone());
                Status::Handled
            }
            _ => Status::Ignored,
        }
    }

    fn flex(&self, axis: Axis) -> f32 {
        self.child[0].flex(axis)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screencast::{OutputInfo, WindowInfo};
    use thornyui_app::{AppHost, HostOptions, LayerSettings, thornyui::TextSystem};

    fn sample_catalog() -> SourceCatalog {
        SourceCatalog {
            outputs: vec![OutputInfo {
                global_name: 1,
                name: String::from("DP-1"),
                description: String::from("Primary Monitor"),
                position: (0, 0),
                size: (1920, 1080),
                refresh_mhz: 60_000,
            }],
            windows: vec![WindowInfo {
                identifier: String::from("win-1"),
                title: String::from("Terminal"),
                app_id: String::from("kitty"),
            }],
        }
    }

    #[test]
    fn picker_defaults_to_first_monitor_and_confirms_or_cancels() {
        let outbox = PickerOutbox::default();
        let mut host = AppHost::new(
            PickerApp::new(
                PickerConfig {
                    requester_name: String::from("OBS Studio"),
                    allow_monitors: true,
                    allow_windows: true,
                    multiple: false,
                    persist_requested: false,
                },
                sample_catalog(),
                Rc::clone(&outbox),
            ),
            HostOptions::new(TextSystem::bundled_only()),
        );
        host.start(LayerSettings::default());
        let _ = host.proxy().send(PickerMessage::Confirm);
        host.tick(std::time::Instant::now());
        assert_eq!(
            *outbox.borrow(),
            Some(PickerAnswer::Selected {
                sources: vec![SelectedSource::Monitor(String::from("DP-1"))],
                persist: false,
            })
        );
    }

    #[test]
    fn picker_tab_switch_selects_window() {
        let outbox = PickerOutbox::default();
        let mut host = AppHost::new(
            PickerApp::new(
                PickerConfig {
                    requester_name: String::new(),
                    allow_monitors: true,
                    allow_windows: true,
                    multiple: false,
                    persist_requested: true,
                },
                sample_catalog(),
                Rc::clone(&outbox),
            ),
            HostOptions::new(TextSystem::bundled_only()),
        );
        host.start(LayerSettings::default());
        let _ = host.proxy().send(PickerMessage::Tab(PickerTab::Windows));
        let _ = host.proxy().send(PickerMessage::Confirm);
        host.tick(std::time::Instant::now());
        assert_eq!(
            *outbox.borrow(),
            Some(PickerAnswer::Selected {
                sources: vec![SelectedSource::Window(String::from("win-1"))],
                persist: true,
            })
        );
    }

    #[test]
    fn picker_cancel_reports_cancelled() {
        let outbox = PickerOutbox::default();
        let mut host = AppHost::new(
            PickerApp::new(
                PickerConfig {
                    requester_name: String::new(),
                    allow_monitors: true,
                    allow_windows: false,
                    multiple: false,
                    persist_requested: false,
                },
                sample_catalog(),
                Rc::clone(&outbox),
            ),
            HostOptions::new(TextSystem::bundled_only()),
        );
        host.start(LayerSettings::default());
        let _ = host.proxy().send(PickerMessage::Cancel);
        host.tick(std::time::Instant::now());
        assert_eq!(*outbox.borrow(), Some(PickerAnswer::Cancelled));
    }
}
