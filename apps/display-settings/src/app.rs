//! The display settings window: the arrangement canvas, the selected output's options and the
//! OK, Cancel and Apply buttons, in Windows XP's order.
//!
//! The window works on a [`Model`] of staged settings. Edits change only the model; Apply and OK
//! hand the staged settings to the IPC worker as one patch and follow the [`Flow`] until the
//! compositor commits, refuses or reverts them. With `--fixture`, a canned description stands in
//! for the compositor and Apply takes effect at once.
use crate::{
    apply::{Action, Flow, Phase},
    arrangement::{self, arrangement},
    dropdown::{dropdown, list_layer},
    ipc::{Client, Event, Progress, Request},
    model::{Display, Model, Resolution, Topology, refresh_labels},
};
use floaters_ipc::outputs::{Support, Transform};
use floaters_ui::appearance::Appearance;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use thornyui_app::{
    App, AppContext, AppEvent, Decorations, Element, Icon, Key, KeyEvent, SendError, TimerId,
    WidgetExt, WindowId, WindowState, hstack,
    thornyui::{Image, Theme, text::FontWeight, theme::TEXT_CAPTION},
    vstack,
    widgets::{
        self, Align, Insets, button, checkbox, container, heading, layers, scroll_view, slider,
        spacer, spinner, switch, text, title_bar,
    },
};

/// The window's application id, which names its desktop entry and icon.
pub const APP_ID: &str = "floaters-display-settings";
/// The window's title.
pub const TITLE: &str = "Display settings";
/// The app icon, on a 128-unit grid.
const ICON_SVG: &[u8] = include_bytes!("../assets/icons/floaters-display-settings.svg");
/// The icon redrawn on the pixel grid of 16 px.
const ICON_16_SVG: &[u8] = include_bytes!("../assets/icons/floaters-display-settings-16.svg");
/// Space between the window's edges and its content.
const PAGE_PADDING: f32 = 18.0;
/// Space inside a card around its rows.
const CARD_PADDING: f32 = 16.0;
/// Space between an option row's label and its control.
const ROW_GAP: f32 = 12.0;
/// Width of the label column in option rows.
const LABEL_WIDTH: f32 = 150.0;
/// Width of dropdown buttons.
const FIELD_WIDTH: f32 = 260.0;
/// Width of the value next to a slider.
const VALUE_WIDTH: f32 = 72.0;
/// Height of the arrangement canvas.
const CANVAS_HEIGHT: f32 = 260.0;
/// The outline `thornyui` draws around a floating window, which the content sits inside.
const WINDOW_OUTLINE: f32 = 1.0;
/// Narrowest the window gets: an option row with a dropdown inside a card, inside the page.
const MIN_WIDTH: f32 =
    2.0 * (WINDOW_OUTLINE + PAGE_PADDING + CARD_PADDING) + LABEL_WIDTH + ROW_GAP + FIELD_WIDTH;
/// Widest the content gets; a maximized window centres it.
const MAX_CONTENT_WIDTH: f32 = 1000.0;
/// Space between cards.
const SECTION_GAP: f32 = 14.0;
/// Rotations in the orientation list's order.
const TRANSFORMS: [(Transform, &str); 4] = [
    (Transform::Normal, "Landscape"),
    (Transform::Rotate90, "Portrait"),
    (Transform::Rotate180, "Landscape (flipped)"),
    (Transform::Rotate270, "Portrait (flipped)"),
];

/// Where the outputs come from.
pub enum Source {
    /// The compositor at this IPC socket.
    Compositor(PathBuf),
    /// A canned description, for working on the window without a compositor.
    Fixture(Box<Topology>),
}

/// A dropdown's purpose, which also names its button for the list to anchor to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// Mode size.
    Resolution,
    /// Rotation.
    Orientation,
    /// ICC profile.
    ColorProfile,
}

impl Field {
    const fn name(self) -> &'static str {
        match self {
            Self::Resolution => "resolution",
            Self::Orientation => "orientation",
            Self::ColorProfile => "colour-profile",
        }
    }
}

/// What the window's widgets and the IPC worker report.
#[derive(Clone, Debug)]
pub enum Message {
    /// Output `index` was clicked on the canvas.
    Select(usize),
    /// An arrow key on the canvas, as a unit step.
    Arrow(i32, i32),
    /// Output `index` was dropped at a logical position.
    Move(usize, [i32; 2]),
    /// "Use this display" was flipped.
    Enable(bool),
    /// "Make this my main display" was ticked.
    Primary(bool),
    /// A dropdown's button was pressed.
    Open(Field),
    /// The open dropdown was dismissed.
    Dismiss,
    /// A dropdown's choice was picked.
    Pick(Field, usize),
    /// The overscan slider moved.
    Overscan(f32),
    /// The refresh rate slider moved to this rate's index.
    Refresh(f32),
    /// The scale slider moved to this index of [`crate::model::Display::scales`].
    Scale(f32),
    /// The variable refresh rate switch was flipped.
    Vrr(bool),
    /// The HDR switch was flipped.
    Hdr(bool),
    /// OK.
    Ok,
    /// Cancel.
    Cancel,
    /// Apply.
    Apply,
    /// The IPC worker reported something.
    Ipc(Event),
    /// A second of a trial passed.
    Tick,
}

/// What the window shows above the options.
#[derive(Clone, Debug, PartialEq)]
enum Status {
    /// Waiting for the first description.
    Loading,
    /// The compositor can't describe its outputs.
    Unavailable(String),
    /// Outputs are known.
    Ready(Model),
}

/// The display settings application.
pub struct DisplaySettings {
    source: Source,
    client: Option<Client>,
    status: Status,
    /// The compositor connection failed with this, if it did.
    disconnected: Option<String>,
    flow: Flow,
    /// The topology epoch when the last change started.
    applied_at: Option<u64>,
    open: Option<Field>,
    ticker: Option<TimerId>,
    appearance: Appearance,
    icon: Option<Icon>,
}

impl DisplaySettings {
    /// The application reading outputs from `source`, drawn in `appearance`.
    pub fn new(source: Source, appearance: Appearance) -> Self {
        let status = match &source {
            Source::Fixture(topology) => Status::Ready(Model::new((**topology).clone())),
            Source::Compositor(_) => Status::Loading,
        };
        Self {
            source,
            client: None,
            status,
            disconnected: None,
            flow: Flow::new(),
            applied_at: None,
            open: None,
            ticker: None,
            appearance,
            icon: Some(app_icon()),
        }
    }

    /// The outputs and staged settings, once the compositor described them.
    pub fn model(&self) -> Option<&Model> {
        match &self.status {
            Status::Ready(model) => Some(model),
            Status::Loading | Status::Unavailable(_) => None,
        }
    }

    /// Where the last change stands.
    pub const fn flow(&self) -> &Flow {
        &self.flow
    }

    /// The dropdown whose list is open.
    pub const fn open_dropdown(&self) -> Option<Field> {
        self.open
    }

    fn model_mut(&mut self) -> Option<&mut Model> {
        match &mut self.status {
            Status::Ready(model) => Some(model),
            Status::Loading | Status::Unavailable(_) => None,
        }
    }

    /// Whether the controls take input: outputs are known and no change is on its way.
    fn editable(&self) -> bool {
        self.model().is_some() && !self.flow.busy()
    }

    fn connected(&self) -> bool {
        match self.source {
            Source::Fixture(_) => true,
            Source::Compositor(_) => self.disconnected.is_none(),
        }
    }

    /// Sends the staged settings; `close` is true for OK.
    fn apply(&mut self, close: bool, cx: &mut AppContext<'_, Message>) {
        let Some(model) = self.model() else {
            return;
        };
        if !model.is_dirty() {
            if close {
                cx.exit();
            }
            return;
        }
        let epoch = model.topology_epoch();
        let request = Request::Apply {
            fields: model.patch(),
            topology_epoch: epoch,
        };
        if !self.flow.start(close) {
            return;
        }
        self.open = None;
        self.applied_at = Some(epoch);
        if let Some(model) = self.model_mut() {
            model.remember_submission();
        }
        match (&self.source, &self.client) {
            (Source::Fixture(_), _) => {
                if let Some(model) = self.model_mut() {
                    model.mark_applied();
                }
                let action = self
                    .flow
                    .progress(Progress::Committed { saved: true }, Instant::now());
                self.act(action, cx);
            }
            (Source::Compositor(_), Some(client)) => {
                if !client.send(request) {
                    let action = self.flow.progress(
                        Progress::Rejected("The connection to Floaters is busy.".into()),
                        Instant::now(),
                    );
                    self.act(action, cx);
                }
            }
            (Source::Compositor(_), None) => {
                let action = self.flow.progress(
                    Progress::Rejected("Floaters can't be reached.".into()),
                    Instant::now(),
                );
                self.act(action, cx);
            }
        }
    }

    fn act(&mut self, action: Action, cx: &mut AppContext<'_, Message>) {
        match action {
            Action::Stay => {}
            Action::Close => cx.exit(),
            Action::Revert => {
                if let Some(client) = &self.client {
                    client.send(Request::Cancel);
                }
            }
        }
        let in_trial = matches!(self.flow.phase(), Phase::Trial { .. });
        match (in_trial, self.ticker) {
            (true, None) => {
                self.ticker = Some(cx.every(Duration::from_millis(250), || Message::Tick));
            }
            (false, Some(timer)) => {
                cx.cancel_timer(timer);
                self.ticker = None;
            }
            _ => {}
        }
    }

    fn ipc(&mut self, event: Event, cx: &mut AppContext<'_, Message>) {
        match event {
            Event::Connected => self.disconnected = None,
            Event::Disconnected(reason) => {
                self.disconnected = Some(reason);
                let action = self.flow.disconnected();
                self.act(action, cx);
            }
            Event::Unavailable(reason) => self.status = Status::Unavailable(reason),
            Event::Topology(topology) => {
                let epoch = topology.outputs.topology_epoch;
                match &mut self.status {
                    Status::Ready(model) => model.reload(*topology),
                    Status::Loading | Status::Unavailable(_) => {
                        self.status = Status::Ready(Model::new(*topology));
                    }
                }
                self.discard_if_committed(epoch);
            }
            Event::Transaction(progress) => {
                let action = self.flow.progress(progress, Instant::now());
                if self.flow.committed
                    && let Some(epoch) = self.model().map(Model::topology_epoch)
                {
                    self.discard_if_committed(epoch);
                }
                self.act(action, cx);
            }
        }
    }

    /// After a commit, the first description from a newer epoch replaces the staged settings.
    fn discard_if_committed(&mut self, epoch: u64) {
        if self.flow.committed && self.applied_at.is_some_and(|at| at != epoch) {
            self.flow.committed = false;
            self.applied_at = None;
            if let Some(model) = self.model_mut() {
                model.discard_edits();
            }
        }
    }

    fn pick(&mut self, field: Field, index: usize) {
        self.open = None;
        let Some(model) = self.model_mut() else {
            return;
        };
        let selected = model.selected_index();
        let Some(display) = model.selected() else {
            return;
        };
        match field {
            Field::Resolution => {
                if let Some(resolution) = display.resolutions().get(index).copied() {
                    model.set_resolution(selected, resolution);
                }
            }
            Field::Orientation => {
                if let Some((transform, _)) = TRANSFORMS.get(index) {
                    model.set_transform(selected, *transform);
                }
            }
            Field::ColorProfile => {
                let profile = index.checked_sub(1).and_then(|index| {
                    display
                        .description
                        .supports
                        .color_profiles
                        .get(index)
                        .map(|p| p.path.clone())
                });
                if index == 0 || profile.is_some() {
                    model.set_color_profile(selected, profile);
                }
            }
        }
    }

    /// Applies an edit to the selected output.
    fn edit(&mut self, change: impl FnOnce(&mut Model, usize)) {
        if !self.editable() {
            return;
        }
        if let Some(model) = self.model_mut() {
            let selected = model.selected_index();
            change(model, selected);
        }
    }
}

/// The icon as a theme name and rasters of the bundled SVG.
fn app_icon() -> Icon {
    let images: Vec<Arc<Image>> = [
        (ICON_16_SVG, 16),
        (ICON_SVG, 32),
        (ICON_SVG, 64),
        (ICON_SVG, 128),
    ]
    .into_iter()
    .filter_map(|(svg, size)| thornyui_app::thornyui::images::svg_image(svg, size))
    .map(Arc::new)
    .collect();
    let mut icon = Icon::named(APP_ID);
    for image in images {
        icon = icon.with_image(image);
    }
    icon
}

impl App for DisplaySettings {
    type Message = Message;

    fn start(&mut self, cx: &mut AppContext<'_, Message>) {
        if let Source::Compositor(socket) = &self.source {
            let proxy = cx.proxy();
            let sink =
                move |event| !matches!(proxy.send(Message::Ipc(event)), Err(SendError::Closed(_)));
            match Client::start(socket.clone(), sink) {
                Ok(client) => self.client = Some(client),
                Err(error) => {
                    tracing::error!(%error, "can't start the IPC worker");
                    self.disconnected = Some(format!("Couldn't start the IPC worker: {error}"));
                }
            }
        }
    }

    fn event(&self, _window: WindowId, event: &AppEvent) -> Option<Message> {
        // Escape works like Cancel once no widget, such as an open list, wants it.
        match event {
            AppEvent::Key(KeyEvent {
                key: Key::Escape,
                pressed: true,
                repeat: false,
                ..
            }) => Some(Message::Cancel),
            _ => None,
        }
    }

    fn update(&mut self, message: Message, cx: &mut AppContext<'_, Message>) {
        match message {
            Message::Select(index) => {
                if let Some(model) = self.model_mut() {
                    model.select(index);
                }
                self.open = None;
            }
            Message::Arrow(dx, dy) => {
                if let Some(model) = self.model_mut()
                    && let Some(next) = model.neighbour(dx, dy)
                {
                    model.select(next);
                }
            }
            Message::Move(index, position) => {
                if self.editable()
                    && let Some(model) = self.model_mut()
                {
                    model.move_to(index, position);
                }
            }
            Message::Enable(on) => self.edit(|m, i| m.set_enabled(i, on)),
            Message::Primary(on) => {
                if on {
                    self.edit(Model::set_primary);
                }
            }
            Message::Open(field) => {
                if self.editable() {
                    self.open = Some(field);
                }
            }
            Message::Dismiss => self.open = None,
            Message::Pick(field, index) => {
                if self.editable() {
                    self.pick(field, index);
                }
            }
            Message::Overscan(value) => self.edit(|m, i| m.set_overscan(i, to_u8(value))),
            Message::Refresh(value) => self.edit(|m, i| {
                let id = m.selected().and_then(|d| {
                    d.refresh_modes()
                        .get(usize::from(to_u8(value)))
                        .map(|mode| mode.id.clone())
                });
                if let Some(id) = id {
                    m.set_mode(i, &id);
                }
            }),
            Message::Scale(value) => self.edit(|m, i| {
                let scale = m
                    .selected()
                    .and_then(|d| d.scales().get(usize::from(to_u8(value))).copied());
                if let Some(scale) = scale {
                    m.set_scale(i, scale);
                }
            }),
            Message::Vrr(on) => self.edit(|m, i| m.set_vrr(i, on)),
            Message::Hdr(on) => self.edit(|m, i| m.set_hdr(i, on)),
            Message::Apply => self.apply(false, cx),
            Message::Ok => {
                if self.flow.busy() {
                    return;
                }
                self.apply(true, cx);
            }
            Message::Cancel => {
                let action = self.flow.cancel();
                self.act(action, cx);
            }
            Message::Ipc(event) => self.ipc(event, cx),
            Message::Tick => {
                if !matches!(self.flow.phase(), Phase::Trial { .. }) {
                    self.act(Action::Stay, cx);
                }
            }
        }
    }

    fn view(&self, _window: WindowId) -> Element<Message> {
        let body: Element<Message> = match &self.status {
            Status::Loading => placeholder(
                Some("Looking for displays…"),
                self.disconnected.as_deref(),
                !self.connected(),
            ),
            Status::Unavailable(reason) => placeholder(None, Some(reason), true),
            Status::Ready(model) if model.displays().is_empty() => {
                placeholder(None, Some("No displays are connected."), true)
            }
            Status::Ready(model) => self.settings(model),
        };
        // The options scroll; the buttons stay in reach at the bottom.
        let content = vstack![
            scroll_view(container(body).padding(Insets {
                top: PAGE_PADDING,
                left: PAGE_PADDING,
                right: PAGE_PADDING,
                bottom: 4.0,
            }))
            .name("options"),
            container(self.buttons()).padding(Insets {
                top: 10.0,
                left: PAGE_PADDING,
                right: PAGE_PADDING,
                bottom: 16.0,
            }),
        ];
        let content =
            container(container(content).max_width(MAX_CONTENT_WIDTH)).align_x(Align::Center);
        let mut view = layers(content);
        if let (Some(field), Some(display)) = (self.open, self.model().and_then(Model::selected)) {
            let (choices, current) = choices(field, display);
            view = view.layer(list_layer(
                field.name(),
                &choices,
                current,
                FIELD_WIDTH,
                move |index| Message::Pick(field, index),
                Message::Dismiss,
            ));
        }
        view.into()
    }

    fn title(&self, _window: WindowId) -> String {
        TITLE.to_owned()
    }

    fn icon(&self, _window: WindowId) -> Option<Icon> {
        self.icon.clone()
    }

    fn theme(&self, _window: WindowId) -> Theme {
        self.appearance.theme()
    }

    fn decorations(&self, _window: WindowId, state: &WindowState) -> Decorations<Message> {
        Decorations::adaptive(state, title_bar())
    }

    fn close_requested(&mut self, _window: WindowId) -> bool {
        // Closing during a change works like Cancel: it reverts the change, and the window
        // closes once the compositor reports the end of it.
        match self.flow.cancel() {
            Action::Close => true,
            Action::Revert => {
                if let Some(client) = &self.client {
                    client.send(Request::Cancel);
                }
                false
            }
            Action::Stay => false,
        }
    }
}

impl DisplaySettings {
    fn settings(&self, model: &Model) -> Element<Message> {
        let editable = self.editable();
        let items: Vec<arrangement::Item> = model
            .displays()
            .iter()
            .map(|d| arrangement::Item {
                number: d.number,
                rect: d.rect(),
                enabled: d.staged.enabled,
            })
            .collect();
        let mut canvas = arrangement(items, model.selected_index(), CANVAS_HEIGHT)
            .on_select(Message::Select)
            .on_arrow(Message::Arrow);
        let movable = model.selected().is_some_and(|d| {
            !matches!(d.description.supports.position, Support::Unsupported { .. })
        });
        if editable && movable {
            canvas = canvas.on_move(Message::Move);
        }
        let mut sections: Vec<Element<Message>> = vec![
            container(canvas.name("arrangement"))
                .card()
                .padding(0.0)
                .clip(true)
                .into(),
        ];
        if let Some(banner) = self.banner() {
            sections.push(banner);
        }
        if let Some(display) = model.selected() {
            sections.push(self.header(model, display));
            sections.push(self.screen(display));
            sections.push(self.refresh(display));
            sections.push(self.colour(display));
        }
        widgets::vstack(sections).spacing(SECTION_GAP).into()
    }

    /// The trial countdown, the last change's outcome or the lost connection, if any.
    fn banner(&self) -> Option<Element<Message>> {
        let line = |content: Element<Message>| -> Element<Message> {
            container(content).card().padding(12.0).into()
        };
        if let Phase::Trial { .. } = self.flow.phase() {
            let detail = match self.flow.seconds_left(Instant::now()) {
                Some(seconds) => {
                    let unit = if seconds == 1 { "second" } else { "seconds" };
                    format!(
                        "Choose Keep changes on your screen within {seconds} {unit}, or your previous settings come back."
                    )
                }
                None => "Choose Keep changes on your screen, or your previous settings come back."
                    .to_owned(),
            };
            return Some(line(
                vstack![
                    text("Keep these display settings?").weight(FontWeight::SEMIBOLD),
                    text(detail).multiline(),
                ]
                .spacing(4.0)
                .into(),
            ));
        }
        if self.flow.phase() == Phase::Applying {
            return Some(line(
                hstack![spinner(16.0), text("Applying the display settings…")]
                    .spacing(10.0)
                    .align(Align::Center)
                    .into(),
            ));
        }
        if let Some(reason) = &self.disconnected {
            return Some(line(
                text(format!("Floaters can't be reached. {reason}"))
                    .multiline()
                    .into(),
            ));
        }
        self.flow
            .notice()
            .map(|notice| line(text(notice.text()).multiline().into()))
    }

    fn header(&self, model: &Model, display: &Display) -> Element<Message> {
        let editable = self.editable();
        let index = model.selected_index();
        let mut toggles: Vec<Element<Message>> = Vec::new();
        let mut reasons: Vec<&str> = Vec::new();
        if model.displays().len() >= 2 {
            let support = &display.description.supports.enable;
            let on = display.staged.enabled;
            let allowed = supported(support) && (!on || model.can_disable(index));
            let mut toggle = switch("Use this display", on);
            if editable && allowed {
                toggle = toggle.on_toggle(Message::Enable);
            }
            toggles.push(toggle.into());
            reasons.extend(reason(support));
        }
        // With one display, it's the main one; there's nothing to choose.
        if model.displays().len() >= 2 {
            let primary = model.staged_primary() == index;
            let support = &display.description.supports.position;
            let mut main = checkbox("Make this my main display", primary);
            if editable && !primary && display.staged.enabled && supported(support) {
                main = main.on_toggle(Message::Primary);
            }
            toggles.push(main.into());
            reasons.extend(reason(support));
        }
        let mut rows: Vec<Element<Message>> = vec![
            heading(3, display.title()).into(),
            widgets::hstack(toggles)
                .spacing(24.0)
                .align(Align::Center)
                .into(),
        ];
        rows.extend(reasons.into_iter().map(muted));
        widgets::vstack(rows).spacing(8.0).into()
    }

    fn screen(&self, display: &Display) -> Element<Message> {
        let editable = self.editable() && display.staged.enabled;
        let supports = &display.description.supports;
        let (choices_resolution, current) = choices(Field::Resolution, display);
        let resolution_label = current
            .and_then(|i| choices_resolution.get(i).cloned())
            .unwrap_or_else(|| "Unknown".into());
        let orientation_label = TRANSFORMS
            .iter()
            .find(|(t, _)| *t == display.staged.transform)
            .map_or("Landscape", |(_, label)| label);
        let scales = display.scales();
        let mut scale = slider(
            0.0..=index_f32(scales.len().saturating_sub(1).max(1)),
            index_f32(display.scale_index()),
        )
        .step(1.0)
        .previous(Some(index_f32(display.applied_scale_index())));
        if editable && scales.len() > 1 && supported(&supports.scale) {
            scale = scale.on_change(Message::Scale);
        }
        let overscan_max = supports.overscan_max.min(40);
        let mut overscan = slider(
            0.0..=f32::from(overscan_max.max(1)),
            f32::from(display.staged.overscan),
        )
        .step(1.0)
        .previous(Some(f32::from(display.description.current.overscan)));
        if editable && overscan_max > 0 && supported(&supports.overscan) {
            overscan = overscan.on_change(Message::Overscan);
        }
        card(
            "Screen",
            vec![
                row(
                    "Resolution",
                    field(
                        Field::Resolution,
                        resolution_label,
                        editable && choices_resolution.len() > 1 && supported(&supports.mode),
                    ),
                    reason(&supports.mode),
                ),
                row(
                    "Orientation",
                    field(
                        Field::Orientation,
                        orientation_label.to_owned(),
                        editable && supported(&supports.transform),
                    ),
                    reason(&supports.transform),
                ),
                row(
                    "Scale",
                    with_value(
                        Element::from(scale).name("scale"),
                        percent(display.staged.scale),
                    ),
                    reason(&supports.scale),
                ),
                row(
                    "Overscan",
                    with_value(overscan.into(), format!("{} %", display.staged.overscan)),
                    reason(&supports.overscan),
                ),
            ],
        )
    }

    fn refresh(&self, display: &Display) -> Element<Message> {
        let editable = self.editable() && display.staged.enabled;
        let supports = &display.description.supports;
        let modes = display.refresh_modes();
        let rates: Vec<u32> = modes.iter().map(|m| m.refresh_mhz).collect();
        let labels = refresh_labels(&rates);
        let current = display
            .mode()
            .and_then(|mode| modes.iter().position(|m| m.refresh_mhz == mode.refresh_mhz))
            .unwrap_or(0);
        let last = rates.len().saturating_sub(1);
        let mut rate = slider(0.0..=index_f32(last.max(1)), index_f32(current))
            .step(1.0)
            .previous(display.applied_refresh_index().map(index_f32));
        if editable && rates.len() > 1 && supported(&supports.mode) {
            rate = rate.on_change(Message::Refresh);
        }
        let value = labels.get(current).cloned().unwrap_or_default();
        let mut vrr = switch("Variable refresh rate", display.staged.vrr);
        if editable && supported(&supports.vrr) {
            vrr = vrr.on_toggle(Message::Vrr);
        }
        card(
            "Refresh rate",
            vec![
                row(
                    "Refresh rate",
                    with_value(rate.into(), value),
                    reason(&supports.mode),
                ),
                row("", vrr.into(), reason(&supports.vrr)),
            ],
        )
    }

    fn colour(&self, display: &Display) -> Element<Message> {
        let editable = self.editable() && display.staged.enabled;
        let supports = &display.description.supports;
        // Brightness has no backend: the slider shows full brightness and takes no input.
        let brightness = slider::<Message>(0.0..=100.0, 100.0);
        let mut hdr = switch("HDR", display.staged.hdr);
        if editable && supported(&supports.hdr) {
            hdr = hdr.on_toggle(Message::Hdr);
        }
        let (profiles, current) = choices(Field::ColorProfile, display);
        let profile_label = current
            .and_then(|i| profiles.get(i).cloned())
            .unwrap_or_else(|| "None".into());
        card(
            "Colour",
            vec![
                row(
                    "Brightness",
                    with_value(brightness.into(), "100 %".into()),
                    None,
                ),
                row("", hdr.into(), reason(&supports.hdr)),
                row(
                    "Colour profile",
                    field(
                        Field::ColorProfile,
                        profile_label,
                        editable && supported(&supports.color_profile),
                    ),
                    reason(&supports.color_profile),
                ),
            ],
        )
    }

    fn buttons(&self) -> Element<Message> {
        let busy = self.flow.busy();
        let dirty = self.model().is_some_and(Model::is_dirty);
        let ok = button("OK").primary();
        let ok = if busy { ok } else { ok.on_press(Message::Ok) };
        let apply = button("Apply");
        let apply = if dirty && !busy && self.connected() {
            apply.on_press(Message::Apply)
        } else {
            apply
        };
        hstack![
            spacer(),
            ok.name("ok"),
            button("Cancel").on_press(Message::Cancel).name("cancel"),
            apply.name("apply"),
        ]
        .spacing(8.0)
        .into()
    }
}

fn supported(support: &Support) -> bool {
    !matches!(support, Support::Unsupported { .. })
}

fn reason(support: &Support) -> Option<&str> {
    match support {
        Support::Unsupported { reason } => Some(reason.as_str()),
        Support::Live | Support::Confirm => None,
    }
}

fn muted(content: &str) -> Element<Message> {
    text(content).muted().size(TEXT_CAPTION).multiline().into()
}

fn placeholder(title: Option<&str>, detail: Option<&str>, idle: bool) -> Element<Message> {
    let mut rows: Vec<Element<Message>> = Vec::new();
    if let Some(title) = title {
        let line: Element<Message> = if idle {
            text(title).into()
        } else {
            hstack![spinner(16.0), text(title)]
                .spacing(10.0)
                .align(Align::Center)
                .into()
        };
        rows.push(line);
    }
    if let Some(detail) = detail {
        rows.push(text(detail).multiline().into());
    }
    container(widgets::vstack(rows).spacing(8.0))
        .card()
        .padding(CARD_PADDING)
        .into()
}

/// A titled card of option rows.
fn card(title: &str, rows: Vec<Element<Message>>) -> Element<Message> {
    container(widgets::vstack(std::iter::once(heading(3, title).into()).chain(rows)).spacing(10.0))
        .card()
        .padding(CARD_PADDING)
        .into()
}

/// A label, its control and, below, the reason the control is off.
fn row(label: &str, control: Element<Message>, why: Option<&str>) -> Element<Message> {
    let line = hstack![container(text(label)).width(LABEL_WIDTH), control]
        .spacing(ROW_GAP)
        .align(Align::Center);
    match why {
        Some(why) => vstack![
            line,
            container(muted(why)).padding(Insets {
                left: LABEL_WIDTH + ROW_GAP,
                ..Insets::default()
            }),
        ]
        .spacing(4.0)
        .into(),
        None => line.into(),
    }
}

/// A slider with its value to the right.
fn with_value(control: Element<Message>, value: String) -> Element<Message> {
    hstack![control, container(text(value)).width(VALUE_WIDTH)]
        .spacing(12.0)
        .align(Align::Center)
        .into()
}

/// The dropdown button for `field` showing `value`.
fn field(field: Field, value: String, enabled: bool) -> Element<Message> {
    let button = dropdown(value, FIELD_WIDTH);
    let button = if enabled {
        button.on_open(Message::Open(field))
    } else {
        button
    };
    button.name(field.name())
}

/// The choices of `field` for `display`, and the current one.
fn choices(field: Field, display: &Display) -> (Vec<String>, Option<usize>) {
    match field {
        Field::Resolution => {
            let sizes = display.resolutions();
            let current = display.mode().and_then(|mode| {
                sizes
                    .iter()
                    .position(|r| (r.width, r.height) == (mode.width, mode.height))
            });
            (sizes.iter().map(Resolution::label).collect(), current)
        }
        Field::Orientation => (
            TRANSFORMS
                .iter()
                .map(|(_, label)| (*label).to_owned())
                .collect(),
            TRANSFORMS
                .iter()
                .position(|(t, _)| *t == display.staged.transform),
        ),
        Field::ColorProfile => {
            let profiles = &display.description.supports.color_profiles;
            let current = match &display.staged.color_profile {
                None => Some(0),
                Some(path) => profiles.iter().position(|p| &p.path == path).map(|i| i + 1),
            };
            (
                std::iter::once("None".to_owned())
                    .chain(profiles.iter().map(|p| p.name.clone()))
                    .collect(),
                current,
            )
        }
    }
}

/// "125 %" for a scale of 1.25, "133.3 %" for 4/3.
fn percent(scale: f64) -> String {
    let percent = scale * 100.0;
    if (percent - percent.round()).abs() < 0.05 {
        format!("{percent:.0} %")
    } else {
        format!("{percent:.1} %")
    }
}

/// A slider value as a whole number from 0 to 255.
fn to_u8(value: f32) -> u8 {
    let rounded = value.round().clamp(0.0, 255.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0..=255 above; NaN clamps to 0"
    )]
    let whole = rounded as u8;
    whole
}

/// A list index as a slider value; lists here hold at most 256 entries.
fn index_f32(index: usize) -> f32 {
    u16::try_from(index).map_or(f32::from(u16::MAX), f32::from)
}

/// The window the application opens.
pub fn window() -> thornyui_app::ToplevelSettings {
    thornyui_app::ToplevelSettings {
        size: thornyui_app::Size::new(580.0, 720.0),
        min_size: Some(thornyui_app::Size::new(MIN_WIDTH, 420.0)),
        app_id: Some(APP_ID.to_owned()),
        ..thornyui_app::ToplevelSettings::default()
    }
}
