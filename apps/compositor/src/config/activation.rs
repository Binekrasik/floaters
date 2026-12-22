//! Publishing a prepared candidate, following output changes and recovering from failures.
use super::{
    Coordinator, Kind, Pending, SaveOutcome, Stage,
    files::Job,
    policy, prepare,
    schema::{Document, error},
    trial::OutputChange,
};
use crate::outputs::{self, Class, Plan, Topology};
use floaters_ipc::config::{Diagnostic, Revision};
use serde_json::{Value, json};
use std::time::Instant;

/// The topology value without output geometry, which changes without a hotplug.
fn hotplug_key(outputs: &Value) -> Value {
    let mut key = outputs.clone();
    if let Some(list) = key.get_mut("outputs").and_then(Value::as_array_mut) {
        for output in list {
            if let Some(output) = output.as_object_mut() {
                output.remove("geometry");
            }
        }
    }
    key
}

impl Coordinator {
    pub(super) fn prepared(&mut self, prepared: prepare::Prepared, now: Instant) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if pending.transaction != prepared.transaction || !matches!(pending.stage, Stage::Preparing)
        {
            return;
        }
        if pending.expected != self.identities {
            let transaction = pending.transaction;
            self.pending = None;
            self.complete(
                transaction,
                "superseded",
                Some(error(
                    "conflict",
                    "",
                    "Source or topology changed during preparation",
                )),
                now,
            );
            return;
        }
        if self.replacement.is_some() && matches!(pending.kind, Kind::Preview { .. }) {
            let transaction = pending.transaction;
            self.pending = None;
            self.complete(transaction, "superseded", None, now);
            self.start_replacement(now);
            return;
        }
        let preview = matches!(pending.kind, Kind::Preview { .. });
        let result = prepared.result.and_then(|(document, text)| {
            let resolved = self.defaults.resolve(&document);
            policy::prepare_diff(&self.active, &resolved)?;
            let change = self.output_class(&resolved)?;
            if preview
                && change
                    .as_ref()
                    .is_some_and(|(_, class)| *class == Class::Confirm)
            {
                return Err(error(
                    "unsupported",
                    "outputs.rules",
                    "Display changes that need confirmation can't be previewed; apply them instead",
                ));
            }
            Ok((document, text, change))
        });
        let result = result.and_then(|(document, text, change)| {
            let mut pending = self.pending.take().expect("pending exists");
            let change = self.startup_class(pending.transaction, change);
            pending.candidate = Some((document, text));
            pending.stage = Stage::Ready;
            let marking = if let Some((plan, class)) = change {
                self.output_change = Some(OutputChange {
                    transaction: pending.transaction,
                    plan,
                    class,
                    requested: None,
                });
                if class == Class::Confirm {
                    self.start_marking(&mut pending).map(|()| true)
                } else {
                    Ok(false)
                }
            } else {
                Ok(false)
            };
            self.pending = Some(pending);
            marking.map(|_| ())
        });
        match result {
            Ok(()) => self.changed(),
            Err(diagnostic) => {
                let pending = self.pending.take().expect("pending exists");
                if matches!(pending.kind, Kind::File) {
                    if let Revision::Present { digest } = &self.identities.source_revision {
                        self.quarantine_digest(digest.clone());
                    }
                    self.diagnostic(diagnostic.clone());
                }
                self.complete(pending.transaction, "rejected", Some(diagnostic), now);
                if let Some((transaction, sequence, _)) = self.lease.as_ref().and_then(|l| l.finish)
                    && matches!(pending.kind,Kind::Preview{sequence:s}if s==sequence)
                {
                    self.lease.as_mut().expect("lease exists").finish = None;
                    self.complete(
                        transaction,
                        "rejected",
                        Some(error(
                            "failed_sequence",
                            "",
                            "Final preview failed validation",
                        )),
                        now,
                    );
                }
                self.start_replacement(now);
            }
        }
    }
    pub(super) fn activate(&mut self, now: Instant) {
        let Some(mut pending) = self.pending.take() else {
            return;
        };
        if pending.expected != self.identities {
            self.complete(
                pending.transaction,
                "superseded",
                Some(error(
                    "conflict",
                    "",
                    "Candidate identities changed before publication",
                )),
                now,
            );
            return;
        }
        if self
            .output_change
            .as_ref()
            .is_some_and(|change| change.transaction == pending.transaction)
        {
            pending.stage = Stage::Applying;
            pending.started = now;
            self.set_result(
                pending.transaction,
                json!({"transaction_id":pending.transaction,"state":"applying"}),
            );
            self.pending = Some(pending);
            return;
        }
        let Some((document, text)) = pending.candidate.take() else {
            return;
        };
        self.finish_activation(pending, document, text, now);
    }
    pub(super) fn finish_activation(
        &mut self,
        mut pending: Pending,
        document: Document,
        text: String,
        now: Instant,
    ) {
        if document != self.preferences {
            self.publish(document.clone(), now);
        }
        self.note_applied(pending.transaction);
        match pending.kind {
            Kind::Preview { sequence } => {
                self.durability = "provisional";
                if let Some(lease) = &mut self.lease {
                    lease.accepted = Some(sequence);
                }
                self.complete(pending.transaction, "committed", None, now);
                self.start_replacement(now);
            }
            Kind::Direct { save: false } => {
                self.confirmed_generation = self.identities.generation;
                self.durability = "session_only";
                self.complete(pending.transaction, "committed", None, now);
            }
            Kind::Direct { save: true } | Kind::File => {
                self.confirmed_generation = self.identities.generation;
                self.durability = "active_not_saved";
                pending.candidate = Some((document, text.clone()));
                pending.stage = Stage::Persisting;
                pending.started = now;
                let job = Job::Save {
                    transaction: pending.transaction,
                    expected: self.identities.source_revision.clone(),
                    text,
                    recovery: self.durable.clone(),
                    replace_source: matches!(pending.kind, Kind::Direct { .. }),
                };
                match self.storage.submit(job) {
                    Ok(()) => self.pending = Some(pending),
                    Err(diagnostic) => {
                        self.complete_save(
                            pending.transaction,
                            SaveOutcome::NotSaved,
                            Some(diagnostic),
                            now,
                        );
                    }
                }
            }
            Kind::Acquire | Kind::Finish { .. } | Kind::Cleanup | Kind::Recovery { .. } => {
                unreachable!("record jobs never activate")
            }
        }
    }
    /// The file read at startup holds settings the user already confirmed, so its output plan
    /// applies without a trial.
    fn startup_class(
        &self,
        transaction: u64,
        change: Option<(Plan, Class)>,
    ) -> Option<(Plan, Class)> {
        change.map(|(plan, class)| {
            if class == Class::Confirm && self.startup_transaction == Some(transaction) {
                (plan, Class::Live)
            } else {
                (plan, class)
            }
        })
    }
    /// The output plan a resolved candidate needs and how it applies, or `None` when it shows
    /// the same plan as the active configuration.
    pub(super) fn output_class(
        &self,
        resolved: &Document,
    ) -> Result<Option<(Plan, Class)>, Diagnostic> {
        let plan = outputs::resolve(&resolved.outputs, &self.topology)?;
        let current = outputs::resolve(&self.active.outputs, &self.topology)
            .unwrap_or_else(|_| self.current_plan());
        let class = outputs::classify(&current, &plan, &self.topology)?;
        Ok((class != Class::Unchanged).then_some((plan, class)))
    }
    /// Records connected outputs. Any change moves the topology epoch; a hotplug (a change of
    /// the connected set or of seat activity) also cancels previews, trials and unpublished
    /// candidates.
    pub(crate) fn update_topology(&mut self, outputs: Value, described: Topology, now: Instant) {
        if outputs == self.outputs && described == self.topology {
            return;
        }
        let hotplug = hotplug_key(&outputs) != hotplug_key(&self.outputs)
            || !described.connectors().eq(self.topology.connectors());
        self.outputs = outputs;
        self.topology = described;
        self.identities.topology_epoch = self
            .identities
            .topology_epoch
            .checked_add(1)
            .expect("topology counter exhausted");
        if !hotplug {
            self.changed();
            return;
        }
        self.cancel_lease("topology_changed", now);
        self.trial_revert("topology_changed", now);
        if self
            .pending
            .as_ref()
            .is_some_and(|p| matches!(p.stage, Stage::Preparing | Stage::Ready | Stage::Marking))
        {
            let pending = self.pending.take().expect("pending exists");
            self.complete(
                pending.transaction,
                "superseded",
                Some(error("conflict", "", "Topology changed")),
                now,
            );
        }
        self.changed();
    }
    /// Rolls back an unconfirmed trial or preview after the event loop stalled. Confirmed settings
    /// stay: a passing stall, such as a slow GPU or disk, must not change the user's display
    /// layout, and the supervisor ends the process if the stall lasts.
    pub(super) fn recover_from_stall(&mut self, now: Instant) {
        tracing::warn!(
            trial = self.trial.is_some(),
            preview = self.lease.is_some(),
            "the event loop stalled for 2 seconds; unconfirmed settings are rolled back"
        );
        if self.trial.is_some() {
            self.trial_revert("stalled", now);
        } else {
            self.cancel_lease("stalled", now);
        }
    }
    /// Reverts an active trial, or drops every setting for safe defaults at the user's request.
    pub(crate) fn emergency_reset(&mut self, now: Instant) {
        if self.trial.is_some() {
            self.trial_revert("local_revert", now);
            return;
        }
        self.cancel_lease("local_recovery", now);
        if let Some(Pending {
            kind: Kind::Recovery { activate, .. },
            ..
        }) = &mut self.pending
        {
            *activate = false;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.stage, Stage::Preparing | Stage::Ready))
        {
            let pending = self.pending.take().expect("pending exists");
            self.complete(
                pending.transaction,
                "superseded",
                Some(error(
                    "local_recovery",
                    "",
                    "Local recovery cancelled the candidate",
                )),
                now,
            );
        }
        tracing::warn!("settings reset to safe defaults by the recovery shortcut");
        self.safe_mode = true;
        let mut defaults = Document::default();
        defaults.animations.enabled = false;
        if policy::prepare_diff(&self.active, &self.defaults.resolve(&defaults)).is_ok() {
            self.publish(defaults, now);
            self.confirmed_generation = self.identities.generation;
            self.durability = "session_only";
        }
    }
}
