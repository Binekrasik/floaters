//! How long a KMS call took, and how much of that its thread spent waiting in the kernel.
//!
//! A page flip normally takes a few hundredths of a millisecond. When it changes what the planes
//! are used for, amdgpu first waits until the other outputs flipped, for up to one of their
//! refreshes. That says nothing about how long a frame takes to draw or how early its commit has to
//! be, so the schedules must not learn from it.
use rustix::time::{ClockId, clock_gettime};
use std::time::{Duration, Instant};

/// Time off the CPU from which a call counts as having waited. Being preempted briefly doesn't.
const STALL: Duration = Duration::from_millis(1);

pub(crate) struct KmsTimer {
    started: Instant,
    cpu: Duration,
}

impl KmsTimer {
    pub(crate) fn start() -> Self {
        Self {
            started: Instant::now(),
            cpu: thread_cpu_time(),
        }
    }

    pub(crate) fn stop(&self) -> KmsCall {
        KmsCall::new(
            self.started.elapsed(),
            thread_cpu_time().saturating_sub(self.cpu),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KmsCall {
    pub(crate) total: Duration,
    /// The part spent working, which a frame of this kind costs each time.
    pub(crate) cost: Duration,
}

impl KmsCall {
    fn new(total: Duration, busy: Duration) -> Self {
        let stalled = total.saturating_sub(busy) >= STALL;
        Self {
            total,
            cost: if stalled { busy } else { total },
        }
    }

    /// Whether the kernel made the call wait.
    pub(crate) fn stalled(self) -> bool {
        self.cost < self.total
    }
}

/// The CPU time the calling thread used.
fn thread_cpu_time() -> Duration {
    let time = clock_gettime(ClockId::ThreadCPUTime);
    Duration::new(
        u64::try_from(time.tv_sec).unwrap_or_default(),
        u32::try_from(time.tv_nsec).unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_for_another_output_is_no_cost() {
        let us = Duration::from_micros;
        let blocked = KmsCall::new(us(10_900), us(40));
        assert!(blocked.stalled());
        assert_eq!(blocked.cost, us(40));
        let ordinary = KmsCall::new(us(300), us(40));
        assert!(!ordinary.stalled());
        assert_eq!(ordinary.cost, us(300));
        let busy = KmsCall::new(us(5_000), us(4_500));
        assert!(!busy.stalled(), "a slow driver costs that each time");
        assert_eq!(busy.cost, us(5_000));
    }

    #[test]
    fn sleeping_in_a_call_counts_as_waiting() {
        let timer = KmsTimer::start();
        std::thread::sleep(Duration::from_millis(5));
        let call = timer.stop();
        assert!(call.stalled(), "{call:?}");
        assert!(call.total >= Duration::from_millis(5), "{call:?}");
    }
}
