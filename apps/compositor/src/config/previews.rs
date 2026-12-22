//! Leases keep a fixed in-memory baseline and publish only through the event-loop coordinator.
use super::{
    Command, Coordinator, Diagnostic, Edit, Expected, Instant, Job, Kind, LEASE_LIFETIME, Lease,
    Pending, Phase, Replacement, Stage, error, files, json, schema,
};

impl Coordinator {
    pub(super) fn acquire_preview(
        &mut self,
        owner: &str,
        expected: &Expected,
        transaction: u64,
        now: Instant,
    ) -> Result<(), Diagnostic> {
        self.check_idle()?;
        self.check_expected(expected)?;
        self.owner_connected(owner, now)?;
        if !self.storage_available {
            return Err(error(
                "storage_unavailable",
                "",
                "Preview requires a durable baseline marker",
            ));
        }
        let id = files::token().map_err(|e| error("entropy_unavailable", "", e.to_string()))?;
        let mut recovery = self.durable.clone();
        recovery.phase = Phase::Pending {
            candidate_digest: None,
        };
        self.storage.submit(Job::Record {
            transaction,
            recovery,
        })?;
        self.lease = Some(Lease {
            id: id.clone(),
            owner: owner.to_owned(),
            baseline: self.preferences.clone(),
            baseline_durability: self.durability,
            expected: expected.clone(),
            expires: now + LEASE_LIFETIME,
            ready: false,
            sequence: None,
            accepted: None,
            finish: None,
        });
        self.pending = Some(Pending {
            transaction,
            expected: expected.clone(),
            kind: Kind::Acquire,
            stage: Stage::Recording,
            started: now,
            candidate: None,
        });
        self.set_result(transaction,json!({"transaction_id":transaction,"state":"preparing","lease":id,"baseline_generation":expected.generation,"lease_ms":5000}));
        self.changed();
        Ok(())
    }
    pub(super) fn update_preview(
        &mut self,
        command: &Command,
        transaction: u64,
        now: Instant,
    ) -> Result<(), Diagnostic> {
        let Command::Preview {
            owner,
            lease,
            expected,
            sequence,
            edit,
            ..
        } = command
        else {
            unreachable!("preview command required")
        };

        self.check_owner(owner, lease, now)?;
        let current = self.lease.as_ref().expect("lease validated");
        if !current.ready || current.finish.is_some() {
            return Err(error(
                "busy",
                "",
                "Lease is establishing its marker or finishing",
            ));
        }
        if expected != &current.expected
            || expected.topology_epoch != self.identities.topology_epoch
            || expected.source_revision != self.identities.source_revision
        {
            return Err(error(
                "conflict",
                "",
                "Preview identities do not match its fixed baseline",
            ));
        }
        if current.sequence.is_some_and(|old| *sequence <= old) {
            return Err(error(
                "stale_sequence",
                "",
                "Preview sequence must increase",
            ));
        }
        self.defaults.check_edit(edit, &current.baseline)?;
        self.lease.as_mut().expect("lease exists").sequence = Some(*sequence);
        if self.pending.is_some() {
            if let Some(old) = self.replacement.take() {
                self.complete(old.transaction, "superseded", None, now);
            }
            self.replacement = Some(Replacement {
                transaction,
                sequence: *sequence,
                edit: edit.clone(),
            });
            Ok(())
        } else {
            self.start_preview(transaction, *sequence, edit.clone(), now)
        }
    }
    pub(super) fn start_preview(
        &mut self,
        transaction: u64,
        sequence: u64,
        edit: Edit,
        now: Instant,
    ) -> Result<(), Diagnostic> {
        let lease = self.lease.as_ref().expect("preview owns lease");
        self.start_prepare(
            transaction,
            Kind::Preview { sequence },
            self.identities.clone(),
            lease.baseline.clone(),
            edit,
            now,
        )
    }
    pub(super) fn start_replacement(&mut self, now: Instant) {
        if let Some(next) = self.replacement.take() {
            if self.lease.is_some() {
                if let Err(diagnostic) =
                    self.start_preview(next.transaction, next.sequence, next.edit, now)
                {
                    self.complete(next.transaction, "rejected", Some(diagnostic), now);
                }
            } else {
                self.complete(next.transaction, "superseded", None, now);
            }
        }
    }
    pub(super) fn maybe_finish(&mut self, now: Instant) {
        if self.pending.is_some() || self.replacement.is_some() || self.cancellation.is_some() {
            return;
        }
        let Some((transaction, sequence, save)) = self.lease.as_ref().and_then(|l| l.finish) else {
            return;
        };
        if self
            .lease
            .as_ref()
            .is_none_or(|l| l.accepted != Some(sequence))
        {
            return;
        }
        let candidate = self.preferences.clone();
        self.note_applied(transaction);
        let text = if save {
            match schema::render(
                &self.source_text,
                &schema::parse(&self.source_text).unwrap_or_default(),
                &candidate,
            ) {
                Ok(text) => text,
                Err(diagnostic) => {
                    self.complete(transaction, "rejected", Some(diagnostic), now);
                    self.lease.as_mut().expect("lease exists").finish = None;
                    return;
                }
            }
        } else {
            String::new()
        };
        let job = if save {
            Job::Save {
                transaction,
                expected: self.identities.source_revision.clone(),
                text: text.clone(),
                recovery: self.durable.clone(),
                replace_source: true,
            }
        } else {
            Job::Record {
                transaction,
                recovery: self.durable.clone(),
            }
        };
        match self.storage.submit(job) {
            Ok(()) => {
                self.confirmed_generation = self.identities.generation;
                self.durability = if save {
                    "active_not_saved"
                } else {
                    "session_only"
                };
                self.lease = None;
                self.pending = Some(Pending {
                    transaction,
                    expected: self.identities.clone(),
                    kind: Kind::Finish { save },
                    stage: Stage::Persisting,
                    started: now,
                    candidate: Some((candidate, text)),
                });
            }
            Err(diagnostic) => {
                self.complete(transaction, "rejected", Some(diagnostic), now);
                if let Some(lease) = &mut self.lease {
                    lease.finish = None;
                }
            }
        }
    }
    pub(super) fn cancel_lease(&mut self, reason: &str, now: Instant) {
        let Some(lease) = self.lease.take() else {
            return;
        };
        if let Some(pending) = self.pending.take() {
            self.complete(
                pending.transaction,
                "reverted",
                Some(error(reason, "", "Preview was cancelled")),
                now,
            );
        }
        if let Some(replacement) = self.replacement.take() {
            self.complete(replacement.transaction, "superseded", None, now);
        }
        if let Some((transaction, _, _)) = lease.finish {
            self.complete(
                transaction,
                "reverted",
                Some(error(reason, "", "Preview finish was cancelled")),
                now,
            );
        }
        if self.preferences != lease.baseline {
            self.publish(lease.baseline, now);
        }
        self.durability = lease.baseline_durability;
        self.confirmed_generation = self.identities.generation;
        self.queue_marker_cleanup(now);
    }
    pub(super) fn queue_marker_cleanup(&mut self, now: Instant) {
        if self.storage_available {
            let transaction = self.next_transaction;
            self.next_transaction += 1;
            match self.storage.submit(Job::Record {
                transaction,
                recovery: self.durable.clone(),
            }) {
                Ok(()) => {
                    self.pending = Some(Pending {
                        transaction,
                        expected: self.identities.clone(),
                        kind: Kind::Cleanup,
                        stage: Stage::Recording,
                        started: now,
                        candidate: None,
                    });
                }
                Err(diagnostic) => {
                    self.mark_recovery_record_pending();
                    self.diagnostic(diagnostic);
                }
            }
        } else {
            self.mark_recovery_record_pending();
        }
        self.changed();
    }
}
