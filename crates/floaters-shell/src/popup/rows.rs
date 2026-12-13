//! Context menu rows as `thornyui-widgets` widgets.
//!
//! [`thornyui::menu::Layout`] decides where each row goes; [`Rows`] places one [`Row`] at each of
//! those spots. The shell keeps hit testing and the keyboard selection, so the widgets get no
//! input: each frame tells every row whether it is lit, pressed or selected by keyboard. Each row fades its own highlight in and out
//! where it stands, so moving from row to row cross-fades instead of sliding one highlight
//! along. A toggle row ends in the library's [`Switch`](thornyui_widgets::widgets::Switch),
//! whose knob slides when the setting changes while the menu stays open.
use std::{sync::Arc, time::Duration};
use thornyui::{
    Bounds, Glyphs, Icon, Image, Quad, Rgba, Scene,
    anim::{Curve, Easing, Spring, Transition, lerp},
    controls::label,
    geometry::coordinate,
    menu::{self, Kind},
    rgba,
    theme::{PANEL_RADIUS, TEXT_CONTROL},
};
use thornyui_widgets::{Element, LayoutCx, PaintCx, Size, Widget, widgets::switch};

/// Space between a row's edge and its content.
const ROW_INSET: f32 = 10.0;
/// Space between a row's icon, label and trailing mark.
const CONTENT_GAP: f32 = 10.0;
/// The width a toggle's switch takes at the row's end.
pub(super) const SWITCH_WIDTH: f32 = 40.0;
/// How far a row rises while it fades in as the menu opens.
const ENTRY_RISE: f32 = 4.0;
/// How long one row takes to fade in, and how much later each row starts than the one above.
const ENTRY: Duration = Duration::from_millis(180);
const ENTRY_STAGGER: Duration = Duration::from_millis(16);
/// Rows past this many start together, so long menus don't trickle in.
const ENTRY_STAGGERED_ROWS: u32 = 6;
const LIGHT_UP: Transition =
    Transition::timed(Duration::from_millis(90), Easing::Out(Curve::Cubic));
const LIGHT_DOWN: Transition =
    Transition::timed(Duration::from_millis(200), Easing::Out(Curve::Cubic));
const PRESS_DOWN: Transition =
    Transition::timed(Duration::from_millis(60), Easing::Out(Curve::Cubic));
const PRESS_UP: Transition = Transition::spring(Spring::from_response(0.24, 1.0));
/// How far a lit submenu row's chevron leans toward its submenu.
const NUDGE: f32 = 2.0;
const NUDGE_MOTION: Transition = Transition::spring(Spring::from_response(0.28, 0.9));
/// The highlight of a destructive row: a deep, slightly muted red rather than the theme's pure
/// destructive color, so closing windows reads as serious without glaring.
const DANGER: Rgba = rgba(0xc4_3e_3e_ff);

/// What a row shows before its label.
#[derive(Clone, Debug, Default)]
pub(super) enum Leading {
    #[default]
    None,
    /// A monochrome icon in the menu's icon style.
    Icon(Icon),
    /// A full-color image, such as an application's icon.
    Image(Arc<Image>),
}

/// One row as the shell describes it for a frame.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent state the row shows"
)]
#[derive(Clone, Debug)]
pub(super) struct RowSpec {
    pub(super) kind: Kind,
    pub(super) label: String,
    pub(super) leading: Leading,
    pub(super) destructive: bool,
    /// Whether the pointer or keyboard is on the row.
    pub(super) lit: bool,
    /// Whether a press on the row is held.
    pub(super) pressed: bool,
    /// Whether the keyboard put the highlight here, which outlines it.
    pub(super) keyboard: bool,
    /// Whether any row of the menu has a leading icon, which reserves its column.
    pub(super) leading_column: bool,
    /// The row's place among the visible rows, for the staggered entrance.
    pub(super) order: u32,
}

/// The rows of one menu, each placed at its bounds in the surface.
pub(super) struct Rows {
    items: Vec<Element<()>>,
    places: Vec<Bounds>,
    viewport: Bounds,
}

/// `rows` placed at `places`, clipped to `viewport`; all in surface coordinates.
pub(super) fn rows(specs: Vec<(usize, RowSpec, Bounds)>, viewport: Bounds) -> Element<()> {
    let mut items = Vec::with_capacity(specs.len());
    let mut places = Vec::with_capacity(specs.len());
    for (index, spec, place) in specs {
        items.push(Element::new(Row::new(spec)).key(index));
        places.push(place);
    }
    Element::new(Rows {
        items,
        places,
        viewport,
    })
}

impl Widget<()> for Rows {
    fn children(&self) -> &[Element<()>] {
        &self.items
    }

    fn children_mut(&mut self) -> &mut [Element<()>] {
        &mut self.items
    }

    fn measure(&mut self, _cx: &mut LayoutCx<'_>, available: Size) -> Size {
        available
    }

    fn arrange(&mut self, cx: &mut LayoutCx<'_>, _bounds: Bounds) {
        for (row, place) in self.items.iter_mut().zip(&self.places) {
            row.arrange(cx, *place);
        }
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        cx.scene().push_clip(self.viewport);
        for row in &self.items {
            row.paint(cx);
        }
        cx.scene().pop_clip();
    }

    fn clip_bounds(&self, _bounds: Bounds) -> Option<Bounds> {
        Some(self.viewport)
    }
}

/// One menu row: its own highlight, content and, for a toggle, a switch.
struct Row {
    spec: RowSpec,
    /// The toggle's switch, if the row is a toggle.
    trailing: Vec<Element<()>>,
}

impl Row {
    fn new(spec: RowSpec) -> Self {
        let trailing = match spec.kind {
            // The shell flips the setting from the row's click; the handler only enables the
            // switch so it draws in its enabled colors. It never runs: the shell hit tests the
            // menu itself and sends the widgets no pointer input.
            Kind::Toggle(on) => vec![switch("", on).on_toggle(|_| ()).into()],
            _ => Vec::new(),
        };
        Self { spec, trailing }
    }
}

impl Widget<()> for Row {
    fn children(&self) -> &[Element<()>] {
        &self.trailing
    }

    fn children_mut(&mut self) -> &mut [Element<()>] {
        &mut self.trailing
    }

    fn measure(&mut self, _cx: &mut LayoutCx<'_>, available: Size) -> Size {
        available
    }

    fn arrange(&mut self, cx: &mut LayoutCx<'_>, bounds: Bounds) {
        let rtl = cx.theme().is_rtl();
        let x = if rtl {
            bounds.x + ROW_INSET
        } else {
            bounds.right() - ROW_INSET - SWITCH_WIDTH
        };
        for child in &mut self.trailing {
            child.arrange(cx, Bounds::new(x, bounds.y, SWITCH_WIDTH, bounds.height));
        }
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let spec = &self.spec;
        let stagger = ENTRY_STAGGER * spec.order.min(ENTRY_STAGGERED_ROWS);
        let entry = Transition::timed(ENTRY, Easing::Out(Curve::Cubic)).delay(stagger);
        let shown = cx.animate_from("entry", 0.0_f32, 1.0, &entry);
        if shown <= 0.0 {
            return;
        }
        let place = cx.bounds();
        let row = Bounds::new(
            place.x,
            place.y + (1.0 - shown) * ENTRY_RISE,
            place.width,
            place.height,
        );
        let grouped = shown < 1.0;
        if grouped {
            cx.scene().push_opacity(shown);
        }
        if spec.kind == Kind::Separator {
            let line = Bounds::new(
                row.x + ROW_INSET,
                row.y + menu::SEPARATOR_SPACE,
                (row.width - ROW_INSET * 2.0).max(0.0),
                1.0,
            );
            let outline = cx.theme().outline;
            cx.scene().fill(line, outline);
        } else {
            self.paint_row(cx, row);
        }
        if grouped {
            cx.scene().pop_opacity();
        }
    }
}

impl Row {
    #[expect(
        clippy::too_many_lines,
        reason = "one row's highlight, marks and label, start to end"
    )]
    fn paint_row(&self, cx: &mut PaintCx<'_>, row: Bounds) {
        let spec = &self.spec;
        let theme = cx.theme();
        let rtl = theme.is_rtl();
        let light = if spec.lit { LIGHT_UP } else { LIGHT_DOWN };
        let lit = cx.animate("lit", f32::from(u8::from(spec.lit)), &light);
        let pressing = if spec.pressed { PRESS_DOWN } else { PRESS_UP };
        let press = cx.animate(
            "press",
            f32::from(u8::from(spec.pressed && spec.lit)),
            &pressing,
        );
        let outline = cx.animate(
            "keyboard",
            f32::from(u8::from(spec.keyboard && spec.lit)),
            &LIGHT_UP,
        );
        let nudge = cx.animate(
            "nudge",
            if spec.lit && spec.kind == Kind::Submenu {
                NUDGE
            } else {
                0.0
            },
            &NUDGE_MOTION,
        );
        let on_danger = if spec.destructive { lit } else { 0.0 };

        if lit > 0.0 {
            let radius = coordinate(PANEL_RADIUS) - menu::PADDING;
            let fill = if spec.destructive {
                DANGER
            } else {
                theme.hover
            };
            let scene = cx.scene();
            scene.quad(Quad::filled(row, faded(fill, lit)).rounded(radius));
            if press > 0.0 {
                let pressed = if spec.destructive {
                    rgba(0x0000_0024)
                } else {
                    theme.pressed
                };
                scene.quad(Quad::filled(row, faded(pressed, press * lit)).rounded(radius));
            }
            if outline > 0.0 {
                scene.quad(
                    Quad::filled(row, Rgba::TRANSPARENT)
                        .border(1.0, faded(theme.focus, outline))
                        .rounded(radius),
                );
            }
        }

        let white = rgba(0xffff_ffff);
        let label_color = lerp(theme.text_primary, white, on_danger);
        let icon_color = lerp(
            lerp(theme.text_secondary, theme.text_primary, lit),
            white,
            on_danger,
        );
        let mut start = row.x + ROW_INSET;
        let mut end = row.right() - ROW_INSET;
        // Slots at the inline start take from `start`, at the inline end from `end`.
        let mut take = |from_start: bool, width: f32| {
            if from_start == rtl {
                end -= width;
                let slot = Bounds::new(end, row.y, width, row.height);
                end -= CONTENT_GAP;
                slot
            } else {
                let slot = Bounds::new(start, row.y, width, row.height);
                start += width + CONTENT_GAP;
                slot
            }
        };
        if spec.leading_column {
            let slot = take(true, menu::ICON);
            match &spec.leading {
                Leading::None => {}
                Leading::Icon(icon) => {
                    let (scene, glyphs) = cx.scene_and_glyphs();
                    draw_icon(scene, glyphs, *icon, slot, icon_color);
                }
                Leading::Image(image) => cx.scene().image(centered(slot, menu::ICON), image, 1.0),
            }
        }
        match spec.kind {
            Kind::Submenu => {
                let slot = take(false, menu::ICON);
                let (icon, lean) = if rtl {
                    (crate::icons::CHEVRON_LEFT, -nudge)
                } else {
                    (crate::icons::CHEVRON_RIGHT, nudge)
                };
                let slot = Bounds::new(slot.x + lean, slot.y, slot.width, slot.height);
                let (scene, glyphs) = cx.scene_and_glyphs();
                draw_icon(scene, glyphs, icon, slot, icon_color);
            }
            Kind::Toggle(_) => {
                take(false, SWITCH_WIDTH);
                for child in &self.trailing {
                    child.paint(cx);
                }
            }
            Kind::Action | Kind::Separator => {}
        }
        let label_bounds = Bounds::new(start, row.y, (end - start).max(0.0), row.height);
        let (scene, text) = cx.scene_and_text();
        label(
            scene,
            text,
            theme,
            label_bounds,
            &spec.label,
            TEXT_CONTROL,
            label_color,
        );
    }
}

fn draw_icon(scene: &mut Scene, glyphs: &mut Glyphs, icon: Icon, slot: Bounds, color: Rgba) {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "icons are small and scale factors positive"
    )]
    let physical = (menu::ICON * scene.scale()).ceil() as u32;
    if let Some(mask) = glyphs.icon(icon, physical.max(1)) {
        scene.mask(centered(slot, menu::ICON), &mask, color);
    }
}

fn centered(slot: Bounds, side: f32) -> Bounds {
    Bounds::new(
        slot.x + (slot.width - side) / 2.0,
        slot.y + (slot.height - side) / 2.0,
        side,
        side,
    )
}

fn faded(mut color: Rgba, level: f32) -> Rgba {
    color.alpha *= level.clamp(0.0, 1.0);
    color
}
