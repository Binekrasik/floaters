//! The queue between the sources and the dialog.
//!
//! Sources run on the service thread and open prompts with [`Hub::open`]. The dialog runs on the
//! Wayland thread, reads the prompt to show with [`Hub::current`] and answers it with
//! [`Hub::act`]. The hub shows one prompt at a time, in arrival order, and wakes the dialog
//! whenever the prompt to show or its step changes.
use crate::prompt::{Action, Outcome, Prompt, Step};
use std::{
    collections::VecDeque,
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// The most prompts one source may have waiting behind the one shown.
pub const MAX_WAITING_PER_SOURCE: usize = 4;

/// Where a prompt came from, for the per-source limit and the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The polkit authentication agent.
    Polkit,
    /// The oo7 keyring prompter.
    Keyring,
    /// The portal Access backend.
    Access,
    /// `floaters-askpass` and `pinentry-floaters`.
    Askpass,
    /// The Credentials portal backend.
    Credential,
    /// `--test-prompt`.
    Test,
}

/// Identifies one prompt for as long as it is open. Never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PromptId(u64);

impl fmt::Display for PromptId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The source already has [`MAX_WAITING_PER_SOURCE`] prompts waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused;

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("too many prompts are waiting")
    }
}

impl std::error::Error for Refused {}

/// The prompt the dialog should show.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// The prompt.
    pub id: PromptId,
    /// Who asked and why.
    pub prompt: Arc<Prompt>,
    /// The step to show.
    pub step: Step,
    /// Increases with every step the source sets.
    pub revision: u64,
}

type Waker = Arc<dyn Fn() + Send + Sync>;

struct Entry {
    id: PromptId,
    source: Source,
    prompt: Arc<Prompt>,
    step: Option<Step>,
    revision: u64,
    actions: async_channel::Sender<Action>,
}

#[derive(Default)]
struct Queue {
    next_id: u64,
    entries: VecDeque<Entry>,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    waker: Mutex<Option<Waker>>,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake(&self) {
        let waker = self
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(waker) = waker {
            waker();
        }
    }
}

/// The prompt queue. Clones share it.
#[derive(Clone, Default)]
pub struct Hub {
    shared: Arc<Shared>,
}

impl Hub {
    /// An empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the function that wakes the dialog's event loop.
    pub fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        *self
            .shared
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(waker));
    }

    /// Queues `prompt`. It shows once the prompts before it close and its source has set a step.
    ///
    /// # Errors
    /// [`Refused`] when `source` already has [`MAX_WAITING_PER_SOURCE`] prompts waiting behind
    /// the one shown.
    pub fn open(&self, source: Source, prompt: Prompt) -> Result<Handle, Refused> {
        let (sender, receiver) = async_channel::unbounded();
        let id = {
            let mut queue = self.shared.queue();
            let waiting = queue
                .entries
                .iter()
                .skip(1)
                .filter(|entry| entry.source == source)
                .count();
            if waiting >= MAX_WAITING_PER_SOURCE {
                tracing::warn!(?source, "refusing a prompt: too many waiting");
                return Err(Refused);
            }
            let id = PromptId(queue.next_id);
            queue.next_id += 1;
            queue.entries.push_back(Entry {
                id,
                source,
                prompt: Arc::new(prompt),
                step: None,
                revision: 0,
                actions: sender,
            });
            id
        };
        tracing::info!(%id, ?source, "prompt opened");
        Ok(Handle {
            shared: Arc::clone(&self.shared),
            id,
            actions: receiver,
            closed: false,
        })
    }

    /// The prompt to show: the oldest open one, once its source set a step.
    pub fn current(&self) -> Option<Snapshot> {
        let queue = self.shared.queue();
        let entry = queue.entries.front()?;
        Some(Snapshot {
            id: entry.id,
            prompt: Arc::clone(&entry.prompt),
            step: entry.step.clone()?,
            revision: entry.revision,
        })
    }

    /// Hands the user's `action` on step `revision` to the source of prompt `id`. Does nothing
    /// once the prompt closed or moved on to another step, so an answer to a step the user saw
    /// never reaches the step that replaced it.
    pub fn act(&self, id: PromptId, revision: u64, action: Action) {
        let queue = self.shared.queue();
        if let Some(entry) = queue
            .entries
            .iter()
            .find(|entry| entry.id == id && entry.revision == revision)
        {
            // The receiver lives as long as the entry, so this only fails while it is closing.
            let _ = entry.actions.try_send(action);
        }
    }

    /// How many prompts are open.
    pub fn len(&self) -> usize {
        self.shared.queue().entries.len()
    }

    /// Whether no prompt is open.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A source's side of one open prompt. Dropping it closes the prompt.
pub struct Handle {
    shared: Arc<Shared>,
    id: PromptId,
    actions: async_channel::Receiver<Action>,
    closed: bool,
}

impl Handle {
    /// The prompt's identity.
    pub const fn id(&self) -> PromptId {
        self.id
    }

    /// Shows `step`, replacing the previous one. Actions the user took on the previous step and
    /// the source has not read yet are dropped.
    pub fn set_step(&self, step: Step) {
        let front = {
            let mut queue = self.shared.queue();
            let front = queue.entries.front().map(|entry| entry.id);
            let Some(entry) = queue.entries.iter_mut().find(|entry| entry.id == self.id) else {
                return;
            };
            // `act` sends under the same lock, so nothing meant for the old step slips past.
            while self.actions.try_recv().is_ok() {}
            entry.step = Some(step);
            entry.revision += 1;
            front
        };
        if front == Some(self.id) {
            self.shared.wake();
        }
    }

    /// Waits for what the user does with the current step. A prompt the dialog can no longer
    /// answer reads as [`Action::Cancel`].
    pub async fn action(&self) -> Action {
        self.actions.recv().await.unwrap_or(Action::Cancel)
    }

    /// Closes the prompt, logging `outcome`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the outcome is the prompt's final state and goes with the handle"
    )]
    pub fn close(mut self, outcome: Outcome) {
        tracing::info!(id = %self.id, ?outcome, "prompt closed");
        self.remove();
    }

    fn remove(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let was_front = {
            let mut queue = self.shared.queue();
            let was_front = queue
                .entries
                .front()
                .is_some_and(|entry| entry.id == self.id);
            queue.entries.retain(|entry| entry.id != self.id);
            was_front
        };
        if was_front {
            self.shared.wake();
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.closed {
            tracing::info!(id = %self.id, "prompt dropped");
        }
        self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::{Kind, Requester};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn prompt() -> Prompt {
        Prompt::new(Kind::Admin, Requester::unknown())
    }

    fn progress(title: &str) -> Step {
        Step::Progress {
            title: title.to_owned(),
            body: String::new(),
        }
    }

    #[test]
    fn each_source_may_queue_four_behind_the_shown_prompt() {
        let hub = Hub::new();
        let shown = hub.open(Source::Polkit, prompt()).expect("first");
        let waiting: Vec<_> = (0..MAX_WAITING_PER_SOURCE)
            .map(|_| hub.open(Source::Polkit, prompt()).expect("waiting"))
            .collect();
        assert_eq!(hub.open(Source::Polkit, prompt()).err(), Some(Refused));
        // Another source has its own allowance.
        let other = hub.open(Source::Keyring, prompt()).expect("other source");
        drop(shown);
        // Closing the shown prompt moves one up, which frees a waiting place.
        hub.open(Source::Polkit, prompt()).expect("freed place");
        drop((waiting, other));
    }

    #[test]
    fn prompts_show_in_arrival_order_once_they_have_a_step() {
        let hub = Hub::new();
        let first = hub.open(Source::Polkit, prompt()).expect("first");
        let second = hub.open(Source::Keyring, prompt()).expect("second");
        second.set_step(progress("second"));
        assert!(hub.current().is_none(), "the oldest prompt has no step yet");
        first.set_step(progress("first"));
        assert_eq!(hub.current().expect("shown").id, first.id());
        first.close(Outcome::Completed);
        let shown = hub.current().expect("shown");
        assert_eq!(shown.id, second.id());
        assert_eq!(shown.step.title(), "second");
    }

    #[test]
    fn actions_reach_only_their_prompt() {
        let hub = Hub::new();
        let first = hub.open(Source::Polkit, prompt()).expect("first");
        let second = hub.open(Source::Polkit, prompt()).expect("second");
        first.set_step(progress("first"));
        second.set_step(progress("second"));
        hub.act(second.id(), 1, Action::Pick("b".to_owned()));
        hub.act(first.id(), 1, Action::Pick("a".to_owned()));
        let action = futures_lite::future::block_on(first.action());
        assert!(matches!(action, Action::Pick(id) if id == "a"));
        let action = futures_lite::future::block_on(second.action());
        assert!(matches!(action, Action::Pick(id) if id == "b"));
    }

    #[test]
    fn answers_to_replaced_steps_are_dropped() {
        let hub = Hub::new();
        let handle = hub.open(Source::Test, prompt()).expect("open");
        handle.set_step(progress("one"));
        hub.act(handle.id(), 1, Action::Cancel);
        handle.set_step(progress("two"));
        hub.act(handle.id(), 1, Action::Pick("stale".to_owned()));
        hub.act(handle.id(), 2, Action::Pick("fresh".to_owned()));
        let action = futures_lite::future::block_on(handle.action());
        assert!(matches!(action, Action::Pick(id) if id == "fresh"));
    }

    #[test]
    fn the_dialog_wakes_only_for_the_shown_prompt() {
        let hub = Hub::new();
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        hub.set_waker(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        let first = hub.open(Source::Test, prompt()).expect("first");
        let second = hub.open(Source::Test, prompt()).expect("second");
        second.set_step(progress("hidden"));
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        first.set_step(progress("shown"));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        drop(first);
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        drop(second);
        assert!(hub.is_empty());
    }
}
