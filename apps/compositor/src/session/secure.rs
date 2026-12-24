//! Secure mode and the `floaters_prompt_v1` protocol.
//!
//! floaters-warden makes a layer surface a prompt with `get_prompt` and asks to show it with
//! `present`. While a prompt is active the compositor runs in secure mode: every output draws
//! only the compositor's own cursor, the prompt surface and a backdrop, every client loses
//! keyboard and pointer focus, and all input goes to the prompt. Only VT switching and keyboard
//! layout switching stay available. Secure mode outlives a destroyed prompt by [`LINGER`], so a
//! prompt that moves to its next step doesn't flash the desktop.
//!
//! The backdrop is a snapshot of the output's desktop, taken by the first frame secure mode
//! draws, blurred by [`SNAPSHOT_BLUR`] and darkened by [`SNAPSHOT_DIM`]. Clients keep running
//! underneath, but nothing they draw afterwards shows. An output whose snapshot fails shows the
//! opaque [`BACKDROP`] instead.
//!
//! Prompt surfaces never take part in normal layer stacking, focus or hit testing, active or
//! not; [`is_prompt_surface`] marks them. The layer map still sizes them and, since prompts
//! carry no anchors, centers them on their output. The prompter can start an interactive move
//! with `move` while the pointer button, finger or stylus tip that pressed it stays down, which
//! shifts the prompt from that center by an offset kept for the rest of the secure session. The
//! prompt always stays inside its output.
use crate::state::{ClientState, Role, State};
use floaters_core::OutputId;
use floaters_protocols::server::{
    floaters_prompt_manager_v1::{self, FloatersPromptManagerV1},
    floaters_prompt_v1::{self, FloatersPromptV1},
};
use smithay::{
    backend::{
        input::TouchSlot,
        renderer::element::{
            Kind,
            solid::{SolidColorBuffer, SolidColorRenderElement},
            texture::TextureBuffer,
        },
    },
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
    utils::{Logical, Point, Serial},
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
/// What secure mode draws behind the prompt on an output without a snapshot, in premultiplied
/// RGBA.
const BACKDROP: [f32; 4] = [0.035, 0.04, 0.055, 1.0];
/// The blur over the desktop snapshot as `(size, passes)`: a Gaussian with a deviation of
/// about 39 pixels, the strongest the filter takes.
pub(crate) const SNAPSHOT_BLUR: (f32, u32) = (32.0, 6);
/// The saturation boost of the snapshot blur, which keeps the blurred colors from going grey.
pub(crate) const SNAPSHOT_SATURATION: f32 = 1.2;
/// How far the blurred snapshot darkens: the alpha of black drawn over it.
pub(crate) const SNAPSHOT_DIM: f32 = 0.35;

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

/// What an output shows behind the prompt.
pub(crate) enum Backdrop {
    /// The blurred desktop snapshot and its size in pixels.
    Snapshot(TextureBuffer<floaters_vulkan::VulkanTexture>, (i32, i32)),
    /// The opaque fallback, kept across frames so damage tracking sees one unchanging element.
    Solid(SolidColorBuffer),
}

/// What moves the prompt during an interactive move.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mover {
    /// The pointer, driven by a mouse, a touchpad or a stylus on the pointer route.
    Pointer,
    /// The finger on this touch slot.
    Touch(TouchSlot),
}

/// An interactive move of the prompt: what moves it, and where that input and the offset
/// started.
struct Drag {
    mover: Mover,
    start: Point<f64, Logical>,
    offset: Point<i32, Logical>,
}

/// The state of secure mode.
#[derive(Default)]
pub(crate) struct SecureMode {
    active: Option<Active>,
    /// Keeps secure mode on for [`LINGER`] after the active prompt went away.
    linger: Option<RegistrationToken>,
    ping: Option<RegistrationToken>,
    backdrops: HashMap<OutputId, Backdrop>,
    /// How far the user moved the prompt from the center of its output.
    offset: Point<i32, Logical>,
    drag: Option<Drag>,
}

impl SecureMode {
    /// Whether secure mode is on.
    pub(crate) fn is_active(&self) -> bool {
        self.active.is_some() || self.linger.is_some()
    }

    /// How far the user moved the prompt from the center of its output.
    pub(crate) fn offset(&self) -> Point<i32, Logical> {
        self.offset
    }

    /// Whether the user is moving the prompt with the pointer, which shows the grabbing cursor.
    pub(crate) fn is_moving(&self) -> bool {
        self.drag
            .as_ref()
            .is_some_and(|drag| drag.mover == Mover::Pointer)
    }

    /// Whether the user is moving the prompt with any input device.
    pub(crate) fn is_dragging(&self) -> bool {
        self.drag.is_some()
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
            offset: self.offset,
            backdrops: &mut self.backdrops,
        })
    }
}

/// Where the prompt surface `entry` shows: the center the layer map gave it, moved by
/// `offset` and kept inside its output in `policy`.
pub(crate) fn prompt_location(
    entry: &crate::protocols::layers::Layer,
    offset: Point<i32, Logical>,
    policy: &floaters_core::WindowManager,
) -> Point<i32, Logical> {
    let wanted = Point::from((
        entry.location.x.saturating_add(offset.x),
        entry.location.y.saturating_add(offset.y),
    ));
    let Some(output) = policy.output_bounds(entry.output) else {
        return wanted;
    };
    inside(wanted, entry.surface.bbox().size, output)
}

/// `wanted` moved the least that keeps a box of `size` there inside `output`; a box larger
/// than the output keeps its top left corner on the output's.
fn inside(
    wanted: Point<i32, Logical>,
    size: smithay::utils::Size<i32, Logical>,
    output: floaters_core::Rect,
) -> Point<i32, Logical> {
    let fit = |value: i32, start: i32, room: u32, extent: i32| {
        let end = start
            .saturating_add(i32::try_from(room).unwrap_or(i32::MAX))
            .saturating_sub(extent);
        value.min(end).max(start)
    };
    Point::from((
        fit(wanted.x, output.x(), output.width(), size.w),
        fit(wanted.y, output.y(), output.height(), size.h),
    ))
}

/// The scene's view of secure mode.
pub(crate) struct SecureScene<'a> {
    /// The prompt surface, absent while secure mode lingers.
    pub(crate) prompt: Option<WlSurface>,
    /// How far the user moved the prompt; see [`prompt_location`].
    pub(crate) offset: Point<i32, Logical>,
    backdrops: &'a mut HashMap<OutputId, Backdrop>,
}

impl SecureScene<'_> {
    /// Whether `output` still needs its backdrop, which the scene then takes with
    /// [`Self::set_snapshot`].
    pub(crate) fn needs_backdrop(&self, output: OutputId) -> bool {
        !self.backdrops.contains_key(&output)
    }

    /// Keeps `snapshot` as the backdrop of `output` for the rest of secure mode, or the opaque
    /// fallback when there is none.
    pub(crate) fn set_snapshot(
        &mut self,
        output: OutputId,
        snapshot: Option<(TextureBuffer<floaters_vulkan::VulkanTexture>, (i32, i32))>,
    ) {
        let backdrop = snapshot.map_or_else(
            || Backdrop::Solid(SolidColorBuffer::new((1, 1), BACKDROP)),
            |(texture, pixels)| Backdrop::Snapshot(texture, pixels),
        );
        self.backdrops.insert(output, backdrop);
    }

    /// The backdrop of `output`, covering `size` scene pixels from the scene origin.
    pub(crate) fn backdrop(
        &mut self,
        output: OutputId,
        size: (i32, i32),
    ) -> crate::scene::SceneElement {
        let backdrop = self
            .backdrops
            .entry(output)
            .or_insert_with(|| Backdrop::Solid(SolidColorBuffer::new(size, BACKDROP)));
        match backdrop {
            Backdrop::Snapshot(texture, pixels) => {
                crate::scene::texture_in((0.0, 0.0), texture, *pixels, size, Kind::Unspecified)
                    .into()
            }
            Backdrop::Solid(buffer) => {
                buffer.update(size, BACKDROP);
                SolidColorRenderElement::from_buffer(buffer, (0, 0), 1.0, 1.0, Kind::Unspecified)
                    .into()
            }
        }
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
        state: &mut Self,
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
        for entry in &mut state.layers {
            if entry.surface.wl_surface() == &surface {
                entry.is_prompt = true;
            }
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
            floaters_prompt_v1::Request::Move { serial } => {
                state.start_prompt_move(prompt, Serial::from(serial));
            }
            floaters_prompt_v1::Request::SetKeyboardLayout { index } => {
                if state
                    .secure
                    .active
                    .as_ref()
                    .is_some_and(|active| active.prompt == *prompt)
                {
                    state.select_keyboard_layout(index);
                }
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
        if let Some(drag) = self.secure.drag.take()
            && drag.mover == Mover::Pointer
        {
            self.finish_interaction_grab(0x110, self.clock.now().as_millis());
        }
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
        self.dismiss_overview();
        self.finish_keyboard_layout(false);
        // On a locked session input belongs to the lock screen, and the prompt waits beneath.
        if !self.is_locked() {
            self.cancel_pointer_input();
            self.touch_cancel();
        }
        self.close_shell_popups();
        self.reconcile_focus();
        let time = self.clock.now().as_millis();
        self.motion(self.pointer_location, time);
        self.request_redraw();
        self.mark_ipc_dirty();
    }

    /// Gives input back to the desktop.
    fn leave_secure_mode(&mut self) {
        if self.secure.is_active() {
            return;
        }
        tracing::info!("secure mode off");
        self.secure.backdrops.clear();
        self.secure.offset = Point::default();
        self.secure.drag = None;
        // Keys still held were pressed for the prompt; their releases must not reach the
        // client that gets focus back. On a locked session they belong to the lock screen.
        if !self.is_locked()
            && let Some(keyboard) = self.seat.get_keyboard()
        {
            self.shortcut_keys.extend(keyboard.pressed_keys());
        }
        self.reconcile_focus();
        let time = self.clock.now().as_millis();
        self.motion(self.pointer_location, time);
        self.request_redraw();
        self.mark_ipc_dirty();
    }

    /// Forgets a move of the prompt, whose input the caller cancels.
    pub(crate) fn cancel_prompt_move(&mut self) {
        self.secure.drag = None;
    }

    /// Starts moving `prompt` when it is the active prompt and `serial` is the press of a
    /// pointer button still held or of a finger still down on it. A stylus tip presses the
    /// pointer's primary button on the prompt, which takes no tablet input.
    fn start_prompt_move(&mut self, prompt: &FloatersPromptV1, serial: Serial) {
        if self.is_locked() {
            return;
        }
        let Some(surface) = self
            .secure
            .active
            .as_ref()
            .filter(|active| active.prompt == *prompt)
            .map(|active| active.surface.clone())
        else {
            return;
        };
        let held = self
            .seat
            .get_pointer()
            .is_some_and(|pointer| pointer.has_grab(serial));
        let (mover, start) = if held {
            (Mover::Pointer, self.pointer_location)
        } else if let Some((slot, position)) = self.claim_prompt_touch(&surface, serial) {
            (Mover::Touch(slot), position)
        } else {
            return;
        };
        self.secure.drag = Some(Drag {
            mover,
            start,
            offset: self.secure.offset,
        });
        if mover == Mover::Pointer {
            self.install_interaction_grab(0x110, self.pointer_location);
            self.update_pointer_cursor();
        }
    }

    /// Moves the prompt with the pointer during a pointer move.
    pub(crate) fn update_prompt_move(&mut self) {
        self.move_prompt(Mover::Pointer, self.pointer_location);
    }

    /// Moves the prompt with the finger on `slot` during a touch move.
    pub(crate) fn update_prompt_touch_move(
        &mut self,
        slot: TouchSlot,
        position: Point<f64, Logical>,
    ) {
        self.move_prompt(Mover::Touch(slot), position);
    }

    /// Moves the prompt to follow `mover` at `position`, when `mover` started the current move.
    /// The offset stops where the prompt meets the edge of its output, so moving back responds
    /// at once.
    fn move_prompt(&mut self, mover: Mover, position: Point<f64, Logical>) {
        let Some(drag) = self.secure.drag.as_ref().filter(|drag| drag.mover == mover) else {
            return;
        };
        let delta = position - drag.start;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "pointer positions are clamped to the outputs"
        )]
        let wanted = Point::from((
            drag.offset.x.saturating_add(delta.x.round() as i32),
            drag.offset.y.saturating_add(delta.y.round() as i32),
        ));
        let Some(surface) = self.secure.surface() else {
            return;
        };
        let Some(entry) = self
            .layers
            .iter()
            .find(|entry| entry.surface.wl_surface() == surface && entry.mapped)
        else {
            return;
        };
        let offset = prompt_location(entry, wanted, &self.policy) - entry.location;
        if offset != self.secure.offset {
            self.secure.offset = offset;
            self.request_redraw();
            self.mark_ipc_dirty();
        }
    }

    /// Ends a pointer move of the prompt and restores pointer focus at its new position.
    pub(crate) fn end_prompt_move(&mut self, time: u32) {
        if self.secure.is_moving() {
            self.secure.drag = None;
            self.finish_interaction_grab(0x110, time);
            self.motion(self.pointer_location, time);
            self.update_pointer_cursor();
        }
    }

    /// Ends a touch move of the prompt when the finger on `slot` lifts, or every touch move
    /// when `slot` is `None` because touch input was cancelled.
    pub(crate) fn end_prompt_touch_move(&mut self, slot: Option<TouchSlot>, time: u32) {
        if self
            .secure
            .drag
            .as_ref()
            .is_some_and(|drag| match drag.mover {
                Mover::Touch(moving) => slot.is_none_or(|slot| slot == moving),
                Mover::Pointer => false,
            })
        {
            self.secure.drag = None;
            if slot.is_some() && !self.is_window_operation_active() {
                self.motion(self.pointer_location, time);
            }
        }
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
        let location = prompt_location(entry, self.secure.offset, &self.policy);
        let (focus, origin) = entry.surface.surface_under(
            position - location.to_f64(),
            smithay::desktop::WindowSurfaceType::ALL,
        )?;
        Some(crate::input::SurfaceTarget::Surface {
            focus: (focus, (location + origin).to_f64()),
            window: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_prompt_stays_inside_its_output() {
        let output = floaters_core::Rect::new(1920, 0, 1280, 720).expect("valid output");
        let size = (496, 400).into();
        let at = |x, y| inside(Point::from((x, y)), size, output);
        assert_eq!(at(2000, 100), Point::from((2000, 100)));
        assert_eq!(at(1000, -50), Point::from((1920, 0)));
        assert_eq!(at(3000, 600), Point::from((1920 + 1280 - 496, 720 - 400)));
        let tall = inside(Point::from((2000, 100)), (496, 900).into(), output);
        assert_eq!(tall, Point::from((2000, 0)));
    }
}
