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
    let mut last = Instant::now();
    let mut requested = false;
    loop {
        let mut fds = [rustix::event::PollFd::new(
            &input,
            rustix::event::PollFlags::IN,
        )];
        rustix::event::poll(
            &mut fds,
            Some(&rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 100_000_000,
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
            last = Instant::now();
            requested = false;
        }
        if last.elapsed() >= Duration::from_secs(2) && !requested {
            output.write_all(&[1])?;
            output.flush()?;
            requested = true;
        }
        if last.elapsed() >= Duration::from_secs(5) {
            rustix::process::kill_process(parent, rustix::process::Signal::KILL)?;
            return Ok(());
        }
        if rustix::process::getppid() != Some(parent) {
            return Ok(());
        }
    }
}
