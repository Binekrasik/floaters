use super::*;
use smithay::reexports::calloop::EventLoop;

const LIMIT: Duration = Duration::from_millis(200);

/// Looks at an event loop every check, which computes from `start` on, and returns how long it had
/// computed when the guard acted.
fn computed_before_demotion(start: Duration) -> Duration {
    let origin = Instant::now();
    let mut pace = Pace::new(Some(LIMIT), origin);
    let check = pace.check;
    let computed = |at: Duration| at.saturating_sub(start);
    for look in 1..100 {
        let at = check * look;
        let used = computed(at).saturating_sub(computed(at.saturating_sub(check)));
        if pace.judge(origin + at, check, used, false) == Action::Demote {
            return computed(at);
        }
    }
    panic!("the guard never acted");
}

#[test]
fn computing_ends_real_time_with_half_the_limit_left_whenever_it_starts() {
    for start in 0..100 {
        let computed = computed_before_demotion(Duration::from_millis(start));
        assert!(computed <= LIMIT / 2, "{computed:?} from {start} ms");
    }
}

#[test]
fn a_busy_event_loop_that_pauses_keeps_real_time() {
    let start = Instant::now();
    let mut pace = Pace::new(Some(LIMIT), start);
    for look in 1..1000 {
        let action = pace.judge(
            start + pace.check * look,
            pace.check,
            pace.check * 7 / 10,
            false,
        );
        assert_eq!(action, Action::Keep);
    }
}

/// The events of an 8000 Hz mouse, which the kernel doesn't count together.
#[test]
fn an_event_loop_that_sleeps_between_many_short_turns_keeps_real_time() {
    let start = Instant::now();
    let mut pace = Pace::new(Some(LIMIT), start);
    for look in 1..1000 {
        let action = pace.judge(
            start + pace.check * look,
            pace.check,
            pace.check * 19 / 20,
            true,
        );
        assert_eq!(action, Action::Keep);
    }
}

#[test]
fn another_thread_sees_sleeping_and_not_computing_in_the_count_of_sleeps() {
    let thread = rustix::thread::gettid().as_raw_nonzero().get();
    let sleeps = || {
        std::thread::spawn(move || sleep_count(thread).unwrap())
            .join()
            .unwrap()
    };
    // Joining is a sleep too, so more of them have to show.
    let before = sleeps();
    for _ in 0..50 {
        std::thread::sleep(Duration::from_micros(100));
    }
    let slept = sleeps();
    assert!(slept >= before + 50, "{before} then {slept}");
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(50) {
        std::hint::spin_loop();
    }
    let computed = sleeps();
    assert!(computed < slept + 10, "{slept} then {computed}");
}

#[test]
fn real_time_returns_once_the_event_loop_is_calm_and_not_too_often() {
    let start = Instant::now();
    let mut pace = Pace::new(None, start);
    let check = pace.check;
    let at = |seconds| start + Duration::from_secs(seconds);
    assert_eq!(pace.judge(at(1), check, check, false), Action::Demote);
    assert_eq!(
        pace.judge(at(2), check, Duration::ZERO, false),
        Action::Keep
    );
    assert_eq!(
        pace.judge(at(11), check, check, false),
        Action::Keep,
        "still busy"
    );
    assert_eq!(
        pace.judge(at(12), check, check / 10, false),
        Action::Promote
    );
    assert_eq!(pace.judge(at(13), check, check, false), Action::Demote);
    assert_eq!(
        pace.judge(at(21), check, Duration::ZERO, false),
        Action::Keep
    );
    assert_eq!(
        pace.judge(at(22), check, Duration::ZERO, false),
        Action::Promote
    );
}

#[test]
fn a_sleeping_guard_wakes_with_the_event_loop_and_not_before() {
    let mut event_loop = EventLoop::<()>::try_new().unwrap();
    let signals = Arc::new(Signals::default());
    let (woke, wakes) = std::sync::mpsc::channel();
    let guard = {
        let signals = Arc::clone(&signals);
        std::thread::spawn(move || {
            // Finds the event loop at work, so it must not sleep.
            signals.sleep(|| false);
            woke.send("awake").unwrap();
            signals.sleep(|| true);
            woke.send("woken").unwrap();
        })
    };
    let source = WakeGuard {
        signals: Arc::clone(&signals),
        guard: guard.thread().clone(),
    };
    let long = Duration::from_secs(5);
    assert_eq!(wakes.recv_timeout(long), Ok("awake"));
    while !signals.guard_sleeps.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    event_loop
        .handle()
        .insert_source(source, |(), (), ()| {})
        .unwrap();
    assert!(wakes.try_recv().is_err(), "the event loop still sleeps");
    event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
    assert_eq!(wakes.recv_timeout(long), Ok("woken"));
    guard.join().unwrap();
}

#[test]
fn another_thread_sees_computing_and_not_sleeping_on_the_cpu_clock() {
    let clock = cpu_clock_of_this_thread().unwrap();
    let used_while = |work: &dyn Fn()| {
        let read = || {
            std::thread::spawn(move || cpu_time(clock).unwrap())
                .join()
                .unwrap()
        };
        let before = read();
        work();
        read().saturating_sub(before)
    };
    let slept = used_while(&|| std::thread::sleep(Duration::from_millis(50)));
    assert!(slept < Duration::from_millis(25), "{slept:?}");
    let compute = Duration::from_millis(50);
    let computed = used_while(&|| {
        let done = cpu_time(clock).unwrap() + compute;
        while cpu_time(clock).unwrap() < done {
            std::hint::spin_loop();
        }
    });
    assert!(computed >= compute, "{computed:?}");
}

/// Runs `turns` in an event loop scheduled in real time and returns its policies in between.
fn policies_during(turns: &[&dyn Fn()]) -> Vec<i32> {
    let mut event_loop = EventLoop::<()>::try_new().unwrap();
    let realtime = Realtime::start(&event_loop.handle(), 0).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while policy() != libc::SCHED_RR {
        assert!(Instant::now() < deadline, "RealtimeKit must agree");
        event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut ())
            .unwrap();
    }
    let mut policies = Vec::new();
    for turn in turns {
        event_loop
            .dispatch(Some(Duration::from_millis(120)), &mut ())
            .unwrap();
        turn();
        policies.push(policy());
    }
    drop(realtime);
    policies.push(policy());
    policies
}

#[expect(unsafe_code, reason = "the standard library doesn't tell the policy")]
fn policy() -> i32 {
    // SAFETY: The function has no preconditions.
    (unsafe { libc::sched_getscheduler(0) }) & !libc::SCHED_RESET_ON_FORK
}

/// Reads random bytes over the same memory for much longer than the limit, in one system call.
fn compute_in_the_kernel() {
    use std::io::Read as _;
    let mut random = std::fs::File::open("/dev/urandom").unwrap();
    let mut bytes = vec![0u8; 512 << 20];
    let started = Instant::now();
    // One read fills it, as nothing interrupts the kernel.
    let read = random.read(&mut bytes).unwrap();
    let took = started.elapsed();
    assert_eq!(read, bytes.len());
    assert!(took > LIMIT * 2, "too short to prove anything: {took:?}");
}

/// In a process of its own, as it lowers a limit for good and dies when the guard fails.
#[test]
#[ignore = "requires RealtimeKit on the system bus; run alone"]
fn computing_past_the_limit_ends_real_time_and_not_the_process() {
    let compute = || {
        let started = Instant::now();
        while started.elapsed() < LIMIT * 3 {
            std::hint::spin_loop();
        }
    };
    assert_eq!(
        policies_during(&[&|| {}, &compute]),
        [libc::SCHED_RR, libc::SCHED_OTHER, libc::SCHED_OTHER]
    );
}

/// The signal for the soft limit wouldn't arrive before the call returns.
#[test]
#[ignore = "requires RealtimeKit on the system bus; run alone"]
fn one_long_system_call_ends_real_time_and_not_the_process() {
    assert_eq!(
        policies_during(&[&compute_in_the_kernel]),
        [libc::SCHED_OTHER, libc::SCHED_OTHER]
    );
}

/// Polling without a timeout isn't sleeping, so the kernel keeps counting.
#[test]
#[ignore = "requires RealtimeKit on the system bus; run alone"]
fn many_short_turns_without_a_pause_end_real_time_and_not_the_process() {
    let flood = || {
        let mut event_loop = EventLoop::<()>::try_new().unwrap();
        let started = Instant::now();
        while started.elapsed() < LIMIT * 3 {
            event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
        }
    };
    assert_eq!(
        policies_during(&[&flood]),
        [libc::SCHED_OTHER, libc::SCHED_OTHER]
    );
}

/// Computes for most of twenty times the limit, but never for long without sleeping.
#[test]
#[ignore = "requires RealtimeKit on the system bus; run alone"]
fn many_short_turns_with_pauses_keep_real_time_and_the_process() {
    let events = || {
        let mut event_loop = EventLoop::<()>::try_new().unwrap();
        let started = Instant::now();
        while started.elapsed() < LIMIT * 20 {
            let turn = Instant::now();
            while turn.elapsed() < Duration::from_millis(2) {
                std::hint::spin_loop();
            }
            event_loop
                .dispatch(Some(Duration::from_micros(50)), &mut ())
                .unwrap();
        }
    };
    assert_eq!(
        policies_during(&[&events]),
        [libc::SCHED_RR, libc::SCHED_OTHER]
    );
}
