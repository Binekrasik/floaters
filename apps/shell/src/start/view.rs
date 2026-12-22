//! Start's view: the widget tree built from [`StartState`], its frame and its accessibility tree.
//!
//! The panel's material is the shell's glass, drawn under the widgets. Everything on it is a
//! `thornyui-widgets` element: the search field, buttons, scroll views and spinner from the
//! library, and Start's own rows, tiles and tile board. As the panel lifts out of the taskbar,
//! its sections rise into place after it one after another, and new tiles follow in a short
//! stagger, as buttons rise onto the taskbar.
use super::{
    APP_ICON, AppRow, RENAME_FIELD, Region, SEARCH_FIELD, Shell, StartMessage, StartState,
    StartTab, TILE_BOARD, TILE_ICON_LARGE, app_name, app_rows, rounded_rect_region,
    tiles::{TileRef, tile_name, visible_groups},
    widgets::{AppRow as AppRowWidget, GroupTitle, LetterHeading, Slot, Tile, place, tile_board},
};
use crate::{
    runtime::{InputRegionUpdate, PaintOutput, surface_protocols::BlurRequest},
    ui::{
        a11y::{self, A11yTarget, BuiltTree, TreeBuilder},
        glass,
    },
};
use accesskit::{Action, NodeId, Role};
use std::time::Duration;
use thornyui::{
    Bounds, Glyph, Glyphs, Rect, Scene, TextAlign, TextSystem, Theme,
    anim::{Curve, Easing, Spring, Transition},
    geometry::coordinate,
    text::single_line,
    theme::{PANEL_RADIUS, Transparency},
};
use thornyui_widgets::{
    Element, WidgetExt, vstack,
    widgets::{
        Align, Enter, Pose, button, container, icon_button, motion, scroll_view, spinner, text,
        text_input,
    },
};

/// How far a section rises as it arrives, and how long it takes.
const RISE: f32 = 14.0;
const ARRIVE: Duration = Duration::from_millis(340);
/// How much later each section arrives than the one before it.
const SECTION_STAGGER: Duration = Duration::from_millis(45);
/// How much later each tile arrives than the one before it, and the tiles past which they
/// arrive together.
const TILE_STAGGER: Duration = Duration::from_millis(18);
const STAGGERED_TILES: u32 = 10;
/// Tiles glide to new places when the board reflows: nearly critically damped, so they settle
/// without wobbling.
const TILE_GLIDE: Transition = Transition::spring(Spring::from_response(0.34, 0.9));
/// Space inside the status card and between it and the panel's edge.
const STATUS_PADDING: f32 = 10.0;
const STATUS_MARGIN: f32 = 12.0;

/// An entrance that rises `RISE` pixels into place, `order` sections after the first.
fn arrival(order: u32) -> Enter {
    Enter::new(
        Pose {
            x: 0.0,
            y: RISE,
            opacity: 0.0,
        },
        Transition::timed(ARRIVE, Easing::Out(Curve::Cubic)).delay(SECTION_STAGGER * order),
    )
}

/// Something the accessibility tree describes, found again by its element's name after layout.
struct Accessible {
    name: String,
    role: Role,
    label: String,
    target: Option<A11yTarget>,
    selected: Option<bool>,
    focused: bool,
    /// Whether it opens a context menu.
    menu: bool,
    description: Option<String>,
}

impl Accessible {
    fn new(name: impl Into<String>, role: Role, label: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            role,
            label: label.into(),
            target: None,
            selected: None,
            focused: false,
            menu: false,
            description: None,
        }
    }
}

/// The accessible parts of one frame, in the order the tree lists them.
#[derive(Default)]
pub(super) struct Plan {
    search: Vec<Accessible>,
    apps: Vec<Accessible>,
    tiles: Vec<Accessible>,
    status: Option<String>,
}

impl Shell {
    pub(crate) fn paint_start(
        &mut self,
        session: crate::runtime::service::LaunchId,
        logical_size: (u32, u32),
        scale: f32,
        scene: &mut Scene,
        text: &mut TextSystem,
        _glyphs: &mut Glyphs,
    ) -> PaintOutput {
        let Some(start) = self.start.as_ref().filter(|start| start.id == session) else {
            return PaintOutput::default();
        };
        let theme = self.surface_theme_for_display(start.display, "floaters-launcher");
        let radius = if start.shaped { PANEL_RADIUS } else { 0 };
        let panel = start.placement.panel;
        let blur = if theme.transparency == Transparency::Opaque {
            BlurRequest::Off
        } else {
            self.popup_blur(panel, radius, start.shaped)
        };
        if start.shaped {
            glass::shadow(scene, panel, radius);
        }
        glass::panel(scene, panel, &theme, theme.panel_fill, radius);

        let reduced_motion = self.preferences.reduced_motion;
        if let Some(start) = self.start.as_mut() {
            start.size = logical_size;
            start.scale = scale;
        }
        self.start_rebuild(text);
        let Some(start) = self.start.as_mut() else {
            return PaintOutput::default();
        };
        let frame = start.host.paint(scene, text);
        let tree = self.start_tree(logical_size, panel);

        PaintOutput {
            blur: Some(blur),
            reduced_motion,
            animating: frame.animating,
            repaint_at: frame.repaint_at,
            input_region: InputRegionUpdate::Set(Some(rounded_rect_region(panel, radius))),
            a11y: Some(tree),
            ..PaintOutput::default()
        }
    }

    /// Rebuilds Start's widgets from its state, so input that arrives before the next frame
    /// meets what the state now says, such as the search field's new text.
    pub(super) fn start_rebuild(&mut self, text: &mut TextSystem) {
        let Some(start) = self.start.as_ref() else {
            return;
        };
        let theme = self.surface_theme_for_display(start.display, "floaters-launcher");
        let mut plan = Plan::default();
        let root = self.start_view(start, &theme, start.scale, &mut plan);
        let reduced_motion = self.preferences.reduced_motion;
        let Some(start) = self.start.as_mut() else {
            return;
        };
        start
            .host
            .view(root, &theme, start.size, start.scale, reduced_motion);
        start.plan = plan;
        if let Some(field) = start.focus.take() {
            start.host.focus_named(field, text);
        }
        if let Some(name) = start.reveal.take() {
            start.host.reveal_named(&name, text);
        }
    }

    /// Start's widget tree for this frame, noting what the accessibility tree describes.
    #[expect(
        clippy::too_many_lines,
        reason = "places every section of the panel, top to bottom"
    )]
    fn start_view(
        &self,
        start: &StartState,
        theme: &Theme,
        scale: f32,
        plan: &mut Plan,
    ) -> Element<StartMessage> {
        let layout = start.layout();
        let panel = start.placement.panel;
        let at = |rect: Rect| {
            Bounds::new(
                coordinate(panel.x + rect.x),
                coordinate(panel.y + rect.y),
                coordinate(rect.width),
                coordinate(rect.height),
            )
        };
        let mut items = Vec::new();

        items.push((
            motion(self.start_search(start, plan))
                .enter(arrival(0))
                .key("search"),
            at(layout.search),
        ));
        if let Some((apps_tab, pinned_tab)) = layout.tabs {
            for (rect, tab, label, name) in [
                (
                    apps_tab,
                    StartTab::Apps,
                    &self.strings().tab_apps,
                    "start-tab-apps",
                ),
                (
                    pinned_tab,
                    StartTab::Pinned,
                    &self.strings().tab_pinned,
                    "start-tab-pinned",
                ),
            ] {
                let active = start.tab == tab;
                let mut tab_button = button(label.clone()).on_press(StartMessage::Tab(tab));
                if active {
                    tab_button = tab_button.primary();
                }
                items.push((
                    motion(tab_button.name(name)).enter(arrival(1)).key(name),
                    at(rect),
                ));
                let mut node = Accessible::new(name, Role::Tab, label.clone());
                node.target = Some(A11yTarget::StartTab(tab));
                node.selected = Some(active);
                node.focused = active && start.region == Region::Tabs;
                plan.search.push(node);
            }
        }
        if !layout.apps.is_empty() {
            items.push((
                motion(self.start_apps_column(start, scale, plan))
                    .enter(arrival(2))
                    .key("apps"),
                at(layout.apps),
            ));
        }
        if !layout.tiles.is_empty() {
            items.push((
                motion(self.start_tiles_column(start, scale, plan))
                    .enter(arrival(3))
                    .key("tiles"),
                at(layout.tiles),
            ));
        }

        let notice_shown = plan
            .apps
            .iter()
            .chain(&plan.tiles)
            .any(|node| node.description.is_some() && node.role != Role::Heading);
        let launch_notice = (!notice_shown)
            .then(|| {
                start
                    .launch_error
                    .as_ref()
                    .map(|(_, message)| message.clone())
            })
            .flatten();
        if let Some(status) = start.status.clone().or(launch_notice) {
            let height = coordinate(theme.notice_height().max(24)) + STATUS_PADDING;
            let search = at(layout.search);
            let card = container(text(status.clone()).max_lines(2))
                .card()
                .padding(STATUS_PADDING / 2.0)
                .align_y(Align::Center);
            items.push((
                motion(card.name("start-status"))
                    .enter(Enter::new(
                        Pose {
                            x: 0.0,
                            y: 6.0,
                            opacity: 0.0,
                        },
                        Transition::timed(Duration::from_millis(220), Easing::Out(Curve::Cubic)),
                    ))
                    .key(("status", &status)),
                Bounds::new(
                    search.x,
                    coordinate(panel.bottom()) - height - STATUS_MARGIN,
                    search.width,
                    height,
                ),
            ));
            plan.status = Some(status);
        }
        place(items)
    }

    /// The search field, with a button that clears it once it holds something.
    fn start_search(&self, start: &StartState, plan: &mut Plan) -> Element<StartMessage> {
        let strings = self.strings();
        let field = text_input(strings.search_placeholder.clone(), start.query.clone())
            .on_input(StartMessage::Query)
            .name(SEARCH_FIELD);
        let mut node = Accessible::new(
            SEARCH_FIELD,
            Role::SearchInput,
            strings.search_placeholder.clone(),
        );
        node.target = Some(A11yTarget::StartSearch);
        node.focused = start.region == Region::Search && start.rename.is_none();
        plan.search.push(node);
        // The field stays the stack's first child either way, so it keeps its identity, caret
        // and the keyboard when the clear button comes and goes.
        let mut row = thornyui_widgets::widgets::hstack([field])
            .spacing(8.0)
            .align(Align::Center);
        if !start.query.is_empty() {
            let mut clear =
                Accessible::new("start-clear", Role::Button, strings.clear_search.clone());
            clear.target = Some(A11yTarget::StartClearQuery);
            plan.search.push(clear);
            row = row.push(
                icon_button(Glyph::Close)
                    .on_press(StartMessage::ClearQuery)
                    .name("start-clear"),
            );
        }
        row.into()
    }

    /// The application list, the search results, or what stands in for them.
    fn start_apps_column(
        &self,
        start: &StartState,
        scale: f32,
        plan: &mut Plan,
    ) -> Element<StartMessage> {
        let strings = self.strings();
        let matches = self.start_apps(&start.query);
        if start.search_mode() && matches.is_empty() {
            let mut clear = Accessible::new(
                "start-empty-clear",
                Role::Button,
                strings.clear_search.clone(),
            );
            clear.target = Some(A11yTarget::StartClearQuery);
            plan.apps.push(clear);
            return container(
                vstack![
                    text(strings.no_matches.clone()).align(TextAlign::Center),
                    button(strings.clear_search.clone())
                        .on_press(StartMessage::ClearQuery)
                        .name("start-empty-clear"),
                ]
                .spacing(12.0)
                .align(Align::Center),
            )
            .center()
            .into();
        }
        if self.catalog.applications().is_empty() {
            return container(
                vstack![
                    spinner(24.0),
                    text(strings.loading_apps.clone())
                        .muted()
                        .align(TextAlign::Center),
                ]
                .spacing(12.0)
                .align(Align::Center),
            )
            .center()
            .into();
        }

        let region_focused = matches!(start.region, Region::Apps | Region::Search);
        let mut rows: Vec<Element<StartMessage>> = Vec::new();
        let row = |index: usize,
                   selection: usize,
                   rows: &mut Vec<Element<StartMessage>>,
                   accessible: &mut Vec<Accessible>| {
            let Some(application) = self.catalog.application(index) else {
                return;
            };
            let icon_name = application
                .icon
                .as_deref()
                .unwrap_or(application.id.as_str());
            let notice = start
                .launch_error
                .as_ref()
                .filter(|(desktop_id, _)| *desktop_id == application.id)
                .map(|(_, message)| message.clone());
            let selected = selection == start.selected_app;
            let name = single_line(&application.name);
            let element_name = app_name(selection);
            let mut node = Accessible::new(element_name.clone(), Role::ListItem, name.clone());
            node.target = Some(A11yTarget::StartApp { index, selection });
            node.selected = Some(selected);
            node.focused = selected && region_focused && start.rename.is_none();
            node.menu = true;
            node.description.clone_from(&notice);
            accessible.push(node);
            rows.push(
                Element::new(AppRowWidget {
                    icon: self.app_icon(icon_name, APP_ICON, scale),
                    name,
                    notice,
                    index,
                    selection,
                    selected,
                    focused: start.region == Region::Apps,
                })
                .name(element_name)
                .key(&application.id),
            );
        };
        if start.search_mode() {
            for (selection, &index) in matches.iter().enumerate() {
                row(index, selection, &mut rows, &mut plan.apps);
            }
        } else {
            for entry in app_rows(&self.catalog) {
                match entry {
                    AppRow::Heading(letter) => {
                        let letter = letter.to_string();
                        let name = format!("start-letter-{letter}");
                        let mut node = Accessible::new(name.clone(), Role::Heading, letter.clone());
                        node.selected = None;
                        plan.apps.push(node);
                        rows.push(Element::new(LetterHeading { letter }).name(name));
                    }
                    AppRow::App(index) => row(index, index, &mut rows, &mut plan.apps),
                }
            }
        }
        scroll_view(thornyui_widgets::widgets::vstack(rows).spacing(0.0)).name("start-apps")
    }

    /// The tile board, or a hint while nothing is pinned.
    #[expect(
        clippy::too_many_lines,
        reason = "each group's title and tiles with their accessible parts"
    )]
    fn start_tiles_column(
        &self,
        start: &StartState,
        scale: f32,
        plan: &mut Plan,
    ) -> Element<StartMessage> {
        let strings = self.strings();
        let groups = visible_groups(start, &self.preferences.tile_groups);
        if groups.iter().all(|group| group.tiles.is_empty()) {
            return container(
                vstack![
                    text(strings.no_pins.clone()).align(TextAlign::Center),
                    text(strings.pin_hint.clone())
                        .muted()
                        .multiline()
                        .align(TextAlign::Center),
                ]
                .spacing(6.0)
                .align(Align::Center),
            )
            .padding(16.0)
            .center()
            .into();
        }
        let region_focused = start.region == Region::Tiles;
        let moving = start
            .rearrangement
            .as_ref()
            .map(|arrangement| arrangement.tile);
        let mut children = Vec::new();
        let mut order = 0_u32;
        for (group_index, group) in groups.iter().enumerate() {
            let renaming = start
                .rename
                .as_ref()
                .filter(|(index, _)| *index == group_index);
            let title = renaming.map_or_else(|| single_line(&group.name), |(_, name)| name.clone());
            let title_name = format!("start-group-{group_index}");
            plan.tiles.push(Accessible::new(
                title_name.clone(),
                Role::Heading,
                title.clone(),
            ));
            let title_element = if renaming.is_some() {
                container(
                    text_input(group.name.clone(), title.clone())
                        .on_input(StartMessage::RenameText)
                        .name(RENAME_FIELD),
                )
                .align_y(Align::Center)
                .name(title_name)
            } else {
                Element::new(GroupTitle {
                    group: group_index,
                    name: title,
                })
                .name(title_name)
            };
            children.push((
                Slot::Title(group_index),
                title_element.key(("title", group_index)),
            ));

            for (tile_index, tile) in group.tiles.iter().enumerate() {
                let id = TileRef {
                    group: group_index,
                    tile: tile_index,
                };
                let application = self.catalog.find(&tile.desktop_id);
                let icon_name = application
                    .and_then(|app| app.icon.as_deref())
                    .unwrap_or(tile.desktop_id.as_str());
                let missing = application.is_none() && !self.catalog.applications().is_empty();
                let error = start
                    .launch_error
                    .as_ref()
                    .filter(|(desktop_id, _)| *desktop_id == tile.desktop_id)
                    .map(|(_, message)| message.clone());
                let notice = error.or_else(|| missing.then(|| strings.missing.clone()));
                let name = single_line(
                    application.map_or(tile.desktop_id.as_str(), |app| app.name.as_str()),
                );
                let selected = start.selected_tile == Some(id);
                let element_name = tile_name(id);
                let mut node = Accessible::new(element_name.clone(), Role::Button, name.clone());
                node.target = Some(A11yTarget::StartTile {
                    tile: id,
                    desktop_id: tile.desktop_id.clone(),
                });
                node.selected = Some(selected);
                node.focused = selected && region_focused;
                node.menu = true;
                node.description.clone_from(&notice);
                plan.tiles.push(node);
                let stagger = TILE_STAGGER * order.min(STAGGERED_TILES);
                order += 1;
                let tile_widget = Tile {
                    id,
                    icon: self.app_icon(icon_name, TILE_ICON_LARGE, scale),
                    name,
                    size: tile.size,
                    notice,
                    selected,
                    focused: region_focused,
                    moving: moving == Some(id),
                };
                children.push((
                    Slot::Tile(id),
                    motion(Element::new(tile_widget))
                        .layout(TILE_GLIDE)
                        .enter(Enter::new(
                            Pose {
                                x: 0.0,
                                y: 8.0,
                                opacity: 0.0,
                            },
                            Transition::timed(
                                Duration::from_millis(260),
                                Easing::Out(Curve::Cubic),
                            )
                            .delay(SECTION_STAGGER * 3 + stagger),
                        ))
                        .name(element_name)
                        .key(&tile.desktop_id),
                ));
            }
        }
        scroll_view(
            tile_board(children, groups.to_vec(), start.group_title_height, moving)
                .name(TILE_BOARD),
        )
        .name("start-tiles")
    }

    /// The accessibility tree of the frame just painted, from where layout put each part.
    fn start_tree(&self, logical_size: (u32, u32), panel: Rect) -> BuiltTree {
        let Some(start) = &self.start else {
            return TreeBuilder::new(self.strings().a11y_start.clone(), logical_size).finish();
        };
        let plan = &start.plan;
        let host = &start.host;
        let mut tree = TreeBuilder::new(self.strings().a11y_start.clone(), logical_size);
        let dialog_id = tree.alloc();
        tree.add_root_child(dialog_id);
        let mut dialog_children = Vec::new();
        let push = |tree: &mut TreeBuilder, item: &Accessible| -> Option<NodeId> {
            let bounds = host.visible_bounds_of(&item.name)?;
            if bounds.width <= 0.0 || bounds.height <= 0.0 {
                return None;
            }
            let id = tree.alloc();
            let mut node = a11y::node(item.role, item.label.clone(), rect_of(bounds));
            if let Some(selected) = item.selected {
                node.set_selected(selected);
            }
            if item.role == Role::Heading {
                node.set_level(2);
            }
            if item.role == Role::SearchInput {
                node.set_placeholder(item.label.clone());
                node.set_value(start.query.clone());
            }
            if let Some(description) = &item.description {
                node.set_description(description.clone());
            }
            if item.target.is_some() {
                a11y::clickable(&mut node);
            }
            if item.menu {
                node.add_action(Action::ShowContextMenu);
            }
            tree.push(id, node);
            if let Some(target) = item.target.clone() {
                tree.bind_target(id, target);
            }
            if item.focused {
                tree.set_focus(id);
            }
            Some(id)
        };
        for item in &plan.search {
            if let Some(id) = push(&mut tree, item) {
                dialog_children.push(id);
            }
        }
        let layout = start.layout();
        for (items, role, label, rect) in [
            (
                &plan.apps,
                Role::List,
                self.strings().a11y_applications.clone(),
                layout.apps,
            ),
            (
                &plan.tiles,
                Role::Group,
                self.strings().a11y_tiles.clone(),
                layout.tiles,
            ),
        ] {
            if rect.is_empty() {
                continue;
            }
            let children: Vec<NodeId> = items
                .iter()
                .filter_map(|item| push(&mut tree, item))
                .collect();
            let id = tree.alloc();
            let mut node = a11y::node(
                role,
                label,
                Rect::new(panel.x + rect.x, panel.y + rect.y, rect.width, rect.height),
            );
            node.set_children(children);
            tree.push(id, node);
            dialog_children.push(id);
        }
        if let Some(status) = &plan.status {
            let bounds = host
                .visible_bounds_of("start-status")
                .map_or(panel, rect_of);
            let id = tree.alloc();
            let mut node = a11y::node(Role::Status, status.clone(), bounds);
            a11y::set_live_polite(&mut node);
            tree.push(id, node);
            dialog_children.push(id);
        }
        let mut dialog = a11y::node(Role::Dialog, self.strings().a11y_start.clone(), panel);
        dialog.set_children(dialog_children);
        tree.push(dialog_id, dialog);
        tree.finish()
    }
}

/// The whole pixels `bounds` covers.
fn rect_of(bounds: Bounds) -> Rect {
    let x = bounds.x.max(0.0).floor();
    let y = bounds.y.max(0.0).floor();
    Rect::new(
        crate::ui::layout::whole_pixels(x),
        crate::ui::layout::whole_pixels(y),
        crate::ui::layout::whole_pixels((bounds.right() - x).max(0.0).ceil()),
        crate::ui::layout::whole_pixels((bounds.bottom() - y).max(0.0).ceil()),
    )
}
