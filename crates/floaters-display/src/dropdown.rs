//! A dropdown: a button showing the chosen value, and a list of the choices that opens over the
//! window in a [`Layer`] anchored below it.
//!
//! The application owns whether the list is open, as with any layer: the button's message opens
//! it, the list's message picks a choice, and the layer's dismissal (Escape, or a click outside)
//! closes it. [`list_layer`] builds that layer. The list draws with [`thornyui::menu`]: the same
//! panel, rows and gliding highlight as the shell's context menus, with a tick on the current
//! choice. Up and Down, Home and End move the highlight; Enter or Space picks the highlighted
//! row. A long list scrolls by whole rows with the wheel.
//!
//! [`thornyui::menu`]: thornyui_app::thornyui::menu
use std::{cell::RefCell, rc::Rc, time::Instant};
use thornyui_app::{
    Event, EventCx, Key, LayoutCx, PaintCx, PointerButton, ScrollEvent, Size, Status, Widget,
    WidgetExt,
    thornyui::{
        Bounds, Glyph, Glyphs, TextSystem, Theme,
        anim::{Curve, Easing, Transition},
        controls::{Levels, Tone, button_surface, glyph, label},
        geometry::coordinate,
        menu::{self, Frame, Item, Kind, Layout, Leading, Motion},
        text::single_line,
        theme::{CONTROL_RADIUS, TEXT_CONTROL},
    },
    widgets::{Layer, Placement, Side},
};

/// Space between the button's edges and its text.
const INSET: f32 = 12.0;
/// The chevron's side.
const CHEVRON: u32 = 16;
/// The tallest a list gets before it scrolls.
const MAX_LIST_HEIGHT: u32 = 320;
/// Space between the button and its list.
const GAP: f32 = 4.0;
/// How the button's hover fades.
const HOVER: Transition = Transition::timed(
    std::time::Duration::from_millis(150),
    Easing::Out(Curve::Expo),
);

/// The button half of a dropdown.
pub struct Dropdown<M> {
    value: String,
    width: f32,
    on_open: Option<M>,
}

/// A disabled dropdown button `width` logical pixels wide showing `value`; give it a message
/// with [`Dropdown::on_open`].
pub fn dropdown<M>(value: impl Into<String>, width: f32) -> Dropdown<M> {
    Dropdown {
        value: single_line(&value.into()),
        width,
        on_open: None,
    }
}

impl<M> Dropdown<M> {
    /// The message that opens the list, which enables the button.
    #[must_use]
    pub fn on_open(mut self, message: M) -> Self {
        self.on_open = Some(message);
        self
    }
}

impl<M: Clone + 'static> Widget<M> for Dropdown<M> {
    fn measure(&mut self, cx: &mut LayoutCx<'_>, available: Size) -> Size {
        Size::new(
            self.width.min(available.width),
            coordinate(cx.theme().control_height()),
        )
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        let theme = cx.theme();
        let enabled = self.on_open.is_some();
        let state = cx.control_state();
        let levels = Levels {
            hover: cx.animate(
                "hover",
                f32::from(u8::from(state.hovered || state.focused)),
                &HOVER,
            ),
            press: cx.animate("press", f32::from(u8::from(state.selected)), &HOVER),
        };
        let radius = coordinate(CONTROL_RADIUS);
        button_surface(
            cx.scene(),
            bounds,
            theme,
            Tone::Neutral,
            radius,
            levels,
            enabled,
        );
        let color = if enabled {
            theme.text_primary
        } else {
            theme.text_disabled
        };
        let chevron = coordinate(CHEVRON);
        let text_bounds = Bounds::new(
            bounds.x + INSET,
            bounds.y,
            (bounds.width - INSET * 2.0 - chevron - 8.0).max(0.0),
            bounds.height,
        );
        let (scene, text) = cx.scene_and_text();
        label(
            scene,
            text,
            theme,
            text_bounds,
            &self.value,
            TEXT_CONTROL,
            color,
        );
        let chevron_bounds = Bounds::new(
            bounds.right() - INSET - chevron,
            bounds.y,
            chevron,
            bounds.height,
        );
        let (scene, glyphs) = cx.scene_and_glyphs();
        glyph(
            scene,
            glyphs,
            Glyph::ChevronDown,
            chevron_bounds,
            CHEVRON,
            color,
        );
    }

    fn event(&mut self, cx: &mut EventCx<'_, M>, event: &Event) -> Status {
        let Some(on_open) = self.on_open.clone() else {
            return Status::Ignored;
        };
        match event {
            Event::PointerPressed {
                button: PointerButton::Left,
                ..
            } => {
                cx.request_paint();
                Status::Handled
            }
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Left,
            } => {
                if cx.bounds().contains(*x, *y) {
                    cx.emit(on_open);
                }
                cx.request_paint();
                Status::Handled
            }
            Event::Key(key)
                if key.pressed
                    && !key.repeat
                    && matches!(
                        key.key,
                        Key::Enter | Key::Space | Key::ArrowDown | Key::ArrowUp
                    ) =>
            {
                cx.emit(on_open);
                Status::Handled
            }
            _ => Status::Ignored,
        }
    }

    fn interactive(&self) -> bool {
        self.on_open.is_some()
    }

    fn focusable(&self) -> bool {
        self.on_open.is_some()
    }

    fn kind(&self) -> &'static str {
        "dropdown"
    }
}

/// The list half of a dropdown.
pub struct DropdownList<M> {
    choices: Vec<String>,
    current: Option<usize>,
    min_width: f32,
    on_pick: Rc<dyn Fn(usize) -> M>,
    /// The panel width the last measure chose.
    width: u32,
    /// Masks for the tick. `paint` takes `&self` and the paint context lends the scene, text
    /// and glyph caches only in pairs, while `menu::paint` needs all three; this cache lives
    /// as long as the list is built, and holds one mask.
    glyphs: RefCell<Glyphs>,
}

/// What a list keeps across rebuilds while it's open.
#[derive(Default)]
struct ListState {
    motion: Option<Motion>,
    /// The highlighted row.
    target: Option<usize>,
    /// Whether the keyboard moved the highlight last.
    keyboard: bool,
    scroll: usize,
    pressed: bool,
}

impl<M> DropdownList<M> {
    fn items(&self) -> Vec<Item<'_>> {
        self.choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let item = Item::action(choice);
                if Some(index) == self.current {
                    item.leading(Leading::Icon(Glyph::Check.icon()))
                } else {
                    item
                }
            })
            .collect()
    }

    fn layout(&self, theme: &Theme, scroll: usize) -> Layout {
        Layout::new(
            theme,
            std::iter::repeat_n(Kind::Action, self.choices.len()),
            self.width,
            MAX_LIST_HEIGHT,
            scroll,
        )
    }

    fn natural_width(&self, theme: &Theme, text: &mut TextSystem) -> u32 {
        let fitted = menu::width(theme, text, &self.items());
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a positive width far below u32::MAX"
        )]
        let minimum = self.min_width.max(0.0).ceil() as u32;
        fitted.max(minimum)
    }

    /// Moves the highlight to `target`, scrolling it into view.
    fn track(&self, state: &mut ListState, theme: &Theme, target: Option<usize>, now: Instant) {
        let mut layout = self.layout(theme, state.scroll);
        if let Some(index) = target {
            state.scroll = layout.revealing(index);
            layout = self.layout(theme, state.scroll);
        }
        state.target = target;
        if let Some(motion) = &mut state.motion {
            motion.track(&layout, target, false, false, now);
        }
    }
}

impl<M: 'static> Widget<M> for DropdownList<M> {
    fn measure(&mut self, cx: &mut LayoutCx<'_>, _available: Size) -> Size {
        let theme = cx.theme();
        self.width = self.natural_width(theme, cx.text());
        let (now, reduced) = (cx.now(), cx.reduce_motion());
        let first = cx.state::<ListState>().is_none_or(|s| s.motion.is_none());
        if first {
            let current = self.current;
            let state = cx.state_mut::<ListState>();
            state.motion = Some(Motion::new(now, reduced));
            let mut taken = std::mem::take(state);
            self.track(&mut taken, theme, current, now);
            *cx.state_mut::<ListState>() = taken;
            cx.request_animation_frame();
        }
        let scroll = cx.state::<ListState>().map_or(0, |s| s.scroll);
        let (width, height) = self.layout(theme, scroll).size();
        Size::new(coordinate(width), coordinate(height))
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        let theme = cx.theme();
        let now = cx.now();
        let Some(state) = cx.state::<ListState>() else {
            return;
        };
        let Some(motion) = &state.motion else {
            return;
        };
        let layout = self.layout(theme, state.scroll);
        let mut moving = motion.clone();
        if moving.settle(now) {
            cx.request_frame();
        }
        let items = self.items();
        let frame = Frame {
            origin: (bounds.x, bounds.y),
            layout: &layout,
            motion,
            keyboard: state.keyboard,
            now,
        };
        menu::surface(cx.scene(), theme, bounds);
        let mut glyphs = self.glyphs.borrow_mut();
        let (scene, text) = cx.scene_and_text();
        menu::paint(scene, text, &mut glyphs, theme, &items, frame);
    }

    fn event(&mut self, cx: &mut EventCx<'_, M>, event: &Event) -> Status {
        let theme = cx.theme();
        let now = cx.now();
        let origin = cx.bounds();
        let mut state = std::mem::take(cx.state_mut::<ListState>());
        let layout = self.layout(theme, state.scroll);
        let row_at = |x: f32, y: f32| layout.row_at(x - origin.x, y - origin.y);
        let status = match event {
            Event::PointerMoved { x, y } => {
                let row = row_at(*x, *y);
                if row != state.target || state.keyboard {
                    state.keyboard = false;
                    self.track(&mut state, theme, row, now);
                }
                Status::Handled
            }
            Event::PointerPressed {
                x,
                y,
                button: PointerButton::Left,
                ..
            } => {
                state.pressed = row_at(*x, *y).is_some();
                if let Some(motion) = &mut state.motion {
                    motion.set_pressed(state.pressed, now);
                }
                Status::Handled
            }
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Left,
            } => {
                if let Some(motion) = &mut state.motion {
                    motion.set_pressed(false, now);
                }
                if std::mem::take(&mut state.pressed)
                    && let Some(row) = row_at(*x, *y)
                {
                    cx.emit((self.on_pick)(row));
                }
                Status::Handled
            }
            Event::PointerLeft | Event::PointerCancelled => {
                state.pressed = false;
                if !state.keyboard {
                    self.track(&mut state, theme, None, now);
                }
                Status::Handled
            }
            Event::Scroll(ScrollEvent { delta_y, .. }) if *delta_y != 0.0 => {
                let step = if *delta_y > 0.0 { 1 } else { -1 };
                state.scroll = state
                    .scroll
                    .saturating_add_signed(step)
                    .min(layout.max_scroll());
                let target = state.target;
                self.track(&mut state, theme, target, now);
                cx.request_arrange();
                Status::Handled
            }
            Event::Key(key) if key.pressed => {
                let target = match key.key {
                    Key::ArrowDown => layout.step(state.target, 1),
                    Key::ArrowUp => layout.step(state.target, -1),
                    Key::Home => layout.edge(false),
                    Key::End => layout.edge(true),
                    Key::Enter | Key::Space => {
                        if let Some(row) = state.target {
                            cx.emit((self.on_pick)(row));
                        }
                        *cx.state_mut::<ListState>() = state;
                        return Status::Handled;
                    }
                    _ => {
                        *cx.state_mut::<ListState>() = state;
                        return Status::Ignored;
                    }
                };
                state.keyboard = true;
                self.track(&mut state, theme, target, now);
                Status::Handled
            }
            _ => Status::Ignored,
        };
        *cx.state_mut::<ListState>() = state;
        if status == Status::Handled {
            cx.request_paint();
            cx.request_animation_frame();
        }
        status
    }

    fn interactive(&self) -> bool {
        true
    }

    fn focusable(&self) -> bool {
        true
    }

    fn kind(&self) -> &'static str {
        "dropdown-list"
    }
}

/// The open list of the dropdown named `anchor`: `choices` with `current` ticked, at least
/// `min_width` wide, sending `on_pick` with the picked index and `on_dismiss` when the user
/// closes it without picking.
pub fn list_layer<M: Clone + 'static>(
    anchor: &str,
    choices: &[String],
    current: Option<usize>,
    min_width: f32,
    on_pick: impl Fn(usize) -> M + 'static,
    on_dismiss: M,
) -> Layer<M> {
    let list = DropdownList {
        choices: choices.iter().map(|c| single_line(c)).collect(),
        current,
        min_width,
        on_pick: Rc::new(on_pick),
        width: 0,
        glyphs: RefCell::new(Glyphs::new()),
    };
    Layer::new(
        list.name(format!("{anchor}-list")),
        Placement::Anchored {
            to: anchor.to_owned(),
            side: Side::Below,
            gap: GAP,
        },
    )
    .modal()
    .scrim(false)
    .on_dismiss(on_dismiss)
}
