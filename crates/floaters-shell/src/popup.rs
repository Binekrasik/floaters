//! Context menus and the taskbar window picker.
//!
//! The shell holds at most one menu chain or one picker. Actions resolve against the current
//! snapshot when they run, so a stale row can only reach a window that still exists.
mod view;

pub(crate) use view::rounded_rect_region;
use view::{BarTooltipView, MenuView, PickerView};

use crate::{
    catalog::Catalog,
    groups::{GroupKey, TaskGroup},
    layout::{self, CardLayout, PopupSurface, SHADOW_MARGIN},
    locale::Strings,
    shell::{self, Shell},
    start,
    surface_protocols::{self, EffectsOwner, PreviewRequest, SurfaceEffects},
};
use floaters_ipc::{MAX_PREVIEW_CARDS, WindowAction};
use floaters_ui::{
    Glyph, Rect, Theme,
    theme::{GAP, Transparency},
};
use gpui::{
    AccessibleAction, AnyElement, App, AppContext as _, ClickEvent, Context, DisplayId, Entity,
    FocusHandle, KeyDownEvent, Role, ScrollWheelEvent, SharedString, Subscription, Window,
    WindowHandle, WindowKind, WindowOptions, div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    prelude::*,
    px,
};

const MENU_NAMESPACE: &str = "floaters-menu";
pub(crate) const PICKER_NAMESPACE: &str = "floaters-picker";
const MENU_WIDTH: u32 = 248;
/// Rows a menu keeps; the overflow list must hold every group a bounded snapshot can produce.
const MAX_MENU_ROWS: usize = 512;
const TOOLTIP_NAMESPACE: &str = "floaters-tooltip";
const TOOLTIP_PADDING: u32 = 8;
/// Delay before a taskbar control shows its tooltip.
pub(crate) const TOOLTIP_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
/// Delay before a hover opens a group's preview panel.
pub(crate) const HOVER_OPEN: std::time::Duration = std::time::Duration::from_millis(350);
/// Travel allowance from a taskbar button into its picker.
pub(crate) const HOVER_TRAVEL: std::time::Duration = std::time::Duration::from_millis(200);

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
    Close(u64),
    CloseAll(GroupKey),
    Group(GroupKey),
    TileAction(start::TileAction),
}

/// One menu row and its optional submenu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuEntry {
    pub(crate) label: String,
    pub(crate) glyph: Option<Glyph>,
    pub(crate) action: Option<MenuAction>,
    pub(crate) submenu: Vec<MenuEntry>,
    pub(crate) destructive: bool,
}

impl MenuEntry {
    fn new(label: impl Into<String>, glyph: Option<Glyph>, action: MenuAction) -> Self {
        Self {
            label: label.into(),
            glyph,
            action: Some(action),
            submenu: Vec::new(),
            destructive: false,
        }
    }

    pub(crate) fn action(label: impl Into<String>, glyph: Glyph, action: MenuAction) -> Self {
        Self::new(label, Some(glyph), action)
    }

    pub(crate) fn plain(label: impl Into<String>, action: MenuAction) -> Self {
        Self::new(label, None, action)
    }

    fn destructive(mut self) -> Self {
        self.destructive = true;
        self
    }

    fn submenu(label: impl Into<String>, rows: Vec<MenuEntry>) -> Self {
        Self {
            label: label.into(),
            glyph: None,
            action: None,
            submenu: rows,
            destructive: false,
        }
    }
}

/// An open menu at one depth.
pub(crate) struct MenuState {
    /// Identifies this menu across deferred window opens and closes; never reused.
    pub(crate) id: u64,
    pub(crate) display: DisplayId,
    pub(crate) rows: Vec<MenuEntry>,
    pub(crate) selected: Option<usize>,
    /// Whether the selection came from the keyboard, which draws the focus outline.
    keyboard: bool,
    /// First row shown; menus taller than the work area scroll.
    scroll: usize,
    /// Output-local panel position, parent of submenu placement.
    panel: Rect,
    window: Option<WindowHandle<MenuView>>,
}

impl MenuState {
    /// Rows that fit in the panel at `row_height`, at least one.
    fn visible_rows(&self, row_height: u32) -> usize {
        usize::try_from(self.panel.height.saturating_sub(GAP) / row_height.max(1))
            .unwrap_or(1)
            .max(1)
    }

    /// The largest scroll position that still fills the panel.
    fn max_scroll(&self, row_height: u32) -> usize {
        self.rows
            .len()
            .saturating_sub(self.visible_rows(row_height))
    }
}

/// The tooltip shown above a taskbar control.
pub(crate) struct BarTooltip {
    generation: u64,
    text: SharedString,
    window: Option<WindowHandle<BarTooltipView>>,
}

/// The window picker's state.
pub(crate) struct PickerState {
    pub(crate) display: DisplayId,
    pub(crate) group: GroupKey,
    /// Windows shown, in group order.
    pub(crate) windows: Vec<u64>,
    pub(crate) selected: usize,
    /// True when opened by a click or key press, which keeps it open and takes keyboard focus.
    pub(crate) pinned: bool,
    /// Index in `windows` of the first card shown; small outputs page through the rest.
    first_visible: usize,
    columns: usize,
    capacity: usize,
    /// Whether this surface carries a shadow margin and shaped blur; fixed for its lifetime.
    shaped: bool,
    work_area: Rect,
    anchor_x: u32,
    pub(crate) placement: PopupSurface,
    pub(crate) cards: Vec<CardLayout>,
    /// Identifies this picker across deferred window opens and closes; never reused.
    session: u64,
    window: Option<WindowHandle<PickerView>>,
    pub(crate) pointer_inside: bool,
}

/// Where a root menu appears.
#[derive(Clone, Copy)]
pub(crate) enum MenuAnchor {
    /// Above the taskbar at this output-local x, for taskbar menus.
    Taskbar(u32),
    /// Top-left at this output-local point, for menus inside Start.
    Point(u32, u32),
}

impl Shell {
    /// The display of any open popup, for reconciling removed outputs.
    pub(crate) fn popup_display(&self) -> Option<DisplayId> {
        self.menus
            .first()
            .map(|menu| menu.display)
            .or_else(|| self.picker.as_ref().map(|picker| picker.display))
    }

    /// Closes every menu, picker and tooltip; the compositor runs each close transition.
    pub(crate) fn dismiss_all_popups(&mut self, cx: &mut Context<'_, Self>) {
        self.hide_bar_tooltip(cx);
        self.close_all_menus(cx);
        self.close_picker(cx);
    }

    fn close_all_menus(&mut self, cx: &mut Context<'_, Self>) {
        for menu in std::mem::take(&mut self.menus) {
            if let Some(window) = menu.window {
                self.dismiss_window(window, cx);
            }
        }
    }

    /// Closes the menus from `level` down; each surface runs its own close transition.
    fn close_menu_level(&mut self, level: usize, cx: &mut Context<'_, Self>) {
        while self.menus.len() > level {
            if let Some(menu) = self.menus.pop()
                && let Some(window) = menu.window
            {
                self.dismiss_window(window, cx);
            }
        }
        cx.notify();
    }

    /// The depth of the open menu `id`, or `None` once it has closed.
    pub(crate) fn menu_level(&self, id: u64) -> Option<usize> {
        self.menus.iter().position(|menu| menu.id == id)
    }

    /// Drops state for popup windows the compositor or user closed.
    pub(crate) fn popup_window_closed(
        &mut self,
        window: gpui::WindowId,
        cx: &mut Context<'_, Self>,
    ) {
        if self.menus.iter().any(|menu| {
            menu.window
                .is_some_and(|handle| handle.window_id() == window)
        }) {
            self.close_all_menus(cx);
            cx.notify();
        }
        if self
            .picker
            .as_ref()
            .and_then(|picker| picker.window)
            .is_some_and(|handle| handle.window_id() == window)
        {
            self.picker = None;
            cx.notify();
        }
        if self
            .bar_tooltip
            .as_ref()
            .and_then(|tooltip| tooltip.window)
            .is_some_and(|handle| handle.window_id() == window)
        {
            self.bar_tooltip = None;
        }
    }

    /// Shows `text` above the taskbar control at `anchor`, unless another popup is active.
    ///
    /// `text_width` is the measured label width in logical pixels.
    pub(crate) fn show_bar_tooltip(
        &mut self,
        display: DisplayId,
        text: SharedString,
        anchor: Rect,
        text_width: u32,
        cx: &mut Context<'_, Self>,
    ) {
        self.hide_bar_tooltip(cx);
        if self.picker.is_some() || !self.menus.is_empty() {
            return;
        }
        let Some(work_area) = self.work_area(display, cx) else {
            return;
        };
        let width = text_width.saturating_add(TOOLTIP_PADDING * 2);
        let centered = (anchor.x + anchor.width / 2).saturating_sub(width / 2);
        let surface = layout::menu_above(work_area, centered, width, self.theme.tooltip_height());
        self.next_tooltip = self.next_tooltip.saturating_add(1);
        let generation = self.next_tooltip;
        self.bar_tooltip = Some(BarTooltip {
            generation,
            text,
            window: None,
        });
        let shell = cx.entity();
        cx.defer(move |cx| {
            let current = shell
                .read(cx)
                .bar_tooltip
                .as_ref()
                .is_some_and(|tooltip| tooltip.generation == generation);
            if !current || cx.find_display(display).is_none() {
                return;
            }
            let options = layer_options(
                display,
                TOOLTIP_NAMESPACE,
                surface,
                KeyboardInteractivity::None,
            );
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                window.set_input_region(Some(&[]));
                cx.new(|_| BarTooltipView { shell: view_shell })
            });
            shell.update(cx, |shell, _| match opened {
                Ok(window) => {
                    if let Some(tooltip) = &mut shell.bar_tooltip {
                        tooltip.window = Some(window);
                    }
                }
                Err(error) => {
                    shell.bar_tooltip = None;
                    eprintln!("floaters-shell: open a tooltip: {error:#}");
                }
            });
        });
    }

    pub(crate) fn hide_bar_tooltip(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(tooltip) = self.bar_tooltip.take()
            && let Some(window) = tooltip.window
        {
            shell::remove_window_later(window.into(), cx);
        }
    }

    fn show_menu(
        &mut self,
        display: DisplayId,
        rows: Vec<MenuEntry>,
        anchor: MenuAnchor,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_picker(cx);
        let Some(work_area) = self.work_area(display, cx) else {
            return;
        };
        self.hide_bar_tooltip(cx);
        self.close_all_menus(cx);
        let rows: Vec<MenuEntry> = rows.into_iter().take(MAX_MENU_ROWS).collect();
        let row_height = self.theme.control_height();
        let height = u32::try_from(rows.len()).unwrap_or(1).max(1) * row_height + GAP;
        let width = self.menu_width();
        let panel = match anchor {
            MenuAnchor::Taskbar(x) => layout::menu_above(work_area, x, width, height),
            MenuAnchor::Point(x, y) => {
                let x = if self.theme.is_rtl() {
                    x.saturating_sub(width)
                } else {
                    x
                };
                layout::menu_at(work_area, x, y, width, height)
            }
        };
        self.open_menu_window(display, panel, rows, 0, cx);
    }

    /// A menu's width at the current text size.
    fn menu_width(&self) -> u32 {
        self.theme.scaled_width(MENU_WIDTH)
    }

    fn open_menu_window(
        &mut self,
        display: DisplayId,
        panel: Rect,
        rows: Vec<MenuEntry>,
        level: usize,
        cx: &mut Context<'_, Self>,
    ) {
        self.menus.truncate(level);
        let id = self.next_menu_id;
        self.next_menu_id = self.next_menu_id.saturating_add(1);
        self.menus.push(MenuState {
            id,
            display,
            rows,
            selected: None,
            keyboard: false,
            scroll: 0,
            panel,
            window: None,
        });
        let shell = cx.entity();
        cx.defer(move |cx| {
            // A menu closed before its deferred open must not leave a surface behind.
            let waiting = shell.read(cx).menu_level(id).is_some();
            if !waiting || cx.find_display(display).is_none() {
                return;
            }
            let options = layer_options(
                display,
                MENU_NAMESPACE,
                panel,
                KeyboardInteractivity::Exclusive,
            );
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                cx.new(|cx| MenuView::new(view_shell, id, window, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => match shell.menus.iter_mut().find(|menu| menu.id == id) {
                    Some(menu) => menu.window = Some(window),
                    None => shell::remove_window_later(window.into(), cx),
                },
                Err(error) => {
                    if let Some(level) = shell.menu_level(id) {
                        shell.close_menu_level(level, cx);
                    }
                    eprintln!("floaters-shell: open a menu: {error:#}");
                }
            });
        });
        cx.notify();
    }

    /// Opens the context menu of `key`'s taskbar group.
    pub(crate) fn open_group_menu(
        &mut self,
        display: DisplayId,
        key: &GroupKey,
        cx: &mut Context<'_, Self>,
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
        let direction = self.locale.direction;
        let width = self.menu_width();
        let x = anchor.map_or(8, |rect| layout::anchored_x(rect, width, direction));
        self.show_menu(display, rows, MenuAnchor::Taskbar(x), cx);
    }

    /// The context menu rows of `group`; unavailable actions are omitted.
    fn group_menu_rows(&self, group: &TaskGroup) -> Vec<MenuEntry> {
        let key = &group.key;
        let strings = std::sync::Arc::clone(&self.locale.strings);
        let mut rows = Vec::new();
        if let Some(desktop_id) = &group.desktop_id {
            if group.missing_entry {
                rows.extend(missing_pin_rows(
                    &strings,
                    desktop_id,
                    &self.catalog,
                    &self.preferences.taskbar_pins,
                ));
            } else {
                let single = self
                    .catalog
                    .find(desktop_id)
                    .is_some_and(|application| application.single_main_window);
                if group.windows.is_empty() {
                    rows.push(MenuEntry::action(
                        strings.launch.clone(),
                        Glyph::Start,
                        MenuAction::Launch(desktop_id.clone()),
                    ));
                } else if !single {
                    rows.push(MenuEntry::action(
                        strings.new_window.clone(),
                        Glyph::Plus,
                        MenuAction::NewInstance(key.clone()),
                    ));
                }
                let (pin_label, pin_glyph) = if self.pinned_to_taskbar(desktop_id) {
                    (strings.unpin_from_taskbar.clone(), Glyph::Unpin)
                } else {
                    (strings.pin_to_taskbar.clone(), Glyph::Pin)
                };
                rows.push(MenuEntry::action(
                    pin_label,
                    pin_glyph,
                    MenuAction::ToggleTaskbarPin(desktop_id.clone()),
                ));
            }
        }
        rows.extend(self.window_menu_rows(group));
        rows
    }

    /// The rows acting on `group`'s windows: one window directly, several through a submenu.
    fn window_menu_rows(&self, group: &TaskGroup) -> Vec<MenuEntry> {
        let key = &group.key;
        let strings = std::sync::Arc::clone(&self.locale.strings);
        let mut rows = Vec::new();
        match group.windows.as_slice() {
            [] => {}
            [window] => {
                let window = *window;
                let snapshot_window = self.window(window).cloned();
                if snapshot_window.as_ref().is_some_and(|w| !w.minimized) {
                    rows.push(MenuEntry::action(
                        strings.minimize.clone(),
                        Glyph::Minimize,
                        MenuAction::Minimize(window),
                    ));
                }
                let (label, icon) = if snapshot_window
                    .as_ref()
                    .is_some_and(|w| w.placement == "maximized")
                {
                    (strings.restore.clone(), Glyph::Restore)
                } else {
                    (strings.maximize.clone(), Glyph::Maximize)
                };
                rows.push(MenuEntry::action(
                    label,
                    icon,
                    MenuAction::ToggleMaximize(window),
                ));
                rows.push(
                    MenuEntry::action(
                        strings.close.clone(),
                        Glyph::Close,
                        MenuAction::Close(window),
                    )
                    .destructive(),
                );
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
                        Some(MenuEntry::plain(name, MenuAction::Activate(*window)))
                    })
                    .collect();
                rows.push(MenuEntry::submenu(
                    Strings::fill(
                        &strings.windows_count,
                        &[("count", &windows.len().to_string())],
                    ),
                    named,
                ));
                rows.push(
                    MenuEntry::action(
                        strings.close_all.clone(),
                        Glyph::Close,
                        MenuAction::CloseAll(key.clone()),
                    )
                    .destructive(),
                );
            }
        }
        rows
    }

    /// Opens the list of overflowed groups.
    pub(crate) fn open_overflow_menu(&mut self, display: DisplayId, cx: &mut Context<'_, Self>) {
        let Some(panel) = self.panels.get(&display) else {
            return;
        };
        let Some(overflow) = panel.bar.overflow else {
            return;
        };
        // Each row clicks like its button and opens the group's own menu as a submenu.
        let rows: Vec<MenuEntry> = panel
            .bar
            .overflowed
            .iter()
            .filter_map(|index| panel.groups.get(*index))
            .map(|group| MenuEntry {
                submenu: self.group_menu_rows(group),
                ..MenuEntry::plain(group.name.clone(), MenuAction::Group(group.key.clone()))
            })
            .collect();
        if rows.is_empty() {
            return;
        }
        let x = layout::anchored_x(overflow, self.menu_width(), self.locale.direction);
        self.show_menu(display, rows, MenuAnchor::Taskbar(x), cx);
    }

    /// Opens the context menu for a Start item.
    pub(crate) fn open_start_menu(
        &mut self,
        display: DisplayId,
        rows: Vec<MenuEntry>,
        (x, y): (u32, u32),
        cx: &mut Context<'_, Self>,
    ) {
        if !rows.is_empty() {
            self.show_menu(display, rows, MenuAnchor::Point(x, y), cx);
        }
    }

    /// Moves the keyboard selection to `next`, scrolling it into view.
    fn menu_select(&mut self, level: usize, next: usize, cx: &mut Context<'_, Self>) {
        let row_height = self.theme.control_height();
        let Some(menu) = self.menus.get_mut(level) else {
            return;
        };
        let next = next.min(menu.rows.len().saturating_sub(1));
        let visible = menu.visible_rows(row_height);
        menu.selected = Some(next);
        menu.keyboard = true;
        if next < menu.scroll {
            menu.scroll = next;
        } else if next >= menu.scroll + visible {
            menu.scroll = next + 1 - visible;
        }
        cx.notify();
    }

    fn menu_move(&mut self, level: usize, delta: isize, cx: &mut Context<'_, Self>) {
        let Some(menu) = self.menus.get(level) else {
            return;
        };
        let next = menu
            .selected
            .map_or(0, |current| current.saturating_add_signed(delta));
        self.menu_select(level, next, cx);
    }

    /// Scrolls a menu taller than the work area by one row.
    fn menu_scroll(&mut self, level: usize, down: bool, cx: &mut Context<'_, Self>) {
        let row_height = self.theme.control_height();
        if let Some(menu) = self.menus.get_mut(level) {
            let furthest = menu.max_scroll(row_height);
            menu.scroll = if down {
                menu.scroll.saturating_add(1).min(furthest)
            } else {
                menu.scroll.saturating_sub(1)
            };
            cx.notify();
        }
    }

    /// Opens the submenu of the row at `index`, if it has one.
    fn menu_open_submenu(&mut self, level: usize, index: usize, cx: &mut Context<'_, Self>) {
        let row_height = self.theme.control_height();
        let Some((display, panel, scroll, submenu)) = self.menus.get(level).and_then(|menu| {
            let row = menu.rows.get(index)?;
            (!row.submenu.is_empty())
                .then(|| (menu.display, menu.panel, menu.scroll, row.submenu.clone()))
        }) else {
            return;
        };
        let work_area = self.work_area(display, cx).unwrap_or(panel);
        let rows: Vec<MenuEntry> = submenu.into_iter().take(MAX_MENU_ROWS).collect();
        let height = u32::try_from(rows.len()).unwrap_or(1).max(1) * row_height + GAP;
        let shown = u32::try_from(index.saturating_sub(scroll)).unwrap_or(0);
        let row_y = panel.y + shown * row_height;
        let size = (self.menu_width(), height);
        let submenu = layout::submenu_beside(work_area, panel, row_y, size, self.locale.direction);
        self.close_menu_level(level + 1, cx);
        self.open_menu_window(display, submenu, rows, level + 1, cx);
    }

    /// Runs the row at `index` in menu `level`, or opens its submenu.
    pub(crate) fn menu_activate(&mut self, level: usize, index: usize, cx: &mut Context<'_, Self>) {
        let Some((display, action)) = self
            .menus
            .get(level)
            .and_then(|menu| Some((menu.display, menu.rows.get(index)?.action.clone())))
        else {
            return;
        };
        let Some(action) = action else {
            self.menu_open_submenu(level, index, cx);
            return;
        };
        self.close_all_menus(cx);
        cx.notify();
        self.run_menu_action(display, action, cx);
    }

    fn run_menu_action(
        &mut self,
        display: DisplayId,
        action: MenuAction,
        cx: &mut Context<'_, Self>,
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
        }
    }

    fn menu_key(&mut self, level: usize, event: &KeyDownEvent, cx: &mut Context<'_, Self>) {
        let key = event.keystroke.key.as_str();
        // The submenu side follows the reading direction, and so do the arrows toward it.
        let (open_key, back_key) = if self.theme.is_rtl() {
            ("left", "right")
        } else {
            ("right", "left")
        };
        match key {
            "escape" => {
                self.close_menu_level(level, cx);
            }
            back if back == back_key && level > 0 => self.close_menu_level(level, cx),
            open if open == open_key => {
                if let Some(selected) = self.menus.get(level).and_then(|menu| menu.selected) {
                    self.menu_open_submenu(level, selected, cx);
                }
            }
            "up" => self.menu_move(level, -1, cx),
            "down" => self.menu_move(level, 1, cx),
            "home" => self.menu_select(level, 0, cx),
            "end" => self.menu_select(level, usize::MAX, cx),
            "enter" | "kp_enter" => {
                if let Some(selected) = self.menus.get(level).and_then(|menu| menu.selected) {
                    self.menu_activate(level, selected, cx);
                }
            }
            "f10" if event.keystroke.modifiers.shift => {
                if let Some(selected) = self.menus.get(level).and_then(|menu| menu.selected) {
                    self.menu_open_submenu(level, selected, cx);
                }
            }
            _ => {}
        }
    }

    /// Opens or retargets the window picker for `key`'s group.
    ///
    /// `pinned` is set by clicks and keys: such a picker stays open and takes keyboard focus.
    pub(crate) fn open_picker(
        &mut self,
        display: DisplayId,
        key: GroupKey,
        pinned: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(group) = self.group(display, &key).cloned() else {
            return;
        };
        if group.windows.is_empty() {
            return;
        }
        let anchor = self
            .panels
            .get(&display)
            .and_then(|panel| {
                let index = panel
                    .groups
                    .iter()
                    .position(|candidate| candidate.key == key)?;
                panel.bar.target_of(index)
            })
            .map_or(8, |rect| rect.x);
        let anchor = if self.theme.is_rtl() {
            let panel_width = self
                .work_area(display, cx)
                .map_or(0, |area| self.picker_panel_width(area, group.windows.len()));
            anchor.saturating_add(48).saturating_sub(panel_width)
        } else {
            anchor
        };
        if let Some(picker) = &mut self.picker
            && picker.display == display
            && picker.group == key
        {
            if pinned && !picker.pinned {
                picker.pinned = true;
                self.request_picker_focus(cx);
            }
            return;
        }
        self.close_all_menus(cx);
        self.close_picker(cx);
        self.build_picker(display, key, group.windows, 0, 0, pinned, anchor, cx);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one picker of already-resolved inputs"
    )]
    fn build_picker(
        &mut self,
        display: DisplayId,
        key: GroupKey,
        windows: Vec<u64>,
        selected: usize,
        first_visible: usize,
        pinned: bool,
        anchor_x: u32,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(work_area) = self.work_area(display, cx) else {
            return;
        };
        let (output_width, output_height) = self
            .output_size(display, cx)
            .unwrap_or((work_area.right(), work_area.bottom()));
        let windows: Vec<u64> = windows.into_iter().take(MAX_PREVIEW_CARDS).collect();
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let picker_layout = layout::picker_layout(
            work_area,
            anchor_x,
            &windows,
            first_visible,
            title_row,
            direction,
        );
        let shaped = self.shaped_panels() && self.theme.transparency != Transparency::Opaque;
        let margin = if shaped { SHADOW_MARGIN } else { 0 };
        let placement =
            layout::popup_surface(picker_layout.panel, margin, output_width, output_height);
        let session = self.next_preview_id;
        self.next_preview_id = self.next_preview_id.saturating_add(1);
        let windows_count = windows.len();
        self.picker = Some(PickerState {
            display,
            group: key,
            windows,
            selected: selected.min(windows_count.saturating_sub(1)),
            pinned,
            first_visible: first_visible.min(windows_count.saturating_sub(1)),
            columns: picker_layout.columns,
            capacity: picker_layout.capacity,
            shaped,
            work_area,
            anchor_x,
            placement,
            cards: picker_layout.cards,
            session,
            window: None,
            pointer_inside: false,
        });
        let shell = cx.entity();
        cx.defer(move |cx| {
            // A picker closed or replaced before its deferred open must leave no surface behind.
            let waiting = shell
                .read(cx)
                .picker
                .as_ref()
                .is_some_and(|picker| picker.session == session && picker.window.is_none());
            if !waiting || cx.find_display(display).is_none() {
                return;
            }
            let options = layer_options(
                display,
                PICKER_NAMESPACE,
                placement.surface,
                KeyboardInteractivity::OnDemand,
            );
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                cx.new(|cx| PickerView::new(view_shell, session, window, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => {
                    match shell
                        .picker
                        .as_mut()
                        .filter(|picker| picker.session == session)
                    {
                        Some(picker) => {
                            picker.window = Some(window);
                            if picker.pinned {
                                surface_protocols::request_focus(window, true, cx);
                            }
                        }
                        None => shell::remove_window_later(window.into(), cx),
                    }
                    cx.notify();
                }
                Err(error) => {
                    if shell
                        .picker
                        .as_ref()
                        .is_some_and(|picker| picker.session == session)
                    {
                        shell.picker = None;
                    }
                    eprintln!("floaters-shell: open the window picker: {error:#}");
                }
            });
        });
        cx.notify();
    }

    /// Width of a picker panel showing `windows` cards in `work_area`.
    fn picker_panel_width(&self, work_area: Rect, windows: usize) -> u32 {
        let ids: Vec<u64> = (0..windows.min(MAX_PREVIEW_CARDS) as u64).collect();
        layout::picker_layout(
            work_area,
            0,
            &ids,
            0,
            self.theme.picker_title_height(),
            self.locale.direction,
        )
        .panel
        .width
    }

    fn request_picker_focus(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(window) = self.picker.as_ref().and_then(|picker| picker.window) {
            surface_protocols::request_focus(window, true, cx);
        }
    }

    /// The window images this picker's next commit should declare, in surface coordinates.
    pub(crate) fn picker_previews(picker: &PickerState) -> Vec<PreviewRequest> {
        let panel = picker.placement.panel;
        picker
            .cards
            .iter()
            .filter(|card| !card.preview.is_empty())
            .map(|card| PreviewRequest {
                window: card.window,
                slot: Rect::new(
                    panel.x + card.preview.x,
                    panel.y + card.preview.y,
                    card.preview.width,
                    card.preview.height,
                ),
            })
            .collect()
    }

    /// Closes the picker, ending its preview session and keyboard focus.
    pub(crate) fn close_picker(&mut self, cx: &mut Context<'_, Self>) {
        self.picker_hide_task = None;
        let Some(picker) = self.picker.take() else {
            return;
        };
        // The compositor stops focusing and interacting with a surface as soon as it closes.
        if let Some(window) = picker.window {
            self.dismiss_window(window, cx);
        }
        cx.notify();
    }

    /// Reconciles the open picker with the current group: drops closed windows, keeps the
    /// selection where possible and closes when none remain.
    pub(crate) fn refresh_picker(&mut self, cx: &mut Context<'_, Self>) {
        let Some(picker) = &self.picker else {
            return;
        };
        let display = picker.display;
        let key = picker.group.clone();
        let selected_window = picker.windows.get(picker.selected).copied();
        let selected_index = picker.selected;
        let first_visible = picker.first_visible;
        let pinned = picker.pinned;
        let anchor_x = picker.anchor_x;
        let Some(group) = self.group(display, &key).cloned() else {
            self.close_picker(cx);
            return;
        };
        if group.windows.is_empty() {
            self.close_picker(cx);
            return;
        }
        let unchanged = self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.windows == group.windows);
        if unchanged {
            return;
        }
        let shown: Vec<u64> = group
            .windows
            .iter()
            .copied()
            .take(MAX_PREVIEW_CARDS)
            .collect();
        let selected = selected_window
            .and_then(|window| shown.iter().position(|id| *id == window))
            .unwrap_or_else(|| selected_index.min(shown.len().saturating_sub(1)));
        let only_removals = self
            .picker
            .as_ref()
            .is_some_and(|picker| shown.iter().all(|id| picker.windows.contains(id)));
        if only_removals {
            // The surface and panel stay, so closing one window doesn't reopen the picker.
            self.picker_replace_cards(shown, selected, first_visible, cx);
        } else {
            self.close_picker(cx);
            self.build_picker(
                display,
                key,
                group.windows,
                selected,
                first_visible,
                pinned,
                anchor_x,
                cx,
            );
        }
    }

    /// Reflows the picker's cards inside its existing panel and updates the preview session.
    fn picker_replace_cards(
        &mut self,
        windows: Vec<u64>,
        selected: usize,
        first_visible: usize,
        cx: &mut Context<'_, Self>,
    ) {
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let Some(picker) = &mut self.picker else {
            return;
        };
        let reflowed = layout::picker_layout(
            picker.work_area,
            picker.anchor_x,
            &windows,
            first_visible,
            title_row,
            direction,
        );
        picker.first_visible = first_visible.min(windows.len().saturating_sub(1));
        picker.columns = reflowed.columns;
        picker.capacity = reflowed.capacity;
        picker.cards = reflowed.cards;
        picker.windows = windows;
        picker.selected = selected;
        self.picker_reveal(cx);
        cx.notify();
    }

    /// Pages the cards so the selected window is among them.
    fn picker_reveal(&mut self, cx: &mut Context<'_, Self>) {
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let Some(picker) = &mut self.picker else {
            return;
        };
        let columns = picker.columns.max(1);
        let row_start = picker.selected - picker.selected % columns;
        let first = if picker.selected < picker.first_visible {
            row_start
        } else if picker.selected >= picker.first_visible + picker.capacity {
            (row_start + columns).saturating_sub(picker.capacity)
        } else {
            return;
        };
        let reflowed = layout::picker_layout(
            picker.work_area,
            picker.anchor_x,
            &picker.windows,
            first,
            title_row,
            direction,
        );
        picker.first_visible = first;
        picker.cards = reflowed.cards;
        cx.notify();
    }

    /// Schedules the hover-opened picker to close unless the pointer returns in time.
    pub(crate) fn picker_schedule_hide(&mut self, cx: &mut Context<'_, Self>) {
        if self
            .picker
            .as_ref()
            .is_none_or(|picker| picker.pinned || picker.pointer_inside)
        {
            return;
        }
        self.picker_hide_task = Some(cx.spawn(async move |shell, cx| {
            cx.background_executor().timer(HOVER_TRAVEL).await;
            // An error means the shell closed while waiting.
            let _ = shell.update(cx, |shell, cx| {
                if shell
                    .picker
                    .as_ref()
                    .is_some_and(|picker| !picker.pinned && !picker.pointer_inside)
                {
                    shell.close_picker(cx);
                }
            });
        }));
    }

    pub(crate) fn picker_pointer(&mut self, inside: bool, cx: &mut Context<'_, Self>) {
        if let Some(picker) = &mut self.picker {
            picker.pointer_inside = inside;
        }
        if inside {
            self.picker_hide_task = None;
        } else {
            self.picker_schedule_hide(cx);
        }
    }

    fn picker_select(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        if let Some(picker) = &mut self.picker
            && picker.selected != index
            && index < picker.windows.len()
        {
            picker.selected = index;
            self.picker_reveal(cx);
            cx.notify();
        }
    }

    /// Pages the visible cards by one row from the wheel, leaving the selection alone.
    fn picker_scroll(&mut self, down: bool, cx: &mut Context<'_, Self>) {
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let Some(picker) = &mut self.picker else {
            return;
        };
        let columns = picker.columns.max(1);
        let furthest = picker
            .windows
            .len()
            .saturating_sub(picker.capacity)
            .div_ceil(columns)
            * columns;
        let first = if down {
            (picker.first_visible + columns).min(furthest)
        } else {
            picker.first_visible.saturating_sub(columns)
        };
        if first == picker.first_visible {
            return;
        }
        let reflowed = layout::picker_layout(
            picker.work_area,
            picker.anchor_x,
            &picker.windows,
            first,
            title_row,
            direction,
        );
        picker.first_visible = first;
        picker.cards = reflowed.cards;
        cx.notify();
    }

    fn picker_activate(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        let Some(window) = self
            .picker
            .as_ref()
            .and_then(|p| p.windows.get(index).copied())
        else {
            return;
        };
        self.close_picker(cx);
        // A window that disappeared stays dismissed; the compositor refuses unknown IDs.
        if self.window(window).is_some() {
            self.window_action(WindowAction::Activate, Some(window), cx);
        }
    }

    fn picker_close_window(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        let Some(window) = self
            .picker
            .as_ref()
            .and_then(|p| p.windows.get(index).copied())
        else {
            return;
        };
        self.window_action(WindowAction::Close, Some(window), cx);
    }

    fn picker_key(&mut self, event: &KeyDownEvent, cx: &mut Context<'_, Self>) {
        let Some(picker) = &self.picker else {
            return;
        };
        let columns = picker.columns.max(1);
        let last = picker.windows.len().saturating_sub(1);
        let selected = picker.selected;
        let previous = selected.saturating_sub(1);
        let next = (selected + 1).min(last);
        // Cards run in reading order, so the arrows follow it.
        let (left, right) = if self.theme.is_rtl() {
            (next, previous)
        } else {
            (previous, next)
        };
        match event.keystroke.key.as_str() {
            "escape" => self.close_picker(cx),
            "left" => self.picker_select(left, cx),
            "right" => self.picker_select(right, cx),
            "up" => self.picker_select(selected.saturating_sub(columns), cx),
            "down" => self.picker_select((selected + columns).min(last), cx),
            "home" => self.picker_select(0, cx),
            "end" => self.picker_select(last, cx),
            "enter" | "kp_enter" => self.picker_activate(selected, cx),
            "delete" => self.picker_close_window(selected, cx),
            _ => {}
        }
    }
}

/// The rows of a pinned application whose desktop entry is gone: replace it or remove it.
///
/// Launching is omitted because there is nothing to launch. Replacements offer installed
/// applications that are not already pinned, so a replacement keeps the pin's position.
fn missing_pin_rows(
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
            replacements,
        ));
    }
    rows.push(MenuEntry::action(
        strings.remove_missing.clone(),
        Glyph::Trash,
        MenuAction::ToggleTaskbarPin(desktop_id.to_owned()),
    ));
    rows
}

/// Layer-shell options for a popup anchored at an output-local rectangle.
pub(crate) fn layer_options(
    display: DisplayId,
    namespace: &str,
    surface: Rect,
    keyboard: KeyboardInteractivity,
) -> WindowOptions {
    WindowOptions {
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: namespace.to_owned(),
            layer: Layer::Overlay,
            anchor: Anchor::TOP | Anchor::LEFT,
            exclusive_zone: None,
            exclusive_edge: None,
            // Margins are in CSS order: top, right, bottom, left.
            margin: Some((
                layout::pixels(surface.y),
                px(0.0),
                px(0.0),
                layout::pixels(surface.x),
            )),
            keyboard_interactivity: keyboard,
        }),
        window_bounds: Some(shell::layer_window_bounds(surface.width, surface.height)),
        ..shell::shell_window_options(display)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu_with(rows: usize, height: u32) -> MenuState {
        MenuState {
            id: 1,
            display: DisplayId::new(1),
            rows: (0..rows)
                .map(|row| MenuEntry::plain(row.to_string(), MenuAction::Activate(1)))
                .collect(),
            selected: None,
            keyboard: false,
            scroll: 0,
            panel: Rect::new(0, 0, 248, height),
            window: None,
        }
    }

    fn strings() -> std::sync::Arc<Strings> {
        crate::locale::Locale::resolve("en").strings
    }

    #[test]
    fn a_missing_pin_offers_replacement_and_removal_but_not_launching() {
        let catalog = crate::catalog::test_catalog(&[
            ("free", "Free App", None),
            ("pinned", "Pinned App", None),
        ]);
        let pinned = vec!["gone".to_owned(), "pinned".to_owned()];
        let rows = missing_pin_rows(&strings(), "gone", &catalog, &pinned);
        assert_eq!(rows.len(), 2, "replace and remove, nothing else: {rows:?}");
        assert_eq!(rows[0].label, "Replace with");
        assert_eq!(rows[0].action, None);
        assert_eq!(rows[0].submenu.len(), 1);
        assert_eq!(rows[0].submenu[0].label, "Free App");
        assert_eq!(
            rows[0].submenu[0].action,
            Some(MenuAction::ReplacePin {
                missing: "gone".into(),
                replacement: "free".into(),
            })
        );
        assert_eq!(
            rows[1].action,
            Some(MenuAction::ToggleTaskbarPin("gone".into()))
        );
        let launches = rows.iter().any(|row| {
            matches!(
                row.action,
                Some(MenuAction::Launch(_) | MenuAction::NewInstance(_))
            )
        });
        assert!(!launches, "a missing application cannot launch");
    }

    #[test]
    fn a_missing_pin_with_no_replacements_only_offers_removal() {
        let catalog = crate::catalog::test_catalog(&[]);
        let rows = missing_pin_rows(&strings(), "gone", &catalog, &["gone".to_owned()]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "Remove missing application");
    }

    #[test]
    fn tall_menus_scroll_every_row_into_reach_and_short_ones_do_not_scroll() {
        let tall = menu_with(100, 32 * 10 + GAP);
        assert_eq!(tall.visible_rows(32), 10);
        assert_eq!(tall.max_scroll(32), 90);
        let short = menu_with(4, 32 * 4 + GAP);
        assert_eq!(short.visible_rows(32), 4);
        assert_eq!(short.max_scroll(32), 0);
        // A tiny output still shows one row rather than none.
        assert_eq!(menu_with(3, 1).visible_rows(32), 1);
    }

    #[test]
    fn rounded_input_regions_stay_inside_the_panel_and_clip_the_corners() {
        let panel = Rect::new(24, 24, 300, 200);
        let region = rounded_rect_region(panel, 10);
        assert_eq!(region.len(), 21);
        for bounds in &region {
            assert!(f32::from(bounds.origin.x) >= 24.0 && f32::from(bounds.origin.y) >= 24.0);
            assert!(f32::from(bounds.origin.x) + f32::from(bounds.size.width) <= 324.0);
            assert!(f32::from(bounds.origin.y) + f32::from(bounds.size.height) <= 224.0);
        }
        let top_row = &region[0];
        assert!(f32::from(top_row.origin.x) > 24.0, "the corner is clipped");
        assert!(f32::from(top_row.size.width) < 300.0);
        assert_eq!(
            region.last().map(|bounds| f32::from(bounds.size.width)),
            Some(300.0)
        );
        assert_eq!(rounded_rect_region(panel, 0).len(), 1);
    }
}
