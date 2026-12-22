//! Keyboard navigation between the search field, the app list and the tiles.
use super::{
    AppRow, RENAME_FIELD, Region, SEARCH_FIELD, app_name, app_rows,
    tiles::{tile_in_direction, tile_name},
};
use crate::{
    app::Shell,
    runtime::{ShellContext, input::KeyEvent},
    ui::{layout, layout::StartTab},
};
use thornyui_widgets::Unhandled;

/// Moves `selected` within a list of `len` items by `delta`, staying inside.
pub(super) fn stepped(selected: usize, len: usize, delta: isize) -> usize {
    selected
        .saturating_add_signed(delta)
        .min(len.saturating_sub(1))
}

impl Shell {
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
        self.start_enter_tiles(cx);
    }

    /// Dispatches a key to Start: navigation to the shell, everything else to the focused
    /// field.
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
        // Inside the search field, the caret takes the keys that move along a line.
        let in_field = start.region == Region::Search;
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
            "pageup" => self.start_page(-1, cx),
            "pagedown" => self.start_page(1, cx),
            "home" | "end" if !in_field => self.start_edge(event.key == "end", cx),
            "left" | "right" if !in_field => {
                // Tiles and tabs run in reading order, so the physical arrows follow it.
                let forward = (event.key == "right") != self.theme.is_rtl();
                if forward {
                    self.start_step_horizontal(StartTab::Pinned, 1, cx);
                } else {
                    self.start_step_horizontal(StartTab::Apps, -1, cx);
                }
            }
            _ => {
                if event.widget.key == thornyui_widgets::Key::ContextMenu {
                    self.start_keyboard_menu(cx);
                    return;
                }
                // Typing from the list or the board goes on in the search field.
                let types = !ctrl
                    && !event.modifiers.alt
                    && !event.modifiers.logo
                    && event
                        .text
                        .as_ref()
                        .is_some_and(|text| text.chars().any(|character| !character.is_control()));
                if types && !in_field {
                    self.edit_start(|start| start.region = Region::Search, cx);
                }
                self.start_field_key(event, cx);
            }
        }
    }

    /// Gives `event` to the focused field and runs what it sends back.
    pub(super) fn start_field_key(&mut self, event: &KeyEvent, cx: &mut ShellContext<'_>) {
        let Some(start) = &mut self.start else {
            return;
        };
        let unhandled = start.host.key(event, cx.text_mut());
        let surface = start.surface;
        if unhandled.is_none() || start.host.needs_paint() {
            cx.mark_dirty(surface);
        }
        if let Some(Unhandled::Key(_) | Unhandled::Text(_)) = unhandled {
            // Nothing had the keyboard: the field lost it, so the next frame gives it back.
            if let Some(start) = &mut self.start {
                start.focus = Some(if start.rename.is_some() {
                    RENAME_FIELD
                } else {
                    SEARCH_FIELD
                });
            }
        }
        self.start_messages(cx);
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
                if start.region == Region::Apps {
                    start.reveal = Some(app_name(start.selected_app));
                }
            },
            cx,
        );
        self.start_enter_tiles(cx);
    }

    fn start_keyboard_menu(&mut self, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        let layout = start.layout();
        match start.region {
            Region::Apps | Region::Search => {
                let apps = self.start_apps(&start.query.clone());
                let selected = start.selected_app;
                let at = start
                    .host
                    .visible_bounds_of(&app_name(selected))
                    .map_or_else(
                        || self.start_panel_point(layout.apps.x + 8, layout.apps.y + 8),
                        |row| self.start_point_at((row.x + 8.0, row.bottom())),
                    );
                if let Some(desktop_id) = apps
                    .get(selected)
                    .and_then(|index| self.catalog.application(*index))
                    .map(|application| application.id.clone())
                {
                    self.open_app_menu(desktop_id, at, cx);
                }
            }
            Region::Tiles => {
                if let Some(tile) = start.selected_tile {
                    let at = start.host.visible_bounds_of(&tile_name(tile)).map_or_else(
                        || self.start_panel_point(layout.tiles.x + 8, layout.tiles.y + 8),
                        |card| self.start_point_at((card.x + 8.0, card.bottom())),
                    );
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
        self.start_reveal_app();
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
        self.start_reveal_app();
    }

    /// Scrolls the selected application into view on the next frame.
    fn start_reveal_app(&mut self) {
        if let Some(start) = &mut self.start {
            start.reveal = Some(app_name(start.selected_app));
        }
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

    fn start_edge(&mut self, end: bool, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        match start.region {
            Region::Search | Region::Apps => {
                let count = self.start_apps(&start.query.clone()).len();
                let target = if end { count.saturating_sub(1) } else { 0 };
                self.edit_start(|start| start.selected_app = target, cx);
                self.start_reveal_app();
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

    /// Page Up and Page Down: a list's worth of applications, or a board's worth of tile rows.
    fn start_page(&mut self, direction: i32, cx: &mut ShellContext<'_>) {
        let Some(start) = &self.start else {
            return;
        };
        let layout = start.layout();
        match start.region {
            Region::Tiles => {
                let rows = (layout.tiles.height / (layout::TILE_UNIT + layout::TILE_GAP)).max(1);
                self.start_pick_tile(
                    |layouts, current, _| {
                        let mut at = current?;
                        for _ in 0..rows {
                            match tile_in_direction(layouts, at, direction > 0) {
                                Some(next) => at = next,
                                None => break,
                            }
                        }
                        Some(at)
                    },
                    cx,
                );
            }
            Region::Search | Region::Apps | Region::Tabs => {
                let row_height = self.theme.app_row_height().max(1);
                let visible = (layout.apps.height / row_height).max(1);
                let count = self.start_apps(&start.query.clone()).len();
                let delta =
                    isize::try_from(visible).unwrap_or(1) * isize::try_from(direction).unwrap_or(0);
                let next = stepped(start.selected_app, count, delta);
                self.edit_start(
                    |start| {
                        start.selected_app = next;
                        start.region = Region::Apps;
                    },
                    cx,
                );
                self.start_reveal_app();
            }
        }
    }
}
