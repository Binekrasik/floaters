//! Shell state: the desktop snapshot, preferences, catalog, per-output panels and popups.
//!
//! Lives on the GPUI main thread as one entity. Views read it during render and call its methods
//! from input handlers, which always decide from the current snapshot. Blocking work goes through
//! [`service`](crate::service) workers or GPUI's background executor; results arrive on foreground
//! tasks this entity owns, so dropping it cancels them.
pub(crate) mod taskbar_input;

use crate::{
    catalog::{self, Catalog, DirectoryStamp},
    clock,
    groups::{self, GroupKey, TaskGroup},
    layout::{self, BarLayout, BarOptions},
    locale::{Locale, Strings},
    popup::{BarTooltip, MenuState, PickerState},
    preferences::{self, Preferences, TaskbarScope, TileGroup},
    service::{Event, LaunchId, Request, Requests, ServiceChannels},
    start::{StartState, StartView},
    surface_protocols::{BlurRequest, EffectsOwner},
    switcher::{self, Forecasts, OverlaySlot, SwitcherOverlay, icons},
    taskbar::Taskbar,
    wallpaper::{self, WallpaperImage, WallpaperView},
};
use chrono::{DateTime, Local};
use floaters_ipc::{SHELL_CONTRACT, ShellShortcut, Snapshot, WindowAction};
use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, DisplayId, Entity, Global,
    LinuxWindowBackground, RenderImage, Subscription, Task, TitlebarOptions, WindowBounds,
    WindowHandle, WindowId, WindowKind, WindowOptions,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    point, px, size,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use thornyui::{Rect, Theme, Transparency};

/// Keeps the shell alive when no panel window holds it, such as with no outputs connected.
struct ShellRoot {
    _shell: Entity<Shell>,
}
impl Global for ShellRoot {}

const MAX_PANELS: usize = 16;
/// Application icons kept in memory before the oldest are forgotten.
const MAX_ICONS: usize = 512;
/// Physical icon sizes cached, chosen so each logical size has a sharp source.
const ICON_BUCKETS: [u32; 3] = [26, 52, 104];
/// Retry cadence for taskbar layouts the compositor has not applied.
const PUBLISH_RETRY: Duration = Duration::from_millis(250);
/// Shortest time between redraws of the overlay for the next Alt+Tab session.
const PRERENDER_INTERVAL: Duration = Duration::from_millis(50);
/// How often application directories are checked for changes.
const CATALOG_POLL: Duration = Duration::from_secs(30);
/// How long a launch shows its pending indicator without a new window.
const PENDING_LIMIT: Duration = Duration::from_secs(12);
/// A dismissed popup is destroyed after this long if the compositor never closes it.
const DISMISS_FALLBACK: Duration = Duration::from_millis(300);

/// Which parts of the shell this process runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Taskbar, Start and Alt+Tab overlay.
    Full,
    /// Only the Alt+Tab overlay, for a compositor started without `--shell`.
    SwitcherOnly,
}

/// A taskbar control that takes keyboard focus or anchors a popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BarTarget {
    Start,
    Search,
    App(GroupKey),
    Overflow,
    ShowDesktop,
}

pub(crate) struct Panel {
    window: WindowHandle<Taskbar>,
    /// Width from the panel's configure; zero until the compositor has sized it.
    pub(crate) width: u32,
    /// The layout last accepted by, or in flight to, the compositor.
    sent: Option<floaters_ipc::TaskbarLayout>,
    pub(crate) groups: Vec<TaskGroup>,
    pub(crate) bar: BarLayout,
    /// The control holding keyboard focus during taskbar navigation.
    pub(crate) keyboard: Option<BarTarget>,
    /// The output this panel serves, when known.
    output: Option<u32>,
    /// Physical pixels per logical pixel from the last render.
    pub(crate) scale: f32,
    /// Width the clock's labels measured in the last render.
    pub(crate) clock_width: u32,
}

impl Panel {
    pub(crate) fn window(&self) -> WindowHandle<Taskbar> {
        self.window
    }
}

/// A launch still waiting for a window.
struct PendingLaunch {
    started: Instant,
    /// Windows the application already had when this launch started.
    windows_at_start: usize,
}

pub(crate) struct Shell {
    pub(crate) snapshot: Snapshot,
    /// Empty until catalog discovery finishes.
    pub(crate) catalog: Arc<Catalog>,
    catalog_stamp: Option<DirectoryStamp>,
    pub(crate) preferences: Preferences,
    pub(crate) theme: Theme,
    pub(crate) locale: Locale,
    pub(crate) start: Option<StartState>,
    pub(crate) picker: Option<PickerState>,
    /// The open menu at each depth: the root and at most one submenu.
    pub(crate) menus: Vec<MenuState>,
    /// The taskbar tooltip surface, which outlives its 44 px parent's bounds.
    pub(crate) bar_tooltip: Option<BarTooltip>,
    pub(crate) next_tooltip: u64,
    pub(crate) panels: HashMap<DisplayId, Panel>,
    wallpapers: HashMap<DisplayId, WindowHandle<WallpaperView>>,
    /// Decoded wallpaper per display, keyed so a preference change can invalidate it.
    pub(crate) wallpaper_images: HashMap<DisplayId, WallpaperImage>,
    wallpaper_generation: u64,
    wallpaper_jobs: HashMap<DisplayId, Task<()>>,
    /// One overlay surface per display and prepared opening direction.
    switcher_overlays: HashMap<(DisplayId, OverlaySlot), WindowHandle<SwitcherOverlay>>,
    /// Displays that already got their windows. A compositor-closed window is not reopened.
    served_displays: HashSet<DisplayId>,
    mode: Mode,
    pub(crate) requests: Requests,
    next_launcher_id: u64,
    pub(crate) next_preview_id: u64,
    pub(crate) next_menu_id: u64,
    failure: Rc<RefCell<Option<anyhow::Error>>>,
    switcher_icons: HashMap<(String, u32), Arc<RenderImage>>,
    fallback_icon: Arc<RenderImage>,
    close_buttons: switcher::CloseButtons,
    /// Icons waiting for the running loader, or the next one.
    icons_to_load: HashMap<(String, u32), String>,
    icon_loader: Option<Task<()>>,
    icon_generation: u64,
    /// The drawn contents for the sessions the next Alt+Tab and Alt+Shift+Tab would open.
    forecasts: Forecasts,
    prerender_refresh: Option<Task<()>>,
    last_prerender: Option<Instant>,
    pending_launches: HashMap<String, PendingLaunch>,
    /// A launch failure that happened after Start closed, shown when it reopens.
    pub(crate) deferred_error: Option<String>,
    /// Newest shortcut sequence already handled.
    last_shortcut: Option<u64>,
    pub(crate) clock: clock::Display,
    clock_task: Option<Task<()>>,
    /// A pending popup-close timer or fallback destroy for a dismissed window.
    close_timers: VecDeque<Task<()>>,
    pub(crate) picker_hide_task: Option<Task<()>>,
    /// The Super+Space keyboard layout switcher surface.
    pub(crate) layout_popup: Option<crate::layouts::LayoutPopup>,
    pub(crate) next_layout_popup: u64,
    #[expect(dead_code, reason = "keeps the task alive; dropped with the entity")]
    worker_tasks: [Task<()>; 4],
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
        preferences: Preferences,
    ) {
        if let Err(error) = thornyui::fonts::register(cx) {
            eprintln!("floaters-shell: register the shell font: {error:#}");
        }
        let shell = cx.new(|cx| Self::new(snapshot, channels, failure, mode, preferences, cx));
        shell.update(cx, |shell, cx| {
            shell.queue_switcher_icons(cx);
            shell.reconcile_displays(cx);
            shell.schedule_clock(cx);
        });
        cx.set_global(ShellRoot { _shell: shell });
    }

    fn new(
        snapshot: Snapshot,
        channels: ServiceChannels,
        failure: Rc<RefCell<Option<anyhow::Error>>>,
        mode: Mode,
        preferences: Preferences,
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
        let locale = Locale::resolve(&preferences.language);
        let theme = Theme::new(preferences.theme_options(locale.direction));
        let last_shortcut = newest_shortcut(&snapshot);
        Self {
            snapshot,
            catalog: Arc::new(Catalog::default()),
            catalog_stamp: None,
            preferences,
            theme,
            locale,
            start: None,
            picker: None,
            menus: Vec::new(),
            bar_tooltip: None,
            next_tooltip: 0,
            panels: HashMap::new(),
            wallpapers: HashMap::new(),
            wallpaper_images: HashMap::new(),
            wallpaper_generation: 0,
            wallpaper_jobs: HashMap::new(),
            switcher_overlays: HashMap::new(),
            served_displays: HashSet::new(),
            mode,
            requests,
            next_launcher_id: 0,
            next_preview_id: 1,
            next_menu_id: 1,
            failure,
            switcher_icons: HashMap::new(),
            fallback_icon: thornyui::images::fallback_icon(),
            close_buttons: switcher::CloseButtons::load(),
            icons_to_load: HashMap::new(),
            icon_loader: None,
            icon_generation: 0,
            forecasts: Forecasts::default(),
            prerender_refresh: None,
            last_prerender: None,
            pending_launches: HashMap::new(),
            deferred_error: None,
            last_shortcut,
            clock: clock::Display::default(),
            clock_task: None,
            close_timers: VecDeque::new(),
            picker_hide_task: None,
            layout_popup: None,
            next_layout_popup: 0,
            worker_tasks: [
                Self::watch_catalog(cx, mode),
                Self::receive_snapshots(snapshots, cx),
                Self::receive_events(events, cx),
                Self::retry_publishes(cx),
            ],
            _subscriptions: [displays, closed_windows],
        }
    }

    /// Discovers applications once, then re-reads them when the directories change.
    fn watch_catalog(cx: &Context<'_, Self>, mode: Mode) -> Task<()> {
        let background = cx.background_executor().clone();
        cx.spawn(async move |shell, cx| {
            if mode == Mode::SwitcherOnly {
                return;
            }
            loop {
                let stamp = background.spawn(async { DirectoryStamp::read() }).await;
                let changed = shell
                    .read_with(cx, |shell, _| shell.catalog_stamp.as_ref() != Some(&stamp))
                    .unwrap_or(false);
                if changed {
                    let discovered = background.spawn(async { catalog::discover() }).await;
                    let updated = shell.update(cx, |shell, cx| {
                        shell.catalog = Arc::new(discovered);
                        shell.catalog_stamp = Some(stamp);
                        shell.refresh_panels(cx);
                        cx.notify();
                    });
                    if updated.is_err() {
                        return;
                    }
                }
                background.timer(CATALOG_POLL).await;
            }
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
                let updated = shell.update(cx, |shell, cx| {
                    // A launch that never maps a window must not keep its indicator.
                    if shell.expire_pending_launches() {
                        shell.refresh_panels(cx);
                    }
                    shell.publish_taskbars(cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        })
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot, cx: &mut Context<'_, Self>) {
        if snapshot == self.snapshot {
            return;
        }
        let workspace_changed = snapshot.workspace != self.snapshot.workspace;
        let compositor_answered = self.snapshot.shell.contract != 0;
        self.snapshot = snapshot;
        if workspace_changed {
            self.dismiss_all_popups(cx);
        }
        cx.notify();
        self.schedule_prerender(cx);
        self.queue_switcher_icons(cx);
        self.expire_pending_launches();
        self.refresh_panels(cx);
        self.refresh_picker(cx);
        self.refresh_layout_switcher(cx);
        // Shortcuts run last, so a group shortcut sees the groups of this snapshot.
        self.handle_shortcuts(compositor_answered, cx);
    }

    /// Runs shortcuts newer than the last handled one, in order.
    fn handle_shortcuts(&mut self, compositor_answered: bool, cx: &mut Context<'_, Self>) {
        let newest = newest_shortcut(&self.snapshot);
        let pending = new_shortcuts(&self.snapshot, self.last_shortcut, compositor_answered);
        self.last_shortcut = newest.max(self.last_shortcut);
        for (shortcut, output) in pending {
            self.run_shortcut(shortcut, output, cx);
        }
    }

    /// The labels of the shell's current language.
    pub(crate) fn strings(&self) -> &Strings {
        &self.locale.strings
    }

    /// Windows of the current workspace in first-opened order.
    pub(crate) fn window(&self, id: u64) -> Option<&floaters_ipc::Window> {
        self.snapshot.windows.iter().find(|window| window.id == id)
    }

    /// The icon named `name` at the size closest above `logical` pixels for `scale`.
    pub(crate) fn app_icon(&self, name: &str, logical: u32, scale: f32) -> Arc<RenderImage> {
        Arc::clone(
            self.switcher_icons
                .get(&(icons::key(name), icon_bucket(logical, scale)))
                .unwrap_or(&self.fallback_icon),
        )
    }

    /// Queues icons for `names` at `logical` pixels; arrival repaints through `cx.notify`.
    pub(crate) fn queue_icons(
        &mut self,
        names: impl IntoIterator<Item = String>,
        logical: u32,
        scale: f32,
        cx: &mut Context<'_, Self>,
    ) {
        let bucket = icon_bucket(logical, scale);
        for name in names {
            let key = (icons::key(&name), bucket);
            if !self.switcher_icons.contains_key(&key) {
                self.icons_to_load.entry(key).or_insert(name);
            }
        }
        self.load_queued_icons(cx);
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
        let names: Vec<String> = self
            .snapshot
            .windows
            .iter()
            .map(|window| window.app_id.clone())
            .collect();
        self.queue_icons(names, switcher::ICON_SIZE, 1.0, cx);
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
                .map(|((key, bucket), name)| {
                    let icon = icons::load(&name, bucket);
                    ((key, bucket), icon)
                })
                .collect::<Vec<_>>()
        });
        self.icon_loader = Some(cx.spawn(async move |shell, cx| {
            let loaded = loading.await;
            // An error means the shell closed while the icons were loading.
            let _ = shell.update(cx, |shell, cx| {
                shell.icon_loader = None;
                shell.store_icons(loaded, cx);
                shell.load_queued_icons(cx);
            });
        }));
    }

    fn store_icons(
        &mut self,
        loaded: Vec<((String, u32), Arc<RenderImage>)>,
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

    /// The switcher card icon for `app_id`, or the fallback until it has loaded.
    pub(crate) fn switcher_icon(&self, app_id: &str) -> Arc<RenderImage> {
        self.app_icon(app_id, switcher::ICON_SIZE, 1.0)
    }

    pub(crate) fn switcher_close_button(&self, hovered: bool) -> Arc<RenderImage> {
        self.close_buttons.image(hovered)
    }

    /// The snapshot output at this display's position, the mapping panels and overlays share.
    pub(crate) fn find_display_output<'a>(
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

    /// The display showing the snapshot `output`, when both are known.
    pub(crate) fn display_of_output(&self, output: u32, cx: &App) -> Option<DisplayId> {
        cx.displays()
            .iter()
            .map(|display| display.id())
            .find(|display| {
                Self::find_display_output(&self.snapshot, *display, cx)
                    .is_some_and(|candidate| candidate.id == output)
            })
    }

    /// Output-local work area of `display`.
    pub(crate) fn work_area(&self, display: DisplayId, cx: &App) -> Option<Rect> {
        let output = Self::find_display_output(&self.snapshot, display, cx)?;
        let [x, y, ox, oy] = [
            output.work_area[0] - output.geometry[0],
            output.work_area[1] - output.geometry[1],
            output.work_area[2],
            output.work_area[3],
        ];
        Some(Rect::new(
            u32::try_from(x).ok()?,
            u32::try_from(y).ok()?,
            u32::try_from(ox).ok()?,
            u32::try_from(oy).ok()?,
        ))
    }

    /// Output size of `display`, in logical pixels.
    pub(crate) fn output_size(&self, display: DisplayId, cx: &App) -> Option<(u32, u32)> {
        let output = Self::find_display_output(&self.snapshot, display, cx)?;
        Some((
            u32::try_from(output.geometry[2]).ok()?,
            u32::try_from(output.geometry[3]).ok()?,
        ))
    }

    fn handle_event(&mut self, event: Event, cx: &mut Context<'_, Self>) {
        match event {
            Event::Notice(message) => self.show_error(message, cx),
            Event::Launched(id) => self.launch_succeeded(id, cx),
            Event::LaunchFailed { id, message } => self.launch_failed(id, message, cx),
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
            Event::Preferences(preferences) => self.replace_preferences(*preferences, cx),
            Event::Fatal(error) => self.fail(error, cx),
        }
    }

    fn fail(&mut self, error: anyhow::Error, cx: &mut Context<'_, Self>) {
        *self.failure.borrow_mut() = Some(error);
        cx.quit();
    }

    /// Logs `message` and keeps it for the next Start session when none is open to show it.
    pub(crate) fn show_error(&mut self, message: String, cx: &mut Context<'_, Self>) {
        eprintln!("floaters-shell: {message}");
        if let Some(start) = &mut self.start {
            start.status = Some(message);
            cx.notify();
        } else {
            self.deferred_error = Some(message);
        }
    }

    /// Adopts `preferences` from a valid outside edit, without writing them back.
    fn replace_preferences(&mut self, preferences: Preferences, cx: &mut Context<'_, Self>) {
        self.preferences = preferences;
        // Menus and tile edits hold positions in the old arrangement.
        self.dismiss_all_popups(cx);
        self.start_preferences_replaced();
        self.after_preferences_change(cx);
    }

    /// Applies `edit` and, if it changed something, saves and refreshes everything derived.
    pub(crate) fn edit_preferences(
        &mut self,
        edit: impl FnOnce(&mut Preferences),
        cx: &mut Context<'_, Self>,
    ) {
        let mut edited = self.preferences.clone();
        edit(&mut edited);
        if edited == self.preferences {
            return;
        }
        let text = match preferences::to_text(&edited) {
            Ok(text) => text,
            Err(error) => {
                self.show_error(format!("Could not change settings: {error:#}"), cx);
                return;
            }
        };
        self.preferences = edited;
        self.requests.save_preferences(text);
        self.after_preferences_change(cx);
    }

    fn after_preferences_change(&mut self, cx: &mut Context<'_, Self>) {
        if !self.locale.is_for(&self.preferences.language) {
            self.locale = Locale::resolve(&self.preferences.language);
        }
        self.theme = Theme::new(self.preferences.theme_options(self.locale.direction));
        self.wallpaper_generation = self.wallpaper_generation.saturating_add(1);
        self.refresh_panels(cx);
        self.schedule_clock(cx);
        self.refresh_wallpapers(cx);
        cx.notify();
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
                remove_window_later(panel.window.into(), cx);
            }
            if let Some(wallpaper) = self.wallpapers.remove(&display) {
                remove_window_later(wallpaper.into(), cx);
            }
            self.wallpaper_images.remove(&display);
            self.wallpaper_jobs.remove(&display);
        }
        self.switcher_overlays.retain(|(display, _), overlay| {
            let keep = connected.contains(display);
            if !keep {
                remove_window_later((*overlay).into(), cx);
            }
            keep
        });
        if self
            .start
            .as_ref()
            .is_some_and(|start| !connected.contains(&start.display))
        {
            self.close_start(cx);
        }
        let popup_display = self.popup_display();
        if popup_display.is_some_and(|display| !connected.contains(&display)) {
            self.dismiss_all_popups(cx);
        }
        self.served_displays
            .retain(|served| displays.iter().any(|display| display.id() == *served));
        for display in displays {
            let id = display.id();
            if self.served_displays.len() < MAX_PANELS && self.served_displays.insert(id) {
                if self.mode == Mode::Full {
                    Self::open_panel(id, cx);
                    self.refresh_wallpaper(id, cx);
                    Self::open_wallpaper(id, cx);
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
                    keyboard_interactivity: KeyboardInteractivity::OnDemand,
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
                            groups: Vec::new(),
                            bar: layout::bar_layout(0, 0, BarOptions::default()),
                            keyboard: None,
                            output: None,
                            scale: 1.0,
                            clock_width: 0,
                        },
                    );
                    shell.refresh_panels(cx);
                }
                Err(error) => shell.fail(error.context("open a taskbar panel"), cx),
            });
        });
    }

    fn open_wallpaper(display: DisplayId, cx: &mut Context<'_, Self>) {
        let shell = cx.entity();
        cx.defer(move |cx| {
            if cx.find_display(display).is_none() {
                return;
            }
            let options = WindowOptions {
                kind: WindowKind::LayerShell(LayerShellOptions {
                    namespace: "floaters-wallpaper".to_owned(),
                    layer: Layer::Background,
                    anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                    exclusive_zone: Some(px(-1.0)),
                    exclusive_edge: None,
                    margin: None,
                    keyboard_interactivity: KeyboardInteractivity::None,
                }),
                window_bounds: Some(layer_window_bounds(0, 0)),
                ..shell_window_options(display)
            };
            let view_shell = shell.clone();
            let title = shell.read(cx).strings().a11y_desktop.clone();
            let opened = cx.open_window(options, move |window, cx| {
                window.set_window_title(&title);
                cx.new(|cx| WallpaperView::new(view_shell, display, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => {
                    shell.wallpapers.insert(display, window);
                    shell.refresh_wallpaper(display, cx);
                }
                Err(error) => shell.fail(error.context("open a wallpaper surface"), cx),
            });
        });
    }

    /// Restarts the wallpaper decode for every display after a preference change.
    fn refresh_wallpapers(&mut self, cx: &mut Context<'_, Self>) {
        let displays: Vec<_> = self.wallpapers.keys().copied().collect();
        for display in displays {
            self.refresh_wallpaper(display, cx);
        }
    }

    /// The wallpaper spec `display` uses, by connector name when known.
    pub(crate) fn wallpaper_spec(
        &self,
        display: DisplayId,
        cx: &App,
    ) -> preferences::WallpaperSpec {
        Self::find_display_output(&self.snapshot, display, cx)
            .and_then(|output| self.preferences.wallpaper_outputs.get(&output.name))
            .unwrap_or(&self.preferences.wallpaper)
            .clone()
    }

    /// Decodes this display's image off-thread. Superseded results are dropped by generation.
    fn refresh_wallpaper(&mut self, display: DisplayId, cx: &mut Context<'_, Self>) {
        let spec = self.wallpaper_spec(display, cx);
        let generation = self.wallpaper_generation;
        if let Some(path) = spec.image.clone() {
            let size = cx
                .find_display(display)
                .map(|display| display.bounds().size);
            let job = cx.background_spawn(async move { wallpaper::decode(&path, spec.fit, size) });
            let task = cx.spawn(async move |shell, cx| {
                let decoded = job.await;
                let _ = shell.update(cx, |shell, cx| {
                    if shell.wallpaper_generation != generation {
                        return;
                    }
                    shell.store_wallpaper(display, decoded, cx);
                });
            });
            self.wallpaper_jobs.insert(display, task);
        } else {
            self.wallpaper_jobs.remove(&display);
            self.store_wallpaper(display, None, cx);
        }
        cx.notify();
    }

    fn store_wallpaper(
        &mut self,
        display: DisplayId,
        image: Option<WallpaperImage>,
        cx: &mut Context<'_, Self>,
    ) {
        match image {
            Some(image) => {
                if let Some(old) = self.wallpaper_images.insert(display, image) {
                    cx.drop_image(old.into_image(), None);
                }
            }
            None => {
                if let Some(old) = self.wallpaper_images.remove(&display) {
                    cx.drop_image(old.into_image(), None);
                }
            }
        }
        cx.notify();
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
            let title = shell.read(cx).strings().a11y_switcher.clone();
            let opened = cx.open_window(options, move |window, cx| {
                window.set_window_title(&title);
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

    /// Records a panel's configured width, scale and clock width, and republishes its targets.
    pub(crate) fn panel_resized(
        &mut self,
        display: DisplayId,
        width: u32,
        scale: f32,
        clock_width: u32,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(panel) = self.panels.get_mut(&display)
            && (panel.width != width
                || !same_scale(panel.scale, scale)
                || panel.clock_width != clock_width)
        {
            panel.width = width;
            panel.scale = scale;
            panel.clock_width = clock_width;
            self.refresh_panels(cx);
        }
    }

    /// Recomputes every panel's groups and layout from the current state and republishes.
    pub(crate) fn refresh_panels(&mut self, cx: &mut Context<'_, Self>) {
        let pending: HashSet<String> = self.pending_launches.keys().cloned().collect();
        let mut icons: Vec<(String, f32)> = Vec::new();
        let displays: Vec<DisplayId> = self.panels.keys().copied().collect();
        for display in displays {
            let output_id =
                Self::find_display_output(&self.snapshot, display, cx).map(|output| output.id);
            let scope_output = output_id;
            let groups = groups::build(&groups::GroupSource {
                snapshot: &self.snapshot,
                catalog: &self.catalog,
                pins: &self.preferences.taskbar_pins,
                // An output not yet in the snapshot shows no windows rather than every window.
                output: match self.preferences.taskbar_scope {
                    TaskbarScope::Output => Some(scope_output.unwrap_or(u32::MAX)),
                    TaskbarScope::All => None,
                },
                pending: &pending,
            });
            let options = BarOptions {
                direction: self.locale.direction,
                clock_width: self
                    .panels
                    .get(&display)
                    .map_or(0, |panel| panel.clock_width),
            };
            let Some(panel) = self.panels.get_mut(&display) else {
                continue;
            };
            let scale = panel.scale;
            icons.extend(groups.iter().map(|group| (group.icon.clone(), scale)));
            let bar = layout::bar_layout(panel.width, groups.len(), options);
            panel.output = output_id;
            panel.groups = groups;
            panel.bar = bar;
        }
        for (name, scale) in icons {
            self.queue_icons([name], 24, scale, cx);
        }
        cx.notify();
        self.publish_taskbars(cx);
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
            let groups = &panel.groups;
            let layout = layout::published_layout(
                &panel.bar,
                self.snapshot.workspace,
                groups.len(),
                |index| {
                    groups
                        .get(index)
                        .map_or_else(Vec::new, |group| group.windows.clone())
                },
            );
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
        self.wallpapers
            .retain(|_, wallpaper| wallpaper.window_id() != window);
        self.switcher_overlays
            .retain(|_, overlay| overlay.window_id() != window);
        if self
            .start
            .as_ref()
            .and_then(|start| start.window)
            .is_some_and(|start| start.window_id() == window)
        {
            self.start = None;
            self.dismiss_all_popups(cx);
            cx.notify();
        }
        self.popup_window_closed(window, cx);
        self.layout_window_closed(window);
    }

    /// Records a new launch of `desktop_id` and marks its button pending.
    pub(crate) fn note_launch(&mut self, desktop_id: String) {
        let windows = self.windows_of_desktop(&desktop_id);
        self.pending_launches.insert(
            desktop_id,
            PendingLaunch {
                started: Instant::now(),
                windows_at_start: windows,
            },
        );
    }

    fn windows_of_desktop(&self, desktop_id: &str) -> usize {
        self.snapshot
            .windows
            .iter()
            .filter(|window| {
                crate::identity::resolve(&self.catalog, window.id, &window.app_id)
                    == crate::identity::Identity::Desktop(desktop_id.to_owned())
            })
            .count()
    }

    /// Clears pending launches whose window has arrived or whose time has run out.
    ///
    /// Returns whether any launch was cleared.
    fn expire_pending_launches(&mut self) -> bool {
        let finished: Vec<String> = self
            .pending_launches
            .iter()
            .filter(|(desktop_id, launch)| {
                launch.started.elapsed() >= PENDING_LIMIT
                    || self.windows_of_desktop(desktop_id) > launch.windows_at_start
            })
            .map(|(desktop_id, _)| desktop_id.clone())
            .collect();
        for desktop_id in &finished {
            self.pending_launches.remove(desktop_id);
        }
        !finished.is_empty()
    }

    pub(crate) fn clear_pending_launch(&mut self, desktop_id: &str, cx: &mut Context<'_, Self>) {
        self.pending_launches.remove(desktop_id);
        self.refresh_panels(cx);
    }

    /// Whether this shell can use the extended shell contract.
    pub(crate) fn has_contract(&self) -> bool {
        self.snapshot.shell.contract >= SHELL_CONTRACT
    }

    /// The material supported on this output for this panel's namespace.
    pub(crate) fn surface_theme(&self, display: DisplayId, namespace: &str, cx: &App) -> Theme {
        let available = self.has_contract()
            && self.snapshot.shell.blur_enabled
            && self
                .snapshot
                .shell
                .blur_namespaces
                .iter()
                .any(|selected| selected == namespace)
            && Self::find_display_output(&self.snapshot, display, cx)
                .is_some_and(|output| !output.blur_suspended);
        self.theme.with_blur_available(available)
    }

    /// Runs a window action once; a reply timeout does not replay it.
    pub(crate) fn window_action(
        &mut self,
        action: WindowAction,
        window: Option<u64>,
        cx: &mut Context<'_, Self>,
    ) {
        if self
            .requests
            .submit(Request::Action { action, window })
            .is_err()
        {
            let message = self.strings().action_not_sent.clone();
            self.show_error(message, cx);
        }
    }

    /// Starts the close transition of exactly this window, destroying it after
    /// [`DISMISS_FALLBACK`] at the latest.
    pub(crate) fn dismiss_window<V: EffectsOwner>(
        &mut self,
        window: WindowHandle<V>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.has_contract() || self.preferences.reduced_motion {
            remove_window_later(window.into(), cx);
            return;
        }
        let handle: AnyWindowHandle = window.into();
        cx.defer(move |cx| {
            let sent = window
                .update(cx, |view, window, _| {
                    view.surface_effects()
                        .is_some_and(|effects| effects.dismiss(window))
                })
                .unwrap_or(false);
            if !sent {
                // An error means the window already closed, which is the state we want.
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        });
        let task = cx.spawn(async move |_, cx| {
            cx.background_executor().timer(DISMISS_FALLBACK).await;
            // An error means the window already closed, which is the state we want.
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        });
        if self.close_timers.len() >= 16 {
            self.close_timers.pop_front();
        }
        self.close_timers.push_back(task);
    }

    /// The blur request for a popup surface given whether shaped regions are in effect.
    pub(crate) fn popup_blur(&self, panel: Rect, radius: u32, shaped: bool) -> BlurRequest {
        if self.theme.transparency == Transparency::Opaque {
            BlurRequest::Off
        } else if shaped {
            BlurRequest::Region {
                x: panel.x,
                y: panel.y,
                width: panel.width,
                height: panel.height,
                radius,
            }
        } else {
            BlurRequest::Surface
        }
    }

    /// Whether rounded corners and shadow margins can be used on this compositor.
    pub(crate) fn shaped_panels(&self) -> bool {
        self.has_contract() && self.snapshot.shell.shaped_regions
    }

    /// Reads the time off-thread, updates the display and rearms for its next visible change.
    pub(crate) fn schedule_clock(&mut self, cx: &mut Context<'_, Self>) {
        if self.mode == Mode::SwitcherOnly {
            return;
        }
        let seconds = self.preferences.show_seconds;
        let cycle = self.preferences.hour_cycle;
        let locale = self.locale.time;
        self.clock_task = Some(cx.spawn(async move |shell, cx| {
            loop {
                let now: DateTime<Local> =
                    cx.background_executor().spawn(async { Local::now() }).await;
                let display = clock::format(now, cycle, seconds, locale);
                let wait = clock::until_next_tick(now, seconds);
                let updated = shell.update(cx, |shell, cx| {
                    if shell.clock != display {
                        shell.clock = display.clone();
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
                cx.background_executor().timer(wait).await;
            }
        }));
    }

    /// A launch-target new ID for a Start session or taskbar launch.
    pub(crate) fn next_launch_id(&mut self) -> Option<LaunchId> {
        self.next_launcher_id = self.next_launcher_id.checked_add(1)?;
        Some(LaunchId(self.next_launcher_id))
    }

    /// Opens a Start window, deferred like every other surface.
    pub(crate) fn open_start_window(
        options: WindowOptions,
        id: LaunchId,
        cx: &mut Context<'_, Self>,
    ) {
        let shell = cx.entity();
        cx.defer(move |cx| {
            if !shell
                .read(cx)
                .start
                .as_ref()
                .is_some_and(|start| start.id == id && start.window.is_none())
            {
                return;
            }
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                cx.new(|cx| StartView::new(view_shell, id, window, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => {
                    if let Some(start) = &mut shell.start {
                        start.window = Some(window);
                    }
                }
                Err(error) => {
                    shell.start = None;
                    shell.show_error(format!("Could not open Start: {error:#}"), cx);
                }
            });
        });
    }

    /// Replaces the tile groups, saving through [`Self::edit_preferences`].
    pub(crate) fn set_tile_groups(&mut self, groups: Vec<TileGroup>, cx: &mut Context<'_, Self>) {
        self.edit_preferences(move |preferences| preferences.tile_groups = groups, cx);
    }
}

/// Shortcuts in `snapshot` newer than `seen`, in ring order.
///
/// Until a compositor has answered, its ring holds events from before this shell started.
fn new_shortcuts(
    snapshot: &Snapshot,
    seen: Option<u64>,
    compositor_answered: bool,
) -> Vec<(ShellShortcut, Option<u32>)> {
    if !compositor_answered {
        return Vec::new();
    }
    snapshot
        .shell
        .shortcuts
        .iter()
        .filter(|event| seen.is_none_or(|seen| event.sequence > seen))
        .map(|event| (event.shortcut, event.output))
        .collect()
}

/// The newest shortcut sequence in `snapshot`, if its ring holds any.
fn newest_shortcut(snapshot: &Snapshot) -> Option<u64> {
    snapshot
        .shell
        .shortcuts
        .iter()
        .map(|event| event.sequence)
        .max()
}

/// Whether two scale factors draw the same.
fn same_scale(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.001
}

/// The smallest bucket holding `logical` pixels at `scale`.
fn icon_bucket(logical: u32, scale: f32) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "icon sizes are small and positive"
    )]
    let physical = (thornyui::geometry::coordinate(logical) * scale.max(1.0)).ceil() as u32;
    ICON_BUCKETS
        .iter()
        .copied()
        .find(|bucket| *bucket >= physical)
        .unwrap_or(ICON_BUCKETS[ICON_BUCKETS.len() - 1])
}

/// Destroys `window` from a deferred callback, so a view can close itself from its handler.
pub(crate) fn remove_window_later(window: AnyWindowHandle, cx: &mut Context<'_, Shell>) {
    cx.defer(move |cx| {
        // An error means the window already closed, which is the state we want.
        let _ = window.update(cx, |_, window, _| window.remove_window());
    });
}

pub(crate) fn layer_window_bounds(width: u32, height: u32) -> WindowBounds {
    WindowBounds::Windowed(Bounds::new(
        point(px(0.0), px(0.0)),
        size(layout::pixels(width), layout::pixels(height)),
    ))
}

pub(crate) fn shell_window_options(display: DisplayId) -> WindowOptions {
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
    use floaters_ipc::{ShellIntegration, ShortcutEvent};

    fn snapshot_with(shortcuts: Vec<ShortcutEvent>) -> Snapshot {
        Snapshot {
            workspace: 0,
            animating: false,
            focused: None,
            windows: Vec::new(),
            outputs: Vec::new(),
            layers: Vec::new(),
            switcher: None,
            next_switcher: None,
            next_switcher_reverse: None,
            keyboard: floaters_ipc::KeyboardLayouts::default(),
            shell: ShellIntegration {
                contract: SHELL_CONTRACT,
                shortcuts,
                ..ShellIntegration::default()
            },
        }
    }

    fn event(sequence: u64) -> ShortcutEvent {
        ShortcutEvent {
            sequence,
            shortcut: ShellShortcut::Start,
            output: Some(1),
        }
    }

    #[test]
    fn shortcuts_before_the_compositor_answered_never_run() {
        let snapshot = snapshot_with(vec![event(1), event(2)]);
        assert_eq!(new_shortcuts(&snapshot, None, false), Vec::new());
    }

    #[test]
    fn only_shortcuts_newer_than_the_last_one_run_and_in_order() {
        let snapshot = snapshot_with(vec![event(1), event(2), event(3)]);
        assert_eq!(new_shortcuts(&snapshot, Some(1), true).len(), 2);
        assert_eq!(new_shortcuts(&snapshot, Some(3), true).len(), 0);
        assert_eq!(new_shortcuts(&snapshot, None, true).len(), 3);
    }
}
