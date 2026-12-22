//! What OK, Cancel and Apply do while a change is on its way, and what the window says about it.
//!
//! Nothing reaches the compositor before Apply or OK. Apply sends the staged settings once and
//! waits for the result; OK does the same and closes the window once the change is committed.
//! Cancel closes without sending anything, except during a trial, where it first reverts the
//! change and then closes. A change that is refused or reverted keeps the staged settings, so the
//! user can adjust them and try again.
use crate::ipc::Progress;
use std::time::Instant;

/// Where the change Apply sent stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Nothing is on its way; the controls are live.
    Idle,
    /// Sent, waiting for the compositor.
    Applying,
    /// On screen until the user keeps it on the compositor's card or `deadline` passes.
    Trial {
        /// When the compositor reverts the change; `None` until its card is on every screen.
        deadline: Option<Instant>,
    },
}

/// A message about the last change, shown until the next one starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The trial ended without the user keeping the change.
    Reverted,
    /// The compositor refused the change.
    Rejected(String),
    /// The change is in effect but couldn't be saved for the next session.
    NotSaved,
    /// The outcome is unknown.
    Unknown(String),
}

impl Notice {
    /// The sentence the window shows.
    pub fn text(&self) -> String {
        match self {
            Self::Reverted => "Your previous settings were restored.".into(),
            Self::Rejected(reason) => format!("The settings weren't applied. {reason}"),
            Self::NotSaved => {
                "The settings are in use, but Floaters couldn't save them for next time.".into()
            }
            Self::Unknown(reason) => {
                format!("Floaters didn't say whether the settings were applied. {reason}")
            }
        }
    }
}

/// What the window does after a step of the flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing more.
    Stay,
    /// Close the window.
    Close,
    /// Ask the compositor to revert the running trial.
    Revert,
}

/// When the window closes after the change on its way ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Close {
    /// It stays open: Apply.
    Never,
    /// Once the change is committed: OK.
    Committed,
    /// However the change ends: Cancel, which wants the change gone anyway.
    Always,
}

/// The apply flow; see the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flow {
    phase: Phase,
    close: Close,
    /// The change ended committed and the next description of the outputs shows it.
    pub committed: bool,
    notice: Option<Notice>,
}

impl Default for Flow {
    fn default() -> Self {
        Self::new()
    }
}

impl Flow {
    /// An idle flow.
    pub const fn new() -> Self {
        Self {
            phase: Phase::Idle,
            close: Close::Never,
            committed: false,
            notice: None,
        }
    }

    /// Where the change stands.
    pub const fn phase(&self) -> Phase {
        self.phase
    }

    /// The message about the last change.
    pub const fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// Whether a change is on its way, which freezes the controls.
    pub fn busy(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// Whole seconds left in a trial at `now`, rounded up.
    pub fn seconds_left(&self, now: Instant) -> Option<u64> {
        match self.phase {
            Phase::Trial {
                deadline: Some(deadline),
            } => {
                let left = deadline.saturating_duration_since(now);
                Some(left.as_secs() + u64::from(left.subsec_nanos() > 0))
            }
            Phase::Trial { deadline: None } | Phase::Idle | Phase::Applying => None,
        }
    }

    /// Starts sending a change; `close` is true for OK. Returns `false` while another change is
    /// on its way.
    pub fn start(&mut self, close: bool) -> bool {
        if self.busy() {
            return false;
        }
        self.phase = Phase::Applying;
        self.close = if close {
            Close::Committed
        } else {
            Close::Never
        };
        self.committed = false;
        self.notice = None;
        true
    }

    /// Takes the compositor's report on the change at `now`.
    pub fn progress(&mut self, progress: Progress, now: Instant) -> Action {
        if !self.busy() {
            return Action::Stay;
        }
        match progress {
            Progress::Pending => return Action::Stay,
            Progress::Trial { remaining } => {
                self.phase = Phase::Trial {
                    deadline: remaining.map(|remaining| now + remaining),
                };
                return Action::Stay;
            }
            Progress::Committed { saved } => {
                self.committed = true;
                if !saved {
                    self.notice = Some(Notice::NotSaved);
                }
            }
            Progress::Rejected(reason) => self.notice = Some(Notice::Rejected(reason)),
            Progress::Reverted => self.notice = Some(Notice::Reverted),
            Progress::Unknown(reason) => self.notice = Some(Notice::Unknown(reason)),
        }
        self.phase = Phase::Idle;
        // A refused or unknown change keeps the window open so the user sees why.
        let close = match std::mem::replace(&mut self.close, Close::Never) {
            Close::Never => false,
            Close::Committed => self.committed,
            Close::Always => true,
        };
        if close { Action::Close } else { Action::Stay }
    }

    /// Cancel: closes at once when nothing is on its way, otherwise reverts the trial and closes
    /// when the change ends.
    pub fn cancel(&mut self) -> Action {
        match self.phase {
            Phase::Idle => Action::Close,
            Phase::Applying | Phase::Trial { .. } => {
                self.close = Close::Always;
                Action::Revert
            }
        }
    }

    /// The connection was lost; any change on its way is reverted by the compositor when the
    /// subscription that owns it closes.
    pub fn disconnected(&mut self) -> Action {
        if !self.busy() {
            return Action::Stay;
        }
        self.progress(
            Progress::Unknown("The connection to Floaters was lost.".into()),
            Instant::now(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn apply_commits_and_stays_open() {
        let mut flow = Flow::new();
        assert!(flow.start(false));
        assert!(flow.busy());
        assert!(!flow.start(false), "one change at a time");
        assert_eq!(
            flow.progress(Progress::Pending, Instant::now()),
            Action::Stay
        );
        assert_eq!(
            flow.progress(Progress::Committed { saved: true }, Instant::now()),
            Action::Stay
        );
        assert!(!flow.busy());
        assert!(flow.committed);
        assert_eq!(flow.notice(), None);
    }

    #[test]
    fn ok_closes_after_the_commit() {
        let mut flow = Flow::new();
        flow.start(true);
        let now = Instant::now();
        flow.progress(
            Progress::Trial {
                remaining: Some(Duration::from_millis(14_200)),
            },
            now,
        );
        assert_eq!(flow.seconds_left(now), Some(15));
        assert_eq!(flow.seconds_left(now + Duration::from_secs(14)), Some(1));
        assert_eq!(
            flow.progress(Progress::Committed { saved: true }, now),
            Action::Close
        );
    }

    #[test]
    fn ok_stays_open_when_refused() {
        let mut flow = Flow::new();
        flow.start(true);
        assert_eq!(
            flow.progress(Progress::Rejected("Overlap.".into()), Instant::now()),
            Action::Stay
        );
        assert_eq!(
            flow.notice().map(Notice::text).as_deref(),
            Some("The settings weren't applied. Overlap.")
        );
    }

    #[test]
    fn a_reverted_trial_says_so_and_keeps_the_window() {
        let mut flow = Flow::new();
        flow.start(false);
        flow.progress(Progress::Trial { remaining: None }, Instant::now());
        assert_eq!(
            flow.seconds_left(Instant::now()),
            None,
            "the card isn't up yet"
        );
        assert_eq!(
            flow.progress(Progress::Reverted, Instant::now()),
            Action::Stay
        );
        assert_eq!(
            flow.notice().map(Notice::text).as_deref(),
            Some("Your previous settings were restored.")
        );
    }

    #[test]
    fn cancel_closes_at_once_or_reverts_first() {
        let mut idle = Flow::new();
        assert_eq!(idle.cancel(), Action::Close);
        let mut trial = Flow::new();
        trial.start(false);
        trial.progress(Progress::Trial { remaining: None }, Instant::now());
        assert_eq!(trial.cancel(), Action::Revert);
        assert_eq!(
            trial.progress(Progress::Reverted, Instant::now()),
            Action::Close
        );
        let mut refused = Flow::new();
        refused.start(false);
        refused.cancel();
        assert_eq!(
            refused.progress(Progress::Rejected("No.".into()), Instant::now()),
            Action::Close
        );
    }

    #[test]
    fn unsaved_commits_warn() {
        let mut flow = Flow::new();
        flow.start(false);
        flow.progress(Progress::Committed { saved: false }, Instant::now());
        assert_eq!(flow.notice(), Some(&Notice::NotSaved));
    }

    #[test]
    fn losing_the_connection_ends_the_change() {
        let mut flow = Flow::new();
        flow.start(true);
        assert_eq!(flow.disconnected(), Action::Stay);
        assert!(!flow.busy());
        assert!(matches!(flow.notice(), Some(Notice::Unknown(_))));
    }
}
