//! The tray on screen: icons pinned to the taskbar, the chevron, the drawer that opens from it,
//! and each item's menu.
//!
//! A click activates an item, a middle click asks for its secondary action and a right click
//! shows its menu, followed by a row that pins or unpins it. Dragging an icon sideways reorders
//! it among its neighbours. Dragging a pinned icon up off the taskbar unpins it, and dragging a
//! drawer icon down onto the taskbar pins it there.
use super::{MenuNode, TrayEvent, TrayIcon, TrayItem, TrayRequest, arrange, place};
use crate::{
    a11y::{self, A11yTarget, TreeBuilder},
    glass, icons,
    layout::{self, PopupSurface, SHADOW_MARGIN, TRAY_ICON},
    popup::{MenuAction, MenuAnchor, MenuEntry, RowIcon, grouped, popup_layer_spec},
    runtime::{
        DisplayId, InputRegionUpdate, LayerKeyboard, PaintOutput, ShellContext, SurfaceId,
        input::{DragEvent, KeyEvent, PointerButton, PointerEvent},
    },
    shell::{Shell, SurfaceRole},
    surface_protocols::BlurRequest,
    taskbar::BarHit,
};
use accesskit::Role;
use std::{cell::RefCell, collections::HashMap, sync::Arc};
use thornyui::{
    Bounds, Image, Quad, Rect, Scene,
    geometry::coordinate,
    theme::{PANEL_RADIUS, Transparency},
};

/// The drawer's namespace: it closes, blurs and moves like a menu.
const DRAWER_NAMESPACE: &str = "floaters-menu";
/// Icons per row in the drawer.
const DRAWER_COLUMNS: usize = 5;
/// Side of one icon's cell in the drawer.
const CELL: u32 = 34;
/// Space between the drawer's edge and its cells.
const DRAWER_PADDING: u32 = 5;
const CELL_RADIUS: f32 = 5.0;
/// Pointer travel before a press on an icon becomes a drag.
const DRAG_THRESHOLD: f32 = 8.0;
/// Distinct chevron shapes between pointing up and pointing down.
const CHEVRON_STEPS: f32 = 24.0;
/// Scroll delta one wheel notch sends, as `QWheelEvent` measures it.
const WHEEL_NOTCH: i32 = 120;

/// The open drawer.
pub(crate) struct TrayDrawer {
    pub(crate) id: u64,
    pub(crate) display: DisplayId,
    pub(crate) surface: SurfaceId,
    placement: PopupSurface,
    shaped: bool,
    /// The cell under the pointer.
    hovered: Option<usize>,
    pressed: Option<(PointerButton, usize)>,
}

/// Where a tray-icon press or drag started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayDragOrigin {
    Drawer(DisplayId),
    Taskbar(DisplayId),
}

/// A press on a tray icon that may become a system-wide Wayland drag.
pub(crate) struct TrayDrag {
    pub(crate) address: String,
    pub(crate) origin: TrayDragOrigin,
    from: (f32, f32),
    pub(crate) active: bool,
}

impl TrayDrag {
    pub(crate) fn new(address: String, origin: TrayDragOrigin, x: f32, y: f32) -> Self {
        Self {
            address,
            origin,
            from: (x, y),
            active: false,
        }
    }

    /// Whether `(x, y)` has travelled far enough from the press point to start a drag.
    pub(crate) fn past_threshold(&self, x: f32, y: f32) -> bool {
        (x - self.from.0).abs() >= DRAG_THRESHOLD || (y - self.from.1).abs() >= DRAG_THRESHOLD
    }
}

/// A menu asked of an item and not yet answered.
struct PendingMenu {
    token: u64,
    address: String,
    display: DisplayId,
    anchor: MenuAnchor,
}

/// The shell's tray state.
#[derive(Default)]
pub(crate) struct TrayState {
    /// Every item, in the order they appeared.
    pub(crate) items: Vec<TrayItem>,
    pub(crate) drawer: Option<TrayDrawer>,
    pending_menu: Option<PendingMenu>,
    next_token: u64,
    next_drawer: u64,
    /// A tray icon currently pressed or being dragged via Wayland drag-and-drop.
    pub(crate) drag: Option<TrayDrag>,
}

impl TrayState {
    pub(crate) fn item(&self, address: &str) -> Option<&TrayItem> {
        self.items.iter().find(|item| item.address == address)
    }

    /// The address of the tray item currently being dragged across surfaces, if any.
    pub(crate) fn active_drag_address(&self) -> Option<&str> {
        self.drag
            .as_ref()
            .filter(|drag| drag.active)
            .map(|drag| drag.address.as_str())
    }

    /// Whether a pinned taskbar icon is currently being dragged.
    pub(crate) fn dragging_from_taskbar(&self) -> bool {
        self.drag
            .as_ref()
            .is_some_and(|drag| drag.active && matches!(drag.origin, TrayDragOrigin::Taskbar(_)))
    }
}

thread_local! {
    /// Chevron masks by physical size and shape step.
    static CHEVRONS: RefCell<HashMap<(u32, u32), Arc<Image>>> = RefCell::new(HashMap::new());
}

/// The chevron's mask, `physical` pixels square: pointing up at `turn` 0, flat halfway and
/// pointing down at 1, drawn in the one-unit stroke of the shell's 16-unit icons.
pub(crate) fn chevron_mask(physical: u32, turn: f32) -> Arc<Image> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the step is a small non-negative count"
    )]
    let step = (turn.clamp(0.0, 1.0) * CHEVRON_STEPS).round() as u32;
    let physical = physical.clamp(1, 256);
    CHEVRONS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(mask) = cache.get(&(physical, step)) {
            return Arc::clone(mask);
        }
        let mask = Arc::new(draw_chevron(physical, coordinate(step) / CHEVRON_STEPS));
        if cache.len() > 256 {
            cache.clear();
        }
        cache.insert((physical, step), Arc::clone(&mask));
        mask
    })
}

fn draw_chevron(physical: u32, turn: f32) -> Image {
    let unit = coordinate(physical) / 16.0;
    // Arms 3.5 units wide and 2 units tall about the centre, their tips swinging through flat.
    // The centre sits on a half unit, so the flat stroke covers one whole row of pixels.
    let rise = 2.0 * (1.0 - 2.0 * turn);
    let points = [
        (4.5 * unit, (8.5 + rise) * unit),
        (8.0 * unit, (8.5 - rise) * unit),
        (11.5 * unit, (8.5 + rise) * unit),
    ];
    let half_stroke = 0.5 * unit;
    let mut pixels = Vec::with_capacity(usize::try_from(physical * physical * 4).unwrap_or(0));
    for y in 0..physical {
        for x in 0..physical {
            let point = (coordinate(x) + 0.5, coordinate(y) + 0.5);
            let distance = segment_distance(point, points[0], points[1])
                .min(segment_distance(point, points[1], points[2]));
            let coverage = (half_stroke - distance + 0.5).clamp(0.0, 1.0);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "coverage is between 0 and 1"
            )]
            let alpha = (coverage * 255.0).round() as u8;
            pixels.extend_from_slice(&[255, 255, 255, alpha]);
        }
    }
    Image::from_rgba(physical, physical, pixels).expect("pixels match the size")
}

fn segment_distance(point: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = dx * dx + dy * dy;
    let t = if length <= f32::EPSILON {
        0.0
    } else {
        (((point.0 - a.0) * dx + (point.1 - a.1) * dy) / length).clamp(0.0, 1.0)
    };
    let (nearest_x, nearest_y) = (a.0 + t * dx, a.1 + t * dy);
    ((point.0 - nearest_x).powi(2) + (point.1 - nearest_y).powi(2)).sqrt()
}

/// The drawer panel's size for `count` icons.
fn drawer_size(count: usize) -> (u32, u32) {
    let columns = count.clamp(1, DRAWER_COLUMNS);
    let rows = count.max(1).div_ceil(DRAWER_COLUMNS);
    let span = |cells: usize| u32::try_from(cells).unwrap_or(1) * CELL + DRAWER_PADDING * 2;
    (span(columns), span(rows))
}

/// Cell `index`, relative to the drawer panel.
fn drawer_cell(index: usize, rtl: bool, count: usize) -> Rect {
    let columns = count.clamp(1, DRAWER_COLUMNS);
    let column = index % columns;
    let column = if rtl { columns - 1 - column } else { column };
    let row = index / columns;
    Rect::new(
        DRAWER_PADDING + u32::try_from(column).unwrap_or(0) * CELL,
        DRAWER_PADDING + u32::try_from(row).unwrap_or(0) * CELL,
        CELL,
        CELL,
    )
}

impl Shell {
    pub(crate) fn handle_tray_event(&mut self, event: TrayEvent, cx: &mut ShellContext<'_>) {
        match event {
            TrayEvent::Item(item) => {
                if let TrayIcon::Named(name) = &item.icon {
                    let scales: Vec<f32> = self.panels.values().map(|panel| panel.scale).collect();
                    for scale in scales {
                        self.queue_icons([name.clone()], TRAY_ICON, scale, cx);
                    }
                }
                match self
                    .tray
                    .items
                    .iter_mut()
                    .find(|known| known.address == item.address)
                {
                    Some(known) => *known = *item,
                    None => self.tray.items.push(*item),
                }
            }
            TrayEvent::Removed(address) => {
                self.tray.items.retain(|item| item.address != address);
            }
            TrayEvent::Menu {
                address,
                token,
                nodes,
            } => {
                let Some(pending) = self
                    .tray
                    .pending_menu
                    .take_if(|pending| pending.token == token && pending.address == address)
                else {
                    return;
                };
                if let Some(item) = self.tray.item(&address).cloned() {
                    let rows = self.tray_menu_rows(&item, &nodes);
                    self.show_menu(pending.display, rows, pending.anchor, cx);
                }
                return;
            }
        }
        self.tray_changed(cx);
    }

    /// Lays the taskbars out again and fits the drawer to what it now holds.
    pub(crate) fn tray_changed(&mut self, cx: &mut ShellContext<'_>) {
        self.refresh_panels(cx);
        let Some(display) = self.tray.drawer.as_ref().map(|drawer| drawer.display) else {
            return;
        };
        if self.tray_lists(display).1.is_empty() && !self.tray.dragging_from_taskbar() {
            self.close_tray_drawer(cx);
        } else {
            self.place_tray_drawer(cx);
        }
    }

    /// The items on `display`'s taskbar, in order, and those in its drawer.
    pub(crate) fn tray_lists(&self, display: DisplayId) -> (Vec<&TrayItem>, Vec<&TrayItem>) {
        let (mut pinned, drawer) = arrange(
            &self.tray.items,
            &self.preferences.tray_pins,
            &self.preferences.tray_order,
        );
        let room = self
            .panels
            .get(&display)
            .map_or(0, |panel| panel.bar.tray.len());
        let overflow = pinned.split_off(room.min(pinned.len()));
        (pinned, overflow.into_iter().chain(drawer).collect())
    }

    /// How many items are pinned and whether any wait in the drawer, before the taskbar's
    /// width limits how many pinned ones it shows.
    pub(crate) fn tray_counts(&self) -> (usize, bool) {
        let (pinned, drawer) = arrange(
            &self.tray.items,
            &self.preferences.tray_pins,
            &self.preferences.tray_order,
        );
        (
            pinned.len(),
            !drawer.is_empty() || self.tray.dragging_from_taskbar(),
        )
    }

    /// The image an item shows at `scale`.
    pub(crate) fn tray_icon(&self, item: &TrayItem, scale: f32) -> Arc<Image> {
        match &item.icon {
            TrayIcon::Named(name) => self.app_icon(name, TRAY_ICON, scale),
            TrayIcon::Pixmap(image) => Arc::clone(image),
            TrayIcon::None => self.app_icon("", TRAY_ICON, scale),
        }
    }

    /// Opens the drawer above `display`'s chevron, or closes it when it is open.
    pub(crate) fn toggle_tray_drawer(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        if self.tray_drawer_open(display) {
            self.close_tray_drawer(cx);
            return;
        }
        self.open_tray_drawer(display, cx);
    }

    /// Opens the drawer above `display`'s chevron when it is not already open there.
    pub(crate) fn open_tray_drawer(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        if self.tray_drawer_open(display) {
            return;
        }
        self.close_tray_drawer(cx);
        self.close_sound_panel(cx);
        self.hide_bar_tooltip(cx);
        self.close_all_menus(cx);
        self.close_picker(cx);
        let Some(placement) = self.tray_drawer_placement(display, cx) else {
            return;
        };
        let shaped = self.shaped_panels() && self.theme.transparency != Transparency::Opaque;
        let radius = if shaped { PANEL_RADIUS } else { 0 };
        let surface = cx.open_layer(popup_layer_spec(
            display,
            DRAWER_NAMESPACE,
            placement.surface,
            LayerKeyboard::Exclusive,
            Some(crate::popup::rounded_rect_region(placement.panel, radius)),
            self.strings().a11y_tray.clone(),
            true,
            true,
        ));
        self.tray.next_drawer = self.tray.next_drawer.wrapping_add(1);
        let id = self.tray.next_drawer;
        self.surface_roles
            .insert(surface, SurfaceRole::TrayDrawer(id));
        self.tray.drawer = Some(TrayDrawer {
            id,
            display,
            surface,
            placement,
            shaped,
            hovered: None,
            pressed: None,
        });
        self.refresh_chevrons(cx);
    }

    pub(crate) fn close_tray_drawer(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(drawer) = self.tray.drawer.take() {
            if self
                .tray
                .pending_menu
                .as_ref()
                .is_some_and(|pending| matches!(pending.anchor, MenuAnchor::Above { .. }))
            {
                self.tray.pending_menu = None;
            }
            self.dismiss_surface(drawer.surface, cx);
            self.refresh_chevrons(cx);
        }
    }

    /// Lets each taskbar's chevron turn toward whether its drawer is open.
    fn refresh_chevrons(&mut self, cx: &mut ShellContext<'_>) {
        for panel in self.panels.values() {
            cx.mark_dirty(panel.surface);
        }
    }

    /// Whether the drawer is open on `display`.
    pub(crate) fn tray_drawer_open(&self, display: DisplayId) -> bool {
        self.tray
            .drawer
            .as_ref()
            .is_some_and(|drawer| drawer.display == display)
    }

    /// Where the drawer goes: centred above the chevron, inside the work area.
    fn tray_drawer_placement(
        &self,
        display: DisplayId,
        cx: &ShellContext<'_>,
    ) -> Option<PopupSurface> {
        let chevron = self.panels.get(&display)?.bar.chevron?;
        let count = self.tray_lists(display).1.len();
        if count == 0 && !self.tray.dragging_from_taskbar() {
            return None;
        }
        let work_area = self.work_area(display, cx)?;
        let (output_width, output_height) = self.output_size(display, cx)?;
        let (width, height) = drawer_size(count);
        let centre = chevron.x + chevron.width / 2;
        let panel = layout::menu_above(work_area, centre.saturating_sub(width / 2), width, height);
        let shaped = self.shaped_panels() && self.theme.transparency != Transparency::Opaque;
        let margin = if shaped { SHADOW_MARGIN } else { 0 };
        Some(layout::popup_surface(
            panel,
            margin,
            output_width,
            output_height,
        ))
    }

    /// Moves and resizes the open drawer to fit its icons.
    fn place_tray_drawer(&mut self, cx: &mut ShellContext<'_>) {
        let Some(display) = self.tray.drawer.as_ref().map(|drawer| drawer.display) else {
            return;
        };
        let Some(placement) = self.tray_drawer_placement(display, cx) else {
            self.close_tray_drawer(cx);
            return;
        };
        if let Some(drawer) = &mut self.tray.drawer {
            if drawer.placement != placement {
                drawer.placement = placement;
                cx.place_layer(drawer.surface, placement.surface);
            }
            cx.mark_dirty(drawer.surface);
        }
    }

    /// Paints the drawer and builds its accessibility tree.
    pub(crate) fn paint_tray_drawer(
        &self,
        id: u64,
        logical_size: (u32, u32),
        scale: f32,
        scene: &mut Scene,
    ) -> PaintOutput {
        let Some(drawer) = self.tray.drawer.as_ref().filter(|drawer| drawer.id == id) else {
            return PaintOutput::default();
        };
        let theme = self.surface_theme_for_display(drawer.display, DRAWER_NAMESPACE);
        let panel = drawer.placement.panel;
        let radius = if drawer.shaped { PANEL_RADIUS } else { 0 };
        if drawer.shaped {
            glass::popup_shadow(scene, panel, radius);
        }
        glass::panel(scene, panel, &theme, theme.menu_fill, radius);
        let blur = if theme.transparency == Transparency::Opaque {
            BlurRequest::Off
        } else {
            self.popup_blur(panel, radius, drawer.shaped)
        };
        let rtl = self.theme.is_rtl();
        let items = self.tray_lists(drawer.display).1;
        let mut tree = TreeBuilder::new(self.strings().a11y_tray.clone(), logical_size);
        let list_id = tree.alloc();
        tree.add_root_child(list_id);
        let mut children = Vec::new();
        let dragged = self.tray.active_drag_address();
        if items.is_empty() && drawer.hovered == Some(0) {
            let cell = drawer_cell(0, rtl, 1);
            let tile = Bounds::from(Rect::new(
                panel.x + cell.x,
                panel.y + cell.y,
                cell.width,
                cell.height,
            ))
            .inset(2.0, 2.0);
            scene.quad(Quad::filled(tile, theme.hover).rounded(CELL_RADIUS));
        }
        for (index, item) in items.iter().enumerate() {
            let cell = drawer_cell(index, rtl, items.len());
            let cell = Rect::new(panel.x + cell.x, panel.y + cell.y, cell.width, cell.height);
            let tile = Bounds::from(cell).inset(2.0, 2.0);
            let lit = drawer.hovered == Some(index);
            let pressed = lit && drawer.pressed.is_some_and(|(_, at)| at == index);
            let fill = if pressed {
                Some(theme.pressed)
            } else if lit {
                Some(theme.hover)
            } else {
                None
            };
            if let Some(fill) = fill {
                scene.quad(Quad::filled(tile, fill).rounded(CELL_RADIUS));
            }
            let size = coordinate(TRAY_ICON);
            let bounds = Bounds::new(
                coordinate(cell.x) + (coordinate(cell.width) - size) / 2.0,
                coordinate(cell.y) + (coordinate(cell.height) - size) / 2.0,
                size,
                size,
            );
            let icon = self.tray_icon(item, scale);
            let alpha = if dragged == Some(item.address.as_str()) {
                0.3
            } else {
                1.0
            };
            scene.image(bounds, &icon, alpha);
            let node_id = tree.alloc();
            let mut node = a11y::node(Role::Button, item.label().to_owned(), cell);
            a11y::clickable(&mut node);
            node.add_action(accesskit::Action::ShowContextMenu);
            tree.push(node_id, node);
            tree.bind_target(node_id, A11yTarget::TrayItem(item.address.clone()));
            children.push(node_id);
        }
        let mut list_node = a11y::node(Role::List, self.strings().a11y_tray.clone(), panel);
        list_node.set_children(children);
        tree.push(list_id, list_node);
        PaintOutput {
            blur: Some(blur),
            reduced_motion: self.preferences.reduced_motion,
            input_region: InputRegionUpdate::Set(Some(crate::popup::rounded_rect_region(
                panel, radius,
            ))),
            a11y: Some(tree.finish()),
            ..PaintOutput::default()
        }
    }

    /// The drawer icon under surface-local `(x, y)`.
    fn drawer_hit(&self, x: f32, y: f32) -> Option<usize> {
        let drawer = self.tray.drawer.as_ref()?;
        let count = self.tray_lists(drawer.display).1.len();
        let panel = drawer.placement.panel;
        let rtl = self.theme.is_rtl();
        (0..count).find(|&index| {
            let cell = drawer_cell(index, rtl, count);
            Bounds::from(Rect::new(
                panel.x + cell.x,
                panel.y + cell.y,
                cell.width,
                cell.height,
            ))
            .contains(x, y)
        })
    }

    pub(crate) fn tray_drawer_key(&mut self, event: &KeyEvent, cx: &mut ShellContext<'_>) {
        if event.key == "escape" {
            self.close_tray_drawer(cx);
        }
    }

    /// Starts a system-wide Wayland drag for the currently pressed tray icon.
    pub(crate) fn begin_tray_drag(
        &mut self,
        origin_surface: SurfaceId,
        cx: &mut ShellContext<'_>,
    ) -> bool {
        let Some((address, display)) =
            self.tray
                .drag
                .as_ref()
                .filter(|drag| !drag.active)
                .map(|drag| {
                    let display = match drag.origin {
                        TrayDragOrigin::Drawer(display) | TrayDragOrigin::Taskbar(display) => {
                            display
                        }
                    };
                    (drag.address.clone(), display)
                })
        else {
            return false;
        };
        let scale = self.panels.get(&display).map_or(1.0, |panel| panel.scale);
        let Some(icon) = self
            .tray
            .item(&address)
            .map(|item| self.tray_icon(item, scale))
        else {
            self.tray.drag = None;
            return false;
        };
        self.cancel_hover_timer(cx);
        self.cancel_tooltip_timer(cx);
        self.hide_bar_tooltip(cx);
        if !cx.start_tray_drag(origin_surface, &icon, TRAY_ICON) {
            return false;
        }
        if let Some(drag) = &mut self.tray.drag {
            drag.active = true;
        }
        if let Some(drawer) = &mut self.tray.drawer {
            drawer.pressed = None;
            drawer.hovered = None;
            cx.mark_dirty(drawer.surface);
        }
        let displays: Vec<DisplayId> = self.panels.keys().copied().collect();
        for panel_display in displays {
            if let Some(panel) = self.panels.get_mut(&panel_display) {
                panel.ui.clear_pointer();
            }
            self.sync_taskbar_pointer(panel_display, cx);
        }
        self.refresh_panels(cx);
        true
    }

    /// Whether `surface` accepts drops of an active tray-icon drag.
    pub(crate) fn accepts_tray_drag(&self, surface: SurfaceId) -> bool {
        self.tray.drag.as_ref().is_some_and(|drag| drag.active)
            && matches!(
                self.surface_roles.get(&surface),
                Some(SurfaceRole::Taskbar(_) | SurfaceRole::TrayDrawer(_))
            )
    }

    /// Handles Wayland drag-and-drop events for an internal tray-icon drag.
    pub(crate) fn handle_tray_drag(&mut self, event: DragEvent, cx: &mut ShellContext<'_>) {
        match event {
            DragEvent::Enter { surface, x, y } | DragEvent::Motion { surface, x, y } => {
                self.tray_drag_hover(surface, x, y, cx);
            }
            DragEvent::Leave => {
                if let Some(drawer) = &mut self.tray.drawer
                    && drawer.hovered.take().is_some()
                {
                    cx.mark_dirty(drawer.surface);
                }
            }
            DragEvent::Drop { surface, x, y } => {
                let Some(drag) = self.tray.drag.take() else {
                    return;
                };
                if let Some(drawer) = &mut self.tray.drawer {
                    drawer.hovered = None;
                }
                self.tray_drag_drop(&drag, surface, x, y, cx);
            }
            DragEvent::Ended => {
                if self.tray.drag.take().is_some() {
                    if let Some(drawer) = &mut self.tray.drawer {
                        drawer.hovered = None;
                    }
                    self.tray_changed(cx);
                }
            }
        }
    }

    fn tray_drag_hover(&mut self, surface: SurfaceId, x: f32, y: f32, cx: &mut ShellContext<'_>) {
        match self.surface_roles.get(&surface).copied() {
            Some(SurfaceRole::Taskbar(display)) => {
                if self.tray.dragging_from_taskbar()
                    && matches!(self.taskbar_hit(display, x, y), Some((BarHit::Chevron, _)))
                    && !self.tray_drawer_open(display)
                {
                    self.open_tray_drawer(display, cx);
                }
                if let Some(drawer) = &mut self.tray.drawer
                    && drawer.hovered.take().is_some()
                {
                    cx.mark_dirty(drawer.surface);
                }
            }
            Some(SurfaceRole::TrayDrawer(id)) => {
                let Some(display) = self
                    .tray
                    .drawer
                    .as_ref()
                    .filter(|drawer| drawer.id == id)
                    .map(|drawer| drawer.display)
                else {
                    return;
                };
                let hit = self
                    .drawer_hit(x, y)
                    .or_else(|| self.tray_lists(display).1.is_empty().then_some(0));
                if let Some(drawer) = &mut self.tray.drawer
                    && drawer.hovered != hit
                {
                    drawer.hovered = hit;
                    cx.mark_dirty(drawer.surface);
                }
            }
            _ => {}
        }
    }

    fn tray_drag_drop(
        &mut self,
        drag: &TrayDrag,
        surface: SurfaceId,
        x: f32,
        y: f32,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(key) = self.tray.item(&drag.address).map(|item| item.key.clone()) else {
            self.tray_changed(cx);
            return;
        };
        match self.surface_roles.get(&surface).copied() {
            Some(SurfaceRole::Taskbar(display)) => match drag.origin {
                TrayDragOrigin::Drawer(_) => {
                    let before = self.tray_pin_before(display, x);
                    self.edit_preferences(
                        |preferences| place(&mut preferences.tray_pins, &key, before.as_deref()),
                        cx,
                    );
                }
                TrayDragOrigin::Taskbar(_) => {
                    if matches!(self.taskbar_hit(display, x, y), Some((BarHit::Chevron, _))) {
                        self.unpin_tray(&key, cx);
                        return;
                    }
                    let before = self
                        .tray_pin_before(display, x)
                        .filter(|before| *before != key);
                    self.edit_preferences(
                        |preferences| place(&mut preferences.tray_pins, &key, before.as_deref()),
                        cx,
                    );
                }
            },
            Some(SurfaceRole::TrayDrawer(id)) => {
                let Some(display) = self
                    .tray
                    .drawer
                    .as_ref()
                    .filter(|drawer| drawer.id == id)
                    .map(|drawer| drawer.display)
                else {
                    self.tray_changed(cx);
                    return;
                };
                let target = self.drawer_hit(x, y);
                match drag.origin {
                    TrayDragOrigin::Taskbar(_) => {
                        self.unpin_tray_at(display, &key, target, cx);
                        return;
                    }
                    TrayDragOrigin::Drawer(_) => {
                        if let Some(target) = target {
                            self.reorder_drawer_item(display, &key, target, cx);
                            return;
                        }
                    }
                }
            }
            _ => {}
        }
        self.tray_changed(cx);
    }

    /// The output-local cell and above-drawer menu anchor for cell `index` in the open drawer.
    fn drawer_cell_anchor(&self, display: DisplayId, index: usize) -> (Rect, MenuAnchor) {
        if let Some(placement) = self
            .tray
            .drawer
            .as_ref()
            .filter(|drawer| drawer.display == display)
            .map(|drawer| drawer.placement)
        {
            let count = self.tray_lists(display).1.len();
            let cell = drawer_cell(index, self.theme.is_rtl(), count);
            let rect = Rect::new(
                placement.surface.x + placement.panel.x + cell.x,
                placement.surface.y + placement.panel.y + cell.y,
                cell.width,
                cell.height,
            );
            let above_y = placement.surface.y + placement.panel.y;
            (
                rect,
                MenuAnchor::Above {
                    anchor: rect,
                    above_y,
                },
            )
        } else {
            let rect = Rect::new(0, 0, CELL, CELL);
            (rect, MenuAnchor::Control(rect))
        }
    }

    pub(crate) fn tray_drawer_pointer(&mut self, event: PointerEvent, cx: &mut ShellContext<'_>) {
        let Some((display, drawer_surface)) = self
            .tray
            .drawer
            .as_ref()
            .map(|drawer| (drawer.display, drawer.surface))
        else {
            return;
        };
        match event {
            PointerEvent::Enter { x, y } | PointerEvent::Motion { x, y } => {
                if self.tray.drag.as_ref().is_some_and(|drag| {
                    drag.origin == TrayDragOrigin::Drawer(display)
                        && !drag.active
                        && drag.past_threshold(x, y)
                }) && self.begin_tray_drag(drawer_surface, cx)
                {
                    return;
                }
                let hovered = self.drawer_hit(x, y);
                if let Some(drawer) = &mut self.tray.drawer {
                    drawer.hovered = hovered;
                    cx.mark_dirty(drawer.surface);
                }
            }
            PointerEvent::Leave => {
                if let Some(drawer) = &mut self.tray.drawer {
                    drawer.hovered = None;
                    cx.mark_dirty(drawer.surface);
                }
            }
            PointerEvent::Press { button, x, y } => {
                // Clicking anywhere in the drawer closes an open item menu while keeping the
                // drawer itself open.
                if !self.menus.is_empty() {
                    self.close_all_menus(cx);
                }
                self.tray.pending_menu = None;
                let hit = self.drawer_hit(x, y);
                let address = hit.and_then(|index| {
                    self.tray_lists(display)
                        .1
                        .get(index)
                        .map(|item| item.address.clone())
                });
                if button == PointerButton::Left {
                    self.tray.drag = address.map(|address| {
                        TrayDrag::new(address, TrayDragOrigin::Drawer(display), x, y)
                    });
                }
                if let Some(drawer) = &mut self.tray.drawer {
                    drawer.pressed = hit.map(|index| (button, index));
                    cx.mark_dirty(drawer.surface);
                }
            }
            PointerEvent::Release { button, x, y } => {
                if button == PointerButton::Left
                    && let Some(drag) = self
                        .tray
                        .drag
                        .take_if(|drag| drag.origin == TrayDragOrigin::Drawer(display))
                    && drag.active
                {
                    cx.cancel_tray_drag();
                    self.tray_changed(cx);
                    return;
                }
                let Some(drawer) = &mut self.tray.drawer else {
                    return;
                };
                let pressed = drawer.pressed.take();
                cx.mark_dirty(drawer.surface);
                let Some((pressed_button, index)) = pressed else {
                    return;
                };
                if pressed_button != button || self.drawer_hit(x, y) != Some(index) {
                    return;
                }
                let Some(item) = self
                    .tray_lists(display)
                    .1
                    .get(index)
                    .map(|item| (*item).clone())
                else {
                    return;
                };
                let (cell, menu_anchor) = self.drawer_cell_anchor(display, index);
                self.tray_click(display, &item, button, cell, menu_anchor, cx);
            }
            PointerEvent::Scroll(scroll) => {
                if let Some(index) = self.drawer_hit(scroll.x, scroll.y)
                    && let Some(item) = self.tray_lists(display).1.get(index)
                    && let Some(down) = scroll.down()
                {
                    self.requests.tray(TrayRequest::Scroll {
                        address: item.address.clone(),
                        delta: if down { -WHEEL_NOTCH } else { WHEEL_NOTCH },
                    });
                }
            }
        }
    }

    /// Moves drawer item `key` to cell `target`, keeping absent keys in their saved order.
    fn reorder_drawer_item(
        &mut self,
        display: DisplayId,
        key: &str,
        target: usize,
        cx: &mut ShellContext<'_>,
    ) {
        let keys: Vec<String> = self
            .tray_lists(display)
            .1
            .iter()
            .map(|item| item.key.clone())
            .collect();
        let Some(from) = keys.iter().position(|candidate| candidate == key) else {
            return;
        };
        if from == target {
            self.tray_changed(cx);
            return;
        }
        let mut reordered = keys;
        let moved = reordered.remove(from);
        reordered.insert(target.min(reordered.len()), moved);
        self.save_drawer_order(reordered, cx);
        self.tray_changed(cx);
    }

    /// Unpins `key` and inserts it at `target` in `display`'s drawer (or at the end if `None`).
    fn unpin_tray_at(
        &mut self,
        display: DisplayId,
        key: &str,
        target: Option<usize>,
        cx: &mut ShellContext<'_>,
    ) {
        let mut reordered: Vec<String> = self
            .tray_lists(display)
            .1
            .iter()
            .map(|item| item.key.clone())
            .filter(|candidate| candidate != key)
            .collect();
        let index = target.unwrap_or(reordered.len()).min(reordered.len());
        reordered.insert(index, key.to_owned());
        self.edit_preferences(
            |preferences| {
                preferences.tray_pins.retain(|pin| pin != key);
                let absent: Vec<String> = preferences
                    .tray_order
                    .iter()
                    .filter(|candidate| !reordered.contains(candidate))
                    .cloned()
                    .collect();
                reordered.extend(absent);
                reordered.truncate(crate::preferences::MAX_TRAY_ITEMS);
                preferences.tray_order = reordered;
            },
            cx,
        );
        self.tray_changed(cx);
    }

    fn save_drawer_order(&mut self, mut reordered: Vec<String>, cx: &mut ShellContext<'_>) {
        self.edit_preferences(
            |preferences| {
                // The drawer's icons in their new order lead; keys of absent icons keep theirs.
                let absent: Vec<String> = preferences
                    .tray_order
                    .iter()
                    .filter(|key| !reordered.contains(key))
                    .cloned()
                    .collect();
                reordered.extend(absent);
                reordered.truncate(crate::preferences::MAX_TRAY_ITEMS);
                preferences.tray_order = reordered;
            },
            cx,
        );
    }

    /// The pinned icon a drop at taskbar `x` goes before, or `None` for the end.
    fn tray_pin_before(&self, display: DisplayId, x: f32) -> Option<String> {
        let panel = self.panels.get(&display)?;
        let rtl = self.theme.is_rtl();
        let pinned = self.tray_lists(display).0;
        panel.bar.tray.iter().zip(pinned).find_map(|(slot, item)| {
            let centre = coordinate(slot.x) + coordinate(slot.width) / 2.0;
            let before = if rtl { x > centre } else { x < centre };
            before.then(|| item.key.clone())
        })
    }

    pub(crate) fn pin_tray(&mut self, key: &str, cx: &mut ShellContext<'_>) {
        self.edit_preferences(
            |preferences| place(&mut preferences.tray_pins, key, None),
            cx,
        );
        self.tray_changed(cx);
    }

    /// Unpins `key`, which goes back to the end of the drawer.
    pub(crate) fn unpin_tray(&mut self, key: &str, cx: &mut ShellContext<'_>) {
        self.edit_preferences(
            |preferences| {
                preferences.tray_pins.retain(|pin| pin != key);
                place(&mut preferences.tray_order, key, None);
            },
            cx,
        );
        self.tray_changed(cx);
    }

    /// Runs a click on `item`, whose control sits at output-local `control`, anchoring any menu
    /// with `menu_anchor`.
    pub(crate) fn tray_click(
        &mut self,
        display: DisplayId,
        item: &TrayItem,
        button: PointerButton,
        control: Rect,
        menu_anchor: MenuAnchor,
        cx: &mut ShellContext<'_>,
    ) {
        let (x, y) = self.desktop_point(display, control, cx);
        let address = item.address.clone();
        match button {
            PointerButton::Left if item.item_is_menu => {
                self.open_tray_menu(display, item, menu_anchor, cx);
            }
            PointerButton::Left => {
                self.close_tray_drawer(cx);
                self.requests.tray(TrayRequest::Activate { address, x, y });
            }
            PointerButton::Middle => {
                self.close_tray_drawer(cx);
                self.requests
                    .tray(TrayRequest::SecondaryActivate { address, x, y });
            }
            PointerButton::Right => self.open_tray_menu(display, item, menu_anchor, cx),
        }
    }

    /// The desktop position of the centre of output-local `rect` on `display`.
    fn desktop_point(&self, display: DisplayId, rect: Rect, cx: &ShellContext<'_>) -> (i32, i32) {
        let origin = Self::find_display_output(&self.snapshot, display, cx)
            .map_or((0, 0), |output| (output.geometry[0], output.geometry[1]));
        let local = (
            i64::from(rect.x + rect.width / 2),
            i64::from(rect.y + rect.height / 2),
        );
        (
            i32::try_from(origin.0 + local.0).unwrap_or(0),
            i32::try_from(origin.1 + local.1).unwrap_or(0),
        )
    }

    /// Shows `item`'s menu at `anchor`: the application's rows, once it sends them, and the row
    /// that pins or unpins it.
    pub(crate) fn open_tray_menu(
        &mut self,
        display: DisplayId,
        item: &TrayItem,
        anchor: MenuAnchor,
        cx: &mut ShellContext<'_>,
    ) {
        if matches!(anchor, MenuAnchor::Control(_)) {
            self.close_tray_drawer(cx);
        }
        if !item.has_menu {
            let rows = self.tray_menu_rows(item, &[]);
            self.show_menu(display, rows, anchor, cx);
            return;
        }
        self.tray.next_token = self.tray.next_token.wrapping_add(1);
        let token = self.tray.next_token;
        self.tray.pending_menu = Some(PendingMenu {
            token,
            address: item.address.clone(),
            display,
            anchor,
        });
        self.requests.tray(TrayRequest::Menu {
            address: item.address.clone(),
            token,
        });
    }

    /// `item`'s menu rows: the application's own, then pinning.
    fn tray_menu_rows(&self, item: &TrayItem, nodes: &[MenuNode]) -> Vec<MenuEntry> {
        let strings = self.strings();
        let application = if nodes.is_empty() {
            vec![MenuEntry::action(
                strings.open.clone(),
                icons::LAUNCH,
                MenuAction::TrayActivate(item.address.clone()),
            )]
        } else {
            menu_rows(&item.address, nodes)
        };
        let pinned = self.preferences.tray_pins.contains(&item.key);
        let pin = if pinned {
            MenuEntry::action(
                strings.unpin_from_taskbar.clone(),
                icons::UNPIN,
                MenuAction::TrayUnpin(item.key.clone()),
            )
        } else {
            MenuEntry::action(
                strings.pin_to_taskbar.clone(),
                icons::PIN,
                MenuAction::TrayPin(item.key.clone()),
            )
        };
        grouped([application, vec![pin]])
    }

    /// Runs a tray row from a menu.
    pub(crate) fn run_tray_action(&mut self, action: MenuAction, cx: &mut ShellContext<'_>) {
        match action {
            MenuAction::TrayActivate(address) => {
                let display = self.tray.drawer.as_ref().map(|drawer| drawer.display);
                self.close_tray_drawer(cx);
                let point = display.map_or((0, 0), |display| {
                    self.desktop_point(display, Rect::new(0, 0, 0, 0), cx)
                });
                self.requests.tray(TrayRequest::Activate {
                    address,
                    x: point.0,
                    y: point.1,
                });
            }
            MenuAction::TrayMenuItem { address, id, .. } => {
                self.close_tray_drawer(cx);
                self.click_tray_menu_item(address, id);
            }
            MenuAction::TrayPin(key) => self.pin_tray(&key, cx),
            MenuAction::TrayUnpin(key) => self.unpin_tray(&key, cx),
            _ => {}
        }
    }

    /// Tells the application that its menu row `id` at `address` was clicked.
    pub(crate) fn click_tray_menu_item(&mut self, address: String, id: i32) {
        self.requests.tray(TrayRequest::MenuClicked { address, id });
    }

    /// Runs an accessibility click or context-menu request on a tray icon.
    pub(crate) fn tray_a11y(
        &mut self,
        display: DisplayId,
        address: &str,
        button: PointerButton,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(item) = self.tray.item(address).cloned() else {
            return;
        };
        let (pinned, drawer_items) = self.tray_lists(display);
        let (control, menu_anchor) = if let Some(slot) =
            self.panels.get(&display).and_then(|panel| {
                let index = pinned.iter().position(|pinned| pinned.address == address)?;
                panel.bar.tray.get(index).copied()
            }) {
            (slot, MenuAnchor::Control(slot))
        } else if let Some(index) = drawer_items
            .iter()
            .position(|candidate| candidate.address == address)
            && self.tray_drawer_open(display)
        {
            self.drawer_cell_anchor(display, index)
        } else {
            let rect = self
                .panels
                .get(&display)
                .and_then(|panel| panel.bar.chevron)
                .unwrap_or(Rect::new(0, 0, CELL, CELL));
            (rect, MenuAnchor::Control(rect))
        };
        self.tray_click(display, &item, button, control, menu_anchor, cx);
    }
}

/// The application's menu rows for `address`, as the shell's rows.
fn menu_rows(address: &str, nodes: &[MenuNode]) -> Vec<MenuEntry> {
    nodes
        .iter()
        .map(|node| {
            if node.separator {
                return MenuEntry::separator();
            }
            let action =
                (node.enabled && node.children.is_empty()).then(|| MenuAction::TrayMenuItem {
                    address: address.to_owned(),
                    id: node.id,
                    radio: node.radio,
                });
            MenuEntry {
                label: node.label.clone(),
                icon: RowIcon::None,
                action,
                submenu: menu_rows(address, &node.children),
                destructive: false,
                toggled: node.toggle,
                separator: false,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chevron_turns_from_up_to_down() {
        let column = |mask: &Image, y: u32| mask.pixel(8, y).expect("in the mask")[3];
        let up = draw_chevron(16, 0.0);
        let down = draw_chevron(16, 1.0);
        // Pointing up, the apex is near the top; pointing down, near the bottom.
        assert!(column(&up, 6) > 128 && column(&up, 10) < 64);
        assert!(column(&down, 10) > 128 && column(&down, 6) < 64);
        let flat = draw_chevron(16, 0.5);
        assert!(column(&flat, 8) > 128);
    }

    #[test]
    fn the_drawer_wraps_its_icons_into_rows_of_five() {
        let pad = DRAWER_PADDING * 2;
        assert_eq!(drawer_size(3), (3 * CELL + pad, CELL + pad));
        assert_eq!(drawer_size(7), (5 * CELL + pad, 2 * CELL + pad));
        assert_eq!(
            drawer_cell(6, false, 7),
            Rect::new(DRAWER_PADDING + CELL, DRAWER_PADDING + CELL, CELL, CELL)
        );
        assert_eq!(
            drawer_cell(0, true, 7),
            Rect::new(DRAWER_PADDING + 4 * CELL, DRAWER_PADDING, CELL, CELL)
        );
    }

    #[test]
    fn application_menus_keep_disabled_rows_inert_and_open_submenus() {
        let nodes = [
            MenuNode {
                id: 1,
                label: "Quit".into(),
                enabled: true,
                toggle: None,
                radio: false,
                separator: false,
                children: Vec::new(),
            },
            MenuNode {
                id: 2,
                label: "Status".into(),
                enabled: false,
                toggle: Some(true),
                radio: false,
                separator: false,
                children: Vec::new(),
            },
            MenuNode {
                id: 3,
                label: "More".into(),
                enabled: true,
                toggle: None,
                radio: false,
                separator: false,
                children: vec![MenuNode {
                    id: 4,
                    label: "Inner".into(),
                    enabled: true,
                    toggle: None,
                    radio: false,
                    separator: false,
                    children: Vec::new(),
                }],
            },
        ];
        let rows = menu_rows(":1.2/item", &nodes);
        assert_eq!(
            rows[0].action,
            Some(MenuAction::TrayMenuItem {
                address: ":1.2/item".into(),
                id: 1,
                radio: false,
            })
        );
        assert_eq!(rows[1].action, None);
        assert_eq!(rows[1].toggled, Some(true));
        assert_eq!(rows[2].action, None);
        assert_eq!(rows[2].submenu.len(), 1);
    }
}
