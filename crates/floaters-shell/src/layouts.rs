//! The Super+Space keyboard layout switcher: a small overlay listing the keymap's layouts from the
//! most to the least recently used, with the selection highlighted.
//!
//! The compositor owns the session and its keys and publishes it as
//! [`floaters_ipc::KeyboardLayouts::switcher`]; this surface only draws it. The surface opens
//! while a session is open and closes with it, and takes no input.
use crate::shell::{self, Shell};
use floaters_ipc::{KeyboardLayout, KeyboardLayouts};
use gpui::{
    AnyElement, Context, DisplayId, Entity, Role, SharedString, Subscription, Window, WindowHandle,
    div, layer_shell::KeyboardInteractivity, prelude::*, px,
};
use thornyui::{
    Rect, Theme,
    controls::{label, panel_surface},
    theme::{PANEL_RADIUS, TEXT_CAPTION, TEXT_CONTROL, Transparency},
};

/// Namespace of the switcher surface, selected for backdrop blur by default.
pub(crate) const NAMESPACE: &str = "floaters-layouts";
const WIDTH: u32 = 280;
const PADDING: u32 = 6;
const ROW_RADIUS: u32 = 5;
const ROW_INSET: u32 = 12;

/// The open switcher surface, or one waiting for its deferred open.
pub(crate) struct LayoutPopup {
    generation: u64,
    display: DisplayId,
    panel: Rect,
    window: Option<WindowHandle<LayoutSwitcherView>>,
}

/// One row as drawn.
struct Row {
    name: SharedString,
    code: SharedString,
    selected: bool,
}

/// The rows of `keyboard`'s open session, in session order.
fn rows(keyboard: &KeyboardLayouts) -> Vec<Row> {
    let Some(switcher) = &keyboard.switcher else {
        return Vec::new();
    };
    switcher
        .order
        .iter()
        .filter_map(|&index| {
            let layout = keyboard.layouts.get(usize::try_from(index).ok()?)?;
            Some(Row {
                name: thornyui::text::single_line(&layout.name),
                code: code(layout).into(),
                selected: index == switcher.selected,
            })
        })
        .collect()
}

/// The short label beside a layout's name, such as `CZ` or `CZ qwerty`.
fn code(layout: &KeyboardLayout) -> String {
    let mut code = layout.layout.to_uppercase();
    if !layout.variant.is_empty() {
        code.push(' ');
        code.push_str(&layout.variant);
    }
    code
}

/// The switcher panel centered in `work_area`.
fn panel(work_area: Rect, theme: &Theme, rows: usize) -> Rect {
    let width = theme.scaled_width(WIDTH).min(work_area.width);
    let rows = u32::try_from(rows).unwrap_or(1).max(1);
    let height = (rows * theme.control_height() + PADDING * 2).min(work_area.height);
    Rect::new(
        work_area.x + (work_area.width - width) / 2,
        work_area.y + (work_area.height - height) / 2,
        width,
        height,
    )
}

impl Shell {
    /// Opens, resizes or closes the switcher surface to match the snapshot's session.
    pub(crate) fn refresh_layout_switcher(&mut self, cx: &mut Context<'_, Self>) {
        let rows = rows(&self.snapshot.keyboard).len();
        let target = self
            .snapshot
            .keyboard
            .switcher
            .as_ref()
            .filter(|_| rows > 0)
            .and_then(|switcher| {
                let display = switcher
                    .output
                    .and_then(|output| self.display_of_output(output, cx))
                    .or_else(|| cx.displays().first().map(|display| display.id()))?;
                let work_area = self.work_area(display, cx)?;
                let theme = self.surface_theme(display, NAMESPACE, cx);
                Some((display, panel(work_area, &theme, rows)))
            });
        match (&self.layout_popup, target) {
            (Some(popup), Some((display, panel)))
                if popup.display == display && popup.panel == panel =>
            {
                cx.notify();
            }
            (_, Some((display, panel))) => {
                self.close_layout_switcher(cx);
                self.open_layout_switcher(display, panel, cx);
            }
            (Some(_), None) => self.close_layout_switcher(cx),
            (None, None) => {}
        }
    }

    fn close_layout_switcher(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(popup) = self.layout_popup.take()
            && let Some(window) = popup.window
        {
            shell::remove_window_later(window.into(), cx);
        }
    }

    /// Opens from a deferred callback, because GPUI draws a new window before `open_window`
    /// returns and its render reads this entity.
    fn open_layout_switcher(
        &mut self,
        display: DisplayId,
        panel: Rect,
        cx: &mut Context<'_, Self>,
    ) {
        self.next_layout_popup = self.next_layout_popup.wrapping_add(1);
        let generation = self.next_layout_popup;
        self.layout_popup = Some(LayoutPopup {
            generation,
            display,
            panel,
            window: None,
        });
        let shell = cx.entity();
        cx.defer(move |cx| {
            let waiting = shell
                .read(cx)
                .layout_popup
                .as_ref()
                .is_some_and(|popup| popup.generation == generation);
            if !waiting || cx.find_display(display).is_none() {
                return;
            }
            let options =
                crate::popup::layer_options(display, NAMESPACE, panel, KeyboardInteractivity::None);
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                window.set_input_region(Some(&[]));
                window.set_window_title(&view_shell.read(cx).strings().a11y_layouts);
                cx.new(|cx| LayoutSwitcherView::new(view_shell, window, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => match &mut shell.layout_popup {
                    Some(popup) if popup.generation == generation => popup.window = Some(window),
                    _ => shell::remove_window_later(window.into(), cx),
                },
                Err(error) => {
                    shell.layout_popup = None;
                    eprintln!("floaters-shell: open the keyboard layout switcher: {error:#}");
                }
            });
        });
    }

    /// Forgets the switcher surface when the compositor closed it.
    pub(crate) fn layout_window_closed(&mut self, window: gpui::WindowId) {
        if self
            .layout_popup
            .as_ref()
            .and_then(|popup| popup.window)
            .is_some_and(|handle| handle.window_id() == window)
        {
            self.layout_popup = None;
        }
    }
}

pub(crate) struct LayoutSwitcherView {
    shell: Entity<Shell>,
    effects: Option<crate::surface_protocols::SurfaceEffects>,
    _shell_changes: Subscription,
}

impl LayoutSwitcherView {
    fn new(shell: Entity<Shell>, window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        let shell_changes = cx.observe(&shell, |_, _, cx| cx.notify());
        Self {
            effects: crate::surface_protocols::effects_for_window(window, cx),
            shell,
            _shell_changes: shell_changes,
        }
    }
}

impl crate::surface_protocols::EffectsOwner for LayoutSwitcherView {
    fn surface_effects(&self) -> Option<&crate::surface_protocols::SurfaceEffects> {
        self.effects.as_ref()
    }
}

impl Render for LayoutSwitcherView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let shell = self.shell.read(cx);
        let Some(popup) = &shell.layout_popup else {
            return div().size_full().into_any_element();
        };
        let theme = shell.surface_theme(popup.display, NAMESPACE, cx);
        let name = shell.strings().a11y_layouts.clone();
        let rows = rows(&shell.snapshot.keyboard);
        let blur = if theme.transparency == Transparency::Opaque {
            crate::surface_protocols::BlurRequest::Off
        } else {
            crate::surface_protocols::BlurRequest::Region {
                x: 0,
                y: 0,
                width: popup.panel.width,
                height: popup.panel.height,
                radius: PANEL_RADIUS,
            }
        };
        let reduced = shell.preferences.reduced_motion;
        if let Some(effects) = &mut self.effects {
            effects.apply(window, blur, reduced);
        }
        let row_height = theme.control_height();
        let children: Vec<AnyElement> = rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| row_element(&theme, index, row, row_height))
            .collect();
        div()
            .id("keyboard-layouts")
            .role(Role::List)
            .aria_label(name)
            .relative()
            .size_full()
            .when(theme.is_rtl(), gpui::Styled::rtl)
            .child(panel_surface(&theme, theme.menu_fill, PANEL_RADIUS))
            .child(
                div()
                    .absolute()
                    .size_full()
                    .p(px(thornyui::geometry::coordinate(PADDING)))
                    .flex()
                    .flex_col()
                    .children(children),
            )
            .into_any_element()
    }
}

fn row_element(theme: &Theme, index: usize, row: Row, height: u32) -> AnyElement {
    let inset = px(thornyui::geometry::coordinate(ROW_INSET));
    div()
        .id(("keyboard-layout", index))
        .role(Role::ListItem)
        .aria_label(row.name.clone())
        .aria_selected(row.selected)
        .flex()
        .flex_row()
        .items_center()
        .gap(inset)
        .px(inset)
        .h(px(thornyui::geometry::coordinate(height)))
        .flex_shrink_0()
        .rounded(px(thornyui::geometry::coordinate(ROW_RADIUS)))
        .when(row.selected, |this| this.bg(theme.selected))
        .child(
            label(theme, row.name, TEXT_CONTROL, theme.text_primary)
                .flex_1()
                .min_w(px(0.0)),
        )
        .child(label(theme, row.code, TEXT_CAPTION, theme.text_secondary).flex_shrink_0())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_ipc::LayoutSwitcher;

    fn layout(layout: &str, variant: &str, name: &str) -> KeyboardLayout {
        KeyboardLayout {
            layout: layout.into(),
            variant: variant.into(),
            name: name.into(),
        }
    }

    #[test]
    fn rows_follow_the_session_order_and_mark_the_selection() {
        let mut keyboard = KeyboardLayouts {
            layouts: vec![
                layout("us", "", "English (US)"),
                layout("cz", "qwerty", "Czech (QWERTY)"),
            ],
            active: 1,
            switcher: None,
        };
        assert!(rows(&keyboard).is_empty());
        keyboard.switcher = Some(LayoutSwitcher {
            output: None,
            order: vec![1, 0, 7],
            selected: 0,
        });
        let rows = rows(&keyboard);
        assert_eq!(
            rows.iter()
                .map(|row| (row.name.as_ref(), row.code.as_ref(), row.selected))
                .collect::<Vec<_>>(),
            [
                ("Czech (QWERTY)", "CZ qwerty", false),
                ("English (US)", "US", true)
            ]
        );
    }

    #[test]
    fn the_panel_is_centered_and_never_exceeds_the_work_area() {
        let theme = Theme::new(thornyui::theme::ThemeOptions::default());
        let work_area = Rect::new(0, 0, 1920, 1036);
        let centered = panel(work_area, &theme, 2);
        assert_eq!(centered.x * 2 + centered.width, 1920);
        assert_eq!(centered.height, 2 * theme.control_height() + PADDING * 2);
        let tiny = panel(Rect::new(10, 20, 100, 30), &theme, 4);
        assert_eq!((tiny.x, tiny.y, tiny.width, tiny.height), (10, 20, 100, 30));
    }
}
