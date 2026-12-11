//! The compositor connection, on a worker thread so the UI never waits for IPC.
//!
//! The worker keeps one `config.subscribe` connection open for its lifetime. The subscription's
//! owner token ties a display trial to this app: if the app dies mid-trial, the compositor
//! reverts. Every snapshot the subscription delivers updates the identities an apply must name;
//! when the topology epoch moves, the worker fetches `config.outputs` again on a one-request
//! connection and reports a new [`Topology`].
//!
//! Apply sends one `config.apply` with `save: true` and then follows the transaction with
//! `config.status` until it ends. A reply that never arrives is reconciled through
//! `config.status` under the same request id; the worker never sends a mutation twice.
//!
//! Threading: [`Client::start`] spawns the worker and [`Client`] owns it; dropping the client
//! stops the worker and joins it, which takes at most one request timeout (2 s). Events go out
//! through the sink the caller supplies, which runs on the worker thread.
use crate::model::Topology;
use anyhow::{Context as _, Result, anyhow, bail};
use floaters_ipc::config::{self, Command, Edit, Expected, RequestId, Response, VERSION};
use floaters_ipc::outputs::Outputs;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How long a one-request connection may take, as the compositor allows.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the worker waits on the subscription before checking for requests.
const POLL: Duration = Duration::from_millis(50);
/// How often a running transaction's status is asked for.
const STATUS_INTERVAL: Duration = Duration::from_millis(200);
/// How long the worker waits between connection attempts.
const RECONNECT: Duration = Duration::from_secs(1);
/// A transaction that hasn't ended after this long is reported as unknown.
const TRANSACTION_LIMIT: Duration = Duration::from_secs(60);
/// The compositor caps subscription queues at 64 KiB; one event can't be longer.
const MAX_EVENT: usize = 1_048_576;
/// Resubscribe this long before the client epoch expires, so requests never name a dead epoch.
const EPOCH_MARGIN: Duration = Duration::from_secs(30);
/// Requests the UI may queue before [`Client::send`] refuses more.
const QUEUE: usize = 8;

/// What the worker tells the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A subscription is open.
    Connected,
    /// The outputs as the compositor describes them now.
    Topology(Box<Topology>),
    /// The compositor answered `config.outputs` with this explanation instead of outputs.
    Unavailable(String),
    /// The compositor can't be reached; the worker keeps trying.
    Disconnected(String),
    /// How the change Apply sent is going.
    Transaction(Progress),
}

/// The state of the change Apply sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    /// Admitted and in progress.
    Pending,
    /// On screen, reverting unless the user keeps it on the compositor's card.
    Trial {
        /// Time left before the compositor reverts, once the countdown runs. `None` while the
        /// compositor waits for its card to reach every screen, which starts the countdown.
        remaining: Option<Duration>,
    },
    /// In effect. `saved` is false when the compositor couldn't write the configuration file.
    Committed {
        /// Whether the change was saved for the next session.
        saved: bool,
    },
    /// Refused, with the compositor's explanation; nothing changed.
    Rejected(String),
    /// Undone after a trial that wasn't kept.
    Reverted,
    /// The outcome couldn't be learned.
    Unknown(String),
}

/// What the UI asks of the worker.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Apply and save these `config.apply` patch fields, which the UI built at
    /// `topology_epoch`. A different epoch on the compositor rejects the change.
    Apply {
        /// The patch.
        fields: BTreeMap<String, Value>,
        /// The epoch of the outputs the edits were made against.
        topology_epoch: u64,
    },
    /// Revert the running trial.
    Cancel,
}

enum Message {
    Request(Request),
    Shutdown,
}

/// The owner of the IPC worker thread.
pub struct Client {
    messages: SyncSender<Message>,
    thread: Option<JoinHandle<()>>,
}

impl Client {
    /// Starts a worker talking to the compositor at `socket`, sending events to `sink` until it
    /// returns `false`.
    ///
    /// # Errors
    /// When the thread can't be spawned.
    pub fn start(
        socket: PathBuf,
        sink: impl Fn(Event) -> bool + Send + 'static,
    ) -> std::io::Result<Self> {
        let (messages, inbox) = mpsc::sync_channel(QUEUE);
        let thread = std::thread::Builder::new()
            .name("display-ipc".into())
            .spawn(move || Worker::new(socket, sink, inbox).run())?;
        Ok(Self {
            messages,
            thread: Some(thread),
        })
    }

    /// Queues `request`. Returns `false` when the worker has stopped or is too far behind.
    pub fn send(&self, request: Request) -> bool {
        self.messages.try_send(Message::Request(request)).is_ok()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // A full queue still disconnects when `messages` drops below; the worker sees either.
        let _ = self.messages.try_send(Message::Shutdown);
        let (closed, _) = mpsc::sync_channel(0);
        drop(std::mem::replace(&mut self.messages, closed));
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the display IPC worker panicked");
        }
    }
}

/// The parts of a configuration snapshot the app reads.
#[derive(Deserialize)]
struct Snapshot {
    identities: Expected,
    #[serde(default)]
    preferences: Value,
    #[serde(default)]
    outputs: Value,
    #[serde(default)]
    trial: Value,
}

impl Snapshot {
    fn stored_rules(&self) -> Vec<Value> {
        self.preferences["outputs"]["rules"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn session_sizes(&self) -> BTreeMap<u32, (i32, i32)> {
        let Some(outputs) = self.outputs["outputs"].as_array() else {
            return BTreeMap::new();
        };
        outputs
            .iter()
            .filter_map(|output| {
                let id = u32::try_from(output["session_output"].as_u64()?).ok()?;
                let side = |index: usize| i32::try_from(output["geometry"][index].as_i64()?).ok();
                Some((id, (side(2)?, side(3)?)))
            })
            .collect()
    }
}

/// An open subscription.
struct Session {
    stream: UnixStream,
    buffer: Vec<u8>,
    owner: String,
    epoch: String,
    sequence: u64,
    expires: Instant,
}

impl Session {
    fn next_id(&mut self) -> RequestId {
        self.sequence += 1;
        RequestId {
            epoch: self.epoch.clone(),
            sequence: self.sequence,
        }
    }
}

/// The transaction Apply started.
struct Pending {
    id: RequestId,
    started: Instant,
    last_status: Option<Instant>,
    last_reported: Option<Progress>,
    lease: Option<String>,
    in_trial: bool,
    cancel: bool,
}

struct Worker<S> {
    socket: PathBuf,
    sink: S,
    inbox: Receiver<Message>,
    session: Option<Session>,
    last_attempt: Option<Instant>,
    /// The last failure reported, so a down compositor is reported once.
    reported_failure: Option<String>,
    snapshot: Option<Snapshot>,
    /// The topology epoch `config.outputs` was last asked at, and its answer.
    fetched: Option<(u64, Option<Outputs>)>,
    sent: Option<Topology>,
    pending: Option<Pending>,
    running: bool,
}

impl<S: Fn(Event) -> bool> Worker<S> {
    const fn new(socket: PathBuf, sink: S, inbox: Receiver<Message>) -> Self {
        Self {
            socket,
            sink,
            inbox,
            session: None,
            last_attempt: None,
            reported_failure: None,
            snapshot: None,
            fetched: None,
            sent: None,
            pending: None,
            running: true,
        }
    }

    fn emit(&mut self, event: Event) {
        if !(self.sink)(event) {
            self.running = false;
        }
    }

    fn run(mut self) {
        while self.running {
            match self.inbox.try_recv() {
                Ok(Message::Request(request)) => self.handle(request),
                Ok(Message::Shutdown) | Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => {}
            }
            if self.session.is_none() {
                if self
                    .last_attempt
                    .is_some_and(|last| last.elapsed() < RECONNECT)
                {
                    match self.inbox.recv_timeout(POLL) {
                        Ok(Message::Request(request)) => self.handle(request),
                        Ok(Message::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                    continue;
                }
                self.connect();
            }
            self.read_events();
            self.follow_transaction();
            if self.session.as_ref().is_some_and(|s| {
                Instant::now() + EPOCH_MARGIN >= s.expires && self.pending.is_none()
            }) {
                tracing::debug!("resubscribing before the client epoch expires");
                self.session = None;
            }
        }
    }

    fn connect(&mut self) {
        self.last_attempt = Some(Instant::now());
        match subscribe(&self.socket) {
            Ok((session, snapshot)) => {
                tracing::info!(socket = %self.socket.display(), "subscribed to the compositor");
                self.session = Some(session);
                self.reported_failure = None;
                self.emit(Event::Connected);
                self.take_snapshot(snapshot);
            }
            Err(error) => {
                let message = format!("{error:#}");
                if self.reported_failure.as_ref() != Some(&message) {
                    tracing::warn!(%message, "can't subscribe to the compositor");
                    self.reported_failure = Some(message.clone());
                    self.emit(Event::Disconnected(message));
                }
            }
        }
    }

    fn lost(&mut self, error: &anyhow::Error) {
        tracing::warn!(error = %format!("{error:#}"), "the compositor subscription ended");
        self.session = None;
        let message = format!("{error:#}");
        self.reported_failure = Some(message.clone());
        self.emit(Event::Disconnected(message));
    }

    fn read_events(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        let lines = match read_lines(session) {
            Ok(lines) => lines,
            Err(error) => {
                self.lost(&error);
                return;
            }
        };
        for line in lines {
            let parsed = serde_json::from_slice::<Response>(&line)
                .context("parse a subscription event")
                .and_then(|response| {
                    if let Some(error) = response.error {
                        bail!(
                            "the subscription reported {}: {}",
                            error.code,
                            error.message
                        );
                    }
                    let mut result = response.result.context("an event without a result")?;
                    serde_json::from_value::<Snapshot>(result["snapshot"].take())
                        .context("parse an event's snapshot")
                });
            match parsed {
                Ok(snapshot) => self.take_snapshot(snapshot),
                Err(error) => {
                    self.lost(&error);
                    return;
                }
            }
        }
    }

    /// Records `snapshot` and reports the topology when it changed.
    fn take_snapshot(&mut self, snapshot: Snapshot) {
        let epoch = snapshot.identities.topology_epoch;
        if let Some(pending) = &mut self.pending
            && let Some(id) = snapshot.trial.get("id").and_then(Value::as_str)
        {
            pending.lease = Some(id.to_owned());
        }
        if self.fetched.as_ref().is_none_or(|(at, _)| *at != epoch) {
            let outputs = match one_shot(&self.socket, Command::Outputs) {
                Ok(result) => serde_json::from_value::<Outputs>(result)
                    .context("parse config.outputs")
                    .map_err(|error| format!("{error:#}")),
                Err(error) => Err(error.to_string()),
            };
            match outputs {
                Ok(outputs) => self.fetched = Some((epoch, Some(outputs))),
                Err(message) => {
                    tracing::warn!(%message, "config.outputs failed");
                    self.fetched = Some((epoch, None));
                    self.sent = None;
                    self.emit(Event::Unavailable(message));
                }
            }
        }
        if let Some((_, Some(outputs))) = &self.fetched {
            let topology = Topology {
                outputs: outputs.clone(),
                stored_rules: snapshot.stored_rules(),
                session_sizes: snapshot.session_sizes(),
            };
            if self.sent.as_ref() != Some(&topology) {
                self.sent = Some(topology.clone());
                self.emit(Event::Topology(Box::new(topology)));
            }
        }
        self.snapshot = Some(snapshot);
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Apply {
                fields,
                topology_epoch,
            } => self.apply(fields, topology_epoch),
            Request::Cancel => {
                if let Some(pending) = &mut self.pending {
                    pending.cancel = true;
                }
                self.cancel_trial();
            }
        }
    }

    fn apply(&mut self, fields: BTreeMap<String, Value>, topology_epoch: u64) {
        if self.pending.is_some() {
            self.emit(Event::Transaction(Progress::Rejected(
                "Another change is still being applied.".into(),
            )));
            return;
        }
        if self.session.is_none() {
            self.emit(Event::Transaction(Progress::Rejected(
                "Floaters can't be reached.".into(),
            )));
            return;
        }
        // The identities from `config.get` are the newest; the subscription's may lag a turn.
        let expected = one_shot(&self.socket, Command::Get)
            .map_err(anyhow::Error::from)
            .and_then(|state| {
                serde_json::from_value::<Expected>(state["identities"].clone())
                    .context("parse the configuration identities")
            });
        let expected = match expected {
            Ok(expected) => expected,
            Err(error) => {
                self.emit(Event::Transaction(Progress::Rejected(format!("{error:#}"))));
                return;
            }
        };
        if expected.topology_epoch != topology_epoch {
            self.emit(Event::Transaction(Progress::Rejected(
                "The displays changed. Check the settings and apply them again.".into(),
            )));
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let id = session.next_id();
        let command = Command::Apply {
            request_id: id.clone(),
            expected,
            edit: Edit::Patch { fields },
            save: true,
        };
        self.pending = Some(Pending {
            id,
            started: Instant::now(),
            last_status: None,
            last_reported: None,
            lease: None,
            in_trial: false,
            cancel: false,
        });
        match one_shot(&self.socket, command) {
            Ok(receipt) => self.progress(&receipt),
            Err(Failure::Refused(message)) => {
                self.pending = None;
                self.emit(Event::Transaction(Progress::Rejected(message)));
            }
            // The request may have arrived; `config.status` finds out.
            Err(Failure::Io(error)) => {
                tracing::warn!(error = %format!("{error:#}"), "no receipt for config.apply; asking for its status");
            }
        }
    }

    fn follow_transaction(&mut self) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        if pending
            .last_status
            .is_some_and(|last| last.elapsed() < STATUS_INTERVAL)
        {
            return;
        }
        pending.last_status = Some(Instant::now());
        let id = pending.id.clone();
        let overdue = pending.started.elapsed() > TRANSACTION_LIMIT;
        match one_shot(&self.socket, Command::Status { request_id: id }) {
            Ok(status) => self.progress(&status),
            Err(Failure::Refused(message)) => {
                self.pending = None;
                self.emit(Event::Transaction(Progress::Unknown(message)));
            }
            Err(Failure::Io(error)) if overdue => {
                self.pending = None;
                self.emit(Event::Transaction(Progress::Unknown(format!("{error:#}"))));
            }
            Err(Failure::Io(error)) => {
                tracing::debug!(error = %format!("{error:#}"), "config.status failed; trying again");
            }
        }
    }

    /// Reports a receipt or status `result` and ends the transaction when it's terminal.
    fn progress(&mut self, result: &Value) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        // A trial result names the trial, which `config.cancel` takes as its lease.
        if let Some(id) = result.get("trial").and_then(Value::as_str) {
            pending.lease = Some(id.to_owned());
        }
        let message = result["error"]["message"].as_str().map(str::to_owned);
        let state = result["state"].as_str().unwrap_or_default();
        let progress = match state {
            "committed" => Progress::Committed {
                saved: result["durability"].as_str() == Some("saved"),
            },
            "rejected" => {
                Progress::Rejected(message.unwrap_or_else(|| "Floaters refused the change.".into()))
            }
            "superseded" => Progress::Rejected("Another change replaced this one.".into()),
            "reverted" => Progress::Reverted,
            "recovery_required" => Progress::Unknown(message.unwrap_or_else(|| {
                "Floaters couldn't finish the change and is recovering.".into()
            })),
            // The snapshot's countdown is live; the result's is fixed when the trial starts.
            "trial" if result["awaiting_presentation"].as_bool() == Some(true) => {
                Progress::Trial { remaining: None }
            }
            "trial" => Progress::Trial {
                remaining: self
                    .snapshot
                    .as_ref()
                    .filter(|snapshot| snapshot.trial["state"] == "confirming")
                    .and_then(|snapshot| remaining(&snapshot.trial))
                    .or_else(|| remaining(result)),
            },
            _ if pending.started.elapsed() > TRANSACTION_LIMIT => {
                Progress::Unknown("Floaters didn't finish the change in time.".into())
            }
            _ => Progress::Pending,
        };
        let terminal = !matches!(progress, Progress::Pending | Progress::Trial { .. });
        let entered_trial = matches!(progress, Progress::Trial { .. }) && !pending.in_trial;
        pending.in_trial |= entered_trial;
        // Countdowns change every poll; report when one starts and let the UI count.
        let same = match (&pending.last_reported, &progress) {
            (Some(Progress::Trial { remaining: a }), Progress::Trial { remaining: b }) => {
                a.is_some() == b.is_some()
            }
            (Some(last), progress) => last == progress,
            (None, _) => false,
        };
        if !same {
            pending.last_reported = Some(progress.clone());
            self.emit(Event::Transaction(progress));
        }
        if terminal {
            self.pending = None;
        } else if entered_trial && self.pending.as_ref().is_some_and(|p| p.cancel) {
            self.cancel_trial();
        }
    }

    /// Reverts the running trial with `config.cancel`, or by closing the subscription that owns
    /// it when the compositor named no lease; the compositor reverts either way.
    fn cancel_trial(&mut self) {
        let Some(pending) = &self.pending else {
            return;
        };
        if !pending.in_trial {
            return;
        }
        let lease = pending.lease.clone();
        let Some(session) = &mut self.session else {
            return;
        };
        if let Some(lease) = lease {
            let command = Command::Cancel {
                request_id: session.next_id(),
                owner: session.owner.clone(),
                lease,
            };
            match one_shot(&self.socket, command) {
                Ok(_) => return,
                Err(error) => {
                    tracing::warn!(%error, "config.cancel failed; closing the subscription");
                }
            }
        }
        self.session = None;
        self.last_attempt = None;
    }
}

/// The time left in a trial, from whichever field the compositor fills, at the top level or in
/// a `trial` object.
fn remaining(value: &Value) -> Option<Duration> {
    let millis = |value: &Value| {
        ["remaining_ms", "expires_in_ms", "deadline_ms"]
            .iter()
            .find_map(|key| value.get(key).and_then(Value::as_u64))
    };
    millis(value)
        .or_else(|| value.get("trial").and_then(millis))
        .map(Duration::from_millis)
}

/// Why a one-request exchange failed.
#[derive(Debug)]
enum Failure {
    /// The compositor answered with an error.
    Refused(String),
    /// The exchange itself failed; the request may or may not have arrived.
    Io(anyhow::Error),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(message) => f.write_str(message),
            Self::Io(error) => write!(f, "{error:#}"),
        }
    }
}

impl From<Failure> for anyhow::Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Refused(message) => anyhow!(message),
            Failure::Io(error) => error,
        }
    }
}

fn connect(socket: &Path) -> Result<UnixStream> {
    let stream =
        UnixStream::connect(socket).with_context(|| format!("connect to {}", socket.display()))?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    Ok(stream)
}

fn encode(command: Command) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(&config::Request {
        version: VERSION,
        command,
    })?;
    bytes.push(b'\n');
    if bytes.len() > floaters_ipc::MAX_REQUEST {
        bail!("the request exceeds 64 KiB");
    }
    Ok(bytes)
}

/// Parses one response line into its result, or the compositor's refusal.
fn decode(line: &[u8]) -> Result<Value, Failure> {
    let response: Response = serde_json::from_slice(line)
        .context("parse a compositor response")
        .map_err(Failure::Io)?;
    if response.version != VERSION {
        return Err(Failure::Io(anyhow!(
            "unsupported configuration version {}",
            response.version
        )));
    }
    if let Some(error) = response.error {
        return Err(Failure::Refused(if error.message.is_empty() {
            error.code
        } else {
            error.message
        }));
    }
    response
        .result
        .ok_or_else(|| Failure::Io(anyhow!("a response without a result")))
}

/// Sends `command` on its own connection and waits up to [`REQUEST_TIMEOUT`] per read or write
/// for the reply, which is at most 1 MiB.
fn one_shot(socket: &Path, command: Command) -> Result<Value, Failure> {
    let exchange = || -> Result<Vec<u8>> {
        let mut stream = connect(socket)?;
        stream.write_all(&encode(command)?)?;
        let mut reply = Vec::new();
        (&mut stream)
            .take(u64::try_from(floaters_ipc::MAX_RESPONSE + 1)?)
            .read_to_end(&mut reply)
            .or_else(|error| {
                // The compositor closes after one line; a timeout after a full line is fine.
                if reply.contains(&b'\n') {
                    Ok(reply.len())
                } else {
                    Err(error)
                }
            })
            .context("read the compositor's reply")?;
        let end = reply
            .iter()
            .position(|&byte| byte == b'\n')
            .context("the reply ended without a newline")?;
        reply.truncate(end);
        Ok(reply)
    };
    let line = exchange().map_err(Failure::Io)?;
    decode(&line)
}

/// Opens a subscription and returns it with its initial snapshot.
fn subscribe(socket: &Path) -> Result<(Session, Snapshot)> {
    let mut stream = connect(socket)?;
    stream.write_all(&encode(Command::Subscribe)?)?;
    let mut session = Session {
        stream,
        buffer: Vec::new(),
        owner: String::new(),
        epoch: String::new(),
        sequence: 0,
        expires: Instant::now(),
    };
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let first = loop {
        if let Some(line) = read_lines(&mut session)?.into_iter().next() {
            break line;
        }
        if Instant::now() >= deadline {
            bail!("the compositor didn't answer config.subscribe");
        }
    };
    let mut result = decode(&first)?;
    result["owner"]
        .as_str()
        .context("the subscription has no owner")?
        .clone_into(&mut session.owner);
    result["client_epoch"]
        .as_str()
        .context("the subscription has no client epoch")?
        .clone_into(&mut session.epoch);
    let lifetime = result["epoch_lifetime_ms"].as_u64().unwrap_or(600_000);
    session.expires = Instant::now() + Duration::from_millis(lifetime);
    let snapshot = serde_json::from_value::<Snapshot>(result["snapshot"].take())
        .context("parse the subscription snapshot")?;
    session.stream.set_read_timeout(Some(POLL))?;
    Ok((session, snapshot))
}

/// Reads what the subscription has sent, waiting at most its read timeout, and returns the
/// complete lines.
///
/// # Errors
/// When the connection closed or failed, or a line grew past [`MAX_EVENT`].
fn read_lines(session: &mut Session) -> Result<Vec<Vec<u8>>> {
    let mut chunk = [0_u8; 16 * 1024];
    match session.stream.read(&mut chunk) {
        Ok(0) => bail!("the compositor closed the subscription"),
        Ok(count) => session.buffer.extend_from_slice(&chunk[..count]),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
        Err(error) => return Err(error).context("read the subscription"),
    }
    let mut lines = Vec::new();
    while let Some(end) = session.buffer.iter().position(|&byte| byte == b'\n') {
        let rest = session.buffer.split_off(end + 1);
        let mut line = std::mem::replace(&mut session.buffer, rest);
        line.pop();
        lines.push(line);
    }
    if session.buffer.len() > MAX_EVENT {
        bail!("a subscription event exceeds 1 MiB");
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_newline_framed_version_two_json() {
        let bytes = encode(Command::Outputs).expect("encodes");
        assert_eq!(bytes.last(), Some(&b'\n'));
        let value: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(value["version"], 2);
        assert_eq!(value["command"]["type"], "config.outputs");
    }

    #[test]
    fn oversized_requests_are_refused() {
        let mut fields = BTreeMap::new();
        fields.insert("outputs.rules".into(), Value::String("x".repeat(70_000)));
        let command = Command::Validate {
            edit: Edit::Patch { fields },
        };
        assert!(encode(command).is_err());
    }

    #[test]
    fn responses_split_into_results_and_refusals() {
        let ok = br#"{"version":2,"event_sequence":3,"error":null,"result":{"state":"received"}}"#;
        assert_eq!(decode(ok).expect("ok")["state"], "received");
        let refused = br#"{"version":2,"event_sequence":3,"error":{"code":"unsupported","field":"","span":null,"message":"Not yet"},"result":null}"#;
        assert!(matches!(decode(refused), Err(Failure::Refused(m)) if m == "Not yet"));
        let wrong = br#"{"version":1,"event_sequence":3,"error":null,"result":{}}"#;
        assert!(matches!(decode(wrong), Err(Failure::Io(_))));
        assert!(matches!(decode(b"garbage"), Err(Failure::Io(_))));
    }

    #[test]
    fn trial_time_comes_from_any_known_field() {
        let value = serde_json::json!({"trial": {"remaining_ms": 9000}});
        assert_eq!(remaining(&value), Some(Duration::from_secs(9)));
        assert_eq!(
            remaining(&serde_json::json!({"expires_in_ms": 1500})),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(remaining(&Value::Null), None);
    }

    #[test]
    fn snapshots_yield_rules_and_session_sizes() {
        let snapshot: Snapshot = serde_json::from_value(serde_json::json!({
            "identities": {"session_id":"s","generation":1,"topology_epoch":4,"source_revision":{"state":"missing"}},
            "preferences": {"outputs": {"rules": [{"identity": {"connector": "DP-1"}}]}},
            "outputs": {"outputs": [{"session_output": 3, "geometry": [0, 0, 1920, 1080]}, {"session_output": "bad"}]},
            "unrelated": true
        }))
        .expect("parses");
        assert_eq!(snapshot.stored_rules().len(), 1);
        assert_eq!(
            snapshot.session_sizes(),
            BTreeMap::from([(3, (1920, 1080))])
        );
    }
}
