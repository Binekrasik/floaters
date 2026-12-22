//! The tile board: layout, dragging, editing and its menu.
use super::{RENAME_FIELD, Region, SEARCH_FIELD, StartState, TILE_BOARD, widgets};
use crate::{
    app::Shell,
    model::{
        locale::Strings,
        preferences::{MAX_TILE_GROUPS, MAX_TILES_PER_GROUP, Tile, TileGroup, TileSize},
    },
    popup::{MenuAction, MenuEntry, grouped},
    runtime::{ShellContext, input::KeyEvent},
    ui::{icons, layout, layout::StartTab},
};
use std::sync::Arc;
use thornyui::Rect;

pub(crate) const GROUP_GAP: u32 = 16;

/// The name of `tile`'s element.
pub(crate) fn tile_name(tile: TileRef) -> String {
    format!("start-tile-{}-{}", tile.group, tile.tile)
}

/// One tile identity in the current arrangement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TileRef {
    pub(crate) group: usize,
    pub(crate) tile: usize,
}

/// A keyboard or pointer rearrangement in progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rearrangement {
    /// Working copy, committed on Enter or drop and discarded on Escape.
    pub(crate) groups: Vec<TileGroup>,
    pub(crate) tile: TileRef,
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

/// The tile groups the view should draw: the rearrangement's or the saved ones.
pub(crate) fn visible_groups<'a>(start: &'a StartState, saved: &'a [TileGroup]) -> &'a [TileGroup] {
    start
        .rearrangement
        .as_ref()
        .map_or(saved, |arrangement| arrangement.groups.as_slice())
}

/// The groups as Start should show them, with their placements and heights.
pub(crate) struct TileGroupLayout {
    pub(crate) placements: Vec<layout::TilePlacement>,
    /// Top of the group's title, region-local before scrolling.
    pub(crate) title_y: u32,
    /// Top of the group's tile grid, region-local before scrolling.
    pub(crate) content_y: u32,
    /// Group's total height including the bottom gap.
    pub(crate) height: u32,
}

pub(crate) fn tile_group_layouts(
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

pub(crate) fn total_height(layouts: &[TileGroupLayout]) -> u32 {
    layouts.iter().map(|group| group.height).sum()
}

/// The tile's rectangle in the scrollable content of the tile column.
fn tile_content_rect(layouts: &[TileGroupLayout], tile: TileRef) -> Option<Rect> {
    let group = layouts.get(tile.group)?;
    let rect = group.placements.get(tile.tile)?.rect();
    Some(rect.offset(0, i32::try_from(group.content_y).ok()?))
}

/// The tile nearest `current` in the row above or below it, across groups.
pub(super) fn tile_in_direction(
    layouts: &[TileGroupLayout],
    current: TileRef,
    down: bool,
) -> Option<TileRef> {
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

/// A tile moved within its group or to another group, in place.
pub(super) fn move_tile_in(groups: &mut [TileGroup], tile: &mut TileRef, target: TileRef) {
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
pub(super) fn drop_target(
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
                self.edit_start(
                    |start| {
                        start.rename = Some((group, name));
                        start.focus = Some(RENAME_FIELD);
                    },
                    cx,
                );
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

    pub(super) fn mutate_tile_groups(
        &mut self,
        mut groups: Vec<TileGroup>,
        cx: &mut ShellContext<'_>,
        edit: impl FnOnce(&mut Vec<TileGroup>),
    ) {
        edit(&mut groups);
        self.set_tile_groups(groups, cx);
    }

    pub(super) fn open_tile_menu(
        &mut self,
        tile: TileRef,
        at: (u32, u32),
        cx: &mut ShellContext<'_>,
    ) {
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

    pub(super) fn start_commit_rearrangement(&mut self, cx: &mut ShellContext<'_>) {
        let Some(start) = &mut self.start else {
            return;
        };
        let Some(arrangement) = start.rearrangement.take() else {
            return;
        };
        start.dragging = false;
        let surface = start.surface;
        let mut groups = arrangement.groups;
        groups.retain(|group| !group.tiles.is_empty());
        self.set_tile_groups(groups, cx);
        cx.mark_dirty(surface);
    }

    pub(super) fn start_cancel_rearrangement(&mut self, cx: &mut ShellContext<'_>) {
        self.edit_start(
            |start| {
                start.rearrangement = None;
                start.dragging = false;
            },
            cx,
        );
    }

    pub(super) fn rename_key(&mut self, event: &KeyEvent, cx: &mut ShellContext<'_>) {
        let Some((group, name)) = self.start.as_ref().and_then(|start| start.rename.clone()) else {
            return;
        };
        match event.key {
            "escape" => self.edit_start(
                |start| {
                    start.rename = None;
                    start.focus = Some(SEARCH_FIELD);
                },
                cx,
            ),
            "enter" => {
                self.edit_start(
                    |start| {
                        start.rename = None;
                        start.focus = Some(SEARCH_FIELD);
                    },
                    cx,
                );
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
            _ => self.start_field_key(event, cx),
        }
    }

    /// Gives the tile region a selection when focus arrives in it.
    pub(super) fn start_enter_tiles(&mut self, cx: &mut ShellContext<'_>) {
        let needs_selection = self
            .start
            .as_ref()
            .is_some_and(|start| start.region == Region::Tiles && start.selected_tile.is_none());
        if needs_selection {
            self.start_pick_tile(|_, _, flat| flat.first().copied(), cx);
        }
    }

    /// The columns of the tile board as last laid out, or as the layout expects before then.
    fn start_tile_columns(start: &StartState) -> u32 {
        start.host.bounds_of(TILE_BOARD).map_or_else(
            || layout::tile_columns(start.layout().tiles.width),
            |board| widgets::board_columns(board.width),
        )
    }

    /// Selects the tile `pick` chooses, or moves the tile there during a rearrangement.
    pub(super) fn start_pick_tile(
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
        let columns = Self::start_tile_columns(start);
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
        start.reveal = start.selected_tile.map(tile_name);
        cx.mark_dirty(start.surface);
    }

    /// Moves the dragged tile to where the pointer at surface-local `at` would drop it.
    pub(super) fn start_tile_drag(
        &mut self,
        tile: TileRef,
        at: (f32, f32),
        cx: &mut ShellContext<'_>,
    ) {
        let saved = self.preferences.tile_groups.clone();
        let Some(start) = &mut self.start else {
            return;
        };
        if !start.dragging {
            // Only a drag that began on the selected tile, outside a keyboard move, rearranges.
            if start.rearrangement.is_some() {
                return;
            }
            start.dragging = true;
            start.rearrangement = Some(Rearrangement {
                groups: saved,
                tile,
            });
            start.selected_tile = Some(tile);
        }
        let Some(board) = start.host.bounds_of(TILE_BOARD) else {
            return;
        };
        let columns = widgets::board_columns(board.width);
        let title_height = start.group_title_height;
        let rtl = start.metrics.direction.is_rtl();
        let Some(arrangement) = start.rearrangement.as_mut() else {
            return;
        };
        let layouts = tile_group_layouts(&arrangement.groups, columns, title_height);
        // The board draws mirrored in a right-to-left language, so its x runs from the right.
        let local_x = if rtl {
            board.right() - at.0
        } else {
            at.0 - board.x
        };
        let local = (
            layout::whole_pixels(local_x.max(0.0)),
            layout::whole_pixels((at.1 - board.y).max(0.0)),
        );
        if let Some(target) = drop_target(&arrangement.groups, &layouts, local.0, local.1) {
            let mut moving = arrangement.tile;
            move_tile_in(&mut arrangement.groups, &mut moving, target);
            arrangement.tile = moving;
            start.selected_tile = Some(moving);
        }
        cx.mark_dirty(start.surface);
    }
}
