//! Simulated multi-output headless backend using the native Vulkan renderer and 165Hz-capable
//! vblank scheduler without requiring a physical DRM display or nested parent compositor.
//!
//! Each simulated output owns a 3-buffer `OffscreenBuffer` swapchain, [`OutputDamageTracker`],
//! [`Schedule`], and independent monotonic vblank clock. Rendering runs on the real DRM render node
//! with the configured [`Composition`](floaters_vulkan::Composition) queue (`compute` or `graphics`),
//! real DMA-BUF import, exportable sync-file wakeups, and optional zero-stall 1x1 GPU pixel
//! readback verification.
mod input_socket;
mod output;
#[cfg(test)]
mod tests;

use crate::{
    cli::{HeadlessOutputSpec, Options},
    frame::{
        latency::{Diagnostics, Metric},
        scheduling::{Schedule, admission_order},
    },
    runtime::{DEADLINE_PREWAKE, sleep_until_deadline},
    scene::Scene,
    state::{State, client_data},
};
use anyhow::{Context, Result};
use floaters_core::{OutputId, Rect};
use floaters_vulkan::VulkanRenderer;
use input_socket::listen_input_socket;
pub(crate) use output::{HeadlessOutput, HeadlessSwapchain};
use smithay::{
    backend::{
        drm::{DrmDeviceFd, DrmNode, NodeType},
        renderer::damage::OutputDamageTracker,
    },
    output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
        wayland_server::{Display, DisplayHandle},
    },
    utils::{DeviceFd, Transform},
    wayland::{
        drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd},
        socket::ListeningSocketSource,
    },
};
use std::{
    fs::File,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Maximum line length accepted on the private simulated-input socket.
const MAX_INPUT_LINE: usize = 4096;
/// Maximum input messages drained per epoll readiness callback to keep dispatch bounded.
const MAX_INPUT_BATCH: usize = 256;
/// Maximum concurrent simulated-input clients.
const MAX_INPUT_CLIENTS: usize = 4;

pub(crate) struct HeadlessBackend {
    pub(crate) renderer: VulkanRenderer,
    pub(crate) outputs: Vec<HeadlessOutput>,
    input_clients: Vec<input_socket::InputClient>,
    next_input_id: u64,
    display: DisplayHandle,
}

fn output_mode(width: u32, height: u32, refresh_hz: u32) -> Result<OutputMode> {
    Ok(OutputMode {
        size: (i32::try_from(width)?, i32::try_from(height)?).into(),
        refresh: i32::try_from(refresh_hz.saturating_mul(1000))?,
    })
}

impl HeadlessBackend {
    #[expect(
        clippy::too_many_lines,
        reason = "Each simulated output's mode, schedule, swapchain and global start together"
    )]
    fn new(
        device: Option<&Path>,
        specs: &[HeadlessOutputSpec],
        composition: floaters_vulkan::Composition,
        display: &DisplayHandle,
        now: Duration,
    ) -> Result<(Self, PathBuf)> {
        let render_path = select_render_node(device)?;
        let mut renderer = VulkanRenderer::new_with_options(
            &render_path,
            floaters_vulkan::GpuPriority::High,
            composition,
        )
        .context("initialize headless Vulkan renderer")?;
        let mut outputs = Vec::with_capacity(specs.len());
        let mut x = 0i32;
        let count = specs.len().max(1);
        for (index, spec) in specs.iter().enumerate() {
            let (width, height, refresh_hz) = spec.preferred();
            let name = spec
                .connector
                .clone()
                .unwrap_or_else(|| format!("Headless-{}", index + 1));
            let (make, model) = spec.edid.as_ref().map_or_else(
                || {
                    (
                        "Floaters".to_owned(),
                        format!("Simulated {width}x{height}@{refresh_hz}Hz"),
                    )
                },
                |(make, model, _)| (make.clone(), model.clone()),
            );
            let output = Output::new(
                name.clone(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make,
                    model,
                },
            );
            let mode = output_mode(width, height, refresh_hz)?;
            output.change_current_state(
                Some(mode),
                Some(Transform::Normal),
                None,
                Some((x, 0).into()),
            );
            output.set_preferred(mode);
            let global = output.create_global::<State>(display);
            let damage = OutputDamageTracker::from_output(&output);
            let swapchain = HeadlessSwapchain::new(&mut renderer, width, height)?;
            let refresh_interval = Duration::from_nanos(1_000_000_000 / u64::from(refresh_hz));
            // Stagger multi-output vblank phases deterministically across the refresh interval.
            let phase = Duration::from_nanos(
                u64::try_from(refresh_interval.as_nanos()).unwrap_or(0)
                    * u64::try_from(index).unwrap_or(0)
                    / u64::try_from(count).unwrap_or(1),
            );
            let next_vblank = now.saturating_add(refresh_interval).saturating_add(phase);
            let mut schedule = Schedule::default();
            schedule.set_cursor_plane(false);
            schedule.completed(
                Some(next_vblank.saturating_sub(refresh_interval)),
                Some(refresh_interval),
            );
            schedule.request();
            let id = OutputId(u32::try_from(index + 1)?);
            tracing::info!(
                ?id,
                connector = %name,
                origin_x = x,
                width,
                height,
                refresh_hz,
                phase_us = u64::try_from(phase.as_micros()).unwrap_or(u64::MAX),
                composition = ?renderer.composition(),
                device = renderer.device_name(),
                "simulated headless output ready"
            );
            outputs.push(HeadlessOutput {
                id,
                output,
                origin: (x, 0),
                schedule,
                latency: Diagnostics::default(),
                effects: crate::scene::effects::Effects::default(),
                perf: crate::overlays::performance::History::default(),
                refresh_interval,
                next_vblank,
                vblank_seq: 0,
                swapchain,
                damage,
                backdrops: crate::scene::blur::Backdrops::default(),
                prepared: None,
                queued: None,
                plane_cursor: None,
                direct: None,
                rendering_buffers: Vec::new(),
                displayed_buffers: Vec::new(),
                last_rendered: Duration::ZERO,
                last_capture_sync: None,
                last_capture_eligible: false,
                pixel_probe: None,
                card_frames: 0,
                shows_lock: false,
                spec: spec.clone(),
                enabled: true,
                global: Some(global),
                transform: crate::config::schema::Transform::Normal,
                overscan: 0,
                scale: crate::config::schema::Scale::ONE,
                vrr: false,
                color_profile: None,
            });
            x = x.saturating_add(i32::try_from(width)?);
        }
        // Each output holds at most one prepared and one queued frame, plus headroom for async captures.
        renderer.set_submission_slots(outputs.len().saturating_mul(2).saturating_add(4));
        Ok((
            Self {
                renderer,
                outputs,
                input_clients: Vec::new(),
                next_input_id: 1,
                display: display.clone(),
            },
            render_path,
        ))
    }

    pub(crate) fn areas(&self) -> impl Iterator<Item = (OutputId, Rect)> + '_ {
        self.outputs
            .iter()
            .filter_map(|output| Some((output.id, output.area()?)))
    }

    fn retire_submissions(&mut self) -> Result<()> {
        if let Some(interval) = self
            .outputs
            .iter()
            .map(|output| output.schedule.interval())
            .min()
        {
            self.renderer.set_refresh_interval(interval);
        }
        let lane_before = self.renderer.active_composition();
        if !self.renderer.is_idle() {
            self.renderer
                .reap()
                .context("retire headless Vulkan submissions")?;
        }
        if self.renderer.active_composition() != lane_before {
            for output in &mut self.outputs {
                output.schedule.composition_lane_changed();
            }
        }
        if self.renderer.has_submission_capacity() {
            for output in &mut self.outputs {
                output.schedule.capacity_available();
            }
        }
        for timing in self.renderer.take_timings() {
            for output in &mut self.outputs {
                let frame = output
                    .prepared
                    .as_mut()
                    .map(|frame| &mut frame.timing)
                    .into_iter()
                    .chain(output.queued.as_mut().map(|frame| &mut frame.timing))
                    .find(|frame| frame.submission_id == timing.id);
                if let Some(frame) = frame {
                    if let Some(execution) = timing.execution {
                        output.latency.record(Metric::GpuExecution, execution);
                        frame.gpu = Some(execution);
                        frame.completion = timing.completion;
                    }
                    break;
                }
            }
        }
        for (submission_id, rgb) in self.renderer.take_pixel_samples() {
            for output in &mut self.outputs {
                if let Some(prepared) = &mut output.prepared
                    && prepared.timing.submission_id == submission_id
                {
                    prepared.pixel_rgb = Some(rgb);
                    break;
                }
                if let Some(queued) = &mut output.queued
                    && queued.timing.submission_id == submission_id
                {
                    queued.pixel_rgb = Some(rgb);
                    break;
                }
            }
        }
        Ok(())
    }

    fn set_pixel_probe(&mut self, output_name: &str, x: u32, y: u32) {
        for output in &mut self.outputs {
            if output.output.name() == output_name
                && let Some(mode) = output.output.current_mode()
                && i64::from(x) < i64::from(mode.size.w)
                && i64::from(y) < i64::from(mode.size.h)
            {
                output.pixel_probe = Some((x, y));
                tracing::info!(
                    output = %output.output.name(),
                    x,
                    y,
                    "headless pixel probe armed"
                );
            }
        }
    }

    fn clear_pixel_probe(&mut self) {
        for output in &mut self.outputs {
            output.pixel_probe = None;
        }
    }
}

fn select_render_node(requested: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = requested {
        let node = DrmNode::from_path(path).context("identify requested DRM device")?;
        if let Some(Ok(render)) = node.node_with_type(NodeType::Render) {
            return render
                .dev_path()
                .context("requested DRM device has no render node path");
        }
        return Ok(path.to_owned());
    }
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .context("enumerate /dev/dri render nodes")?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    nodes
        .into_iter()
        .next()
        .context("no /dev/dri/renderD* device found for headless Vulkan rendering")
}

#[expect(
    clippy::too_many_lines,
    reason = "Headless compositor initialization and main loop share local calloop/display ownership"
)]
pub(crate) fn run(options: &Options) -> Result<()> {
    let mut event_loop =
        EventLoop::<State>::try_new().context("create headless compositor event loop")?;
    let handle = event_loop.handle();
    crate::runtime::lifecycle::stop_on_termination(&handle)?;
    let mut display = Display::<State>::new().context("create headless Wayland display")?;
    let mut state = State::new_with_safe_mode(
        display.handle(),
        "floaters-headless",
        handle.clone(),
        options.safe_mode,
    )?;
    smithay::wayland::presentation::PresentationState::new::<State>(
        &display.handle(),
        u32::try_from(state.clock.id() as i32).expect("monotonic clock ID is positive"),
    );
    crate::protocols::commit_timing::init(&display.handle());
    let specs = if options.headless_outputs.is_empty() {
        vec![HeadlessOutputSpec::single(1920, 1080, 60)]
    } else {
        options.headless_outputs.clone()
    };
    let now = Duration::from_micros(state.clock.now().as_micros());
    let (mut backend, render_path) = HeadlessBackend::new(
        options.device.as_deref(),
        &specs,
        options.composition,
        &display.handle(),
        now,
    )?;
    state.dmabuf_global(&backend.renderer)?;
    if let Ok(file) = File::options().read(true).write(true).open(&render_path) {
        let drm_fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
        if supports_syncobj_eventfd(&drm_fd) {
            state.syncobj = Some(DrmSyncobjState::new::<State>(&display.handle(), drm_fd));
        }
    }
    state.latency.enabled = options.latency_trace;
    state.latency.frames = options.frame_trace;
    for output in &mut backend.outputs {
        output.latency.enabled = options.latency_trace;
        output.latency.frames = options.frame_trace;
    }
    let areas: Vec<_> = backend.areas().collect();
    state.headless = Some(backend);
    crate::overlays::performance::enable(&mut state, &handle, options.perf_overlay)?;
    for (id, area) in areas {
        state.policy.add_output(id, area)?;
    }
    state.refresh_layers()?;
    state.configure_windows();
    state.start_configuration(options)?;
    state.test_input = options.test_input;

    let listener = options
        .socket
        .as_deref()
        .map_or_else(
            ListeningSocketSource::new_auto,
            ListeningSocketSource::with_name,
        )
        .context("bind headless Wayland socket")?;
    let _ipc = crate::ipc::listen(&handle, listener.socket_name())?;
    let _input_socket = options
        .input_socket
        .clone()
        .map(|path| listen_input_socket(&handle, path))
        .transpose()?;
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
    state.media = Some(crate::session::media::Media::start()?);
    if options.logind {
        state.logind = Some(crate::session::logind::start(&handle)?);
    }
    if options.warden {
        state.start_warden(crate::session::warden::Warden::new(
            "access,screencast,askpass",
            options.test_prompt,
        )?)?;
    }
    tracing::info!(
        socket = ?listener.socket_name(),
        outputs = specs.len(),
        "headless compositor ready"
    );
    handle
        .insert_source(listener, |stream, (), state| {
            if let Err(error) = state.display.insert_client(stream, client_data()) {
                tracing::warn!(?error, "accept headless client");
            } else {
                state.clients_readable = true;
            }
        })
        .map_err(|error| error.error)
        .context("register headless Wayland listener")?;
    let poll_fd = display
        .backend()
        .poll_fd()
        .try_clone_to_owned()
        .context("duplicate headless Wayland poll fd")?;
    handle
        .insert_source(
            Generic::new(poll_fd, Interest::READ, Mode::Level),
            |_, _, state| {
                state.clients_readable = true;
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| error.error)
        .context("register headless Wayland readiness")?;
    let cpu_priority = crate::runtime::cpu_priority::schedule_event_loop(&handle, options.realtime);

    let mut timeout = Some(Duration::ZERO);
    let mut clients_pending = false;
    let mut input_paused = false;
    while state.running {
        if let Some(headless) = &mut state.headless {
            let realtime = cpu_priority.is_realtime();
            for output in &mut headless.outputs {
                output.schedule.set_realtime(realtime);
            }
        }
        state.drag_motion_only = false;
        state.non_drag_event = false;
        event_loop
            .dispatch(timeout, &mut state)
            .context("dispatch headless events")?;
        if input_paused {
            if let Some(headless) = &state.headless {
                for client in &headless.input_clients {
                    let _ = state.handle.enable(&client.token);
                }
            }
            input_paused = false;
            if state.running {
                event_loop
                    .dispatch(Some(Duration::ZERO), &mut state)
                    .context("drain coalesced headless input")?;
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
        let dispatched_clients = if state.clients_readable || clients_pending {
            state.clients_readable = false;
            clients_pending = crate::runtime::dispatch_clients(&mut display, &mut state)?;
            state.poll_input_if_ready()?;
            true
        } else {
            false
        };
        if !state.running {
            break;
        }
        state.poll_configuration_if_due();
        state.cleanup_popups();
        if dispatched_clients {
            display
                .flush_clients()
                .context("flush client events before headless rendering")?;
        }
        let rendered = state.render_headless()?;
        state.confirm_lock();
        state.poll_input_if_ready()?;
        if !state.running {
            break;
        }
        // Also without sessions: a copy whose client is gone still has to be reaped.
        let captured = state.service_captures();
        if state.switcher.is_open() {
            state.follow_switcher_chrome();
        }
        if rendered || captured || !dispatched_clients || state.non_drag_event {
            display
                .flush_clients()
                .context("flush headless frame events")?;
        }
        if state.latency.enabled {
            let now = Duration::from_micros(state.clock.now().as_micros());
            state.latency.report(now, "event_loop");
        }
        let now = Duration::from_micros(state.clock.now().as_micros());
        let deadline = state.next_deadline(now);
        timeout = if clients_pending || state.input_pending || state.capture.has_ready_work(now) {
            Some(Duration::ZERO)
        } else if state.is_window_operation_active()
            && let Some(headless) = &state.headless
            && !headless.input_clients.is_empty()
            && let Some(deadline) = deadline
            && deadline > now.saturating_add(DEADLINE_PREWAKE)
        {
            for client in &headless.input_clients {
                let _ = state.handle.disable(&client.token);
            }
            input_paused = true;
            let wake_at = deadline
                .saturating_sub(DEADLINE_PREWAKE)
                .min(now.saturating_add(Duration::from_millis(2)));
            Some(wake_at.saturating_sub(now))
        } else {
            deadline.map(|deadline| sleep_until_deadline(deadline.saturating_sub(now)))
        };
    }
    Ok(())
}

impl State {
    #[expect(
        clippy::too_many_lines,
        reason = "headless admission, output loop, scene render and immediate commit share one pass"
    )]
    pub(crate) fn render_headless(&mut self) -> Result<bool> {
        let now = Duration::from(self.clock.now());
        self.service_commit_timing_and_fifo(now);
        let Some(backend) = &mut self.headless else {
            return Ok(false);
        };
        backend.retire_submissions()?;
        let now = Duration::from_micros(self.clock.now().as_micros());
        let mut has_pixel_probe = false;
        for output in &mut backend.outputs {
            output.retire_buffers_and_timing(now);
            has_pixel_probe |= output.pixel_probe.is_some();
        }
        // Reap once more only when a pixel probe is active and GPU work is still pending.
        if has_pixel_probe && !backend.renderer.is_idle() {
            backend.retire_submissions()?;
        }
        let mut did_work = false;
        for output in &mut backend.outputs {
            output.schedule.set_variable_refresh(output.vrr);
            did_work |= output.advance_vblanks(now);
            if output.latency.enabled {
                output.latency.report(now, &output.output.name());
            }
            output.advance_prepared((self.pointer_location, self.pointer_sample), now);
            did_work |= output.update_cursor((self.pointer_location, self.pointer_sample), now);
        }
        let any_desktop_due = self.headless.as_ref().is_some_and(|backend| {
            backend
                .outputs
                .iter()
                .any(|output| output.enabled && output.schedule.desktop_due(now))
        });
        if !self.deferred_acquires.is_empty()
            && (did_work || any_desktop_due || !self.has_pending_flip())
        {
            self.service_deferred_acquires();
        }
        let Some(backend) = &mut self.headless else {
            return Ok(did_work);
        };
        let now = Duration::from_micros(self.clock.now().as_micros());
        let any_due = backend
            .outputs
            .iter()
            .any(|output| output.enabled && output.schedule.can_render(now));
        if !any_due {
            for output in &mut backend.outputs {
                output.watch_prepared(&self.handle, now)?;
            }
            self.fifo.prune();
            return Ok(did_work);
        }
        self.sync_decoration_scales();
        let Some(backend) = &self.headless else {
            return Ok(did_work);
        };
        let output_count = backend.outputs.len();
        let multi_order = (output_count > 1).then(|| {
            admission_order(backend.outputs.iter().enumerate().map(|(index, output)| {
                (index, output.last_rendered, output.schedule.deadline(now))
            }))
        });
        let mut caption_hover: Option<
            Option<(floaters_core::WindowId, crate::input::actions::Action)>,
        > = None;
        let mut fifo_signaled = Vec::new();
        for step in 0..output_count {
            let index = multi_order.as_ref().map_or(step, |order| order[step]);
            // Rendering the previous output can take longer than the time between input events.
            self.poll_input_if_ready()?;
            let now = Duration::from_micros(self.clock.now().as_micros());
            let pre_release = {
                let Some(backend) = &self.headless else {
                    break;
                };
                let Some(output) = backend.outputs.get(index) else {
                    continue;
                };
                (output.enabled
                    && output.schedule.can_render(now)
                    && output.schedule.desktop_due(now))
                .then_some((output.id, output.next_vblank))
            };
            if let Some((output_id, next_vblank)) = pre_release {
                self.release_commit_timing_for_output(output_id, next_vblank);
            }
            let Some(backend) = &mut self.headless else {
                break;
            };
            let primary = crate::overlays::performance::primary(
                backend.outputs.iter().map(|output| output.origin),
            );
            let Some(output) = backend.outputs.get_mut(index) else {
                continue;
            };
            if !output.enabled
                || !output.schedule.can_render(now)
                || !output.schedule.desktop_due(now)
            {
                continue;
            }
            if !backend.renderer.has_submission_capacity() {
                output.schedule.wait_for_capacity();
                continue;
            }
            // A client buffer alone on the output leaves no caption to highlight, so looking up what
            // is under the pointer waits until the frame is on its way.
            let hover_waits = caption_hover.is_none() && output.direct.is_some();
            let hover = if hover_waits {
                None
            } else {
                *caption_hover.get_or_insert_with(|| self.refresh_hover())
            };
            let Some(backend) = &mut self.headless else {
                break;
            };
            let Some(output) = backend.outputs.get_mut(index) else {
                continue;
            };
            output.last_rendered = now;
            let render_started = Instant::now();
            let overlay = match self.overlay.as_mut() {
                Some(overlay) if index == primary => overlay.element(
                    &mut backend.renderer,
                    self.title_font.as_ref(),
                    &output.perf,
                    output.schedule.interval(),
                    now,
                ),
                _ => None,
            };
            let capture_active = self.capture.has_sessions();
            let has_fifo = !self.fifo.is_empty();
            did_work = true;
            let output_id = output.id;
            let rendered = output.render_scene(
                &mut backend.renderer,
                Scene {
                    policy: &self.policy,
                    animations: &self.animations,
                    switcher: &mut self.switcher,
                    overview: &mut self.overview,
                    recovery_prompt: self.recovery_prompt.as_mut(),
                    confirm: self.confirm.as_mut(),
                    caption_hover: hover,
                    layers: &self.layers,
                    effects_suspended: output.effects.suspended(),
                    layer_blur: self
                        .config
                        .as_ref()
                        .map_or(&crate::config::schema::DEFAULT_LAYER_BLUR, |config| {
                            &config.active().layer_blur
                        }),
                    preview: &mut self.preview,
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
                    overlay,
                },
                self.pointer_sample,
                now,
                render_started,
                &self.clock,
                &self.handle,
                capture_active,
            );
            let scene = match rendered {
                Ok(scene) => scene,
                Err(error) => {
                    output.cancel_prepared();
                    return Err(error);
                }
            };
            let commit_now = Duration::from_micros(self.clock.now().as_micros());
            output.advance_prepared((self.pointer_location, self.pointer_sample), commit_now);
            // A drawn frame is the ground truth for changed output contents; drags and
            // animations repaint without reporting damage to captures.
            if scene.drawn {
                self.capture.mark_output_dirty(output_id);
            }
            crate::scene::answer_frames(
                &scene.surfaces,
                &output.output,
                self.clock.now(),
                has_fifo,
                &mut fifo_signaled,
            );
            let still_direct = output.direct.is_some();
            if hover_waits && self.refresh_hover().is_some() && !still_direct {
                self.request_output_redraw(output_id);
            }
        }
        self.sync_surface_outputs();
        self.finish_blocker_clears(fifo_signaled);
        self.fifo.prune();
        let now = Duration::from_micros(self.clock.now().as_micros());
        if let Some(backend) = &mut self.headless {
            for output in &mut backend.outputs {
                output.watch_prepared(&self.handle, now)?;
            }
        }
        Ok(did_work)
    }
}

impl HeadlessBackend {
    /// Writes the last presented frame of `output_name` to a new PNG file at `path`.
    ///
    /// Waits up to five seconds for the GPU copy, so only `--test-input` sessions offer it.
    ///
    /// # Errors
    /// Fails for an unknown or disabled output, an output that has presented nothing yet, a
    /// relative or existing `path`, and readback, encoding or write errors.
    pub(crate) fn capture(&mut self, output_name: &str, path: &Path) -> Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        if !path.is_absolute() {
            anyhow::bail!("capture path must be absolute");
        }
        let output = self
            .outputs
            .iter()
            .find(|output| output.output.name() == output_name && output.enabled)
            .context("unknown or disabled output")?;
        if output.direct.is_some() {
            anyhow::bail!("the output shows a client buffer directly and has no composited frame");
        }
        let slot = output
            .swapchain
            .displayed
            .context("the output has not presented a frame yet")?;
        let mode = output.output.current_mode().context("output has no mode")?;
        let size = resvg::tiny_skia::IntSize::from_wh(
            u32::try_from(mode.size.w)?,
            u32::try_from(mode.size.h)?,
        )
        .context("invalid capture size")?;
        let buffer = output
            .swapchain
            .buffers
            .get(slot)
            .context("displayed slot out of range")?;
        let mut pixels = self.renderer.readback(buffer).context("read back output")?;
        // ARGB8888 is B, G, R, A in memory; tiny-skia expects premultiplied R, G, B, A.
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let png = resvg::tiny_skia::Pixmap::from_vec(pixels, size)
            .context("pixel buffer size")?
            .encode_png()
            .context("encode PNG")?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        file.write_all(&png)?;
        file.sync_all()?;
        tracing::info!(output = output_name, path = %path.display(), "captured headless output");
        Ok(())
    }
}

impl crate::outputs::OutputBackend for HeadlessBackend {
    fn describe(&self) -> Vec<crate::outputs::OutputDescription> {
        self.outputs.iter().map(HeadlessOutput::describe).collect()
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Validation, buffer allocation and the per-output changes share one rollback-free order"
    )]
    fn apply(
        &mut self,
        plan: &crate::outputs::Plan,
    ) -> Result<(), floaters_ipc::config::Diagnostic> {
        let rejected =
            |message: &str| crate::config::schema::error("unsupported", "outputs.rules", message);
        for planned in &plan.outputs {
            if let Some(path) = &planned.color_profile {
                crate::outputs::color::ramp(std::path::Path::new(path), 256).map_err(|error| {
                    crate::config::schema::error(
                        "device_failed",
                        "outputs.rules.color_profile",
                        error,
                    )
                })?;
            }
        }
        let mut changes = Vec::new();
        for planned in &plan.outputs {
            let Some(index) = self
                .outputs
                .iter()
                .position(|output| output.output.name() == planned.connector)
            else {
                continue;
            };
            let output = &self.outputs[index];
            let mode = match &planned.mode {
                Some(wanted) if planned.enabled => Some(
                    output
                        .spec
                        .modes
                        .iter()
                        .copied()
                        .find(|(width, height, hz)| {
                            crate::outputs::mode_id(*width, *height, hz.saturating_mul(1000))
                                == wanted.id
                        })
                        .ok_or_else(|| rejected("The simulated output doesn't offer that mode"))?,
                ),
                _ => None,
            };
            let switch_to = mode.filter(|(width, height, hz)| {
                output.output.current_mode().is_none_or(|current| {
                    (current.size.w, current.size.h, current.refresh)
                        != (
                            i32::try_from(*width).unwrap_or(0),
                            i32::try_from(*height).unwrap_or(0),
                            i32::try_from(hz.saturating_mul(1000)).unwrap_or(0),
                        )
                })
            });
            let swapchain = match switch_to {
                Some((width, height, _)) => Some(
                    HeadlessSwapchain::new(&mut self.renderer, width, height).map_err(|error| {
                        crate::config::schema::error(
                            "device_failed",
                            "outputs.rules.mode",
                            error.to_string(),
                        )
                    })?,
                ),
                None => None,
            };
            changes.push((index, planned, switch_to.zip(swapchain)));
        }
        for (index, planned, mode) in changes {
            let output = &mut self.outputs[index];
            if output.enabled != planned.enabled {
                output.enabled = planned.enabled;
                if planned.enabled {
                    // What it showed before it was turned off says nothing about this session.
                    output.shows_lock = false;
                    output.global = Some(output.output.create_global::<State>(&self.display));
                    output.schedule.request();
                } else {
                    output.discard_frames();
                    if let Some(global) = output.global.take() {
                        self.display.remove_global::<State>(global);
                    }
                }
                tracing::info!(output = %planned.connector, enabled = planned.enabled, "simulated headless output toggled");
            }
            if let Some((mode, swapchain)) = mode
                && let Err(error) = output.set_mode(mode, swapchain)
            {
                tracing::error!(?error, output = %planned.connector, "simulated mode change");
            }
            if output.origin != planned.position {
                output.origin = planned.position;
                output
                    .output
                    .change_current_state(None, None, None, Some(planned.position.into()));
            }
            if output.color_profile != planned.color_profile {
                output.color_profile.clone_from(&planned.color_profile);
                tracing::info!(output = %planned.connector, profile = ?planned.color_profile, "simulated colour profile recorded");
            }
            if output.vrr != planned.vrr {
                output.vrr = planned.vrr;
                tracing::info!(output = %planned.connector, vrr = planned.vrr, "simulated variable refresh rate changed");
            }
            if output.transform != planned.transform
                || output.overscan != planned.overscan
                || output.scale != planned.scale
            {
                output.discard_frames();
                output.transform = planned.transform;
                output.overscan = planned.overscan;
                output.scale = planned.scale;
                output.output.change_current_state(
                    None,
                    Some(crate::outputs::layout::smithay_transform(planned.transform)),
                    Some(crate::outputs::layout::smithay_scale(planned.scale)),
                    None,
                );
                output.damage = OutputDamageTracker::from_output(&output.output);
                output.backdrops = crate::scene::blur::Backdrops::default();
                output.last_capture_sync = None;
                output.last_capture_eligible = false;
                output.swapchain.reset_ages();
            }
            output.schedule.request_damage();
        }
        Ok(())
    }
}
