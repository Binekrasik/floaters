//! Output changes: applying a plan before publication, and the confirmation trial for changes
//! that can hide the desktop.
//!
//! A transaction that changes outputs stops in `applying` until the event loop has applied its
//! plan through the backend and reported back with [`Coordinator::output_applied`]. A change
//! classified [`Class::Confirm`] then enters a trial: the compositor draws its confirmation card,
//! and the trial reverts unless local input confirms it within [`TRIAL_LIFETIME`] of the card's
//! first presentation on every enabled output.
use super::{
    Coordinator, Diagnostic, Document, Instant, Job, Kind, Pending, Phase, Revision, Stage, error,
    files, json,
};
use crate::outputs::{Class, Plan};
use std::time::Duration;

/// How long the user has to confirm once the card is on screen.
pub(crate) const TRIAL_LIFETIME: Duration = Duration::from_secs(15);
/// Time allowed for the first presentation of the card, and between later presentations.
pub(crate) const PRESENTATION_DEADLINE: Duration = Duration::from_secs(2);
/// Longest an output change may take to apply before it counts as failed.
pub(crate) const TRANSITION_BUDGET: Duration = Duration::from_millis(500);

/// An output plan waiting for the event loop to apply it.
pub(super) struct OutputChange {
    pub(super) transaction: u64,
    pub(super) plan: Plan,
    pub(super) class: Class,
    /// When the plan was handed to the event loop; `None` while still preparing.
    pub(super) requested: Option<Instant>,
}

/// A published candidate waiting for local confirmation.
pub(super) struct Trial {
    pub(super) id: String,
    pub(super) transaction: u64,
    kind: Kind,
    /// Subscription that started it; its disconnection reverts the trial.
    pub(super) owner: Option<String>,
    baseline: Document,
    baseline_durability: &'static str,
    candidate: (Document, String),
    activated: Instant,
    /// Set by the first presentation of the card on every enabled output.
    deadline: Option<Instant>,
    last_presentation: Option<Instant>,
}

/// What the event loop needs to draw the confirmation card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrialView {
    pub(crate) id: String,
    /// Time left once the card has been presented.
    pub(crate) remaining: Option<Duration>,
}

impl Coordinator {
    /// The plan the event loop must apply next, with its transaction.
    pub(crate) fn output_request(&mut self, now: Instant) -> Option<(u64, Plan)> {
        let change = self.output_change.as_mut()?;
        let applying = self.pending.as_ref().is_some_and(|p| {
            p.transaction == change.transaction && matches!(p.stage, Stage::Applying)
        });
        if !applying || change.requested.is_some() {
            return None;
        }
        change.requested = Some(now);
        Some((change.transaction, change.plan.clone()))
    }
    /// Whether output state belongs to a transaction, so the event loop must not reconcile it.
    pub(crate) fn outputs_busy(&self) -> bool {
        self.trial.is_some()
            || self.pending.as_ref().is_some_and(|p| {
                matches!(p.stage, Stage::Applying)
                    && self
                        .output_change
                        .as_ref()
                        .is_some_and(|c| c.transaction == p.transaction)
            })
    }
    /// The connector of the primary output in the applied plan.
    pub(crate) fn set_primary(&mut self, primary: Option<String>) {
        if self.primary != primary {
            self.primary = primary;
            self.changed();
        }
    }
    pub(crate) fn primary(&self) -> Option<&str> {
        self.primary.as_deref()
    }
    pub(crate) fn current_plan(&self) -> Plan {
        Plan::current(&self.topology, self.primary.as_deref())
    }
    /// Records the result of applying the plan from [`Self::output_request`].
    pub(crate) fn output_applied(
        &mut self,
        transaction: u64,
        result: Result<(), Diagnostic>,
        now: Instant,
    ) {
        let Some(change) = self
            .output_change
            .take_if(|change| change.transaction == transaction)
        else {
            return;
        };
        let Some(mut pending) = self
            .pending
            .take_if(|p| p.transaction == transaction && matches!(p.stage, Stage::Applying))
        else {
            return;
        };
        if let Err(diagnostic) = result {
            tracing::warn!(code = %diagnostic.code, message = %diagnostic.message, "output change failed");
            self.reject_output_change(&pending, diagnostic, change.class, now);
            return;
        }
        self.set_primary(change.plan.primary.clone());
        let Some((document, text)) = pending.candidate.take() else {
            return;
        };
        if change.class != Class::Confirm {
            self.finish_activation(pending, document, text, now);
            return;
        }
        let baseline = self.preferences.clone();
        let baseline_durability = self.durability;
        self.publish(document.clone(), now);
        self.note_applied(transaction);
        let id = files::token().unwrap_or_else(|_| format!("trial-{transaction}"));
        let owner = self
            .records
            .iter()
            .find(|r| r.transaction == transaction)
            .and_then(|record| {
                self.epochs
                    .get(&record.id.epoch)
                    .map(|epoch| epoch.owner.clone())
            });
        self.durability = "provisional";
        self.trial = Some(Trial {
            id: id.clone(),
            transaction,
            kind: pending.kind,
            owner,
            baseline,
            baseline_durability,
            candidate: (document, text),
            activated: now,
            deadline: None,
            last_presentation: None,
        });
        tracing::info!(transaction, "display settings trial started");
        self.set_result(
            transaction,
            json!({"transaction_id":transaction,"state":"trial","trial":id,"applied_generation":self.identities.generation,"remaining_ms":TRIAL_LIFETIME.as_millis(),"awaiting_presentation":true}),
        );
    }
    fn reject_output_change(
        &mut self,
        pending: &Pending,
        diagnostic: Diagnostic,
        class: Class,
        now: Instant,
    ) {
        if matches!(pending.kind, Kind::File)
            && let Revision::Present { digest } = &self.identities.source_revision
        {
            self.quarantine_digest(digest.clone());
            self.diagnostic(diagnostic.clone());
        }
        self.complete(pending.transaction, "rejected", Some(diagnostic), now);
        if class == Class::Confirm {
            self.queue_marker_cleanup(now);
        }
    }
    /// The running trial, for the confirmation card.
    pub(crate) fn trial(&self, now: Instant) -> Option<TrialView> {
        let trial = self.trial.as_ref()?;
        Some(TrialView {
            id: trial.id.clone(),
            remaining: trial
                .deadline
                .map(|deadline| deadline.saturating_duration_since(now)),
        })
    }
    pub(super) fn trial_snapshot(&self, now: Instant) -> serde_json::Value {
        self.trial.as_ref().map_or(serde_json::Value::Null, |trial| {
            json!({"id":trial.id,"transaction_id":trial.transaction,
                "state":if trial.deadline.is_some() {"confirming"} else {"awaiting_presentation"},
                "remaining_ms":trial.deadline.map_or(TRIAL_LIFETIME, |deadline| deadline.saturating_duration_since(now)).as_millis()})
        })
    }
    /// Reports that the card reached the screen of every enabled output.
    pub(crate) fn trial_presented(&mut self, now: Instant) {
        let Some(trial) = &mut self.trial else {
            return;
        };
        trial.last_presentation = Some(now);
        if trial.deadline.is_none() {
            trial.deadline = Some(now + TRIAL_LIFETIME);
            let transaction = trial.transaction;
            let id = trial.id.clone();
            let generation = self.identities.generation;
            self.set_result(
                transaction,
                json!({"transaction_id":transaction,"state":"trial","trial":id,"applied_generation":generation,"remaining_ms":TRIAL_LIFETIME.as_millis(),"awaiting_presentation":false}),
            );
        }
    }
    /// Keeps the candidate after fresh local input on the card. Ignored until the card has been
    /// presented, so input that predates it cannot confirm.
    pub(crate) fn trial_confirm(&mut self, now: Instant) -> bool {
        if self
            .trial
            .as_ref()
            .is_none_or(|trial| trial.deadline.is_none())
        {
            return false;
        }
        let trial = self.trial.take().expect("trial checked");
        tracing::info!(
            transaction = trial.transaction,
            "display settings confirmed"
        );
        let pending = Pending {
            transaction: trial.transaction,
            expected: self.identities.clone(),
            kind: trial.kind,
            stage: Stage::Ready,
            started: now,
            candidate: None,
        };
        let (document, text) = trial.candidate;
        let session_only = matches!(pending.kind, Kind::Direct { save: false });
        self.finish_activation(pending, document, text, now);
        if session_only {
            self.queue_marker_cleanup(now);
        }
        true
    }
    /// Restores the trial's baseline in a fresh generation. The event loop then applies the
    /// baseline's output plan.
    pub(crate) fn trial_revert(&mut self, reason: &'static str, now: Instant) {
        let Some(trial) = self.trial.take() else {
            return;
        };
        tracing::info!(
            transaction = trial.transaction,
            reason,
            "display settings reverted"
        );
        if matches!(trial.kind, Kind::File)
            && let Revision::Present { digest } = &self.identities.source_revision
        {
            self.quarantine_digest(digest.clone());
        }
        if self.preferences != trial.baseline {
            self.publish(trial.baseline, now);
        }
        self.durability = trial.baseline_durability;
        self.confirmed_generation = self.identities.generation;
        self.complete(
            trial.transaction,
            "reverted",
            Some(error(
                reason,
                "",
                "Your previous display settings were restored",
            )),
            now,
        );
        self.queue_marker_cleanup(now);
    }
    /// Checks the trial's deadlines.
    pub(super) fn poll_trial(&mut self, now: Instant) {
        let Some(trial) = &self.trial else {
            return;
        };
        let reason = match trial.deadline {
            None if now.saturating_duration_since(trial.activated) >= PRESENTATION_DEADLINE => {
                Some("presentation_timeout")
            }
            Some(deadline) if now >= deadline => Some("timeout"),
            Some(_)
                if trial.last_presentation.is_some_and(|last| {
                    now.saturating_duration_since(last) >= PRESENTATION_DEADLINE
                }) =>
            {
                Some("presentation_stalled")
            }
            _ => None,
        };
        if let Some(reason) = reason {
            self.trial_revert(reason, now);
        }
    }
    /// Fails an output change the event loop didn't apply within [`TRANSITION_BUDGET`].
    pub(super) fn poll_output_change(&mut self, now: Instant) {
        let overdue = self.output_change.as_ref().is_some_and(|change| {
            change
                .requested
                .is_some_and(|at| now.saturating_duration_since(at) >= TRANSITION_BUDGET)
        });
        if overdue && let Some(change) = &self.output_change {
            let transaction = change.transaction;
            self.output_applied(
                transaction,
                Err(error(
                    "deadline_exceeded",
                    "outputs",
                    "The display change took longer than 500 ms",
                )),
                now,
            );
        }
    }
    /// Writes the pending-trial marker before a risky candidate activates.
    pub(super) fn start_marking(&mut self, pending: &mut Pending) -> Result<(), Diagnostic> {
        if !self.storage_available {
            return Err(error(
                "storage_unavailable",
                "",
                "Display changes that need confirmation require a durable baseline marker",
            ));
        }
        let mut recovery = self.durable.clone();
        recovery.phase = Phase::Pending {
            candidate_digest: match (&pending.kind, &self.identities.source_revision) {
                (Kind::File, Revision::Present { digest }) => Some(digest.clone()),
                _ => None,
            },
        };
        self.storage.submit(Job::Record {
            transaction: pending.transaction,
            recovery,
        })?;
        pending.stage = Stage::Marking;
        pending.started = Instant::now();
        Ok(())
    }
}
