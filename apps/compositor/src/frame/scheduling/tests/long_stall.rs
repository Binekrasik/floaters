//! Recovery from frames that take many refreshes.
use super::super::*;

#[test]
fn cursor_flips_progress_during_a_multi_refresh_render_without_completing_it() {
    let mut schedule = Schedule::default();
    schedule.set_cursor_plane(true);
    schedule.request();
    schedule.render_started(Duration::ZERO);
    schedule.wait_for_capacity();
    let token = schedule.rendering.map(|prepared| prepared.token);
    let mut clock = Duration::from_millis(17);
    for _ in 1..=8 {
        schedule.request_cursor_damage();
        let now = schedule.deadline(clock).expect("cursor deadline");
        assert!(now < clock + schedule.interval());
        assert!(schedule.cursor_due(now));
        schedule.cursor_submitted();
        schedule.flip_started(now, false);
        assert!(!schedule.cursor_due(now));
        clock = now + Duration::from_millis(1);
        schedule.completed(Some(clock), None);
        assert_eq!(schedule.rendering.map(|prepared| prepared.token), token);
        assert!(!schedule.desktop_due(clock));
    }
    schedule.submitted();
    assert!(schedule.pending());
    assert!(schedule.rendering.is_none());
    schedule.completed(Some(Duration::from_millis(160)), None);
    assert!(!schedule.pending());
}

#[test]
fn overdue_flip_admits_one_latest_snapshot_and_retains_damage_under_backpressure() {
    let mut schedule = Schedule::default();
    let now = Duration::from_secs(1);
    schedule.request();
    schedule.submitted();
    schedule.flip_started(now, false);
    schedule.request_damage();
    assert!(!schedule.desktop_due(now));
    let overdue = now + schedule.interval * 3;
    assert!(schedule.desktop_due(overdue));
    schedule.render_started(Duration::ZERO);
    for _ in 0..1000 {
        schedule.request_damage();
        assert!(!schedule.desktop_due(overdue));
    }
    schedule.completed(Some(overdue), None);
    assert!(!schedule.pending());
    assert!(schedule.rendering.is_some());
    assert!(!schedule.desktop_due(overdue));
    schedule.submitted();
    schedule.flip_started(overdue, false);
    schedule.completed(Some(overdue + schedule.interval), None);
    assert!(schedule.desktop_due(overdue + schedule.interval));
    schedule.submitted();
    schedule.completed(None, None);
    assert_eq!(schedule.deadline(overdue), None);
}

#[test]
fn repeated_render_waits_enable_overlap_until_they_are_long_past() {
    let mut schedule = Schedule::default();
    let now = Duration::from_secs(1);
    let slow = schedule.interval / 2;
    schedule.request();
    schedule.submitted();
    schedule.flip_started(now, false);
    schedule.request_damage();
    assert!(!schedule.desktop_due(now));
    for _ in 1..SLOW_WAITS {
        schedule.observe_render_wait(schedule.interval * 4);
        schedule.observe_frame_cost(schedule.interval * 4);
        assert!(
            !schedule.desktop_due(now),
            "isolated slow frames keep shallow admission"
        );
    }
    schedule.observe_render_wait(slow);
    assert!(schedule.desktop_due(now));
    schedule.render_started(Duration::ZERO);
    assert!(!schedule.desktop_due(now));
    schedule.observe_render_wait(Duration::from_micros(100));
    schedule.completed(Some(now), None);
    schedule.submitted();
    schedule.flip_started(now, false);
    schedule.request_damage();
    assert!(
        schedule.desktop_due(now),
        "one quick frame keeps the overlap"
    );
    for _ in 1..RECENT_WAITS {
        schedule.observe_render_wait(Duration::from_micros(100));
    }
    assert!(!schedule.desktop_due(now));
}

#[test]
fn empty_overlap_does_not_release_an_earlier_flip() {
    let mut schedule = Schedule::default();
    schedule.request();
    schedule.submitted();
    schedule.flip_started(Duration::ZERO, false);
    schedule.request();
    schedule.empty(Duration::from_secs(1));
    assert!(schedule.pending());
    schedule.completed(None, None);
    assert!(!schedule.pending());
}

#[test]
fn cancel_and_resume_preserve_pending_flip_and_retry_latest_damage() {
    for reset in [false, true] {
        let mut schedule = Schedule::default();
        schedule.request();
        schedule.submitted();
        schedule.flip_started(Duration::ZERO, false);
        schedule.request();
        schedule.render_started(Duration::ZERO);
        schedule.cancel_render();
        assert!(schedule.rendering.is_none());
        assert!(schedule.pending());
        if reset {
            schedule.reset();
            assert!(!schedule.pending());
        } else {
            schedule.resume();
            assert!(schedule.pending());
            schedule.completed(None, None);
        }
        assert!(schedule.desktop_due(Duration::from_secs(1)));
    }
}

#[test]
fn shared_capacity_rotates_mixed_refresh_outputs_even_after_long_stalls() {
    let mut admitted = [Duration::ZERO; 2];
    let mut counts = [0; 2];
    for turn in 1..=200 {
        let now = Duration::from_millis(turn * 23);
        let order = admission_order(admitted.iter().enumerate().map(|(index, last)| {
            (
                index,
                *last,
                Some(now + Duration::from_millis(if index == 0 { 6 } else { 14 })),
            )
        }));
        // Only one of the two shared slots became free on this turn.
        let selected = order[0];
        admitted[selected] = now;
        counts[selected] += 1;
        assert!(i32::abs(counts[0] - counts[1]) <= 1);
    }
    assert_eq!(counts, [100, 100]);
}

/// Runs an output at `refresh_hz` whose windows change all the time, for `refreshes`, where the GPU
/// takes `wait` for each frame. Returns the refreshes that showed no new frame, and how long before
/// its refresh the last 100 frames took their content on average.
fn contended(refresh_hz: u32, refreshes: u32, wait: impl Fn(u32) -> Duration) -> (u32, Duration) {
    let interval = Duration::from_nanos(1_000_000_000 / u64::from(refresh_hz));
    let step = Duration::from_micros(100);
    let mut schedule = Schedule::default();
    let mut vblank = Duration::from_secs(1);
    schedule.completed(Some(vblank), Some(interval));
    let mut frames = 0;
    let mut held = 0;
    let mut ages = Vec::new();
    // Start and end of rendering of the prepared and of the committed frame.
    let mut prepared: Option<(Duration, Duration)> = None;
    let mut committed: Option<(Duration, Duration)> = None;
    for refresh in 0..refreshes {
        let next = vblank + interval;
        let mut now = vblank;
        while now < next {
            schedule.damaged_at.get_or_insert(now);
            schedule.request_damage();
            if schedule.desktop_due(now) {
                schedule.render_started(now);
                prepared = Some((now, now + wait(frames)));
                frames += 1;
            }
            let state = |ready| PreparedState {
                ready,
                fencing: true,
                hardware_cursor: false,
                allow_tearing: false,
            };
            if let Some((started, done)) = prepared
                && schedule
                    .prepared_commit_at(state(done <= now), now)
                    .is_some_and(|at| at <= now)
            {
                prepared = None;
                committed = Some((started, done));
                schedule.submitted();
                schedule.flip_started(now, done > now);
            }
            now += step;
        }
        vblank = next;
        if let Some((started, done)) = committed.take_if(|(_, done)| *done <= next) {
            let cost = done.saturating_sub(started);
            schedule.observe_render_wait(cost);
            schedule.observe_frame_cost(cost);
            schedule.completed(Some(vblank), Some(interval));
            ages.push(vblank.saturating_sub(started));
        } else if refresh > 60 {
            held += 1;
        }
    }
    let settled = &ages[ages.len() - 100..];
    (held, settled.iter().sum::<Duration>() / 100)
}

/// A game drawing 200 frames a second keeps the GPU busy with up to two of its own frames.
fn behind_a_fast_game(frame: u32) -> Duration {
    Duration::from_micros(5500 + u64::from(frame * 7 % 11) * 500)
}

#[test]
fn frames_that_fit_a_refresh_take_their_content_during_it() {
    let (held, age) = contended(60, 600, behind_a_fast_game);
    assert_eq!(held, 0);
    assert!(age < Duration::from_nanos(16_666_666), "{age:?}");
}

#[test]
fn frames_that_take_over_a_refresh_still_show_on_every_one() {
    let (held, age) = contended(165, 1200, behind_a_fast_game);
    assert_eq!(held, 0);
    assert!(age < Duration::from_nanos(6_060_606) * 5 / 2, "{age:?}");
}

/// Each one skips a refresh unless frames overlap, and too few of the recent ones are that slow
/// to overlap because of them alone.
#[test]
fn occasional_frames_over_a_refresh_soon_stop_costing_refreshes_on_a_busy_gpu() {
    let wait = |frame: u32| Duration::from_millis(if frame % 40 == 39 { 20 } else { 10 });
    let (held, _) = contended(60, 60 * 60, wait);
    assert!(held <= 6, "{held} of 90 slow frames skipped a refresh");
}

#[test]
fn an_isolated_slow_frame_adds_latency_for_seconds_and_not_for_good() {
    let wait = |frame: u32| Duration::from_millis(if frame == 300 { 40 } else { 10 });
    let (held, age) = contended(60, 60 * 60, wait);
    assert!((1..=3).contains(&held), "{held}");
    assert!(age < Duration::from_nanos(16_666_666), "{age:?}");
}
