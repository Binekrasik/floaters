//! The Start panel surface.
//!
//! Draws one frame of [`StartState`] and sends every input back through the
//! shell, which resolves it against current data.
use super::*;

/// The Start panel window.
pub(crate) struct StartView {
    shell: Entity<Shell>,
    /// Which Start session this surface draws, so a closing one keeps its contents.
    session: LaunchId,
    focus: FocusHandle,
    effects: Option<SurfaceEffects>,
    shadows: Shadows,
    input_region_for: Option<Rect>,
    _shell_changes: Subscription,
    _activation: Subscription,
}

impl EffectsOwner for StartView {
    fn surface_effects(&self) -> Option<&SurfaceEffects> {
        self.effects.as_ref()
    }
}

impl StartView {
    pub(crate) fn new(
        shell: Entity<Shell>,
        session: LaunchId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let shell_changes = cx.observe(&shell, |this, shell, cx| {
            if shell
                .read(cx)
                .start
                .as_ref()
                .is_some_and(|start| start.id == this.session)
            {
                cx.notify();
            }
        });
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            let shell = this.shell.read(cx);
            let current = shell
                .start
                .as_ref()
                .is_some_and(|start| start.id == this.session);
            let keep_open = !shell.menus.is_empty();
            if current && !window.is_window_active() && !keep_open {
                this.shell.update(cx, Shell::close_start);
            }
        });
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        window.set_window_title(&shell.read(cx).strings().a11y_start);
        let effects = surface_protocols::effects_for_window(window, cx);
        Self {
            shell,
            session,
            focus,
            effects,
            shadows: Shadows::default(),
            input_region_for: None,
            _shell_changes: shell_changes,
            _activation: activation,
        }
    }
}

/// What one frame of Start needs, copied out of the shell.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about one frame"
)]
struct StartModel {
    theme: Theme,
    layout: StartLayout,
    surface_panel: Rect,
    radius: u32,
    query: String,
    region: Region,
    tab: StartTab,
    apps: Vec<AppRowModel>,
    apps_scroll: u32,
    tiles: Vec<TileGroupModel>,
    tiles_scroll: u32,
    status: Option<String>,
    empty_results: bool,
    catalog_loading: bool,
    empty_pins: bool,
    rename: Option<(usize, String)>,
    moving: bool,
    strings: Arc<Strings>,
    group_title_height: u32,
    /// Whether tile groups draw right to left, mirrored within the column.
    rtl: bool,
}

struct AppRowModel {
    /// Region-local top, before scrolling.
    y: u32,
    height: u32,
    kind: AppRowKind,
}

enum AppRowKind {
    Heading(char),
    App {
        /// Catalog index.
        index: usize,
        /// Index in the list the selection moves through.
        selection: usize,
        name: SharedString,
        selected: bool,
        icon: Arc<RenderImage>,
        error: Option<SharedString>,
    },
}

struct TileGroupModel {
    index: usize,
    name: SharedString,
    title_y: u32,
    tiles: Vec<TileModel>,
}

struct TileModel {
    id: TileRef,
    rect: Rect,
    name: SharedString,
    icon: Arc<RenderImage>,
    small: bool,
    missing: bool,
    selected: bool,
    desktop_id: String,
    /// The last launch's failure for this tile.
    error: Option<SharedString>,
}

impl StartView {
    #[expect(
        clippy::too_many_lines,
        reason = "one frame of Start, resolved in one pass"
    )]
    fn start_model(&self, scale: f32, cx: &mut Context<'_, Self>) -> Option<StartModel> {
        let shell = self.shell.read(cx);
        let start = shell
            .start
            .as_ref()
            .filter(|start| start.id == self.session)?;
        let layout = start.layout();
        let theme = shell.surface_theme(start.display, "floaters-launcher", cx);
        let radius = if start.shaped { PANEL_RADIUS } else { 0 };
        let placement = start.placement;
        let query = start.query.clone();
        let apps_view = layout.apps.height;
        let row_height = theme.app_row_height();
        let heading_height = theme.heading_height();
        let (apps_content, tiles_content) = shell.start_content_heights()?;
        let apps_scroll = start
            .apps_scroll
            .min(apps_content.saturating_sub(apps_view));
        let visible_top = apps_scroll;
        let visible_bottom = apps_scroll + apps_view;
        let mut apps: Vec<AppRowModel> = Vec::new();
        let matches = shell.start_apps(&query);
        if start.search_mode() {
            for (position, index) in matches.iter().enumerate() {
                let y = u32::try_from(position).unwrap_or(0) * row_height;
                if y + row_height >= visible_top
                    && y < visible_bottom
                    && let Some(application) = shell.catalog.application(*index)
                {
                    apps.push(app_row_model(
                        shell,
                        start,
                        y,
                        row_height,
                        *index,
                        position,
                        application,
                        scale,
                    ));
                }
            }
        } else {
            let rows = app_rows(&shell.catalog);
            let mut y = 0;
            for row in rows {
                let height = match row {
                    AppRow::Heading(_) => heading_height,
                    AppRow::App(_) => row_height,
                };
                let top = y;
                y += height;
                if top + height >= visible_top && top < visible_bottom {
                    match row {
                        AppRow::Heading(letter) => apps.push(AppRowModel {
                            y: top,
                            height,
                            kind: AppRowKind::Heading(letter),
                        }),
                        AppRow::App(index) => {
                            if let Some(application) = shell.catalog.application(index) {
                                apps.push(app_row_model(
                                    shell,
                                    start,
                                    top,
                                    height,
                                    index,
                                    index,
                                    application,
                                    scale,
                                ));
                            }
                        }
                    }
                }
            }
        }
        let empty_results = start.search_mode() && matches.is_empty();
        let saved = &shell.preferences.tile_groups;
        let groups = visible_groups(start, saved);
        let columns = layout::tile_columns(layout.tiles.width);
        let rtl = theme.is_rtl();
        let group_layouts = tile_group_layouts(groups, columns, start.group_title_height);
        let mut tiles = Vec::with_capacity(groups.len());
        for (index, (group, positions)) in groups.iter().zip(&group_layouts).enumerate() {
            let tile_models = group
                .tiles
                .iter()
                .zip(&positions.placements)
                .enumerate()
                .map(|(tile_index, (tile, placement))| {
                    let application = shell.catalog.find(&tile.desktop_id);
                    let icon_name = application
                        .and_then(|app| app.icon.clone())
                        .unwrap_or_else(|| tile.desktop_id.clone());
                    let id = TileRef {
                        group: index,
                        tile: tile_index,
                    };
                    let content_y = i32::try_from(positions.content_y).unwrap_or(0);
                    let rect = placement.rect().offset(0, content_y);
                    let rect = if rtl {
                        rect.mirrored(layout.tiles.width)
                    } else {
                        rect
                    };
                    let small = tile.size == TileSize::Small || rect.width == layout::TILE_UNIT;
                    TileModel {
                        id,
                        rect,
                        name: single_line(
                            application.map_or(tile.desktop_id.as_str(), |app| app.name.as_str()),
                        ),
                        icon: shell.app_icon(&icon_name, TILE_ICON_LARGE, scale),
                        small,
                        missing: application.is_none() && !shell.catalog.applications().is_empty(),
                        selected: start.selected_tile == Some(id),
                        error: start
                            .launch_error
                            .as_ref()
                            .filter(|(desktop_id, _)| *desktop_id == tile.desktop_id)
                            .map(|(_, message)| SharedString::from(message.clone())),
                        desktop_id: tile.desktop_id.clone(),
                    }
                })
                .collect();
            tiles.push(TileGroupModel {
                index,
                name: single_line(&group.name),
                title_y: positions.title_y,
                tiles: tile_models,
            });
        }
        // A failed application scrolled out of view still has to say what went wrong.
        let error_shown = apps
            .iter()
            .any(|row| matches!(&row.kind, AppRowKind::App { error: Some(_), .. }))
            || tiles
                .iter()
                .flat_map(|group: &TileGroupModel| group.tiles.iter())
                .any(|tile| tile.error.is_some() && !tile.small);
        let launch_notice = (!error_shown)
            .then(|| {
                start
                    .launch_error
                    .as_ref()
                    .map(|(_, message)| message.clone())
            })
            .flatten();
        Some(StartModel {
            theme,
            layout,
            surface_panel: placement.panel,
            radius,
            query,
            region: start.region,
            tab: start.tab,
            apps,
            apps_scroll,
            tiles,
            tiles_scroll: start
                .tiles_scroll
                .min(tiles_content.saturating_sub(layout.tiles.height)),
            status: start.status.clone().or(launch_notice),
            empty_results,
            catalog_loading: shell.catalog.applications().is_empty(),
            empty_pins: groups.iter().all(|group| group.tiles.is_empty()),
            rename: start.rename.clone(),
            moving: start.rearrangement.is_some(),
            strings: Arc::clone(&shell.locale.strings),
            group_title_height: start.group_title_height,
            rtl,
        })
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one row of already-resolved inputs"
)]
fn app_row_model(
    shell: &Shell,
    start: &StartState,
    y: u32,
    height: u32,
    index: usize,
    selection_index: usize,
    application: &Application,
    scale: f32,
) -> AppRowModel {
    let icon_name = application
        .icon
        .clone()
        .unwrap_or_else(|| application.id.clone());
    let error = start
        .launch_error
        .as_ref()
        .filter(|(desktop_id, _)| *desktop_id == application.id)
        .map(|(_, message)| SharedString::from(message.clone()));
    AppRowModel {
        y,
        height,
        kind: AppRowKind::App {
            index,
            selection: selection_index,
            name: single_line(&application.name),
            selected: selection_index == start.selected_app,
            icon: shell.app_icon(&icon_name, APP_ICON, scale),
            error,
        },
    }
}

impl Render for StartView {
    #[expect(clippy::too_many_lines, reason = "one frame of Start, top to bottom")]
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let scale = window.scale_factor();
        let Some(model) = self.start_model(scale, cx) else {
            return div().size_full().into_any_element();
        };
        self.request_visible_icons(&model, scale, cx);
        let shaped = model.radius > 0;
        let radius = model.radius;
        let surface_panel = model.surface_panel;
        let reduced_motion = self.shell.read(cx).preferences.reduced_motion;
        let blur = if model.theme.transparency == Transparency::Opaque {
            surface_protocols::BlurRequest::Off
        } else {
            self.shell
                .read(cx)
                .popup_blur(surface_panel, radius, shaped)
        };
        if let Some(effects) = &mut self.effects {
            effects.apply(window, blur, reduced_motion);
        }
        if self.input_region_for != Some(surface_panel) {
            window.set_input_region(Some(&rounded_rect_region(surface_panel, radius)));
            self.input_region_for = Some(surface_panel);
        }
        let shadow = shaped.then(|| {
            let margin = u32::from(SHADOW_BLUR);
            let image = self.shadows.get(
                surface_panel.width,
                surface_panel.height,
                SHADOW_BLUR,
                10,
                window,
                cx,
            );
            place(
                img(image).object_fit(ObjectFit::Fill),
                Rect::new(
                    surface_panel.x.saturating_sub(margin),
                    surface_panel.y.saturating_sub(margin),
                    surface_panel.width + margin * 2,
                    surface_panel.height + margin * 2,
                ),
            )
        });
        let theme = model.theme.clone();
        let mut panel = div()
            .id("start-panel")
            .absolute()
            .left(layout::pixels(surface_panel.x))
            .top(layout::pixels(surface_panel.y))
            .w(layout::pixels(surface_panel.width))
            .h(layout::pixels(surface_panel.height))
            .child(panel_surface(&theme, theme.panel_fill, radius))
            .child(search_box(&model, &theme, cx));
        if let Some((apps_tab, pinned_tab)) = model.layout.tabs {
            panel = panel.child(tab_button(
                &theme,
                "tab-apps",
                model.strings.tab_apps.clone().into(),
                apps_tab,
                model.tab == StartTab::Apps,
                model.region == Region::Tabs,
                StartTab::Apps,
                cx,
            ));
            panel = panel.child(tab_button(
                &theme,
                "tab-pinned",
                model.strings.tab_pinned.clone().into(),
                pinned_tab,
                model.tab == StartTab::Pinned,
                model.region == Region::Tabs,
                StartTab::Pinned,
                cx,
            ));
        }
        if !model.layout.apps.is_empty() {
            panel = panel.child(Self::apps_region(&model, cx));
        }
        if !model.layout.tiles.is_empty() {
            panel = panel.child(Self::tiles_region(&model, cx));
        }
        if let Some(status) = model.status.clone() {
            let height = theme.notice_height().max(24);
            let rect = Rect::new(
                model.layout.search.x,
                surface_panel.height.saturating_sub(height + 4),
                model.layout.search.width,
                height,
            );
            let notice = div()
                .id("start-status")
                .role(Role::Status)
                .aria_live(Live::Polite)
                .aria_label(status.clone())
                .flex()
                .items_center()
                .px(px(8.0))
                .bg(theme.menu_fill)
                .child(label(
                    &theme,
                    status,
                    floaters_ui::theme::TEXT_CAPTION,
                    theme.text_primary,
                ));
            panel = panel.child(place(notice, rect));
        }
        div()
            .id("start")
            .role(Role::Dialog)
            .aria_label(model.strings.a11y_start.clone())
            .relative()
            .size_full()
            .when(model.rtl, gpui::Styled::rtl)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                let keystroke = event.keystroke.clone();
                this.shell
                    .update(cx, |shell, cx| shell.start_key(&keystroke, cx));
            }))
            .on_scroll_wheel(cx.listener(move |this, event: &ScrollWheelEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(16.0)).y;
                // GPUI reports content motion, so a downward wheel has a negative delta.
                if delta != px(0.0) {
                    let direction = if delta < px(0.0) { 1 } else { -1 };
                    let x = layout::whole_pixels(event.position.x);
                    this.shell
                        .update(cx, |shell, cx| shell.start_scroll(x, direction, cx));
                }
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    let position = (f32::from(event.position.x), f32::from(event.position.y));
                    this.shell
                        .update(cx, |shell, cx| shell.start_tile_drag(position, cx));
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    this.shell.update(cx, Shell::start_tile_release);
                }),
            )
            .children(shadow)
            .child(panel)
            .into_any_element()
    }
}

const SHADOW_BLUR: u16 = 24;

impl StartView {
    fn request_visible_icons(&self, model: &StartModel, scale: f32, cx: &mut Context<'_, Self>) {
        let names: Vec<String> = model
            .tiles
            .iter()
            .flat_map(|group| group.tiles.iter())
            .map(|tile| tile.desktop_id.clone())
            .collect();
        let shell = self.shell.clone();
        let list: Vec<String> = model
            .apps
            .iter()
            .filter_map(|row| match &row.kind {
                AppRowKind::App { index, .. } => {
                    let name = shell.read(cx).catalog.application(*index)?;
                    Some(name.icon.clone().unwrap_or_else(|| name.id.clone()))
                }
                AppRowKind::Heading(_) => None,
            })
            .collect();
        let (shell_for_tiles, scale_copy) = (shell, scale);
        cx.defer(move |cx| {
            shell_for_tiles.update(cx, |shell, cx| {
                shell.queue_icons(list, APP_ICON, scale_copy, cx);
                shell.queue_icons(names, TILE_ICON_LARGE, scale_copy, cx);
            });
        });
    }

    fn apps_region(model: &StartModel, cx: &mut Context<'_, Self>) -> AnyElement {
        let rect = model.layout.apps;
        let theme = &model.theme;
        let list_name: SharedString = model.strings.a11y_applications.clone().into();
        let mut region = div()
            .id("apps")
            .role(Role::List)
            .aria_label(list_name)
            .relative()
            .overflow_hidden();
        if model.empty_results {
            region = region.child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .child(label(
                        theme,
                        model.strings.no_matches.clone(),
                        TEXT_GROUP,
                        theme.text_primary,
                    ))
                    .child(Self::clear_query_button(theme, &model.strings, cx)),
            );
        } else if model.catalog_loading && model.apps.is_empty() {
            region = region.child(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(label(
                        theme,
                        model.strings.loading_apps.clone(),
                        TEXT_CONTROL,
                        theme.text_secondary,
                    )),
            );
        }
        let focused = model.region == Region::Apps;
        for row in &model.apps {
            let row_rect = Rect::new(0, row.y, rect.width, row.height);
            match &row.kind {
                AppRowKind::Heading(letter) => {
                    region = region.child(place_scrolled(
                        div()
                            .id(gpui::ElementId::Name(format!("heading-{letter}").into()))
                            .role(Role::Heading)
                            .aria_level(2)
                            .aria_label(letter.to_string())
                            .flex()
                            .items_center()
                            .px(px(8.0))
                            .child(heading(theme, letter.to_string(), TEXT_GROUP)),
                        row_rect,
                        model.apps_scroll,
                    ));
                }
                AppRowKind::App {
                    index,
                    selection,
                    name,
                    selected,
                    icon,
                    error,
                } => {
                    let identity = AppRowIdentity {
                        index: *index,
                        selection: *selection,
                    };
                    region = region.child(Self::app_row(
                        theme,
                        row_rect,
                        model.apps_scroll,
                        identity,
                        name.clone(),
                        *selected,
                        focused,
                        icon.clone(),
                        error.clone(),
                        cx,
                    ));
                }
            }
        }
        place(region, rect).into_any_element()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one row of already-resolved inputs"
    )]
    fn app_row(
        theme: &Theme,
        rect: Rect,
        scroll: u32,
        identity: AppRowIdentity,
        name: SharedString,
        selected: bool,
        region_focused: bool,
        icon: Arc<RenderImage>,
        error: Option<SharedString>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let name_for_tooltip = name.clone();
        let AppRowIdentity { index, selection } = identity;
        let row_name = name.clone();
        let shell_for_menu = cx.entity();
        let mut row = flat_control(("app-row", index), theme)
            .role(Role::ListItem)
            .aria_label(row_name)
            .aria_selected(selected)
            .when(
                selected,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .on_a11y_action(AccessibleAction::ShowContextMenu, move |_, _, cx| {
                shell_for_menu.update(cx, |this, cx| {
                    let (x, y) = this.shell.read(cx).start_context_origin(cx);
                    this.shell.update(cx, |shell, cx| {
                        let desktop_id = shell.catalog.application(index).map(|app| app.id.clone());
                        if let Some(desktop_id) = desktop_id {
                            shell.open_app_menu(desktop_id, (x, y), cx);
                        }
                    });
                });
            })
            .gap(px(8.0))
            .px(px(8.0))
            .when(selected, |this| this.bg(theme.selected))
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.shell.update(cx, |shell, cx| {
                    shell.edit_start(|start| start.selected_app = selection, cx);
                    shell.start_launch(index, cx);
                });
            }))
            .on_aux_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                if event.is_right_click() {
                    let position = event.position();
                    this.shell.update(cx, |shell, cx| {
                        let desktop_id = shell.catalog.application(index).map(|app| app.id.clone());
                        if let Some(desktop_id) = desktop_id {
                            let at = shell.start_point(
                                layout::whole_pixels(position.x),
                                layout::whole_pixels(position.y),
                            );
                            shell.open_app_menu(desktop_id, at, cx);
                        }
                    });
                }
            }))
            .tooltip(tooltip(name_for_tooltip, theme))
            .child(app_icon(icon, APP_ICON))
            .child(
                label(theme, name, TEXT_CONTROL, theme.text_primary)
                    .flex_1()
                    .min_w(px(0.0)),
            );
        if let Some(message) = error {
            row = row.child(label(
                theme,
                message,
                floaters_ui::theme::TEXT_CAPTION,
                theme.text_secondary,
            ));
        }
        let element = place_scrolled(row, rect, scroll);
        if selected && region_focused {
            element.child(focus_ring(theme)).into_any_element()
        } else {
            element.into_any_element()
        }
    }

    fn clear_query_button(
        theme: &Theme,
        strings: &Strings,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        flat_control("clear-query", theme)
            .role(Role::Button)
            .aria_label(strings.clear_search.clone())
            .px(px(12.0))
            .h(px(32.0))
            .bg(theme.tile_fill)
            .on_click(cx.listener(|this, _, _, cx| {
                this.shell
                    .update(cx, |shell, cx| shell.edit_query(String::clear, cx));
            }))
            .child(label(
                theme,
                strings.clear_search.clone(),
                TEXT_CONTROL,
                theme.text_primary,
            ))
            .into_any_element()
    }

    fn tiles_region(model: &StartModel, cx: &mut Context<'_, Self>) -> AnyElement {
        let rect = model.layout.tiles;
        let theme = &model.theme;
        let mut region = div()
            .id("tiles")
            .role(Role::Group)
            .aria_label(model.strings.a11y_tiles.clone())
            .relative()
            .overflow_hidden();
        if model.empty_pins {
            region = region.child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .px(px(16.0))
                    .child(label(
                        theme,
                        model.strings.no_pins.clone(),
                        TEXT_GROUP,
                        theme.text_primary,
                    ))
                    .child(label(
                        theme,
                        model.strings.pin_hint.clone(),
                        TEXT_CONTROL,
                        theme.text_secondary,
                    )),
            );
        }
        let scroll = model.tiles_scroll;
        for group in &model.tiles {
            let title = Rect::new(0, group.title_y, rect.width, model.group_title_height);
            let editing = model
                .rename
                .as_ref()
                .filter(|(index, _)| *index == group.index);
            let title_text = editing.map_or_else(
                || group.name.clone(),
                |(_, name)| SharedString::from(name.clone()),
            );
            let group_index = group.index;
            let title_row = flat_control(("group-title", group_index), theme)
                .role(Role::Heading)
                .aria_level(2)
                .aria_label(title_text.clone())
                .px(px(4.0))
                .on_aux_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                    if event.is_right_click() {
                        this.shell.update(cx, |shell, cx| {
                            shell.tile_action(TileAction::RenameGroup(group_index), cx);
                        });
                    }
                }))
                .child(heading(theme, title_text, TEXT_GROUP));
            let title_row = if editing.is_some() {
                title_row.child(focus_ring(theme))
            } else {
                title_row
            };
            region = region.child(place_scrolled(title_row, title, scroll));
            for tile in &group.tiles {
                region = region.child(Self::tile(
                    theme,
                    tile,
                    scroll,
                    TileState {
                        region_focused: model.region == Region::Tiles,
                        moving: model.moving,
                        missing_label: model.strings.missing.clone().into(),
                    },
                    cx,
                ));
            }
        }
        place(region, rect).into_any_element()
    }

    #[expect(clippy::too_many_lines, reason = "one tile, top to bottom")]
    fn tile(
        theme: &Theme,
        tile: &TileModel,
        scroll: u32,
        state: TileState,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let TileState {
            region_focused,
            moving,
            missing_label,
        } = state;
        let rect = tile.rect;
        let id = tile.id;
        let name = tile.name.clone();
        let tooltip_text = tile.error.clone().unwrap_or_else(|| name.clone());
        let desktop_id = tile.desktop_id.clone();
        let icon_size = if tile.small {
            TILE_ICON_SMALL
        } else {
            TILE_ICON_LARGE
        };
        let shell_for_menu = cx.entity();
        let mut body = flat_control(("tile", id.group * 1024 + id.tile), theme)
            .role(Role::Button)
            .aria_label(name.clone())
            .aria_selected(tile.selected)
            .aria_description(if tile.missing {
                missing_label.clone()
            } else {
                SharedString::default()
            })
            .when(
                tile.selected,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .on_a11y_action(AccessibleAction::ShowContextMenu, move |_, _, cx| {
                shell_for_menu.update(cx, |this, cx| {
                    let (x, y) = this.shell.read(cx).start_context_origin(cx);
                    this.shell
                        .update(cx, |shell, cx| shell.open_tile_menu(id, (x, y), cx));
                });
            })
            .bg(if tile.selected && moving {
                theme.selected
            } else {
                theme.tile_fill
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let position = (f32::from(event.position.x), f32::from(event.position.y));
                    this.shell
                        .update(cx, |shell, cx| shell.start_tile_press(id, position, cx));
                }),
            )
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                let desktop_id = desktop_id.clone();
                this.shell.update(cx, |shell, cx| {
                    if !shell.start_tile_release(cx) {
                        shell.launch_from_start(&desktop_id, cx);
                    }
                });
            }))
            .on_aux_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                if event.is_right_click() {
                    let position = event.position();
                    this.shell.update(cx, |shell, cx| {
                        let at = shell.start_point(
                            layout::whole_pixels(position.x),
                            layout::whole_pixels(position.y),
                        );
                        shell.open_tile_menu(id, at, cx);
                    });
                }
            }))
            .tooltip(tooltip(tooltip_text, theme));
        let icon_x = (rect.width.saturating_sub(icon_size)) / 2;
        let label_room = theme.line_height(TEXT_CONTROL) + 4;
        let icon_y = if tile.small {
            (rect.height.saturating_sub(icon_size)) / 2
        } else {
            (rect.height.saturating_sub(icon_size + label_room)) / 2
        };
        body = body.child(place(
            app_icon(tile.icon.clone(), icon_size),
            Rect::new(icon_x, icon_y, icon_size, icon_size),
        ));
        let label_height = theme.line_height(TEXT_CONTROL);
        if !tile.small {
            body = body.child(place(
                div().flex().items_end().child(
                    label(theme, name, TEXT_CONTROL, theme.text_primary)
                        .flex_1()
                        .min_w(px(0.0)),
                ),
                Rect::new(
                    8,
                    rect.height.saturating_sub(label_height + 4),
                    rect.width.saturating_sub(16),
                    label_height,
                ),
            ));
        }
        let notice = tile
            .error
            .clone()
            .or_else(|| tile.missing.then(|| missing_label.clone()));
        if let Some(notice) = notice.filter(|_| !tile.small || tile.missing) {
            body = body.child(place(
                div().flex().items_center().justify_center().child(label(
                    theme,
                    notice,
                    floaters_ui::theme::TEXT_CAPTION,
                    theme.text_secondary,
                )),
                Rect::new(
                    4,
                    4,
                    rect.width.saturating_sub(8),
                    theme.notice_height().min(rect.height),
                ),
            ));
        }
        let element = place_scrolled(body, rect, scroll);
        if tile.selected && region_focused {
            element.child(focus_ring(theme)).into_any_element()
        } else {
            element.into_any_element()
        }
    }
}

/// How one tile draws in the current Start state.
struct TileState {
    region_focused: bool,
    moving: bool,
    missing_label: SharedString,
}

/// A row's catalog index and its place in the list the selection moves through.
#[derive(Clone, Copy)]
struct AppRowIdentity {
    index: usize,
    selection: usize,
}

fn search_box(model: &StartModel, theme: &Theme, cx: &mut Context<'_, StartView>) -> AnyElement {
    let focused = model.region == Region::Search;
    let placeholder = model.strings.search_placeholder.clone();
    let field = search_field(theme, &model.query, &placeholder, focused)
        .id("search-field")
        .role(Role::SearchInput)
        .aria_label(placeholder.clone())
        .aria_placeholder(placeholder)
        .aria_value(model.query.clone())
        .when(
            focused,
            gpui::StatefulInteractiveElement::aria_active_descendant,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.shell.update(cx, |shell, cx| {
                shell.edit_start(|start| start.region = Region::Search, cx);
            });
        }));
    let mut field = place(field, model.layout.search);
    if !model.query.is_empty() {
        let clear = flat_control("search-clear", theme)
            .role(Role::Button)
            .aria_label(model.strings.clear_search.clone())
            .justify_center()
            .on_click(cx.listener(|this, _, _, cx| {
                this.shell
                    .update(cx, |shell, cx| shell.edit_query(String::clear, cx));
            }))
            .child(label(theme, "×", TEXT_GROUP, theme.text_primary));
        let clear_x = if model.rtl {
            4
        } else {
            model.layout.search.width.saturating_sub(36)
        };
        field = field.child(place(clear, Rect::new(clear_x, 4, 32, 32)));
    }
    field.into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "one tab of already-resolved inputs"
)]
fn tab_button(
    theme: &Theme,
    id: &'static str,
    name: SharedString,
    rect: Rect,
    active: bool,
    region_focused: bool,
    tab: StartTab,
    cx: &mut Context<'_, StartView>,
) -> AnyElement {
    let control = flat_control(id, theme)
        .role(Role::Tab)
        .aria_label(name.clone())
        .aria_selected(active)
        .justify_center()
        .when(active, |this| this.bg(theme.selected))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.shell.update(cx, |shell, cx| shell.start_tab(tab, cx));
        }))
        .child(label(theme, name, TEXT_CONTROL, theme.text_primary));
    let element = place(control, rect);
    if active && region_focused {
        element.child(focus_ring(theme)).into_any_element()
    } else {
        element.into_any_element()
    }
}
