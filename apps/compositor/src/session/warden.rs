//! The floaters-warden child, which draws authentication and permission prompts.
//!
//! The warden is a separate process from the shell, so a shell crash doesn't drop a pending
//! authentication, and so the process that handles passwords stays small. It doesn't connect
//! through `WAYLAND_DISPLAY`: the compositor creates a socket pair, inserts one end as a client
//! whose role is [`Role::Prompter`](crate::state::Role) and passes the other as
//! `WAYLAND_SOCKET`. Only that client sees `floaters_prompt_manager_v1`, so only the compositor's
//! own child can enter secure mode. A warden that exits is restarted at most every
//! [`RESTART_INTERVAL`].
use crate::state::State;
use anyhow::{Context as _, Result};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use std::{
    os::{fd::AsRawFd as _, unix::net::UnixStream},
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
    time::{Duration, Instant},
};

/// Minimum time between warden starts, and how often the compositor checks on it.
const RESTART_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) struct Warden {
    executable: PathBuf,
    arguments: Vec<String>,
    child: Option<Child>,
    last_start: Option<Instant>,
    /// Whether the last start failed, so repeated failures log quietly.
    failing: bool,
}

impl Warden {
    /// A warden registering `sources` (see `floaters-warden --sources`), not started yet.
    pub(crate) fn new(sources: &str, test_prompt: bool) -> Result<Self> {
        let mut arguments = vec![String::from("--sources"), sources.to_owned()];
        if test_prompt {
            arguments.push(String::from("--test-prompt"));
        }
        Ok(Self {
            executable: std::env::current_exe()?.with_file_name("floaters-warden"),
            arguments,
            child: None,
            last_start: None,
            failing: false,
        })
    }

    /// Stops the warden, for example after it stopped answering pings. The next check starts a
    /// new one.
    pub(crate) fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn running(&mut self) -> bool {
        let Some(child) = &mut self.child else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                tracing::warn!(%status, "floaters-warden exited; restarting it");
                self.child = None;
                false
            }
            Err(error) => {
                tracing::warn!(?error, "query floaters-warden");
                true
            }
        }
    }
}

impl Drop for Warden {
    fn drop(&mut self) {
        self.stop();
    }
}

impl State {
    /// Starts the warden and checks on it every [`RESTART_INTERVAL`].
    pub(crate) fn start_warden(&mut self, warden: Warden) -> Result<()> {
        self.warden = Some(warden);
        self.ensure_warden();
        self.handle
            .insert_source(Timer::from_duration(RESTART_INTERVAL), |_, (), state| {
                state.ensure_warden();
                TimeoutAction::ToDuration(RESTART_INTERVAL)
            })
            .map_err(|error| anyhow::anyhow!("schedule warden checks: {}", error.error))?;
        Ok(())
    }

    /// Starts the warden unless it runs or started less than [`RESTART_INTERVAL`] ago.
    pub(crate) fn ensure_warden(&mut self) {
        let Some(warden) = &mut self.warden else {
            return;
        };
        if warden.running()
            || warden
                .last_start
                .is_some_and(|last| last.elapsed() < RESTART_INTERVAL)
        {
            return;
        }
        warden.last_start = Some(Instant::now());
        match spawn(warden, &mut self.display) {
            Ok(child) => {
                tracing::info!(pid = child.id(), "floaters-warden started");
                warden.child = Some(child);
                warden.failing = false;
            }
            Err(error) if warden.failing => tracing::debug!(?error, "start floaters-warden"),
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "start floaters-warden; prompts are unavailable until it runs"
                );
                warden.failing = true;
            }
        }
    }
}

fn spawn(
    warden: &Warden,
    display: &mut smithay::reexports::wayland_server::DisplayHandle,
) -> Result<Child> {
    let (ours, theirs) = UnixStream::pair().context("create the warden's socket pair")?;
    // The child inherits only descriptors without close-on-exec. The event loop thread is the
    // only one that spawns children, so no other child can inherit this one meanwhile.
    rustix::io::fcntl_setfd(&theirs, rustix::io::FdFlags::empty())?;
    let child = Command::new(&warden.executable)
        .args(&warden.arguments)
        .env("WAYLAND_SOCKET", theirs.as_raw_fd().to_string())
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env("XDG_SESSION_TYPE", "wayland")
        .env("XDG_CURRENT_DESKTOP", "Floaters")
        .spawn()
        .with_context(|| {
            format!(
                "start {}; build with cargo build --workspace --bins",
                warden.executable.display()
            )
        })?;
    drop(theirs);
    crate::runtime::fd_limit::restore_for(child.id());
    display
        .insert_client(ours, Arc::new(crate::state::ClientState::prompter()))
        .context("insert the warden's connection")?;
    Ok(child)
}
