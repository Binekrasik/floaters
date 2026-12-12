//! How the compositor ends: on SIGTERM or SIGINT, and through uwsm when uwsm runs it.
//!
//! Termination signals stop the event loop like Ctrl+Alt+Delete does, so the console, DRM state
//! and clients get the same orderly shutdown when systemd or a terminal ends the compositor. The
//! signal handler only writes to an eventfd that the event loop watches; handlers reset on exec,
//! so children start with the default signal actions.
//!
//! uwsm runs the compositor as the `wayland-wm@*.service` user unit and expects the session to
//! end with `uwsm stop`, which stops graphical-session units in order before the compositor.
//! Ctrl+Alt+Delete under uwsm runs it; the unit's stop then delivers SIGTERM here.
use crate::protocol::State;
use anyhow::{Context as _, Result};
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction, generic::Generic};
use std::{
    os::fd::{AsFd as _, OwnedFd},
    process::{Command, Stdio},
    sync::Arc,
};

/// Ends the event loop when the process receives SIGTERM or SIGINT.
///
/// # Errors
/// Fails when the eventfd, its event source or a signal handler can't be set up.
pub(crate) fn stop_on_termination(handle: &LoopHandle<'static, State>) -> Result<()> {
    use rustix::event::{EventfdFlags, eventfd};
    let fd: Arc<OwnedFd> = Arc::new(
        eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .context("create the termination eventfd")?,
    );
    for signal in [rustix::process::Signal::TERM, rustix::process::Signal::INT] {
        let fd = Arc::clone(&fd);
        #[expect(
            unsafe_code,
            reason = "signal handlers are registered through an unsafe API"
        )]
        let registered = {
            // SAFETY: the action only calls write(2) on an eventfd it owns, which is
            // async-signal-safe, and it neither allocates nor takes locks.
            unsafe {
                signal_hook_registry::register(signal.as_raw(), move || {
                    let _ = rustix::io::write(fd.as_fd(), &1u64.to_ne_bytes());
                })
            }
        };
        registered.context("install a termination signal handler")?;
    }
    let source = rustix::io::dup(fd.as_fd()).context("duplicate the termination eventfd")?;
    handle
        .insert_source(
            Generic::new(source, Interest::READ, Mode::Level),
            |_, source, state| {
                let mut counter = [0u8; 8];
                let _ = rustix::io::read(&*source, &mut counter);
                tracing::info!("termination signal received; exiting");
                state.running = false;
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| error.error)
        .context("watch the termination eventfd")?;
    Ok(())
}

/// The uwsm compositor unit this process runs in, read from its cgroup.
fn uwsm_unit() -> Option<String> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    uwsm_unit_in(&cgroup)
}

/// The `wayland-wm@*.service` unit named by the unified hierarchy's line of `cgroup`.
fn uwsm_unit_in(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let unit = path.rsplit('/').next()?;
    (unit.starts_with("wayland-wm@") && unit.ends_with(".service")).then(|| unit.to_owned())
}

impl State {
    /// Ends the session: through `uwsm stop` when uwsm runs the compositor, otherwise at once.
    pub(crate) fn exit_session(&mut self) {
        let Some(unit) = uwsm_unit() else {
            self.running = false;
            return;
        };
        let child = Command::new("uwsm")
            .arg("stop")
            .stdin(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(%error, unit, "run uwsm stop; exiting directly");
                self.running = false;
                return;
            }
        };
        tracing::info!(unit, "stopping the uwsm session");
        // uwsm stops this unit, whose SIGTERM ends the event loop. If it fails, the compositor
        // still exits, the same way.
        let spawned =
            std::thread::Builder::new()
                .name("uwsm-stop".into())
                .spawn(move || match child.wait() {
                    Ok(status) if status.success() => {}
                    result => {
                        tracing::warn!(?result, "uwsm stop failed; exiting directly");
                        let _ = rustix::process::kill_process(
                            rustix::process::getpid(),
                            rustix::process::Signal::TERM,
                        );
                    }
                });
        if let Err(error) = spawned {
            tracing::warn!(%error, "wait for uwsm stop; exiting directly");
            self.running = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_uwsm_compositor_units_count() {
        let uwsm = "0::/user.slice/user-1000.slice/user@1000.service/session.slice/wayland-wm@floaters.service\n";
        assert_eq!(
            uwsm_unit_in(uwsm).as_deref(),
            Some("wayland-wm@floaters.service")
        );
        assert_eq!(
            uwsm_unit_in("1:net_cls:/\n0::/user.slice/user-1000.slice/session-3.scope\n"),
            None
        );
        assert_eq!(
            uwsm_unit_in(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/wayland-wm-env@floaters.service\n"
            ),
            None
        );
        assert_eq!(uwsm_unit_in(""), None);
    }
}
