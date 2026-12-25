//! The network connections, from `NetworkManager` on the system bus, and whether the internet
//! answers through the one in use, on their own thread.
//!
//! [`manager`] reads which connection is in use, the Wi-Fi signal and the hotspot, again on each
//! relevant signal, at most every [`READ_SPACING`]. [`hotspot`] tells a hotspot that failed from
//! one that was turned off. Once connected, and then every [`NetworkCheck::interval`], [`probe`]
//! checks for internet access. A login page is reported when the probe meets one or when
//! `NetworkManager`'s own check does, if that is turned on.
//!
//! Without `NetworkManager` there is nothing to show. A lost bus connection is retried; the thread
//! ends when the service stops.
mod hotspot;
mod manager;
mod probe;

use super::{
    StatusEvent,
    bus::{self, STOP_POLL, Signals},
};
use crate::model::preferences::NetworkCheck;
use async_channel::Receiver;
use async_io::Timer;
use futures_lite::future;
pub(crate) use hotspot::Hotspot;
use hotspot::Tracker;
use manager::{Change, Connectivity, Link, Reader, Reading};
use probe::Outcome;
use std::{
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use zbus::Connection;

/// The least time between two readings, so a burst of signals causes one.
const READ_SPACING: Duration = Duration::from_millis(100);

/// What the network indicators show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Network {
    /// The connection in use, or `None` when there is none.
    pub(crate) connection: Option<Uplink>,
    /// The Wi-Fi hardware, or `None` when there is none.
    pub(crate) wifi: Option<Wifi>,
    /// The hotspot, or `None` while it is off.
    pub(crate) hotspot: Option<Hotspot>,
}

/// The connection in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Uplink {
    pub(crate) medium: Medium,
    pub(crate) access: Access,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Medium {
    /// Ethernet, and whatever else isn't Wi-Fi.
    Wired,
    Wifi,
}

/// Whether a connection leads to the internet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    /// Still connecting, or waiting for the internet to answer.
    Checking,
    Online,
    Offline,
    /// The network wants a login on a page of its own first.
    Portal,
}

/// Wi-Fi hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Wifi {
    /// The connected network's signal, or `None` without one.
    pub(crate) signal: Option<Signal>,
}

/// The strength of a Wi-Fi signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signal {
    Weak,
    Fair,
    Good,
}

impl Signal {
    /// The signal for `NetworkManager`'s strength from 0 to 100.
    fn from_strength(strength: u32) -> Self {
        match strength {
            0..=33 => Self::Weak,
            34..=66 => Self::Fair,
            _ => Self::Good,
        }
    }
}

/// Follows the network until `stop` is set, calling `send` with each change. `check` says how to
/// check for internet access until `settings` has something newer.
pub(crate) fn run(
    send: impl Fn(StatusEvent),
    mut check: NetworkCheck,
    settings: &Receiver<NetworkCheck>,
    stop: &AtomicBool,
) {
    let mut last = None;
    let mut report = |network: Option<Network>| {
        if last != Some(network) {
            last = Some(network);
            send(StatusEvent::Network(network));
        }
    };
    zbus::block_on(bus::stay_connected("network", stop, async || {
        let result = follow(&mut report, &mut check, settings, stop).await;
        if result.is_err() {
            report(None);
        }
        result
    }));
}

/// What woke the loop in [`follow`].
enum Wake {
    Changed(Change),
    Settings(NetworkCheck),
    Probed(Outcome),
    /// Look at the clock and the stop flag.
    Tick,
    /// The bus connection ended.
    Closed,
}

/// Reports the network until `stop` is set, or returns the error that lost the connection.
async fn follow(
    report: &mut impl FnMut(Option<Network>),
    check: &mut NetworkCheck,
    settings: &Receiver<NetworkCheck>,
    stop: &AtomicBool,
) -> zbus::Result<()> {
    let connection = Connection::system().await?;
    let mut signals = manager::subscribe(&connection).await?;
    let mut reader = Reader::default();
    let mut state = State::default();
    // When to read again, and the earliest time to do so because of a signal.
    let mut read_at = Some(Instant::now());
    let mut spaced = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if read_at.is_some_and(|at| at <= now) {
            let reading = signals.during(reader.read(&connection)).await;
            let now = Instant::now();
            spaced = now + READ_SPACING;
            read_at = state
                .adopt(reading, &mut signals, now)
                .then_some(spaced)
                .or_else(|| state.hotspot.expires(now));
        }
        state.start_due_check(check, Instant::now());
        report(state.network());
        let now = Instant::now();
        let deadline = [read_at, state.next_check]
            .into_iter()
            .flatten()
            .fold(now + STOP_POLL, Instant::min);
        match wait(&mut signals, settings, &mut state.probe, deadline).await {
            Wake::Changed(change) => {
                if state.note(change, Instant::now()) {
                    read_at = Some(read_at.map_or(spaced, |at| at.min(spaced)));
                }
            }
            Wake::Settings(changed) => {
                if *check != changed {
                    *check = changed;
                    state.check_now(Instant::now());
                }
            }
            Wake::Probed(outcome) => {
                let access = state.judge(outcome, &connection, &mut signals).await;
                state.probe = None;
                state.access = access;
                state.next_check = Some(Instant::now() + check.interval);
            }
            Wake::Tick => {}
            Wake::Closed => return Err(bus::closed()),
        }
    }
    Ok(())
}

/// Waits for the first thing to act on, until `deadline`.
async fn wait(
    signals: &mut Signals<Change>,
    settings: &Receiver<NetworkCheck>,
    probe: &mut Option<Probe>,
    deadline: Instant,
) -> Wake {
    let signalled = async { signals.next().await.map_or(Wake::Closed, Wake::Changed) };
    let changed = async {
        match settings.recv().await {
            Ok(check) => Wake::Settings(check),
            // The UI is gone, and `stop` follows.
            Err(_) => future::pending().await,
        }
    };
    let probed = async {
        match probe {
            Some(probe) => Wake::Probed(probe.as_mut().await),
            None => future::pending().await,
        }
    };
    let tick = async {
        Timer::at(deadline).await;
        Wake::Tick
    };
    future::or(probed, future::or(signalled, future::or(changed, tick))).await
}

/// A check for internet access under way.
type Probe = Pin<Box<dyn Future<Output = Outcome>>>;

/// The worker's knowledge between two events.
struct State {
    /// `None` while `NetworkManager` doesn't run.
    reading: Option<Reading>,
    hotspot: Tracker,
    /// What the last finished check found; [`Access::Checking`] before the first one.
    access: Access,
    probe: Option<Probe>,
    /// When to check for internet access; `None` without a connection or during a check.
    next_check: Option<Instant>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            reading: None,
            hotspot: Tracker::default(),
            access: Access::Checking,
            probe: None,
            next_check: None,
        }
    }
}

impl State {
    /// Takes over `reading` and the signals that arrived with it. Returns whether one of them calls
    /// for another reading.
    fn adopt(
        &mut self,
        reading: Option<Reading>,
        signals: &mut Signals<Change>,
        now: Instant,
    ) -> bool {
        match &reading {
            Some(reading) => {
                self.hotspot
                    .read(reading.hotspot.clone(), &reading.wifi_devices, now);
            }
            None => self.hotspot = Tracker::default(),
        }
        let old = std::mem::replace(&mut self.reading, reading);
        self.follow_link(old.as_ref(), now);
        let mut again = false;
        for change in signals.take_waiting() {
            again |= self.note(change, now);
        }
        self.hotspot.settle();
        again
    }

    fn link(&self) -> Option<&Link> {
        self.reading.as_ref()?.link.as_ref()
    }

    /// Checks a new connection at once, and one that `NetworkManager` found out something about.
    fn follow_link(&mut self, old: Option<&Reading>, now: Instant) {
        let connectivity = |reading: Option<&Reading>| reading.map(|reading| reading.connectivity);
        let was = connectivity(old);
        let is = connectivity(self.reading.as_ref());
        if self.link() != old.and_then(|reading| reading.link.as_ref()) {
            self.access = Access::Checking;
            self.check_now(now);
        } else if was != is {
            match (is, self.access) {
                (Some(Connectivity::Portal), _) if self.probe.is_none() => {
                    self.access = Access::Portal;
                }
                (Some(Connectivity::Full), Access::Offline | Access::Portal)
                | (_, Access::Portal) => self.check_now(now),
                _ => {}
            }
        }
    }

    /// Makes a check of the current connection due, in place of one under way.
    fn check_now(&mut self, now: Instant) {
        self.probe = None;
        self.next_check = self.link().filter(|link| link.connected).map(|_| now);
    }

    fn start_due_check(&mut self, check: &NetworkCheck, now: Instant) {
        if self.next_check.is_some_and(|at| at <= now) {
            self.next_check = None;
            self.probe = Some(Box::pin(probe::run(check.clone())));
        }
    }

    /// Records `change` and returns whether it calls for a new reading.
    fn note(&mut self, change: Change, now: Instant) -> bool {
        match change {
            Change::Any => true,
            Change::Strength { access_point } => self
                .reading
                .as_ref()
                .is_some_and(|reading| reading.access_point.as_ref() == Some(&access_point)),
            Change::Device {
                device,
                state,
                reason,
            } => {
                self.hotspot.device_changed(&device, state, reason, now);
                true
            }
        }
    }

    /// What `outcome` means together with what `NetworkManager` found.
    async fn judge(
        &self,
        outcome: Outcome,
        connection: &Connection,
        signals: &mut Signals<Change>,
    ) -> Access {
        let found = self
            .reading
            .as_ref()
            .map_or(Connectivity::Unknown, |reading| reading.connectivity);
        match (outcome, found) {
            // Some login pages let echo requests through, but the finding can also be old.
            (Outcome::Online, Connectivity::Portal) => {
                match signals
                    .during(manager::check_connectivity(connection))
                    .await
                {
                    Some(Connectivity::Portal) => Access::Portal,
                    _ => Access::Online,
                }
            }
            (Outcome::Portal, _) | (_, Connectivity::Portal) => Access::Portal,
            // A check that can't be made is no sign of a problem.
            (Outcome::Online, _)
            | (Outcome::NotPermitted, Connectivity::Full | Connectivity::Unknown) => Access::Online,
            (Outcome::Offline, _) | (Outcome::NotPermitted, Connectivity::Limited) => {
                Access::Offline
            }
        }
    }

    fn network(&self) -> Option<Network> {
        let reading = self.reading.as_ref()?;
        let access = if self.probe.is_some() {
            Access::Checking
        } else {
            self.access
        };
        Some(Network {
            connection: reading.link.as_ref().map(|link| Uplink {
                medium: link.medium,
                access,
            }),
            wifi: reading.wifi,
            hotspot: self.hotspot.shown(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_have_three_strengths() {
        for (strength, signal) in [
            (0, Signal::Weak),
            (33, Signal::Weak),
            (34, Signal::Fair),
            (66, Signal::Fair),
            (67, Signal::Good),
            (100, Signal::Good),
        ] {
            assert_eq!(Signal::from_strength(strength), signal, "{strength}");
        }
    }
}
