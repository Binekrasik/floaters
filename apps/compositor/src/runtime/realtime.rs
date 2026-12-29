//! Real-time scheduling of the event loop, and the guard that keeps it safe.
//!
//! A page flip that goes to KMS half a millisecond late shows a whole refresh later, and input
//! waits for the same thread. While applications keep every CPU busy, an ordinary thread wakes up
//! to a millisecond late whatever its nice level and time slice; a real-time one doesn't.
//!
//! The danger is a real-time thread that computes for long. `RealtimeKit` only serves processes
//! that limit such computing to 0.2 s ([`Resource::Rttime`]), and the kernel kills a process that
//! exceeds the limit. One system call can: amdgpu has spent longer than that in a modeset, which
//! ended whole GNOME sessions (<https://gitlab.freedesktop.org/drm/amd/-/issues/2861>). A handler
//! for the warning signal doesn't help, as signals wait until the call returns, when the limit is
//! already exceeded.
//!
//! The kernel doesn't count the time of an ordinary thread, though, and another thread can make
//! the event loop one even in the middle of a system call. That is what the guard thread does once
//! the event loop has computed for most of a [`Pace::check`], half the limit away from the kill.
//! It returns the event loop to real time when that has calmed down. It looks at the CPU time the
//! loop used, so many short turns without a pause count too, and it sleeps while the loop does.
//!
//! The kernel starts counting again whenever the thread sleeps, however short. A loop that keeps
//! a CPU busy but slept since the last look, as with the events of an 8000 Hz mouse on a slow CPU,
//! is in no danger and stays in real time: that is when it would wake up late otherwise.
use anyhow::{Context as _, Result};
use rustix::process::{Resource, Rlimit};
use smithay::reexports::calloop::{
    self, EventIterator, EventSource, LoopHandle, Poll, PostAction, Readiness, RegistrationToken,
    Token, TokenFactory,
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{JoinHandle, Thread},
    time::{Duration, Instant},
};

/// Real-time priority of the event loop; above ordinary threads, below audio.
const EVENT_LOOP_PRIORITY: u32 = 2;
/// Priority of the guard, which has to interrupt the event loop on a machine with one CPU.
const GUARD_PRIORITY: u32 = EVENT_LOOP_PRIORITY + 1;
/// How often the guard looks when no limit on real-time computing applies.
const UNLIMITED_CHECK: Duration = Duration::from_millis(50);
/// Shortest time between two requests for real time. `RealtimeKit` refuses a user more than 25
/// in 20 seconds.
const PROMOTION_INTERVAL: Duration = Duration::from_secs(10);
/// How long `RealtimeKit` may take to answer each call.
const RTKIT_TIMEOUT: Duration = Duration::from_secs(2);

/// What the guard does after a look at the event loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Keep,
    /// Return the event loop to ordinary scheduling.
    Demote,
    /// Ask for real time again.
    Promote,
}

/// Decides when the event loop may run in real time.
#[derive(Debug)]
struct Pace {
    /// Time between two looks.
    check: Duration,
    realtime: bool,
    promoted_at: Instant,
}

impl Pace {
    /// Starts with an event loop that just got real time and may compute for `limit` in one go.
    fn new(limit: Option<Duration>, now: Instant) -> Self {
        Self {
            check: limit.map_or(UNLIMITED_CHECK, |limit| limit / 4),
            realtime: true,
            promoted_at: now,
        }
    }

    /// Judges the CPU time `used` in the `elapsed` time since the previous look, and whether the
    /// event loop `slept` in it.
    ///
    /// Computing that starts right after a look goes unnoticed for less than two checks: it fills
    /// the second one. That leaves half the limit for the guard to act.
    fn judge(&mut self, now: Instant, elapsed: Duration, used: Duration, slept: bool) -> Action {
        if self.realtime {
            if slept || used < elapsed * 3 / 4 {
                return Action::Keep;
            }
            self.realtime = false;
            return Action::Demote;
        }
        let calm = used < elapsed / 2;
        if !calm || now.saturating_duration_since(self.promoted_at) < PROMOTION_INTERVAL {
            return Action::Keep;
        }
        self.realtime = true;
        self.promoted_at = now;
        Action::Promote
    }
}

/// What the event loop and the guard tell each other.
#[derive(Debug, Default)]
struct Signals {
    /// The guard sleeps until the event loop wakes.
    guard_sleeps: AtomicBool,
    /// Whether the event loop is currently scheduled in real time.
    realtime: AtomicBool,
    stop: AtomicBool,
}

impl Signals {
    /// Blocks the guard until [`Self::wake`], unless `still_asleep` finds the event loop at work.
    /// It checks after announcing the sleep, so an event loop that woke before it could see the
    /// announcement is noticed.
    fn sleep(&self, still_asleep: impl FnOnce() -> bool) {
        self.guard_sleeps.store(true, Ordering::SeqCst);
        if still_asleep() {
            while self.guard_sleeps.load(Ordering::SeqCst) && !self.stop.load(Ordering::SeqCst) {
                std::thread::park();
            }
        }
        self.guard_sleeps.store(false, Ordering::SeqCst);
    }

    fn wake(&self, guard: &Thread) {
        if self.guard_sleeps.load(Ordering::SeqCst)
            && self.guard_sleeps.swap(false, Ordering::SeqCst)
        {
            guard.unpark();
        }
    }
}

/// Wakes the guard when the event loop wakes, before it handles any event. Has no events.
struct WakeGuard {
    signals: Arc<Signals>,
    guard: Thread,
}

impl EventSource for WakeGuard {
    type Event = ();
    type Metadata = ();
    type Ret = ();
    type Error = io::Error;
    const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true;

    fn before_handle_events(&mut self, _: EventIterator<'_>) {
        self.signals.wake(&self.guard);
    }
    fn process_events<F>(&mut self, _: Readiness, _: Token, _: F) -> io::Result<PostAction>
    where
        F: FnMut((), &mut ()),
    {
        Ok(PostAction::Continue)
    }
    fn register(&mut self, _: &mut Poll, _: &mut TokenFactory) -> calloop::Result<()> {
        Ok(())
    }
    fn reregister(&mut self, _: &mut Poll, _: &mut TokenFactory) -> calloop::Result<()> {
        Ok(())
    }
    fn unregister(&mut self, _: &mut Poll) -> calloop::Result<()> {
        Ok(())
    }
}

/// The thread that is scheduled in real time.
#[derive(Clone, Copy, Debug)]
struct Subject {
    thread: libc::pid_t,
    /// The clock of the CPU time it used.
    cpu_clock: libc::clockid_t,
    /// Its nice level outside of real time.
    nice: i32,
}

impl Subject {
    /// The calling thread.
    fn current(nice: i32) -> io::Result<Self> {
        Ok(Self {
            thread: rustix::thread::gettid().as_raw_nonzero().get(),
            cpu_clock: cpu_clock_of_this_thread()?,
            nice,
        })
    }

    fn demote(&self) -> io::Result<()> {
        super::cpu_priority::schedule_ordinarily(self.thread, self.nice)
    }
}

/// Schedules the event loop in real time until dropped, from when `RealtimeKit` agrees.
pub(super) struct Realtime<Data: 'static> {
    subject: Subject,
    signals: Arc<Signals>,
    guard: Option<JoinHandle<()>>,
    wake: Option<(LoopHandle<'static, Data>, RegistrationToken)>,
}

impl<Data> Realtime<Data> {
    /// Asks for real-time scheduling of the calling thread, which runs the loop of `handle` and
    /// has the level `nice` otherwise.
    ///
    /// Returns at once: the guard thread does the asking, and the caller keeps its schedule until
    /// it is allowed another, or for good when it isn't.
    ///
    /// # Errors
    /// When the guard can't be started or told when the event loop wakes.
    pub(super) fn start(handle: &LoopHandle<'static, Data>, nice: i32) -> Result<Self> {
        let subject = Subject::current(nice).context("find the event loop's CPU clock")?;
        let signals = Arc::new(Signals::default());
        let guard = {
            let signals = Arc::clone(&signals);
            std::thread::Builder::new()
                .name("realtime guard".into())
                .spawn(move || match promote_both(&subject) {
                    Ok(limit) => {
                        signals.realtime.store(true, Ordering::Relaxed);
                        guard(&subject, &signals, limit);
                    }
                    Err(error) => {
                        tracing::info!(
                            error = format!("{error:#}"),
                            "event loop keeps its ordinary CPU schedule"
                        );
                    }
                })
                .context("start the real-time guard")?
        };
        // Dropping this from here on stops the guard.
        let mut realtime = Self {
            subject,
            signals: Arc::clone(&signals),
            guard: None,
            wake: None,
        };
        let wake = WakeGuard {
            signals,
            guard: guard.thread().clone(),
        };
        realtime.guard = Some(guard);
        let token = handle
            .insert_source(wake, |(), (), _| {})
            .map_err(|error| error.error)
            .context("watch the event loop wake")?;
        realtime.wake = Some((handle.clone(), token));
        Ok(realtime)
    }

    /// Whether the event loop is currently scheduled in real time.
    pub(super) fn is_realtime(&self) -> bool {
        self.signals.realtime.load(Ordering::Relaxed)
    }
}

impl<Data> Drop for Realtime<Data> {
    fn drop(&mut self) {
        if let Some((handle, token)) = self.wake.take() {
            handle.remove(token);
        }
        self.signals.stop.store(true, Ordering::SeqCst);
        if let Some(guard) = self.guard.take() {
            guard.thread().unpark();
            if guard.join().is_err() {
                tracing::error!("the real-time guard panicked");
            }
        }
        if let Err(error) = self.subject.demote() {
            tracing::warn!(?error, "leave real-time scheduling");
        }
    }
}

/// Schedules the calling guard and then `subject` in real time. Returns how long `subject` may
/// compute in one go, `None` when nothing limits it.
fn promote_both(subject: &Subject) -> Result<Option<Duration>> {
    let guard = rustix::thread::gettid().as_raw_nonzero().get();
    // With the permission, no limit is needed.
    let direct = schedule_in_realtime(guard, GUARD_PRIORITY)
        .and_then(|()| schedule_in_realtime(subject.thread, EVENT_LOOP_PRIORITY));
    let limit = if direct.is_ok() {
        None
    } else {
        let rtkit = RealtimeKit::connect()?;
        let limit = rtkit.limit_computing()?;
        // Without a guard that wakes in time, the event loop stays an ordinary thread.
        rtkit.promote(guard, GUARD_PRIORITY)?;
        rtkit.promote(subject.thread, EVENT_LOOP_PRIORITY)?;
        Some(limit)
    };
    tracing::info!(
        priority = EVENT_LOOP_PRIORITY,
        ?limit,
        "event loop scheduled in real time"
    );
    Ok(limit)
}

/// Watches `subject` until told to stop. Without its CPU clock there is no guard, and so no real
/// time either.
fn guard(subject: &Subject, signals: &Signals, limit: Option<Duration>) {
    let result = watch(subject, signals, Pace::new(limit, Instant::now()), limit);
    if let Err(error) = result {
        signals.realtime.store(false, Ordering::Relaxed);
        let demoted = subject.demote();
        tracing::error!(
            error = format!("{error:#}"),
            ?demoted,
            "event loop stays out of real-time scheduling"
        );
    }
}

fn watch(
    subject: &Subject,
    signals: &Signals,
    mut pace: Pace,
    limit: Option<Duration>,
) -> Result<()> {
    let used = || cpu_time(subject.cpu_clock).context("read the event loop's CPU clock");
    let mut looked_at = Instant::now();
    let mut used_before = used()?;
    let sleeps = || sleep_count(subject.thread).context("count the event loop's sleeps");
    let mut sleeps_before = sleeps()?;
    while !signals.stop.load(Ordering::SeqCst) {
        std::thread::park_timeout(pace.check);
        let used_now = used()?;
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(looked_at);
        if elapsed < pace.check / 2 {
            // Woken early, by a leftover wakeup or to stop.
            continue;
        }
        let sleeps_now = sleeps()?;
        let used_since = used_now.saturating_sub(used_before);
        match pace.judge(now, elapsed, used_since, sleeps_now != sleeps_before) {
            Action::Keep => {}
            Action::Demote => {
                signals.realtime.store(false, Ordering::Relaxed);
                subject
                    .demote()
                    .context("take the event loop out of real time")?;
                tracing::warn!(
                    "the event loop computed without a pause and left real-time scheduling"
                );
            }
            Action::Promote => {
                promote_again(subject, limit)?;
                signals.realtime.store(true, Ordering::Relaxed);
            }
        }
        if used_now == used_before {
            signals.sleep(|| used().is_ok_and(|used| used == used_now));
        }
        looked_at = Instant::now();
        used_before = used()?;
        sleeps_before = sleeps()?;
    }
    Ok(())
}

fn promote_again(subject: &Subject, limit: Option<Duration>) -> Result<()> {
    if limit.is_none() {
        schedule_in_realtime(subject.thread, EVENT_LOOP_PRIORITY)?;
    } else {
        RealtimeKit::connect()?.promote(subject.thread, EVENT_LOOP_PRIORITY)?;
    }
    tracing::info!("event loop scheduled in real time again");
    Ok(())
}

/// The system service that schedules threads of ordinary users in real time.
struct RealtimeKit(zbus::blocking::Proxy<'static>);

impl RealtimeKit {
    fn connect() -> Result<Self> {
        const NAME: &str = "org.freedesktop.RealtimeKit1";
        let connection = zbus::blocking::connection::Builder::system()?
            .method_timeout(RTKIT_TIMEOUT)
            .build()
            .context("connect to the system bus")?;
        let proxy =
            zbus::blocking::Proxy::new(&connection, NAME, "/org/freedesktop/RealtimeKit1", NAME)?;
        Ok(Self(proxy))
    }

    /// Limits how long real-time threads of this process may compute without sleeping to what the
    /// service demands, for good. Returns the limit.
    ///
    /// Programs started later inherit it, and no process can raise it again without privileges.
    fn limit_computing(&self) -> Result<Duration> {
        let highest: i64 = self
            .0
            .get_property("RTTimeUSecMax")
            .context("ask RealtimeKit for its limits")?;
        let highest = u64::try_from(highest).context("RealtimeKit allows no CPU time")?;
        let limit = rustix::process::getrlimit(Resource::Rttime)
            .maximum
            .map_or(highest, |maximum| maximum.min(highest));
        // The guard needs a few of the scheduler's ticks to notice anything.
        anyhow::ensure!(limit >= 20_000, "only {limit} µs of real time are allowed");
        rustix::process::setrlimit(
            Resource::Rttime,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )
        .context("limit real-time computing")?;
        Ok(Duration::from_micros(limit))
    }

    fn promote(&self, thread: libc::pid_t, priority: u32) -> Result<()> {
        self.0
            .call::<_, _, ()>("MakeThreadRealtime", &(u64::try_from(thread)?, priority))
            .context("RealtimeKit refused")
    }
}

#[expect(
    unsafe_code,
    reason = "neither the standard library nor rustix reaches another thread's CPU clock"
)]
fn cpu_clock_of_this_thread() -> io::Result<libc::clockid_t> {
    let mut clock = 0;
    // SAFETY: The function has no preconditions.
    let thread = unsafe { libc::pthread_self() };
    // SAFETY: The thread is the calling one, so it exists, and `clock` is a live clock ID.
    match unsafe { libc::pthread_getcpuclockid(thread, &raw mut clock) } {
        0 => Ok(clock),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

/// The CPU time a thread used, also while it runs. Fails once the thread ended.
#[expect(
    unsafe_code,
    reason = "rustix reads the clocks of processes and of this thread only"
)]
fn cpu_time(clock: libc::clockid_t) -> io::Result<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: The kernel checks the clock ID and writes one timespec to the live structure.
    if unsafe { libc::clock_gettime(clock, &raw mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let seconds = u64::try_from(time.tv_sec).map_err(io::Error::other)?;
    let nanos = u32::try_from(time.tv_nsec).map_err(io::Error::other)?;
    Ok(Duration::new(seconds, nanos))
}

/// How often a `thread` of this process went to sleep, which being preempted isn't.
///
/// # Errors
/// Once the thread ended, or without `/proc`.
fn sleep_count(thread: libc::pid_t) -> io::Result<u64> {
    let status = std::fs::read_to_string(format!("/proc/self/task/{thread}/status"))?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
        .and_then(|count| count.trim().parse().ok())
        .ok_or_else(|| io::Error::other("no count of context switches"))
}

/// Schedules `thread` with `SCHED_RR`, which its children don't inherit.
///
/// # Errors
/// Without `CAP_SYS_NICE` or a suitable `RLIMIT_RTPRIO`.
#[expect(
    unsafe_code,
    reason = "neither the standard library nor rustix schedules other threads"
)]
fn schedule_in_realtime(thread: libc::pid_t, priority: u32) -> io::Result<()> {
    let parameters = libc::sched_param {
        sched_priority: i32::try_from(priority).map_err(io::Error::other)?,
    };
    let policy = libc::SCHED_RR | libc::SCHED_RESET_ON_FORK;
    // SAFETY: The kernel checks the thread ID and only reads the live parameters.
    if unsafe { libc::sched_setscheduler(thread, policy, &raw const parameters) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests;
