//! The lock screen the compositor starts for Super+L and logind's `Lock`.
//!
//! The program named by `lock.command` in the configuration connects over a private socket pair
//! passed as `WAYLAND_SOCKET`, with [`Role::Locker`](crate::state::Role). That connection is
//! what allows it, and no other client, to hold a lock the compositor started or one whose
//! client died (see [`crate::session::lock`]). The command must therefore be the lock client itself or
//! `exec` it.
//!
//! While the session is locked and nothing holds the lock, the lock screen is started again at
//! most every [`RESTART_INTERVAL`], and a process that doesn't take the lock within [`STARTUP`]
//! is replaced. None of that unlocks: without a working lock screen the session stays locked,
//! and the outputs explain how to unlock it through logind.
use crate::state::{ClientState, State};
use anyhow::{Context as _, Result};
use smithay::reexports::{
    calloop::{
        RegistrationToken,
        timer::{TimeoutAction, Timer},
    },
    wayland_server::DisplayHandle,
};
use std::{
    ffi::{OsStr, OsString},
    os::{
        fd::AsRawFd as _,
        unix::{net::UnixStream, process::CommandExt as _},
    },
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

/// Minimum time between starts of a lock screen that keeps failing.
const RESTART_INTERVAL: Duration = Duration::from_secs(2);
/// How long a started lock screen may take to lock before it is replaced.
const STARTUP: Duration = Duration::from_secs(10);
/// How long the session is locked without a lock screen before the outputs say so.
const NOTICE_DELAY: Duration = Duration::from_secs(3);
/// How often a lock screen that should hold the lock, or should exit, is checked.
const CHECK_INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct Locker {
    socket: OsString,
    environment: Vec<(&'static str, OsString)>,
    child: Option<Child>,
    /// Killed lock screens that haven't been reaped.
    dying: Vec<Child>,
    last_start: Option<Instant>,
    /// Whether the last start failed, so repeated failures log quietly.
    failing: bool,
    /// Since when the session is locked and nothing holds the lock.
    vacant_since: Option<Instant>,
    timer: Option<RegistrationToken>,
}

impl Locker {
    /// A lock screen for the compositor listening on `socket`, not started yet.
    pub(crate) fn new(socket: &OsStr, cursor: &crate::cursor::Settings) -> Self {
        Self {
            socket: socket.to_owned(),
            environment: cursor.environment().collect(),
            child: None,
            dying: Vec::new(),
            last_start: None,
            failing: false,
            vacant_since: None,
            timer: None,
        }
    }

    /// Notes that the session was unlocked, so the next lock starts a new lock screen at once.
    /// The old one exits by itself, which may take as long as its closing animation.
    pub(crate) fn unlocked(&mut self) {
        self.last_start = None;
        self.vacant_since = None;
        self.failing = false;
    }

    /// Reaps ended processes and returns whether the started lock screen runs.
    fn running(&mut self) -> bool {
        self.dying
            .retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_))));
        let Some(child) = &mut self.child else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                tracing::info!(%status, "the lock screen process exited");
                self.child = None;
                false
            }
            Err(error) => {
                tracing::warn!(?error, "query the lock screen process");
                false
            }
        }
    }

    /// Kills the lock screen and the helpers in its process group, without waiting for them.
    fn stop(&mut self) {
        if let Some(child) = self.child.take() {
            self.kill(child);
        }
    }

    fn kill(&mut self, mut child: Child) {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        if let Some(group) = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = child.kill();
        self.dying.push(child);
    }

    fn spawn(&mut self, command: &[String], display: &mut DisplayHandle) -> Result<Child> {
        let (program, arguments) = command.split_first().context("lock.command is empty")?;
        let (ours, theirs) = UnixStream::pair().context("create the lock screen's socket pair")?;
        // The child inherits only descriptors without close-on-exec. The event loop thread is the
        // only one that spawns children, so no other child can inherit this one meanwhile.
        rustix::io::fcntl_setfd(&theirs, rustix::io::FdFlags::empty())?;
        let child = Command::new(program)
            .args(arguments)
            .envs(self.environment.iter().cloned())
            .env("WAYLAND_SOCKET", theirs.as_raw_fd().to_string())
            .env("WAYLAND_DISPLAY", &self.socket)
            .env_remove("DISPLAY")
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CURRENT_DESKTOP", "Floaters")
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()
            .with_context(|| format!("start the lock screen {program:?}"))?;
        drop(theirs);
        crate::runtime::fd_limit::restore_for(child.id());
        if let Err(error) = display.insert_client(ours, Arc::new(ClientState::locker())) {
            self.kill(child);
            return Err(error).context("insert the lock screen's connection");
        }
        Ok(child)
    }
}

impl Drop for Locker {
    fn drop(&mut self) {
        self.stop();
    }
}

impl State {
    /// Keeps a lock screen starting for as long as the session is locked without one.
    pub(crate) fn ensure_locker(&mut self) {
        if !self.check_locker()
            || self
                .locker
                .as_ref()
                .is_none_or(|locker| locker.timer.is_some())
        {
            return;
        }
        let token = self
            .handle
            .insert_source(Timer::from_duration(CHECK_INTERVAL), |_, (), state| {
                if state.check_locker() {
                    return TimeoutAction::ToDuration(CHECK_INTERVAL);
                }
                if let Some(locker) = &mut state.locker {
                    locker.timer = None;
                }
                TimeoutAction::Drop
            })
            .map_err(|error| tracing::error!(error = %error.error, "schedule lock screen checks"))
            .ok();
        if let Some(locker) = &mut self.locker {
            locker.timer = token;
        }
    }

    /// Starts or replaces the lock screen when the lock has no holder. Returns whether to check
    /// again: while the lock is vacant, or a started process still has to be reaped.
    fn check_locker(&mut self) -> bool {
        let vacant = self.is_locked() && !self.session_lock.has_holder();
        let Some(locker) = &mut self.locker else {
            return false;
        };
        let running = locker.running();
        if !vacant {
            locker.vacant_since = None;
            // A held lock needs no checks: losing the holder calls `ensure_locker`.
            let dying = !locker.dying.is_empty();
            return dying || running && !self.is_locked();
        }
        let now = Instant::now();
        let since = *locker.vacant_since.get_or_insert(now);
        let patience = if running { STARTUP } else { RESTART_INTERVAL };
        if locker
            .last_start
            .is_none_or(|last| now.saturating_duration_since(last) >= patience)
        {
            locker.stop();
            locker.last_start = Some(now);
            let command = self
                .config
                .as_ref()
                .map_or_else(crate::config::schema::Lock::default, |config| {
                    config.active().lock.clone()
                })
                .command;
            match locker.spawn(&command, &mut self.display) {
                Ok(child) => {
                    tracing::info!(pid = child.id(), "lock screen started");
                    locker.child = Some(child);
                    locker.failing = false;
                }
                Err(error) if locker.failing => tracing::debug!(?error, "start the lock screen"),
                Err(error) => {
                    tracing::error!(
                        ?error,
                        "start the lock screen; the session stays locked until it runs or logind \
                         unlocks the session"
                    );
                    locker.failing = true;
                }
            }
            self.clients_readable = true;
        }
        if now.saturating_duration_since(since) >= NOTICE_DELAY {
            self.set_lock_notice(true);
        }
        true
    }
}
