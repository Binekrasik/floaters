//! Bounded desktop-client probes on the event-loop thread, which open the prompt about a window
//! that stopped answering; see [`crate::overlays::prompt`]. Wayland probes belong to shell clients;
//! X11 probes require advertised EWMH ping support.
//!
//! The same timer warns when the compositor runs short of open files and clients start losing
//! their connections. That warning stays until it is dismissed, and an unresponsive window's
//! prompt waits behind it.
use crate::{
    overlays::prompt::PromptKind, runtime::fd_limit::Pressure, state::State, window::WindowSurface,
};
use floaters_core::WindowId;
use smithay::{
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::{Resource, backend::DisconnectReason},
    },
    utils::SERIAL_COUNTER,
};
use std::time::{Duration, Instant};
const INTERVAL: Duration = Duration::from_secs(4);
const TIMEOUT: Duration = Duration::from_secs(5);
const WAIT: Duration = Duration::from_secs(15);

pub(crate) struct Probe {
    pending: Option<(u32, Instant)>,
    checked: Instant,
    snooze: Option<Instant>,
    pub(crate) unresponsive: bool,
}
impl Default for Probe {
    fn default() -> Self {
        Self {
            pending: None,
            checked: Instant::now(),
            snooze: None,
            unresponsive: false,
        }
    }
}
impl Probe {
    fn due(&self, now: Instant) -> bool {
        self.pending.is_none() && now.saturating_duration_since(self.checked) >= INTERVAL
    }
    fn sent(&mut self, serial: u32, now: Instant) {
        self.pending = Some((serial, now));
        self.checked = now;
    }
    pub(crate) fn pong(&mut self, serial: Option<u32>, now: Instant) {
        if self
            .pending
            .is_some_and(|(pending, _)| serial.is_none_or(|serial| pending == serial))
        {
            self.pending = None;
            self.checked = now;
            self.unresponsive = false;
            self.snooze = None;
        }
    }
    fn timed_out(&mut self, now: Instant) {
        self.unresponsive = self
            .pending
            .is_some_and(|(_, sent)| now.saturating_duration_since(sent) >= TIMEOUT);
    }
    pub(crate) fn prompts(&self, now: Instant) -> bool {
        self.unresponsive && self.snooze.is_none_or(|until| now >= until)
    }
    pub(crate) fn wait(&mut self, now: Instant) {
        self.snooze = now.checked_add(WAIT);
    }
}
impl State {
    pub(crate) fn start_responsiveness_checks(&self) -> anyhow::Result<()> {
        self.handle
            .insert_source(
                Timer::from_duration(Duration::from_secs(1)),
                |_, (), state| {
                    state.check_responsiveness(Instant::now());
                    TimeoutAction::ToDuration(Duration::from_secs(1))
                },
            )
            .map_err(|error| error.error)?;
        Ok(())
    }
    pub(crate) fn check_responsiveness(&mut self, now: Instant) {
        let mut wayland_pending = Vec::new();
        for managed in self.windows.values_mut() {
            let probe = &mut managed.probe;
            probe.timed_out(now);
            if !probe.due(now) {
                continue;
            }
            let serial = SERIAL_COUNTER.next_serial();
            let sent = match &managed.surface {
                WindowSurface::Wayland(surface) => surface.client().send_ping(serial).is_ok(),
                WindowSurface::X11 { window, .. } => match window.send_ping(serial.into()) {
                    Ok(supported) => supported,
                    Err(error) => {
                        tracing::debug!(?error, "probe X11 client");
                        false
                    }
                },
            };
            if sent {
                probe.sent(serial.into(), now);
            } else {
                probe.checked = now;
            }
        }
        for managed in self.windows.values() {
            if let WindowSurface::Wayland(surface) = &managed.surface
                && let Some(pending) = managed.probe.pending
            {
                wayland_pending.push((surface.client(), pending));
            }
        }
        for managed in self.windows.values_mut() {
            if let WindowSurface::Wayland(surface) = &managed.surface {
                let client = surface.client();
                if let Some((_, pending)) =
                    wayland_pending.iter().find(|(other, _)| *other == client)
                {
                    managed.probe.pending = Some(*pending);
                    managed.probe.timed_out(now);
                }
            }
        }
        self.refresh_recovery_prompt(now);
        self.check_file_limit();
        self.wake_suspended_effects(now);
    }
    /// Draws a frame on outputs whose suspended blur may return, which an idle output would
    /// otherwise never draw.
    fn wake_suspended_effects(&mut self, now: Instant) {
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                if output.effects.recovery_due(now) {
                    output.schedule.request_damage();
                }
            }
        }
        if let Some(headless) = &mut self.headless {
            for output in &mut headless.outputs {
                if output.effects.recovery_due(now) {
                    output.schedule.request_damage();
                }
            }
        }
    }
    /// Warns once the compositor nears its open-file limit, and again only after the use fell
    /// back below nine tenths of it.
    fn check_file_limit(&mut self) {
        // A warning would hide the logging out screen, and closing apps helps by itself.
        if self.logout.is_some() {
            return;
        }
        match Pressure::now() {
            Pressure::Exhausted if self.file_limit_reported != Pressure::Exhausted => {
                self.file_limit_reported = Pressure::Exhausted;
                tracing::warn!(
                    "the compositor is out of open files; clients may lose their connections"
                );
                self.show_desktop_prompt(PromptKind::FileLimit);
            }
            Pressure::Low => self.file_limit_reported = Pressure::Low,
            Pressure::Exhausted | Pressure::Rising => {}
        }
    }
    /// Disconnects the client that owns window `id`, which takes all of its windows with it.
    pub(crate) fn disconnect_window(&self, id: WindowId) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        match &window.surface {
            WindowSurface::Wayland(surface) => {
                if let Some(client) = surface.wl_surface().client() {
                    self.display
                        .backend_handle()
                        .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                }
            }
            WindowSurface::X11 { window, .. } => {
                if let Err(error) = window.kill() {
                    tracing::warn!(?error, "force quit X11 client");
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timeout_wait_and_matching_pong_control_recovery() {
        let now = Instant::now();
        let mut probe = Probe::default();
        probe.sent(42, now);
        probe.timed_out(now + Duration::from_millis(4999));
        assert!(!probe.prompts(now + TIMEOUT));
        probe.timed_out(now + TIMEOUT);
        assert!(probe.prompts(now + TIMEOUT));
        probe.wait(now + TIMEOUT);
        assert!(!probe.prompts(now + TIMEOUT));
        assert!(probe.prompts(now + TIMEOUT + WAIT));
        probe.pong(Some(41), now + TIMEOUT);
        assert!(probe.unresponsive);
        probe.pong(Some(42), now + TIMEOUT);
        assert!(!probe.prompts(now + TIMEOUT + WAIT));
        assert!(probe.pending.is_none());
    }
}
