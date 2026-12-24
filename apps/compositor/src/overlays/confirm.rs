//! The compositor-drawn card that asks whether to keep new display settings.
//!
//! While the configuration coordinator runs a display trial, every enabled output shows this
//! card centred above everything else, including fullscreen windows and shell layers. It is
//! modal: pointer buttons and keys go to the card, except the reserved recovery and VT controls.
//! "Keep changes" or Enter confirms; "Revert", Escape or Ctrl+Alt+Shift+Backspace reverts. Confirmation
//! only counts once the card has been presented on every enabled output.
use crate::state::State;
use floaters_core::{OutputId, Rect};
use smithay::{
    backend::{
        allocator::Fourcc,
        input::ButtonState,
        renderer::element::{
            Kind,
            texture::{TextureBuffer, TextureRenderElement},
        },
    },
    utils::Transform,
};
use std::{collections::BTreeMap, time::Instant};

/// Card size in logical pixels.
pub(crate) const WIDTH: u32 = 480;
pub(crate) const HEIGHT: u32 = 152;
const REVERT: (f64, f64) = (232.0, 344.0);
const KEEP: (f64, f64) = (352.0, 468.0);
const BUTTON_ROWS: (f64, f64) = (100.0, 140.0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    Revert,
    Keep,
}

pub(crate) struct Card {
    trial: String,
    seconds: u64,
    texture: Option<TextureBuffer<floaters_vulkan::VulkanTexture>>,
    pressed: Option<Choice>,
    /// Card frames presented per output since the card appeared, from the backends' counters.
    baseline: BTreeMap<OutputId, u64>,
    last_seen: BTreeMap<OutputId, u64>,
}

impl Card {
    /// The card's rectangle on an output, centred.
    pub(crate) fn rect(area: Rect) -> Option<Rect> {
        let width = area.width().min(WIDTH);
        let height = area.height().min(HEIGHT);
        Rect::new(
            area.x()
                .saturating_add(i32::try_from((area.width() - width) / 2).ok()?),
            area.y()
                .saturating_add(i32::try_from((area.height() - height) / 2).ok()?),
            width,
            height,
        )
        .ok()
    }

    fn choice(rect: Rect, x: f64, y: f64) -> Option<Choice> {
        if !rect.contains(x, y) {
            return None;
        }
        let x = (x - f64::from(rect.x())) * f64::from(WIDTH) / f64::from(rect.width());
        let y = (y - f64::from(rect.y())) * f64::from(HEIGHT) / f64::from(rect.height());
        if !(BUTTON_ROWS.0..BUTTON_ROWS.1).contains(&y) {
            return None;
        }
        if (REVERT.0..REVERT.1).contains(&x) {
            Some(Choice::Revert)
        } else if (KEEP.0..KEEP.1).contains(&x) {
            Some(Choice::Keep)
        } else {
            None
        }
    }

    /// The card's element for an output whose logical area is `area`.
    pub(crate) fn element(
        &mut self,
        renderer: &mut floaters_vulkan::VulkanRenderer,
        font: Option<&ab_glyph::FontArc>,
        area: Rect,
        origin: (i32, i32),
    ) -> Option<crate::scene::SceneElement> {
        if self.texture.is_none() {
            let pixels = crate::overlays::text::confirm_pixels(font, self.seconds);
            match TextureBuffer::from_memory(
                renderer,
                &pixels,
                Fourcc::Argb8888,
                (i32::try_from(WIDTH).ok()?, i32::try_from(HEIGHT).ok()?),
                false,
                1,
                Transform::Normal,
                None,
            ) {
                Ok(texture) => self.texture = Some(texture),
                Err(error) => tracing::warn!(?error, "upload display confirmation card"),
            }
        }
        let rect = Self::rect(area)?;
        self.texture.as_ref().map(|texture| {
            TextureRenderElement::from_texture_buffer(
                (
                    f64::from(rect.x()) - f64::from(origin.0),
                    f64::from(rect.y()) - f64::from(origin.1),
                ),
                texture,
                None,
                None,
                Some(
                    (
                        i32::try_from(rect.width()).unwrap_or(i32::MAX),
                        i32::try_from(rect.height()).unwrap_or(i32::MAX),
                    )
                        .into(),
                ),
                Kind::Unspecified,
            )
            .into()
        })
    }
}

impl State {
    /// Shows, updates or removes the card to match the coordinator's trial, and reports card
    /// presentation back to it.
    pub(crate) fn sync_confirm_card(&mut self, now: Instant) {
        let view = self.config.as_ref().and_then(|config| config.trial(now));
        let Some(view) = view else {
            if self.confirm.take().is_some() {
                self.request_redraw();
                self.motion(self.pointer_location, self.clock.now().as_millis());
            }
            return;
        };
        let seconds = view
            .remaining
            .map_or(crate::config::TRIAL_SECONDS, |remaining| {
                remaining
                    .as_secs()
                    .saturating_add(u64::from(remaining.subsec_nanos() > 0))
            });
        let frames = self.card_frames();
        if self
            .confirm
            .as_ref()
            .is_none_or(|card| card.trial != view.id)
        {
            self.finish_switcher(false);
            self.dismiss_overview();
            self.cancel_pointer_input();
            self.confirm = Some(Card {
                trial: view.id,
                seconds,
                texture: None,
                pressed: None,
                baseline: frames.iter().copied().collect(),
                last_seen: BTreeMap::new(),
            });
            self.request_redraw();
            return;
        }
        let Some(card) = &mut self.confirm else {
            return;
        };
        let ticked = card.seconds != seconds;
        if ticked {
            card.seconds = seconds;
            card.texture = None;
        }
        let shown = !frames.is_empty()
            && frames
                .iter()
                .all(|(id, count)| *count > card.baseline.get(id).copied().unwrap_or(0));
        let progressed = frames
            .iter()
            .any(|(id, count)| card.last_seen.get(id) != Some(count));
        card.last_seen = frames.into_iter().collect();
        if ticked {
            self.request_redraw();
        }
        if shown
            && progressed
            && let Some(config) = &mut self.config
        {
            config.trial_presented(now);
        }
    }

    /// Card frames each enabled output has presented, by output.
    fn card_frames(&self) -> Vec<(OutputId, u64)> {
        if let Some(backend) = &self.backend {
            backend
                .outputs
                .iter()
                .map(|output| (output.id, output.card_frames))
                .collect()
        } else if let Some(headless) = &self.headless {
            headless
                .outputs
                .iter()
                .filter(|output| output.enabled())
                .map(|output| (output.id, output.card_frames))
                .collect()
        } else {
            self.nested
                .as_ref()
                .map(|nested| vec![(nested.id, nested.card_frames)])
                .unwrap_or_default()
        }
    }

    /// Handles a pointer button while the card is up. Returns whether the card took it.
    pub(crate) fn confirm_button(&mut self, button: u32, state: ButtonState) -> bool {
        if self.confirm.is_none() {
            return false;
        }
        if button != 0x110 {
            return true;
        }
        let position = self.pointer_location;
        let choice = self
            .output_areas()
            .into_iter()
            .find(|(_, area)| area.contains(position.x, position.y))
            .and_then(|(_, area)| Card::rect(area))
            .and_then(|rect| Card::choice(rect, position.x, position.y));
        let card = self.confirm.as_mut().expect("card checked");
        if state == ButtonState::Pressed {
            card.pressed = choice;
            return true;
        }
        if choice.is_none() || card.pressed.take() != choice {
            return true;
        }
        self.confirm_choice(choice.expect("choice checked"));
        true
    }

    /// Applies a choice made on the card with the keyboard or pointer.
    pub(crate) fn confirm_choice(&mut self, choice: Choice) {
        let now = Instant::now();
        let Some(config) = &mut self.config else {
            return;
        };
        match choice {
            Choice::Keep => {
                if !config.trial_confirm(now) {
                    return;
                }
            }
            Choice::Revert => config.trial_revert("local_revert", now),
        }
        self.poll_configuration();
    }
}
