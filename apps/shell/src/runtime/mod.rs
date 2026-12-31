//! Wayland layer-shell runtime, `calloop` event loop, timers, background jobs and frame
//! presentation for `floaters-shell`.
//!
//! All shell state and Wayland protocol handling live on the main thread inside one `calloop`
//! event loop. Blocking work (IPC, catalog discovery, icon decoding, wallpaper decoding) runs on
//! owned worker threads that wake the loop through a [`Ping`] and join cleanly on shutdown.
mod context;
mod draw;
pub(crate) mod gpu;
mod handlers;
pub(crate) mod input;
pub(crate) mod ipc;
pub(crate) mod service;
mod surface;
pub(crate) mod surface_protocols;

pub(crate) use context::ShellContext;
use handlers::describe_output;

use self::{
    gpu::Gpu,
    surface::{Scale, Surface},
};
use crate::{
    app::Shell,
    model::{
        catalog::{Catalog, DirectoryStamp},
        groups::GroupKey,
    },
    runtime::{
        service::ServiceChannels,
        surface_protocols::{BlurRequest, NamedSession, PreviewRequest, ProtocolManagers},
    },
    ui::a11y::{A11yInbox, BuiltTree, IncomingAction},
    wallpaper::WallpaperImage,
};
use anyhow::{Context as _, Result, anyhow};
use floaters_protocols::client::{
    floaters_shell_surface_effects_v1::FloatersShellSurfaceEffectsV1,
    floaters_shell_surface_manager_v1::FloatersShellSurfaceManagerV1,
    floaters_switcher_content_manager_v1::FloatersSwitcherContentManagerV1,
    floaters_switcher_surface_content_v1::FloatersSwitcherSurfaceContentV1,
};
use smithay_client_toolkit::{
    compositor::CompositorState,
    data_device_manager::{
        DataDeviceManagerState, data_device::DataDevice, data_offer::DragOffer,
        data_source::DragSource,
    },
    delegate_compositor, delegate_data_device, delegate_keyboard, delegate_layer, delegate_output,
    delegate_pointer, delegate_registry, delegate_seat, delegate_shm, delegate_touch,
    output::OutputState,
    reexports::{
        calloop::{EventLoop, LoopHandle, ping::Ping},
        calloop_wayland_source::WaylandSource,
    },
    registry::RegistryState,
    seat::SeatState,
    shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell},
    shm::Shm,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use thornyui::{Glyphs, Image, Rect, Rgba, TextSystem};
use thornyui_widgets::Modifiers;
use wayland_client::{
    Connection, Proxy, QueueHandle,
    backend::ObjectId,
    delegate_noop,
    globals::registry_queue_init,
    protocol::{
        wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat,
        wl_surface::WlSurface, wl_touch::WlTouch,
    },
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};

pub(crate) use smithay_client_toolkit::shell::wlr_layer::{
    Anchor as LayerAnchor, KeyboardInteractivity as LayerKeyboard, Layer as ShellLayer,
};

/// Stable identifier for a connected Wayland output (`wl_output` global id).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct DisplayId(pub(crate) u32);

impl From<DisplayId> for u64 {
    fn from(id: DisplayId) -> Self {
        Self::from(id.0)
    }
}

/// Geometry of a connected Wayland output in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DisplayInfo {
    pub(crate) id: DisplayId,
    pub(crate) origin: (i64, i64),
    pub(crate) size: (u32, u32),
}

/// Unique identifier for one open shell layer surface; never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SurfaceId(pub(crate) u64);

/// Unique identifier for a scheduled timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct TimerId(u64);

/// What a scheduled timer triggers when it fires.
#[derive(Clone, Debug)]
pub(crate) enum TimerAction {
    CatalogPoll,
    PublishRetry,
    Prerender,
    ClockTick,
    HoverOpen {
        display: DisplayId,
        key: GroupKey,
    },
    BarTooltip {
        display: DisplayId,
        text: String,
        rect: Rect,
    },
    PickerHide,
    /// Brings up this window, which an item being dragged is held over.
    RaiseHeld(u64),
    /// Ends the panel move or resize of the picker with this session.
    PickerSettle(u64),
    /// Names the application under the pointer in the sound panel with this id.
    SoundTooltip(u64),
    /// Ends the glide of the sound popup with this id.
    SoundSettle(u64),
    DismissFallback(SurfaceId),
    /// Hides the volume slider after the last change.
    VolumeHide,
}

/// Result produced by an owned background worker thread.
pub(crate) enum BackgroundResult {
    CatalogStamp {
        stamp: DirectoryStamp,
        catalog: Option<Catalog>,
    },
    Icons(Vec<(crate::ui::icon_cache::IconKey, Arc<Image>)>),
    Wallpaper {
        display: DisplayId,
        generation: u64,
        image: Option<WallpaperImage>,
    },
}

/// How to open a layer-shell surface.
pub(crate) struct LayerSpec {
    pub(crate) display: DisplayId,
    pub(crate) namespace: String,
    pub(crate) layer: Layer,
    pub(crate) anchor: Anchor,
    pub(crate) size: (u32, u32),
    pub(crate) exclusive_zone: i32,
    pub(crate) margin: (i32, i32, i32, i32),
    pub(crate) keyboard: KeyboardInteractivity,
    pub(crate) input_region: Option<Vec<Rect>>,
    pub(crate) title: String,
    pub(crate) a11y: bool,
    pub(crate) has_effects: bool,
    pub(crate) has_session_name: bool,
}

/// How a frame updates the switcher session name protocol on a surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SessionNameUpdate {
    #[default]
    Keep,
    Set(NamedSession),
    Clear,
}

/// How a frame updates the Wayland input region on a surface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum InputRegionUpdate {
    #[default]
    Keep,
    Set(Option<Vec<Rect>>),
}

/// Per-frame metadata returned alongside the painted `Scene`.
pub(crate) struct PaintOutput {
    pub(crate) clear: Rgba,
    pub(crate) blur: Option<BlurRequest>,
    pub(crate) reduced_motion: bool,
    pub(crate) animating: bool,
    /// When the surface next needs a frame although nothing animates, such as for a text
    /// caret's blink.
    pub(crate) repaint_at: Option<Instant>,
    pub(crate) previews: Option<Vec<PreviewRequest>>,
    pub(crate) session_name: SessionNameUpdate,
    pub(crate) input_region: InputRegionUpdate,
    pub(crate) a11y: Option<BuiltTree>,
}

impl Default for PaintOutput {
    fn default() -> Self {
        Self {
            clear: Rgba::TRANSPARENT,
            blur: None,
            reduced_motion: false,
            animating: false,
            repaint_at: None,
            previews: None,
            session_name: SessionNameUpdate::Keep,
            input_region: InputRegionUpdate::Keep,
            a11y: None,
        }
    }
}

struct TimerEntry {
    id: TimerId,
    at: Instant,
    action: TimerAction,
}

/// Owned background threads, reaped as they complete and joined on shutdown.
#[derive(Default)]
struct BackgroundTasks {
    handles: Vec<JoinHandle<()>>,
}

impl BackgroundTasks {
    fn spawn(
        &mut self,
        sender: Sender<BackgroundResult>,
        ping: Ping,
        task: impl FnOnce() -> BackgroundResult + Send + 'static,
    ) {
        self.reap();
        match thread::Builder::new()
            .name("floaters-shell-bg".to_owned())
            .spawn(move || {
                let result = task();
                if sender.send(result).is_ok() {
                    ping.ping();
                }
            }) {
            Ok(handle) => self.handles.push(handle),
            Err(error) => eprintln!("floaters-shell: spawn background task: {error}"),
        }
    }

    fn reap(&mut self) {
        let mut remaining = Vec::with_capacity(self.handles.len());
        for handle in self.handles.drain(..) {
            if handle.is_finished() {
                if handle.join().is_err() {
                    eprintln!("floaters-shell: background task panicked");
                }
            } else {
                remaining.push(handle);
            }
        }
        self.handles = remaining;
    }

    fn shutdown(&mut self) {
        for handle in self.handles.drain(..) {
            if handle.join().is_err() {
                eprintln!("floaters-shell: background task panicked");
            }
        }
    }
}

/// Resources owned for the duration of an active Wayland tray-icon drag.
struct ActiveDrag {
    source: DragSource,
    icon_surface: WlSurface,
    _icon_buffers: floaters_ui::shm::Buffers,
}

impl Drop for ActiveDrag {
    fn drop(&mut self) {
        self.icon_surface.destroy();
    }
}

struct SeatEntry {
    seat: WlSeat,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    touch: Option<WlTouch>,
    data_device: Option<DataDevice>,
    keyboard_focus: Option<SurfaceId>,
    pointer_focus: Option<SurfaceId>,
    last_pointer_press: Option<(SurfaceId, u32)>,
    last_touch_press: Option<(SurfaceId, u32)>,
    active_offer: Option<(SurfaceId, DragOffer)>,
    /// The surface under an application's item, until the drag leaves it. That also comes for a
    /// surface that closed meanwhile.
    item_over: Option<SurfaceId>,
    touch_points: HashMap<i32, (SurfaceId, (f32, f32))>,
    modifiers: Modifiers,
}

impl SeatEntry {
    fn new(seat: WlSeat, data_device: Option<DataDevice>) -> Self {
        Self {
            seat,
            keyboard: None,
            pointer: None,
            touch: None,
            data_device,
            keyboard_focus: None,
            pointer_focus: None,
            last_pointer_press: None,
            last_touch_press: None,
            active_offer: None,
            item_over: None,
            touch_points: HashMap::new(),
            modifiers: Modifiers::default(),
        }
    }

    fn forget(&mut self, id: SurfaceId) {
        if self.keyboard_focus == Some(id) {
            self.keyboard_focus = None;
        }
        if self.pointer_focus == Some(id) {
            self.pointer_focus = None;
        }
        if self
            .last_pointer_press
            .is_some_and(|(surface, _)| surface == id)
        {
            self.last_pointer_press = None;
        }
        if self
            .last_touch_press
            .is_some_and(|(surface, _)| surface == id)
        {
            self.last_touch_press = None;
        }
        if self.active_offer.as_ref().is_some_and(|(s, _)| *s == id) {
            self.active_offer = None;
        }
        self.touch_points.retain(|_, (surface, _)| *surface != id);
    }
}

struct Globals {
    registry: RegistryState,
    compositor: CompositorState,
    outputs: OutputState,
    seats: SeatState,
    layer_shell: LayerShell,
    shm: Shm,
    data_device_manager: Option<DataDeviceManagerState>,
    viewporter: Option<WpViewporter>,
    fractional_scale: Option<WpFractionalScaleManagerV1>,
    protocols: ProtocolManagers,
}

/// Runtime state accessible to `Shell` through [`ShellContext`].
pub(crate) struct RuntimeInner {
    qh: QueueHandle<RuntimeState>,
    globals: Globals,
    displays: Vec<DisplayInfo>,
    wl_outputs: HashMap<DisplayId, WlOutput>,
    surfaces: BTreeMap<SurfaceId, Surface>,
    surface_by_wl: HashMap<ObjectId, SurfaceId>,
    next_surface_id: u64,
    seats: Vec<SeatEntry>,
    active_drag: Option<ActiveDrag>,
    a11y: A11yInbox,
    text: TextSystem,
    glyphs: Glyphs,
    timers: Vec<TimerEntry>,
    next_timer_id: u64,
    bg_sender: Sender<BackgroundResult>,
    bg_receiver: Receiver<BackgroundResult>,
    bg_tasks: BackgroundTasks,
    ping: Ping,
    exit: bool,
    failure: Option<anyhow::Error>,
}

struct RuntimeState {
    connection: Connection,
    loop_handle: LoopHandle<'static, Self>,
    gpu: Gpu,
    inner: RuntimeInner,
    shell: Shell,
    channels: ServiceChannels,
    wake_pending: bool,
}

impl RuntimeState {
    fn surface_for(&self, surface: &WlSurface) -> Option<SurfaceId> {
        self.inner.surface_by_wl.get(&surface.id()).copied()
    }

    fn seat_index(&self, seat: &WlSeat) -> Option<usize> {
        self.inner
            .seats
            .iter()
            .position(|entry| entry.seat == *seat)
    }

    fn add_seat(&mut self, seat: WlSeat) -> usize {
        if let Some(index) = self.seat_index(&seat) {
            return index;
        }
        let data_device = self
            .inner
            .globals
            .data_device_manager
            .as_ref()
            .map(|ddm| ddm.get_data_device(&self.inner.qh, &seat));
        self.inner.seats.push(SeatEntry::new(seat, data_device));
        self.inner.seats.len() - 1
    }

    fn keyboard_seat(&self, keyboard: &WlKeyboard) -> Option<usize> {
        self.inner
            .seats
            .iter()
            .position(|seat| seat.keyboard.as_ref() == Some(keyboard))
    }

    /// Rebuilds the display list from the bound outputs, leaving out `gone`.
    ///
    /// sctk reports a removed output before it drops it from [`OutputState::outputs`], so the
    /// removal handler passes it as `gone`. Counting it as connected would keep its display
    /// served, and compositors reuse global names: the same output enabled again comes back
    /// under the same [`DisplayId`] and would never get its taskbar and wallpaper.
    fn sync_outputs(&mut self, gone: Option<&WlOutput>) {
        let mut displays = Vec::new();
        let mut wl_outputs = HashMap::new();
        for output in self.inner.globals.outputs.outputs() {
            if gone == Some(&output) {
                continue;
            }
            if let Some(info) = self.inner.globals.outputs.info(&output)
                && let Some(desc) = describe_output(&info)
            {
                wl_outputs.insert(desc.id, output);
                displays.push(desc);
            }
        }
        displays.sort_by_key(|display| display.id);
        self.inner.displays = displays;
        self.inner.wl_outputs = wl_outputs;
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        self.shell.reconcile_displays(&mut cx);
    }

    fn set_scale(&mut self, id: SurfaceId, scale: Scale) {
        let size = if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            if surface.scale == scale {
                return;
            }
            surface.scale = scale;
            surface.dirty = true;
            surface.respond = true;
            surface.size
        } else {
            return;
        };
        if let Some((width, height)) = size {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .surface_configured(id, width, height, scale.factor(), &mut cx);
        }
    }

    fn refocus(&mut self, id: SurfaceId) {
        let focused = self
            .inner
            .seats
            .iter()
            .any(|seat| seat.keyboard_focus == Some(id));
        let changed = if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            if surface.focused == focused {
                false
            } else {
                surface.focused = focused;
                if let Some(a11y) = &mut surface.a11y {
                    a11y.set_focused(focused);
                }
                true
            }
        } else {
            false
        };
        if changed {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.surface_focused(id, focused, &mut cx);
        }
    }

    fn drain_external(&mut self) {
        // 1. Latest snapshot
        if let Some(snapshot) = self.channels.take_snapshot() {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.apply_snapshot(snapshot, &mut cx);
        }
        // 2. Service events
        for event in self.channels.drain_events() {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_service_event(event, &mut cx);
        }
        // 3. Background job results
        let mut results = Vec::new();
        while let Ok(result) = self.inner.bg_receiver.try_recv() {
            results.push(result);
        }
        self.inner.bg_tasks.reap();
        for result in results {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_background_result(result, &mut cx);
        }
        // 4. AT-SPI actions
        let actions: Vec<IncomingAction> = self.inner.a11y.drain();
        for incoming in actions {
            let target = self
                .inner
                .surfaces
                .get(&incoming.surface)
                .and_then(|surface| surface.a11y.as_ref())
                .and_then(|a11y| a11y.target(incoming.request.target_node).cloned());
            if let Some(target) = target {
                let mut cx = ShellContext {
                    inner: &mut self.inner,
                };
                self.shell.handle_a11y_action(
                    incoming.surface,
                    target,
                    incoming.request.action,
                    &mut cx,
                );
            }
        }
        // 5. Due timers
        let now = Instant::now();
        let mut due = Vec::new();
        self.inner.timers.retain(|entry| {
            if entry.at <= now {
                due.push((entry.at, entry.action.clone()));
                false
            } else {
                true
            }
        });
        due.sort_by_key(|(at, _)| *at);
        for (_, action) in due {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_timer(action, &mut cx);
        }
        let now = Instant::now();
        for surface in self.inner.surfaces.values_mut() {
            if surface.anim_retry.is_some_and(|at| at <= now) {
                surface.anim_retry = None;
                surface.dirty = true;
            }
        }
    }

    fn next_timeout(&self) -> Option<Duration> {
        let timer = self.inner.timers.iter().map(|entry| entry.at).min();
        let retry = self
            .inner
            .surfaces
            .values()
            .filter_map(|surface| surface.anim_retry)
            .min();
        let earliest = match (timer, retry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }?;
        Some(earliest.saturating_duration_since(Instant::now()))
    }
}

/// Connects to Wayland, starts `shell`, and runs the event loop until exit or fatal error.
#[expect(
    clippy::too_many_lines,
    reason = "Wayland globals setup and main calloop dispatch loop"
)]
pub(crate) fn run(
    shell: Shell,
    channels: ServiceChannels,
    ping: Ping,
    ping_source: smithay_client_toolkit::reexports::calloop::ping::PingSource,
) -> Result<()> {
    let connection = Connection::connect_to_env().context("connect to Wayland compositor")?;
    let (globals_list, mut queue) =
        registry_queue_init::<RuntimeState>(&connection).context("read Wayland globals")?;
    let qh = queue.handle();

    let registry = RegistryState::new(&globals_list);
    let compositor = CompositorState::bind(&globals_list, &qh).context("bind wl_compositor")?;
    let outputs = OutputState::new(&globals_list, &qh);
    let seats = SeatState::new(&globals_list, &qh);
    let layer_shell = LayerShell::bind(&globals_list, &qh).context("bind zwlr_layer_shell_v1")?;
    let shm = Shm::bind(&globals_list, &qh).context("bind wl_shm")?;
    let data_device_manager = DataDeviceManagerState::bind(&globals_list, &qh).ok();
    let viewporter = globals_list.bind::<WpViewporter, _, _>(&qh, 1..=1, ()).ok();
    let fractional_scale = globals_list
        .bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ())
        .ok();
    let protocols = ProtocolManagers::bind(&globals_list, &qh);

    let mut event_loop: EventLoop<'static, RuntimeState> =
        EventLoop::try_new().context("create calloop event loop")?;
    let loop_handle = event_loop.handle();

    loop_handle
        .insert_source(ping_source, |(), (), state| {
            state.wake_pending = true;
        })
        .map_err(|error| anyhow!("register wakeup source: {error}"))?;

    let gpu = Gpu::new(&connection);
    let (bg_sender, bg_receiver) = mpsc::channel();
    let a11y = A11yInbox::new(ping.clone());
    let inner = RuntimeInner {
        qh,
        globals: Globals {
            registry,
            compositor,
            outputs,
            seats,
            layer_shell,
            shm,
            data_device_manager,
            viewporter,
            fractional_scale,
            protocols,
        },
        displays: Vec::new(),
        wl_outputs: HashMap::new(),
        surfaces: BTreeMap::new(),
        surface_by_wl: HashMap::new(),
        next_surface_id: 1,
        seats: Vec::new(),
        active_drag: None,
        a11y,
        text: TextSystem::new(),
        glyphs: Glyphs::new(),
        timers: Vec::new(),
        next_timer_id: 1,
        bg_sender,
        bg_receiver,
        bg_tasks: BackgroundTasks::default(),
        ping,
        exit: false,
        failure: None,
    };

    let mut state = RuntimeState {
        connection,
        loop_handle,
        gpu,
        inner,
        shell,
        channels,
        wake_pending: false,
    };

    // Two roundtrips before handing `queue` to `WaylandSource`: the first delivers `wl_output`
    // and `wl_seat` events (and lets `OutputState` request `zxdg_output_v1`), and the second
    // delivers `xdg_output` logical geometry so `displays` is populated before opening surfaces.
    queue
        .roundtrip(&mut state)
        .context("initial Wayland roundtrip")?;
    queue
        .roundtrip(&mut state)
        .context("secondary Wayland roundtrip")?;
    WaylandSource::new(state.connection.clone(), queue)
        .insert(state.loop_handle.clone())
        .map_err(|error| anyhow!("register Wayland source: {error}"))?;

    // Start the shell now that outputs are populated.
    state.sync_outputs(None);
    {
        let mut cx = ShellContext {
            inner: &mut state.inner,
        };
        state.shell.start(&mut cx);
    }
    state.drain_external();
    state.draw_dirty();

    while !state.inner.exit {
        let timeout = if state.inner.surfaces.values().any(Surface::wants_draw) {
            Some(Duration::from_millis(8))
        } else {
            state.next_timeout()
        };
        if let Err(error) = event_loop.dispatch(timeout, &mut state) {
            state.inner.failure = Some(anyhow!("event loop error: {error}"));
            break;
        }
        state.wake_pending = false;
        state.drain_external();
        state.draw_dirty();
    }

    // Tear down active drags and GPU targets before Wayland surfaces and join background workers.
    state.inner.active_drag = None;
    state.inner.surfaces.clear();
    state.inner.bg_tasks.shutdown();
    state.inner.failure.take().map_or(Ok(()), Err)
}

delegate_compositor!(RuntimeState);
delegate_data_device!(RuntimeState);
delegate_output!(RuntimeState);
delegate_shm!(RuntimeState);
delegate_seat!(RuntimeState);
delegate_keyboard!(RuntimeState);
delegate_pointer!(RuntimeState);
delegate_touch!(RuntimeState);
delegate_layer!(RuntimeState);
delegate_registry!(RuntimeState);

delegate_noop!(RuntimeState: ignore WpViewporter);
delegate_noop!(RuntimeState: ignore WpViewport);
delegate_noop!(RuntimeState: ignore WpFractionalScaleManagerV1);
delegate_noop!(RuntimeState: ignore FloatersSwitcherContentManagerV1);
delegate_noop!(RuntimeState: ignore FloatersSwitcherSurfaceContentV1);
delegate_noop!(RuntimeState: ignore FloatersShellSurfaceManagerV1);
delegate_noop!(RuntimeState: ignore FloatersShellSurfaceEffectsV1);
