//! What closed windows leave behind on the GPU.
//!
//! Freeing the pictures of one window takes about 100 µs. When a program ends that had hundreds of
//! windows, theirs are freed a few at a time between frames, so the desktop doesn't stop for it.
use super::State;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use std::{
    any::Any,
    time::{Duration, Instant},
};

/// Longest time spent freeing at once.
const BUDGET: Duration = Duration::from_millis(1);
/// Time for everything else in between.
const PAUSE: Duration = Duration::from_millis(4);

/// Values whose destructors are slow.
#[derive(Default)]
pub(crate) struct Leftovers {
    waiting: Vec<Box<dyn Any>>,
    scheduled: bool,
}

impl State {
    /// Drops `values` soon, spread over several turns of the event loop if there are many.
    pub(crate) fn free_later(&mut self, values: impl IntoIterator<Item = Box<dyn Any>>) {
        self.leftovers.waiting.extend(values);
        if self.leftovers.waiting.is_empty() || self.leftovers.scheduled {
            return;
        }
        let timer = Timer::from_duration(PAUSE);
        match self.handle.insert_source(timer, |_, (), state| {
            let started = Instant::now();
            while started.elapsed() < BUDGET && state.leftovers.waiting.pop().is_some() {}
            if state.leftovers.waiting.is_empty() {
                state.leftovers.scheduled = false;
                TimeoutAction::Drop
            } else {
                TimeoutAction::ToDuration(PAUSE)
            }
        }) {
            Ok(_) => self.leftovers.scheduled = true,
            Err(error) => {
                tracing::error!(?error, "schedule freeing closed windows");
                self.leftovers.waiting.clear();
            }
        }
    }
}
