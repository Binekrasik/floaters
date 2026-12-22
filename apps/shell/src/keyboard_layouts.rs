//! The Super+Space keyboard layout switcher: a small overlay listing the keymap's layouts from the
//! most to the least recently used, with the selection highlighted.
//!
//! The compositor owns the session and its keys and publishes it as
//! [`floaters_ipc::KeyboardLayouts::switcher`]; this surface only draws it. The surface opens
//! while a session is open and closes with it, and takes no input. It is drawn as a menu, so
//! the highlight glides to each layout the session selects.
use crate::{
    app::{Shell, SurfaceRole},
    runtime::{
        DisplayId, LayerAnchor, LayerKeyboard, LayerSpec, PaintOutput, ShellContext, ShellLayer,
        SurfaceId, surface_protocols::BlurRequest,
    },
    ui::{
        a11y::{self, TreeBuilder},
        glass,
        layout::{self, PopupSurface, SHADOW_MARGIN},
    },
};
use accesskit::Role;
use floaters_ipc::{KeyboardLayout, KeyboardLayouts};
use std::time::Instant;
use thornyui::{
    Glyphs, Rect, Scene, TextSystem, Theme,
    geometry::coordinate,
    menu::{self, Kind},
    text::single_line,
    theme::{PANEL_RADIUS, Transparency},
};

/// Namespace of the switcher surface, selected for backdrop blur by default.
pub(crate) const NAMESPACE: &str = "floaters-layouts";
const WIDTH: u32 = 280;

/// The open switcher surface.
pub(crate) struct LayoutPopup {
    pub(crate) generation: u64,
    pub(crate) display: DisplayId,
    /// Output-local panel rectangle.
    pub(crate) panel: Rect,
    /// The surface around the panel, with room for its shadow.
    placement: PopupSurface,
    pub(crate) surface: SurfaceId,
    motion: menu::Motion,
}

/// One row as drawn.
struct Row {
    name: String,
    code: String,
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
                name: single_line(&layout.name),
                code: code(layout),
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
    let natural = menu::Layout::new(theme, vec![Kind::Action; rows.max(1)], width, u32::MAX, 0);
    let height = natural.size().1.min(work_area.height);
    Rect::new(
        work_area.x + (work_area.width - width) / 2,
        work_area.y + (work_area.height - height) / 2,
        width,
        height,
    )
}

impl Shell {
    /// Opens, resizes or closes the switcher surface to match the snapshot's session.
    pub(crate) fn refresh_layout_switcher(&mut self, cx: &mut ShellContext<'_>) {
        let count = rows(&self.snapshot.keyboard).len();
        let target = self
            .snapshot
            .keyboard
            .switcher
            .as_ref()
            .filter(|_| count > 0)
            .and_then(|switcher| {
                let display = switcher
                    .output
                    .and_then(|output| self.display_of_output(output, cx))
                    .or_else(|| cx.displays().first().map(|display| display.id))?;
                let work_area = self.work_area(display, cx)?;
                let theme = self.surface_theme(display, NAMESPACE, cx);
                Some((display, panel(work_area, &theme, count)))
            });
        match (&self.layout_popup, target) {
            (Some(popup), Some((display, rect)))
                if popup.display == display && popup.panel == rect =>
            {
                cx.mark_dirty(popup.surface);
            }
            (_, Some((display, rect))) => {
                self.close_layout_switcher(cx);
                self.open_layout_switcher(display, rect, cx);
            }
            (Some(_), None) => self.close_layout_switcher(cx),
            (None, None) => {}
        }
    }

    fn close_layout_switcher(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(popup) = self.layout_popup.take() {
            self.surface_roles.remove(&popup.surface);
            cx.close_layer(popup.surface);
        }
    }

    fn open_layout_switcher(&mut self, display: DisplayId, rect: Rect, cx: &mut ShellContext<'_>) {
        self.next_layout_popup = self.next_layout_popup.wrapping_add(1);
        let generation = self.next_layout_popup;
        let (output_width, output_height) = self
            .output_size(display, cx)
            .unwrap_or((rect.right(), rect.bottom()));
        let margin = if self.shaped_panels() {
            SHADOW_MARGIN
        } else {
            0
        };
        let placement = layout::popup_surface(rect, margin, output_width, output_height);
        let surface = cx.open_layer(LayerSpec {
            display,
            namespace: NAMESPACE.to_owned(),
            layer: ShellLayer::Overlay,
            anchor: LayerAnchor::TOP | LayerAnchor::LEFT,
            size: (placement.surface.width, placement.surface.height),
            exclusive_zone: 0,
            margin: (
                i32::try_from(placement.surface.y).unwrap_or(0),
                0,
                0,
                i32::try_from(placement.surface.x).unwrap_or(0),
            ),
            keyboard: LayerKeyboard::None,
            input_region: Some(Vec::new()),
            title: self.strings().a11y_layouts.clone(),
            a11y: true,
            has_effects: true,
            has_session_name: false,
        });
        self.surface_roles
            .insert(surface, SurfaceRole::Layouts(generation));
        self.layout_popup = Some(LayoutPopup {
            generation,
            display,
            panel: rect,
            placement,
            surface,
            motion: menu::Motion::new(Instant::now(), self.preferences.reduced_motion),
        });
    }

    /// Forgets the switcher surface when the compositor closed it.
    pub(crate) fn layout_window_closed(&mut self, surface: SurfaceId) {
        if self
            .layout_popup
            .as_ref()
            .is_some_and(|popup| popup.surface == surface)
        {
            self.layout_popup = None;
        }
    }
}

/// Paints the keyboard layout switcher popup into `scene`.
pub(crate) fn paint(
    shell: &mut Shell,
    generation: u64,
    logical_size: (u32, u32),
    scene: &mut Scene,
    text: &mut TextSystem,
    glyphs: &mut Glyphs,
) -> PaintOutput {
    let now = Instant::now();
    let Some(display) = shell
        .layout_popup
        .as_ref()
        .filter(|popup| popup.generation == generation)
        .map(|popup| popup.display)
    else {
        return PaintOutput::default();
    };
    let theme = shell.surface_theme_for_display(display, NAMESPACE);
    let rows = rows(&shell.snapshot.keyboard);
    let selected = rows.iter().position(|row| row.selected);
    let Some(popup) = shell.layout_popup.as_mut() else {
        return PaintOutput::default();
    };
    let panel = popup.placement.panel;
    let layout = menu::Layout::new(
        &theme,
        vec![Kind::Action; rows.len()],
        panel.width,
        panel.height,
        0,
    );
    let scroll = selected.map_or(0, |index| layout.revealing(index));
    let layout = menu::Layout::new(
        &theme,
        vec![Kind::Action; rows.len()],
        panel.width,
        panel.height,
        scroll,
    );
    popup.motion.track(&layout, selected, false, now);
    let animating = popup.motion.settle(now);
    let shaped = popup.placement.surface != popup.panel;
    let blur = if theme.transparency == Transparency::Opaque {
        BlurRequest::Off
    } else {
        BlurRequest::Region {
            x: panel.x,
            y: panel.y,
            width: panel.width,
            height: panel.height,
            radius: PANEL_RADIUS,
        }
    };
    if shaped {
        glass::popup_shadow(scene, panel, PANEL_RADIUS);
    }
    glass::panel(scene, panel, &theme, theme.menu_fill, PANEL_RADIUS);
    let items: Vec<menu::Item<'_>> = rows
        .iter()
        .map(|row| menu::Item::action(&row.name).detail(&row.code))
        .collect();
    menu::paint(
        scene,
        text,
        glyphs,
        &theme,
        &items,
        menu::Frame {
            origin: (coordinate(panel.x), coordinate(panel.y)),
            layout: &layout,
            motion: &popup.motion,
            now,
        },
    );

    let mut tree = TreeBuilder::new(shell.strings().a11y_layouts.clone(), logical_size);
    let list_id = tree.alloc();
    tree.add_root_child(list_id);
    let mut list_children = Vec::with_capacity(rows.len());
    for (index, bounds) in layout.visible() {
        let Some(row) = rows.get(index) else {
            break;
        };
        let rect = Rect::new(
            panel.x + layout::whole_pixels(bounds.x),
            panel.y + layout::whole_pixels(bounds.y),
            layout::whole_pixels(bounds.width),
            layout::whole_pixels(bounds.height),
        );
        let item_id = tree.alloc();
        let mut item = a11y::node(Role::ListItem, row.name.clone(), rect);
        item.set_selected(row.selected);
        tree.push(item_id, item);
        list_children.push(item_id);
    }
    let full = Rect::new(0, 0, logical_size.0, logical_size.1);
    let mut list_node = a11y::node(Role::List, shell.strings().a11y_layouts.clone(), full);
    list_node.set_children(list_children);
    tree.push(list_id, list_node);

    PaintOutput {
        blur: Some(blur),
        reduced_motion: shell.preferences.reduced_motion,
        animating,
        a11y: Some(tree.finish()),
        ..PaintOutput::default()
    }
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
                .map(|row| (row.name.as_str(), row.code.as_str(), row.selected))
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
        let rows = menu::Layout::new(&theme, [Kind::Action; 2], centered.width, u32::MAX, 0);
        assert_eq!(centered.height, rows.size().1, "the panel fits its rows");
        let tiny = panel(Rect::new(10, 20, 100, 30), &theme, 4);
        assert_eq!((tiny.x, tiny.y, tiny.width, tiny.height), (10, 20, 100, 30));
    }
}
