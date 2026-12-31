//! Shell state: the desktop snapshot, preferences, catalog, per-output panels and popups.
//!
//! Lives on the main `calloop` thread as one owned struct. All input handlers decide from the
//! current snapshot, and blocking work runs on [`service`](crate::runtime::service) workers or owned
//! background tasks in [`runtime`](crate::runtime).
mod icon_queue;
mod input;
mod item_drag;
mod panels;
mod settings;
mod switcher_overlay;
#[cfg(test)]
mod tests;
mod wallpapers;

use crate::{
    keyboard_layouts,
    keyboard_layouts::LayoutPopup,
    model::{
        catalog,
        catalog::{Catalog, DirectoryStamp},
        clock,
        groups::{GroupKey, TaskGroup},
        locale::{Locale, Strings},
        preferences::{Preferences, TileGroup},
    },
    popup::{BarTooltip, MenuState, PickerState},
    runtime::{
        BackgroundResult, DisplayId, PaintOutput, ShellContext, SurfaceId, TimerAction, TimerId,
        service::{Event, LaunchId, Request, Requests},
        surface_protocols::BlurRequest,
    },
    start::StartState,
    switcher,
    switcher::{Forecasts, OverlaySlot},
    taskbar,
    taskbar::TaskbarState,
    ui::{
        icon_cache::{IconCache, IconKey},
        layout,
        layout::BarLayout,
    },
    wallpaper,
    wallpaper::WallpaperImage,
};
use chrono::Local;
use floaters_ipc::{SHELL_CONTRACT, ShellShortcut, Snapshot, WindowAction};
use icon_queue::MAX_ICONS;
use panels::{same_scale, windows_chrome_equal};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
pub(crate) use switcher_overlay::SwitcherSurface;
use thornyui::{Glyphs, Image, Rect, Rgba, Scene, TextSystem, Theme, Transparency};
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
    /// The status area's sound section, which opens the sound panel.
    Sound,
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
    /// Width the clock asked for in the last update.
    pub(crate) clock_width: u32,
    /// Pointer hover and pin-reorder state for this panel.
    pub(crate) ui: TaskbarState,
}

impl Panel {
    pub(crate) fn density(&self, preferred: layout::BarDensity) -> layout::BarDensity {
        layout::BarDensity::from_height(self.height).unwrap_or(preferred)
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
    clock_width: crate::taskbar::ClockWidth,
    clock_timer: Option<TimerId>,
    pub(crate) picker_hide_timer: Option<TimerId>,
    pub(crate) hover_timer: Option<TimerId>,
    /// An application's item being dragged over the taskbar or the window picker.
    item_drag: Option<item_drag::ItemDrag>,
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
            close_buttons: switcher::CloseButtons::default(),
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
            clock_width: crate::taskbar::ClockWidth::default(),
            clock_timer: None,
            picker_hide_timer: None,
            hover_timer: None,
            item_drag: None,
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
            TimerAction::SoundTooltip(id) => {
                self.tooltip_timer = None;
                self.show_sound_tooltip(id, cx);
            }
            TimerAction::RaiseHeld(window) => self.raise_held_window(window, cx),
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
            // The panel shows applications with the icons of their windows.
            self.sound_apps_changed(cx);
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

    /// Windows of the current workspace in first-opened order.
    pub(crate) fn window(&self, id: u64) -> Option<&floaters_ipc::Window> {
        self.snapshot.windows.iter().find(|window| window.id == id)
    }

    pub(crate) fn accent(&self) -> Rgba {
        self.theme.accent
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
            Event::Status(event @ crate::status::StatusEvent::Streams(_)) => {
                if self.status.apply(event) {
                    self.sound_apps_changed(cx);
                }
            }
            Event::Status(event) => {
                let audio = match &event {
                    crate::status::StatusEvent::Audio(event) => Some(*event),
                    _ => None,
                };
                let before = audio.and_then(|event| self.status.level(event.device));
                if self.status.apply(event) {
                    self.refresh_panels(cx);
                    self.refresh_status_tooltip(cx);
                }
                if let Some(event) = audio {
                    self.sound_changed(event, before, cx);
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

    /// Records a surface's configured size and scale, updating what depends on them.
    pub(crate) fn surface_configured(
        &mut self,
        surface: SurfaceId,
        width: u32,
        height: u32,
        scale: f32,
        cx: &mut ShellContext<'_>,
    ) {
        match self.surface_roles.get(&surface).copied() {
            Some(SurfaceRole::Taskbar(display)) => {
                let preferred = self.bar_density();
                let density = layout::BarDensity::from_height(height).unwrap_or(preferred);
                let clock_width = self.follow_clock_width(density, cx);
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
            Some(SurfaceRole::Switcher(display, slot)) => {
                if let Some(overlay) = self.switcher_overlays.get_mut(&(display, slot))
                    && !same_scale(overlay.scale, scale)
                {
                    overlay.scale = scale;
                    self.queue_icons_in_use(cx);
                }
            }
            _ => {}
        }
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

    /// Updates the formatted clock and arms the next tick timer.
    pub(crate) fn refresh_clock(&mut self, cx: &mut ShellContext<'_>) {
        if self.mode == Mode::SwitcherOnly {
            return;
        }
        if let Some(timer) = self.clock_timer.take() {
            cx.cancel_timer(timer);
        }
        let now = Local::now();
        let format = clock::Format {
            cycle: self.preferences.hour_cycle,
            seconds: self.preferences.show_seconds,
            locale: self.locale.time,
        };
        let display = clock::display(&now, format);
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
