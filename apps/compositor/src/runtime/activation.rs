//! Publishes the session's display variables to the D-Bus and systemd user activation environment.
//!
//! D-Bus activatable applications such as Nautilus run as systemd user services, which start from
//! the user manager's environment rather than from the shell that asked for them. Without
//! `WAYLAND_DISPLAY` there they fail with "Failed to open display".

use std::{
    ffi::OsStr,
    process::{Command, Stdio},
};

/// Variables published for a session on `socket`, with `x11` as the Xwayland display if one runs.
fn assignments(socket: &OsStr, x11: Option<&str>) -> Vec<String> {
    let mut variables = vec![
        format!("WAYLAND_DISPLAY={}", socket.to_string_lossy()),
        "XDG_CURRENT_DESKTOP=Floaters".to_owned(),
        "XDG_SESSION_TYPE=wayland".to_owned(),
    ];
    if let Some(display) = x11 {
        variables.push(format!("DISPLAY={display}"));
    }
    variables
}

/// Runs `dbus-update-activation-environment --systemd` in the background and logs its outcome.
pub(crate) fn publish(socket: &OsStr, x11: Option<&str>) {
    let mut command = Command::new("dbus-update-activation-environment");
    command
        .arg("--systemd")
        .args(assignments(socket, x11))
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, "publish the activation environment; D-Bus activated apps may not find the display");
            return;
        }
    };
    let spawned = std::thread::Builder::new()
        .name("activation-env".into())
        .spawn(move || match child.wait() {
            Ok(status) if status.success() => {
                tracing::debug!("published the activation environment");
            }
            Ok(status) => tracing::warn!(%status, "publish the activation environment"),
            Err(error) => tracing::warn!(%error, "wait for dbus-update-activation-environment"),
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "start the activation environment waiter");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_publishes_its_displays_and_desktop() {
        assert_eq!(
            assignments(OsStr::new("wayland-1"), Some(":0")),
            [
                "WAYLAND_DISPLAY=wayland-1",
                "XDG_CURRENT_DESKTOP=Floaters",
                "XDG_SESSION_TYPE=wayland",
                "DISPLAY=:0",
            ]
        );
        assert!(
            !assignments(OsStr::new("wayland-1"), None)
                .iter()
                .any(|variable| variable.starts_with("DISPLAY="))
        );
    }
}
