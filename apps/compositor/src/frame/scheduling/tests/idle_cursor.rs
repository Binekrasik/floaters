//! Cursor motion while no window draws.
use super::super::*;

fn presented_desktop() -> (Schedule, Duration, Duration) {
    let mut schedule = Schedule::default();
    let displayed = Duration::from_secs(1);
    let interval = Duration::from_millis(16);
    schedule.request();
    schedule.submitted();
    schedule.set_cursor_plane(true);
    schedule.completed(Some(displayed), Some(interval));
    (schedule, displayed, interval)
}

#[test]
fn cursor_on_an_idle_desktop_is_due_without_a_repaint_timer() {
    let (mut schedule, displayed, interval) = presented_desktop();
    // Past the phase horizon the refresh phase is unknown, so the first motion goes at once.
    let now = displayed + Duration::from_secs(10);
    schedule.request_cursor();
    assert!(schedule.can_render(now));
    schedule.cursor_submitted();
    let next = now + interval;
    schedule.completed(Some(next), Some(interval));
    // Its completion restores the phase, and later motion waits for the commit point.
    schedule.request_cursor();
    let at = schedule.deadline(next).expect("cursor deadline");
    assert_eq!(at, (next + interval).saturating_sub(schedule.commit_lead()));
    assert!(schedule.can_render(at));
    schedule.cursor_updated();
    assert_eq!(schedule.deadline(at), None);
}

#[test]
fn cursor_commits_keep_their_phase_however_long_the_desktop_idles() {
    let (mut schedule, displayed, interval) = presented_desktop();
    let lead = schedule.commit_lead();
    let mut vblank = displayed;
    for _ in 0..20 {
        schedule.request_cursor();
        let at = schedule.deadline(vblank).expect("cursor deadline");
        assert_eq!(at, (vblank + interval).saturating_sub(lead));
        schedule.cursor_submitted();
        vblank += interval;
        schedule.completed(Some(vblank), None);
    }
}

#[test]
fn overdue_cursor_work_keeps_its_phase_at_the_next_refresh() {
    let (mut schedule, displayed, interval) = presented_desktop();
    schedule.request_cursor();
    let deadline = schedule.deadline(displayed).unwrap();
    // Woken within the lead of the refresh, the cursor goes at once.
    let late = deadline + Duration::from_micros(500);
    assert!(schedule.can_render(late));
    assert_eq!(schedule.deadline(late), Some(deadline));
    // Woken after the refresh, committing at once would show no sooner than waiting.
    let missed = displayed + interval + Duration::from_millis(1);
    assert!(!schedule.can_render(missed));
    assert_eq!(schedule.deadline(missed), Some(deadline + interval));
}

#[test]
fn cursor_on_an_active_desktop_leaves_time_for_client_damage() {
    let (mut schedule, displayed, _) = presented_desktop();
    let now = displayed + Duration::from_millis(1);
    schedule.request_cursor();
    let deadline = schedule.deadline(now).unwrap();
    assert!(deadline > now);
    assert!(!schedule.can_render(now));
    schedule.request();
    assert!(schedule.desktop_due(now + Duration::from_millis(1)));
}
