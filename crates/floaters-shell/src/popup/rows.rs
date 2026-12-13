//! Context menu rows as `thornyui-widgets` widgets.
//!
//! [`MenuLayout`] decides where each row goes; [`Rows`] places one [`Row`] at each of
//! those spots. The shell keeps hit testing and the keyboard selection, so the widgets get no
//! input: each frame tells every row whether it is lit, pressed or selected by keyboard. Each row fades its own highlight in and out
//! where it stands, so moving from row to row cross-fades instead of sliding one highlight
//! along. A toggle row ends in the library's [`Switch`](thornyui_widgets::widgets::Switch),
//! whose knob slides when the setting changes while the menu stays open.
use super::{MenuEntry, RowIcon};
use std::{sync::Arc, time::Duration};
use thornyui::{
    Bounds, FontWeight, Glyphs, Icon, Image, Quad, Rgba, Scene, TextSystem, Theme,
    anim::{Curve, Easing, Spring, Transition, lerp},
    controls::label,
    geometry::coordinate,
    menu::Kind,
    rgba,
    theme::PANEL_RADIUS,
};
use thornyui_widgets::{Element, LayoutCx, PaintCx, Size, Widget, widgets::switch};

/// Space between a menu panel's edge and its rows, on every side.
pub(super) const MENU_PADDING: f32 = 4.0;
/// Space above and below a separator's hairline.
const SEPARATOR_SPACE: f32 = 3.0;
/// Side of a leading icon and a submenu chevron.
const MENU_ICON: f32 = 16.0;
/// Base text size for menu row labels, slightly smaller than full controls.
const MENU_TEXT: f32 = 13.0;
/// Narrowest and widest menu panels at the default text size.
const MIN_WIDTH: u32 = 156;
const MAX_WIDTH: u32 = 320;
/// Space between a row's edge and its content.
const ROW_INSET: f32 = 8.0;
/// Space between a row's icon, label and trailing mark.
const CONTENT_GAP: f32 = 8.0;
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

/// The height of one selectable menu row under `theme`.
fn row_height(theme: &Theme) -> f32 {
    let compact = theme
        .control_height()
        .saturating_sub(6)
        .max(theme.line_height(MENU_TEXT) + 6);
    coordinate(compact)
}

/// The panel width that fits every label of `rows` under `theme`, clamped to the allowed range.
pub(super) fn menu_width(theme: &Theme, text: &mut TextSystem, rows: &[MenuEntry]) -> u32 {
    let size = theme.text(MENU_TEXT);
    let widest = rows
        .iter()
        .filter(|row| row.kind().is_selectable())
        .map(|row| text.measure(&row.label, size, FontWeight::MEDIUM))
        .fold(0.0_f32, f32::max);
    let leading = if rows.iter().any(|row| row.icon != RowIcon::None) {
        MENU_ICON + CONTENT_GAP
    } else {
        0.0
    };
    let trailing = rows
        .iter()
        .filter_map(|row| match row.kind() {
            Kind::Toggle(_) => Some(SWITCH_WIDTH),
            Kind::Submenu => Some(MENU_ICON),
            Kind::Action | Kind::Separator => None,
        })
        .fold(None, |widest: Option<f32>, width| {
            Some(widest.map_or(width, |current| current.max(width)))
        })
        .map_or(0.0, |width| CONTENT_GAP + width);
    let natural = MENU_PADDING * 2.0 + ROW_INSET * 2.0 + leading + widest.ceil() + trailing;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "menu widths are positive and far below u32::MAX"
    )]
    let natural = natural.ceil() as u32;
    natural.clamp(theme.scaled_width(MIN_WIDTH), theme.scaled_width(MAX_WIDTH))
}

/// Panel-local layout of a context menu's rows.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MenuLayout {
    kinds: Vec<Kind>,
    rows: Vec<Bounds>,
    width: u32,
    height: u32,
    scroll: usize,
}

impl MenuLayout {
    pub(super) fn new(
        theme: &Theme,
        kinds: impl IntoIterator<Item = Kind>,
        width: u32,
        max_height: u32,
        scroll: usize,
    ) -> Self {
        let kinds: Vec<Kind> = kinds.into_iter().collect();
        let row_h = row_height(theme);
        let row_w = (coordinate(width) - MENU_PADDING * 2.0).max(0.0);
        let mut y = MENU_PADDING;
        let rows = kinds
            .iter()
            .map(|kind| {
                let height = match kind {
                    Kind::Separator => SEPARATOR_SPACE * 2.0 + 1.0,
                    _ => row_h,
                };
                let row = Bounds::new(MENU_PADDING, y, row_w, height);
                y += height;
                row
            })
            .collect();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "menu heights are positive and far below u32::MAX"
        )]
        let natural = (y + MENU_PADDING).max(0.0).ceil() as u32;
        let mut layout = Self {
            kinds,
            rows,
            width,
            height: natural.min(max_height.max(1)),
            scroll: 0,
        };
        layout.scroll = scroll.min(layout.max_scroll());
        layout
    }

    pub(super) const fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn viewport(&self) -> Bounds {
        Bounds::new(
            MENU_PADDING,
            MENU_PADDING,
            (coordinate(self.width) - MENU_PADDING * 2.0).max(0.0),
            (coordinate(self.height) - MENU_PADDING * 2.0).max(0.0),
        )
    }

    fn offset(&self, scroll: usize) -> f32 {
        self.rows
            .get(scroll)
            .map_or(0.0, |row| row.y - MENU_PADDING)
    }

    pub(super) fn max_scroll(&self) -> usize {
        let viewport = self.viewport();
        let Some(last) = self.rows.last() else {
            return 0;
        };
        (0..self.rows.len())
            .find(|&scroll| last.bottom() - self.offset(scroll) <= viewport.bottom() + 0.5)
            .unwrap_or(self.rows.len() - 1)
    }

    pub(super) fn row(&self, index: usize) -> Option<Bounds> {
        let viewport = self.viewport();
        let offset = self.offset(self.scroll);
        let row = self.rows.get(index)?;
        let shown = Bounds::new(row.x, row.y - offset, row.width, row.height);
        (index >= self.scroll && shown.bottom() <= viewport.bottom() + 0.5).then_some(shown)
    }

    pub(super) fn row_at(&self, x: f32, y: f32) -> Option<usize> {
        (self.scroll..self.rows.len()).find(|&index| {
            self.kinds[index].is_selectable()
                && self.row(index).is_some_and(|row| row.contains(x, y))
        })
    }

    pub(super) fn visible(&self) -> impl Iterator<Item = (usize, Bounds)> + '_ {
        (self.scroll..self.rows.len()).map_while(|index| Some((index, self.row(index)?)))
    }

    pub(super) fn step(&self, from: Option<usize>, delta: isize) -> Option<usize> {
        let selectable: Vec<usize> = (0..self.kinds.len())
            .filter(|&index| self.kinds[index].is_selectable())
            .collect();
        let last = selectable.len().checked_sub(1)?;
        let position = match from.and_then(|from| selectable.iter().position(|&i| i == from)) {
            Some(position) => position.saturating_add_signed(delta).min(last),
            None if delta < 0 => last,
            None => 0,
        };
        Some(selectable[position])
    }

    pub(super) fn edge(&self, last: bool) -> Option<usize> {
        self.step(None, if last { -1 } else { 1 })
    }

    pub(super) fn revealing(&self, index: usize) -> usize {
        if index < self.scroll {
            return index;
        }
        let viewport = self.viewport();
        let Some(row) = self.rows.get(index) else {
            return self.scroll;
        };
        (self.scroll..=index)
            .find(|&scroll| row.bottom() - self.offset(scroll) <= viewport.bottom() + 0.5)
            .unwrap_or(index)
            .min(self.max_scroll())
    }
}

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
                row.y + SEPARATOR_SPACE,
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
            let radius = coordinate(PANEL_RADIUS) - MENU_PADDING;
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
            let slot = take(true, MENU_ICON);
            match &spec.leading {
                Leading::None => {}
                Leading::Icon(icon) => {
                    let (scene, glyphs) = cx.scene_and_glyphs();
                    draw_icon(scene, glyphs, *icon, slot, icon_color);
                }
                Leading::Image(image) => cx.scene().image(centered(slot, MENU_ICON), image, 1.0),
            }
        }
        match spec.kind {
            Kind::Submenu => {
                let slot = take(false, MENU_ICON);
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
            MENU_TEXT,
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
    let physical = (MENU_ICON * scene.scale()).ceil() as u32;
    if let Some(mask) = glyphs.icon(icon, physical.max(1)) {
        scene.mask(centered(slot, MENU_ICON), &mask, color);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_menu_layout_is_shorter_than_default_controls_and_skips_separators() {
        let theme = Theme::new(thornyui::ThemeOptions::default());
        let kinds = [Kind::Action, Kind::Separator, Kind::Toggle(true)];
        let layout = MenuLayout::new(&theme, kinds, 200, u32::MAX, 0);
        let default = thornyui::menu::Layout::new(&theme, kinds, 200, u32::MAX, 0);
        assert!(layout.size().1 < default.size().1);
        assert_eq!(layout.step(Some(0), 1), Some(2));
        assert_eq!(layout.step(Some(2), -1), Some(0));
        assert_eq!(layout.edge(false), Some(0));
        assert_eq!(layout.edge(true), Some(2));
    }
}
