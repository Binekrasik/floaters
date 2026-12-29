//! When KMS may be asked whether planes can show an element.
//!
//! Such a test commit changes nothing on screen, but amdgpu first waits for the pending flips of
//! every output when the test changes what a plane shows. The event loop then stands still for up
//! to a refresh, or for as long as a busy GPU takes to finish the frame of such a flip, and input
//! with it. Frames drawn meanwhile are therefore composited unless the planes keep what they show,
//! and the test waits for a frame that starts while no flip is pending.
//!
//! An output that scans a client buffer out makes its tests at once, unless its own flip is
//! pending. Compositing instead would change the format of its primary plane, and the driver waits
//! the same way when such a frame is committed.
use std::time::Duration;

/// How long frames may be composited while tests wait. Outputs that flip all the time leave no
/// better moment, and direct scanout saves more than one wait costs.
const PATIENCE: Duration = Duration::from_millis(250);

/// What an output and its neighbours do when a frame starts.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OutputState {
    /// A flip of the output is pending.
    pub(crate) own_flip: bool,
    /// Another output has a pending flip.
    pub(crate) other_flips: bool,
    /// The output shows a client buffer without composition.
    pub(crate) scanned_out: bool,
}

/// Postponed plane tests of one output.
#[derive(Debug, Default)]
pub(crate) struct PlaneTests {
    postponed_since: Option<Duration>,
}

impl PlaneTests {
    /// Whether a frame that starts at `now` may test planes.
    pub(crate) fn allowed(&self, output: OutputState, now: Duration) -> bool {
        !output.own_flip && (!output.other_flips || output.scanned_out || self.overdue(now))
    }

    /// Records a frame drawn at `now`, and whether it `postponed` a test it was not allowed.
    pub(crate) fn frame_drawn(&mut self, postponed: bool, now: Duration) {
        if postponed {
            self.postponed_since.get_or_insert(now);
        } else {
            self.postponed_since = None;
        }
    }

    /// Whether tests waited long enough. The next frame then starts after the output's pending
    /// flip, so that it can make them.
    pub(crate) fn overdue(&self, now: Duration) -> bool {
        self.postponed_since
            .is_some_and(|since| now.saturating_sub(since) >= PATIENCE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Duration = Duration::from_secs(1);
    const IDLE: OutputState = OutputState {
        own_flip: false,
        other_flips: false,
        scanned_out: false,
    };
    const OWN_FLIP: OutputState = OutputState {
        own_flip: true,
        ..IDLE
    };
    const OTHER_FLIP: OutputState = OutputState {
        other_flips: true,
        ..IDLE
    };

    #[test]
    fn planes_are_tested_only_while_no_flip_is_pending() {
        let tests = PlaneTests::default();
        assert!(tests.allowed(IDLE, NOW));
        assert!(!tests.allowed(OWN_FLIP, NOW));
        assert!(!tests.allowed(OTHER_FLIP, NOW));
    }

    #[test]
    fn direct_scanout_waits_for_its_own_flip_only() {
        let tests = PlaneTests::default();
        let direct = |state| OutputState {
            scanned_out: true,
            ..state
        };
        assert!(tests.allowed(direct(OTHER_FLIP), NOW));
        assert!(!tests.allowed(direct(OWN_FLIP), NOW));
    }

    #[test]
    fn an_output_beside_one_that_always_flips_gets_its_tests_after_a_while() {
        let mut tests = PlaneTests::default();
        let refresh = Duration::from_millis(6);
        let mut tested = Vec::new();
        for frame in 0..200 {
            let now = NOW + refresh * frame;
            let allowed = tests.allowed(OTHER_FLIP, now);
            if allowed {
                tested.push(now);
            }
            tests.frame_drawn(!allowed, now);
        }
        assert!(tested.len() >= 4, "{tested:?}");
        for pair in tested.windows(2) {
            assert!(pair[1].saturating_sub(pair[0]) >= PATIENCE, "{tested:?}");
        }
    }

    #[test]
    fn overdue_tests_still_never_wait_for_the_output_itself() {
        let mut tests = PlaneTests::default();
        tests.frame_drawn(true, NOW);
        assert!(!tests.overdue(NOW));
        let later = NOW + PATIENCE;
        assert!(tests.overdue(later));
        assert!(!tests.allowed(OWN_FLIP, later));
        assert!(tests.allowed(OTHER_FLIP, later));
        tests.frame_drawn(false, later);
        assert!(!tests.overdue(later + PATIENCE));
    }
}
