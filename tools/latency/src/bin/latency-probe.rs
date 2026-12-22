//! A fixed-size SHM client that changes color on pointer movement and requests presentation feedback.
use anyhow::{Context, Result, ensure};
use floaters_latency::{COLORS, emit, monotonic_ns, shared_file};
use serde_json::json;
use std::{io::Write, os::fd::AsFd};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::{
    wp::presentation_time::client::{wp_presentation, wp_presentation_feedback},
    xdg::{
        decoration::zv1::client::{zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1},
        shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
    },
};

const WIDTH: i32 = 320;
const HEIGHT: i32 = 240;

#[derive(Clone, Copy)]
struct Response {
    token: usize,
    received_ns: u64,
    commit_requested_ns: u64,
}

#[derive(Default)]
struct Probe {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    decoration: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    presentation: Option<wp_presentation::WpPresentation>,
    surface: Option<wl_surface::WlSurface>,
    buffers: Vec<wl_buffer::WlBuffer>,
    token: usize,
    configured: bool,
    exit: bool,
    failure: Option<anyhow::Error>,
}

impl Probe {
    fn draw(&mut self, queue: &QueueHandle<Self>, received_ns: u64) -> Result<()> {
        let surface = self.surface.as_ref().context("probe surface")?;
        let buffer = self
            .buffers
            .get(self.token)
            .context("probe response buffer")?;
        let response = Response {
            token: self.token,
            received_ns,
            commit_requested_ns: monotonic_ns(),
        };
        if let Some(presentation) = &self.presentation {
            presentation.feedback(surface, queue, response);
        }
        surface.attach(Some(buffer), 0, 0);
        surface.damage(0, 0, WIDTH, HEIGHT);
        surface.commit();
        emit(&json!({"event":"committed", "token":response.token,
            "received_ns":received_ns, "commit_requested_ns":response.commit_requested_ns}))
    }

    fn create_buffers(&mut self, queue: &QueueHandle<Self>) -> Result<()> {
        let shm = self.shm.as_ref().context("wl_shm unavailable")?;
        let bytes = WIDTH * HEIGHT * 4;
        for color in COLORS {
            let mut file = shared_file(usize::try_from(bytes)?)?;
            let pixels: Vec<u8> =
                std::iter::repeat_n(color.to_ne_bytes(), usize::try_from(WIDTH * HEIGHT)?)
                    .flatten()
                    .collect();
            file.write_all(&pixels)?;
            let pool = shm.create_pool(file.as_fd(), bytes, queue, ());
            self.buffers.push(pool.create_buffer(
                0,
                WIDTH,
                HEIGHT,
                WIDTH * 4,
                wl_shm::Format::Xrgb8888,
                queue,
                (),
            ));
            pool.destroy();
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
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(4), queue, ()));
                }
                "wl_shm" => state.shm = Some(registry.bind(name, 1, queue, ())),
                "xdg_wm_base" => state.shell = Some(registry.bind(name, 1, queue, ())),
                "zxdg_decoration_manager_v1" => {
                    state.decoration = Some(registry.bind(name, 1, queue, ()));
                }
                "wp_presentation" => state.presentation = Some(registry.bind(name, 1, queue, ())),
                "wl_seat" => {
                    registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(5), queue, ());
                }
                _ => {}
            }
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
                if let Err(error) = emit(&json!({"event":"seat", "name":name})) {
                    state.failure = Some(error);
                }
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
        let position = match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                pointer.set_cursor(serial, None, 0, 0);
                Some((surface_x, surface_y))
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => Some((surface_x, surface_y)),
            _ => None,
        };
        if let Some((x, y)) = position.filter(|(x, y)| {
            (0.0..f64::from(WIDTH)).contains(x) && (0.0..f64::from(HEIGHT)).contains(y)
        }) {
            let token = usize::from(x >= f64::from(WIDTH) / 2.0);
            if state.configured && token != state.token {
                let received_ns = monotonic_ns();
                state.token = token;
                if let Err(error) = emit(&json!({"event":"input", "token":token,
                    "received_ns":received_ns, "x":x, "y":y}))
                .and_then(|()| state.draw(queue, received_ns))
                {
                    state.failure = Some(error);
                }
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
            state.configured = true;
            if let Err(error) = state.draw(queue, 0).and_then(|()| {
                emit(&json!({"event":"ready",
                "width":WIDTH,"height":HEIGHT,"presentation":state.presentation.is_some()}))
            }) {
                state.failure = Some(error);
            }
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
        if let xdg_toplevel::Event::Close = event {
            state.exit = true;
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
        if let wp_presentation::Event::ClockId { clk_id } = event {
            let result = emit(&json!({"event":"presentation_clock", "clock_id":clk_id}));
            state.failure = result.err();
            if clk_id != 1 {
                state.failure = Some(anyhow::anyhow!("presentation requires CLOCK_MONOTONIC"));
            }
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
            "commit_requested_ns":response.commit_requested_ns, "feedback_received_ns":monotonic_ns()});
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
                let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                let Some(timestamp) = seconds
                    .checked_mul(1_000_000_000)
                    .and_then(|seconds| seconds.checked_add(u64::from(tv_nsec)))
                else {
                    state.failure = Some(anyhow::anyhow!("presentation timestamp overflows"));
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
        if let Err(error) = emit(&record) {
            state.failure = Some(error);
        }
    }
}

delegate_noop!(Probe: ignore wl_compositor::WlCompositor);
delegate_noop!(Probe: ignore wl_shm::WlShm);
delegate_noop!(Probe: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Probe: ignore wl_buffer::WlBuffer);
delegate_noop!(Probe: ignore wl_surface::WlSurface);
delegate_noop!(Probe: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(Probe: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);

fn main() -> Result<()> {
    let connection = Connection::connect_to_env()?;
    let mut events = connection.new_event_queue();
    let queue = events.handle();
    connection.display().get_registry(&queue, ());
    let mut state = Probe::default();
    events.roundtrip(&mut state)?;
    ensure!(
        state.presentation.is_none() || state.failure.is_none(),
        "invalid presentation clock"
    );
    state.create_buffers(&queue)?;
    let surface = state
        .compositor
        .as_ref()
        .context("wl_compositor unavailable")?
        .create_surface(&queue, ());
    let xdg = state
        .shell
        .as_ref()
        .context("xdg_wm_base unavailable")?
        .get_xdg_surface(&surface, &queue, ());
    let toplevel = xdg.get_toplevel(&queue, ());
    toplevel.set_title("Floaters latency probe".into());
    toplevel.set_app_id("floaters.latency-probe".into());
    toplevel.set_min_size(WIDTH, HEIGHT);
    toplevel.set_max_size(WIDTH, HEIGHT);
    if let Some(manager) = &state.decoration {
        manager
            .get_toplevel_decoration(&toplevel, &queue, ())
            .set_mode(zxdg_toplevel_decoration_v1::Mode::ClientSide);
    }
    surface.commit();
    state.surface = Some(surface);
    while !state.exit {
        events.blocking_dispatch(&mut state)?;
        if let Some(error) = state.failure.take() {
            return Err(error);
        }
    }
    Ok(())
}
