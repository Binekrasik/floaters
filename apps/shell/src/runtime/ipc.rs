//! Shell requests have bounded replies and half-second I/O timeouts; callers can retry idempotent commands.
//!
//! A [`Watch`] connection stays open and receives one snapshot line whenever the desktop
//! changes, so the taskbar follows the compositor without polling. All calls here block,
//! so they run on the worker threads in [`crate::runtime::service`], never on the UI thread.
use anyhow::{Context, Result, bail};
use floaters_ipc::{Command, Request, Response, Snapshot, VERSION, client};
use std::{os::unix::net::UnixStream, path::Path, time::Duration};

/// How long one read or write of a request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
/// How long [`Watch::read`] blocks waiting for data before letting its caller check for stop.
const WATCH_READ_TIMEOUT: Duration = Duration::from_millis(250);

/// A timeout returns `None`; the compositor may already have applied the command.
pub(crate) fn request(path: &Path, command: Command) -> Result<Option<Response>> {
    match client::request(path, command, REQUEST_TIMEOUT) {
        Ok(response) => accepted(response).map(Some),
        Err(error) if error.timed_out() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The reply, or the compositor's refusal as an error.
fn accepted(response: Response) -> Result<Response> {
    if let Some(error) = &response.error {
        bail!("Floaters: {error}");
    }
    Ok(response)
}

/// An open snapshot subscription, read by repeated calls to [`Watch::read`].
pub(crate) struct Watch {
    lines: client::Lines,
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
        let stream = client::connect(path, REQUEST_TIMEOUT)?;
        let (version, command) = (VERSION, Command::Watch);
        client::send(&stream, &Request { version, command })?;
        stream.set_read_timeout(Some(WATCH_READ_TIMEOUT))?;
        Ok((
            Self {
                lines: client::Lines::default(),
                accepted: false,
            },
            stream,
        ))
    }

    /// Waits for data, at most [`WATCH_READ_TIMEOUT`], and returns each complete line received.
    pub(crate) fn read(&mut self, stream: &UnixStream) -> WatchEvent {
        let Ok(batch) = self.lines.read(stream) else {
            return WatchEvent::Closed;
        };
        let mut latest = None;
        for line in batch.lines {
            let reply = client::decode(&line).map_err(Into::into).and_then(accepted);
            match reply.ok().and_then(|response| response.snapshot) {
                Some(snapshot) => {
                    self.accepted = true;
                    latest = Some(snapshot);
                }
                None if !self.accepted => return WatchEvent::Unsupported,
                None => return WatchEvent::Closed,
            }
        }
        // A final snapshot is applied first; the next read reports the closed stream.
        if batch.closed && latest.is_none() {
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
        io::{BufRead, BufReader, Write as _},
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
