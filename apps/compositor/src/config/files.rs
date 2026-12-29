//! A single storage owner performs bounded reads, directory watching and durable replacements.
//! The event loop communicates through bounded queues and never waits for this worker.
use super::schema::{MAX_FILE, error};
use floaters_ipc::config::{Diagnostic, Revision};
use notify::{RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use smithay::reexports::calloop::ping::Ping;
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub(super) fn revision(bytes: &[u8]) -> Revision {
    Revision::Present {
        digest: digest(bytes),
    }
}
pub(super) fn token() -> std::io::Result<String> {
    let mut bytes = [0u8; 24];
    let mut filled = 0;
    while filled < bytes.len() {
        let count =
            rustix::rand::getrandom(&mut bytes[filled..], rustix::rand::GetRandomFlags::empty())?;
        if count == 0 {
            return Err(std::io::Error::other("random source returned no bytes"));
        }
        filled += count;
    }
    Ok(digest(&bytes))
}

#[derive(Clone, Debug)]
pub(super) struct Source {
    pub(super) bytes: Option<Vec<u8>>,
    pub(super) revision: Revision,
}
impl Source {
    pub(super) fn text(&self) -> Result<&str, Diagnostic> {
        std::str::from_utf8(self.bytes.as_deref().unwrap_or_default())
            .map_err(|e| error("invalid_utf8", "", e.to_string()))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Recovery {
    pub(super) version: u32,
    pub(super) durable_text: String,
    pub(super) durable_revision: Revision,
    pub(super) phase: Phase,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Phase {
    Accepted,
    Pending {
        candidate_digest: Option<String>,
    },
    ConfirmedSaveIntent {
        base: Revision,
        target: Revision,
        text: String,
    },
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    checksum: String,
    payload: Recovery,
}

pub(super) enum Job {
    Record {
        transaction: u64,
        recovery: Recovery,
    },
    Save {
        transaction: u64,
        expected: Revision,
        text: String,
        recovery: Recovery,
        replace_source: bool,
    },
}
pub(super) struct Startup {
    pub(super) source: Result<Source, Diagnostic>,
    pub(super) recovery: Option<Recovery>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) write_available: bool,
}
pub(super) enum Event {
    Startup(Startup),
    Source(Result<Source, Diagnostic>),
    Recorded {
        transaction: u64,
        result: Result<(), Diagnostic>,
        write_available: bool,
    },
    Saved {
        transaction: u64,
        result: Result<Source, SaveError>,
        write_available: bool,
    },
}
pub(super) struct SaveError {
    pub(super) diagnostic: Diagnostic,
    pub(super) renamed: bool,
}

const MAX_STORAGE_JOBS: usize = 2;

struct StorageQueue {
    state: Mutex<QueueState>,
    wake: Condvar,
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<Job>,
    watch_event: bool,
    stop: bool,
}

pub(super) struct Storage {
    queue: Arc<StorageQueue>,
    receiver: Option<Receiver<Event>>,
    thread: Option<JoinHandle<()>>,
}
impl Storage {
    #[cfg(test)]
    pub(super) fn start(
        path: PathBuf,
        state: PathBuf,
        write_default: bool,
    ) -> std::io::Result<Self> {
        Self::start_with_wake(path, state, write_default, None)
    }
    pub(super) fn start_with_wake(
        path: PathBuf,
        state: PathBuf,
        write_default: bool,
        wake: Option<Ping>,
    ) -> std::io::Result<Self> {
        let queue = Arc::new(StorageQueue {
            state: Mutex::new(QueueState::default()),
            wake: Condvar::new(),
        });
        let (results, receiver) = mpsc::sync_channel(8);
        let worker_queue = Arc::clone(&queue);
        let thread = thread::Builder::new()
            .name("floaters-storage".into())
            .spawn(move || {
                storage_loop(
                    &path,
                    &state,
                    write_default,
                    &worker_queue,
                    &results,
                    wake.as_ref(),
                );
            })?;
        Ok(Self {
            queue,
            receiver: Some(receiver),
            thread: Some(thread),
        })
    }
    pub(super) fn submit(&self, job: Job) -> Result<(), Diagnostic> {
        let mut state = self
            .queue
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.stop {
            return Err(error("storage_unavailable", "", "storage worker stopped"));
        }
        if state.jobs.len() >= MAX_STORAGE_JOBS {
            return Err(error("storage_unavailable", "", "storage queue is full"));
        }
        state.jobs.push_back(job);
        drop(state);
        self.queue.wake.notify_one();
        Ok(())
    }
    pub(super) fn poll(&self) -> Result<Event, TryRecvError> {
        self.receiver
            .as_ref()
            .expect("storage receiver alive")
            .try_recv()
    }
}
impl Drop for Storage {
    fn drop(&mut self) {
        {
            let mut state = self
                .queue
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.stop = true;
        }
        self.queue.wake.notify_all();
        self.receiver.take();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("storage worker panicked");
        }
    }
}

fn send_event(
    results: &SyncSender<Event>,
    wake: Option<&Ping>,
    event: Event,
) -> Result<(), Box<mpsc::SendError<Event>>> {
    results.send(event)?;
    if let Some(wake) = wake {
        wake.ping();
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "Jobs, file notifications and the fallback rescan share one worker loop"
)]
fn storage_loop(
    path: &Path,
    state: &Path,
    write_default: bool,
    queue: &Arc<StorageQueue>,
    results: &SyncSender<Event>,
    wake: Option<&Ping>,
) {
    let mut diagnostics = Vec::new();
    let state_lock = lock_state(state);
    if let Err(diagnostic) = &state_lock {
        diagnostics.push(diagnostic.clone());
    }
    let write_available = state_lock.is_ok();
    let startup = send_startup(
        path,
        state,
        results,
        wake,
        diagnostics,
        write_available,
        write_default,
    );
    let Ok(mut previous) = startup else {
        return;
    };
    let mut watcher = create_watcher(path, Arc::clone(queue));
    let mut installed_paths = Vec::new();
    reinstall_watches(path, watcher.as_mut(), &mut installed_paths);
    let mut fallback = Instant::now();
    let mut dirty: Option<(Instant, Instant)> = None;
    loop {
        let now = Instant::now();
        let next_fallback = fallback + Duration::from_secs(2);
        let next_debounce = dirty.map(|(first, last)| {
            (last + Duration::from_millis(50)).min(first + Duration::from_millis(250))
        });
        let wait_until = match next_debounce {
            Some(debounce) => debounce.min(next_fallback),
            None => next_fallback,
        };
        let timeout = wait_until.saturating_duration_since(now);
        let (job, saw_watch, stop) = {
            let mut guard = queue.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !guard.stop && guard.jobs.is_empty() && !guard.watch_event && !timeout.is_zero() {
                let (next_guard, _) = queue
                    .wake
                    .wait_timeout(guard, timeout)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next_guard;
            }
            let stop = guard.stop;
            let job = guard.jobs.pop_front();
            let saw_watch = std::mem::take(&mut guard.watch_event);
            (job, saw_watch, stop)
        };
        if stop {
            return;
        }
        match job {
            Some(Job::Record {
                transaction,
                recovery,
            }) => {
                let result = state_lock
                    .as_ref()
                    .map_err(Clone::clone)
                    .and_then(|_| write_record(state, &recovery));
                if send_event(
                    results,
                    wake,
                    Event::Recorded {
                        transaction,
                        result,
                        write_available: state_lock.is_ok(),
                    },
                )
                .is_err()
                {
                    return;
                }
            }
            Some(Job::Save {
                transaction,
                expected,
                text,
                recovery,
                replace_source,
            }) => {
                let result = state_lock
                    .as_ref()
                    .map_err(|diagnostic| SaveError {
                        diagnostic: diagnostic.clone(),
                        renamed: false,
                    })
                    .and_then(|_| save(path, state, &expected, &text, &recovery, replace_source));
                if let Ok(source) = &result {
                    previous = Some(source.revision.clone());
                }
                if send_event(
                    results,
                    wake,
                    Event::Saved {
                        transaction,
                        result,
                        write_available: state_lock.is_ok(),
                    },
                )
                .is_err()
                {
                    return;
                }
            }
            None => {}
        }
        let now = Instant::now();
        if saw_watch {
            dirty = Some((dirty.map_or(now, |(first, _)| first), now));
        }
        let fallback_due = now.duration_since(fallback) >= Duration::from_secs(2);
        if fallback_due {
            reinstall_watches(path, watcher.as_mut(), &mut installed_paths);
        }
        if fallback_due
            || dirty.is_some_and(|(first, last)| {
                now.duration_since(last) >= Duration::from_millis(50)
                    || now.duration_since(first) >= Duration::from_millis(250)
            })
        {
            let source = read_source(path);
            let changed = source
                .as_ref()
                .map_or(true, |source| previous.as_ref() != Some(&source.revision));
            if changed {
                if let Ok(source) = &source {
                    previous = Some(source.revision.clone());
                } else {
                    previous = None;
                }
                if send_event(results, wake, Event::Source(source)).is_err() {
                    return;
                }
            }
            dirty = None;
            fallback = now;
        }
    }
}

fn send_startup(
    path: &Path,
    state: &Path,
    results: &SyncSender<Event>,
    wake: Option<&Ping>,
    mut diagnostics: Vec<Diagnostic>,
    write_available: bool,
    write_default: bool,
) -> Result<Option<Revision>, Box<mpsc::SendError<Event>>> {
    let recovery = read_recovery(state, &mut diagnostics);
    let mut source = read_source(path);
    if write_available
        && write_default
        && source
            .as_ref()
            .is_ok_and(|source| source.revision == Revision::Missing)
    {
        match write_default_source(path) {
            Ok(()) => {
                tracing::info!(path = %path.display(), "wrote the default configuration file");
                source = read_source(path);
            }
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "write the default configuration file");
            }
        }
    }
    let previous = source.as_ref().ok().map(|source| source.revision.clone());
    send_event(
        results,
        wake,
        Event::Startup(Startup {
            source,
            recovery,
            diagnostics,
            write_available,
        }),
    )?;
    Ok(previous)
}

/// Commented defaults written when the configuration file is missing at startup.
pub(super) const DEFAULT_SOURCE: &str = include_str!("default.toml");

/// Writes [`DEFAULT_SOURCE`] to `path` unless something already exists there.
fn write_default_source(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        result => result?,
    };
    file.write_all(DEFAULT_SOURCE.as_bytes())?;
    file.sync_all()?;
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn is_relevant_watch_event(
    path: &Path,
    parent: &Path,
    event: &notify::Result<notify::Event>,
) -> bool {
    let Ok(event) = event else {
        return true;
    };
    if matches!(event.kind, notify::EventKind::Access(_)) {
        return false;
    }
    event.paths.is_empty()
        || event
            .paths
            .iter()
            .any(|changed| changed == path || changed == parent || changed.parent() == Some(parent))
}

fn create_watcher(path: &Path, queue: Arc<StorageQueue>) -> Option<notify::RecommendedWatcher> {
    let target = path.to_path_buf();
    let parent = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if !is_relevant_watch_event(&target, &parent, &event) {
            return;
        }
        let mut state = queue.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.watch_event {
            state.watch_event = true;
            drop(state);
            queue.wake.notify_one();
        }
    })
    .ok()
}

fn reinstall_watches(
    path: &Path,
    notifier: Option<&mut notify::RecommendedWatcher>,
    installed_paths: &mut Vec<PathBuf>,
) {
    let Some(watcher) = notifier else {
        return;
    };
    for old in installed_paths.drain(..) {
        if let Err(error) = watcher.unwatch(&old) {
            tracing::trace!(?error, "remove configuration watch");
        }
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    for target in [Some(path), Some(parent), parent.parent()]
        .into_iter()
        .flatten()
    {
        if watcher.watch(target, RecursiveMode::NonRecursive).is_ok() {
            installed_paths.push(target.to_path_buf());
        }
    }
}

fn metadata_identity(metadata: &fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}
pub(super) fn read_source(path: &Path) -> Result<Source, Diagnostic> {
    for _ in 0..3 {
        let fd = match rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => {
                return Ok(Source {
                    bytes: None,
                    revision: Revision::Missing,
                });
            }
            Err(e) => return Err(error("source_unreadable", "", e.to_string())),
        };
        let mut file = File::from(fd);
        let before = file
            .metadata()
            .map_err(|e| error("source_unreadable", "", e.to_string()))?;
        if !before.is_file() {
            return Err(error(
                "not_regular_file",
                "",
                "Configuration source must be a regular file",
            ));
        }
        if before.len() > u64::try_from(MAX_FILE).expect("limit fits u64") {
            return Err(error(
                "document_too_large",
                "",
                "Configuration source exceeds 64 KiB",
            ));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(u64::try_from(MAX_FILE + 1).expect("limit fits u64"))
            .read_to_end(&mut bytes)
            .map_err(|e| error("source_unreadable", "", e.to_string()))?;
        let after = file
            .metadata()
            .map_err(|e| error("source_unreadable", "", e.to_string()))?;
        let current =
            fs::metadata(path).map_err(|e| error("unstable_source", "", e.to_string()))?;
        if metadata_identity(&before) == metadata_identity(&after)
            && metadata_identity(&after) == metadata_identity(&current)
            && bytes.len() <= MAX_FILE
        {
            return Ok(Source {
                revision: revision(&bytes),
                bytes: Some(bytes),
            });
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err(error(
        "unstable_source",
        "",
        "Source changed during every bounded read attempt",
    ))
}

fn read_recovery(state: &Path, diagnostics: &mut Vec<Diagnostic>) -> Option<Recovery> {
    for name in ["recovery.json", "recovery.backup.json"] {
        let path = state.join(name);
        let result = (|| {
            let bytes = read_regular(&path, 1_048_576)?;
            let record: Record = serde_json::from_slice(&bytes)?;
            let payload = serde_json::to_vec(&record.payload)?;
            if record.checksum != digest(&payload) || record.payload.version != 1 {
                return Err(std::io::Error::other(
                    "invalid recovery checksum or version",
                ));
            }
            Ok(record.payload)
        })();
        match result {
            Ok(record) => return Some(record),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => diagnostics.push(error(
                "invalid_recovery_record",
                "",
                format!("{}: {e}", path.display()),
            )),
        }
    }
    None
}
#[cfg(test)]
pub(super) fn read_recovery_for_test(
    state: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Recovery> {
    read_recovery(state, diagnostics)
}
#[cfg(test)]
pub(super) fn write_recovery_for_test(state: &Path, recovery: &Recovery) -> Result<(), Diagnostic> {
    write_record(state, recovery)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Direct map_err adapter consumes the I/O error"
)]
fn io_error(e: std::io::Error) -> Diagnostic {
    error("storage_error", "", e.to_string())
}
fn read_regular(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(
            "Recovery storage must be a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(u64::try_from(limit + 1).expect("record limit fits u64"))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(std::io::Error::other(
            "Recovery storage exceeds its byte limit",
        ));
    }
    Ok(bytes)
}
fn lock_state(state: &Path) -> Result<File, Diagnostic> {
    fs::create_dir_all(state).map_err(io_error)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(
            i32::try_from(
                rustix::fs::OFlags::NOFOLLOW.bits() | rustix::fs::OFlags::NONBLOCK.bits(),
            )
            .expect("file flags fit i32"),
        )
        .open(state.join(".writer.lock"))
        .map_err(io_error)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(error(
            "storage_unavailable",
            "",
            "State lock must be a regular file",
        ));
    }
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(|e| error("storage_unavailable", "", e.to_string()))?;
    Ok(file)
}
fn write_record(state: &Path, recovery: &Recovery) -> Result<(), Diagnostic> {
    fs::create_dir_all(state).map_err(io_error)?;
    let payload =
        serde_json::to_vec(recovery).map_err(|e| error("storage_error", "", e.to_string()))?;
    let record = serde_json::to_vec(&Record {
        checksum: digest(&payload),
        payload: recovery.clone(),
    })
    .map_err(|e| error("storage_error", "", e.to_string()))?;
    let current = state.join("recovery.json");
    if let Ok(bytes) = read_regular(&current, 1_048_576) {
        let valid = serde_json::from_slice::<Record>(&bytes)
            .is_ok_and(|r| serde_json::to_vec(&r.payload).is_ok_and(|p| digest(&p) == r.checksum));
        if valid {
            replace(&state.join("recovery.backup.json"), &bytes).map_err(|e| e.diagnostic)?;
        }
    }
    replace(&current, &record).map_err(|e| e.diagnostic)
}

fn replace(path: &Path, bytes: &[u8]) -> Result<(), SaveError> {
    replace_checked(path, bytes, None)
}
fn replace_checked(
    path: &Path,
    bytes: &[u8],
    expected: Option<&Revision>,
) -> Result<(), SaveError> {
    let fail = |e: std::io::Error| SaveError {
        diagnostic: io_error(e),
        renamed: false,
    };
    let parent = path.parent().unwrap_or(Path::new("."));
    if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        return Err(SaveError {
            diagnostic: error(
                "manual_save_required",
                "",
                "Managed destinations must be regular files, not symlinks",
            ),
            renamed: false,
        });
    }
    let temporary = parent.join(format!(".floaters-{}.tmp", token().map_err(fail)?));
    let outcome = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(fail)?;
        file.write_all(bytes).map_err(fail)?;
        file.sync_all().map_err(fail)?;
        if let Some(expected) = expected {
            if read_source(path)
                .map_err(|diagnostic| SaveError {
                    diagnostic,
                    renamed: false,
                })?
                .revision
                != *expected
            {
                return Err(SaveError {
                    diagnostic: error(
                        "source_conflict",
                        "",
                        "Source revision changed after writing the temporary file",
                    ),
                    renamed: false,
                });
            }
            if fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
                return Err(SaveError {
                    diagnostic: error(
                        "manual_save_required",
                        "",
                        "Managed saves reject symlink destinations",
                    ),
                    renamed: false,
                });
            }
        }
        fs::rename(&temporary, path).map_err(fail)?;
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| SaveError {
                diagnostic: error("durability_uncertain", "", e.to_string()),
                renamed: true,
            })
    })();
    if outcome.is_err()
        && let Err(e) = fs::remove_file(&temporary)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(?e, "remove temporary configuration file");
    }
    outcome
}

fn lock_source(parent: &Path) -> Result<File, Diagnostic> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(
            i32::try_from(rustix::fs::OFlags::NOFOLLOW.bits()).expect("NOFOLLOW fits i32"),
        )
        .open(parent.join(".floaters.lock"))
        .map_err(io_error)?;
    if !lock.metadata().map_err(io_error)?.is_file() {
        return Err(error(
            "not_regular_file",
            "",
            "The source writer lock must be a regular file",
        ));
    }
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(|e| error("busy", "", e.to_string()))?;
    Ok(lock)
}

fn save(
    path: &Path,
    state: &Path,
    expected: &Revision,
    text: &str,
    recovery: &Recovery,
    replace_source: bool,
) -> Result<Source, SaveError> {
    let before_rename = |diagnostic| SaveError {
        diagnostic,
        renamed: false,
    };
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|e| before_rename(io_error(e)))?;
    let _source_lock = lock_source(parent).map_err(before_rename)?;
    let source = read_source(path).map_err(before_rename)?;
    if &source.revision != expected {
        return Err(before_rename(error(
            "source_conflict",
            "",
            "Source revision changed before saving",
        )));
    }
    if replace_source
        && let Ok(text) = source.text()
        && let Ok(document) = text.parse::<toml_edit::DocumentMut>()
        && document
            .get("schema_version")
            .and_then(toml_edit::Item::as_integer)
            .is_some_and(|version| version > 1)
    {
        return Err(before_rename(error(
            "manual_save_required",
            "schema_version",
            "Managed writes do not downgrade a newer configuration schema",
        )));
    }
    if replace_source {
        if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
            return Err(before_rename(error(
                "manual_save_required",
                "",
                "Saving through a symlink requires a manual save",
            )));
        }
        let mut intent = recovery.clone();
        intent.phase = Phase::ConfirmedSaveIntent {
            base: expected.clone(),
            target: revision(text.as_bytes()),
            text: text.into(),
        };
        write_record(state, &intent).map_err(before_rename)?;
        if let Some(bytes) = &source.bytes {
            replace(&parent.join(".floaters-source-backup.toml"), bytes)?;
        }
        // The final revision check is after all pre-rename recovery writes; advisory locks cannot exclude an editor.
        if read_source(path).map_err(before_rename)?.revision != *expected {
            return Err(before_rename(error(
                "source_conflict",
                "",
                "Source revision changed during save preparation",
            )));
        }
        replace_checked(path, text.as_bytes(), Some(expected))?;
    } else if read_source(path).map_err(before_rename)?.revision != *expected {
        return Err(before_rename(error(
            "source_conflict",
            "",
            "File source changed before accepting its recovery record",
        )));
    }
    let mut accepted = recovery.clone();
    accepted.phase = Phase::Accepted;
    accepted.durable_text = text.into();
    accepted.durable_revision = if replace_source {
        revision(text.as_bytes())
    } else {
        expected.clone()
    };
    write_record(state, &accepted).map_err(|diagnostic| SaveError {
        diagnostic,
        renamed: replace_source,
    })?;
    if read_source(path)
        .map_err(|diagnostic| SaveError {
            diagnostic,
            renamed: replace_source,
        })?
        .revision
        != accepted.durable_revision
    {
        return Err(SaveError {
            diagnostic: error(
                "source_conflict",
                "",
                "Source diverged after save finalization",
            ),
            renamed: replace_source,
        });
    }
    Ok(Source {
        bytes: Some(text.as_bytes().to_vec()),
        revision: accepted.durable_revision,
    })
}

#[cfg(test)]
mod watcher_tests {
    use super::*;
    use notify::{
        EventKind,
        event::{AccessKind, CreateKind, ModifyKind, RemoveKind},
    };

    #[test]
    fn watch_filter_ignores_self_reads_and_unrelated_siblings() {
        let path = Path::new("/home/user/.config/floaters/config.toml");
        let parent = Path::new("/home/user/.config/floaters");
        let event = |kind, paths: &[&str]| {
            Ok(notify::Event {
                kind,
                paths: paths.iter().map(PathBuf::from).collect(),
                attrs: notify::event::EventAttributes::default(),
            })
        };
        assert!(!is_relevant_watch_event(
            path,
            parent,
            &event(
                EventKind::Access(AccessKind::Any),
                &["/home/user/.config/floaters/config.toml"]
            ),
        ));
        assert!(!is_relevant_watch_event(
            path,
            parent,
            &event(
                EventKind::Modify(ModifyKind::Any),
                &["/home/user/.config/other-app/state.json"]
            ),
        ));
        assert!(is_relevant_watch_event(
            path,
            parent,
            &event(
                EventKind::Modify(ModifyKind::Any),
                &["/home/user/.config/floaters/config.toml"]
            ),
        ));
        assert!(is_relevant_watch_event(
            path,
            parent,
            &event(
                EventKind::Create(CreateKind::File),
                &["/home/user/.config/floaters/.tmp-save"]
            ),
        ));
        assert!(is_relevant_watch_event(
            path,
            parent,
            &event(
                EventKind::Remove(RemoveKind::Folder),
                &["/home/user/.config/floaters"]
            ),
        ));
    }
}
