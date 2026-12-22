//! Menus and their submenus: rows, placement and input.
use super::{popup_layer_spec, rounded_rect_region};
use crate::{
    app::{Shell, SurfaceRole},
    model::{
        catalog::Catalog,
        groups::{GroupKey, TaskGroup},
        locale::Strings,
        preferences::Preferences,
    },
    runtime::{
        DisplayId, LayerKeyboard, ShellContext, SurfaceId,
        input::{KeyEvent, PointerButton, PointerEvent},
    },
    start,
    ui::{
        icons, layout,
        layout::{PopupSurface, SHADOW_MARGIN},
    },
};
use floaters_ipc::WindowAction;
use std::time::Instant;
use thornyui::{Icon, Rect, Theme, menu, menu::Kind, theme::Transparency};

pub(super) const MENU_NAMESPACE: &str = "floaters-menu";
/// Rows a menu keeps; the overflow list must hold every group a bounded snapshot can produce.
const MAX_MENU_ROWS: usize = 512;
/// Side of the application icons the overflow list shows.
pub(crate) const MENU_APP_ICON: u32 = 16;

/// What a menu row does. Each variant carries only stable identifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MenuAction {
    Launch(String),
    NewInstance(GroupKey),
    ToggleTaskbarPin(String),
    /// Puts the second application where the missing first one was pinned.
    ReplacePin {
        missing: String,
        replacement: String,
    },
    PinToStart(String),
    RemoveFromStart(String),
    Activate(u64),
    Minimize(u64),
    ToggleMaximize(u64),
    /// Returns a tiled window to its floating size.
    Untile(u64),
    /// Flips whether the window stays above others. The row shows a switch.
    ToggleAlwaysOnTop(u64),
    Close(u64),
    CloseAll(GroupKey),
    Group(GroupKey),
    TileAction(start::TileAction),
    /// Turns a setting on or off.
    Toggle(Setting),
    /// Activates the tray item at this address.
    TrayActivate(String),
    /// A row of a tray item's own menu.
    TrayMenuItem {
        address: String,
        id: i32,
        /// Whether the row is one choice of a group, which a click turns on rather than flips.
        radio: bool,
    },
    /// Pins the tray icon with this key to the taskbar.
    TrayPin(String),
    /// Moves the tray icon with this key back into the drawer.
    TrayUnpin(String),
}

/// A shell setting that a menu row turns on and off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Setting {
    /// The shorter taskbar with smaller buttons.
    CompactTaskbar,
}

impl Setting {
    /// The settings the taskbar's own menu offers, top to bottom.
    pub(crate) const TASKBAR: [Self; 1] = [Self::CompactTaskbar];

    fn label(self, strings: &Strings) -> String {
        match self {
            Self::CompactTaskbar => strings.compact_taskbar.clone(),
        }
    }

    const fn icon(self) -> Icon {
        match self {
            Self::CompactTaskbar => icons::TASKBAR,
        }
    }

    /// Whether the setting is on in `preferences`.
    pub(crate) const fn is_on(self, preferences: &Preferences) -> bool {
        match self {
            Self::CompactTaskbar => preferences.compact_taskbar,
        }
    }

    pub(super) fn set(self, preferences: &mut Preferences, on: bool) {
        match self {
            Self::CompactTaskbar => preferences.compact_taskbar = on,
        }
    }
}

/// What a menu row shows before its label.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum RowIcon {
    #[default]
    None,
    /// One of the shell's [`icons`].
    Icon(Icon),
    /// An application's icon, by icon name.
    App(String),
}

/// One menu row and its optional submenu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuEntry {
    pub(crate) label: String,
    pub(crate) icon: RowIcon,
    pub(crate) action: Option<MenuAction>,
    pub(crate) submenu: Vec<MenuEntry>,
    pub(crate) destructive: bool,
    /// Whether a toggle row is on; `None` for rows that are not toggles.
    pub(crate) toggled: Option<bool>,
    pub(crate) separator: bool,
}

impl MenuEntry {
    fn new(label: impl Into<String>, icon: RowIcon, action: MenuAction) -> Self {
        Self {
            label: label.into(),
            icon,
            action: Some(action),
            submenu: Vec::new(),
            destructive: false,
            toggled: None,
            separator: false,
        }
    }

    pub(crate) fn action(label: impl Into<String>, icon: Icon, action: MenuAction) -> Self {
        Self::new(label, RowIcon::Icon(icon), action)
    }

    pub(crate) fn plain(label: impl Into<String>, action: MenuAction) -> Self {
        Self::new(label, RowIcon::None, action)
    }

    /// A row that flips `setting`, ticked while it is on in `preferences`.
    pub(super) fn setting(setting: Setting, strings: &Strings, preferences: &Preferences) -> Self {
        Self {
            toggled: Some(setting.is_on(preferences)),
            ..Self::action(
                setting.label(strings),
                setting.icon(),
                MenuAction::Toggle(setting),
            )
        }
    }

    /// A hairline between groups of rows.
    pub(crate) fn separator() -> Self {
        Self {
            label: String::new(),
            icon: RowIcon::None,
            action: None,
            submenu: Vec::new(),
            destructive: false,
            toggled: None,
            separator: true,
        }
    }

    fn destructive(mut self) -> Self {
        self.destructive = true;
        self
    }

    fn submenu(label: impl Into<String>, icon: RowIcon, rows: Vec<MenuEntry>) -> Self {
        Self {
            label: label.into(),
            icon,
            action: None,
            submenu: rows,
            destructive: false,
            toggled: None,
            separator: false,
        }
    }

    /// The kind of row the menu draws.
    pub(crate) fn kind(&self) -> Kind {
        if self.separator {
            Kind::Separator
        } else if let Some(on) = self.toggled {
            Kind::Toggle(on)
        } else if self.action.is_none() && !self.submenu.is_empty() {
            Kind::Submenu
        } else {
            Kind::Action
        }
    }
}

/// Turns on the radio row at `index` of `rows` and turns off the other radio rows of its group,
/// the rows between the separators around it.
pub(super) fn choose_radio(rows: &mut [MenuEntry], index: usize) {
    let is_radio = |row: &MenuEntry| {
        matches!(
            row.action,
            Some(MenuAction::TrayMenuItem { radio: true, .. })
        )
    };
    let start = rows[..index.min(rows.len())]
        .iter()
        .rposition(|row| row.separator)
        .map_or(0, |separator| separator + 1);
    let end = rows
        .iter()
        .skip(index)
        .position(|row| row.separator)
        .map_or(rows.len(), |offset| index + offset);
    for (offset, row) in rows[start..end].iter_mut().enumerate() {
        if is_radio(row) && row.toggled.is_some() {
            row.toggled = Some(start + offset == index);
        }
    }
}

/// `rows` with groups separated by hairlines: empty groups drop out, and no separator starts,
/// ends or doubles up.
pub(crate) fn grouped(groups: impl IntoIterator<Item = Vec<MenuEntry>>) -> Vec<MenuEntry> {
    let mut rows = Vec::new();
    for group in groups.into_iter().filter(|group| !group.is_empty()) {
        if !rows.is_empty() {
            rows.push(MenuEntry::separator());
        }
        rows.extend(group);
    }
    rows
}

/// An open menu at one depth.
pub(crate) struct MenuState {
    /// Identifies this menu across replacement churn; never reused.
    pub(crate) id: u64,
    pub(crate) display: DisplayId,
    pub(crate) rows: Vec<MenuEntry>,
    pub(crate) selected: Option<usize>,
    /// Whether the selection came from the keyboard, which outlines the highlight.
    pub(crate) keyboard: bool,
    /// First row shown; menus taller than the work area scroll.
    pub(crate) scroll: usize,
    /// Output-local panel rectangle, the parent of submenu placement.
    pub(crate) panel: Rect,
    /// The surface around the panel, with room for its shadow when shaped.
    pub(crate) placement: PopupSurface,
    /// Whether the panel has rounded corners, a shadow and a shaped blur.
    pub(crate) shaped: bool,
    pub(crate) surface: SurfaceId,
    pub(crate) hovered: Option<usize>,
    pub(crate) pressed: Option<(PointerButton, usize)>,
    /// Each row's highlight and switch, moving between frames.
    pub(crate) motion: menu::Motion,
}

impl MenuState {
    /// Where the rows sit in the panel under `theme`.
    pub(super) fn layout(&self, theme: &Theme) -> menu::Layout {
        menu::Layout::new(
            theme,
            self.rows.iter().map(MenuEntry::kind),
            self.panel.width,
            self.panel.height,
            self.scroll,
        )
    }

    /// The row at surface-local `(x, y)`.
    fn hit_row(&self, x: f32, y: f32, theme: &Theme) -> Option<usize> {
        let panel = self.placement.panel;
        self.layout(theme).row_at(
            x - thornyui::geometry::coordinate(panel.x),
            y - thornyui::geometry::coordinate(panel.y),
        )
    }

    /// Moves the pointer onto row `hit`, or onto none: blank space in the panel or outside it.
    ///
    /// The pointer's selection follows it, while one made with the keyboard stays until the
    /// pointer reaches a row. Returns whether the menu has to repaint.
    fn point_at(&mut self, hit: Option<usize>) -> bool {
        let before = (self.hovered, self.selected, self.keyboard);
        self.hovered = hit;
        if hit.is_some() || !self.keyboard {
            self.selected = hit;
            self.keyboard = false;
        }
        before != (self.hovered, self.selected, self.keyboard)
    }
}

/// Where a root menu appears.
#[derive(Clone, Copy)]
pub(crate) enum MenuAnchor {
    /// Above this taskbar control, lined up with its inline-start edge.
    Control(Rect),
    /// Above a floating panel whose top sits at `above_y`, lined up with `anchor`'s inline-start
    /// edge so the menu does not cover the panel beneath it.
    Above { anchor: Rect, above_y: u32 },
    /// Above the taskbar, starting at this output-local x in the reading direction.
    Taskbar(u32),
    /// Starting at this output-local point in the reading direction, for menus inside Start.
    Point(u32, u32),
}

impl Shell {
    pub(crate) fn close_all_menus(&mut self, cx: &mut ShellContext<'_>) {
        for menu in std::mem::take(&mut self.menus) {
            self.dismiss_surface(menu.surface, cx);
        }
    }

    /// Closes the menus from `level` down; each surface runs its own close transition.
    pub(crate) fn close_menu_level(&mut self, level: usize, cx: &mut ShellContext<'_>) {
        while self.menus.len() > level {
            if let Some(menu) = self.menus.pop() {
                self.dismiss_surface(menu.surface, cx);
            }
        }
        cx.mark_all_dirty();
    }

    /// The depth of the open menu `id`, or `None` once it has closed.
    pub(crate) fn menu_level(&self, id: u64) -> Option<usize> {
        self.menus.iter().position(|menu| menu.id == id)
    }

    pub(crate) fn show_menu(
        &mut self,
        display: DisplayId,
        rows: Vec<MenuEntry>,
        anchor: MenuAnchor,
        cx: &mut ShellContext<'_>,
    ) {
        self.close_picker(cx);
        let Some(work_area) = self.work_area(display, cx) else {
            return;
        };
        self.hide_bar_tooltip(cx);
        self.close_all_menus(cx);
        let rows: Vec<MenuEntry> = rows.into_iter().take(MAX_MENU_ROWS).collect();
        let (width, height) = self.menu_size(&rows, cx);
        let rtl = self.theme.is_rtl();
        let start_at = |x: u32| if rtl { x.saturating_sub(width) } else { x };
        let panel = match anchor {
            MenuAnchor::Control(rect) => layout::menu_above(
                work_area,
                layout::anchored_x(rect, width, self.locale.direction),
                width,
                height,
            ),
            MenuAnchor::Above { anchor, above_y } => layout::menu_above_y(
                work_area,
                layout::anchored_x(anchor, width, self.locale.direction),
                above_y,
                width,
                height,
            ),
            MenuAnchor::Taskbar(x) => layout::menu_above(work_area, start_at(x), width, height),
            MenuAnchor::Point(x, y) => layout::menu_at(work_area, start_at(x), y, width, height),
        };
        self.open_menu_window(display, panel, rows, 0, cx);
    }

    /// The panel size that fits `rows` at the current text size, before the work area limits it.
    fn menu_size(&self, rows: &[MenuEntry], cx: &mut ShellContext<'_>) -> (u32, u32) {
        let items = self.menu_items(rows, 1.0);
        let width = menu::width(&self.theme, cx.text_mut(), &items);
        let natural = menu::Layout::new(
            &self.theme,
            rows.iter().map(MenuEntry::kind),
            width,
            u32::MAX,
            0,
        );
        natural.size()
    }

    fn open_menu_window(
        &mut self,
        display: DisplayId,
        panel: Rect,
        rows: Vec<MenuEntry>,
        level: usize,
        cx: &mut ShellContext<'_>,
    ) {
        self.close_menu_level(level, cx);
        let id = self.next_menu_id;
        self.next_menu_id = self.next_menu_id.saturating_add(1);
        // Menus round their corners and cast a shadow when Start and the picker do: rounded
        // corners leave transparent pixels, which only a shaped blur keeps clear.
        let shaped = self.shaped_panels() && self.theme.transparency != Transparency::Opaque;
        let margin = if shaped { SHADOW_MARGIN } else { 0 };
        let (output_width, output_height) = self
            .output_size(display, cx)
            .unwrap_or((panel.right(), panel.bottom()));
        let placement = layout::popup_surface(panel, margin, output_width, output_height);
        let radius = if shaped {
            thornyui::theme::PANEL_RADIUS
        } else {
            0
        };
        let surface = cx.open_layer(popup_layer_spec(
            display,
            MENU_NAMESPACE,
            placement.surface,
            LayerKeyboard::Exclusive,
            Some(rounded_rect_region(placement.panel, radius)),
            self.strings().a11y_menu.clone(),
            true,
            true,
        ));
        self.surface_roles.insert(surface, SurfaceRole::Menu(id));
        let applications: Vec<String> = rows
            .iter()
            .filter_map(|row| match &row.icon {
                RowIcon::App(name) => Some(name.clone()),
                _ => None,
            })
            .collect();
        if !applications.is_empty() {
            let scale = self.panels.get(&display).map_or(1.0, |panel| panel.scale);
            self.queue_icons(applications, MENU_APP_ICON, scale, cx);
        }
        self.menus.push(MenuState {
            id,
            display,
            rows,
            selected: None,
            keyboard: false,
            scroll: 0,
            panel,
            placement,
            shaped,
            surface,
            hovered: None,
            pressed: None,
            motion: menu::Motion::new(Instant::now(), self.preferences.reduced_motion),
        });
    }

    /// Opens the context menu of `key`'s taskbar group.
    pub(crate) fn open_group_menu(
        &mut self,
        display: DisplayId,
        key: &GroupKey,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(group) = self.group(display, key).cloned() else {
            return;
        };
        let anchor = self.panels.get(&display).and_then(|panel| {
            let index = panel
                .groups
                .iter()
                .position(|candidate| candidate.key == *key)?;
            panel.bar.target_of(index)
        });
        let rows = self.group_menu_rows(&group);
        if rows.is_empty() {
            return;
        }
        let anchor = anchor.map_or(MenuAnchor::Taskbar(8), MenuAnchor::Control);
        self.show_menu(display, rows, anchor, cx);
    }

    /// Opens the taskbar's own menu above the taskbar at output-local `x`.
    pub(crate) fn open_taskbar_menu(
        &mut self,
        display: DisplayId,
        x: u32,
        cx: &mut ShellContext<'_>,
    ) {
        let rows = self.taskbar_menu_rows();
        self.show_menu(display, rows, MenuAnchor::Taskbar(x), cx);
    }

    /// The rows of the taskbar's own menu.
    fn taskbar_menu_rows(&self) -> Vec<MenuEntry> {
        taskbar_menu_rows(self.strings(), &self.preferences, &self.catalog)
    }

    /// The context menu rows of `group`; unavailable actions are omitted.
    ///
    /// Application actions come first, then the window actions, then closing, each group set
    /// apart by a hairline.
    fn group_menu_rows(&self, group: &TaskGroup) -> Vec<MenuEntry> {
        let (windows, closing) = self.window_menu_rows(group);
        grouped([self.application_rows(group), windows, closing])
    }

    /// `group`'s application rows: launching or opening another window, and its taskbar pin.
    fn application_rows(&self, group: &TaskGroup) -> Vec<MenuEntry> {
        let key = &group.key;
        let strings = std::sync::Arc::clone(&self.locale.strings);
        let mut application = Vec::new();
        let Some(desktop_id) = &group.desktop_id else {
            return application;
        };
        if group.missing_entry {
            application.extend(missing_pin_rows(
                &strings,
                desktop_id,
                &self.catalog,
                &self.preferences.taskbar_pins,
            ));
            return application;
        }
        let single = self
            .catalog
            .find(desktop_id)
            .is_some_and(|application| application.single_main_window);
        if group.windows.is_empty() {
            application.push(MenuEntry::action(
                strings.launch.clone(),
                icons::LAUNCH,
                MenuAction::Launch(desktop_id.clone()),
            ));
        } else if !single {
            application.push(MenuEntry::action(
                strings.new_window.clone(),
                icons::NEW_WINDOW,
                MenuAction::NewInstance(key.clone()),
            ));
        }
        let (pin_label, pin_icon) = if self.pinned_to_taskbar(desktop_id) {
            (strings.unpin_from_taskbar.clone(), icons::UNPIN)
        } else {
            (strings.pin_to_taskbar.clone(), icons::PIN)
        };
        application.push(MenuEntry::action(
            pin_label,
            pin_icon,
            MenuAction::ToggleTaskbarPin(desktop_id.clone()),
        ));
        application
    }

    /// Opens `window`'s menu at output-local `(x, y)`, for a right click on its title bar: the
    /// taskbar's rows for its application and for that one window, and a switch that keeps it
    /// on top.
    pub(crate) fn open_window_menu(
        &mut self,
        display: DisplayId,
        window: u64,
        (x, y): (i32, i32),
        cx: &mut ShellContext<'_>,
    ) {
        let Some(target) = self.window(window).cloned() else {
            return;
        };
        let group = self
            .panels
            .get(&display)
            .into_iter()
            .chain(self.panels.values())
            .flat_map(|panel| &panel.groups)
            .find(|group| group.windows.contains(&window))
            .cloned();
        let application = group
            .as_ref()
            .map(|group| self.application_rows(group))
            .unwrap_or_default();
        let (mut rows, closing) = self.single_window_rows(&target);
        rows.push(MenuEntry {
            toggled: Some(target.always_on_top),
            ..MenuEntry::action(
                self.strings().always_on_top.clone(),
                icons::ON_TOP,
                MenuAction::ToggleAlwaysOnTop(window),
            )
        });
        let rows = grouped([application, rows, closing]);
        let point = (u32::try_from(x).unwrap_or(0), u32::try_from(y).unwrap_or(0));
        self.show_menu(display, rows, MenuAnchor::Point(point.0, point.1), cx);
    }

    /// The rows acting on one window, and the row closing it.
    fn single_window_rows(
        &self,
        window: &floaters_ipc::Window,
    ) -> (Vec<MenuEntry>, Vec<MenuEntry>) {
        let strings = &self.locale.strings;
        let mut rows = Vec::new();
        if !window.minimized {
            rows.push(MenuEntry::action(
                strings.minimize.clone(),
                icons::MINIMIZE,
                MenuAction::Minimize(window.id),
            ));
        }
        let (label, icon) = if window.placement == "maximized" {
            (strings.restore.clone(), icons::RESTORE)
        } else {
            (strings.maximize.clone(), icons::MAXIMIZE)
        };
        rows.push(MenuEntry::action(
            label,
            icon,
            MenuAction::ToggleMaximize(window.id),
        ));
        if window.placement == "snapped" && !window.minimized {
            rows.push(MenuEntry::action(
                strings.untile.clone(),
                icons::RESTORE,
                MenuAction::Untile(window.id),
            ));
        }
        let closing = vec![
            MenuEntry::action(
                strings.close.clone(),
                icons::CLOSE,
                MenuAction::Close(window.id),
            )
            .destructive(),
        ];
        (rows, closing)
    }

    /// The rows acting on `group`'s windows, and the rows closing them: one window directly,
    /// several through a submenu.
    fn window_menu_rows(&self, group: &TaskGroup) -> (Vec<MenuEntry>, Vec<MenuEntry>) {
        let key = &group.key;
        let strings = std::sync::Arc::clone(&self.locale.strings);
        let mut rows = Vec::new();
        let mut closing = Vec::new();
        match group.windows.as_slice() {
            [] => {}
            [window] => {
                if let Some(target) = self.window(*window) {
                    (rows, closing) = self.single_window_rows(target);
                }
            }
            windows => {
                let named: Vec<MenuEntry> = windows
                    .iter()
                    .filter_map(|window| {
                        let target = self.window(*window)?;
                        let name = if target.title.is_empty() {
                            target.app_id.clone()
                        } else {
                            target.title.clone()
                        };
                        Some(MenuEntry {
                            icon: RowIcon::App(crate::switcher::icons::window_icon(target, None)),
                            ..MenuEntry::plain(
                                thornyui::text::single_line(&name),
                                MenuAction::Activate(*window),
                            )
                        })
                    })
                    .collect();
                rows.push(MenuEntry::submenu(
                    Strings::fill(
                        &strings.windows_count,
                        &[("count", &windows.len().to_string())],
                    ),
                    RowIcon::Icon(icons::WINDOWS),
                    named,
                ));
                closing.push(
                    MenuEntry::action(
                        strings.close_all.clone(),
                        icons::CLOSE,
                        MenuAction::CloseAll(key.clone()),
                    )
                    .destructive(),
                );
            }
        }
        (rows, closing)
    }

    /// Opens the list of overflowed groups.
    pub(crate) fn open_overflow_menu(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let Some(panel) = self.panels.get(&display) else {
            return;
        };
        let Some(overflow) = panel.bar.overflow else {
            return;
        };
        let rows: Vec<MenuEntry> = panel
            .bar
            .overflowed
            .iter()
            .filter_map(|index| panel.groups.get(*index))
            .map(|group| MenuEntry {
                submenu: self.group_menu_rows(group),
                icon: RowIcon::App(group.icon.clone()),
                ..MenuEntry::plain(group.name.clone(), MenuAction::Group(group.key.clone()))
            })
            .collect();
        if rows.is_empty() {
            return;
        }
        self.show_menu(display, rows, MenuAnchor::Control(overflow), cx);
    }

    /// Opens the context menu for a Start item.
    pub(crate) fn open_start_menu(
        &mut self,
        display: DisplayId,
        rows: Vec<MenuEntry>,
        (x, y): (u32, u32),
        cx: &mut ShellContext<'_>,
    ) {
        if !rows.is_empty() {
            self.show_menu(display, rows, MenuAnchor::Point(x, y), cx);
        }
    }

    /// Moves the keyboard selection to `next`, scrolling it into view.
    fn menu_select(&mut self, level: usize, next: Option<usize>, cx: &mut ShellContext<'_>) {
        let theme = self.theme.clone();
        let Some(menu) = self.menus.get_mut(level) else {
            return;
        };
        let Some(next) = next else {
            return;
        };
        menu.selected = Some(next);
        menu.keyboard = true;
        menu.scroll = menu.layout(&theme).revealing(next);
        cx.mark_dirty(menu.surface);
    }

    fn menu_move(&mut self, level: usize, delta: isize, cx: &mut ShellContext<'_>) {
        let Some(menu) = self.menus.get(level) else {
            return;
        };
        let next = menu.layout(&self.theme).step(menu.selected, delta);
        self.menu_select(level, next, cx);
    }

    fn menu_edge(&mut self, level: usize, last: bool, cx: &mut ShellContext<'_>) {
        let Some(menu) = self.menus.get(level) else {
            return;
        };
        let next = menu.layout(&self.theme).edge(last);
        self.menu_select(level, next, cx);
    }

    /// Scrolls a menu taller than the work area by one row.
    fn menu_scroll(&mut self, level: usize, down: bool, cx: &mut ShellContext<'_>) {
        let theme = self.theme.clone();
        if let Some(menu) = self.menus.get_mut(level) {
            let furthest = menu.layout(&theme).max_scroll();
            menu.scroll = if down {
                menu.scroll.saturating_add(1).min(furthest)
            } else {
                menu.scroll.saturating_sub(1)
            };
            cx.mark_dirty(menu.surface);
        }
    }

    /// Opens the submenu of the row at `index`, if it has one.
    pub(crate) fn menu_open_submenu(
        &mut self,
        level: usize,
        index: usize,
        cx: &mut ShellContext<'_>,
    ) {
        let Some((display, panel, row, submenu)) = self.menus.get(level).and_then(|menu| {
            let entry = menu.rows.get(index)?;
            let row = menu.layout(&self.theme).row(index)?;
            (!entry.submenu.is_empty())
                .then(|| (menu.display, menu.panel, row, entry.submenu.clone()))
        }) else {
            return;
        };
        let work_area = self.work_area(display, cx).unwrap_or(panel);
        let rows: Vec<MenuEntry> = submenu.into_iter().take(MAX_MENU_ROWS).collect();
        let size = self.menu_size(&rows, cx);
        // The submenu's first row lines up with the row that opened it.
        let row_top = layout::whole_pixels(row.y - menu::PADDING);
        let submenu = layout::submenu_beside(
            work_area,
            panel,
            panel.y + row_top,
            size,
            self.locale.direction,
        );
        self.open_menu_window(display, submenu, rows, level + 1, cx);
    }

    /// Runs the row at `index` in menu `level`, or opens its submenu.
    ///
    /// A toggle row flips in place: the menu stays open, its switch slides over, and a click
    /// anywhere else closes it. Every other action closes the menus first.
    pub(crate) fn menu_activate(&mut self, level: usize, index: usize, cx: &mut ShellContext<'_>) {
        let Some((display, action, toggled)) = self.menus.get(level).and_then(|menu| {
            let row = menu.rows.get(index)?;
            Some((menu.display, row.action.clone(), row.toggled))
        }) else {
            return;
        };
        let Some(action) = action else {
            self.menu_open_submenu(level, index, cx);
            return;
        };
        let Some(on) = toggled else {
            self.close_all_menus(cx);
            self.run_menu_action(display, action, cx);
            return;
        };
        self.close_menu_level(level + 1, cx);
        match action {
            MenuAction::Toggle(setting) => {
                self.run_menu_action(display, action, cx);
                self.refresh_setting_rows(setting, cx);
            }
            MenuAction::TrayMenuItem { address, id, radio } => {
                // The application flips its own state; the row shows the change right away.
                self.click_tray_menu_item(address, id);
                if let Some(menu) = self.menus.get_mut(level) {
                    if radio {
                        choose_radio(&mut menu.rows, index);
                    } else if let Some(row) = menu.rows.get_mut(index) {
                        row.toggled = Some(!on);
                    }
                    cx.mark_dirty(menu.surface);
                }
            }
            action => {
                self.run_menu_action(display, action, cx);
                if let Some(menu) = self.menus.get_mut(level)
                    && let Some(row) = menu.rows.get_mut(index)
                {
                    row.toggled = Some(!on);
                    cx.mark_dirty(menu.surface);
                }
            }
        }
    }

    /// Shows `setting`'s current state in every open menu row that toggles it.
    fn refresh_setting_rows(&mut self, setting: Setting, cx: &mut ShellContext<'_>) {
        let on = setting.is_on(&self.preferences);
        for menu in &mut self.menus {
            for row in &mut menu.rows {
                if row.action == Some(MenuAction::Toggle(setting)) {
                    row.toggled = Some(on);
                }
            }
            cx.mark_dirty(menu.surface);
        }
    }

    /// Moves the menus open on `display` down by `dy` logical pixels, or up for a negative
    /// one, so they stay beside a taskbar that changed height under them.
    pub(crate) fn shift_menus(&mut self, display: DisplayId, dy: i64, cx: &mut ShellContext<'_>) {
        let output = self.output_size(display, cx);
        for menu in self.menus.iter_mut().filter(|menu| menu.display == display) {
            let y = (i64::from(menu.panel.y) + dy).max(0);
            menu.panel.y = u32::try_from(y).unwrap_or(menu.panel.y);
            let margin = if menu.shaped { SHADOW_MARGIN } else { 0 };
            let (width, height) = output.unwrap_or((menu.panel.right(), menu.panel.bottom()));
            menu.placement = layout::popup_surface(menu.panel, margin, width, height);
            cx.place_layer(menu.surface, menu.placement.surface);
        }
    }

    fn run_menu_action(
        &mut self,
        display: DisplayId,
        action: MenuAction,
        cx: &mut ShellContext<'_>,
    ) {
        match action {
            MenuAction::Launch(desktop_id) if self.start.is_some() => {
                self.launch_from_start(&desktop_id, cx);
            }
            MenuAction::Launch(desktop_id) => self.launch_desktop(&desktop_id, cx),
            MenuAction::NewInstance(key) => self.group_new_instance(display, &key, cx),
            MenuAction::ToggleTaskbarPin(desktop_id) => self.toggle_taskbar_pin(&desktop_id, cx),
            MenuAction::ReplacePin {
                missing,
                replacement,
            } => self.replace_taskbar_pin(missing, replacement, cx),
            MenuAction::PinToStart(desktop_id) => self.pin_to_start(desktop_id, cx),
            MenuAction::RemoveFromStart(desktop_id) => self.remove_from_start(&desktop_id, cx),
            MenuAction::Activate(window) => {
                if self.window(window).is_some() {
                    self.window_action(WindowAction::Activate, Some(window), cx);
                }
            }
            MenuAction::Minimize(window) => {
                self.window_action(WindowAction::Minimize, Some(window), cx);
            }
            MenuAction::ToggleMaximize(window) => {
                self.window_action(WindowAction::Maximize, Some(window), cx);
            }
            MenuAction::Untile(window) => {
                // Restoring a window that already floats would minimize it.
                if self
                    .window(window)
                    .is_some_and(|window| window.placement == "snapped" && !window.minimized)
                {
                    self.window_action(WindowAction::Restore, Some(window), cx);
                }
            }
            MenuAction::ToggleAlwaysOnTop(window) => {
                self.window_action(WindowAction::AlwaysOnTop, Some(window), cx);
            }
            MenuAction::Close(window) => self.window_action(WindowAction::Close, Some(window), cx),
            MenuAction::CloseAll(key) => {
                if let Some(group) = self.group(display, &key).cloned() {
                    for window in group.windows {
                        self.window_action(WindowAction::Close, Some(window), cx);
                    }
                }
            }
            MenuAction::Group(key) => self.group_click(display, &key, cx),
            MenuAction::TileAction(action) => self.tile_action(action, cx),
            MenuAction::Toggle(setting) => self.edit_preferences(
                |preferences| setting.set(preferences, !setting.is_on(preferences)),
                cx,
            ),
            action @ (MenuAction::TrayActivate(_)
            | MenuAction::TrayMenuItem { .. }
            | MenuAction::TrayPin(_)
            | MenuAction::TrayUnpin(_)) => self.run_tray_action(action, cx),
        }
    }

    pub(crate) fn menu_key(&mut self, level: usize, event: &KeyEvent, cx: &mut ShellContext<'_>) {
        // The submenu side follows the reading direction, and so do the arrows toward it.
        let (open_key, back_key) = if self.theme.is_rtl() {
            ("left", "right")
        } else {
            ("right", "left")
        };
        match event.key {
            "escape" => self.close_menu_level(level, cx),
            back if back == back_key && level > 0 => self.close_menu_level(level, cx),
            open if open == open_key => {
                if let Some(selected) = self.menus.get(level).and_then(|menu| menu.selected) {
                    self.menu_open_submenu(level, selected, cx);
                }
            }
            "up" => self.menu_move(level, -1, cx),
            "down" => self.menu_move(level, 1, cx),
            "home" => self.menu_edge(level, false, cx),
            "end" => self.menu_edge(level, true, cx),
            "enter" => {
                if let Some(selected) = self.menus.get(level).and_then(|menu| menu.selected) {
                    self.menu_activate(level, selected, cx);
                }
            }
            "f10" if event.modifiers.shift => {
                if let Some(selected) = self.menus.get(level).and_then(|menu| menu.selected) {
                    self.menu_open_submenu(level, selected, cx);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn menu_pointer(
        &mut self,
        level: usize,
        event: PointerEvent,
        cx: &mut ShellContext<'_>,
    ) {
        let theme = self.theme.clone();
        match event {
            PointerEvent::Enter { x, y } | PointerEvent::Motion { x, y } => {
                if let Some(menu) = self.menus.get_mut(level) {
                    let hit = menu.hit_row(x, y, &theme);
                    if menu.point_at(hit) {
                        cx.mark_dirty(menu.surface);
                    }
                }
            }
            PointerEvent::Leave => {
                if let Some(menu) = self.menus.get_mut(level)
                    && menu.point_at(None)
                {
                    cx.mark_dirty(menu.surface);
                }
            }
            PointerEvent::Press { button, x, y } => {
                if let Some(menu) = self.menus.get_mut(level) {
                    menu.pressed = menu.hit_row(x, y, &theme).map(|idx| (button, idx));
                    cx.mark_dirty(menu.surface);
                }
            }
            PointerEvent::Release { button, x, y } => {
                let release = self.menus.get_mut(level).and_then(|menu| {
                    let (pressed_button, index) = menu.pressed.take()?;
                    cx.mark_dirty(menu.surface);
                    if pressed_button != button {
                        return None;
                    }
                    let current = menu.hit_row(x, y, &theme)?;
                    (current == index).then_some(index)
                });
                if let Some(index) = release {
                    match button {
                        PointerButton::Left => self.menu_activate(level, index, cx),
                        PointerButton::Right => self.menu_open_submenu(level, index, cx),
                        PointerButton::Middle => {}
                    }
                }
            }
            PointerEvent::Scroll(scroll) => {
                if let Some(down) = scroll.down() {
                    self.menu_scroll(level, down, cx);
                }
            }
        }
    }
}

/// Index of the first card on the picker's last page, so that page is as full as whole rows allow.
pub(super) fn last_page_start(windows: usize, columns: usize, capacity: usize) -> usize {
    let columns = columns.max(1);
    windows.saturating_sub(capacity).div_ceil(columns) * columns
}

/// The desktop entry the taskbar menu's "Display settings" row launches.
pub(super) const DISPLAY_SETTINGS: &str = "floaters-display-settings";

/// The rows of the taskbar's own menu: its settings, then "Display settings" when that app is
/// installed.
pub(super) fn taskbar_menu_rows(
    strings: &Strings,
    preferences: &Preferences,
    catalog: &Catalog,
) -> Vec<MenuEntry> {
    let settings = Setting::TASKBAR
        .iter()
        .map(|&setting| MenuEntry::setting(setting, strings, preferences))
        .collect();
    let apps = catalog
        .find(DISPLAY_SETTINGS)
        .map(|_| {
            MenuEntry::action(
                strings.display_settings.clone(),
                icons::DISPLAY,
                MenuAction::Launch(DISPLAY_SETTINGS.to_owned()),
            )
        })
        .into_iter()
        .collect();
    grouped([settings, apps])
}

/// The rows of a pinned application whose desktop entry is gone: replace it or remove it.
///
/// Launching is omitted because there is nothing to launch. Replacements offer installed
/// applications that are not already pinned, so a replacement keeps the pin's position.
pub(super) fn missing_pin_rows(
    strings: &Strings,
    desktop_id: &str,
    catalog: &Catalog,
    pinned: &[String],
) -> Vec<MenuEntry> {
    let replacements: Vec<MenuEntry> = catalog
        .applications()
        .iter()
        .filter(|application| !pinned.contains(&application.id))
        .take(MAX_MENU_ROWS)
        .map(|application| {
            MenuEntry::plain(
                application.name.clone(),
                MenuAction::ReplacePin {
                    missing: desktop_id.to_owned(),
                    replacement: application.id.clone(),
                },
            )
        })
        .collect();
    let mut rows = Vec::new();
    if !replacements.is_empty() {
        rows.push(MenuEntry::submenu(
            strings.replace_missing.clone(),
            RowIcon::Icon(icons::REPLACE),
            replacements,
        ));
    }
    rows.push(MenuEntry::action(
        strings.remove_missing.clone(),
        icons::TRASH,
        MenuAction::ToggleTaskbarPin(desktop_id.to_owned()),
    ));
    rows
}
