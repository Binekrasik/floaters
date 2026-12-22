//! A `thornyui-widgets` [`Ui`] inside a shell surface.
//!
//! The shell owns the surface, its frames and its input; a [`WidgetHost`] turns that input into
//! widget [`Input`], lays the view out at the surface's size and paints it into the surface's
//! scene. Each frame the owner rebuilds the view from its own state with [`WidgetHost::view`],
//! and the [`Ui`] keeps hover, focus, scroll positions, carets and running animations across the
//! rebuilds.
use crate::runtime::input::{KeyEvent, Modifiers, PointerEvent};
use std::time::Instant;
use thornyui::{Bounds, Scene, TextSystem, Theme};
use thornyui_widgets::{Element, Input, Size, Ui, Unhandled, WindowKind, WindowState};

/// What one painted frame of a [`WidgetHost`] still needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Frame {
    /// Whether a widget is moving and wants the next frame.
    pub(crate) animating: bool,
    /// When a widget next needs a frame although nothing moves, such as for a caret's blink.
    pub(crate) repaint_at: Option<Instant>,
}

/// One surface's widget tree and the state its widgets keep between frames.
pub(crate) struct WidgetHost<M> {
    ui: Ui<M>,
    modifiers: Modifiers,
}

impl<M: 'static> WidgetHost<M> {
    /// An empty host for a keyboard-focused popup surface drawn with `theme`.
    pub(crate) fn new(theme: Theme, reduce_motion: bool) -> Self {
        let mut ui = Ui::new(theme);
        ui.set_reduce_motion(reduce_motion);
        let mut window = WindowState::default();
        window.kind = WindowKind::Layer;
        window.focused = true;
        window.transparent = true;
        ui.set_window_state(window);
        Self {
            ui,
            modifiers: Modifiers::default(),
        }
    }

    /// Replaces the view with `root`, laid out at `size` logical pixels and `scale`.
    pub(crate) fn view(
        &mut self,
        root: Element<M>,
        theme: &Theme,
        size: (u32, u32),
        scale: f32,
        reduce_motion: bool,
    ) {
        self.ui.set_theme(theme.clone());
        self.ui.set_reduce_motion(reduce_motion);
        #[expect(clippy::cast_precision_loss, reason = "surface sizes are small")]
        self.ui
            .resize(Size::new(size.0 as f32, size.1 as f32), scale);
        self.ui.set_root(root);
    }

    /// Routes a pointer event at surface-local coordinates to the widgets.
    pub(crate) fn pointer(&mut self, event: PointerEvent, text: &mut TextSystem) {
        let now = Instant::now();
        let mut send = |ui: &mut Ui<M>, input: Input| {
            ui.input_at(input, now, text);
        };
        match event {
            PointerEvent::Enter { x, y } | PointerEvent::Motion { x, y } => {
                send(&mut self.ui, Input::PointerMoved { x, y });
            }
            PointerEvent::Leave => send(&mut self.ui, Input::PointerLeft),
            PointerEvent::Press { button, x, y } | PointerEvent::Release { button, x, y } => {
                let pressed = matches!(event, PointerEvent::Press { .. });
                send(&mut self.ui, Input::PointerMoved { x, y });
                send(
                    &mut self.ui,
                    Input::PointerButton {
                        button: button.widget(),
                        pressed,
                    },
                );
            }
            PointerEvent::Scroll(scroll) => {
                send(
                    &mut self.ui,
                    Input::PointerMoved {
                        x: scroll.x,
                        y: scroll.y,
                    },
                );
                send(&mut self.ui, scroll.widget());
            }
        }
    }

    /// Routes a key press to the focused widget, returning it when no widget took it.
    pub(crate) fn key(&mut self, event: &KeyEvent, text: &mut TextSystem) -> Option<Unhandled> {
        if event.modifiers != self.modifiers {
            self.modifiers = event.modifiers;
            self.ui
                .input(Input::Modifiers(event.modifiers.widget()), text);
        }
        self.ui.input(Input::Key(event.widget.clone()), text)
    }

    /// Gives keyboard focus to the element named `name`.
    pub(crate) fn focus_named(&mut self, name: &str, text: &mut TextSystem) -> bool {
        self.ui.focus_named(name, text)
    }

    /// Whether a widget has the keyboard.
    pub(crate) fn has_focus(&self) -> bool {
        self.ui.focus().is_some()
    }

    /// Scrolls the element named `name` into view inside its scroll views.
    pub(crate) fn reveal_named(&mut self, name: &str, text: &mut TextSystem) -> bool {
        self.ui.reveal_named(name, text)
    }

    /// The messages the widgets sent since the last call.
    pub(crate) fn take_messages(&mut self) -> Vec<M> {
        self.ui.take_messages()
    }

    /// Whether input changed something the next frame shows.
    pub(crate) fn needs_paint(&self) -> bool {
        self.ui.needs_paint() || self.ui.is_animating()
    }

    /// Where the element named `name` sits, surface-local, as last laid out.
    pub(crate) fn bounds_of(&self, name: &str) -> Option<Bounds> {
        self.ui.find_named(name).map(|(_, bounds)| bounds)
    }

    /// The part of the element named `name` that shows inside its scroll views.
    pub(crate) fn visible_bounds_of(&self, name: &str) -> Option<Bounds> {
        self.ui.visible_bounds(name)
    }

    /// Advances the widgets' animations and timers to now and paints the view into `scene`.
    pub(crate) fn paint(&mut self, scene: &mut Scene, text: &mut TextSystem) -> Frame {
        let now = Instant::now();
        self.ui.tick_wake_at(now);
        if self.ui.is_animating() {
            self.ui.animate_at(now, text);
        }
        self.ui.paint(scene, text);
        Frame {
            animating: self.ui.is_animating(),
            repaint_at: self.ui.next_wake_at(now),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::input::Modifiers;
    use thornyui::{Theme, ThemeOptions};
    use thornyui_widgets::{Key, KeyEvent as WidgetKey, WidgetExt, widgets::text_input};

    fn key(character: &str) -> KeyEvent {
        KeyEvent {
            key: "",
            text: Some(character.to_owned()),
            modifiers: Modifiers::default(),
            widget: WidgetKey::press(Key::Character(character.to_owned()), Some(character)),
        }
    }

    #[test]
    fn a_controlled_field_keeps_every_key_typed_between_frames() {
        let theme = Theme::new(ThemeOptions::default());
        let mut text = TextSystem::bundled_only();
        let mut host = WidgetHost::<String>::new(theme.clone(), true);
        let mut value = String::new();
        let view = |value: &str| {
            text_input("Search", value.to_owned())
                .on_input(|text| text)
                .name("field")
        };
        host.view(view(&value), &theme, (300, 60), 1.0, true);
        assert!(host.focus_named("field", &mut text));
        for character in ["f", "l", "s", "m"] {
            host.key(&key(character), &mut text);
            for message in host.take_messages() {
                value = message;
            }
            host.view(view(&value), &theme, (300, 60), 1.0, true);
        }
        assert_eq!(value, "flsm");
    }
}
