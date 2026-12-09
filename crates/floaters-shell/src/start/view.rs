//! Painting and accessibility tree for the Start panel surface.
use super::{
    APP_ICON, AppRow, Application, Arc, LaunchId, Region, Shell, StartHit, StartState, StartTab,
    TILE_ICON_LARGE, TILE_ICON_SMALL, TileRef, TileSize, app_rows, layout, rounded_rect_region,
    tile_group_layouts, visible_groups,
};
use crate::{
    a11y::{self, A11yTarget, TreeBuilder},
    glass,
    runtime::{InputRegionUpdate, PaintOutput},
    surface_protocols::BlurRequest,
};
use accesskit::{Action, NodeId, Role};
use thornyui::{
    Bounds, FontWeight, Glyphs, Image, Quad, Rect, Scene, TextSystem, Theme,
    controls::{
        ControlState, Levels, Tone, app_icon, button_surface, flat_control, focus_ring, heading,
        highlight, label, search_field,
    },
    geometry::coordinate,
    text::single_line,
    theme::{
        CONTROL_RADIUS, LINE_HEIGHT, PANEL_RADIUS, TEXT_CAPTION, TEXT_CONTROL, TEXT_GROUP,
        Transparency,
    },
};

/// Corner radius of a Start tile.
const TILE_RADIUS: f32 = 8.0;

/// Panel-local rectangle of the "Clear search" button shown when no results match.
pub(super) fn clear_query_button_rect(apps_rect: Rect) -> Rect {
    let width = 128u32.min(apps_rect.width);
    let height = 32u32;
    let x = apps_rect.x + apps_rect.width.saturating_sub(width) / 2;
    let y = apps_rect.y + apps_rect.height / 2 + 12;
    Rect::new(x, y, width, height)
}

impl Shell {
    #[expect(clippy::too_many_lines, reason = "one frame of Start, top to bottom")]
    pub(crate) fn paint_start(
        &self,
        session: LaunchId,
        logical_size: (u32, u32),
        scale: f32,
        scene: &mut Scene,
        text: &mut TextSystem,
        _glyphs: &mut Glyphs,
    ) -> PaintOutput {
        let Some(start) = self.start.as_ref().filter(|start| start.id == session) else {
            return PaintOutput::default();
        };
        let layout = start.layout();
        let theme = self.surface_theme_for_display(start.display, "floaters-launcher");
        let radius = if start.shaped { PANEL_RADIUS } else { 0 };
        let panel = start.placement.panel;
        let rtl = theme.is_rtl();
        let blur = if theme.transparency == Transparency::Opaque {
            BlurRequest::Off
        } else {
            self.popup_blur(panel, radius, start.shaped)
        };

        if start.shaped {
            glass::shadow(scene, panel, radius);
        }
        glass::panel(scene, panel, &theme, theme.panel_fill, radius);

        let mut tree = TreeBuilder::new(self.strings().a11y_start.clone(), logical_size);
        let dialog_id = tree.alloc();
        tree.add_root_child(dialog_id);
        let mut dialog_children = Vec::new();

        // Search box
        let search_rect = offset_rect(panel, layout.search);
        let search_focused = start.region == Region::Search;
        search_field(
            scene,
            text,
            &theme,
            search_rect,
            &start.query,
            &self.strings().search_placeholder,
            search_focused,
        );
        let search_id = tree.alloc();
        let mut search_node = a11y::node(
            Role::SearchInput,
            self.strings().search_placeholder.clone(),
            search_rect,
        );
        search_node.set_placeholder(self.strings().search_placeholder.clone());
        search_node.set_value(start.query.clone());
        a11y::clickable(&mut search_node);
        tree.push(search_id, search_node);
        tree.bind_target(search_id, A11yTarget::StartSearch);
        if search_focused {
            tree.set_focus(search_id);
        }
        dialog_children.push(search_id);

        if !start.query.is_empty() {
            let clear_x = if rtl {
                search_rect.x + 4
            } else {
                search_rect.x + search_rect.width.saturating_sub(36)
            };
            let clear_rect = Rect::new(clear_x, search_rect.y + 4, 32, 32);
            let clear_state = ControlState {
                hovered: start.hovered == Some(StartHit::SearchClear),
                selected: false,
                focused: false,
            };
            flat_control(scene, clear_rect, &theme, clear_state);
            paint_centered_label(
                scene,
                text,
                &theme,
                clear_rect,
                "×",
                TEXT_GROUP,
                theme.text_primary,
            );
            let clear_id = tree.alloc();
            let mut clear_node = a11y::node(
                Role::Button,
                self.strings().clear_search.clone(),
                clear_rect,
            );
            a11y::clickable(&mut clear_node);
            tree.push(clear_id, clear_node);
            tree.bind_target(clear_id, A11yTarget::StartClearQuery);
            dialog_children.push(clear_id);
        }

        // Narrow-mode tabs
        if let Some((apps_tab, pinned_tab)) = layout.tabs {
            for (rect, name, tab) in [
                (
                    offset_rect(panel, apps_tab),
                    self.strings().tab_apps.clone(),
                    StartTab::Apps,
                ),
                (
                    offset_rect(panel, pinned_tab),
                    self.strings().tab_pinned.clone(),
                    StartTab::Pinned,
                ),
            ] {
                let active = start.tab == tab;
                let focused = active && start.region == Region::Tabs;
                let state = ControlState {
                    hovered: start.hovered == Some(StartHit::Tab(tab)),
                    selected: active,
                    focused,
                };
                flat_control(scene, rect, &theme, state);
                paint_centered_label(
                    scene,
                    text,
                    &theme,
                    rect,
                    &name,
                    TEXT_CONTROL,
                    theme.text_primary,
                );
                if focused {
                    focus_ring(scene, rect, &theme);
                }
                let tab_id = tree.alloc();
                let mut tab_node = a11y::node(Role::Tab, name, rect);
                tab_node.set_selected(active);
                a11y::clickable(&mut tab_node);
                tree.push(tab_id, tab_node);
                tree.bind_target(tab_id, A11yTarget::StartTab(tab));
                if focused {
                    tree.set_focus(tab_id);
                }
                dialog_children.push(tab_id);
            }
        }

        // Apps region
        let mut error_shown = false;
        if !layout.apps.is_empty() {
            let apps_rect = offset_rect(panel, layout.apps);
            let (id, shown) =
                self.paint_start_apps(start, &theme, apps_rect, scale, scene, text, &mut tree);
            error_shown |= shown;
            dialog_children.push(id);
        }

        // Tiles region
        if !layout.tiles.is_empty() {
            let tiles_rect = offset_rect(panel, layout.tiles);
            let (id, shown) = self.paint_start_tiles(
                start, &theme, tiles_rect, scale, rtl, scene, text, &mut tree,
            );
            error_shown |= shown;
            dialog_children.push(id);
        }

        // Status banner
        let launch_notice = (!error_shown)
            .then(|| {
                start
                    .launch_error
                    .as_ref()
                    .map(|(_, message)| message.clone())
            })
            .flatten();
        if let Some(status) = start.status.clone().or(launch_notice) {
            let height = theme.notice_height().max(24);
            let rect = Rect::new(
                panel.x + layout.search.x,
                panel.y + panel.height.saturating_sub(height + 4),
                layout.search.width,
                height,
            );
            scene.fill(rect, theme.menu_fill);
            label(
                scene,
                text,
                &theme,
                Bounds::from(rect).inset(8.0, 0.0),
                &status,
                TEXT_CAPTION,
                theme.text_primary,
            );
            let status_id = tree.alloc();
            let mut status_node = a11y::node(Role::Status, status, rect);
            a11y::set_live_polite(&mut status_node);
            tree.push(status_id, status_node);
            dialog_children.push(status_id);
        }

        let mut dialog_node = a11y::node(Role::Dialog, self.strings().a11y_start.clone(), panel);
        dialog_node.set_children(dialog_children);
        tree.push(dialog_id, dialog_node);

        PaintOutput {
            blur: Some(blur),
            reduced_motion: self.preferences.reduced_motion,
            input_region: InputRegionUpdate::Set(Some(rounded_rect_region(panel, radius))),
            a11y: Some(tree.finish()),
            ..PaintOutput::default()
        }
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "paints the Start application list and builds its AT-SPI list nodes"
    )]
    fn paint_start_apps(
        &self,
        start: &StartState,
        theme: &Theme,
        apps_rect: Rect,
        scale: f32,
        scene: &mut Scene,
        text: &mut TextSystem,
        tree: &mut TreeBuilder,
    ) -> (NodeId, bool) {
        let list_id = tree.alloc();
        let mut children = Vec::new();
        let mut error_shown = false;

        scene.push_clip(apps_rect);

        let matches = self.start_apps(&start.query);
        let empty_results = start.search_mode() && matches.is_empty();
        let catalog_loading = self.catalog.applications().is_empty();

        if empty_results {
            let msg_rect = Rect::new(
                apps_rect.x,
                apps_rect.y + apps_rect.height / 2 - 28,
                apps_rect.width,
                28,
            );
            paint_centered_label(
                scene,
                text,
                theme,
                msg_rect,
                &self.strings().no_matches,
                TEXT_GROUP,
                theme.text_primary,
            );
            let btn_rect = offset_rect(
                start.placement.panel,
                clear_query_button_rect(start.layout().apps),
            );
            let hovered = start.hovered == Some(StartHit::ClearEmptyQuery);
            button_surface(
                scene,
                btn_rect,
                theme,
                Tone::Neutral,
                coordinate(CONTROL_RADIUS),
                Levels {
                    hover: if hovered { 1.0 } else { 0.0 },
                    press: 0.0,
                },
                true,
            );
            paint_centered_label(
                scene,
                text,
                theme,
                btn_rect,
                &self.strings().clear_search,
                TEXT_CONTROL,
                theme.text_primary,
            );
            let btn_id = tree.alloc();
            let mut btn = a11y::node(Role::Button, self.strings().clear_search.clone(), btn_rect);
            a11y::clickable(&mut btn);
            tree.push(btn_id, btn);
            tree.bind_target(btn_id, A11yTarget::StartClearQuery);
            children.push(btn_id);
        } else if catalog_loading {
            paint_centered_label(
                scene,
                text,
                theme,
                apps_rect,
                &self.strings().loading_apps,
                TEXT_CONTROL,
                theme.text_secondary,
            );
        } else {
            let row_height = theme.app_row_height();
            let heading_height = theme.heading_height();
            let (apps_content, _) = self.start_content_heights().unwrap_or((0, 0));
            let scroll = start
                .apps_scroll
                .min(apps_content.saturating_sub(apps_rect.height));
            let visible_top = scroll;
            let visible_bottom = scroll + apps_rect.height;
            let region_focused = start.region == Region::Apps;

            if start.search_mode() {
                for (position, &index) in matches.iter().enumerate() {
                    let top = u32::try_from(position).unwrap_or(0) * row_height;
                    if top + row_height < visible_top || top >= visible_bottom {
                        continue;
                    }
                    let Some(application) = self.catalog.application(index) else {
                        continue;
                    };
                    let row_bounds = scrolled_bounds(apps_rect, top, row_height, scroll);
                    let (id, has_error) = self.paint_app_row(
                        start,
                        theme,
                        row_bounds,
                        index,
                        position,
                        application,
                        region_focused,
                        scale,
                        scene,
                        text,
                        tree,
                    );
                    error_shown |= has_error;
                    children.push(id);
                }
            } else {
                let mut cur_y = 0u32;
                for row in app_rows(&self.catalog) {
                    let h = match row {
                        AppRow::Heading(_) => heading_height,
                        AppRow::App(_) => row_height,
                    };
                    let top = cur_y;
                    cur_y += h;
                    if top + h < visible_top || top >= visible_bottom {
                        continue;
                    }
                    let row_bounds = scrolled_bounds(apps_rect, top, h, scroll);
                    match row {
                        AppRow::Heading(letter) => {
                            let s = letter.to_string();
                            heading(
                                scene,
                                text,
                                theme,
                                row_bounds.inset(8.0, 0.0),
                                &s,
                                TEXT_GROUP,
                            );
                            let h_id = tree.alloc();
                            let mut node = a11y::node(Role::Heading, s, bounds_to_rect(row_bounds));
                            node.set_level(2);
                            tree.push(h_id, node);
                            children.push(h_id);
                        }
                        AppRow::App(index) => {
                            if let Some(application) = self.catalog.application(index) {
                                let (id, has_error) = self.paint_app_row(
                                    start,
                                    theme,
                                    row_bounds,
                                    index,
                                    index,
                                    application,
                                    region_focused,
                                    scale,
                                    scene,
                                    text,
                                    tree,
                                );
                                error_shown |= has_error;
                                children.push(id);
                            }
                        }
                    }
                }
            }
        }

        scene.pop_clip();

        let mut list_node = a11y::node(
            Role::List,
            self.strings().a11y_applications.clone(),
            apps_rect,
        );
        list_node.set_children(children);
        tree.push(list_id, list_node);
        (list_id, error_shown)
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "one application row of already-resolved inputs"
    )]
    fn paint_app_row(
        &self,
        start: &StartState,
        theme: &Theme,
        bounds: Bounds,
        index: usize,
        selection: usize,
        application: &Application,
        region_focused: bool,
        scale: f32,
        scene: &mut Scene,
        text: &mut TextSystem,
        tree: &mut TreeBuilder,
    ) -> (NodeId, bool) {
        let selected = selection == start.selected_app;
        let hovered = start.hovered == Some(StartHit::App { index, selection });
        let focused = selected && region_focused;
        flat_control(
            scene,
            bounds,
            theme,
            ControlState {
                hovered,
                selected,
                focused,
            },
        );

        let icon_name = application
            .icon
            .as_deref()
            .unwrap_or(application.id.as_str());
        let icon = self.app_icon(icon_name, APP_ICON, scale);
        let inset = 8.0_f32;
        let gap = 8.0_f32;
        let icon_s = coordinate(APP_ICON);
        let (icon_bounds, text_bounds) = if theme.is_rtl() {
            (
                Bounds::new(
                    bounds.right() - inset - icon_s,
                    bounds.y,
                    icon_s,
                    bounds.height,
                ),
                Bounds::new(
                    bounds.x + inset,
                    bounds.y,
                    (bounds.width - inset * 2.0 - icon_s - gap).max(0.0),
                    bounds.height,
                ),
            )
        } else {
            (
                Bounds::new(bounds.x + inset, bounds.y, icon_s, bounds.height),
                Bounds::new(
                    bounds.x + inset + icon_s + gap,
                    bounds.y,
                    (bounds.width - inset * 2.0 - icon_s - gap).max(0.0),
                    bounds.height,
                ),
            )
        };
        app_icon(scene, &icon, icon_bounds, APP_ICON);

        let name = single_line(&application.name);
        let error = start
            .launch_error
            .as_ref()
            .filter(|(desktop_id, _)| *desktop_id == application.id)
            .map(|(_, message)| message.as_str());
        if let Some(message) = error {
            let err_w = text
                .measure(message, theme.text(TEXT_CAPTION), FontWeight::NORMAL)
                .ceil()
                .min(text_bounds.width * 0.5);
            let name_w = (text_bounds.width - err_w - gap).max(0.0);
            let (name_b, err_b) = if theme.is_rtl() {
                (
                    Bounds::new(
                        text_bounds.x + err_w + gap,
                        text_bounds.y,
                        name_w,
                        text_bounds.height,
                    ),
                    Bounds::new(text_bounds.x, text_bounds.y, err_w, text_bounds.height),
                )
            } else {
                (
                    Bounds::new(text_bounds.x, text_bounds.y, name_w, text_bounds.height),
                    Bounds::new(
                        text_bounds.right() - err_w,
                        text_bounds.y,
                        err_w,
                        text_bounds.height,
                    ),
                )
            };
            label(
                scene,
                text,
                theme,
                name_b,
                &name,
                TEXT_CONTROL,
                theme.text_primary,
            );
            label(
                scene,
                text,
                theme,
                err_b,
                message,
                TEXT_CAPTION,
                theme.text_secondary,
            );
        } else {
            label(
                scene,
                text,
                theme,
                text_bounds,
                &name,
                TEXT_CONTROL,
                theme.text_primary,
            );
        }
        if focused {
            focus_ring(scene, bounds, theme);
        }

        let item_id = tree.alloc();
        let mut node = a11y::node(Role::ListItem, name, bounds_to_rect(bounds));
        node.set_selected(selected);
        a11y::clickable(&mut node);
        node.add_action(Action::ShowContextMenu);
        tree.push(item_id, node);
        tree.bind_target(item_id, A11yTarget::StartApp { index, selection });
        if selected && (region_focused || start.region == Region::Search) {
            tree.set_focus(item_id);
        }
        (item_id, error.is_some())
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "paints the Start tile groups and builds their AT-SPI nodes"
    )]
    fn paint_start_tiles(
        &self,
        start: &StartState,
        theme: &Theme,
        tiles_rect: Rect,
        scale: f32,
        rtl: bool,
        scene: &mut Scene,
        text: &mut TextSystem,
        tree: &mut TreeBuilder,
    ) -> (NodeId, bool) {
        let group_node_id = tree.alloc();
        let mut children = Vec::new();
        let mut error_shown = false;

        scene.push_clip(tiles_rect);

        let groups = visible_groups(start, &self.preferences.tile_groups);
        let empty_pins = groups.iter().all(|group| group.tiles.is_empty());
        if empty_pins {
            let mid = tiles_rect.y + tiles_rect.height / 2;
            paint_centered_label(
                scene,
                text,
                theme,
                Rect::new(
                    tiles_rect.x + 16,
                    mid.saturating_sub(28),
                    tiles_rect.width.saturating_sub(32),
                    28,
                ),
                &self.strings().no_pins,
                TEXT_GROUP,
                theme.text_primary,
            );
            paint_centered_label(
                scene,
                text,
                theme,
                Rect::new(
                    tiles_rect.x + 16,
                    mid + 4,
                    tiles_rect.width.saturating_sub(32),
                    24,
                ),
                &self.strings().pin_hint,
                TEXT_CONTROL,
                theme.text_secondary,
            );
        } else {
            let (_, tiles_content) = self.start_content_heights().unwrap_or((0, 0));
            let scroll = start
                .tiles_scroll
                .min(tiles_content.saturating_sub(tiles_rect.height));
            let columns = layout::tile_columns(tiles_rect.width);
            let group_layouts = tile_group_layouts(groups, columns, start.group_title_height);
            let region_focused = start.region == Region::Tiles;
            let moving = start.rearrangement.is_some();

            for (group_index, (group, positions)) in groups.iter().zip(&group_layouts).enumerate() {
                let title_bounds = scrolled_bounds(
                    tiles_rect,
                    positions.title_y,
                    start.group_title_height,
                    scroll,
                );
                let editing = start.rename.as_ref().filter(|(idx, _)| *idx == group_index);
                let title_text =
                    editing.map_or_else(|| single_line(&group.name), |(_, name)| name.clone());
                flat_control(
                    scene,
                    title_bounds,
                    theme,
                    ControlState {
                        hovered: start.hovered == Some(StartHit::GroupTitle(group_index)),
                        selected: false,
                        focused: editing.is_some(),
                    },
                );
                heading(
                    scene,
                    text,
                    theme,
                    title_bounds.inset(4.0, 0.0),
                    &title_text,
                    TEXT_GROUP,
                );
                let title_id = tree.alloc();
                let mut h_node =
                    a11y::node(Role::Heading, title_text, bounds_to_rect(title_bounds));
                h_node.set_level(2);
                tree.push(title_id, h_node);
                children.push(title_id);

                let content_y = i32::try_from(positions.content_y).unwrap_or(0);
                for (tile_index, (tile, placement)) in
                    group.tiles.iter().zip(&positions.placements).enumerate()
                {
                    let mut rect = placement.rect().offset(0, content_y);
                    if rtl {
                        rect = rect.mirrored(tiles_rect.width);
                    }
                    let card_bounds = Bounds::new(
                        coordinate(tiles_rect.x + rect.x),
                        coordinate(tiles_rect.y + rect.y) - coordinate(scroll),
                        coordinate(rect.width),
                        coordinate(rect.height),
                    );
                    let id = TileRef {
                        group: group_index,
                        tile: tile_index,
                    };
                    let application = self.catalog.find(&tile.desktop_id);
                    let icon_name = application
                        .and_then(|app| app.icon.as_deref())
                        .unwrap_or(tile.desktop_id.as_str());
                    let icon: Arc<Image> = self.app_icon(icon_name, TILE_ICON_LARGE, scale);
                    let small = tile.size == TileSize::Small || rect.width == layout::TILE_UNIT;
                    let missing = application.is_none() && !self.catalog.applications().is_empty();
                    let selected = start.selected_tile == Some(id);
                    let hovered = matches!(
                        &start.hovered,
                        Some(StartHit::Tile { id: hit_id, .. }) if *hit_id == id
                    );
                    let focused = selected && region_focused;
                    let name = single_line(
                        application.map_or(tile.desktop_id.as_str(), |app| app.name.as_str()),
                    );
                    let error = start
                        .launch_error
                        .as_ref()
                        .filter(|(desktop_id, _)| *desktop_id == tile.desktop_id)
                        .map(|(_, message)| message.as_str());
                    if error.is_some() && !small {
                        error_shown = true;
                    }

                    let fill = if selected && moving {
                        theme.selected
                    } else {
                        theme.tile_fill
                    };
                    scene.quad(
                        Quad::filled(card_bounds, fill)
                            .border(1.0, theme.control_border)
                            .rounded(TILE_RADIUS),
                    );
                    if hovered || focused {
                        highlight(
                            scene,
                            card_bounds,
                            theme,
                            TILE_RADIUS,
                            Levels {
                                hover: 1.0,
                                press: 0.0,
                            },
                        );
                    }

                    let icon_size = if small {
                        TILE_ICON_SMALL
                    } else {
                        TILE_ICON_LARGE
                    };
                    let label_room = theme.line_height(TEXT_CONTROL) + 4;
                    let icon_y = if small {
                        (rect.height.saturating_sub(icon_size)) / 2
                    } else {
                        (rect.height.saturating_sub(icon_size + label_room)) / 2
                    };
                    let icon_bounds = Bounds::new(
                        card_bounds.x,
                        card_bounds.y + coordinate(icon_y),
                        card_bounds.width,
                        coordinate(icon_size),
                    );
                    app_icon(scene, &icon, icon_bounds, icon_size);

                    if !small {
                        let lh = coordinate(theme.line_height(TEXT_CONTROL));
                        let label_bounds = Bounds::new(
                            card_bounds.x + 8.0,
                            card_bounds.bottom() - lh - 4.0,
                            (card_bounds.width - 16.0).max(0.0),
                            lh,
                        );
                        label(
                            scene,
                            text,
                            theme,
                            label_bounds,
                            &name,
                            TEXT_CONTROL,
                            theme.text_primary,
                        );
                    }

                    let notice =
                        error.or_else(|| missing.then_some(self.strings().missing.as_str()));
                    if let Some(notice) = notice.filter(|_| !small || missing) {
                        let nh = coordinate(theme.notice_height().min(rect.height));
                        let notice_bounds = Bounds::new(
                            card_bounds.x + 4.0,
                            card_bounds.y + 4.0,
                            (card_bounds.width - 8.0).max(0.0),
                            nh,
                        );
                        paint_centered_label(
                            scene,
                            text,
                            theme,
                            bounds_to_rect(notice_bounds),
                            notice,
                            TEXT_CAPTION,
                            theme.text_secondary,
                        );
                    }

                    let tile_node_id = tree.alloc();
                    let mut tile_node = a11y::node(Role::Button, name, bounds_to_rect(card_bounds));
                    tile_node.set_selected(selected);
                    if missing {
                        tile_node.set_description(self.strings().missing.clone());
                    }
                    a11y::clickable(&mut tile_node);
                    tile_node.add_action(Action::ShowContextMenu);
                    tree.push(tile_node_id, tile_node);
                    tree.bind_target(
                        tile_node_id,
                        A11yTarget::StartTile {
                            tile: id,
                            desktop_id: tile.desktop_id.clone(),
                        },
                    );
                    if focused {
                        tree.set_focus(tile_node_id);
                    }
                    children.push(tile_node_id);
                }
            }
        }

        scene.pop_clip();

        let mut group_node = a11y::node(Role::Group, self.strings().a11y_tiles.clone(), tiles_rect);
        group_node.set_children(children);
        tree.push(group_node_id, group_node);
        (group_node_id, error_shown)
    }
}

fn offset_rect(panel: Rect, rect: Rect) -> Rect {
    Rect::new(panel.x + rect.x, panel.y + rect.y, rect.width, rect.height)
}

fn scrolled_bounds(region: Rect, y: u32, height: u32, scroll: u32) -> Bounds {
    Bounds::new(
        coordinate(region.x),
        coordinate(region.y) + coordinate(y) - coordinate(scroll),
        coordinate(region.width),
        coordinate(height),
    )
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "accessibility bounds are small non-negative coordinates"
)]
fn bounds_to_rect(bounds: Bounds) -> Rect {
    Rect::new(
        bounds.x.max(0.0).round() as u32,
        bounds.y.max(0.0).round() as u32,
        bounds.width.max(0.0).round() as u32,
        bounds.height.max(0.0).round() as u32,
    )
}

fn paint_centered_label(
    scene: &mut Scene,
    text: &mut TextSystem,
    theme: &Theme,
    rect: Rect,
    content: &str,
    size: f32,
    color: thornyui::Rgba,
) {
    if content.is_empty() {
        return;
    }
    let scaled = theme.text(size);
    let shaped = text.shape(content, scaled, FontWeight::NORMAL, scene.scale());
    let bounds = Bounds::from(rect);
    let x = bounds.x + (bounds.width - shaped.width()) / 2.0;
    let y = bounds.y + (bounds.height - scaled * LINE_HEIGHT) / 2.0;
    scene.push_clip(bounds);
    scene.text(&shaped, x, y, color);
    scene.pop_clip();
}
