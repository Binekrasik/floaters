//! Wayland transactions and desktop state share the calloop owner thread.
//! Mapped windows enter policy only after a committed buffer; KMS retains submitted buffer guards.
mod clients;
mod configure;
mod cursor;
mod focus;
mod leftovers;
mod popups;
mod redraw;
mod seat_handlers;
mod shell_handlers;
mod surface_handlers;
#[cfg(test)]
mod tests;
mod timing;
mod windows;
mod workspaces;

use crate::{
    backend::drm::NativeBackend, input::Interaction, scene::Decoration, window::WindowSurface,
};
pub(crate) use clients::{ClientState, Role, client_data};
pub(crate) use cursor::DndCursor;
use floaters_core::{Rect, WindowId, WindowManager};
use smithay::{
    desktop::PopupManager,
    input::{
        Seat, SeatState,
        pointer::{CursorIcon, CursorImageStatus},
    },
    reexports::{
        calloop::{LoopHandle, RegistrationToken},
        wayland_server::{DisplayHandle, backend::ClientId, protocol::wl_surface::WlSurface},
    },
    utils::{Clock, Logical, Monotonic, Point, Serial, Size},
    wayland::{
        compositor::CompositorState,
        cursor_shape::CursorShapeManagerState,
        dmabuf::DmabufState,
        drm_syncobj::DrmSyncobjState,
        foreign_toplevel_list::{ForeignToplevelHandle, ForeignToplevelListState},
        output::OutputHandler,
        pointer_constraints::PointerConstraintsState,
        relative_pointer::RelativePointerManagerState,
        selection::data_device::DataDeviceState,
        shell::xdg::{ToplevelSurface, XdgShellState, decoration::XdgDecorationState},
        shm::ShmState,
        tablet_manager::TabletManagerState,
        viewporter::ViewporterState,
        xdg_activation::XdgActivationState,
    },
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
pub(crate) use timing::DeferredAcquire;
pub(crate) use windows::window_constraints;

/// The most windows open at once. Any above it are asked to close instead of being shown.
pub(crate) const MAX_OPEN_WINDOWS: usize = 1024;

/// Bytes of events kept for a client that doesn't read them, past what its socket holds. The client
/// loses its connection beyond that, and all its windows with it. libwayland's own limit of 4 KiB
/// is less than what a program opening hundreds of windows gets while it is busy, or a frozen one
/// while the pointer moves over it.
const MAX_UNREAD_EVENTS: usize = 1 << 20;

pub(crate) struct ManagedWindow {
    pub(crate) id: WindowId,
    pub(crate) external_id: u64,
    pub(crate) surface: WindowSurface,
    /// The client's last committed size plus the title bar drawn above it.
    pub(crate) last_frame_size: Option<Size<i32, Logical>>,
    pub(crate) decoration: Decoration,
    pub(crate) snapshot: crate::animation::Snapshot,
    /// Whether the window learned that an opaque fullscreen window covers it, and committed
    /// nothing since, so that frames of the one above can skip it.
    pub(crate) settled_behind: bool,
    pub(crate) probe: crate::window::responsiveness::Probe,
    pub(crate) foreign_toplevel: Option<ForeignToplevelHandle>,
}
impl ManagedWindow {
    pub(crate) fn is_x11(&self) -> bool {
        matches!(self.surface, WindowSurface::X11 { .. })
    }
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
                            window.placement(),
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
    /// Whether an output, window, layer or pointer image changed since every surface tree was
    /// last compared with [`Self::surface_outputs`].
    pub(crate) surface_outputs_dirty: bool,
    /// Cursor state for an active client drag-and-drop grab.
    pub(crate) dnd_cursor: DndCursor,
    /// The surface under the item being dragged, as of the last motion.
    pub(crate) drag_target: Option<WlSurface>,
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
    pub(crate) recovery_prompt: Option<crate::overlays::prompt::Prompt>,
    /// The highest open-file pressure reported since the use was last low.
    pub(crate) file_limit_reported: crate::runtime::fd_limit::Pressure,
    pub(crate) exit_presses: crate::runtime::lifecycle::ExitPresses,
    /// The rectangle screenshot being selected.
    pub(crate) screenshot: Option<crate::overlays::screenshot::Screenshot>,
    surface_count: usize,
    /// Whether windows were removed since [`State::configure_windows`] last ran.
    pub(crate) layout_outdated: bool,
    leftovers: leftovers::Leftovers,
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
    /// Input events were read but not dispatched yet, so their file descriptor won't wake the
    /// event loop for them.
    pub(crate) input_pending: bool,
    /// The input events being dispatched, `None` outside of a batch.
    pub(crate) input_batch: Option<crate::input::batch::InputBatch>,
    pub(crate) clients_readable: bool,
    pub(crate) drag_motion_only: bool,
    pub(crate) non_drag_event: bool,
    pub(crate) nested: Option<crate::backend::nested::NestedBackend>,
    pub(crate) headless: Option<crate::backend::headless::HeadlessBackend>,
    pub(crate) running: bool,
    pub(crate) show_desktop: crate::window::show_desktop::ShowDesktop,
    pub(crate) switcher: crate::overlays::switcher::WindowSwitcher,
    pub(crate) overview: crate::overlays::overview::Overview,
    /// Three fingers moving the workspaces or the overview.
    pub(crate) swipe: Option<crate::input::swipe::Swipe>,
    /// Removes the current workspace a moment after its last window closed.
    vacated_workspace: Option<RegistrationToken>,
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
    /// The lock screen started for Super+L, logind and sleep, absent in unit tests.
    pub(crate) locker: Option<crate::session::locker::Locker>,
    /// The logind listener, absent in unit tests, nested and most headless sessions.
    pub(crate) logind: Option<crate::session::logind::Logind>,
    /// Passes media keys to players, absent in unit tests and nested sessions.
    pub(crate) media: Option<crate::session::media::Media>,
    /// The floaters-warden child, absent in unit tests and headless sessions.
    pub(crate) warden: Option<crate::session::warden::Warden>,
    /// The last reason the configured output layout couldn't be shown, logged once.
    pub(crate) output_diagnostic: Option<String>,
    /// The laptop lid and what it turned off.
    pub(crate) lid: crate::outputs::lid::Lid,
    /// The last output plan that applied without error but didn't take effect, and the plan the
    /// outputs showed instead.
    pub(crate) unreached_plan: Option<(crate::outputs::Plan, crate::outputs::Plan)>,
    /// The display confirmation card, shown while a display trial runs.
    pub(crate) confirm: Option<crate::overlays::confirm::Card>,
    /// The look of the shell, which the compositor's own dialogs share.
    pub(crate) look: crate::overlays::appearance::ShellLook,
    /// Set while the session waits for its apps to close.
    pub(crate) logout: Option<crate::session::logout::Logout>,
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
        display
            .backend_handle()
            .set_default_max_buffer_size(MAX_UNREAD_EVENTS);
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
        crate::window::title_bar::start_icon_loader(&handle, Self::window_icons_loaded);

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
            surface_outputs_dirty: true,
            dnd_cursor: DndCursor::Inactive,
            drag_target: None,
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
            policy: WindowManager::new(MAX_OPEN_WINDOWS),
            windows: std::collections::HashMap::new(),
            output_scenes: Vec::new(),
            animations: crate::animation::Animations::default(),
            animation_timer: None,
            recovery_prompt: None,
            file_limit_reported: crate::runtime::fd_limit::Pressure::Low,
            exit_presses: crate::runtime::lifecycle::ExitPresses::default(),
            screenshot: None,
            surface_count: 0,
            layout_outdated: false,
            leftovers: leftovers::Leftovers::default(),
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
            input_batch: None,
            clients_readable: true,
            drag_motion_only: false,
            non_drag_event: false,
            nested: None,
            headless: None,
            running: true,
            show_desktop: crate::window::show_desktop::ShowDesktop::default(),
            switcher: crate::overlays::switcher::WindowSwitcher::default(),
            overview: crate::overlays::overview::Overview::default(),
            swipe: None,
            vacated_workspace: None,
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
            media: None,
            warden: None,
            output_diagnostic: None,
            lid: crate::outputs::lid::Lid::default(),
            unreached_plan: None,
            confirm: None,
            look: crate::overlays::appearance::ShellLook::default(),
            logout: None,
        };
        if !safe_mode {
            state.follow_shell_look();
        }
        state.arm_cursor_animation();
        state.start_responsiveness_checks()?;
        Ok(state)
    }
    pub(crate) fn mark_ipc_dirty(&mut self) {
        crate::ipc::mark_dirty(self);
    }
}
impl OutputHandler for State {}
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

#[cfg(test)]
mod policy_scene_tests {
    use super::*;
    use floaters_core::SizeConstraints;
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
