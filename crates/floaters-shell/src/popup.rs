//! Context menus and the taskbar window picker.
//!
//! The shell holds at most one menu chain or one picker. Actions resolve against the current
//! snapshot when they run, so a stale row can only reach a window that still exists.
mod view;

pub(crate) use view::rounded_rect_region;

use crate::{
    catalog::Catalog,
    groups::{GroupKey, TaskGroup},
    icons,
    layout::{self, CardLayout, PopupSurface, SHADOW_MARGIN},
    locale::Strings,
    preferences::Preferences,
    runtime::{
        DisplayId, LayerAnchor, LayerKeyboard, LayerSpec, ShellContext, ShellLayer, SurfaceId,
        TimerAction,
        input::{KeyEvent, PointerButton, PointerEvent},
    },
    shell::{Shell, SurfaceRole},
    start,
    surface_protocols::PreviewRequest,
};
use floaters_ipc::{MAX_PREVIEW_CARDS, WindowAction};
use std::time::{Duration, Instant};
use thornyui::{
    Bounds, Icon, Rect, Theme,
    anim::Easing,
    menu::{self, Kind},
    theme::Transparency,
};

const MENU_NAMESPACE: &str = "floaters-menu";
pub(crate) const PICKER_NAMESPACE: &str = "floaters-picker";
/// Rows a menu keeps; the overflow list must hold every group a bounded snapshot can produce.
const MAX_MENU_ROWS: usize = 512;
/// Side of the application icons the overflow list shows.
pub(super) const MENU_APP_ICON: u32 = 16;
const TOOLTIP_NAMESPACE: &str = "floaters-tooltip";
const TOOLTIP_PADDING: u32 = 8;
/// Delay before a taskbar control shows its tooltip.
pub(crate) const TOOLTIP_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
/// Delay before a hover opens a group's preview panel.
pub(crate) const HOVER_OPEN: std::time::Duration = std::time::Duration::from_millis(350);
/// Hover time on another taskbar button before an open picker moves to it.
pub(crate) const PICKER_SWITCH: std::time::Duration = std::time::Duration::from_millis(80);
/// Travel allowance from a taskbar button into its picker.
pub(crate) const HOVER_TRAVEL: std::time::Duration = std::time::Duration::from_millis(200);
/// How long the picker takes to move to another group's button or to fit fewer windows.
const PICKER_MOVE: Duration = Duration::from_millis(200);
/// The picker move starts fast and settles slowly.
const PICKER_MOVE_EASING: Easing = Easing::cubic_bezier(0.2, 0.0, 0.0, 1.0);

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

    fn set(self, preferences: &mut Preferences, on: bool) {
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
    fn setting(setting: Setting, strings: &Strings, preferences: &Preferences) -> Self {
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
fn choose_radio(rows: &mut [MenuEntry], index: usize) {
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
    fn layout(&self, theme: &Theme) -> menu::Layout {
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
}

/// The tooltip shown above a taskbar control.
pub(crate) struct BarTooltip {
    pub(crate) generation: u64,
    pub(crate) text: String,
    pub(crate) surface: SurfaceId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PickerHit {
    Card(usize),
    Close(usize),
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
    pub(crate) first_visible: usize,
    columns: usize,
    capacity: usize,
    /// Whether this surface carries a shadow margin and shaped blur; fixed for its lifetime.
    pub(crate) shaped: bool,
    work_area: Rect,
    /// The centre of the taskbar button the picker opened above.
    anchor_centre: u32,
    pub(crate) placement: PopupSurface,
    pub(crate) cards: Vec<CardLayout>,
    /// Identifies this picker across replacement churn; never reused.
    pub(crate) session: u64,
    pub(crate) surface: SurfaceId,
    pub(crate) pointer_inside: bool,
    pub(super) hovered: Option<PickerHit>,
    pressed: Option<PickerHit>,
    /// The running move or resize of the panel. Meanwhile `placement` holds a surface large
    /// enough for the panel's old and new places, and the new panel inside it.
    motion: Option<PanelMotion>,
}

/// The picker moving to another group's button, or shrinking after one of its windows closed. The
/// panel slides and resizes from where it was drawn while the cards past the earlier count fade in
/// where they will stay.
#[derive(Clone, Copy, Debug)]
struct PanelMotion {
    /// The panel as drawn when the move began, surface-local.
    from: Rect,
    started: Instant,
    /// Cards shown before the move.
    kept: usize,
    /// The surface and panel once the move ends.
    settled: PopupSurface,
}

/// Where one card is drawn while the panel moves.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DrawnCard {
    /// Surface-local origin that the card's layout rectangles are relative to.
    pub(crate) origin: (u32, u32),
    /// Opacity from 0 to 1.
    pub(crate) opacity: f32,
}

impl PickerState {
    /// Eased progress of the running move at `now`; 1 when none runs.
    fn motion_progress(&self, now: Instant) -> f32 {
        self.motion.map_or(1.0, |motion| {
            let elapsed = now.saturating_duration_since(motion.started);
            PICKER_MOVE_EASING.apply((elapsed.as_secs_f32() / PICKER_MOVE.as_secs_f32()).min(1.0))
        })
    }

    /// Whether the panel is still moving at `now`.
    pub(crate) fn is_moving(&self, now: Instant) -> bool {
        self.motion
            .is_some_and(|motion| now.saturating_duration_since(motion.started) < PICKER_MOVE)
    }

    /// The panel as drawn at `now`, surface-local.
    pub(crate) fn panel_at(&self, now: Instant) -> Rect {
        let target = self.placement.panel;
        match self.motion {
            Some(motion) => lerp_rect(motion.from, target, self.motion_progress(now)),
            None => target,
        }
    }

    /// Where the card at `offset` in `cards` is drawn inside `panel`, the panel as drawn.
    ///
    /// Cards keep their place against the panel's top and inline-start edges, so the cards that
    /// were already shown stay put while the panel grows or shrinks at its far end. A card added
    /// by the move fades in as the panel uncovers it.
    pub(crate) fn drawn_card(&self, offset: usize, panel: Rect, rtl: bool) -> DrawnCard {
        let target = self.placement.panel;
        let x = if rtl {
            panel.right().saturating_sub(target.width)
        } else {
            panel.x
        };
        let origin = (x, panel.y);
        let added = self.motion.is_some_and(|motion| offset >= motion.kept);
        let opacity = match self.cards.get(offset) {
            Some(card) if added && card.card.width > 0 => {
                let left = x + card.card.x;
                let right = left + card.card.width;
                let shown = right.min(panel.right()).saturating_sub(left.max(panel.x));
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "card widths are a few hundred pixels"
                )]
                let covered = shown as f32 / card.card.width as f32;
                ((covered - 0.5) * 2.0).clamp(0.0, 1.0)
            }
            _ => 1.0,
        };
        DrawnCard { origin, opacity }
    }

    fn hit(&self, x: f32, y: f32) -> Option<PickerHit> {
        let panel = self.placement.panel;
        if !Bounds::from(panel).contains(x, y) {
            return None;
        }
        let local_x = x - thornyui::geometry::coordinate(panel.x);
        let local_y = y - thornyui::geometry::coordinate(panel.y);
        for (offset, card) in self.cards.iter().enumerate() {
            let index = self.first_visible + offset;
            if Bounds::from(card.close).contains(local_x, local_y) {
                return Some(PickerHit::Close(index));
            }
            if Bounds::from(card.card).contains(local_x, local_y) {
                return Some(PickerHit::Card(index));
            }
        }
        None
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
    /// The display of any open popup, for reconciling removed outputs.
    pub(crate) fn popup_display(&self) -> Option<DisplayId> {
        self.menus
            .first()
            .map(|menu| menu.display)
            .or_else(|| self.picker.as_ref().map(|picker| picker.display))
            .or_else(|| self.tray.drawer.as_ref().map(|drawer| drawer.display))
            .or_else(|| self.sound.panel_display())
    }

    /// Closes every menu, picker, panel and tooltip; the compositor runs each close transition.
    pub(crate) fn dismiss_all_popups(&mut self, cx: &mut ShellContext<'_>) {
        self.hide_bar_tooltip(cx);
        self.close_all_menus(cx);
        self.close_picker(cx);
        self.close_tray_drawer(cx);
        self.close_sound_panel(cx);
    }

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

    /// Drops state for popup windows the compositor closed.
    pub(crate) fn popup_window_closed(&mut self, surface: SurfaceId, cx: &mut ShellContext<'_>) {
        if self.menus.iter().any(|menu| menu.surface == surface) {
            self.close_all_menus(cx);
        }
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.surface == surface)
        {
            self.picker = None;
        }
        if self
            .bar_tooltip
            .as_ref()
            .is_some_and(|tooltip| tooltip.surface == surface)
        {
            self.bar_tooltip = None;
        }
        self.sound_window_closed(surface, cx);
        if self
            .tray
            .drawer
            .take_if(|drawer| drawer.surface == surface)
            .is_some()
        {
            for panel in self.panels.values() {
                cx.mark_dirty(panel.surface);
            }
        }
    }

    /// Shows `text` above the taskbar control at `anchor`, unless another popup is active. An open
    /// tooltip changes in place.
    pub(crate) fn show_bar_tooltip(
        &mut self,
        display: DisplayId,
        text: String,
        anchor: Rect,
        cx: &mut ShellContext<'_>,
    ) {
        if self.picker.is_some() || !self.menus.is_empty() || self.sound.is_open() {
            self.hide_bar_tooltip(cx);
            return;
        }
        let Some(work_area) = self.work_area(display, cx) else {
            return;
        };
        let size = self.theme.text(thornyui::theme::TEXT_CAPTION);
        let text_width = cx
            .text_mut()
            .measure(&text, size, thornyui::FontWeight::NORMAL);
        let width = layout::whole_pixels(text_width).saturating_add(1 + TOOLTIP_PADDING * 2);
        let centered = (anchor.x + anchor.width / 2).saturating_sub(width / 2);
        let rect = layout::menu_above(work_area, centered, width, self.theme.tooltip_height());
        if let Some(tooltip) = &mut self.bar_tooltip {
            tooltip.text = text;
            cx.place_layer(tooltip.surface, rect);
            return;
        }
        self.next_tooltip = self.next_tooltip.saturating_add(1);
        let generation = self.next_tooltip;
        let surface = cx.open_layer(popup_layer_spec(
            display,
            TOOLTIP_NAMESPACE,
            rect,
            LayerKeyboard::None,
            Some(Vec::new()),
            String::new(),
            false,
            true,
        ));
        self.surface_roles
            .insert(surface, SurfaceRole::BarTooltip(generation));
        self.bar_tooltip = Some(BarTooltip {
            generation,
            text,
            surface,
        });
    }

    /// Fades the taskbar tooltip out; the compositor runs the transition on its last frame.
    pub(crate) fn hide_bar_tooltip(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(tooltip) = self.bar_tooltip.take() {
            self.dismiss_surface(tooltip.surface, cx);
        }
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
                    let mut dirty = menu.hovered != hit;
                    menu.hovered = hit;
                    if let Some(index) = hit
                        && (menu.selected != Some(index) || menu.keyboard)
                    {
                        menu.selected = Some(index);
                        menu.keyboard = false;
                        dirty = true;
                    }
                    if dirty {
                        cx.mark_dirty(menu.surface);
                    }
                }
            }
            PointerEvent::Leave => {
                if let Some(menu) = self.menus.get_mut(level) {
                    let had_hover = menu.hovered.take().is_some();
                    // A pointer selection follows the pointer out; a keyboard one stays.
                    if !menu.keyboard {
                        menu.selected = None;
                    }
                    if had_hover {
                        cx.mark_dirty(menu.surface);
                    }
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

    /// Opens or retargets the window picker for `key`'s group.
    ///
    /// `pinned` is set by clicks and keys: such a picker stays open and takes keyboard focus.
    pub(crate) fn open_picker(
        &mut self,
        display: DisplayId,
        key: GroupKey,
        pinned: bool,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(group) = self.group(display, &key).cloned() else {
            return;
        };
        if group.windows.is_empty() {
            return;
        }
        self.queue_picker_icons(display, &group, cx);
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
            .map_or(8, |rect| rect.x + rect.width / 2);
        let shown_here = self
            .picker
            .as_ref()
            .filter(|picker| picker.display == display)
            .map(|picker| picker.group == key);
        if let Some(same_group) = shown_here {
            if !same_group {
                self.move_picker(key, group.windows, anchor, cx);
            }
            if let Some(picker) = &mut self.picker
                && pinned
                && !picker.pinned
            {
                picker.pinned = true;
                cx.set_keyboard_focus(picker.surface, true);
            }
            return;
        }
        self.close_all_menus(cx);
        self.close_picker(cx);
        self.build_picker(display, key, group.windows, 0, 0, pinned, anchor, cx);
    }

    /// Shows `key`'s windows in the open picker, moved above the button centred at `anchor`.
    ///
    /// The surface stays, so moving along the taskbar carries one picker from button to button
    /// instead of closing and reopening it.
    fn move_picker(
        &mut self,
        key: GroupKey,
        windows: Vec<u64>,
        anchor: u32,
        cx: &mut ShellContext<'_>,
    ) {
        if let Some(timer) = self.picker_hide_timer.take() {
            cx.cancel_timer(timer);
        }
        if let Some(picker) = &mut self.picker {
            picker.group = key;
        }
        let windows = windows.into_iter().take(MAX_PREVIEW_CARDS).collect();
        self.refit_picker(windows, 0, 0, anchor, cx);
    }

    /// Shows `windows` in the open picker and fits its panel to them, centred at `anchor`.
    ///
    /// For the transition the surface grows to hold both the panel's old and new places, and
    /// [`Self::settle_picker`] fits it to the new panel after. Reduced motion skips it.
    fn refit_picker(
        &mut self,
        windows: Vec<u64>,
        selected: usize,
        first_visible: usize,
        anchor: u32,
        cx: &mut ShellContext<'_>,
    ) {
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let animate = !self.preferences.reduced_motion;
        let output_size = self
            .picker
            .as_ref()
            .and_then(|picker| self.output_size(picker.display, cx));
        let Some(picker) = &mut self.picker else {
            return;
        };
        let now = Instant::now();
        let lay_out = |first| {
            layout::picker_layout(
                picker.work_area,
                anchor,
                &windows,
                first,
                title_row,
                direction,
            )
        };
        let mut reflowed = lay_out(first_visible);
        let last_page = last_page_start(windows.len(), reflowed.columns, reflowed.capacity);
        if first_visible > last_page {
            reflowed = lay_out(last_page);
        }
        let (output_width, output_height) =
            output_size.unwrap_or((picker.work_area.right(), picker.work_area.bottom()));
        let margin = if picker.shaped { SHADOW_MARGIN } else { 0 };
        let settled = layout::popup_surface(reflowed.panel, margin, output_width, output_height);
        let drawn = offset_rect(picker.panel_at(now), picker.placement.surface, true);
        let kept = picker.cards.len();
        if animate {
            let surface = union_rect(picker.placement.surface, settled.surface);
            let target = offset_rect(settled.panel, settled.surface, true);
            picker.placement = PopupSurface {
                surface,
                panel: offset_rect(target, surface, false),
            };
            picker.motion = Some(PanelMotion {
                from: offset_rect(drawn, surface, false),
                started: now,
                kept,
                settled,
            });
            cx.schedule_after(PICKER_MOVE, TimerAction::PickerSettle(picker.session));
        } else {
            picker.placement = settled;
            picker.motion = None;
        }
        picker.windows = windows;
        picker.selected = selected;
        picker.first_visible = first_visible.min(last_page);
        picker.columns = reflowed.columns;
        picker.capacity = reflowed.capacity;
        picker.cards = reflowed.cards;
        picker.anchor_centre = anchor;
        picker.hovered = None;
        picker.pressed = None;
        let (surface, rect) = (picker.surface, picker.placement.surface);
        cx.place_layer(surface, rect);
        cx.mark_dirty(surface);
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
        anchor_centre: u32,
        cx: &mut ShellContext<'_>,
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
            anchor_centre,
            &windows,
            first_visible,
            title_row,
            direction,
        );
        let shaped = self.shaped_panels() && self.theme.transparency != Transparency::Opaque;
        let margin = if shaped { SHADOW_MARGIN } else { 0 };
        let placement =
            layout::popup_surface(picker_layout.panel, margin, output_width, output_height);
        let radius = if shaped {
            thornyui::theme::PANEL_RADIUS
        } else {
            0
        };
        let session = self.next_preview_id;
        self.next_preview_id = self.next_preview_id.saturating_add(1);
        let surface = cx.open_layer(popup_layer_spec(
            display,
            PICKER_NAMESPACE,
            placement.surface,
            LayerKeyboard::OnDemand,
            Some(rounded_rect_region(placement.panel, radius)),
            self.strings().a11y_picker.clone(),
            true,
            true,
        ));
        if pinned {
            cx.set_keyboard_focus(surface, true);
        }
        self.surface_roles
            .insert(surface, SurfaceRole::Picker(session));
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
            anchor_centre,
            placement,
            cards: picker_layout.cards,
            session,
            surface,
            pointer_inside: false,
            hovered: None,
            pressed: None,
            motion: None,
        });
    }

    /// Fits the picker's surface to its panel once its move or resize has ended.
    pub(crate) fn settle_picker(&mut self, session: u64, cx: &mut ShellContext<'_>) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        if picker.session != session || picker.is_moving(Instant::now()) {
            return;
        }
        let Some(motion) = picker.motion.take() else {
            return;
        };
        picker.placement = motion.settled;
        let (surface, rect) = (picker.surface, picker.placement.surface);
        cx.place_layer(surface, rect);
    }

    /// The window images this picker's next commit should declare, in surface coordinates, for
    /// the panel as drawn at `now`.
    pub(crate) fn picker_previews(
        picker: &PickerState,
        now: Instant,
        rtl: bool,
    ) -> Vec<PreviewRequest> {
        let panel = picker.panel_at(now);
        picker
            .cards
            .iter()
            .enumerate()
            .filter(|(_, card)| !card.preview.is_empty())
            .filter_map(|(offset, card)| {
                let drawn = picker.drawn_card(offset, panel, rtl);
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the opacity is clamped to 0..=1 before scaling"
                )]
                let opacity = (drawn.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                (opacity > 0).then(|| PreviewRequest {
                    window: card.window,
                    slot: Rect::new(
                        drawn.origin.0 + card.preview.x,
                        drawn.origin.1 + card.preview.y,
                        card.preview.width,
                        card.preview.height,
                    ),
                    opacity,
                })
            })
            .collect()
    }

    /// Closes the picker, ending its preview session and keyboard focus.
    pub(crate) fn close_picker(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(timer) = self.picker_hide_timer.take() {
            cx.cancel_timer(timer);
        }
        let Some(picker) = self.picker.take() else {
            return;
        };
        self.dismiss_surface(picker.surface, cx);
    }

    fn queue_picker_icons(
        &mut self,
        display: DisplayId,
        group: &crate::groups::TaskGroup,
        cx: &mut ShellContext<'_>,
    ) {
        let scale = self.panels.get(&display).map_or(1.0, |panel| panel.scale);
        let mut picker_icons = vec![group.icon.clone()];
        for &window_id in &group.windows {
            if let Some(target) = self.window(window_id) {
                picker_icons.push(crate::switcher::icons::window_icon(
                    target,
                    Some(&group.icon),
                ));
            }
        }
        self.queue_icons(picker_icons, layout::PICKER_ICON, scale, cx);
    }

    /// Reconciles the open picker with the current group: drops closed windows, keeps the
    /// selection where possible and closes when none remain.
    pub(crate) fn refresh_picker(&mut self, cx: &mut ShellContext<'_>) {
        let Some(picker) = &self.picker else {
            return;
        };
        let display = picker.display;
        let key = picker.group.clone();
        let selected_window = picker.windows.get(picker.selected).copied();
        let selected_index = picker.selected;
        let first_visible = picker.first_visible;
        let pinned = picker.pinned;
        let anchor_centre = picker.anchor_centre;
        let Some(group) = self.group(display, &key).cloned() else {
            self.close_picker(cx);
            return;
        };
        if group.windows.is_empty() {
            self.close_picker(cx);
            return;
        }
        self.queue_picker_icons(display, &group, cx);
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
            // The surface stays, so closing one window resizes the picker without reopening it.
            self.refit_picker(shown, selected, first_visible, anchor_centre, cx);
            self.picker_reveal(cx);
        } else {
            self.close_picker(cx);
            self.build_picker(
                display,
                key,
                group.windows,
                selected,
                first_visible,
                pinned,
                anchor_centre,
                cx,
            );
        }
    }

    /// Pages the cards so the selected window is among them.
    fn picker_reveal(&mut self, cx: &mut ShellContext<'_>) {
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
            picker.anchor_centre,
            &picker.windows,
            first,
            title_row,
            direction,
        );
        picker.first_visible = first;
        picker.cards = reflowed.cards;
        cx.mark_dirty(picker.surface);
    }

    /// Schedules the hover-opened picker to close unless the pointer returns in time.
    pub(crate) fn picker_schedule_hide(&mut self, cx: &mut ShellContext<'_>) {
        if self
            .picker
            .as_ref()
            .is_none_or(|picker| picker.pinned || picker.pointer_inside)
        {
            return;
        }
        if let Some(timer) = self.picker_hide_timer.take() {
            cx.cancel_timer(timer);
        }
        self.picker_hide_timer = Some(cx.schedule_after(HOVER_TRAVEL, TimerAction::PickerHide));
    }

    fn picker_pointer(&mut self, inside: bool, cx: &mut ShellContext<'_>) {
        if let Some(picker) = &mut self.picker {
            picker.pointer_inside = inside;
        }
        if inside {
            if let Some(timer) = self.picker_hide_timer.take() {
                cx.cancel_timer(timer);
            }
        } else {
            self.picker_schedule_hide(cx);
        }
    }

    pub(crate) fn picker_pointer_event(&mut self, event: PointerEvent, cx: &mut ShellContext<'_>) {
        match event {
            PointerEvent::Enter { x, y } | PointerEvent::Motion { x, y } => {
                let Some(picker) = &mut self.picker else {
                    return;
                };
                let inside = Bounds::from(picker.placement.panel).contains(x, y);
                let hit = picker.hit(x, y);
                let dirty = picker.hovered != hit;
                picker.hovered = hit;
                let surface = picker.surface;
                let select = match hit {
                    Some(PickerHit::Card(index) | PickerHit::Close(index)) => Some(index),
                    None => None,
                };
                self.picker_pointer(inside, cx);
                if let Some(index) = select {
                    self.picker_select(index, cx);
                }
                if dirty {
                    cx.mark_dirty(surface);
                }
            }
            PointerEvent::Leave => {
                if let Some(picker) = &mut self.picker {
                    let surface = picker.surface;
                    if picker.hovered.take().is_some() {
                        cx.mark_dirty(surface);
                    }
                }
                self.picker_pointer(false, cx);
            }
            PointerEvent::Press {
                button: PointerButton::Left,
                x,
                y,
            } => {
                if let Some(picker) = &mut self.picker {
                    picker.pressed = picker.hit(x, y);
                }
            }
            PointerEvent::Release {
                button: PointerButton::Left,
                x,
                y,
            } => {
                let release = self.picker.as_mut().and_then(|picker| {
                    let pressed = picker.pressed.take()?;
                    (picker.hit(x, y) == Some(pressed)).then_some(pressed)
                });
                match release {
                    Some(PickerHit::Close(index)) => self.picker_close_window(index, cx),
                    Some(PickerHit::Card(index)) => self.picker_activate(index, cx),
                    None => {}
                }
            }
            PointerEvent::Scroll(scroll) => {
                if let Some(down) = scroll.down() {
                    self.picker_scroll(down, cx);
                }
            }
            _ => {}
        }
    }

    fn picker_select(&mut self, index: usize, cx: &mut ShellContext<'_>) {
        if let Some(picker) = &mut self.picker
            && picker.selected != index
            && index < picker.windows.len()
        {
            picker.selected = index;
            let surface = picker.surface;
            self.picker_reveal(cx);
            cx.mark_dirty(surface);
        }
    }

    /// Pages the visible cards by one row from the wheel, leaving the selection alone.
    fn picker_scroll(&mut self, down: bool, cx: &mut ShellContext<'_>) {
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let Some(picker) = &mut self.picker else {
            return;
        };
        let columns = picker.columns.max(1);
        let furthest = last_page_start(picker.windows.len(), columns, picker.capacity);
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
            picker.anchor_centre,
            &picker.windows,
            first,
            title_row,
            direction,
        );
        picker.first_visible = first;
        picker.cards = reflowed.cards;
        cx.mark_dirty(picker.surface);
    }

    pub(crate) fn picker_activate(&mut self, index: usize, cx: &mut ShellContext<'_>) {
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

    pub(crate) fn picker_close_window(&mut self, index: usize, cx: &mut ShellContext<'_>) {
        let Some(window) = self
            .picker
            .as_ref()
            .and_then(|p| p.windows.get(index).copied())
        else {
            return;
        };
        self.window_action(WindowAction::Close, Some(window), cx);
    }

    pub(crate) fn picker_key(&mut self, event: &KeyEvent, cx: &mut ShellContext<'_>) {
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
        match event.key {
            "escape" => self.close_picker(cx),
            "left" => self.picker_select(left, cx),
            "right" => self.picker_select(right, cx),
            "up" => self.picker_select(selected.saturating_sub(columns), cx),
            "down" => self.picker_select((selected + columns).min(last), cx),
            "home" => self.picker_select(0, cx),
            "end" => self.picker_select(last, cx),
            "enter" => self.picker_activate(selected, cx),
            "delete" => self.picker_close_window(selected, cx),
            _ => {}
        }
    }
}

/// Index of the first card on the picker's last page, so that page is as full as whole rows allow.
fn last_page_start(windows: usize, columns: usize, capacity: usize) -> usize {
    let columns = columns.max(1);
    windows.saturating_sub(capacity).div_ceil(columns) * columns
}

/// `rect` moved from `surface`-local into output coordinates, or back when `outward` is false.
fn offset_rect(rect: Rect, surface: Rect, outward: bool) -> Rect {
    if outward {
        Rect::new(
            surface.x + rect.x,
            surface.y + rect.y,
            rect.width,
            rect.height,
        )
    } else {
        Rect::new(
            rect.x.saturating_sub(surface.x),
            rect.y.saturating_sub(surface.y),
            rect.width,
            rect.height,
        )
    }
}

/// The smallest rectangle holding both `a` and `b`.
fn union_rect(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(
        x,
        y,
        a.right().max(b.right()) - x,
        a.bottom().max(b.bottom()) - y,
    )
}

/// The rectangle a fraction `t` of the way from `from` to `to`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the result lies between two rectangles of on-screen u32 coordinates"
)]
fn lerp_rect(from: Rect, to: Rect, t: f32) -> Rect {
    let mix = |a: u32, b: u32| (a as f32 + (b as f32 - a as f32) * t).round().max(0.0) as u32;
    Rect::new(
        mix(from.x, to.x),
        mix(from.y, to.y),
        mix(from.width, to.width),
        mix(from.height, to.height),
    )
}

/// The desktop entry the taskbar menu's "Display settings" row launches.
const DISPLAY_SETTINGS: &str = "floaters-display-settings";

/// The rows of the taskbar's own menu: its settings, then "Display settings" when that app is
/// installed.
fn taskbar_menu_rows(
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

/// Layer-shell options for a popup anchored at an output-local rectangle.
#[expect(
    clippy::too_many_arguments,
    reason = "all fields of a popup layer specification"
)]
pub(crate) fn popup_layer_spec(
    display: DisplayId,
    namespace: &str,
    surface: Rect,
    keyboard: LayerKeyboard,
    input_region: Option<Vec<Rect>>,
    title: String,
    a11y: bool,
    has_effects: bool,
) -> LayerSpec {
    LayerSpec {
        display,
        namespace: namespace.to_owned(),
        layer: ShellLayer::Overlay,
        anchor: LayerAnchor::TOP | LayerAnchor::LEFT,
        size: (surface.width, surface.height),
        exclusive_zone: 0,
        margin: (
            i32::try_from(surface.y).unwrap_or(0),
            0,
            0,
            i32::try_from(surface.x).unwrap_or(0),
        ),
        keyboard,
        input_region,
        title,
        a11y,
        has_effects,
        has_session_name: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn groups_are_separated_once_and_empty_groups_drop_out() {
        let row = |label: &str| MenuEntry::plain(label, MenuAction::Activate(1));
        let rows = grouped([
            vec![row("a")],
            Vec::new(),
            vec![row("b"), row("c")],
            Vec::new(),
        ]);
        let kinds: Vec<Kind> = rows.iter().map(MenuEntry::kind).collect();
        assert_eq!(
            kinds,
            [Kind::Action, Kind::Separator, Kind::Action, Kind::Action]
        );
        assert_eq!(grouped([Vec::new(), Vec::new()]).len(), 0);
    }

    #[test]
    fn the_taskbar_menu_offers_display_settings_when_installed() {
        let preferences = Preferences::default();
        let without =
            taskbar_menu_rows(&strings(), &preferences, &crate::catalog::test_catalog(&[]));
        assert!(without.iter().all(|row| row.label != "Display settings"));
        let catalog = crate::catalog::test_catalog(&[(DISPLAY_SETTINGS, "Display settings", None)]);
        let rows = taskbar_menu_rows(&strings(), &preferences, &catalog);
        let kinds: Vec<Kind> = rows.iter().map(MenuEntry::kind).collect();
        assert_eq!(kinds, [Kind::Toggle(false), Kind::Separator, Kind::Action]);
        let last = rows.last().expect("a row");
        assert_eq!(last.label, "Display settings");
        assert_eq!(
            last.action,
            Some(MenuAction::Launch(DISPLAY_SETTINGS.to_owned()))
        );
    }

    #[test]
    fn setting_rows_tick_what_is_on_and_toggling_flips_it() {
        let strings = strings();
        let mut preferences = Preferences::default();
        let row = MenuEntry::setting(Setting::CompactTaskbar, &strings, &preferences);
        assert_eq!(row.kind(), Kind::Toggle(false));
        assert_eq!(row.label, "Compact taskbar");
        assert_eq!(
            row.action,
            Some(MenuAction::Toggle(Setting::CompactTaskbar))
        );
        Setting::CompactTaskbar.set(&mut preferences, true);
        assert!(preferences.compact_taskbar);
        let row = MenuEntry::setting(Setting::CompactTaskbar, &strings, &preferences);
        assert_eq!(row.kind(), Kind::Toggle(true));
    }

    #[test]
    fn choosing_a_radio_row_turns_off_only_its_own_group() {
        let radio = |id: i32, on: bool| MenuEntry {
            toggled: Some(on),
            ..MenuEntry::plain(
                format!("Choice {id}"),
                MenuAction::TrayMenuItem {
                    address: ":1.2/item".into(),
                    id,
                    radio: true,
                },
            )
        };
        let check = MenuEntry {
            toggled: Some(true),
            ..MenuEntry::plain(
                "Check",
                MenuAction::TrayMenuItem {
                    address: ":1.2/item".into(),
                    id: 9,
                    radio: false,
                },
            )
        };
        let mut rows = vec![
            radio(1, true),
            MenuEntry::separator(),
            radio(2, true),
            radio(3, false),
            check,
            MenuEntry::separator(),
            radio(4, true),
        ];
        choose_radio(&mut rows, 3);
        let toggled: Vec<_> = rows.iter().map(|row| row.toggled).collect();
        assert_eq!(
            toggled,
            [
                Some(true),
                None,
                Some(false),
                Some(true),
                Some(true),
                None,
                Some(true)
            ]
        );
    }

    #[test]
    fn the_last_page_starts_on_a_row_and_fits_the_remaining_windows() {
        assert_eq!(last_page_start(1, 1, 1), 0);
        assert_eq!(last_page_start(2, 2, 2), 0);
        assert_eq!(last_page_start(3, 2, 2), 2);
        assert_eq!(last_page_start(7, 3, 6), 3);
    }

    #[test]
    fn rounded_input_regions_stay_inside_the_panel_and_clip_the_corners() {
        let panel = Rect::new(24, 24, 300, 200);
        let region = rounded_rect_region(panel, 10);
        assert_eq!(region.len(), 21);
        for rect in &region {
            assert!(rect.x >= 24 && rect.y >= 24);
            assert!(rect.right() <= 324);
            assert!(rect.bottom() <= 224);
        }
        let top_row = &region[0];
        assert!(top_row.x > 24, "the corner is clipped");
        assert!(top_row.width < 300);
        assert_eq!(region.last().map(|rect| rect.width), Some(300));
        assert_eq!(rounded_rect_region(panel, 0).len(), 1);
    }
}
