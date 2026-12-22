//! Frame deadlines, latching and commit timing.
use super::super::*;

/// A schedule presenting every refresh of a 165 Hz output with `cost` per frame.
fn latched(cost: Duration) -> (Schedule, Duration) {
    let mut schedule = Schedule::default();
    let interval = Duration::from_nanos(6_060_606);
    let mut vblank = Duration::from_secs(1);
    schedule.completed(Some(vblank), Some(interval));
    for _ in 0..LATCH_COSTS {
        schedule.observe_frame_cost(cost);
        schedule.request();
        schedule.render_started(vblank);
        schedule.submitted();
        vblank += interval;
        schedule.completed(Some(vblank), Some(interval));
    }
    (schedule, vblank)
}

#[test]
fn slow_gpu_frames_wait_for_their_fence_while_a_hardware_cursor_moves() {
    let mut schedule = Schedule::default();
    schedule.set_cursor_plane(true);
    let slow = schedule.interval() + Duration::from_millis(1);
    for _ in 0..SLOW_WAITS - 1 {
        schedule.observe_render_wait(slow);
    }
    assert!(
        !schedule.hold_fenced_commit(),
        "one fast wait keeps fenced commits"
    );
    schedule.observe_render_wait(slow);
    assert!(schedule.hold_fenced_commit());
    schedule.set_cursor_plane(false);
    assert!(
        !schedule.hold_fenced_commit(),
        "a software cursor waits for the frame anyway"
    );
    schedule.set_cursor_plane(true);
    schedule.observe_render_wait(schedule.interval() / 2);
    assert!(!schedule.hold_fenced_commit());
}

#[test]
fn frame_times_follow_presentations_and_start_at_damage_after_idle() {
    let mut schedule = Schedule::default();
    let interval = Duration::from_nanos(6_060_606);
    schedule.request();
    schedule.render_started(Duration::ZERO);
    schedule.submitted();
    let Some(Presentation::Desktop(frame)) = schedule.pending else {
        panic!("submitted desktop frame");
    };
    let damage = frame.damaged_at.expect("damage time");
    let first = damage + Duration::from_millis(4);
    assert_eq!(
        schedule.completed(Some(first), Some(interval)),
        Some((Duration::from_millis(4), true))
    );
    // Damage that arrived before the previous presentation counts from that presentation.
    schedule.damaged_at = Some(first.saturating_sub(Duration::from_millis(1)));
    schedule.request();
    schedule.render_started(first);
    schedule.submitted();
    let late = first + interval * 3;
    assert_eq!(
        schedule.completed(Some(late), None),
        Some((interval * 3, true))
    );
    schedule.cursor_submitted();
    assert_eq!(
        schedule.completed(Some(late + interval), None),
        None,
        "cursor-only flip"
    );
    schedule.request_overlay();
    schedule.render_started(late + interval);
    schedule.submitted();
    let shown = late + interval * 2;
    assert_eq!(
        schedule.completed(Some(shown), None),
        Some((interval * 2, false)),
        "a frame only the overlay asked for"
    );
}

#[test]
fn active_outputs_latch_frames_shortly_before_the_next_refresh() {
    let cost = Duration::from_micros(600);
    let (mut schedule, vblank) = latched(cost);
    let lead = schedule.latch_lead();
    assert_eq!(lead, cost + cost / 4 + LATCH_MARGIN);
    schedule.request_damage();
    let after = vblank + Duration::from_micros(100);
    assert!(
        !schedule.desktop_due(after),
        "damage right after a refresh waits"
    );
    let latch = (vblank + schedule.interval()).saturating_sub(lead);
    assert_eq!(schedule.deadline(after), Some(latch));
    assert!(schedule.desktop_due(latch));
}

#[test]
fn missed_latches_lengthen_the_lead_until_frames_render_at_once() {
    let (mut schedule, mut vblank) = latched(Duration::from_micros(600));
    let initial = schedule.latch_lead();
    for _ in 0..8 {
        schedule.request_damage();
        schedule.render_started(vblank + Duration::from_micros(10));
        schedule.submitted();
        // Each frame shows a refresh late.
        vblank += schedule.interval() * 2;
        schedule.completed(Some(vblank), None);
    }
    assert!(schedule.latch_lead() > initial);
    schedule.request_damage();
    assert!(
        schedule.desktop_due(vblank),
        "a lead covering the interval renders at once"
    );
    schedule.reset();
    assert!(schedule.desktop_due(vblank));
}

#[test]
fn latched_drag_with_hardware_cursor_preserves_every_165_hz_refresh() {
    for cost in [Duration::from_micros(600), Duration::from_micros(1200)] {
        let (mut schedule, mut vblank) = latched(cost);
        schedule.set_cursor_plane(true);
        let interval = schedule.interval();
        let step = Duration::from_micros(100);
        let mut prepared_ready_at: Option<Duration> = None;
        let mut cursor_flips = 0u32;
        let mut desktop_flips = 0u32;
        let mut max_frame_time = Duration::ZERO;
        for _ in 0..80 {
            let target = vblank + interval;
            let mut offset = Duration::ZERO;
            while offset < interval {
                let now = vblank + offset;
                // Continuous 1000 Hz window drag damages both desktop and cursor.
                if offset.as_micros().is_multiple_of(1000) {
                    schedule.damaged_at.get_or_insert(now);
                    schedule.request_damage();
                    schedule.request_cursor_damage();
                }
                if let Some(ready) = prepared_ready_at
                    && !schedule.pending()
                    && now >= ready
                {
                    schedule.submitted();
                    schedule.flip_started(now);
                    prepared_ready_at = None;
                }
                if schedule.can_render(now) {
                    if schedule.cursor_due(now)
                        && (!schedule.desktop_due(now) || prepared_ready_at.is_some())
                    {
                        schedule.cursor_submitted();
                        schedule.flip_started(now);
                        cursor_flips += 1;
                    } else if schedule.desktop_due(now) {
                        schedule.render_started(now);
                        prepared_ready_at = Some(now + cost);
                    }
                }
                offset += step;
            }
            vblank = target;
            if schedule.pending()
                && let Some((frame_time, true)) = schedule.completed(Some(vblank), None)
            {
                schedule.observe_frame_cost(cost);
                desktop_flips += 1;
                max_frame_time = max_frame_time.max(frame_time);
            }
        }
        assert_eq!(
            cursor_flips, 0,
            "cursor must not steal refreshes at {cost:?}"
        );
        assert_eq!(
            desktop_flips, 80,
            "every 165 Hz refresh presents at {cost:?}"
        );
        assert_eq!(max_frame_time, interval, "no 12.12 ms spikes at {cost:?}");
        assert_eq!(schedule.latch_penalty, Duration::ZERO);
    }
}

#[test]
fn scheduled_commits_go_shortly_before_their_target() {
    let mut schedule = Schedule::default();
    let now = Duration::from_millis(100);
    let target = Duration::from_millis(105);
    schedule.interval = Duration::from_nanos(1_000_000_000 / 165);
    assert_eq!(
        schedule.commit_at(Some(target), now),
        target.saturating_sub(COMMIT_LEAD)
    );
    // At 240 Hz the lead shrinks to a quarter refresh, leaving most of the refresh to finish.
    let hz240 = Duration::from_nanos(1_000_000_000 / 240);
    schedule.interval = hz240;
    assert_eq!(
        schedule.commit_at(Some(target), now),
        target.saturating_sub(hz240 / 4)
    );
    // A miss penalty moves the commit earlier, by at most half a refresh in all.
    schedule.latch_penalty = Duration::from_micros(500);
    assert_eq!(
        schedule.commit_at(Some(target), now),
        target.saturating_sub(hz240 / 4 + Duration::from_micros(500))
    );
    schedule.latch_penalty = hz240;
    assert_eq!(
        schedule.commit_at(Some(target), now),
        target.saturating_sub(hz240 / 2)
    );
    // A commit without a target, or one already past it, goes at once.
    assert_eq!(schedule.commit_at(None, now), now);
    assert!(schedule.commit_at(Some(now), now) <= now);
}

/// Simulates a 165 Hz output with a hardware cursor moved by a 1000 Hz mouse while
/// sporadic desktop damage arrives every `damage_every`, and returns how long before
/// its refresh each presented cursor position was committed.
fn cursor_commit_leads(cost: Duration, damage_every: Duration) -> Vec<Duration> {
    let (mut schedule, start) = latched(cost);
    schedule.set_cursor_plane(true);
    let interval = schedule.interval();
    let step = Duration::from_micros(50);
    let mouse = Duration::from_millis(1);
    let mut leads = Vec::new();
    // The pending commit's time and the refresh it lands on.
    let mut pending: Option<(Duration, Duration)> = None;
    // The prepared desktop frame's readiness and target.
    let mut prepared: Option<(Duration, Option<Duration>)> = None;
    let refresh_after = |at: Duration| {
        let elapsed = at.saturating_sub(start).as_nanos() / interval.as_nanos();
        start + interval * (u32::try_from(elapsed).unwrap() + 1)
    };
    let mut offset = Duration::ZERO;
    while offset < Duration::from_millis(500) {
        let now = start + offset;
        if let Some((committed, vblank)) = pending
            && now >= vblank
        {
            pending = None;
            leads.push(vblank.saturating_sub(committed));
            if schedule.completed(Some(vblank), None).is_some() {
                schedule.observe_frame_cost(cost);
            }
        }
        if offset.as_nanos().is_multiple_of(mouse.as_nanos()) {
            schedule.request_cursor();
        }
        if offset.as_nanos().is_multiple_of(damage_every.as_nanos()) {
            schedule.request_damage();
        }
        if let Some((ready, target)) = prepared
            && pending.is_none()
            && now >= ready
            && now >= schedule.commit_at(target, now)
        {
            prepared = None;
            schedule.submitted();
            pending = Some((now, refresh_after(now)));
        }
        if pending.is_none() && schedule.can_render(now) {
            if schedule.cursor_due(now) && (!schedule.desktop_due(now) || prepared.is_some()) {
                schedule.cursor_submitted();
                pending = Some((now, refresh_after(now)));
            } else if prepared.is_none() && schedule.desktop_due(now) {
                let target = schedule.target(now);
                schedule.render_started(now);
                prepared = Some((now + cost, target));
            }
        }
        offset += step;
    }
    leads
}

#[test]
fn cursor_commits_keep_one_phase_with_sporadic_desktop_damage() {
    for cost in [Duration::from_micros(300), Duration::from_micros(900)] {
        for damage_every in [Duration::from_millis(50), Duration::from_millis(13)] {
            let leads = cursor_commit_leads(cost, damage_every);
            assert!(leads.len() > 70, "cursor shown on most refreshes");
            let earliest = leads.iter().max().unwrap();
            let latest = leads.iter().min().unwrap();
            // Damage arriving just before the commit point renders at once and commits
            // when ready, up to one frame cost later; everything else shares the phase
            // within the simulation step.
            assert!(
                earliest.saturating_sub(*latest) <= cost + Duration::from_micros(100),
                "cursor commit leads {latest:?}..{earliest:?} at {cost:?}, damage every {damage_every:?}"
            );
            assert!(*earliest <= COMMIT_LEAD);
        }
    }
}

#[test]
fn prepared_desktop_frame_yields_to_cursor_only_when_stalled() {
    let (mut schedule, vblank) = latched(Duration::from_micros(600));
    schedule.set_cursor_plane(true);
    let interval = schedule.interval();
    schedule.request_damage();
    let latch = schedule.deadline(vblank).expect("latched desktop");
    schedule.render_started(latch);
    schedule.request_cursor_damage();
    assert!(
        !schedule.cursor_due(latch + Duration::from_micros(100)),
        "fast prepared desktop frame owns this refresh"
    );
    // Once the target refresh passes without committing, cursor-only flips resume at the
    // next refresh's commit point.
    let resume = schedule
        .deadline(vblank + interval)
        .expect("cursor deadline after the missed target");
    assert_eq!(
        resume,
        (vblank + interval * 2).saturating_sub(schedule.commit_lead())
    );
    assert!(schedule.cursor_due(resume));

    // Sustained slow render waits also let cursor-only flips proceed while prepared.
    let (mut stalled, vblank) = latched(Duration::from_micros(600));
    stalled.set_cursor_plane(true);
    for _ in 0..SLOW_WAITS {
        stalled.observe_render_wait(interval + Duration::from_millis(1));
    }
    assert!(stalled.hold_fenced_commit());
    stalled.request_damage();
    let start = vblank + Duration::from_millis(1);
    stalled.render_started(start);
    stalled.request_cursor_damage();
    let cursor_at = stalled
        .deadline(start)
        .expect("cursor deadline while desktop is held");
    assert!(cursor_at < vblank + interval);
    assert!(stalled.cursor_due(cursor_at));
}

#[test]
fn latch_penalty_holds_for_sustained_hits_and_ignores_unlatched_misses() {
    let (mut schedule, mut vblank) = latched(Duration::from_micros(600));
    let interval = schedule.interval();
    // One latched miss adds penalty.
    schedule.request_damage();
    schedule.render_started(vblank + Duration::from_micros(10));
    schedule.submitted();
    vblank += interval * 2;
    schedule.completed(Some(vblank), None);
    let penalty = schedule.latch_penalty;
    assert!(penalty > Duration::ZERO);

    // Hits shorter than LATCH_DECAY_HITS keep the penalty steady (no 8-frame sawtooth).
    for _ in 0..LATCH_DECAY_HITS - 1 {
        schedule.request_damage();
        schedule.render_started(vblank + Duration::from_micros(10));
        schedule.submitted();
        vblank += interval;
        schedule.completed(Some(vblank), None);
    }
    assert_eq!(schedule.latch_penalty, penalty);

    // The LATCH_DECAY_HITS-th consecutive hit steps the penalty down.
    schedule.request_damage();
    schedule.render_started(vblank + Duration::from_micros(10));
    schedule.submitted();
    vblank += interval;
    schedule.completed(Some(vblank), None);
    assert!(schedule.latch_penalty < penalty);

    // Misses while slow costs already disabled latching do not grow latch_penalty.
    let (mut slow, mut vblank) = latched(Duration::from_millis(5));
    assert!(slow.latch_lead() >= interval);
    slow.request_damage();
    slow.render_started(vblank + Duration::from_micros(10));
    slow.submitted();
    vblank += interval * 2;
    slow.completed(Some(vblank), None);
    assert_eq!(slow.latch_penalty, Duration::ZERO);
}

#[test]
fn overlap_render_preserves_pending_frame_aim_and_damage_time() {
    let (mut schedule, vblank) = latched(Duration::from_micros(600));
    let interval = schedule.interval();
    schedule.damaged_at = Some(vblank);
    schedule.request();
    let latch = schedule.deadline(vblank).expect("latched deadline");
    schedule.render_started(latch);
    schedule.submitted();
    schedule.flip_started(latch);
    // Simulate an overlapping render starting before the missed first flip finishes.
    let overlap_at = latch + interval;
    schedule.damaged_at = Some(overlap_at);
    schedule.request();
    assert!(schedule.desktop_due(overlap_at));
    schedule.render_started(overlap_at);
    // First flip completes one refresh late: it must still report 2 * interval and grow penalty.
    let presented = vblank + interval * 2;
    assert_eq!(
        schedule.completed(Some(presented), None),
        Some((interval * 2, true))
    );
    assert!(
        schedule.latch_penalty > Duration::ZERO,
        "pending miss must survive overlap render_started"
    );
}

#[test]
fn slow_frames_and_idle_outputs_render_at_once() {
    let (mut slow, vblank) = latched(Duration::from_millis(5));
    slow.request_damage();
    assert!(
        slow.desktop_due(vblank),
        "a lead beyond the interval cannot latch"
    );
    let (mut idle, vblank) = latched(Duration::from_micros(600));
    let later = vblank + idle.interval() * 3;
    idle.request_damage();
    assert!(
        idle.desktop_due(later),
        "the first frame after idling renders at once"
    );
}

#[test]
fn empty_frames_keep_callbacks_refresh_paced_after_long_idle() {
    let mut schedule = Schedule::default();
    let now = Duration::from_secs(10);
    schedule.completed(Some(Duration::from_secs(1)), None);
    schedule.request();
    assert!(schedule.can_render(now));
    schedule.empty(now);
    for _ in 0..1000 {
        schedule.request();
        assert!(!schedule.can_render(now));
    }
    assert_eq!(schedule.presentation, Some(Duration::from_secs(1)));
    assert!(schedule.can_render(now + schedule.interval));
}

#[test]
fn scene_changes_do_not_inherit_an_empty_frame_cooldown() {
    let mut schedule = Schedule::default();
    let now = Duration::from_secs(10);
    schedule.request();
    schedule.empty(now);
    let moved = now + Duration::from_millis(1);
    schedule.request_damage();
    assert!(schedule.desktop_due(moved));
}

#[test]
fn cursor_motion_does_not_inherit_an_empty_frame_cooldown() {
    for hardware_cursor in [false, true] {
        let mut schedule = Schedule::default();
        schedule.set_cursor_plane(hardware_cursor);
        let now = Duration::from_secs(10);
        schedule.request();
        schedule.empty(now);
        let moved = now + Duration::from_millis(1);
        for _ in 0..1000 {
            schedule.request_cursor();
            assert!(!schedule.can_render(moved));
        }
        schedule.request_cursor_damage();
        assert!(schedule.can_render(moved));
        assert_eq!(schedule.desktop_due(moved), !hardware_cursor);
    }
}

#[test]
fn fresh_damage_preserves_flip_and_submission_capacity_limits() {
    let mut schedule = Schedule::default();
    let now = Duration::from_secs(10);
    schedule.request();
    schedule.submitted();
    schedule.request_damage();
    schedule.request_cursor_damage();
    assert!(!schedule.can_render(now));
    schedule.completed(Some(now), None);
    schedule.wait_for_capacity();
    schedule.request_damage();
    schedule.request_cursor_damage();
    assert!(!schedule.can_render(now));
    schedule.capacity_available();
    assert!(schedule.desktop_due(now));
}

#[test]
fn resume_preserves_flip_ownership_until_its_completion() {
    for completed_while_paused in [false, true] {
        let mut schedule = Schedule::default();
        schedule.request();
        schedule.submitted();
        if completed_while_paused {
            schedule.completed(Some(Duration::from_secs(1)), None);
        }
        schedule.resume();
        assert_eq!(schedule.pending(), !completed_while_paused);
        if !completed_while_paused {
            assert!(!schedule.can_render(Duration::from_secs(2)));
            schedule.completed(Some(Duration::from_secs(2)), None);
        }
        let deadline = schedule.deadline(Duration::from_secs(2)).unwrap();
        assert!(schedule.desktop_due(deadline));
    }
}

#[test]
fn denied_frame_retries_without_waiting_for_a_flip_that_was_never_queued() {
    let mut schedule = Schedule::default();
    let now = Duration::from_secs(10);
    schedule.request();
    schedule.retry(now);
    assert!(!schedule.pending());
    assert!(!schedule.can_render(now));
    let retry = schedule.deadline(now).unwrap();
    assert!(retry > now);
    assert!(schedule.desktop_due(retry));
    schedule.submitted();
    assert!(schedule.pending());
    schedule.completed(Some(retry), None);
    assert_eq!(schedule.deadline(retry), None);
}

#[test]
fn session_resume_cancels_denied_frame_delay() {
    let mut schedule = Schedule::default();
    let now = Duration::from_secs(10);
    schedule.retry(now);
    schedule.resume();
    assert!(schedule.desktop_due(now));
}

#[test]
fn mixed_refresh_outputs_keep_independent_deadlines_and_pending_frames() {
    let mut fast = Schedule::default();
    let mut slow = Schedule::default();
    let presentation = Duration::from_secs(1);
    for (schedule, refresh_millihertz) in [(&mut fast, 144_000), (&mut slow, 75_000)] {
        schedule.request();
        schedule.submitted();
        schedule.completed(
            Some(presentation),
            Some(Duration::from_nanos(1_000_000_000_000 / refresh_millihertz)),
        );
        schedule.set_cursor_plane(true);
        schedule.request_cursor();
    }

    let fast_deadline = fast.deadline(presentation).unwrap();
    let slow_deadline = slow.deadline(presentation).unwrap();
    assert!(fast_deadline < slow_deadline);
    assert!(fast.can_render(fast_deadline));
    assert!(!slow.can_render(fast_deadline));

    assert!(slow.can_render(slow_deadline));
    slow.request();
    assert!(slow.desktop_due(fast_deadline));
    slow.submitted();
    assert!(slow.pending());
    fast.request();
    assert!(fast.can_render(slow_deadline));
    fast.submitted();
    assert!(fast.pending());
    assert!(slow.pending());
}

#[test]
fn cursor_damage_survives_a_completion_with_an_earlier_display_timestamp() {
    let mut schedule = Schedule::default();
    let submitted = Duration::from_secs(10);
    schedule.request();
    schedule.submitted();
    schedule.request();
    assert!(!schedule.can_render(submitted));

    let display_timestamp = Some(Duration::from_millis(9999));
    assert!(schedule.pending());
    schedule.completed(display_timestamp, None);
    assert!(!schedule.pending());
    let deadline = schedule
        .deadline(submitted)
        .expect("cursor damage still needs a frame");
    assert!(schedule.can_render(deadline));
}

#[test]
fn deadlines_stop_when_idle_and_reset_cancels_pending_frames() {
    let mut schedule = Schedule::default();
    assert_eq!(schedule.deadline(Duration::ZERO), None);
    schedule.request();
    assert!(schedule.can_render(Duration::ZERO));
    schedule.submitted();
    assert!(schedule.pending());
    schedule.completed(
        Some(Duration::from_millis(16)),
        Some(Duration::from_millis(16)),
    );
    assert!(!schedule.pending());
    assert_eq!(schedule.deadline(Duration::from_millis(17)), None);
    schedule.request();
    assert!(schedule.can_render(Duration::from_millis(17)));
    assert!(schedule.can_render(Duration::from_millis(32)));
    schedule.reset();
    assert!(!schedule.pending());
    assert!(schedule.can_render(Duration::from_millis(17)));
}

#[test]
fn missing_or_repeated_display_timestamps_do_not_block_completion() {
    for timestamp in [None, Some(Duration::ZERO), Some(Duration::from_millis(16))] {
        let mut schedule = Schedule::default();
        schedule.request();
        schedule.submitted();
        schedule.completed(Some(Duration::from_millis(16)), None);
        schedule.request();
        schedule.submitted();
        schedule.request();
        schedule.completed(timestamp, None);

        assert!(!schedule.pending());
        assert!(schedule.can_render(Duration::from_millis(40)));
        assert_eq!(schedule.presentation, Some(Duration::from_millis(16)));
    }
}
