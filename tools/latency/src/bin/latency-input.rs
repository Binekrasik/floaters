//! Fullscreen Wayland input-registration probe for direct scanout and composited paths.
//!
//! Covers one output at its native mode with XRGB8888 DMA-BUFs (or adds a 16x16 SHM subsurface
//! for `--path composited`), verifies `wp_presentation` zero-copy status, optionally paces
//! continuous fullscreen buffer swaps via `wl_surface.frame`, and records exact `CLOCK_MONOTONIC`
//! timestamps for relative motion, locked pointer, confined pointer, buttons, or keys.
use anyhow::{Context, Result, bail, ensure};
use floaters_latency::{
    buffers::{self, Preference, ResponseAllocator, Tranche},
    emit, monotonic_ns, presented_ns, shared_file,
};
use serde_json::json;
use smithay::backend::allocator::{Buffer, dmabuf::Dmabuf};
use std::{fs::File, io::Write, os::fd::AsFd};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region,
        wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
    },
};
use wayland_protocols::{
    wp::{
        linux_dmabuf::zv1::client::{
            zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
        },
        pointer_constraints::zv1::client::{
            zwp_confined_pointer_v1, zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
        },
        presentation_time::client::{wp_presentation, wp_presentation_feedback},
        relative_pointer::zv1::client::{zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1},
        viewporter::client::{wp_viewport, wp_viewporter},
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

const TITLE: &str = "Floaters input registration probe";
const OCCLUDER: i32 = 16;
const MAX_ALLOCATIONS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Path {
    Direct,
    Composited,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Relative,
    Locked,
    Confined,
    Button,
    Key,
}

struct Arguments {
    path: Path,
    mode: Mode,
    output: Option<String>,
    expect: usize,
    active_frames: bool,
}

impl Arguments {
    fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Self> {
        let mut path = None;
        let mut mode = None;
        let mut output = None;
        let mut expect = 400usize;
        let mut active_frames = false;
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--path" => {
                    path = Some(match arguments.next().as_deref() {
                        Some("direct") => Path::Direct,
                        Some("composited") => Path::Composited,
                        _ => bail!("--path needs direct or composited"),
                    });
                }
                "--mode" => {
                    mode = Some(match arguments.next().as_deref() {
                        Some("relative") => Mode::Relative,
                        Some("locked") => Mode::Locked,
                        Some("confined") => Mode::Confined,
                        Some("button") => Mode::Button,
                        Some("key") => Mode::Key,
                        _ => bail!("--mode needs relative|locked|confined|button|key"),
                    });
                }
                "--output" => {
                    output = Some(
                        arguments
                            .next()
                            .context("--output needs a connector name")?,
                    );
                }
                "--expect" => {
                    expect = arguments
                        .next()
                        .context("--expect needs a sample count")?
                        .parse()
                        .context("parse --expect")?;
                }
                "--active-frames" => active_frames = true,
                _ => bail!(
                    "usage: latency-input --path direct|composited --mode relative|locked|confined|button|key [--output NAME] [--expect N] [--active-frames]"
                ),
            }
        }
        Ok(Self {
            path: path.context("--path is required")?,
            mode: mode.context("--mode is required")?,
            output,
            expect,
            active_frames,
        })
    }
}

struct Output {
    proxy: wl_output::WlOutput,
    name: Option<String>,
    mode: Option<(i32, i32)>,
    transform: Option<WEnum<wl_output::Transform>>,
}

#[derive(Default)]
struct Globals {
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    presentation: Option<wp_presentation::WpPresentation>,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    relative_pointer_mgr: Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
    pointer_constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    outputs: Vec<Output>,
}

#[derive(Default)]
struct Feedback {
    table: Vec<(u32, u64)>,
    main_device: Option<u64>,
    pending: Tranche,
    tranches: Vec<Tranche>,
}

struct Window {
    surface: wl_surface::WlSurface,
    viewport: wp_viewport::WpViewport,
    pixels: (i32, i32),
    announced: Option<(i32, i32)>,
    logical: Option<(i32, i32)>,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about the connection and the run"
)]
struct Probe {
    connection: Connection,
    args: Arguments,
    globals: Globals,
    window: Option<Window>,
    pointer: Option<wl_pointer::WlPointer>,
    _relative_pointer: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    _locked_pointer: Option<zwp_locked_pointer_v1::ZwpLockedPointerV1>,
    _confined_pointer: Option<zwp_confined_pointer_v1::ZwpConfinedPointerV1>,
    constraint_installed: bool,
    constraint_active: bool,
    pointer_entered: bool,
    keyboard_entered: bool,
    feedback: Feedback,
    allocator: Option<ResponseAllocator>,
    preference: Option<Preference>,
    wanted: Option<Preference>,
    allocations: usize,
    buffers: Option<[wl_buffer::WlBuffer; 2]>,
    token: usize,
    frame_pending: bool,
    presented_count: usize,
    path_verified: bool,
    recording: bool,
    done: bool,
    samples: Vec<u64>,
    exit: bool,
    failure: Option<anyhow::Error>,
}

impl Probe {
    fn new(connection: Connection, args: Arguments) -> Self {
        let expect = args.expect;
        Self {
            connection,
            args,
            globals: Globals::default(),
            window: None,
            pointer: None,
            _relative_pointer: None,
            _locked_pointer: None,
            _confined_pointer: None,
            constraint_installed: false,
            constraint_active: false,
            pointer_entered: false,
            keyboard_entered: false,
            feedback: Feedback::default(),
            allocator: None,
            preference: None,
            wanted: None,
            allocations: 0,
            buffers: None,
            token: 0,
            frame_pending: false,
            presented_count: 0,
            path_verified: false,
            recording: false,
            done: false,
            samples: Vec::with_capacity(expect),
            exit: false,
            failure: None,
        }
    }

    fn fail_on(&mut self, result: Result<()>) {
        if let Err(error) = result {
            self.failure.get_or_insert(error);
        }
    }

    #[expect(
        clippy::used_underscore_binding,
        reason = "the pointer objects only have to stay alive"
    )]
    fn maybe_install_constraint(&mut self, queue: &QueueHandle<Self>) {
        if self.constraint_installed {
            return;
        }
        let (Some(window), Some(pointer), Some(constraints)) = (
            self.window.as_ref(),
            self.pointer.as_ref(),
            self.globals.pointer_constraints.as_ref(),
        ) else {
            return;
        };
        match self.args.mode {
            Mode::Locked => {
                let locked = constraints.lock_pointer(
                    &window.surface,
                    pointer,
                    None,
                    zwp_pointer_constraints_v1::Lifetime::Persistent,
                    queue,
                    (),
                );
                self._locked_pointer = Some(locked);
                self.constraint_installed = true;
            }
            Mode::Confined => {
                let confined = constraints.confine_pointer(
                    &window.surface,
                    pointer,
                    None,
                    zwp_pointer_constraints_v1::Lifetime::Persistent,
                    queue,
                    (),
                );
                self._confined_pointer = Some(confined);
                self.constraint_installed = true;
            }
            Mode::Relative | Mode::Button | Mode::Key => {
                self.constraint_installed = true;
            }
        }
    }

    fn check_ready(&mut self) -> Result<()> {
        if self.recording {
            return Ok(());
        }
        if !self.path_verified {
            return Ok(());
        }
        let ready = match self.args.mode {
            Mode::Relative | Mode::Button => self.pointer_entered,
            Mode::Locked | Mode::Confined => self.pointer_entered && self.constraint_active,
            Mode::Key => self.keyboard_entered,
        };
        if ready {
            self.recording = true;
            emit(&json!({"event": "ready"}))?;
        }
        Ok(())
    }

    fn record_sample(&mut self, received_ns: u64) {
        if !self.recording || self.done || self.exit {
            return;
        }
        self.samples.push(received_ns);
        if self.samples.len() >= self.args.expect {
            let timestamps = std::mem::take(&mut self.samples);
            let res = emit(&json!({
                "event": "samples",
                "count": timestamps.len(),
                "timestamps_ns": timestamps,
            }));
            self.fail_on(res);
            self.done = true;
        }
    }

    fn draw(&mut self, queue: &QueueHandle<Self>, request_presentation: bool) -> Result<()> {
        let window = self.window.as_ref().context("probe window")?;
        let buffers = self.buffers.as_ref().context("probe buffers")?;
        if request_presentation && let Some(presentation) = self.globals.presentation.as_ref() {
            presentation.feedback(&window.surface, queue, ());
        }
        if self.args.active_frames && !self.frame_pending {
            window.surface.frame(queue, ());
            self.frame_pending = true;
        }
        window.surface.attach(Some(&buffers[self.token]), 0, 0);
        window
            .surface
            .damage_buffer(0, 0, window.pixels.0, window.pixels.1);
        window.surface.commit();
        self.token = 1 - self.token;
        self.connection.flush().context("send probe commit")
    }

    fn apply_feedback(&mut self, queue: &QueueHandle<Self>) -> Result<()> {
        let Some(window) = &self.window else {
            return Ok(());
        };
        if window.logical.is_none() {
            return Ok(());
        }
        let Some(preference) = self.wanted.take() else {
            return Ok(());
        };
        if self.preference.as_ref() == Some(&preference) {
            return Ok(());
        }
        self.allocations += 1;
        ensure!(
            self.allocations <= MAX_ALLOCATIONS,
            "DMA-BUF feedback keeps changing"
        );
        let pixels = window.pixels;
        let allocator = match &mut self.allocator {
            Some(allocator) => allocator,
            None => self.allocator.insert(ResponseAllocator::open(
                self.feedback
                    .main_device
                    .context("DMA-BUF feedback names no device")?,
            )?),
        };
        let dmabufs = allocator.allocate(pixels, &preference)?;
        let [first, second] = &dmabufs;
        let previous = self
            .buffers
            .replace([self.import(first, queue)?, self.import(second, queue)?]);
        self.preference = Some(preference);
        self.draw(queue, true)?;
        for buffer in previous.into_iter().flatten() {
            buffer.destroy();
        }
        Ok(())
    }

    fn import(&self, dmabuf: &Dmabuf, queue: &QueueHandle<Self>) -> Result<wl_buffer::WlBuffer> {
        let params = self
            .globals
            .dmabuf
            .as_ref()
            .context("zwp_linux_dmabuf_v1 unavailable")?
            .create_params(queue, ());
        let modifier = buffers::modifier(dmabuf);
        let [high, low] = [modifier >> 32, modifier & u64::from(u32::MAX)]
            .map(|half| u32::try_from(half).expect("half of a u64 fits u32"));
        for (index, ((plane, offset), stride)) in dmabuf
            .handles()
            .zip(dmabuf.offsets())
            .zip(dmabuf.strides())
            .enumerate()
        {
            params.add(plane, u32::try_from(index)?, offset, stride, high, low);
        }
        let size = dmabuf.size();
        let buffer = params.create_immed(
            size.w,
            size.h,
            buffers::FORMAT as u32,
            zwp_linux_buffer_params_v1::Flags::empty(),
            queue,
            (),
        );
        params.destroy();
        Ok(buffer)
    }

    fn choose_output(&self, name: Option<&str>) -> Result<&Output> {
        let outputs = &self.globals.outputs;
        let Some(name) = name else {
            return outputs.first().context("no Wayland outputs available");
        };
        outputs
            .iter()
            .find(|output| output.name.as_deref() == Some(name))
            .with_context(|| format!("no output is named {name}"))
    }

    fn open_window(&mut self, queue: &QueueHandle<Self>) -> Result<()> {
        let output = self.choose_output(self.args.output.as_deref())?;
        let pixels = output.mode.context("output has no current mode")?;
        let globals = &self.globals;
        let compositor = globals
            .compositor
            .as_ref()
            .context("wl_compositor unavailable")?;
        let surface = compositor.create_surface(queue, ());
        let viewport = globals
            .viewporter
            .as_ref()
            .context("wp_viewporter unavailable")?
            .get_viewport(&surface, queue, ());
        let dmabuf = globals
            .dmabuf
            .as_ref()
            .context("zwp_linux_dmabuf_v1 version 4 unavailable")?;
        dmabuf.get_surface_feedback(&surface, queue, ());
        if self.args.path == Path::Composited {
            self.add_occluder(compositor, &surface, queue)?;
        }
        let xdg = globals
            .shell
            .as_ref()
            .context("xdg_wm_base unavailable")?
            .get_xdg_surface(&surface, queue, ());
        let toplevel = xdg.get_toplevel(queue, ());
        toplevel.set_title(TITLE.into());
        toplevel.set_app_id("floaters.latency-input".into());
        toplevel.set_fullscreen(Some(&output.proxy));
        surface.commit();
        self.window = Some(Window {
            surface,
            viewport,
            pixels,
            announced: None,
            logical: None,
        });
        self.maybe_install_constraint(queue);
        self.connection.flush()?;
        Ok(())
    }

    fn add_occluder(
        &self,
        compositor: &wl_compositor::WlCompositor,
        parent: &wl_surface::WlSurface,
        queue: &QueueHandle<Self>,
    ) -> Result<()> {
        let bytes = OCCLUDER * OCCLUDER * 4;
        let mut file = shared_file(usize::try_from(bytes)?)?;
        file.write_all(&vec![0x80; usize::try_from(bytes)?])?;
        let pool = self
            .globals
            .shm
            .as_ref()
            .context("wl_shm unavailable")?
            .create_pool(file.as_fd(), bytes, queue, ());
        let buffer = pool.create_buffer(
            0,
            OCCLUDER,
            OCCLUDER,
            OCCLUDER * 4,
            wl_shm::Format::Xrgb8888,
            queue,
            (),
        );
        pool.destroy();
        let surface = compositor.create_surface(queue, ());
        self.globals
            .subcompositor
            .as_ref()
            .context("wl_subcompositor unavailable")?
            .get_subsurface(&surface, parent, queue, ());
        let nothing = compositor.create_region(queue, ());
        surface.set_input_region(Some(&nothing));
        nothing.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, OCCLUDER, OCCLUDER);
        surface.commit();
        Ok(())
    }

    fn run(&mut self, events: &mut EventQueue<Self>, queue: &QueueHandle<Self>) -> Result<()> {
        while !self.exit {
            events.blocking_dispatch(self)?;
            if let Some(error) = self.failure.take() {
                return Err(error);
            }
            self.apply_feedback(queue)?;
            self.maybe_install_constraint(queue);
            self.check_ready()?;
        }
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        let globals = &mut state.globals;
        match interface.as_str() {
            "wl_compositor" => {
                globals.compositor = Some(registry.bind(name, version.min(4), queue, ()));
            }
            "wl_subcompositor" => {
                globals.subcompositor = Some(registry.bind(name, 1, queue, ()));
            }
            "wl_shm" => globals.shm = Some(registry.bind(name, 1, queue, ())),
            "xdg_wm_base" => globals.shell = Some(registry.bind(name, 1, queue, ())),
            "wp_presentation" => globals.presentation = Some(registry.bind(name, 1, queue, ())),
            "wp_viewporter" => globals.viewporter = Some(registry.bind(name, 1, queue, ())),
            "zwp_relative_pointer_manager_v1" => {
                globals.relative_pointer_mgr = Some(registry.bind(name, 1, queue, ()));
            }
            "zwp_pointer_constraints_v1" => {
                globals.pointer_constraints = Some(registry.bind(name, 1, queue, ()));
            }
            "zwp_linux_dmabuf_v1" if version >= 4 => {
                globals.dmabuf = Some(registry.bind(name, 4, queue, ()));
            }
            "wl_output" => {
                let proxy = registry.bind(name, version.min(4), queue, ());
                globals.outputs.push(Output {
                    proxy,
                    name: None,
                    mode: None,
                    transform: None,
                });
            }
            "wl_seat" => {
                registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(5), queue, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Probe {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state
            .globals
            .outputs
            .iter_mut()
            .find(|output| output.proxy.id() == proxy.id())
        else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => output.name = Some(name),
            wl_output::Event::Geometry { transform, .. } => output.transform = Some(transform),
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => output.mode = Some((width, height)),
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Probe {
    #[expect(
        clippy::used_underscore_binding,
        reason = "the pointer objects only have to stay alive"
    )]
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        else {
            return;
        };
        if capabilities.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
            let pointer = seat.get_pointer(queue, ());
            if let Some(mgr) = state.globals.relative_pointer_mgr.as_ref() {
                state._relative_pointer = Some(mgr.get_relative_pointer(&pointer, queue, ()));
            }
            state.pointer = Some(pointer);
            state.maybe_install_constraint(queue);
        }
        if capabilities.contains(wl_seat::Capability::Keyboard) {
            seat.get_keyboard(queue, ());
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Probe {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let received_ns = monotonic_ns();
        match event {
            wl_pointer::Event::Enter { serial, .. } => {
                pointer.set_cursor(serial, None, 0, 0);
                state.pointer_entered = true;
            }
            wl_pointer::Event::Motion { .. } if state.args.mode == Mode::Confined => {
                state.record_sample(received_ns);
            }
            wl_pointer::Event::Button { .. } if state.args.mode == Mode::Button => {
                state.record_sample(received_ns);
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let received_ns = monotonic_ns();
        if matches!(
            event,
            zwp_relative_pointer_v1::Event::RelativeMotion { .. }
        ) && matches!(state.args.mode, Mode::Relative | Mode::Locked)
        {
            state.record_sample(received_ns);
        }
    }
}

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => {
                state.constraint_active = true;
                state.fail_on(emit(&json!({"event": "constraint", "state": "locked"})));
            }
            zwp_locked_pointer_v1::Event::Unlocked => {
                state.constraint_active = false;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_confined_pointer_v1::ZwpConfinedPointerV1, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1,
        event: zwp_confined_pointer_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_confined_pointer_v1::Event::Confined => {
                state.constraint_active = true;
                state.fail_on(emit(&json!({"event": "constraint", "state": "confined"})));
            }
            zwp_confined_pointer_v1::Event::Unconfined => {
                state.constraint_active = false;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let received_ns = monotonic_ns();
        match event {
            wl_keyboard::Event::Enter { .. } => {
                state.keyboard_entered = true;
            }
            wl_keyboard::Event::Key { .. } if state.args.mode == Mode::Key => {
                state.record_sample(received_ns);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.frame_pending = false;
            if state.args.active_frames && state.buffers.is_some() && !state.exit {
                let want_pres = !state.path_verified;
                let res = state.draw(queue, want_pres);
                state.fail_on(res);
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Probe {
    fn event(
        _: &mut Self,
        shell: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Close => state.exit = true,
            xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => {
                if let Some(window) = &mut state.window {
                    window.announced = Some((width, height));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Probe {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            if let Some(window) = &mut state.window
                && let Some((width, height)) = window.announced.take()
            {
                window.logical = Some((width, height));
                window.viewport.set_destination(width, height);
            }
            if state.buffers.is_some() {
                let res = state.draw(queue, true);
                state.fail_on(res);
            }
        }
    }
}

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::{Event, TrancheFlags};
        let feedback = &mut state.feedback;
        match event {
            Event::FormatTable { fd, size } => {
                match buffers::read_format_table(&File::from(fd), size) {
                    Ok(table) => feedback.table = table,
                    Err(error) => state.fail_on(Err(error)),
                }
            }
            Event::MainDevice { device } => {
                feedback.main_device = device.try_into().ok().map(u64::from_ne_bytes);
            }
            Event::TrancheFlags { flags } => {
                feedback.pending.scanout =
                    matches!(flags, WEnum::Value(flags) if flags.contains(TrancheFlags::Scanout));
            }
            Event::TrancheFormats { indices } => {
                feedback
                    .pending
                    .modifiers
                    .extend(buffers::tranche_modifiers(&feedback.table, &indices));
            }
            Event::TrancheDone => {
                let tranche = std::mem::take(&mut feedback.pending);
                feedback.tranches.push(tranche);
            }
            Event::Done => {
                let tranches = std::mem::take(&mut feedback.tranches);
                state.wanted = Preference::select(&tranches);
                if state.wanted.is_none() {
                    state.fail_on(Err(anyhow::anyhow!(
                        "compositor imports no XRGB8888 DMA-BUF"
                    )));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_presentation::WpPresentation, ()> for Probe {
    fn event(
        _: &mut Self,
        _: &wp_presentation::WpPresentation,
        _: wp_presentation::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation_feedback::Event::Presented {
            tv_sec_hi,
            tv_sec_lo,
            tv_nsec,
            flags,
            ..
        } = event
        {
            state.presented_count += 1;
            let raw_flags = u32::from(flags);
            let zero_copy = (raw_flags & 8) != 0;
            if zero_copy == (state.args.path == Path::Direct) {
                state.path_verified = true;
            }
            let ts = presented_ns(tv_sec_hi, tv_sec_lo, tv_nsec).unwrap_or(0);
            state.fail_on(emit(&json!({
                "event": "presented",
                "presented_ns": ts,
                "flags": raw_flags,
            })));
        }
    }
}

delegate_noop!(Probe: ignore wl_compositor::WlCompositor);
delegate_noop!(Probe: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Probe: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Probe: ignore wl_shm::WlShm);
delegate_noop!(Probe: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Probe: ignore wl_buffer::WlBuffer);
delegate_noop!(Probe: ignore wl_region::WlRegion);
delegate_noop!(Probe: ignore wl_surface::WlSurface);
delegate_noop!(Probe: ignore wp_viewporter::WpViewporter);
delegate_noop!(Probe: ignore wp_viewport::WpViewport);
delegate_noop!(Probe: ignore zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);
delegate_noop!(Probe: ignore zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1);
delegate_noop!(Probe: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);
delegate_noop!(Probe: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);

fn main() -> Result<()> {
    let args = Arguments::parse(std::env::args().skip(1))?;
    let connection = Connection::connect_to_env()?;
    let mut events = connection.new_event_queue();
    let queue = events.handle();
    connection.display().get_registry(&queue, ());
    let mut probe = Probe::new(connection, args);
    events.roundtrip(&mut probe)?;
    events.roundtrip(&mut probe)?;
    probe.open_window(&queue)?;
    probe.run(&mut events, &queue)
}
