//! Secure mode and the `floaters_prompt_v1` protocol.
//!
//! floaters-warden makes a layer surface a prompt with `get_prompt` and asks to show it with
//! `present`. While a prompt is active the compositor runs in secure mode: every output draws
//! only the compositor's own cursor, the prompt surface and an opaque backdrop, every client
//! loses keyboard and pointer focus, and all input goes to the prompt. Only VT switching and
//! keyboard layout switching stay available. Secure mode outlives a destroyed prompt by
//! [`LINGER`], so a prompt that moves to its next step doesn't flash the desktop.
//!
//! Prompt surfaces never take part in normal layer stacking, focus or hit testing, active or
//! not; [`is_prompt_surface`] marks them. The layer map still sizes them and, since prompts
//! carry no anchors, centers them on their output.
use crate::protocol::{ClientState, Role, State};
use floaters_core::OutputId;
use floaters_protocols::server::{
    floaters_prompt_manager_v1::{self, FloatersPromptManagerV1},
    floaters_prompt_v1::{self, FloatersPromptV1},
};
use smithay::{
    backend::renderer::element::solid::SolidColorBuffer,
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId, protocol::wl_surface::WlSurface,
        },
    },
    wayland::{
        compositor::{get_role, with_states},
        shell::wlr_layer::LAYER_SURFACE_ROLE,
    },
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// How long secure mode waits for the next prompt after the active one is destroyed.
pub(crate) const LINGER: Duration = Duration::from_millis(300);
/// How often the active prompt is pinged.
const PING_INTERVAL: Duration = Duration::from_secs(2);
/// How long the warden may leave pings unanswered before its prompt is closed.
const UNRESPONSIVE: Duration = Duration::from_secs(5);
/// What secure mode draws behind the prompt, in premultiplied RGBA.
const BACKDROP: [f32; 4] = [0.035, 0.04, 0.055, 1.0];

/// Marks a surface that was made a prompt. It stays out of normal stacking for good.
struct PromptMarker;

/// Whether `surface` was made a prompt.
pub(crate) fn is_prompt_surface(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states.data_map.get::<PromptMarker>().is_some()
    })
}

struct Active {
    prompt: FloatersPromptV1,
    surface: WlSurface,
    serial: u32,
    last_pong: Instant,
}

/// The state of secure mode.
#[derive(Default)]
pub(crate) struct SecureMode {
    active: Option<Active>,
    /// Keeps secure mode on for [`LINGER`] after the active prompt went away.
    linger: Option<RegistrationToken>,
    ping: Option<RegistrationToken>,
    backdrops: HashMap<OutputId, SolidColorBuffer>,
}

impl SecureMode {
    /// Whether secure mode is on.
    pub(crate) fn is_active(&self) -> bool {
        self.active.is_some() || self.linger.is_some()
    }

    /// The prompt surface that receives input and is drawn.
    pub(crate) fn surface(&self) -> Option<&WlSurface> {
        self.active.as_ref().map(|active| &active.surface)
    }

    /// What the scene draws while secure mode is on.
    pub(crate) fn scene(&mut self) -> Option<SecureScene<'_>> {
        if !self.is_active() {
            return None;
        }
        Some(SecureScene {
            prompt: self.active.as_ref().map(|active| active.surface.clone()),
            backdrops: &mut self.backdrops,
        })
    }
}

/// The scene's view of secure mode.
pub(crate) struct SecureScene<'a> {
    /// The prompt surface, absent while secure mode lingers.
    pub(crate) prompt: Option<WlSurface>,
    backdrops: &'a mut HashMap<OutputId, SolidColorBuffer>,
}

impl SecureScene<'_> {
    /// The backdrop buffer for an output of `size`, kept across frames so damage tracking sees
    /// one unchanging element.
    pub(crate) fn backdrop(&mut self, output: OutputId, size: (i32, i32)) -> &SolidColorBuffer {
        let buffer = self
            .backdrops
            .entry(output)
            .or_insert_with(|| SolidColorBuffer::new(size, BACKDROP));
        buffer.update(size, BACKDROP);
        buffer
    }
}

/// Advertises the prompt manager to the warden's connection only.
pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, FloatersPromptManagerV1, _>(1, ());
}

impl GlobalDispatch<FloatersPromptManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<FloatersPromptManagerV1>,
        _global: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _global: &()) -> bool {
        client
            .get_data::<ClientState>()
            .is_some_and(|data| data.role() == Role::Prompter)
    }
}

impl Dispatch<FloatersPromptManagerV1, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        manager: &FloatersPromptManagerV1,
        request: floaters_prompt_manager_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let floaters_prompt_manager_v1::Request::GetPrompt { id, surface } = request else {
            return;
        };
        // Initialize the new object before any error, so the backend has data for it.
        let prompt = data_init.init(id, surface.downgrade());
        if get_role(&surface) != Some(LAYER_SURFACE_ROLE) {
            manager.post_error(
                floaters_prompt_manager_v1::Error::Role,
                "the surface has no layer-surface role",
            );
            return;
        }
        let fresh = with_states(&surface, |states| {
            states
                .data_map
                .insert_if_missing_threadsafe(|| PromptMarker)
        });
        if !fresh {
            manager.post_error(
                floaters_prompt_manager_v1::Error::AlreadyConstructed,
                "the surface already has a prompt object",
            );
            return;
        }
        tracing::debug!(prompt = ?prompt.id(), "prompt object created");
    }
}

impl Dispatch<FloatersPromptV1, smithay::reexports::wayland_server::Weak<WlSurface>> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        prompt: &FloatersPromptV1,
        request: floaters_prompt_v1::Request,
        surface: &smithay::reexports::wayland_server::Weak<WlSurface>,
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            floaters_prompt_v1::Request::Present => {
                let Ok(surface) = surface.upgrade() else {
                    return;
                };
                state.activate_prompt(prompt, surface);
            }
            floaters_prompt_v1::Request::Pong { serial } => {
                if let Some(active) = &mut state.secure.active
                    && active.prompt == *prompt
                    && active.serial == serial
                {
                    active.last_pong = Instant::now();
                }
            }
            floaters_prompt_v1::Request::SetContext {
                parent,
                activation_token,
                requester_pid,
            } => {
                tracing::debug!(
                    parent,
                    has_token = !activation_token.is_empty(),
                    requester_pid,
                    "prompt context"
                );
            }
            floaters_prompt_v1::Request::SetSummary {
                title, app_name, ..
            } => {
                tracing::info!(title, app_name, "prompt summary");
            }
            floaters_prompt_v1::Request::Destroy => state.end_prompt(prompt),
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        prompt: &FloatersPromptV1,
        _data: &smithay::reexports::wayland_server::Weak<WlSurface>,
    ) {
        state.end_prompt(prompt);
    }
}

impl State {
    /// Shows `prompt` and enters secure mode.
    ///
    /// Every prompt is activated right away. Deferring prompts the user didn't ask for until
    /// they open them from the shell needs the shell's pending prompt list, which doesn't exist
    /// yet.
    fn activate_prompt(&mut self, prompt: &FloatersPromptV1, surface: WlSurface) {
        let entering = !self.secure.is_active();
        if let Some(token) = self.secure.linger.take() {
            self.handle.remove(token);
        }
        self.secure.active = Some(Active {
            prompt: prompt.clone(),
            surface,
            serial: 0,
            last_pong: Instant::now(),
        });
        prompt.activated();
        tracing::info!("secure mode: prompt activated");
        if self.secure.ping.is_none() {
            self.secure.ping = self
                .handle
                .insert_source(Timer::from_duration(PING_INTERVAL), |_, (), state| {
                    if state.ping_prompt() {
                        TimeoutAction::ToDuration(PING_INTERVAL)
                    } else {
                        state.secure.ping = None;
                        TimeoutAction::Drop
                    }
                })
                .map_err(|error| tracing::warn!(error = %error.error, "schedule prompt pings"))
                .ok();
        }
        if entering {
            self.enter_secure_mode();
        } else {
            self.reconcile_focus();
            let time = self.clock.now().as_millis();
            self.motion(self.pointer_location, time);
            self.request_redraw();
        }
    }

    /// Pings the active prompt, or closes it when it stopped answering. Returns whether pings
    /// should continue.
    fn ping_prompt(&mut self) -> bool {
        let Some(active) = &mut self.secure.active else {
            return false;
        };
        if active.last_pong.elapsed() >= UNRESPONSIVE {
            tracing::warn!("floaters-warden stopped answering pings; closing its prompt");
            active
                .prompt
                .closed(floaters_prompt_v1::CloseReason::Unresponsive);
            self.secure.active = None;
            if let Some(warden) = &mut self.warden {
                warden.stop();
            }
            self.leave_secure_mode();
            self.ensure_warden();
            return false;
        }
        active.serial = active.serial.wrapping_add(1);
        active.prompt.ping(active.serial);
        true
    }

    /// Forgets `prompt`. When it was the active one, secure mode lingers for [`LINGER`].
    fn end_prompt(&mut self, prompt: &FloatersPromptV1) {
        if !self
            .secure
            .active
            .as_ref()
            .is_some_and(|active| active.prompt == *prompt)
        {
            return;
        }
        self.secure.active = None;
        tracing::info!("secure mode: prompt ended");
        if self.secure.linger.is_some() {
            return;
        }
        self.secure.linger = self
            .handle
            .insert_source(Timer::from_duration(LINGER), |_, (), state| {
                state.secure.linger = None;
                if state.secure.active.is_none() {
                    state.leave_secure_mode();
                }
                TimeoutAction::Drop
            })
            .map_err(|error| tracing::warn!(error = %error.error, "schedule leaving secure mode"))
            .ok();
        if self.secure.linger.is_none() {
            self.leave_secure_mode();
        }
        self.request_redraw();
    }

    /// Takes input and focus away from every client.
    fn enter_secure_mode(&mut self) {
        tracing::info!("secure mode on");
        self.finish_switcher(false);
        self.finish_keyboard_layout(false);
        self.cancel_pointer_input();
        self.touch_cancel();
        self.close_shell_popups();
        self.reconcile_focus();
        let time = self.clock.now().as_millis();
        self.motion(self.pointer_location, time);
        self.request_redraw();
    }

    /// Gives input back to the desktop.
    fn leave_secure_mode(&mut self) {
        if self.secure.is_active() {
            return;
        }
        tracing::info!("secure mode off");
        // Keys still held were pressed for the prompt; their releases must not reach the
        // client that gets focus back.
        if let Some(keyboard) = self.seat.get_keyboard() {
            self.shortcut_keys.extend(keyboard.pressed_keys());
        }
        self.reconcile_focus();
        let time = self.clock.now().as_millis();
        self.motion(self.pointer_location, time);
        self.request_redraw();
    }

    /// The prompt surface under `position`, for pointer, touch and tablet input in secure mode.
    pub(crate) fn secure_target_at(
        &self,
        position: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> Option<crate::input::SurfaceTarget> {
        let surface = self.secure.surface()?;
        let entry = self
            .layers
            .iter()
            .find(|entry| entry.surface.wl_surface() == surface && entry.mapped)?;
        let (focus, origin) = entry.surface.surface_under(
            position - entry.location.to_f64(),
            smithay::desktop::WindowSurfaceType::ALL,
        )?;
        Some(crate::input::SurfaceTarget::Surface {
            focus: (focus, (entry.location + origin).to_f64()),
            window: None,
        })
    }
}
