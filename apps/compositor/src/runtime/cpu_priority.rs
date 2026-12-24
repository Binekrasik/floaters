//! CPU scheduling of the event loop, which must wake on time while applications keep every CPU
//! busy.
use std::{io, time::Duration};

/// Nice levels to ask for, best first; a refused one falls back to the next.
const NICE: [i32; 2] = [-18, -10];
/// CPU time slice to ask for. The kernel first runs the waking thread whose slice ends
/// soonest, so a short one puts the event loop ahead of threads with the default slice of
/// about 3 ms in every cgroup, while the nice level only counts within its own. With every CPU
/// busy, 15% of the wakeups at nice -10 and the default slice came over 1.4 ms late, enough to
/// miss a refresh; with this slice none did.
const SLICE: Duration = Duration::from_micros(100);

/// Restores the calling thread's nice level when its event loop exits.
pub(crate) struct CpuPriority {
    previous: i32,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Raises the calling thread above ordinary ones. Threads and processes it starts from then on
/// begin with the ordinary schedule.
pub(crate) fn prioritize_event_loop() -> Option<CpuPriority> {
    let previous = match rustix::process::getpriority_process(None) {
        Ok(previous) => previous,
        Err(error) => {
            tracing::warn!(?error, "read compositor CPU priority");
            return None;
        }
    };
    let mut refused = None;
    for nice in NICE.map(|nice| nice.min(previous)) {
        match set_schedule(nice, SLICE) {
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
    let slice = set_schedule(previous, SLICE).is_ok();
    tracing::warn!(
        error = ?refused,
        nice = previous,
        slice,
        "compositor CPU priority unchanged; raising it requires RLIMIT_NICE or CAP_SYS_NICE"
    );
    None
}

/// Gives the calling thread a nice level and a time slice that its children don't inherit.
/// Kernels before 6.12 ignore the slice.
#[expect(
    unsafe_code,
    reason = "neither the standard library nor rustix wraps sched_setattr"
)]
fn set_schedule(nice: i32, slice: Duration) -> io::Result<()> {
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
    // SAFETY: Thread 0 is the caller. The kernel reads `size` bytes of the live structure and
    // keeps no pointer to it.
    let result = unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &raw const attributes, 0u32) };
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
    fn threads_started_later_keep_the_ordinary_schedule() {
        // In a thread of its own, whose schedule ends with it.
        std::thread::spawn(|| {
            let nice = || rustix::process::getpriority_process(None).unwrap();
            let ordinary = nice();
            set_schedule(ordinary, SLICE).expect("an unchanged nice level needs no permission");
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
