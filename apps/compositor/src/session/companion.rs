//! The shell child that draws the taskbar, launcher and Alt+Tab overlay.
//!
//! The child starts with the compositor: the full shell with `--shell`, otherwise a switcher-only
//! shell that maps no taskbar and reserves no screen space. Starting it up front means its first
//! Alt+Tab finds the overlay already mapped and drawn. A switcher opened after the child has exited
//! replaces it with a switcher-only shell, rate limited because an Alt+Tab press must never wait on
//! the spawn. Dropping the companion stops and reaps the child.
use anyhow::{Context, Result};
use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
    process::{Child, Command},
    time::{Duration, Instant},
};

/// Minimum time between switcher-only shell starts.
const RESTART_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) struct Companion {
    launch: Launch,
    child: Option<Child>,
    last_start: Option<Instant>,
}

struct Launch {
    executable: PathBuf,
    socket: OsString,
    x11_display: Option<String>,
    environment: Vec<(&'static str, OsString)>,
}

impl Companion {
    /// Starts the full shell when `full_shell` is set, otherwise a switcher-only shell.
    ///
    /// # Errors
    /// Returns an error when the full shell was requested and could not start. A switcher-only
    /// shell that cannot start logs a warning and leaves the compositor running without chrome.
    pub(crate) fn start(
        full_shell: bool,
        socket: &OsStr,
        x11_display: Option<&str>,
        cursor: &crate::cursor::Settings,
    ) -> Result<Self> {
        let mut companion = Self {
            launch: Launch {
                executable: std::env::current_exe()?.with_file_name("floaters-shell"),
                socket: socket.to_owned(),
                x11_display: x11_display.map(str::to_owned),
                environment: cursor.environment().collect(),
            },
            child: None,
            last_start: None,
        };
        companion.start_initial(full_shell)?;
        Ok(companion)
    }

    fn start_initial(&mut self, full_shell: bool) -> Result<()> {
        if full_shell {
            self.spawn(&[])?;
        } else {
            self.ensure_switcher();
        }
        Ok(())
    }

    /// Starts a switcher-only shell if no child is running. A start failure is logged, because the
    /// compositor stays usable without its chrome.
    pub(crate) fn ensure_switcher(&mut self) {
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(None) => return,
                Ok(Some(status)) => {
                    tracing::warn!(%status, "shell child exited; restarting for the switcher");
                    self.child = None;
                }
                Err(error) => {
                    tracing::warn!(?error, "query shell child");
                    return;
                }
            }
        }
        if self
            .last_start
            .is_some_and(|last| last.elapsed() < RESTART_INTERVAL)
        {
            return;
        }
        if let Err(error) = self.spawn(&["--switcher-only"]) {
            tracing::warn!(?error, "start switcher-only shell");
        }
    }

    fn spawn(&mut self, arguments: &[&str]) -> Result<()> {
        self.last_start = Some(Instant::now());
        let launch = &self.launch;
        let mut command = Command::new(&launch.executable);
        command
            .args(arguments)
            .envs(launch.environment.iter().cloned())
            .env("WAYLAND_DISPLAY", &launch.socket)
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CURRENT_DESKTOP", "Floaters");
        if let Some(display) = &launch.x11_display {
            // Launched apps inherit this environment. XCURSOR_SIZE overrides the Xcursor.size
            // resource, which holds the size at the X11 scale.
            command.env("DISPLAY", display).env_remove("XCURSOR_SIZE");
        }
        let child = command.spawn().with_context(|| {
            format!(
                "start {}; build with cargo build --workspace --bins",
                launch.executable.display()
            )
        })?;
        crate::runtime::fd_limit::restore_for(child.id());
        tracing::info!(pid = child.id(), "shell process started");
        self.child = Some(child);
        Ok(())
    }
}

impl Drop for Companion {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => tracing::warn!(?error, "query shell child"),
        }
        if let Err(error) = child.kill() {
            tracing::warn!(?error, "stop shell child");
        }
        if let Err(error) = child.wait() {
            tracing::warn!(?error, "reap shell child");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn companion(executable: &str) -> Companion {
        Companion {
            launch: Launch {
                executable: executable.into(),
                socket: "wayland-floaters-test".into(),
                x11_display: None,
                environment: Vec::new(),
            },
            child: None,
            last_start: None,
        }
    }

    #[test]
    fn a_dead_shell_is_replaced_at_most_once_per_interval() {
        let mut companion = companion("/bin/true");
        companion.ensure_switcher();
        companion
            .child
            .as_mut()
            .expect("the first start succeeds")
            .wait()
            .expect("the short-lived child exits");
        companion.ensure_switcher();
        assert!(companion.child.is_none(), "restart must be rate limited");
        companion.last_start = Instant::now().checked_sub(RESTART_INTERVAL);
        companion.ensure_switcher();
        assert!(companion.child.is_some());
    }

    #[test]
    fn a_missing_shell_binary_does_not_fail_the_switcher() {
        let mut companion = companion("/nonexistent/floaters-shell");
        companion.ensure_switcher();
        assert!(companion.child.is_none());
    }

    #[test]
    fn without_full_shell_startup_runs_a_shell_and_keeps_going_on_failure() {
        let mut started = companion("/bin/true");
        started
            .start_initial(false)
            .expect("switcher-only startup never fails");
        assert!(
            started.child.is_some(),
            "the child starts at compositor startup"
        );
        let mut missing = companion("/nonexistent/floaters-shell");
        missing
            .start_initial(false)
            .expect("a missing shell leaves the compositor usable");
        assert!(missing.child.is_none());
    }

    #[test]
    fn a_full_shell_that_cannot_start_is_a_startup_error() {
        let mut missing = companion("/nonexistent/floaters-shell");
        assert!(missing.start_initial(true).is_err());
    }
}
