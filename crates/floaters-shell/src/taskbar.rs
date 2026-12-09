//! Taskbar view: Start and Search at the inline start, application groups and overflow centred,
//! then the clock and show desktop.
//!
//! Children are positioned from the panel's [`BarLayout`], the same rectangles the compositor
//! receives as minimize targets. Clicks and keys resolve their target from the current snapshot.
use crate::{
    a11y::{self, A11yTarget, TreeBuilder},
    glass,
    groups::{GroupKey, TaskGroup},
    layout::{self, AppSlot, BarLayout},
    locale::Strings,
    popup::{HOVER_OPEN, TOOLTIP_DELAY},
    runtime::{
        DisplayId, PaintOutput, ShellContext, TimerAction,
        input::{KeyEvent, PointerButton, PointerEvent},
    },
    shell::{BarTarget, Shell},
    surface_protocols::BlurRequest,
};
use accesskit::{Action, Role};
use floaters_ipc::WindowAction;
use image::{RgbaImage, imageops::FilterType};
use std::{cell::RefCell, sync::Arc};
use thornyui::{
    Bounds, FontWeight, Glyph, Glyphs, Image, Quad, Rect, Scene, TextSystem, Theme,
    controls::{ControlState, app_icon, flat_control, focus_ring, glyph},
    text::single_line,
    theme::{LINE_HEIGHT, TEXT_CAPTION, TEXT_CONTROL, Transparency},
};

const APP_ICON: u32 = 24;
/// Size of the Start mark and the Search glyph.
const START_MARK: u32 = 18;
/// Distinct pixel sizes of the Start mark kept at once, one per output scale in use.
const START_MARK_SIZES: usize = 4;
/// How far a control's square highlight tile sits inside its slot's height.
const TILE_INSET: u32 = 4;
/// How far Show desktop's tile sits inside its sliver of a slot, across.
const SLIVER_INSET: u32 = 2;
/// The running pill of a group with a focused window, and of one without.
const PILL_ACTIVE_WIDTH: u32 = 16;
const PILL_INACTIVE_WIDTH: u32 = 6;
const PILL_HEIGHT: u32 = 3;
/// Gap between the pill's bottom and the tile's.
const PILL_BOTTOM: u32 = 2;
/// The dot beside the pill when a group has several windows.
const MULTI_MARK: u32 = 3;
const MULTI_GAP: u32 = 2;
/// The launching mark along the top of a tile.
const PENDING_WIDTH: u32 = 16;
const PENDING_HEIGHT: u32 = 2;
/// Height of the divider before show desktop.
const DIVIDER_HEIGHT: u32 = 16;
/// Pointer travel before a press on a pinned button becomes a reorder.
const DRAG_THRESHOLD: f32 = 8.0;

/// The Start button's mark, decoded once and downsampled for each pixel size it is drawn at.
pub(crate) struct StartMark {
    source: RgbaImage,
    sized: RefCell<Vec<(u32, Arc<Image>)>>,
}

impl StartMark {
    pub(crate) fn load() -> Self {
        let source = image::load_from_memory_with_format(
            include_bytes!("../assets/start.png"),
            image::ImageFormat::Png,
        )
        .expect("bundled Start mark decodes")
        .into_rgba8();
        Self {
            source,
            sized: RefCell::new(Vec::new()),
        }
    }

    /// The mark `physical` pixels square, whose alpha is the shape.
    fn at(&self, physical: u32) -> Arc<Image> {
        let physical = physical.max(1);
        let mut sized = self.sized.borrow_mut();
        if let Some((_, image)) = sized.iter().find(|(size, _)| *size == physical) {
            return Arc::clone(image);
        }
        let pixels =
            image::imageops::resize(&self.source, physical, physical, FilterType::Lanczos3);
        let image = Arc::new(
            Image::from_rgba(physical, physical, pixels.into_raw()).expect("resized mark size"),
        );
        if sized.len() == START_MARK_SIZES {
            sized.remove(0);
        }
        sized.push((physical, Arc::clone(&image)));
        image
    }

    /// Draws the mark in `color`, `size` logical pixels square and centred in `slot`.
    fn paint(&self, scene: &mut Scene, slot: Rect, size: u32, color: thornyui::Rgba) {
        let logical = thornyui::geometry::coordinate(size);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the mark is small and scale factors positive"
        )]
        let physical = (logical * scene.scale()).ceil() as u32;
        let slot = Bounds::from(slot);
        let bounds = Bounds::new(
            slot.x + (slot.width - logical) / 2.0,
            slot.y + (slot.height - logical) / 2.0,
            logical,
            logical,
        );
        scene.mask(bounds, &self.at(physical), color);
    }
}

/// Which taskbar control sits under the pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BarHit {
    Start,
    Search,
    App(GroupKey),
    Overflow,
    Clock,
    ShowDesktop,
}

/// A pointer press on a pinned button that may become a reorder.
struct PinPress {
    key: GroupKey,
    start_x: f32,
    dragging: bool,
    /// Pin index under the pointer while dragging.
    target: usize,
}

/// Per-panel pointer hover and press state.
#[derive(Default)]
pub(crate) struct TaskbarState {
    hovered: Option<BarHit>,
    pressed: Option<(PointerButton, BarHit)>,
    pin_press: Option<PinPress>,
}

impl Shell {
    pub(crate) fn taskbar_key_down(
        &mut self,
        display: DisplayId,
        event: &KeyEvent,
        cx: &mut ShellContext<'_>,
    ) {
        let shift = event.modifiers.shift;
        // Controls run in reading order, so the physical arrows follow it.
        let forward = if self.theme.is_rtl() { "left" } else { "right" };
        match event.key {
            "escape" => self.leave_taskbar_navigation(display, cx),
            arrow @ ("left" | "right") => {
                let delta = if arrow == forward { 1 } else { -1 };
                self.taskbar_move_focus(display, delta, cx);
            }
            "up" => self.taskbar_move_focus(display, -1, cx),
            "down" => self.taskbar_move_focus(display, 1, cx),
            "tab" if !shift => self.taskbar_move_focus(display, 1, cx),
            "tab" if shift => self.taskbar_move_focus(display, -1, cx),
            "home" => self.taskbar_focus_edge(display, false, cx),
            "end" => self.taskbar_focus_edge(display, true, cx),
            "enter" | "space" => self.taskbar_activate(display, cx),
            "f10" if shift => {
                if let Some(BarTarget::App(key)) = self
                    .panels
                    .get(&display)
                    .and_then(|panel| panel.keyboard.clone())
                {
                    self.open_group_menu(display, &key, cx);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn taskbar_pointer(
        &mut self,
        display: DisplayId,
        event: PointerEvent,
        cx: &mut ShellContext<'_>,
    ) {
        match event {
            PointerEvent::Enter { x, y } | PointerEvent::Motion { x, y } => {
                self.taskbar_pointer_move(display, x, y, cx);
            }
            PointerEvent::Leave => {
                self.taskbar_pointer_leave(display, cx);
            }
            PointerEvent::Press { button, x, y } => {
                self.taskbar_pointer_press(display, button, x, y, cx);
            }
            PointerEvent::Release { button, x, y } => {
                self.taskbar_pointer_release(display, button, x, y, cx);
            }
            PointerEvent::Scroll { .. } => {}
        }
    }

    fn taskbar_pointer_move(
        &mut self,
        display: DisplayId,
        x: f32,
        y: f32,
        cx: &mut ShellContext<'_>,
    ) {
        // Handle pin drag reorder if left button is dragging a pinned app.
        let mut dragging_changed = false;
        let rtl = self.theme.is_rtl();
        if let Some(panel) = self.panels.get_mut(&display)
            && let Some(press) = &mut panel.ui.pin_press
        {
            if !press.dragging && (x - press.start_x).abs() >= DRAG_THRESHOLD {
                press.dragging = true;
            }
            if press.dragging {
                let pinned: Vec<&AppSlot> = panel
                    .bar
                    .apps
                    .iter()
                    .filter(|slot| {
                        panel
                            .groups
                            .get(slot.group)
                            .is_some_and(|group| group.pinned)
                    })
                    .collect();
                press.target = pinned
                    .iter()
                    .position(|slot| crate::shell::taskbar_input::pin_before(rtl, x, slot))
                    .unwrap_or_else(|| pinned.len().saturating_sub(1));
                dragging_changed = true;
            }
        }
        if dragging_changed && let Some(panel) = self.panels.get(&display) {
            cx.mark_dirty(panel.surface);
        }

        let hit = self.taskbar_hit(display, x, y);
        let hit_kind = hit.as_ref().map(|(kind, _)| kind.clone());
        let previous = self
            .panels
            .get(&display)
            .and_then(|panel| panel.ui.hovered.clone());
        if hit_kind == previous {
            return;
        }
        if let Some(panel) = self.panels.get_mut(&display) {
            panel.ui.hovered.clone_from(&hit_kind);
            cx.mark_dirty(panel.surface);
        }

        // Update hover-picker timers.
        self.cancel_hover_timer(cx);
        if matches!(previous, Some(BarHit::App(_))) {
            self.picker_schedule_hide(cx);
        }
        if let Some(BarHit::App(key)) = &hit_kind {
            if let Some(timer) = self.picker_hide_timer.take() {
                cx.cancel_timer(timer);
            }
            self.hover_timer = Some(cx.schedule_after(
                HOVER_OPEN,
                TimerAction::HoverOpen {
                    display,
                    key: key.clone(),
                },
            ));
        }

        // Update bar tooltip timers.
        self.cancel_tooltip_timer(cx);
        self.hide_bar_tooltip(cx);
        if let Some((kind, rect)) = hit
            && let Some(text) = self.taskbar_tooltip_text(display, &kind)
        {
            self.tooltip_timer = Some(cx.schedule_after(
                TOOLTIP_DELAY,
                TimerAction::BarTooltip {
                    display,
                    text,
                    rect,
                },
            ));
        }
    }

    fn taskbar_pointer_leave(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let was_hovered = self
            .panels
            .get_mut(&display)
            .and_then(|panel| panel.ui.hovered.take());
        self.cancel_hover_timer(cx);
        self.cancel_tooltip_timer(cx);
        self.hide_bar_tooltip(cx);
        if matches!(was_hovered, Some(BarHit::App(_))) {
            self.picker_schedule_hide(cx);
        }
        if let Some(panel) = self.panels.get(&display) {
            cx.mark_dirty(panel.surface);
        }
    }

    fn taskbar_pointer_press(
        &mut self,
        display: DisplayId,
        button: PointerButton,
        x: f32,
        y: f32,
        cx: &mut ShellContext<'_>,
    ) {
        self.cancel_tooltip_timer(cx);
        self.hide_bar_tooltip(cx);
        let hit = self.taskbar_hit(display, x, y).map(|(kind, _)| kind);
        if let Some(panel) = self.panels.get_mut(&display) {
            panel.ui.pressed = hit.clone().map(|h| (button, h));
            if button == PointerButton::Left
                && let Some(BarHit::App(key)) = &hit
                && panel
                    .groups
                    .iter()
                    .find(|group| group.key == *key)
                    .is_some_and(|group| group.pinned)
            {
                panel.ui.pin_press = Some(PinPress {
                    key: key.clone(),
                    start_x: x,
                    dragging: false,
                    target: 0,
                });
            }
        }
    }

    fn taskbar_pointer_release(
        &mut self,
        display: DisplayId,
        button: PointerButton,
        x: f32,
        y: f32,
        cx: &mut ShellContext<'_>,
    ) {
        let pin_press = if button == PointerButton::Left {
            self.panels
                .get_mut(&display)
                .and_then(|panel| panel.ui.pin_press.take())
        } else {
            None
        };
        if let Some(press) = pin_press
            && press.dragging
        {
            if let Some(panel) = self.panels.get_mut(&display) {
                panel.ui.pressed = None;
            }
            if let GroupKey::Desktop(desktop_id) = press.key {
                self.move_pin(desktop_id, press.target, cx);
            }
            return;
        }

        let pressed = self
            .panels
            .get_mut(&display)
            .and_then(|panel| panel.ui.pressed.take());
        let Some((pressed_button, target)) = pressed else {
            return;
        };
        if pressed_button != button {
            return;
        }
        let current = self.taskbar_hit(display, x, y).map(|(kind, _)| kind);
        if current.as_ref() != Some(&target) {
            return;
        }
        match (button, target) {
            (PointerButton::Left, BarHit::Start) => self.toggle_start(display, false, cx),
            (PointerButton::Left, BarHit::Search) => self.toggle_start(display, true, cx),
            (PointerButton::Left, BarHit::App(key)) => self.group_click(display, &key, cx),
            (PointerButton::Right, BarHit::App(key)) => self.open_group_menu(display, &key, cx),
            (PointerButton::Middle, BarHit::App(key)) => self.group_new_instance(display, &key, cx),
            (PointerButton::Left, BarHit::Overflow) => self.open_overflow_menu(display, cx),
            (PointerButton::Left, BarHit::ShowDesktop) => {
                self.close_start(cx);
                self.dismiss_all_popups(cx);
                self.window_action(WindowAction::ShowDesktop, None, cx);
            }
            _ => {}
        }
    }

    fn taskbar_hit(&self, display: DisplayId, x: f32, y: f32) -> Option<(BarHit, Rect)> {
        let panel = self.panels.get(&display)?;
        let contains = |rect: Rect| Bounds::from(rect).contains(x, y);
        if let Some(rect) = panel.bar.start
            && contains(rect)
        {
            return Some((BarHit::Start, rect));
        }
        if let Some(rect) = panel.bar.search
            && contains(rect)
        {
            return Some((BarHit::Search, rect));
        }
        for slot in &panel.bar.apps {
            if contains(slot.rect)
                && let Some(group) = panel.groups.get(slot.group)
            {
                return Some((BarHit::App(group.key.clone()), slot.rect));
            }
        }
        if let Some(rect) = panel.bar.overflow
            && contains(rect)
        {
            return Some((BarHit::Overflow, rect));
        }
        if let Some(rect) = panel.bar.clock
            && contains(rect)
        {
            return Some((BarHit::Clock, rect));
        }
        if let Some(rect) = panel.bar.desktop
            && contains(rect)
        {
            return Some((BarHit::ShowDesktop, rect));
        }
        None
    }

    fn taskbar_tooltip_text(&self, display: DisplayId, hit: &BarHit) -> Option<String> {
        match hit {
            BarHit::Start => Some(self.strings().start.clone()),
            BarHit::Search => Some(self.strings().search.clone()),
            BarHit::App(key) => self
                .group(display, key)
                .map(|group| group_tooltip(self, group)),
            BarHit::Overflow => Some(self.strings().more_applications.clone()),
            BarHit::ShowDesktop => Some(self.strings().show_desktop.clone()),
            BarHit::Clock => (!self.theme.clock_fits_two_lines(layout::BAR_HEIGHT))
                .then(|| self.clock.date.clone()),
        }
    }
}

/// Paints the taskbar on `display` into `scene` and builds its accessibility tree.
#[expect(
    clippy::too_many_lines,
    reason = "one frame of the taskbar in layout order"
)]
pub(crate) fn paint(
    shell: &Shell,
    display: DisplayId,
    logical_size: (u32, u32),
    scale: f32,
    scene: &mut Scene,
    text: &mut TextSystem,
    glyphs: &mut Glyphs,
) -> PaintOutput {
    let Some(panel) = shell.panels.get(&display) else {
        return PaintOutput::default();
    };
    let theme = shell.surface_theme_for_display(display, "floaters-taskbar");
    let full = Rect::new(0, 0, logical_size.0, logical_size.1);
    glass::docked(scene, full, &theme);

    let blur = if theme.transparency == Transparency::Opaque {
        BlurRequest::Off
    } else {
        BlurRequest::Surface
    };

    let mut tree = TreeBuilder::new(shell.strings().a11y_taskbar.clone(), logical_size);
    let toolbar_id = tree.alloc();
    tree.add_root_child(toolbar_id);
    let mut toolbar_children = Vec::new();

    let bar: &BarLayout = &panel.bar;
    let hovered = panel.ui.hovered.as_ref();
    let keyboard = panel.keyboard.as_ref();

    if let Some(rect) = bar.start {
        let state = ControlState {
            hovered: hovered == Some(&BarHit::Start),
            selected: shell.start.is_some(),
            focused: keyboard == Some(&BarTarget::Start),
        };
        flat_control(scene, tile(rect), &theme, state);
        shell
            .start_mark
            .paint(scene, rect, START_MARK, theme.text_primary);
        if state.focused {
            focus_ring(scene, tile(rect), &theme);
        }
        let id = tree.alloc();
        let mut node = a11y::node(Role::Button, shell.strings().start.clone(), rect);
        node.set_expanded(shell.start.is_some());
        a11y::clickable(&mut node);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TaskbarStart);
        if state.focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.search {
        let state = ControlState {
            hovered: hovered == Some(&BarHit::Search),
            selected: false,
            focused: keyboard == Some(&BarTarget::Search),
        };
        flat_control(scene, tile(rect), &theme, state);
        glyph(
            scene,
            glyphs,
            Glyph::Search,
            rect,
            START_MARK,
            theme.text_primary,
        );
        if state.focused {
            focus_ring(scene, tile(rect), &theme);
        }
        let id = tree.alloc();
        let mut node = a11y::node(Role::Button, shell.strings().search.clone(), rect);
        node.set_expanded(false);
        a11y::clickable(&mut node);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TaskbarSearch);
        if state.focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    for slot in &bar.apps {
        let Some(group) = panel.groups.get(slot.group) else {
            continue;
        };
        let state = ControlState {
            hovered: hovered == Some(&BarHit::App(group.key.clone())),
            selected: group.focused,
            focused: keyboard == Some(&BarTarget::App(group.key.clone())),
        };
        flat_control(scene, tile(slot.rect), &theme, state);
        let icon = shell.app_icon(&group.icon, APP_ICON, scale);
        app_icon(scene, &icon, slot.rect, APP_ICON);
        if !group.windows.is_empty() {
            paint_running_marks(scene, group, &theme, tile(slot.rect));
        }
        if group.pending {
            paint_pending_mark(scene, &theme, tile(slot.rect));
        }
        if state.focused {
            focus_ring(scene, tile(slot.rect), &theme);
        }

        let id = tree.alloc();
        let mut node = a11y::node(Role::Button, group.name.clone(), slot.rect);
        node.set_selected(group.focused);
        let desc = group_state(shell.strings(), group);
        if !desc.is_empty() {
            node.set_description(desc);
        }
        a11y::clickable(&mut node);
        node.add_action(Action::ShowContextMenu);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TaskbarApp(group.key.clone()));
        if state.focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.overflow {
        let state = ControlState {
            hovered: hovered == Some(&BarHit::Overflow),
            selected: false,
            focused: keyboard == Some(&BarTarget::Overflow),
        };
        flat_control(scene, tile(rect), &theme, state);
        glyph(scene, glyphs, Glyph::More, rect, 18, theme.text_primary);
        if state.focused {
            focus_ring(scene, tile(rect), &theme);
        }
        let id = tree.alloc();
        let mut node = a11y::node(
            Role::Button,
            shell.strings().more_applications.clone(),
            rect,
        );
        a11y::clickable(&mut node);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TaskbarOverflow);
        if state.focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.clock {
        paint_clock(scene, text, &theme, &shell.clock, rect);
        let id = tree.alloc();
        let mut node = a11y::node(Role::Label, shell.strings().a11y_clock.clone(), rect);
        node.set_value(format!("{} {}", shell.clock.time, shell.clock.date));
        node.set_description(shell.strings().a11y_clock.clone());
        a11y::set_live_polite(&mut node);
        tree.push(id, node);
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.desktop {
        let state = ControlState {
            hovered: hovered == Some(&BarHit::ShowDesktop),
            selected: false,
            focused: keyboard == Some(&BarTarget::ShowDesktop),
        };
        flat_control(scene, tile(rect), &theme, state);
        paint_divider(scene, &theme, rect, theme.is_rtl());
        let id = tree.alloc();
        let mut node = a11y::node(Role::Button, shell.strings().show_desktop.clone(), rect);
        a11y::clickable(&mut node);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TaskbarShowDesktop);
        if state.focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    let mut toolbar_node = a11y::node(Role::Toolbar, shell.strings().a11y_taskbar.clone(), full);
    toolbar_node.set_children(toolbar_children);
    tree.push(toolbar_id, toolbar_node);

    PaintOutput {
        blur: Some(blur),
        reduced_motion: shell.preferences.reduced_motion,
        a11y: Some(tree.finish()),
        ..PaintOutput::default()
    }
}

/// The square highlight tile centred in a taskbar control's full-height `slot`, or a narrow one
/// in Show desktop's sliver.
fn tile(slot: Rect) -> Rect {
    let side = slot.height.saturating_sub(TILE_INSET * 2);
    let width = side.min(slot.width.saturating_sub(SLIVER_INSET * 2));
    Rect::new(
        slot.x + (slot.width - width) / 2,
        slot.y + TILE_INSET,
        width,
        side,
    )
}

fn pill(scene: &mut Scene, rect: Rect, color: thornyui::Rgba) {
    let radius = thornyui::geometry::coordinate(rect.height) / 2.0;
    scene.quad(Quad::filled(rect, color).rounded(radius));
}

/// A pill along the bottom of the group's `tile`: a long accent one while a window of the group
/// has focus, a short neutral one otherwise, with a dot beside it for several windows.
fn paint_running_marks(scene: &mut Scene, group: &TaskGroup, theme: &Theme, tile: Rect) {
    let (color, width) = if group.focused {
        (theme.accent, PILL_ACTIVE_WIDTH)
    } else {
        (theme.running_mark, PILL_INACTIVE_WIDTH)
    };
    let multi = group.windows.len() > 1;
    let total = width + if multi { MULTI_GAP + MULTI_MARK } else { 0 };
    let x = tile.x + tile.width.saturating_sub(total) / 2;
    let y = tile.bottom().saturating_sub(PILL_BOTTOM + PILL_HEIGHT);
    pill(scene, Rect::new(x, y, width, PILL_HEIGHT), color);
    if multi {
        pill(
            scene,
            Rect::new(x + width + MULTI_GAP, y, MULTI_MARK, PILL_HEIGHT),
            color,
        );
    }
}

fn paint_pending_mark(scene: &mut Scene, theme: &Theme, tile: Rect) {
    let x = tile.x + tile.width.saturating_sub(PENDING_WIDTH) / 2;
    pill(
        scene,
        Rect::new(x, tile.y + PILL_BOTTOM, PENDING_WIDTH, PENDING_HEIGHT),
        theme.accent,
    );
}

/// A short vertical hairline at the inline-start edge of `slot`.
fn paint_divider(scene: &mut Scene, theme: &Theme, slot: Rect, rtl: bool) {
    let x = if rtl {
        slot.right().saturating_sub(1)
    } else {
        slot.x
    };
    let y = slot.y + slot.height.saturating_sub(DIVIDER_HEIGHT) / 2;
    scene.fill(Rect::new(x, y, 1, DIVIDER_HEIGHT), theme.outline);
}

fn paint_clock(
    scene: &mut Scene,
    text: &mut TextSystem,
    theme: &Theme,
    clock: &crate::clock::Display,
    rect: Rect,
) {
    let bounds = Bounds::from(rect);
    let time_size = theme.text(TEXT_CONTROL);
    let date_size = theme.text(TEXT_CAPTION);
    let time_h = time_size * LINE_HEIGHT;
    let date_h = date_size * LINE_HEIGHT;
    let two_lines = theme.clock_fits_two_lines(layout::BAR_HEIGHT);
    scene.push_clip(bounds);
    if two_lines {
        let total = time_h + date_h;
        let top = bounds.y + (bounds.height - total) / 2.0;
        let time_line = text.shape(&clock.time, time_size, FontWeight::MEDIUM, scene.scale());
        let date_line = text.shape(&clock.date, date_size, FontWeight::MEDIUM, scene.scale());
        let time_x = bounds.x + (bounds.width - time_line.width()) / 2.0;
        let date_x = bounds.x + (bounds.width - date_line.width()) / 2.0;
        scene.text(&time_line, time_x, top, theme.text_primary);
        scene.text(&date_line, date_x, top + time_h, theme.text_secondary);
    } else {
        let top = bounds.y + (bounds.height - time_h) / 2.0;
        let time_line = text.shape(&clock.time, time_size, FontWeight::MEDIUM, scene.scale());
        let time_x = bounds.x + (bounds.width - time_line.width()) / 2.0;
        scene.text(&time_line, time_x, top, theme.text_primary);
    }
    scene.pop_clip();
}

/// A group's full window title when it has one window, otherwise its application name.
fn group_tooltip(shell: &Shell, group: &TaskGroup) -> String {
    let title = match group.windows.as_slice() {
        [window] => shell
            .window(*window)
            .map(|window| window.title.as_str())
            .filter(|title| !title.is_empty()),
        _ => None,
    };
    single_line(title.unwrap_or(&group.name))
}

/// What assistive technology announces after a group's name.
fn group_state(strings: &Strings, group: &TaskGroup) -> String {
    let mut state = Vec::new();
    if !group.windows.is_empty() {
        state.push(strings.a11y_group_running.clone());
    }
    if group.windows.len() > 1 {
        state.push(Strings::fill(
            &strings.a11y_window_count,
            &[("count", &group.windows.len().to_string())],
        ));
    }
    if group.pending {
        state.push(strings.a11y_launching.clone());
    }
    state.join(", ")
}
