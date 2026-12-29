//! Tells a hotspot that was turned off from one that failed.
//!
//! `NetworkManager` keeps no trace of a failed activation: the device passes through a state change
//! with a reason and is then merely disconnected. [`Tracker`] remembers the device a hotspot runs on
//! and judges the change that ends it.
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// `NetworkManager` device states the tracker tells apart (`NMDeviceState`).
const UNMANAGED: u32 = 10;
const UNAVAILABLE: u32 = 20;
const DISCONNECTED: u32 = 30;
const ACTIVATED: u32 = 100;
const FAILED: u32 = 120;

/// Reasons for a state change that nobody would call a problem (`NMDeviceStateReason`): sleeping,
/// the connection removed, the user's request, another connection taking the device, and
/// `NetworkManager` quitting, going to sleep, being told to leave the device alone or to turn
/// networking off.
const DELIBERATE: [u32; 11] = [37, 38, 39, 60, 72, 73, 74, 75, 76, 77, 78];
/// Changes without a reason or with an unknown one.
const UNEXPLAINED: [u32; 2] = [0, 1];

/// How long a failure shows once its device could run a hotspot again.
const FAILURE_SHOWN: Duration = Duration::from_secs(60);

/// What the hotspot indicator shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hotspot {
    Starting,
    Active,
    /// It should be running, but failed or is blocked.
    Failed,
}

/// A hotspot `NetworkManager` runs or starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Running {
    /// The active connection's object path, which every start has a new one of.
    pub(super) connection: String,
    /// The device's object path.
    pub(super) device: String,
    pub(super) active: bool,
}

/// Follows the hotspot through readings and device state changes.
///
/// A reading and the state changes that led to it can arrive in either order. After each
/// [`Self::read`], pass the changes that arrived meanwhile to [`Self::device_changed`] and then call
/// [`Self::settle`].
#[derive(Default)]
pub(super) struct Tracker(State);

#[derive(Default)]
enum State {
    #[default]
    Off,
    Running(Running),
    /// It no longer runs, and the change that ended it hasn't been seen.
    Ended(Running),
    Failed {
        /// The run that failed.
        last: Running,
        since: Instant,
    },
}

impl Tracker {
    /// Adopts the hotspot that runs according to `NetworkManager`. `devices` has the state of each
    /// Wi-Fi device.
    pub(super) fn read(
        &mut self,
        running: Option<Running>,
        devices: &HashMap<String, u32>,
        now: Instant,
    ) {
        self.0 = match (running, std::mem::take(&mut self.0)) {
            // `NetworkManager` reports a failure while it still lists the connection.
            (Some(running), State::Failed { last, since })
                if running.connection == last.connection =>
            {
                State::Failed { last, since }
            }
            (Some(running), _) => State::Running(running),
            (None, State::Running(last)) => {
                if devices.contains_key(&last.device) {
                    State::Ended(last)
                } else {
                    State::Failed { last, since: now }
                }
            }
            (None, State::Failed { last, since }) => {
                let blocked = devices
                    .get(&last.device)
                    .is_some_and(|&state| state < DISCONNECTED);
                if blocked || now.saturating_duration_since(since) < FAILURE_SHOWN {
                    State::Failed { last, since }
                } else {
                    State::Off
                }
            }
            (None, state) => state,
        };
    }

    /// Judges a change of `device` to `state` because of `reason`.
    pub(super) fn device_changed(&mut self, device: &str, state: u32, reason: u32, now: Instant) {
        let (State::Running(run) | State::Ended(run)) = &self.0 else {
            return;
        };
        if run.device != device || (DISCONNECTED + 1..=ACTIVATED).contains(&state) {
            return;
        }
        // Losing the device or failing needs no reason; just disconnecting does.
        let explained =
            !UNEXPLAINED.contains(&reason) || matches!(state, UNMANAGED | UNAVAILABLE | FAILED);
        self.0 = if explained && !DELIBERATE.contains(&reason) {
            State::Failed {
                last: run.clone(),
                since: now,
            }
        } else {
            State::Off
        };
    }

    /// Gives up waiting for the change that ended the hotspot.
    pub(super) fn settle(&mut self) {
        if matches!(self.0, State::Ended(_)) {
            self.0 = State::Off;
        }
    }

    /// What to show, or `None` without a hotspot.
    pub(super) fn shown(&self) -> Option<Hotspot> {
        match &self.0 {
            State::Off | State::Ended(_) => None,
            State::Running(Running { active: true, .. }) => Some(Hotspot::Active),
            State::Running(_) => Some(Hotspot::Starting),
            State::Failed { .. } => Some(Hotspot::Failed),
        }
    }

    /// When a failure may stop showing, if that is still ahead.
    pub(super) fn expires(&self, now: Instant) -> Option<Instant> {
        match self.0 {
            State::Failed { since, .. } => {
                Some(since + FAILURE_SHOWN).filter(|&expires| expires > now)
            }
            State::Off | State::Running(_) | State::Ended(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: &str = "/wlan0";
    const USER_REQUESTED: u32 = 39;
    const SHARED_START_FAILED: u32 = 18;
    const DEACTIVATING: u32 = 110;

    fn running(active: bool) -> Running {
        Running {
            connection: "/active/1".to_owned(),
            device: DEVICE.to_owned(),
            active,
        }
    }

    fn devices(state: u32) -> HashMap<String, u32> {
        HashMap::from([(DEVICE.to_owned(), state)])
    }

    /// A tracker of a running hotspot that then ends by `changes`, seen before or after the reading
    /// without it.
    fn ended(changes: &[(u32, u32)], change_first: bool) -> Option<Hotspot> {
        let now = Instant::now();
        let mut tracker = Tracker::default();
        tracker.read(Some(running(true)), &devices(ACTIVATED), now);
        let judge = |tracker: &mut Tracker| {
            for &(state, reason) in changes {
                tracker.device_changed(DEVICE, state, reason, now);
            }
        };
        if change_first {
            judge(&mut tracker);
        }
        tracker.read(None, &devices(DISCONNECTED), now);
        if !change_first {
            judge(&mut tracker);
        }
        tracker.settle();
        tracker.shown()
    }

    #[test]
    fn a_hotspot_starts_and_runs() {
        let now = Instant::now();
        let mut tracker = Tracker::default();
        assert_eq!(tracker.shown(), None);
        tracker.read(Some(running(false)), &devices(50), now);
        assert_eq!(tracker.shown(), Some(Hotspot::Starting));
        // Progress is not the end.
        tracker.device_changed(DEVICE, 70, 0, now);
        assert_eq!(tracker.shown(), Some(Hotspot::Starting));
        tracker.read(Some(running(true)), &devices(ACTIVATED), now);
        assert_eq!(tracker.shown(), Some(Hotspot::Active));
    }

    #[test]
    fn only_failures_and_a_blocked_radio_are_problems_in_either_order() {
        for change_first in [true, false] {
            let ended = |changes: &[(u32, u32)]| ended(changes, change_first);
            assert_eq!(
                ended(&[
                    (DEACTIVATING, USER_REQUESTED),
                    (DISCONNECTED, USER_REQUESTED)
                ]),
                None
            );
            assert_eq!(ended(&[(DISCONNECTED, 60)]), None, "another connection");
            assert_eq!(ended(&[(DISCONNECTED, 0)]), None, "no reason");
            assert_eq!(ended(&[]), None, "no change seen");
            assert_eq!(
                ended(&[(FAILED, SHARED_START_FAILED), (DISCONNECTED, 0)]),
                Some(Hotspot::Failed)
            );
            assert_eq!(ended(&[(FAILED, 0)]), Some(Hotspot::Failed));
            assert_eq!(ended(&[(UNAVAILABLE, 0)]), Some(Hotspot::Failed));
        }
    }

    #[test]
    fn a_failure_shows_for_a_minute_and_as_long_as_the_radio_is_blocked() {
        let start = Instant::now();
        let mut tracker = Tracker::default();
        tracker.read(Some(running(true)), &devices(ACTIVATED), start);
        tracker.device_changed(DEVICE, UNAVAILABLE, 0, start);
        let later = start + FAILURE_SHOWN;
        assert_eq!(tracker.expires(start), Some(later));
        tracker.read(None, &devices(UNAVAILABLE), later);
        assert_eq!(tracker.shown(), Some(Hotspot::Failed), "still blocked");
        assert_eq!(tracker.expires(later), None);
        tracker.read(None, &devices(DISCONNECTED), later);
        assert_eq!(tracker.shown(), None);
    }

    #[test]
    fn starting_again_clears_a_failure_and_other_devices_never_cause_one() {
        let now = Instant::now();
        let mut tracker = Tracker::default();
        tracker.read(Some(running(true)), &devices(ACTIVATED), now);
        tracker.device_changed("/wlan1", FAILED, 0, now);
        assert_eq!(tracker.shown(), Some(Hotspot::Active));
        tracker.read(None, &HashMap::new(), now);
        assert_eq!(tracker.shown(), Some(Hotspot::Failed), "unplugged");
        let again = Running {
            connection: "/active/2".to_owned(),
            ..running(false)
        };
        tracker.read(Some(again), &devices(50), now);
        assert_eq!(tracker.shown(), Some(Hotspot::Starting));
    }

    #[test]
    fn a_failed_hotspot_that_is_still_listed_is_not_a_new_one() {
        let now = Instant::now();
        let mut tracker = Tracker::default();
        tracker.read(Some(running(false)), &devices(50), now);
        tracker.device_changed(DEVICE, FAILED, SHARED_START_FAILED, now);
        for listed in [Some(running(false)), None] {
            tracker.read(listed, &devices(DISCONNECTED), now);
            tracker.settle();
            assert_eq!(tracker.shown(), Some(Hotspot::Failed));
        }
    }
}
