//! Start: search, the alphabetical application list and pinned tiles.
//!
//! Selection, scrolling, tile arrangement and search live in [`StartState`] and are pure
//! operations, so keyboard, pointer and tests share them. The view draws one frame of that state
//! and sends every input back through the shell, which resolves it against current data.
mod view;

use crate::{
    catalog::{Application, Catalog},
    icons,
    layout::{self, PopupSurface, SHADOW_MARGIN, StartLayout, StartMetrics, StartTab},
    locale::Strings,
    popup::{MenuAction, MenuEntry, grouped, popup_layer_spec, rounded_rect_region},
    preferences::{
        MAX_NAME_LENGTH, MAX_TILE_GROUPS, MAX_TILES_PER_GROUP, Tile, TileGroup, TileSize,
    },
    runtime::{
        DisplayId, LayerKeyboard, ShellContext, SurfaceId,
        input::{KeyEvent, PointerButton, PointerEvent},
    },
    service::{LaunchId, Request},
    shell::{Shell, SurfaceRole},
};
use std::sync::Arc;
use thornyui::{
    Bounds, Rect,
    geometry::coordinate,
    theme::{PANEL_RADIUS, Transparency},
};

const MAX_QUERY_CHARS: usize = 128;
pub(super) const APP_ICON: u32 = 24;
pub(super) const TILE_ICON_LARGE: u32 = 48;
pub(super) const TILE_ICON_SMALL: u32 = 32;
const GROUP_GAP: u32 = 16;
/// Pointer travel before a tile press becomes a drag.
const DRAG_THRESHOLD: f32 = 8.0;
const SCROLL_STEP: u32 = 40;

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

/// One tile identity in the current arrangement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TileRef {
    pub(crate) group: usize,
    pub(crate) tile: usize,
}

/// A keyboard or pointer rearrangement in progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Rearrangement {
    /// Working copy, committed on Enter or drop and discarded on Escape.
    pub(super) groups: Vec<TileGroup>,
    pub(super) tile: TileRef,
}

/// A tile rearrangement or edit requested from a menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TileAction {
    Resize(TileRef, TileSize),
    BeginMove(TileRef),
    MoveToGroup(TileRef, usize),
    MoveToNewGroup(TileRef),
    RenameGroup(usize),
    RemoveTile(TileRef),
    /// Waits for an application choice that takes over the tile.
    BeginReplace(TileRef),
}

/// A pointer press on a tile that may become a drag.
#[derive(Clone, Debug, PartialEq)]
struct TilePress {
    tile: TileRef,
    start: (f32, f32),
    dragging: bool,
}

/// Interactive control under the pointer in Start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum StartHit {
    Search,
    SearchClear,
    Tab(StartTab),
    ClearEmptyQuery,
    App { index: usize, selection: usize },
    GroupTitle(usize),
    Tile { id: TileRef, desktop_id: String },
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
    pub(super) apps_scroll: u32,
    pub(super) tiles_scroll: u32,
    /// Error from launching the app with this desktop ID, shown next to it.
    pub(super) launch_error: Option<(String, String)>,
    /// A launch request in flight, guarding against a double launch.
    launching: Option<String>,
    /// General status text, such as IPC failures.
    pub(crate) status: Option<String>,
    pub(super) rearrangement: Option<Rearrangement>,
    /// Group index and text of an inline rename.
    pub(super) rename: Option<(usize, String)>,
    press: Option<TilePress>,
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
    pub(super) hovered: Option<StartHit>,
    pressed: Option<(PointerButton, StartHit)>,
}

/// The tile groups the view should draw: the rearrangement's or the saved ones.
pub(super) fn visible_groups<'a>(start: &'a StartState, saved: &'a [TileGroup]) -> &'a [TileGroup] {
    start
        .rearrangement
        .as_ref()
        .map_or(saved, |arrangement| arrangement.groups.as_slice())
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
        self.query = query;
        self.selected_app = 0;
        self.apps_scroll = 0;
        self.launch_error = None;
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

fn app_row_position(rows: &[AppRow], index: usize, row_height: u32, heading_height: u32) -> u32 {
    rows.iter()
        .take_while(|row| !matches!(row, AppRow::App(candidate) if *candidate == index))
        .map(|row| match row {
            AppRow::Heading(_) => heading_height,
            AppRow::App(_) => row_height,
        })
        .sum()
}

/// The groups as Start should show them, with their placements and heights.
pub(super) struct TileGroupLayout {
    pub(super) placements: Vec<layout::TilePlacement>,
    /// Top of the group's title, region-local before scrolling.
    pub(super) title_y: u32,
    /// Top of the group's tile grid, region-local before scrolling.
    pub(super) content_y: u32,
    /// Group's total height including the bottom gap.
    pub(super) height: u32,
}

pub(super) fn tile_group_layouts(
    groups: &[TileGroup],
    columns: u32,
    title_height: u32,
) -> Vec<TileGroupLayout> {
    let mut y = 0;
    groups
        .iter()
        .map(|group| {
            let sizes: Vec<TileSize> = group.tiles.iter().map(|tile| tile.size).collect();
            let placements = layout::flow_tiles(&sizes, columns);
            let rows = layout::rows_used(&placements);
            let grid = if rows == 0 {
                0
            } else {
                rows * (layout::TILE_UNIT + layout::TILE_GAP) - layout::TILE_GAP
            };
            let title_y = y;
            let content_y = y + title_height;
            let height = title_height + grid + GROUP_GAP;
            y += height;
            TileGroupLayout {
                placements,
                title_y,
                content_y,
                height,
            }
        })
        .collect()
}

fn total_height(layouts: &[TileGroupLayout]) -> u32 {
    layouts.iter().map(|group| group.height).sum()
}

/// The tile's rectangle in the scrollable content of the tile column.
fn tile_content_rect(layouts: &[TileGroupLayout], tile: TileRef) -> Option<Rect> {
    let group = layouts.get(tile.group)?;
    let rect = group.placements.get(tile.tile)?.rect();
    Some(rect.offset(0, i32::try_from(group.content_y).ok()?))
}

/// The tile nearest `current` in the row above or below it, across groups.
fn tile_in_direction(layouts: &[TileGroupLayout], current: TileRef, down: bool) -> Option<TileRef> {
    let from = tile_content_rect(layouts, current)?;
    let center = i64::from(from.x + from.width / 2);
    layouts
        .iter()
        .enumerate()
        .flat_map(|(group, tiles)| {
            (0..tiles.placements.len()).map(move |tile| TileRef { group, tile })
        })
        .filter_map(|candidate| {
            let rect = tile_content_rect(layouts, candidate)?;
            let gap = if down {
                rect.y.checked_sub(from.bottom())?
            } else {
                from.y.checked_sub(rect.bottom())?
            };
            let distance = (i64::from(rect.x + rect.width / 2) - center).abs();
            Some(((gap, distance), candidate))
        })
        .min_by_key(|(score, _)| *score)
        .map(|(_, candidate)| candidate)
}

/// Moves `selected` within a list of `len` items by `delta`, staying inside.
fn stepped(selected: usize, len: usize, delta: isize) -> usize {
    selected
        .saturating_add_signed(delta)
        .min(len.saturating_sub(1))
}

/// A tile moved within its group or to another group, in place.
fn move_tile_in(groups: &mut [TileGroup], tile: &mut TileRef, target: TileRef) {
    // An emptied source group keeps its slot, so group indices stay stable during a drag.
    let Some(source) = groups.get_mut(tile.group) else {
        return;
    };
    if tile.tile >= source.tiles.len() {
        return;
    }
    let moved = source.tiles.remove(tile.tile);
    let Some(destination) = groups.get_mut(target.group) else {
        return;
    };
    let index = target.tile.min(destination.tiles.len());
    destination.tiles.insert(index, moved);
    *tile = TileRef {
        group: target.group,
        tile: index,
    };
}

/// The insertion point for a pointer at region-local `(x, y)`.
fn drop_target(
    groups: &[TileGroup],
    layouts: &[TileGroupLayout],
    x: u32,
    y: u32,
) -> Option<TileRef> {
    let (group_index, group_layout) = layouts
        .iter()
        .enumerate()
        .find(|(_, layout)| y < layout.title_y + layout.height)
        .or_else(|| layouts.iter().enumerate().next_back())?;
    let tiles = groups.get(group_index)?;
    let local_y = y.saturating_sub(group_layout.content_y);
    let mut best = tiles.tiles.len();
    for (tile_index, placement) in group_layout.placements.iter().enumerate() {
        let rect = placement.rect();
        let before_row = local_y < rect.y + rect.height;
        if before_row && (local_y < rect.y || x < rect.x + rect.width / 2) {
            best = tile_index;
            break;
        }
    }
    Some(TileRef {
        group: group_index,
        tile: best,
    })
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
            apps_scroll: 0,
            tiles_scroll: 0,
            launch_error: None,
            launching: None,
            status: self.deferred_error.take(),
            rearrangement: None,
            rename: None,
            press: None,
            replacing: None,
            work_area,
            placement,
            shaped,
            metrics,
            group_title_height: self.theme.group_title_height(),
            hovered: None,
            pressed: None,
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
            start.press = None;
            start.replacing = None;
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
        self.edit_start(|start| start.region = Region::Search, cx);
    }

    pub(crate) fn start_clear_query(&mut self, cx: &mut ShellContext<'_>) {
        self.edit_query(String::clear, cx);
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

    pub(crate) fn start_tab(&mut self, tab: StartTab, cx: &mut ShellContext<'_>) {
        self.edit_start(
            |start| {
                start.tab = tab;
                start.region = match tab {
                    StartTab::Apps => Region::Apps,
                    StartTab::Pinned => Region::Tiles,
                };
            },
            cx,
        );
    }

    /// Adds `desktop_id` as a medium tile in the first group with room, creating one if needed.
    pub(crate) fn pin_to_start(&mut self, desktop_id: String, cx: &mut ShellContext<'_>) {
        let default_group = self.strings().default_group.clone();
        self.edit_preferences(
            move |preferences| {
                let groups = &mut preferences.tile_groups;
                if groups
                    .iter()
                    .any(|group| group.tiles.iter().any(|tile| tile.desktop_id == desktop_id))
                {
                    return;
                }
                let tile = Tile {
                    desktop_id,
                    size: TileSize::Medium,
                };
                if let Some(group) = groups
                    .iter_mut()
                    .find(|group| group.tiles.len() < MAX_TILES_PER_GROUP)
                {
                    group.tiles.push(tile);
                } else if groups.len() < MAX_TILE_GROUPS {
                    groups.push(TileGroup {
                        name: default_group,
                        tiles: vec![tile],
                    });
                }
            },
            cx,
        );
        self.queue_start_icons(cx);
    }

    pub(crate) fn remove_from_start(&mut self, desktop_id: &str, cx: &mut ShellContext<'_>) {
        let desktop_id = desktop_id.to_owned();
        self.edit_preferences(
            move |preferences| {
                for group in &mut preferences.tile_groups {
                    group.tiles.retain(|tile| tile.desktop_id != desktop_id);
                }
                preferences
                    .tile_groups
                    .retain(|group| !group.tiles.is_empty());
            },
            cx,
        );
    }

    /// Runs a Start tile menu action.
    pub(crate) fn tile_action(&mut self, action: TileAction, cx: &mut ShellContext<'_>) {
        let saved = self.preferences.tile_groups.clone();
        let new_group_label = self.strings().new_group.clone();
        let choose_for_tile = self.strings().choose_for_tile.clone();
        match action {
            TileAction::Resize(tile, size) => self.mutate_tile_groups(saved, cx, |groups| {
                if let Some(target) = groups
                    .get_mut(tile.group)
                    .and_then(|g| g.tiles.get_mut(tile.tile))
                {
                    target.size = size;
                }
            }),
            TileAction::BeginMove(tile) => self.edit_start(
                |start| {
                    start.rearrangement = Some(Rearrangement {
                        groups: saved,
                        tile,
                    });
                    start.selected_tile = Some(tile);
                    start.region = Region::Tiles;
                },
                cx,
            ),
            TileAction::MoveToGroup(tile, target) => self.mutate_tile_groups(saved, cx, |groups| {
                let mut moving = tile;
                let end = groups.get(target).map_or(0, |group| group.tiles.len());
                move_tile_in(
                    groups,
                    &mut moving,
                    TileRef {
                        group: target,
                        tile: end,
                    },
                );
                groups.retain(|group| !group.tiles.is_empty());
            }),
            TileAction::MoveToNewGroup(tile) => self.mutate_tile_groups(saved, cx, |groups| {
                if groups.len() >= MAX_TILE_GROUPS {
                    return;
                }
                let moved = groups.get_mut(tile.group).and_then(|group| {
                    (tile.tile < group.tiles.len()).then(|| group.tiles.remove(tile.tile))
                });
                if let Some(moved) = moved {
                    let name = Strings::fill(
                        &new_group_label,
                        &[("number", &(groups.len() + 1).to_string())],
                    );
                    groups.push(TileGroup {
                        name,
                        tiles: vec![moved],
                    });
                    groups.retain(|group| !group.tiles.is_empty());
                }
            }),
            TileAction::BeginReplace(tile) => self.edit_start(
                |start| {
                    start.replacing = Some(tile);
                    start.status = Some(choose_for_tile);
                    start.tab = StartTab::Apps;
                    start.region = Region::Apps;
                },
                cx,
            ),
            TileAction::RenameGroup(group) => {
                let name = saved
                    .get(group)
                    .map_or_else(String::new, |group| group.name.clone());
                self.edit_start(|start| start.rename = Some((group, name)), cx);
            }
            TileAction::RemoveTile(tile) => self.mutate_tile_groups(saved, cx, |groups| {
                if let Some(group) = groups.get_mut(tile.group)
                    && tile.tile < group.tiles.len()
                {
                    group.tiles.remove(tile.tile);
                }
                groups.retain(|group| !group.tiles.is_empty());
            }),
        }
    }

    fn mutate_tile_groups(
        &mut self,
        mut groups: Vec<TileGroup>,
        cx: &mut ShellContext<'_>,
        edit: impl FnOnce(&mut Vec<TileGroup>),
    ) {
        edit(&mut groups);
        self.set_tile_groups(groups, cx);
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

    fn open_tile_menu(&mut self, tile: TileRef, at: (u32, u32), cx: &mut ShellContext<'_>) {
        let Some(display) = self.start.as_ref().map(|start| start.display) else {
            return;
        };
        let Some(entry) = self
            .preferences
            .tile_groups
            .get(tile.group)
            .and_then(|group| group.tiles.get(tile.tile))
            .cloned()
        else {
            return;
        };
        let installed = self.catalog.find(&entry.desktop_id).is_some();
        let strings = Arc::clone(&self.locale.strings);
        let mut open = Vec::new();
        if installed {
            open.push(MenuEntry::action(
                strings.open.clone(),
                icons::LAUNCH,
                MenuAction::Launch(entry.desktop_id.clone()),
            ));
        }
        let sizes = [
            (&strings.tile_small, TileSize::Small),
            (&strings.tile_medium, TileSize::Medium),
            (&strings.tile_wide, TileSize::Wide),
        ]
        .into_iter()
        .filter(|(_, size)| *size != entry.size)
        .map(|(name, size)| {
            MenuEntry::plain(
                name.clone(),
                MenuAction::TileAction(TileAction::Resize(tile, size)),
            )
        })
        .collect();
        let mut arrange = vec![MenuEntry::action(
            strings.move_tile.clone(),
            icons::MOVE,
            MenuAction::TileAction(TileAction::BeginMove(tile)),
        )];
        let names: Vec<String> = self
            .preferences
            .tile_groups
            .iter()
            .map(|group| group.name.clone())
            .collect();
        for (target, name) in names.into_iter().enumerate() {
            if target != tile.group {
                arrange.push(MenuEntry::plain(
                    Strings::fill(&strings.move_to_group, &[("name", &name)]),
                    MenuAction::TileAction(TileAction::MoveToGroup(tile, target)),
                ));
            }
        }
        if self.preferences.tile_groups.len() < MAX_TILE_GROUPS {
            arrange.push(MenuEntry::action(
                strings.move_to_new_group.clone(),
                icons::PLUS,
                MenuAction::TileAction(TileAction::MoveToNewGroup(tile)),
            ));
        }
        arrange.push(MenuEntry::action(
            strings.rename_group.clone(),
            icons::RENAME,
            MenuAction::TileAction(TileAction::RenameGroup(tile.group)),
        ));
        let mut removal = Vec::new();
        if !installed {
            removal.push(MenuEntry::action(
                strings.replace_application.clone(),
                icons::REPLACE,
                MenuAction::TileAction(TileAction::BeginReplace(tile)),
            ));
        }
        removal.push(MenuEntry::action(
            if installed {
                strings.remove_from_start.clone()
            } else {
                strings.remove_missing.clone()
            },
            icons::TRASH,
            MenuAction::TileAction(TileAction::RemoveTile(tile)),
        ));
        let rows = grouped([open, sizes, arrange, removal]);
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

    /// The output-local point of panel-local `(x, y)`.
    fn start_panel_point(&self, x: u32, y: u32) -> (u32, u32) {
        let Some(start) = &self.start else {
            return (x, y);
        };
        let panel = start.placement.panel;
        self.start_point(panel.x.saturating_add(x), panel.y.saturating_add(y))
    }

    /// Scrollable heights of the application list and tile column for the current state.
    pub(super) fn start_content_heights(&self) -> Option<(u32, u32)> {
        let start = self.start.as_ref()?;
        let row_height = self.theme.app_row_height();
        let apps = if start.search_mode() {
            let matches = u32::try_from(self.start_apps(&start.query).len()).unwrap_or(u32::MAX);
            matches.saturating_mul(row_height)
        } else {
            let heading = self.theme.heading_height();
            app_rows(&self.catalog)
                .iter()
                .map(|row| match row {
                    AppRow::Heading(_) => heading,
                    AppRow::App(_) => row_height,
                })
                .sum()
        };
        let columns = layout::tile_columns(start.layout().tiles.width);
        let groups = visible_groups(start, &self.preferences.tile_groups);
        let title_height = start.group_title_height;
        Some((
            apps,
            total_height(&tile_group_layouts(groups, columns, title_height)),
        ))
    }

    /// Keeps both scroll positions inside their content.
    fn clamp_start_scroll(&mut self) {
        let Some((apps, tiles)) = self.start_content_heights() else {
            return;
        };
        if let Some(start) = &mut self.start {
            let layout = start.layout();
            start.apps_scroll = start
                .apps_scroll
                .min(apps.saturating_sub(layout.apps.height));
            start.tiles_scroll = start
                .tiles_scroll
                .min(tiles.saturating_sub(layout.tiles.height));
        }
    }

    fn start_commit_rearrangement(&mut self, cx: &mut ShellContext<'_>) {
        let Some(start) = &mut self.start else {
            return;
        };
        let Some(arrangement) = start.rearrangement.take() else {
            return;
        };
        start.press = None;
        let surface = start.surface;
        let mut groups = arrangement.groups;
        groups.retain(|group| !group.tiles.is_empty());
        self.set_tile_groups(groups, cx);
        cx.mark_dirty(surface);
    }

    fn start_cancel_rearrangement(&mut self, cx: &mut ShellContext<'_>) {
        self.edit_start(
            |start| {
                start.rearrangement = None;
                start.press = None;
            },
            cx,
        );
    }

    /// Dispatches a key to Start. Typing, selection and editing all land here.
    pub(crate) fn start_key(&mut self, event: &KeyEvent, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        if start.rename.is_some() {
            self.rename_key(event, cx);
            return;
        }
        let shift = event.modifiers.shift;
        let ctrl = event.modifiers.control;
        let moving = start.rearrangement.is_some();
        match event.key {
            "escape" => {
                if start.replacing.is_some() {
                    self.edit_start(
                        |start| {
                            start.replacing = None;
                            start.status = None;
                        },
                        cx,
                    );
                } else if moving {
                    self.start_cancel_rearrangement(cx);
                } else if start.search_mode() {
                    self.edit_query(String::clear, cx);
                } else {
                    self.close_start(cx);
                }
            }
            "tab" => self.start_cycle_region(shift, cx),
            "enter" => {
                if moving {
                    self.start_commit_rearrangement(cx);
                } else {
                    self.start_activate(cx);
                }
            }
            "f10" if shift => self.start_keyboard_menu(cx),
            "up" => self.start_step(-1, ctrl, cx),
            "down" => self.start_step(1, ctrl, cx),
            "left" | "right" => {
                // Tiles and tabs run in reading order, so the physical arrows follow it.
                let forward = (event.key == "right") != self.theme.is_rtl();
                if forward {
                    self.start_step_horizontal(StartTab::Pinned, 1, cx);
                } else {
                    self.start_step_horizontal(StartTab::Apps, -1, cx);
                }
            }
            "home" => self.start_edge(false, cx),
            "end" => self.start_edge(true, cx),
            "pageup" => self.start_page(-1, cx),
            "pagedown" => self.start_page(1, cx),
            "backspace" if !start.query.is_empty() => {
                self.edit_query(
                    |query| {
                        query.pop();
                    },
                    cx,
                );
            }
            _ => {
                if ctrl || event.modifiers.alt || event.modifiers.logo {
                    return;
                }
                if let Some(text) = event.text.clone().filter(|text| !text.is_empty()) {
                    let filtered: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !filtered.is_empty() {
                        self.edit_query(move |query| query.push_str(&filtered), cx);
                    }
                }
            }
        }
    }

    fn rename_key(&mut self, event: &KeyEvent, cx: &mut ShellContext<'_>) {
        let Some((group, name)) = self.start.as_ref().and_then(|start| start.rename.clone()) else {
            return;
        };
        match event.key {
            "escape" => self.edit_start(|start| start.rename = None, cx),
            "enter" => {
                self.edit_start(|start| start.rename = None, cx);
                let name = name.trim().to_owned();
                self.edit_preferences(
                    move |preferences| {
                        if let Some(target) = preferences.tile_groups.get_mut(group)
                            && !name.is_empty()
                        {
                            target.name = name;
                        }
                    },
                    cx,
                );
            }
            "backspace" => self.edit_start(
                |start| {
                    if let Some((_, name)) = &mut start.rename {
                        name.pop();
                    }
                },
                cx,
            ),
            _ => {
                if let Some(text) = event.text.clone() {
                    self.edit_start(
                        |start| {
                            if let Some((_, name)) = &mut start.rename
                                && name.chars().count() < MAX_NAME_LENGTH
                            {
                                name.extend(text.chars().filter(|c| !c.is_control()));
                            }
                        },
                        cx,
                    );
                }
            }
        }
    }

    pub(crate) fn start_pointer(&mut self, event: PointerEvent, cx: &mut ShellContext<'_>) {
        match event {
            PointerEvent::Enter { x, y } | PointerEvent::Motion { x, y } => {
                let dragging = self
                    .start
                    .as_ref()
                    .is_some_and(|start| start.press.is_some());
                if dragging {
                    self.start_tile_drag((x, y), cx);
                }
                let hit = self.start_hit(x, y);
                if let Some(start) = &mut self.start
                    && start.hovered != hit
                {
                    start.hovered = hit;
                    cx.mark_dirty(start.surface);
                }
            }
            PointerEvent::Leave => {
                if let Some(start) = &mut self.start
                    && start.hovered.take().is_some()
                {
                    cx.mark_dirty(start.surface);
                }
            }
            PointerEvent::Press { button, x, y } => {
                let hit = self.start_hit(x, y);
                if let Some(start) = &mut self.start {
                    start.pressed = hit.clone().map(|h| (button, h));
                }
                if button == PointerButton::Left
                    && let Some(StartHit::Tile { id, .. }) = hit
                {
                    self.start_tile_press(id, (x, y), cx);
                }
            }
            PointerEvent::Release { button, x, y } => {
                if button == PointerButton::Left && self.start_tile_release(cx) {
                    if let Some(start) = &mut self.start {
                        start.pressed = None;
                    }
                    return;
                }
                let pressed = self.start.as_mut().and_then(|start| start.pressed.take());
                let Some((pressed_button, target)) = pressed else {
                    return;
                };
                if pressed_button != button {
                    return;
                }
                let current = self.start_hit(x, y);
                if current.as_ref() != Some(&target) {
                    return;
                }
                match (button, target) {
                    (PointerButton::Left, StartHit::Search) => self.start_focus_search(cx),
                    (PointerButton::Left, StartHit::SearchClear | StartHit::ClearEmptyQuery) => {
                        self.start_clear_query(cx);
                    }
                    (PointerButton::Left, StartHit::Tab(tab)) => self.start_tab(tab, cx),
                    (PointerButton::Left, StartHit::App { index, selection }) => {
                        self.start_click_app(index, selection, cx);
                    }
                    (PointerButton::Right, StartHit::App { index, .. }) => {
                        let desktop_id = self.catalog.application(index).map(|app| app.id.clone());
                        if let Some(desktop_id) = desktop_id {
                            let at =
                                self.start_point(layout::whole_pixels(x), layout::whole_pixels(y));
                            self.open_app_menu(desktop_id, at, cx);
                        }
                    }
                    (PointerButton::Right, StartHit::GroupTitle(group_index)) => {
                        self.tile_action(TileAction::RenameGroup(group_index), cx);
                    }
                    (PointerButton::Left, StartHit::Tile { desktop_id, .. }) => {
                        self.launch_from_start(&desktop_id, cx);
                    }
                    (PointerButton::Right, StartHit::Tile { id, .. }) => {
                        let at = self.start_point(layout::whole_pixels(x), layout::whole_pixels(y));
                        self.open_tile_menu(id, at, cx);
                    }
                    _ => {}
                }
            }
            PointerEvent::Scroll { x, down, .. } => {
                let direction = if down { 1 } else { -1 };
                self.start_scroll(layout::whole_pixels(x), direction, cx);
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "hit-tests Start regions in visual order"
    )]
    fn start_hit(&self, x: f32, y: f32) -> Option<StartHit> {
        let start = self.start.as_ref()?;
        let panel = start.placement.panel;
        if !Bounds::from(panel).contains(x, y) {
            return None;
        }
        let px = x - coordinate(panel.x);
        let py = y - coordinate(panel.y);
        let layout = start.layout();
        let rtl = self.theme.is_rtl();

        // Search box & clear button
        if Bounds::from(layout.search).contains(px, py) {
            if !start.query.is_empty() {
                let clear_x = if rtl {
                    layout.search.x + 4
                } else {
                    layout.search.x + layout.search.width.saturating_sub(36)
                };
                let clear_rect = Rect::new(clear_x, layout.search.y + 4, 32, 32);
                if Bounds::from(clear_rect).contains(px, py) {
                    return Some(StartHit::SearchClear);
                }
            }
            return Some(StartHit::Search);
        }

        // Tabs
        if let Some((apps_tab, pinned_tab)) = layout.tabs {
            if Bounds::from(apps_tab).contains(px, py) {
                return Some(StartHit::Tab(StartTab::Apps));
            }
            if Bounds::from(pinned_tab).contains(px, py) {
                return Some(StartHit::Tab(StartTab::Pinned));
            }
        }

        // Apps region
        if !layout.apps.is_empty() && Bounds::from(layout.apps).contains(px, py) {
            let matches = self.start_apps(&start.query);
            if start.search_mode() && matches.is_empty() {
                let btn = view::clear_query_button_rect(layout.apps);
                if Bounds::from(btn).contains(px, py) {
                    return Some(StartHit::ClearEmptyQuery);
                }
                return None;
            }
            let (apps_content, _) = self.start_content_heights()?;
            let scroll = start
                .apps_scroll
                .min(apps_content.saturating_sub(layout.apps.height));
            let local_y = py - coordinate(layout.apps.y) + coordinate(scroll);
            let row_height = self.theme.app_row_height();
            let heading_height = self.theme.heading_height();
            if start.search_mode() {
                for (position, &index) in matches.iter().enumerate() {
                    let top = coordinate(u32::try_from(position).unwrap_or(0) * row_height);
                    if local_y >= top && local_y < top + coordinate(row_height) {
                        return Some(StartHit::App {
                            index,
                            selection: position,
                        });
                    }
                }
            } else {
                let mut cur_y = 0u32;
                for row in app_rows(&self.catalog) {
                    let h = match row {
                        AppRow::Heading(_) => heading_height,
                        AppRow::App(_) => row_height,
                    };
                    let top = coordinate(cur_y);
                    cur_y += h;
                    if local_y >= top && local_y < top + coordinate(h) {
                        return match row {
                            AppRow::App(index) => Some(StartHit::App {
                                index,
                                selection: index,
                            }),
                            AppRow::Heading(_) => None,
                        };
                    }
                }
            }
            return None;
        }

        // Tiles region
        if !layout.tiles.is_empty() && Bounds::from(layout.tiles).contains(px, py) {
            let (_, tiles_content) = self.start_content_heights()?;
            let scroll = start
                .tiles_scroll
                .min(tiles_content.saturating_sub(layout.tiles.height));
            let local_x = px - coordinate(layout.tiles.x);
            let local_y = py - coordinate(layout.tiles.y) + coordinate(scroll);
            let groups = visible_groups(start, &self.preferences.tile_groups);
            let columns = layout::tile_columns(layout.tiles.width);
            let group_layouts = tile_group_layouts(groups, columns, start.group_title_height);
            for (group_index, (group, positions)) in groups.iter().zip(&group_layouts).enumerate() {
                let title_rect = Rect::new(
                    0,
                    positions.title_y,
                    layout.tiles.width,
                    start.group_title_height,
                );
                if Bounds::from(title_rect).contains(local_x, local_y) {
                    return Some(StartHit::GroupTitle(group_index));
                }
                let content_y = i32::try_from(positions.content_y).unwrap_or(0);
                for (tile_index, (tile, placement)) in
                    group.tiles.iter().zip(&positions.placements).enumerate()
                {
                    let mut rect = placement.rect().offset(0, content_y);
                    if rtl {
                        rect = rect.mirrored(layout.tiles.width);
                    }
                    if Bounds::from(rect).contains(local_x, local_y) {
                        return Some(StartHit::Tile {
                            id: TileRef {
                                group: group_index,
                                tile: tile_index,
                            },
                            desktop_id: tile.desktop_id.clone(),
                        });
                    }
                }
            }
        }
        None
    }

    fn start_cycle_region(&mut self, backward: bool, cx: &mut ShellContext<'_>) {
        self.edit_start(
            |start| {
                let regions = start.regions();
                let index = regions
                    .iter()
                    .position(|region| *region == start.region)
                    .unwrap_or(0);
                let next = if backward {
                    (index + regions.len() - 1) % regions.len()
                } else {
                    (index + 1) % regions.len()
                };
                start.region = regions[next];
            },
            cx,
        );
        self.start_enter_tiles(cx);
    }

    /// Gives the tile region a selection when focus arrives in it.
    fn start_enter_tiles(&mut self, cx: &mut ShellContext<'_>) {
        let needs_selection = self
            .start
            .as_ref()
            .is_some_and(|start| start.region == Region::Tiles && start.selected_tile.is_none());
        if needs_selection {
            self.start_pick_tile(|_, _, flat| flat.first().copied(), cx);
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

    fn start_keyboard_menu(&mut self, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        let layout = start.layout();
        match start.region {
            Region::Apps | Region::Search => {
                let apps = self.start_apps(&start.query.clone());
                let selected = self.start.as_ref().map_or(0, |s| s.selected_app);
                if let Some(desktop_id) = apps
                    .get(selected)
                    .and_then(|index| self.catalog.application(*index))
                    .map(|application| application.id.clone())
                {
                    let at = self.start_panel_point(layout.apps.x + 8, layout.apps.y + 8);
                    self.open_app_menu(desktop_id, at, cx);
                }
            }
            Region::Tiles => {
                if let Some(tile) = self.start.as_ref().and_then(|start| start.selected_tile) {
                    let at = self.start_panel_point(layout.tiles.x + 8, layout.tiles.y + 8);
                    self.open_tile_menu(tile, at, cx);
                }
            }
            Region::Tabs => {}
        }
    }

    /// Up and Down: step the application or jump between letters with Control, or move a tile.
    fn start_step(&mut self, delta: i32, jump: bool, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        match start.region {
            Region::Search | Region::Apps => {
                if jump {
                    self.start_jump_letter(delta, cx);
                } else {
                    self.start_move_app(delta, cx);
                }
            }
            Region::Tiles => {
                self.start_pick_tile(
                    |layouts, current, _| tile_in_direction(layouts, current?, delta > 0),
                    cx,
                );
            }
            Region::Tabs => {}
        }
    }

    fn start_jump_letter(&mut self, delta: i32, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        if start.search_mode() {
            return;
        }
        let rows = app_rows(&self.catalog);
        let headings: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| matches!(row, AppRow::Heading(_)))
            .map(|(index, _)| index)
            .collect();
        let selected = start.selected_app;
        let selected_row = rows
            .iter()
            .position(|row| matches!(row, AppRow::App(index) if *index == selected))
            .unwrap_or(0);
        let current = headings
            .iter()
            .filter(|row| **row <= selected_row)
            .count()
            .saturating_sub(1);
        let target = current
            .saturating_add_signed(delta as isize)
            .min(headings.len().saturating_sub(1));
        let Some(first_app) = headings.get(target).and_then(|heading| {
            rows.get(*heading + 1).and_then(|row| match row {
                AppRow::App(index) => Some(*index),
                AppRow::Heading(_) => None,
            })
        }) else {
            return;
        };
        self.edit_start(
            |start| {
                start.selected_app = first_app;
                start.region = Region::Apps;
            },
            cx,
        );
        self.scroll_selected_app_into_view(cx);
    }

    fn start_move_app(&mut self, delta: i32, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        let count = self.start_apps(&start.query.clone()).len();
        if count == 0 {
            return;
        }
        let next = stepped(
            start.selected_app,
            count,
            isize::try_from(delta).unwrap_or(0),
        );
        self.edit_start(
            |start| {
                start.selected_app = next;
                start.region = Region::Apps;
            },
            cx,
        );
        self.scroll_selected_app_into_view(cx);
    }

    /// Keeps the selected row inside the visible list.
    fn scroll_selected_app_into_view(&mut self, cx: &mut ShellContext<'_>) {
        let row_height = self.theme.app_row_height();
        let heading = self.theme.heading_height();
        let rows = app_rows(&self.catalog);
        self.edit_start(
            |start| {
                let view = start.layout().apps.height.max(row_height);
                let top = if start.search_mode() {
                    u32::try_from(start.selected_app).unwrap_or(0) * row_height
                } else {
                    app_row_position(&rows, start.selected_app, row_height, heading)
                };
                if top < start.apps_scroll {
                    start.apps_scroll = top;
                } else if top + row_height > start.apps_scroll + view {
                    start.apps_scroll = top + row_height - view;
                }
            },
            cx,
        );
    }

    fn start_step_horizontal(&mut self, tab: StartTab, delta: i32, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        match start.region {
            Region::Tiles => self.start_pick_tile(
                |_, current, flat| {
                    let Some(index) = flat.iter().position(|tile| Some(*tile) == current) else {
                        return flat.first().copied();
                    };
                    flat.get(stepped(
                        index,
                        flat.len(),
                        isize::try_from(delta).unwrap_or(0),
                    ))
                    .copied()
                },
                cx,
            ),
            Region::Tabs => self.edit_start(|start| start.tab = tab, cx),
            Region::Search | Region::Apps => {}
        }
    }

    /// Selects the tile `pick` chooses, or moves the tile there during a rearrangement.
    fn start_pick_tile(
        &mut self,
        pick: impl FnOnce(&[TileGroupLayout], Option<TileRef>, &[TileRef]) -> Option<TileRef>,
        cx: &mut ShellContext<'_>,
    ) {
        let saved = self.preferences.tile_groups.clone();
        let Some(start) = self.start.as_mut() else {
            return;
        };
        let moving = start.rearrangement.is_some();
        let groups = visible_groups(start, &saved).to_vec();
        let flat: Vec<TileRef> = groups
            .iter()
            .enumerate()
            .flat_map(|(group, tiles)| {
                (0..tiles.tiles.len()).map(move |tile| TileRef { group, tile })
            })
            .collect();
        let columns = layout::tile_columns(start.layout().tiles.width);
        let layouts = tile_group_layouts(&groups, columns, start.group_title_height);
        let Some(target) = pick(&layouts, start.selected_tile, &flat) else {
            return;
        };
        if moving {
            if let Some(arrangement) = &mut start.rearrangement {
                let mut moved = arrangement.tile;
                move_tile_in(&mut arrangement.groups, &mut moved, target);
                arrangement.tile = moved;
                start.selected_tile = Some(moved);
            }
        } else {
            start.selected_tile = Some(target);
        }
        let surface = start.surface;
        self.scroll_selected_tile_into_view();
        cx.mark_dirty(surface);
    }

    /// Keeps the selected tile inside the visible column.
    fn scroll_selected_tile_into_view(&mut self) {
        let saved = &self.preferences.tile_groups;
        let Some(start) = self.start.as_mut() else {
            return;
        };
        let Some(tile) = start.selected_tile else {
            return;
        };
        let view = start.layout().tiles;
        let columns = layout::tile_columns(view.width);
        let title_height = start.group_title_height;
        let layouts = tile_group_layouts(visible_groups(start, saved), columns, title_height);
        let Some(rect) = tile_content_rect(&layouts, tile) else {
            return;
        };
        if rect.y < start.tiles_scroll {
            start.tiles_scroll = rect.y;
        } else if rect.bottom() > start.tiles_scroll + view.height {
            start.tiles_scroll = rect.bottom() - view.height;
        }
    }

    fn start_edge(&mut self, end: bool, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        match start.region {
            Region::Search | Region::Apps => {
                let count = self.start_apps(&start.query.clone()).len();
                let target = if end { count.saturating_sub(1) } else { 0 };
                self.edit_start(|start| start.selected_app = target, cx);
                self.scroll_selected_app_into_view(cx);
            }
            Region::Tiles => {
                self.start_pick_tile(
                    |_, _, flat| {
                        if end {
                            flat.last().copied()
                        } else {
                            flat.first().copied()
                        }
                    },
                    cx,
                );
            }
            Region::Tabs => {}
        }
    }

    fn start_page(&mut self, direction: i32, cx: &mut ShellContext<'_>) {
        let row_height = self.theme.app_row_height();
        self.edit_start(
            |start| {
                let layout = start.layout();
                match start.region {
                    Region::Tiles => {
                        let step = layout.tiles.height.max(1);
                        start.tiles_scroll = scroll_by(start.tiles_scroll, step, direction);
                    }
                    Region::Search | Region::Apps | Region::Tabs => {
                        let visible = (layout.apps.height / row_height).max(1);
                        let delta = i32::try_from(visible).unwrap_or(1) * direction;
                        start.selected_app = stepped(
                            start.selected_app,
                            usize::MAX,
                            isize::try_from(delta).unwrap_or(0),
                        );
                    }
                }
            },
            cx,
        );
        if let Some(start) = &self.start
            && matches!(start.region, Region::Search | Region::Apps)
        {
            let count = self.start_apps(&start.query.clone()).len();
            self.edit_start(
                |start| start.selected_app = start.selected_app.min(count.saturating_sub(1)),
                cx,
            );
            self.scroll_selected_app_into_view(cx);
        }
        self.clamp_start_scroll();
    }

    /// Scrolls the column under surface-local `x`, keeping focus on its item.
    fn start_scroll(&mut self, x: u32, delta: i32, cx: &mut ShellContext<'_>) {
        self.edit_start(
            |start| {
                let layout = start.layout();
                let panel_x = x.saturating_sub(start.placement.panel.x);
                if !layout.tiles.is_empty() && panel_x >= layout.tiles.x {
                    start.tiles_scroll = scroll_by(start.tiles_scroll, SCROLL_STEP, delta);
                } else {
                    start.apps_scroll = scroll_by(start.apps_scroll, SCROLL_STEP, delta);
                }
            },
            cx,
        );
        self.clamp_start_scroll();
    }

    fn start_tile_press(&mut self, tile: TileRef, position: (f32, f32), cx: &mut ShellContext<'_>) {
        self.edit_start(
            |start| {
                start.press = Some(TilePress {
                    tile,
                    start: position,
                    dragging: false,
                });
                start.selected_tile = Some(tile);
                start.region = Region::Tiles;
            },
            cx,
        );
    }

    fn start_tile_drag(&mut self, position: (f32, f32), cx: &mut ShellContext<'_>) {
        let saved = self.preferences.tile_groups.clone();
        let Some(start) = &mut self.start else {
            return;
        };
        let Some(press) = start.press.as_mut() else {
            return;
        };
        let moved =
            (position.0 - press.start.0).hypot(position.1 - press.start.1) >= DRAG_THRESHOLD;
        if !press.dragging && moved {
            press.dragging = true;
            start.rearrangement = Some(Rearrangement {
                groups: saved,
                tile: press.tile,
            });
        }
        if !start.press.as_ref().is_some_and(|press| press.dragging) {
            return;
        }
        let layout = start.layout();
        let Some(arrangement) = start.rearrangement.as_mut() else {
            return;
        };
        let columns = layout::tile_columns(layout.tiles.width);
        let layouts = tile_group_layouts(&arrangement.groups, columns, start.group_title_height);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "panel-local pointer positions fit u32"
        )]
        let (x, y) = (position.0.max(0.0) as u32, position.1.max(0.0) as u32);
        let panel = start.placement.panel;
        let (x, y) = (x.saturating_sub(panel.x), y.saturating_sub(panel.y));
        let region_x = x.saturating_sub(layout.tiles.x);
        // The grid draws mirrored in a right-to-left language, so its x is measured from the right.
        let region_x = if start.metrics.direction.is_rtl() {
            layout.tiles.width.saturating_sub(region_x)
        } else {
            region_x
        };
        let region_y = y.saturating_sub(layout.tiles.y) + start.tiles_scroll;
        if let Some(target) = drop_target(&arrangement.groups, &layouts, region_x, region_y) {
            let mut moving = arrangement.tile;
            move_tile_in(&mut arrangement.groups, &mut moving, target);
            arrangement.tile = moving;
            start.selected_tile = Some(moving);
        }
        cx.mark_dirty(start.surface);
    }

    /// Ends a tile press. Returns whether it was a drag, which must not also launch the tile.
    fn start_tile_release(&mut self, cx: &mut ShellContext<'_>) -> bool {
        let Some(start) = &mut self.start else {
            return false;
        };
        let was_drag = start.press.take().is_some_and(|press| press.dragging);
        if was_drag {
            self.start_commit_rearrangement(cx);
        }
        was_drag
    }
}

fn scroll_by(position: u32, step: u32, direction: i32) -> u32 {
    if direction >= 0 {
        position.saturating_add(step)
    } else {
        position.saturating_sub(step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog;

    fn groups() -> Vec<TileGroup> {
        vec![
            TileGroup {
                name: "A".into(),
                tiles: vec![
                    Tile {
                        desktop_id: "one".into(),
                        size: TileSize::Medium,
                    },
                    Tile {
                        desktop_id: "two".into(),
                        size: TileSize::Small,
                    },
                ],
            },
            TileGroup {
                name: "B".into(),
                tiles: vec![Tile {
                    desktop_id: "three".into(),
                    size: TileSize::Small,
                }],
            },
        ]
    }

    #[test]
    fn app_rows_insert_a_heading_for_each_letter() {
        let catalog = catalog::test_catalog(&[
            ("alpha", "alpha", None),
            ("apricot", "Apricot", None),
            ("beta", "Beta", None),
        ]);
        assert_eq!(
            app_rows(&catalog),
            [
                AppRow::Heading('A'),
                AppRow::App(0),
                AppRow::App(1),
                AppRow::Heading('B'),
                AppRow::App(2),
            ]
        );
        let rows = app_rows(&catalog);
        assert_eq!(app_row_position(&rows, 2, 40, 30), 30 + 40 + 40 + 30);
    }

    #[test]
    fn stepping_saturates_at_the_list_boundaries() {
        assert_eq!(stepped(0, 5, -1), 0);
        assert_eq!(stepped(4, 5, 1), 4);
        assert_eq!(stepped(2, 5, 1), 3);
        assert_eq!(stepped(0, 0, 1), 0);
    }

    #[test]
    fn moving_a_tile_within_and_between_groups_keeps_every_tile() {
        let mut arrangement = groups();
        let mut tile = TileRef { group: 0, tile: 0 };
        move_tile_in(&mut arrangement, &mut tile, TileRef { group: 0, tile: 1 });
        assert_eq!(tile, TileRef { group: 0, tile: 1 });
        assert_eq!(arrangement[0].tiles[1].desktop_id, "one");
        move_tile_in(&mut arrangement, &mut tile, TileRef { group: 1, tile: 0 });
        assert_eq!(tile, TileRef { group: 1, tile: 0 });
        assert_eq!(arrangement[1].tiles[0].desktop_id, "one");
        assert_eq!(arrangement[1].tiles[1].desktop_id, "three");
        assert_eq!(arrangement[0].tiles.len() + arrangement[1].tiles.len(), 3);
    }

    #[test]
    fn vertical_tile_navigation_crosses_rows_and_groups_by_position() {
        let groups = vec![
            TileGroup {
                name: "A".into(),
                tiles: vec![
                    Tile {
                        desktop_id: "wide".into(),
                        size: TileSize::Wide,
                    },
                    Tile {
                        desktop_id: "under".into(),
                        size: TileSize::Small,
                    },
                ],
            },
            TileGroup {
                name: "B".into(),
                tiles: vec![Tile {
                    desktop_id: "next".into(),
                    size: TileSize::Medium,
                }],
            },
        ];
        let layouts = tile_group_layouts(&groups, 4, 28);
        let wide = TileRef { group: 0, tile: 0 };
        let under = TileRef { group: 0, tile: 1 };
        let next = TileRef { group: 1, tile: 0 };
        assert_eq!(tile_in_direction(&layouts, wide, true), Some(under));
        assert_eq!(tile_in_direction(&layouts, under, true), Some(next));
        assert_eq!(tile_in_direction(&layouts, next, false), Some(under));
        assert_eq!(tile_in_direction(&layouts, wide, false), None);
        assert_eq!(tile_in_direction(&layouts, next, true), None);
    }

    #[test]
    fn drop_targets_follow_tile_positions_across_groups() {
        let groups = groups();
        let layouts = tile_group_layouts(&groups, 6, 28);
        let first = &layouts[0];
        // Left half of the first tile inserts before it.
        assert_eq!(
            drop_target(&groups, &layouts, 10, first.content_y + 10),
            Some(TileRef { group: 0, tile: 0 })
        );
        // Past every tile in the group's row appends.
        assert_eq!(
            drop_target(&groups, &layouts, 400, first.content_y + 10),
            Some(TileRef { group: 0, tile: 2 })
        );
        let second = &layouts[1];
        assert_eq!(
            drop_target(&groups, &layouts, 10, second.content_y + 10),
            Some(TileRef { group: 1, tile: 0 })
        );
    }
}
