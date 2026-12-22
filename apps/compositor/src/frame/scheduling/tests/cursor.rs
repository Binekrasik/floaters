//! Hardware cursor deadlines.
use super::super::*;

fn desktop_frames(poll_interval: Option<Duration>, client_delay: Duration) -> u32 {
    let mut schedule = Schedule::default();
    schedule.set_cursor_plane(true);
    let start = Duration::from_secs(1);
    let refresh = Duration::from_nanos(1_000_000_000 / 165);
    schedule.request();
    schedule.submitted();
    schedule.completed(Some(start), Some(refresh));
    let mut frames = 0;
    let step = poll_interval.unwrap_or(Duration::from_micros(125));
    for frame in 0..165 {
        let displayed = start + refresh * frame;
        if schedule.pending() {
            schedule.completed(Some(displayed), Some(refresh));
        }
        let mut client_committed = false;
        let mut offset = Duration::ZERO;
        while offset < refresh {
            let now = displayed + offset;
            if !client_committed && offset >= client_delay {
                schedule.request();
                client_committed = true;
            }
            if poll_interval.is_some() {
                schedule.request_cursor();
            }
            if schedule.can_render(now) {
                if schedule.desktop_due(now) {
                    schedule.submitted();
                    frames += 1;
                } else {
                    schedule.cursor_submitted();
                }
            }
            offset += step;
        }
    }
    frames
}

#[test]
fn high_polling_cursor_preserves_every_165_hz_desktop_refresh() {
    for client_delay in [Duration::ZERO, Duration::from_millis(1)] {
        let idle = desktop_frames(None, client_delay);
        assert_eq!(idle, 165);
        for polling_hz in [2000, 8000] {
            let moving = desktop_frames(
                Some(Duration::from_nanos(1_000_000_000 / polling_hz)),
                client_delay,
            );
            assert_eq!(
                moving, idle,
                "{polling_hz} Hz motion with {client_delay:?} client delay must preserve desktop cadence"
            );
        }
    }
}

#[test]
fn cursor_updates_yield_to_desktop_damage_and_preserve_pending_damage() {
    let mut schedule = Schedule::default();
    schedule.request();
    schedule.submitted();
    let displayed = Duration::from_secs(1);
    schedule.completed(Some(displayed), Some(Duration::from_millis(16)));
    schedule.request();
    assert!(schedule.desktop_due(displayed));
    let deadline = schedule.deadline(displayed).unwrap();
    schedule.request_cursor();
    assert_eq!(schedule.deadline(displayed), Some(deadline));
    assert!(schedule.can_render(displayed));
    schedule.cursor_updated();
    assert_eq!(schedule.deadline(displayed), Some(deadline));
    assert!(schedule.desktop_due(deadline));
    schedule.submitted();
    schedule.request();
    for _ in 0..1000 {
        schedule.request_cursor();
    }
    assert_eq!(schedule.deadline(deadline), None);
    let next_displayed = displayed + Duration::from_millis(16);
    schedule.completed(Some(next_displayed), None);
    let next_deadline = schedule.deadline(next_displayed).unwrap();
    assert_eq!(next_deadline, next_displayed);
    assert!(schedule.desktop_due(next_deadline));
    assert!(schedule.cursor_dirty());
}

#[test]
fn cursor_only_completions_advance_refresh_phase_and_preserve_new_damage() {
    let mut schedule = Schedule::default();
    schedule.set_cursor_plane(true);
    let displayed = Duration::from_secs(1);
    let refresh = Duration::from_millis(16);
    schedule.request();
    schedule.submitted();
    schedule.completed(Some(displayed), Some(refresh));
    schedule.request_cursor();
    let deadline = schedule.deadline(displayed).unwrap();
    assert!(deadline > displayed);
    assert!(!schedule.desktop_due(deadline));
    schedule.cursor_submitted();
    for _ in 0..1000 {
        schedule.request_cursor();
    }
    schedule.request();
    assert_eq!(schedule.deadline(deadline), None);
    let next_displayed = displayed + refresh;
    schedule.completed(Some(next_displayed), None);
    let next_deadline = schedule.deadline(next_displayed).unwrap();
    assert_eq!(next_deadline, next_displayed);
    assert!(schedule.desktop_due(next_deadline));
    assert_eq!(schedule.presentation, Some(next_displayed));
    assert!(schedule.cursor_dirty());
}

#[test]
fn cursor_only_output_returns_to_idle_when_its_position_is_unchanged() {
    let mut schedule = Schedule::default();
    schedule.set_cursor_plane(true);
    schedule.request_cursor();
    assert!(schedule.can_render(Duration::ZERO));
    schedule.cursor_submitted();
    schedule.completed(Some(Duration::from_secs(1)), None);
    assert_eq!(schedule.deadline(Duration::from_secs(1)), None);
    schedule.request_cursor();
    schedule.cursor_updated();
    assert_eq!(schedule.deadline(Duration::from_secs(1)), None);
}

#[test]
fn software_cursor_damage_gets_the_full_remaining_refresh() {
    let mut schedule = Schedule::default();
    let displayed = Duration::from_secs(1);
    schedule.completed(Some(displayed), Some(Duration::from_millis(16)));
    schedule.request_cursor();
    assert!(schedule.desktop_due(displayed));
    schedule.submitted();
    schedule.completed(Some(displayed + Duration::from_millis(16)), None);
    schedule.set_cursor_plane(true);
    let now = displayed + Duration::from_millis(16);
    schedule.request_cursor();
    assert!(!schedule.can_render(now));
    schedule.reset();
    assert!(schedule.desktop_due(now));
}
#[test]
fn submission_capacity_blocks_both_desktop_and_cursor_until_completion() {
    let mut schedule = Schedule::default();
    schedule.completed(
        Some(Duration::from_secs(1)),
        Some(Duration::from_millis(16)),
    );
    schedule.request();
    let now = Duration::from_secs(1);
    schedule.wait_for_capacity();
    schedule.request_cursor();
    assert!(!schedule.can_render(now));
    assert_eq!(schedule.deadline(now + Duration::from_secs(1)), None);
    schedule.capacity_available();
    assert!(schedule.can_render(now));
    schedule.submitted();
    schedule.reset();
    assert!(!schedule.pending());
    assert!(schedule.cursor_dirty());
}
