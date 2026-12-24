//! Input for the dialogs the compositor draws itself: the prompts and the display confirmation
//! card.
use crate::{
    overlays::{confirm, dialog::local, prompt::Choice},
    state::State,
};
use floaters_core::Rect;
use floaters_ui::keys;
use smithay::{
    backend::input::{ButtonState, TouchSlot},
    input::keyboard::{Keysym, ModifiersState},
    utils::{Logical, Point},
};
use std::time::Instant;
use thornyui_widgets::{
    Input, Key, KeyEvent, Modifiers, PointerButton, ScrollSource, ScrollUnit, Unhandled,
};

/// The evdev code of the primary button.
const BTN_LEFT: u32 = 0x110;
/// Logical pixels that a wheel notch scrolls, as libinput reports them.
const NOTCH: f64 = 15.0;

/// The dialog that input goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Front {
    Prompt,
    Card,
}

/// A press of the key that types `symbol`, for [`State::dialog_key`].
pub(super) fn key_press(symbol: Keysym, modifiers: &ModifiersState) -> KeyEvent {
    KeyEvent {
        modifiers: Modifiers {
            shift: modifiers.shift,
            control: modifiers.ctrl,
            alt: modifiers.alt,
            logo: modifiers.logo,
        },
        ..KeyEvent::press(keys::key(symbol), None)
    }
}

impl State {
    /// The dialog on top, unless something that covers it takes the input.
    fn front_dialog(&self) -> Option<Front> {
        if self.is_locked() || self.secure.is_active() || self.screenshot.is_some() {
            return None;
        }
        // Prompts about leaving the session show above the card, and others below it.
        if self.session_prompt_open() {
            Some(Front::Prompt)
        } else if self.confirm.is_some() {
            Some(Front::Card)
        } else {
            self.recovery_prompt.as_ref().map(|_| Front::Prompt)
        }
    }

    /// Where the dialog in `front` has its card, as seen from `position`.
    fn dialog_rect(&mut self, front: Front, position: Point<f64, Logical>) -> Option<Rect> {
        match front {
            Front::Prompt => self.recovery_prompt.as_ref().map(|prompt| prompt.rect),
            Front::Card => {
                // Every output shows the card.
                let (_, area) = self.output_at(position)?;
                self.confirm.as_mut()?.on(area).map(|(_, rect)| rect)
            }
        }
    }

    /// Passes `input` to the dialog in `front` and does what the user chose with it.
    fn dialog_input(&mut self, front: Front, input: Input) {
        let stale = match front {
            Front::Prompt => {
                let Some(prompt) = &mut self.recovery_prompt else {
                    return;
                };
                let kind = prompt.kind;
                let (chosen, unhandled) = prompt.dialog.input(input);
                let stale = prompt.dialog.is_stale();
                let choice =
                    chosen
                        .into_iter()
                        .next()
                        .or_else(|| match unhandled_key(unhandled)? {
                            Key::Escape => Some(Choice::Dismiss),
                            Key::Enter => kind.default_choice(),
                            _ => None,
                        });
                if let Some(choice) = choice {
                    self.answer_prompt(choice);
                }
                stale
            }
            Front::Card => {
                let Some(card) = &mut self.confirm else {
                    return;
                };
                let (chosen, unhandled) = card.dialog().input(input);
                let stale = card.dialog().is_stale();
                let choice =
                    chosen
                        .into_iter()
                        .next()
                        .or_else(|| match unhandled_key(unhandled)? {
                            Key::Escape => Some(confirm::Choice::Revert),
                            Key::Enter => Some(confirm::Choice::Keep),
                            _ => None,
                        });
                if let Some(choice) = choice {
                    self.confirm_choice(choice);
                }
                stale
            }
        };
        if stale {
            self.request_redraw();
            self.run_animations(Instant::now());
        }
    }

    /// Passes a key press to the dialog on top.
    pub(super) fn dialog_key(&mut self, key: KeyEvent) {
        if let Some(front) = self.front_dialog() {
            self.dialog_input(front, Input::Key(key));
        }
    }

    /// Tells the dialog on top where the pointer is.
    pub(crate) fn dialog_motion(&mut self) {
        let position = self.pointer_location;
        let Some(front) = self.front_dialog() else {
            return;
        };
        if let Some(rect) = self.dialog_rect(front, position) {
            let (x, y) = local(rect, position);
            self.dialog_input(front, Input::PointerMoved { x, y });
        }
    }

    /// Handles a pointer button while a dialog shows. Returns whether the dialog took it.
    pub(super) fn dialog_button(&mut self, button: u32, state: ButtonState) -> bool {
        let Some(front) = self.front_dialog() else {
            return false;
        };
        if button == BTN_LEFT {
            // The dialog may have appeared or moved under a resting pointer.
            self.dialog_motion();
            self.dialog_input(
                front,
                Input::PointerButton {
                    button: PointerButton::Left,
                    pressed: state == ButtonState::Pressed,
                },
            );
        }
        true
    }

    /// Scrolls the dialog on top by logical pixels. Returns whether there is one.
    pub(crate) fn dialog_scroll(&mut self, x: f64, y: f64) -> bool {
        let Some(front) = self.front_dialog() else {
            return false;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "scroll steps are small numbers of notches"
        )]
        let notches = |pixels: f64| (pixels / NOTCH) as f32;
        self.dialog_input(
            front,
            Input::Scroll {
                delta_x: notches(x),
                delta_y: notches(y),
                unit: ScrollUnit::Lines,
                source: ScrollSource::Wheel,
                stop_x: false,
                stop_y: false,
                time_ms: self.clock.now().as_millis(),
            },
        );
        true
    }

    /// Handles a finger that went down while a dialog shows. Returns whether the dialog took it.
    pub(super) fn dialog_touch_down(
        &mut self,
        slot: TouchSlot,
        position: Point<f64, Logical>,
        time_ms: u32,
    ) -> bool {
        self.dialog_touch(position, |x, y| Input::TouchDown {
            id: slot.into(),
            x,
            y,
            time_ms,
        })
    }

    pub(super) fn dialog_touch_motion(
        &mut self,
        slot: TouchSlot,
        position: Point<f64, Logical>,
        time_ms: u32,
    ) {
        self.dialog_touch(position, |x, y| Input::TouchMotion {
            id: slot.into(),
            x,
            y,
            time_ms,
        });
    }

    fn dialog_touch(
        &mut self,
        position: Point<f64, Logical>,
        input: impl FnOnce(f32, f32) -> Input,
    ) -> bool {
        let Some(front) = self.front_dialog() else {
            return false;
        };
        if let Some(rect) = self.dialog_rect(front, position) {
            let (x, y) = local(rect, position);
            self.dialog_input(front, input(x, y));
        }
        true
    }

    pub(super) fn dialog_touch_up(&mut self, slot: TouchSlot, time_ms: u32) {
        if let Some(front) = self.front_dialog() {
            self.dialog_input(
                front,
                Input::TouchUp {
                    id: slot.into(),
                    time_ms,
                },
            );
        }
    }

    pub(super) fn dialog_touch_cancel(&mut self) {
        if let Some(front) = self.front_dialog() {
            self.dialog_input(front, Input::TouchCancel);
        }
    }

    /// Advances the dialogs' animations to `now`. Returns whether any still runs.
    pub(crate) fn tick_dialogs(&mut self, now: Instant) -> bool {
        let prompt = self
            .recovery_prompt
            .as_mut()
            .is_some_and(|prompt| prompt.dialog.tick(now));
        let card = self
            .confirm
            .as_mut()
            .is_some_and(|card| card.dialog().tick(now));
        prompt || card
    }
}

/// The key press that no widget took.
fn unhandled_key(unhandled: Option<Unhandled>) -> Option<Key> {
    match unhandled {
        Some(Unhandled::Key(event)) if event.pressed => Some(event.key),
        _ => None,
    }
}
