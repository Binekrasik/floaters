//! Wayland layer-shell runtime, `calloop` event loop, timers, background jobs and frame
//! presentation for `floaters-shell`.
//!
//! All shell state and Wayland protocol handling live on the main thread inside one `calloop`
//! event loop. Blocking work (IPC, catalog discovery, icon decoding, wallpaper decoding) runs on
//! owned worker threads that wake the loop through a [`Ping`] and join cleanly on shutdown.
pub(crate) mod gpu;
pub(crate) mod input;
pub(crate) mod ipc;
pub(crate) mod service;
mod surface;
pub(crate) mod surface_protocols;

use self::{
    gpu::{Gpu, Presented, present_drag_icon, present_software},
    input::{DragEvent, KeyEvent, Modifiers, PointerButton, PointerEvent},
    surface::{AppliedScale, Frames, Scale, Surface},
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
    compositor::{CompositorHandler, CompositorState, Region as WlRegion},
    data_device_manager::{
        DataDeviceManagerState, WritePipe,
        data_device::{DataDevice, DataDeviceData, DataDeviceHandler},
        data_offer::{DataOfferHandler, DragOffer},
        data_source::{DataSourceHandler, DragSource},
    },
    delegate_compositor, delegate_data_device, delegate_keyboard, delegate_layer, delegate_output,
    delegate_pointer, delegate_registry, delegate_seat, delegate_shm, delegate_touch,
    output::{OutputHandler, OutputInfo, OutputState},
    reexports::{
        calloop::{EventLoop, LoopHandle, ping::Ping},
        calloop_wayland_source::WaylandSource,
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{
            KeyEvent as SctkKeyEvent, KeyboardHandler, Keysym, Modifiers as SctkModifiers,
            RawModifiers, RepeatInfo,
        },
        pointer::{AxisScroll, PointerEvent as SctkPointerEvent, PointerEventKind, PointerHandler},
        touch::TouchHandler,
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler},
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
use thornyui::{Bounds, Glyphs, Image, Rect, Rgba, Scene, TextSystem, geometry::coordinate};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    backend::ObjectId,
    delegate_noop,
    globals::registry_queue_init,
    protocol::{
        wl_data_device::WlDataDevice,
        wl_data_device_manager::DndAction,
        wl_data_source::WlDataSource,
        wl_keyboard::WlKeyboard,
        wl_output::WlOutput,
        wl_pointer::{self, WlPointer},
        wl_seat::WlSeat,
        wl_surface::WlSurface,
        wl_touch::WlTouch,
    },
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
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
    /// Ends the panel move or resize of the picker with this session.
    PickerSettle(u64),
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

/// Per-frame metadata returned alongside the painted [`Scene`].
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

/// Private MIME type for internal tray-icon drag-and-drop operations.
const TRAY_DRAG_MIME: &str = "application/x-floaters-tray-item";

/// Resources owned for the duration of an active Wayland tray-icon drag.
struct ActiveDrag {
    source: DragSource,
    icon_surface: WlSurface,
    _icon_buffers: Option<gpu::SoftwareBuffers>,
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

/// Capability handle passed to [`Shell`] methods during event handling.
pub(crate) struct ShellContext<'a> {
    inner: &'a mut RuntimeInner,
}

impl ShellContext<'_> {
    pub(crate) fn displays(&self) -> &[DisplayInfo] {
        &self.inner.displays
    }

    pub(crate) fn display(&self, id: DisplayId) -> Option<&DisplayInfo> {
        self.inner.displays.iter().find(|display| display.id == id)
    }

    pub(crate) fn open_layer(&mut self, spec: LayerSpec) -> SurfaceId {
        let id = SurfaceId(self.inner.next_surface_id);
        self.inner.next_surface_id += 1;
        let qh = &self.inner.qh;
        let wl_surface = self.inner.globals.compositor.create_surface(qh);
        let output = self.inner.wl_outputs.get(&spec.display);
        let layer = self.inner.globals.layer_shell.create_layer_surface(
            qh,
            wl_surface,
            spec.layer,
            Some(spec.namespace),
            output,
        );
        layer.set_anchor(spec.anchor);
        layer.set_size(spec.size.0, spec.size.1);
        layer.set_exclusive_zone(spec.exclusive_zone);
        layer.set_margin(spec.margin.0, spec.margin.1, spec.margin.2, spec.margin.3);
        layer.set_keyboard_interactivity(spec.keyboard);

        let wl_surface = layer.wl_surface().clone();
        let viewport = self
            .inner
            .globals
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&wl_surface, qh, ()));
        let fractional = self
            .inner
            .globals
            .fractional_scale
            .as_ref()
            .map(|fs| fs.get_fractional_scale(&wl_surface, qh, id));
        let effects = spec
            .has_effects
            .then(|| {
                self.inner
                    .globals
                    .protocols
                    .surface_effects(&wl_surface, qh)
            })
            .flatten();
        let session_name = spec
            .has_session_name
            .then(|| self.inner.globals.protocols.session_name(&wl_surface, qh))
            .flatten();
        let a11y = spec
            .a11y
            .then(|| self.inner.a11y.create_surface(id, spec.title));

        if let Some(region) = &spec.input_region {
            apply_input_region(&self.inner.globals.compositor, &wl_surface, Some(region));
        }

        layer.commit();

        let wl_id = wl_surface.id();
        self.inner.surface_by_wl.insert(wl_id, id);
        self.inner.surfaces.insert(
            id,
            Surface {
                target: None,
                software: None,
                effects,
                session_name,
                last_session_name: surface::LastSessionName::Unset,
                viewport,
                fractional,
                a11y,
                layer,
                frames: Frames::default(),
                size: None,
                scale: Scale::Integer(1),
                applied_scale: AppliedScale::default(),
                input_region: spec.input_region,
                input_region_applied: true,
                frame_pending: false,
                animating: false,
                anim_retry: None,
                dirty: true,
                respond: false,
                focused: false,
                dismissed: false,
            },
        );
        id
    }

    pub(crate) fn close_layer(&mut self, id: SurfaceId) {
        if let Some(surface) = self.inner.surfaces.remove(&id) {
            self.inner.surface_by_wl.remove(&surface.wl_surface().id());
            for seat in &mut self.inner.seats {
                seat.forget(id);
            }
            drop(surface);
        }
    }

    pub(crate) fn dismiss_layer(&mut self, id: SurfaceId) -> bool {
        let Some(surface) = self.inner.surfaces.get_mut(&id) else {
            return false;
        };
        let Some(effects) = &surface.effects else {
            return false;
        };
        effects.dismiss();
        surface.dismissed = true;
        surface.animating = false;
        true
    }

    pub(crate) fn resize_layer(&mut self, id: SurfaceId, size: (u32, u32), exclusive_zone: i32) {
        if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            surface.layer.set_size(size.0, size.1);
            surface.layer.set_exclusive_zone(exclusive_zone);
            surface.layer.commit();
        }
    }

    /// Moves and resizes a top-left anchored popup to `rect`, in output coordinates.
    ///
    /// The new size and margins go out with the next drawn buffer, so the compositor never shows
    /// the old picture in the new place.
    pub(crate) fn place_layer(&mut self, id: SurfaceId, rect: Rect) {
        if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            surface.layer.set_size(rect.width, rect.height);
            surface.layer.set_margin(
                i32::try_from(rect.y).unwrap_or(0),
                0,
                0,
                i32::try_from(rect.x).unwrap_or(0),
            );
            // Without a size nothing is drawn, as a buffer before the first configure is a
            // protocol error.
            if surface.size.is_some() && rect.width > 0 && rect.height > 0 {
                surface.size = Some((rect.width, rect.height));
            }
            surface.dirty = true;
        }
    }

    pub(crate) fn set_keyboard_focus(&mut self, id: SurfaceId, focused: bool) {
        if let Some(surface) = self.inner.surfaces.get(&id)
            && let Some(effects) = &surface.effects
        {
            effects.set_keyboard_focus(focused);
        }
    }

    pub(crate) fn mark_dirty(&mut self, id: SurfaceId) {
        if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            surface.dirty = true;
        }
    }

    pub(crate) fn mark_all_dirty(&mut self) {
        for surface in self.inner.surfaces.values_mut() {
            surface.dirty = true;
        }
    }

    pub(crate) fn text_mut(&mut self) -> &mut TextSystem {
        &mut self.inner.text
    }

    pub(crate) fn schedule_after(&mut self, delay: Duration, action: TimerAction) -> TimerId {
        let id = TimerId(self.inner.next_timer_id);
        self.inner.next_timer_id += 1;
        self.inner.timers.push(TimerEntry {
            id,
            at: Instant::now() + delay,
            action,
        });
        id
    }

    pub(crate) fn cancel_timer(&mut self, id: TimerId) {
        self.inner.timers.retain(|entry| entry.id != id);
    }

    pub(crate) fn spawn_background(
        &mut self,
        task: impl FnOnce() -> BackgroundResult + Send + 'static,
    ) {
        self.inner
            .bg_tasks
            .spawn(self.inner.bg_sender.clone(), self.inner.ping.clone(), task);
    }

    /// Starts a system-wide Wayland drag-and-drop operation for a tray icon, pinning `icon`
    /// centered at the pointer hotspot across all outputs.
    pub(crate) fn start_tray_drag(
        &mut self,
        origin: SurfaceId,
        icon: &Arc<Image>,
        logical_size: u32,
    ) -> bool {
        let Some(ddm) = &self.inner.globals.data_device_manager else {
            return false;
        };
        let Some(origin_wl) = self
            .inner
            .surfaces
            .get(&origin)
            .map(|surface| surface.wl_surface().clone())
        else {
            return false;
        };
        let Some((seat_index, serial)) = self.inner.seats.iter().enumerate().find_map(|(i, s)| {
            s.data_device.as_ref()?;
            let serial = s
                .last_pointer_press
                .filter(|(surface, _)| *surface == origin)
                .or_else(|| s.last_touch_press.filter(|(surface, _)| *surface == origin))
                .map(|(_, serial)| serial)?;
            Some((i, serial))
        }) else {
            return false;
        };
        let Some(data_device) = self.inner.seats[seat_index].data_device.as_ref() else {
            return false;
        };
        let qh = &self.inner.qh;
        let source = ddm.create_drag_and_drop_source(qh, [TRAY_DRAG_MIME], DndAction::Move);
        let icon_surface = self.inner.globals.compositor.create_surface(qh);
        apply_input_region(&self.inner.globals.compositor, &icon_surface, Some(&[]));
        source.start_drag(data_device, &origin_wl, Some(&icon_surface), serial);

        let scale = 2_u32;
        let physical = logical_size.saturating_mul(scale).max(1);
        let size = coordinate(logical_size);
        let mut scene = Scene::new(coordinate(scale));
        scene.image(Bounds::new(0.0, 0.0, size, size), icon, 1.0);
        icon_surface.set_buffer_scale(i32::try_from(scale).unwrap_or(2));
        let half = i32::try_from(logical_size / 2).unwrap_or(8);
        let buffers = present_drag_icon(
            &self.inner.globals.shm,
            &icon_surface,
            (physical, physical),
            (-half, -half),
            &scene,
        );
        self.inner.active_drag = Some(ActiveDrag {
            source,
            icon_surface,
            _icon_buffers: buffers,
        });
        true
    }

    /// Aborts any active Wayland tray drag and destroys its drag-icon surface.
    pub(crate) fn cancel_tray_drag(&mut self) {
        self.inner.active_drag = None;
    }

    pub(crate) fn quit(&mut self, error: Option<anyhow::Error>) {
        if error.is_some() {
            self.inner.failure = error;
        }
        self.inner.exit = true;
    }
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

    fn draw_dirty(&mut self) {
        let ids: Vec<SurfaceId> = self
            .inner
            .surfaces
            .iter()
            .filter(|(_, surface)| surface.wants_draw())
            .map(|(&id, _)| id)
            .collect();
        if ids.is_empty() {
            let _ = self.connection.flush();
            return;
        }
        let mut device_lost = false;
        let mut any_presented = false;
        for id in ids {
            match self.draw_surface(id) {
                DrawOutcome::Presented => any_presented = true,
                DrawOutcome::Lost => device_lost = true,
                DrawOutcome::Skipped => {}
            }
        }
        if device_lost {
            for surface in self.inner.surfaces.values_mut() {
                surface.target = None;
                surface.frames.presented = None;
                surface.frame_pending = false;
                surface.anim_retry = None;
                surface.dirty = true;
            }
            self.gpu.reset();
        }
        if any_presented {
            self.inner.text.end_frame();
        }
        let _ = self.connection.flush();
    }

    fn draw_surface(&mut self, id: SurfaceId) -> DrawOutcome {
        let Some((logical, physical, scale)) = self
            .inner
            .surfaces
            .get(&id)
            .and_then(|s| Some((s.size?, s.physical_size()?, s.scale)))
        else {
            return DrawOutcome::Skipped;
        };
        let scale_factor = scale.factor();
        let mut scene = {
            let Some(surface) = self.inner.surfaces.get_mut(&id) else {
                return DrawOutcome::Skipped;
            };
            if (surface.frames.spare.scale() - scale_factor).abs() > f32::EPSILON {
                surface.frames.spare = Scene::new(scale_factor);
            } else {
                surface.frames.spare.clear();
            }
            std::mem::take(&mut surface.frames.spare)
        };

        let output = self.shell.paint_surface(
            id,
            logical,
            scale_factor,
            &mut scene,
            &mut self.inner.text,
            &mut self.inner.glyphs,
        );

        let Some(surface) = self.inner.surfaces.get_mut(&id) else {
            return DrawOutcome::Skipped;
        };
        let session_name_changed = match output.session_name {
            SessionNameUpdate::Keep => false,
            SessionNameUpdate::Set(name) => {
                surface.last_session_name != surface::LastSessionName::Set(name)
            }
            SessionNameUpdate::Clear => {
                surface.last_session_name != surface::LastSessionName::Cleared
            }
        };
        apply_paint_metadata(
            &self.inner.globals.compositor,
            surface,
            &output,
            session_name_changed,
        );
        if let Some(a11y_tree) = output.a11y
            && let Some(a11y) = &mut surface.a11y
        {
            a11y.update(a11y_tree);
        }
        surface.animating = output.animating;
        surface.anim_retry = output.repaint_at.filter(|_| !output.animating);

        let unchanged = !surface.respond
            && !session_name_changed
            && surface.frames.presented == Some((output.clear, physical))
            && surface.frames.scene == scene;
        if unchanged {
            surface.frames.spare = scene;
            surface.dirty = false;
            if output.animating {
                surface.anim_retry = Some(Instant::now() + Duration::from_millis(8));
            }
            return DrawOutcome::Skipped;
        }

        apply_scale(surface, logical, scale);
        if output.animating && !surface.frame_pending {
            let wl_surface = surface.wl_surface();
            wl_surface.frame(&self.inner.qh, wl_surface.clone());
            let _ = self.connection.flush();
        }
        let outcome = self.present_surface(id, physical, scene, output.clear);
        if matches!(outcome, DrawOutcome::Presented)
            && output.animating
            && let Some(surface) = self.inner.surfaces.get_mut(&id)
        {
            surface.frame_pending = true;
        }
        outcome
    }

    fn present_surface(
        &mut self,
        id: SurfaceId,
        physical: (u32, u32),
        scene: Scene,
        clear: Rgba,
    ) -> DrawOutcome {
        let Some(surface) = self.inner.surfaces.get_mut(&id) else {
            return DrawOutcome::Skipped;
        };
        let presented = if self.gpu.is_unusable() {
            Presented::No
        } else {
            if surface.target.is_none() {
                match self.gpu.create_target(surface.wl_surface(), physical) {
                    Ok(target) => surface.target = Some(target),
                    Err(error) => {
                        eprintln!("floaters-shell: GPU unavailable ({error}); using CPU");
                        self.gpu.give_up();
                    }
                }
            }
            if let Some(target) = &mut surface.target {
                self.gpu.resize(target, physical);
                self.gpu.present(target, &scene, clear)
            } else {
                Presented::No
            }
        };

        match presented {
            Presented::Yes => {
                finish_presented(surface, scene, clear, physical);
                DrawOutcome::Presented
            }
            Presented::Retry => {
                surface.frames.spare = scene;
                surface.dirty = true;
                DrawOutcome::Skipped
            }
            Presented::Lost => {
                surface.frames.spare = scene;
                surface.dirty = true;
                DrawOutcome::Lost
            }
            Presented::No => {
                if self.gpu.is_unusable()
                    && present_software(
                        &mut surface.software,
                        &self.inner.globals.shm,
                        surface.layer.wl_surface(),
                        physical,
                        &scene,
                        clear,
                    )
                {
                    finish_presented(surface, scene, clear, physical);
                    DrawOutcome::Presented
                } else {
                    surface.frames.spare = scene;
                    if !self.gpu.is_unusable() {
                        surface.dirty = false;
                    }
                    DrawOutcome::Skipped
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum DrawOutcome {
    Presented,
    Lost,
    Skipped,
}

fn finish_presented(surface: &mut Surface, scene: Scene, clear: Rgba, physical: (u32, u32)) {
    let previous = std::mem::replace(&mut surface.frames.scene, scene);
    surface.frames.spare = previous;
    surface.frames.presented = Some((clear, physical));
    surface.dirty = false;
    surface.respond = false;
}

fn apply_paint_metadata(
    compositor: &CompositorState,
    surface: &mut Surface,
    output: &PaintOutput,
    session_name_changed: bool,
) {
    if let InputRegionUpdate::Set(new_region) = &output.input_region
        && &surface.input_region != new_region
    {
        surface.input_region.clone_from(new_region);
        surface.input_region_applied = false;
    }
    if !surface.input_region_applied {
        apply_input_region(
            compositor,
            surface.wl_surface(),
            surface.input_region.as_deref(),
        );
        surface.input_region_applied = true;
    }
    if let Some(effects) = &mut surface.effects {
        if let Some(blur) = output.blur {
            effects.apply(blur, output.reduced_motion);
        }
        if let Some(previews) = &output.previews {
            effects.set_previews(previews);
        }
    }
    if session_name_changed && let Some(session_name) = &surface.session_name {
        match output.session_name {
            SessionNameUpdate::Keep => {}
            SessionNameUpdate::Set(name) => {
                session_name.set(name);
                surface.last_session_name = surface::LastSessionName::Set(name);
            }
            SessionNameUpdate::Clear => {
                session_name.clear();
                surface.last_session_name = surface::LastSessionName::Cleared;
            }
        }
    }
}

fn describe_output(info: &OutputInfo) -> Option<DisplayInfo> {
    let origin = info.logical_position.unwrap_or(info.location);
    let size = info.logical_size.or_else(|| {
        let mode = info.modes.iter().find(|mode| mode.current)?;
        let scale = info.scale_factor.max(1);
        Some((mode.dimensions.0 / scale, mode.dimensions.1 / scale))
    })?;
    let width = u32::try_from(size.0).ok()?;
    let height = u32::try_from(size.1).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(DisplayInfo {
        id: DisplayId(info.id),
        origin: (i64::from(origin.0), i64::from(origin.1)),
        size: (width, height),
    })
}

fn apply_scale(surface: &mut Surface, logical: (u32, u32), scale: Scale) {
    let wanted = match scale {
        Scale::Integer(factor) => AppliedScale {
            buffer_scale: factor.max(1),
            destination: None,
        },
        Scale::Fractional(_) if surface.viewport.is_some() => AppliedScale {
            buffer_scale: 1,
            destination: Some(logical),
        },
        Scale::Fractional(value) => AppliedScale {
            buffer_scale: i32::try_from(value.div_ceil(120)).unwrap_or(1).max(1),
            destination: None,
        },
    };
    if surface.applied_scale == wanted {
        return;
    }
    if surface.applied_scale.buffer_scale != wanted.buffer_scale {
        surface.wl_surface().set_buffer_scale(wanted.buffer_scale);
    }
    if let Some(viewport) = &surface.viewport
        && surface.applied_scale.destination != wanted.destination
    {
        match wanted.destination {
            Some((width, height)) => {
                if let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) {
                    viewport.set_destination(w, h);
                }
            }
            None => viewport.set_destination(-1, -1),
        }
    }
    surface.applied_scale = wanted;
}

fn apply_input_region(
    compositor: &CompositorState,
    wl_surface: &WlSurface,
    region: Option<&[Rect]>,
) {
    match region {
        None => wl_surface.set_input_region(None),
        Some(rects) => match WlRegion::new(compositor) {
            Ok(wl_region) => {
                for rect in rects {
                    if let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                        i32::try_from(rect.x),
                        i32::try_from(rect.y),
                        i32::try_from(rect.width),
                        i32::try_from(rect.height),
                    ) {
                        wl_region.add(x, y, w, h);
                    }
                }
                wl_surface.set_input_region(Some(wl_region.wl_region()));
            }
            Err(error) => eprintln!("floaters-shell: create input region: {error}"),
        },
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

// ---------------------------------------------------------------- Wayland handler impls --

impl ProvidesRegistryState for RuntimeState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.inner.globals.registry
    }
    registry_handlers![OutputState, SeatState];
}

impl CompositorHandler for RuntimeState {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        factor: i32,
    ) {
        let Some(id) = self.surface_for(surface) else {
            return;
        };
        let has_fractional = self
            .inner
            .surfaces
            .get(&id)
            .is_some_and(|surface| surface.fractional.is_some());
        if !has_fractional {
            self.set_scale(id, Scale::Integer(factor));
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
        if let Some(id) = self.surface_for(surface)
            && let Some(surface) = self.inner.surfaces.get_mut(&id)
        {
            surface.frame_pending = false;
            if surface.animating {
                surface.dirty = true;
            }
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

impl OutputHandler for RuntimeState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.inner.globals.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {
        self.sync_outputs(None);
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {
        self.sync_outputs(None);
    }

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.sync_outputs(Some(&output));
    }
}

impl LayerShellHandler for RuntimeState {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        let Some(id) = self.surface_for(layer.wl_surface()) else {
            return;
        };
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        cx.close_layer(id);
        self.shell.surface_closed(id, &mut cx);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let Some(id) = self.surface_for(layer.wl_surface()) else {
            return;
        };
        let (width, height) = configure.new_size;
        let scale = if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            if width > 0 && height > 0 {
                surface.size = Some((width, height));
            }
            surface.dirty = true;
            surface.respond = true;
            surface.scale.factor()
        } else {
            return;
        };
        if width > 0 && height > 0 {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .surface_configured(id, width, height, scale, &mut cx);
        }
    }
}

impl SeatHandler for RuntimeState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.inner.globals.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        self.add_seat(seat);
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        let index = self.add_seat(seat.clone());
        match capability {
            Capability::Keyboard if self.inner.seats[index].keyboard.is_none() => {
                match self.inner.globals.seats.get_keyboard_with_repeat(
                    qh,
                    &seat,
                    None,
                    self.loop_handle.clone(),
                    Box::new(|state, keyboard, event| {
                        let Some(seat_idx) = state.keyboard_seat(keyboard) else {
                            return;
                        };
                        let Some(entry) = state.inner.seats.get(seat_idx) else {
                            return;
                        };
                        let Some(focused) = entry.keyboard_focus else {
                            return;
                        };
                        let key_event = input::from_sctk(&event, true, entry.modifiers);
                        let mut cx = ShellContext {
                            inner: &mut state.inner,
                        };
                        state.shell.handle_key(focused, &key_event, &mut cx);
                    }),
                ) {
                    Ok(keyboard) => self.inner.seats[index].keyboard = Some(keyboard),
                    Err(error) => eprintln!("floaters-shell: bind keyboard: {error}"),
                }
            }
            Capability::Pointer if self.inner.seats[index].pointer.is_none() => {
                match self.inner.globals.seats.get_pointer(qh, &seat) {
                    Ok(pointer) => self.inner.seats[index].pointer = Some(pointer),
                    Err(error) => eprintln!("floaters-shell: bind pointer: {error}"),
                }
            }
            Capability::Touch if self.inner.seats[index].touch.is_none() => {
                match self.inner.globals.seats.get_touch(qh, &seat) {
                    Ok(touch) => self.inner.seats[index].touch = Some(touch),
                    Err(error) => eprintln!("floaters-shell: bind touch: {error}"),
                }
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        let Some(index) = self.seat_index(&seat) else {
            return;
        };
        match capability {
            Capability::Keyboard => {
                if let Some(keyboard) = self.inner.seats[index].keyboard.take() {
                    keyboard.release();
                }
                if let Some(previous) = self.inner.seats[index].keyboard_focus.take() {
                    self.refocus(previous);
                }
            }
            Capability::Pointer => {
                if let Some(pointer) = self.inner.seats[index].pointer.take() {
                    pointer.release();
                }
                if let Some(previous) = self.inner.seats[index].pointer_focus.take() {
                    let mut cx = ShellContext {
                        inner: &mut self.inner,
                    };
                    self.shell
                        .handle_pointer(previous, PointerEvent::Leave, &mut cx);
                }
            }
            Capability::Touch => {
                if let Some(touch) = self.inner.seats[index].touch.take() {
                    touch.release();
                }
                let surfaces: Vec<SurfaceId> = self.inner.seats[index]
                    .touch_points
                    .drain()
                    .map(|(_, (id, _))| id)
                    .collect();
                for previous in surfaces {
                    let mut cx = ShellContext {
                        inner: &mut self.inner,
                    };
                    self.shell
                        .handle_pointer(previous, PointerEvent::Leave, &mut cx);
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        if let Some(index) = self.seat_index(&seat) {
            let entry = self.inner.seats.remove(index);
            if let Some(keyboard) = entry.keyboard {
                keyboard.release();
            }
            if let Some(pointer) = entry.pointer {
                pointer.release();
            }
            if let Some(touch) = entry.touch {
                touch.release();
            }
            if let Some(previous) = entry.keyboard_focus {
                self.refocus(previous);
            }
            if let Some(previous) = entry.pointer_focus {
                let mut cx = ShellContext {
                    inner: &mut self.inner,
                };
                self.shell
                    .handle_pointer(previous, PointerEvent::Leave, &mut cx);
            }
        }
    }
}

impl KeyboardHandler for RuntimeState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        let Some(seat) = self.keyboard_seat(keyboard) else {
            return;
        };
        let target = self.surface_for(surface);
        let previous = self.inner.seats[seat].keyboard_focus;
        self.inner.seats[seat].keyboard_focus = target;
        if let Some(previous) = previous
            && Some(previous) != target
        {
            self.refocus(previous);
        }
        if let Some(target) = target {
            self.refocus(target);
        }
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
    ) {
        let Some(seat) = self.keyboard_seat(keyboard) else {
            return;
        };
        let target = self.surface_for(surface);
        if self.inner.seats[seat].keyboard_focus == target {
            self.inner.seats[seat].keyboard_focus = None;
            if let Some(target) = target {
                self.refocus(target);
            }
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        let Some(seat) = self.keyboard_seat(keyboard) else {
            return;
        };
        let Some(focused) = self.inner.seats[seat].keyboard_focus else {
            return;
        };
        let key_event: KeyEvent = input::from_sctk(&event, false, self.inner.seats[seat].modifiers);
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        self.shell.handle_key(focused, &key_event, &mut cx);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        let Some(seat) = self.keyboard_seat(keyboard) else {
            return;
        };
        let Some(focused) = self.inner.seats[seat].keyboard_focus else {
            return;
        };
        let key_event: KeyEvent = input::from_sctk(&event, true, self.inner.seats[seat].modifiers);
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        self.shell.handle_key(focused, &key_event, &mut cx);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        _: SctkKeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        modifiers: SctkModifiers,
        _: RawModifiers,
        _: u32,
    ) {
        if let Some(seat) = self.keyboard_seat(keyboard) {
            self.inner.seats[seat].modifiers = Modifiers::from(modifiers);
        }
    }

    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: RepeatInfo,
    ) {
    }
}

impl PointerHandler for RuntimeState {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        pointer: &WlPointer,
        events: &[SctkPointerEvent],
    ) {
        let seat_idx = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.pointer.as_ref() == Some(pointer));
        for event in events {
            let Some(id) = self.surface_for(&event.surface) else {
                continue;
            };
            #[expect(
                clippy::cast_possible_truncation,
                reason = "surface pointer coordinates are small logical positions"
            )]
            let (x, y) = (event.position.0 as f32, event.position.1 as f32);
            let translated = match event.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(seat) = seat_idx {
                        self.inner.seats[seat].pointer_focus = Some(id);
                    }
                    Some(PointerEvent::Enter { x, y })
                }
                PointerEventKind::Leave { .. } => {
                    if let Some(seat) = seat_idx
                        && self.inner.seats[seat].pointer_focus == Some(id)
                    {
                        self.inner.seats[seat].pointer_focus = None;
                    }
                    Some(PointerEvent::Leave)
                }
                PointerEventKind::Motion { .. } => Some(PointerEvent::Motion { x, y }),
                PointerEventKind::Press { serial, button, .. } => {
                    let parsed = PointerButton::from_linux(button);
                    if let Some(seat) = seat_idx
                        && parsed == Some(PointerButton::Left)
                    {
                        self.inner.seats[seat].last_pointer_press = Some((id, serial));
                    }
                    parsed.map(|button| PointerEvent::Press { button, x, y })
                }
                PointerEventKind::Release { button, .. } => {
                    let parsed = PointerButton::from_linux(button);
                    if let Some(seat) = seat_idx
                        && parsed == Some(PointerButton::Left)
                    {
                        self.inner.seats[seat].last_pointer_press = None;
                    }
                    parsed.map(|button| PointerEvent::Release { button, x, y })
                }
                PointerEventKind::Axis {
                    time,
                    horizontal,
                    vertical,
                    source,
                } => scroll_event(x, y, time, &horizontal, &vertical, source),
            };
            if let Some(translated) = translated {
                let mut cx = ShellContext {
                    inner: &mut self.inner,
                };
                self.shell.handle_pointer(id, translated, &mut cx);
            }
        }
    }
}

/// A Wayland axis frame as a [`PointerEvent::Scroll`], or `None` when it moves nothing.
///
/// Wheels scroll in lines, from high-resolution steps when the compositor sends them; fingers
/// and continuous devices scroll in pixels. Wayland's positive vertical axis scrolls down.
fn scroll_event(
    x: f32,
    y: f32,
    time_ms: u32,
    horizontal: &AxisScroll,
    vertical: &AxisScroll,
    source: Option<wl_pointer::AxisSource>,
) -> Option<PointerEvent> {
    use thornyui_widgets::{ScrollSource, ScrollUnit};
    #[expect(clippy::cast_precision_loss, reason = "step counts are small")]
    let steps = |axis: &AxisScroll| {
        if axis.value120 != 0 {
            axis.value120 as f32 / 120.0
        } else {
            axis.discrete as f32
        }
    };
    #[expect(clippy::cast_possible_truncation, reason = "axis deltas are small")]
    let pixels = |axis: &AxisScroll| axis.absolute as f32;
    let source = match source {
        Some(wl_pointer::AxisSource::Finger) => ScrollSource::Finger,
        Some(wl_pointer::AxisSource::Continuous) => ScrollSource::Continuous,
        _ => ScrollSource::Wheel,
    };
    let stepped =
        source == ScrollSource::Wheel && (steps(horizontal) != 0.0 || steps(vertical) != 0.0);
    let (unit, delta_x, delta_y) = if stepped {
        (ScrollUnit::Lines, steps(horizontal), steps(vertical))
    } else {
        (ScrollUnit::Pixels, pixels(horizontal), pixels(vertical))
    };
    let moves = delta_x.abs() > f32::EPSILON || delta_y.abs() > f32::EPSILON;
    (moves || horizontal.stop || vertical.stop).then_some(PointerEvent::Scroll(input::Scroll {
        x,
        y,
        delta_x,
        delta_y,
        unit,
        source,
        stop_x: horizontal.stop,
        stop_y: vertical.stop,
        time_ms,
    }))
}

impl TouchHandler for RuntimeState {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        serial: u32,
        _: u32,
        surface: WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        let Some(seat_idx) = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.touch.as_ref() == Some(touch))
        else {
            return;
        };
        let Some(surface_id) = self.surface_for(&surface) else {
            return;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "surface touch coordinates are small logical positions"
        )]
        let (x, y) = (position.0 as f32, position.1 as f32);
        let first_on_surface = !self.inner.seats[seat_idx]
            .touch_points
            .values()
            .any(|(existing, _)| *existing == surface_id);
        self.inner.seats[seat_idx]
            .touch_points
            .insert(id, (surface_id, (x, y)));
        if first_on_surface {
            self.inner.seats[seat_idx].last_touch_press = Some((surface_id, serial));
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .handle_pointer(surface_id, PointerEvent::Enter { x, y }, &mut cx);
            self.shell.handle_pointer(
                surface_id,
                PointerEvent::Press {
                    button: PointerButton::Left,
                    x,
                    y,
                },
                &mut cx,
            );
        }
    }

    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        _: u32,
        _: u32,
        id: i32,
    ) {
        let Some(seat_idx) = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.touch.as_ref() == Some(touch))
        else {
            return;
        };
        let Some((surface_id, (x, y))) = self.inner.seats[seat_idx].touch_points.remove(&id) else {
            return;
        };
        let remaining = self.inner.seats[seat_idx]
            .touch_points
            .values()
            .any(|(existing, _)| *existing == surface_id);
        if !remaining {
            if self.inner.seats[seat_idx]
                .last_touch_press
                .is_some_and(|(surface, _)| surface == surface_id)
            {
                self.inner.seats[seat_idx].last_touch_press = None;
            }
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_pointer(
                surface_id,
                PointerEvent::Release {
                    button: PointerButton::Left,
                    x,
                    y,
                },
                &mut cx,
            );
            self.shell
                .handle_pointer(surface_id, PointerEvent::Leave, &mut cx);
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        _: u32,
        id: i32,
        position: (f64, f64),
    ) {
        let Some(seat_idx) = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.touch.as_ref() == Some(touch))
        else {
            return;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "surface touch coordinates are small logical positions"
        )]
        let (x, y) = (position.0 as f32, position.1 as f32);
        let Some(surface_id) =
            self.inner.seats[seat_idx]
                .touch_points
                .get_mut(&id)
                .map(|(surface_id, pos)| {
                    *pos = (x, y);
                    *surface_id
                })
        else {
            return;
        };
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        self.shell
            .handle_pointer(surface_id, PointerEvent::Motion { x, y }, &mut cx);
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

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, touch: &WlTouch) {
        let Some(seat_idx) = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.touch.as_ref() == Some(touch))
        else {
            return;
        };
        let surfaces: Vec<SurfaceId> = self.inner.seats[seat_idx]
            .touch_points
            .drain()
            .map(|(_, (id, _))| id)
            .collect();
        self.inner.seats[seat_idx].last_touch_press = None;
        for surface_id in surfaces {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .handle_pointer(surface_id, PointerEvent::Leave, &mut cx);
        }
    }
}

impl DataDeviceHandler for RuntimeState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
        wl_surface: &WlSurface,
    ) {
        let Some(seat_idx) = self.inner.seats.iter().position(|seat| {
            seat.data_device
                .as_ref()
                .is_some_and(|device| device.inner() == data_device)
        }) else {
            return;
        };
        let Some(offer) = data_device
            .data::<DataDeviceData>()
            .and_then(DataDeviceData::drag_offer)
        else {
            return;
        };
        let has_tray_mime =
            offer.with_mime_types(|mimes| mimes.iter().any(|mime| mime == TRAY_DRAG_MIME));
        let target = self
            .surface_for(wl_surface)
            .filter(|&surface| has_tray_mime && self.shell.accepts_tray_drag(surface));
        if let Some(surface) = target {
            offer.accept_mime_type(offer.serial, Some(TRAY_DRAG_MIME.to_owned()));
            offer.set_actions(DndAction::Move, DndAction::Move);
            self.inner.seats[seat_idx].active_offer = Some((surface, offer));
            #[expect(
                clippy::cast_possible_truncation,
                reason = "surface drag coordinates are small logical positions"
            )]
            let (x, y) = (x as f32, y as f32);
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .handle_tray_drag(DragEvent::Enter { surface, x, y }, &mut cx);
        } else {
            offer.accept_mime_type(offer.serial, None);
            offer.set_actions(DndAction::None, DndAction::None);
            self.inner.seats[seat_idx].active_offer = None;
        }
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, data_device: &WlDataDevice) {
        let Some(seat_idx) = self.inner.seats.iter().position(|seat| {
            seat.data_device
                .as_ref()
                .is_some_and(|device| device.inner() == data_device)
        }) else {
            return;
        };
        if self.inner.seats[seat_idx].active_offer.take().is_some() {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_tray_drag(DragEvent::Leave, &mut cx);
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
    ) {
        let Some(seat_idx) = self.inner.seats.iter().position(|seat| {
            seat.data_device
                .as_ref()
                .is_some_and(|device| device.inner() == data_device)
        }) else {
            return;
        };
        let Some((surface, _)) = self.inner.seats[seat_idx].active_offer.as_ref() else {
            return;
        };
        let surface = *surface;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "surface drag coordinates are small logical positions"
        )]
        let (x, y) = (x as f32, y as f32);
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        self.shell
            .handle_tray_drag(DragEvent::Motion { surface, x, y }, &mut cx);
    }

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn drop_performed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
    ) {
        let Some(seat_idx) = self.inner.seats.iter().position(|seat| {
            seat.data_device
                .as_ref()
                .is_some_and(|device| device.inner() == data_device)
        }) else {
            return;
        };
        let Some((surface, offer)) = self.inner.seats[seat_idx].active_offer.take() else {
            return;
        };
        let latest = data_device
            .data::<DataDeviceData>()
            .and_then(DataDeviceData::drag_offer);
        let (x, y) = latest
            .as_ref()
            .map_or((offer.x, offer.y), |current| (current.x, current.y));
        #[expect(
            clippy::cast_possible_truncation,
            reason = "surface drag coordinates are small logical positions"
        )]
        let (x, y) = (x as f32, y as f32);
        {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .handle_tray_drag(DragEvent::Drop { surface, x, y }, &mut cx);
        }
        offer.finish();
        offer.destroy();
    }
}

impl DataOfferHandler for RuntimeState {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

impl DataSourceHandler for RuntimeState {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: String,
        _: WritePipe,
    ) {
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self
            .inner
            .active_drag
            .as_ref()
            .is_some_and(|drag| drag.source.inner() == source)
        {
            self.inner.active_drag = None;
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_tray_drag(DragEvent::Ended, &mut cx);
        }
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self
            .inner
            .active_drag
            .as_ref()
            .is_some_and(|drag| drag.source.inner() == source)
        {
            self.inner.active_drag = None;
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_tray_drag(DragEvent::Ended, &mut cx);
        }
    }

    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
}

impl ShmHandler for RuntimeState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.inner.globals.shm
    }
}

impl Dispatch<WpFractionalScaleV1, SurfaceId> for RuntimeState {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        id: &SurfaceId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale > 0
        {
            state.set_scale(*id, Scale::Fractional(scale));
        }
    }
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
