//! Taskbar view: Start and Search at the inline start, application groups and overflow centred,
//! then the clock and show desktop.
//!
//! Children are positioned from the panel's [`BarLayout`](crate::ui::layout::BarLayout), the same rectangles the compositor
//! receives as minimize targets. Clicks and keys resolve their target from the current snapshot.
pub(crate) mod anim;
mod clock;
pub(crate) mod input;
mod paint;

pub(crate) use clock::ClockWidth;
pub(crate) use paint::{StartMark, paint};

use crate::{
    app::{BarTarget, Shell},
    model::{
        groups::{GroupKey, TaskGroup},
        locale::Strings,
    },
    popup::{HOVER_OPEN, PICKER_SWITCH, TOOLTIP_DELAY},
    runtime::{
        DisplayId, ShellContext, TimerAction,
        input::{KeyEvent, PointerButton, PointerEvent},
    },
    status::Section,
    ui::{
        layout,
        layout::{AppSlot, BarDensity},
    },
};
use floaters_ipc::WindowAction;
use std::time::Instant;
use thornyui::{Bounds, Rect, text::single_line};
/// Pointer travel before a press on a pinned button becomes a reorder.
const DRAG_THRESHOLD: f32 = 8.0;

/// Which taskbar control sits under the pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BarHit {
    Start,
    Search,
    App(GroupKey),
    Overflow,
    /// A section of the status area. The sound section opens the sound panel.
    Status(Section),
    Clock,
    ShowDesktop,
    /// The chevron that opens the tray drawer.
    Chevron,
    /// A tray icon pinned to the taskbar, by its address.
    Tray(String),
    /// The bar between its controls, which opens the taskbar's own menu.
    Background,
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
    /// The control whose click the next release of this button completes.
    pressed: Option<(PointerButton, BarHit)>,
    /// Buttons held down since they were pressed on the taskbar, including ones whose click was
    /// called off by a drag or another button. No preview or tooltip opens meanwhile.
    held: Vec<PointerButton>,
    pin_press: Option<PinPress>,
    pub(crate) anim: anim::TaskbarAnim,
}

impl TaskbarState {
    pub(crate) fn clear_pointer(&mut self) {
        self.hovered = None;
        self.pressed = None;
        self.held.clear();
    }
}

impl Shell {
    pub(crate) fn sync_taskbar_pointer(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let reduced_motion = self.preferences.reduced_motion;
        if let Some(panel) = self.panels.get_mut(&display) {
            let hovered = panel.ui.hovered.clone();
            let pressed = panel.ui.pressed.as_ref().map(|(_, hit)| hit.clone());
            panel.ui.anim.set_pointer(
                hovered.as_ref(),
                pressed.as_ref(),
                reduced_motion,
                Instant::now(),
            );
            cx.mark_dirty(panel.surface);
        }
    }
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
            "f10" if shift => self.taskbar_context_menu(display, cx),
            _ => {}
        }
    }

    /// Opens the context menu of the control with keyboard focus: a group's own menu, or the
    /// taskbar's menu above any other control.
    pub(crate) fn taskbar_context_menu(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let Some(panel) = self.panels.get(&display) else {
            return;
        };
        let focused = panel.keyboard.clone();
        if let Some(BarTarget::App(key)) = &focused {
            self.open_group_menu(display, key, cx);
            return;
        }
        let bar = &panel.bar;
        let anchor = match focused {
            Some(BarTarget::Start) => bar.start,
            Some(BarTarget::Search) => bar.search,
            Some(BarTarget::Overflow) => bar.overflow,
            Some(BarTarget::Sound) => bar.sound,
            Some(BarTarget::ShowDesktop) => bar.desktop,
            Some(BarTarget::App(_)) | None => bar.clock,
        };
        let x = anchor.map_or(0, |rect| {
            if self.theme.is_rtl() {
                rect.right()
            } else {
                rect.x
            }
        });
        self.open_taskbar_menu(display, x, cx);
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
            PointerEvent::Scroll(scroll) => match self.taskbar_hit(display, scroll.x, scroll.y) {
                Some((BarHit::Tray(address), _)) => {
                    if let Some(down) = scroll.down() {
                        self.requests.tray(crate::tray::TrayRequest::Scroll {
                            address,
                            delta: if down { -120 } else { 120 },
                        });
                    }
                }
                Some((BarHit::Status(Section::Sound), slot)) => {
                    self.sound_scrolled(display, slot, &scroll, cx);
                }
                _ => {}
            },
        }
    }

    fn taskbar_pointer_move(
        &mut self,
        display: DisplayId,
        x: f32,
        y: f32,
        cx: &mut ShellContext<'_>,
    ) {
        // A pressed tray icon becomes a system-wide drag once the pointer travels.
        if self.tray.drag.as_ref().is_some_and(|drag| {
            drag.origin == crate::tray::view::TrayDragOrigin::Taskbar(display)
                && !drag.active
                && drag.past_threshold(x, y)
        }) && let Some(surface) = self.panels.get(&display).map(|panel| panel.surface)
            && self.begin_tray_drag(surface, cx)
        {
            return;
        }
        // Handle pin drag reorder if left button is dragging a pinned app.
        let mut dragging_changed = false;
        let rtl = self.theme.is_rtl();
        if let Some(panel) = self.panels.get_mut(&display)
            && let Some(press) = &mut panel.ui.pin_press
        {
            if !press.dragging && (x - press.start_x).abs() >= DRAG_THRESHOLD {
                press.dragging = true;
                panel.ui.pressed = None;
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
                    .position(|slot| input::pin_before(rtl, x, slot))
                    .unwrap_or_else(|| pinned.len().saturating_sub(1));
                dragging_changed = true;
            }
        }
        if dragging_changed {
            self.sync_taskbar_pointer(display, cx);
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
        }
        self.sync_taskbar_pointer(display, cx);

        self.cancel_hover_timer(cx);
        self.cancel_tooltip_timer(cx);
        self.hide_bar_tooltip(cx);
        // Only buttons with open windows have a picker, so a pinned app without any counts as
        // leaving the button the picker belongs to.
        if matches!(previous, Some(BarHit::App(_))) {
            self.picker_schedule_hide(cx);
        }
        self.await_hover(display, hit, cx);
    }

    /// Starts the timers that open the window picker and the tooltip of the control `hit` under
    /// the pointer. While a button is held nothing opens, so no timer starts. An item being
    /// dragged gets no tooltips, and the picker only to choose between several windows.
    fn await_hover(
        &mut self,
        display: DisplayId,
        hit: Option<(BarHit, Rect)>,
        cx: &mut ShellContext<'_>,
    ) {
        let holding = self
            .panels
            .get(&display)
            .is_none_or(|panel| !panel.ui.held.is_empty());
        let Some((kind, rect)) = hit.filter(|_| !holding) else {
            return;
        };
        let item_over = self.is_item_over();
        let fewest_windows = if item_over { 2 } else { 1 };
        if let BarHit::App(key) = &kind
            && self
                .group(display, key)
                .is_some_and(|group| group.windows.len() >= fewest_windows)
        {
            if let Some(timer) = self.picker_hide_timer.take() {
                cx.cancel_timer(timer);
            }
            // With a picker already up the pointer is browsing, so the picker follows it quickly.
            let delay = if self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.display == display)
            {
                PICKER_SWITCH
            } else {
                HOVER_OPEN
            };
            self.hover_timer = Some(cx.schedule_after(
                delay,
                TimerAction::HoverOpen {
                    display,
                    key: key.clone(),
                },
            ));
        }
        if !item_over && let Some(text) = self.taskbar_tooltip_text(display, &kind) {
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
        let was_hovered = self.panels.get_mut(&display).and_then(|panel| {
            let hovered = panel.ui.hovered.take();
            // The compositor keeps a pressed pointer here until its last release, so one that
            // leaves has nothing left to release.
            panel.ui.clear_pointer();
            hovered
        });
        self.cancel_hover_timer(cx);
        self.cancel_tooltip_timer(cx);
        self.hide_bar_tooltip(cx);
        if matches!(was_hovered, Some(BarHit::App(_))) {
            self.picker_schedule_hide(cx);
        }
        self.sync_taskbar_pointer(display, cx);
    }

    fn taskbar_pointer_press(
        &mut self,
        display: DisplayId,
        button: PointerButton,
        x: f32,
        y: f32,
        cx: &mut ShellContext<'_>,
    ) {
        self.cancel_hover_timer(cx);
        self.cancel_tooltip_timer(cx);
        self.hide_bar_tooltip(cx);
        // A menu takes the keyboard but not the pointer, so a click on the taskbar beside it
        // is a click elsewhere: it closes the menu and goes on to whatever it landed on.
        if !self.menus.is_empty() {
            self.close_all_menus(cx);
        }
        let hit = self.taskbar_hit(display, x, y).map(|(kind, _)| kind);
        // An open preview gives way to the press; a click that wants the picker opens it again.
        if matches!(hit, Some(BarHit::App(_))) {
            self.close_picker(cx);
        }
        let keep_drawer = hit == Some(BarHit::Chevron)
            || (button == PointerButton::Left && matches!(hit, Some(BarHit::Tray(_))));
        if !keep_drawer {
            self.close_tray_drawer(cx);
        }
        // Releasing over the sound section toggles the panel, so it stays until then.
        if !(button == PointerButton::Left && hit == Some(BarHit::Status(Section::Sound))) {
            self.close_sound_panel(cx);
        }
        if button == PointerButton::Left
            && let Some(BarHit::Tray(address)) = &hit
        {
            self.tray.drag = Some(crate::tray::view::TrayDrag::new(
                address.clone(),
                crate::tray::view::TrayDragOrigin::Taskbar(display),
                x,
                y,
            ));
        }
        if let Some(panel) = self.panels.get_mut(&display) {
            panel.ui.pressed = hit.clone().map(|h| (button, h));
            if !panel.ui.held.contains(&button) {
                panel.ui.held.push(button);
            }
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
        self.sync_taskbar_pointer(display, cx);
    }

    fn taskbar_pointer_release(
        &mut self,
        display: DisplayId,
        button: PointerButton,
        x: f32,
        y: f32,
        cx: &mut ShellContext<'_>,
    ) {
        if let Some(panel) = self.panels.get_mut(&display) {
            panel.ui.held.retain(|held| *held != button);
        }
        if button == PointerButton::Left
            && let Some(drag) = self
                .tray
                .drag
                .take_if(|drag| drag.origin == crate::tray::view::TrayDragOrigin::Taskbar(display))
            && drag.active
        {
            cx.cancel_tray_drag();
            if let Some(panel) = self.panels.get_mut(&display) {
                panel.ui.pressed = None;
                cx.mark_dirty(panel.surface);
            }
            self.sync_taskbar_pointer(display, cx);
            self.tray_changed(cx);
            return;
        }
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
            self.sync_taskbar_pointer(display, cx);
            if let GroupKey::Desktop(desktop_id) = press.key {
                self.move_pin(desktop_id, press.target, cx);
            }
            let under = self.taskbar_hit(display, x, y);
            self.await_hover(display, under, cx);
            return;
        }

        let pressed = self
            .panels
            .get_mut(&display)
            .and_then(|panel| panel.ui.pressed.take());
        self.sync_taskbar_pointer(display, cx);
        let under = self.taskbar_hit(display, x, y);
        let clicked = pressed.filter(|(pressed_button, target)| {
            *pressed_button == button && under.as_ref().is_some_and(|(kind, _)| kind == target)
        });
        let Some((_, target)) = clicked else {
            // Nothing was clicked, so the pointer goes back to hovering.
            self.await_hover(display, under, cx);
            return;
        };
        match (button, target) {
            (PointerButton::Left, BarHit::Chevron) => self.toggle_tray_drawer(display, cx),
            (PointerButton::Left, BarHit::Status(Section::Sound)) => {
                self.toggle_sound_panel(display, false, cx);
            }
            (button, BarHit::Tray(address)) => {
                let slot = self
                    .taskbar_hit(display, x, y)
                    .map(|(_, rect)| rect)
                    .unwrap_or_default();
                if let Some(item) = self.tray.item(&address).cloned() {
                    self.tray_click(
                        display,
                        &item,
                        button,
                        slot,
                        crate::popup::MenuAnchor::Control(slot),
                        cx,
                    );
                }
            }
            (PointerButton::Left, BarHit::Start) => self.toggle_start(display, false, cx),
            (PointerButton::Left, BarHit::Search) => self.toggle_start(display, true, cx),
            (PointerButton::Left, BarHit::App(key)) => self.group_click(display, &key, cx),
            (PointerButton::Right, BarHit::App(key)) => self.open_group_menu(display, &key, cx),
            (PointerButton::Right, BarHit::Background | BarHit::Status(_) | BarHit::Clock) => {
                self.open_taskbar_menu(display, layout::whole_pixels(x), cx);
            }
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

    pub(crate) fn taskbar_hit(&self, display: DisplayId, x: f32, y: f32) -> Option<(BarHit, Rect)> {
        let panel = self.panels.get(&display)?;
        let contains = |rect: Rect| Bounds::from(rect).contains(x, y);
        // Start takes the sliver between its slot and the screen edge, so the corner hits it.
        if let Some(rect) = panel.bar.start
            && contains(if self.theme.is_rtl() {
                Rect::new(rect.x, 0, panel.width.saturating_sub(rect.x), rect.height)
            } else {
                Rect::new(0, 0, rect.right(), rect.height)
            })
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
        if let Some(rect) = panel.bar.chevron
            && contains(rect)
        {
            return Some((BarHit::Chevron, rect));
        }
        let (pinned, _) = self.tray_lists(display);
        for (rect, item) in panel.bar.tray.iter().zip(pinned) {
            if contains(*rect) {
                return Some((BarHit::Tray(item.address.clone()), *rect));
            }
        }
        for section in [Section::Sound, Section::System] {
            if let Some(rect) = panel.bar.section(section)
                && contains(rect)
            {
                return Some((BarHit::Status(section), rect));
            }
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
        let bar = Rect::new(0, 0, panel.width, panel.height);
        contains(bar).then_some((BarHit::Background, bar))
    }

    /// Keeps the status area's tooltip, open or about to open, in step with the indicators.
    pub(crate) fn refresh_status_tooltip(&mut self, cx: &mut ShellContext<'_>) {
        if self.bar_tooltip.is_none() && self.tooltip_timer.is_none() {
            return;
        }
        let hovered = self.panels.iter().find_map(|(display, panel)| {
            let Some(BarHit::Status(section)) = panel.ui.hovered else {
                return None;
            };
            Some((*display, section, panel.bar.section(section)?))
        });
        if let Some((display, section, slot)) = hovered
            && let Some(text) = self.status.describe(section, self.strings())
        {
            self.cancel_tooltip_timer(cx);
            self.show_bar_tooltip(display, text, slot, cx);
        }
    }

    fn taskbar_tooltip_text(&self, display: DisplayId, hit: &BarHit) -> Option<String> {
        match hit {
            BarHit::Start => Some(self.strings().start.clone()),
            BarHit::Search => Some(self.strings().search.clone()),
            BarHit::App(key) => self
                .group(display, key)
                .map(|group| group_tooltip(self, group)),
            BarHit::Overflow => Some(self.strings().more_applications.clone()),
            BarHit::Background => None,
            BarHit::ShowDesktop => Some(self.strings().show_desktop.clone()),
            BarHit::Chevron => Some(self.strings().show_hidden_icons.clone()),
            BarHit::Status(section) => self.status.describe(*section, self.strings()),
            BarHit::Tray(address) => self
                .tray
                .item(address)
                .map(|item| item.label().to_owned())
                .filter(|label| !label.is_empty()),
            BarHit::Clock => {
                let preferred = self.bar_density();
                let panel = self.panels.get(&display)?;
                match panel.density(preferred) {
                    BarDensity::Compact => (panel.clock_width
                        > panel.bar.clock.map_or(0, |rect| rect.width))
                    .then(|| self.clock.inline.clone()),
                    BarDensity::Regular => (!self.theme.clock_fits_two_lines(layout::BAR_HEIGHT))
                        .then(|| self.clock.date.clone()),
                }
            }
        }
    }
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
