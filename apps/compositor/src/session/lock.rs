//! The session lock and `ext_session_lock_v1`.
//!
//! The session is locked from the moment a lock is requested, by a client, by Super+L, by logind
//! or by the system going to sleep, until one of exactly two things happens:
//!
//! - the client holding the lock sends `unlock_and_destroy` after it received `locked`;
//! - logind emits `Unlock` for this session, which `loginctl unlock-session` asks for (see
//!   [`crate::session::logind`]).
//!
//! Nothing else unlocks: not the lock client exiting, crashing, breaking the protocol or
//! destroying its lock object, not a change of outputs and not a lock screen that never starts.
//! [`State::unlock_session`] is the only code that clears [`SessionLock::locked`], and those two
//! paths are its only callers.
//!
//! While locked, every output draws only its lock surface, the cursor and an opaque
//! [`BACKDROP`]. Only lock surfaces get keyboard focus, pointer, touch and tablet input, captures
//! go on with a blank picture, and the only keys the compositor handles itself switch the virtual
//! terminal or the keyboard layout. The lock outranks everything else the compositor draws or
//! gives input to, secure prompts included; those wait underneath.
//!
//! A locked session has at most one *holder*, the lock object that may show surfaces and unlock.
//! Any client becomes the holder by locking an unlocked session. Once the session is locked
//! without a holder, only the lock screen the compositor started itself may become it, over its
//! private connection with [`Role::Locker`]. Any other client gets `finished`, so an application
//! can't take the lock over in order to unlock it. [`crate::session::locker`] starts that lock screen.
use crate::{
    overlays::dialog::{Dialog, arrangement},
    state::{ClientState, Role, State},
};
use floaters_core::{OutputId, Rect};
use floaters_ui::appearance::Appearance;
use smithay::{
    backend::renderer::{
        buffer_dimensions,
        element::{
            Kind,
            solid::{SolidColorBuffer, SolidColorRenderElement},
        },
        utils::RendererSurfaceStateUserData,
    },
    desktop::{WindowSurfaceType, utils::under_from_surface_tree},
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::{
        wayland_protocols::ext::session_lock::v1::server::{
            ext_session_lock_manager_v1::{self, ExtSessionLockManagerV1},
            ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
            ext_session_lock_v1::{self, ExtSessionLockV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_output::WlOutput, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Point, SERIAL_COUNTER, Size},
    wayland::{
        compositor::{self, BufferAssignment, SurfaceAttributes},
        viewporter::ViewportCachedState,
    },
};
use std::{
    collections::HashMap,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

/// The role of a lock surface's `wl_surface`.
const LOCK_SURFACE_ROLE: &str = "ext_session_lock_surface_v1";
/// What a locked output shows where no lock surface draws, in premultiplied RGBA. Opaque, so
/// nothing of the desktop shows through a translucent lock surface.
const BACKDROP: [f32; 4] = [0.035, 0.04, 0.055, 1.0];
/// Width in logical pixels of the card shown while no lock screen runs.
const NOTICE_WIDTH: u32 = 480;

/// The session lock. Unlocked by default.
#[derive(Default)]
pub(crate) struct SessionLock {
    locked: Option<Locked>,
}

/// What exists only while the session is locked.
#[derive(Default)]
struct Locked {
    holder: Option<ExtSessionLockV1>,
    /// The holder's live lock surfaces, at most one per output, oldest first.
    surfaces: Vec<LockSurface>,
    /// The lock surface with keyboard focus.
    focus: Option<WlSurface>,
    /// Kept across frames so damage tracking sees one unchanging element per output.
    backdrops: HashMap<OutputId, SolidColorBuffer>,
    notice: Notice,
}

struct LockSurface {
    output: OutputId,
    surface: WlSurface,
    role: ExtSessionLockSurfaceV1,
    /// The size last sent in a configure event.
    size: (u32, u32),
    mapped: bool,
}

/// The card that explains a locked session without a lock screen.
#[derive(Default)]
struct Notice {
    /// The logind session to name in the unlock instructions.
    session: Option<String>,
    /// Set while the card shows.
    dialog: Option<Dialog<()>>,
}

impl Notice {
    fn new(session: Option<String>, appearance: Appearance) -> Self {
        let unlock = format!(
            "The lock screen isn't running. Floaters keeps trying to start it.\n\nTo unlock, log in \
             on another terminal and run:\nloginctl unlock-session {}",
            session.as_deref().unwrap_or("ID")
        );
        let view = Box::new(move |theme: &thornyui::Theme| {
            arrangement(theme, "This session is locked", &unlock, None, Vec::new())
        });
        Self {
            session,
            dialog: Some(Dialog::new(appearance, NOTICE_WIDTH, view)),
        }
    }
}

/// User data of a lock object.
#[derive(Default)]
pub(crate) struct LockData {
    /// Whether the object received `locked`, which decides how the client may destroy it.
    confirmed: AtomicBool,
}

/// User data of a lock surface object.
pub(crate) struct LockSurfaceData {
    configures: Mutex<Configures>,
}

/// The configure events of one lock surface.
#[derive(Default)]
struct Configures {
    /// Sent and not acknowledged yet, oldest first.
    sent: Vec<(u32, (u32, u32))>,
    /// The size of the last acknowledged one.
    acked: Option<(u32, u32)>,
}

impl Configures {
    /// Consumes the configure `serial` and every older one; `false` when it isn't outstanding.
    fn ack(&mut self, serial: u32) -> bool {
        let Some(index) = self.sent.iter().position(|(sent, _)| *sent == serial) else {
            return false;
        };
        self.acked = self.sent.drain(..=index).next_back().map(|(_, size)| size);
        true
    }
}

impl SessionLock {
    /// Whether the session is locked.
    pub(crate) fn is_locked(&self) -> bool {
        self.locked.is_some()
    }

    /// Whether a client currently holds the lock.
    pub(crate) fn has_holder(&self) -> bool {
        self.locked
            .as_ref()
            .is_some_and(|locked| locked.holder.is_some())
    }

    /// The lock surface with keyboard focus.
    pub(crate) fn focus(&self) -> Option<&WlSurface> {
        self.locked.as_ref()?.focus.as_ref()
    }

    /// The live lock surfaces and the outputs they cover.
    pub(crate) fn surfaces(&self) -> impl Iterator<Item = (OutputId, &WlSurface)> {
        self.locked
            .iter()
            .flat_map(|locked| &locked.surfaces)
            .map(|entry| (entry.output, &entry.surface))
    }

    /// The output the lock surface `root` covers.
    pub(crate) fn output_of(&self, root: &WlSurface) -> Option<OutputId> {
        self.surfaces()
            .find_map(|(output, surface)| (surface == root).then_some(output))
    }

    /// What the scene draws while the session is locked.
    pub(crate) fn scene(&mut self) -> Option<LockScene<'_>> {
        let locked = self.locked.as_mut()?;
        Some(LockScene {
            surfaces: locked
                .surfaces
                .iter()
                .map(|entry| (entry.output, entry.surface.clone()))
                .collect(),
            backdrops: &mut locked.backdrops,
            notice: &mut locked.notice,
        })
    }
}

impl SessionLock {
    /// Redraws the notice in `appearance`, if it shows.
    pub(crate) fn set_notice_appearance(&mut self, appearance: Appearance) {
        if let Some(dialog) = self
            .locked
            .as_mut()
            .and_then(|locked| locked.notice.dialog.as_mut())
        {
            dialog.set_appearance(appearance);
        }
    }
}

/// The scene's view of a locked session.
pub(crate) struct LockScene<'a> {
    surfaces: Vec<(OutputId, WlSurface)>,
    backdrops: &'a mut HashMap<OutputId, SolidColorBuffer>,
    notice: &'a mut Notice,
}

impl LockScene<'_> {
    /// The lock surface covering `output`.
    pub(crate) fn surface(&self, output: OutputId) -> Option<&WlSurface> {
        self.surfaces
            .iter()
            .find_map(|(id, surface)| (*id == output).then_some(surface))
    }

    /// The opaque backdrop of `output`, covering `size` scene pixels from the scene origin.
    pub(crate) fn backdrop(
        &mut self,
        output: OutputId,
        size: (i32, i32),
    ) -> crate::scene::SceneElement {
        let buffer = self
            .backdrops
            .entry(output)
            .or_insert_with(|| SolidColorBuffer::new(size, BACKDROP));
        buffer.update(size, BACKDROP);
        SolidColorRenderElement::from_buffer(buffer, (0, 0), 1.0, 1.0, Kind::Unspecified).into()
    }

    /// The card that explains why the output `placement` belongs to, of `size` logical pixels, is
    /// empty, while it shows.
    pub(crate) fn notice(
        &mut self,
        renderer: &mut floaters_vulkan::VulkanRenderer,
        size: (i32, i32),
        placement: crate::outputs::layout::ScenePlacement,
        backdrops: &mut crate::scene::blur::Backdrops,
    ) -> Vec<crate::scene::SceneElement> {
        let Some(dialog) = &mut self.notice.dialog else {
            return Vec::new();
        };
        let area = u32::try_from(size.0)
            .ok()
            .zip(u32::try_from(size.1).ok())
            .and_then(|(width, height)| {
                Rect::new(placement.origin.0, placement.origin.1, width, height).ok()
            });
        area.and_then(|area| dialog.place(area))
            .map(|rect| dialog.elements(renderer, rect, placement, None, backdrops))
            .unwrap_or_default()
    }
}

/// Advertises the lock manager to every client.
pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, ExtSessionLockManagerV1, _>(1, ());
}

impl GlobalDispatch<ExtSessionLockManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<ExtSessionLockManagerV1>,
        _global: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ExtSessionLockManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        _manager: &ExtSessionLockManagerV1,
        request: ext_session_lock_manager_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let ext_session_lock_manager_v1::Request::Lock { id } = request else {
            return;
        };
        let lock = data_init.init(id, LockData::default());
        let own_locker = client
            .get_data::<ClientState>()
            .is_some_and(|data| data.role() == Role::Locker);
        // The compositor's own lock screen only takes over an existing lock: one that starts
        // late must not lock a session that was unlocked meanwhile.
        let accepted = match &state.session_lock.locked {
            None => !own_locker,
            Some(locked) => own_locker && locked.holder.is_none(),
        };
        if !accepted {
            tracing::info!(own_locker, "lock request refused");
            lock.finished();
            return;
        }
        state.lock_session();
        if let Some(locked) = &mut state.session_lock.locked {
            tracing::info!(lock = ?lock.id(), "lock client holds the session lock");
            locked.holder = Some(lock);
            locked.notice.dialog = None;
        }
        state.request_redraw();
    }
}

impl Dispatch<ExtSessionLockV1, LockData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        lock: &ExtSessionLockV1,
        request: ext_session_lock_v1::Request,
        data: &LockData,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_session_lock_v1::Request::GetLockSurface {
                id,
                surface,
                output,
            } => {
                // Initialize the new object before any error, so the backend has data for it.
                let role = data_init.init(
                    id,
                    LockSurfaceData {
                        configures: Mutex::default(),
                    },
                );
                state.add_lock_surface(lock, surface, &output, role);
            }
            ext_session_lock_v1::Request::UnlockAndDestroy => {
                if !data.confirmed.load(Ordering::Relaxed) {
                    lock.post_error(
                        ext_session_lock_v1::Error::InvalidUnlock,
                        "the lock object never received the locked event",
                    );
                    return;
                }
                // An object that received `finished` is destroyed this way too and unlocks
                // nothing.
                if state.holds_lock(lock) {
                    tracing::info!("lock client unlocks the session");
                    state.unlock_session();
                }
            }
            ext_session_lock_v1::Request::Destroy if data.confirmed.load(Ordering::Relaxed) => {
                lock.post_error(
                    ext_session_lock_v1::Error::InvalidDestroy,
                    "a lock object that received the locked event needs unlock_and_destroy",
                );
            }
            // `destroyed` handles the lost holder of a plain `destroy`; the session stays locked.
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, lock: &ExtSessionLockV1, _data: &LockData) {
        if !state.holds_lock(lock) {
            return;
        }
        tracing::warn!("the lock client is gone without unlocking; the session stays locked");
        if let Some(locked) = &mut state.session_lock.locked {
            locked.holder = None;
            locked.surfaces.clear();
            locked.focus = None;
        }
        state.reconcile_focus();
        state.refresh_lock_pointer();
        state.request_redraw();
        state.ensure_locker();
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, LockSurfaceData> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        role: &ExtSessionLockSurfaceV1,
        request: ext_session_lock_surface_v1::Request,
        data: &LockSurfaceData,
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let ext_session_lock_surface_v1::Request::AckConfigure { serial } = request else {
            return;
        };
        let acked = data
            .configures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ack(serial);
        if !acked {
            role.post_error(
                ext_session_lock_surface_v1::Error::InvalidSerial,
                format!("configure serial {serial} is not outstanding"),
            );
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        role: &ExtSessionLockSurfaceV1,
        _data: &LockSurfaceData,
    ) {
        state.drop_lock_surfaces(|entry| entry.role == *role);
    }
}

/// Whether `surface` has a buffer attached or committed.
fn has_buffer(surface: &WlSurface) -> bool {
    let pending = compositor::with_states(surface, |states| {
        matches!(
            states
                .cached_state
                .get::<SurfaceAttributes>()
                .pending()
                .buffer,
            Some(BufferAssignment::NewBuffer(_))
        )
    });
    pending || crate::protocols::layers::has_buffer(surface)
}

/// Posts a protocol error on `role` when the pending state of `surface` breaks the rules for
/// lock surfaces: the first configure acknowledged, never without a buffer, and exactly the
/// acknowledged size. The error ends the client, so a surface that breaks them never shows.
fn check_commit(role: &ExtSessionLockSurfaceV1, surface: &WlSurface) {
    let Some(data) = role.data::<LockSurfaceData>() else {
        return;
    };
    let acked = data
        .configures
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .acked;
    let Some(acked) = acked else {
        role.post_error(
            ext_session_lock_surface_v1::Error::CommitBeforeFirstAck,
            "the surface was committed before its first ack_configure",
        );
        return;
    };
    compositor::with_states(surface, |states| {
        let mut attributes = states.cached_state.get::<SurfaceAttributes>();
        let attributes = attributes.pending();
        // Without a new buffer the committed one stays, whose size must fit as well.
        let buffer = match &attributes.buffer {
            None => states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .and_then(|state| {
                    let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                    state.buffer().map(|buffer| WlBuffer::clone(buffer))
                }),
            Some(BufferAssignment::Removed) => None,
            Some(BufferAssignment::NewBuffer(buffer)) => Some(buffer.clone()),
        };
        let Some(buffer) = buffer else {
            role.post_error(
                ext_session_lock_surface_v1::Error::NullBuffer,
                "a lock surface can't be committed without a buffer",
            );
            return;
        };
        let (source, destination) = {
            let mut viewport = states.cached_state.get::<ViewportCachedState>();
            let viewport = viewport.pending();
            (viewport.src, viewport.dst)
        };
        let size: Option<Size<i32, Logical>> = destination
            .or_else(|| source.map(|source| source.size.to_i32_round()))
            .or_else(|| {
                buffer_dimensions(&buffer).map(|size| {
                    size.to_logical(attributes.buffer_scale, attributes.buffer_transform.into())
                })
            });
        if let Some(size) = size
            && (u32::try_from(size.w), u32::try_from(size.h)) != (Ok(acked.0), Ok(acked.1))
        {
            role.post_error(
                ext_session_lock_surface_v1::Error::DimensionsMismatch,
                format!(
                    "the surface is {}x{}, the acknowledged configure {}x{}",
                    size.w, size.h, acked.0, acked.1
                ),
            );
        }
    });
}

fn send_configure(role: &ExtSessionLockSurfaceV1, size: (u32, u32)) {
    let Some(data) = role.data::<LockSurfaceData>() else {
        return;
    };
    let serial = u32::from(SERIAL_COUNTER.next_serial());
    data.configures
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .sent
        .push((serial, size));
    role.configure(serial, size.0, size.1);
}

fn size_of(area: Rect) -> (u32, u32) {
    (area.width(), area.height())
}

impl State {
    /// Whether the session is locked.
    pub(crate) fn is_locked(&self) -> bool {
        self.session_lock.is_locked()
    }

    fn holds_lock(&self, lock: &ExtSessionLockV1) -> bool {
        self.session_lock
            .locked
            .as_ref()
            .is_some_and(|locked| locked.holder.as_ref() == Some(lock))
    }

    /// Locks the session and starts the configured lock screen unless a client holds the lock.
    pub(crate) fn lock_and_start_locker(&mut self) {
        self.lock_session();
        self.ensure_locker();
    }

    /// Locks the session, taking input, focus and the outputs away from every client. Does
    /// nothing when it is locked already.
    pub(crate) fn lock_session(&mut self) {
        if self.is_locked() {
            return;
        }
        tracing::info!("session locked");
        // Everything below already runs locked, so no step can hand input back to the desktop.
        self.session_lock.locked = Some(Locked::default());
        self.drop_desktop_frames();
        self.cancel_screenshot();
        self.finish_switcher(false);
        self.dismiss_overview();
        self.finish_keyboard_layout(false);
        self.cancel_prompt_move();
        self.reset_input();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.unset_grab(self);
        }
        if let Some(token) = self.key_repeat.take() {
            self.handle.remove(token);
        }
        self.super_tap = None;
        self.close_shell_popups();
        self.finish_lock_change();
    }

    /// Discards desktop frames that wait to be presented, and forgets what outputs showed during
    /// an earlier lock, so `locked` waits for frames of this one.
    fn drop_desktop_frames(&mut self) {
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                output.cancel_prepared();
                output.shows_lock = false;
            }
        }
        if let Some(backend) = &mut self.headless {
            for output in &mut backend.outputs {
                output.cancel_prepared();
                output.shows_lock = false;
            }
        }
        if let Some(nested) = &mut self.nested {
            nested.lock_frame = None;
        }
    }

    /// Unlocks the session. Only a valid `unlock_and_destroy` and logind's `Unlock` may call
    /// this; see the module documentation.
    fn unlock_session(&mut self) {
        if !self.is_locked() {
            return;
        }
        // Buttons and contacts held on a lock surface end there.
        self.reset_input();
        self.session_lock.locked = None;
        tracing::info!("session unlocked");
        // Keys still held were pressed for the lock screen; their releases must not reach the
        // client that gets focus back.
        if let Some(keyboard) = self.seat.get_keyboard() {
            self.shortcut_keys.extend(keyboard.pressed_keys());
        }
        if let Some(locker) = &mut self.locker {
            locker.unlocked();
        }
        self.finish_lock_change();
        // Reaps the lock screen once it exits.
        self.ensure_locker();
    }

    /// Unlocks because logind asked to, telling the lock client that its lock is over.
    pub(crate) fn unlock_from_logind(&mut self) {
        let Some(locked) = &mut self.session_lock.locked else {
            return;
        };
        tracing::info!("logind unlocks the session");
        if let Some(holder) = locked.holder.take() {
            holder.finished();
        }
        self.unlock_session();
    }

    /// Ends every pointer, touch and tablet interaction, along with grabs and drags.
    fn reset_input(&mut self) {
        self.cancel_pointer_input();
        self.touch_cancel();
        self.cancel_stylus_input();
        self.cancel_drag_icon();
        // The last client's cursor must not outlive its focus.
        let seat = self.seat.clone();
        smithay::input::SeatHandler::cursor_image(self, &seat, CursorImageStatus::default_named());
    }

    fn finish_lock_change(&mut self) {
        self.reconcile_focus();
        self.refresh_lock_pointer();
        self.sync_capture_cursors(true);
        self.request_redraw();
        self.mark_ipc_dirty();
        if let Some(logind) = &self.logind {
            logind.set_locked_hint(self.is_locked());
        }
    }

    /// Points the pointer at whatever is beneath it now.
    fn refresh_lock_pointer(&mut self) {
        let time = self.clock.now().as_millis();
        self.motion(self.pointer_location, time);
    }

    /// Tells the holder, and a system that waits to sleep, once nothing of the desktop is visible
    /// any more. Called on every turn of the event loop.
    pub(crate) fn confirm_lock(&mut self) {
        if self.holder_confirmed()
            && let Some(logind) = &mut self.logind
        {
            logind.allow_sleep();
        }
    }

    /// Sends `locked` to the holder once every output shows a locked frame. Returns whether the
    /// holder has got it.
    fn holder_confirmed(&self) -> bool {
        let Some(holder) = self
            .session_lock
            .locked
            .as_ref()
            .and_then(|locked| locked.holder.as_ref())
        else {
            return false;
        };
        let Some(data) = holder.data::<LockData>() else {
            return false;
        };
        if data.confirmed.load(Ordering::Relaxed) {
            return true;
        }
        if !self.outputs_show_lock() {
            return false;
        }
        data.confirmed.store(true, Ordering::Relaxed);
        holder.locked();
        tracing::info!("every output shows the locked session");
        true
    }

    /// Whether the frame each enabled output presents is a locked one. Outputs of a session
    /// that is switched away from show nothing of it.
    fn outputs_show_lock(&self) -> bool {
        self.backend.as_ref().is_none_or(|backend| {
            !backend.active || backend.outputs.iter().all(|output| output.shows_lock)
        }) && self.headless.as_ref().is_none_or(|backend| {
            backend
                .outputs
                .iter()
                .all(|output| !output.enabled() || output.shows_lock)
        }) && self
            .nested
            .as_ref()
            .is_none_or(crate::backend::nested::NestedBackend::shows_lock)
    }

    /// Validates a new lock surface and, when `lock` holds the lock, shows it on `output`.
    fn add_lock_surface(
        &mut self,
        lock: &ExtSessionLockV1,
        surface: WlSurface,
        output: &WlOutput,
        role: ExtSessionLockSurfaceV1,
    ) {
        if compositor::get_role(&surface).is_some() {
            lock.post_error(
                ext_session_lock_v1::Error::Role,
                "the surface already has a role",
            );
            return;
        }
        if has_buffer(&surface) {
            lock.post_error(
                ext_session_lock_v1::Error::AlreadyConstructed,
                "the surface already has a buffer",
            );
            return;
        }
        let place = Output::from_resource(output).and_then(|output| {
            self.layer_outputs()
                .into_iter()
                .find(|(_, _, candidate)| *candidate == output)
                .map(|(id, area, _)| (id, size_of(area)))
        });
        let holds = self.holds_lock(lock);
        if holds
            && place.is_some_and(|(id, _)| {
                self.session_lock
                    .surfaces()
                    .any(|(covered, _)| covered == id)
            })
        {
            lock.post_error(
                ext_session_lock_v1::Error::DuplicateOutput,
                "the output already has a lock surface",
            );
            return;
        }
        if compositor::give_role(&surface, LOCK_SURFACE_ROLE).is_err() {
            return;
        }
        let checked = role.downgrade();
        compositor::add_pre_commit_hook::<Self, _>(&surface, move |_, _, surface| {
            if let Ok(role) = checked.upgrade() {
                check_commit(&role, surface);
            }
        });
        // A finished lock or an output that is gone makes the surface inert.
        let (true, Some((id, size))) = (holds, place) else {
            return;
        };
        send_configure(&role, size);
        if let Some(locked) = &mut self.session_lock.locked {
            locked.surfaces.push(LockSurface {
                output: id,
                surface,
                role,
                size,
                mapped: false,
            });
        }
        self.surface_outputs_dirty = true;
        self.focus_lock_surface(None);
    }

    /// Forgets the lock surfaces `gone` selects; their outputs fall back to the backdrop.
    fn drop_lock_surfaces(&mut self, gone: impl Fn(&LockSurface) -> bool) {
        let Some(locked) = &mut self.session_lock.locked else {
            return;
        };
        let before = locked.surfaces.len();
        locked.surfaces.retain(|entry| !gone(entry));
        if locked.surfaces.len() == before {
            return;
        }
        self.focus_lock_surface(None);
        self.refresh_lock_pointer();
        self.request_redraw();
    }

    /// Forgets the destroyed `surface` if it was a lock surface.
    pub(crate) fn lock_surface_destroyed(&mut self, surface: &WlSurface) {
        self.drop_lock_surfaces(|entry| entry.surface == *surface);
    }

    /// Gives keyboard focus to `wanted` when it is a lock surface, else keeps the focused one
    /// while it lives, else picks the one under the pointer or the oldest.
    pub(crate) fn focus_lock_surface(&mut self, wanted: Option<&WlSurface>) {
        let under_pointer = self.pointer_output();
        let Some(locked) = &mut self.session_lock.locked else {
            return;
        };
        let live = |surface: &WlSurface| locked.surfaces.iter().any(|s| s.surface == *surface);
        let focus = wanted
            .filter(|surface| live(surface))
            .or_else(|| locked.focus.as_ref().filter(|surface| live(surface)))
            .cloned()
            .or_else(|| {
                locked
                    .surfaces
                    .iter()
                    .find(|entry| Some(entry.output) == under_pointer)
                    .or_else(|| locked.surfaces.first())
                    .map(|entry| entry.surface.clone())
            });
        locked.focus = focus;
        self.reconcile_focus();
    }

    /// Moves keyboard focus to the lock surface that owns `surface`, which was just pressed.
    pub(crate) fn lock_surface_pressed(&mut self, surface: &WlSurface) {
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        self.focus_lock_surface(Some(&root));
    }

    /// Repaints the output of a committed lock surface. Returns whether `surface` belongs to a
    /// lock surface, shown or not.
    pub(crate) fn commit_lock_surface(&mut self, surface: &WlSurface) -> bool {
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        if compositor::get_role(&root) != Some(LOCK_SURFACE_ROLE) {
            return false;
        }
        let buffered = crate::protocols::layers::has_buffer(&root);
        let Some(entry) = self
            .session_lock
            .locked
            .as_mut()
            .and_then(|locked| locked.surfaces.iter_mut().find(|s| s.surface == root))
        else {
            return true;
        };
        let output = entry.output;
        let newly_mapped = buffered && !entry.mapped;
        entry.mapped = buffered;
        if newly_mapped {
            self.refresh_lock_pointer();
        }
        self.request_output_redraw(output);
        true
    }

    /// Follows changed outputs: lock surfaces take their output's new size, and those of
    /// outputs that are gone are dropped. New outputs show the backdrop until they get one.
    pub(crate) fn sync_lock_outputs(&mut self) {
        if !self.is_locked() {
            return;
        }
        let outputs = self.layer_outputs();
        self.drop_lock_surfaces(|entry| !outputs.iter().any(|(id, _, _)| *id == entry.output));
        let Some(locked) = &mut self.session_lock.locked else {
            return;
        };
        locked
            .backdrops
            .retain(|output, _| outputs.iter().any(|(id, _, _)| id == output));
        for entry in &mut locked.surfaces {
            if let Some((_, area, _)) = outputs.iter().find(|(id, _, _)| *id == entry.output)
                && size_of(*area) != entry.size
            {
                entry.size = size_of(*area);
                send_configure(&entry.role, entry.size);
            }
        }
        self.request_redraw();
    }

    /// Shows or hides the card that explains a locked session without a lock screen.
    pub(crate) fn set_lock_notice(&mut self, visible: bool) {
        let session = self
            .logind
            .as_ref()
            .and_then(|logind| logind.session().map(str::to_owned));
        let Some(locked) = &mut self.session_lock.locked else {
            return;
        };
        if locked.notice.dialog.is_some() == visible && locked.notice.session == session {
            return;
        }
        locked.notice = if visible {
            Notice::new(session, self.look.appearance())
        } else {
            Notice {
                session,
                dialog: None,
            }
        };
        self.request_redraw();
    }

    /// Where the lock surface of `output` starts in global logical coordinates.
    fn lock_surface_location(&self, output: OutputId) -> Option<Point<i32, Logical>> {
        self.layer_outputs()
            .into_iter()
            .find_map(|(id, area, _)| (id == output).then(|| (area.x(), area.y()).into()))
    }

    /// The global origin of `root` when it is a lock surface.
    pub(crate) fn lock_surface_origin(&self, root: &WlSurface) -> Option<Point<f64, Logical>> {
        let output = self.session_lock.output_of(root)?;
        Some(self.lock_surface_location(output)?.to_f64())
    }

    /// The lock surface under `position`, for pointer, touch and tablet input while locked.
    pub(crate) fn lock_target_at(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<crate::input::SurfaceTarget> {
        let (output, area, _) = self
            .layer_outputs()
            .into_iter()
            .find(|(_, area, _)| area.contains(position.x, position.y))?;
        let (_, surface) = self
            .session_lock
            .surfaces()
            .find(|(covered, _)| *covered == output)?;
        let (focus, origin) = under_from_surface_tree(
            surface,
            position,
            (area.x(), area.y()),
            WindowSurfaceType::ALL,
        )?;
        Some(crate::input::SurfaceTarget::Surface {
            focus: (focus, origin.to_f64()),
            window: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ack_consumes_its_configure_and_every_older_one() {
        let mut configures = Configures {
            sent: vec![(4, (10, 10)), (5, (20, 20)), (6, (30, 30))],
            acked: None,
        };
        assert!(!configures.ack(7));
        assert_eq!(configures.acked, None);
        assert!(configures.ack(5));
        assert_eq!(configures.acked, Some((20, 20)));
        assert!(!configures.ack(5), "a serial is acknowledged once");
        assert!(!configures.ack(4), "older serials are consumed");
        assert!(configures.ack(6));
        assert_eq!(configures.acked, Some((30, 30)));
    }
}
