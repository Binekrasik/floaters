//! Storage completions and crash records reconcile exact source digests before changing durable state.
use super::{
    Coordinator, DeferredSource, Diagnostic, Document, Edit, Event, Instant, Job, Kind, Pending,
    Phase, Recovery, Revision, SaveOutcome, Source, Stage, Startup, error, json, policy, schema,
};

impl Coordinator {
    pub(super) fn storage_event(&mut self, event: Event, now: Instant) {
        match event {
            Event::Startup(startup) => self.startup(startup, now),
            Event::Source(Ok(source)) => {
                if self
                    .pending
                    .as_ref()
                    .is_some_and(|p| matches!(p.stage, Stage::Persisting | Stage::TimedOut))
                {
                    self.deferred_source = Some(DeferredSource::Observed(source));
                } else {
                    self.observe_source(source, now);
                }
            }
            Event::Source(Err(diagnostic)) => {
                self.source_error(diagnostic, now);
            }
            Event::Recorded {
                transaction,
                result,
                write_available,
            } => self.recorded(transaction, result, write_available, now),
            Event::Saved {
                transaction,
                result,
                write_available,
            } => {
                self.storage_available = write_available;
                let matching = self
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.transaction == transaction);
                let pending = if matching { self.pending.take() } else { None };
                match result {
                    Ok(source) => {
                        // This owner's FIFO source events precede the completed save's source revision.
                        self.deferred_source = None;
                        self.reconcile_record_durability();
                        self.persisted_revision = source.revision.clone();
                        if let Ok(text) = source.text() {
                            self.source_text = text.into();
                            self.stored = schema::parse(text).ok();
                            self.stored_fields = schema::explicit_fields(text);
                            self.durable = Recovery {
                                version: 1,
                                durable_text: text.into(),
                                durable_revision: source.revision.clone(),
                                phase: Phase::Accepted,
                            };
                        }
                        self.durability = if self.stored.as_ref() == Some(&self.preferences) {
                            "saved"
                        } else {
                            "session_only"
                        };
                        self.identities.source_revision = source.revision;
                        self.complete_save(transaction, SaveOutcome::Saved, None, now);
                    }
                    Err(failure) => {
                        let outcome = if failure.renamed {
                            SaveOutcome::Uncertain
                        } else {
                            SaveOutcome::NotSaved
                        };
                        if pending
                            .as_ref()
                            .is_some_and(|pending| self.pending_affects_active(pending))
                        {
                            self.durability = outcome.durability();
                        }
                        self.complete_save(
                            transaction,
                            outcome,
                            Some(failure.diagnostic.clone()),
                            now,
                        );
                        self.diagnostic(failure.diagnostic);
                    }
                }
            }
        }
    }
    pub(super) fn recorded(
        &mut self,
        transaction: u64,
        result: Result<(), Diagnostic>,
        write_available: bool,
        now: Instant,
    ) {
        self.storage_available = write_available;
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if pending.transaction != transaction {
            return;
        }
        let pending = self.pending.take().expect("pending exists");
        match result {
            Ok(()) => {
                self.reconcile_record_durability();
                if matches!(pending.stage, Stage::Marking) {
                    let mut pending = pending;
                    pending.stage = Stage::Ready;
                    self.pending = Some(pending);
                    self.changed();
                    return;
                }
                if matches!(pending.kind, Kind::Recovery { .. }) {
                    self.finalize_startup_recovery(pending, now);
                    return;
                }
                if matches!(pending.kind, Kind::Finish { save: false }) {
                    self.durability = "session_only";
                    self.complete(transaction, "committed", None, now);
                    return;
                }
                if matches!(pending.kind, Kind::Cleanup) {
                    self.complete(transaction, "committed", None, now);
                    return;
                }
                if matches!(pending.stage, Stage::TimedOut) {
                    self.mark_recovery_record_pending();
                    self.complete(
                        transaction,
                        "rejected",
                        Some(error(
                            "deadline_exceeded",
                            "",
                            "Late recovery write completed; cancelled work remains inactive",
                        )),
                        now,
                    );
                    self.queue_marker_cleanup(now);
                    return;
                }
                if matches!(pending.kind, Kind::Acquire) {
                    if let Some(lease) = &mut self.lease {
                        lease.ready = true;
                        lease.baseline_durability = self.durability;
                    }
                    let lease = self.lease.as_ref();
                    self.set_result(transaction,json!({"transaction_id":transaction,"state":"committed","lease":lease.map(|l|&l.id),"baseline_generation":lease.map(|l|l.expected.generation)}));
                    if let Some(record) = self
                        .records
                        .iter_mut()
                        .find(|r| r.transaction == transaction)
                    {
                        record.terminal = Some(now);
                    }
                } else {
                    self.complete(transaction, "committed", None, now);
                }
            }
            Err(diagnostic) => {
                self.mark_recovery_record_pending();
                self.complete(
                    transaction,
                    if matches!(pending.kind, Kind::Finish { save: false }) {
                        "committed"
                    } else {
                        "rejected"
                    },
                    Some(diagnostic.clone()),
                    now,
                );
                self.diagnostic(diagnostic);
                if matches!(pending.kind, Kind::Acquire) {
                    self.lease = None;
                }
                if let Kind::Recovery { record, .. } = pending.kind {
                    if let Revision::Present { digest } = record.durable_revision {
                        self.quarantine_digest(digest);
                    }
                    self.initialized = true;
                }
            }
        }
    }
    fn finalize_startup_recovery(&mut self, pending: Pending, now: Instant) {
        let Kind::Recovery { record, activate } = pending.kind else {
            unreachable!("startup finalization requires recovery ownership");
        };
        let (document, _) = pending.candidate.expect("recovery candidate is prepared");
        let publish = activate
            && !self.safe_mode
            && pending.expected == self.identities
            && !matches!(pending.stage, Stage::TimedOut);
        let saved = publish || self.preferences == document;
        if publish {
            self.publish(document, now);
            self.confirmed_generation = self.identities.generation;
        }
        self.persisted_revision = record.durable_revision.clone();
        self.durability = if saved { "saved" } else { "session_only" };
        self.durable = *record;
        self.initialized = true;
        if !publish {
            match self.deferred_source.take() {
                Some(DeferredSource::Startup(source)) => {
                    self.startup_source(Ok(source), false, now);
                }
                observed => self.deferred_source = observed,
            }
        }
    }
    pub(super) fn startup(&mut self, startup: Startup, now: Instant) {
        let activate = !self.initialized;
        if !activate && self.pending.is_some() {
            self.deferred_startup = Some(startup);
            return;
        }
        let Startup {
            source,
            recovery,
            diagnostics,
            write_available,
        } = startup;
        self.storage_available = write_available;
        for diagnostic in diagnostics {
            self.diagnostic(diagnostic);
        }
        if !self.safe_mode
            && let Some(mut recovery) = recovery
            && !(matches!(recovery.phase, Phase::Accepted)
                && source.as_ref().is_ok_and(|source| source.bytes.is_none()))
        {
            let finish_intent = matches!(&recovery.phase, Phase::ConfirmedSaveIntent { target, .. } if source.as_ref().is_ok_and(|s| &s.revision == target));
            if let Phase::Pending {
                candidate_digest: Some(candidate_digest),
            } = &recovery.phase
            {
                self.quarantine_digest(candidate_digest.clone());
            }
            if let Phase::ConfirmedSaveIntent { base, target, text } = &recovery.phase {
                if source.as_ref().is_ok_and(|s| &s.revision == target) {
                    recovery.durable_text.clone_from(text);
                    recovery.durable_revision = target.clone();
                } else {
                    self.diagnostic(error(
                        if source.as_ref().is_ok_and(|s| &s.revision == base) {
                            "interrupted_save"
                        } else {
                            "source_conflict"
                        },
                        "",
                        "Recovered an interrupted save intent",
                    ));
                }
            }
            match schema::parse(&recovery.durable_text).and_then(|document| {
                policy::prepare_diff(&self.active, &self.defaults.resolve(&document))?;
                Ok(document)
            }) {
                Ok(document) => {
                    if finish_intent {
                        recovery.phase = Phase::Accepted;
                        let target = recovery.durable_revision.clone();
                        match self.stage_recovery(recovery, document, activate, now) {
                            Ok(()) => {
                                if activate {
                                    self.deferred_source = source.ok().map(DeferredSource::Startup);
                                } else {
                                    self.startup_source(source, false, now);
                                }
                                return;
                            }
                            Err(diagnostic) => {
                                self.diagnostic(diagnostic);
                                if let Revision::Present { digest } = target {
                                    self.quarantine_digest(digest);
                                }
                            }
                        }
                        self.initialized = true;
                        self.startup_source(source, activate, now);
                        return;
                    }
                    let saved = activate || self.preferences == document;
                    if activate {
                        self.publish(document, now);
                        self.confirmed_generation = self.identities.generation;
                    }
                    self.persisted_revision = recovery.durable_revision.clone();
                    self.durability = if saved { "saved" } else { "session_only" };
                    recovery.phase = Phase::Accepted;
                    self.durable = recovery;
                }
                Err(diagnostic) => self.diagnostic(diagnostic),
            }
        }
        self.startup_source(source, activate, now);
        self.initialized = true;
        self.changed();
    }
    fn stage_recovery(
        &mut self,
        recovery: Recovery,
        document: Document,
        activate: bool,
        now: Instant,
    ) -> Result<(), Diagnostic> {
        let transaction = self.next_transaction;
        self.next_transaction += 1;
        self.storage.submit(Job::Record {
            transaction,
            recovery: recovery.clone(),
        })?;
        self.pending = Some(Pending {
            transaction,
            expected: self.identities.clone(),
            kind: Kind::Recovery {
                record: Box::new(recovery),
                activate,
            },
            stage: Stage::Recording,
            started: now,
            candidate: Some((document, String::new())),
        });
        Ok(())
    }
    pub(super) fn observe_source(&mut self, source: Source, now: Instant) {
        if self.identities.source_revision == source.revision
            && self.stored.is_some()
            && source.bytes.as_deref() == Some(self.source_text.as_bytes())
        {
            return;
        }
        self.cancel_lease("source_conflict", now);
        self.trial_revert("source_changed", now);
        if let Some(Pending {
            kind: Kind::Recovery { activate, .. },
            ..
        }) = &mut self.pending
        {
            *activate = false;
        }
        if let Some(pending) = &self.pending {
            if matches!(
                pending.stage,
                Stage::Preparing | Stage::Ready | Stage::Marking
            ) {
                self.identities.source_revision = source.revision.clone();
                if matches!(pending.stage, Stage::Ready) {
                    let transaction = pending.transaction;
                    self.pending = None;
                    self.complete(
                        transaction,
                        "superseded",
                        Some(error("conflict", "", "Source changed before publication")),
                        now,
                    );
                }
            }
            self.deferred_source = Some(DeferredSource::Observed(source));
            return;
        }
        let Some(text) = self.inspect_source(&source) else {
            return;
        };
        if self.safe_mode {
            return;
        }
        if let Revision::Present { digest } = &source.revision
            && self.quarantine.contains(digest)
        {
            self.diagnostic(error("quarantined_source","","Rejected source will not be retried until its bytes change or an explicit apply occurs"));
            return;
        }
        let transaction = self.next_transaction;
        self.next_transaction += 1;
        if let Err(diagnostic) = self.start_prepare(
            transaction,
            Kind::File,
            self.identities.clone(),
            Document::default(),
            Edit::Document { text },
            now,
        ) {
            self.diagnostic(diagnostic);
        }
    }
    fn inspect_source(&mut self, source: &Source) -> Option<String> {
        self.identities.source_revision = source.revision.clone();
        self.changed();
        let text = match source.text() {
            Ok(text) => text.to_owned(),
            Err(diagnostic) => {
                self.stored = None;
                self.stored_fields.clear();
                self.source_text.clear();
                self.diagnostic(diagnostic);
                return None;
            }
        };
        self.stored_fields = schema::explicit_fields(&text);
        self.source_text = if source.bytes.is_none() {
            "schema_version = 1\n".into()
        } else {
            text.clone()
        };
        self.stored = if source.bytes.is_none() {
            None
        } else {
            schema::parse(&text).ok()
        };
        if source.bytes.is_none() {
            if self.initialized {
                self.diagnostic(error(
                    "source_missing",
                    "",
                    "Source is absent; active configuration is retained",
                ));
            }
            return None;
        }
        Some(text)
    }
    fn startup_source(&mut self, source: Result<Source, Diagnostic>, activate: bool, now: Instant) {
        match source {
            Ok(source) if activate => {
                let transaction = self.next_transaction;
                self.observe_source(source, now);
                if self.next_transaction != transaction {
                    self.startup_transaction = Some(transaction);
                }
            }
            Ok(source) => {
                if let Some(text) = self.inspect_source(&source)
                    && self.stored.is_none()
                    && let Err(diagnostic) = schema::parse(&text)
                {
                    self.diagnostic(diagnostic);
                }
                self.diagnostic(error("startup_reconciled", "", "Late startup storage results were reconciled without replacing session preferences"));
            }
            Err(diagnostic) => self.source_error(diagnostic, now),
        }
    }
    pub(super) fn source_error(&mut self, diagnostic: Diagnostic, now: Instant) {
        if diagnostic.code != "unstable_source" {
            self.deferred_source = None;
            self.cancel_lease("source_conflict", now);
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
                        "source_conflict",
                        "",
                        "The source cannot be read safely",
                    )),
                    now,
                );
            }
            self.identities.source_revision = Revision::Unavailable {
                code: diagnostic.code.clone(),
            };
            self.stored = None;
            self.stored_fields.clear();
            self.source_text.clear();
        }
        self.diagnostic(diagnostic);
    }
    pub(super) fn quarantine_digest(&mut self, digest: String) {
        if self.quarantine.len() == 32 {
            self.quarantine.pop_front();
        }
        if !self.quarantine.contains(&digest) {
            self.quarantine.push_back(digest);
        }
    }
}
