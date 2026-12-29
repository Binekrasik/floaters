//! Single-threaded native event loop. Idle outputs sleep until input, clients or DRM wake it.
pub(crate) mod activation;
pub(crate) mod cpu_priority;
pub(crate) mod fd_limit;
pub(crate) mod lifecycle;
mod realtime;

use std::{
    fs::File,
    os::fd::{AsFd, OwnedFd},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use smithay::{
    backend::{
        drm::{DrmDeviceFd, DrmNode, NodeType},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::ImportDma,
        session::{
            Event, Session,
            libseat::{LibSeatSession, LibSeatSessionNotifier},
        },
        udev::UdevBackend,
    },
    reexports::{
        calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction, generic::Generic},
        drm::control::Device,
        input::Libinput,
        wayland_server::Display,
    },
    utils::DeviceFd,
    wayland::{
        drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd},
        socket::ListeningSocketSource,
    },
};

use crate::{
    backend::drm::{NativeBackend, select_device},
    cli::Options,
    input::batch::Reach,
    state::{State, client_data},
};

/// Longest time spent on client requests before the event loop looks at input again. A request
/// that takes longer still finishes. Tests count on one turn handling all they sent, even when
/// the machine is busy.
const DISPATCH_BUDGET: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_micros(300)
};

/// How early before a presentation deadline the event loop wakes once so the CPU can finish
/// exiting deep idle states (C3/PC6, whose exit latency can exceed 1 ms even under real-time
/// scheduling).
pub(crate) const DEADLINE_PREWAKE: Duration = Duration::from_micros(2500);
/// Longest sleep while approaching an imminent presentation deadline, staying below deep
/// C-state latencies so the final wakeup lands within ~100 µs without busy-waiting.
const DEADLINE_APPROACH_STEP: Duration = Duration::from_micros(200);

/// How long the event loop should sleep toward a presentation deadline `remaining` away.
///
/// Sleeps longer than [`DEADLINE_PREWAKE`] wake once early to pull the CPU out of deep package
/// idle states on an idle desktop, and the final approach uses short sleeps of at most
/// [`DEADLINE_APPROACH_STEP`] so the cpuidle governor stays in shallow states.
pub(crate) fn sleep_until_deadline(remaining: Duration) -> Duration {
    if remaining > DEADLINE_PREWAKE {
        remaining.saturating_sub(DEADLINE_PREWAKE)
    } else {
        remaining.min(DEADLINE_APPROACH_STEP)
    }
}

pub(crate) fn watch_sync(
    handle: &LoopHandle<'static, State>,
    sync: &smithay::backend::renderer::sync::SyncPoint,
) -> Result<()> {
    if sync.is_reached() {
        return Ok(());
    }
    let fd = sync
        .export()
        .context("Vulkan completion needs an exportable sync-file")?;
    handle
        .insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            |_, _, state| {
                state.non_drag_event = true;
                if let Some(backend) = &mut state.backend {
                    for output in &mut backend.outputs {
                        output.schedule.capacity_available();
                    }
                }
                if let Some(headless) = &mut state.headless {
                    for output in &mut headless.outputs {
                        output.schedule.capacity_available();
                    }
                }
                state.capture.capacity_available();
                Ok(PostAction::Remove)
            },
        )
        .map_err(|error| error.error)
        .context("register Vulkan completion wakeup")?;
    Ok(())
}

pub(crate) fn run(options: &Options) -> Result<()> {
    match options.backend {
        crate::cli::BackendKind::Wayland => return crate::backend::nested::run(options),
        crate::cli::BackendKind::Headless => return crate::backend::headless::run(options),
        crate::cli::BackendKind::Drm => {}
    }
    if options.check {
        return probe(options);
    }
    // Declared first so it drops last, after the DRM device closes.
    let _console = crate::backend::kmscon::ConsoleHandoff::release();
    let mut event_loop = EventLoop::<State>::try_new().context("create event loop")?;
    let handle = event_loop.handle();
    crate::runtime::lifecycle::stop_on_termination(&handle)?;
    let mut display = Display::<State>::new().context("create Wayland display")?;
    let (session, notifier) = LibSeatSession::new().context("open local seat")?;
    if !session.is_active() {
        bail!("seat is inactive; start Floaters on the active virtual terminal");
    }
    let seat_name = session.seat();
    let mut state = State::new_with_safe_mode(
        display.handle(),
        &seat_name,
        handle.clone(),
        options.safe_mode,
    )?;
    state.native_session = Some(session.clone());
    smithay::wayland::presentation::PresentationState::new::<State>(
        &display.handle(),
        u32::try_from(state.clock.id() as i32).expect("monotonic clock ID is positive"),
    );
    crate::protocols::commit_timing::init(&display.handle());
    let backend = NativeBackend::new(
        session.clone(),
        options.device.as_deref(),
        options.mode_selection,
        options.composition,
        &handle,
        &display.handle(),
    )?;
    state.dmabuf_global(&backend.renderer)?;
    if supports_syncobj_eventfd(backend.device.device_fd()) {
        state.syncobj = Some(DrmSyncobjState::new::<State>(
            &display.handle(),
            backend.device.device_fd().clone(),
        ));
    }
    state.backend = Some(backend);
    state.pointer_settings = options.pointer;
    state.latency.enabled = options.latency_trace;
    state.latency.frames = options.frame_trace;
    if let Some(backend) = &mut state.backend {
        for output in &mut backend.outputs {
            output.latency.enabled = options.latency_trace;
            output.latency.frames = options.frame_trace;
        }
    }
    crate::overlays::performance::enable(&mut state, &handle, options.perf_overlay)?;
    state.sync_outputs()?;
    state.start_configuration(options)?;

    register_native_sources(&handle, session, notifier, &seat_name, &mut state)?;

    // The initial KMS modeset can block longer than the shell's IPC timeout.
    state
        .render()
        .context("present initial DRM frame before starting clients")?;

    let listener = options
        .socket
        .as_deref()
        .map_or_else(
            ListeningSocketSource::new_auto,
            ListeningSocketSource::with_name,
        )
        .context("bind Wayland socket")?;
    let _ipc = crate::ipc::listen(&handle, listener.socket_name())?;
    start_session(&mut state, options, listener.socket_name())?;
    tracing::info!(socket = ?listener.socket_name(), "Wayland server listening; Ctrl+Alt+Delete exits");
    handle
        .insert_source(listener, |stream, (), state| {
            if let Err(error) = state.display.insert_client(stream, client_data()) {
                tracing::warn!(?error, "accept Wayland client");
            } else {
                state.clients_readable = true;
            }
        })
        .map_err(|error| error.error)
        .context("register Wayland listener")?;
    let poll_fd = display
        .backend()
        .poll_fd()
        .try_clone_to_owned()
        .context("duplicate Wayland poll fd")?;
    handle
        .insert_source(
            Generic::new(poll_fd, Interest::READ, Mode::Level),
            |_, _, state| {
                state.clients_readable = true;
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| error.error)
        .context("register Wayland dispatch readiness")?;
    let cpu_priority = cpu_priority::schedule_event_loop(&handle, options.realtime);
    run_native_loop(&mut event_loop, &mut display, &mut state, &cpu_priority)
}

/// Starts Xwayland, the shell and the warden, and tells D-Bus activation where the session is.
fn start_session(state: &mut State, options: &Options, socket: &std::ffi::OsStr) -> Result<()> {
    let x11_display = state.start_xwayland(options.xwayland)?;
    crate::runtime::activation::publish(socket, x11_display.as_deref());
    state.companion = Some(crate::session::companion::Companion::start(
        options.shell,
        socket,
        x11_display.as_deref(),
        &state.cursor_theme.settings,
    )?);
    state.locker = Some(crate::session::locker::Locker::new(
        socket,
        &state.cursor_theme.settings,
    ));
    state.logind = Some(crate::session::logind::start(&state.handle)?);
    state.media = Some(crate::session::media::Media::start()?);
    state.start_warden(crate::session::warden::Warden::new(
        "all",
        options.test_prompt,
    )?)
}

fn run_native_loop(
    event_loop: &mut EventLoop<'_, State>,
    display: &mut Display<State>,
    state: &mut State,
    cpu_priority: &cpu_priority::EventLoopSchedule<State>,
) -> Result<()> {
    let mut timeout = Some(Duration::ZERO);
    let mut clients_pending = false;
    let mut input_paused = false;
    while state.running {
        if let Some(backend) = &mut state.backend {
            let realtime = cpu_priority.is_realtime();
            for output in &mut backend.outputs {
                output.schedule.set_realtime(realtime);
            }
        }
        state.drag_motion_only = false;
        state.non_drag_event = false;
        event_loop
            .dispatch(timeout, state)
            .context("dispatch native events")?;
        if input_paused {
            if let Some(token) = &state.native_input_token {
                let _ = state.handle.enable(token);
            }
            input_paused = false;
            if state.running {
                state.poll_input()?;
            }
        }
        if !state.running {
            break;
        }
        if state.drag_motion_only
            && !state.non_drag_event
            && !state.clients_readable
            && !clients_pending
            && !state.input_pending
            && !state.capture.has_sessions()
            && !state.switcher.is_open()
            // Asked again after every motion, which may have damaged an output that had no
            // deadline before.
            && let Some(wait) = state.time_to_next_deadline()
            && !wait.is_zero()
        {
            timeout = Some(sleep_until_deadline(wait));
            continue;
        }
        // Input went out as it was dispatched; this covers whoever else heard of the events.
        if state.non_drag_event {
            display.flush_clients().context("flush events")?;
        }
        // Client requests can take longer than the commits' lead.
        let committed = state.commit_due()?;
        let dispatched_clients = if state.clients_readable || clients_pending {
            state.clients_readable = false;
            clients_pending = dispatch_clients(display, state)?;
            true
        } else {
            false
        };
        state.poll_input_if_ready()?;
        if !state.running {
            break;
        }
        state.poll_configuration_if_due();
        state.cleanup_popups();
        // Page flips arrive in the dispatch above, so this is the turn that sees the last one.
        state.confirm_lock();
        if dispatched_clients {
            display
                .flush_clients()
                .context("flush client events before rendering")?;
        }
        let rendered = state.render()?;
        state.poll_input_if_ready()?;
        if !state.running {
            break;
        }
        // Also without sessions: a copy whose client is gone still has to be reaped.
        let captured = state.service_captures();
        if state.switcher.is_open() {
            state.follow_switcher_chrome();
        }
        if rendered || captured || committed || !dispatched_clients || state.non_drag_event {
            display.flush_clients().context("flush frame events")?;
        }
        let now = std::time::Duration::from_micros(state.clock.now().as_micros());
        let deadline = state.next_deadline(now);
        timeout = if clients_pending || state.input_pending || state.capture.has_ready_work(now) {
            Some(Duration::ZERO)
        } else if state.is_window_operation_active()
            && let Some(token) = &state.native_input_token
            && let Some(deadline) = deadline
            && deadline > now.saturating_add(DEADLINE_PREWAKE)
        {
            if state.handle.disable(token).is_ok() {
                input_paused = true;
                let wake_at = deadline
                    .saturating_sub(DEADLINE_PREWAKE)
                    .min(now.saturating_add(Duration::from_millis(2)));
                Some(wake_at.saturating_sub(now))
            } else {
                Some(sleep_until_deadline(deadline.saturating_sub(now)))
            }
        } else {
            deadline.map(|deadline| sleep_until_deadline(deadline.saturating_sub(now)))
        };
    }
    Ok(())
}

/// Handles requests that clients sent, up to [`DISPATCH_BUDGET`]. Returns whether some are left.
pub(crate) fn dispatch_clients(display: &mut Display<State>, state: &mut State) -> Result<bool> {
    let measure = state.latency.enabled;
    let started = measure.then(Instant::now);
    let (dispatched, more) = display
        .backend()
        .dispatch_all_clients_bounded(state, 256, DISPATCH_BUDGET)
        .context("dispatch bounded Wayland requests")?;
    state.settle_layout();
    if dispatched > 0 {
        state.sync_pointer_constraint();
    }
    if let Some(started) = started {
        state.latency.record(
            crate::frame::latency::Metric::ClientDispatch,
            started.elapsed(),
        );
        let now = Duration::from_micros(state.clock.now().as_micros());
        state.latency.report(now, "event_loop");
    }
    Ok(more)
}

impl State {
    /// When the event loop next has to present, capture or release something.
    pub(crate) fn next_deadline(&self, now: Duration) -> Option<Duration> {
        let native = self
            .backend
            .iter()
            .filter(|backend| backend.active)
            .flat_map(|backend| &backend.outputs)
            .flat_map(|output| {
                output
                    .prepared_commit_at(now)
                    .into_iter()
                    .chain(output.schedule.deadline(now))
            });
        let headless = self
            .headless
            .iter()
            .flat_map(|backend| &backend.outputs)
            .filter_map(|output| output.next_wakeup(now));
        native
            .chain(headless)
            .chain(self.capture.next_deadline(now))
            .chain(self.next_timing_deadline(now))
            .min()
    }
    /// The time left until [`Self::next_deadline`], zero once it passed.
    pub(crate) fn time_to_next_deadline(&self) -> Option<Duration> {
        let now = Duration::from_micros(self.clock.now().as_micros());
        self.next_deadline(now)
            .map(|deadline| deadline.saturating_sub(now))
    }
    /// Dispatches input that arrived since the event loop last waited, and sends it to its
    /// clients. Cheap when none did, so it runs between the longer steps of a turn. A window
    /// drag gets its motion once per frame instead, as no client waits for it.
    ///
    /// Any state can have changed afterwards: input closes windows, locks the session and exits.
    pub(crate) fn poll_input_if_ready(&mut self) -> Result<()> {
        if self.is_window_operation_active() && !self.input_pending {
            return Ok(());
        }
        if self.headless.is_some() {
            self.poll_headless_input();
            return Ok(());
        }
        let ready = self.input_pending
            || self.native_input.as_ref().is_some_and(|input| {
                use rustix::event::{PollFd, PollFlags, Timespec, poll};
                let mut fds = [PollFd::new(input, PollFlags::IN)];
                poll(&mut fds, Some(&Timespec::default())).is_ok_and(|ready| ready > 0)
            });
        if ready { self.poll_input() } else { Ok(()) }
    }
    /// Dispatches a batch of libinput events and sends them to their clients.
    pub(crate) fn poll_input(&mut self) -> Result<()> {
        use smithay::backend::input::{Event as _, InputEvent, PointerMotionEvent as _};
        let Some(mut input) = self.native_input.take() else {
            return Ok(());
        };
        let mut pending_drag_motion: Option<(
            smithay::utils::Point<f64, smithay::utils::Logical>,
            u64,
            u32,
        )> = None;
        let mut saw_drag_motion = false;
        let mut saw_non_drag = false;
        let batch_started = self.latency.enabled.then(Instant::now);
        self.begin_input_batch();
        let result = input.dispatch_new_events(|event, ()| {
            if self.is_window_operation_active()
                && let InputEvent::PointerMotion { event } = &event
            {
                saw_drag_motion = true;
                let delta = event.delta();
                let sample_us = event.time();
                let event_msec = event.time_msec();
                if let Some((accum, last_us, last_ms)) = &mut pending_drag_motion {
                    accum.x += delta.x;
                    accum.y += delta.y;
                    *last_us = sample_us;
                    *last_ms = event_msec;
                } else {
                    pending_drag_motion = Some((delta, sample_us, event_msec));
                }
                return;
            }
            saw_non_drag = true;
            if let Some((delta, time_us, time_ms)) = pending_drag_motion.take() {
                self.reveal_pointer();
                self.pointer_sample = Some(Duration::from_micros(time_us));
                self.motion(self.pointer_location + delta, time_ms);
            }
            let reach = match &event {
                InputEvent::Keyboard { .. }
                | InputEvent::PointerMotion { .. }
                | InputEvent::PointerMotionAbsolute { .. }
                | InputEvent::PointerButton { .. }
                | InputEvent::PointerAxis { .. } => Reach::Focus,
                _ => Reach::Anyone,
            };
            self.process_input(event);
            self.note_input_recipients(reach);
        });
        if let Some((delta, time_us, time_ms)) = pending_drag_motion.take() {
            self.reveal_pointer();
            self.pointer_sample = Some(Duration::from_micros(time_us));
            self.motion(self.pointer_location + delta, time_ms);
        }
        self.native_input = Some(input);
        self.finish_input_batch(batch_started, saw_non_drag);
        let count = result.context("dispatch ready libinput events")?;
        self.input_pending = count >= 256;
        if saw_non_drag {
            self.non_drag_event = true;
            self.drag_motion_only = false;
        } else if saw_drag_motion && !self.non_drag_event {
            self.drag_motion_only = true;
        }
        Ok(())
    }
}

fn register_native_sources(
    handle: &LoopHandle<'static, State>,
    session: LibSeatSession,
    notifier: LibSeatSessionNotifier,
    seat_name: &str,
    state: &mut State,
) -> Result<()> {
    let mut input =
        Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.into());
    input
        .udev_assign_seat(seat_name)
        .map_err(|()| anyhow::anyhow!("assign libinput seat {seat_name}"))?;
    let mut session_input = input.clone();
    let backend = LibinputInputBackend::new(input);
    let fd = backend
        .as_fd()
        .try_clone_to_owned()
        .context("duplicate input poll fd")?;
    state.native_input = Some(backend);
    let token = handle
        .insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            |_, _, state| {
                if let Err(error) = state.poll_input() {
                    tracing::error!(?error, "dispatch input");
                    state.running = false;
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| error.error)
        .context("register libinput readiness")?;
    state.native_input_token = Some(token);
    handle
        .insert_source(notifier, move |event, (), state| {
            let Some(backend) = &mut state.backend else {
                return;
            };
            match event {
                Event::PauseSession => {
                    tracing::info!("pausing native session");
                    session_input.suspend();
                    // Removal events are ignored while paused; resuming adds every device again.
                    state.led_keyboards.clear();
                    for output in &mut backend.outputs {
                        output.cancel_prepared();
                    }
                    backend.active = false;
                    state.config_topology_dirty = true;
                    state.config_poll_due = true;
                    backend.device.pause();
                    state.cancel_pointer_input();
                    state.touch_cancel();
                    state.cancel_stylus_input();
                    state.release_keyboard_input();
                }
                Event::ActivateSession => {
                    tracing::info!("resuming native session");
                    if let Err(error) = session_input.resume() {
                        tracing::error!(?error, "resume libinput");
                        state.running = false;
                        return;
                    }
                    // Another compositor may have changed connector bindings and plane assignments.
                    if let Err(error) = backend.device.activate(true) {
                        tracing::error!(?error, "resume DRM");
                        state.running = false;
                        return;
                    }
                    backend.active = true;
                    state.config_topology_dirty = true;
                    state.config_poll_due = true;
                    for output in &mut backend.outputs {
                        if let Err(error) = output.scanout.reset_state() {
                            tracing::error!(?error, "reset output");
                            state.running = false;
                        }
                        // Another compositor may have changed the gamma table.
                        if output.color_profile.is_some()
                            && let Err(error) = output.load_gamma(&backend.device)
                        {
                            tracing::warn!(%error, output = %output.output.name(), "reload colour profile");
                        }
                        output.schedule.resume();
                    }
                    if let Err(error) = state.refresh_outputs() {
                        tracing::error!(?error, "refresh outputs after session activation");
                        state.running = false;
                    }
                }
            }
            state.sync_pointer_constraint();
        })
        .map_err(|error| error.error)
        .context("register seat events")?;
    handle
        .insert_source(
            UdevBackend::new(seat_name).context("monitor DRM hotplug")?,
            |_, (), state| {
                if let Err(error) = state.refresh_outputs() {
                    tracing::error!(?error, "refresh outputs");
                    state.running = false;
                }
            },
        )
        .map_err(|error| error.error)
        .context("register DRM hotplug")?;

    Ok(())
}

fn probe(options: &Options) -> Result<()> {
    let path = select_device(options.device.as_deref(), "seat0")?;
    let node = DrmNode::from_path(&path).context("identify DRM node")?;
    let render = node
        .node_with_type(NodeType::Render)
        .context("GPU has no render node")??;
    let render_path = render.dev_path().context("render node has no path")?;
    let renderer = floaters_vulkan::VulkanRenderer::new_with_options(
        &render_path,
        floaters_vulkan::GpuPriority::High,
        options.composition,
    )
    .context("probe Vulkan")?;
    let fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(
        File::open(&path).context("open DRM device for probe")?,
    )));
    let resources = fd.resource_handles().context("query DRM resources")?;
    for connector in resources.connectors() {
        let connector = fd
            .get_connector(*connector, true)
            .context("query DRM connector")?;
        let info = crate::outputs::edid::ConnectorInfo::read(&fd, connector.handle());
        let edid = info.edid.clone().unwrap_or_default();
        tracing::info!(
            connector = %crate::backend::drm::connector_name(&connector),
            state = ?connector.state(),
            modes = connector.modes().len(),
            make = edid.make.as_deref().unwrap_or(""),
            model = edid.model.as_deref().unwrap_or(""),
            serial = edid.serial.as_deref().unwrap_or(""),
            physical_mm = ?edid.physical_mm,
            refresh_range_hz = ?edid.refresh_range,
            hdr = edid.hdr,
            vrr_capable = info.vrr_capable,
            hdr_metadata = info.hdr_metadata,
            "DRM connector"
        );
    }
    tracing::info!(
        device = renderer.device_name(),
        composition = ?renderer.composition(),
        formats = renderer.dmabuf_formats().iter().count(),
        "Vulkan probe complete"
    );
    Ok(())
}

impl State {
    pub(crate) fn refresh_outputs(&mut self) -> Result<()> {
        // Reconcile hotplug on activation, when DRM access is available again.
        if !self.backend.as_ref().is_some_and(|backend| backend.active) {
            return Ok(());
        }
        let previous = self
            .backend
            .as_ref()
            .map(|backend| {
                backend
                    .outputs
                    .iter()
                    .map(|output| output.id)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if let Some(backend) = &mut self.backend {
            backend.refresh_outputs(&self.display)?;
        }
        for id in previous {
            if self
                .backend
                .as_ref()
                .is_some_and(|backend| !backend.outputs.iter().any(|output| output.id == id))
            {
                self.capture.output_removed(id);
                self.policy.remove_output(id)?;
            }
        }
        self.sync_outputs()
    }

    fn sync_outputs(&mut self) -> Result<()> {
        let Some(backend) = &self.backend else {
            return Ok(());
        };
        let areas: Vec<_> = backend.areas().collect();
        for (id, area) in areas {
            self.policy.add_output(id, area)?;
        }
        self.update_xdg_outputs();
        self.remap_pending_windows();
        self.refresh_layers()?;
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                output.latency.enabled = self.latency.enabled;
                output.latency.frames = self.latency.frames;
            }
        }
        self.configure_windows();
        self.config_topology_dirty = true;
        self.config_poll_due = true;
        self.mark_ipc_dirty();
        Ok(())
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use std::{
        cell::Cell,
        io::{Read, Write},
        os::unix::net::UnixStream,
        rc::Rc,
        sync::Arc,
    };

    #[test]
    fn emergency_exit_does_not_dispatch_again() -> Result<()> {
        use smithay::{
            backend::input::KeyState,
            reexports::calloop::timer::{TimeoutAction, Timer},
        };

        let mut event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let dispatched_after_exit = Rc::new(Cell::new(false));
        let observed = Rc::clone(&dispatched_after_exit);
        event_loop.handle().insert_idle(move |state| {
            for code in [29u32, 56, 111] {
                state.keyboard_input((code + 8).into(), KeyState::Pressed, 0);
            }
            assert!(!state.running, "Ctrl+Alt+Delete must request exit");
            state
                .handle
                .insert_source(Timer::immediate(), move |_, (), _| {
                    observed.set(true);
                    TimeoutAction::Drop
                })
                .expect("register shutdown watchdog");
        });

        let cpu_priority = cpu_priority::schedule_event_loop(&event_loop.handle(), false);
        run_native_loop(&mut event_loop, &mut display, &mut state, &cpu_priority)?;
        assert!(
            !dispatched_after_exit.get(),
            "shutdown must return before waiting for another native event"
        );
        Ok(())
    }

    #[test]
    fn bounded_dispatch_drains_buffered_requests_without_losing_or_reordering_them() -> Result<()> {
        let mut display = Display::<()>::new()?;
        let (server, mut client) = UnixStream::pair()?;
        display.handle().insert_client(server, Arc::new(()))?;
        let mut requests = Vec::new();
        for id in 2u32..602 {
            for word in [1u32, 12 << 16, id] {
                requests.extend_from_slice(&word.to_ne_bytes());
            }
        }
        client.write_all(&requests)?;
        let mut dispatched = 0;
        let mut turns = 0;
        loop {
            let (count, more) = display.backend().dispatch_all_clients_bounded(
                &mut (),
                37,
                Duration::from_secs(1),
            )?;
            assert!(count <= 37);
            dispatched += count;
            turns += 1;
            if !more {
                break;
            }
            assert!(
                turns <= 100,
                "buffered requests must make progress without another socket write"
            );
        }
        assert_eq!(dispatched, 600);
        assert!(turns > 1);
        display.flush_clients()?;
        client.set_read_timeout(Some(Duration::from_secs(1)))?;
        let mut replies = vec![0; 600 * 24];
        client.read_exact(&mut replies)?;
        for (index, reply) in replies.as_chunks::<24>().0.iter().enumerate() {
            assert_eq!(
                u32::from_ne_bytes(reply[..4].try_into()?),
                u32::try_from(index)? + 2
            );
        }
        Ok(())
    }
    #[test]
    fn zero_dispatch_budget_retains_work() -> Result<()> {
        let mut display = Display::<()>::new()?;
        let (server, mut client) = UnixStream::pair()?;
        display.handle().insert_client(server, Arc::new(()))?;
        let bytes: Vec<_> = [1u32, 12 << 16, 2]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect();
        client.write_all(&bytes)?;
        let (count, more) =
            display
                .backend()
                .dispatch_all_clients_bounded(&mut (), 0, Duration::from_secs(1))?;
        assert_eq!(count, 0);
        assert!(more);
        assert_eq!(
            display
                .backend()
                .dispatch_all_clients_bounded(&mut (), 10, Duration::from_secs(1))?,
            (1, false)
        );
        Ok(())
    }

    #[test]
    fn sleep_until_deadline_prewakes_before_deep_idle_and_steps_into_imminent_deadlines() {
        assert_eq!(sleep_until_deadline(Duration::ZERO), Duration::ZERO);
        assert_eq!(
            sleep_until_deadline(Duration::from_micros(150)),
            Duration::from_micros(150)
        );
        assert_eq!(
            sleep_until_deadline(Duration::from_micros(1500)),
            DEADLINE_APPROACH_STEP
        );
        assert_eq!(
            sleep_until_deadline(DEADLINE_PREWAKE),
            DEADLINE_APPROACH_STEP
        );
        assert_eq!(
            sleep_until_deadline(Duration::from_millis(15)),
            Duration::from_millis(15).saturating_sub(DEADLINE_PREWAKE)
        );
    }
}
