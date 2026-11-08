//! Shell state: the desktop snapshot, per-output panels, Alt+Tab overlays and the launcher.
//!
//! Lives on the GPUI main thread as one entity. Views read it during render and call its methods
//! from input handlers. Blocking work goes through [`service`](crate::service) workers, whose
//! results arrive on foreground tasks this entity owns, so dropping it cancels those tasks.
use crate::{
    catalog::{self, Application},
    launcher::Launcher,
    layout::{self, ListPosition},
    service::{Event, LaunchId, Request, Requests, ServiceChannels},
    switcher::{self, Forecasts, OverlaySlot, SwitcherOverlay, icons},
    taskbar::Taskbar,
};
use floaters_ipc::{Snapshot, TaskbarLayout, WindowAction};
use gpui::{
    App, AppContext as _, Bounds, Context, DisplayId, Entity, Global, LinuxWindowBackground,
    RenderImage, Subscription, Task, TitlebarOptions, WindowBounds, WindowHandle, WindowId,
    WindowKind, WindowOptions,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    point, px, size,
};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

/// Keeps the shell alive when no panel window holds it, such as with no outputs connected.
struct ShellRoot {
    _shell: Entity<Shell>,
}
impl Global for ShellRoot {}

const MAX_PANELS: usize = 16;
const MAX_QUERY_CHARS: usize = 128;
/// Application icons kept in memory before the oldest are forgotten.
const MAX_ICONS: usize = 512;
/// Retry cadence for taskbar layouts the compositor has not applied.
const PUBLISH_RETRY: Duration = Duration::from_millis(250);
/// Shortest time between redraws of the overlay for the next Alt+Tab session.
const PRERENDER_INTERVAL: Duration = Duration::from_millis(50);

/// Which parts of the shell this process runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Taskbar, launcher and Alt+Tab overlay.
    Full,
    /// Only the Alt+Tab overlay, for a compositor started without `--shell`.
    SwitcherOnly,
}

struct Panel {
    window: WindowHandle<Taskbar>,
    /// Width from the panel's configure; zero until the compositor has sized it.
    width: u32,
    /// The layout last accepted by, or in flight to, the compositor.
    sent: Option<TaskbarLayout>,
}

pub(crate) struct LauncherState {
    id: LaunchId,
    display: DisplayId,
    /// `None` between the Start click and the deferred window creation.
    window: Option<WindowHandle<Launcher>>,
    pub(crate) query: String,
    pub(crate) position: ListPosition,
    pub(crate) status: Option<String>,
    /// Guards against a second launch while the worker is starting this one.
    launching: bool,
}

impl LauncherState {
    /// A completion from a dismissed launcher cannot change its replacement.
    fn complete_launch(&mut self, id: LaunchId) -> bool {
        if self.id != id || !self.launching {
            return false;
        }
        self.launching = false;
        true
    }
}

pub(crate) struct Shell {
    pub(crate) snapshot: Snapshot,
    /// `None` until catalog discovery finishes.
    applications: Option<Vec<Application>>,
    pub(crate) launcher: Option<LauncherState>,
    panels: HashMap<DisplayId, Panel>,
    /// One overlay surface per display and prepared opening direction.
    switcher_overlays: HashMap<(DisplayId, OverlaySlot), WindowHandle<SwitcherOverlay>>,
    /// Displays that already got their windows. A compositor-closed window is not reopened.
    served_displays: HashSet<DisplayId>,
    mode: Mode,
    requests: Requests,
    next_launcher_id: u64,
    failure: Rc<RefCell<Option<anyhow::Error>>>,
    switcher_icons: HashMap<String, Arc<RenderImage>>,
    fallback_icon: Arc<RenderImage>,
    close_buttons: switcher::CloseButtons,
    /// Application IDs waiting for the running icon loader, or the next one.
    icons_to_load: HashMap<String, String>,
    icon_loader: Option<Task<()>>,
    icon_generation: u64,
    /// The drawn contents for the sessions the next Alt+Tab and Alt+Shift+Tab would open.
    forecasts: Forecasts,
    prerender_refresh: Option<Task<()>>,
    last_prerender: Option<Instant>,
    _tasks: [Task<()>; 4],
    _subscriptions: [Subscription; 2],
}

impl Shell {
    /// Creates the shell entity and opens a panel on every current display.
    pub(crate) fn start(
        cx: &mut App,
        snapshot: Snapshot,
        channels: ServiceChannels,
        failure: Rc<RefCell<Option<anyhow::Error>>>,
        mode: Mode,
    ) {
        if let Err(error) = cx
            .text_system()
            .add_fonts(vec![Cow::Borrowed(include_bytes!(
                "../assets/switcher/InstrumentSans.ttf"
            ))])
        {
            eprintln!("floaters-shell: register the Alt+Tab font: {error:#}");
        }
        let shell = cx.new(|cx| Self::new(snapshot, channels, failure, mode, cx));
        shell.update(cx, |shell, cx| {
            shell.queue_switcher_icons(cx);
            shell.reconcile_displays(cx);
        });
        cx.set_global(ShellRoot { _shell: shell });
    }

    fn new(
        snapshot: Snapshot,
        channels: ServiceChannels,
        failure: Rc<RefCell<Option<anyhow::Error>>>,
        mode: Mode,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let ServiceChannels {
            requests,
            snapshots,
            events,
        } = channels;
        let shell = cx.entity().downgrade();
        let displays = cx.observe_displays(move |_, cx| {
            // An error means the shell is gone and no display change matters anymore.
            let _ = shell.update(cx, Self::reconcile_displays);
        });
        let shell = cx.entity().downgrade();
        let closed_windows = cx.on_window_closed(move |cx, window| {
            let _ = shell.update(cx, |shell, cx| shell.window_closed(window, cx));
        });
        Self {
            snapshot,
            applications: None,
            launcher: None,
            panels: HashMap::new(),
            switcher_overlays: HashMap::new(),
            served_displays: HashSet::new(),
            mode,
            requests,
            next_launcher_id: 0,
            failure,
            switcher_icons: HashMap::new(),
            fallback_icon: icons::fallback(),
            close_buttons: switcher::CloseButtons::load(),
            icons_to_load: HashMap::new(),
            icon_loader: None,
            icon_generation: 0,
            forecasts: Forecasts::default(),
            prerender_refresh: None,
            last_prerender: None,
            _tasks: [
                Self::discover_applications(cx, mode),
                Self::receive_snapshots(snapshots, cx),
                Self::receive_events(events, cx),
                Self::retry_publishes(cx),
            ],
            _subscriptions: [displays, closed_windows],
        }
    }

    fn discover_applications(cx: &Context<'_, Self>, mode: Mode) -> Task<()> {
        // The switcher-only shell has no launcher to fill.
        let discovery = cx.background_spawn(async move {
            match mode {
                Mode::Full => catalog::discover(),
                Mode::SwitcherOnly => Vec::new(),
            }
        });
        cx.spawn(async move |shell, cx| {
            let applications = discovery.await;
            let _ = shell.update(cx, |shell, cx| {
                shell.applications = Some(applications);
                cx.notify();
            });
        })
    }

    fn receive_snapshots(
        snapshots: async_channel::Receiver<Snapshot>,
        cx: &Context<'_, Self>,
    ) -> Task<()> {
        cx.spawn(async move |shell, cx| {
            while let Ok(snapshot) = snapshots.recv().await {
                if shell
                    .update(cx, |shell, cx| shell.apply_snapshot(snapshot, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn receive_events(events: async_channel::Receiver<Event>, cx: &Context<'_, Self>) -> Task<()> {
        cx.spawn(async move |shell, cx| {
            while let Ok(event) = events.recv().await {
                if shell
                    .update(cx, |shell, cx| shell.handle_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn retry_publishes(cx: &Context<'_, Self>) -> Task<()> {
        cx.spawn(async move |shell, cx| {
            loop {
                cx.background_executor().timer(PUBLISH_RETRY).await;
                if shell.update(cx, Self::publish_taskbars).is_err() {
                    break;
                }
            }
        })
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot, cx: &mut Context<'_, Self>) {
        if snapshot != self.snapshot {
            self.snapshot = snapshot;
            cx.notify();
            self.schedule_prerender(cx);
            self.queue_switcher_icons(cx);
            self.publish_taskbars(cx);
        }
    }

    /// Refreshes the drawn next-session contents, at most once per [`PRERENDER_INTERVAL`].
    fn schedule_prerender(&mut self, cx: &mut Context<'_, Self>) {
        if self.prerender_refresh.is_some() {
            return;
        }
        let delay = self.last_prerender.map_or(Duration::ZERO, |last| {
            PRERENDER_INTERVAL.saturating_sub(last.elapsed())
        });
        self.prerender_refresh = Some(cx.spawn(async move |shell, cx| {
            cx.background_executor().timer(delay).await;
            // An error means the shell closed before the timer fired.
            let _ = shell.update(cx, |shell, cx| {
                shell.prerender_refresh = None;
                shell.refresh_prerender(cx);
            });
        }));
    }

    fn refresh_prerender(&mut self, cx: &mut Context<'_, Self>) {
        self.last_prerender = Some(Instant::now());
        // Without a forecast, such as during animations, the last drawn sessions stay usable.
        let Some(forward) = &self.snapshot.next_switcher else {
            return;
        };
        let forecasts = Forecasts::new(
            switcher::model(&self.snapshot, forward),
            self.snapshot
                .next_switcher_reverse
                .as_ref()
                .map(|reverse| switcher::model(&self.snapshot, reverse)),
        );
        if forecasts != self.forecasts {
            self.forecasts = forecasts;
            cx.notify();
        }
    }

    /// Queues the current windows' icons, so Alt+Tab finds them already loaded.
    fn queue_switcher_icons(&mut self, cx: &mut Context<'_, Self>) {
        for window in &self.snapshot.windows {
            let key = icons::key(&window.app_id);
            if !self.switcher_icons.contains_key(&key) {
                self.icons_to_load
                    .entry(key)
                    .or_insert_with(|| window.app_id.clone());
            }
        }
        self.load_queued_icons(cx);
    }

    /// Runs one loader at a time; a completion starts the next batch.
    fn load_queued_icons(&mut self, cx: &mut Context<'_, Self>) {
        if self.icon_loader.is_some() || self.icons_to_load.is_empty() {
            return;
        }
        let batch: Vec<_> = std::mem::take(&mut self.icons_to_load)
            .into_iter()
            .collect();
        let loading = cx.background_spawn(async move {
            batch
                .into_iter()
                .map(|(key, app_id)| {
                    let icon = icons::load(&app_id);
                    (key, icon)
                })
                .collect::<Vec<_>>()
        });
        self.icon_loader = Some(cx.spawn(async move |shell, cx| {
            let loaded = loading.await;
            // An error means the shell closed while the icons were loading.
            let _ = shell.update(cx, |shell, cx| {
                shell.icon_loader = None;
                shell.store_switcher_icons(loaded, cx);
                shell.load_queued_icons(cx);
            });
        }));
    }

    fn store_switcher_icons(
        &mut self,
        loaded: Vec<(String, Arc<RenderImage>)>,
        cx: &mut Context<'_, Self>,
    ) {
        if loaded.is_empty() {
            return;
        }
        for (key, icon) in loaded {
            if self.switcher_icons.len() >= MAX_ICONS {
                for (_, old) in self.switcher_icons.drain() {
                    cx.drop_image(old, None);
                }
            }
            self.switcher_icons.insert(key, icon);
        }
        self.icon_generation = self.icon_generation.saturating_add(1);
        cx.notify();
    }

    /// The contents of the display's `slot` overlay surface.
    pub(crate) fn switcher_model(
        &self,
        display: DisplayId,
        slot: OverlaySlot,
        cx: &App,
    ) -> Option<switcher::Model> {
        let output = Self::find_display_output(&self.snapshot, display, cx)?;
        let mut model =
            switcher::overlay_contents(&self.snapshot, &self.forecasts, output.id, slot)?;
        model.icon_generation = self.icon_generation;
        Some(model)
    }

    /// Whether the compositor currently has an Alt+Tab session open.
    pub(crate) fn session_open(&self) -> bool {
        self.snapshot.switcher.is_some()
    }

    /// The icon for `app_id`, or the fallback until it has loaded.
    pub(crate) fn switcher_icon(&self, app_id: &str) -> Arc<RenderImage> {
        Arc::clone(
            self.switcher_icons
                .get(&icons::key(app_id))
                .unwrap_or(&self.fallback_icon),
        )
    }

    pub(crate) fn switcher_close_button(&self, hovered: bool) -> Arc<RenderImage> {
        self.close_buttons.image(hovered)
    }

    /// The snapshot output at this display's position, the mapping panels and overlays share.
    fn find_display_output<'a>(
        snapshot: &'a Snapshot,
        display: DisplayId,
        cx: &App,
    ) -> Option<&'a floaters_ipc::Output> {
        let origin = cx.find_display(display)?.bounds().origin;
        let (x, y) = (
            layout::origin_coordinate(origin.x),
            layout::origin_coordinate(origin.y),
        );
        snapshot
            .outputs
            .iter()
            .find(|output| output.geometry[0] == x && output.geometry[1] == y)
    }

    fn handle_event(&mut self, event: Event, cx: &mut Context<'_, Self>) {
        match event {
            Event::Notice(message) => self.show_error(message, cx),
            Event::Launched(id) => {
                if self.complete_launch(id) {
                    self.close_launcher(cx);
                }
            }
            Event::LaunchFailed { id, message } => {
                if self.complete_launch(id) {
                    self.show_error(message, cx);
                } else {
                    eprintln!("floaters-shell: {message}");
                }
            }
            Event::TaskbarResult {
                panel,
                layout,
                applied,
            } => {
                if !applied
                    && let Some(panel) = self.panels.get_mut(&DisplayId::new(panel))
                    && panel.sent.as_ref() == Some(&layout)
                {
                    panel.sent = None;
                }
            }
            Event::Fatal(error) => self.fail(error, cx),
        }
    }

    fn complete_launch(&mut self, id: LaunchId) -> bool {
        self.launcher
            .as_mut()
            .is_some_and(|launcher| launcher.complete_launch(id))
    }

    fn fail(&mut self, error: anyhow::Error, cx: &mut Context<'_, Self>) {
        *self.failure.borrow_mut() = Some(error);
        cx.quit();
    }

    fn show_error(&mut self, message: String, cx: &mut Context<'_, Self>) {
        eprintln!("floaters-shell: {message}");
        if let Some(launcher) = &mut self.launcher {
            launcher.status = Some(message);
            cx.notify();
        }
    }

    /// Opens a panel on each display not served yet. New `DisplayId`s mean a new output.
    fn reconcile_displays(&mut self, cx: &mut Context<'_, Self>) {
        let displays = cx.displays();
        let connected: HashSet<_> = displays.iter().map(|display| display.id()).collect();
        let removed: Vec<_> = self
            .panels
            .keys()
            .filter(|id| !connected.contains(id))
            .copied()
            .collect();
        for display in removed {
            if let Some(panel) = self.panels.remove(&display) {
                cx.defer(move |cx| {
                    let _ = panel
                        .window
                        .update(cx, |_, window, _| window.remove_window());
                });
            }
        }
        self.switcher_overlays.retain(|(display, _), overlay| {
            let keep = connected.contains(display);
            if !keep {
                let overlay = *overlay;
                cx.defer(move |cx| {
                    let _ = overlay.update(cx, |_, window, _| window.remove_window());
                });
            }
            keep
        });
        if self
            .launcher
            .as_ref()
            .is_some_and(|launcher| !connected.contains(&launcher.display))
        {
            self.close_launcher(cx);
        }
        self.served_displays
            .retain(|served| displays.iter().any(|display| display.id() == *served));
        for display in displays {
            let id = display.id();
            if self.served_displays.len() < MAX_PANELS && self.served_displays.insert(id) {
                if self.mode == Mode::Full {
                    Self::open_panel(id, cx);
                }
                Self::open_switcher_overlay(id, OverlaySlot::Primary, cx);
                Self::open_switcher_overlay(id, OverlaySlot::ReverseForecast, cx);
            }
        }
    }

    /// Opens from a deferred callback, because GPUI draws a new window before `open_window`
    /// returns and its render reads this entity.
    fn open_panel(display: DisplayId, cx: &mut Context<'_, Self>) {
        let shell = cx.entity();
        cx.defer(move |cx| {
            if cx.find_display(display).is_none() {
                return;
            }
            let options = WindowOptions {
                kind: WindowKind::LayerShell(LayerShellOptions {
                    namespace: "floaters-taskbar".to_owned(),
                    layer: Layer::Top,
                    anchor: Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                    exclusive_zone: Some(layout::pixels(layout::BAR_HEIGHT)),
                    exclusive_edge: None,
                    margin: None,
                    keyboard_interactivity: KeyboardInteractivity::None,
                }),
                // A width of zero makes the compositor stretch the surface between its anchors.
                window_bounds: Some(layer_window_bounds(0, layout::BAR_HEIGHT)),
                ..shell_window_options(display)
            };
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                cx.new(|cx| Taskbar::new(view_shell, display, window, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => {
                    shell.panels.insert(
                        display,
                        Panel {
                            window,
                            width: 0,
                            sent: None,
                        },
                    );
                }
                Err(error) => shell.fail(error.context("open a taskbar panel"), cx),
            });
        });
    }

    /// Opens one of the display's transparent Alt+Tab overlays, deferred for the same reason as
    /// panels.
    ///
    /// An overlay stays mapped while the compositor keeps it out of the scene, so a session only
    /// repaints an existing surface.
    fn open_switcher_overlay(display: DisplayId, slot: OverlaySlot, cx: &mut Context<'_, Self>) {
        let shell = cx.entity();
        cx.defer(move |cx| {
            if cx.find_display(display).is_none() {
                return;
            }
            let options = WindowOptions {
                kind: WindowKind::LayerShell(LayerShellOptions {
                    namespace: switcher::NAMESPACE.to_owned(),
                    layer: Layer::Overlay,
                    anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                    // -1 ignores other surfaces' reservations and covers the whole output.
                    exclusive_zone: Some(px(-1.0)),
                    exclusive_edge: None,
                    margin: None,
                    keyboard_interactivity: KeyboardInteractivity::None,
                }),
                // A zero size makes the compositor stretch the surface between its anchors.
                window_bounds: Some(layer_window_bounds(0, 0)),
                ..shell_window_options(display)
            };
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                cx.new(|cx| SwitcherOverlay::new(view_shell, display, slot, window, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => {
                    shell.switcher_overlays.insert((display, slot), window);
                }
                Err(error) => shell.fail(error.context("open an Alt+Tab overlay"), cx),
            });
        });
    }

    /// Records a panel's configured width and republishes its minimize targets.
    pub(crate) fn panel_resized(
        &mut self,
        display: DisplayId,
        width: u32,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(panel) = self.panels.get_mut(&display)
            && panel.width != width
        {
            panel.width = width;
            self.publish_taskbars(cx);
        }
    }

    /// Sends each mapped panel's layout when it differs from the one last sent.
    fn publish_taskbars(&mut self, cx: &mut Context<'_, Self>) {
        for (display, panel) in &mut self.panels {
            if panel.width == 0 {
                continue;
            }
            let Some(output) = Self::find_display_output(&self.snapshot, *display, cx) else {
                continue;
            };
            let layout = layout::taskbar_layout(&self.snapshot, panel.width);
            if panel.sent.as_ref() == Some(&layout) {
                continue;
            }
            panel.sent = Some(layout.clone());
            let request = Request::Taskbar {
                panel: u64::from(*display),
                output: output.id,
                layout,
            };
            if self.requests.submit(request).is_err() {
                panel.sent = None;
            }
        }
    }

    fn window_closed(&mut self, window: WindowId, cx: &mut Context<'_, Self>) {
        self.panels
            .retain(|_, panel| panel.window.window_id() != window);
        self.switcher_overlays
            .retain(|_, overlay| overlay.window_id() != window);
        if self
            .launcher
            .as_ref()
            .and_then(|launcher| launcher.window)
            .is_some_and(|launcher| launcher.window_id() == window)
        {
            self.launcher = None;
            cx.notify();
        }
    }

    pub(crate) fn launcher_open(&self) -> bool {
        self.launcher.is_some()
    }

    pub(crate) fn toggle_launcher(&mut self, display: DisplayId, cx: &mut Context<'_, Self>) {
        if self.launcher.is_some() {
            self.close_launcher(cx);
            return;
        }
        let Some(next_id) = self.next_launcher_id.checked_add(1) else {
            self.show_error(
                "Launcher session identifiers exhausted; restart the shell.".to_owned(),
                cx,
            );
            return;
        };
        self.next_launcher_id = next_id;
        let id = LaunchId(next_id);
        self.launcher = Some(LauncherState {
            id,
            display,
            window: None,
            query: String::new(),
            position: ListPosition::default(),
            status: None,
            launching: false,
        });
        cx.notify();
        let shell = cx.entity();
        cx.defer(move |cx| {
            if !shell
                .read(cx)
                .launcher
                .as_ref()
                .is_some_and(|launcher| launcher.id == id)
            {
                return;
            }
            let options = WindowOptions {
                kind: WindowKind::LayerShell(LayerShellOptions {
                    namespace: "floaters-launcher".to_owned(),
                    layer: Layer::Overlay,
                    anchor: Anchor::BOTTOM | Anchor::LEFT,
                    exclusive_zone: None,
                    exclusive_edge: None,
                    // Margins are in CSS order: top, right, bottom, left.
                    margin: Some((
                        px(0.0),
                        px(0.0),
                        layout::pixels(layout::MENU_MARGIN),
                        layout::pixels(layout::MENU_MARGIN),
                    )),
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                }),
                window_bounds: Some(layer_window_bounds(
                    layout::MENU_SIZE.0,
                    layout::MENU_SIZE.1,
                )),
                ..shell_window_options(display)
            };
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                cx.new(|cx| Launcher::new(view_shell, window, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => {
                    if let Some(launcher) = &mut shell.launcher {
                        launcher.window = Some(window);
                    }
                }
                Err(error) => {
                    shell.launcher = None;
                    shell.show_error(format!("Could not open the launcher: {error:#}"), cx);
                }
            });
        });
    }

    pub(crate) fn close_launcher(&mut self, cx: &mut Context<'_, Self>) {
        let Some(launcher) = self.launcher.take() else {
            return;
        };
        cx.notify();
        let Some(window) = launcher.window else {
            return;
        };
        // Deferred so the launcher can request its own closing from its input handlers.
        cx.defer(move |cx| {
            // An error means the window already closed, which is the state we want.
            let _ = window.update(cx, |_, window, _| window.remove_window());
        });
    }

    pub(crate) fn matching_apps(&self) -> Vec<&Application> {
        let query = self
            .launcher
            .as_ref()
            .map(|launcher| launcher.query.to_lowercase())
            .unwrap_or_default();
        self.applications
            .iter()
            .flatten()
            .filter(|app| app.matches(&query))
            .collect()
    }

    pub(crate) fn applications_loading(&self) -> bool {
        self.applications.is_none()
    }

    pub(crate) fn edit_query(
        &mut self,
        edit: impl FnOnce(&mut String),
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(launcher) = &mut self.launcher {
            edit(&mut launcher.query);
            let excess = launcher
                .query
                .chars()
                .count()
                .saturating_sub(MAX_QUERY_CHARS);
            if excess > 0 {
                let kept = launcher.query.char_indices().rev().nth(excess - 1);
                if let Some((end, _)) = kept {
                    launcher.query.truncate(end);
                }
            }
            launcher.position = ListPosition::default();
            launcher.status = None;
            cx.notify();
        }
    }

    pub(crate) fn move_selection(&mut self, delta: i32, rows: usize, cx: &mut Context<'_, Self>) {
        let count = self.matching_apps().len();
        if let Some(launcher) = &mut self.launcher {
            launcher.position = launcher.position.moved(delta, count, rows);
            cx.notify();
        }
    }

    pub(crate) fn launch_selected(&mut self, cx: &mut Context<'_, Self>) {
        let Some(launcher) = &self.launcher else {
            return;
        };
        if launcher.launching {
            return;
        }
        let selected = launcher.position.selected;
        let Some(app) = self.matching_apps().get(selected).copied() else {
            return;
        };
        let request = Request::Launch {
            id: launcher.id,
            name: app.name.clone(),
            command: app.target.command(),
        };
        let name = app.name.clone();
        if self.requests.submit(request).is_err() {
            self.show_error(format!("Could not launch {name}: the shell is busy."), cx);
        } else if let Some(launcher) = &mut self.launcher {
            launcher.launching = true;
        }
    }

    pub(crate) fn select_and_launch(&mut self, row: usize, cx: &mut Context<'_, Self>) {
        if let Some(launcher) = &mut self.launcher {
            launcher.position.selected = row;
        }
        self.launch_selected(cx);
    }

    /// Minimizes the task's window when active, otherwise activates or restores it.
    ///
    /// Decided from the current snapshot because the click can land before a frame that
    /// reflects the latest snapshot has been drawn.
    pub(crate) fn toggle_task(&mut self, window: u64, cx: &mut Context<'_, Self>) {
        let active = self.snapshot.focused == Some(window)
            && self
                .snapshot
                .windows
                .iter()
                .any(|candidate| candidate.id == window && !candidate.minimized);
        let action = if active {
            WindowAction::Minimize
        } else {
            WindowAction::Activate
        };
        self.window_action(action, Some(window), cx);
    }

    /// Runs a window action once; a reply timeout does not replay it.
    pub(crate) fn window_action(
        &mut self,
        action: WindowAction,
        window: Option<u64>,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_launcher(cx);
        if self
            .requests
            .submit(Request::Action { action, window })
            .is_err()
        {
            self.show_error("The shell is busy; the action was not sent.".to_owned(), cx);
        }
    }
}

fn layer_window_bounds(width: u32, height: u32) -> WindowBounds {
    WindowBounds::Windowed(Bounds::new(
        point(px(0.0), px(0.0)),
        size(layout::pixels(width), layout::pixels(height)),
    ))
}

fn shell_window_options(display: DisplayId) -> WindowOptions {
    WindowOptions {
        titlebar: None::<TitlebarOptions>,
        focus: false,
        show: true,
        display_id: Some(display),
        linux_window_background: LinuxWindowBackground::Transparent,
        app_id: Some("floaters-shell".to_owned()),
        ..WindowOptions::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_result_cannot_complete_a_reopened_launcher() {
        let mut launcher = LauncherState {
            id: LaunchId(2),
            display: DisplayId::new(1),
            window: None,
            query: "app".to_owned(),
            position: ListPosition::default(),
            status: None,
            launching: true,
        };
        assert!(!launcher.complete_launch(LaunchId(1)));
        assert!(launcher.launching);
        assert_eq!(launcher.query, "app");
        assert!(launcher.complete_launch(LaunchId(2)));
        assert!(!launcher.launching);
        assert!(!launcher.complete_launch(LaunchId(2)));
    }
}
