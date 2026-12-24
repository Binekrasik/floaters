//! CPU scheduling of the event loop and Xwayland, which must wake on time while applications keep
//! every CPU busy.
//!
//! Real-time scheduling is only on request ([`request_realtime`]). rtkit grants it to processes
//! with a limit on how long a real-time thread may compute without sleeping, 0.2 s by default, and
//! the kernel kills a process that exceeds it. The event loop also does modesets, whose CPU time is
//! up to the driver: amdgpu has gone past the limit in them, which ended whole GNOME sessions
//! (<https://gitlab.freedesktop.org/drm/amd/-/issues/2861>). A signal at half the limit takes the
//! thread out of real-time scheduling, but it can't arrive while the kernel is still computing.
use anyhow::{Context as _, Result};
use rustix::process::{Pid, Resource, Rlimit};
use std::{
    io,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    time::Duration,
};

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
/// Real-time priority to ask for; above ordinary threads, below audio.
const REALTIME_PRIORITY: i32 = 2;
/// How long rtkit may take to answer each call.
const RTKIT_TIMEOUT: Duration = Duration::from_secs(2);

/// The real-time event-loop thread, 0 when there is none, and the nice level it goes back to.
/// Atomics, as a signal handler reads them.
static REALTIME_THREAD: AtomicI32 = AtomicI32::new(0);
static ORDINARY_NICE: AtomicI32 = AtomicI32::new(0);
static STALLED: AtomicBool = AtomicBool::new(false);

/// Keeps the event loop's CPU scheduling until it exits. Real-time scheduling ends first.
pub(crate) struct EventLoopSchedule {
    _realtime: Option<Realtime>,
    _priority: Option<CpuPriority>,
}

/// Raises the calling thread above ordinary ones and, if `realtime`, asks for real-time
/// scheduling as well; the module documentation has the risk of that.
pub(crate) fn schedule_event_loop(realtime: bool) -> EventLoopSchedule {
    let priority = prioritize_event_loop();
    EventLoopSchedule {
        _realtime: realtime.then(request_realtime),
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

/// Returns the event loop to ordinary scheduling when dropped.
struct Realtime {
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Asks rtkit to schedule the calling thread in real time.
///
/// Returns at once: a helper thread talks to rtkit, and the caller keeps its schedule until
/// rtkit agrees, or for good when it doesn't.
fn request_realtime() -> Realtime {
    let thread = rustix::thread::gettid().as_raw_nonzero().get();
    ORDINARY_NICE.store(
        rustix::process::getpriority_process(None).unwrap_or(0),
        Ordering::Relaxed,
    );
    REALTIME_THREAD.store(thread, Ordering::Release);
    let spawned =
        std::thread::Builder::new()
            .name("rtkit".into())
            .spawn(move || match make_realtime(thread) {
                Ok(priority) => tracing::info!(priority, "event loop scheduled in real time"),
                Err(error) => {
                    tracing::warn!(%error, "event loop keeps its ordinary CPU schedule");
                }
            });
    if let Err(error) = spawned {
        tracing::warn!(?error, "ask for real-time scheduling");
    }
    Realtime {
        _thread: std::marker::PhantomData,
    }
}

impl Drop for Realtime {
    fn drop(&mut self) {
        REALTIME_THREAD.store(0, Ordering::Release);
        if STALLED.load(Ordering::Relaxed) {
            tracing::warn!("the event loop stalled and lost its real-time schedule");
        }
        if let Err(error) = set_schedule(0, ORDINARY_NICE.load(Ordering::Relaxed), SLICE) {
            tracing::warn!(?error, "leave real-time scheduling");
        }
    }
}

/// Has rtkit give `thread` of this process a real-time priority, which it returns.
fn make_realtime(thread: i32) -> Result<u32> {
    const NAME: &str = "org.freedesktop.RealtimeKit1";
    let connection = zbus::blocking::connection::Builder::system()?
        .method_timeout(RTKIT_TIMEOUT)
        .build()
        .context("connect to the system bus")?;
    let rtkit =
        zbus::blocking::Proxy::new(&connection, NAME, "/org/freedesktop/RealtimeKit1", NAME)?;
    let limit: i64 = rtkit
        .get_property("RTTimeUSecMax")
        .context("ask rtkit for its limits")?;
    let highest: i32 = rtkit.get_property("MaxRealtimePriority")?;
    let limit = u64::try_from(limit)
        .ok()
        .filter(|limit| *limit > 1)
        .context("rtkit allows no CPU time")?;
    let priority = u32::try_from(REALTIME_PRIORITY.min(highest))
        .ok()
        .filter(|priority| *priority > 0)
        .context("rtkit allows no real-time priority")?;
    leave_realtime_on_stall().context("handle the CPU time signal")?;
    let hard = rustix::process::getrlimit(Resource::Rttime)
        .maximum
        .map_or(limit, |maximum| maximum.min(limit));
    rustix::process::setrlimit(
        Resource::Rttime,
        Rlimit {
            current: Some(hard / 2),
            maximum: Some(hard),
        },
    )
    .context("limit real-time CPU use")?;
    rtkit
        .call::<_, _, ()>("MakeThreadRealtime", &(u64::try_from(thread)?, priority))
        .context("rtkit refused")?;
    Ok(priority)
}

/// Has the signal that warns of the CPU time limit return the event loop to ordinary scheduling.
#[expect(
    unsafe_code,
    reason = "neither the standard library nor rustix installs signal handlers"
)]
fn leave_realtime_on_stall() -> io::Result<()> {
    extern "C" fn handler(_: libc::c_int) {
        let thread = REALTIME_THREAD.load(Ordering::Acquire);
        if thread == 0 {
            return;
        }
        // SAFETY: The function has no preconditions.
        let errno = unsafe { libc::__errno_location() };
        // SAFETY: errno belongs to this thread and is valid for as long as the thread runs.
        let interrupted = unsafe { errno.read() };
        STALLED.store(true, Ordering::Relaxed);
        // A failure leaves the thread as it was, and there is nobody to tell.
        let _ = set_schedule(thread, ORDINARY_NICE.load(Ordering::Relaxed), SLICE);
        // SAFETY: As above. The interrupted code may be about to read its own error.
        unsafe { errno.write(interrupted) };
    }
    // SAFETY: Zeroes are a valid `sigaction`: an empty mask, no flags and the default action.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handler as extern "C" fn(libc::c_int) as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: The structure is live and initialized, and the handler only uses atomics, errno and
    // system calls, which are safe in a signal handler.
    let result = unsafe { libc::sigaction(libc::SIGXCPU, &raw const action, std::ptr::null_mut()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Gives `thread`, 0 for the caller, a nice level and a time slice that its children don't
/// inherit. Kernels before 6.12 ignore the slice. Safe in a signal handler.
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

    /// In a process of its own, as it lowers a limit and installs a signal handler for good.
    #[test]
    #[ignore = "requires rtkit on the system bus; run alone"]
    fn a_stall_ends_real_time_scheduling_instead_of_the_process() {
        let policy = || {
            std::fs::read_to_string("/proc/thread-self/stat")
                .unwrap()
                .rsplit(' ')
                .nth(11)
                .unwrap()
                .to_owned()
        };
        std::thread::spawn(move || {
            let ordinary = policy();
            let realtime = request_realtime();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while policy() == ordinary {
                assert!(std::time::Instant::now() < deadline, "rtkit must agree");
                std::thread::sleep(Duration::from_millis(5));
            }
            let started = std::time::Instant::now();
            while started.elapsed() < Duration::from_millis(500) {
                std::hint::spin_loop();
            }
            assert_eq!(
                policy(),
                ordinary,
                "the stall must end real-time scheduling"
            );
            assert!(STALLED.load(Ordering::Relaxed));
            drop(realtime);
        })
        .join()
        .unwrap();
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
