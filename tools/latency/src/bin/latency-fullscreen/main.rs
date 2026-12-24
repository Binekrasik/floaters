//! A fullscreen DMA-BUF client that answers pointer movement with one prepared buffer.
//!
//! The probe covers one output at its native mode and shows one of two solid colors, chosen by the
//! half of the window the pointer is in. Crossing the middle commits the other buffer at once and
//! requests presentation feedback for that commit. The feedback's `zero_copy` flag says whether a
//! KMS plane showed the buffer or the compositor copied it.
//!
//! `--path direct` leaves the buffer alone on the output, so it qualifies for direct scanout.
//! `--path composited` adds a small shared-memory subsurface on top. KMS can't show that one, so
//! the same client and buffers take the composition path instead.
//!
//! Every event is one JSON line on standard output, with `CLOCK_MONOTONIC` times.
mod buffers;

use anyhow::{Context, Result, bail, ensure};
use buffers::{Preference, ResponseAllocator, Tranche};
use floaters_latency::{emit, monotonic_ns, presented_ns, shared_file};
use serde_json::json;
use smithay::backend::allocator::{Buffer, dmabuf::Dmabuf};
use std::{fs::File, io::Write, os::fd::AsFd};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
    },
};
use wayland_protocols::{
    wp::{
        linux_dmabuf::zv1::client::{
            zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
        },
        presentation_time::client::{wp_presentation, wp_presentation_feedback},
        viewporter::client::{wp_viewport, wp_viewporter},
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

const TITLE: &str = "Floaters fullscreen latency probe";
/// Side of the subsurface that forces composition, in logical pixels.
const OCCLUDER: i32 = 16;
/// Feedback normally changes once, when the compositor first tries the buffer on a plane.
const MAX_ALLOCATIONS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Path {
    Direct,
    Composited,
}

struct Arguments {
    path: Path,
    output: Option<String>,
}

impl Arguments {
    fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Self> {
        let mut path = None;
        let mut output = None;
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--path" => {
                    path = Some(match arguments.next().as_deref() {
                        Some("direct") => Path::Direct,
                        Some("composited") => Path::Composited,
                        _ => bail!("--path needs direct or composited"),
                    });
                }
                "--output" => {
                    output = Some(
                        arguments
                            .next()
                            .context("--output needs a connector name")?,
                    );
                }
                _ => bail!("usage: latency-fullscreen --path direct|composited [--output NAME]"),
            }
        }
        Ok(Self {
            path: path.context("--path is required")?,
            output,
        })
    }
}

/// Identifies one commit in its presentation feedback. `received_ns` is 0 for commits that no
/// input caused.
#[derive(Clone, Copy)]
struct Response {
    token: usize,
    received_ns: u64,
    commit_requested_ns: u64,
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
    outputs: Vec<Output>,
}

/// DMA-BUF feedback being received; `tranches` is complete at each `done`.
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
    /// Buffer size: the output's mode, whatever its scale.
    pixels: (i32, i32),
    /// Surface size announced by a configure sequence that hasn't ended yet.
    announced: Option<(i32, i32)>,
    /// Surface size from the latest acknowledged configure. Nothing is drawn before the first.
    logical: Option<(i32, i32)>,
}

struct Probe {
    connection: Connection,
    globals: Globals,
    window: Option<Window>,
    feedback: Feedback,
    allocator: Option<ResponseAllocator>,
    preference: Option<Preference>,
    /// Preference that the next loop iteration should allocate for.
    wanted: Option<Preference>,
    allocations: usize,
    /// Current buffers, indexed by token.
    buffers: Option<[wl_buffer::WlBuffer; 2]>,
    token: usize,
    exit: bool,
    failure: Option<anyhow::Error>,
}

impl Probe {
    fn new(connection: Connection) -> Self {
        Self {
            connection,
            globals: Globals::default(),
            window: None,
            feedback: Feedback::default(),
            allocator: None,
            preference: None,
            wanted: None,
            allocations: 0,
            buffers: None,
            token: 0,
            exit: false,
            failure: None,
        }
    }

    fn fail_on(&mut self, result: Result<()>) {
        if let Err(error) = result {
            self.failure.get_or_insert(error);
        }
    }

    /// Commits the current token's buffer and sends it before any logging.
    ///
    /// The buffer may still be held by the compositor. Its content never changes, so showing it
    /// again is safe.
    fn draw(&mut self, queue: &QueueHandle<Self>, received_ns: u64) -> Result<()> {
        let window = self.window.as_ref().context("probe window")?;
        let buffers = self.buffers.as_ref().context("probe buffers")?;
        let presentation = self
            .globals
            .presentation
            .as_ref()
            .context("wp_presentation unavailable")?;
        let response = Response {
            token: self.token,
            received_ns,
            commit_requested_ns: monotonic_ns(),
        };
        presentation.feedback(&window.surface, queue, response);
        window.surface.attach(Some(&buffers[self.token]), 0, 0);
        window
            .surface
            .damage_buffer(0, 0, window.pixels.0, window.pixels.1);
        window.surface.commit();
        self.connection.flush().context("send probe commit")?;
        emit(&json!({"event":"committed", "token":response.token,
            "received_ns":received_ns, "commit_requested_ns":response.commit_requested_ns}))
    }

    /// Allocates buffers for new feedback once the window has a size, and shows them.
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
        let modifier = buffers::modifier(&dmabufs[0]);
        let [first, second] = &dmabufs;
        // The compositor keeps the old buffers' memory until it stops showing them.
        let previous = self
            .buffers
            .replace([self.import(first, queue)?, self.import(second, queue)?]);
        emit(
            &json!({"event":"buffers", "width":pixels.0, "height":pixels.1, "format":"XR24",
            "modifier":format!("{modifier:#018x}"), "scanout_tranche":preference.scanout}),
        )?;
        self.preference = Some(preference);
        self.draw(queue, 0)?;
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

    /// The requested output, or the only one.
    fn choose_output(&self, name: Option<&str>) -> Result<&Output> {
        let outputs = &self.globals.outputs;
        let Some(name) = name else {
            let [output] = outputs.as_slice() else {
                bail!("{} outputs; choose one with --output", outputs.len());
            };
            return Ok(output);
        };
        outputs
            .iter()
            .find(|output| output.name.as_deref() == Some(name))
            .with_context(|| format!("no output is named {name}"))
    }

    fn open_window(&mut self, arguments: &Arguments, queue: &QueueHandle<Self>) -> Result<()> {
        let output = self.choose_output(arguments.output.as_deref())?;
        ensure!(
            output.transform == Some(WEnum::Value(wl_output::Transform::Normal)),
            "a rotated output is always composited; use an unrotated one"
        );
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
        if arguments.path == Path::Composited {
            self.add_occluder(compositor, &surface, queue)?;
        }
        let xdg = globals
            .shell
            .as_ref()
            .context("xdg_wm_base unavailable")?
            .get_xdg_surface(&surface, queue, ());
        let toplevel = xdg.get_toplevel(queue, ());
        toplevel.set_title(TITLE.into());
        toplevel.set_app_id("floaters.latency-fullscreen".into());
        toplevel.set_fullscreen(Some(&output.proxy));
        surface.commit();
        self.window = Some(Window {
            surface,
            viewport,
            pixels,
            announced: None,
            logical: None,
        });
        Ok(())
    }

    /// Puts a shared-memory subsurface in the corner, which no KMS plane can show. It takes no
    /// input, and its content is applied by the first commit of `parent`.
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

    /// Answers a pointer position if it is on the other half of the window.
    fn pointer_at(&mut self, x: f64, queue: &QueueHandle<Self>) -> Result<()> {
        let received_ns = monotonic_ns();
        let Some((width, _)) = self.window.as_ref().and_then(|window| window.logical) else {
            return Ok(());
        };
        let token = usize::from(x >= f64::from(width) / 2.0);
        if self.buffers.is_none() || token == self.token {
            return Ok(());
        }
        self.token = token;
        self.draw(queue, received_ns)
    }

    fn run(&mut self, events: &mut EventQueue<Self>, queue: &QueueHandle<Self>) -> Result<()> {
        while !self.exit {
            events.blocking_dispatch(self)?;
            if let Some(error) = self.failure.take() {
                return Err(error);
            }
            self.apply_feedback(queue)?;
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
            // Version 4 introduced per-surface feedback.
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
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(capabilities),
            } if capabilities.contains(wl_seat::Capability::Pointer) => {
                seat.get_pointer(queue, ());
            }
            wl_seat::Event::Name { name } => {
                state.fail_on(emit(&json!({"event":"seat", "name":name})));
            }
            _ => {}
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
        queue: &QueueHandle<Self>,
    ) {
        let x = match event {
            wl_pointer::Event::Enter {
                serial, surface_x, ..
            } => {
                // Hidden like a game's, so no cursor plane or cursor composition is involved.
                pointer.set_cursor(serial, None, 0, 0);
                surface_x
            }
            wl_pointer::Event::Motion { surface_x, .. } => surface_x,
            _ => return,
        };
        let result = state.pointer_at(x, queue);
        state.fail_on(result);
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
                let result = state.draw(queue, 0);
                state.fail_on(result);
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
        state: &mut Self,
        _: &wp_presentation::WpPresentation,
        event: wp_presentation::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event
            && clk_id != 1
        {
            state.fail_on(Err(anyhow::anyhow!(
                "presentation requires CLOCK_MONOTONIC"
            )));
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, Response> for Probe {
    fn event(
        state: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        response: &Response,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut record = json!({"token":response.token, "received_ns":response.received_ns,
            "commit_requested_ns":response.commit_requested_ns});
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                seq_hi,
                seq_lo,
                flags,
            } => {
                let Some(timestamp) = presented_ns(tv_sec_hi, tv_sec_lo, tv_nsec) else {
                    state.fail_on(Err(anyhow::anyhow!("presentation timestamp overflows")));
                    return;
                };
                record["event"] = json!("presented");
                record["presented_ns"] = json!(timestamp);
                record["refresh_ns"] = json!(refresh);
                record["sequence"] = json!((u64::from(seq_hi) << 32) | u64::from(seq_lo));
                record["flags"] = json!(u32::from(flags));
            }
            wp_presentation_feedback::Event::Discarded => record["event"] = json!("discarded"),
            _ => return,
        }
        state.fail_on(emit(&record));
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

fn main() -> Result<()> {
    let arguments = Arguments::parse(std::env::args().skip(1))?;
    let connection = Connection::connect_to_env()?;
    let mut events = connection.new_event_queue();
    let queue = events.handle();
    connection.display().get_registry(&queue, ());
    let mut probe = Probe::new(connection);
    // The first roundtrip lists the globals, the second delivers the outputs' modes and names.
    events.roundtrip(&mut probe)?;
    events.roundtrip(&mut probe)?;
    probe.open_window(&arguments, &queue)?;
    probe.run(&mut events, &queue)
}
