//! Version-two configuration messages, independent of version-one desktop commands.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Configuration wire version; desktop commands continue to use version one.
pub const VERSION: u32 = 2;

/// Exact source bytes, including a distinct absent-file state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Revision {
    /// The source path does not exist.
    Missing,
    /// SHA-256 of the UTF-8 source bytes.
    Present {
        /// Lowercase hexadecimal SHA-256.
        digest: String,
    },
    /// The source cannot be read safely; no content digest is available.
    Unavailable {
        /// Stable read-failure code.
        code: String,
    },
}

/// Optimistic concurrency identities obtained from a full snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expected {
    /// Random process identity; stale sessions cannot mutate this one.
    pub session_id: String,
    /// Publication counter, including rollbacks and previews.
    pub generation: u64,
    /// Output, seat and capability revision.
    pub topology_epoch: u64,
    /// Revision of the source the caller edited.
    pub source_revision: Revision,
}

/// Admission identity; retries must preserve both identity and payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestId {
    /// Expiring server-issued client epoch from a subscription.
    pub epoch: String,
    /// Strictly increasing sequence within that epoch.
    pub sequence: u64,
}

/// A complete TOML document or replacements of named schema fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Edit {
    /// Parse and validate a whole document.
    Document {
        /// UTF-8 TOML, bounded by the request envelope.
        text: String,
    },
    /// Replace fields; array values replace the entire array.
    Patch {
        /// Paths from `config.capabilities`, such as `animations.enabled`.
        fields: BTreeMap<String, Value>,
    },
}

/// One request per receipt connection; subscriptions remain open for events.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Must equal [`VERSION`].
    pub version: u32,
    /// Separately negotiated configuration operation.
    pub command: Command,
}

/// Configuration operations. Confirmation is exclusively local compositor input.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum Command {
    /// Read effective and stored state and all concurrency identities.
    #[serde(rename = "config.get")]
    Get,
    /// Read supported schema fields, bounds and backend restrictions.
    #[serde(rename = "config.capabilities")]
    Capabilities,
    /// Describe every connected output as [`crate::outputs::Outputs`].
    #[serde(rename = "config.outputs")]
    Outputs,
    /// Validate without publishing or persisting anything.
    #[serde(rename = "config.validate")]
    Validate {
        /// Document or field replacements to validate.
        edit: Edit,
    },
    /// Publish a complete transaction and optionally save after acceptance.
    #[serde(rename = "config.apply")]
    Apply {
        /// Idempotent admission identity.
        request_id: RequestId,
        /// State the caller edited.
        expected: Expected,
        /// Document or field replacements.
        edit: Edit,
        /// Persist only after successful activation.
        save: bool,
    },
    /// Obtain an owner token, epoch and full initial snapshot on a persistent connection.
    #[serde(rename = "config.subscribe")]
    Subscribe,
    /// Start a five-second lease with a fixed baseline.
    #[serde(rename = "config.acquire_preview")]
    AcquirePreview {
        /// Idempotent admission identity.
        request_id: RequestId,
        /// Subscription owner token.
        owner: String,
        /// State the caller edited.
        expected: Expected,
    },
    /// Extend the ordinary lease; this cannot extend a risky trial deadline.
    #[serde(rename = "config.renew_preview")]
    RenewPreview {
        /// Idempotent admission identity.
        request_id: RequestId,
        /// Subscription owner token.
        owner: String,
        /// Lease identity.
        lease: String,
    },
    /// Replace the preview relative to its fixed baseline.
    #[serde(rename = "config.preview")]
    Preview {
        /// Idempotent admission identity.
        request_id: RequestId,
        /// Subscription owner token.
        owner: String,
        /// Lease identity.
        lease: String,
        /// Baseline identities; generation remains fixed for the entire lease.
        expected: Expected,
        /// Increasing preview sequence.
        sequence: u64,
        /// Replacements relative to the baseline.
        edit: Edit,
    },
    /// Freeze the exact accepted preview and optionally persist it.
    #[serde(rename = "config.finish_preview")]
    FinishPreview {
        /// Idempotent admission identity.
        request_id: RequestId,
        /// Subscription owner token.
        owner: String,
        /// Lease identity.
        lease: String,
        /// Exact accepted sequence to finish.
        expected_sequence: u64,
        /// Persist the confirmed document.
        save: bool,
    },
    /// Cancel an owned lease and restore its baseline in a new generation.
    #[serde(rename = "config.cancel")]
    Cancel {
        /// Idempotent admission identity.
        request_id: RequestId,
        /// Subscription owner token.
        owner: String,
        /// Lease identity.
        lease: String,
    },
    /// Reconcile a receipt or uncertain reply without resubmitting work.
    #[serde(rename = "config.status")]
    Status {
        /// Original admission identity.
        request_id: RequestId,
    },
    /// Explicitly request compiled safe defaults.
    #[serde(rename = "config.reset")]
    Reset {
        /// Idempotent admission identity.
        request_id: RequestId,
        /// State the caller edited.
        expected: Expected,
        /// Persist after activation.
        save: bool,
    },
}

/// Machine-readable rejection with a human-readable explanation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Stable error code.
    pub code: String,
    /// Schema path, or the empty string for an operation-wide error.
    pub field: String,
    /// Half-open byte offsets in the source document when available.
    pub span: Option<[usize; 2]>,
    /// Explanation suitable for a settings UI.
    pub message: String,
}

/// A receipt, snapshot, capability listing or ordered subscription event.
#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    /// Always [`VERSION`].
    pub version: u32,
    /// Monotonic event sequence; reconnect starts with a complete snapshot.
    pub event_sequence: u64,
    /// Present only for a rejected operation.
    pub error: Option<Diagnostic>,
    /// Structured result described by the operation's capability contract.
    pub result: Option<Value>,
}
