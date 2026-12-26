//! A separate process bounds event-loop stalls, including shutdown with a blocked storage syscall.
//! It owns no GPU resources and never issues DRM operations or restarts a managed session.
use std::{
    io::{Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Child, Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

struct Channel {
    socket: UnixStream,
    last: Instant,
}
static CHANNEL: OnceLock<Mutex<Channel>> = OnceLock::new();
pub(crate) struct Supervisor {
    child: Child,
}
impl Supervisor {
    pub(crate) fn start() -> std::io::Result<Self> {
        let (parent, child_socket) = UnixStream::pair()?;
        parent.set_nonblocking(true)?;
        let input = OwnedFd::from(child_socket.try_clone()?);
        let output = OwnedFd::from(child_socket);
        let child = Command::new(std::env::current_exe()?)
            .arg("--internal-config-supervisor")
            .arg(std::process::id().to_string())
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(output))
            .spawn()?;
        CHANNEL
            .set(Mutex::new(Channel {
                socket: parent,
                last: Instant::now(),
            }))
            .map_err(|_| std::io::Error::other("configuration supervisor already initialized"))?;
        Ok(Self { child })
    }
}
impl Drop for Supervisor {
    fn drop(&mut self) {
        if let Ok(Some(status)) = self.child.try_wait() {
            tracing::debug!(?status, "configuration supervisor exited");
        } else {
            if let Err(error) = self.child.kill() {
                tracing::warn!(?error, "stop configuration supervisor");
            }
            if let Err(error) = self.child.wait() {
                tracing::warn!(?error, "reap configuration supervisor");
            }
        }
    }
}
/// Called at a dispatch boundary; true asks for unconfirmed settings to be rolled back after a
/// stall.
pub(crate) fn progress() -> bool {
    let Some(channel) = CHANNEL.get() else {
        return false;
    };
    let Ok(mut channel) = channel.try_lock() else {
        return false;
    };
    if channel.last.elapsed() >= Duration::from_millis(100) {
        match channel.socket.write(&[1]) {
            Ok(1) => channel.last = Instant::now(),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => tracing::error!(?error, "configuration supervisor heartbeat failed"),
        }
    }
    let mut buffer = [0u8; 16];
    match channel.socket.read(&mut buffer) {
        Ok(count) => count > 0,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(error) => {
            tracing::error!(?error, "configuration supervisor channel failed");
            false
        }
    }
}

pub(crate) fn child(parent: u32) -> std::io::Result<()> {
    let Some(parent) = rustix::process::Pid::from_raw(
        i32::try_from(parent).map_err(|_| std::io::Error::other("invalid parent pid"))?,
    ) else {
        return Err(std::io::Error::other("invalid parent pid"));
    };
    if rustix::process::getppid() != Some(parent) {
        return Err(std::io::Error::other("supervisor parent does not match"));
    }
    let mut input = std::io::stdin();
    let mut output = std::io::stdout();
    let mut watch = Watch::new(Instant::now());
    loop {
        let mut fds = [rustix::event::PollFd::new(
            &input,
            rustix::event::PollFlags::IN,
        )];
        rustix::event::poll(
            &mut fds,
            Some(&rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: i64::try_from(CHECK_INTERVAL.as_nanos()).unwrap_or(i64::MAX),
            }),
        )?;
        if fds[0]
            .revents()
            .intersects(rustix::event::PollFlags::IN | rustix::event::PollFlags::HUP)
        {
            let mut bytes = [0u8; 4096];
            if input.read(&mut bytes)? == 0 {
                return Ok(());
            }
            watch.heard(Instant::now());
        }
        match watch.check(Instant::now()) {
            Verdict::Wait => {}
            Verdict::RequestRecovery => {
                output.write_all(&[1])?;
                output.flush()?;
            }
            Verdict::Terminate => {
                rustix::process::kill_process(parent, rustix::process::Signal::KILL)?;
                return Ok(());
            }
        }
        if rustix::process::getppid() != Some(parent) {
            return Ok(());
        }
    }
}

/// How long the supervisor sleeps between checks.
const CHECK_INTERVAL: Duration = Duration::from_millis(100);
/// Silence after which unconfirmed settings are rolled back.
const RECOVERY_AFTER: Duration = Duration::from_secs(2);
/// Silence after which the compositor is terminated.
const TERMINATE_AFTER: Duration = Duration::from_secs(5);
/// A gap between two checks this long means the supervisor itself was stopped, and so most
/// likely the compositor with it: systemd freezes the whole session before suspend, and the
/// monotonic clock keeps running for a while around it.
const STOPPED_AFTER: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Wait,
    RequestRecovery,
    Terminate,
}

/// Measures the compositor's silence, counting only time the supervisor itself was running.
struct Watch {
    /// When the compositor was last heard from, or when the supervisor last resumed.
    heard: Instant,
    /// When the supervisor last checked.
    checked: Instant,
    requested: bool,
}

impl Watch {
    fn new(now: Instant) -> Self {
        Self {
            heard: now,
            checked: now,
            requested: false,
        }
    }

    fn heard(&mut self, now: Instant) {
        self.heard = now;
        self.requested = false;
    }

    fn check(&mut self, now: Instant) -> Verdict {
        if now.saturating_duration_since(self.checked) >= STOPPED_AFTER {
            // The compositor may not have had a chance to run since it was resumed.
            self.heard(now);
        }
        self.checked = now;
        let silence = now.saturating_duration_since(self.heard);
        if silence >= TERMINATE_AFTER {
            Verdict::Terminate
        } else if silence >= RECOVERY_AFTER && !self.requested {
            self.requested = true;
            Verdict::RequestRecovery
        } else {
            Verdict::Wait
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks every interval from `start` for `length`, and returns the first verdict that
    /// isn't `Wait`, with when it came.
    fn run(watch: &mut Watch, start: Instant, length: Duration) -> Option<(Duration, Verdict)> {
        let mut elapsed = Duration::ZERO;
        while elapsed <= length {
            elapsed += CHECK_INTERVAL;
            match watch.check(start + elapsed) {
                Verdict::Wait => {}
                verdict => return Some((elapsed, verdict)),
            }
        }
        None
    }

    #[test]
    fn a_silent_compositor_is_recovered_then_terminated() {
        let start = Instant::now();
        let mut watch = Watch::new(start);
        assert_eq!(
            run(&mut watch, start, TERMINATE_AFTER),
            Some((RECOVERY_AFTER, Verdict::RequestRecovery))
        );
        assert_eq!(
            run(&mut watch, start + RECOVERY_AFTER, TERMINATE_AFTER),
            Some((Duration::from_secs(3), Verdict::Terminate))
        );
    }

    #[test]
    fn a_heartbeat_restarts_the_count() {
        let start = Instant::now();
        let mut watch = Watch::new(start);
        assert_eq!(run(&mut watch, start, Duration::from_millis(1500)), None);
        let resumed = start + Duration::from_millis(1600);
        watch.heard(resumed);
        assert_eq!(run(&mut watch, resumed, Duration::from_millis(1800)), None);
    }

    #[test]
    fn being_stopped_with_the_compositor_is_not_silence() {
        let start = Instant::now();
        let mut watch = Watch::new(start);
        assert_eq!(run(&mut watch, start, Duration::from_millis(500)), None);
        // Frozen for 14 seconds of monotonic time, as during the suspend that found this.
        let thawed = start + Duration::from_secs(14);
        assert_eq!(watch.check(thawed), Verdict::Wait);
        assert_eq!(
            run(&mut watch, thawed, TERMINATE_AFTER),
            Some((RECOVERY_AFTER, Verdict::RequestRecovery))
        );
    }
}
