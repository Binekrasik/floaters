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
//! The `ScreenCast` source picker is an ordinary window that draws its own decorations; dragging
//! its header moves it with `xdg_toplevel.move`. The compositor keeps windows from the warden's
//! connection above other windows.
//!
//! Dragging the dialog's header with the pointer or a finger asks the compositor to move the prompt
//! with `floaters_prompt_v1.move`, and the layout switcher selects layouts with
//! `set_keyboard_layout`. The warden binds no tablet protocol, so a stylus reaches it as the
//! pointer.
pub mod dialog;
mod handlers;
mod keys;
pub mod password;
pub mod picker;
mod widgets;

use self::{
    dialog::{CARD, Dialog, Layout, Message, Outbox, WIDTH},
    picker::{
        CARD_WIDTH, MARGIN, PICKER_CARD, PICKER_WIDTH, PickerApp, PickerConfig, PickerMessage,
        PickerOutbox,
    },
};
use crate::{
    prompt::{
        Action,
        hub::{Hub, PromptId, Snapshot},
    },
    screencast::{
        PICKER_APP_ID, PickerAnswer, PickerRequest, ScreencastCommand, ScreencastHub,
        capture::CaptureManager,
    },
};
use anyhow::{Context as _, Result};
use floaters_protocols::client::{
    floaters_prompt_manager_v1::FloatersPromptManagerV1, floaters_prompt_v1::FloatersPromptV1,
};
use smithay_client_toolkit::{
    compositor::CompositorState,
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm, delegate_touch, delegate_xdg_shell,
    delegate_xdg_window,
    output::OutputState,
    reexports::{
        calloop::{EventLoop, channel},
        calloop_wayland_source::WaylandSource,
    },
    registry::RegistryState,
    seat::SeatState,
    shell::{
        WaylandSurface,
        wlr_layer::{KeyboardInteractivity, Layer, LayerShell, LayerSurface},
        xdg::{
            XdgShell, XdgSurface as _,
            window::{Window, WindowDecorations},
        },
    },
    shm::{Shm, slot::SlotPool},
};
use std::{
    collections::HashSet,
    rc::Rc,
    sync::{Arc, Mutex},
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
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{
        wl_keyboard::WlKeyboard, wl_pointer::WlPointer, wl_shm, wl_surface::WlSurface,
        wl_touch::WlTouch,
    },
};

/// The surface height before the first layout measured the card.
const INITIAL_HEIGHT: u32 = 360;
const NAMESPACE: &str = "floaters-warden";
/// How often animations redraw while something moves.
const ANIMATION_FRAME: Duration = Duration::from_millis(16);

/// Runs the dialogs and screencast capture loop until the compositor connection ends.
///
/// # Errors
/// Returns an error when the compositor can't be reached, lacks the layer shell or goes away.
pub fn run(hub: &Hub, screencast: &ScreencastHub) -> Result<std::convert::Infallible> {
    let connection = Connection::connect_to_env().context("connect to the compositor")?;
    let (globals, mut queue) = registry_queue_init::<Runtime>(&connection)?;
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
    let (wake, woken) = channel::channel::<()>();
    let wake = Arc::new(Mutex::new(wake));
    let make_waker = {
        let wake = Arc::clone(&wake);
        move || {
            let wake = Arc::clone(&wake);
            Arc::new(move || {
                if let Ok(wake) = wake.lock() {
                    let _ = wake.send(());
                }
            })
        }
    };
    let capture = CaptureManager::bind(&globals, &qh, make_waker());
    let mut runtime = Runtime {
        connection: connection.clone(),
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        compositor: CompositorState::bind(&globals, &qh).context("wl_compositor")?,
        layer_shell: LayerShell::bind(&globals, &qh).context("zwlr_layer_shell_v1")?,
        xdg_shell: XdgShell::bind(&globals, &qh).context("xdg_wm_base")?,
        shm: Shm::bind(&globals, &qh).context("wl_shm")?,
        prompt_manager,
        capture,
        screencast: screencast.clone(),
        qh: qh.clone(),
        hub: hub.clone(),
        keyboard: None,
        pointer: None,
        touch: None,
        touches: HashSet::new(),
        picker_touches: HashSet::new(),
        modifiers: thornyui_app::Modifiers::default(),
        caps_lock: false,
        layouts: Vec::new(),
        layout: 0,
        press_serial: None,
        active: None,
        picker: None,
    };
    // Two roundtrips before handing `queue` to `WaylandSource` so wl_output v4, zxdg_output_v1,
    // and ext_foreign_toplevel_list_v1 populate the initial catalog right away.
    queue
        .roundtrip(&mut runtime)
        .context("initial compositor roundtrip")?;
    queue
        .roundtrip(&mut runtime)
        .context("second compositor roundtrip")?;
    runtime.publish_catalog();
    WaylandSource::new(connection, queue)
        .insert(event_loop.handle())
        .map_err(|error| anyhow::anyhow!("watch the compositor connection: {error}"))?;
    {
        let waker = make_waker();
        hub.set_waker(move || waker());
    }
    {
        let waker = make_waker();
        screencast.set_waker(move || waker());
    }
    event_loop
        .handle()
        .insert_source(woken, |_, (), runtime: &mut Runtime| {
            runtime.sync();
            runtime.drain_screencast();
        })
        .map_err(|error| anyhow::anyhow!("watch the prompt and screencast queues: {error}"))?;
    runtime.sync();
    runtime.drain_screencast();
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

/// The regular-desktop `ScreenCast` source picker window on screen.
struct ActivePicker {
    host: AppHost<PickerApp>,
    outbox: PickerOutbox,
    reply: Option<async_channel::Sender<PickerAnswer>>,
    window: Window,
    /// The logical size drawn at, set once the compositor configured the window.
    size: Option<(u32, u32)>,
    /// The content's logical size, the card and its shadow margin.
    requested: (u32, u32),
    scale: i32,
    pool: Option<SlotPool>,
    frame_pending: bool,
    needs_draw: bool,
}

struct Runtime {
    connection: Connection,
    registry: RegistryState,
    seats: SeatState,
    outputs: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    xdg_shell: XdgShell,
    shm: Shm,
    prompt_manager: Option<FloatersPromptManagerV1>,
    capture: CaptureManager,
    screencast: ScreencastHub,
    qh: QueueHandle<Self>,
    hub: Hub,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    touch: Option<WlTouch>,
    /// The touch points that went down on the prompt and haven't lifted.
    touches: HashSet<i32>,
    /// The touch points that went down on the screencast picker and haven't lifted.
    picker_touches: HashSet<i32>,
    modifiers: thornyui_app::Modifiers,
    caps_lock: bool,
    layouts: Vec<Layout>,
    layout: u32,
    /// The serial of the last pointer button press or touch down on the prompt or the picker,
    /// which a move needs.
    press_serial: Option<u32>,
    active: Option<Active>,
    picker: Option<ActivePicker>,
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

    /// Publishes the live outputs and foreign toplevels to [`ScreencastHub`] and any open picker.
    fn publish_catalog(&mut self) {
        self.capture.catalog_dirty = false;
        let catalog = self.capture.build_catalog(&self.outputs);
        self.screencast.set_catalog(catalog.clone());
        if let Some(picker) = &mut self.picker {
            let _ = picker.host.proxy().send(PickerMessage::Catalog(catalog));
            picker.needs_draw = true;
        }
    }

    /// Processes commands from the `ScreenCast` portal backend and events from `PipeWire` streams.
    fn drain_screencast(&mut self) {
        for command in self.screencast.drain_commands() {
            match command {
                ScreencastCommand::OpenPicker(request) => self.open_picker(request),
                ScreencastCommand::CancelPicker => self.close_picker(PickerAnswer::Cancelled),
                ScreencastCommand::StartStream {
                    source,
                    cursor_mode,
                    reply,
                    closed,
                } => {
                    self.capture.start_stream(
                        &source,
                        cursor_mode,
                        &self.outputs,
                        self.pointer.as_ref(),
                        &self.qh,
                        reply,
                        closed,
                    );
                }
                ScreencastCommand::StopStream(stream_id) => {
                    self.capture.stop_stream(stream_id);
                }
            }
        }
        self.capture
            .drain_pipewire_events(self.shm.wl_shm(), &self.qh);
    }

    fn open_picker(&mut self, request: PickerRequest) {
        self.close_picker(PickerAnswer::Cancelled);
        self.publish_catalog();
        let catalog = self.screencast.catalog();
        let config = PickerConfig {
            requester_name: request.requester_name,
            allow_monitors: request.allow_monitors,
            allow_windows: request.allow_windows,
            multiple: request.multiple,
            persist_requested: request.persist_requested,
        };
        let surface = self.compositor.create_surface(&self.qh);
        let window = self
            .xdg_shell
            .create_window(surface, WindowDecorations::None, &self.qh);
        window.set_title(config.title());
        window.set_app_id(PICKER_APP_ID);
        let width = logical(PICKER_WIDTH);
        set_picker_geometry(&window, (width, INITIAL_HEIGHT));
        window.commit();
        let outbox = PickerOutbox::default();
        let mut host = AppHost::new(
            PickerApp::new(config, catalog, Rc::clone(&outbox)),
            HostOptions::new(TextSystem::new()),
        );
        host.start(LayerSettings::default());
        let _ = host.take_requests();
        self.picker = Some(ActivePicker {
            host,
            outbox,
            reply: Some(request.reply),
            window,
            size: None,
            requested: (width, INITIAL_HEIGHT),
            scale: 1,
            pool: None,
            frame_pending: false,
            needs_draw: true,
        });
    }

    fn close_picker(&mut self, answer: PickerAnswer) {
        self.picker_touches.clear();
        if let Some(mut picker) = self.picker.take() {
            picker.host.shutdown();
            if let Some(reply) = picker.reply.take() {
                let _ = reply.try_send(answer);
            }
        }
    }

    /// How long the event loop may sleep.
    fn timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let prompt_timeout = self.active.as_ref().and_then(|active| {
            if active.host.is_animating(WindowId::MAIN) {
                return Some(ANIMATION_FRAME);
            }
            active
                .host
                .next_wake(now)
                .map(|wake| wake.saturating_duration_since(now))
        });
        let picker_timeout = self.picker.as_ref().and_then(|picker| {
            if picker.host.is_animating(WindowId::MAIN) {
                return Some(ANIMATION_FRAME);
            }
            picker
                .host
                .next_wake(now)
                .map(|wake| wake.saturating_duration_since(now))
        });
        let capture_timeout = self.capture.next_deadline(now);
        [prompt_timeout, picker_timeout, capture_timeout]
            .into_iter()
            .flatten()
            .min()
    }

    /// Runs after every wake: screencast events, timers, answers, layout and drawing.
    fn service(&mut self) {
        if self.capture.catalog_dirty {
            self.publish_catalog();
        }
        self.drain_screencast();
        self.capture.pump_due_streams(&self.qh);
        let now = Instant::now();
        if let Some(active) = &mut self.active {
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
        }
        if let Some(picker) = &mut self.picker {
            picker.host.tick(now);
            if picker.host.wake(WindowId::MAIN, now) {
                picker.needs_draw = true;
            }
            if picker.host.is_animating(WindowId::MAIN) {
                picker.host.animate(WindowId::MAIN, now);
            }
            for request in picker.host.take_requests() {
                // The header is the picker's only drag area; it draws no other window controls
                // but the close button, which answers through close_requested.
                if let HostRequest::Action(_, WindowAction::Drag) = request
                    && let (Some(seat), Some(serial)) =
                        (self.seats.seats().next(), self.press_serial)
                {
                    picker.window.move_(&seat, serial);
                }
            }
            let answer = picker.outbox.borrow_mut().take();
            if let Some(answer) = answer {
                self.close_picker(answer);
            }
        }
        self.draw();
        self.draw_picker();
        let _ = self.connection.flush();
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

    fn draw_picker(&mut self) {
        let qh = self.qh.clone();
        let shm = &self.shm;
        let Some(picker) = &mut self.picker else {
            return;
        };
        picker.host.layout(WindowId::MAIN);
        if let Some((_, card)) = picker
            .host
            .named(WindowId::MAIN)
            .into_iter()
            .find(|(name, _)| name == PICKER_CARD)
        {
            let height = logical(card.height);
            if height > 0 && height != picker.requested.1 {
                // The window takes the content's height; the next frame commits the new limits
                // with a buffer of that size.
                picker.requested.1 = height;
                set_picker_geometry(&picker.window, picker.requested);
                if picker.size.is_some() {
                    picker.size = Some(picker.requested);
                    picker.needs_draw = true;
                    #[expect(clippy::cast_precision_loss, reason = "small integers")]
                    picker.host.resized(
                        WindowId::MAIN,
                        Size::new(picker.requested.0 as f32, height as f32),
                        picker.scale as f32,
                    );
                }
            }
        }
        let Some((width, height)) = picker.size else {
            return;
        };
        if picker.frame_pending || !(picker.needs_draw || picker.host.needs_paint(WindowId::MAIN)) {
            return;
        }
        let scale = picker.scale.max(1);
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
        picker.host.paint(WindowId::MAIN, &mut scene);
        picker.host.end_frame();
        if !commit_surface_frame(
            shm,
            &qh,
            picker.window.wl_surface(),
            &mut picker.pool,
            &scene,
            (pixel_width, pixel_height),
            scale,
        ) {
            picker.needs_draw = false;
            return;
        }
        picker.frame_pending = true;
        picker.needs_draw = false;
    }

    fn input(&mut self, input: Input) {
        if let Some(active) = &mut self.active {
            active.host.input(WindowId::MAIN, input);
        } else if let Some(picker) = &mut self.picker {
            picker.host.input(WindowId::MAIN, input);
        }
    }

    fn input_for(&mut self, surface: &WlSurface, input: Input) {
        if self.is_active_surface(surface) {
            if let Some(active) = &mut self.active {
                active.host.input(WindowId::MAIN, input);
            }
        } else if self.is_picker_surface(surface)
            && let Some(picker) = &mut self.picker
        {
            picker.host.input(WindowId::MAIN, input);
        }
    }

    fn is_active_surface(&self, surface: &WlSurface) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.layer.wl_surface() == surface)
    }

    fn is_picker_surface(&self, surface: &WlSurface) -> bool {
        self.picker
            .as_ref()
            .is_some_and(|picker| picker.window.wl_surface() == surface)
    }
}

/// Draws `scene` into a shared memory buffer of `pixel_width` by `pixel_height` and commits it to
/// `surface`. Returns whether a frame went out.
fn commit_surface_frame(
    shm: &Shm,
    qh: &QueueHandle<Runtime>,
    surface: &WlSurface,
    pool_slot: &mut Option<SlotPool>,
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
    let pool = match pool_slot {
        Some(pool) => pool,
        None => match SlotPool::new(len, shm) {
            Ok(pool) => pool_slot.insert(pool),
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
    surface.set_buffer_scale(scale);
    surface.damage_buffer(0, 0, width_i32, height_i32);
    surface.frame(qh, surface.clone());
    if let Err(error) = buffer.attach_to(surface) {
        tracing::warn!(%error, "attach the dialog buffer");
        return false;
    }
    surface.commit();
    true
}

fn commit_frame(
    shm: &Shm,
    qh: &QueueHandle<Runtime>,
    active: &mut Active,
    scene: &Scene,
    size: (u32, u32),
    scale: i32,
) -> bool {
    commit_surface_frame(
        shm,
        qh,
        active.layer.wl_surface(),
        &mut active.pool,
        scene,
        size,
        scale,
    )
}

/// Gives the picker window the geometry of its card inside the `size` surface, shadow margin
/// excluded, and fixes the window at that size.
fn set_picker_geometry(window: &Window, size: (u32, u32)) {
    let margin = logical(MARGIN);
    let card = (
        logical(CARD_WIDTH),
        size.1.saturating_sub(margin.saturating_mul(2)).max(1),
    );
    window.set_window_geometry(margin, margin, card.0, card.1);
    window.set_min_size(Some(card));
    window.set_max_size(Some(card));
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

delegate_compositor!(Runtime);
delegate_output!(Runtime);
delegate_shm!(Runtime);
delegate_seat!(Runtime);
delegate_keyboard!(Runtime);
delegate_pointer!(Runtime);
delegate_touch!(Runtime);
delegate_layer!(Runtime);
delegate_xdg_shell!(Runtime);
delegate_xdg_window!(Runtime);
delegate_registry!(Runtime);
