//! Owned worker threads for the blocking work behind the UI: compositor IPC and process spawns.
//!
//! Threading: [`Service::start`] runs one request worker and one snapshot watcher. Neither touches
//! the UI; results reach the main `calloop` loop through bounded channels and latest-value slots,
//! waking it through a [`Ping`]. Snapshot updates replace older snapshots; action and launch
//! completions wait for queue space without blocking the UI. Dropping [`Service`] stops all
//! threads and joins them. Channel waits check for shutdown, and IPC exchanges have timeouts.
//!
//! Requests: window actions run once and are never replayed after a timeout, because the
//! compositor may already have applied them. Taskbar layouts report whether they applied, and the
//! UI re-sends a layout that did not.
//!
//! A third worker owns `shell.toml`: it saves the newest preferences atomically and watches the
//! file for user edits, sending a valid new state or a notice that keeps the last valid one.
//!
//! The full shell also runs the notification area's D-Bus host and the status area's battery,
//! volume, network and Bluetooth watchers, each on a thread of its own.
use crate::{
    model::preferences::{self, FileStamp, NetworkCheck, Preferences},
    runtime::ipc::{self, Watch, WatchEvent},
    status::{
        self, StatusEvent,
        audio::{self, AudioRequest, AudioRequests},
    },
    tray::{self, TrayEvent, TrayRequest},
};
use anyhow::Error;
use floaters_ipc::{Command, Snapshot, TaskbarLayout, WindowAction};
use smithay_client_toolkit::reexports::calloop::ping::Ping;
use std::{
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::Child,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const REQUEST_CAPACITY: usize = 64;
const EVENT_CAPACITY: usize = 32;
const MAX_LAUNCHES: usize = 64;
const DELIVERY_RETRY: Duration = Duration::from_millis(10);
/// How often the settings worker looks for a pending save and for outside edits.
const SETTINGS_POLL: Duration = Duration::from_millis(200);

/// Identifies the launcher session that requested an application launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LaunchId(pub(crate) u64);

/// Holds only the newest undelivered value, replacing any older unread value.
#[derive(Clone)]
struct Latest<T>(Arc<Mutex<Option<T>>>);

impl<T> Latest<T> {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(None)))
    }

    fn set(&self, value: T) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
    }

    fn take(&self) -> Option<T> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// Completion delivery waits for queue space but never prevents worker shutdown.
#[derive(Clone)]
struct Events {
    sender: SyncSender<Event>,
    stop: Arc<AtomicBool>,
    ping: Option<Ping>,
}

impl Events {
    fn send(&self, mut event: Event) {
        while !self.stop.load(Ordering::Relaxed) {
            match self.sender.try_send(event) {
                Ok(()) => {
                    if let Some(ping) = &self.ping {
                        ping.ping();
                    }
                    return;
                }
                Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(pending)) => event = pending,
            }
            thread::sleep(DELIVERY_RETRY);
        }
    }
}

pub(crate) enum Request {
    Action {
        action: WindowAction,
        window: Option<u64>,
    },
    Taskbar {
        /// Returned in [`Event::TaskbarResult`] to identify the panel.
        panel: u64,
        output: u32,
        layout: TaskbarLayout,
    },
    Launch {
        id: LaunchId,
        name: String,
        command: std::process::Command,
    },
}

pub(crate) enum Event {
    /// A problem to show the user; nothing else changes in response.
    Notice(String),
    Launched(LaunchId),
    LaunchFailed {
        id: LaunchId,
        message: String,
    },
    TaskbarResult {
        panel: u64,
        layout: TaskbarLayout,
        applied: bool,
    },
    /// `shell.toml` changed outside the shell and parsed successfully.
    Preferences(Box<Preferences>),
    /// The notification area changed.
    Tray(TrayEvent),
    /// A status indicator changed.
    Status(StatusEvent),
    /// The compositor IPC failed in a way the shell cannot recover from.
    Fatal(Error),
}

/// Handle the UI uses to enqueue work without blocking.
pub(crate) struct Requests {
    queue: SyncSender<Request>,
    /// Holds only the newest unsaved preferences text.
    saves: Latest<String>,
    /// `None` when the shell runs without a taskbar.
    desktop: Option<DesktopRequests>,
}

/// The way to the workers of the notification and status areas.
struct DesktopRequests {
    tray: async_channel::Sender<TrayRequest>,
    audio: AudioRequests,
    network: async_channel::Sender<NetworkCheck>,
}

impl Requests {
    /// Queues `request`. Returns it when the worker's bounded queue is full or the worker stopped.
    pub(crate) fn submit(&self, request: Request) -> Result<(), Box<Request>> {
        self.queue.try_send(request).map_err(|error| match error {
            TrySendError::Full(request) | TrySendError::Disconnected(request) => Box::new(request),
        })
    }

    /// Queues `text` for an atomic save, replacing any save not yet written.
    pub(crate) fn save_preferences(&self, text: String) {
        self.saves.set(text);
    }

    /// Queues `request` for the notification area. A full queue drops it: tray requests are
    /// clicks, and a click the tray is too busy for is better lost than late.
    pub(crate) fn tray(&self, request: TrayRequest) {
        if let Some(desktop) = &self.desktop {
            let _ = desktop.tray.try_send(request);
        }
    }

    /// Queues `request` for the audio server. A full queue drops it, as for the tray.
    /// Returns the queued request's serial.
    pub(crate) fn audio(&self, request: AudioRequest) -> Option<u64> {
        self.desktop.as_ref()?.audio.send(request)
    }

    /// Changes how the network watcher checks for internet access.
    pub(crate) fn check_network(&self, check: NetworkCheck) {
        if let Some(desktop) = &self.desktop {
            // Replaces settings not yet read. Fails only once the watcher has stopped.
            let _ = desktop.network.force_send(check);
        }
    }
}

/// Worker results for the UI to drain.
pub(crate) struct ServiceChannels {
    /// Holds only the newest undelivered snapshot.
    snapshots: Latest<Snapshot>,
    events: Receiver<Event>,
}

impl ServiceChannels {
    pub(crate) fn take_snapshot(&self) -> Option<Snapshot> {
        self.snapshots.take()
    }

    pub(crate) fn drain_events(&self) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            out.push(event);
        }
        out
    }
}

/// The running workers. Dropping this stops and joins them.
pub(crate) struct Service {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Service {
    /// Starts the workers; `desktop` adds the notification area and status threads of the full
    /// shell, which check for internet access as it says.
    ///
    /// # Errors
    /// Returns an error when the OS refuses to create a worker thread or the audio queue.
    pub(crate) fn start(
        socket: PathBuf,
        preferences_path: Option<PathBuf>,
        desktop: Option<NetworkCheck>,
        ping: &Ping,
    ) -> anyhow::Result<(Self, Requests, ServiceChannels)> {
        let (request_sender, request_receiver) = mpsc::sync_channel(REQUEST_CAPACITY);
        let snapshots = Latest::new();
        let (event_sender, events) = mpsc::sync_channel(EVENT_CAPACITY);
        let saves = Latest::new();
        let stop = Arc::new(AtomicBool::new(false));
        let event_sender = Events {
            sender: event_sender,
            stop: Arc::clone(&stop),
            ping: Some(ping.clone()),
        };
        let settings_events = event_sender.clone();
        let mut service = Self {
            stop: Arc::clone(&stop),
            threads: Vec::with_capacity(8),
        };
        let desktop = desktop
            .map(|check| service.start_desktop(check, &event_sender))
            .transpose()?;
        service.spawn("shell-requests", {
            let socket = socket.clone();
            let stop = Arc::clone(&stop);
            let events = event_sender.clone();
            move || run_requests(&socket, &request_receiver, &stop, &events)
        })?;
        service.spawn("shell-watch", {
            let stop = Arc::clone(&stop);
            let snapshots = snapshots.clone();
            let ping = ping.clone();
            move || {
                let watcher = Watcher {
                    socket: &socket,
                    stop: &stop,
                    snapshots: &snapshots,
                    ping: &ping,
                    events: &event_sender,
                };
                watcher.run();
            }
        })?;
        if let Some(path) = preferences_path {
            let saves = saves.clone();
            service.spawn("shell-settings", move || {
                run_settings(&path, &saves, &stop, &settings_events);
            })?;
        }
        Ok((
            service,
            Requests {
                queue: request_sender,
                saves,
                desktop,
            },
            ServiceChannels { snapshots, events },
        ))
    }

    /// Starts the notification area and the status area's workers.
    fn start_desktop(
        &mut self,
        check: NetworkCheck,
        events: &Events,
    ) -> std::io::Result<DesktopRequests> {
        let (tray, tray_inbox) = async_channel::bounded(REQUEST_CAPACITY);
        let (audio, audio_inbox) = audio::channel()?;
        let (network, network_inbox) = async_channel::bounded(1);
        let stop = Arc::clone(&self.stop);
        let sender = events.clone();
        self.spawn("shell-tray", move || {
            tray::host::run(|event| sender.send(Event::Tray(event)), &tray_inbox, &stop);
        })?;
        self.spawn_status("shell-power", events, |send, stop| {
            status::power::run(send, stop);
        })?;
        self.spawn_status("shell-network", events, move |send, stop| {
            status::network::run(send, check, &network_inbox, stop);
        })?;
        self.spawn_status("shell-bluetooth", events, |send, stop| {
            status::bluetooth::run(send, stop);
        })?;
        self.spawn_status("shell-audio", events, move |send, stop| {
            audio::run(send, &audio_inbox, stop);
        })?;
        Ok(DesktopRequests {
            tray,
            audio,
            network,
        })
    }

    /// Runs `follow`, which reports an indicator's changes until the flag it gets is set, on a
    /// thread this service joins.
    fn spawn_status(
        &mut self,
        name: &str,
        events: &Events,
        follow: impl FnOnce(&dyn Fn(StatusEvent), &AtomicBool) + Send + 'static,
    ) -> std::io::Result<()> {
        let events = events.clone();
        let stop = Arc::clone(&self.stop);
        self.spawn(name, move || {
            follow(&|event| events.send(Event::Status(event)), &stop);
        })
    }

    /// Runs `body` on a thread this service joins.
    fn spawn(&mut self, name: &str, body: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        let thread = thread::Builder::new().name(name.to_owned()).spawn(body)?;
        self.threads.push(thread);
        Ok(())
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            if thread.join().is_err() {
                eprintln!("floaters-shell: a service thread panicked");
            }
        }
    }
}

struct Launch {
    child: Child,
    name: String,
}

fn run_requests(socket: &Path, requests: &Receiver<Request>, stop: &AtomicBool, events: &Events) {
    let mut launches = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        match requests.recv_timeout(POLL_INTERVAL) {
            Ok(request) => handle_request(socket, request, &mut launches, events),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        reap_launches(&mut launches, events);
    }
}

/// Saves the newest preferences and reports valid outside edits.
///
/// Malformed files change nothing: the shell keeps its last valid state and logs a notice.
fn run_settings(path: &Path, saves: &Latest<String>, stop: &AtomicBool, events: &Events) {
    let mut seen = FileStamp::read(path);
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(SETTINGS_POLL);
        if let Some(text) = saves.take() {
            match preferences::save_atomically(path, &text) {
                Ok(()) => seen = FileStamp::read(path),
                Err(error) => {
                    events.send(Event::Notice(format!("Could not save settings: {error:#}")));
                }
            }
            continue;
        }
        let stamp = FileStamp::read(path);
        if stamp == seen {
            continue;
        }
        seen = stamp;
        match preferences::load(path) {
            Ok(Some(preferences)) => events.send(Event::Preferences(Box::new(preferences))),
            Ok(None) => {}
            Err(error) => events.send(Event::Notice(format!(
                "Keeping the last valid settings: {error:#}"
            ))),
        }
    }
    if let Some(text) = saves.take()
        && let Err(error) = preferences::save_atomically(path, &text)
    {
        eprintln!("floaters-shell: save settings on exit: {error:#}");
    }
}

fn handle_request(socket: &Path, request: Request, launches: &mut Vec<Launch>, events: &Events) {
    match request {
        Request::Action { action, window } => {
            match ipc::request(socket, Command::Action { action, window }) {
                Ok(Some(_)) => {}
                Ok(None) => events.send(Event::Notice(
                    "Floaters did not reply; the action may already have been applied.".into(),
                )),
                Err(error) => events.send(Event::Notice(format!("{error:#}"))),
            }
        }
        Request::Taskbar {
            panel,
            output,
            layout,
        } => {
            let command = Command::Taskbar {
                output,
                layout: layout.clone(),
            };
            let applied = match ipc::request(socket, command) {
                Ok(reply) => reply.is_some(),
                // The compositor can reject a layout until the new panel's surface is mapped.
                Err(error) => {
                    eprintln!("floaters-shell: publish taskbar layout: {error:#}");
                    false
                }
            };
            events.send(Event::TaskbarResult {
                panel,
                layout,
                applied,
            });
        }
        Request::Launch { id, name, command } => launch(id, name, command, launches, events),
    }
}

fn launch(
    id: LaunchId,
    name: String,
    mut command: std::process::Command,
    launches: &mut Vec<Launch>,
    events: &Events,
) {
    if launches.len() >= MAX_LAUNCHES {
        events.send(Event::LaunchFailed {
            id,
            message: "Too many application launches in progress".into(),
        });
        return;
    }
    match command.env_remove("WAYLAND_SOCKET").spawn() {
        Ok(child) => {
            launches.push(Launch { child, name });
            events.send(Event::Launched(id));
        }
        Err(error) => events.send(Event::LaunchFailed {
            id,
            message: format!("Could not launch {name}: {error}. Install gio."),
        }),
    }
}

/// Collects exited launchers. Applications started through GIO keep running after it exits.
fn reap_launches(launches: &mut Vec<Launch>, events: &Events) {
    launches.retain_mut(|launch| match launch.child.try_wait() {
        Ok(None) => true,
        Ok(Some(status)) => {
            if !status.success() {
                events.send(Event::Notice(format!("Could not open {}", launch.name)));
            }
            false
        }
        Err(error) => {
            events.send(Event::Notice(format!(
                "Could not track {}: {error}",
                launch.name
            )));
            false
        }
    });
}

enum Subscription {
    /// Not subscribed; the next turn resynchronizes through a snapshot and subscribes again.
    Disconnected,
    Connected(Watch, UnixStream),
    /// The compositor rejected the subscription; poll snapshots for this session.
    Unsupported,
}

struct Watcher<'a> {
    socket: &'a Path,
    stop: &'a AtomicBool,
    snapshots: &'a Latest<Snapshot>,
    ping: &'a Ping,
    events: &'a Events,
}

impl Watcher<'_> {
    fn run(&self) {
        let mut subscription = self.connect();
        while !self.stop.load(Ordering::Relaxed) {
            subscription = match subscription {
                Subscription::Connected(mut watch, stream) => match watch.read(&stream) {
                    WatchEvent::Snapshots(snapshot) => {
                        if let Some(snapshot) = snapshot {
                            self.publish(*snapshot);
                        }
                        Subscription::Connected(watch, stream)
                    }
                    WatchEvent::Unsupported => Subscription::Unsupported,
                    WatchEvent::Closed => Subscription::Disconnected,
                },
                Subscription::Disconnected => {
                    if !self.resynchronize() {
                        return;
                    }
                    let subscription = self.connect();
                    if matches!(subscription, Subscription::Disconnected) {
                        thread::sleep(POLL_INTERVAL);
                    }
                    subscription
                }
                Subscription::Unsupported => {
                    if !self.resynchronize() {
                        return;
                    }
                    thread::sleep(POLL_INTERVAL);
                    Subscription::Unsupported
                }
            };
        }
    }

    /// A successful subscription replies with the current snapshot, so it also resynchronizes.
    fn connect(&self) -> Subscription {
        match Watch::connect(self.socket) {
            Ok((watch, stream)) => Subscription::Connected(watch, stream),
            Err(error) => {
                eprintln!("floaters-shell: snapshot subscription failed: {error:#}");
                Subscription::Disconnected
            }
        }
    }

    /// Polls one snapshot. Returns false after reporting a fatal IPC failure.
    fn resynchronize(&self) -> bool {
        match ipc::snapshot(self.socket) {
            Ok(Some(snapshot)) => {
                self.publish(snapshot);
                true
            }
            // A timeout keeps the last snapshot; the next turn tries again.
            Ok(None) => true,
            Err(error) => {
                self.events.send(Event::Fatal(error));
                false
            }
        }
    }

    fn publish(&self, snapshot: Snapshot) {
        self.snapshots.set(snapshot);
        self.ping.ping();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StopOnDrop<'a>(&'a AtomicBool);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn a_full_completion_queue_preserves_order() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let events = Events {
            sender,
            stop: Arc::clone(&stop),
            ping: None,
        };
        events.send(Event::Launched(LaunchId(1)));
        thread::scope(|scope| {
            let _stop_on_exit = StopOnDrop(&stop);
            let events = &events;
            let (finished, completion) = mpsc::channel();
            let worker = scope.spawn(move || {
                events.send(Event::Launched(LaunchId(2)));
                finished
                    .send(())
                    .expect("test completion receiver is alive");
            });
            assert!(matches!(
                completion.recv_timeout(Duration::from_millis(20)),
                Err(RecvTimeoutError::Timeout)
            ));
            assert!(matches!(
                receiver.try_recv(),
                Ok(Event::Launched(LaunchId(1)))
            ));
            completion
                .recv_timeout(Duration::from_secs(2))
                .expect("delivery resumes after draining the queue");
            worker.join().expect("delivery worker does not panic");
        });
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Launched(LaunchId(2)))
        ));
    }

    #[test]
    fn shutdown_cancels_delivery_to_a_full_completion_queue() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let events = Events {
            sender,
            stop: Arc::clone(&stop),
            ping: None,
        };
        events.send(Event::Launched(LaunchId(1)));
        thread::scope(|scope| {
            let _stop_on_exit = StopOnDrop(&stop);
            let events = &events;
            let (finished, completion) = mpsc::channel();
            let worker = scope.spawn(move || {
                events.send(Event::Launched(LaunchId(2)));
                finished
                    .send(())
                    .expect("test completion receiver is alive");
            });
            stop.store(true, Ordering::Relaxed);
            completion
                .recv_timeout(Duration::from_secs(2))
                .expect("shutdown releases a blocked delivery");
            worker.join().expect("delivery worker does not panic");
        });
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Launched(LaunchId(1)))
        ));
    }
}
