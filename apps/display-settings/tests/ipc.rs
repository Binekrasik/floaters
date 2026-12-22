//! The IPC worker against a small fake compositor that speaks the version-two configuration
//! protocol over a Unix socket: subscription, `config.outputs`, `config.get`, `config.apply`,
//! `config.status` and `config.cancel`.
use floaters_display::ipc::{Client, Event, Progress, Request};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How the fake compositor answers `config.status` after an apply, one entry per poll; the
/// last entry repeats.
#[derive(Clone)]
enum Script {
    /// A trial that waits for the card, counts down, then commits.
    TrialThenCommit,
    /// A trial that stays until cancelled.
    TrialUntilCancelled,
    /// The change applies directly.
    Commit,
    /// The change is refused while being prepared.
    Reject,
}

#[derive(Default)]
struct Shared {
    epoch: u64,
    outputs_supported: bool,
    applied: Vec<BTreeMap<String, Value>>,
    cancels: Vec<Value>,
    polls: usize,
    cancelled: bool,
    subscriber: Option<UnixStream>,
    event_sequence: u64,
}

struct Fake {
    path: PathBuf,
    dir: PathBuf,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn identities(epoch: u64) -> Value {
    json!({"session_id":"s","generation":epoch,"topology_epoch":epoch,"source_revision":{"state":"missing"}})
}

fn snapshot(epoch: u64, trial: &Value) -> Value {
    json!({
        "identities": identities(epoch),
        "preferences": {"outputs": {"rules": [
            {"identity":{"connector":"DP-9","make":null,"model":null,"serial":null},"enabled":true,"mode":null,"position":[9000,0]}
        ]}},
        "outputs": {"outputs": [{"session_output": 1, "geometry": [0, 0, 1920, 1080]}]},
        "trial": trial,
    })
}

fn outputs(epoch: u64) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/three-outputs.json");
    let mut value: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json");
    value["topology_epoch"] = json!(epoch);
    value
}

fn line(result: Result<Value, (&str, &str)>, sequence: u64) -> Vec<u8> {
    let response = match result {
        Ok(result) => json!({"version":2,"event_sequence":sequence,"error":null,"result":result}),
        Err((code, message)) => {
            json!({"version":2,"event_sequence":sequence,"error":{"code":code,"field":"","span":null,"message":message},"result":null})
        }
    };
    let mut bytes = serde_json::to_vec(&response).expect("serializes");
    bytes.push(b'\n');
    bytes
}

impl Fake {
    fn start(script: Script, outputs_supported: bool) -> Self {
        let dir = PathBuf::from(format!(
            "/tmp/fda-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("socket directory");
        let path = dir.join("s");
        let listener = UnixListener::bind(&path).expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let shared = Arc::new(Mutex::new(Shared {
            epoch: 3,
            outputs_supported,
            ..Shared::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (shared, stop) = (Arc::clone(&shared), Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => serve(&stream, &shared, &script),
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            })
        };
        Self {
            path,
            dir,
            shared,
            stop,
            thread: Some(thread),
        }
    }

    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().expect("fake state")
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the fake compositor ran");
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn trial_value(polls: usize, cancelled: bool) -> Value {
    if cancelled || polls == 0 {
        Value::Null
    } else {
        json!({"id":"trial-7","transaction_id":1,"state":"confirming","remaining_ms":12_000})
    }
}

fn serve(stream: &UnixStream, shared: &Arc<Mutex<Shared>>, script: &Script) {
    stream.set_nonblocking(false).expect("blocking");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let mut request = String::new();
    if BufReader::new(stream).read_line(&mut request).is_err() {
        return;
    }
    let request: Value = serde_json::from_str(&request).expect("the worker sends JSON");
    assert_eq!(request["version"], 2);
    let command = &request["command"];
    let mut state = shared.lock().expect("fake state");
    let sequence = state.event_sequence;
    let reply = match command["type"].as_str().expect("a command type") {
        "config.subscribe" => {
            let mut subscriber = stream.try_clone().expect("clone");
            let bytes = line(
                Ok(
                    json!({"owner":"owner-1","client_epoch":"epoch-1","epoch_lifetime_ms":600_000,"snapshot":snapshot(state.epoch, &Value::Null)}),
                ),
                sequence,
            );
            subscriber.write_all(&bytes).expect("subscribe reply");
            state.subscriber = Some(subscriber);
            return;
        }
        "config.outputs" if state.outputs_supported => Ok(outputs(state.epoch)),
        "config.outputs" => Err((
            "unsupported",
            "This compositor doesn't describe outputs yet",
        )),
        "config.get" => Ok(json!({"identities": identities(state.epoch)})),
        "config.apply" => {
            assert_eq!(command["save"], true, "Apply always saves");
            assert_eq!(command["expected"]["topology_epoch"], state.epoch);
            assert_eq!(command["request_id"]["epoch"], "epoch-1");
            let fields: BTreeMap<String, Value> =
                serde_json::from_value(command["edit"]["fields"].clone()).expect("a patch");
            state.applied.push(fields);
            state.polls = 0;
            Ok(json!({"transaction_id":1,"state":"received"}))
        }
        "config.status" => {
            state.polls += 1;
            let polls = state.polls;
            let result = match (script, polls, state.cancelled) {
                (_, _, true) => {
                    json!({"transaction_id":1,"state":"reverted","error":{"code":"cancelled","message":"Cancelled"}})
                }
                (Script::Reject, _, _) => {
                    json!({"transaction_id":1,"state":"rejected","error":{"code":"invalid_layout","field":"outputs.rules","message":"Outputs overlap"}})
                }
                (Script::Commit, _, _) | (Script::TrialThenCommit, 6.., _) => {
                    if state.epoch == 3 {
                        state.epoch = 4;
                        push_event(&mut state, &Value::Null);
                    }
                    json!({"transaction_id":1,"state":"committed","durability":"saved"})
                }
                (_, 1, _) => json!({"transaction_id":1,"state":"applying"}),
                (_, 2, _) => {
                    json!({"transaction_id":1,"state":"trial","trial":"trial-7","remaining_ms":15_000,"awaiting_presentation":true})
                }
                (_, 3, _) => {
                    push_event(&mut state, &trial_value(polls, false));
                    json!({"transaction_id":1,"state":"trial","trial":"trial-7","remaining_ms":15_000,"awaiting_presentation":false})
                }
                _ => {
                    json!({"transaction_id":1,"state":"trial","trial":"trial-7","remaining_ms":15_000,"awaiting_presentation":false})
                }
            };
            Ok(result)
        }
        "config.cancel" => {
            assert_eq!(command["owner"], "owner-1");
            state.cancels.push(command.clone());
            state.cancelled = true;
            Ok(json!({"transaction_id":2,"state":"received"}))
        }
        other => panic!("unexpected command {other}"),
    };
    let mut writer = stream;
    let _ = writer.write_all(&line(reply, sequence));
}

/// Sends a `state_changed` event to the subscriber.
fn push_event(state: &mut Shared, trial: &Value) {
    state.event_sequence += 1;
    let bytes = line(
        Ok(json!({"event":"state_changed","snapshot":snapshot(state.epoch, trial)})),
        state.event_sequence,
    );
    if let Some(subscriber) = &mut state.subscriber {
        let _ = subscriber.write_all(&bytes);
    }
}

struct Events(mpsc::Receiver<Event>);

impl Events {
    fn next(&self) -> Event {
        self.0
            .recv_timeout(Duration::from_secs(5))
            .expect("the worker reports in time")
    }

    /// Skips events until one matches.
    fn until(&self, mut wanted: impl FnMut(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let event = self
                .0
                .recv_timeout(remaining)
                .expect("the expected event arrives");
            if wanted(&event) {
                return event;
            }
        }
    }
}

fn client(fake: &Fake) -> (Client, Events) {
    let (sender, receiver) = mpsc::channel();
    let client = Client::start(fake.path.clone(), move |event| sender.send(event).is_ok())
        .expect("the worker starts");
    (client, Events(receiver))
}

fn topology_epoch(event: &Event) -> Option<u64> {
    match event {
        Event::Topology(topology) => Some(topology.outputs.topology_epoch),
        _ => None,
    }
}

fn patch() -> BTreeMap<String, Value> {
    BTreeMap::from([(
        "outputs.primary".to_owned(),
        json!({"connector":"DP-1","make":"MSI","model":"G2712","serial":null}),
    )])
}

#[test]
fn subscribes_and_reports_the_topology() {
    let fake = Fake::start(Script::Commit, true);
    let (_client, events) = client(&fake);
    assert_eq!(events.next(), Event::Connected);
    let Event::Topology(topology) = events.next() else {
        panic!("a topology follows the subscription");
    };
    assert_eq!(topology.outputs.topology_epoch, 3);
    assert_eq!(topology.outputs.outputs.len(), 3);
    assert_eq!(topology.stored_rules.len(), 1);
    assert_eq!(topology.session_sizes.get(&1), Some(&(1920, 1080)));
}

#[test]
fn a_trial_counts_down_and_commits() {
    let fake = Fake::start(Script::TrialThenCommit, true);
    let (client, events) = client(&fake);
    events.until(|e| topology_epoch(e) == Some(3));
    assert!(client.send(Request::Apply {
        fields: patch(),
        topology_epoch: 3,
    }));
    assert_eq!(events.next(), Event::Transaction(Progress::Pending));
    assert_eq!(
        events.next(),
        Event::Transaction(Progress::Trial { remaining: None }),
        "waiting for the card"
    );
    let counting = events.until(|e| matches!(e, Event::Transaction(_)));
    let Event::Transaction(Progress::Trial {
        remaining: Some(remaining),
    }) = counting
    else {
        panic!("the countdown starts: {counting:?}");
    };
    assert!(remaining <= Duration::from_secs(15), "{remaining:?}");
    events.until(|e| *e == Event::Transaction(Progress::Committed { saved: true }));
    let applied = &fake.shared().applied;
    assert_eq!(applied.len(), 1, "one apply, never repeated");
    assert_eq!(applied[0], patch());
}

#[test]
fn the_new_epoch_arrives_after_a_commit() {
    let fake = Fake::start(Script::Commit, true);
    let (client, events) = client(&fake);
    events.until(|e| topology_epoch(e) == Some(3));
    client.send(Request::Apply {
        fields: patch(),
        topology_epoch: 3,
    });
    events.until(|e| topology_epoch(e) == Some(4));
}

#[test]
fn cancel_reverts_the_trial_by_its_id() {
    let fake = Fake::start(Script::TrialUntilCancelled, true);
    let (client, events) = client(&fake);
    events.until(|e| topology_epoch(e) == Some(3));
    client.send(Request::Apply {
        fields: patch(),
        topology_epoch: 3,
    });
    events.until(|e| {
        matches!(
            e,
            Event::Transaction(Progress::Trial { remaining: Some(_) })
        )
    });
    client.send(Request::Cancel);
    events.until(|e| *e == Event::Transaction(Progress::Reverted));
    let cancels = &fake.shared().cancels;
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0]["lease"], "trial-7");
}

#[test]
fn cancel_before_the_trial_waits_for_it() {
    let fake = Fake::start(Script::TrialUntilCancelled, true);
    let (client, events) = client(&fake);
    events.until(|e| topology_epoch(e) == Some(3));
    client.send(Request::Apply {
        fields: patch(),
        topology_epoch: 3,
    });
    client.send(Request::Cancel);
    events.until(|e| *e == Event::Transaction(Progress::Reverted));
    assert_eq!(fake.shared().cancels.len(), 1);
}

#[test]
fn refusals_and_stale_edits_are_rejected() {
    let fake = Fake::start(Script::Reject, true);
    let (client, events) = client(&fake);
    events.until(|e| topology_epoch(e) == Some(3));
    client.send(Request::Apply {
        fields: patch(),
        topology_epoch: 2,
    });
    let Event::Transaction(Progress::Rejected(reason)) = events.next() else {
        panic!("edits made against an old topology are rejected");
    };
    assert!(reason.contains("displays changed"), "{reason}");
    assert!(fake.shared().applied.is_empty(), "nothing was sent");
    client.send(Request::Apply {
        fields: patch(),
        topology_epoch: 3,
    });
    let rejected = events.until(|e| matches!(e, Event::Transaction(Progress::Rejected(_))));
    assert_eq!(
        rejected,
        Event::Transaction(Progress::Rejected("Outputs overlap".into()))
    );
}

#[test]
fn unsupported_outputs_are_reported() {
    let fake = Fake::start(Script::Commit, false);
    let (_client, events) = client(&fake);
    let unavailable = events.until(|e| matches!(e, Event::Unavailable(_)));
    assert_eq!(
        unavailable,
        Event::Unavailable("This compositor doesn't describe outputs yet".into())
    );
}

#[test]
fn a_missing_compositor_is_reported_once_and_apply_refused() {
    let path = PathBuf::from(format!("/tmp/fda-missing-{}/s", std::process::id()));
    let (sender, receiver) = mpsc::channel();
    let client =
        Client::start(path, move |event| sender.send(event).is_ok()).expect("the worker starts");
    let events = Events(receiver);
    assert!(matches!(events.next(), Event::Disconnected(_)));
    client.send(Request::Apply {
        fields: patch(),
        topology_epoch: 1,
    });
    let Event::Transaction(Progress::Rejected(reason)) = events.next() else {
        panic!("apply without a compositor is refused");
    };
    assert_eq!(reason, "Floaters can't be reached.");
    // Retries don't repeat the same failure.
    assert!(
        events.0.recv_timeout(Duration::from_millis(1500)).is_err(),
        "one report per failure"
    );
    drop(client);
}
