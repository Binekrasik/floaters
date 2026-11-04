//! Shell requests have bounded replies and half-second I/O timeouts; callers can retry idempotent commands.
use anyhow::{Context, Result, bail};
use floaters_ipc::{Command, MAX_REQUEST, MAX_RESPONSE, Request, Response, Snapshot, VERSION};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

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

fn exchange(path: &Path, command: Command) -> Result<Response> {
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
    let mut bytes = Vec::new();
    stream
        .take(u64::try_from(MAX_RESPONSE)? + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RESPONSE {
        bail!("Floaters IPC reply exceeds its size limit");
    }
    let response: Response = serde_json::from_slice(&bytes)?;
    if response.version != VERSION {
        bail!("unsupported Floaters IPC version");
    }
    if let Some(error) = &response.error {
        bail!("Floaters: {error}");
    }
    Ok(response)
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
}
