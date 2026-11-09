//! Taskbar view: Start, Search, application groups, overflow, clock and show desktop.
//!
//! Children are positioned from the panel's [`BarLayout`], the same rectangles the compositor
//! receives as minimize targets. Clicks and keys resolve their target from the current snapshot.
use crate::locale::Strings;
use crate::{
    groups::{GroupKey, TaskGroup},
    layout::{self, AppSlot, BarLayout},
    popup::{HOVER_OPEN, TOOLTIP_DELAY},
    shell::{BarTarget, Shell},
    surface_protocols::{self, BlurRequest, EffectsOwner, SurfaceEffects},
};
use floaters_ipc::WindowAction;
use floaters_ui::{
    Glyph, Rect, Theme,
    controls::{app_icon, flat_control, focus_ring, glyph, label, place, tooltip},
    text::{measure, single_line},
    theme::{TEXT_CAPTION, TEXT_CONTROL, Transparency},
};
use gpui::{
    AccessibleAction, AnyElement, ClickEvent, Context, DisplayId, Entity, FocusHandle, FontWeight,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Role, SharedString,
    Subscription, Task, Window, accesskit::Live, div, prelude::*, px,
};

const APP_ICON: u32 = 24;
const ICON_INSET: u32 = 4;
const UNDERLINE_SHORT: u32 = 24;
const UNDERLINE_ACTIVE_HEIGHT: u32 = 3;
const UNDERLINE_INACTIVE_HEIGHT: u32 = 2;
/// Width of the mark beside the underline when a group has several windows.
const MULTI_MARK: u32 = 3;
/// Pointer travel before a press on a pinned button becomes a reorder.
const DRAG_THRESHOLD: f32 = 8.0;

/// A pointer press on a pinned button that may become a reorder.
struct PinPress {
    key: GroupKey,
    start_x: f32,
    dragging: bool,
    /// Pin index under the pointer while dragging.
    target: usize,
}

pub(crate) struct Taskbar {
    shell: Entity<Shell>,
    display: DisplayId,
    focus: FocusHandle,
    effects: Option<SurfaceEffects>,
    hover_task: Option<Task<()>>,
    tooltip_task: Option<Task<()>>,
    press: Option<PinPress>,
    _shell_changes: Subscription,
}

impl Taskbar {
    pub(crate) fn new(
        shell: Entity<Shell>,
        display: DisplayId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let shell_changes = cx.observe(&shell, |_, _, cx| cx.notify());
        window.set_window_title(&shell.read(cx).strings().a11y_taskbar);
        let effects = surface_protocols::effects_for_window(window, cx);
        Self {
            shell,
            display,
            focus: cx.focus_handle(),
            effects,
            hover_task: None,
            tooltip_task: None,
            press: None,
            _shell_changes: shell_changes,
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<'_, Self>) {
        let display = self.display;
        let keystroke = &event.keystroke;
        let shift = keystroke.modifiers.shift;
        // Controls run in reading order, so the physical arrows follow it.
        let forward = if self.shell.read(cx).theme.is_rtl() {
            "left"
        } else {
            "right"
        };
        self.shell
            .update(cx, |shell, cx| match keystroke.key.as_str() {
                "escape" => shell.leave_taskbar_navigation(display, cx),
                arrow @ ("left" | "right") => {
                    let delta = if arrow == forward { 1 } else { -1 };
                    shell.taskbar_move_focus(display, delta, cx);
                }
                "up" => shell.taskbar_move_focus(display, -1, cx),
                "down" => shell.taskbar_move_focus(display, 1, cx),
                "tab" if !shift => shell.taskbar_move_focus(display, 1, cx),
                "tab" if shift => shell.taskbar_move_focus(display, -1, cx),
                "home" => shell.taskbar_focus_edge(display, false, cx),
                "end" => shell.taskbar_focus_edge(display, true, cx),
                "enter" | "kp_enter" | "space" => shell.taskbar_activate(display, cx),
                "f10" if shift => {
                    if let Some(BarTarget::App(key)) = shell
                        .panels
                        .get(&display)
                        .and_then(|panel| panel.keyboard.clone())
                    {
                        shell.open_group_menu(display, &key, cx);
                    }
                }
                _ => {}
            });
    }

    fn hover_enter(&mut self, key: GroupKey, cx: &mut Context<'_, Self>) {
        let display = self.display;
        let shell = self.shell.clone();
        self.hover_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(HOVER_OPEN).await;
            let () = shell.update(cx, |shell, cx| {
                let has_windows = shell
                    .group(display, &key)
                    .is_some_and(|group| !group.windows.is_empty());
                // A clicked picker, a menu and Start all keep the interaction they started.
                let free = shell.start.is_none()
                    && shell.menus.is_empty()
                    && shell.picker.as_ref().is_none_or(|picker| !picker.pinned);
                if has_windows && free {
                    shell.open_picker(display, key.clone(), false, cx);
                }
            });
        }));
        self.shell
            .update(cx, |shell, _| shell.picker_hide_task = None);
    }

    /// Starts or cancels the delayed tooltip for the control at `rect`.
    fn hover_tooltip(
        &mut self,
        hovered: bool,
        text: SharedString,
        rect: Rect,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.tooltip_task = None;
        self.shell.update(cx, Shell::hide_bar_tooltip);
        if !hovered {
            return;
        }
        let display = self.display;
        self.tooltip_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(TOOLTIP_DELAY).await;
            // An error means the taskbar closed while waiting.
            let _ = this.update_in(cx, |this, window, cx| {
                let size = px(this.shell.read(cx).theme.text(TEXT_CAPTION));
                let width = measure(&text, size, FontWeight::NORMAL, window);
                let width = layout::whole_pixels(width).saturating_add(1);
                this.shell.update(cx, |shell, cx| {
                    shell.show_bar_tooltip(display, text, rect, width, cx);
                });
            });
        }));
    }

    fn cancel_tooltip(&mut self, cx: &mut Context<'_, Self>) {
        self.tooltip_task = None;
        self.shell.update(cx, Shell::hide_bar_tooltip);
    }

    fn hover_leave(&mut self, cx: &mut Context<'_, Self>) {
        self.hover_task = None;
        self.shell.update(cx, Shell::picker_schedule_hide);
    }

    fn begin_press(&mut self, key: GroupKey, event: &MouseDownEvent, _cx: &mut Context<'_, Self>) {
        self.press = Some(PinPress {
            key,
            start_x: f32::from(event.position.x),
            dragging: false,
            target: 0,
        });
    }

    /// Converts a press into a reorder after the threshold, tracking the pin under the pointer.
    fn pointer_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<'_, Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let Some(press) = &mut self.press else {
            return;
        };
        let x = f32::from(event.position.x);
        if !press.dragging && (x - press.start_x).abs() >= DRAG_THRESHOLD {
            press.dragging = true;
        }
        if press.dragging {
            let display = self.display;
            let shell = self.shell.read(cx);
            if let Some(panel) = shell.panels.get(&display) {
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
                    .position(|slot| shell.pin_before(x, slot))
                    .unwrap_or_else(|| pinned.len().saturating_sub(1));
            }
            cx.notify();
        }
    }

    /// Ends a press. Returns whether it was a reorder, which must not also click the button.
    fn end_press(&mut self, cx: &mut Context<'_, Self>) -> bool {
        let Some(press) = self.press.take() else {
            return false;
        };
        if !press.dragging {
            return false;
        }
        if let GroupKey::Desktop(desktop_id) = press.key {
            let target = press.target;
            self.shell
                .update(cx, |shell, cx| shell.move_pin(desktop_id, target, cx));
        }
        cx.notify();
        true
    }
}

/// Everything a render needs, copied out of the shell so the rest of render can borrow `cx`.
struct BarModel {
    theme: Theme,
    bar: BarLayout,
    groups: Vec<TaskGroup>,
    keyboard: Option<BarTarget>,
    start_open: bool,
    clock: crate::clock::Display,
    reduced_motion: bool,
    strings: std::sync::Arc<Strings>,
}

impl Render for Taskbar {
    #[expect(
        clippy::too_many_lines,
        reason = "one frame of the bar, in layout order"
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let width = layout::whole_pixels(window.viewport_size().width);
        let scale = window.scale_factor();
        let shell = self.shell.read(cx);
        let Some(panel) = shell.panels.get(&self.display) else {
            return div().size_full().into_any_element();
        };
        let resized =
            width != 0 && (panel.width != width || (panel.scale - scale).abs() > f32::EPSILON);
        let model = BarModel {
            theme: shell.surface_theme(self.display, "floaters-taskbar", cx),
            bar: panel.bar.clone(),
            groups: panel.groups.clone(),
            keyboard: panel.keyboard.clone(),
            start_open: shell.start.is_some(),
            clock: shell.clock.clone(),
            reduced_motion: shell.preferences.reduced_motion,
            strings: std::sync::Arc::clone(&shell.locale.strings),
        };
        let clock_width = measured_clock_width(&model, window);
        let resized = resized || panel.clock_width != clock_width;
        let icons: Vec<_> = model
            .groups
            .iter()
            .map(|group| shell.app_icon(&group.icon, APP_ICON, scale))
            .collect();
        let tooltips: Vec<SharedString> = model
            .groups
            .iter()
            .map(|group| group_tooltip(shell, group))
            .collect();
        // The render sees every configure, so the published targets follow the drawn width.
        if resized {
            let (shell, display) = (self.shell.clone(), self.display);
            cx.defer(move |cx| {
                shell.update(cx, |shell, cx| {
                    shell.panel_resized(display, width, scale, clock_width, cx);
                });
            });
        }
        let is_opaque = model.theme.transparency == Transparency::Opaque;
        if let Some(effects) = &mut self.effects {
            let blur = if is_opaque {
                BlurRequest::Off
            } else {
                BlurRequest::Surface
            };
            effects.apply(window, blur, model.reduced_motion);
        }
        if model.keyboard.is_some() && !self.focus.is_focused(window) {
            self.focus.focus(window, cx);
        }

        let mut children: Vec<AnyElement> = Vec::new();
        if let Some(rect) = model.bar.start {
            children.push(self.chrome_button(
                &model,
                "start",
                rect,
                Glyph::Start,
                model.strings.start.clone().into(),
                &BarTarget::Start,
                model.start_open,
                scale,
                cx,
            ));
        }
        if let Some(rect) = model.bar.search {
            children.push(self.chrome_button(
                &model,
                "search",
                rect,
                Glyph::Search,
                model.strings.search.clone().into(),
                &BarTarget::Search,
                false,
                scale,
                cx,
            ));
        }
        for slot in &model.bar.apps {
            let Some(group) = model.groups.get(slot.group) else {
                continue;
            };
            let icon = std::sync::Arc::clone(&icons[slot.group]);
            let tooltip = tooltips[slot.group].clone();
            children.push(self.app_button(&model, slot.rect, group, icon, tooltip, cx));
        }
        if let Some(rect) = model.bar.overflow {
            children.push(self.overflow_button(&model, rect, scale, cx));
        }
        if let Some(rect) = model.bar.clock {
            children.push(clock_element(&model, rect));
        }
        if let Some(rect) = model.bar.desktop {
            children.push(Self::desktop_button(&model, rect, cx));
        }

        div()
            .id("taskbar")
            .role(Role::Toolbar)
            .aria_label(model.strings.a11y_taskbar.clone())
            .relative()
            .size_full()
            .when(model.theme.is_rtl(), gpui::Styled::rtl)
            .track_focus(&self.focus)
            .bg(model.theme.strip_fill)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.key_down(event, cx)))
            .on_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.cancel_tooltip(cx);
            }))
            .on_mouse_move(
                cx.listener(|this, event: &MouseMoveEvent, _, cx| this.pointer_move(event, cx)),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    this.end_press(cx);
                }),
            )
            .children(children)
            .into_any_element()
    }
}

impl Taskbar {
    #[expect(
        clippy::too_many_arguments,
        reason = "one control of already-resolved inputs"
    )]
    fn chrome_button(
        &self,
        model: &BarModel,
        id: &'static str,
        rect: Rect,
        icon: Glyph,
        name: SharedString,
        target: &BarTarget,
        active: bool,
        scale: f32,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let focused = model.keyboard.as_ref() == Some(target);
        let display = self.display;
        let search = id == "search";
        let theme = &model.theme;
        let tooltip_name = name.clone();
        let control = flat_control(id, theme)
            .role(Role::Button)
            .aria_label(name)
            .aria_expanded(active)
            .when(
                focused,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .justify_center()
            .when(active, |this| this.bg(theme.selected))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.shell
                    .update(cx, |shell, cx| shell.toggle_start(display, search, cx));
            }))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.hover_tooltip(*hovered, tooltip_name.clone(), rect, window, cx);
            }))
            .child(glyph(icon, 18, scale, theme.text_primary, cx));
        with_focus(place(control, rect), focused, theme)
    }

    fn app_button(
        &self,
        model: &BarModel,
        rect: Rect,
        group: &TaskGroup,
        icon: std::sync::Arc<gpui::RenderImage>,
        tooltip: SharedString,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let theme = &model.theme;
        let key = group.key.clone();
        let focused = model.keyboard.as_ref() == Some(&BarTarget::App(key.clone()));
        let display = self.display;
        let id = gpui::ElementId::Name(gpui::SharedString::from(format!("app-{:?}", group.key)));
        let (click_key, aux_key, hover_key, press_key) =
            (key.clone(), key.clone(), key.clone(), key);
        let pinned = group.pinned;
        let shell_for_menu = self.shell.clone();
        let menu_key = group.key.clone();
        let mut control = flat_control(id, theme)
            .role(Role::Button)
            .aria_label(group.name.clone())
            .aria_selected(group.focused)
            .aria_description(group_state(&model.strings, group))
            .when(
                focused,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .on_a11y_action(AccessibleAction::ShowContextMenu, move |_, _, cx| {
                shell_for_menu.update(cx, |shell, cx| {
                    shell.open_group_menu(display, &menu_key, cx);
                });
            })
            .justify_center()
            .when(group.focused, |this| this.bg(theme.selected))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if pinned {
                        this.begin_press(press_key.clone(), event, cx);
                    }
                }),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if this.end_press(cx) {
                    return;
                }
                let key = click_key.clone();
                this.shell
                    .update(cx, |shell, cx| shell.group_click(display, &key, cx));
            }))
            .on_aux_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                let key = aux_key.clone();
                if event.is_right_click() {
                    this.shell
                        .update(cx, |shell, cx| shell.open_group_menu(display, &key, cx));
                } else if event.is_middle_click() {
                    this.shell
                        .update(cx, |shell, cx| shell.group_new_instance(display, &key, cx));
                }
            }))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                if *hovered {
                    this.hover_enter(hover_key.clone(), cx);
                } else {
                    this.hover_leave(cx);
                }
                this.hover_tooltip(*hovered, tooltip.clone(), rect, window, cx);
            }));
        control = control.child(app_icon(icon, APP_ICON));
        if !group.windows.is_empty() {
            control = control.child(running_marks(group, theme, rect.width));
        }
        if group.pending {
            control = control.child(pending_mark(theme, rect.width));
        }
        with_focus(place(control, rect), focused, theme)
    }

    fn overflow_button(
        &self,
        model: &BarModel,
        rect: Rect,
        scale: f32,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let display = self.display;
        let theme = &model.theme;
        let focused = model.keyboard.as_ref() == Some(&BarTarget::Overflow);
        let name: SharedString = model.strings.more_applications.clone().into();
        let control = flat_control("overflow", theme)
            .role(Role::Button)
            .aria_label(name.clone())
            .when(
                focused,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .justify_center()
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.shell
                    .update(cx, |shell, cx| shell.open_overflow_menu(display, cx));
            }))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.hover_tooltip(*hovered, name.clone(), rect, window, cx);
            }))
            .child(glyph(Glyph::More, 18, scale, theme.text_primary, cx));
        with_focus(place(control, rect), focused, theme)
    }

    fn desktop_button(model: &BarModel, rect: Rect, cx: &mut Context<'_, Self>) -> AnyElement {
        let theme = &model.theme;
        let focused = model.keyboard.as_ref() == Some(&BarTarget::ShowDesktop);
        let name: SharedString = model.strings.show_desktop.clone().into();
        let control = flat_control("show-desktop", theme)
            .role(Role::Button)
            .aria_label(name.clone())
            .when(
                focused,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.shell.update(cx, |shell, cx| {
                    shell.close_start(cx);
                    shell.dismiss_all_popups(cx);
                    shell.window_action(WindowAction::ShowDesktop, None, cx);
                });
            }))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.hover_tooltip(*hovered, name.clone(), rect, window, cx);
            }));
        with_focus(place(control, rect), focused, theme)
    }
}

/// A group's full window title when it has one window, otherwise its application name.
fn group_tooltip(shell: &Shell, group: &TaskGroup) -> SharedString {
    let title = match group.windows.as_slice() {
        [window] => shell
            .window(*window)
            .map(|window| window.title.as_str())
            .filter(|title| !title.is_empty()),
        _ => None,
    };
    single_line(title.unwrap_or(&group.name))
}

fn with_focus<E: IntoElement + ParentElement>(
    element: E,
    focused: bool,
    theme: &Theme,
) -> AnyElement {
    if focused {
        element.child(focus_ring(theme)).into_any_element()
    } else {
        element.into_any_element()
    }
}

/// The short running underline, thicker and accented for the focused group, with a second mark
/// when the group holds several windows.
fn running_marks(group: &TaskGroup, theme: &Theme, button_width: u32) -> AnyElement {
    let (color, height) = if group.focused {
        (theme.accent, UNDERLINE_ACTIVE_HEIGHT)
    } else {
        (theme.running_mark, UNDERLINE_INACTIVE_HEIGHT)
    };
    let x = (button_width - UNDERLINE_SHORT) / 2;
    let y = layout::BAR_HEIGHT - height;
    let mut marks = div()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .child(place(
            div().bg(color),
            Rect::new(x, y, UNDERLINE_SHORT, height),
        ));
    if group.windows.len() > 1 {
        marks = marks.child(place(
            div().bg(color),
            Rect::new(x + UNDERLINE_SHORT + 2, y, MULTI_MARK, height),
        ));
    }
    marks.into_any_element()
}

/// A bounded launch indicator along the top edge of the button.
fn pending_mark(theme: &Theme, button_width: u32) -> AnyElement {
    place(
        div().bg(theme.accent),
        Rect::new(ICON_INSET, 2, button_width - ICON_INSET * 2, 2),
    )
    .into_any_element()
}

/// The width the clock's visible labels need, wider than the default for long locale dates.
fn measured_clock_width(model: &BarModel, window: &Window) -> u32 {
    let theme = &model.theme;
    let time = measure(
        &model.clock.time,
        px(theme.text(TEXT_CONTROL)),
        FontWeight::NORMAL,
        window,
    );
    let date = measure(
        &model.clock.date,
        px(theme.text(TEXT_CAPTION)),
        FontWeight::NORMAL,
        window,
    );
    let widest = if theme.clock_fits_two_lines(layout::BAR_HEIGHT) {
        time.max(date)
    } else {
        time
    };
    layout::whole_pixels(widest).saturating_add(16)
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

fn clock_element(model: &BarModel, rect: Rect) -> AnyElement {
    let theme = &model.theme;
    let name = format!("{} {}", model.clock.time, model.clock.date);
    let two_lines = theme.clock_fits_two_lines(layout::BAR_HEIGHT);
    let body = div()
        .id("clock")
        .role(Role::Label)
        .aria_value(name.clone())
        .aria_description(model.strings.a11y_clock.clone())
        .aria_live(Live::Polite)
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .child(label(
            theme,
            model.clock.time.clone(),
            TEXT_CONTROL,
            theme.text_primary,
        ))
        .when(two_lines, |this| {
            this.child(label(
                theme,
                model.clock.date.clone(),
                TEXT_CAPTION,
                theme.text_secondary,
            ))
        })
        .when(!two_lines, |this| {
            this.tooltip(tooltip(model.clock.date.clone(), theme))
        });
    place(body, rect).into_any_element()
}

impl EffectsOwner for Taskbar {
    fn surface_effects(&self) -> Option<&SurfaceEffects> {
        self.effects.as_ref()
    }
}
