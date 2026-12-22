//! Shell requests have bounded replies and half-second I/O timeouts; callers can retry idempotent commands.
//!
//! A [`Watch`] connection stays open and receives one snapshot line whenever the desktop
//! changes, so the taskbar follows the compositor without polling. All calls here block,
//! so they run on the worker threads in [`crate::runtime::service`], never on the UI thread.
use anyhow::{Context, Result, bail};
use floaters_ipc::{Command, MAX_REQUEST, MAX_RESPONSE, Request, Response, Snapshot, VERSION};
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

/// How long [`Watch::read`] blocks waiting for data before letting its caller check for stop.
const WATCH_READ_TIMEOUT: Duration = Duration::from_millis(250);

pub(crate) fn socket_path() -> Result<PathBuf> {
    let display = std::env::var_os("WAYLAND_DISPLAY").context("WAYLAND_DISPLAY is required")?;
    let display = Path::new(&display);
    let mut name = display.as_os_str().to_os_string();
    name.push(".floaters-ipc");
    if display.is_absolute() {
        Ok(name.into())
    } else {
        Ok(PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is required")?,
        )
        .join(name))
    }
}

/// A timeout returns `None`; the compositor may already have applied the command.
pub(crate) fn request(path: &Path, command: Command) -> Result<Option<Response>> {
    match exchange(path, command) {
        Ok(response) => Ok(Some(response)),
        Err(error)
            if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                )
            }) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn send(path: &Path, command: Command) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(path).context("connect to Floaters IPC")?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    let mut bytes = serde_json::to_vec(&Request {
        version: VERSION,
        command,
    })?;
    bytes.push(b'\n');
    if bytes.len() > MAX_REQUEST {
        bail!("Floaters IPC request exceeds its size limit");
    }
    stream.write_all(&bytes)?;
    Ok(stream)
}

fn parse(bytes: &[u8]) -> Result<Response> {
    let response: Response = serde_json::from_slice(bytes)?;
    if response.version != VERSION {
        bail!("unsupported Floaters IPC version");
    }
    if let Some(error) = &response.error {
        bail!("Floaters: {error}");
    }
    Ok(response)
}

fn exchange(path: &Path, command: Command) -> Result<Response> {
    let stream = send(path, command)?;
    let mut bytes = Vec::new();
    stream
        .take(u64::try_from(MAX_RESPONSE)? + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RESPONSE {
        bail!("Floaters IPC reply exceeds its size limit");
    }
    parse(&bytes)
}

/// An open snapshot subscription, read by repeated calls to [`Watch::read`].
pub(crate) struct Watch {
    received: Vec<u8>,
    /// Whether the compositor has accepted the subscription with its first snapshot.
    accepted: bool,
}

/// How one [`Watch::read`] ended.
pub(crate) enum WatchEvent {
    /// The newest snapshot received, or `None` after waiting without one; the subscription continues.
    Snapshots(Option<Box<Snapshot>>),
    /// The compositor rejected the subscription before accepting it, so it lacks the command.
    Unsupported,
    /// The connection closed or broke; resubscribe and resynchronize.
    Closed,
}

impl Watch {
    /// Subscribes to snapshot changes and returns the stream to pass to [`Watch::read`].
    pub(crate) fn connect(path: &Path) -> Result<(Self, UnixStream)> {
        let stream = send(path, Command::Watch)?;
        stream.set_read_timeout(Some(WATCH_READ_TIMEOUT))?;
        Ok((
            Self {
                received: Vec::new(),
                accepted: false,
            },
            stream,
        ))
    }

    /// Waits for data, at most [`WATCH_READ_TIMEOUT`], and returns each complete line received.
    pub(crate) fn read(&mut self, mut stream: &UnixStream) -> WatchEvent {
        let mut buffer = [0; 16_384];
        let mut closed = false;
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => closed = true,
                Ok(count) => self.received.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => closed = true,
            }
            break;
        }
        let mut latest = None;
        loop {
            let line: Vec<u8> = match self.received.iter().position(|byte| *byte == b'\n') {
                Some(end) => self.received.drain(..=end).collect(),
                // A rejection is the connection's only reply, unterminated before it closes.
                None if closed && !self.received.is_empty() => std::mem::take(&mut self.received),
                None => break,
            };
            match parse(&line).ok().and_then(|response| response.snapshot) {
                Some(snapshot) => {
                    self.accepted = true;
                    latest = Some(snapshot);
                }
                None if !self.accepted => return WatchEvent::Unsupported,
                None => return WatchEvent::Closed,
            }
        }
        if self.received.len() > MAX_RESPONSE {
            return WatchEvent::Closed;
        }
        // A final snapshot is applied first; the next read reports the closed stream.
        if closed && latest.is_none() {
            return WatchEvent::Closed;
        }
        WatchEvent::Snapshots(latest.map(Box::new))
    }
}

pub(crate) fn snapshot(path: &Path) -> Result<Option<Snapshot>> {
    let Some(response) = request(path, Command::Snapshot)? else {
        return Ok(None);
    };
    Ok(Some(
        response
            .snapshot
            .context("Floaters reply has no snapshot")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_ipc::WindowAction;
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
        sync::mpsc,
        thread,
        time::Instant,
    };

    fn accept(listener: &UnixListener) -> Result<UnixStream> {
        listener.set_nonblocking(true)?;
        let started = Instant::now();
        loop {
            match listener.accept() {
                Ok((stream, _)) => return Ok(stream),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < Duration::from_secs(2) =>
                {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn read_request(stream: &UnixStream) -> Result<Request> {
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut bytes = String::new();
        BufReader::new(stream).read_line(&mut bytes)?;
        Ok(serde_json::from_str(&bytes)?)
    }

    #[test]
    fn timeout_does_not_replay_an_action_and_the_next_snapshot_recovers() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("floaters-shell-timeout-{}", std::process::id()));
        let listener = UnixListener::bind(&path)?;
        let result = thread::scope(|scope| -> Result<()> {
            let (resume, paused) = mpsc::channel();
            let server = scope.spawn(move || -> Result<()> {
                let stream = accept(&listener)?;
                assert!(matches!(
                    read_request(&stream)?.command,
                    Command::Action {
                        action: WindowAction::ShowDesktop,
                        window: None,
                    }
                ));
                paused.recv_timeout(Duration::from_secs(2))?;
                drop(stream);
                let mut stream = accept(&listener)?;
                assert!(matches!(read_request(&stream)?.command, Command::Snapshot));
                stream.write_all(
                    br#"{"version":1,"error":null,"snapshot":{"workspace":7,"focused":null,"windows":[],"outputs":[]}}"#,
                )?;
                Ok(())
            });
            assert!(
                request(
                    &path,
                    Command::Action {
                        action: WindowAction::ShowDesktop,
                        window: None,
                    },
                )?
                .is_none()
            );
            resume.send(())?;
            let recovered = snapshot(&path)?.expect("next snapshot succeeds after the timeout");
            assert_eq!(recovered.workspace, 7);
            server.join().expect("IPC server must not panic")?;
            Ok(())
        });
        std::fs::remove_file(path)?;
        result
    }

    #[test]
    fn protocol_failures_are_not_treated_as_timeouts() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("floaters-shell-protocol-{}", std::process::id()));
        let listener = UnixListener::bind(&path)?;
        let result = thread::scope(|scope| -> Result<()> {
            let responses = [
                r#"{"version":999,"error":null,"snapshot":null}"#,
                r#"{"version":1,"error":"rejected","snapshot":null}"#,
                "invalid JSON",
                r#"{"version":1,"error":null,"snapshot":null}"#,
            ];
            let server = scope.spawn(move || -> Result<()> {
                for response in responses {
                    let mut stream = accept(&listener)?;
                    read_request(&stream)?;
                    stream.write_all(response.as_bytes())?;
                }
                Ok(())
            });
            for expected in [
                "unsupported Floaters IPC version",
                "Floaters: rejected",
                "expected value",
                "Floaters reply has no snapshot",
            ] {
                let error = snapshot(&path).expect_err("protocol errors remain fatal");
                assert!(error.to_string().contains(expected), "{error:#}");
            }
            server.join().expect("IPC server must not panic")?;
            Ok(())
        });
        std::fs::remove_file(path)?;
        result
    }
    fn wait_for(watch: &mut Watch, stream: &UnixStream) -> WatchEvent {
        let started = Instant::now();
        loop {
            match watch.read(stream) {
                WatchEvent::Snapshots(None) if started.elapsed() < Duration::from_secs(2) => {
                    thread::sleep(Duration::from_millis(1));
                }
                event => return event,
            }
        }
    }

    #[test]
    fn watch_delivers_the_newest_snapshot_and_reports_closure() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("floaters-shell-watch-{}", std::process::id()));
        let listener = UnixListener::bind(&path)?;
        let result = thread::scope(|scope| -> Result<()> {
            let (next, proceed) = mpsc::channel();
            let server = scope.spawn(move || -> Result<()> {
                let mut stream = accept(&listener)?;
                assert!(matches!(read_request(&stream)?.command, Command::Watch));
                let line = |workspace: u8| {
                    format!(
                        "{{\"version\":1,\"error\":null,\"snapshot\":{{\"workspace\":{workspace},\"focused\":null,\"windows\":[],\"outputs\":[]}}}}\n"
                    )
                };
                stream.write_all(line(1).as_bytes())?;
                proceed.recv_timeout(Duration::from_secs(2))?;
                // Two changes in one read collapse to the newest; a split line waits for its end.
                let both = line(2) + &line(3);
                let (whole, split) = both.split_at(both.len() - 5);
                stream.write_all(whole.as_bytes())?;
                proceed.recv_timeout(Duration::from_secs(2))?;
                stream.write_all(split.as_bytes())?;
                proceed.recv_timeout(Duration::from_secs(2))?;
                Ok(())
            });
            let (mut watch, stream) = Watch::connect(&path)?;
            let WatchEvent::Snapshots(Some(first)) = wait_for(&mut watch, &stream) else {
                panic!("first snapshot");
            };
            assert_eq!(first.workspace, 1);
            next.send(())?;
            let WatchEvent::Snapshots(Some(second)) = wait_for(&mut watch, &stream) else {
                panic!("complete line");
            };
            assert_eq!(second.workspace, 2);
            next.send(())?;
            let WatchEvent::Snapshots(Some(third)) = wait_for(&mut watch, &stream) else {
                panic!("rest of the split line");
            };
            assert_eq!(third.workspace, 3);
            next.send(())?;
            server.join().expect("IPC server must not panic")?;
            assert!(matches!(wait_for(&mut watch, &stream), WatchEvent::Closed));
            Ok(())
        });
        std::fs::remove_file(path)?;
        result
    }

    #[test]
    fn watch_rejection_means_the_compositor_lacks_subscriptions() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("floaters-shell-unwatched-{}", std::process::id()));
        let listener = UnixListener::bind(&path)?;
        let result = thread::scope(|scope| -> Result<()> {
            let server = scope.spawn(move || -> Result<()> {
                let mut stream = accept(&listener)?;
                read_request(&stream)?;
                stream.write_all(
                    br#"{"version":1,"error":"invalid request JSON","snapshot":null}"#,
                )?;
                Ok(())
            });
            let (mut watch, stream) = Watch::connect(&path)?;
            server.join().expect("IPC server must not panic")?;
            assert!(matches!(
                wait_for(&mut watch, &stream),
                WatchEvent::Unsupported
            ));
            Ok(())
        });
        std::fs::remove_file(path)?;
        result
    }
}
