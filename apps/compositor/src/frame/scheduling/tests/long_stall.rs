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
