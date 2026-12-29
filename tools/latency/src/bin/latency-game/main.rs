//! A fullscreen Vulkan client that draws as fast as a game with unlocked frame rate.
//!
//! It renders without waiting for the display, locks the pointer and reads relative motion, as a
//! shooter does. For every frame it records when it was committed, when the GPU finished it and
//! when it was shown, and for every motion when it arrived. `--path composited` adds a small
//! shared-memory subsurface that keeps the compositor from scanning the frames out directly.
//!
//! Prints `ready` once the pointer is locked and frames take the asked path, then measures for
//! `--seconds` and prints one `result` line. All times are `CLOCK_MONOTONIC` nanoseconds.
mod gpu;

use anyhow::{Context, Result, bail, ensure};
use floaters_latency::{emit, monotonic_ns, presented_ns, shared_file};
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::Write,
    os::fd::AsFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
    },
};
use wayland_protocols::{
    wp::{
        pointer_constraints::zv1::client::{zwp_locked_pointer_v1, zwp_pointer_constraints_v1},
        presentation_time::client::{wp_presentation, wp_presentation_feedback},
        relative_pointer::zv1::client::{zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1},
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

const TITLE: &str = "Floaters game probe";
/// Side of the subsurface that forces composition, in logical pixels.
const OCCLUDER: i32 = 16;
/// Frames shown on the asked path before the probe counts as warmed up.
const WARM_UP_FRAMES: usize = 60;

struct Arguments {
    direct: bool,
    output: Option<String>,
    game: gpu::Game,
    seconds: f64,
}

impl Arguments {
    fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Self> {
        let mut parsed = Self {
            direct: true,
            output: None,
            game: gpu::Game {
                mode: gpu::PresentMode::Mailbox,
                passes: 4,
                frame_time: None,
            },
            seconds: 5.0,
        };
        while let Some(argument) = arguments.next() {
            let mut value = || {
                arguments
                    .next()
                    .with_context(|| format!("{argument} needs a value"))
            };
            match argument.as_str() {
                "--path" => {
                    parsed.direct = match value()?.as_str() {
                        "direct" => true,
                        "composited" => false,
                        _ => bail!("--path needs direct or composited"),
                    };
                }
                "--present-mode" => parsed.game.mode = value()?.parse()?,
                "--passes" => parsed.game.passes = value()?.parse()?,
                "--fps" => {
                    let fps: f64 = value()?.parse()?;
                    ensure!((1.0..=10_000.0).contains(&fps), "--fps must be 1..=10000");
                    parsed.game.frame_time = Some(Duration::from_secs_f64(1.0 / fps));
                }
                "--output" => parsed.output = Some(value()?),
                "--seconds" => parsed.seconds = value()?.parse()?,
                _ => bail!(
                    "usage: latency-game [--path direct|composited] \
                     [--present-mode mailbox|immediate|fifo] [--passes N] [--fps N] \
                     [--output NAME] [--seconds S]"
                ),
            }
        }
        ensure!(
            (0.1..=600.0).contains(&parsed.seconds),
            "--seconds must be 0.1..=600"
        );
        Ok(parsed)
    }
}

#[derive(Default)]
struct Globals {
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    presentation: Option<wp_presentation::WpPresentation>,
    seat: Option<wl_seat::WlSeat>,
    relative_pointers: Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
    constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    outputs: Vec<(wl_output::WlOutput, Option<String>)>,
}

/// Names a frame in its presentation feedback.
struct FrameNumber(u64);

/// What became of a frame: when it was shown and whether a KMS plane showed it.
struct Shown {
    at_ns: u64,
    zero_copy: bool,
}

struct Probe {
    globals: Globals,
    size: Option<(u32, u32)>,
    configured: bool,
    locked: bool,
    closed: bool,
    shown: BTreeMap<u64, Shown>,
    /// Arrival and unaccelerated horizontal distance of every relative motion.
    motions: Vec<(u64, f64)>,
}

impl Probe {
    fn window(
        &self,
        arguments: &Arguments,
        queue: &QueueHandle<Self>,
    ) -> Result<wl_surface::WlSurface> {
        let globals = &self.globals;
        let compositor = globals.compositor.as_ref().context("no wl_compositor")?;
        let surface = compositor.create_surface(queue, ());
        // Opaque, so nothing behind the window has to be drawn.
        let everything = compositor.create_region(queue, ());
        everything.add(0, 0, i32::MAX, i32::MAX);
        surface.set_opaque_region(Some(&everything));
        everything.destroy();
        if !arguments.direct {
            self.add_occluder(compositor, &surface, queue)?;
        }
        let output = match &arguments.output {
            Some(wanted) => Some(
                globals
                    .outputs
                    .iter()
                    .find(|(_, name)| name.as_ref() == Some(wanted))
                    .with_context(|| format!("no output is named {wanted}"))?,
            ),
            None => globals.outputs.first(),
        };
        let toplevel = globals
            .shell
            .as_ref()
            .context("no xdg_wm_base")?
            .get_xdg_surface(&surface, queue, ())
            .get_toplevel(queue, ());
        toplevel.set_title(TITLE.into());
        toplevel.set_app_id("floaters.latency-game".into());
        toplevel.set_fullscreen(output.map(|(output, _)| output));
        let pointer = globals
            .seat
            .as_ref()
            .context("no wl_seat")?
            .get_pointer(queue, ());
        globals
            .relative_pointers
            .as_ref()
            .context("no zwp_relative_pointer_manager_v1")?
            .get_relative_pointer(&pointer, queue, ());
        globals
            .constraints
            .as_ref()
            .context("no zwp_pointer_constraints_v1")?
            .lock_pointer(
                &surface,
                &pointer,
                None,
                zwp_pointer_constraints_v1::Lifetime::Persistent,
                queue,
                (),
            );
        surface.commit();
        Ok(surface)
    }

    /// Puts a shared-memory subsurface in the corner, which no KMS plane can show.
    fn add_occluder(
        &self,
        compositor: &wl_compositor::WlCompositor,
        parent: &wl_surface::WlSurface,
        queue: &QueueHandle<Self>,
    ) -> Result<()> {
        let bytes = OCCLUDER * OCCLUDER * 4;
        let mut file = shared_file(usize::try_from(bytes)?)?;
        file.write_all(&vec![0x80; usize::try_from(bytes)?])?;
        let pool = self.globals.shm.as_ref().context("no wl_shm")?.create_pool(
            file.as_fd(),
            bytes,
            queue,
            (),
        );
        let format = wl_shm::Format::Xrgb8888;
        let buffer = pool.create_buffer(0, OCCLUDER, OCCLUDER, OCCLUDER * 4, format, queue, ());
        pool.destroy();
        let surface = compositor.create_surface(queue, ());
        self.globals
            .subcompositor
            .as_ref()
            .context("no wl_subcompositor")?
            .get_subsurface(&surface, parent, queue, ());
        let nothing = compositor.create_region(queue, ());
        surface.set_input_region(Some(&nothing));
        nothing.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, OCCLUDER, OCCLUDER);
        surface.commit();
        Ok(())
    }

    fn warmed_up(&self, direct: bool) -> bool {
        self.locked
            && self.shown.len() >= WARM_UP_FRAMES
            && self
                .shown
                .values()
                .rev()
                .take(WARM_UP_FRAMES)
                .all(|shown| shown.zero_copy == direct)
    }
}

/// Runs the game until `stop` and returns its frames.
fn play(
    connection: &Connection,
    surface: &wl_surface::WlSurface,
    presentation: &wp_presentation::WpPresentation,
    size: (u32, u32),
    game: &gpu::Game,
    queue: &QueueHandle<Probe>,
    stop: &AtomicBool,
) -> Result<Vec<gpu::Frame>> {
    let mut renderer = gpu::Renderer::new(connection, surface, size, game)?;
    let mut next_frame = std::time::Instant::now();
    let mut frames = Vec::new();
    for number in 0.. {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Some(frame_time) = game.frame_time {
            std::thread::sleep(next_frame.saturating_duration_since(std::time::Instant::now()));
            next_frame = (next_frame + frame_time).max(std::time::Instant::now());
        }
        frames.extend(renderer.draw(number, || {
            presentation.feedback(surface, queue, FrameNumber(number));
        })?);
    }
    frames.extend(renderer.finish()?);
    Ok(frames)
}

fn main() -> Result<()> {
    let arguments = Arguments::parse(std::env::args().skip(1))?;
    let connection = Connection::connect_to_env()?;
    let mut events = connection.new_event_queue();
    let queue = events.handle();
    connection.display().get_registry(&queue, ());
    let mut probe = Probe {
        globals: Globals::default(),
        size: None,
        configured: false,
        locked: false,
        closed: false,
        shown: BTreeMap::new(),
        motions: Vec::new(),
    };
    events.roundtrip(&mut probe)?;
    events.roundtrip(&mut probe)?;
    let surface = probe.window(&arguments, &queue)?;
    while !probe.configured {
        events.blocking_dispatch(&mut probe)?;
    }
    let size = probe.size.context("fullscreen window got no size")?;
    let presentation = probe
        .globals
        .presentation
        .clone()
        .context("no wp_presentation")?;

    let stop = Arc::new(AtomicBool::new(false));
    let (finished, frames) = mpsc::channel();
    let player = {
        let (connection, surface, queue) = (connection.clone(), surface.clone(), queue.clone());
        let (stop, game) = (Arc::clone(&stop), arguments.game);
        std::thread::Builder::new()
            .name("game".into())
            .spawn(move || {
                let result = play(
                    &connection,
                    &surface,
                    &presentation,
                    size,
                    &game,
                    &queue,
                    &stop,
                );
                // Wakes the event thread even if no more events arrive for this client.
                connection.display().sync(&queue, ());
                let _ = connection.flush();
                let _ = finished.send(result);
            })?
    };
    let mut measured: Option<u64> = None;
    let length = u64::try_from(Duration::from_secs_f64(arguments.seconds).as_nanos())?;
    let frames = loop {
        events.blocking_dispatch(&mut probe)?;
        if let Ok(frames) = frames.try_recv() {
            break frames?;
        }
        ensure!(!probe.closed, "the window was closed");
        match measured {
            None if probe.warmed_up(arguments.direct) => {
                emit(&json!({"event": "ready"}))?;
                measured = Some(monotonic_ns());
            }
            Some(since) if monotonic_ns() >= since + length => stop.store(true, Ordering::Relaxed),
            _ => {}
        }
    };
    player.join().expect("game thread");
    events.roundtrip(&mut probe)?;
    let since = measured.context("stopped before measuring")?;
    let measured_frames: Vec<_> = frames
        .iter()
        .filter(|frame| frame.committed_ns >= since)
        .map(|frame| {
            let shown = probe.shown.get(&frame.number);
            json!([
                frame.committed_ns,
                frame.ready_ns,
                shown.map(|shown| shown.at_ns),
                shown.map(|shown| shown.zero_copy)
            ])
        })
        .collect();
    emit(&json!({
        "event": "result",
        "from_ns": since,
        "to_ns": since + length,
        "frames": measured_frames,
        "motions": probe.motions,
    }))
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
            "wl_subcompositor" => globals.subcompositor = Some(registry.bind(name, 1, queue, ())),
            "wl_shm" => globals.shm = Some(registry.bind(name, 1, queue, ())),
            "xdg_wm_base" => globals.shell = Some(registry.bind(name, 1, queue, ())),
            "wp_presentation" => globals.presentation = Some(registry.bind(name, 1, queue, ())),
            "wl_seat" => globals.seat = Some(registry.bind(name, version.min(5), queue, ())),
            "zwp_relative_pointer_manager_v1" => {
                globals.relative_pointers = Some(registry.bind(name, 1, queue, ()));
            }
            "zwp_pointer_constraints_v1" => {
                globals.constraints = Some(registry.bind(name, 1, queue, ()));
            }
            "wl_output" => {
                let output = registry.bind(name, version.min(4), queue, ());
                globals.outputs.push((output, None));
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
        if let wl_output::Event::Name { name } = event
            && let Some((_, known)) = state
                .globals
                .outputs
                .iter_mut()
                .find(|(output, _)| output.id() == proxy.id())
        {
            *known = Some(name);
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Probe {
    fn event(
        _: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Enter { serial, .. } = event {
            pointer.set_cursor(serial, None, 0, 0);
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
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx_unaccel, .. } = event {
            state.motions.push((monotonic_ns(), dx_unaccel));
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
        state.locked = matches!(event, zwp_locked_pointer_v1::Event::Locked);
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
            xdg_toplevel::Event::Close => state.closed = true,
            xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => {
                state.size = u32::try_from(width).ok().zip(u32::try_from(height).ok());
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
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, FrameNumber> for Probe {
    fn event(
        state: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        frame: &FrameNumber,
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
            && let Some(at_ns) = presented_ns(tv_sec_hi, tv_sec_lo, tv_nsec)
        {
            let zero_copy = matches!(flags, WEnum::Value(flags)
                if flags.contains(wp_presentation_feedback::Kind::ZeroCopy));
            state.shown.insert(frame.0, Shown { at_ns, zero_copy });
        }
    }
}

delegate_noop!(Probe: ignore wayland_client::protocol::wl_callback::WlCallback);
delegate_noop!(Probe: ignore wl_compositor::WlCompositor);
delegate_noop!(Probe: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Probe: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Probe: ignore wl_shm::WlShm);
delegate_noop!(Probe: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Probe: ignore wl_buffer::WlBuffer);
delegate_noop!(Probe: ignore wl_region::WlRegion);
delegate_noop!(Probe: ignore wl_surface::WlSurface);
delegate_noop!(Probe: ignore wl_seat::WlSeat);
delegate_noop!(Probe: ignore wp_presentation::WpPresentation);
delegate_noop!(Probe: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);
delegate_noop!(Probe: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
