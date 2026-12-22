//! Blocking connections to the compositor's private socket.
//!
//! A request and each reply are one line of JSON. Most connections carry one request and its
//! reply; a subscription stays open and its [`Lines`] arrive as the compositor sends them. Every
//! read and write has a timeout, so no call blocks longer than its caller allows. GUI programs
//! run these on a worker thread.
use crate::{Command, MAX_REQUEST, MAX_RESPONSE, Request, Response, VERSION, config};
use serde::Serialize;
use std::{
    ffi::{OsStr, OsString},
    io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

/// Why a request got no usable reply.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// No compositor listens at the path.
    #[error("connect to Floaters at {path}")]
    Connect {
        /// The socket tried.
        path: PathBuf,
        /// What the system reported.
        source: std::io::Error,
    },
    /// Reading or writing failed, or took longer than the timeout.
    #[error("exchange data with Floaters: {0}")]
    Io(#[from] std::io::Error),
    /// The encoded request is longer than [`MAX_REQUEST`]; nothing was sent.
    #[error("Floaters IPC request exceeds its size limit")]
    RequestTooLarge,
    /// The reply is longer than [`MAX_RESPONSE`].
    #[error("Floaters IPC reply exceeds its size limit")]
    ResponseTooLarge,
    /// The reply isn't the JSON this client knows.
    #[error("parse the Floaters reply: {0}")]
    Json(#[from] serde_json::Error),
    /// The compositor speaks another protocol version.
    #[error("unsupported Floaters IPC version")]
    Version,
}

impl Error {
    /// Whether the timeout passed. The compositor may still have carried out the request.
    pub fn timed_out(&self) -> bool {
        matches!(self, Self::Io(error) if is_timeout(error))
    }
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// The IPC socket's file name for a compositor whose Wayland socket is `display`.
pub fn socket_name(display: &OsStr) -> OsString {
    let mut name = display.to_os_string();
    name.push(".floaters-ipc");
    name
}

/// Socket of the running compositor: `FLOATERS_SOCKET`, else
/// `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY.floaters-ipc`. `None` when the variables it needs are unset.
pub fn default_socket_path() -> Option<PathBuf> {
    let variable = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    socket_path(
        variable("FLOATERS_SOCKET"),
        variable("WAYLAND_DISPLAY").as_deref(),
        variable("XDG_RUNTIME_DIR"),
    )
}

fn socket_path(
    explicit: Option<OsString>,
    display: Option<&OsStr>,
    runtime: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.into());
    }
    let name = PathBuf::from(socket_name(display?));
    // WAYLAND_DISPLAY can be the socket's absolute path.
    if name.is_absolute() {
        return Some(name);
    }
    Some(PathBuf::from(runtime?).join(name))
}

/// Connects to the compositor at `path`. Each later read and write may take up to `timeout`.
///
/// # Errors
/// [`Error::Connect`] when nothing listens there.
pub fn connect(path: &Path, timeout: Duration) -> Result<UnixStream, Error> {
    let stream = UnixStream::connect(path).map_err(|source| Error::Connect {
        path: path.to_owned(),
        source,
    })?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

/// The line `request` is sent as.
///
/// # Errors
/// [`Error::RequestTooLarge`] past [`MAX_REQUEST`] bytes.
pub fn encode(request: &impl Serialize) -> Result<Vec<u8>, Error> {
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    if line.len() > MAX_REQUEST {
        return Err(Error::RequestTooLarge);
    }
    Ok(line)
}

/// Sends one request.
///
/// # Errors
/// When the request is too large or the write fails.
pub fn send(mut stream: &UnixStream, request: &impl Serialize) -> Result<(), Error> {
    stream.write_all(&encode(request)?)?;
    Ok(())
}

/// Reads one reply line, which the end of the stream may terminate.
///
/// # Errors
/// When the read fails or times out, or the line is longer than [`MAX_RESPONSE`].
pub fn receive(stream: &UnixStream) -> Result<Vec<u8>, Error> {
    let mut line = Vec::new();
    let limit = u64::try_from(MAX_RESPONSE).unwrap_or(u64::MAX);
    BufReader::new(stream.take(limit.saturating_add(1))).read_until(b'\n', &mut line)?;
    if line.len() > MAX_RESPONSE {
        return Err(Error::ResponseTooLarge);
    }
    Ok(line)
}

/// Runs a desktop `command` and returns the compositor's reply, which may carry an error.
///
/// # Errors
/// When no reply of this protocol version arrives within `timeout`.
pub fn request(path: &Path, command: Command, timeout: Duration) -> Result<Response, Error> {
    let stream = connect(path, timeout)?;
    let version = VERSION;
    send(&stream, &Request { version, command })?;
    decode(&receive(&stream)?)
}

/// Parses one desktop reply.
///
/// # Errors
/// When it isn't a reply of this protocol version.
pub fn decode(line: &[u8]) -> Result<Response, Error> {
    let response: Response = serde_json::from_slice(line)?;
    if response.version != VERSION {
        return Err(Error::Version);
    }
    Ok(response)
}

/// The configuration protocol, `floaters_ipc::config`, over the same socket.
pub mod configuration {
    use super::{Error, Path, UnixStream, config, connect, receive};
    use config::{Command, Request, Response, VERSION};
    use std::time::Duration;

    /// Sends one configuration `command`.
    ///
    /// # Errors
    /// When the request is too large or the write fails.
    pub fn send(stream: &UnixStream, command: Command) -> Result<(), Error> {
        let version = VERSION;
        super::send(stream, &Request { version, command })
    }

    /// Runs one configuration `command` and returns the reply, which may carry an error.
    ///
    /// # Errors
    /// When no reply of this protocol version arrives within `timeout`.
    pub fn request(path: &Path, command: Command, timeout: Duration) -> Result<Response, Error> {
        let stream = connect(path, timeout)?;
        send(&stream, command)?;
        decode(&receive(&stream)?)
    }

    /// Parses one configuration reply or subscription event.
    ///
    /// # Errors
    /// When it isn't a message of this protocol version.
    pub fn decode(line: &[u8]) -> Result<Response, Error> {
        let response: Response = serde_json::from_slice(line)?;
        if response.version != VERSION {
            return Err(Error::Version);
        }
        Ok(response)
    }
}

/// Splits what a subscription sends into lines.
#[derive(Debug, Default)]
pub struct Lines {
    received: Vec<u8>,
}

/// What one [`Lines::read`] found.
#[derive(Debug, Default)]
pub struct Batch {
    /// Complete lines, oldest first, without their newlines.
    pub lines: Vec<Vec<u8>>,
    /// The compositor closed the connection. An unterminated last line is then in `lines`.
    pub closed: bool,
}

impl Lines {
    /// Waits for data for at most the stream's read timeout and returns the complete lines so
    /// far. The batch is empty when nothing arrived in time.
    ///
    /// # Errors
    /// When the read fails, or an incomplete line is longer than [`MAX_RESPONSE`].
    pub fn read(&mut self, mut stream: &UnixStream) -> Result<Batch, Error> {
        let mut buffer = [0; 16_384];
        let mut batch = Batch::default();
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => batch.closed = true,
                Ok(count) => self.received.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if is_timeout(&error) => {}
                Err(error) => return Err(error.into()),
            }
            break;
        }
        while let Some(end) = self.received.iter().position(|byte| *byte == b'\n') {
            let rest = self.received.split_off(end + 1);
            let mut line = std::mem::replace(&mut self.received, rest);
            line.pop();
            batch.lines.push(line);
        }
        if batch.closed && !self.received.is_empty() {
            batch.lines.push(std::mem::take(&mut self.received));
        }
        if self.received.len() > MAX_RESPONSE {
            return Err(Error::ResponseTooLarge);
        }
        Ok(batch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(2);

    #[test]
    fn an_explicit_socket_beats_the_wayland_display() {
        let path = |explicit: Option<&str>, display: Option<&str>, runtime: Option<&str>| {
            socket_path(
                explicit.map(Into::into),
                display.map(OsStr::new),
                runtime.map(Into::into),
            )
        };
        let runtime = Some("/run/user/1000");
        assert_eq!(
            path(Some("/tmp/a"), Some("wayland-1"), runtime),
            Some("/tmp/a".into())
        );
        assert_eq!(
            path(None, Some("wayland-1"), runtime),
            Some("/run/user/1000/wayland-1.floaters-ipc".into())
        );
        assert_eq!(
            path(None, Some("/tmp/wayland-1"), None),
            Some("/tmp/wayland-1.floaters-ipc".into())
        );
        assert_eq!(path(None, Some("wayland-1"), None), None);
        assert_eq!(path(None, None, runtime), None);
    }

    #[test]
    fn oversized_requests_are_not_sent() {
        assert!(matches!(
            encode(&"x".repeat(MAX_REQUEST)),
            Err(Error::RequestTooLarge)
        ));
        assert_eq!(encode(&"x").expect("short"), b"\"x\"\n");
    }

    #[test]
    fn a_reply_ends_at_a_newline_or_the_end_of_the_stream() {
        for sent in [&b"reply\nrest"[..], b"reply"] {
            let (ours, mut theirs) = UnixStream::pair().expect("socket pair");
            ours.set_read_timeout(Some(TIMEOUT)).expect("timeout");
            theirs.write_all(sent).expect("write");
            drop(theirs);
            let line = receive(&ours).expect("a line");
            assert_eq!(line.trim_ascii_end(), b"reply");
        }
    }

    #[test]
    fn a_silent_compositor_times_out() {
        let (ours, _theirs) = UnixStream::pair().expect("socket pair");
        ours.set_read_timeout(Some(Duration::from_millis(1)))
            .expect("timeout");
        assert!(receive(&ours).expect_err("nothing was sent").timed_out());
        assert!(!Error::Version.timed_out());
    }

    #[test]
    fn subscriptions_split_into_lines_across_reads() {
        let (ours, mut theirs) = UnixStream::pair().expect("socket pair");
        ours.set_read_timeout(Some(Duration::from_millis(1)))
            .expect("timeout");
        let mut lines = Lines::default();
        assert_eq!(
            lines.read(&ours).expect("nothing yet").lines,
            Vec::<Vec<u8>>::new()
        );
        theirs.write_all(b"one\ntwo\nthr").expect("write");
        assert_eq!(
            lines.read(&ours).expect("two lines").lines,
            [b"one".to_vec(), b"two".to_vec()]
        );
        theirs.write_all(b"ee\nlast").expect("write");
        assert_eq!(
            lines.read(&ours).expect("third line").lines,
            [b"three".to_vec()]
        );
        drop(theirs);
        let batch = lines.read(&ours).expect("the end");
        assert!(batch.closed);
        assert_eq!(batch.lines, [b"last".to_vec()]);
    }
}
