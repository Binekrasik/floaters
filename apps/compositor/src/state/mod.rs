//! Wayland transactions and desktop state share the calloop owner thread.
//! Mapped windows enter policy only after a committed buffer; KMS retains submitted buffer guards.
use crate::{
    backend::drm::NativeBackend,
    input::Interaction,
    scene::Decoration,
    window::{KeyboardFocus, WindowSurface},
};
use floaters_core::{Placement, Rect, SizeConstraints, WindowId, WindowManager};
use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        renderer::{
            ImportDma,
            utils::{RendererSurfaceStateUserData, on_commit_buffer_handler},
        },
    },
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, find_popup_root_surface,
    },
    input::{
        Seat, SeatHandler, SeatState,
        pointer::{CursorIcon, CursorImageStatus, Focus},
    },
    reexports::{
        calloop::{
            Interest, LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode, shell::server::xdg_toplevel,
        },
        wayland_server::{
            Client, DisplayHandle, Resource,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::{wl_buffer, wl_data_source::WlDataSource, wl_seat, wl_surface::WlSurface},
        },
    },
    utils::{Clock, Logical, Monotonic, Point, Rectangle, SERIAL_COUNTER, Serial, Size},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            self, BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
            SurfaceAttributes,
        },
        cursor_shape::CursorShapeManagerState,
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf},
        drm_syncobj::{DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState},
        foreign_toplevel_list::{
            ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
        },
        output::OutputHandler,
        pointer_constraints::PointerConstraintsState,
        relative_pointer::RelativePointerManagerState,
        selection::{
            SelectionHandler,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
        },
        shell::xdg::{
            PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XDG_POPUP_ROLE,
            XdgPopupSurfaceData, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
            decoration::{XdgDecorationHandler, XdgDecorationState},
        },
        shm::{ShmHandler, ShmState},
        tablet_manager::TabletManagerState,
        viewporter::ViewporterState,
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
        },
    },
};
use std::{
    collections::VecDeque,
    os::fd::OwnedFd,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) struct ManagedWindow {
    pub(crate) id: WindowId,
    pub(crate) external_id: u64,
    pub(crate) surface: WindowSurface,
    /// The client's last committed size plus the title bar drawn above it.
    pub(crate) last_frame_size: Option<Size<i32, Logical>>,
    pub(crate) decoration: Decoration,
    pub(crate) snapshot: crate::animation::Snapshot,
    pub(crate) probe: crate::window::responsiveness::Probe,
    pub(crate) foreign_toplevel: Option<ForeignToplevelHandle>,
}
#[derive(PartialEq)]
struct PolicyScene {
    output: floaters_core::OutputId,
    area: Rect,
    workspace: floaters_core::WorkspaceId,
    windows: Vec<(WindowId, Rect, floaters_core::Placement, bool)>,
}
impl PolicyScene {
    fn new(policy: &WindowManager, output: floaters_core::OutputId, area: Rect) -> Self {
        Self {
            output,
            area,
            workspace: policy.workspace(),
            windows: policy
                .windows()
                .filter(|window| {
                    policy.is_visible(window.id())
                        && crate::scene::shows_on(
                            policy,
                            window.output(),
                            window.geometry().into(),
                            output,
                        )
                })
                .map(|window| {
                    (
                        window.id(),
                        window.geometry(),
                        window.placement(),
                        policy.focused() == Some(window.id()),
                    )
                })
                .collect(),
        }
    }
}
struct DeferredAcquireBlocker(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl smithay::wayland::compositor::Blocker for DeferredAcquireBlocker {
    fn state(&self) -> smithay::wayland::compositor::BlockerState {
        if self.0.load(std::sync::atomic::Ordering::Acquire) {
            smithay::wayland::compositor::BlockerState::Released
        } else {
            smithay::wayland::compositor::BlockerState::Pending
        }
    }
}

pub(crate) struct DeferredAcquire {
    surface: WlSurface,
    acquire: smithay::wayland::drm_syncobj::DrmSyncPoint,
    signal: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// The configure serial a toplevel had acknowledged when each of its not yet applied commits
/// arrived, oldest first. Smithay hands an applied commit the latest acknowledged state, so a
/// commit held by a blocker would otherwise look like it answers a later configure.
#[derive(Default)]
struct CommitAckSerials(std::cell::RefCell<VecDeque<Option<Serial>>>);

/// Client sizes a toplevel was configured with, to recognize frames drawn for a superseded size.
#[derive(Default)]
struct SentSizes {
    /// The newest size-changing configure.
    latest: std::cell::Cell<Option<ClientSize>>,
    /// Whether the client has committed `latest`.
    fulfilled: std::cell::Cell<bool>,
    /// The configure `latest` replaced before the client committed it: a frame for it may still
    /// be in flight. Clears once the client commits `latest`.
    superseded: std::cell::Cell<Option<ClientSize>>,
}
type ClientSize = Size<i32, Logical>;
impl SentSizes {
    fn sent(&self, size: Option<ClientSize>, committed: ClientSize) {
        if self.latest.get() == size {
            return;
        }
        let unfulfilled = (!self.fulfilled.get()).then(|| self.latest.get()).flatten();
        self.superseded.set(unfulfilled);
        self.latest.set(size);
        self.fulfilled.set(size == Some(committed));
    }
    /// Records a commit of `size` and returns whether it is a frame for a superseded configure.
    fn is_stale(&self, size: ClientSize) -> bool {
        if self.latest.get() == Some(size) {
            self.fulfilled.set(true);
            self.superseded.set(None);
            return false;
        }
        self.superseded.get() == Some(size)
    }
}

/// How far a window must reach onto an output to be told it is there, in logical pixels. Wine and
/// SDL go fullscreen on the output entered last, and a windowed game as large as its monitor is a
/// few pixels of border wider than it.
const ENTER_OVERLAP: u32 = 16;

/// Commits a toplevel may queue behind blockers; older records are dropped past this.
const MAX_QUEUED_COMMITS: usize = 32;

/// Records the acknowledged configure serial for a commit as the client sends it.
fn record_commit_ack_serial(surface: &WlSurface) {
    compositor::with_states(surface, |states| {
        let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() else {
            return;
        };
        let serial = data
            .lock()
            .ok()
            .and_then(|attributes| attributes.configure_serial);
        states.data_map.insert_if_missing(CommitAckSerials::default);
        if let Some(queue) = states.data_map.get::<CommitAckSerials>() {
            let mut queue = queue.0.borrow_mut();
            if queue.len() == MAX_QUEUED_COMMITS {
                queue.pop_front();
            }
            queue.push_back(serial);
        }
    });
}

/// Takes the serial [`record_commit_ack_serial`] recorded for the commit being applied.
#[expect(
    clippy::option_option,
    reason = "None means no record; Some(None) means the commit preceded every acknowledgement"
)]
fn take_commit_ack_serial(surface: &WlSurface) -> Option<Option<Serial>> {
    compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<CommitAckSerials>()
            .and_then(|queue| queue.0.borrow_mut().pop_front())
    })
}

/// Cursor ownership during a client drag-and-drop grab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DndCursor {
    /// No client drag-and-drop grab is active.
    #[default]
    Inactive,
    /// A drag-and-drop grab is active and shows the grabbing cursor.
    Grabbing,
    /// A drag-and-drop grab is active, but the drag source explicitly hid the cursor.
    Hidden,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "compositor State holds independent runtime, IPC, config and event-loop flags"
)]
pub(crate) struct State {
    pub(crate) config: Option<crate::config::Coordinator>,
    pub(crate) config_poll_due: bool,
    pub(crate) config_topology_dirty: bool,
    pub(crate) config_fast_timer: Option<RegistrationToken>,
    pub(crate) display: DisplayHandle,
    pub(crate) handle: LoopHandle<'static, Self>,
    compositor: CompositorState,
    shell: XdgShellState,
    pub(crate) xwayland: crate::xwayland::XwaylandState,
    pub(crate) layer_shell: smithay::wayland::shell::wlr_layer::WlrLayerShellState,
    pub(crate) layers: Vec<crate::protocols::layers::Layer>,
    shm: ShmState,
    seats: SeatState<Self>,
    data_device: DataDeviceState,
    dmabuf: DmabufState,
    activation: XdgActivationState,
    pub(crate) foreign_toplevel_list: ForeignToplevelListState,
    pub(crate) capture: crate::capture::CaptureState,
    pub(crate) syncobj: Option<DrmSyncobjState>,
    pub(crate) fifo: crate::protocols::fifo::FifoState,
    pub(crate) commit_timing: crate::protocols::commit_timing::CommitTimingState,
    pub(crate) seat: Seat<Self>,
    pub(crate) cursor: CursorImageStatus,
    client_cursor: CursorImageStatus,
    // Smithay holds the pointer lock during cursor callbacks; compute ownership outside those callbacks.
    pub(crate) cursor_override: Option<CursorIcon>,
    pub(crate) cursor_theme: crate::cursor::ThemedCursor,
    pub(crate) drag_icon: Option<crate::cursor::DragIcon>,
    /// What each surface tree was last told about its outputs and scale.
    pub(crate) surface_outputs: crate::protocols::surface_scale::SurfaceOutputs,
    /// Cursor state for an active client drag-and-drop grab.
    pub(crate) dnd_cursor: DndCursor,
    pub(crate) toplevel_drags: crate::protocols::toplevel_drag::ToplevelDrags,
    pub(crate) toplevel_icons: crate::protocols::toplevel_icon::ToplevelIconCache,
    pub(crate) xdg_outputs: crate::protocols::xdg_output::XdgOutputs,
    drag_bounds: Option<smithay::utils::Rectangle<i32, Logical>>,
    cursor_animation: Option<RegistrationToken>,
    pub(crate) pointer_sample: Option<Duration>,
    cursor_bounds: Option<smithay::utils::Rectangle<i32, Logical>>,
    pub(crate) latency: crate::frame::latency::Diagnostics,
    pub(crate) pointer_settings: crate::cli::PointerSettings,
    pub(crate) title_font: Option<ab_glyph::FontArc>,
    pub(crate) pointer_location: Point<f64, Logical>,
    pub(crate) pointer_buttons: std::collections::BTreeSet<u32>,
    pub(crate) pointer_constraint: Option<crate::input::pointer_constraints::ActiveConstraint>,
    pub(crate) policy: WindowManager,
    pub(crate) windows: std::collections::HashMap<WindowId, ManagedWindow>,
    output_scenes: Vec<PolicyScene>,
    pub(crate) animations: crate::animation::Animations,
    pub(crate) animation_timer: Option<RegistrationToken>,
    pub(crate) recovery_prompt: Option<crate::window::responsiveness::Prompt>,
    /// The highest open-file pressure reported since the use was last low.
    pub(crate) file_limit_reported: crate::runtime::fd_limit::Pressure,
    pub(crate) exit_presses: crate::runtime::lifecycle::ExitPresses,
    /// The rectangle screenshot being selected.
    pub(crate) screenshot: Option<crate::overlays::screenshot::Screenshot>,
    surface_count: usize,
    pending_windows: Vec<ToplevelSurface>,
    pub(crate) popups: PopupManager,
    /// Live XDG popup root surfaces, so popup hit-testing and rendering skip `PopupManager`
    /// lookups when no popups exist.
    pub(crate) tracked_popups: Vec<WlSurface>,
    pub(crate) popup_grab: Option<smithay::desktop::PopupGrab<Self>>,
    pub(crate) backend: Option<NativeBackend>,
    pub(crate) native_session: Option<smithay::backend::session::libseat::LibSeatSession>,
    pub(crate) native_input: Option<smithay::backend::libinput::LibinputInputBackend>,
    pub(crate) native_input_token: Option<RegistrationToken>,
    /// The connected keyboards, whose lock LEDs follow the seat's keyboard state.
    pub(crate) led_keyboards: Vec<smithay::reexports::input::Device>,
    pub(crate) deferred_acquires: Vec<DeferredAcquire>,
    pub(crate) input_pending: bool,
    pub(crate) clients_readable: bool,
    pub(crate) drag_motion_only: bool,
    pub(crate) non_drag_event: bool,
    pub(crate) nested: Option<crate::backend::nested::NestedBackend>,
    pub(crate) headless: Option<crate::backend::headless::HeadlessBackend>,
    pub(crate) running: bool,
    pub(crate) show_desktop: crate::window::show_desktop::ShowDesktop,
    pub(crate) switcher: crate::overlays::switcher::WindowSwitcher,
    /// The shell child, absent only in unit tests.
    pub(crate) companion: Option<crate::session::companion::Companion>,
    pub(crate) test_input: bool,
    pub(crate) ipc_clients: usize,
    pub(crate) ipc_connections: crate::ipc::Connections,
    pub(crate) next_window_id: u64,
    pub(crate) clock: Clock<Monotonic>,
    pub(crate) interaction: Option<Interaction>,
    pub(crate) caption_grab: Option<(WindowId, crate::input::actions::Action)>,
    pub(crate) last_caption_hover: Option<(WindowId, crate::input::actions::Action)>,
    pub(crate) title_bar_click: Option<crate::input::TitleBarClick>,
    pub(crate) shortcut_keys: std::collections::HashSet<smithay::backend::input::Keycode>,
    /// Held keys already reported as released, whose real release is dropped.
    pub(crate) early_releases: std::collections::HashSet<smithay::backend::input::Keycode>,
    /// Repeats the volume key that was pressed last while it stays held.
    pub(crate) key_repeat: Option<RegistrationToken>,
    /// A Super key held since nothing else was pressed; its release opens Start.
    pub(crate) super_tap: Option<smithay::backend::input::Keycode>,
    /// Pressed buttons whose release belongs to the popup dismissal that consumed the press.
    pub(crate) consumed_buttons: std::collections::HashSet<u32>,
    /// Newest consumed shell shortcuts, oldest first, published through the snapshot.
    pub(crate) shell_shortcuts: std::collections::VecDeque<floaters_ipc::ShortcutEvent>,
    pub(crate) next_shortcut_sequence: u64,
    /// A shell layer holding keyboard focus without an exclusive grab.
    pub(crate) shell_focus: Option<WlSurface>,
    /// Live window previews drawn over the picker surface.
    pub(crate) preview: crate::overlays::preview::Previews,
    /// An output for layer surfaces in tests, which have no backend.
    #[cfg(test)]
    pub(crate) test_layer_output: Option<(floaters_core::OutputId, Rect, smithay::output::Output)>,
    /// The output area pointer and stylus motion is clamped to in tests, which have no backend.
    #[cfg(test)]
    pub(crate) test_output_area: Option<(floaters_core::OutputId, Rect)>,
    pub(crate) layer_transition_timer: Option<smithay::reexports::calloop::RegistrationToken>,
    /// Workspace popups were last valid for; a change closes them.
    pub(crate) popup_workspace: floaters_core::WorkspaceId,
    pub(crate) input_serials: VecDeque<(Serial, ClientId, Instant)>,
    pub(crate) keyboard_layouts: crate::input::keyboard_layouts::Layouts,
    pub(crate) touch: crate::input::touch::TouchState,
    pub(crate) stylus: crate::input::stylus::StylusState,
    pub(crate) stylus_cursor_timer: Option<RegistrationToken>,
    /// The performance overlay, present with `--perf-overlay`.
    pub(crate) overlay: Option<crate::overlays::performance::Overlay>,
    /// Secure mode, on while a floaters-warden prompt is active.
    pub(crate) secure: crate::session::secure::SecureMode,
    /// The session lock, which outranks secure mode.
    pub(crate) session_lock: crate::session::lock::SessionLock,
    /// The lock screen started for Super+L and logind, absent in unit tests.
    pub(crate) locker: Option<crate::session::locker::Locker>,
    /// The logind listener, absent in unit tests, nested and most headless sessions.
    pub(crate) logind: Option<crate::session::logind::Logind>,
    /// The floaters-warden child, absent in unit tests and headless sessions.
    pub(crate) warden: Option<crate::session::warden::Warden>,
    /// The last reason the configured output layout couldn't be shown, logged once.
    pub(crate) output_diagnostic: Option<String>,
    /// The last output plan that applied without error but didn't take effect, and the plan the
    /// outputs showed instead.
    pub(crate) unreached_plan: Option<(crate::outputs::Plan, crate::outputs::Plan)>,
    /// The display confirmation card, shown while a display trial runs.
    pub(crate) confirm: Option<crate::overlays::confirm::Card>,
}
impl State {
    #[cfg(test)]
    pub(crate) fn new(
        display: DisplayHandle,
        seat_name: &str,
        handle: LoopHandle<'static, Self>,
    ) -> anyhow::Result<Self> {
        Self::new_with_safe_mode(display, seat_name, handle, false)
    }
    #[expect(
        clippy::too_many_lines,
        reason = "initializes every Wayland global and compositor state field"
    )]
    pub(crate) fn new_with_safe_mode(
        display: DisplayHandle,
        seat_name: &str,
        handle: LoopHandle<'static, Self>,
        safe_mode: bool,
    ) -> anyhow::Result<Self> {
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&display, seat_name);
        seat.add_keyboard(smithay::input::keyboard::XkbConfig::default(), 600, 25)?;
        seat.add_pointer();
        seat.add_touch();
        TabletManagerState::new::<Self>(&display);
        XdgDecorationState::new::<Self>(&display);
        ViewporterState::new::<Self>(&display);
        crate::protocols::surface_scale::init(&display);
        RelativePointerManagerState::new::<Self>(&display);
        PointerConstraintsState::new::<Self>(&display);
        CursorShapeManagerState::new::<Self>(&display);
        crate::protocols::toplevel_drag::init(&display);
        crate::protocols::toplevel_icon::init(&display);
        crate::protocols::xdg_output::init(&display);
        crate::overlays::switcher::content::init(&display);
        crate::protocols::shell_surface::init(&display);
        crate::session::secure::init(&display);
        crate::session::lock::init(&display);
        crate::capture::init(&display);
        crate::protocols::fifo::init(&display);
        crate::protocols::tearing::init(&display);
        crate::window::title_bar::start_icon_loader(&handle, Self::request_redraw);

        let clock = Clock::<Monotonic>::new();
        let cursor_theme = if safe_mode {
            crate::cursor::ThemedCursor::builtin()
        } else {
            crate::cursor::ThemedCursor::default()
        };
        let cursor = CursorImageStatus::default_named();
        let cursor_bounds = crate::cursor::bounds(&cursor, &cursor_theme, (0.0, 0.0).into());
        let mut state = Self {
            config: None,
            config_poll_due: false,
            config_topology_dirty: true,
            config_fast_timer: None,
            compositor: CompositorState::new_v6::<Self>(&display),
            shell: XdgShellState::new::<Self>(&display),
            xwayland: crate::xwayland::XwaylandState::new(&display),
            layer_shell: smithay::wayland::shell::wlr_layer::WlrLayerShellState::new::<Self>(
                &display,
            ),
            layers: Vec::new(),
            shm: ShmState::new::<Self>(
                &display,
                vec![
                    smithay::reexports::wayland_server::protocol::wl_shm::Format::Abgr8888,
                    smithay::reexports::wayland_server::protocol::wl_shm::Format::Xbgr8888,
                ],
            ),
            data_device: DataDeviceState::new::<Self>(&display),
            dmabuf: DmabufState::new(),
            activation: XdgActivationState::new::<Self>(&display),
            foreign_toplevel_list: ForeignToplevelListState::new::<Self>(&display),
            capture: crate::capture::CaptureState::default(),
            display,
            handle,
            seats: seat_state,
            seat,
            cursor,
            client_cursor: CursorImageStatus::default_named(),
            cursor_override: None,
            cursor_theme,
            drag_icon: None,
            surface_outputs: crate::protocols::surface_scale::SurfaceOutputs::default(),
            dnd_cursor: DndCursor::Inactive,
            toplevel_drags: crate::protocols::toplevel_drag::ToplevelDrags::default(),
            toplevel_icons: crate::protocols::toplevel_icon::ToplevelIconCache::default(),
            xdg_outputs: crate::protocols::xdg_output::XdgOutputs::default(),
            drag_bounds: None,
            cursor_animation: None,
            pointer_sample: None,
            cursor_bounds,
            latency: crate::frame::latency::Diagnostics::default(),
            pointer_settings: crate::cli::PointerSettings::default(),
            title_font: crate::overlays::text::load_font(),
            pointer_location: (0.0, 0.0).into(),
            pointer_buttons: std::collections::BTreeSet::new(),
            pointer_constraint: None,
            policy: WindowManager::new(512),
            windows: std::collections::HashMap::new(),
            output_scenes: Vec::new(),
            animations: crate::animation::Animations::default(),
            animation_timer: None,
            recovery_prompt: None,
            file_limit_reported: crate::runtime::fd_limit::Pressure::Low,
            exit_presses: crate::runtime::lifecycle::ExitPresses::default(),
            screenshot: None,
            surface_count: 0,
            pending_windows: Vec::new(),
            popups: PopupManager::default(),
            tracked_popups: Vec::new(),
            popup_grab: None,
            backend: None,
            native_session: None,
            native_input: None,
            native_input_token: None,
            led_keyboards: Vec::new(),
            deferred_acquires: Vec::new(),
            input_pending: false,
            clients_readable: true,
            drag_motion_only: false,
            non_drag_event: false,
            nested: None,
            headless: None,
            running: true,
            show_desktop: crate::window::show_desktop::ShowDesktop::default(),
            switcher: crate::overlays::switcher::WindowSwitcher::default(),
            companion: None,
            test_input: false,
            ipc_clients: 0,
            ipc_connections: crate::ipc::Connections::default(),
            next_window_id: 1,
            clock,
            syncobj: None,
            fifo: crate::protocols::fifo::FifoState::default(),
            commit_timing: crate::protocols::commit_timing::CommitTimingState::default(),
            interaction: None,
            caption_grab: None,
            last_caption_hover: None,
            title_bar_click: None,
            shortcut_keys: std::collections::HashSet::new(),
            early_releases: std::collections::HashSet::new(),
            key_repeat: None,
            super_tap: None,
            consumed_buttons: std::collections::HashSet::new(),
            shell_shortcuts: std::collections::VecDeque::new(),
            next_shortcut_sequence: 1,
            shell_focus: None,
            preview: crate::overlays::preview::Previews::default(),
            #[cfg(test)]
            test_layer_output: None,
            #[cfg(test)]
            test_output_area: None,
            layer_transition_timer: None,
            popup_workspace: floaters_core::WorkspaceId(0),
            input_serials: VecDeque::with_capacity(64),
            keyboard_layouts: crate::input::keyboard_layouts::Layouts::default(),
            touch: crate::input::touch::TouchState::default(),
            stylus: crate::input::stylus::StylusState::default(),
            stylus_cursor_timer: None,
            overlay: None,
            secure: crate::session::secure::SecureMode::default(),
            session_lock: crate::session::lock::SessionLock::default(),
            locker: None,
            logind: None,
            warden: None,
            output_diagnostic: None,
            unreached_plan: None,
            confirm: None,
        };
        state.arm_cursor_animation();
        state.start_responsiveness_checks()?;
        Ok(state)
    }
    pub(crate) fn cleanup_popups(&mut self) {
        if self.tracked_popups.is_empty() {
            return;
        }
        self.popups.cleanup();
        self.tracked_popups
            .retain(|surface| self.popups.find_popup(surface).is_some());
    }
    pub(crate) fn mark_ipc_dirty(&mut self) {
        crate::ipc::mark_dirty(self);
    }
    pub(crate) fn has_pending_flip(&self) -> bool {
        self.backend.as_ref().is_some_and(|backend| {
            backend.active
                && backend
                    .outputs
                    .iter()
                    .any(|output| output.schedule.pending())
        }) || self.headless.as_ref().is_some_and(|backend| {
            backend
                .outputs
                .iter()
                .any(|output| output.enabled() && output.schedule.pending())
        })
    }
    /// Checks deferred explicit-sync acquire points once a pending flip finishes; signaled points
    /// release immediately without ever creating an eventfd, and still-pending points are promoted
    /// to an eventfd blocker so slow clients never stall the compositor.
    pub(crate) fn service_deferred_acquires(&mut self) {
        use smithay::backend::renderer::sync::Fence as _;
        if self.deferred_acquires.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.deferred_acquires);
        let mut cleared_clients = Vec::new();
        for entry in entries {
            if entry.acquire.is_signaled() {
                entry
                    .signal
                    .store(true, std::sync::atomic::Ordering::Release);
                if let Some(client) = entry.surface.client()
                    && !cleared_clients.iter().any(|seen: &Client| seen == &client)
                {
                    cleared_clients.push(client);
                }
                continue;
            }
            match entry.acquire.generate_blocker() {
                Ok((_blocker, source)) => {
                    let client = entry.surface.client();
                    let display = self.display.clone();
                    let signal = entry.signal;
                    let error_signal = std::sync::Arc::clone(&signal);
                    if let Err(error) = self.handle.insert_source(source, move |(), (), state| {
                        signal.store(true, std::sync::atomic::Ordering::Release);
                        if let Some(client) = &client {
                            state
                                .client_compositor_state(client)
                                .blocker_cleared(state, &display);
                        }
                        Ok(())
                    }) {
                        tracing::error!(?error, "register promoted explicit acquire fence");
                        error_signal.store(true, std::sync::atomic::Ordering::Release);
                        if let Some(client) = entry.surface.client() {
                            self.display
                                .backend_handle()
                                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                        }
                    }
                }
                Err(error) => {
                    tracing::error!(?error, "create promoted explicit acquire blocker");
                    entry
                        .signal
                        .store(true, std::sync::atomic::Ordering::Release);
                    if let Some(client) = entry.surface.client() {
                        self.display
                            .backend_handle()
                            .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                    }
                }
            }
        }
        if !cleared_clients.is_empty() {
            let display = self.display.clone();
            for client in cleared_clients {
                self.client_compositor_state(&client)
                    .blocker_cleared(self, &display);
            }
        }
    }
    pub(crate) fn output_areas(&self) -> Vec<(floaters_core::OutputId, Rect)> {
        #[cfg(test)]
        if let Some(area) = self.test_output_area {
            return vec![area];
        }
        if let Some(backend) = &self.backend {
            backend.areas().collect()
        } else if let Some(headless) = &self.headless {
            headless.areas().collect()
        } else {
            self.nested
                .as_ref()
                .map(|backend| vec![(backend.id, backend.area())])
                .unwrap_or_default()
        }
    }
    /// Finds the output containing `position` without allocating.
    pub(crate) fn output_at(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(floaters_core::OutputId, Rect)> {
        #[cfg(test)]
        if let Some(area) = self.test_output_area {
            return area.1.contains(position.x, position.y).then_some(area);
        }
        if let Some(backend) = &self.backend {
            backend
                .areas()
                .find(|(_, area)| area.contains(position.x, position.y))
        } else if let Some(headless) = &self.headless {
            headless
                .areas()
                .find(|(_, area)| area.contains(position.x, position.y))
        } else {
            self.nested
                .as_ref()
                .map(|backend| (backend.id, backend.area()))
                .filter(|(_, area)| area.contains(position.x, position.y))
        }
    }
    pub(crate) fn request_redraw(&mut self) {
        self.capture.mark_all_dirty();
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                output.schedule.request_damage();
            }
        }
        if let Some(headless) = &mut self.headless {
            for output in &mut headless.outputs {
                output.schedule.request_damage();
            }
        }
    }
    pub(crate) fn request_cursor_update(
        &mut self,
        old: Option<smithay::utils::Rectangle<i32, Logical>>,
    ) {
        let new = crate::cursor::bounds(&self.cursor, &self.cursor_theme, self.pointer_location);
        let drag = self
            .drag_icon
            .as_ref()
            .and_then(|icon| icon.bounds(self.pointer_location));
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                // The desktop area, so rotated and overscanned outputs get the right one.
                let Some(area) = output.mapping().map(|mapping| mapping.logical()) else {
                    continue;
                };
                if crate::cursor::affects(area, old, new)
                    || crate::cursor::affects(area, self.cursor_bounds, new)
                {
                    if old != new || self.cursor_bounds != new {
                        output.schedule.request_cursor_damage();
                    } else {
                        output.schedule.request_cursor();
                    }
                }
                if crate::cursor::affects(area, self.drag_bounds, drag) {
                    if self.drag_bounds == drag {
                        output.schedule.request();
                    } else {
                        output.schedule.request_damage();
                    }
                }
            }
        }
        if let Some(headless) = &mut self.headless {
            for output in &mut headless.outputs {
                // The desktop area, so rotated and overscanned outputs get the right one.
                let Some(area) = output.mapping().map(|mapping| mapping.logical()) else {
                    continue;
                };
                if crate::cursor::affects(area, old, new)
                    || crate::cursor::affects(area, self.cursor_bounds, new)
                {
                    if old != new || self.cursor_bounds != new {
                        output.schedule.request_cursor_damage();
                    } else {
                        output.schedule.request_cursor();
                    }
                }
                if crate::cursor::affects(area, self.drag_bounds, drag) {
                    if self.drag_bounds == drag {
                        output.schedule.request();
                    } else {
                        output.schedule.request_damage();
                    }
                }
            }
        }
        self.cursor_bounds = new;
        self.drag_bounds = drag;
        self.sync_capture_cursors(false);
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
    }

    fn arm_cursor_animation(&mut self) {
        if let Some(timer) = self.cursor_animation.take() {
            self.handle.remove(timer);
        }
        if !matches!(self.cursor, CursorImageStatus::Named(_)) {
            return;
        }
        let Some(delay) = self.cursor_theme.frame_delay() else {
            return;
        };
        match self
            .handle
            .insert_source(Timer::from_duration(delay), |_, (), state| {
                let old = state.cursor_bounds;
                state.cursor_theme.advance();
                state.request_cursor_update(old);
                state
                    .cursor_theme
                    .frame_delay()
                    .map_or(TimeoutAction::Drop, TimeoutAction::ToDuration)
            }) {
            Ok(timer) => self.cursor_animation = Some(timer),
            Err(error) => tracing::warn!(error = ?error.error, "register cursor animation"),
        }
    }

    /// Drops the icon of a drag whose grab the caller cancelled.
    pub(crate) fn cancel_drag_icon(&mut self) {
        self.dnd_cursor = DndCursor::Inactive;
        if self.drag_icon.take().is_some() {
            self.request_cursor_update(self.cursor_bounds);
        }
    }
    pub(crate) fn update_cursor(&mut self) {
        let pointer_image = self
            .cursor_override
            .map_or_else(|| self.client_cursor.clone(), CursorImageStatus::Named);
        self.set_stylus_pointer_cursor_hidden(pointer_image == CursorImageStatus::Hidden);
        let image = if self.stylus.drives_pointer {
            CursorImageStatus::Hidden
        } else {
            pointer_image
        };
        if self.cursor == image {
            return;
        }
        let old = self.cursor_bounds;
        if let CursorImageStatus::Named(icon) = &image {
            self.cursor_theme.select(*icon);
        }
        self.cursor = image;
        self.arm_cursor_animation();
        self.request_cursor_update(old);
        self.sync_capture_cursors(true);
    }
    /// Gives the pointer back to the mouse after the stylus drove it: the pointer returns to
    /// where the mouse left it and shows its cursor again. Called on mouse input.
    pub(crate) fn reveal_pointer(&mut self) {
        if !self.stylus.drives_pointer {
            return;
        }
        self.stylus.drives_pointer = false;
        let mouse = self.stylus.mouse_position.take();
        if let Some(position) = mouse
            .filter(|_| !self.stylus_holds_pointer() && !self.is_window_operation_active())
            .and_then(|position| self.clamp_pointer_position(position))
        {
            self.update_cursor();
            self.motion(position, self.clock.now().as_millis());
        } else {
            self.update_cursor();
        }
    }
    pub(crate) fn request_output_redraw(&mut self, id: floaters_core::OutputId) {
        self.request_output_frame(id, false);
    }
    fn request_output_frame(&mut self, id: floaters_core::OutputId, damage_known: bool) {
        if damage_known {
            self.capture.mark_output_dirty(id);
        }
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                if output.id == id {
                    if damage_known {
                        output.schedule.request_damage();
                    } else {
                        output.schedule.request();
                    }
                }
            }
        }
        if let Some(headless) = &mut self.headless {
            for output in &mut headless.outputs {
                if output.id == id {
                    if damage_known {
                        output.schedule.request_damage();
                    } else {
                        output.schedule.request();
                    }
                }
            }
        }
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
    }
    /// The outputs showing the window that owns `surface`: its own and any it overlaps.
    pub(crate) fn committed_outputs(&self, surface: &WlSurface) -> Vec<floaters_core::OutputId> {
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        if let Some(popup) = self.popups.find_popup(&root)
            && let Ok(parent) = find_popup_root_surface(&popup)
        {
            root = parent;
        }
        let Some(window) = self.window_id(&root).and_then(|id| self.policy.window(id)) else {
            return Vec::new();
        };
        let visual = self
            .animations
            .rect(window.id(), window.geometry(), Instant::now());
        self.policy
            .outputs()
            .filter(|output| crate::scene::shows_on(&self.policy, window.output(), visual, *output))
            .collect()
    }
    /// The outputs a client is told its window is on: the window's own and any that its final
    /// geometry overlaps by [`ENTER_OVERLAP`]. Shadows and animations don't count; clients pick a
    /// display mode, a scale and a fullscreen output from this.
    pub(crate) fn entered_outputs(
        &self,
        window: &floaters_core::Window,
    ) -> Vec<floaters_core::OutputId> {
        self.policy
            .outputs()
            .filter(|output| {
                *output == window.output()
                    || self
                        .policy
                        .output_bounds(*output)
                        .is_some_and(|bounds| window.geometry().overlaps_by(bounds, ENTER_OVERLAP))
            })
            .collect()
    }
    /// Outputs that show `surface`, covering toplevels, popups, subsurfaces and layers.
    fn surface_outputs(&self, surface: &WlSurface) -> Vec<floaters_core::OutputId> {
        let outputs = self.committed_outputs(surface);
        if !outputs.is_empty() {
            return outputs;
        }
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        self.layers
            .iter()
            .filter(|layer| layer.surface.wl_surface() == &root)
            .map(|layer| layer.output)
            .chain(self.session_lock.output_of(&root))
            .collect()
    }
    /// Runs Smithay's `blocker_cleared` once per unique client in `clients`.
    pub(crate) fn finish_blocker_clears(
        &mut self,
        clients: Vec<smithay::reexports::wayland_server::Client>,
    ) {
        if clients.is_empty() {
            return;
        }
        let display = self.display.clone();
        let mut seen = std::collections::HashSet::with_capacity(clients.len());
        for client in clients {
            if seen.insert(client.id()) {
                self.client_compositor_state(&client)
                    .blocker_cleared(self, &display);
            }
        }
    }
    /// Releases wall-clock-due `wp_commit_timer_v1` blockers and fallback-expired FIFO barriers.
    pub(crate) fn service_commit_timing_and_fifo(&mut self, now: Duration) {
        let due_timers = self.commit_timing.release_due(now);
        self.finish_blocker_clears(due_timers);
        let expired_fifo = self.fifo.clear_expired(now);
        self.finish_blocker_clears(expired_fifo);
    }
    /// Releases `wp_commit_timer_v1` blockers for surfaces on `output_id` whose target presentation
    /// time is at or before `presentation_target`, so the upcoming fixed-refresh render latches
    /// them on time.
    pub(crate) fn release_commit_timing_for_output(
        &mut self,
        output_id: floaters_core::OutputId,
        presentation_target: Duration,
    ) {
        if !self.commit_timing.has_pending() {
            return;
        }
        let mut timing = std::mem::take(&mut self.commit_timing);
        let signaled = timing.release_for_presentation(presentation_target, |surface| {
            self.surface_outputs(surface).contains(&output_id)
        });
        self.commit_timing = timing;
        self.finish_blocker_clears(signaled);
    }
    /// Earliest wakeup needed for any pending FIFO fallback or `wp_commit_timer_v1` deadline.
    pub(crate) fn next_timing_deadline(&self, now: Duration) -> Option<Duration> {
        let fifo = self.fifo.next_deadline();
        let commit_timing = self.commit_timing.next_deadline(now, |surface, target| {
            let outputs = self.surface_outputs(surface);
            if let Some(backend) = &self.backend
                && backend.active
                && let Some(wakeup) = backend
                    .outputs
                    .iter()
                    .filter(|output| !output.vrr && outputs.contains(&output.id))
                    .map(|output| output.schedule.commit_timing_wakeup(target, now))
                    .min()
            {
                return wakeup;
            }
            if let Some(headless) = &self.headless
                && let Some(wakeup) = headless
                    .outputs
                    .iter()
                    .filter(|output| output.enabled() && outputs.contains(&output.id))
                    .map(|output| output.schedule.commit_timing_wakeup(target, now))
                    .min()
            {
                return wakeup;
            }
            target
        });
        fifo.into_iter().chain(commit_timing).min()
    }
    /// Whether `output_id` is currently showing a fullscreen window that requested tearing and has
    /// no compositor overlays (session lock, switcher, secure prompt, screenshot, confirmation card or recovery
    /// prompt) covering it.
    pub(crate) fn output_allows_tearing(&self, output_id: floaters_core::OutputId) -> bool {
        if self.is_locked()
            || self.secure.is_active()
            || self.screenshot.is_some()
            || self.confirm.is_some()
            || self.switcher.is_open()
            || self.recovery_prompt.is_some()
        {
            return false;
        }
        self.policy.windows().any(|window| {
            window.output() == output_id
                && window.placement() == Placement::Fullscreen
                && self.policy.is_visible(window.id())
                && self.windows.get(&window.id()).is_some_and(|managed| {
                    crate::protocols::tearing::surface_tree_allows_tearing(
                        managed.surface.wl_surface(),
                    )
                })
        })
    }
    /// Constrains `positioner` for `surface` to its output's work area, or output bounds when the
    /// owning window is fullscreen. Coordinates stay relative to the immediate parent's XDG window
    /// geometry.
    fn constrain_popup(
        &self,
        surface: &PopupSurface,
        positioner: PositionerState,
    ) -> Rectangle<i32, Logical> {
        let positioner = sanitize_positioner(positioner);
        let Some((root, parent_offset)) = popup_root_and_offset(surface) else {
            return positioner.get_geometry();
        };
        let Some(id) = self.window_id(&root) else {
            return positioner.get_geometry();
        };
        let (Some(managed), Some(window)) = (self.windows.get(&id), self.policy.window(id)) else {
            return positioner.get_geometry();
        };
        let toplevel_origin =
            crate::scene::window_geometry_origin(managed, window.geometry(), window.placement());
        let parent_origin: Point<i32, Logical> = (
            toplevel_origin.x.saturating_add(parent_offset.x),
            toplevel_origin.y.saturating_add(parent_offset.y),
        )
            .into();
        let output_id = if window.placement() == Placement::Floating {
            let anchor_x = f64::from(parent_origin.x)
                + f64::from(positioner.anchor_rect.loc.x)
                + f64::from(positioner.anchor_rect.size.w) * 0.5;
            let anchor_y = f64::from(parent_origin.y)
                + f64::from(positioner.anchor_rect.loc.y)
                + f64::from(positioner.anchor_rect.size.h) * 0.5;
            self.policy
                .outputs()
                .find(|output| {
                    self.policy
                        .output_bounds(*output)
                        .is_some_and(|bounds| bounds.contains(anchor_x, anchor_y))
                })
                .unwrap_or_else(|| window.output())
        } else {
            window.output()
        };
        let bounds = if window.placement() == Placement::Fullscreen {
            self.policy.output_bounds(output_id)
        } else {
            self.policy
                .work_area(output_id)
                .or_else(|| self.policy.output_bounds(output_id))
        };
        let Some(bounds) = bounds else {
            return positioner.get_geometry();
        };
        let target = Rectangle::new(
            (
                bounds
                    .x()
                    .saturating_sub(parent_origin.x)
                    .clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD),
                bounds
                    .y()
                    .saturating_sub(parent_origin.y)
                    .clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD),
            )
                .into(),
            (
                i32::try_from(bounds.width())
                    .expect("validated output width")
                    .clamp(1, MAX_POPUP_COORD),
                i32::try_from(bounds.height())
                    .expect("validated output height")
                    .clamp(1, MAX_POPUP_COORD),
            )
                .into(),
        );
        positioner.get_unconstrained_geometry(target)
    }
    pub(crate) fn window_id(&self, surface: &WlSurface) -> Option<WindowId> {
        self.windows
            .values()
            .find(|window| window.surface.wl_surface() == surface)
            .map(|window| window.id)
    }
    pub(crate) fn focus(&mut self, id: WindowId) {
        if let Err(error) = self.policy.focus(id) {
            tracing::debug!(?error, "focus rejected");
            return;
        }
        self.shell_focus = None;
        self.configure_windows();
    }
    pub(crate) fn reconcile_focus(&mut self) {
        let focused = if self.is_locked() {
            self.session_lock.focus().cloned().map(KeyboardFocus::from)
        } else if self.secure.is_active() {
            self.secure.surface().cloned().map(KeyboardFocus::from)
        } else if self.recovery_prompt.is_some() || self.switcher.is_open() {
            None
        } else {
            self.exclusive_layer_focus()
                .map(KeyboardFocus::from)
                .or_else(|| {
                    self.policy
                        .focused()
                        .and_then(|id| self.windows.get(&id))
                        .map(|window| window.surface.keyboard_focus())
                })
        };
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.current_focus() != focused
        {
            keyboard.set_focus(self, focused, SERIAL_COUNTER.next_serial());
        }
    }
    pub(crate) fn configure_windows(&mut self) {
        self.show_desktop.sync(&self.policy);
        if self.popup_workspace != self.policy.workspace() {
            self.popup_workspace = self.policy.workspace();
            self.close_shell_popups();
        }
        self.refresh_switcher();
        self.sync_x11_layout();
        self.publish_x11_work_areas();
        if let Some(config) = &self.config {
            for managed in self.windows.values_mut() {
                managed
                    .decoration
                    .configure(config.active().decorations.clone());
            }
        }
        self.sync_animations();
        self.refresh_recovery_prompt(Instant::now());
        self.reconcile_focus();
        for id in self.windows.keys() {
            self.configure_window(*id);
        }
        let scenes: Vec<_> = self
            .output_areas()
            .into_iter()
            .map(|(output, area)| PolicyScene::new(&self.policy, output, area))
            .collect();
        for scene in &scenes {
            if !self.output_scenes.contains(scene) {
                self.request_output_frame(scene.output, true);
            }
        }
        self.output_scenes = scenes;
        self.sync_x11_stacking();
        self.sync_pointer_constraint();
        self.update_pointer_cursor();
        self.mark_ipc_dirty();
    }
    pub(crate) fn configure_window(&self, id: WindowId) {
        let Some(managed) = self.windows.get(&id) else {
            return;
        };
        let Some(window) = self.policy.window(managed.id) else {
            return;
        };
        let geometry = window.geometry();
        let title_height = crate::scene::title_height(&managed.surface, window.placement());
        let WindowSurface::Wayland(surface) = &managed.surface else {
            self.configure_x11_window(id);
            return;
        };
        let client_sized = crate::window::initial_state::client_sizes_window(window);
        surface.with_pending_state(|pending| {
            if matches!(window.placement(), floaters_core::Placement::Fullscreen) {
                pending.states.set(xdg_toplevel::State::Fullscreen);
            } else {
                pending.states.unset(xdg_toplevel::State::Fullscreen);
            }
            let size = (
                i32::try_from(geometry.width()).expect("validated policy width"),
                i32::try_from(geometry.height())
                    .expect("validated policy height")
                    .saturating_sub(title_height)
                    .max(1),
            );
            pending.size = (!client_sized).then_some(size.into());
            if self.policy.focused() == Some(managed.id) {
                pending.states.set(xdg_toplevel::State::Activated);
            } else {
                pending.states.unset(xdg_toplevel::State::Activated);
            }
            if matches!(window.placement(), floaters_core::Placement::Maximized) {
                pending.states.set(xdg_toplevel::State::Maximized);
            } else {
                pending.states.unset(xdg_toplevel::State::Maximized);
            }
            // Every edge of a half or quarter meets the work area's border or the next tile, so
            // clients square off all corners and drop their shadows. Smithay strips these
            // states for clients older than xdg_wm_base version 2.
            let snapped = matches!(window.placement(), floaters_core::Placement::Snapped(_));
            for edge in [
                xdg_toplevel::State::TiledLeft,
                xdg_toplevel::State::TiledRight,
                xdg_toplevel::State::TiledTop,
                xdg_toplevel::State::TiledBottom,
            ] {
                if snapped {
                    pending.states.set(edge);
                } else {
                    pending.states.unset(edge);
                }
            }
        });
        if surface.send_pending_configure().is_some() {
            let size = surface.with_pending_state(|pending| pending.size);
            let committed = crate::scene::surface_geometry(surface.wl_surface()).size;
            compositor::with_states(surface.wl_surface(), |states| {
                states.data_map.insert_if_missing(SentSizes::default);
                if let Some(sizes) = states.data_map.get::<SentSizes>() {
                    sizes.sent(size, committed);
                }
            });
        }
    }
    pub(crate) fn configure_interaction(
        &mut self,
        id: WindowId,
        old_output: floaters_core::OutputId,
    ) {
        self.configure_interaction_with(id, old_output, None);
    }
    /// Applies an interactive geometry change. `moved_from` is the window's previous geometry
    /// when only its position changed; `None` means its size or state changed too.
    pub(crate) fn configure_interaction_with(
        &mut self,
        id: WindowId,
        old_output: floaters_core::OutputId,
        moved_from: Option<floaters_core::Rect>,
    ) {
        let window = self.policy.window(id);
        let new_output = window.map(floaters_core::Window::output);
        let new_geometry = window.map(floaters_core::Window::geometry);
        let output_changed = new_output != Some(old_output);
        let fast = moved_from.is_some() && !output_changed;
        if fast {
            self.sync_interactive_animation(id);
        } else {
            self.sync_animations();
        }
        let needs_configure = !fast
            || self
                .windows
                .get(&id)
                .is_some_and(|w| matches!(w.surface, WindowSurface::X11 { .. }));
        if needs_configure {
            self.configure_window(id);
        }
        // A window spanning outputs shows on outputs besides its own; repaint each one that its
        // old or new geometry reaches so none keeps a stale copy.
        let schedule = |output: floaters_core::OutputId, area: Option<floaters_core::Rect>| {
            output == old_output
                || Some(output) == new_output
                || area.is_some_and(|area| {
                    [moved_from, new_geometry]
                        .into_iter()
                        .flatten()
                        .any(|rect| crate::scene::reaches(rect, area))
                })
        };
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                if schedule(output.id, output.mapping().map(|mapping| mapping.area)) {
                    output.schedule.request();
                }
            }
        }
        if let Some(headless) = &mut self.headless {
            for output in &mut headless.outputs {
                if schedule(output.id, output.area()) {
                    output.schedule.request();
                }
            }
        }
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
        if output_changed {
            self.mark_ipc_dirty();
        }
    }
    pub(crate) fn remap_pending_windows(&mut self) {
        self.map_pending_x11();
        let pending = self.pending_windows.clone();
        for window in pending {
            self.map_or_unmap(window.wl_surface());
        }
    }
    pub(crate) fn dmabuf_global(
        &mut self,
        renderer: &floaters_vulkan::VulkanRenderer,
    ) -> anyhow::Result<()> {
        use anyhow::Context;
        use smithay::wayland::dmabuf::DmabufFeedbackBuilder;
        let device = renderer
            .render_device()
            .context("Vulkan device has no DRM render node")?;
        let feedback =
            DmabufFeedbackBuilder::new(device, renderer.dmabuf_formats().iter().copied())
                .build()
                .context("build DMA-BUF device feedback")?;
        self.dmabuf
            .create_global_with_default_feedback::<Self>(&self.display, &feedback);
        Ok(())
    }
    pub(crate) fn map_or_unmap(&mut self, surface: &WlSurface) {
        let mapped = compositor::with_states(surface, |states| {
            states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .is_some_and(|state| state.lock().is_ok_and(|state| state.buffer().is_some()))
        });
        if !mapped {
            self.unmap_window(surface);
            return;
        }
        let Some(index) = self
            .pending_windows
            .iter()
            .position(|window| window.wl_surface() == surface)
        else {
            return;
        };
        let pending = &self.pending_windows[index];
        let cached = compositor::with_states(pending.wl_surface(), |states| {
            *states.cached_state.get::<SurfaceCachedState>().current()
        });
        let bbox = smithay::desktop::utils::bbox_from_surface_tree(pending.wl_surface(), (0, 0));
        let size = cached.geometry.unwrap_or(bbox).size;
        let title = crate::scene::title_height(
            &WindowSurface::Wayland(pending.clone()),
            floaters_core::Placement::Floating,
        );
        let width = u32::try_from(size.w.max(1)).unwrap_or(800);
        let height = u32::try_from(size.h.max(1).saturating_add(title)).unwrap_or(600);
        let Some((output, geometry)) = self.policy.new_window_geometry(width, height) else {
            return;
        };
        let surface = self.pending_windows.remove(index);
        match self
            .policy
            .create_window(output, self.policy.workspace(), geometry)
        {
            Ok(id) => {
                let Some(next_id) = self.next_window_id.checked_add(1) else {
                    surface.send_close();
                    self.running = false;
                    return;
                };
                let external_id = self.next_window_id;
                self.next_window_id = next_id;
                let wl_surface = surface.wl_surface().clone();
                // The warden's windows (the ScreenCast source picker) answer a request another
                // application is waiting on, so they stay above ordinary windows.
                if surface
                    .wl_surface()
                    .client()
                    .and_then(|client| client.get_data::<ClientState>().map(ClientState::role))
                    == Some(Role::Prompter)
                    && let Err(error) = self.policy.set_always_on_top(id, true)
                {
                    tracing::warn!(?error, "keep the warden window on top");
                }
                self.windows.insert(
                    id,
                    ManagedWindow {
                        id,
                        external_id,
                        surface: WindowSurface::Wayland(surface),
                        last_frame_size: None,
                        decoration: Decoration::new(),
                        snapshot: crate::animation::Snapshot::default(),
                        probe: crate::window::responsiveness::Probe::default(),
                        foreign_toplevel: None,
                    },
                );
                self.register_foreign_toplevel(id);
                self.update_constraints(id);
                self.apply_initial_state(id, &wl_surface);
                self.adopt_window(id);
                self.update_toplevel_drag();
                self.focus(id);
            }
            Err(error) => {
                tracing::warn!(?error, "cannot manage toplevel");
                surface.send_close();
            }
        }
    }
    /// Drops the window of a toplevel whose buffer went away, and waits for the client to map it anew.
    fn unmap_window(&mut self, surface: &WlSurface) {
        let Some(id) = self.window_id(surface) else {
            return;
        };
        self.toplevel_drags.detach(surface);
        if !self.toplevel_drags.is_active() {
            self.cancel_window_pointer_input(id);
        }
        self.cancel_window_touch(id);
        self.cancel_surface_stylus(surface);
        self.remove_foreign_toplevel(id);
        self.retire_window(id);
        let window = self.windows.remove(&id).expect("mapped window");
        if let Err(error) = self.policy.remove_window(window.id) {
            tracing::error!(?error, "unmap policy failed");
        }
        match window.surface {
            WindowSurface::Wayland(surface) => {
                self.request_initial_state(&surface, |requested| {
                    *requested = crate::window::initial_state::InitialState::default();
                });
                self.pending_windows.push(surface);
            }
            WindowSurface::X11 { window, .. } => self.xwayland.pending.push(window),
        }
        self.configure_windows();
    }
    pub(crate) fn register_foreign_toplevel(&mut self, id: WindowId) {
        let Some((title, app_id)) = self
            .windows
            .get(&id)
            .map(|managed| managed.surface.metadata())
        else {
            return;
        };
        let handle = self
            .foreign_toplevel_list
            .new_toplevel::<Self>(title, app_id);
        handle.user_data().insert_if_missing(|| id);
        if let Some(managed) = self.windows.get_mut(&id) {
            managed.foreign_toplevel = Some(handle);
        }
    }
    pub(crate) fn sync_foreign_toplevel(&mut self, id: WindowId) {
        let Some(managed) = self.windows.get(&id) else {
            return;
        };
        let Some(handle) = &managed.foreign_toplevel else {
            return;
        };
        let (title, app_id) = managed.surface.metadata();
        let changed = handle.title() != title || handle.app_id() != app_id;
        if changed {
            handle.send_title(&title);
            handle.send_app_id(&app_id);
            handle.send_done();
            self.mark_ipc_dirty();
        }
    }
    pub(crate) fn remove_foreign_toplevel(&mut self, id: WindowId) {
        self.capture.window_removed(id);
        if let Some(handle) = self
            .windows
            .get_mut(&id)
            .and_then(|managed| managed.foreign_toplevel.take())
        {
            self.foreign_toplevel_list.remove_toplevel(&handle);
        }
    }
    pub(crate) fn update_constraints(&mut self, id: WindowId) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        if let WindowSurface::X11 {
            window: surface, ..
        } = &window.surface
        {
            let surface = surface.clone();
            self.update_x11_constraints(id, &surface);
            return;
        }
        let cached = compositor::with_states(window.surface.wl_surface(), |states| {
            *states.cached_state.get::<SurfaceCachedState>().current()
        });
        let title = u32::try_from(crate::scene::title_height(
            &window.surface,
            self.policy
                .window(id)
                .expect("managed window has policy")
                .placement(),
        ))
        .expect("nonnegative title height");
        let constraints = window_constraints(
            (
                u32::try_from(cached.min_size.w).unwrap_or(0),
                u32::try_from(cached.min_size.h).unwrap_or(0),
            ),
            (
                u32::try_from(cached.max_size.w).unwrap_or(0),
                u32::try_from(cached.max_size.h).unwrap_or(0),
            ),
            title,
        );
        match constraints.and_then(|constraints| self.policy.set_size_constraints(id, constraints))
        {
            Ok(()) => {}
            Err(error) => tracing::debug!(?error, "client size constraints rejected"),
        }
    }
    /// `requested_ack` is the configure serial the client had acknowledged when it sent the
    /// commit now being applied, from [`record_commit_ack_serial`].
    #[expect(
        clippy::option_option,
        reason = "None means no record; Some(None) means the commit preceded every acknowledgement"
    )]
    fn sync_committed_geometry(&mut self, id: WindowId, requested_ack: Option<Option<Serial>>) {
        let Some(managed) = self.windows.get_mut(&id) else {
            return;
        };
        let WindowSurface::Wayland(surface) = &managed.surface else {
            return;
        };
        let Some(window) = self.policy.window(id) else {
            return;
        };
        let size = crate::scene::surface_geometry(surface.wl_surface()).size;
        let title = crate::scene::title_height(&managed.surface, window.placement());
        // A client switching to its own decorations keeps its size and loses the title bar, so
        // the frame changes with the title as well as with the client's size.
        let frame = Size::from((size.w, size.h.saturating_add(title)));
        // A rendering thread can commit a frame drawn for the configure the client's latest
        // acknowledgement superseded. Skip such frames, without recording them, until the
        // client commits the newest configured size.
        let stale = compositor::with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get::<SentSizes>()
                .is_some_and(|sizes| sizes.is_stale(size))
        });
        if stale {
            return;
        }
        let resizing = self
            .interaction
            .as_ref()
            .is_some_and(|grab| grab.is_resizing(id))
            || self.touch.is_resizing(id);
        if window.placement() != floaters_core::Placement::Floating || resizing {
            managed.last_frame_size = Some(frame);
            return;
        }
        // An old buffer must not undo geometry requested by an outstanding compositor configure,
        // nor one the client acknowledged while this commit waited on a blocker.
        let settled = compositor::with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .is_some_and(|data| {
                    data.lock().is_ok_and(|attributes| {
                        requested_ack.is_none_or(|serial| serial == attributes.configure_serial)
                            && attributes.pending_configures().is_empty()
                            && !attributes.has_pending_changes()
                            && !attributes
                                .current
                                .states
                                .contains(xdg_toplevel::State::Resizing)
                    })
                })
        });
        if !settled {
            return;
        }
        // An acknowledgement can precede the rendering thread's commit with the configured size.
        if managed.last_frame_size.replace(frame) == Some(frame) {
            return;
        }
        let (Ok(width), Ok(height)) = (u32::try_from(frame.w), u32::try_from(frame.h)) else {
            return;
        };
        let geometry = window.geometry();
        let output = window.output();
        let client_sized = crate::window::initial_state::client_sizes_window(window);
        let Some(committed) =
            self.committed_floating_rect(id, output, geometry, (width, height), client_sized)
        else {
            return;
        };
        if client_sized && let Err(error) = self.policy.confirm_floating_size(id) {
            tracing::debug!(?error, "confirm floating size");
        }
        if committed == geometry {
            if client_sized {
                self.configure_window(id);
            }
            return;
        }
        match self.policy.move_resize(id, output, committed) {
            Ok(()) => {
                if let Some(applied) = self.policy.window(id).map(floaters_core::Window::geometry) {
                    if let Some(grab) = &mut self.interaction {
                        grab.reanchor(id, applied, self.pointer_location);
                    }
                    self.touch.update_move_geometry(id, applied);
                }
                self.configure_windows();
            }
            Err(error) => tracing::debug!(?error, "client geometry rejected"),
        }
    }
    fn committed_floating_rect(
        &self,
        id: WindowId,
        output: floaters_core::OutputId,
        geometry: Rect,
        (width, height): (u32, u32),
        client_sized: bool,
    ) -> Option<Rect> {
        let drag_anchor = if self
            .interaction
            .as_ref()
            .is_some_and(|grab| grab.is_moving(id))
        {
            Some(self.pointer_location)
        } else {
            self.touch.move_position(id)
        };
        if let Some(pointer) = drag_anchor {
            if client_sized
                && let Ok(restored) = Rect::new(0, 0, width, height)
                && let Some(anchored) =
                    crate::input::restored_drag_geometry(geometry, restored, pointer)
            {
                return Some(anchored);
            }
            return Rect::new(geometry.x(), geometry.y(), width, height).ok();
        }
        if client_sized && self.dragged_toplevel() != Some(id) {
            return self
                .policy
                .work_area(output)
                .and_then(|area| crate::window::initial_state::centred(area, (width, height)));
        }
        Rect::new(geometry.x(), geometry.y(), width, height).ok()
    }
    pub(crate) fn record_input_serial(&mut self, serial: Serial, surface: Option<WlSurface>) {
        let Some(client) = surface.and_then(|surface| surface.client()) else {
            return;
        };
        if self.input_serials.len() == 64 {
            self.input_serials.pop_front();
        }
        self.input_serials
            .push_back((serial, client.id(), Instant::now()));
    }
    pub(crate) fn authorized_serial(&self, serial: Serial, surface: &WlSurface) -> bool {
        let Some(client) = surface.client() else {
            return false;
        };
        self.input_serials.iter().any(|(seen, owner, created)| {
            *seen == serial && *owner == client.id() && created.elapsed() < Duration::from_secs(5)
        })
    }
}
impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}
impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(data) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            &data.compositor_state
        } else {
            &client
                .get_data::<ClientState>()
                .expect("listener inserts ClientState")
                .compositor
        }
    }
    #[expect(
        clippy::too_many_lines,
        reason = "surface creation installs explicit-sync and DMA-BUF commit hooks alongside accounting"
    )]
    fn new_surface(&mut self, surface: &WlSurface) {
        self.surface_count = self.surface_count.saturating_add(1);
        compositor::add_pre_commit_hook::<Self, _>(surface, |_, _, surface| {
            record_commit_ack_serial(surface);
        });
        if let Some(client) = surface.client() {
            let count = client
                .get_data::<ClientState>()
                .map(|data| &data.surfaces)
                .or_else(|| {
                    client
                        .get_data::<smithay::xwayland::XWaylandClientData>()
                        .and_then(|data| data.user_data().get::<ClientState>())
                        .map(|data| &data.surfaces)
                })
                .expect("client has surface accounting")
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if count >= 1024 || self.surface_count > 8192 {
                self.display
                    .backend_handle()
                    .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                return;
            }
        }
        compositor::add_pre_commit_hook::<Self, _>(surface, |state, _, surface| {
            use smithay::backend::renderer::sync::Fence as _;
            let (acquire, dmabuf) = compositor::with_states(surface, |states| {
                let acquire = states
                    .cached_state
                    .get::<DrmSyncobjCachedState>()
                    .pending()
                    .acquire_point
                    .clone();
                if acquire.is_some() {
                    return (acquire, None);
                }
                let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                let dmabuf = match attributes.pending().buffer.as_ref() {
                    Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer).ok().cloned(),
                    _ => None,
                };
                (None, dmabuf)
            });
            if let Some(acquire) = acquire {
                if acquire.is_signaled() {
                    return;
                }
                if state.has_pending_flip() {
                    let signal = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    compositor::add_blocker(
                        surface,
                        DeferredAcquireBlocker(std::sync::Arc::clone(&signal)),
                    );
                    state.deferred_acquires.push(DeferredAcquire {
                        surface: surface.clone(),
                        acquire,
                        signal,
                    });
                    return;
                }
                match acquire.generate_blocker() {
                    Ok((blocker, source)) => {
                        let client = surface.client();
                        let display = state.display.clone();
                        match state.handle.insert_source(source, move |(), (), state| {
                            if let Some(client) = &client {
                                state
                                    .client_compositor_state(client)
                                    .blocker_cleared(state, &display);
                            }
                            Ok(())
                        }) {
                            Ok(_) => compositor::add_blocker(surface, blocker),
                            Err(error) => {
                                tracing::error!(?error, "register explicit acquire fence");
                                if let Some(client) = surface.client() {
                                    state.display.backend_handle().kill_client(
                                        client.id(),
                                        DisconnectReason::ConnectionClosed,
                                    );
                                }
                            }
                        }
                    }
                    Err(error) => {
                        tracing::error!(?error, "create explicit acquire blocker");
                        if let Some(client) = surface.client() {
                            state
                                .display
                                .backend_handle()
                                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                        }
                    }
                }
                return;
            }
            if let Some(dmabuf) = dmabuf
                && let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ)
            {
                let client = surface.client();
                let display = state.display.clone();
                match state.handle.insert_source(source, move |(), _, state| {
                    if let Some(client) = &client {
                        state
                            .client_compositor_state(client)
                            .blocker_cleared(state, &display);
                    }
                    Ok(())
                }) {
                    Ok(_) => compositor::add_blocker(surface, blocker),
                    Err(error) => {
                        tracing::error!(?error, "register DMA-BUF readiness");
                        if let Some(client) = surface.client() {
                            state
                                .display
                                .backend_handle()
                                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                        }
                    }
                }
            }
        });
    }
    fn destroyed(&mut self, surface: &WlSurface) {
        self.surface_count = self.surface_count.saturating_sub(1);
        self.lock_surface_destroyed(surface);
        self.cancel_surface_touch(surface);
        self.cancel_surface_stylus(surface);
        if self
            .drag_icon
            .as_ref()
            .is_some_and(|icon| &icon.surface == surface)
        {
            self.drag_icon = None;
            self.request_cursor_update(self.cursor_bounds);
        }
        if matches!(&self.client_cursor, CursorImageStatus::Surface(cursor) if cursor == surface) {
            self.cursor_image(&self.seat.clone(), CursorImageStatus::default_named());
        }
        if let Some(client) = surface.client()
            && let Some(data) = client.get_data::<ClientState>().or_else(|| {
                client
                    .get_data::<smithay::xwayland::XWaylandClientData>()
                    .and_then(|data| data.user_data().get::<ClientState>())
            })
        {
            data.surfaces
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn new_subsurface(&mut self, surface: &WlSurface, parent: &WlSurface) {
        let mut depth = 0;
        let mut ancestor = Some(parent.clone());
        while let Some(surface) = ancestor {
            depth += 1;
            if depth > 64 {
                break;
            }
            ancestor = compositor::get_parent(&surface);
        }
        let mut descendants = vec![(surface.clone(), depth)];
        let mut valid = true;
        while let Some((surface, depth)) = descendants.pop() {
            if depth > 64 {
                valid = false;
                break;
            }
            compositor::with_states(
                &surface,
                floaters_vulkan::VulkanRenderer::detach_shm_texture,
            );
            descendants.extend(
                compositor::get_children(&surface)
                    .into_iter()
                    .map(|child| (child, depth + 1)),
            );
        }
        if valid {
            return;
        }
        if let Some(client) = surface.client() {
            self.display
                .backend_handle()
                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
        }
    }
    fn commit(&mut self, surface: &WlSurface) {
        let requested_ack = take_commit_ack_serial(surface);
        // Names the overlay's content while the buffer assignment is still visible.
        crate::overlays::switcher::content::surface_committed(surface);
        // Smithay consumes buffer assignments; callback-only commits keep no-op pacing.
        let buffer_changed = compositor::with_states(surface, |states| {
            states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer
                .is_some()
        });
        on_commit_buffer_handler::<Self>(surface);
        self.sync_committed_surface(surface);
        self.fifo
            .on_commit(surface, Duration::from(self.clock.now()));
        if self.commit_lock_surface(surface) || self.commit_layer(surface) {
            return;
        }
        if !self.tracked_popups.is_empty() {
            self.popups.commit(surface);
        }
        self.map_or_unmap(surface);
        if let Some(toplevel) = self
            .pending_windows
            .iter()
            .find(|toplevel| toplevel.wl_surface() == surface)
            && !toplevel.is_initial_configure_sent()
        {
            // Decoration preferences and size constraints arrive before the initial bufferless commit.
            toplevel.send_configure();
        }
        self.commit_x11(surface);
        if let Some(id) = self.window_id(surface) {
            if buffer_changed {
                self.capture.mark_window_dirty(id);
            }
            if crate::protocols::toplevel_icon::take_icon_changed(surface) {
                self.mark_ipc_dirty();
            }
            self.update_constraints(id);
            self.sync_committed_geometry(id, requested_ack);
        }
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        let drag_commit = self
            .drag_icon
            .as_ref()
            .is_some_and(|icon| icon.surface == root);
        if drag_commit && let Some(icon) = &mut self.drag_icon {
            if surface == &icon.surface {
                let delta = compositor::with_states(surface, |states| {
                    states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_delta
                        .take()
                })
                .unwrap_or_default();
                icon.offset.x = icon.offset.x.saturating_add(delta.x);
                icon.offset.y = icon.offset.y.saturating_add(delta.y);
            }
            self.request_cursor_update(self.cursor_bounds);
        } else if matches!(&self.cursor, CursorImageStatus::Surface(cursor) if cursor == &root) {
            // Native hardware cursors answer frame callbacks from cursor-only updates, which
            // run even when the plane image and position are unchanged.
            self.request_cursor_update(self.cursor_bounds);
            if let Some(headless) = &mut self.headless {
                for output in &mut headless.outputs {
                    if output.schedule.cursor_dirty() {
                        output.schedule.request();
                    }
                }
            }
        } else if !self.stylus_cursor_committed(&root) {
            let outputs = self.committed_outputs(surface);
            if outputs.is_empty() {
                return;
            }
            for id in outputs {
                self.request_output_frame(id, buffer_changed);
            }
            // A preview on another output shows this window's content too.
            if buffer_changed && self.previews_shown() {
                self.request_redraw();
            }
        }
    }
}
impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}
impl SeatHandler for State {
    type KeyboardFocus = KeyboardFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }
    fn focus_changed(&mut self, _seat: &Seat<Self>, focused: Option<&KeyboardFocus>) {
        use smithay::wayland::seat::WaylandFocus;
        // Whoever is at a lock screen must not paste the user's clipboard into it.
        set_data_device_focus(
            &self.display,
            &self.seat,
            focused
                .filter(|_| !self.is_locked())
                .and_then(WaylandFocus::wl_surface)
                .and_then(|surface| surface.client()),
        );
    }
    fn led_state_changed(&mut self, _seat: &Seat<Self>, leds: smithay::input::keyboard::LedState) {
        for keyboard in &mut self.led_keyboards {
            keyboard.led_update(leds.into());
        }
    }
    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.client_cursor = image;
        if self.dnd_cursor != DndCursor::Inactive {
            self.dnd_cursor = if self.client_cursor == CursorImageStatus::Hidden {
                DndCursor::Hidden
            } else {
                DndCursor::Grabbing
            };
            self.cursor_override = self.high_priority_cursor_override().or_else(|| {
                (self.dnd_cursor == DndCursor::Grabbing).then_some(CursorIcon::Grabbing)
            });
        }
        // Reusing a cursor surface can change its hotspot without a buffer commit.
        if self.cursor_override.is_none()
            && matches!((&self.cursor, &self.client_cursor), (CursorImageStatus::Surface(old), CursorImageStatus::Surface(new)) if old == new)
        {
            self.request_cursor_update(self.cursor_bounds);
        }
        self.update_cursor();
    }
}
impl SelectionHandler for State {
    type SelectionUserData = crate::overlays::screenshot::SelectionOwner;

    fn new_selection(
        &mut self,
        target: smithay::wayland::selection::SelectionTarget,
        source: Option<smithay::wayland::selection::SelectionSource>,
        _seat: Seat<Self>,
    ) {
        if target == smithay::wayland::selection::SelectionTarget::Clipboard
            && let Some(wm) = &mut self.xwayland.wm
            && let Err(error) = wm.new_selection(target, source.map(|source| source.mime_types()))
        {
            tracing::debug!(?error, "forward Wayland clipboard offer to X11");
        }
    }

    fn send_selection(
        &mut self,
        target: smithay::wayland::selection::SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        owner: &Self::SelectionUserData,
    ) {
        match owner {
            crate::overlays::screenshot::SelectionOwner::Image(png) => {
                crate::overlays::screenshot::send_image(png, &mime_type, fd);
            }
            crate::overlays::screenshot::SelectionOwner::X11(xwm) => {
                if let Some(wm) = &mut self.xwayland.wm
                    && wm.id() == *xwm
                    && let Err(error) =
                        wm.send_selection(target, mime_type, fd, self.handle.clone())
                {
                    tracing::debug!(?error, "transfer X11 clipboard to Wayland");
                }
            }
        }
    }
}
impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
}
impl ClientDndGrabHandler for State {
    fn started(
        &mut self,
        source: Option<WlDataSource>,
        icon: Option<WlSurface>,
        _seat: Seat<Self>,
    ) {
        self.toplevel_drags.start(source.as_ref());
        self.drag_icon = icon.map(|surface| crate::cursor::DragIcon {
            surface,
            offset: (0, 0).into(),
        });
        // Show the grabbing cursor throughout the drag unless a higher-priority mode owns it
        // or the drag source explicitly hides the cursor during the grab.
        self.dnd_cursor = DndCursor::Grabbing;
        self.cursor_override = Some(
            self.high_priority_cursor_override()
                .unwrap_or(CursorIcon::Grabbing),
        );
        self.update_cursor();
        self.request_cursor_update(self.cursor_bounds);
    }

    fn dropped(&mut self, _target: Option<WlSurface>, _validated: bool, _seat: Seat<Self>) {
        self.toplevel_drags.finish();
        self.drag_icon = None;
        self.dnd_cursor = DndCursor::Inactive;
        // Smithay calls this from inside the pointer grab, so the hit test waits for the next
        // motion; until a surface regains focus and sets its own cursor, show the default one.
        self.cursor_override = Some(
            self.high_priority_cursor_override()
                .unwrap_or(CursorIcon::Default),
        );
        self.update_cursor();
        self.request_cursor_update(self.cursor_bounds);
    }
}
impl ServerDndGrabHandler for State {
    fn send(&mut self, _mime: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}
impl OutputHandler for State {}
impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf
    }
    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self
            .backend
            .as_mut()
            .is_some_and(|backend| backend.renderer.import_dmabuf(&dmabuf, None).is_ok())
            || self
                .headless
                .as_mut()
                .is_some_and(|backend| backend.renderer.import_dmabuf(&dmabuf, None).is_ok())
            || self
                .nested
                .as_mut()
                .is_some_and(|backend| backend.renderer.import_dmabuf(&dmabuf, None).is_ok())
        {
            if let Err(error) = notifier.successful::<Self>() {
                tracing::warn!(?error, "client vanished during DMA-BUF import");
            }
        } else {
            notifier.failed();
        }
    }
}
impl DrmSyncobjHandler for State {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.syncobj.as_mut()
    }
}
impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.shell
    }
    fn client_pong(&mut self, client: smithay::wayland::shell::xdg::ShellClient) {
        for managed in self.windows.values_mut() {
            if matches!(&managed.surface, WindowSurface::Wayland(surface) if surface.client() == client)
            {
                managed.probe.pong(None, Instant::now());
            }
        }
        self.refresh_recovery_prompt(Instant::now());
    }
    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        if self
            .windows
            .len()
            .saturating_add(self.pending_windows.len())
            >= 512
        {
            surface.send_close();
            return;
        }
        self.pending_windows.push(surface);
    }
    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let geometry = self.constrain_popup(&surface, positioner);
        surface.with_pending_state(|pending| pending.geometry = geometry);
        if let Err(error) = self.popups.track_popup(PopupKind::Xdg(surface.clone())) {
            tracing::debug!(?error, "popup disappeared");
        } else {
            self.tracked_popups.push(surface.wl_surface().clone());
        }
        if let Err(error) = surface.send_configure() {
            tracing::debug!(?error, "popup configure rejected");
        }
    }
    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        if Seat::<Self>::from_resource(&seat) != Some(self.seat.clone()) {
            return;
        }
        let popup = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&popup) else {
            return;
        };
        // A grab takes the keyboard, so none may start over a lock screen or prompt.
        if self.is_locked() || self.secure.is_active() || self.recovery_prompt.is_some() {
            if let Err(error) = PopupManager::dismiss_popup(&root, &popup) {
                tracing::debug!(?error, "dismiss popup that may not grab input");
            }
            return;
        }
        if !self.authorized_serial(serial, &root) {
            return;
        }
        let seat = self.seat.clone();
        match self
            .popups
            .grab_popup::<Self>(root.into(), popup, &seat, serial)
        {
            Ok(grab) => {
                self.popup_grab = Some(grab.clone());
                if let Some(keyboard) = seat.get_keyboard() {
                    keyboard.set_focus(self, grab.current_grab(), serial);
                    keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
                }
                if let Some(pointer) = seat.get_pointer() {
                    pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Clear);
                }
            }
            Err(error) => tracing::debug!(?error, "popup grab rejected"),
        }
    }
    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        let geometry = self.constrain_popup(&surface, positioner);
        surface.with_pending_state(|pending| {
            pending.geometry = geometry;
            pending.positioner = positioner;
        });
        surface.send_repositioned(token);
    }
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if let Err(error) = self.policy.maximize(id) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        } else {
            self.request_initial_state(&surface, |state| state.maximized = true);
        }
    }
    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if let Err(error) = self.policy.restore(id) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        } else {
            self.request_initial_state(&surface, |state| state.maximized = false);
        }
    }
    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        output: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
    ) {
        let output = output.and_then(|output| self.requested_output(&output));
        if let Some(id) = self.window_id(surface.wl_surface()) {
            self.fullscreen_window(id, output);
            self.configure_windows();
        } else {
            self.request_initial_state(&surface, |state| {
                state.fullscreen = true;
                state.output = output;
            });
        }
    }
    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if let Err(error) = self.policy.set_fullscreen(id, false) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        } else {
            self.request_initial_state(&surface, |state| {
                state.fullscreen = false;
                state.output = None;
            });
        }
    }
    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if let Err(error) = self.policy.minimize(id) {
                tracing::debug!(?error);
            }
            self.configure_windows();
        }
    }
    fn show_window_menu(
        &mut self,
        surface: ToplevelSurface,
        _seat: wl_seat::WlSeat,
        _serial: Serial,
        location: Point<i32, Logical>,
    ) {
        let Some(id) = self.window_id(surface.wl_surface()) else {
            return;
        };
        let at = self
            .surface_origin_for(surface.wl_surface())
            .map_or(self.pointer_location, |origin| origin + location.to_f64());
        self.publish_window_menu(id, at);
    }
    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        if Seat::<Self>::from_resource(&seat) == Some(self.seat.clone()) {
            self.start_client_interaction(surface.wl_surface(), serial, None);
        }
    }
    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        if Seat::<Self>::from_resource(&seat) == Some(self.seat.clone())
            && let Some(edge) = crate::input::resize_edge(edges)
        {
            self.start_client_interaction(surface.wl_surface(), serial, Some(edge));
        }
    }
    fn parent_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            self.sync_parent(id);
            self.configure_windows();
        }
    }
    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            self.sync_foreign_toplevel(id);
        }
    }
    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_id(surface.wl_surface()) {
            self.sync_foreign_toplevel(id);
        }
    }
    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.toplevel_drags.detach(surface.wl_surface());
        self.pending_windows.retain(|pending| pending != &surface);
        if let Some(id) = self.window_id(surface.wl_surface()) {
            if !self.toplevel_drags.is_active() {
                self.cancel_window_pointer_input(id);
            }
            self.cancel_window_touch(id);
            self.cancel_surface_stylus(surface.wl_surface());
            self.remove_foreign_toplevel(id);
            self.retire_window(id);
            self.windows.remove(&id);
            if let Err(error) = self.policy.remove_window(id) {
                tracing::error!(?error);
            }
            self.configure_windows();
        }
    }
}
impl ForeignToplevelListHandler for State {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.foreign_toplevel_list
    }
}
impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, surface: ToplevelSurface) {
        self.request_mode(surface, Mode::ServerSide);
    }
    fn request_mode(&mut self, surface: ToplevelSurface, mode: Mode) {
        surface.with_pending_state(|pending| pending.decoration_mode = Some(mode));
        if self.window_id(surface.wl_surface()).is_none() {
            // A maximized size leaves room for the title bar.
            self.request_initial_state(&surface, |_| {});
        } else if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }
    fn unset_mode(&mut self, surface: ToplevelSurface) {
        self.request_mode(surface, Mode::ServerSide);
    }
}
impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.activation
    }
    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        data.serial.as_ref().is_some_and(|(serial, seat)| {
            Seat::<Self>::from_resource(seat) == Some(self.seat.clone())
                && data.surface.as_ref().is_some_and(|surface| {
                    self.authorized_serial(*serial, surface)
                        && self
                            .seat
                            .get_keyboard()
                            .and_then(|keyboard| keyboard.current_focus())
                            .and_then(|focus| {
                                smithay::wayland::seat::WaylandFocus::wl_surface(&focus)
                                    .map(std::borrow::Cow::into_owned)
                            })
                            .as_ref()
                            == Some(surface)
                })
        })
    }
    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        self.activation.remove_token(&token);
        // Nothing may take focus from a lock screen or prompt.
        if !self.is_locked()
            && !self.secure.is_active()
            && data.timestamp.elapsed() < Duration::from_secs(5)
            && let Some(id) = self.window_id(&surface)
        {
            self.focus(id);
        }
    }
}
/// Keeps client-supplied positioner coordinates far from `i32` overflow in Smithay's constraint math.
const MAX_POPUP_COORD: i32 = 100_000_000;

fn sanitize_positioner(mut positioner: PositionerState) -> PositionerState {
    positioner.rect_size.w = positioner.rect_size.w.clamp(0, MAX_POPUP_COORD);
    positioner.rect_size.h = positioner.rect_size.h.clamp(0, MAX_POPUP_COORD);
    positioner.anchor_rect.loc.x = positioner
        .anchor_rect
        .loc
        .x
        .clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD);
    positioner.anchor_rect.loc.y = positioner
        .anchor_rect
        .loc
        .y
        .clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD);
    positioner.anchor_rect.size.w = positioner.anchor_rect.size.w.clamp(0, MAX_POPUP_COORD);
    positioner.anchor_rect.size.h = positioner.anchor_rect.size.h.clamp(0, MAX_POPUP_COORD);
    positioner.offset.x = positioner.offset.x.clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD);
    positioner.offset.y = positioner.offset.y.clamp(-MAX_POPUP_COORD, MAX_POPUP_COORD);
    positioner
}

/// Walks a popup's parent chain to its root surface and returns the immediate parent's geometry
/// origin relative to that root's XDG window geometry.
fn popup_root_and_offset(surface: &PopupSurface) -> Option<(WlSurface, Point<i32, Logical>)> {
    let mut parent = surface.get_parent_surface()?;
    let mut offset: Point<i32, Logical> = (0, 0).into();
    for _ in 0..64 {
        if compositor::get_role(&parent) != Some(XDG_POPUP_ROLE) {
            return Some((parent, offset));
        }
        let (loc, next_parent) = compositor::with_states(&parent, |states| {
            let attributes = states.data_map.get::<XdgPopupSurfaceData>()?.lock().ok()?;
            let loc = attributes
                .server_pending
                .as_ref()
                .unwrap_or_else(|| attributes.current_server_state())
                .geometry
                .loc;
            Some((loc, attributes.parent.clone()?))
        })?;
        offset.x = offset.x.saturating_add(loc.x);
        offset.y = offset.y.saturating_add(loc.y);
        parent = next_parent;
    }
    None
}

/// What a client may do beyond the public protocols.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Role {
    /// Any application, the shell included.
    #[default]
    Ordinary,
    /// floaters-warden, the only client that sees `floaters_prompt_manager_v1`.
    Prompter,
    /// The lock screen the compositor started, the only client that may take over a lock.
    Locker,
}
#[derive(Default)]
pub(crate) struct ClientState {
    compositor: CompositorClientState,
    surfaces: std::sync::atomic::AtomicUsize,
    role: Role,
}
impl ClientState {
    /// State for the warden's connection.
    pub(crate) fn prompter() -> Self {
        Self {
            role: Role::Prompter,
            ..Self::default()
        }
    }
    /// State for the connection of the lock screen the compositor starts.
    pub(crate) fn locker() -> Self {
        Self {
            role: Role::Locker,
            ..Self::default()
        }
    }
    pub(crate) const fn role(&self) -> Role {
        self.role
    }
}
impl ClientData for ClientState {
    fn initialized(&self, _id: ClientId) {}
    fn disconnected(&self, _id: ClientId, _reason: DisconnectReason) {}
}
pub(crate) fn client_data() -> Arc<ClientState> {
    Arc::new(ClientState::default())
}
smithay::delegate_compositor!(State);
smithay::delegate_viewporter!(State);
smithay::delegate_shm!(State);
smithay::delegate_seat!(State);
smithay::delegate_cursor_shape!(State);
smithay::delegate_xdg_shell!(State);
smithay::delegate_xdg_decoration!(State);
smithay::delegate_xdg_toplevel_icon!(State);
smithay::delegate_output!(State);
smithay::delegate_dmabuf!(State);
smithay::delegate_drm_syncobj!(State);
smithay::delegate_relative_pointer!(State);
smithay::delegate_pointer_constraints!(State);
smithay::delegate_xdg_activation!(State);
smithay::delegate_foreign_toplevel_list!(State);
smithay::delegate_presentation!(State);
smithay::delegate_tablet_manager!(State);

/// Smallest window, title bar included, for a client that sets no minimum of its own: room for
/// the icon and the three title bar buttons, and a strip of content.
pub(crate) const DEFAULT_MIN_SIZE: (u32, u32) = (180, 74);

/// The policy constraints for a client's content minimum `min` and maximum `max`, where 0 means
/// unset, under a title bar `title` pixels high. An unset minimum falls back to
/// [`DEFAULT_MIN_SIZE`], lowered to the client's maximum when that is smaller.
pub(crate) fn window_constraints(
    min: (u32, u32),
    max: (u32, u32),
    title: u32,
) -> Result<SizeConstraints, floaters_core::PolicyError> {
    let max_width = Some(max.0).filter(|size| *size > 0);
    let max_height = Some(max.1)
        .filter(|size| *size > 0)
        .map(|size| size.saturating_add(title));
    let minimum = |client: u32, fallback: u32, max: Option<u32>| {
        if client > 0 {
            client
        } else {
            max.map_or(fallback, |max| fallback.min(max))
        }
    };
    let min_height = if min.1 > 0 {
        min.1.saturating_add(title)
    } else {
        0
    };
    SizeConstraints::new(
        minimum(min.0, DEFAULT_MIN_SIZE.0, max_width),
        minimum(min_height, DEFAULT_MIN_SIZE.1, max_height),
        max_width,
        max_height,
    )
}

#[cfg(test)]
mod policy_scene_tests {
    use super::*;
    #[test]
    fn windows_without_a_client_minimum_get_the_default_one() {
        let unset = window_constraints((0, 0), (0, 0), 34).unwrap();
        assert_eq!(unset, SizeConstraints::new(180, 74, None, None).unwrap());
        let client = window_constraints((300, 0), (0, 0), 34).unwrap();
        assert_eq!(client, SizeConstraints::new(300, 74, None, None).unwrap());
        let fixed = window_constraints((0, 20), (100, 20), 34).unwrap();
        assert_eq!(
            fixed,
            SizeConstraints::new(100, 54, Some(100), Some(54)).unwrap()
        );
    }
    #[test]
    fn policy_mutations_only_change_the_outputs_that_display_the_windows() {
        let mut policy = WindowManager::new(512);
        let left = floaters_core::OutputId(1);
        let right = floaters_core::OutputId(2);
        let area_left = Rect::new(0, 0, 800, 600).unwrap();
        let area_right = Rect::new(800, 0, 800, 600).unwrap();
        policy.add_output(left, area_left).unwrap();
        policy.add_output(right, area_right).unwrap();
        let a = policy
            .create_window(left, policy.workspace(), Rect::new(0, 0, 400, 300).unwrap())
            .unwrap();
        let b = policy
            .create_window(
                left,
                policy.workspace(),
                Rect::new(10, 10, 400, 300).unwrap(),
            )
            .unwrap();
        policy.focus(a).unwrap();
        let before_left = PolicyScene::new(&policy, left, area_left);
        let before_right = PolicyScene::new(&policy, right, area_right);
        policy.focus(b).unwrap();
        assert!(before_left != PolicyScene::new(&policy, left, area_left));
        assert!(before_right == PolicyScene::new(&policy, right, area_right));
        policy.remove_window(b).unwrap();
        let remaining = PolicyScene::new(&policy, left, area_left);
        assert!(before_left != remaining);
        assert_eq!(remaining.windows.len(), 1);
        assert_eq!(remaining.windows[0].0, a);
        assert!(before_right == PolicyScene::new(&policy, right, area_right));
    }
}

#[cfg(test)]
mod tests;
