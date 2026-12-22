//! Processes the compositor starts for the session: the shell, the warden and the lock screen.
use anyhow::{Context, Result};
use std::{
    ffi::OsStr,
    os::{fd::AsRawFd as _, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command},
};

/// The Floaters program `name`, installed beside the compositor.
///
/// # Errors
/// When the compositor's own path is unknown.
pub(super) fn sibling(name: &str) -> Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name(name))
}

/// Starts building `program` as part of this session.
///
/// The compositor may itself run inside another Floaters session, so the child never inherits
/// that one's sockets.
pub(super) fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command
        .env_remove("FLOATERS_SOCKET")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .env("XDG_SESSION_TYPE", "wayland")
        .env("XDG_CURRENT_DESKTOP", "Floaters");
    command
}

/// Explains a Floaters program that would not start.
pub(super) fn missing(program: &Path) -> String {
    format!(
        "start {}; build with cargo build --workspace --bins",
        program.display()
    )
}

/// Runs `command` with the usual limit on open files, which the compositor raises for itself.
///
/// # Errors
/// When the program can't start.
pub(super) fn spawn(command: &mut Command) -> std::io::Result<Child> {
    let child = command.spawn()?;
    crate::runtime::fd_limit::restore_for(child.id());
    Ok(child)
}

/// Runs `command` with a private Wayland connection in `WAYLAND_SOCKET`, and returns the
/// compositor's end of it.
///
/// # Errors
/// When the connection can't be made or the program can't start.
pub(super) fn spawn_connected(command: &mut Command) -> Result<(Child, UnixStream)> {
    let (ours, theirs) = UnixStream::pair().context("create a private Wayland connection")?;
    // The child inherits only descriptors without close-on-exec. The event loop thread is the
    // only one that spawns children, so no other child can inherit this one meanwhile.
    rustix::io::fcntl_setfd(&theirs, rustix::io::FdFlags::empty())?;
    let child = spawn(command.env("WAYLAND_SOCKET", theirs.as_raw_fd().to_string()))?;
    Ok((child, ours))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_join_this_session_and_not_an_outer_one() {
        let command = command("/bin/true");
        let value = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value)
        };
        assert_eq!(
            value("XDG_CURRENT_DESKTOP"),
            Some(Some("Floaters".as_ref()))
        );
        for inherited in ["FLOATERS_SOCKET", "WAYLAND_SOCKET", "DISPLAY"] {
            assert_eq!(value(inherited), Some(None), "{inherited}");
        }
    }

    #[test]
    fn a_connected_child_holds_the_other_end() -> Result<()> {
        use std::io::Read as _;
        let mut shell = command("/bin/sh");
        shell.args(["-c", "echo ready >&$WAYLAND_SOCKET"]);
        let (mut child, mut ours) = spawn_connected(&mut shell)?;
        let mut received = String::new();
        ours.read_to_string(&mut received)?;
        assert_eq!(received, "ready\n");
        assert!(child.wait()?.success());
        Ok(())
    }
}
