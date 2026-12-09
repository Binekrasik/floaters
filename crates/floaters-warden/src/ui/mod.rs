//! The Wayland side: one layer surface per prompt, drawn with the CPU.
//!
//! The warden connects through `WAYLAND_SOCKET`, which the compositor hands it, and makes each
//! prompt's layer surface a `floaters_prompt_v1`, which puts the compositor into secure mode while
//! the prompt is active. Without the prompt manager no secure mode is possible: release builds
//! cancel every prompt, and debug builds show prompts as ordinary overlay surfaces so the dialog
//! can be worked on outside Floaters.
//!
//! The dialog is a [`thornyui_app`] application driven through [`AppHost`], and frames are drawn
//! with the `thornyui` software renderer into shared memory, so the process that handles passwords
//! never initializes a GPU driver. The surface takes the dialog card's height after each layout.
//!
//! Dragging the dialog's header with the pointer or a finger asks the compositor to move the prompt
//! with `floaters_prompt_v1.move`, and the layout switcher selects layouts with
//! `set_keyboard_layout`. The warden binds no tablet protocol, so a stylus reaches it as the
//! pointer.
pub mod dialog;
mod keys;
pub mod password;
mod widgets;

use self::dialog::{CARD, Dialog, Layout, Message, Outbox, WIDTH};
use crate::hub::{Hub, PromptId, Snapshot};
use crate::prompt::Action;
use anyhow::{Context as _, Result};
use floaters_protocols::client::{
    floaters_prompt_manager_v1::FloatersPromptManagerV1,
    floaters_prompt_v1::{self, FloatersPromptV1},
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm, delegate_touch,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{EventLoop, channel},
        calloop_wayland_source::WaylandSource,
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{
            KeyEvent as SctkKeyEvent, KeyboardHandler, Keymap, Modifiers as SctkModifiers,
            RawModifiers,
        },
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        touch::TouchHandler,
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use std::{
    collections::HashSet,
    rc::Rc,
    sync::Mutex,
    time::{Duration, Instant},
};
use thornyui_app::{
    AppHost, HostOptions, HostRequest, Input, LayerSettings, Size, WindowAction, WindowId,
    thornyui::{
        Rgba, Scene, TextSystem,
        software::{ChannelOrder, render_into},
    },
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::registry_queue_init,
    protocol::{
        wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat,
        wl_shm, wl_surface::WlSurface, wl_touch::WlTouch,
    },
};

/// The surface height before the first layout measured the card.
const INITIAL_HEIGHT: u32 = 360;
const NAMESPACE: &str = "floaters-warden";
/// How often animations redraw while something moves.
const ANIMATION_FRAME: Duration = Duration::from_millis(16);

/// Runs the dialogs for `hub` until the compositor connection ends, which returns its error.
///
/// # Errors
/// Returns an error when the compositor can't be reached, lacks the layer shell or goes away.
pub fn run(hub: &Hub) -> Result<std::convert::Infallible> {
    let connection = Connection::connect_to_env().context("connect to the compositor")?;
    let (globals, queue) = registry_queue_init::<Runtime>(&connection)?;
    let qh = queue.handle();
    let mut event_loop: EventLoop<'static, Runtime> = EventLoop::try_new()?;
    let prompt_manager = globals
        .bind::<FloatersPromptManagerV1, _, _>(&qh, 1..=1, ())
        .ok();
    if prompt_manager.is_none() {
        if cfg!(debug_assertions) {
            tracing::warn!(
                "the compositor offers no floaters_prompt_manager_v1; prompts show without secure mode"
            );
        } else {
            tracing::error!(
                "the compositor offers no floaters_prompt_manager_v1; every prompt will be cancelled"
            );
        }
    }
    let mut runtime = Runtime {
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        compositor: CompositorState::bind(&globals, &qh).context("wl_compositor")?,
        layer_shell: LayerShell::bind(&globals, &qh).context("zwlr_layer_shell_v1")?,
        shm: Shm::bind(&globals, &qh).context("wl_shm")?,
        prompt_manager,
        qh: qh.clone(),
        hub: hub.clone(),
        keyboard: None,
        pointer: None,
        touch: None,
        touches: HashSet::new(),
        modifiers: thornyui_app::Modifiers::default(),
        caps_lock: false,
        layouts: Vec::new(),
        layout: 0,
        press_serial: None,
        active: None,
    };
    WaylandSource::new(connection, queue)
        .insert(event_loop.handle())
        .map_err(|error| anyhow::anyhow!("watch the compositor connection: {error}"))?;
    let (wake, woken) = channel::channel::<()>();
    let wake = Mutex::new(wake);
    hub.set_waker(move || {
        if let Ok(wake) = wake.lock() {
            let _ = wake.send(());
        }
    });
    event_loop
        .handle()
        .insert_source(woken, |_, (), runtime: &mut Runtime| runtime.sync())
        .map_err(|error| anyhow::anyhow!("watch the prompt queue: {error}"))?;
    runtime.sync();
    // A lost compositor connection ends the loop with an error from the Wayland source.
    loop {
        let timeout = runtime.timeout();
        event_loop.dispatch(timeout, &mut runtime)?;
        runtime.service();
    }
}

/// The prompt on screen.
struct Active {
    id: PromptId,
    revision: u64,
    host: AppHost<Dialog>,
    outbox: Outbox,
    layer: LayerSurface,
    prompt: Option<FloatersPromptV1>,
    /// The logical size the compositor configured.
    size: Option<(u32, u32)>,
    /// The logical size last asked for.
    requested: (u32, u32),
    scale: i32,
    pool: Option<SlotPool>,
    frame_pending: bool,
    needs_draw: bool,
    presented: bool,
}

struct Runtime {
    registry: RegistryState,
    seats: SeatState,
    outputs: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    prompt_manager: Option<FloatersPromptManagerV1>,
    qh: QueueHandle<Self>,
    hub: Hub,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    touch: Option<WlTouch>,
    /// The touch points that went down on the prompt and haven't lifted.
    touches: HashSet<i32>,
    modifiers: thornyui_app::Modifiers,
    caps_lock: bool,
    layouts: Vec<Layout>,
    layout: u32,
    /// The serial of the last pointer button press or touch down on the prompt, which a move
    /// needs.
    press_serial: Option<u32>,
    active: Option<Active>,
}

impl Runtime {
    /// Follows the prompt queue: opens, replaces or closes the dialog.
    fn sync(&mut self) {
        let current = self.hub.current();
        match (current, &mut self.active) {
            (None, None) => {}
            (None, Some(_)) => self.close(),
            (Some(snapshot), Some(active)) if active.id == snapshot.id => {
                if active.revision != snapshot.revision {
                    active.revision = snapshot.revision;
                    let _ = active.host.proxy().send(Message::Step(Box::new(snapshot)));
                }
            }
            (Some(snapshot), _) => {
                self.close();
                self.open(&snapshot);
            }
        }
    }

    fn open(&mut self, snapshot: &Snapshot) {
        if self.prompt_manager.is_none() && !cfg!(debug_assertions) {
            self.hub.act(snapshot.id, snapshot.revision, Action::Cancel);
            return;
        }
        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            Layer::Overlay,
            Some(NAMESPACE),
            None,
        );
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        layer.set_size(dialog_width(), INITIAL_HEIGHT);
        let prompt = self.prompt_manager.as_ref().map(|manager| {
            let prompt = manager.get_prompt(layer.wl_surface(), &self.qh, ());
            let context = &snapshot.prompt;
            prompt.set_context(
                context.parent.clone().unwrap_or_default(),
                context.activation_token.clone().unwrap_or_default(),
                context.requester_pid.unwrap_or(0),
            );
            prompt.set_summary(
                snapshot.step.title().to_owned(),
                context.requester.name.clone(),
                context.requester.icon.clone().unwrap_or_default(),
            );
            prompt
        });
        layer.commit();
        let outbox = Outbox::default();
        let mut host = AppHost::new(
            Dialog::new(snapshot.clone(), Rc::clone(&outbox)),
            HostOptions::new(TextSystem::new()),
        );
        host.start(LayerSettings::default());
        // The runtime made the surface itself; the host's requests describe the same window.
        let _ = host.take_requests();
        if prompt.is_none() {
            // Nothing will report activation, so the grant delay starts now.
            let _ = host.proxy().send(Message::Activated);
        }
        let _ = host.proxy().send(self.keyboard_message());
        self.active = Some(Active {
            id: snapshot.id,
            revision: snapshot.revision,
            host,
            outbox,
            layer,
            prompt,
            size: None,
            requested: (dialog_width(), INITIAL_HEIGHT),
            scale: 1,
            pool: None,
            frame_pending: false,
            needs_draw: true,
            presented: false,
        });
    }

    fn close(&mut self) {
        self.touches.clear();
        if let Some(mut active) = self.active.take() {
            active.host.shutdown();
            if let Some(prompt) = active.prompt.take() {
                prompt.destroy();
            }
            // Dropping the layer surface destroys it.
        }
    }

    fn keyboard_message(&self) -> Message {
        Message::Keyboard {
            caps_lock: self.caps_lock,
            layouts: self.layouts.clone(),
            active: usize::try_from(self.layout).unwrap_or(0),
        }
    }

    /// How long the event loop may sleep.
    fn timeout(&self) -> Option<Duration> {
        let active = self.active.as_ref()?;
        if active.host.is_animating(WindowId::MAIN) {
            return Some(ANIMATION_FRAME);
        }
        let now = Instant::now();
        active
            .host
            .next_wake(now)
            .map(|wake| wake.saturating_duration_since(now))
    }

    /// Runs after every wake: timers, answers to the hub, layout and drawing.
    fn service(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        let now = Instant::now();
        active.host.tick(now);
        if active.host.wake(WindowId::MAIN, now) {
            active.needs_draw = true;
        }
        if active.host.is_animating(WindowId::MAIN) {
            active.host.animate(WindowId::MAIN, now);
        }
        for request in active.host.take_requests() {
            // The header is the dialog's only drag area; other window actions mean nothing to
            // a prompt.
            if let HostRequest::Action(_, WindowAction::Drag) = request
                && let (Some(prompt), Some(serial)) = (&active.prompt, self.press_serial)
            {
                prompt._move(serial);
            }
        }
        let (answers, layout) = {
            let mut outgoing = active.outbox.borrow_mut();
            (
                std::mem::take(&mut outgoing.actions),
                outgoing.layout.take(),
            )
        };
        if let (Some(prompt), Some(layout)) = (&active.prompt, layout) {
            prompt.set_keyboard_layout(layout);
        }
        let id = active.id;
        for (revision, action) in answers {
            self.hub.act(id, revision, action);
        }
        self.draw();
    }

    fn draw(&mut self) {
        let qh = self.qh.clone();
        let shm = &self.shm;
        let Some(active) = &mut self.active else {
            return;
        };
        active.host.layout(WindowId::MAIN);
        if let Some((_, card)) = active
            .host
            .named(WindowId::MAIN)
            .into_iter()
            .find(|(name, _)| name == CARD)
        {
            let height = logical(card.height);
            if height > 0 && height != active.requested.1 {
                active.requested.1 = height;
                active.layer.set_size(active.requested.0, height);
                active.layer.commit();
            }
        }
        let Some((width, height)) = active.size else {
            return;
        };
        if active.frame_pending || !(active.needs_draw || active.host.needs_paint(WindowId::MAIN)) {
            return;
        }
        let scale = active.scale.max(1);
        let Some((pixel_width, pixel_height)) = width
            .checked_mul(scale.unsigned_abs())
            .zip(height.checked_mul(scale.unsigned_abs()))
        else {
            return;
        };
        #[expect(
            clippy::cast_precision_loss,
            reason = "output scales are small integers"
        )]
        let mut scene = Scene::new(scale as f32);
        active.host.paint(WindowId::MAIN, &mut scene);
        active.host.end_frame();
        if !commit_frame(shm, &qh, active, &scene, (pixel_width, pixel_height), scale) {
            // Retrying at once would fail the same way; the next change draws again.
            active.needs_draw = false;
            return;
        }
        active.frame_pending = true;
        active.needs_draw = false;
        if !active.presented {
            active.presented = true;
            if let Some(prompt) = &active.prompt {
                prompt.present();
            }
        }
    }

    fn input(&mut self, input: Input) {
        if let Some(active) = &mut self.active {
            active.host.input(WindowId::MAIN, input);
        }
    }

    fn is_active_surface(&self, surface: &WlSurface) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.layer.wl_surface() == surface)
    }
}

/// Draws `scene` into a shared memory buffer of `pixel_width` by `pixel_height` and commits it to
/// the prompt surface. Returns whether a frame went out.
fn commit_frame(
    shm: &Shm,
    qh: &QueueHandle<Runtime>,
    active: &mut Active,
    scene: &Scene,
    (pixel_width, pixel_height): (u32, u32),
    scale: i32,
) -> bool {
    let Some(stride) = pixel_width.checked_mul(4) else {
        return false;
    };
    let Some(len) = usize::try_from(stride)
        .ok()
        .zip(usize::try_from(pixel_height).ok())
        .and_then(|(stride, height)| stride.checked_mul(height))
    else {
        return false;
    };
    let pool = match &mut active.pool {
        Some(pool) => pool,
        None => match SlotPool::new(len, shm) {
            Ok(pool) => active.pool.insert(pool),
            Err(error) => {
                tracing::warn!(%error, "create a shared memory pool");
                return false;
            }
        },
    };
    let (Ok(width_i32), Ok(height_i32), Ok(stride_i32)) = (
        i32::try_from(pixel_width),
        i32::try_from(pixel_height),
        i32::try_from(stride),
    ) else {
        return false;
    };
    let (buffer, canvas) =
        match pool.create_buffer(width_i32, height_i32, stride_i32, wl_shm::Format::Argb8888) {
            Ok(created) => created,
            Err(error) => {
                tracing::warn!(%error, "create a shared memory buffer");
                return false;
            }
        };
    // The pool rounds slots up to 64 bytes, and the renderer takes exactly one frame's pixels.
    let Some(canvas) = canvas.get_mut(..len) else {
        tracing::warn!(len, "the shared memory slot is smaller than the frame");
        return false;
    };
    if !render_into(
        scene,
        pixel_width,
        pixel_height,
        Rgba::TRANSPARENT,
        canvas,
        ChannelOrder::Bgra,
    ) {
        tracing::warn!(pixel_width, pixel_height, "draw the dialog");
        return false;
    }
    let surface = active.layer.wl_surface();
    surface.set_buffer_scale(scale);
    surface.damage_buffer(0, 0, width_i32, height_i32);
    surface.frame(qh, surface.clone());
    if let Err(error) = buffer.attach_to(surface) {
        tracing::warn!(%error, "attach the dialog buffer");
        return false;
    }
    active.layer.commit();
    true
}

fn dialog_width() -> u32 {
    logical(WIDTH)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to the surface sizes the compositor accepts"
)]
fn logical(value: f32) -> u32 {
    value.ceil().clamp(0.0, 16_384.0) as u32
}

impl CompositorHandler for Runtime {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        factor: i32,
    ) {
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.layer.wl_surface() == surface)
        {
            active.scale = factor.max(1);
            active.needs_draw = true;
            if let Some((width, height)) = active.size {
                #[expect(clippy::cast_precision_loss, reason = "small integers")]
                active.host.resized(
                    WindowId::MAIN,
                    Size::new(width as f32, height as f32),
                    active.scale as f32,
                );
            }
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: wayland_client::protocol::wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _: u32) {
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.layer.wl_surface() == surface)
        {
            active.frame_pending = false;
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
}

impl LayerShellHandler for Runtime {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if let Some(active) = self.active.as_ref().filter(|active| active.layer == *layer) {
            tracing::warn!("the compositor closed the prompt surface");
            self.hub.act(active.id, active.revision, Action::Cancel);
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let Some(active) = self.active.as_mut().filter(|active| active.layer == *layer) else {
            return;
        };
        let (width, height) = configure.new_size;
        let size = (
            if width == 0 {
                active.requested.0
            } else {
                width
            },
            if height == 0 {
                active.requested.1
            } else {
                height
            },
        );
        active.size = Some(size);
        active.needs_draw = true;
        #[expect(clippy::cast_precision_loss, reason = "small integers")]
        active.host.resized(
            WindowId::MAIN,
            Size::new(size.0 as f32, size.1 as f32),
            active.scale as f32,
        );
    }
}

impl SeatHandler for Runtime {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard if self.keyboard.is_none() => {
                match self.seats.get_keyboard(qh, &seat, None) {
                    Ok(keyboard) => self.keyboard = Some(keyboard),
                    Err(error) => tracing::warn!(%error, "bind the keyboard"),
                }
            }
            Capability::Pointer if self.pointer.is_none() => {
                match self.seats.get_pointer(qh, &seat) {
                    Ok(pointer) => self.pointer = Some(pointer),
                    Err(error) => tracing::warn!(%error, "bind the pointer"),
                }
            }
            Capability::Touch if self.touch.is_none() => match self.seats.get_touch(qh, &seat) {
                Ok(touch) => self.touch = Some(touch),
                Err(error) => tracing::warn!(%error, "bind the touchscreen"),
            },
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard => {
                if let Some(keyboard) = self.keyboard.take() {
                    keyboard.release();
                }
            }
            Capability::Pointer => {
                if let Some(pointer) = self.pointer.take() {
                    pointer.release();
                }
            }
            Capability::Touch => {
                if let Some(touch) = self.touch.take() {
                    touch.release();
                }
                if !self.touches.is_empty() {
                    self.touches.clear();
                    self.input(Input::TouchCancel);
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
}

impl KeyboardHandler for Runtime {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
        _: &[u32],
        _: &[smithay_client_toolkit::seat::keyboard::Keysym],
    ) {
        if self.is_active_surface(surface)
            && let Some(active) = &mut self.active
        {
            active.host.focus(WindowId::MAIN, true);
        }
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
    ) {
        if self.is_active_surface(surface)
            && let Some(active) = &mut self.active
        {
            active.host.focus(WindowId::MAIN, false);
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        self.input(Input::Key(keys::key_event(
            &event,
            true,
            false,
            self.modifiers,
        )));
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        self.input(Input::Key(keys::key_event(
            &event,
            true,
            true,
            self.modifiers,
        )));
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        self.input(Input::Key(keys::key_event(
            &event,
            false,
            false,
            self.modifiers,
        )));
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        modifiers: SctkModifiers,
        _: RawModifiers,
        layout: u32,
    ) {
        self.modifiers = keys::modifiers(modifiers);
        let changed = self.caps_lock != modifiers.caps_lock || self.layout != layout;
        self.caps_lock = modifiers.caps_lock;
        self.layout = layout;
        self.input(Input::Modifiers(self.modifiers));
        if changed {
            let message = self.keyboard_message();
            if let Some(active) = &self.active {
                let _ = active.host.proxy().send(message);
            }
        }
    }

    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        self.layouts = keys::layouts(&keymap.as_string());
        let message = self.keyboard_message();
        if let Some(active) = &self.active {
            let _ = active.host.proxy().send(message);
        }
    }
}

impl PointerHandler for Runtime {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if !self.is_active_surface(&event.surface) {
                continue;
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "surface coordinates are small"
            )]
            let (x, y) = (event.position.0 as f32, event.position.1 as f32);
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.input(Input::PointerMoved { x, y });
                }
                PointerEventKind::Leave { .. } => self.input(Input::PointerLeft),
                PointerEventKind::Press { button, .. }
                | PointerEventKind::Release { button, .. } => {
                    let pressed = matches!(event.kind, PointerEventKind::Press { .. });
                    if let PointerEventKind::Press { serial, .. } = event.kind {
                        self.press_serial = Some(serial);
                    }
                    self.input(Input::PointerMoved { x, y });
                    self.input(Input::PointerButton {
                        button: keys::pointer_button(button),
                        pressed,
                    });
                }
                PointerEventKind::Axis { .. } => {}
            }
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "touch surface coordinates are small logical positions"
)]
impl TouchHandler for Runtime {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        serial: u32,
        time: u32,
        surface: WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        if !self.is_active_surface(&surface) {
            return;
        }
        self.touches.insert(id);
        self.press_serial = Some(serial);
        self.input(Input::TouchDown {
            id,
            x: position.0 as f32,
            y: position.1 as f32,
            time_ms: time,
        });
    }

    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        _: u32,
        time: u32,
        id: i32,
    ) {
        if self.touches.remove(&id) {
            self.input(Input::TouchUp { id, time_ms: time });
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        time: u32,
        id: i32,
        position: (f64, f64),
    ) {
        if self.touches.contains(&id) {
            self.input(Input::TouchMotion {
                id,
                x: position.0 as f32,
                y: position.1 as f32,
                time_ms: time,
            });
        }
    }

    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
    }

    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch, _: i32, _: f64) {}

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch) {
        if !self.touches.is_empty() {
            self.touches.clear();
            self.input(Input::TouchCancel);
        }
    }
}

impl OutputHandler for Runtime {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl ShmHandler for Runtime {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Runtime {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }

    registry_handlers![OutputState, SeatState];
}

impl Dispatch<FloatersPromptManagerV1, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &FloatersPromptManagerV1,
        _: <FloatersPromptManagerV1 as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<FloatersPromptV1, ()> for Runtime {
    fn event(
        runtime: &mut Self,
        prompt: &FloatersPromptV1,
        event: floaters_prompt_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(active) = runtime
            .active
            .as_mut()
            .filter(|active| active.prompt.as_ref() == Some(prompt))
        else {
            return;
        };
        match event {
            floaters_prompt_v1::Event::Activated => {
                tracing::info!(id = %active.id, "secure mode active");
                let _ = active.host.proxy().send(Message::Activated);
            }
            floaters_prompt_v1::Event::Deferred => {
                tracing::info!(id = %active.id, "prompt deferred until the user opens it");
            }
            floaters_prompt_v1::Event::Closed { reason } => {
                tracing::warn!(id = %active.id, ?reason, "the compositor ended the prompt");
                let (id, revision) = (active.id, active.revision);
                runtime.hub.act(id, revision, Action::Cancel);
            }
            floaters_prompt_v1::Event::Ping { serial } => prompt.pong(serial),
            _ => {}
        }
    }
}

delegate_compositor!(Runtime);
delegate_output!(Runtime);
delegate_shm!(Runtime);
delegate_seat!(Runtime);
delegate_keyboard!(Runtime);
delegate_pointer!(Runtime);
delegate_touch!(Runtime);
delegate_layer!(Runtime);
delegate_registry!(Runtime);
