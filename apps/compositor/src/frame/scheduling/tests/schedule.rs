//! Frame deadlines, latching and commit timing.
use super::super::*;

/// Scene damage at `now` on the simulated clock.
fn damage(schedule: &mut Schedule, now: Duration) {
    schedule.damaged_at.get_or_insert(now);
    schedule.request_damage();
}

/// A schedule presenting every refresh of a 165 Hz output with `cost` per frame.
fn latched(cost: Duration) -> (Schedule, Duration) {
    let mut schedule = Schedule::default();
    let interval = Duration::from_nanos(6_060_606);
    let mut vblank = Duration::from_secs(1);
    schedule.completed(Some(vblank), Some(interval));
    for _ in 0..LATCH_COSTS {
        schedule.observe_frame_cost(cost);
        damage(&mut schedule, vblank);
        schedule.render_started(vblank);
        schedule.submitted();
        vblank += interval;
        schedule.completed(Some(vblank), Some(interval));
    }
    (schedule, vblank)
}

#[test]
fn frames_two_refreshes_late_wait_for_their_fence_and_go_once_finished() {
    let mut schedule = Schedule::default();
    schedule.set_cursor_plane(true);
    let slow = schedule.interval() * 2 + Duration::from_millis(1);
    for _ in 0..SLOW_WAITS - 1 {
        schedule.observe_render_wait(slow);
    }
    assert!(
        !schedule.hold_fenced_commit(),
        "one fast wait keeps fenced commits"
    );
    schedule.observe_render_wait(slow);
    assert!(schedule.hold_fenced_commit());
    let now = monotonic_now();
    schedule.presentation = Some(now);
    let frame = |ready| PreparedState {
        ready,
        fencing: true,
        hardware_cursor: true,
        allow_tearing: false,
    };
    assert_eq!(schedule.prepared_commit_at(frame(false), now), None);
    assert_eq!(schedule.prepared_commit_at(frame(true), now), Some(now));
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

/// Presents one frame rendered from a refresh at `vblank`, `late` refreshes after the next.
/// Its commit waits for the GPU with a fence.
fn present_frame(schedule: &mut Schedule, vblank: &mut Duration, late: u32) {
    let started = *vblank + Duration::from_micros(10);
    damage(schedule, started);
    schedule.render_started(started);
    schedule.submitted();
    schedule.flip_started(started, true);
    *vblank += schedule.interval() * (late + 1);
    schedule.completed(Some(*vblank), None);
}

#[test]
fn missed_latches_lengthen_the_lead_until_frames_render_at_once() {
    let (mut schedule, mut vblank) = latched(Duration::from_micros(600));
    let initial = schedule.latch_lead();
    let commit_lead = schedule.commit_lead();
    for _ in 0..8 {
        present_frame(&mut schedule, &mut vblank, 1);
    }
    assert!(schedule.latch_lead() > initial);
    assert_eq!(
        schedule.commit_lead(),
        commit_lead,
        "a slow GPU doesn't make commits late"
    );
    damage(&mut schedule, vblank);
    assert!(
        schedule.desktop_due(vblank),
        "a lead covering the interval renders at once"
    );
    schedule.reset();
    assert!(schedule.desktop_due(vblank));
}

#[test]
fn commits_that_miss_their_refresh_go_earlier_until_they_make_it() {
    let (mut schedule, mut vblank) = latched(Duration::from_micros(600));
    schedule.set_cursor_plane(true);
    let interval = schedule.interval();
    let (commit_lead, latch_lead) = (schedule.commit_lead(), schedule.latch_lead());
    let mut flip = |schedule: &mut Schedule, late: u32| {
        schedule.request_cursor();
        let at = schedule.deadline(vblank).expect("cursor deadline");
        schedule.cursor_submitted();
        schedule.flip_started(at, false);
        vblank += interval * (late + 1);
        schedule.completed(Some(vblank), None);
    };
    flip(&mut schedule, 1);
    let longer = schedule.commit_lead();
    assert!(longer > commit_lead);
    assert!(
        schedule.latch_lead() > latch_lead,
        "frames finish before it"
    );
    for _ in 0..8 {
        flip(&mut schedule, 1);
    }
    assert_eq!(
        schedule.commit_lead(),
        interval / 2,
        "at most half a refresh"
    );
    for _ in 0..PENALTY_DECAY_HITS * 32 {
        flip(&mut schedule, 0);
    }
    assert_eq!(schedule.commit_lead(), commit_lead);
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
                    damage(&mut schedule, now);
                    schedule.request_cursor_damage();
                }
                if let Some(ready) = prepared_ready_at
                    && !schedule.pending()
                    && now >= ready
                {
                    schedule.submitted();
                    schedule.flip_started(now, false);
                    prepared_ready_at = None;
                }
                if schedule.can_render(now) {
                    if schedule.cursor_due(now)
                        && (!schedule.desktop_due(now) || prepared_ready_at.is_some())
                    {
                        schedule.cursor_submitted();
                        schedule.flip_started(now, false);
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
        assert_eq!(schedule.latch_penalty, Penalty::default());
    }
}

#[test]
fn scheduled_commits_go_shortly_before_the_next_refresh() {
    let mut schedule = Schedule::default();
    let presented = Duration::from_millis(100);
    let hz165 = Duration::from_nanos(1_000_000_000 / 165);
    schedule.completed(Some(presented), Some(hz165));
    let refresh = presented + hz165;
    let commit_at = |schedule: &Schedule| schedule.commit_at(presented);
    assert_eq!(commit_at(&schedule), refresh.saturating_sub(COMMIT_LEAD));
    // Past the commit point it goes at once, and past the refresh before the next one.
    let late = refresh.saturating_sub(COMMIT_LEAD / 2);
    assert!(schedule.commit_at(late) <= late);
    let missed = refresh + Duration::from_micros(1);
    assert_eq!(
        schedule.commit_at(missed),
        (refresh + hz165).saturating_sub(COMMIT_LEAD)
    );
    // At 240 Hz the lead shrinks to a quarter refresh, leaving most of the refresh to finish.
    let hz240 = Duration::from_nanos(1_000_000_000 / 240);
    schedule.interval = hz240;
    let refresh = presented + hz240;
    assert_eq!(commit_at(&schedule), refresh.saturating_sub(hz240 / 4));
    // A miss penalty moves the commit earlier, by at most half a refresh in all.
    schedule.commit_penalty.extra = Duration::from_micros(500);
    assert_eq!(
        commit_at(&schedule),
        refresh.saturating_sub(hz240 / 4 + Duration::from_micros(500))
    );
    schedule.commit_penalty.extra = hz240;
    assert_eq!(commit_at(&schedule), refresh.saturating_sub(hz240 / 2));
    // Without a known refresh phase a commit goes at once.
    let later = presented + PHASE_HORIZON;
    assert_eq!(schedule.commit_at(later), later);
}

#[test]
fn variable_refresh_displays_get_commits_at_once_after_their_shortest_refresh() {
    let (mut schedule, vblank) = latched(Duration::from_micros(600));
    schedule.set_cursor_plane(true);
    schedule.set_variable_refresh(true);
    let interval = schedule.interval();
    let earliest = vblank + interval;
    // The display can't refresh sooner, so commits before that keep their usual phase.
    schedule.request_cursor();
    assert_eq!(
        schedule.deadline(vblank),
        Some(earliest.saturating_sub(schedule.commit_lead()))
    );
    // It then waits for a flip rather than for a refresh a fixed one would make.
    let held = earliest + interval / 3;
    assert!(schedule.cursor_due(held));
    schedule.cursor_updated();
    damage(&mut schedule, held);
    assert!(schedule.desktop_due(held));
}

/// One presented refresh of [`moving_cursor`].
struct Shown {
    vblank: Duration,
    /// When the commit sampled the cursor position it shows.
    cursor_at: Duration,
    desktop: bool,
}
impl Shown {
    fn since(&self, previous: &Self) -> Duration {
        self.vblank.saturating_sub(previous.vblank)
    }
}

/// Half a second of a 165 Hz output with a hardware cursor moved by a 1000 Hz mouse. Damage
/// arrives every `damage_every`, and `cost` gives how long the GPU takes for each frame.
fn moving_cursor(cost: impl Fn(u32) -> Duration, damage_every: Duration) -> (Vec<Shown>, Duration) {
    let (mut schedule, start) = latched(cost(0));
    schedule.set_cursor_plane(true);
    let interval = schedule.interval();
    let step = Duration::from_micros(50);
    let mut shown = Vec::new();
    let mut frames = 0;
    // The pending flip's commit, whether it is a desktop frame and when the GPU is done.
    let mut pending: Option<(Duration, bool, Duration)> = None;
    // When the prepared frame is ready, and its cost.
    let mut prepared: Option<(Duration, Duration)> = None;
    let mut vblank = start + interval;
    let mut offset = Duration::ZERO;
    while offset < Duration::from_millis(500) {
        let now = start + offset;
        if now >= vblank {
            if let Some((cursor_at, desktop, done)) = pending
                && done <= vblank
            {
                pending = None;
                schedule.completed(Some(vblank), None);
                shown.push(Shown {
                    vblank,
                    cursor_at,
                    desktop,
                });
            }
            vblank += interval;
        }
        if offset.as_nanos().is_multiple_of(1_000_000) {
            schedule.request_cursor();
        }
        if offset.as_nanos().is_multiple_of(damage_every.as_nanos()) {
            damage(&mut schedule, now);
        }
        if let Some((ready, cost)) = prepared {
            let state = PreparedState {
                ready: ready <= now,
                fencing: true,
                hardware_cursor: true,
                allow_tearing: false,
            };
            if schedule
                .prepared_commit_at(state, now)
                .is_some_and(|at| at <= now)
            {
                prepared = None;
                pending = Some((now, true, ready));
                schedule.observe_render_wait(cost);
                schedule.observe_frame_cost(cost);
                schedule.submitted();
                schedule.flip_started(now, ready > now);
            }
        }
        if schedule.cursor_due(now) {
            pending = Some((now, false, now));
            schedule.cursor_submitted();
            schedule.flip_started(now, false);
        }
        if schedule.desktop_due(now) {
            schedule.render_started(now);
            frames += 1;
            prepared = Some((now + cost(frames), cost(frames)));
        }
        offset += step;
    }
    (shown, interval)
}

/// Asserts that every refresh showed a new cursor position sampled at one phase, and returns
/// how many of them also showed a desktop frame.
fn assert_even_cursor(shown: &[Shown], interval: Duration, case: &str) -> usize {
    assert!(shown.len() > 60, "{case}: {} refreshes", shown.len());
    for pair in shown.windows(2) {
        assert_eq!(
            pair[1].since(&pair[0]),
            interval,
            "{case}: a refresh without a new cursor position"
        );
    }
    let leads = || {
        shown
            .iter()
            .map(|flip| flip.vblank.saturating_sub(flip.cursor_at))
    };
    let (earliest, latest) = (leads().max().unwrap(), leads().min().unwrap());
    assert!(
        earliest.abs_diff(latest) <= Duration::from_micros(100) && earliest <= COMMIT_LEAD,
        "{case}: cursor sampled {latest:?} to {earliest:?} before its refresh"
    );
    shown.iter().filter(|flip| flip.desktop).count()
}

#[test]
fn cursor_keeps_one_phase_while_frames_finish_within_a_refresh() {
    let us = Duration::from_micros;
    for damage_every in [us(1000), us(7000), us(13_000), us(50_000)] {
        for cost in [us(300), us(900), us(3000)] {
            let (shown, interval) = moving_cursor(|_| cost, damage_every);
            let case = format!("{cost:?} per frame, damage every {damage_every:?}");
            let frames = assert_even_cursor(&shown, interval, &case);
            assert!(frames >= 9, "{case}: only {frames} desktop frames");
        }
    }
}

#[test]
fn drags_present_every_refresh_while_the_gpu_keeps_up() {
    for cost in [300, 900, 2000, 3500] {
        let (shown, interval) =
            moving_cursor(|_| Duration::from_micros(cost), Duration::from_millis(1));
        let frames = assert_even_cursor(&shown, interval, &format!("{cost} us per frame"));
        assert!(
            frames + 1 >= shown.len(),
            "{cost} us per frame: {frames} of {} refreshes",
            shown.len()
        );
    }
}

#[test]
fn windows_and_cursor_keep_every_refresh_while_the_gpu_is_a_refresh_behind() {
    // Finished frames of a client faster than the display, whose work the GPU does first.
    for client_frame in [3300, 4500, 5700] {
        for behind in [1, 2] {
            let cost = Duration::from_micros(client_frame * behind - 200);
            let (shown, interval) =
                moving_cursor(|_| cost, Duration::from_micros(client_frame / 50 * 50));
            let case = format!("{cost:?} per frame, damage every {client_frame} us");
            let settled = &shown[20..];
            for pair in settled.windows(2) {
                assert_eq!(pair[1].since(&pair[0]), interval, "{case}: held");
            }
            let frames = settled.iter().filter(|flip| flip.desktop).count();
            assert!(
                frames + 1 >= settled.len(),
                "{case}: {frames} of {} refreshes",
                settled.len()
            );
        }
    }
}

#[test]
fn a_late_frame_holds_back_the_cursor_only_until_it_shows() {
    let cost = |frame: u32| {
        if frame % 12 == 11 {
            Duration::from_millis(25)
        } else {
            Duration::from_micros(700)
        }
    };
    let (shown, interval) = moving_cursor(cost, Duration::from_millis(1));
    let mut late = 0;
    for pair in shown.windows(2) {
        let gap = pair[1].since(&pair[0]);
        if gap > interval {
            assert!(pair[1].desktop && gap <= interval * 5, "{gap:?}");
            late += 1;
        }
    }
    assert!(late > 2, "{late} late frames");
}

#[test]
fn brief_gpu_delays_keep_windows_and_cursor_on_every_refresh() {
    // Unfinished at the commit point, but done well before the refresh.
    let cost = |frame: u32| {
        if frame.is_multiple_of(40) {
            Duration::from_micros(1600)
        } else {
            Duration::from_micros(300)
        }
    };
    let (shown, interval) = moving_cursor(cost, Duration::from_millis(1));
    let frames = assert_even_cursor(&shown, interval, "brief delays");
    assert!(frames + 1 >= shown.len(), "{frames} of {}", shown.len());
}

#[test]
fn the_latch_lead_eases_back_after_a_slow_frame() {
    let (mut schedule, _) = latched(Duration::from_micros(600));
    let settled = schedule.latch_lead();
    schedule.observe_frame_cost(Duration::from_millis(2));
    let mut lead = schedule.latch_lead();
    assert!(lead > settled + Duration::from_millis(1));
    let mut frames = 0;
    while lead > settled {
        schedule.observe_frame_cost(Duration::from_micros(600));
        let next = schedule.latch_lead();
        assert!(lead.saturating_sub(next) < schedule.interval() / 50);
        lead = next;
        frames += 1;
        assert!(frames < 40, "the lead settles again");
    }
}

#[test]
fn unfinished_frames_go_with_their_fence_while_the_cursor_moves() {
    let (mut schedule, vblank) = latched(Duration::from_micros(600));
    schedule.set_cursor_plane(true);
    schedule.request_cursor();
    damage(&mut schedule, vblank);
    schedule.render_started(vblank);
    let unfinished = PreparedState {
        ready: false,
        fencing: true,
        hardware_cursor: true,
        allow_tearing: false,
    };
    let commit = schedule.commit_at(vblank);
    assert_eq!(
        schedule.prepared_commit_at(unfinished, vblank),
        Some(commit)
    );
    let unsupported = PreparedState {
        fencing: false,
        ..unfinished
    };
    assert_eq!(schedule.prepared_commit_at(unsupported, vblank), None);
}

#[test]
fn latch_penalty_holds_for_sustained_hits_and_ignores_unlatched_misses() {
    let (mut schedule, mut vblank) = latched(Duration::from_micros(600));
    // One latched miss adds penalty.
    present_frame(&mut schedule, &mut vblank, 1);
    let penalty = schedule.latch_penalty.extra;
    assert!(penalty > Duration::ZERO);

    // Hits shorter than PENALTY_DECAY_HITS keep the penalty steady (no 8-frame sawtooth).
    for _ in 0..PENALTY_DECAY_HITS - 1 {
        present_frame(&mut schedule, &mut vblank, 0);
    }
    assert_eq!(schedule.latch_penalty.extra, penalty);

    // The PENALTY_DECAY_HITS-th consecutive hit steps the penalty down.
    present_frame(&mut schedule, &mut vblank, 0);
    assert!(schedule.latch_penalty.extra < penalty);

    // Misses while slow costs already disabled latching do not grow latch_penalty.
    let (mut slow, mut vblank) = latched(Duration::from_millis(5));
    assert!(slow.latch_lead() >= slow.interval());
    present_frame(&mut slow, &mut vblank, 1);
    assert_eq!(slow.latch_penalty, Penalty::default());
}

#[test]
fn damage_after_the_latch_point_does_not_lengthen_the_lead() {
    let (mut schedule, vblank) = latched(Duration::from_micros(600));
    let interval = schedule.interval();
    let late = (vblank + interval).saturating_sub(Duration::from_millis(1));
    damage(&mut schedule, late);
    assert!(schedule.desktop_due(late));
    schedule.render_started(late);
    schedule.submitted();
    schedule.flip_started(late, true);
    schedule.completed(Some(vblank + interval * 2), None);
    assert_eq!(schedule.latch_penalty, Penalty::default());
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
    schedule.flip_started(latch, true);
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
        schedule.latch_penalty.extra > Duration::ZERO,
        "pending miss must survive overlap render_started"
    );
}

/// A flip that misses its refresh must not make the next frame take its content early as well.
#[test]
fn frames_without_rendering_wait_for_a_late_flip_and_show_the_newest_content() {
    let (mut schedule, vblank) = latched(Duration::from_micros(200));
    let interval = schedule.interval();
    schedule.set_waits_for_flip(true);
    damage(&mut schedule, vblank);
    let latch = schedule.deadline(vblank).unwrap();
    schedule.render_started(latch);
    schedule.submitted();
    schedule.flip_started(latch, false);
    let missed = vblank + interval;
    damage(&mut schedule, missed);
    for late in [Duration::ZERO, interval / 2, interval * 3] {
        assert_eq!(schedule.deadline(missed + late), None, "the flip is late");
    }
    schedule.completed(Some(missed + interval), Some(interval));
    let next = schedule.deadline(missed + interval).unwrap();
    let refresh = missed + interval * 2;
    assert_eq!(
        next,
        refresh.saturating_sub(schedule.latch_lead()),
        "latched as usual"
    );

    schedule.set_waits_for_flip(false);
    schedule.render_started(next);
    schedule.submitted();
    schedule.flip_started(next, false);
    damage(&mut schedule, next);
    assert_eq!(schedule.deadline(next), Some(next + interval));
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

#[test]
fn late_arriving_commits_do_not_poison_commit_penalty_and_defer_past_missed_floor() {
    let (mut schedule, vblank) = latched(Duration::from_micros(50));
    let interval = schedule.interval();
    let initial_lead = schedule.commit_lead();
    // Damage arrives only 400 us before vblank, well past the scheduled commit point.
    let refresh = vblank + interval;
    let late = refresh.saturating_sub(Duration::from_micros(400));
    damage(&mut schedule, late);
    schedule.render_started(late);
    schedule.submitted();
    schedule.flip_started(late, false);
    // The driver misses `refresh` and flips at `refresh + interval`.
    let presented = refresh + interval;
    schedule.completed(Some(presented), None);
    assert_eq!(
        schedule.commit_lead(),
        initial_lead,
        "a late-arriving commit must not lengthen commit_penalty"
    );
    // On a later refresh, damage arriving even closer (300 us before) defers to the next
    // refresh's latch point instead of locking out fresher frames for a whole refresh.
    let next_refresh = presented + interval;
    let too_late = next_refresh.saturating_sub(Duration::from_micros(300));
    damage(&mut schedule, too_late);
    let expected = (next_refresh + interval).saturating_sub(schedule.latch_lead());
    assert_eq!(schedule.deadline(too_late), Some(expected));
    assert!(!schedule.desktop_due(too_late));
    // Damage with more margin than the missed floor still tries to make the imminent refresh.
    let maybe_ok = next_refresh.saturating_sub(Duration::from_micros(600));
    assert!(schedule.desktop_due(maybe_ok));
}

#[test]
fn entering_direct_scanout_clears_composited_cost_and_latch_penalty() {
    let (mut schedule, mut vblank) = latched(Duration::from_millis(4));
    present_frame(&mut schedule, &mut vblank, 1);
    assert!(schedule.latch_lead() > Duration::from_millis(5));
    schedule.set_direct_scanout(true);
    assert_eq!(schedule.latch_lead(), LATCH_MARGIN);
    // Staying on direct scanout preserves direct cost samples.
    schedule.observe_frame_cost(Duration::from_micros(100));
    schedule.set_direct_scanout(true);
    assert!(schedule.latch_lead() > LATCH_MARGIN);
}

#[test]
fn realtime_scheduling_tightens_commit_and_latch_margin() {
    let (mut schedule, _) = latched(Duration::from_micros(100));
    let ordinary_commit = schedule.commit_lead();
    let ordinary_latch = schedule.latch_lead();
    schedule.set_realtime(true);
    assert_eq!(schedule.commit_lead(), REALTIME_COMMIT_LEAD);
    assert!(schedule.commit_lead() < ordinary_commit);
    assert!(schedule.latch_lead() < ordinary_latch);
    schedule.set_realtime(false);
    assert_eq!(schedule.commit_lead(), ordinary_commit);
    assert_eq!(schedule.latch_lead(), ordinary_latch);
}

#[test]
fn overlapping_frames_late_latch_for_the_refresh_after_the_pending_flip() {
    let (mut schedule, vblank) = latched(Duration::from_micros(5200));
    let interval = schedule.interval();
    for _ in 0..SLOW_WAITS {
        schedule.observe_render_wait(Duration::from_micros(5200));
    }
    assert!(schedule.overlapping());
    // Pending flip committed right after `vblank` for `vblank + interval`.
    let since = vblank + Duration::from_micros(50);
    damage(&mut schedule, since);
    schedule.render_started(since);
    schedule.submitted();
    schedule.flip_started(since, true);
    damage(&mut schedule, since);
    let next_refresh = vblank + interval * 2;
    let expected = next_refresh.saturating_sub(schedule.latch_lead());
    assert!(
        expected > since,
        "a 5.2 ms overlapping frame does not need to start 12 ms early"
    );
    assert_eq!(schedule.deadline(since), Some(expected));
    assert!(!schedule.desktop_due(since));
    assert!(schedule.desktop_due(expected));
}

#[test]
fn composition_lane_switch_remeasures_composited_cost_without_touching_direct_scanout() {
    let (mut schedule, mut vblank) = latched(Duration::from_millis(4));
    present_frame(&mut schedule, &mut vblank, 1);
    assert!(schedule.latch_lead() > Duration::from_millis(5));
    schedule.composition_lane_changed();
    assert_eq!(schedule.covered_cost, Duration::ZERO);
    assert_eq!(schedule.cost_samples, 0);
    assert_eq!(schedule.latch_penalty, Penalty::default());
    // Direct scanout does not use the Vulkan composition lane, so switches leave it untouched.
    let (mut direct, _) = latched(Duration::from_micros(100));
    direct.set_direct_scanout(true);
    direct.observe_frame_cost(Duration::from_micros(100));
    let lead = direct.latch_lead();
    direct.composition_lane_changed();
    assert_eq!(direct.latch_lead(), lead);
    assert_eq!(direct.cost_samples, LATCH_COSTS);
}

#[test]
fn late_woken_scheduled_cursor_commit_lengthens_commit_penalty() {
    let (mut schedule, vblank) = latched(Duration::from_micros(100));
    schedule.set_cursor_plane(true);
    let interval = schedule.interval();
    let initial_lead = schedule.commit_lead();
    // Cursor motion arrived right after `vblank`, well before the scheduled commit point.
    schedule.cursor_dirty_at = Some(vblank + Duration::from_micros(100));
    schedule.request_cursor();
    let refresh = vblank + interval;
    // Event loop woke 1 ms late (only 400 us before vblank, past COMMIT_AIM_TOLERANCE).
    let late_wake = refresh.saturating_sub(Duration::from_micros(400));
    assert!(schedule.cursor_due(late_wake));
    schedule.cursor_submitted();
    schedule.flip_started(late_wake, false);
    schedule.completed(Some(refresh + interval), None);
    assert!(
        schedule.commit_lead() > initial_lead,
        "a scheduled cursor commit that woke late and missed must grow commit_penalty"
    );
}

#[test]
fn late_arriving_cursor_motion_defers_past_missed_floor_without_poisoning_penalty() {
    let (mut schedule, vblank) = latched(Duration::from_micros(100));
    schedule.set_cursor_plane(true);
    let interval = schedule.interval();
    let initial_lead = schedule.commit_lead();
    let refresh = vblank + interval;
    // Cursor motion arrives only 400 us before vblank, after the scheduled commit point.
    let late = refresh.saturating_sub(Duration::from_micros(400));
    schedule.cursor_dirty_at = Some(late);
    schedule.request_cursor();
    assert!(schedule.cursor_due(late));
    schedule.cursor_submitted();
    schedule.flip_started(late, false);
    let presented = refresh + interval;
    schedule.completed(Some(presented), None);
    assert_eq!(
        schedule.commit_lead(),
        initial_lead,
        "late-arriving cursor motion must not lengthen commit_penalty"
    );
    // On a later refresh, late-arriving cursor motion inside the observed miss floor defers to
    // the following refresh's commit point instead of locking out fresher positions for two refreshes.
    let next_refresh = presented + interval;
    let too_late = next_refresh.saturating_sub(Duration::from_micros(300));
    schedule.cursor_dirty_at = Some(too_late);
    schedule.request_cursor();
    let expected = (next_refresh + interval).saturating_sub(schedule.commit_lead());
    assert_eq!(schedule.deadline(too_late), Some(expected));
    assert!(!schedule.cursor_due(too_late));
    // Motion arriving earlier than the observed miss floor still tries to make this refresh.
    let maybe_ok = next_refresh.saturating_sub(Duration::from_micros(600));
    schedule.cursor_updated();
    schedule.cursor_dirty_at = Some(maybe_ok);
    schedule.request_cursor();
    assert!(schedule.cursor_due(maybe_ok));
}

/// One commit that waited for another output must not make later frames start or commit early.
#[test]
fn a_wait_for_another_output_lengthens_no_lead() {
    let run = |excused: bool| {
        let (mut schedule, vblank) = latched(Duration::from_micros(600));
        schedule.set_cursor_plane(true);
        let interval = schedule.interval();
        damage(&mut schedule, vblank);
        let latch = schedule.deadline(vblank).unwrap();
        schedule.render_started(latch);
        let commit = schedule.commit_at(latch);
        schedule.submitted();
        schedule.flip_started(commit, false);
        if excused {
            schedule.excuse_misses();
        }
        schedule.completed(Some(vblank + interval * 3), Some(interval));
        (schedule.latch_penalty, schedule.commit_penalty)
    };
    let (_, commit) = run(false);
    assert!(commit.extra > Duration::ZERO, "an ordinary miss counts");
    assert_eq!(run(true), (Penalty::default(), Penalty::default()));
}

#[test]
fn a_flip_after_the_shortest_variable_refresh_still_has_a_target() {
    let (mut schedule, vblank) = latched(Duration::from_micros(600));
    let interval = schedule.interval();
    schedule.set_variable_refresh(true);
    let early = vblank + interval / 2;
    assert_eq!(schedule.commit_target(early), Some(vblank + interval));
    let late = vblank + interval * 5;
    assert_eq!(schedule.target(late), None);
    assert_eq!(schedule.commit_target(late), Some(late + interval));
    assert_eq!(Schedule::default().commit_target(late), None);
}
