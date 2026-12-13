//! Painting and accessibility trees for context menus, window pickers and taskbar tooltips.
use super::{
    MENU_APP_ICON, MENU_NAMESPACE, MenuEntry, PICKER_NAMESPACE, PickerHit, RowIcon, Shell, layout,
    rows::{self, Leading, RowSpec},
};
use crate::{
    a11y::{self, A11yTarget, TreeBuilder},
    glass::{self, TOOLTIP_RADIUS},
    runtime::{InputRegionUpdate, PaintOutput},
    surface_protocols::BlurRequest,
};
use accesskit::{Action, Role};
use thornyui::{
    Bounds, FontWeight, Glyph, Glyphs, Quad, Rect, Scene, TextSystem,
    controls::{ControlState, app_icon, destructive_control, glyph, label},
    geometry::coordinate,
    menu::Kind,
    text::single_line,
    theme::{LINE_HEIGHT, PANEL_RADIUS, TEXT_CAPTION, Transparency},
};

/// Corner radius of a picker card's selection, concentric with the panel around it.
const CARD_RADIUS: f32 = 6.0;
/// Corner radius of the well behind a window preview.
const PREVIEW_RADIUS: f32 = 4.0;

impl Shell {
    #[expect(
        clippy::too_many_lines,
        reason = "one frame of a context menu with its accessibility tree"
    )]
    pub(crate) fn paint_menu(
        &mut self,
        id: u64,
        logical_size: (u32, u32),
        scale: f32,
        scene: &mut Scene,
        text: &mut TextSystem,
        _glyphs: &mut Glyphs,
    ) -> PaintOutput {
        let Some(display) = self
            .menus
            .iter()
            .find(|menu| menu.id == id)
            .map(|menu| menu.display)
        else {
            return PaintOutput::default();
        };
        let theme = self.surface_theme_for_display(display, MENU_NAMESPACE);
        let Some(menu) = self.menus.iter().find(|menu| menu.id == id) else {
            return PaintOutput::default();
        };
        let layout = menu.layout(&theme);
        let panel = menu.placement.panel;
        let radius = if menu.shaped { PANEL_RADIUS } else { 0 };
        if menu.shaped {
            glass::popup_shadow(scene, panel, radius);
        }
        glass::popup(scene, panel, &theme, theme.menu_fill, radius);
        let blur = if theme.transparency == Transparency::Opaque {
            BlurRequest::Off
        } else {
            self.popup_blur(panel, radius, menu.shaped)
        };

        let (ox, oy) = (coordinate(panel.x), coordinate(panel.y));
        let leading_column = menu.rows.iter().any(|row| row.icon != RowIcon::None);
        let target = menu.hovered.or(menu.selected);
        let specs = layout
            .visible()
            .enumerate()
            .filter_map(|(order, (index, local))| {
                let row = menu.rows.get(index)?;
                let spec = RowSpec {
                    kind: row.kind(),
                    label: row.label.clone(),
                    leading: self.row_leading(row, scale),
                    destructive: row.destructive,
                    lit: target == Some(index),
                    pressed: menu.pressed.is_some_and(|(_, pressed)| {
                        pressed == index && menu.hovered == Some(index)
                    }),
                    keyboard: menu.keyboard,
                    leading_column,
                    order: u32::try_from(order).unwrap_or(u32::MAX),
                };
                let place = Bounds::new(ox + local.x, oy + local.y, local.width, local.height);
                Some((index, spec, place))
            })
            .collect();
        let viewport = Bounds::new(
            ox + thornyui::menu::PADDING,
            oy + thornyui::menu::PADDING,
            (coordinate(panel.width) - thornyui::menu::PADDING * 2.0).max(0.0),
            (coordinate(panel.height) - thornyui::menu::PADDING * 2.0).max(0.0),
        );
        let reduced_motion = self.preferences.reduced_motion;
        let Some(menu) = self.menus.iter_mut().find(|menu| menu.id == id) else {
            return PaintOutput::default();
        };
        menu.host.view(
            rows::rows(specs, viewport),
            &theme,
            logical_size,
            scale,
            reduced_motion,
        );
        let frame = menu.host.paint(scene, text);
        let Some(menu) = self.menus.iter().find(|menu| menu.id == id) else {
            return PaintOutput::default();
        };

        let mut tree = TreeBuilder::new(self.strings().a11y_menu.clone(), logical_size);
        let menu_node_id = tree.alloc();
        tree.add_root_child(menu_node_id);
        let mut children = Vec::new();
        let selectable: Vec<usize> = (0..menu.rows.len())
            .filter(|&index| menu.rows[index].kind().is_selectable())
            .collect();
        for (index, row_bounds) in layout.visible() {
            let Some(row) = menu.rows.get(index) else {
                break;
            };
            let kind = row.kind();
            if !kind.is_selectable() {
                continue;
            }
            let rect = Rect::new(
                panel.x + layout::whole_pixels(row_bounds.x),
                panel.y + layout::whole_pixels(row_bounds.y),
                layout::whole_pixels(row_bounds.width),
                layout::whole_pixels(row_bounds.height),
            );
            let is_selected = menu.selected == Some(index);
            let item_id = tree.alloc();
            let role = match kind {
                Kind::Toggle(_) => Role::MenuItemCheckBox,
                _ => Role::MenuItem,
            };
            let mut node = a11y::node(role, row.label.clone(), rect);
            node.set_selected(is_selected);
            if let Kind::Toggle(on) = kind {
                node.set_toggled(if on {
                    accesskit::Toggled::True
                } else {
                    accesskit::Toggled::False
                });
            }
            if let Some(position) = selectable.iter().position(|&i| i == index) {
                node.set_position_in_set(position + 1);
            }
            node.set_size_of_set(selectable.len());
            a11y::clickable(&mut node);
            if kind == Kind::Submenu {
                node.set_expanded(false);
                node.add_action(Action::Expand);
            }
            tree.push(item_id, node);
            tree.bind_target(item_id, A11yTarget::MenuRow { menu_id: id, index });
            if is_selected {
                tree.set_focus(item_id);
            }
            children.push(item_id);
        }

        let mut menu_node = a11y::node(Role::Menu, self.strings().a11y_menu.clone(), panel);
        menu_node.set_children(children);
        tree.push(menu_node_id, menu_node);

        PaintOutput {
            blur: Some(blur),
            reduced_motion: self.preferences.reduced_motion,
            animating: frame.animating,
            repaint_at: frame.repaint_at,
            input_region: InputRegionUpdate::Set(Some(rounded_rect_region(panel, radius))),
            a11y: Some(tree.finish()),
            ..PaintOutput::default()
        }
    }

    /// What `row` shows before its label, with an application icon at `scale` where it shows one.
    fn row_leading(&self, row: &MenuEntry, scale: f32) -> Leading {
        match &row.icon {
            RowIcon::None => Leading::None,
            RowIcon::Icon(icon) => Leading::Icon(*icon),
            RowIcon::App(name) => Leading::Image(self.app_icon(name, MENU_APP_ICON, scale)),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one frame of the window picker, top to bottom"
    )]
    pub(crate) fn paint_picker(
        &self,
        session: u64,
        logical_size: (u32, u32),
        scale: f32,
        scene: &mut Scene,
        text: &mut TextSystem,
        glyphs: &mut Glyphs,
    ) -> PaintOutput {
        let Some(picker) = self
            .picker
            .as_ref()
            .filter(|picker| picker.session == session)
        else {
            return PaintOutput::default();
        };
        let theme = self.surface_theme_for_display(picker.display, PICKER_NAMESPACE);
        let now = std::time::Instant::now();
        let rtl = theme.is_rtl();
        let panel = picker.panel_at(now);
        let radius = if picker.shaped { PANEL_RADIUS } else { 0 };
        let blur = if theme.transparency == Transparency::Opaque {
            BlurRequest::Off
        } else {
            self.popup_blur(panel, radius, picker.shaped)
        };
        let previews = Self::picker_previews(picker, now, rtl);
        let icon_name = self
            .group(picker.display, &picker.group)
            .map_or("", |group| group.icon.as_str());
        let icon = self.app_icon(icon_name, layout::PICKER_ICON, scale);

        if picker.shaped {
            glass::shadow(scene, panel, radius);
        }
        glass::panel(scene, panel, &theme, theme.panel_fill, radius);

        let mut tree = TreeBuilder::new(self.strings().a11y_picker.clone(), logical_size);
        let list_id = tree.alloc();
        tree.add_root_child(list_id);
        let mut list_children = Vec::new();
        let set_size = picker.windows.len();
        scene.push_clip(panel);

        for (offset, card) in picker.cards.iter().enumerate() {
            let index = picker.first_visible + offset;
            let selected = picker.selected == index;
            let drawn = picker.drawn_card(offset, panel, rtl);
            let (x, y) = drawn.origin;
            let place = |rect: Rect| Rect::new(x + rect.x, y + rect.y, rect.width, rect.height);
            let card_rect = place(card.card);
            let icon_rect = place(card.icon);
            let title_rect = place(card.title);
            let close_rect = place(card.close);
            let preview_rect = place(card.preview);
            scene.push_opacity(drawn.opacity);

            if selected {
                scene.quad(Quad::filled(card_rect, theme.selected).rounded(CARD_RADIUS));
            }
            let target = self.window(card.window);
            let title = target.map_or_else(
                || self.strings().unavailable_window.clone(),
                |target| {
                    single_line(if target.title.is_empty() {
                        &target.app_id
                    } else {
                        &target.title
                    })
                },
            );
            app_icon(scene, &icon, icon_rect, card.icon.width);
            label(
                scene,
                text,
                &theme,
                title_rect,
                &title,
                TEXT_CAPTION,
                theme.text_primary,
            );
            let close_hovered = picker.hovered == Some(PickerHit::Close(index));
            destructive_control(
                scene,
                close_rect,
                &theme,
                ControlState {
                    hovered: close_hovered,
                    selected: false,
                    focused: false,
                },
            );
            glyph(
                scene,
                glyphs,
                Glyph::Close,
                close_rect,
                16,
                theme.text_primary,
            );
            scene.quad(Quad::filled(preview_rect, theme.tile_fill).rounded(PREVIEW_RADIUS));
            scene.pop_opacity();

            let item_id = tree.alloc();
            let close_id = tree.alloc();
            let mut close_node = a11y::node(
                Role::Button,
                self.strings().close_window.clone(),
                close_rect,
            );
            a11y::clickable(&mut close_node);
            tree.push(close_id, close_node);
            tree.bind_target(close_id, A11yTarget::PickerClose(index));

            let mut item_node = a11y::node(Role::ListItem, title, card_rect);
            item_node.set_selected(selected);
            item_node.set_position_in_set(index + 1);
            item_node.set_size_of_set(set_size);
            item_node.set_children(vec![close_id]);
            a11y::clickable(&mut item_node);
            tree.push(item_id, item_node);
            tree.bind_target(item_id, A11yTarget::PickerCard(index));
            if selected {
                tree.set_focus(item_id);
            }
            list_children.push(item_id);
        }
        scene.pop_clip();

        let mut list_node = a11y::node(Role::List, self.strings().a11y_picker.clone(), panel);
        list_node.set_children(list_children);
        tree.push(list_id, list_node);

        PaintOutput {
            blur: Some(blur),
            reduced_motion: self.preferences.reduced_motion,
            animating: picker.is_moving(now),
            previews: Some(previews),
            input_region: InputRegionUpdate::Set(Some(rounded_rect_region(panel, radius))),
            a11y: Some(tree.finish()),
            ..PaintOutput::default()
        }
    }

    pub(crate) fn paint_bar_tooltip(
        &self,
        generation: u64,
        logical_size: (u32, u32),
        scene: &mut Scene,
        text: &mut TextSystem,
    ) -> PaintOutput {
        let Some(tooltip) = self
            .bar_tooltip
            .as_ref()
            .filter(|tooltip| tooltip.generation == generation)
        else {
            return PaintOutput::default();
        };
        let theme = &self.theme;
        // Tooltips have no blur namespace, so their fill must not depend on the backdrop.
        let mut fill = theme.menu_fill;
        fill.alpha = 1.0;
        let surface_rect = Rect::new(0, 0, logical_size.0, logical_size.1);
        glass::popup(scene, surface_rect, theme, fill, TOOLTIP_RADIUS);
        let size = theme.text(TEXT_CAPTION);
        let shaped = text.shape(&tooltip.text, size, FontWeight::NORMAL, scene.scale());
        let bounds = Bounds::from(surface_rect);
        let x = bounds.x + (bounds.width - shaped.width()) / 2.0;
        let y = bounds.y + (bounds.height - size * LINE_HEIGHT) / 2.0;
        scene.push_clip(bounds);
        scene.text(&shaped, x, y, theme.text_primary);
        scene.pop_clip();
        PaintOutput {
            blur: Some(BlurRequest::Off),
            reduced_motion: self.preferences.reduced_motion,
            ..PaintOutput::default()
        }
    }
}

/// Row-wise rectangles covering a rounded panel, inset at the corners, for the input region.
pub(crate) fn rounded_rect_region(panel: Rect, radius: u32) -> Vec<Rect> {
    if radius == 0 {
        return vec![panel];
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
            region.push(Rect::new(
                panel.x + inset,
                y,
                panel.width.saturating_sub(inset * 2),
                1,
            ));
        }
    }
    region.push(Rect::new(
        panel.x,
        panel.y + radius,
        panel.width,
        panel.height.saturating_sub(radius * 2),
    ));
    region
}
