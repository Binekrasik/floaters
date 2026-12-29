//! Drawing the taskbar.
use super::{
    anim::{AppVisual, ChromeVisual, Control, Placement},
    clock, group_state,
};
use crate::{
    app::{BarTarget, Shell},
    runtime::{DisplayId, PaintOutput, surface_protocols::BlurRequest},
    status::{MarkPose, Section},
    ui::{
        a11y,
        a11y::{A11yTarget, TreeBuilder},
        glass, layout,
        layout::{BarDensity, BarLayout},
        squish::squished,
    },
};
use accesskit::{Action, Role};
use image::{RgbaImage, imageops::FilterType};
use std::{cell::RefCell, sync::Arc, time::Instant};
use thornyui::{
    Bounds, Glyphs, Icon, Image, Quad, Rect, Rgba, Scene, TextSystem, Theme,
    geometry::{coordinate, physical_side},
    theme::Transparency,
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
        let physical = physical_side(size, scene.scale());
        let bounds = Bounds::new(
            slot.x + (slot.width - size) / 2.0,
            slot.y + (slot.height - size) / 2.0,
            size,
            size,
        );
        scene.mask(bounds, &squished(&self.at(physical), press_scale), color);
    }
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
    let blink = shell.status.blink(now);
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
    let icon_size = density.app_icon();
    let mark_size = coordinate(density.chrome_mark());

    scene.push_clip(Bounds::from(full));

    if let Some(rect) = bar.start {
        let focused = keyboard == Some(&BarTarget::Start);
        let visual = panel.ui.anim.start_visual(now);
        let place = Placement::from(rect);
        paint_chrome_tile(scene, place, &theme, density, focused, visual);
        shell.start_mark.paint(
            scene,
            mark_slot(place, density, visual),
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
        let place = Placement::from(rect);
        paint_chrome_tile(scene, place, &theme, density, focused, visual);
        paint_mark(
            scene,
            glyphs,
            SEARCH_MARK,
            mark_slot(place, density, visual),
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

    if let Some(place) = panel.ui.anim.overflow_placement(now) {
        let focused = keyboard == Some(&BarTarget::Overflow);
        let visual = panel.ui.anim.overflow_visual(now);
        paint_chrome_tile(scene, place, &theme, density, focused, visual);
        paint_mark(
            scene,
            glyphs,
            MORE_MARK,
            mark_slot(place, density, visual),
            mark_size * ROUND_MARK_SCALE * visual.mark_scale,
            visual.press_scale,
            faded(theme.text_primary, place.opacity),
        );
    }
    if let Some(rect) = bar.overflow {
        let focused = keyboard == Some(&BarTarget::Overflow);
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

    if let Some(place) = panel.ui.anim.control_placement(Control::Chevron, now) {
        let visual = panel.ui.anim.chevron_visual(now);
        paint_chrome_tile(scene, place, &theme, density, false, visual);
        let size = coordinate(layout::TRAY_ICON) * visual.mark_scale;
        let scale = scene.scale();
        let physical = crate::ui::stroke::physical_side(size, scale);
        let stroke = crate::status::stroke_width(&theme, density, scale);
        let slot = mark_slot(place, density, visual);
        let mask = crate::tray::view::chevron_mask(physical, stroke, visual.selected);
        let mask = squished(&mask, visual.press_scale);
        crate::ui::stroke::draw(
            scene,
            &mask,
            slot.x + slot.width / 2.0,
            slot.y + slot.height / 2.0,
            faded(theme.text_primary, place.opacity),
        );
    }
    if let Some(rect) = bar.chevron {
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
    for (address, icon, place) in panel.ui.anim.tray_icons(now) {
        let visual = panel.ui.anim.tray_visual(address, now);
        paint_chrome_tile(scene, place, &theme, density, false, visual);
        let size = coordinate(layout::TRAY_ICON) * visual.mark_scale;
        let slot = mark_slot(place, density, visual);
        let bounds = Bounds::new(
            slot.x + (slot.width - size) / 2.0,
            slot.y + (slot.height - size) / 2.0,
            size,
            size,
        );
        let icon = squished(&shell.tray_icon(icon, scale), visual.press_scale);
        let lifted = if dragged == Some(address) { 0.3 } else { 1.0 };
        scene.image(bounds, &icon, lifted * place.opacity);
    }
    for (rect, item) in bar.tray.iter().zip(shell.tray_lists(display).0) {
        let id = tree.alloc();
        let mut node = a11y::node(Role::Button, item.label().to_owned(), *rect);
        a11y::clickable(&mut node);
        node.add_action(Action::ShowContextMenu);
        tree.push(id, node);
        tree.bind_target(id, A11yTarget::TrayItem(item.address.clone()));
        toolbar_children.push(id);
    }

    for section in [Section::Sound, Section::System] {
        let focused = section == Section::Sound && keyboard == Some(&BarTarget::Sound);
        let visual = panel.ui.anim.section_visual(section, now);
        if let Some(place) = panel
            .ui
            .anim
            .control_placement(Control::Section(section), now)
        {
            paint_section_tile(scene, place, &theme, density, focused, visual);
        }
        for (mark, place) in panel.ui.anim.section_marks(section, now) {
            let pose = MarkPose {
                x: place.span.x,
                width: place.span.width,
                centre_y: coordinate(density.height()) / 2.0 + visual.mark_y,
                press_scale: visual.press_scale,
                opacity: place.opacity,
                blink,
            };
            crate::status::paint_mark(scene, text, &theme, shell.strings(), mark, density, pose);
        }
        let Some(rect) = bar.section(section) else {
            continue;
        };
        let id = tree.alloc();
        let mut node = match section {
            Section::Sound => {
                let mut node = a11y::node(Role::Button, shell.strings().a11y_sound.clone(), rect);
                node.set_expanded(sound_open);
                a11y::clickable(&mut node);
                tree.bind_target(id, A11yTarget::TaskbarSound);
                node
            }
            Section::System => a11y::node(Role::Label, shell.strings().a11y_status.clone(), rect),
        };
        if focused {
            tree.set_focus(id);
        }
        if let Some(value) = shell.status.describe(section, shell.strings()) {
            node.set_value(value);
        }
        tree.push(id, node);
        toolbar_children.push(id);
    }

    if let Some(place) = panel.ui.anim.control_placement(Control::Clock, now) {
        clock::paint(scene, text, &theme, &shell.clock, density, place);
    }
    if let Some(rect) = bar.clock {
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
        paint_chrome_tile(scene, rect.into(), &theme, density, focused, visual);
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
        repaint_at: blink
            .filter(|_| bar.system.is_some())
            .map(|blink| blink.next),
        a11y: Some(tree.finish()),
        ..PaintOutput::default()
    }
}

/// `color` at `opacity` of its own.
fn faded(color: Rgba, opacity: f32) -> Rgba {
    Rgba {
        alpha: color.alpha * opacity,
        ..color
    }
}

/// Where a chrome mark centres in its control's `place`, moved by its hop.
fn mark_slot(place: Placement, density: BarDensity, visual: ChromeVisual) -> Bounds {
    Bounds::new(
        place.span.x,
        visual.mark_y,
        place.span.width,
        coordinate(density.height()),
    )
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
    place: Placement,
    theme: &Theme,
    density: BarDensity,
    focused: bool,
    visual: ChromeVisual,
) {
    let slot_width = layout::whole_pixels(place.span.width);
    let tile = tile_bounds(place.span.x, slot_width, density);
    paint_placed_tile(scene, tile, place, theme, density, focused, visual);
}

/// The highlight of a status section, as wide as the section's slot but for a gap.
fn paint_section_tile(
    scene: &mut Scene,
    place: Placement,
    theme: &Theme,
    density: BarDensity,
    focused: bool,
    visual: ChromeVisual,
) {
    let gap = coordinate(density.gap());
    let tile = Bounds::new(
        place.span.x + gap / 2.0,
        gap,
        (place.span.width - gap).max(0.0),
        coordinate(density.tile()),
    );
    paint_placed_tile(scene, tile, place, theme, density, focused, visual);
}

fn paint_placed_tile(
    scene: &mut Scene,
    tile: Bounds,
    place: Placement,
    theme: &Theme,
    density: BarDensity,
    focused: bool,
    visual: ChromeVisual,
) {
    scene.gliding(place.moves, |scene| {
        paint_tile(
            scene,
            tile,
            theme,
            density.tile_radius(),
            visual.selected,
            visual.hover,
            visual.press,
            focused,
            place.opacity,
        );
    });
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
    let physical = physical_side(size, scene.scale());
    let Some(mask) = glyphs.icon(icon, physical) else {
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
    scene.gliding(visual.moves, |scene| {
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
    });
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
    scene.gliding(visual.moves, |scene| {
        paint_pill(scene, density, tile, visual);
    });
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
