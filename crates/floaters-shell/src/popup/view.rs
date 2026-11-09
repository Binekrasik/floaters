//! The menu, tooltip and window picker surfaces.
//!
//! Views draw the state in [`popup`](super) and send every input back through the shell.
use super::*;
use floaters_ui::{
    controls::{
        app_icon, destructive_control, flat_control, focus_ring, glyph, label, panel_surface,
        place, tooltip,
    },
    shadow::Shadows,
    theme::{PANEL_RADIUS, TEXT_CAPTION, TEXT_CONTROL},
};
use gpui::{ObjectFit, StyledImage as _, img};

/// One menu surface; submenus are separate surfaces with the same view.
pub(crate) struct MenuView {
    shell: Entity<Shell>,
    /// Which menu this surface draws; identity survives submenu and replacement churn.
    id: u64,
    focus: FocusHandle,
    effects: Option<SurfaceEffects>,
    _shell_changes: Subscription,
    _activation: Subscription,
}

impl MenuView {
    pub(super) fn new(
        shell: Entity<Shell>,
        id: u64,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        // A closing surface keeps its last frame; it must not repaint with its replacement's rows.
        let shell_changes = cx.observe(&shell, |this, shell, cx| {
            if shell.read(cx).menu_level(this.id).is_some() {
                cx.notify();
            }
        });
        let activation = cx.observe_window_activation(window, move |this, window, cx| {
            if !window.is_window_active() {
                let shell = this.shell.read(cx);
                let leaf = shell.menus.len().saturating_sub(1);
                if shell.menu_level(this.id) == Some(leaf) {
                    this.shell.update(cx, |shell, cx| {
                        shell.close_menu_level(0, cx);
                    });
                }
            }
        });
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        window.set_window_title(&shell.read(cx).strings().a11y_menu);
        let effects = surface_protocols::effects_for_window(window, cx);
        Self {
            shell,
            id,
            focus,
            effects,
            _shell_changes: shell_changes,
            _activation: activation,
        }
    }

    /// This surface's depth in the menu chain, or `None` once it has been closed.
    fn level(&self, cx: &App) -> Option<usize> {
        self.shell.read(cx).menu_level(self.id)
    }
}

impl EffectsOwner for MenuView {
    fn surface_effects(&self) -> Option<&SurfaceEffects> {
        self.effects.as_ref()
    }
}

impl Render for MenuView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let scale = window.scale_factor();
        let shell = self.shell.read(cx);
        let menu_name = shell.strings().a11y_menu.clone();
        let Some(menu) = shell.menus.iter().find(|menu| menu.id == self.id) else {
            return div().size_full().into_any_element();
        };
        let theme = shell.surface_theme(menu.display, MENU_NAMESPACE, cx);
        let row_height_for_view = theme.control_height();
        let rows = menu.rows.clone();
        let selected = menu.selected;
        let keyboard = menu.keyboard;
        let scroll = menu.scroll.min(menu.max_scroll(row_height_for_view));
        let visible = menu.visible_rows(row_height_for_view);
        let viewport = (
            layout::whole_pixels(window.viewport_size().width),
            layout::whole_pixels(window.viewport_size().height),
        );
        let blur = if theme.transparency == Transparency::Opaque {
            surface_protocols::BlurRequest::Off
        } else {
            surface_protocols::BlurRequest::Surface
        };
        let reduced = shell.preferences.reduced_motion;
        if let Some(effects) = &mut self.effects {
            effects.apply(window, blur, reduced);
        }
        let row_height = theme.control_height();
        let width = viewport.0;
        let size_of_set = rows.len();
        let children: Vec<AnyElement> = rows
            .iter()
            .enumerate()
            .skip(scroll)
            .take(visible)
            .map(|(index, row)| {
                let position = index - scroll;
                let shown = RowPosition {
                    index,
                    position,
                    selected,
                    keyboard,
                    size_of_set,
                };
                self.row(
                    &theme,
                    shown,
                    row,
                    (width, viewport.1),
                    row_height,
                    scale,
                    cx,
                )
            })
            .collect();
        div()
            .id("menu")
            .role(Role::Menu)
            .aria_label(menu_name)
            .relative()
            .size_full()
            .when(theme.is_rtl(), gpui::Styled::rtl)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if let Some(level) = this.level(cx) {
                    this.shell
                        .update(cx, |shell, cx| shell.menu_key(level, event, cx));
                }
            }))
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(16.0)).y;
                if delta != px(0.0)
                    && let Some(level) = this.level(cx)
                {
                    let down = delta < px(0.0);
                    this.shell
                        .update(cx, |shell, cx| shell.menu_scroll(level, down, cx));
                }
            }))
            .child(panel_surface(&theme, theme.menu_fill, 0))
            .children(children)
            .into_any_element()
    }
}

/// Where one row sits in its menu, and the menu's selection state.
#[derive(Clone, Copy)]
struct RowPosition {
    /// Index in the menu's rows.
    index: usize,
    /// Rows above it on screen, after scrolling.
    position: usize,
    selected: Option<usize>,
    keyboard: bool,
    size_of_set: usize,
}

impl MenuView {
    #[expect(
        clippy::too_many_arguments,
        reason = "one row of already-resolved styling inputs"
    )]
    fn row(
        &self,
        theme: &Theme,
        shown: RowPosition,
        row: &MenuEntry,
        (width, height): (u32, u32),
        row_height: u32,
        scale: f32,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let index = shown.index;
        let y = GAP / 2 + u32::try_from(shown.position).unwrap_or(0) * row_height;
        let rect = Rect::new(0, y, width, row_height).clamped_to(Rect::new(0, 0, width, height));
        let is_selected = shown.selected == Some(index);
        let focused = is_selected && shown.keyboard;
        let has_submenu = !row.submenu.is_empty();
        let base = if row.destructive {
            destructive_control(("menu-row", index), theme)
        } else {
            flat_control(("menu-row", index), theme)
        };
        let shell_for_expand = self.shell.clone();
        let menu_id = self.id;
        let mut control = base
            .role(Role::MenuItem)
            .aria_label(row.label.clone())
            .aria_selected(is_selected)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(shown.size_of_set)
            .when(
                is_selected,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .when(has_submenu, |this| {
                this.aria_expanded(false).on_a11y_action(
                    AccessibleAction::Expand,
                    move |_, _, cx| {
                        shell_for_expand.update(cx, |shell, cx| {
                            if let Some(level) = shell.menu_level(menu_id) {
                                shell.menu_open_submenu(level, index, cx);
                            }
                        });
                    },
                )
            })
            .px(px(12.0))
            .gap(px(8.0))
            .when(is_selected, |this| this.bg(theme.hover))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                // GPUI hit-tests the first frame at (0, 0) before any pointer has entered.
                if *hovered && window.is_window_hovered() {
                    let id = this.id;
                    this.shell.update(cx, |shell, cx| {
                        if let Some(menu) = shell.menus.iter_mut().find(|menu| menu.id == id) {
                            menu.selected = Some(index);
                            menu.keyboard = false;
                            cx.notify();
                        }
                    });
                }
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if let Some(level) = this.level(cx) {
                    this.shell
                        .update(cx, |shell, cx| shell.menu_activate(level, index, cx));
                }
            }))
            .on_aux_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if event.is_right_click()
                    && let Some(level) = this.level(cx)
                {
                    this.shell
                        .update(cx, |shell, cx| shell.menu_open_submenu(level, index, cx));
                }
            }));
        if let Some(row_glyph) = row.glyph {
            control = control.child(glyph(row_glyph, 16, scale, theme.text_secondary, cx));
        }
        control = control.child(
            label(theme, row.label.clone(), TEXT_CONTROL, theme.text_primary)
                .flex_1()
                .min_w(px(0.0)),
        );
        if has_submenu {
            let chevron = if theme.is_rtl() {
                Glyph::ChevronLeft
            } else {
                Glyph::ChevronRight
            };
            control = control.child(glyph(chevron, 14, scale, theme.text_secondary, cx));
        }
        place(control, rect)
            .when(focused, |this| this.child(focus_ring(theme)))
            .into_any_element()
    }
}

/// The window picker surface: panel chrome and selection. Live images are the compositor's.
pub(crate) struct PickerView {
    shell: Entity<Shell>,
    /// Which picker this surface draws, so a closing surface keeps its own cards.
    session: u64,
    focus: FocusHandle,
    effects: Option<SurfaceEffects>,
    shadows: Shadows,
    input_region_for: Option<Rect>,
    _shell_changes: Subscription,
}

impl PickerView {
    pub(super) fn new(
        shell: Entity<Shell>,
        session: u64,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let shell_changes = cx.observe(&shell, |this, shell, cx| {
            if this.is_current(shell.read(cx)) {
                cx.notify();
            }
        });
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        window.set_window_title(&shell.read(cx).strings().a11y_picker);
        let effects = surface_protocols::effects_for_window(window, cx);
        Self {
            shell,
            session,
            focus,
            effects,
            shadows: Shadows::default(),
            input_region_for: None,
            _shell_changes: shell_changes,
        }
    }

    /// Whether the shell still shows this surface's picker, rather than a replacement or nothing.
    fn is_current(&self, shell: &Shell) -> bool {
        shell
            .picker
            .as_ref()
            .is_some_and(|picker| picker.session == self.session)
    }
}

impl EffectsOwner for PickerView {
    fn surface_effects(&self) -> Option<&SurfaceEffects> {
        self.effects.as_ref()
    }
}

impl Render for PickerView {
    #[expect(
        clippy::too_many_lines,
        reason = "one frame of the picker, top to bottom"
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let scale = window.scale_factor();
        let shell = self.shell.read(cx);
        let Some(picker) = shell
            .picker
            .as_ref()
            .filter(|picker| picker.session == self.session)
        else {
            return div().size_full().into_any_element();
        };
        let theme = shell.surface_theme(picker.display, PICKER_NAMESPACE, cx);
        let panel = picker.placement.panel;
        let previews = Shell::picker_previews(picker);
        let strings = std::sync::Arc::clone(&shell.locale.strings);
        let set_size = picker.windows.len();
        let selected = picker.selected;
        let first_visible = picker.first_visible;
        let shaped = picker.shaped;
        let radius = if shaped { PANEL_RADIUS } else { 0 };
        let blur = if theme.transparency == Transparency::Opaque {
            surface_protocols::BlurRequest::Off
        } else {
            shell.popup_blur(panel, radius, shaped)
        };
        let reduced = shell.preferences.reduced_motion;
        let cards: Vec<(usize, CardLayout, SharedString, String)> = picker
            .cards
            .iter()
            .enumerate()
            .map(|(index, card)| {
                let target = shell.window(card.window);
                let title = target.map_or_else(
                    || SharedString::from(strings.unavailable_window.clone()),
                    |target| {
                        floaters_ui::text::single_line(if target.title.is_empty() {
                            &target.app_id
                        } else {
                            &target.title
                        })
                    },
                );
                let icon = target.map_or_else(String::new, |target| target.app_id.clone());
                (first_visible + index, *card, title, icon)
            })
            .collect();
        let shell_handle = self.shell.clone();
        if let Some(effects) = &mut self.effects {
            effects.apply(window, blur, reduced);
            effects.set_previews(window, &previews);
        }
        if self.input_region_for != Some(panel) {
            window.set_input_region(Some(&rounded_rect_region(panel, radius)));
            self.input_region_for = Some(panel);
        }
        let shadow = shaped.then(|| {
            let margin = u32::from(SHADOW_BLUR);
            let image = self
                .shadows
                .get(panel.width, panel.height, SHADOW_BLUR, 10, window, cx);
            place(
                img(image).object_fit(ObjectFit::Fill),
                Rect::new(
                    panel.x.saturating_sub(margin),
                    panel.y.saturating_sub(margin),
                    panel.width + margin * 2,
                    panel.height + margin * 2,
                ),
            )
        });
        let mut panel_element = div()
            .absolute()
            .left(layout::pixels(panel.x))
            .top(layout::pixels(panel.y))
            .w(layout::pixels(panel.width))
            .h(layout::pixels(panel.height))
            .child(panel_surface(&theme, theme.panel_fill, radius));
        for (index, card, title, icon) in cards {
            panel_element = panel_element.child(Self::card(
                &theme,
                &shell_handle,
                CardPlace {
                    index,
                    set_size,
                    selected: selected == index,
                    close_label: SharedString::from(strings.close_window.clone()),
                },
                card,
                title,
                &icon,
                scale,
                cx,
            ));
        }
        div()
            .id("picker")
            .role(Role::List)
            .aria_label(strings.a11y_picker.clone())
            .relative()
            .size_full()
            .when(theme.is_rtl(), gpui::Styled::rtl)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                let shell = this.shell.clone();
                if this.is_current(shell.read(cx)) {
                    shell.update(cx, |shell, cx| shell.picker_key(event, cx));
                }
            }))
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(16.0)).y;
                if delta != px(0.0) && this.is_current(this.shell.read(cx)) {
                    let down = delta < px(0.0);
                    this.shell
                        .update(cx, |shell, cx| shell.picker_scroll(down, cx));
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                // GPUI hit-tests the first frame at (0, 0) before any pointer has entered.
                let inside = *hovered && window.is_window_hovered();
                if this.is_current(this.shell.read(cx)) {
                    this.shell
                        .update(cx, |shell, cx| shell.picker_pointer(inside, cx));
                }
            }))
            .children(shadow)
            .child(panel_element)
            .into_any_element()
    }
}

const SHADOW_BLUR: u16 = 24;

/// A card's place in the picker and the labels drawn from the shell's language.
struct CardPlace {
    index: usize,
    set_size: usize,
    selected: bool,
    close_label: SharedString,
}

impl PickerView {
    #[expect(
        clippy::too_many_arguments,
        reason = "one card of already-resolved inputs"
    )]
    fn card(
        theme: &Theme,
        shell: &Entity<Shell>,
        place_in_set: CardPlace,
        card: CardLayout,
        title: SharedString,
        icon_name: &str,
        scale: f32,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let CardPlace {
            index,
            set_size,
            selected,
            close_label,
        } = place_in_set;
        let icon = shell
            .read(cx)
            .app_icon(icon_name, layout::PICKER_ICON, scale);
        let close_rect = Rect::new(
            card.close.x - card.card.x,
            card.close.y - card.card.y,
            card.close.width,
            card.close.height,
        );
        let icon_rect = Rect::new(
            card.icon.x - card.card.x,
            card.icon.y - card.card.y,
            card.icon.width,
            card.icon.height,
        );
        let title_rect = Rect::new(
            card.title.x - card.card.x,
            card.title.y - card.card.y,
            card.title.width,
            card.title.height,
        );
        let preview_rect = Rect::new(
            card.preview.x - card.card.x,
            card.preview.y - card.card.y,
            card.preview.width,
            card.preview.height,
        );
        let close_control = destructive_control(("picker-close", index), theme)
            .role(Role::Button)
            .aria_label(close_label.clone())
            .justify_center()
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                // The card underneath must not activate the window being closed.
                cx.stop_propagation();
                this.shell
                    .update(cx, |shell, cx| shell.picker_close_window(index, cx));
            }))
            .tooltip(tooltip(close_label, theme))
            .child(glyph(Glyph::Close, 16, scale, theme.text_primary, cx));
        let close_control = place(close_control, close_rect);
        let body = div()
            .id(("picker-card", index))
            .role(Role::ListItem)
            .aria_label(title.clone())
            .aria_selected(selected)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(set_size)
            .when(
                selected,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .relative()
            .size_full()
            .rounded(px(5.0))
            .when(selected, |this| this.bg(theme.selected))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.shell
                        .update(cx, |shell, cx| shell.picker_select(index, cx));
                }
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.shell
                    .update(cx, |shell, cx| shell.picker_activate(index, cx));
            }))
            .child(place(app_icon(icon, card.icon.width), icon_rect))
            .child(place(
                div().flex().items_center().child(
                    label(theme, title.clone(), TEXT_CAPTION, theme.text_primary)
                        .flex_1()
                        .min_w(px(0.0)),
                ),
                title_rect,
            ))
            .tooltip(tooltip(title, theme))
            .child(close_control)
            .child(place(
                div().bg(theme.tile_fill).rounded(px(4.0)),
                preview_rect,
            ));
        place(body, card.card).into_any_element()
    }
}

/// Row-wise rectangles covering a rounded panel, inset at the corners, for the input region.
pub(crate) fn rounded_rect_region(panel: Rect, radius: u32) -> Vec<gpui::Bounds<gpui::Pixels>> {
    if radius == 0 {
        return vec![panel.to_bounds()];
    }
    let radius = radius.min(panel.width / 2).min(panel.height / 2);
    let mut region = Vec::with_capacity(usize::try_from(radius * 2 + 1).unwrap_or(1));
    let diameter = u64::from(radius) * 2;
    for row in 0..radius {
        // The corner circle's horizontal inset at this row's center line.
        let distance = diameter - u64::from(row) * 2 - 1;
        let extent = (diameter * diameter - distance * distance).isqrt();
        let inset = radius - u32::try_from(extent / 2).unwrap_or(radius).min(radius);
        let rows = [panel.y + row, panel.bottom() - 1 - row];
        for y in rows {
            region.push(
                Rect::new(panel.x + inset, y, panel.width.saturating_sub(inset * 2), 1).to_bounds(),
            );
        }
    }
    region.push(
        Rect::new(
            panel.x,
            panel.y + radius,
            panel.width,
            panel.height.saturating_sub(radius * 2),
        )
        .to_bounds(),
    );
    region
}

/// A taskbar control's tooltip; pointer input passes through to the bar beneath it.
pub(crate) struct BarTooltipView {
    pub(super) shell: Entity<Shell>,
}

impl Render for BarTooltipView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let shell = self.shell.read(cx);
        let theme = &shell.theme;
        let text = shell
            .bar_tooltip
            .as_ref()
            .map_or_else(SharedString::default, |tooltip| tooltip.text.clone());
        // Tooltips have no blur namespace, so their fill must not depend on the backdrop.
        let mut fill = theme.menu_fill;
        fill.alpha = 1.0;
        div()
            .relative()
            .size_full()
            .child(panel_surface(theme, fill, 0))
            .child(
                div()
                    .absolute()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(label(theme, text, TEXT_CAPTION, theme.text_primary)),
            )
    }
}
