//! The event loop owns one immutable active generation and a bounded transaction coordinator.
//! Storage and preparation have separate owners; completions publish only at dispatch boundaries.
mod files;
mod policy;
mod prepare;
mod previews;
mod recovery;
pub(crate) mod schema;
pub(crate) mod supervisor;
#[cfg(test)]
mod tests;
mod trial;

use crate::outputs::{self, Class, Plan, Topology};
use files::{Event, Job, Phase, Recovery, Source, Startup, Storage};
use floaters_ipc::config::{
    Command, Diagnostic, Edit, Expected, RequestId, Response, Revision, VERSION,
};
use policy::Defaults;
/// Seconds a display trial waits for confirmation once its card is on screen.
pub(crate) const TRIAL_SECONDS: u64 = trial::TRIAL_LIFETIME.as_secs();
use schema::{Document, error};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    time::{Duration, Instant},
};
use trial::{OutputChange, Trial};

const EPOCH_LIFETIME: Duration = Duration::from_secs(600);
const LEASE_LIFETIME: Duration = Duration::from_secs(5);
const PREVIEW_INTERVAL: Duration = Duration::from_nanos(16_666_667);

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

pub(crate) fn mode_identifier(timing: &Value) -> String {
    files::digest(&serde_json::to_vec(timing).expect("mode timing serializes"))
}

struct Epoch {
    owner: String,
    expires: Instant,
    high_water: Option<u64>,
    connected: bool,
}
struct Record {
    id: RequestId,
    fingerprint: String,
    transaction: u64,
    applied_generation: Option<u64>,
    result: Value,
    terminal: Option<Instant>,
}
#[derive(Clone, Copy)]
enum SaveOutcome {
    Saved,
    NotSaved,
    Uncertain,
}
impl SaveOutcome {
    fn durability(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::NotSaved => "active_not_saved",
            Self::Uncertain => "durability_uncertain",
        }
    }
}
struct Lease {
    id: String,
    owner: String,
    baseline: Document,
    baseline_durability: &'static str,
    expected: Expected,
    expires: Instant,
    ready: bool,
    sequence: Option<u64>,
    accepted: Option<u64>,
    finish: Option<(u64, u64, bool)>,
}
#[derive(Clone)]
enum Kind {
    Direct {
        save: bool,
    },
    File,
    Preview {
        sequence: u64,
    },
    Acquire,
    Finish {
        save: bool,
    },
    Cleanup,
    Recovery {
        record: Box<Recovery>,
        activate: bool,
    },
}
enum Stage {
    Preparing,
    /// Writing the pending-trial marker before a change that needs confirmation.
    Marking,
    Ready,
    /// Waiting for the event loop to apply an output plan.
    Applying,
    TimedOut,
    Recording,
    Persisting,
}
struct Pending {
    transaction: u64,
    expected: Expected,
    kind: Kind,
    stage: Stage,
    started: Instant,
    candidate: Option<(Document, String)>,
}
struct Replacement {
    transaction: u64,
    sequence: u64,
    edit: Edit,
}
struct Cancellation {
    transaction: Option<u64>,
    reason: &'static str,
}
enum DeferredSource {
    Startup(Source),
    Observed(Source),
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Worker availability, startup completion, safe mode and queued local input are independent state"
)]
pub(crate) struct Coordinator {
    active: Document,
    preferences: Document,
    confirmed_generation: u64,
    identities: Expected,
    defaults: Defaults,
    source_text: String,
    stored: Option<Document>,
    stored_fields: BTreeSet<String>,
    durable: Recovery,
    persisted_revision: Revision,
    durability: &'static str,
    durability_before_record_error: Option<&'static str>,
    diagnostics: VecDeque<Diagnostic>,
    quarantine: VecDeque<String>,
    epochs: BTreeMap<String, Epoch>,
    records: VecDeque<Record>,
    lease: Option<Lease>,
    pending: Option<Pending>,
    replacement: Option<Replacement>,
    deferred_source: Option<DeferredSource>,
    deferred_startup: Option<Startup>,
    next_transaction: u64,
    event_sequence: u64,
    last_publication: Instant,
    storage: Storage,
    preparation: prepare::Worker,
    storage_available: bool,
    initialized: bool,
    safe_mode: bool,
    outputs: Value,
    emergency_requested: bool,
    stall_recovery_requested: bool,
    /// Transaction that activates the file read at startup.
    startup_transaction: Option<u64>,
    cancellation: Option<Cancellation>,
    available_modes: Value,
    startup_started: Instant,
    /// Connected outputs as the backend describes them.
    topology: Topology,
    /// Connector of the primary output in the applied plan.
    primary: Option<String>,
    output_change: Option<OutputChange>,
    trial: Option<Trial>,
}

impl Coordinator {
    pub(crate) fn start(
        options: &crate::cli::Options,
        cursor: &crate::cursor::Settings,
        wake: Option<smithay::reexports::calloop::ping::Ping>,
    ) -> anyhow::Result<Self> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|p| p.join(".config")))
            .ok_or_else(|| {
                anyhow::anyhow!("HOME or XDG_CONFIG_HOME is required for configuration")
            })?;
        let state_home = std::env::var_os("XDG_STATE_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(|p| p.join(".local/state")))
            .ok_or_else(|| {
                anyhow::anyhow!("HOME or XDG_STATE_HOME is required for configuration recovery")
            })?;
        let path = options
            .config
            .clone()
            .unwrap_or_else(|| config_home.join("floaters/config.toml"));
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()?.join(path)
        };
        let defaults = Defaults::launch(options, cursor);
        let state = state_home
            .join("floaters")
            .join(files::digest(path.as_os_str().as_encoded_bytes()));
        Self::open_with_wake(path, state, defaults, options.safe_mode, wake)
    }
    #[cfg(test)]
    fn open(
        path: PathBuf,
        state: PathBuf,
        defaults: Defaults,
        safe_mode: bool,
    ) -> anyhow::Result<Self> {
        Self::open_with_wake(path, state, defaults, safe_mode, None)
    }
    fn open_with_wake(
        path: PathBuf,
        state: PathBuf,
        defaults: Defaults,
        safe_mode: bool,
        wake: Option<smithay::reexports::calloop::ping::Ping>,
    ) -> anyhow::Result<Self> {
        let mut preferences = Document::default();
        if safe_mode {
            preferences.animations.enabled = false;
        }
        let active = defaults.resolve(&preferences);
        let empty = "schema_version = 1\n".to_owned();
        Ok(Self {
            active,
            preferences,
            confirmed_generation: 1,
            identities: Expected {
                session_id: files::token()?,
                generation: 1,
                topology_epoch: 1,
                source_revision: Revision::Missing,
            },
            defaults,
            source_text: empty.clone(),
            stored: None,
            stored_fields: BTreeSet::new(),
            durable: Recovery {
                version: 1,
                durable_text: empty,
                durable_revision: Revision::Missing,
                phase: Phase::Accepted,
            },
            persisted_revision: Revision::Missing,
            durability: "session_only",
            durability_before_record_error: None,
            diagnostics: VecDeque::new(),
            quarantine: VecDeque::new(),
            epochs: BTreeMap::new(),
            records: VecDeque::new(),
            lease: None,
            pending: None,
            replacement: None,
            deferred_source: None,
            deferred_startup: None,
            next_transaction: 1,
            event_sequence: 1,
            last_publication: Instant::now(),
            // Safe mode ignores the file, so it doesn't create one either.
            storage: Storage::start_with_wake(path, state, !safe_mode, wake.clone())?,
            preparation: prepare::Worker::start(wake)?,
            storage_available: true,
            initialized: false,
            safe_mode,
            outputs: json!([]),
            emergency_requested: false,
            stall_recovery_requested: false,
            startup_transaction: None,
            cancellation: None,
            available_modes: json!([]),
            startup_started: Instant::now(),
            topology: Topology::default(),
            primary: None,
            output_change: None,
            trial: None,
        })
    }
    pub(crate) fn active(&self) -> &Document {
        &self.active
    }
    pub(crate) fn generation(&self) -> u64 {
        self.identities.generation
    }
    pub(crate) fn event_sequence(&self) -> u64 {
        self.event_sequence
    }
    fn changed(&mut self) {
        self.event_sequence = self
            .event_sequence
            .checked_add(1)
            .expect("configuration event counter exhausted");
    }
    fn diagnostic(&mut self, diagnostic: Diagnostic) {
        if self.diagnostics.back().is_some_and(|old| {
            old.code == diagnostic.code
                && old.field == diagnostic.field
                && old.message == diagnostic.message
                && old.span == diagnostic.span
        }) {
            return;
        }
        tracing::warn!(code = %diagnostic.code, field = %diagnostic.field, message = %diagnostic.message, "configuration rejected or degraded");
        if self.diagnostics.len() == 32 {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(diagnostic);
        self.changed();
    }
    pub(crate) fn snapshot(&self) -> Value {
        json!({"identities":self.identities,"active_generation":self.identities.generation,"confirmed_generation":self.confirmed_generation,
            "effective":schema::value(&self.active),"preferences":schema::value(&self.preferences),"stored":self.stored.as_ref().map(schema::value),"stored_document":self.source_text,
            "origins":self.defaults.origins(&self.active,&self.preferences,self.stored.as_ref(),&self.stored_fields,self.lease.is_some()),"locks":self.defaults.locks,
            "persisted_revision":self.persisted_revision,"durability":self.durability,"storage_available":self.storage_available,"initialized":self.initialized,"safe_mode":self.safe_mode,
            "trial":self.trial_snapshot(Instant::now()),"preview":self.lease.as_ref().map(|l|json!({"lease":l.id,"baseline_generation":l.expected.generation,"accepted_sequence":l.accepted,"received_sequence":l.sequence,"ready":l.ready,"finishing":l.finish.is_some(),"cancelling":self.cancellation.is_some(),"expires_in_ms":l.expires.saturating_duration_since(Instant::now()).as_millis()})),
            "transaction":self.pending.as_ref().map(|p|json!({"transaction_id":p.transaction,"state":match p.stage{Stage::Preparing|Stage::Marking=>"preparing",Stage::Ready=>"ready",Stage::Applying=>"applying",Stage::Recording|Stage::Persisting=>"persisting",Stage::TimedOut=>"recovery_required"}})),
            "diagnostics":self.diagnostics,"outputs":self.outputs,"quarantined_digests":self.quarantine})
    }
    pub(crate) fn subscription_snapshot(&self) -> Value {
        let mut snapshot = self.snapshot();
        if let Some(origins) = snapshot.get_mut("origins").and_then(Value::as_object_mut) {
            for origin in origins.values_mut() {
                if let Some(origin) = origin.as_object_mut() {
                    origin.remove("stored_value");
                }
            }
        }
        for key in ["stored_document", "stored", "quarantined_digests"] {
            snapshot
                .as_object_mut()
                .expect("snapshot is an object")
                .remove(key);
        }
        snapshot
    }
    pub(crate) fn response(&self, result: Result<Value, Diagnostic>) -> Response {
        match result {
            Ok(result) => Response {
                version: VERSION,
                event_sequence: self.event_sequence,
                error: None,
                result: Some(result),
            },
            Err(error) => Response {
                version: VERSION,
                event_sequence: self.event_sequence,
                error: Some(error),
                result: None,
            },
        }
    }
    pub(crate) fn subscribe(&mut self, now: Instant) -> Result<(String, Value), Diagnostic> {
        self.expire_records(now);
        if self.epochs.values().filter(|e| e.connected).count() >= 8 || self.epochs.len() >= 32 {
            return Err(error(
                "busy",
                "",
                "Subscription or client epoch capacity exhausted",
            ));
        }
        let epoch = files::token().map_err(|e| error("entropy_unavailable", "", e.to_string()))?;
        let owner = files::token().map_err(|e| error("entropy_unavailable", "", e.to_string()))?;
        self.epochs.insert(
            epoch.clone(),
            Epoch {
                owner: owner.clone(),
                expires: now + EPOCH_LIFETIME,
                high_water: None,
                connected: true,
            },
        );
        Ok((
            owner.clone(),
            json!({"owner":owner,"client_epoch":epoch,"epoch_lifetime_ms":600_000,"snapshot":self.subscription_snapshot()}),
        ))
    }
    pub(crate) fn disconnected(&mut self, owner: &str, _now: Instant) {
        for epoch in self.epochs.values_mut() {
            if epoch.owner == owner {
                epoch.connected = false;
            }
        }
        if self.lease.as_ref().is_some_and(|l| l.owner == owner)
            || self
                .trial
                .as_ref()
                .is_some_and(|trial| trial.owner.as_deref() == Some(owner))
        {
            self.cancellation.get_or_insert(Cancellation {
                transaction: None,
                reason: "owner_disconnected",
            });
        }
    }
    pub(crate) fn request(&mut self, command: &Command, now: Instant) -> Result<Value, Diagnostic> {
        match command {
            Command::Get => return Ok(self.snapshot()),
            Command::Capabilities => {
                let mut capabilities = policy::capabilities();
                capabilities["outputs"] = self.outputs.clone();
                capabilities["available_modes"] = self.available_modes.clone();
                return Ok(capabilities);
            }
            Command::Outputs => {
                let outputs = floaters_ipc::outputs::Outputs {
                    topology_epoch: self.identities.topology_epoch,
                    outputs: self.current_plan().describe(&self.topology),
                };
                return serde_json::to_value(outputs)
                    .map_err(|e| error("internal", "", e.to_string()));
            }
            Command::Validate { edit } => {
                self.defaults.check_edit(edit, &self.preferences)?;
                let document = schema::edit(&self.preferences, edit)?;
                let resolved = self.defaults.resolve(&document);
                policy::prepare_diff(&self.active, &resolved)?;
                let class = self.output_class(&resolved)?.map(|(_, class)| class);
                return Ok(
                    json!({"valid":true,"effective":schema::value(&resolved),"preparation_required":true,"confirmation_required":class == Some(Class::Confirm)}),
                );
            }
            Command::Status { request_id } => return self.status(request_id, now),
            Command::Subscribe => {
                return Err(error(
                    "subscription_required",
                    "",
                    "Use a persistent subscription connection",
                ));
            }
            _ => {}
        }
        let (Command::Apply { request_id: id, .. }
        | Command::RenewPreview { request_id: id, .. }
        | Command::AcquirePreview { request_id: id, .. }
        | Command::Preview { request_id: id, .. }
        | Command::FinishPreview { request_id: id, .. }
        | Command::Cancel { request_id: id, .. }
        | Command::Reset { request_id: id, .. }) = command
        else {
            unreachable!("nonmutating commands returned")
        };
        let fingerprint =
            files::digest(&serde_json::to_vec(command).expect("wire request serializes"));
        if let Some(result) = self.admit(id, &fingerprint, now)? {
            return Ok(result);
        }
        let transaction = self.next_transaction;
        self.next_transaction = self
            .next_transaction
            .checked_add(1)
            .expect("transaction counter exhausted");
        let receipt = json!({"transaction_id":transaction,"state":"received","active_generation":self.identities.generation});
        self.records.push_back(Record {
            id: id.clone(),
            fingerprint,
            transaction,
            applied_generation: None,
            result: receipt.clone(),
            terminal: None,
        });
        let result = self.mutate(command, transaction, now);
        if let Err(diagnostic) = result {
            self.complete(transaction, "rejected", Some(diagnostic), now);
        }
        Ok(self
            .records
            .iter()
            .find(|r| r.transaction == transaction)
            .map_or(receipt, |r| r.result.clone()))
    }
    fn mutate(
        &mut self,
        command: &Command,
        transaction: u64,
        now: Instant,
    ) -> Result<(), Diagnostic> {
        if !self.initialized {
            return Err(error("busy", "", "Startup recovery is still preparing"));
        }
        match command {
            Command::RenewPreview { owner, lease, .. } => {
                self.check_owner(owner, lease, now)?;
                self.lease.as_mut().expect("lease validated").expires = now + LEASE_LIFETIME;
                self.complete(transaction, "committed", None, now);
                Ok(())
            }
            Command::Apply {
                expected,
                edit,
                save,
                ..
            } => {
                self.check_idle()?;
                self.check_expected(expected)?;
                self.defaults.check_edit(edit, &self.preferences)?;
                self.start_prepare(
                    transaction,
                    Kind::Direct { save: *save },
                    expected.clone(),
                    self.preferences.clone(),
                    edit.clone(),
                    now,
                )
            }
            Command::Reset { expected, save, .. } => {
                self.check_idle()?;
                self.check_expected(expected)?;
                self.start_prepare(
                    transaction,
                    Kind::Direct { save: *save },
                    expected.clone(),
                    self.preferences.clone(),
                    Edit::Document {
                        text: "schema_version = 1\n[animations]\nenabled = false\n".into(),
                    },
                    now,
                )
            }
            Command::AcquirePreview {
                owner, expected, ..
            } => self.acquire_preview(owner, expected, transaction, now),
            Command::Preview { .. } => self.update_preview(command, transaction, now),
            Command::FinishPreview {
                owner,
                lease,
                expected_sequence,
                save,
                ..
            } => {
                self.check_owner(owner, lease, now)?;
                let current = self.lease.as_mut().expect("lease validated");
                if current.finish.is_some() || current.sequence != Some(*expected_sequence) {
                    return Err(error(
                        "invalid_sequence",
                        "",
                        "Finish must name the newest admitted sequence",
                    ));
                }
                if current.accepted != Some(*expected_sequence)
                    && self.pending.is_none()
                    && self.replacement.is_none()
                {
                    return Err(error(
                        "failed_sequence",
                        "",
                        "The named sequence failed validation",
                    ));
                }
                current.finish = Some((transaction, *expected_sequence, *save));
                self.maybe_finish(now);
                Ok(())
            }
            Command::Cancel { owner, lease, .. } => {
                if self.trial.as_ref().is_some_and(|trial| &trial.id == lease) {
                    return self.cancel_trial(owner, transaction, now);
                }
                self.check_owner(owner, lease, now)?;
                self.cancellation = Some(Cancellation {
                    transaction: Some(transaction),
                    reason: "cancelled",
                });
                Ok(())
            }
            _ => unreachable!("mutating command required"),
        }
    }
    /// Admits `config.cancel` for the running trial; it reverts at the next dispatch boundary.
    fn cancel_trial(
        &mut self,
        owner: &str,
        transaction: u64,
        now: Instant,
    ) -> Result<(), Diagnostic> {
        self.owner_connected(owner, now)?;
        if self.cancellation.is_some()
            || self
                .trial
                .as_ref()
                .is_none_or(|trial| trial.owner.as_deref() != Some(owner))
        {
            return Err(error(
                "unknown_lease",
                "",
                "Trial is absent or owned by another subscription",
            ));
        }
        self.cancellation = Some(Cancellation {
            transaction: Some(transaction),
            reason: "cancelled",
        });
        Ok(())
    }
    fn check_expected(&self, expected: &Expected) -> Result<(), Diagnostic> {
        if expected == &self.identities {
            Ok(())
        } else {
            Err(error(
                "conflict",
                "",
                "Session, generation, topology or source revision changed",
            ))
        }
    }
    fn check_idle(&self) -> Result<(), Diagnostic> {
        if self.pending.is_some()
            || self.lease.is_some()
            || self.cancellation.is_some()
            || self.trial.is_some()
        {
            Err(error("busy", "", "Another transaction owns configuration"))
        } else {
            Ok(())
        }
    }
    fn owner_connected(&self, owner: &str, now: Instant) -> Result<(), Diagnostic> {
        if self
            .epochs
            .values()
            .any(|e| e.owner == owner && e.connected && e.expires > now)
        {
            Ok(())
        } else {
            Err(error(
                "owner_disconnected",
                "",
                "Subscription owner is absent or expired",
            ))
        }
    }
    fn check_owner(&self, owner: &str, lease: &str, now: Instant) -> Result<(), Diagnostic> {
        self.owner_connected(owner, now)?;
        if self.cancellation.is_some() {
            return Err(error("busy", "", "Lease cancellation is already admitted"));
        }
        if self
            .lease
            .as_ref()
            .is_some_and(|l| l.owner == owner && l.id == lease && l.expires > now)
        {
            Ok(())
        } else {
            Err(error(
                "unknown_lease",
                "",
                "Lease is absent, expired or owned by another subscription",
            ))
        }
    }
    fn expire_records(&mut self, now: Instant) {
        self.records.retain(|r| {
            r.terminal
                .is_none_or(|time| now.saturating_duration_since(time) < EPOCH_LIFETIME)
        });
        self.epochs.retain(|_, e| e.expires > now);
    }
    fn admit(
        &mut self,
        id: &RequestId,
        fingerprint: &str,
        now: Instant,
    ) -> Result<Option<Value>, Diagnostic> {
        self.expire_records(now);
        let epoch = self
            .epochs
            .get_mut(&id.epoch)
            .ok_or_else(|| error("expired_epoch", "", "Client epoch is unknown or expired"))?;
        if let Some(record) = self.records.iter().find(|r| r.id == *id) {
            return if record.fingerprint == fingerprint {
                Ok(Some(record.result.clone()))
            } else {
                Err(error(
                    "request_id_reused",
                    "",
                    "Request ID was already registered with another payload",
                ))
            };
        }
        if epoch.high_water.is_some_and(|high| id.sequence <= high) {
            return Err(error(
                "unknown",
                "",
                "Result was evicted; reconcile state before making another edit",
            ));
        }
        if self.records.len() >= 256 {
            if let Some(index) = self.records.iter().position(|r| r.terminal.is_some()) {
                self.records.remove(index);
            } else {
                return Err(error("busy", "", "Every result slot is in flight"));
            }
        }
        epoch.high_water = Some(id.sequence);
        Ok(None)
    }
    fn status(&mut self, id: &RequestId, now: Instant) -> Result<Value, Diagnostic> {
        self.expire_records(now);
        if !self.epochs.contains_key(&id.epoch) {
            return Err(error(
                "expired_epoch",
                "",
                "Client epoch is unknown or expired",
            ));
        }
        self.records
            .iter()
            .find(|r| r.id == *id)
            .map(|r| r.result.clone())
            .ok_or_else(|| {
                error(
                    "unknown",
                    "",
                    "Unknown result requires snapshot reconciliation",
                )
            })
    }
    fn set_result(&mut self, transaction: u64, result: Value) {
        if let Some(record) = self
            .records
            .iter_mut()
            .find(|r| r.transaction == transaction)
        {
            record.result = result;
        }
        self.changed();
    }
    fn complete(
        &mut self,
        transaction: u64,
        state: &str,
        diagnostic: Option<Diagnostic>,
        now: Instant,
    ) {
        let diagnostic = serde_json::to_value(diagnostic).expect("diagnostic serializes");
        if let Some(record) = self
            .records
            .iter_mut()
            .find(|r| r.transaction == transaction)
        {
            record.result = json!({"transaction_id":transaction,"state":state,"applied_generation":record.applied_generation,"active_generation":self.identities.generation,"confirmed_generation":self.confirmed_generation,"persisted_revision":self.persisted_revision,"durability":self.durability,"active_durability":self.durability,"error":diagnostic});
            record.terminal = Some(now);
        }
        self.changed();
    }
    fn note_applied(&mut self, transaction: u64) {
        if let Some(record) = self
            .records
            .iter_mut()
            .find(|record| record.transaction == transaction)
        {
            record.applied_generation = Some(self.identities.generation);
        }
    }
    fn complete_save(
        &mut self,
        transaction: u64,
        outcome: SaveOutcome,
        diagnostic: Option<Diagnostic>,
        now: Instant,
    ) {
        self.complete(transaction, "committed", diagnostic, now);
        if let Some(record) = self
            .records
            .iter_mut()
            .find(|record| record.transaction == transaction)
        {
            record.result["durability"] = json!(outcome.durability());
            record.result["saved_generation"] = json!(if matches!(outcome, SaveOutcome::Saved) {
                record.applied_generation
            } else {
                None
            });
        }
    }
    fn pending_affects_active(&self, pending: &Pending) -> bool {
        pending.candidate.as_ref().map_or_else(
            || {
                self.records
                    .iter()
                    .find(|record| record.transaction == pending.transaction)
                    .and_then(|record| record.applied_generation)
                    == Some(self.identities.generation)
            },
            |(document, _)| document == &self.preferences,
        )
    }
    fn mark_recovery_record_pending(&mut self) {
        // Record errors overlay runtime durability; a newer publication can replace that status.
        if self.durability != "recovery_record_pending" {
            self.durability_before_record_error = Some(self.durability);
        }
        self.durability = "recovery_record_pending";
    }
    fn reconcile_record_durability(&mut self) {
        if let Some(durability) = self.durability_before_record_error.take()
            && self.durability == "recovery_record_pending"
        {
            self.durability = durability;
        }
    }
    fn start_prepare(
        &mut self,
        transaction: u64,
        kind: Kind,
        expected: Expected,
        base: Document,
        edit: Edit,
        now: Instant,
    ) -> Result<(), Diagnostic> {
        if matches!(kind, Kind::Direct { save: true } | Kind::File) && !self.storage_available {
            return Err(error(
                "storage_unavailable",
                "",
                "Durable changes require storage service",
            ));
        }
        self.output_change = None;
        self.preparation.submit(prepare::Job {
            transaction,
            base,
            source_text: matches!(kind, Kind::Direct { save: true } | Kind::File)
                .then(|| self.source_text.clone()),
            edit,
        })?;
        self.pending = Some(Pending {
            transaction,
            expected,
            kind,
            stage: Stage::Preparing,
            started: now,
            candidate: None,
        });
        self.set_result(
            transaction,
            json!({"transaction_id":transaction,"state":"preparing"}),
        );
        Ok(())
    }
    fn publish(&mut self, document: Document, now: Instant) {
        self.active = self.defaults.resolve(&document);
        self.preferences = document;
        self.identities.generation = self
            .identities
            .generation
            .checked_add(1)
            .expect("configuration generation exhausted");
        self.last_publication = now;
        self.changed();
    }
    pub(crate) fn poll(&mut self, now: Instant) {
        if !self.initialized
            && self.pending.is_none()
            && now.saturating_duration_since(self.startup_started) >= Duration::from_secs(5)
        {
            self.storage_available = false;
            self.initialized = true;
            self.diagnostic(error(
                "storage_unavailable",
                "",
                "Startup storage read exceeded its deadline; safe policy remains available",
            ));
        }
        if let Some(cancellation) = self.cancellation.take() {
            if self.lease.is_none() && self.trial.is_some() {
                self.trial_revert(cancellation.reason, now);
            } else {
                self.cancel_lease(cancellation.reason, now);
            }
            if let Some(transaction) = cancellation.transaction {
                self.complete(transaction, "committed", None, now);
            }
        }
        if std::mem::take(&mut self.emergency_requested) {
            self.emergency_reset(now);
        }
        if std::mem::take(&mut self.stall_recovery_requested) {
            self.recover_from_stall(now);
        }
        self.check_worker_deadline(now);
        for _ in 0..8 {
            match self.storage.poll() {
                Ok(event) => self.storage_event(event, now),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.storage_available = false;
                    break;
                }
            }
        }
        if let Ok(prepared) = self.preparation.poll() {
            self.prepared(prepared, now);
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|p| matches!(p.stage, Stage::Ready))
            && now.saturating_duration_since(self.last_publication) >= PREVIEW_INTERVAL
        {
            self.activate(now);
        }
        self.poll_output_change(now);
        self.poll_trial(now);
        if self.lease.as_ref().is_some_and(|l| l.expires <= now) {
            self.cancel_lease("lease_expired", now);
        }
        self.maybe_finish(now);
        if self.pending.is_none()
            && let Some(startup) = self.deferred_startup.take()
        {
            self.startup(startup, now);
        }
        if self.pending.is_none()
            && let Some(DeferredSource::Startup(source) | DeferredSource::Observed(source)) =
                self.deferred_source.take()
        {
            self.observe_source(source, now);
        }
    }
    fn check_worker_deadline(&mut self, now: Instant) {
        let timed_out = self.pending.as_ref().is_some_and(|pending| {
            !matches!(pending.stage, Stage::TimedOut)
                && now.saturating_duration_since(pending.started)
                    >= if matches!(
                        pending.stage,
                        Stage::Recording | Stage::Persisting | Stage::Marking
                    ) {
                        Duration::from_secs(5)
                    } else {
                        Duration::from_secs(2)
                    }
        });
        if timed_out && let Some(mut pending) = self.pending.take() {
            let storage = matches!(
                pending.stage,
                Stage::Recording | Stage::Persisting | Stage::Marking
            );
            let saves_document = matches!(
                pending.kind,
                Kind::Direct { save: true } | Kind::File | Kind::Finish { save: true }
            );
            let runtime_applied = matches!(
                pending.kind,
                Kind::Direct { .. } | Kind::File | Kind::Finish { .. }
            );
            if storage {
                self.storage_available = false;
                if !saves_document {
                    self.mark_recovery_record_pending();
                } else if self.pending_affects_active(&pending) {
                    self.durability = "durability_uncertain";
                }
            }
            let diagnostic = Some(error(
                "deadline_exceeded",
                "",
                "Worker deadline exceeded; late results cannot publish",
            ));
            if storage && saves_document {
                self.complete_save(pending.transaction, SaveOutcome::Uncertain, diagnostic, now);
            } else {
                self.complete(
                    pending.transaction,
                    if storage && runtime_applied {
                        "committed"
                    } else {
                        "rejected"
                    },
                    diagnostic,
                    now,
                );
            }
            self.cancel_lease("deadline_exceeded", now);
            if storage {
                if let Some(record) = self
                    .records
                    .iter_mut()
                    .find(|record| record.transaction == pending.transaction)
                {
                    record.terminal = None;
                }
                pending.stage = Stage::TimedOut;
                self.pending = Some(pending);
            }
        }
    }
    fn prepared(&mut self, prepared: prepare::Prepared, now: Instant) {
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
    fn activate(&mut self, now: Instant) {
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
    fn finish_activation(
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
    fn output_class(&self, resolved: &Document) -> Result<Option<(Plan, Class)>, Diagnostic> {
        let plan = outputs::resolve(&resolved.outputs, &self.topology)?;
        let current = outputs::resolve(&self.active.outputs, &self.topology)
            .unwrap_or_else(|_| self.current_plan());
        let class = outputs::classify(&current, &plan, &self.topology)?;
        Ok((class != Class::Unchanged).then_some((plan, class)))
    }
    #[cfg(test)]
    pub(crate) fn topology(&mut self, outputs: Value, now: Instant) {
        let described = self.topology.clone();
        self.update_topology(outputs, described, now);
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
    fn recover_from_stall(&mut self, now: Instant) {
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
    pub(crate) fn request_emergency_reset(&mut self) {
        self.emergency_requested = true;
    }
    pub(crate) fn request_stall_recovery(&mut self) {
        self.stall_recovery_requested = true;
    }
    /// Whether configuration has in-flight work or timers that need short-cadence polling.
    pub(crate) fn has_active_work(&self) -> bool {
        !self.initialized
            || self.pending.is_some()
            || self.lease.is_some()
            || self.trial.is_some()
            || self.output_change.is_some()
            || self.cancellation.is_some()
            || self.emergency_requested
            || self.stall_recovery_requested
            || self.deferred_source.is_some()
            || self.deferred_startup.is_some()
    }
    /// Next poll interval: 8 ms while active transactions, leases or trials are running,
    /// otherwise 250 ms solely for supervisor heartbeats (2 s stall threshold).
    pub(crate) fn next_poll_delay(&self) -> Duration {
        if self.has_active_work() {
            Duration::from_millis(8)
        } else {
            Duration::from_millis(250)
        }
    }
}

impl crate::protocol::State {
    pub(crate) fn start_configuration(
        &mut self,
        options: &crate::cli::Options,
    ) -> anyhow::Result<()> {
        let (wake, wake_source) = smithay::reexports::calloop::ping::make_ping()?;
        self.handle
            .insert_source(wake_source, |(), (), state| {
                state.config_poll_due = true;
            })
            .map_err(|e| e.error)?;
        self.config = Some(Coordinator::start(
            options,
            &self.cursor_theme.settings,
            Some(wake),
        )?);
        let active = self
            .config
            .as_ref()
            .expect("configuration initialized")
            .active();
        let (animations, keyboard) = (active.animations.clone(), active.keyboard.clone());
        self.stylus.acceleration = active.stylus.acceleration;
        self.animations.configure(animations);
        self.apply_keyboard(&keyboard);
        self.handle
            .insert_source(
                smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(8)),
                |_, (), state| {
                    state.config_poll_due = true;
                    let delay = state
                        .config
                        .as_ref()
                        .map_or(Duration::from_millis(250), Coordinator::next_poll_delay);
                    smithay::reexports::calloop::timer::TimeoutAction::ToDuration(delay)
                },
            )
            .map_err(|e| e.error)?;
        self.config_topology_dirty = true;
        self.poll_configuration();
        Ok(())
    }
    /// Arms a short 8 ms poll timer whenever configuration has active work (transactions, leases
    /// or trials) while the idle heartbeat timer may be sleeping for 250 ms.
    fn arm_config_fast_timer(&mut self) {
        let active = self
            .config
            .as_ref()
            .is_some_and(Coordinator::has_active_work);
        if !active || self.config_fast_timer.is_some() {
            return;
        }
        if let Ok(token) = self.handle.insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(8)),
            |_, (), state| {
                state.config_poll_due = true;
                if state
                    .config
                    .as_ref()
                    .is_some_and(Coordinator::has_active_work)
                {
                    smithay::reexports::calloop::timer::TimeoutAction::ToDuration(
                        Duration::from_millis(8),
                    )
                } else {
                    state.config_fast_timer = None;
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                }
            },
        ) {
            self.config_fast_timer = Some(token);
        }
    }
    /// Runs [`Self::poll_configuration`] only when a worker wakeup, timer, IPC or output
    /// change marked it due, avoiding per-input-event JSON serialization at 2000-8000 Hz.
    pub(crate) fn poll_configuration_if_due(&mut self) {
        if std::mem::take(&mut self.config_poll_due) {
            self.poll_configuration();
        }
    }
    /// Session outputs and seat activity, as `config.get` reports them.
    pub(crate) fn topology_value(&self) -> Value {
        let native = self.backend.as_ref().map(|backend| {
            backend.outputs.iter().map(|output| json!({
            "identity":{"connector":output.output.name(),"make":null,"model":null,"serial":null},
            "identity_source":"connector_fallback","session_output":output.id.0,
        })).collect::<Vec<_>>()
        });
        json!({"active":self.backend.as_ref().map_or_else(||self.nested.as_ref().is_none_or(|nested|nested.window.has_focus()),|b|b.active),"native":native,"outputs":self.output_areas().into_iter().map(|(id,rect)|json!({"session_output":id.0,"geometry":[rect.x(),rect.y(),i64::from(rect.width()),i64::from(rect.height())]})).collect::<Vec<_>>()})
    }
    pub(crate) fn poll_configuration(&mut self) {
        if supervisor::progress()
            && let Some(config) = &mut self.config
        {
            config.request_stall_recovery();
        }
        let topology_dirty = std::mem::take(&mut self.config_topology_dirty);
        let now = Instant::now();
        let mut described = if topology_dirty {
            let outputs = self.topology_value();
            let described = self.describe_outputs();
            if let Some(config) = &mut self.config {
                if config.outputs != outputs {
                    config.available_modes = self.backend.as_ref().map_or_else(
                        || json!([]),
                        |backend| {
                            json!(
                                backend
                                    .outputs
                                    .iter()
                                    .map(|output| json!({"connector":output.output.name(),"modes":output.configuration_modes}))
                                    .collect::<Vec<_>>()
                            )
                        },
                    );
                }
                config.update_topology(outputs, described.clone(), now);
            }
            Some(described)
        } else {
            None
        };
        let Some(config) = &mut self.config else {
            return;
        };
        let previous = config.generation();
        let previous_events = config.event_sequence();
        config.poll(now);
        let applied_outputs = self.apply_requested_outputs(now);
        if applied_outputs {
            described = None;
        }
        self.sync_confirm_card(now);
        let Some(config) = &mut self.config else {
            return;
        };
        let generation_changed = previous != config.generation();
        let events_changed = previous_events != config.event_sequence();
        if generation_changed {
            let settings = config.active().clone();
            self.stylus.acceleration = settings.stylus.acceleration;
            self.animations.configure(settings.animations.clone());
            self.apply_keyboard(&settings.keyboard);
            for managed in self.windows.values_mut() {
                managed.decoration.configure(settings.decorations.clone());
            }
            self.configure_windows();
            for (id, _) in self.output_areas() {
                self.request_output_redraw(id);
            }
        }
        if topology_dirty || generation_changed || applied_outputs {
            self.reconcile_outputs_with(described);
        }
        if generation_changed || events_changed {
            self.mark_ipc_dirty();
        }
        self.arm_config_fast_timer();
    }
}
