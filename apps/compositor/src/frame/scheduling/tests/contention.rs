//! Schedules under GPU contention.
use super::super::*;

fn presented_frames(refresh_hz: u32, pointer_polling: bool) -> u32 {
    let mut schedule = Schedule::default();
    schedule.set_cursor_plane(true);
    let start = Duration::from_secs(1);
    let interval = Duration::from_nanos(1_000_000_000 / u64::from(refresh_hz));
    let turns = refresh_hz * 3;
    let step = Duration::from_micros(125);
    let client_delay = Duration::from_millis(1);
    let cpu = Duration::from_micros(200);
    let mut completion: Option<(Duration, bool)> = None;
    let mut submitted = 0;
    let mut presented = 0;
    schedule.request();
    schedule.submitted();
    schedule.completed(Some(start), Some(interval));

    for turn in 0..=turns {
        let vblank = start + interval * turn;
        if let Some((ready, desktop)) = completion
            && ready <= vblank
        {
            schedule.completed(Some(vblank), Some(interval));
            completion = None;
            presented += u32::from(desktop);
        }
        if turn == turns {
            break;
        }
        let mut committed = false;
        let mut offset = Duration::ZERO;
        while offset < interval {
            let now = vblank + offset;
            if !committed && offset >= client_delay {
                schedule.request();
                committed = true;
            }
            if pointer_polling {
                schedule.request_cursor();
            }
            if schedule.can_render(now) {
                if schedule.desktop_due(now) {
                    let duration = if turn < refresh_hz {
                        cpu
                    } else {
                        match submitted % 4 {
                            0 => interval * 3 / 4,
                            1 => interval / 12,
                            2 => interval / 2,
                            _ => interval / 8,
                        }
                    };
                    assert!(duration + client_delay + step < interval);
                    completion = Some((now + duration, true));
                    schedule.submitted();
                    submitted += 1;
                } else {
                    schedule.cursor_submitted();
                    completion = Some((now, false));
                }
            }
            offset += step;
        }
    }
    presented
}

#[test]
fn variable_gpu_delays_that_fit_a_refresh_preserve_desktop_cadence() {
    let mut results = Vec::new();
    for refresh_hz in [60, 144, 165] {
        for pointer_polling in [false, true] {
            let presented = presented_frames(refresh_hz, pointer_polling);
            eprintln!(
                "{refresh_hz} Hz, pointer={pointer_polling}: {presented}/{} presentations",
                refresh_hz * 3
            );
            results.push((presented, refresh_hz * 3));
        }
    }
    assert!(
        results
            .iter()
            .all(|(presented, expected)| presented == expected)
    );
}
