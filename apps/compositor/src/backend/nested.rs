//! A Vulkan Wayland client backend integrated with the compositor's calloop owner.
use crate::{
    cli::Options,
    scene::Scene,
    state::{State, client_data},
};
use anyhow::{Context, Result};
use floaters_core::{OutputId, Rect};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::renderer::{Bind, damage::OutputDamageTracker, sync::SyncPoint, utils::Buffer},
    desktop::utils::{send_frames_surface_tree, surface_primary_scanout_output},
    input::pointer::{AxisFrame, RelativeMotionEvent},
    output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::{EventLoop as CompositorLoop, Interest, Mode, PostAction, generic::Generic},
        wayland_server::Display,
    },
    utils::Transform,
    wayland::socket::ListeningSocketSource,
};
use std::{
    os::fd::AsFd,
    rc::Rc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    event::{DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop},
    platform::{
        pump_events::{EventLoopExtPumpEvents, PumpStatus},
        scancode::PhysicalKeyExtScancode,
        wayland::EventLoopBuilderExtWayland,
    },
    window::{CursorGrabMode, Window, WindowId},
};

pub(crate) struct NestedBackend {
    pub(crate) renderer: VulkanRenderer,
    pub(crate) window: Rc<Window>,
    pub(crate) output: Output,
    pub(crate) id: OutputId,
    pub(crate) dirty: bool,
    pointer_grabbed: bool,
    damage: OutputDamageTracker,
    backdrops: crate::scene::blur::Backdrops,
    pending: Vec<(SyncPoint, Vec<Buffer>)>,
    callback_deadline: Duration,
    /// Rendered frames that showed the display confirmation card.
    pub(crate) card_frames: u64,
    /// The first frame rendered since the session was locked.
    pub(crate) lock_frame: Option<SyncPoint>,
}
impl NestedBackend {
    /// Whether the host got a finished frame of the locked session.
    pub(crate) fn shows_lock(&self) -> bool {
        self.lock_frame.as_ref().is_some_and(SyncPoint::is_reached)
    }
    pub(crate) fn area(&self) -> Rect {
        let mode = self
            .output
            .current_mode()
            .expect("nested output has a mode");
        Rect::new(
            0,
            0,
            u32::try_from(mode.size.w).expect("positive mode width"),
            u32::try_from(mode.size.h).expect("positive mode height"),
        )
        .expect("validated nested mode")
    }
}
#[derive(Default)]
struct Application {
    state: Option<State>,
    window: Option<Rc<Window>>,
    failure: Option<anyhow::Error>,
    started: Option<Instant>,
}
impl ApplicationHandler for Application {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        match event_loop.create_window(
            Window::default_attributes()
                .with_title("Floaters · Ctrl+Alt+Delete to exit")
                .with_inner_size(winit::dpi::LogicalSize::new(1280, 800)),
        ) {
            Ok(window) => {
                window.set_cursor_visible(false);
                self.window = Some(Rc::new(window));
            }
            Err(error) => {
                self.failure = Some(error.into());
                event_loop.exit();
            }
        }
    }
    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(state) = &mut self.state else {
            return;
        };
        let time = u32::try_from(
            self.started
                .map_or(Duration::ZERO, |start| start.elapsed())
                .as_millis()
                % (u128::from(u32::MAX) + 1),
        )
        .expect("timestamp reduced to u32");
        match event {
            WindowEvent::CloseRequested => state.running = false,
            WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                let result = state.resize_nested(size.width, size.height);
                if let Err(error) = result {
                    self.failure = Some(error);
                    state.running = false;
                }
            }
            WindowEvent::CursorMoved { position, .. }
                if !state
                    .nested
                    .as_ref()
                    .is_some_and(|nested| nested.pointer_grabbed) =>
            {
                state.reveal_pointer();
                state.motion((position.x, position.y).into(), time);
            }
            WindowEvent::Focused(focused) => state.nested_focus_changed(focused, time),
            WindowEvent::MouseInput {
                state: pressed,
                button,
                ..
            } => {
                let code = match button {
                    MouseButton::Left => 0x110,
                    MouseButton::Right => 0x111,
                    MouseButton::Middle => 0x112,
                    MouseButton::Back => 0x113,
                    MouseButton::Forward => 0x114,
                    MouseButton::Other(code) => u32::from(code),
                };
                state.reveal_pointer();
                state.button(
                    code,
                    if pressed == ElementState::Pressed {
                        smithay::backend::input::ButtonState::Pressed
                    } else {
                        smithay::backend::input::ButtonState::Released
                    },
                    time,
                );
            }
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                if let Some(code) = event
                    .physical_key
                    .to_scancode()
                    .and_then(|code| code.checked_add(8))
                {
                    state.keyboard_input(
                        code.into(),
                        if event.state == ElementState::Pressed {
                            smithay::backend::input::KeyState::Pressed
                        } else {
                            smithay::backend::input::KeyState::Released
                        },
                        time,
                    );
                }
            }
            WindowEvent::MouseWheel { delta, .. } => state.nested_wheel(delta, time),
            WindowEvent::Touch(touch) => state.nested_touch(touch, time),
            WindowEvent::RedrawRequested => {
                if let Some(nested) = &mut state.nested {
                    nested.dirty = true;
                }
            }
            _ => {}
        }
        if let Err(error) = state.display.flush_clients() {
            self.failure = Some(error.into());
            state.running = false;
        }
    }

    fn device_event(&mut self, _: &ActiveEventLoop, _: DeviceId, event: DeviceEvent) {
        let DeviceEvent::MouseMotion { delta: (dx, dy) } = event else {
            return;
        };
        let Some(state) = &mut self.state else {
            return;
        };
        let now = state.clock.now();
        let delta = (dx, dy).into();
        state.relative_motion(&RelativeMotionEvent {
            delta,
            delta_unaccel: delta,
            utime: now.as_micros(),
        });
        if state
            .nested
            .as_ref()
            .is_some_and(|nested| nested.pointer_grabbed)
        {
            state.motion(state.pointer_location + delta, now.as_millis());
        } else if let Some(pointer) = state.seat.get_pointer() {
            pointer.frame(state);
        }
        if let Err(error) = state.display.flush_clients() {
            self.failure = Some(error.into());
            state.running = false;
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "The main owner initializes and drives both the parent and child display loops"
)]
pub(crate) fn run(options: &Options) -> Result<()> {
    let mut compositor_loop =
        CompositorLoop::<State>::try_new().context("create nested compositor event loop")?;
    crate::runtime::lifecycle::stop_on_termination(&compositor_loop.handle())?;
    let mut host_loop = EventLoop::builder()
        .with_wayland()
        .build()
        .context("connect to parent Wayland compositor")?;
    let mut application = Application {
        started: Some(Instant::now()),
        ..Application::default()
    };
    host_loop.pump_app_events(Some(Duration::ZERO), &mut application);
    if let Some(error) = application.failure.take() {
        return Err(error);
    }
    let window = application
        .window
        .as_ref()
        .context("parent Wayland compositor did not create a window")?
        .clone();
    let mut display = Display::<State>::new().context("create nested Wayland display")?;
    let handle = compositor_loop.handle();
    let mut state = State::new_with_safe_mode(
        display.handle(),
        "floaters-nested",
        handle.clone(),
        options.safe_mode,
    )?;
    let renderer = VulkanRenderer::new_surface_with_priority(
        window.clone(),
        floaters_vulkan::GpuPriority::High,
    )
    .context("create Vulkan Wayland renderer")?;
    if let Some(fd) = renderer.presentation_fd()? {
        use std::io::Read;
        handle
            .insert_source(
                Generic::new(std::fs::File::from(fd), Interest::READ, Mode::Level),
                |_, file, _| {
                    let mut io = &**file;
                    let _notification = io.read(&mut [0u8; 8]);
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|error| error.error)
            .context("register presentation wakeups")?;
    }
    state.dmabuf_global(&renderer)?;
    if let Some(dev_id) = renderer.render_device()
        && let Ok(node) = smithay::backend::drm::DrmNode::from_dev_id(dev_id)
        && let Some(path) = node.dev_path()
        && let Ok(file) = std::fs::File::options().read(true).write(true).open(&path)
    {
        let drm_fd = smithay::backend::drm::DrmDeviceFd::new(smithay::utils::DeviceFd::from(
            std::os::fd::OwnedFd::from(file),
        ));
        if smithay::wayland::drm_syncobj::supports_syncobj_eventfd(&drm_fd) {
            state.syncobj = Some(
                smithay::wayland::drm_syncobj::DrmSyncobjState::new::<State>(
                    &display.handle(),
                    drm_fd,
                ),
            );
        }
    }
    let output = Output::new(
        "Wayland-1".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Floaters".into(),
            model: "Vulkan Wayland window".into(),
        },
    );
    output.create_global::<State>(&display.handle());
    let damage = OutputDamageTracker::from_output(&output);
    state.nested = Some(NestedBackend {
        renderer,
        window,
        output,
        id: OutputId(1),
        dirty: true,
        pointer_grabbed: false,
        damage,
        backdrops: crate::scene::blur::Backdrops::default(),
        pending: Vec::with_capacity(2),
        callback_deadline: Duration::ZERO,
        card_frames: 0,
        lock_frame: None,
    });
    let size = state
        .nested
        .as_ref()
        .expect("initialized nested backend")
        .window
        .inner_size();
    state.resize_nested(size.width.max(1), size.height.max(1))?;
    state.start_configuration(options)?;
    let listener = options
        .socket
        .as_deref()
        .map_or_else(
            ListeningSocketSource::new_auto,
            ListeningSocketSource::with_name,
        )
        .context("bind nested Wayland socket")?;
    let _ipc = crate::ipc::listen(&handle, listener.socket_name())?;
    let x11_display = state.start_xwayland(options.xwayland)?;
    state.companion = Some(crate::session::companion::Companion::start(
        options.shell,
        listener.socket_name(),
        x11_display.as_deref(),
        &state.cursor_theme.settings,
    )?);
    state.locker = Some(crate::session::locker::Locker::new(
        listener.socket_name(),
        &state.cursor_theme.settings,
    ));
    // The host desktop's polkit agent and keyring prompter already hold their registrations.
    state.start_warden(crate::session::warden::Warden::new(
        "access,screencast,askpass",
        options.test_prompt,
    )?)?;
    tracing::info!(socket = ?listener.socket_name(), device = state.nested.as_ref().map(|nested| nested.renderer.device_name()), "nested compositor ready; Ctrl+Alt+Delete exits");
    handle
        .insert_source(listener, |stream, (), state| {
            if let Err(error) = state.display.insert_client(stream, client_data()) {
                tracing::warn!(?error, "accept nested client");
            }
        })
        .map_err(|error| error.error)
        .context("register nested listener")?;
    for fd in [
        host_loop.as_fd().try_clone_to_owned()?,
        display.backend().poll_fd().try_clone_to_owned()?,
    ] {
        handle
            .insert_source(Generic::new(fd, Interest::READ, Mode::Level), |_, _, _| {
                Ok(PostAction::Continue)
            })
            .map_err(|error| error.error)
            .context("register nested readiness")?;
    }
    state.test_input = options.test_input;
    state.latency.enabled = options.latency_trace;
    application.state = Some(state);
    let _cpu_priority = crate::runtime::cpu_priority::schedule_event_loop(&handle, false);
    loop {
        if let PumpStatus::Exit(_) =
            host_loop.pump_app_events(Some(Duration::ZERO), &mut application)
        {
            break;
        }
        let state = application
            .state
            .as_mut()
            .expect("nested state initialized");
        if !state.running {
            break;
        }
        let clients_pending = crate::runtime::dispatch_clients(&mut display, state)?;
        host_loop.pump_app_events(Some(Duration::ZERO), &mut application);
        let state = application
            .state
            .as_mut()
            .expect("nested state initialized");
        state.cleanup_popups();
        state.poll_configuration_if_due();
        display.flush_clients().context("flush nested input")?;
        state.render_nested()?;
        let now = Duration::from(state.clock.now());
        state.service_commit_timing_and_fifo(now);
        state.service_captures();
        state.follow_switcher_chrome();
        state.confirm_lock();
        display
            .flush_clients()
            .context("flush nested frame events")?;
        let now = Duration::from_micros(state.clock.now().as_micros());
        let nested_deadline = state
            .nested
            .as_ref()
            .filter(|nested| nested.dirty && nested.callback_deadline > now)
            .map(|nested| nested.callback_deadline);
        let timeout = nested_deadline
            .into_iter()
            .chain(state.capture.next_deadline(now))
            .chain(state.next_timing_deadline(now))
            .min()
            .map(|deadline| deadline.saturating_sub(now));
        compositor_loop
            .dispatch(
                if clients_pending || state.capture.has_ready_work(now) {
                    Some(Duration::ZERO)
                } else {
                    timeout
                },
                state,
            )
            .context("dispatch nested events")?;
    }
    application.failure.map_or(Ok(()), Err)
}

impl State {
    fn nested_wheel(&mut self, delta: MouseScrollDelta, time: u32) {
        let (x, y) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (f64::from(x) * 15.0, f64::from(y) * 15.0),
            MouseScrollDelta::PixelDelta(position) => (position.x, position.y),
        };
        self.reveal_pointer();
        if self.dialog_scroll(-x, -y)
            || self.overview_scroll(smithay::backend::input::AxisSource::Wheel, (-x, -y), time)
        {
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.axis(
                self,
                AxisFrame::new(time)
                    .source(smithay::backend::input::AxisSource::Wheel)
                    .value(smithay::backend::input::Axis::Horizontal, -x)
                    .value(smithay::backend::input::Axis::Vertical, -y),
            );
            pointer.frame(self);
        }
    }

    fn nested_touch(&mut self, touch: winit::event::Touch, time: u32) {
        let slot = smithay::backend::input::TouchSlot::from(u32::try_from(touch.id).ok());
        let position = (touch.location.x, touch.location.y).into();
        match touch.phase {
            winit::event::TouchPhase::Started => {
                self.touch_down(slot, position, time);
                self.touch_frame();
            }
            winit::event::TouchPhase::Moved => {
                self.touch_motion(slot, position, time);
                self.touch_frame();
            }
            winit::event::TouchPhase::Ended => {
                self.touch_up(slot, time);
                self.touch_frame();
            }
            winit::event::TouchPhase::Cancelled => self.touch_cancel(),
        }
    }

    fn nested_focus_changed(&mut self, focused: bool, time: u32) {
        if focused {
            self.motion(self.pointer_location, time);
        } else {
            self.cancel_pointer_input();
            self.touch_cancel();
            self.cancel_stylus_input();
        }
        self.sync_pointer_constraint();
        self.config_topology_dirty = true;
        self.config_poll_due = true;
    }

    pub(crate) fn grab_nested_pointer(&mut self, grab: bool) -> bool {
        let Some(nested) = &mut self.nested else {
            return true;
        };
        if nested.pointer_grabbed == grab {
            return true;
        }
        let mode = if grab {
            CursorGrabMode::Locked
        } else {
            CursorGrabMode::None
        };
        match nested.window.set_cursor_grab(mode) {
            Ok(()) => {
                nested.pointer_grabbed = grab;
                true
            }
            Err(error) => {
                tracing::warn!(?error, "change parent compositor pointer lock");
                false
            }
        }
    }

    fn resize_nested(&mut self, width: u32, height: u32) -> Result<()> {
        let area = Rect::new(0, 0, width, height)?;
        if let Some(nested) = &mut self.nested {
            let mode = OutputMode {
                size: (i32::try_from(width)?, i32::try_from(height)?).into(),
                refresh: 60_000,
            };
            nested.output.change_current_state(
                Some(mode),
                Some(Transform::Normal),
                None,
                Some((0, 0).into()),
            );
            nested.output.set_preferred(mode);
            self.policy.add_output(nested.id, area)?;
        }
        self.update_xdg_outputs();
        self.refresh_layers()?;
        self.configure_windows();
        Ok(())
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Scene assembly, damage retry and frame feedback share one nested frame"
    )]
    fn render_nested(&mut self) -> Result<()> {
        let caption_hover = self.refresh_hover();
        let Some(nested) = &mut self.nested else {
            return Ok(());
        };
        nested.renderer.reap()?;
        for timing in nested.renderer.take_timings() {
            if let Some(execution) = timing.execution {
                self.latency
                    .record(crate::frame::latency::Metric::GpuExecution, execution);
            }
            self.latency.record(
                crate::frame::latency::Metric::FenceReady,
                timing.completion.unwrap_or(timing.readiness),
            );
        }
        nested.pending.retain(|(sync, _)| !sync.is_reached());
        let now = Duration::from_micros(self.clock.now().as_micros());
        if !nested.dirty || nested.pending.len() >= 2 || now < nested.callback_deadline {
            return Ok(());
        }
        self.sync_decoration_scales();
        self.sync_surface_outputs();
        let Some(nested) = &mut self.nested else {
            return Ok(());
        };
        let Some(mut target) = nested.renderer.acquire_window()? else {
            return Ok(());
        };
        let scene = Scene {
            policy: &self.policy,
            animations: &self.animations,
            switcher: &mut self.switcher,
            overview: &mut self.overview,
            recovery_prompt: self.recovery_prompt.as_mut(),
            confirm: self.confirm.as_mut(),
            caption_hover,
            layers: &self.layers,
            preview: &mut self.preview,
            effects_suspended: false,
            layer_blur: self
                .config
                .as_ref()
                .map_or(&crate::config::schema::DEFAULT_LAYER_BLUR, |config| {
                    &config.active().layer_blur
                }),
            windows: &mut self.windows,
            has_popups: !self.tracked_popups.is_empty(),
            x11_popups: &self.xwayland.popups,
            cursor: &self.cursor,
            cursor_theme: &mut self.cursor_theme,
            drag_icon: self.drag_icon.as_ref(),
            pointer_location: self.pointer_location,
            stylus: &mut self.stylus,
            lock: self.session_lock.scene(),
            secure: self.secure.scene(),
            screenshot: self.screenshot.as_mut(),
            overlay: None,
        };
        let (elements, surfaces, guards) = scene.elements(
            &mut nested.renderer,
            nested.id,
            crate::outputs::layout::ScenePlacement::unscaled((0, 0)),
            &mut nested.backdrops,
        )?;
        let mut age = target.age();
        let mut retried = false;
        let mut framebuffer = nested.renderer.bind(&mut target)?;
        let result = loop {
            let result = nested.damage.render_output(
                &mut nested.renderer,
                &mut framebuffer,
                age,
                &elements,
                [0.035, 0.045, 0.065, 1.0],
            );
            // An exhausted command budget and a backdrop drawn over partial damage both
            // abort before GPU submission and render cleanly when repainted in full.
            let retry = matches!(
                &result,
                Err(smithay::backend::renderer::damage::Error::Rendering(
                    floaters_vulkan::Error::CommandCapacity
                        | floaters_vulkan::Error::PartialBackdrop,
                ))
            );
            if !retry || retried {
                break result;
            }
            tracing::debug!("repainting nested frame in full");
            retried = true;
            age = 0;
        }?;
        crate::runtime::watch_sync(&self.handle, &result.sync)?;
        let locked = self.session_lock.is_locked();
        if locked && nested.lock_frame.is_none() {
            nested.lock_frame = Some(result.sync.clone());
        }
        nested.card_frames += u64::from(self.confirm.is_some() && !locked);
        let guards = guards
            .into_iter()
            .filter(|guard| result.states.element_was_presented(&guard.surface))
            .map(|guard| guard.buffer)
            .collect();
        nested.pending.push((result.sync.clone(), guards));
        nested.dirty = false;
        if result.damage.is_none() {
            nested.callback_deadline = now.saturating_add(Duration::from_nanos(16_666_667));
        }
        crate::scene::update_surface_outputs(&surfaces, &nested.output, &result.states);
        let mut fifo_signaled = Vec::new();
        for surface in surfaces {
            send_frames_surface_tree(
                &surface,
                &nested.output,
                self.clock.now(),
                None,
                surface_primary_scanout_output,
            );
            crate::protocols::fifo::clear_surface_tree(
                &surface,
                Some(&nested.output),
                &mut fifo_signaled,
            );
        }
        self.finish_blocker_clears(fifo_signaled);
        self.fifo.prune();
        Ok(())
    }
}

impl crate::outputs::OutputBackend for NestedBackend {
    fn describe(&self) -> Vec<floaters_ipc::outputs::OutputDescription> {
        let area = self.area();
        let mode = crate::outputs::ModeDescription {
            id: crate::outputs::mode_id(area.width(), area.height(), 60_000),
            width: area.width(),
            height: area.height(),
            refresh_mhz: 60_000,
            preferred: true,
            interlaced: false,
        };
        let name = self.output.name();
        vec![floaters_ipc::outputs::OutputDescription {
            identity: floaters_ipc::outputs::Identity {
                connector: name.clone(),
                make: None,
                model: None,
                serial: None,
            },
            session_output: Some(self.id.0),
            label: name,
            physical_mm: None,
            primary: true,
            current: crate::outputs::plain_settings(true, Some(mode.id.clone()), (0, 0)),
            modes: vec![mode],
            supports: crate::outputs::unsupported_all("The parent compositor controls this output"),
        }]
    }
    fn apply(
        &mut self,
        _plan: &crate::outputs::Plan,
    ) -> Result<(), floaters_ipc::config::Diagnostic> {
        Err(crate::config::schema::error(
            "unsupported",
            "outputs",
            "The parent compositor controls this output",
        ))
    }
}
