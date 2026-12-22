//! Shell state: the desktop snapshot, preferences, catalog, per-output panels and popups.
//!
//! Lives on the main `calloop` thread as one owned struct. All input handlers decide from the
//! current snapshot, and blocking work runs on [`service`](crate::runtime::service) workers or owned
//! background tasks in [`runtime`](crate::runtime).

use crate::{
    keyboard_layouts::{self, LayoutPopup},
    model::{
        catalog::{self, Catalog, DirectoryStamp},
        clock,
        groups::{self, GroupKey, TaskGroup},
        locale::{Locale, Strings},
        preferences::{self, Preferences, TaskbarScope, TileGroup},
    },
    popup::{BarTooltip, MenuState, PickerState},
    runtime::{
        BackgroundResult, DisplayId, LayerAnchor, LayerKeyboard, LayerSpec, PaintOutput,
        ShellContext, ShellLayer, SurfaceId, TimerAction, TimerId,
        input::{KeyEvent, PointerButton, PointerEvent},
        service::{Event, LaunchId, Request, Requests},
        surface_protocols::BlurRequest,
    },
    start::StartState,
    switcher::{self, Forecasts, OverlaySlot, icons},
    taskbar::{self, TaskbarState},
    ui::{
        a11y::A11yTarget,
        icon_cache::{IconCache, IconKey},
        layout::{self, BarLayout, BarOptions},
    },
    wallpaper::{self, WallpaperImage},
};
use accesskit::Action as A11yAction;
use chrono::Local;
use floaters_ipc::{SHELL_CONTRACT, ShellShortcut, Snapshot, WindowAction};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use thornyui::{Glyphs, Image, Rect, Rgba, Scene, TextSystem, Theme, Transparency};

const MAX_PANELS: usize = 16;
/// Application icons kept in memory before the least recently used are forgotten.
const MAX_ICONS: usize = 512;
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
    /// The status area, when it has a sound panel to open.
    Status,
    ShowDesktop,
}

/// Which kind of shell surface a [`SurfaceId`] belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurfaceRole {
    Taskbar(DisplayId),
    Wallpaper(DisplayId),
    Switcher(DisplayId, OverlaySlot),
    Start(LaunchId),
    Menu(u64),
    Picker(u64),
    BarTooltip(u64),
    Layouts(u64),
    TrayDrawer(u64),
    Sound(u64),
}

pub(crate) struct Panel {
    pub(crate) surface: SurfaceId,
    /// Width from the panel's configure; zero until the compositor has sized it.
    pub(crate) width: u32,
    /// Height from the panel's configure; zero until the compositor has sized it.
    pub(crate) height: u32,
    /// Height last requested from the compositor through `set_size`.
    requested_height: u32,
    /// The layout last accepted by, or in flight to, the compositor.
    sent: Option<floaters_ipc::TaskbarLayout>,
    pub(crate) groups: Vec<TaskGroup>,
    pub(crate) bar: BarLayout,
    /// The control holding keyboard focus during taskbar navigation.
    pub(crate) keyboard: Option<BarTarget>,
    /// The output this panel serves, when known.
    output: Option<u32>,
    /// Physical pixels per logical pixel from the last configure.
    pub(crate) scale: f32,
    /// Width the clock's labels measured in the last update.
    pub(crate) clock_width: u32,
    /// Pointer hover and pin-reorder state for this panel.
    pub(crate) ui: TaskbarState,
}

impl Panel {
    pub(crate) fn density(&self, preferred: layout::BarDensity) -> layout::BarDensity {
        layout::BarDensity::from_height(self.height).unwrap_or(preferred)
    }
}

pub(crate) struct SwitcherSurface {
    pub(crate) surface: SurfaceId,
    pub(crate) model: Option<switcher::Model>,
    /// The press shrinking a card, while one does.
    pub(crate) press: Option<switcher::CardPress>,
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
    catalog_scanning: bool,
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
    wallpapers: HashMap<DisplayId, SurfaceId>,
    /// Decoded wallpaper per display, keyed so a preference change can invalidate it.
    pub(crate) wallpaper_images: HashMap<DisplayId, WallpaperImage>,
    wallpaper_generation: u64,
    /// One overlay surface per display and prepared opening direction.
    switcher_overlays: HashMap<(DisplayId, OverlaySlot), SwitcherSurface>,
    /// Fast lookup from any open [`SurfaceId`] to its role.
    pub(crate) surface_roles: HashMap<SurfaceId, SurfaceRole>,
    /// Displays that already got their windows. A compositor-closed window is not reopened.
    served_displays: HashSet<DisplayId>,
    mode: Mode,
    pub(crate) requests: Requests,
    next_launcher_id: u64,
    pub(crate) next_preview_id: u64,
    pub(crate) next_menu_id: u64,
    icon_cache: IconCache,
    fallback_icon: Arc<Image>,
    close_buttons: switcher::CloseButtons,
    pub(crate) start_mark: crate::taskbar::StartMark,
    /// Icons waiting for the running loader, or the next one.
    icons_to_load: HashMap<IconKey, String>,
    icon_loading: bool,
    icon_generation: u64,
    /// The drawn contents for the sessions the next Alt+Tab and Alt+Shift+Tab would open.
    forecasts: Forecasts,
    prerender_timer: Option<TimerId>,
    publish_retry_timer: Option<TimerId>,
    last_prerender: Option<Instant>,
    pending_launches: HashMap<String, PendingLaunch>,
    /// A launch failure that happened after Start closed, shown when it reopens.
    pub(crate) deferred_error: Option<String>,
    /// Newest shortcut sequence already handled.
    last_shortcut: Option<u64>,
    pub(crate) clock: clock::Display,
    clock_timer: Option<TimerId>,
    pub(crate) picker_hide_timer: Option<TimerId>,
    pub(crate) hover_timer: Option<TimerId>,
    pub(crate) tooltip_timer: Option<TimerId>,
    /// The Super+Space keyboard layout switcher surface.
    pub(crate) layout_popup: Option<LayoutPopup>,
    /// Notification-area icons and the drawer.
    pub(crate) tray: crate::tray::view::TrayState,
    /// What the status area's indicators show.
    pub(crate) status: crate::status::Status,
    /// The volume slider or the sound panel.
    pub(crate) sound: crate::sound::SoundState,
    pub(crate) next_layout_popup: u64,
}

impl Shell {
    pub(crate) fn new(
        snapshot: Snapshot,
        requests: Requests,
        mode: Mode,
        preferences: Preferences,
    ) -> Self {
        let locale = Locale::resolve(&preferences.language);
        let theme = Theme::new(preferences.theme_options(locale.direction));
        let last_shortcut = newest_shortcut(&snapshot);
        Self {
            snapshot,
            catalog: Arc::new(Catalog::default()),
            catalog_stamp: None,
            catalog_scanning: false,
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
            switcher_overlays: HashMap::new(),
            surface_roles: HashMap::new(),
            served_displays: HashSet::new(),
            mode,
            requests,
            next_launcher_id: 0,
            next_preview_id: 1,
            next_menu_id: 1,
            icon_cache: IconCache::new(MAX_ICONS),
            fallback_icon: thornyui::images::fallback_icon(),
            close_buttons: switcher::CloseButtons::load(),
            start_mark: crate::taskbar::StartMark::load(),
            icons_to_load: HashMap::new(),
            icon_loading: false,
            icon_generation: 0,
            forecasts: Forecasts::default(),
            prerender_timer: None,
            publish_retry_timer: None,
            last_prerender: None,
            pending_launches: HashMap::new(),
            deferred_error: None,
            last_shortcut,
            clock: clock::Display::default(),
            clock_timer: None,
            picker_hide_timer: None,
            hover_timer: None,
            tooltip_timer: None,
            layout_popup: None,
            tray: crate::tray::view::TrayState::default(),
            status: crate::status::Status::default(),
            sound: crate::sound::SoundState::default(),
            next_layout_popup: 0,
        }
    }

    /// Starts periodic timers, catalog discovery and clock updates once outputs are known.
    pub(crate) fn start(&mut self, cx: &mut ShellContext<'_>) {
        self.queue_icons_in_use(cx);
        self.refresh_clock(cx);
        if self.mode == Mode::Full {
            self.poll_catalog(cx);
        }
        self.schedule_prerender(cx);
        self.refresh_panels(cx);
        self.refresh_layout_switcher(cx);
        self.ensure_publish_retry(cx);
    }

    fn needs_publish_retry(&self) -> bool {
        !self.pending_launches.is_empty()
            || self
                .panels
                .values()
                .any(|panel| panel.width == 0 || panel.sent.is_none())
    }

    fn ensure_publish_retry(&mut self, cx: &mut ShellContext<'_>) {
        if self.publish_retry_timer.is_none() && self.needs_publish_retry() {
            self.publish_retry_timer =
                Some(cx.schedule_after(PUBLISH_RETRY, TimerAction::PublishRetry));
        }
    }

    fn poll_catalog(&mut self, cx: &mut ShellContext<'_>) {
        if self.mode == Mode::SwitcherOnly || self.catalog_scanning {
            return;
        }
        self.catalog_scanning = true;
        let previous = self.catalog_stamp.clone();
        cx.spawn_background(move || {
            let stamp = DirectoryStamp::read();
            let catalog = (previous.as_ref() != Some(&stamp)).then(catalog::discover);
            BackgroundResult::CatalogStamp { stamp, catalog }
        });
    }

    pub(crate) fn handle_background_result(
        &mut self,
        result: BackgroundResult,
        cx: &mut ShellContext<'_>,
    ) {
        match result {
            BackgroundResult::CatalogStamp { stamp, catalog } => {
                self.catalog_scanning = false;
                if let Some(discovered) = catalog {
                    self.catalog = Arc::new(discovered);
                    self.catalog_stamp = Some(stamp);
                    self.refresh_panels(cx);
                    cx.mark_all_dirty();
                }
                cx.schedule_after(CATALOG_POLL, TimerAction::CatalogPoll);
            }
            BackgroundResult::Icons(loaded) => {
                self.icon_loading = false;
                self.store_icons(loaded, cx);
                self.load_queued_icons(cx);
            }
            BackgroundResult::Wallpaper {
                display,
                generation,
                image,
            } => {
                if self.wallpaper_generation != generation {
                    return;
                }
                match image {
                    Some(image) => {
                        self.wallpaper_images.insert(display, image);
                    }
                    None => {
                        self.wallpaper_images.remove(&display);
                    }
                }
                if let Some(&surface) = self.wallpapers.get(&display) {
                    cx.mark_dirty(surface);
                }
            }
        }
    }

    pub(crate) fn handle_timer(&mut self, action: TimerAction, cx: &mut ShellContext<'_>) {
        match action {
            TimerAction::CatalogPoll => self.poll_catalog(cx),
            TimerAction::PublishRetry => {
                self.publish_retry_timer = None;
                if self.expire_pending_launches() {
                    self.refresh_panels(cx);
                }
                self.publish_taskbars(cx);
                self.ensure_publish_retry(cx);
            }
            TimerAction::Prerender => {
                self.prerender_timer = None;
                self.refresh_prerender(cx);
            }
            TimerAction::ClockTick => {
                self.clock_timer = None;
                self.refresh_clock(cx);
            }
            TimerAction::HoverOpen { display, key } => {
                self.hover_timer = None;
                let has_windows = self
                    .group(display, &key)
                    .is_some_and(|group| !group.windows.is_empty());
                let free = self.start.is_none()
                    && self.menus.is_empty()
                    && self.picker.as_ref().is_none_or(|picker| !picker.pinned);
                if has_windows && free {
                    self.open_picker(display, key, false, cx);
                }
            }
            TimerAction::BarTooltip {
                display,
                text,
                rect,
            } => {
                self.tooltip_timer = None;
                self.show_bar_tooltip(display, text, rect, cx);
            }
            TimerAction::PickerSettle(session) => self.settle_picker(session, cx),
            TimerAction::SoundSettle(id) => self.settle_sound_popup(id, cx),
            TimerAction::PickerHide => {
                self.picker_hide_timer = None;
                if self
                    .picker
                    .as_ref()
                    .is_some_and(|picker| !picker.pinned && !picker.pointer_inside)
                {
                    self.close_picker(cx);
                }
            }
            TimerAction::VolumeHide => self.volume_hide_due(cx),
            TimerAction::DismissFallback(surface) => {
                self.surface_roles.remove(&surface);
                cx.close_layer(surface);
            }
        }
    }

    pub(crate) fn apply_snapshot(&mut self, snapshot: Snapshot, cx: &mut ShellContext<'_>) {
        if snapshot == self.snapshot {
            return;
        }
        let workspace_changed = snapshot.workspace != self.snapshot.workspace;
        let outputs_changed = snapshot.outputs != self.snapshot.outputs;
        let windows_changed = !windows_chrome_equal(&snapshot.windows, &self.snapshot.windows);
        let focused_changed = snapshot.focused != self.snapshot.focused;
        let blur_changed = snapshot.shell.blur_enabled != self.snapshot.shell.blur_enabled
            || snapshot.shell.blur_namespaces != self.snapshot.shell.blur_namespaces;
        let keyboard_changed = snapshot.keyboard != self.snapshot.keyboard;
        let switcher_changed = snapshot.switcher != self.snapshot.switcher
            || snapshot.next_switcher != self.snapshot.next_switcher
            || snapshot.next_switcher_reverse != self.snapshot.next_switcher_reverse
            || workspace_changed
            || outputs_changed
            || windows_changed;
        let layers_changed = snapshot.layers != self.snapshot.layers;
        let panels_changed = workspace_changed
            || outputs_changed
            || windows_changed
            || focused_changed
            || blur_changed;
        let compositor_answered = self.snapshot.shell.contract != 0;
        self.snapshot = snapshot;
        if workspace_changed {
            self.dismiss_all_popups(cx);
        }
        if switcher_changed {
            self.schedule_prerender(cx);
            self.refresh_switcher_overlays(cx);
        }
        if windows_changed {
            self.queue_icons_in_use(cx);
            self.expire_pending_launches();
        }
        if panels_changed {
            self.refresh_panels(cx);
        }
        if self.picker.is_some() && (panels_changed || layers_changed) {
            self.refresh_picker(cx);
        }
        if keyboard_changed || outputs_changed || blur_changed {
            self.refresh_layout_switcher(cx);
        }
        if outputs_changed {
            for &surface in self.wallpapers.values() {
                cx.mark_dirty(surface);
            }
        }
        if blur_changed {
            if let Some(start) = &self.start {
                cx.mark_dirty(start.surface);
            }
            for menu in &self.menus {
                cx.mark_dirty(menu.surface);
            }
            if let Some(drawer) = &self.tray.drawer {
                cx.mark_dirty(drawer.surface);
            }
            if let Some(surface) = self.sound.surface() {
                cx.mark_dirty(surface);
            }
            if let Some(tooltip) = &self.bar_tooltip {
                cx.mark_dirty(tooltip.surface);
            }
        }
        // Shortcuts run last, so a group shortcut sees the groups of this snapshot.
        self.handle_shortcuts(compositor_answered, cx);
    }

    /// Runs shortcuts newer than the last handled one, in order.
    fn handle_shortcuts(&mut self, compositor_answered: bool, cx: &mut ShellContext<'_>) {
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

    /// Preferred taskbar density from user settings.
    pub(crate) const fn bar_density(&self) -> layout::BarDensity {
        if self.preferences.compact_taskbar {
            layout::BarDensity::Compact
        } else {
            layout::BarDensity::Regular
        }
    }

    /// Windows of the current workspace in first-opened order.
    pub(crate) fn window(&self, id: u64) -> Option<&floaters_ipc::Window> {
        self.snapshot.windows.iter().find(|window| window.id == id)
    }

    /// The icon named `name`, `logical` pixels wide at `scale`.
    pub(crate) fn app_icon(&self, name: &str, logical: u32, scale: f32) -> Arc<Image> {
        Arc::clone(
            self.icon_cache
                .get(&(icons::key(name), physical_icon_size(logical, scale)))
                .unwrap_or(&self.fallback_icon),
        )
    }

    /// Queues icons for `names` at `logical` pixels; arrival marks surfaces dirty.
    pub(crate) fn queue_icons(
        &mut self,
        names: impl IntoIterator<Item = String>,
        logical: u32,
        scale: f32,
        cx: &mut ShellContext<'_>,
    ) {
        let size = physical_icon_size(logical, scale);
        self.queue_sized_icons(names.into_iter().map(|name| (name, size)), cx);
    }

    /// Queues icons given with their physical sizes.
    fn queue_sized_icons(
        &mut self,
        wanted: impl IntoIterator<Item = (String, u32)>,
        cx: &mut ShellContext<'_>,
    ) {
        for (name, size) in wanted {
            let key = (icons::key(&name), size);
            if self.icon_cache.get(&key).is_none() {
                self.icons_to_load.entry(key).or_insert(name);
            }
        }
        self.load_queued_icons(cx);
    }

    /// Refreshes the drawn next-session contents, at most once per [`PRERENDER_INTERVAL`].
    fn schedule_prerender(&mut self, cx: &mut ShellContext<'_>) {
        if self.prerender_timer.is_some() {
            return;
        }
        let delay = self.last_prerender.map_or(Duration::ZERO, |last| {
            PRERENDER_INTERVAL.saturating_sub(last.elapsed())
        });
        self.prerender_timer = Some(cx.schedule_after(delay, TimerAction::Prerender));
    }

    fn refresh_prerender(&mut self, cx: &mut ShellContext<'_>) {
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
            self.refresh_switcher_overlays(cx);
        }
    }

    /// Names and physical sizes of the icons that stay in use while nothing changes: the
    /// windows' for Alt+Tab, and every taskbar's groups and tray items.
    fn icons_in_use(&self) -> Vec<(String, u32)> {
        let window_size = physical_icon_size(switcher::ICON_SIZE, 1.0);
        let mut icons: Vec<_> = self
            .snapshot
            .windows
            .iter()
            .map(|window| (icons::window_icon(window, None), window_size))
            .collect();
        let preferred_density = self.bar_density();
        for panel in self.panels.values() {
            let group_size =
                physical_icon_size(panel.density(preferred_density).app_icon(), panel.scale);
            icons.extend(
                panel
                    .groups
                    .iter()
                    .map(|group| (group.icon.clone(), group_size)),
            );
            let tray_size = physical_icon_size(layout::TRAY_ICON, panel.scale);
            icons.extend(
                self.tray
                    .icon_names()
                    .map(|name| (name.to_owned(), tray_size)),
            );
        }
        icons
    }

    /// Queues the icons in use that are not loaded yet.
    fn queue_icons_in_use(&mut self, cx: &mut ShellContext<'_>) {
        let icons = self.icons_in_use();
        self.queue_sized_icons(icons, cx);
    }

    /// Runs one loader at a time; a completion starts the next batch.
    fn load_queued_icons(&mut self, cx: &mut ShellContext<'_>) {
        if self.icon_loading || self.icons_to_load.is_empty() {
            return;
        }
        self.icon_loading = true;
        let batch: Vec<_> = std::mem::take(&mut self.icons_to_load)
            .into_iter()
            .collect();
        cx.spawn_background(move || {
            let loaded = batch
                .into_iter()
                .map(|((key, size), name)| {
                    let icon = icons::load(&name, size);
                    ((key, size), icon)
                })
                .collect();
            BackgroundResult::Icons(loaded)
        });
    }

    fn store_icons(&mut self, loaded: Vec<(IconKey, Arc<Image>)>, cx: &mut ShellContext<'_>) {
        if loaded.is_empty() {
            return;
        }
        let in_use: HashSet<IconKey> = if self.icon_cache.overflows(loaded.len()) {
            self.icons_in_use()
                .into_iter()
                .map(|(name, size)| (icons::key(&name), size))
                .collect()
        } else {
            HashSet::new()
        };
        for (key, icon) in loaded {
            self.icon_cache.insert(key, icon, &in_use);
        }
        self.icon_generation = self.icon_generation.saturating_add(1);
        self.refresh_switcher_overlays(cx);
        cx.mark_all_dirty();
    }

    /// The contents of the display's `slot` overlay surface.
    pub(crate) fn switcher_model(
        &self,
        display: DisplayId,
        slot: OverlaySlot,
        cx: &ShellContext<'_>,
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

    /// Updates cached switcher models and marks only overlays whose contents changed dirty.
    fn refresh_switcher_overlays(&mut self, cx: &mut ShellContext<'_>) {
        let open = self.session_open();
        let keys: Vec<(DisplayId, OverlaySlot)> = self.switcher_overlays.keys().copied().collect();
        for (display, slot) in keys {
            // The compositor can still pick this forecast until the primary surface shows the session.
            if slot == OverlaySlot::ReverseForecast && open {
                continue;
            }
            let next = self.switcher_model(display, slot, cx);
            if let Some(overlay) = self.switcher_overlays.get_mut(&(display, slot))
                && overlay.model != next
            {
                overlay.model = next;
                if !open {
                    // Clicking a card closes the session mid-press; the next one starts at rest.
                    overlay.press = None;
                }
                cx.mark_dirty(overlay.surface);
            }
        }
    }

    /// The switcher card icon for `app_id`, or the fallback until it has loaded.
    pub(crate) fn switcher_icon(&self, app_id: &str) -> Arc<Image> {
        self.app_icon(app_id, switcher::ICON_SIZE, 1.0)
    }

    pub(crate) fn accent(&self) -> Rgba {
        self.theme.accent
    }

    pub(crate) fn switcher_close_button(&self, hovered: bool) -> Arc<Image> {
        self.close_buttons.image(hovered)
    }

    /// The snapshot output at this display's position, the mapping panels and overlays share.
    pub(crate) fn find_display_output<'a>(
        snapshot: &'a Snapshot,
        display: DisplayId,
        cx: &ShellContext<'_>,
    ) -> Option<&'a floaters_ipc::Output> {
        let origin = cx.display(display)?.origin;
        snapshot
            .outputs
            .iter()
            .find(|output| output.geometry[0] == origin.0 && output.geometry[1] == origin.1)
    }

    /// The display showing the snapshot `output`, when both are known.
    pub(crate) fn display_of_output(
        &self,
        output: u32,
        cx: &ShellContext<'_>,
    ) -> Option<DisplayId> {
        cx.displays()
            .iter()
            .map(|display| display.id)
            .find(|display| {
                Self::find_display_output(&self.snapshot, *display, cx)
                    .is_some_and(|candidate| candidate.id == output)
            })
    }

    /// Output-local work area of `display`.
    pub(crate) fn work_area(&self, display: DisplayId, cx: &ShellContext<'_>) -> Option<Rect> {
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
    pub(crate) fn output_size(
        &self,
        display: DisplayId,
        cx: &ShellContext<'_>,
    ) -> Option<(u32, u32)> {
        let output = Self::find_display_output(&self.snapshot, display, cx)?;
        Some((
            u32::try_from(output.geometry[2]).ok()?,
            u32::try_from(output.geometry[3]).ok()?,
        ))
    }

    pub(crate) fn handle_service_event(&mut self, event: Event, cx: &mut ShellContext<'_>) {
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
                    && let Ok(id) = u32::try_from(panel)
                    && let Some(panel) = self.panels.get_mut(&DisplayId(id))
                    && panel.sent.as_ref() == Some(&layout)
                {
                    panel.sent = None;
                    self.ensure_publish_retry(cx);
                }
            }
            Event::Preferences(preferences) => self.replace_preferences(*preferences, cx),
            Event::Tray(event) => self.handle_tray_event(event, cx),
            Event::Status(event) => {
                if self.status.apply(event) {
                    self.refresh_panels(cx);
                    self.refresh_status_tooltip(cx);
                }
                if let crate::status::StatusEvent::Audio(event) = event {
                    self.sound_changed(event, cx);
                }
            }
            Event::Fatal(error) => cx.quit(Some(error)),
        }
    }

    /// Logs `message` and keeps it for the next Start session when none is open to show it.
    pub(crate) fn show_error(&mut self, message: String, cx: &mut ShellContext<'_>) {
        eprintln!("floaters-shell: {message}");
        if let Some(start) = &mut self.start {
            start.status = Some(message);
            cx.mark_dirty(start.surface);
        } else {
            self.deferred_error = Some(message);
        }
    }

    /// Adopts `preferences` from a valid outside edit, without writing them back.
    fn replace_preferences(&mut self, preferences: Preferences, cx: &mut ShellContext<'_>) {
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
        cx: &mut ShellContext<'_>,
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

    fn after_preferences_change(&mut self, cx: &mut ShellContext<'_>) {
        if !self.locale.is_for(&self.preferences.language) {
            self.locale = Locale::resolve(&self.preferences.language);
        }
        self.theme = Theme::new(self.preferences.theme_options(self.locale.direction));
        self.wallpaper_generation = self.wallpaper_generation.saturating_add(1);
        if self.preferences.reduced_motion {
            for panel in self.panels.values_mut() {
                panel.ui.anim.snap_all();
            }
        }
        let desired_height = self.bar_density().height();
        let to_resize: Vec<(DisplayId, SurfaceId, u32)> = self
            .panels
            .iter_mut()
            .filter_map(|(&display, panel)| {
                (panel.requested_height != desired_height).then(|| {
                    let previous = panel.requested_height;
                    panel.requested_height = desired_height;
                    (display, panel.surface, previous)
                })
            })
            .collect();
        if !to_resize.is_empty() {
            self.close_start(cx);
            // The menu that changed the height stays open, moved along with the bar's edge.
            self.hide_bar_tooltip(cx);
            self.close_picker(cx);
            for (display, surface, previous) in to_resize {
                let dy = i64::from(previous) - i64::from(desired_height);
                self.shift_menus(display, dy, cx);
                cx.resize_layer(
                    surface,
                    (0, desired_height),
                    i32::try_from(desired_height).unwrap_or(44),
                );
            }
        }
        self.refresh_clock(cx);
        self.refresh_panels(cx);
        self.refresh_wallpapers(cx);
        cx.mark_all_dirty();
    }

    /// Opens a panel on each display not served yet. New `DisplayId`s mean a new output.
    pub(crate) fn reconcile_displays(&mut self, cx: &mut ShellContext<'_>) {
        let displays: Vec<_> = cx.displays().to_vec();
        let connected: HashSet<_> = displays.iter().map(|display| display.id).collect();
        let removed: Vec<_> = self
            .panels
            .keys()
            .filter(|id| !connected.contains(id))
            .copied()
            .collect();
        for display in removed {
            if let Some(panel) = self.panels.remove(&display) {
                self.surface_roles.remove(&panel.surface);
                cx.close_layer(panel.surface);
            }
            if let Some(wallpaper) = self.wallpapers.remove(&display) {
                self.surface_roles.remove(&wallpaper);
                cx.close_layer(wallpaper);
            }
            self.wallpaper_images.remove(&display);
        }
        let removed_overlays: Vec<_> = self
            .switcher_overlays
            .keys()
            .filter(|(display, _)| !connected.contains(display))
            .copied()
            .collect();
        for key in removed_overlays {
            if let Some(overlay) = self.switcher_overlays.remove(&key) {
                self.surface_roles.remove(&overlay.surface);
                cx.close_layer(overlay.surface);
            }
        }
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
            .retain(|served| connected.contains(served));
        for display in displays {
            let id = display.id;
            if self.served_displays.len() < MAX_PANELS && self.served_displays.insert(id) {
                if self.mode == Mode::Full {
                    self.open_panel(id, cx);
                    self.open_wallpaper(id, cx);
                }
                self.open_switcher_overlay(id, OverlaySlot::Primary, cx);
                self.open_switcher_overlay(id, OverlaySlot::ReverseForecast, cx);
            }
        }
    }

    fn open_panel(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let density = self.bar_density();
        let height = density.height();
        let surface = cx.open_layer(LayerSpec {
            display,
            namespace: "floaters-taskbar".to_owned(),
            layer: ShellLayer::Top,
            anchor: LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
            size: (0, height),
            exclusive_zone: i32::try_from(height).unwrap_or(44),
            margin: (0, 0, 0, 0),
            keyboard: LayerKeyboard::OnDemand,
            input_region: None,
            title: self.strings().a11y_taskbar.clone(),
            a11y: true,
            has_effects: true,
            has_session_name: false,
        });
        self.surface_roles
            .insert(surface, SurfaceRole::Taskbar(display));
        self.panels.insert(
            display,
            Panel {
                surface,
                width: 0,
                height: 0,
                requested_height: height,
                sent: None,
                groups: Vec::new(),
                bar: layout::bar_layout(
                    0,
                    0,
                    BarOptions {
                        density,
                        ..BarOptions::default()
                    },
                ),
                keyboard: None,
                output: None,
                scale: 1.0,
                clock_width: 0,
                ui: TaskbarState::default(),
            },
        );
        self.refresh_panels(cx);
    }

    fn open_wallpaper(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let surface = cx.open_layer(LayerSpec {
            display,
            namespace: "floaters-wallpaper".to_owned(),
            layer: ShellLayer::Background,
            anchor: LayerAnchor::TOP | LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
            size: (0, 0),
            exclusive_zone: -1,
            margin: (0, 0, 0, 0),
            keyboard: LayerKeyboard::None,
            input_region: Some(Vec::new()),
            title: self.strings().a11y_desktop.clone(),
            a11y: false,
            has_effects: false,
            has_session_name: false,
        });
        self.surface_roles
            .insert(surface, SurfaceRole::Wallpaper(display));
        self.wallpapers.insert(display, surface);
        self.refresh_wallpaper(display, cx);
    }

    /// Restarts the wallpaper decode for every display after a preference change.
    fn refresh_wallpapers(&mut self, cx: &mut ShellContext<'_>) {
        let displays: Vec<_> = self.wallpapers.keys().copied().collect();
        for display in displays {
            self.refresh_wallpaper(display, cx);
        }
    }

    /// The wallpaper spec `display` uses, by connector name when known.
    pub(crate) fn wallpaper_spec(&self, display: DisplayId) -> preferences::WallpaperSpec {
        let output_name = self.panels.get(&display).and_then(|panel| {
            let output_id = panel.output?;
            self.snapshot
                .outputs
                .iter()
                .find(|output| output.id == output_id)
                .map(|output| output.name.as_str())
        });
        output_name
            .and_then(|name| self.preferences.wallpaper_outputs.get(name))
            .unwrap_or(&self.preferences.wallpaper)
            .clone()
    }

    /// Decodes this display's image off-thread. Superseded results are dropped by generation.
    fn refresh_wallpaper(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let output_name = Self::find_display_output(&self.snapshot, display, cx)
            .map(|output| output.name.clone());
        let spec = output_name
            .as_deref()
            .and_then(|name| self.preferences.wallpaper_outputs.get(name))
            .unwrap_or(&self.preferences.wallpaper)
            .clone();
        let generation = self.wallpaper_generation;
        if let Some(path) = spec.image {
            let size = cx.display(display).map(|display| display.size);
            cx.spawn_background(move || BackgroundResult::Wallpaper {
                display,
                generation,
                image: wallpaper::decode(&path, spec.fit, size),
            });
        } else {
            self.wallpaper_images.remove(&display);
            if let Some(&surface) = self.wallpapers.get(&display) {
                cx.mark_dirty(surface);
            }
        }
    }

    fn open_switcher_overlay(
        &mut self,
        display: DisplayId,
        slot: OverlaySlot,
        cx: &mut ShellContext<'_>,
    ) {
        let surface = cx.open_layer(LayerSpec {
            display,
            namespace: switcher::NAMESPACE.to_owned(),
            layer: ShellLayer::Overlay,
            anchor: LayerAnchor::TOP | LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
            size: (0, 0),
            exclusive_zone: -1,
            margin: (0, 0, 0, 0),
            keyboard: LayerKeyboard::None,
            input_region: Some(Vec::new()),
            title: self.strings().a11y_switcher.clone(),
            a11y: false,
            has_effects: false,
            has_session_name: true,
        });
        let model = self.switcher_model(display, slot, cx);
        self.surface_roles
            .insert(surface, SurfaceRole::Switcher(display, slot));
        self.switcher_overlays.insert(
            (display, slot),
            SwitcherSurface {
                surface,
                model,
                press: None,
            },
        );
    }

    /// Records a surface's configured size and scale, updating panels when relevant.
    pub(crate) fn surface_configured(
        &mut self,
        surface: SurfaceId,
        width: u32,
        height: u32,
        scale: f32,
        cx: &mut ShellContext<'_>,
    ) {
        if let Some(SurfaceRole::Taskbar(display)) = self.surface_roles.get(&surface).copied() {
            let preferred = self.bar_density();
            let density = layout::BarDensity::from_height(height).unwrap_or(preferred);
            let clock_width = self.measure_clock_width(density, cx);
            if let Some(panel) = self.panels.get_mut(&display)
                && (panel.width != width
                    || panel.height != height
                    || !same_scale(panel.scale, scale)
                    || panel.clock_width != clock_width)
            {
                panel.width = width;
                panel.height = height;
                panel.scale = scale;
                panel.clock_width = clock_width;
                self.refresh_panels(cx);
            }
        }
    }

    pub(crate) fn measure_clock_width(
        &self,
        density: layout::BarDensity,
        cx: &mut ShellContext<'_>,
    ) -> u32 {
        taskbar::measure_clock_width(&self.theme, &self.clock, density, cx.text_mut())
    }

    /// Recomputes every panel's groups and layout from the current state and republishes.
    pub(crate) fn refresh_panels(&mut self, cx: &mut ShellContext<'_>) {
        let pending: HashSet<String> = self.pending_launches.keys().cloned().collect();
        let preferred_density = self.bar_density();
        let reduced_motion = self.preferences.reduced_motion;
        let start_open = self.start.is_some();
        let now = Instant::now();
        let (tray_icons, tray_drawer) = self.tray_counts();
        let displays: Vec<DisplayId> = self.panels.keys().copied().collect();
        for display in displays {
            let output_id =
                Self::find_display_output(&self.snapshot, display, cx).map(|output| output.id);
            let density = self
                .panels
                .get(&display)
                .map_or(preferred_density, |panel| panel.density(preferred_density));
            let clock_width = self.measure_clock_width(density, cx);
            let status_width = crate::status::measure_width(
                &self.theme,
                &self.locale.strings,
                &self.status,
                density,
                cx.text_mut(),
            );
            let groups = groups::build(&groups::GroupSource {
                snapshot: &self.snapshot,
                catalog: &self.catalog,
                pins: &self.preferences.taskbar_pins,
                // An output not yet in the snapshot shows no windows rather than every window.
                output: match self.preferences.taskbar_scope {
                    TaskbarScope::Output => Some(output_id.unwrap_or(u32::MAX)),
                    TaskbarScope::All => None,
                },
                pending: &pending,
            });
            let options = BarOptions {
                direction: self.locale.direction,
                clock_width,
                density,
                tray_icons,
                tray_drawer,
                status_width,
            };
            let theme = self.surface_theme_for_output(output_id, "floaters-taskbar");
            let Some(panel) = self.panels.get_mut(&display) else {
                continue;
            };
            let bar = layout::bar_layout(panel.width, groups.len(), options);
            panel.output = output_id;
            panel.clock_width = clock_width;
            panel.groups = groups;
            panel.bar = bar;
            panel.ui.anim.sync(taskbar::anim::SyncInput {
                groups: &panel.groups,
                bar: &panel.bar,
                snapshot: &self.snapshot,
                theme: &theme,
                density,
                width: panel.width,
                start_open,
                reduced_motion,
                now,
            });
            cx.mark_dirty(panel.surface);
        }
        self.queue_icons_in_use(cx);
        self.publish_taskbars(cx);
    }

    /// Sends each mapped panel's layout when it differs from the one last sent.
    fn publish_taskbars(&mut self, cx: &mut ShellContext<'_>) {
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
        self.ensure_publish_retry(cx);
    }

    pub(crate) fn surface_closed(&mut self, surface: SurfaceId, cx: &mut ShellContext<'_>) {
        self.surface_roles.remove(&surface);
        self.panels.retain(|_, panel| panel.surface != surface);
        self.wallpapers.retain(|_, &mut id| id != surface);
        self.switcher_overlays
            .retain(|_, overlay| overlay.surface != surface);
        if self
            .start
            .as_ref()
            .is_some_and(|start| start.surface == surface)
        {
            self.start = None;
            self.dismiss_all_popups(cx);
            cx.mark_all_dirty();
        }
        self.popup_window_closed(surface, cx);
        self.layout_window_closed(surface);
    }

    pub(crate) fn surface_focused(
        &mut self,
        surface: SurfaceId,
        focused: bool,
        cx: &mut ShellContext<'_>,
    ) {
        if focused {
            return;
        }
        let Some(role) = self.surface_roles.get(&surface).copied() else {
            return;
        };
        match role {
            SurfaceRole::Start(session) => {
                let current = self.start.as_ref().is_some_and(|start| start.id == session);
                if current && self.menus.is_empty() {
                    self.close_start(cx);
                }
            }
            SurfaceRole::Menu(id) => {
                let leaf = self.menus.len().saturating_sub(1);
                if self.menu_level(id) == Some(leaf) {
                    self.close_menu_level(0, cx);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn handle_key(
        &mut self,
        surface: SurfaceId,
        event: &KeyEvent,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(role) = self.surface_roles.get(&surface).copied() else {
            return;
        };
        match role {
            SurfaceRole::Taskbar(display) => self.taskbar_key_down(display, event, cx),
            SurfaceRole::Start(session) => {
                if self.start.as_ref().is_some_and(|s| s.id == session) {
                    self.start_key(event, cx);
                }
            }
            SurfaceRole::Menu(id) => {
                if let Some(level) = self.menu_level(id) {
                    self.menu_key(level, event, cx);
                }
            }
            SurfaceRole::Picker(session)
                if self.picker.as_ref().is_some_and(|p| p.session == session) =>
            {
                self.picker_key(event, cx);
            }
            SurfaceRole::TrayDrawer(id)
                if self
                    .tray
                    .drawer
                    .as_ref()
                    .is_some_and(|drawer| drawer.id == id) =>
            {
                self.tray_drawer_key(event, cx);
            }
            SurfaceRole::Sound(id) => self.sound_key(id, event, cx),
            _ => {}
        }
    }

    pub(crate) fn handle_pointer(
        &mut self,
        surface: SurfaceId,
        event: PointerEvent,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(role) = self.surface_roles.get(&surface).copied() else {
            return;
        };
        match role {
            SurfaceRole::Taskbar(display) => self.taskbar_pointer(display, event, cx),
            SurfaceRole::Start(session) => {
                if self.start.as_ref().is_some_and(|s| s.id == session) {
                    self.start_pointer(event, cx);
                }
            }
            SurfaceRole::Menu(id) => {
                if let Some(level) = self.menu_level(id) {
                    self.menu_pointer(level, event, cx);
                }
            }
            SurfaceRole::Picker(session)
                if self.picker.as_ref().is_some_and(|p| p.session == session) =>
            {
                self.picker_pointer_event(event, cx);
            }
            SurfaceRole::TrayDrawer(id)
                if self
                    .tray
                    .drawer
                    .as_ref()
                    .is_some_and(|drawer| drawer.id == id) =>
            {
                self.tray_drawer_pointer(event, cx);
            }
            SurfaceRole::Sound(id) => self.sound_pointer(id, event, cx),
            _ => {}
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per accessible control and action"
    )]
    pub(crate) fn handle_a11y_action(
        &mut self,
        surface: SurfaceId,
        target: A11yTarget,
        action: A11yAction,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(role) = self.surface_roles.get(&surface).copied() else {
            return;
        };
        match (role, target, action) {
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarStart, A11yAction::Click) => {
                self.toggle_start(display, false, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarSearch, A11yAction::Click) => {
                self.toggle_start(display, true, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarApp(key), A11yAction::Click) => {
                self.group_click(display, &key, cx);
            }
            (
                SurfaceRole::Taskbar(display),
                A11yTarget::TaskbarApp(key),
                A11yAction::ShowContextMenu,
            ) => {
                self.open_group_menu(display, &key, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::Taskbar, A11yAction::ShowContextMenu) => {
                self.taskbar_context_menu(display, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarOverflow, A11yAction::Click) => {
                self.open_overflow_menu(display, cx);
            }
            (SurfaceRole::Taskbar(_), A11yTarget::TaskbarShowDesktop, A11yAction::Click) => {
                self.close_start(cx);
                self.dismiss_all_popups(cx);
                self.window_action(WindowAction::ShowDesktop, None, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TrayChevron, A11yAction::Click) => {
                self.toggle_tray_drawer(display, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarStatus, A11yAction::Click) => {
                self.toggle_sound_panel(display, false, cx);
            }
            (SurfaceRole::Sound(_), A11yTarget::SoundMute(device), A11yAction::Click) => {
                self.sound_mute_a11y(device);
            }
            (SurfaceRole::Sound(_), A11yTarget::SoundSlider(device), action) => {
                self.sound_slider_a11y(device, action, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TrayItem(address), A11yAction::Click) => {
                self.tray_a11y(display, &address, PointerButton::Left, cx);
            }
            (
                SurfaceRole::Taskbar(display),
                A11yTarget::TrayItem(address),
                A11yAction::ShowContextMenu,
            ) => {
                self.tray_a11y(display, &address, PointerButton::Right, cx);
            }
            (SurfaceRole::TrayDrawer(_), A11yTarget::TrayItem(address), action) => {
                let button = if action == A11yAction::ShowContextMenu {
                    PointerButton::Right
                } else {
                    PointerButton::Left
                };
                if let Some(display) = self.tray.drawer.as_ref().map(|drawer| drawer.display) {
                    self.tray_a11y(display, &address, button, cx);
                }
            }
            (SurfaceRole::Menu(_), A11yTarget::MenuRow { menu_id, index }, A11yAction::Click) => {
                if let Some(level) = self.menu_level(menu_id) {
                    self.menu_activate(level, index, cx);
                }
            }
            (SurfaceRole::Menu(_), A11yTarget::MenuRow { menu_id, index }, A11yAction::Expand) => {
                if let Some(level) = self.menu_level(menu_id) {
                    self.menu_open_submenu(level, index, cx);
                }
            }
            (SurfaceRole::Picker(_), A11yTarget::PickerCard(index), A11yAction::Click) => {
                self.picker_activate(index, cx);
            }
            (SurfaceRole::Picker(_), A11yTarget::PickerClose(index), A11yAction::Click) => {
                self.picker_close_window(index, cx);
            }
            (SurfaceRole::Start(_), A11yTarget::StartSearch, A11yAction::Click) => {
                self.start_focus_search(cx);
            }
            (SurfaceRole::Start(_), A11yTarget::StartClearQuery, A11yAction::Click) => {
                self.start_clear_query(cx);
            }
            (SurfaceRole::Start(_), A11yTarget::StartTab(tab), A11yAction::Click) => {
                self.start_tab(tab, cx);
            }
            (
                SurfaceRole::Start(_),
                A11yTarget::StartApp { index, selection },
                A11yAction::Click,
            ) => {
                self.start_click_app(index, selection, cx);
            }
            (
                SurfaceRole::Start(_),
                A11yTarget::StartApp { index, .. },
                A11yAction::ShowContextMenu,
            ) => {
                self.start_a11y_app_menu(index, cx);
            }
            (
                SurfaceRole::Start(_),
                A11yTarget::StartTile { desktop_id, .. },
                A11yAction::Click,
            ) => {
                self.launch_from_start(&desktop_id, cx);
            }
            (
                SurfaceRole::Start(_),
                A11yTarget::StartTile { tile, .. },
                A11yAction::ShowContextMenu,
            ) => {
                self.start_a11y_tile_menu(tile, cx);
            }
            _ => {}
        }
    }

    pub(crate) fn paint_surface(
        &mut self,
        surface: SurfaceId,
        logical_size: (u32, u32),
        scale: f32,
        scene: &mut Scene,
        text: &mut TextSystem,
        glyphs: &mut Glyphs,
    ) -> PaintOutput {
        let Some(role) = self.surface_roles.get(&surface).copied() else {
            return PaintOutput::default();
        };
        match role {
            SurfaceRole::Taskbar(display) => {
                taskbar::paint(self, display, logical_size, scale, scene, text, glyphs)
            }
            SurfaceRole::Wallpaper(display) => {
                let spec = self.wallpaper_spec(display);
                let clear = wallpaper::paint(
                    scene,
                    &spec,
                    self.wallpaper_images.get(&display),
                    logical_size,
                );
                PaintOutput {
                    clear,
                    ..PaintOutput::default()
                }
            }
            SurfaceRole::Switcher(display, slot) => {
                let now = Instant::now();
                let reduced_motion = self.preferences.reduced_motion;
                if let Some(overlay) = self.switcher_overlays.get_mut(&(display, slot)) {
                    let pressed = overlay.model.as_ref().and_then(|model| model.pressed);
                    switcher::CardPress::track(&mut overlay.press, pressed, reduced_motion, now);
                }
                let overlay = self.switcher_overlays.get(&(display, slot));
                let model = overlay.and_then(|overlay| overlay.model.as_ref());
                let press = overlay.and_then(|overlay| overlay.press.as_ref());
                switcher::paint(self, model, press, now, scene, text)
            }
            SurfaceRole::Start(session) => {
                self.paint_start(session, logical_size, scale, scene, text, glyphs)
            }
            SurfaceRole::Menu(id) => self.paint_menu(id, logical_size, scale, scene, text, glyphs),
            SurfaceRole::Picker(session) => {
                self.paint_picker(session, logical_size, scale, scene, text, glyphs)
            }
            SurfaceRole::BarTooltip(generation) => {
                self.paint_bar_tooltip(generation, logical_size, scene, text)
            }
            SurfaceRole::Layouts(generation) => {
                keyboard_layouts::paint(self, generation, logical_size, scene, text, glyphs)
            }
            SurfaceRole::TrayDrawer(id) => self.paint_tray_drawer(id, logical_size, scale, scene),
            SurfaceRole::Sound(id) => self.paint_sound(id, logical_size, scale, scene, text),
        }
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
                crate::model::identity::resolve(&self.catalog, window.id, &window.app_id)
                    == crate::model::identity::Identity::Desktop(desktop_id.to_owned())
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

    pub(crate) fn clear_pending_launch(&mut self, desktop_id: &str, cx: &mut ShellContext<'_>) {
        self.pending_launches.remove(desktop_id);
        self.refresh_panels(cx);
    }

    /// Whether this shell can use the extended shell contract.
    pub(crate) fn has_contract(&self) -> bool {
        self.snapshot.shell.contract >= SHELL_CONTRACT
    }

    /// The material supported on `display` for `namespace`.
    pub(crate) fn surface_theme_for_output(
        &self,
        output_id: Option<u32>,
        namespace: &str,
    ) -> Theme {
        let available = self.has_contract()
            && self.snapshot.shell.blur_enabled
            && self
                .snapshot
                .shell
                .blur_namespaces
                .iter()
                .any(|selected| selected == namespace)
            && output_id
                .is_some_and(|id| self.snapshot.outputs.iter().any(|output| output.id == id));
        crate::ui::glass::material(&self.theme.with_blur_available(available))
    }

    pub(crate) fn surface_theme_for_display(&self, display: DisplayId, namespace: &str) -> Theme {
        let output_id = self.panels.get(&display).and_then(|panel| panel.output);
        self.surface_theme_for_output(output_id, namespace)
    }

    pub(crate) fn surface_theme(
        &self,
        display: DisplayId,
        namespace: &str,
        cx: &ShellContext<'_>,
    ) -> Theme {
        let output_id = Self::find_display_output(&self.snapshot, display, cx).map(|o| o.id);
        self.surface_theme_for_output(output_id, namespace)
    }

    /// Runs a window action once; a reply timeout does not replay it.
    pub(crate) fn window_action(
        &mut self,
        action: WindowAction,
        window: Option<u64>,
        cx: &mut ShellContext<'_>,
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

    /// Starts the close transition of `surface`, destroying it after [`DISMISS_FALLBACK`] at the
    /// latest.
    pub(crate) fn dismiss_surface(&mut self, surface: SurfaceId, cx: &mut ShellContext<'_>) {
        if !self.has_contract() || self.preferences.reduced_motion || !cx.dismiss_layer(surface) {
            self.surface_roles.remove(&surface);
            cx.close_layer(surface);
            return;
        }
        cx.schedule_after(DISMISS_FALLBACK, TimerAction::DismissFallback(surface));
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

    /// Updates the formatted clock and arms the next tick timer.
    pub(crate) fn refresh_clock(&mut self, cx: &mut ShellContext<'_>) {
        if self.mode == Mode::SwitcherOnly {
            return;
        }
        if let Some(timer) = self.clock_timer.take() {
            cx.cancel_timer(timer);
        }
        let now = Local::now();
        let display = clock::format(
            now,
            self.preferences.hour_cycle,
            self.preferences.show_seconds,
            self.locale.time,
        );
        let wait = clock::until_next_tick(now, self.preferences.show_seconds);
        if self.clock != display {
            self.clock = display;
            self.refresh_panels(cx);
        }
        self.clock_timer = Some(cx.schedule_after(wait, TimerAction::ClockTick));
    }

    /// A launch-target new ID for a Start session or taskbar launch.
    pub(crate) fn next_launch_id(&mut self) -> Option<LaunchId> {
        self.next_launcher_id = self.next_launcher_id.checked_add(1)?;
        Some(LaunchId(self.next_launcher_id))
    }

    /// Replaces the tile groups, saving through [`Self::edit_preferences`].
    pub(crate) fn set_tile_groups(&mut self, groups: Vec<TileGroup>, cx: &mut ShellContext<'_>) {
        self.edit_preferences(move |preferences| preferences.tile_groups = groups, cx);
    }

    pub(crate) fn cancel_hover_timer(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(timer) = self.hover_timer.take() {
            cx.cancel_timer(timer);
        }
    }

    pub(crate) fn cancel_tooltip_timer(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(timer) = self.tooltip_timer.take() {
            cx.cancel_timer(timer);
        }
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

/// Whether two window lists match on every field the shell renders or routes on (all except `geometry`).
fn windows_chrome_equal(a: &[floaters_ipc::Window], b: &[floaters_ipc::Window]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(lhs, rhs)| {
            let floaters_ipc::Window {
                id,
                title,
                app_id,
                workspace,
                output,
                geometry: _,
                minimized,
                placement,
                always_on_top,
                icon_name,
                icon_path,
            } = lhs;
            *id == rhs.id
                && *title == rhs.title
                && *app_id == rhs.app_id
                && *workspace == rhs.workspace
                && *output == rhs.output
                && *minimized == rhs.minimized
                && *placement == rhs.placement
                && *always_on_top == rhs.always_on_top
                && *icon_name == rhs.icon_name
                && *icon_path == rhs.icon_path
        })
}

/// Whether two scale factors draw the same.
fn same_scale(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.001
}

/// The physical pixel size of an icon `logical` pixels wide at `scale`, so icons load at the size
/// they're drawn at and the renderer never resamples them.
fn physical_icon_size(logical: u32, scale: f32) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "icon sizes are small and positive"
    )]
    let physical = (thornyui::geometry::coordinate(logical) * scale.max(1.0)).ceil() as u32;
    physical.clamp(1, thornyui::images::MAX_ICON_SIZE)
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
