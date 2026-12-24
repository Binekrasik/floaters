//! The compositor-drawn card that asks whether to keep new display settings.
//!
//! While the configuration coordinator runs a display trial, every enabled output shows this
//! card centred above everything else, including fullscreen windows and shell layers. It is
//! modal: input goes to the card, except the reserved recovery and VT controls.
//! "Keep changes" or Enter confirms; "Revert", Escape or Ctrl+Alt+Shift+Backspace reverts. Confirmation
//! only counts once the card has been presented on every enabled output.
use super::dialog::{Dialog, Tone, View, action, arrangement};
use crate::{
    outputs::layout::ScenePlacement,
    scene::{
        SceneElement,
        blur::{BackdropKey, Backdrops},
    },
    state::State,
};
use floaters_core::{OutputId, Rect};
use floaters_ui::appearance::Appearance;
use floaters_vulkan::{BlurSettings, VulkanRenderer};
use std::{collections::BTreeMap, time::Instant};

/// Card width in logical pixels, where its output has the room.
const WIDTH: u32 = 480;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    Revert,
    Keep,
}

pub(crate) struct Card {
    trial: String,
    seconds: u64,
    dialog: Dialog<Choice>,
    /// Card frames presented per output since the card appeared, from the backends' counters.
    baseline: BTreeMap<OutputId, u64>,
    last_seen: BTreeMap<OutputId, u64>,
}

impl Card {
    /// The dialog and the card's rectangle in `area`, the output it is asked about.
    pub(crate) fn on(&mut self, area: Rect) -> Option<(&mut Dialog<Choice>, Rect)> {
        let rect = self.dialog.place(area)?;
        Some((&mut self.dialog, rect))
    }

    pub(crate) fn dialog(&mut self) -> &mut Dialog<Choice> {
        &mut self.dialog
    }

    pub(crate) fn set_appearance(&mut self, appearance: Appearance) {
        self.dialog.set_appearance(appearance);
    }

    /// The card on an output whose logical area is `area`, front to back.
    pub(crate) fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        area: Rect,
        placement: ScenePlacement,
        blur: Option<BlurSettings>,
        backdrops: &mut Backdrops,
    ) -> Vec<SceneElement> {
        let blur = blur.map(|settings| (BackdropKey::ConfirmCard, settings));
        self.on(area)
            .map(|(dialog, rect)| dialog.elements(renderer, rect, placement, blur, backdrops))
            .unwrap_or_default()
    }
}

/// What the card says with `seconds` left.
fn view(seconds: u64) -> View<Choice> {
    let countdown = if seconds == 1 {
        "They go back to what they were in 1 second.".to_owned()
    } else {
        format!("They go back to what they were in {seconds} seconds.")
    };
    Box::new(move |theme| {
        arrangement(
            theme,
            "Keep these display settings?",
            &countdown,
            None,
            vec![
                action("Revert", Tone::Plain, Choice::Revert),
                action("Keep changes", Tone::Primary, Choice::Keep),
            ],
        )
    })
}

impl State {
    /// Shows, updates or removes the card to match the coordinator's trial, and reports card
    /// presentation back to it.
    pub(crate) fn sync_confirm_card(&mut self, now: Instant) {
        let trial = self.config.as_ref().and_then(|config| config.trial(now));
        let Some(trial) = trial else {
            if self.confirm.take().is_some() {
                self.request_redraw();
                self.motion(self.pointer_location, self.clock.now().as_millis());
            }
            return;
        };
        let seconds = trial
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
            .is_none_or(|card| card.trial != trial.id)
        {
            self.finish_switcher(false);
            self.dismiss_overview();
            self.cancel_pointer_input();
            self.confirm = Some(Card {
                trial: trial.id,
                seconds,
                dialog: Dialog::new(self.look.appearance(), WIDTH, view(seconds)),
                baseline: frames.iter().copied().collect(),
                last_seen: BTreeMap::new(),
            });
            self.look.refresh();
            self.dialog_motion();
            self.request_redraw();
            return;
        }
        let Some(card) = &mut self.confirm else {
            return;
        };
        let ticked = card.seconds != seconds;
        if ticked {
            card.seconds = seconds;
            card.dialog.show(view(seconds));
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
