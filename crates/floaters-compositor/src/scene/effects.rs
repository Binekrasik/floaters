//! Optional effects that an output suspends while its composition is slow.
//!
//! Backdrop blur is optional: without it a translucent surface still shows its own tint over
//! the unfiltered backdrop. Each native frame reports its render wait, the time from Vulkan
//! submission until the compositor observed the frame's fence. [`SLOW_FRAMES`] consecutive
//! waits of at least half the refresh interval suspend blur on that output, and
//! [`RECOVERY_FRAMES`] consecutive waits under a quarter of it restore it. The long recovery
//! keeps a GPU that is slow only with blur from toggling it every few frames.
use std::time::Duration;

/// Consecutive slow render waits that suspend optional effects.
const SLOW_FRAMES: u32 = 3;
/// Consecutive fast render waits that restore suspended effects.
const RECOVERY_FRAMES: u32 = 120;

#[derive(Debug, Default)]
pub(crate) struct Effects {
    suspended: bool,
    /// Length of the current run of slow waits, or of fast waits while suspended.
    run: u32,
}

impl Effects {
    pub(crate) fn suspended(&self) -> bool {
        self.suspended
    }

    /// Records one frame's render wait at refresh `interval`; returns the new state when it
    /// changes.
    pub(crate) fn observe(&mut self, wait: Duration, interval: Duration) -> Option<bool> {
        let counted = if self.suspended {
            wait < interval / 4
        } else {
            wait >= interval / 2
        };
        self.run = if counted {
            self.run.saturating_add(1)
        } else {
            0
        };
        let threshold = if self.suspended {
            RECOVERY_FRAMES
        } else {
            SLOW_FRAMES
        };
        if self.run < threshold {
            return None;
        }
        self.suspended = !self.suspended;
        self.run = 0;
        Some(self.suspended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_slow_frames_suspend_effects_until_composition_recovers() {
        let interval = Duration::from_micros(6060);
        let slow = interval / 2;
        let middling = interval / 3;
        let fast = interval / 5;
        let mut effects = Effects::default();
        // Isolated slow frames do not suspend anything.
        for wait in [slow, slow, fast, slow, slow, middling] {
            assert_eq!(effects.observe(wait, interval), None);
        }
        assert_eq!(effects.observe(slow, interval), None);
        assert_eq!(effects.observe(slow, interval), None);
        assert_eq!(effects.observe(slow, interval), Some(true));
        assert!(effects.suspended());
        // Recovery needs an unbroken run of fast frames; a middling one restarts it.
        for _ in 1..RECOVERY_FRAMES {
            assert_eq!(effects.observe(fast, interval), None);
        }
        assert_eq!(effects.observe(middling, interval), None);
        for _ in 1..RECOVERY_FRAMES {
            assert_eq!(effects.observe(fast, interval), None);
        }
        assert_eq!(effects.observe(fast, interval), Some(false));
        assert!(!effects.suspended());
    }
}
