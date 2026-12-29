//! CPU scheduling of the event loop and Xwayland, which must wake on time while applications keep
//! every CPU busy.
use super::realtime::Realtime;
use rustix::process::Pid;
use smithay::reexports::calloop::LoopHandle;
use std::{io, time::Duration};

/// Nice levels to ask for, best first; a refused one falls back to the next.
const NICE: [i32; 2] = [-18, -10];
/// CPU time slice to ask for. The kernel first runs the waking thread whose slice ends
/// soonest, so a short one puts the event loop ahead of threads with the default slice of
/// about 3 ms in every cgroup, while the nice level only counts within its own. With every CPU
/// busy, 15% of the wakeups at nice -10 and the default slice came over 1.4 ms late, enough to
/// miss a refresh; with this slice none did.
const SLICE: Duration = Duration::from_micros(100);
/// CPU time slice of Xwayland, which stands between the event loop and every X11 client.
const XWAYLAND_SLICE: Duration = Duration::from_micros(150);

/// Keeps the event loop's CPU scheduling until it exits. Real-time scheduling ends first.
pub(crate) struct EventLoopSchedule<Data: 'static> {
    realtime: Option<Realtime<Data>>,
    _priority: Option<CpuPriority>,
}

impl<Data: 'static> EventLoopSchedule<Data> {
    /// Whether the event loop is currently running under real-time scheduling.
    pub(crate) fn is_realtime(&self) -> bool {
        self.realtime.as_ref().is_some_and(Realtime::is_realtime)
    }
}

/// Raises the calling thread, which runs the loop of `handle`, above ordinary ones. With
/// `realtime` it also asks for real-time scheduling, which it gets a moment later if at all.
pub(crate) fn schedule_event_loop<Data>(
    handle: &LoopHandle<'static, Data>,
    realtime: bool,
) -> EventLoopSchedule<Data> {
    let priority = prioritize_event_loop();
    let nice = rustix::process::getpriority_process(None).unwrap_or(0);
    let realtime = realtime
        .then(|| Realtime::start(handle, nice))
        .and_then(|started| {
            started
                .inspect_err(|error| tracing::warn!(?error, "ask for real-time scheduling"))
                .ok()
        });
    EventLoopSchedule {
        realtime,
        _priority: priority,
    }
}

/// Restores the calling thread's nice level when its event loop exits.
struct CpuPriority {
    previous: i32,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Raises the calling thread above ordinary ones. Threads and processes it starts from then on
/// begin with the ordinary schedule.
fn prioritize_event_loop() -> Option<CpuPriority> {
    let previous = match rustix::process::getpriority_process(None) {
        Ok(previous) => previous,
        Err(error) => {
            tracing::warn!(?error, "read compositor CPU priority");
            return None;
        }
    };
    let mut refused = None;
    for nice in NICE.map(|nice| nice.min(previous)) {
        match set_schedule(0, nice, SLICE) {
            Ok(()) => {
                tracing::info!(nice, slice = ?SLICE, "compositor event-loop CPU scheduling");
                return Some(CpuPriority {
                    previous,
                    _thread: std::marker::PhantomData,
                });
            }
            Err(error) => refused = Some(error),
        }
    }
    // The slice alone needs no permission.
    let slice = set_schedule(0, previous, SLICE).is_ok();
    tracing::warn!(
        error = ?refused,
        nice = previous,
        slice,
        "compositor CPU priority unchanged; raising it requires RLIMIT_NICE or CAP_SYS_NICE"
    );
    None
}

/// Gives Xwayland's main thread a short time slice, so that it passes input on soon after the
/// event loop sent it. Takes no permission, and changes nothing before Linux 6.12.
pub(crate) fn shorten_xwayland_slice(process: u32) {
    let result = i32::try_from(process)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
        .and_then(|process| {
            let nice = rustix::process::getpriority_process(Some(process))?;
            set_schedule(process.as_raw_nonzero().get(), nice, XWAYLAND_SLICE)
        });
    match result {
        Ok(()) => tracing::debug!(process, slice = ?XWAYLAND_SLICE, "Xwayland CPU scheduling"),
        Err(error) => tracing::debug!(?error, process, "Xwayland keeps its CPU time slice"),
    }
}

/// Schedules `thread`, also a real-time one, as an ordinary thread with the event loop's time slice.
pub(super) fn schedule_ordinarily(thread: libc::pid_t, nice: i32) -> io::Result<()> {
    set_schedule(thread, nice, SLICE)
}

/// Gives `thread`, 0 for the caller, a nice level and a time slice that its children don't
/// inherit. Kernels before 6.12 ignore the slice.
#[expect(
    unsafe_code,
    reason = "neither the standard library nor rustix wraps sched_setattr"
)]
fn set_schedule(thread: libc::pid_t, nice: i32, slice: Duration) -> io::Result<()> {
    let attributes = libc::sched_attr {
        size: u32::try_from(size_of::<libc::sched_attr>()).expect("a small structure"),
        sched_policy: libc::SCHED_OTHER.unsigned_abs(),
        sched_flags: u64::from(libc::SCHED_FLAG_RESET_ON_FORK.unsigned_abs()),
        sched_nice: nice,
        sched_priority: 0,
        sched_runtime: u64::try_from(slice.as_nanos()).unwrap_or(u64::MAX),
        sched_deadline: 0,
        sched_period: 0,
    };
    // SAFETY: The kernel checks the thread ID, reads `size` bytes of the live structure and keeps
    // no pointer to it.
    let result =
        unsafe { libc::syscall(libc::SYS_sched_setattr, thread, &raw const attributes, 0u32) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Drop for CpuPriority {
    fn drop(&mut self) {
        if let Err(error) = rustix::process::setpriority_process(None, self.previous) {
            tracing::warn!(?error, "restore compositor CPU priority");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_process_takes_a_shorter_slice_and_keeps_its_nice_level() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let process = Pid::from_child(&child);
        let nice = rustix::process::getpriority_process(Some(process)).unwrap();
        let result = set_schedule(process.as_raw_nonzero().get(), nice, XWAYLAND_SLICE);
        let after = rustix::process::getpriority_process(Some(process)).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        result.expect("an unchanged nice level needs no permission");
        assert_eq!(after, nice);
    }

    #[test]
    fn threads_started_later_keep_the_ordinary_schedule() {
        // In a thread of its own, whose schedule ends with it.
        std::thread::spawn(|| {
            let nice = || rustix::process::getpriority_process(None).unwrap();
            let ordinary = nice();
            set_schedule(0, ordinary, SLICE).expect("an unchanged nice level needs no permission");
            assert_eq!(nice(), ordinary);
            let Some(priority) = prioritize_event_loop() else {
                eprintln!("RLIMIT_NICE allows no higher priority; checked the slice only");
                return;
            };
            assert!(nice() <= -10);
            assert_eq!(std::thread::spawn(nice).join().unwrap(), 0);
            drop(priority);
            assert_eq!(nice(), ordinary);
        })
        .join()
        .unwrap();
    }
}
