//! Shell requests have bounded replies and half-second I/O timeouts, confined to the shell process.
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

pub(crate) fn request(path: &Path, command: Command) -> Result<Response> {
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

pub(crate) fn snapshot(path: &Path) -> Result<Snapshot> {
    request(path, Command::Snapshot)?
        .snapshot
        .context("Floaters reply has no snapshot")
}
