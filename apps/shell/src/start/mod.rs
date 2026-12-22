//! Start: search, the alphabetical application list and pinned tiles.
//!
//! Start is a `thornyui-widgets` view in its own popup surface: a search field, the application
//! list and the tile board, each in a scroll view, and in a narrow panel two tabs that switch
//! between the list and the board. [`StartState`] holds what the view shows, and the view is
//! rebuilt from it every frame; the widgets keep hover, scrolling, the caret and their motion.
//!
//! The search field keeps the keyboard, so typing anywhere searches. Navigation keys go to the
//! shell first: Tab moves between regions, the arrows move the selection within the list or
//! the board, and Enter runs it. Selection, tile arrangement and search are pure operations on
//! [`StartState`], so keyboard, pointer and tests share them.
mod navigation;
#[cfg(test)]
mod tests;
mod tiles;
mod view;
mod widgets;

pub(super) use tiles::{Rearrangement, visible_groups};
pub(crate) use tiles::{TileAction, TileRef};

use crate::{
    app::{Shell, SurfaceRole},
    model::{catalog::Catalog, locale::Strings, preferences::MAX_NAME_LENGTH},
    popup::{MenuAction, MenuEntry, grouped, popup_layer_spec, rounded_rect_region},
    runtime::{
        DisplayId, LayerKeyboard, ShellContext, SurfaceId,
        input::PointerEvent,
        service::{LaunchId, Request},
    },
    ui::{
        icons, layout,
        layout::{PopupSurface, SHADOW_MARGIN, StartLayout, StartMetrics, StartTab},
        widget_host::WidgetHost,
    },
};
use std::sync::Arc;
use thornyui::{
    Rect,
    theme::{PANEL_RADIUS, Transparency},
};

const MAX_QUERY_CHARS: usize = 128;
pub(super) const APP_ICON: u32 = 24;
pub(super) const TILE_ICON_LARGE: u32 = 48;
pub(super) const TILE_ICON_SMALL: u32 = 32;
/// The names of the elements the shell focuses, reveals and reads back.
pub(super) const SEARCH_FIELD: &str = "start-search";
pub(super) const RENAME_FIELD: &str = "start-rename";
pub(super) const TILE_BOARD: &str = "start-board";

/// The name of the application row at `selection` in the current list.
pub(super) fn app_name(selection: usize) -> String {
    format!("start-app-{selection}")
}

/// A Start keyboard region; Tab moves between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Region {
    Search,
    Tabs,
    Apps,
    Tiles,
}

/// A row of the application list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AppRow {
    /// A heading for applications starting with this letter.
    Heading(char),
    /// An index into [`Catalog::applications`].
    App(usize),
}

/// What Start's widgets ask of the shell. Positions are surface-local.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum StartMessage {
    Query(String),
    ClearQuery,
    Tab(StartTab),
    LaunchApp {
        index: usize,
        selection: usize,
    },
    AppMenu {
        index: usize,
        at: (f32, f32),
    },
    LaunchTile(TileRef),
    TileMenu {
        tile: TileRef,
        at: (f32, f32),
    },
    TilePressed(TileRef),
    /// A pressed tile moved past the drag threshold, with the pointer at `at`.
    TileDragged {
        tile: TileRef,
        at: (f32, f32),
    },
    TileDropped,
    /// A press on a tile ended away from it without a drag.
    TileReleased,
    RenameGroup(usize),
    RenameText(String),
}

/// One Start session.
pub(crate) struct StartState {
    pub(crate) id: LaunchId,
    pub(crate) display: DisplayId,
    pub(crate) surface: SurfaceId,
    pub(super) query: String,
    pub(super) tab: StartTab,
    pub(super) region: Region,
    /// Selected application index in the current list; the list's filter depends on the query.
    pub(super) selected_app: usize,
    pub(super) selected_tile: Option<TileRef>,
    /// Error from launching the app with this desktop ID, shown next to it.
    pub(super) launch_error: Option<(String, String)>,
    /// A launch request in flight, guarding against a double launch.
    launching: Option<String>,
    /// General status text, such as IPC failures.
    pub(crate) status: Option<String>,
    pub(super) rearrangement: Option<Rearrangement>,
    /// Group index and text of an inline rename.
    pub(super) rename: Option<(usize, String)>,
    /// Whether a pointer drag is moving the rearrangement's tile.
    dragging: bool,
    /// The tile whose application the next app choice replaces.
    replacing: Option<TileRef>,
    pub(crate) work_area: Rect,
    /// The surface and panel, fixed when the window opened.
    pub(super) placement: PopupSurface,
    /// Whether this surface has a shadow margin and shaped blur; fixed when the window opened.
    pub(super) shaped: bool,
    /// Theme sizes and language direction, fixed when the window opened.
    pub(super) metrics: StartMetrics,
    /// Title row height of a tile group in the theme this session opened with.
    pub(super) group_title_height: u32,
    /// The view's widgets.
    pub(super) host: WidgetHost<StartMessage>,
    /// The element the next frame scrolls into view.
    pub(super) reveal: Option<String>,
    /// The field the next frame gives the keyboard to.
    pub(super) focus: Option<&'static str>,
    /// The surface's logical size and scale at its last frame.
    size: (u32, u32),
    pub(super) scale: f32,
    /// What the accessibility tree describes, noted while the view was built.
    plan: view::Plan,
}

impl StartState {
    pub(super) fn search_mode(&self) -> bool {
        !self.query.is_empty()
    }

    /// The current layout, recomputed from the session's stored work area.
    pub(crate) fn layout(&self) -> StartLayout {
        layout::start_layout(self.work_area, self.tab, self.search_mode(), self.metrics)
    }

    fn regions(&self) -> Vec<Region> {
        let layout = self.layout();
        let mut regions = vec![Region::Search];
        if layout.tabs.is_some() {
            regions.push(Region::Tabs);
        }
        if !layout.apps.is_empty() {
            regions.push(Region::Apps);
        }
        if !layout.tiles.is_empty() {
            regions.push(Region::Tiles);
        }
        regions
    }

    fn set_query(&mut self, query: String) {
        if query == self.query {
            return;
        }
        self.query = query;
        self.selected_app = 0;
        self.launch_error = None;
        self.reveal = Some(app_name(0));
        if self.search_mode() {
            self.region = Region::Search;
        }
    }
}

/// Alphabetical application rows with letter headings.
pub(super) fn app_rows(catalog: &Catalog) -> Vec<AppRow> {
    let mut rows = Vec::with_capacity(catalog.applications().len() + 26);
    let mut last_letter = None;
    for (index, application) in catalog.applications().iter().enumerate() {
        let letter = application.name.chars().next().map_or('#', |character| {
            character.to_uppercase().next().unwrap_or(character)
        });
        if last_letter != Some(letter) {
            rows.push(AppRow::Heading(letter));
            last_letter = Some(letter);
        }
        rows.push(AppRow::App(index));
    }
    rows
}

impl Shell {
    /// Opens Start, or closes it when already open on any output.
    pub(crate) fn toggle_start(
        &mut self,
        display: DisplayId,
        focus_search: bool,
        cx: &mut ShellContext<'_>,
    ) {
        self.dismiss_all_popups(cx);
        if self.start.is_some() {
            self.close_start(cx);
            return;
        }
        let Some(work_area) = self.work_area(display, cx) else {
            return;
        };
        let Some((output_width, output_height)) = self.output_size(display, cx) else {
            return;
        };
        let Some(id) = self.next_launch_id() else {
            self.show_error(
                "Start session identifiers exhausted; restart the shell.".to_owned(),
                cx,
            );
            return;
        };
        let region = if focus_search {
            Region::Search
        } else {
            Region::Apps
        };
        let shaped = self.shaped_panels() && self.theme.transparency != Transparency::Opaque;
        let metrics = StartMetrics {
            direction: self.locale.direction,
            search_height: self.theme.search_height(),
            tab_height: self.theme.tab_height(),
        };
        let panel = layout::start_layout(work_area, StartTab::default(), false, metrics).panel;
        let margin = if shaped { SHADOW_MARGIN } else { 0 };
        let placement = layout::popup_surface(panel, margin, output_width, output_height);
        let radius = if shaped { PANEL_RADIUS } else { 0 };
        let surface = cx.open_layer(popup_layer_spec(
            display,
            "floaters-launcher",
            placement.surface,
            LayerKeyboard::Exclusive,
            Some(rounded_rect_region(placement.panel, radius)),
            self.strings().a11y_start.clone(),
            true,
            true,
        ));
        self.surface_roles.insert(surface, SurfaceRole::Start(id));
        let state = StartState {
            id,
            display,
            surface,
            query: String::new(),
            tab: StartTab::default(),
            region,
            selected_app: 0,
            selected_tile: None,
            launch_error: None,
            launching: None,
            status: self.deferred_error.take(),
            rearrangement: None,
            rename: None,
            dragging: false,
            replacing: None,
            work_area,
            placement,
            shaped,
            metrics,
            group_title_height: self.theme.group_title_height(),
            host: WidgetHost::new(self.theme.clone(), self.preferences.reduced_motion),
            reveal: None,
            focus: Some(SEARCH_FIELD),
            size: (placement.surface.width, placement.surface.height),
            scale: self.panels.get(&display).map_or(1.0, |panel| panel.scale),
            plan: view::Plan::default(),
        };
        self.start = Some(state);
        self.queue_start_icons(cx);
        cx.mark_all_dirty();
    }

    /// Queues icons for the applications and tiles currently visible in Start.
    fn queue_start_icons(&mut self, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        let scale = self
            .panels
            .get(&start.display)
            .map_or(1.0, |panel| panel.scale);
        let app_names: Vec<String> = self
            .catalog
            .applications()
            .iter()
            .map(|app| app.icon.clone().unwrap_or_else(|| app.id.clone()))
            .collect();
        let tile_names: Vec<String> = visible_groups(start, &self.preferences.tile_groups)
            .iter()
            .flat_map(|group| group.tiles.iter())
            .map(|tile| {
                self.catalog
                    .find(&tile.desktop_id)
                    .and_then(|app| app.icon.clone())
                    .unwrap_or_else(|| tile.desktop_id.clone())
            })
            .collect();
        self.queue_icons(app_names, APP_ICON, scale, cx);
        self.queue_icons(tile_names, TILE_ICON_LARGE, scale, cx);
    }

    /// Forgets positions that refer to an arrangement an outside edit replaced.
    pub(crate) fn start_preferences_replaced(&mut self) {
        if let Some(start) = &mut self.start {
            start.selected_tile = None;
            start.rearrangement = None;
            start.rename = None;
            start.dragging = false;
            start.replacing = None;
            start.focus = Some(SEARCH_FIELD);
        }
    }

    pub(crate) fn close_start(&mut self, cx: &mut ShellContext<'_>) {
        let Some(start) = self.start.take() else {
            return;
        };
        self.dismiss_all_popups(cx);
        self.dismiss_surface(start.surface, cx);
        cx.mark_all_dirty();
    }

    /// Search results or the whole list, as indices into the catalog.
    pub(super) fn start_apps(&self, query: &str) -> Vec<usize> {
        self.catalog.search(query)
    }

    pub(crate) fn start_click_app(
        &mut self,
        index: usize,
        selection: usize,
        cx: &mut ShellContext<'_>,
    ) {
        self.edit_start(|start| start.selected_app = selection, cx);
        self.start_launch(index, cx);
    }

    pub(crate) fn start_a11y_app_menu(&mut self, index: usize, cx: &mut ShellContext<'_>) {
        let at = self.start_context_origin();
        let desktop_id = self.catalog.application(index).map(|app| app.id.clone());
        if let Some(desktop_id) = desktop_id {
            self.open_app_menu(desktop_id, at, cx);
        }
    }

    pub(crate) fn start_a11y_tile_menu(&mut self, tile: TileRef, cx: &mut ShellContext<'_>) {
        let at = self.start_context_origin();
        self.open_tile_menu(tile, at, cx);
    }

    pub(crate) fn start_focus_search(&mut self, cx: &mut ShellContext<'_>) {
        self.edit_start(
            |start| {
                start.region = Region::Search;
                start.focus = Some(SEARCH_FIELD);
            },
            cx,
        );
    }

    pub(crate) fn start_clear_query(&mut self, cx: &mut ShellContext<'_>) {
        self.edit_query(String::clear, cx);
        self.start_focus_search(cx);
    }

    fn start_launch(&mut self, index: usize, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        if let Some(tile) = start.replacing {
            self.start_finish_replace(tile, index, cx);
            return;
        }
        if start.launching.is_some() {
            return;
        }
        let id = start.id;
        let Some(application) = self.catalog.application(index) else {
            return;
        };
        let desktop_id = application.id.clone();
        let request = Request::Launch {
            id,
            name: application.name.clone(),
            command: application.target.command(),
        };
        if self.requests.submit(request).is_err() {
            let message = self.strings().busy.clone();
            if let Some(start) = &mut self.start {
                start.launch_error = Some((desktop_id, message));
                cx.mark_dirty(start.surface);
            }
            return;
        }
        if let Some(start) = &mut self.start {
            start.launching = Some(desktop_id.clone());
            start.launch_error = None;
            cx.mark_dirty(start.surface);
        }
        self.note_launch(desktop_id);
        self.refresh_panels(cx);
    }

    /// Points the tile at the application at catalog `index`; an already-pinned choice just
    /// removes the tile, since an application has one tile.
    fn start_finish_replace(&mut self, tile: TileRef, index: usize, cx: &mut ShellContext<'_>) {
        let Some(desktop_id) = self.catalog.application(index).map(|app| app.id.clone()) else {
            return;
        };
        let groups = self.preferences.tile_groups.clone();
        self.edit_start(
            |start| {
                start.replacing = None;
                start.status = None;
            },
            cx,
        );
        self.mutate_tile_groups(groups, cx, |groups| {
            let pinned = groups
                .iter()
                .any(|group| group.tiles.iter().any(|tile| tile.desktop_id == desktop_id));
            if let Some(group) = groups.get_mut(tile.group)
                && tile.tile < group.tiles.len()
            {
                if pinned {
                    group.tiles.remove(tile.tile);
                } else {
                    group.tiles[tile.tile].desktop_id = desktop_id;
                }
            }
            groups.retain(|group| !group.tiles.is_empty());
        });
    }

    /// Records a successful launch; Start closes once the request has succeeded.
    pub(crate) fn launch_succeeded(&mut self, id: LaunchId, cx: &mut ShellContext<'_>) {
        if self.start.as_ref().is_some_and(|start| start.id == id) {
            if let Some(start) = &mut self.start {
                start.launching = None;
            }
            self.close_start(cx);
        }
    }

    /// Records a failed launch: Start stays open with the error next to the application.
    pub(crate) fn launch_failed(
        &mut self,
        id: LaunchId,
        message: String,
        cx: &mut ShellContext<'_>,
    ) {
        eprintln!("floaters-shell: {message}");
        let Some(start) = self.start.as_mut().filter(|start| start.id == id) else {
            self.deferred_error = Some(message);
            return;
        };
        let surface = start.surface;
        if let Some(desktop_id) = start.launching.take() {
            self.clear_pending_launch(&desktop_id, cx);
            if let Some(start) = &mut self.start {
                start.launch_error = Some((desktop_id, message));
            }
        } else {
            start.status = Some(message);
        }
        cx.mark_dirty(surface);
    }

    fn edit_start(&mut self, edit: impl FnOnce(&mut StartState), cx: &mut ShellContext<'_>) {
        if let Some(start) = &mut self.start {
            edit(start);
            cx.mark_dirty(start.surface);
        }
    }

    fn edit_query(&mut self, edit: impl FnOnce(&mut String), cx: &mut ShellContext<'_>) {
        self.edit_start(
            |start| {
                let mut query = start.query.clone();
                edit(&mut query);
                let truncated: String = query.chars().take(MAX_QUERY_CHARS).collect();
                start.set_query(truncated);
            },
            cx,
        );
    }

    fn open_app_menu(&mut self, desktop_id: String, at: (u32, u32), cx: &mut ShellContext<'_>) {
        let Some(display) = self.start.as_ref().map(|start| start.display) else {
            return;
        };
        let Some(application) = self.catalog.find(&desktop_id) else {
            return;
        };
        let name = application.name.clone();
        let strings = Arc::clone(&self.locale.strings);
        let pinned_start = self
            .preferences
            .tile_groups
            .iter()
            .any(|group| group.tiles.iter().any(|tile| tile.desktop_id == desktop_id));
        let open = vec![MenuEntry::action(
            Strings::fill(&strings.open_app, &[("name", &name)]),
            icons::LAUNCH,
            MenuAction::Launch(desktop_id.clone()),
        )];
        let start_pin = if pinned_start {
            MenuEntry::action(
                strings.unpin_from_start.clone(),
                icons::UNPIN,
                MenuAction::RemoveFromStart(desktop_id.clone()),
            )
        } else {
            MenuEntry::action(
                strings.pin_to_start.clone(),
                icons::PIN,
                MenuAction::PinToStart(desktop_id.clone()),
            )
        };
        let (taskbar_label, taskbar_icon) = if self.pinned_to_taskbar(&desktop_id) {
            (strings.unpin_from_taskbar.clone(), icons::UNPIN)
        } else {
            (strings.pin_to_taskbar.clone(), icons::PIN)
        };
        let taskbar_pin = MenuEntry::action(
            taskbar_label,
            taskbar_icon,
            MenuAction::ToggleTaskbarPin(desktop_id),
        );
        let rows = grouped([open, vec![start_pin, taskbar_pin]]);
        self.open_start_menu(display, rows, at, cx);
    }

    /// The point a context menu opened through assistive technology uses: the panel's start corner.
    fn start_context_origin(&self) -> (u32, u32) {
        self.start_panel_point(8, 8)
    }

    /// The output-local point of surface-local `(x, y)`.
    fn start_point(&self, x: u32, y: u32) -> (u32, u32) {
        let Some(start) = &self.start else {
            return (x, y);
        };
        let surface = start.placement.surface;
        (surface.x.saturating_add(x), surface.y.saturating_add(y))
    }

    /// The output-local point of a widget's surface-local position.
    fn start_point_at(&self, (x, y): (f32, f32)) -> (u32, u32) {
        self.start_point(
            layout::whole_pixels(x.max(0.0)),
            layout::whole_pixels(y.max(0.0)),
        )
    }

    /// The output-local point of panel-local `(x, y)`.
    fn start_panel_point(&self, x: u32, y: u32) -> (u32, u32) {
        let Some(start) = &self.start else {
            return (x, y);
        };
        let panel = start.placement.panel;
        self.start_point(panel.x.saturating_add(x), panel.y.saturating_add(y))
    }

    /// Routes pointer input to Start's widgets and runs what they send back.
    pub(crate) fn start_pointer(&mut self, event: PointerEvent, cx: &mut ShellContext<'_>) {
        let Some(start) = &mut self.start else {
            return;
        };
        start.host.pointer(event, cx.text_mut());
        if !start.host.has_focus() {
            // A press outside the fields leaves the keyboard with them.
            start.focus = Some(if start.rename.is_some() {
                RENAME_FIELD
            } else {
                SEARCH_FIELD
            });
        }
        let surface = start.surface;
        if start.host.needs_paint() || start.focus.is_some() {
            cx.mark_dirty(surface);
        }
        self.start_messages(cx);
    }

    /// Runs the messages Start's widgets sent.
    fn start_messages(&mut self, cx: &mut ShellContext<'_>) {
        let messages = self
            .start
            .as_mut()
            .map(|start| start.host.take_messages())
            .unwrap_or_default();
        if messages.is_empty() {
            return;
        }
        for message in messages {
            if self.start.is_none() {
                return;
            }
            self.start_message(message, cx);
        }
        self.start_rebuild(cx.text_mut());
    }

    fn start_message(&mut self, message: StartMessage, cx: &mut ShellContext<'_>) {
        match message {
            StartMessage::Query(query) => self.edit_query(|current| *current = query, cx),
            StartMessage::ClearQuery => self.start_clear_query(cx),
            StartMessage::Tab(tab) => self.start_tab(tab, cx),
            StartMessage::LaunchApp { index, selection } => {
                self.start_click_app(index, selection, cx);
            }
            StartMessage::AppMenu { index, at } => {
                let desktop_id = self.catalog.application(index).map(|app| app.id.clone());
                if let Some(desktop_id) = desktop_id {
                    let at = self.start_point_at(at);
                    self.open_app_menu(desktop_id, at, cx);
                }
            }
            StartMessage::LaunchTile(tile) => {
                let saved = &self.preferences.tile_groups;
                let desktop_id = self.start.as_ref().and_then(|start| {
                    visible_groups(start, saved)
                        .get(tile.group)?
                        .tiles
                        .get(tile.tile)
                        .map(|tile| tile.desktop_id.clone())
                });
                if let Some(desktop_id) = desktop_id {
                    self.launch_from_start(&desktop_id, cx);
                }
            }
            StartMessage::TileMenu { tile, at } => {
                let at = self.start_point_at(at);
                self.open_tile_menu(tile, at, cx);
            }
            StartMessage::TilePressed(tile) => self.edit_start(
                |start| {
                    if start.rearrangement.is_none() {
                        start.selected_tile = Some(tile);
                    }
                    start.region = Region::Tiles;
                },
                cx,
            ),
            StartMessage::TileDragged { tile, at } => self.start_tile_drag(tile, at, cx),
            StartMessage::TileDropped => {
                if self.start.as_ref().is_some_and(|start| start.dragging) {
                    self.start_commit_rearrangement(cx);
                }
            }
            StartMessage::TileReleased => {}
            StartMessage::RenameGroup(group) => {
                self.tile_action(TileAction::RenameGroup(group), cx);
            }
            StartMessage::RenameText(text) => self.edit_start(
                |start| {
                    if let Some((_, name)) = &mut start.rename {
                        *name = text
                            .chars()
                            .filter(|character| !character.is_control())
                            .take(MAX_NAME_LENGTH)
                            .collect();
                    }
                },
                cx,
            ),
        }
    }

    fn start_activate(&mut self, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        match start.region {
            Region::Search | Region::Apps => {
                let apps = self.start_apps(&start.query.clone());
                if let Some(index) = apps
                    .get(self.start.as_ref().map_or(0, |s| s.selected_app))
                    .copied()
                {
                    self.start_launch(index, cx);
                }
            }
            Region::Tabs => {}
            Region::Tiles => {
                if let Some(tile) = self.start.as_ref().and_then(|start| start.selected_tile)
                    && let Some(desktop_id) = self
                        .preferences
                        .tile_groups
                        .get(tile.group)
                        .and_then(|group| group.tiles.get(tile.tile))
                        .map(|tile| tile.desktop_id.clone())
                {
                    self.launch_from_start(&desktop_id, cx);
                }
            }
        }
    }

    pub(crate) fn launch_from_start(&mut self, desktop_id: &str, cx: &mut ShellContext<'_>) {
        let index = self
            .catalog
            .applications()
            .iter()
            .position(|app| app.id == desktop_id);
        if let Some(index) = index {
            self.start_launch(index, cx);
        } else {
            let message = self.strings().no_longer_installed.clone();
            self.edit_start(
                |start| start.launch_error = Some((desktop_id.to_owned(), message)),
                cx,
            );
        }
    }
}
