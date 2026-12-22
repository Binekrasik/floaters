//! Taskbar view: Start and Search at the inline start, application groups and overflow centred,
//! then the clock and show desktop.
//!
//! Children are positioned from the panel's [`BarLayout`], the same rectangles the compositor
//! receives as minimize targets. Clicks and keys resolve their target from the current snapshot.
pub(crate) mod anim;
pub(crate) mod input;

use self::anim::{AppVisual, ChromeVisual};
use crate::{
    app::{BarTarget, Shell},
    model::{
        groups::{GroupKey, TaskGroup},
        locale::Strings,
    },
    popup::{HOVER_OPEN, PICKER_SWITCH, TOOLTIP_DELAY},
    runtime::{
        DisplayId, PaintOutput, ShellContext, TimerAction,
        input::{KeyEvent, PointerButton, PointerEvent},
        surface_protocols::BlurRequest,
    },
    ui::{
        a11y::{self, A11yTarget, TreeBuilder},
        glass,
        layout::{self, AppSlot, BarDensity, BarLayout},
        squish::squished,
    },
};
use accesskit::{Action, Role};
use floaters_ipc::WindowAction;
use image::{RgbaImage, imageops::FilterType};
use std::{cell::RefCell, sync::Arc, time::Instant};
use thornyui::{
    Bounds, FontWeight, Glyphs, Icon, Image, Quad, Rect, Rgba, Scene, TextSystem, Theme,
    geometry::coordinate,
    text::single_line,
    theme::{LINE_HEIGHT, TEXT_CAPTION, TEXT_CONTROL, Transparency},
};

/// Distinct pixel sizes of the Start mark kept at once, one per output scale in use.
const START_MARK_SIZES: usize = 4;
/// The Search mark, a ring and handle weighted to match the solid Start mark.
const SEARCH_MARK: Icon = Icon::new(
    "taskbar-search",
    include_bytes!("../../assets/taskbar/search.svg"),
);
/// The overflow button's mark.
const MORE_MARK: Icon = Icon::new(
    "taskbar-more",
    include_bytes!("../../assets/taskbar/more.svg"),
);
/// How much larger than the Start mark the round Search and More marks draw to look the same
/// size: a triangle's point reads smaller than its box, a circle's edge larger.
const ROUND_MARK_SCALE: f32 = 1.06;
/// How far Show desktop's tile sits inside its sliver of a slot, across.
const SLIVER_INSET: u32 = 2;
/// Gap between the pill's bottom and the tile's in the regular taskbar.
const PILL_BOTTOM: u32 = 2;
/// How far down an application icon its squash and stretch pivot, as a fraction of its size.
const ICON_PIVOT: f32 = 0.7;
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
            include_bytes!("../../assets/start.png"),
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

    /// Draws the mark in `color`, `size` logical pixels square and centred in `slot`, with
    /// `press_scale` of that size left by a press.
    fn paint(&self, scene: &mut Scene, slot: Bounds, size: f32, press_scale: f32, color: Rgba) {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the mark is small and scale factors positive"
        )]
        let physical = (size * scene.scale()).ceil() as u32;
        let bounds = Bounds::new(
            slot.x + (slot.width - size) / 2.0,
            slot.y + (slot.height - size) / 2.0,
            size,
            size,
        );
        scene.mask(bounds, &squished(&self.at(physical), press_scale), color);
    }
}

/// Which taskbar control sits under the pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BarHit {
    Start,
    Search,
    App(GroupKey),
    Overflow,
    /// The status area's indicators, which open the sound panel.
    Status,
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
            Some(BarTarget::Status) => bar.status,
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
                Some((BarHit::Status, slot)) => self.status_scrolled(display, slot, &scroll),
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
    /// the pointer. While a button is held nothing opens, so no timer starts.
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
        if let BarHit::App(key) = &kind
            && self
                .group(display, key)
                .is_some_and(|group| !group.windows.is_empty())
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
        if let Some(text) = self.taskbar_tooltip_text(display, &kind) {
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
        // Releasing over the status area toggles the panel, so it stays until then.
        if !(button == PointerButton::Left && hit == Some(BarHit::Status)) {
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
            (PointerButton::Left, BarHit::Status) => self.toggle_sound_panel(display, false, cx),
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
            (PointerButton::Right, BarHit::Background | BarHit::Status | BarHit::Clock) => {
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
        if let Some(rect) = panel.bar.status
            && contains(rect)
        {
            return Some((BarHit::Status, rect));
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
        let hovered = self
            .panels
            .iter()
            .find(|(_, panel)| panel.ui.hovered == Some(BarHit::Status))
            .and_then(|(display, panel)| Some((*display, panel.bar.status?)));
        if let Some((display, slot)) = hovered
            && let Some(text) = self.taskbar_tooltip_text(display, &BarHit::Status)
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
            BarHit::Status => self.status.describe(self.strings()),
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

pub(crate) fn measure_clock_width(
    theme: &Theme,
    clock: &crate::model::clock::Display,
    density: BarDensity,
    text: &mut TextSystem,
) -> u32 {
    let widest = match density {
        BarDensity::Compact => text.measure(
            &clock.inline,
            compact_clock_font_size(theme, density),
            FontWeight::MEDIUM,
        ),
        BarDensity::Regular => {
            let time = text.measure(&clock.time, theme.text(TEXT_CONTROL), FontWeight::MEDIUM);
            if theme.clock_fits_two_lines(density.height()) {
                let date = text.measure(&clock.date, theme.text(TEXT_CAPTION), FontWeight::MEDIUM);
                time.max(date)
            } else {
                time
            }
        }
    };
    layout::whole_pixels(widest).saturating_add(16)
}

/// Paints the taskbar on `display` into `scene` and builds its accessibility tree.
#[expect(
    clippy::too_many_lines,
    reason = "one frame of the taskbar in layout order"
)]
pub(crate) fn paint(
    shell: &mut Shell,
    display: DisplayId,
    logical_size: (u32, u32),
    scale: f32,
    scene: &mut Scene,
    text: &mut TextSystem,
    glyphs: &mut Glyphs,
) -> PaintOutput {
    let now = Instant::now();
    let preferred_density = shell.bar_density();
    let reduced_motion = shell.preferences.reduced_motion;
    let start_open = shell.start.is_some();
    let drawer_open = shell.tray_drawer_open(display);
    let sound_open = shell.sound.panel_open(display);
    let (density, animating) = {
        let Some(panel) = shell.panels.get_mut(&display) else {
            return PaintOutput::default();
        };
        let density = panel.density(preferred_density);
        panel
            .ui
            .anim
            .set_start_open(start_open, reduced_motion, now);
        panel
            .ui
            .anim
            .set_drawer_open(drawer_open, reduced_motion, now);
        panel
            .ui
            .anim
            .set_sound_open(sound_open, reduced_motion, now);
        let animating = panel.ui.anim.settle(now, reduced_motion);
        (density, animating)
    };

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
    let keyboard = panel.keyboard.as_ref();
    let radius = density.tile_radius();
    let icon_size = density.app_icon();
    let mark_size = coordinate(density.chrome_mark());

    scene.push_clip(Bounds::from(full));

    if let Some(rect) = bar.start {
        let focused = keyboard == Some(&BarTarget::Start);
        let visual = panel.ui.anim.start_visual(now);
        paint_chrome_tile(scene, rect, &theme, density, radius, focused, visual);
        shell.start_mark.paint(
            scene,
            mark_slot(rect, visual),
            mark_size * visual.mark_scale,
            visual.press_scale,
            theme.text_primary,
        );
        let id = tree.alloc();
        let mut node = a11y::node(Role::Button, shell.strings().start.clone(), rect);
        node.set_expanded(start_open);
        a11y::clickable(&mut node);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TaskbarStart);
        if focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.search {
        let focused = keyboard == Some(&BarTarget::Search);
        let visual = panel.ui.anim.search_visual(now);
        paint_chrome_tile(scene, rect, &theme, density, radius, focused, visual);
        paint_mark(
            scene,
            glyphs,
            SEARCH_MARK,
            mark_slot(rect, visual),
            mark_size * ROUND_MARK_SCALE * visual.mark_scale,
            visual.press_scale,
            theme.text_primary,
        );
        let id = tree.alloc();
        let mut node = a11y::node(Role::Button, shell.strings().search.clone(), rect);
        node.set_expanded(false);
        a11y::clickable(&mut node);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TaskbarSearch);
        if focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    for exiting in panel
        .ui
        .anim
        .exiting_slots(&theme, density, reduced_motion, now)
    {
        let icon = shell.app_icon(exiting.icon, icon_size, scale);
        paint_app_slot(
            scene,
            &theme,
            density,
            &icon,
            exiting.slot_width,
            false,
            exiting.visual,
        );
    }

    for slot in &bar.apps {
        let Some(group) = panel.groups.get(slot.group) else {
            continue;
        };
        let focused = keyboard == Some(&BarTarget::App(group.key.clone()));
        let visual =
            panel
                .ui
                .anim
                .app_visual(group, slot.rect.x, &theme, density, reduced_motion, now);
        let icon = shell.app_icon(&group.icon, icon_size, scale);
        paint_app_slot(
            scene,
            &theme,
            density,
            &icon,
            slot.rect.width,
            focused,
            visual,
        );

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
        if focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.overflow {
        let focused = keyboard == Some(&BarTarget::Overflow);
        let visual = panel.ui.anim.overflow_visual(now);
        let x = panel.ui.anim.overflow_x(rect.x, now);
        let tile = tile_bounds(x, rect.width, density);
        paint_tile(
            scene,
            tile,
            &theme,
            radius,
            visual.selected,
            visual.hover,
            visual.press,
            focused,
            1.0,
        );
        let glyph_bounds = Bounds::new(
            x,
            coordinate(rect.y) + visual.mark_y,
            coordinate(rect.width),
            coordinate(rect.height),
        );
        paint_mark(
            scene,
            glyphs,
            MORE_MARK,
            glyph_bounds,
            mark_size * ROUND_MARK_SCALE * visual.mark_scale,
            visual.press_scale,
            theme.text_primary,
        );
        let id = tree.alloc();
        let mut node = a11y::node(
            Role::Button,
            shell.strings().more_applications.clone(),
            rect,
        );
        a11y::clickable(&mut node);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TaskbarOverflow);
        if focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.chevron {
        let focused = false;
        let visual = panel.ui.anim.chevron_visual(now);
        paint_chrome_tile(scene, rect, &theme, density, radius, focused, visual);
        let size = coordinate(layout::TRAY_ICON) * visual.mark_scale;
        let scale = scene.scale();
        let physical = crate::ui::stroke::physical_side(size, scale);
        let stroke = crate::status::stroke_width(&theme, density, scale);
        let slot = mark_slot(rect, visual);
        let mask = crate::tray::view::chevron_mask(physical, stroke, visual.selected);
        let mask = squished(&mask, visual.press_scale);
        crate::ui::stroke::draw(
            scene,
            &mask,
            slot.x + slot.width / 2.0,
            slot.y + slot.height / 2.0,
            theme.text_primary,
        );
        let id = tree.alloc();
        let mut node = a11y::node(
            Role::Button,
            shell.strings().show_hidden_icons.clone(),
            rect,
        );
        node.set_expanded(drawer_open);
        a11y::clickable(&mut node);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TrayChevron);
        toolbar_children.push(id);
    }

    let dragged = shell.tray.active_drag_address();
    for (rect, item) in bar.tray.iter().zip(shell.tray_lists(display).0) {
        let visual = panel.ui.anim.tray_visual(&item.address, now);
        paint_chrome_tile(scene, *rect, &theme, density, radius, false, visual);
        let size = coordinate(layout::TRAY_ICON) * visual.mark_scale;
        let slot = mark_slot(*rect, visual);
        let bounds = Bounds::new(
            slot.x + (slot.width - size) / 2.0,
            slot.y + (slot.height - size) / 2.0,
            size,
            size,
        );
        let icon = squished(&shell.tray_icon(item, scale), visual.press_scale);
        let alpha = if dragged == Some(item.address.as_str()) {
            0.3
        } else {
            1.0
        };
        scene.image(bounds, &icon, alpha);
        let id = tree.alloc();
        let mut node = a11y::node(Role::Button, item.label().to_owned(), *rect);
        a11y::clickable(&mut node);
        node.add_action(Action::ShowContextMenu);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TrayItem(item.address.clone()));
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.status {
        let focused = keyboard == Some(&BarTarget::Status);
        let visual = panel.ui.anim.status_visual(now);
        let gap = coordinate(density.gap());
        let slot = Bounds::from(rect);
        paint_tile(
            scene,
            Bounds::new(
                slot.x + gap / 2.0,
                gap,
                slot.width - gap,
                coordinate(density.tile()),
            ),
            &theme,
            radius,
            visual.selected,
            visual.hover,
            visual.press,
            focused,
            1.0,
        );
        crate::status::paint(
            scene,
            text,
            &theme,
            shell.strings(),
            &shell.status,
            density,
            mark_slot(rect, visual),
            visual.press_scale,
        );
        let id = tree.alloc();
        let sound = shell.status.has_sound();
        let role = if sound { Role::Button } else { Role::Label };
        let mut node = a11y::node(role, shell.strings().a11y_status.clone(), rect);
        if sound {
            node.set_expanded(sound_open);
            a11y::clickable(&mut node);
            tree.bind_target(id, A11yTarget::TaskbarStatus);
        }
        if let Some(value) = shell.status.describe(shell.strings()) {
            node.set_value(value);
        }
        tree.push(id, node);
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.clock {
        paint_clock(scene, text, &theme, &shell.clock, density, rect);
        let id = tree.alloc();
        let mut node = a11y::node(Role::Label, shell.strings().a11y_clock.clone(), rect);
        node.set_value(match density {
            BarDensity::Compact => shell.clock.inline.clone(),
            BarDensity::Regular => format!("{} {}", shell.clock.time, shell.clock.date),
        });
        node.set_description(shell.strings().a11y_clock.clone());
        a11y::set_live_polite(&mut node);
        tree.push(id, node);
        toolbar_children.push(id);
    }

    if let Some(rect) = bar.desktop {
        let focused = keyboard == Some(&BarTarget::ShowDesktop);
        let visual = panel.ui.anim.desktop_visual(now);
        paint_chrome_tile(scene, rect, &theme, density, radius, focused, visual);
        paint_divider(scene, &theme, density, rect, theme.is_rtl());
        let id = tree.alloc();
        let mut node = a11y::node(Role::Button, shell.strings().show_desktop.clone(), rect);
        a11y::clickable(&mut node);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TaskbarShowDesktop);
        if focused {
            tree.set_focus(id);
        }
        toolbar_children.push(id);
    }

    scene.pop_clip();

    let mut toolbar_node = a11y::node(Role::Toolbar, shell.strings().a11y_taskbar.clone(), full);
    toolbar_node.set_children(toolbar_children);
    toolbar_node.add_action(Action::ShowContextMenu);
    tree.push(toolbar_id, toolbar_node);
    tree.bind_target(toolbar_id, A11yTarget::Taskbar);

    PaintOutput {
        blur: Some(blur),
        reduced_motion,
        animating,
        a11y: Some(tree.finish()),
        ..PaintOutput::default()
    }
}

/// Where a chrome mark centres in its control's slot `rect`, moved by its hop.
fn mark_slot(rect: Rect, visual: ChromeVisual) -> Bounds {
    let slot = Bounds::from(rect);
    Bounds::new(slot.x, slot.y + visual.mark_y, slot.width, slot.height)
}

/// The highlight tile of a slot `slot_width` wide at `x`: a square tile centred in a button's
/// slot, or a narrow one in Show desktop's sliver. An odd margin leaves the extra pixel after
/// the tile, so the tile stays on whole pixels.
fn tile_bounds(x: f32, slot_width: u32, density: BarDensity) -> Bounds {
    let side = density.tile();
    let width = if slot_width < side {
        slot_width.saturating_sub(SLIVER_INSET * 2)
    } else {
        side
    };
    Bounds::new(
        x + coordinate(slot_width.saturating_sub(width) / 2),
        coordinate(density.gap()),
        coordinate(width),
        coordinate(side),
    )
}

fn paint_chrome_tile(
    scene: &mut Scene,
    slot: Rect,
    theme: &Theme,
    density: BarDensity,
    radius: f32,
    focused: bool,
    visual: ChromeVisual,
) {
    paint_tile(
        scene,
        tile_bounds(coordinate(slot.x), slot.width, density),
        theme,
        radius,
        visual.selected,
        visual.hover,
        visual.press,
        focused,
        1.0,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "flat tile highlights combine hover, press, selection, focus and opacity"
)]
fn paint_tile(
    scene: &mut Scene,
    bounds: Bounds,
    theme: &Theme,
    radius: f32,
    selected: f32,
    hover: f32,
    press: f32,
    focused: bool,
    opacity: f32,
) {
    let alpha_scale = opacity.clamp(0.0, 1.0);
    if alpha_scale <= 0.0 {
        return;
    }
    let sel = selected.clamp(0.0, 1.0) * alpha_scale;
    if sel > 0.0 {
        let mut color = theme.selected;
        color.alpha *= sel;
        scene.quad(Quad::filled(bounds, color).rounded(radius));
    }
    let press_level = press.clamp(0.0, 1.0);
    let hover_level = hover.clamp(0.0, 1.0) * (1.0 - press_level);
    let hover_or_focus = if focused {
        hover_level.max(1.0 - press_level)
    } else {
        hover_level
    };
    if hover_or_focus > 0.0 {
        let mut color = theme.hover;
        color.alpha *= hover_or_focus * alpha_scale;
        scene.quad(Quad::filled(bounds, color).rounded(radius));
    }
    if press_level > 0.0 {
        let mut color = theme.pressed;
        color.alpha *= press_level * alpha_scale;
        scene.quad(Quad::filled(bounds, color).rounded(radius));
    }
}

fn paint_mark(
    scene: &mut Scene,
    glyphs: &mut Glyphs,
    icon: Icon,
    slot: Bounds,
    size: f32,
    press_scale: f32,
    color: Rgba,
) {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "mark sizes are small and scale factors positive"
    )]
    let physical = (size * scene.scale()).ceil() as u32;
    let Some(mask) = glyphs.icon(icon, physical.max(1)) else {
        return;
    };
    let bounds = Bounds::new(
        slot.x + (slot.width - size) / 2.0,
        slot.y + (slot.height - size) / 2.0,
        size,
        size,
    );
    scene.mask(bounds, &squished(&mask, press_scale), color);
}

fn paint_app_slot(
    scene: &mut Scene,
    theme: &Theme,
    density: BarDensity,
    icon: &Arc<Image>,
    slot_width: u32,
    focused: bool,
    visual: AppVisual,
) {
    if visual.opacity <= 0.0 {
        return;
    }
    let tile = tile_bounds(visual.x, slot_width, density);
    paint_tile(
        scene,
        tile,
        theme,
        density.tile_radius(),
        visual.selected,
        visual.hover,
        visual.press,
        focused,
        visual.opacity,
    );
    // Squash and stretch pivot low in the icon, so it lands on its base rather than its middle.
    let size = coordinate(density.app_icon());
    let (width, height) = (size * visual.scale_x, size * visual.scale_y);
    let pivot = (coordinate(density.height()) - size) / 2.0 + size * ICON_PIVOT;
    let icon_bounds = Bounds::new(
        visual.x + (coordinate(slot_width) - width) / 2.0,
        pivot - height * ICON_PIVOT + visual.y_offset,
        width,
        height,
    );
    scene.image(
        icon_bounds,
        &squished(icon, visual.press_scale),
        visual.opacity,
    );
    paint_pill(scene, density, tile, visual);
}

fn paint_pill(scene: &mut Scene, density: BarDensity, tile: Bounds, visual: AppVisual) {
    let pill_w = visual.pill_width;
    if pill_w <= 0.1 || visual.pill_color.alpha <= 0.002 {
        return;
    }
    let pill_h = coordinate(layout::PILL_HEIGHT);
    let pill_y = match density {
        BarDensity::Regular => tile.bottom() - coordinate(PILL_BOTTOM) - pill_h,
        BarDensity::Compact => coordinate(density.height()) - pill_h,
    };
    let mut color = visual.pill_color;
    color.alpha *= visual.opacity;
    let multi_w = coordinate(density.multi_mark());
    let multi_gap = coordinate(layout::MULTI_GAP);
    let total_w = pill_w + (multi_gap + multi_w) * visual.multi_alpha;
    let pill_x = tile.x + (tile.width - total_w).max(0.0) / 2.0;
    let radius = pill_h / 2.0;
    scene.quad(Quad::filled(Bounds::new(pill_x, pill_y, pill_w, pill_h), color).rounded(radius));
    if visual.multi_alpha > 0.002 {
        let mut dot_color = color;
        dot_color.alpha *= visual.multi_alpha;
        scene.quad(
            Quad::filled(
                Bounds::new(pill_x + pill_w + multi_gap, pill_y, multi_w, pill_h),
                dot_color,
            )
            .rounded(radius),
        );
    }
}

/// A short vertical hairline at the inline-start edge of `slot`.
fn paint_divider(scene: &mut Scene, theme: &Theme, density: BarDensity, slot: Rect, rtl: bool) {
    let divider_height = density.divider_height();
    let x = if rtl {
        slot.right().saturating_sub(1)
    } else {
        slot.x
    };
    let y = slot.y + slot.height.saturating_sub(divider_height) / 2;
    scene.fill(Rect::new(x, y, 1, divider_height), theme.outline);
}

fn compact_clock_font_size(theme: &Theme, density: BarDensity) -> f32 {
    #[expect(clippy::cast_precision_loss, reason = "bar height is at most 44 px")]
    let max_size = (density.height().saturating_sub(2)) as f32 / LINE_HEIGHT;
    theme.text(TEXT_CAPTION).min(max_size).max(8.0)
}

fn paint_clock(
    scene: &mut Scene,
    text: &mut TextSystem,
    theme: &Theme,
    clock: &crate::model::clock::Display,
    density: BarDensity,
    rect: Rect,
) {
    let bounds = Bounds::from(rect);
    scene.push_clip(bounds);
    match density {
        BarDensity::Compact => {
            let size = compact_clock_font_size(theme, density);
            let line = text.shape(&clock.inline, size, FontWeight::MEDIUM, scene.scale());
            let top = bounds.y + (bounds.height - size * LINE_HEIGHT) / 2.0;
            let x = bounds.x + (bounds.width - line.width()) / 2.0;
            scene.text(&line, x, top, theme.text_primary);
        }
        BarDensity::Regular => {
            let time_size = theme.text(TEXT_CONTROL);
            let date_size = theme.text(TEXT_CAPTION);
            let time_h = time_size * LINE_HEIGHT;
            let date_h = date_size * LINE_HEIGHT;
            let two_lines = theme.clock_fits_two_lines(density.height());
            if two_lines {
                let total = time_h + date_h;
                let top = bounds.y + (bounds.height - total) / 2.0;
                let time_line =
                    text.shape(&clock.time, time_size, FontWeight::MEDIUM, scene.scale());
                let date_line =
                    text.shape(&clock.date, date_size, FontWeight::MEDIUM, scene.scale());
                let time_x = bounds.x + (bounds.width - time_line.width()) / 2.0;
                let date_x = bounds.x + (bounds.width - date_line.width()) / 2.0;
                scene.text(&time_line, time_x, top, theme.text_primary);
                scene.text(&date_line, date_x, top + time_h, theme.text_secondary);
            } else {
                let top = bounds.y + (bounds.height - time_h) / 2.0;
                let time_line =
                    text.shape(&clock.time, time_size, FontWeight::MEDIUM, scene.scale());
                let time_x = bounds.x + (bounds.width - time_line.width()) / 2.0;
                scene.text(&time_line, time_x, top, theme.text_primary);
            }
        }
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
