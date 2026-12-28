//! Start's own widgets: application rows, tiles and the board that lays tiles out in groups.
//!
//! They follow the library's controls: flat until the pointer or keyboard reaches them, then a
//! hover fill that fades in and out where they stand, a darker fill while pressed, and the focus
//! color around whatever the keyboard selected. Tiles also sink a little under a press, as the
//! taskbar's buttons do, and follow the pointer while dragged.
use super::{
    StartMessage,
    tiles::{TileRef, tile_group_layouts, total_height},
};
use crate::{
    model::preferences::{TileGroup, TileSize},
    ui::layout::{self, TILE_GAP, TILE_UNIT},
};
use std::{sync::Arc, time::Duration};
use thornyui::{
    Bounds, Image, Quad, Rgba,
    anim::{Curve, Easing, Spring, Transition},
    controls::{Levels, highlight, label},
    geometry::coordinate,
    theme::{CONTROL_RADIUS, TEXT_CAPTION, TEXT_CONTROL, TEXT_GROUP},
};
use thornyui_widgets::{
    Element, Event, EventCx, LayoutCx, PaintCx, PointerButton, Size, Status, Widget,
};

/// Corner radius of a Start tile.
const TILE_RADIUS: f32 = 8.0;
/// Space between a row's edge and its content, and between its icon and its name.
const ROW_INSET: f32 = 8.0;
const ROW_GAP: f32 = 10.0;
/// Pointer travel before a tile press becomes a drag.
const DRAG_THRESHOLD: f32 = 8.0;
/// How much a pressed tile shrinks, and the spring it comes back on.
const TILE_PRESS: f32 = 0.05;
const HOVER_FADE: Transition =
    Transition::timed(Duration::from_millis(150), Easing::Out(Curve::Expo));
const PRESS_DOWN: Transition =
    Transition::timed(Duration::from_millis(110), Easing::Out(Curve::Cubic));
const PRESS_UP: Transition = Transition::spring(Spring::from_response(0.34, 0.82));
const FOCUS_FADE: Transition =
    Transition::timed(Duration::from_millis(250), Easing::Out(Curve::Expo));

fn level(on: bool) -> f32 {
    f32::from(u8::from(on))
}

fn faded(mut color: Rgba, level: f32) -> Rgba {
    color.alpha *= level.clamp(0.0, 1.0);
    color
}

/// Hover, press, selection and keyboard focus, each fading on its own. `moves` tells whether
/// `bounds` are on their way somewhere.
fn paint_states(
    cx: &mut PaintCx<'_>,
    bounds: Bounds,
    radius: f32,
    selected: bool,
    focused: bool,
    moves: bool,
) {
    let hovered = cx.is_hovered();
    let pressed = cx.is_pressed();
    let hover = cx.animate("hover", level(hovered || focused), &HOVER_FADE);
    let pressing = if pressed { PRESS_DOWN } else { HOVER_FADE };
    let press = cx.animate("press", level(pressed), &pressing);
    let selection = cx.animate("selected", level(selected), &HOVER_FADE);
    let outline = cx.animate("focus", level(focused), &FOCUS_FADE);
    let theme = cx.theme();
    let scene = cx.scene();
    scene.gliding(moves, |scene| {
        if selection > 0.0 {
            scene.quad(Quad::filled(bounds, faded(theme.selected, selection)).rounded(radius));
        }
        highlight(scene, bounds, theme, radius, Levels { hover, press });
        if outline > 0.0 {
            scene.quad(
                Quad::filled(bounds, Rgba::TRANSPARENT)
                    .border(1.0, faded(theme.focus, outline))
                    .rounded(radius),
            );
        }
    });
}

/// Children placed at fixed bounds in the surface, such as Start's search field and columns.
pub(super) struct Place<M> {
    children: Vec<Element<M>>,
    places: Vec<Bounds>,
}

/// `items` at their bounds, painted in order.
pub(super) fn place<M: 'static>(items: Vec<(Element<M>, Bounds)>) -> Element<M> {
    let (children, places) = items.into_iter().unzip();
    Element::new(Place { children, places })
}

impl<M: 'static> Widget<M> for Place<M> {
    fn children(&self) -> &[Element<M>] {
        &self.children
    }

    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.children
    }

    fn measure(&mut self, _cx: &mut LayoutCx<'_>, available: Size) -> Size {
        available
    }

    fn arrange(&mut self, cx: &mut LayoutCx<'_>, _bounds: Bounds) {
        for (child, place) in self.children.iter_mut().zip(&self.places) {
            let _ = child.measure(cx, Size::new(place.width, place.height));
            child.arrange(cx, *place);
        }
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        for child in &self.children {
            child.paint(cx);
        }
    }
}

/// One application in the list: its icon, its name and, after a failed launch, why.
pub(super) struct AppRow {
    pub(super) icon: Arc<Image>,
    pub(super) name: String,
    pub(super) notice: Option<String>,
    pub(super) index: usize,
    pub(super) selection: usize,
    pub(super) selected: bool,
    /// Whether the keyboard is in the list, which outlines the selection.
    pub(super) focused: bool,
}

impl Widget<StartMessage> for AppRow {
    fn measure(&mut self, cx: &mut LayoutCx<'_>, available: Size) -> Size {
        Size::new(available.width, coordinate(cx.theme().app_row_height()))
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        paint_states(
            cx,
            bounds,
            coordinate(CONTROL_RADIUS),
            self.selected,
            self.selected && self.focused,
            false,
        );
        let theme = cx.theme();
        let rtl = theme.is_rtl();
        let icon = coordinate(super::APP_ICON);
        let content = bounds.inset(ROW_INSET, 0.0);
        let icon_x = if rtl {
            content.right() - icon
        } else {
            content.x
        };
        let icon_bounds = Bounds::new(
            icon_x,
            content.y + (content.height - icon) / 2.0,
            icon,
            icon,
        );
        cx.scene().image(icon_bounds, &self.icon, 1.0);
        let text_width = (content.width - icon - ROW_GAP).max(0.0);
        let text_x = if rtl {
            content.x
        } else {
            content.x + icon + ROW_GAP
        };
        let (scene, text) = cx.scene_and_text();
        match &self.notice {
            None => label(
                scene,
                text,
                theme,
                Bounds::new(text_x, content.y, text_width, content.height),
                &self.name,
                TEXT_CONTROL,
                theme.text_primary,
            ),
            Some(notice) => {
                let half = content.height / 2.0;
                label(
                    scene,
                    text,
                    theme,
                    Bounds::new(text_x, content.y + 2.0, text_width, half),
                    &self.name,
                    TEXT_CONTROL,
                    theme.text_primary,
                );
                label(
                    scene,
                    text,
                    theme,
                    Bounds::new(text_x, content.y + half - 2.0, text_width, half),
                    notice,
                    TEXT_CAPTION,
                    theme.text_secondary,
                );
            }
        }
    }

    fn event(&mut self, cx: &mut EventCx<'_, StartMessage>, event: &Event) -> Status {
        match event {
            Event::PointerPressed { .. } => {
                cx.request_paint();
                Status::Handled
            }
            Event::PointerReleased { x, y, button } => {
                cx.request_paint();
                if !cx.bounds().contains(*x, *y) {
                    return Status::Handled;
                }
                match button {
                    PointerButton::Left => cx.emit(StartMessage::LaunchApp {
                        index: self.index,
                        selection: self.selection,
                    }),
                    PointerButton::Right => cx.emit(StartMessage::AppMenu {
                        index: self.index,
                        at: (*x, *y),
                    }),
                    _ => {}
                }
                Status::Handled
            }
            _ => Status::Ignored,
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn retains_focus(&self) -> bool {
        true
    }
}

/// A letter heading in the application list.
pub(super) struct LetterHeading {
    pub(super) letter: String,
}

impl<M> Widget<M> for LetterHeading {
    fn measure(&mut self, cx: &mut LayoutCx<'_>, available: Size) -> Size {
        Size::new(available.width, coordinate(cx.theme().heading_height()))
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds().inset(ROW_INSET, 0.0);
        let theme = cx.theme();
        let (scene, text) = cx.scene_and_text();
        thornyui::controls::heading(scene, text, theme, bounds, &self.letter, TEXT_GROUP);
    }
}

/// What a press on a tile has done so far, kept across rebuilds while it lasts.
#[derive(Default)]
struct TilePress {
    held: bool,
    /// Where the press went down, and where the pointer is now, in window coordinates.
    start: (f32, f32),
    pointer: (f32, f32),
    /// Where in the tile the press went down, so a dragged tile stays under the same spot.
    grab: (f32, f32),
    dragging: bool,
}

/// One pinned application's tile.
pub(super) struct Tile {
    pub(super) id: TileRef,
    pub(super) icon: Arc<Image>,
    pub(super) name: String,
    pub(super) size: TileSize,
    /// A launch error or that the application is gone.
    pub(super) notice: Option<String>,
    pub(super) selected: bool,
    pub(super) focused: bool,
    /// Whether this tile is the one a rearrangement moves.
    pub(super) moving: bool,
}

impl Widget<StartMessage> for Tile {
    fn measure(&mut self, _cx: &mut LayoutCx<'_>, available: Size) -> Size {
        available
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let laid = cx.bounds();
        let press = cx.state::<TilePress>();
        let dragged = press
            .filter(|press| press.held && press.dragging)
            .map(|press| {
                Bounds::new(
                    press.pointer.0 - press.grab.0,
                    press.pointer.1 - press.grab.1,
                    laid.width,
                    laid.height,
                )
            });
        let pressed = cx.is_pressed() && dragged.is_none();
        let pressing = if pressed { PRESS_DOWN } else { PRESS_UP };
        let sink = cx.animate("sink", level(pressed), &pressing);
        let lift = cx.animate("lift", level(dragged.is_some()), &HOVER_FADE);
        let base = dragged.unwrap_or(laid);
        // A press sinks the tile toward its centre; a drag lifts it slightly above the others.
        let scale = 1.0 - TILE_PRESS * sink + 0.04 * lift;
        let settled = |level: f32, on: f32| (level - on).abs() <= f32::EPSILON;
        let moves = dragged.is_some() || !settled(sink, level(pressed)) || !settled(lift, 0.0);
        let card = Bounds::new(
            base.x + base.width * (1.0 - scale) / 2.0,
            base.y + base.height * (1.0 - scale) / 2.0,
            base.width * scale,
            base.height * scale,
        );
        let theme = cx.theme();
        if lift > 0.0 {
            thornyui::controls::drop_shadow(cx.scene(), card, TILE_RADIUS, 12.0 * lift);
        }
        let fill = if self.moving {
            theme.selected
        } else {
            theme.tile_fill
        };
        let tile = Quad::filled(card, fill)
            .border(1.0, theme.control_border)
            .rounded(TILE_RADIUS);
        cx.scene().gliding(moves, |scene| scene.quad(tile));
        let focused = self.selected && self.focused;
        paint_states(cx, card, TILE_RADIUS, false, focused, moves);
        let theme = cx.theme();
        let small = self.size == TileSize::Small || laid.width <= coordinate(TILE_UNIT);
        let icon_size = coordinate(if small {
            super::TILE_ICON_SMALL
        } else {
            super::TILE_ICON_LARGE
        }) * scale;
        let label_room = coordinate(theme.line_height(TEXT_CONTROL) + 4);
        let icon_y = if small {
            card.y + (card.height - icon_size) / 2.0
        } else {
            card.y + (card.height - icon_size - label_room) / 2.0
        };
        let icon_bounds = Bounds::new(
            card.x + (card.width - icon_size) / 2.0,
            icon_y,
            icon_size,
            icon_size,
        );
        cx.scene().image(icon_bounds, &self.icon, 1.0);
        let (scene, text) = cx.scene_and_text();
        if !small {
            let line = coordinate(theme.line_height(TEXT_CONTROL));
            label(
                scene,
                text,
                theme,
                Bounds::new(
                    card.x + 8.0,
                    card.bottom() - line - 6.0,
                    (card.width - 16.0).max(0.0),
                    line,
                ),
                &self.name,
                TEXT_CONTROL,
                theme.text_primary,
            );
        }
        if let Some(notice) = &self.notice {
            let height = coordinate(theme.notice_height()).min(card.height);
            label(
                scene,
                text,
                theme,
                Bounds::new(
                    card.x + 6.0,
                    card.y + 4.0,
                    (card.width - 12.0).max(0.0),
                    height,
                ),
                notice,
                TEXT_CAPTION,
                theme.text_secondary,
            );
        }
    }

    fn event(&mut self, cx: &mut EventCx<'_, StartMessage>, event: &Event) -> Status {
        match event {
            Event::PointerPressed {
                x,
                y,
                button: PointerButton::Left,
                ..
            } => {
                let bounds = cx.bounds();
                *cx.state_mut::<TilePress>() = TilePress {
                    held: true,
                    start: (*x, *y),
                    pointer: (*x, *y),
                    grab: (x - bounds.x, y - bounds.y),
                    dragging: false,
                };
                cx.emit(StartMessage::TilePressed(self.id));
                cx.request_paint();
                Status::Handled
            }
            Event::PointerPressed { .. } => {
                cx.request_paint();
                Status::Handled
            }
            Event::PointerMoved { x, y } if cx.state::<TilePress>().is_some_and(|p| p.held) => {
                let press = cx.state_mut::<TilePress>();
                press.pointer = (*x, *y);
                let travel = (x - press.start.0).hypot(y - press.start.1);
                press.dragging |= travel >= DRAG_THRESHOLD;
                if press.dragging {
                    cx.emit(StartMessage::TileDragged {
                        tile: self.id,
                        at: (*x, *y),
                    });
                }
                cx.request_paint();
                Status::Handled
            }
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Left,
            } => {
                let press = std::mem::take(cx.state_mut::<TilePress>());
                if press.dragging {
                    cx.emit(StartMessage::TileDropped);
                } else if cx.bounds().contains(*x, *y) {
                    cx.emit(StartMessage::LaunchTile(self.id));
                } else {
                    cx.emit(StartMessage::TileReleased);
                }
                cx.request_paint();
                Status::Handled
            }
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Right,
            } => {
                if cx.bounds().contains(*x, *y) {
                    cx.emit(StartMessage::TileMenu {
                        tile: self.id,
                        at: (*x, *y),
                    });
                }
                cx.request_paint();
                Status::Handled
            }
            Event::PointerCancelled => {
                let press = std::mem::take(cx.state_mut::<TilePress>());
                if press.dragging {
                    cx.emit(StartMessage::TileDropped);
                }
                cx.request_paint();
                Status::Handled
            }
            _ => Status::Ignored,
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn retains_focus(&self) -> bool {
        true
    }
}

/// A group's title, which a secondary click renames.
pub(super) struct GroupTitle {
    pub(super) group: usize,
    pub(super) name: String,
}

impl Widget<StartMessage> for GroupTitle {
    fn measure(&mut self, _cx: &mut LayoutCx<'_>, available: Size) -> Size {
        available
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        paint_states(cx, bounds, coordinate(CONTROL_RADIUS), false, false, false);
        let theme = cx.theme();
        let (scene, text) = cx.scene_and_text();
        thornyui::controls::heading(
            scene,
            text,
            theme,
            bounds.inset(6.0, 0.0),
            &self.name,
            TEXT_GROUP,
        );
    }

    fn event(&mut self, cx: &mut EventCx<'_, StartMessage>, event: &Event) -> Status {
        match event {
            Event::PointerPressed { .. } => Status::Handled,
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Right | PointerButton::Left,
            } if cx.bounds().contains(*x, *y) => {
                cx.emit(StartMessage::RenameGroup(self.group));
                Status::Handled
            }
            _ => Status::Ignored,
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn retains_focus(&self) -> bool {
        true
    }
}

/// What one child of a [`TileBoard`] is.
#[derive(Clone, Copy, Debug)]
pub(super) enum Slot {
    /// The title of a group.
    Title(usize),
    /// A tile.
    Tile(TileRef),
}

/// The tile groups, one under another: each a title over its tiles, flowed into the columns
/// that fit, mirrored in a right-to-left language.
pub(super) struct TileBoard {
    children: Vec<Element<StartMessage>>,
    slots: Vec<Slot>,
    groups: Vec<TileGroup>,
    title_height: u32,
    /// The tile a rearrangement moves, painted over the others.
    moving: Option<TileRef>,
}

/// A board of `children`, which `slots` describe, laying out `groups`.
pub(super) fn tile_board(
    children: Vec<(Slot, Element<StartMessage>)>,
    groups: Vec<TileGroup>,
    title_height: u32,
    moving: Option<TileRef>,
) -> Element<StartMessage> {
    let (slots, children) = children.into_iter().unzip();
    Element::new(TileBoard {
        children,
        slots,
        groups,
        title_height,
        moving,
    })
}

/// The tile columns that fit a board `width` logical pixels wide.
pub(super) fn board_columns(width: f32) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "board widths are small positive lengths"
    )]
    layout::tile_columns(width.max(0.0) as u32)
}

impl Widget<StartMessage> for TileBoard {
    fn children(&self) -> &[Element<StartMessage>] {
        &self.children
    }

    fn children_mut(&mut self) -> &mut [Element<StartMessage>] {
        &mut self.children
    }

    fn measure(&mut self, _cx: &mut LayoutCx<'_>, available: Size) -> Size {
        let width = if available.width.is_finite() {
            available.width
        } else {
            coordinate(TILE_UNIT * 4 + TILE_GAP * 3)
        };
        let layouts = tile_group_layouts(&self.groups, board_columns(width), self.title_height);
        Size::new(width, coordinate(total_height(&layouts)))
    }

    fn arrange(&mut self, cx: &mut LayoutCx<'_>, bounds: Bounds) {
        let layouts =
            tile_group_layouts(&self.groups, board_columns(bounds.width), self.title_height);
        let rtl = cx.theme().is_rtl();
        for (child, slot) in self.children.iter_mut().zip(&self.slots) {
            let local = match *slot {
                Slot::Title(group) => layouts.get(group).map(|group| {
                    Bounds::new(
                        0.0,
                        coordinate(group.title_y),
                        bounds.width,
                        coordinate(self.title_height),
                    )
                }),
                Slot::Tile(tile) => layouts.get(tile.group).and_then(|group| {
                    let rect = group.placements.get(tile.tile)?.rect();
                    Some(Bounds::new(
                        coordinate(rect.x),
                        coordinate(rect.y + group.content_y),
                        coordinate(rect.width),
                        coordinate(rect.height),
                    ))
                }),
            };
            let Some(local) = local else {
                continue;
            };
            let x = if rtl {
                bounds.width - local.x - local.width
            } else {
                local.x
            };
            let place = Bounds::new(bounds.x + x, bounds.y + local.y, local.width, local.height);
            let _ = child.measure(cx, Size::new(place.width, place.height));
            child.arrange(cx, place);
        }
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        // The dragged tile goes last, so it passes over the others.
        let mut last = None;
        for (child, slot) in self.children.iter().zip(&self.slots) {
            if matches!(slot, Slot::Tile(tile) if Some(*tile) == self.moving) {
                last = Some(child);
                continue;
            }
            child.paint(cx);
        }
        if let Some(child) = last {
            child.paint(cx);
        }
    }
}
