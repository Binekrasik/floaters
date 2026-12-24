//! Bounded desktop-client probes and a compositor-owned recovery prompt, on the event-loop thread.
//! Wayland probes belong to shell clients; X11 probes require advertised EWMH ping support.
//!
//! The same prompt warns, with a single OK button, when the compositor runs short of open files
//! and clients start losing their connections. That warning stays until it is dismissed, and an
//! unresponsive window's prompt waits behind it.
//!
//! It also asks before Ctrl+Alt+Delete or Ctrl+Alt+Escape ends the session; see
//! [`crate::runtime::lifecycle`].
use crate::{runtime::fd_limit::Pressure, state::State, window::WindowSurface};
use floaters_core::{OutputId, Rect, WindowId};
use smithay::{
    backend::{
        allocator::Fourcc,
        input::ButtonState,
        renderer::element::{
            Kind,
            texture::{TextureBuffer, TextureRenderElement},
        },
    },
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::{Resource, backend::DisconnectReason},
    },
    utils::{SERIAL_COUNTER, Transform},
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
    fn prompts(&self, now: Instant) -> bool {
        self.unresponsive && self.snooze.is_none_or(|until| now >= until)
    }
    fn wait(&mut self, now: Instant) {
        self.snooze = now.checked_add(WAIT);
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    /// Wait for an unresponsive window, acknowledge a warning or stay in the session.
    Dismiss,
    /// Force an unresponsive window to quit, or end the session.
    Confirm,
}
/// What the prompt is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptKind {
    /// The focused window's application stopped answering.
    Unresponsive(WindowId),
    /// The compositor came within [`crate::runtime::fd_limit::RESERVE`] descriptors of its limit.
    FileLimit,
    /// The user pressed the exit shortcut.
    Exit,
}
pub(crate) struct Prompt {
    pub(crate) kind: PromptKind,
    /// The output the prompt is centred on.
    pub(crate) output: OutputId,
    pub(crate) rect: Rect,
    title: String,
    texture: Option<TextureBuffer<floaters_vulkan::VulkanTexture>>,
    pressed: Option<Choice>,
}
/// The dialog's left button: "Wait" for an unresponsive window, "Cancel" for an exit.
const LEFT_BUTTON: (usize, usize) = (160, 280);
/// The dialog's right button: "Force quit" for an unresponsive window, "OK" for a warning and
/// "Exit" for an exit.
const RIGHT_BUTTON: (usize, usize) = (296, 424);
impl Prompt {
    fn choice(&self, x: f64, y: f64) -> Option<Choice> {
        if !self.rect.contains(x, y) {
            return None;
        }
        let x = (x - f64::from(self.rect.x())) * 440.0 / f64::from(self.rect.width());
        let y = (y - f64::from(self.rect.y())) * 156.0 / f64::from(self.rect.height());
        #[expect(clippy::cast_precision_loss, reason = "button edges are below 440")]
        let [left, right] = [LEFT_BUTTON, RIGHT_BUTTON]
            .map(|button| (button.0 as f64..button.1 as f64).contains(&x));
        if !(100.0..140.0).contains(&y) {
            return None;
        }
        match self.kind {
            PromptKind::Unresponsive(_) | PromptKind::Exit if left => Some(Choice::Dismiss),
            PromptKind::Unresponsive(_) | PromptKind::Exit if right => Some(Choice::Confirm),
            PromptKind::FileLimit if right => Some(Choice::Dismiss),
            _ => None,
        }
    }
    fn pixels(&self, font: Option<&ab_glyph::FontArc>) -> Vec<u8> {
        use crate::overlays::text::DialogButton;
        let button = |(left, right), label, destructive| DialogButton {
            label,
            left,
            right,
            destructive,
        };
        let (headline, detail, buttons) = match self.kind {
            PromptKind::Unresponsive(_) => (
                "Application is not responding",
                "You can wait or force it to quit.",
                vec![
                    button(LEFT_BUTTON, "Wait", false),
                    button(RIGHT_BUTTON, "Force quit", true),
                ],
            ),
            PromptKind::FileLimit => (
                "Out of open files",
                "Some apps may have lost their windows.",
                vec![button(RIGHT_BUTTON, "OK", false)],
            ),
            PromptKind::Exit => (
                "Press Enter to exit",
                "This closes all apps. Unsaved work will be lost.",
                vec![
                    button(LEFT_BUTTON, "Cancel", false),
                    button(RIGHT_BUTTON, "Exit", true),
                ],
            ),
        };
        crate::overlays::text::dialog_pixels(font, &self.title, headline, detail, &buttons)
    }
    pub(crate) fn element(
        &mut self,
        renderer: &mut floaters_vulkan::VulkanRenderer,
        font: Option<&ab_glyph::FontArc>,
        origin: (i32, i32),
    ) -> Option<crate::scene::SceneElement> {
        if self.texture.is_none() {
            let pixels = self.pixels(font);
            match TextureBuffer::from_memory(
                renderer,
                &pixels,
                Fourcc::Argb8888,
                (440, 156),
                false,
                1,
                Transform::Normal,
                None,
            ) {
                Ok(texture) => self.texture = Some(texture),
                Err(error) => tracing::warn!(?error, "upload recovery prompt"),
            }
        }
        self.texture.as_ref().map(|texture| {
            TextureRenderElement::from_texture_buffer(
                (
                    f64::from(self.rect.x()) - f64::from(origin.0),
                    f64::from(self.rect.y()) - f64::from(origin.1),
                ),
                texture,
                None,
                None,
                Some(
                    (
                        i32::try_from(self.rect.width()).expect("prompt width"),
                        i32::try_from(self.rect.height()).expect("prompt height"),
                    )
                        .into(),
                ),
                Kind::Unspecified,
            )
            .into()
        })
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
    /// Where a prompt about the whole desktop goes: the output in use, or the primary one.
    fn desktop_prompt_place(&self) -> Option<(OutputId, Rect)> {
        [self.shortcut_output(), self.policy.primary_output()]
            .into_iter()
            .flatten()
            .find_map(|output| Some((output, self.prompt_rect(output)?)))
    }
    /// Shows a prompt about the whole desktop; `false` when no output can show it.
    fn show_desktop_prompt(&mut self, kind: PromptKind) -> bool {
        let Some((output, rect)) = self.desktop_prompt_place() else {
            return false;
        };
        self.show_prompt(Some(Prompt {
            kind,
            output,
            rect,
            title: "Floaters".to_owned(),
            texture: None,
            pressed: None,
        }));
        true
    }
    /// Asks whether to end the session; `false` when no output can show the question.
    pub(crate) fn show_exit_prompt(&mut self) -> bool {
        if self.exit_prompt_open() {
            return true;
        }
        self.cancel_screenshot();
        self.finish_keyboard_layout(false);
        self.show_desktop_prompt(PromptKind::Exit)
    }
    pub(crate) fn exit_prompt_open(&self) -> bool {
        self.recovery_prompt
            .as_ref()
            .is_some_and(|prompt| prompt.kind == PromptKind::Exit)
    }
    /// The prompt's rectangle, centred on `output`.
    fn prompt_rect(&self, output: OutputId) -> Option<Rect> {
        let area = self.policy.output_bounds(output)?;
        Rect::new(
            area.x()
                .saturating_add(i32::try_from(area.width().saturating_sub(440) / 2).ok()?),
            area.y()
                .saturating_add(i32::try_from(area.height().saturating_sub(156) / 2).ok()?),
            area.width().min(440),
            area.height().min(156),
        )
        .ok()
    }
    /// Replaces the prompt, taking input from the desktop while one shows.
    fn show_prompt(&mut self, prompt: Option<Prompt>) {
        self.recovery_prompt = prompt;
        if self.recovery_prompt.is_some() {
            self.finish_switcher(false);
            self.dismiss_overview();
            // On a locked session the pointer belongs to the lock screen above the prompt.
            if !self.is_locked() {
                self.cancel_pointer_input();
            }
        }
        self.reconcile_focus();
        if self.recovery_prompt.is_none() {
            self.motion(self.pointer_location, self.clock.now().as_millis());
        }
        self.request_redraw();
    }
    pub(crate) fn refresh_recovery_prompt(&mut self, now: Instant) {
        if let Some(prompt) = &self.recovery_prompt
            && matches!(prompt.kind, PromptKind::FileLimit | PromptKind::Exit)
        {
            // These stay until answered, so they follow their output and leave one that is gone.
            let place = self
                .prompt_rect(prompt.output)
                .map(|rect| (prompt.output, rect))
                .or_else(|| self.desktop_prompt_place());
            if let Some((output, rect)) = place
                && (output, rect) != (prompt.output, prompt.rect)
                && let Some(prompt) = &mut self.recovery_prompt
            {
                prompt.output = output;
                prompt.rect = rect;
                prompt.pressed = None;
                self.request_redraw();
            }
            return;
        }
        let candidate = self.policy.focused().filter(|id| {
            self.policy.is_visible(*id)
                && self
                    .windows
                    .get(id)
                    .is_some_and(|window| window.probe.prompts(now))
        });
        let next = candidate.and_then(|id| {
            let output = self.policy.window(id)?.output();
            Some((id, output, self.prompt_rect(output)?))
        });
        if let (Some((id, output, rect)), Some(prompt)) = (next, self.recovery_prompt.as_mut())
            && prompt.kind == PromptKind::Unresponsive(id)
        {
            if prompt.rect != rect {
                prompt.output = output;
                prompt.rect = rect;
                prompt.pressed = None;
                self.request_redraw();
            }
            return;
        }
        if next.is_none() && self.recovery_prompt.is_none() {
            return;
        }
        let prompt = next.map(|(id, output, rect)| Prompt {
            kind: PromptKind::Unresponsive(id),
            output,
            rect,
            title: self
                .windows
                .get(&id)
                .map(|window| window.surface.metadata().0)
                .unwrap_or_default(),
            texture: None,
            pressed: None,
        });
        self.show_prompt(prompt);
    }
    /// Closes the prompt: an unresponsive window gets more time, a warning is acknowledged, and
    /// the session goes on.
    pub(crate) fn recovery_wait(&mut self) {
        if let Some(prompt) = self.recovery_prompt.take() {
            match prompt.kind {
                PromptKind::Unresponsive(id) => {
                    if let Some(window) = self.windows.get_mut(&id) {
                        window.probe.wait(Instant::now());
                    }
                }
                // A window that stopped answering meanwhile gets its prompt now.
                PromptKind::FileLimit | PromptKind::Exit => {
                    self.refresh_recovery_prompt(Instant::now());
                }
            }
            self.reconcile_focus();
            self.motion(self.pointer_location, self.clock.now().as_millis());
            self.request_redraw();
        }
    }
    pub(crate) fn recovery_button(&mut self, button: u32, state: ButtonState) -> bool {
        let Some(prompt) = &mut self.recovery_prompt else {
            return false;
        };
        if button != 0x110 {
            return true;
        }
        let choice = prompt.choice(self.pointer_location.x, self.pointer_location.y);
        if state == ButtonState::Pressed {
            prompt.pressed = choice;
            return true;
        }
        let pressed = prompt.pressed.take();
        if choice.is_none() || choice != pressed {
            return true;
        }
        let kind = prompt.kind;
        if choice == Some(Choice::Confirm) && kind == PromptKind::Exit {
            self.confirm_exit();
            return true;
        }
        if choice == Some(Choice::Confirm)
            && let PromptKind::Unresponsive(id) = kind
            && let Some(window) = self.windows.get(&id)
        {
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
        self.recovery_wait();
        true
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
