//! Optional effects that an output suspends while its composition is slow.
//!
//! Live backdrop blur and window shadows are optional: while they are suspended, blurred
//! surfaces show recent captures of their backdrop (see [`super::blur`]) and windows draw
//! without shadows. Each native frame reports its render wait, the time from Vulkan
//! submission until the compositor observed the frame's fence; it includes time spent queued
//! behind other applications' GPU work. [`SLOW_FRAMES`] consecutive waits of at least three
//! quarters of the refresh interval suspend the effects on that output.
//!
//! Blur returns once no frame waited half the interval or more for the output's recovery time.
//! The time counts whether or not frames are drawn, so an idle desktop gets its blur back too:
//! [`Effects::recovery_due`] tells the caller when a frame would restore it. The recovery time
//! starts at [`RECOVERY`] and doubles, up to [`MAX_RECOVERY`], whenever composition turns slow
//! again within [`RELAPSE`] of blur returning, so a GPU that is slow only with blur doesn't
//! toggle it every few seconds.
use std::time::{Duration, Instant};

/// Consecutive slow render waits that suspend optional effects.
const SLOW_FRAMES: u32 = 8;
/// Time without a slow frame before suspended effects return.
const RECOVERY: Duration = Duration::from_secs(2);
/// The longest recovery time after repeated relapses.
const MAX_RECOVERY: Duration = Duration::from_secs(32);
/// A suspension this soon after effects returned doubles the next recovery time.
const RELAPSE: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) struct Effects {
    suspended: bool,
    /// Length of the current run of slow waits while effects are on.
    run: u32,
    /// The last frame that waited half the interval or more while suspended.
    last_slow: Option<Instant>,
    /// When effects last returned.
    restored: Option<Instant>,
    /// The current suspension's recovery time.
    recovery: Duration,
}

impl Default for Effects {
    fn default() -> Self {
        Self {
            suspended: false,
            run: 0,
            last_slow: None,
            restored: None,
            recovery: RECOVERY,
        }
    }
}

impl Effects {
    pub(crate) fn suspended(&self) -> bool {
        self.suspended
    }

    /// Whether suspended effects would return with the next frame drawn at `now`.
    pub(crate) fn recovery_due(&self, now: Instant) -> bool {
        self.suspended
            && self
                .last_slow
                .is_none_or(|slow| now.saturating_duration_since(slow) >= self.recovery)
    }

    /// Records one frame's render wait at refresh `interval`, observed at `now`; returns the new
    /// state when it changes.
    pub(crate) fn observe(
        &mut self,
        wait: Duration,
        interval: Duration,
        now: Instant,
    ) -> Option<bool> {
        if self.suspended {
            if wait >= interval / 2 {
                self.last_slow = Some(now);
            }
            if !self.recovery_due(now) {
                return None;
            }
            self.suspended = false;
            self.restored = Some(now);
            return Some(false);
        }
        self.run = if wait >= interval * 3 / 4 {
            self.run.saturating_add(1)
        } else {
            0
        };
        if self.run < SLOW_FRAMES {
            return None;
        }
        let relapsed = self
            .restored
            .is_some_and(|restored| now.saturating_duration_since(restored) < RELAPSE);
        self.recovery = if relapsed {
            self.recovery.saturating_mul(2).min(MAX_RECOVERY)
        } else {
            RECOVERY
        };
        self.suspended = true;
        self.run = 0;
        self.last_slow = Some(now);
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_micros(6060);
    const SLOW: Duration = Duration::from_micros(4545);
    const MIDDLING: Duration = Duration::from_micros(3030);
    const FAST: Duration = Duration::from_micros(1000);

    /// Feeds `count` frames of `wait`, one per interval from `*now`, and returns the last change.
    fn frames(
        effects: &mut Effects,
        wait: Duration,
        count: u32,
        now: &mut Instant,
    ) -> Option<bool> {
        let mut change = None;
        for _ in 0..count {
            *now += INTERVAL;
            change = effects.observe(wait, INTERVAL, *now).or(change);
        }
        change
    }

    #[test]
    fn sustained_slow_frames_suspend_effects_until_composition_recovers() {
        let mut now = Instant::now();
        let mut effects = Effects::default();
        // Shorter slow runs and middling frames don't suspend anything.
        assert_eq!(frames(&mut effects, SLOW, SLOW_FRAMES - 1, &mut now), None);
        assert_eq!(frames(&mut effects, MIDDLING, 1, &mut now), None);
        assert_eq!(frames(&mut effects, SLOW, SLOW_FRAMES - 1, &mut now), None);
        assert_eq!(frames(&mut effects, SLOW, 1, &mut now), Some(true));
        assert!(effects.suspended());
        // A middling frame while suspended restarts the quiet time.
        assert_eq!(frames(&mut effects, FAST, 200, &mut now), None);
        assert_eq!(frames(&mut effects, MIDDLING, 1, &mut now), None);
        let slow_at = now;
        assert!(!effects.recovery_due(slow_at + RECOVERY.saturating_sub(INTERVAL)));
        assert!(effects.recovery_due(slow_at + RECOVERY));
        // An idle output restores with its first frame after the quiet time.
        now = slow_at + RECOVERY;
        assert_eq!(effects.observe(FAST, INTERVAL, now), Some(false));
        assert!(!effects.suspended());
    }

    #[test]
    fn relapses_double_the_recovery_time_up_to_its_bound() {
        let mut now = Instant::now();
        let mut effects = Effects::default();
        let mut expected = RECOVERY;
        for _ in 0..8 {
            assert_eq!(
                frames(&mut effects, SLOW, SLOW_FRAMES, &mut now),
                Some(true)
            );
            assert_eq!(effects.recovery, expected);
            now += expected;
            assert_eq!(effects.observe(FAST, INTERVAL, now), Some(false));
            expected = (expected * 2).min(MAX_RECOVERY);
        }
        // A slow spell long after blur returned starts over at the shortest recovery.
        now += RELAPSE;
        assert_eq!(
            frames(&mut effects, SLOW, SLOW_FRAMES, &mut now),
            Some(true)
        );
        assert_eq!(effects.recovery, RECOVERY);
    }
}
