//! Lock client for `tests/smoke/session/session_lock.py`: covers every output with a plain green
//! surface and unlocks when Enter is pressed. It has no password and is for tests only.
//!
//! Writes one line per event to standard output: `pid N`, `locked`, `finished`,
//! `configure WxH`, `key CODE` and `unlocked`. Exits with status 3 after `finished`.
use anyhow::{Context as _, Result};
use std::{collections::HashMap, io::Write as _, os::fd::AsFd as _};
use wayland_client::{
    Connection, Dispatch, Proxy as _, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_output::WlOutput,
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1,
    ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
    ext_session_lock_v1::{self, ExtSessionLockV1},
};

const KEY_ENTER: u32 = 28;
/// BGRA.
const GREEN: [u8; 4] = [0, 160, 0, 255];

struct Client {
    compositor: WlCompositor,
    shm: WlShm,
    lock: ExtSessionLockV1,
    surfaces: HashMap<u32, (WlSurface, ExtSessionLockSurfaceV1)>,
    unlock: bool,
    finished: bool,
}

fn report(line: std::fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    // The test that reads this may be gone already.
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

impl Client {
    fn cover(&mut self, registry: &WlRegistry, name: u32, qh: &QueueHandle<Self>) {
        let output: WlOutput = registry.bind(name, 1, qh, ());
        let surface = self.compositor.create_surface(qh, ());
        let role = self
            .lock
            .get_lock_surface(&surface, &output, qh, surface.clone());
        self.surfaces.insert(name, (surface, role));
    }

    fn draw(
        &self,
        surface: &WlSurface,
        width: u32,
        height: u32,
        qh: &QueueHandle<Self>,
    ) -> Result<()> {
        let pixels = GREEN.repeat(usize::try_from(u64::from(width) * u64::from(height))?);
        let mut file = std::fs::File::from(rustix::fs::memfd_create(
            c"session-lock-client",
            rustix::fs::MemfdFlags::CLOEXEC,
        )?);
        file.write_all(&pixels)?;
        let (w, h) = (i32::try_from(width)?, i32::try_from(height)?);
        let pool = self
            .shm
            .create_pool(file.as_fd(), i32::try_from(pixels.len())?, qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, ());
        pool.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
        Ok(())
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Client {
    fn event(
        client: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == WlOutput::interface().name => client.cover(registry, name, qh),
            wl_registry::Event::GlobalRemove { name } => {
                if let Some((surface, role)) = client.surfaces.remove(&name) {
                    role.destroy();
                    surface.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtSessionLockV1, ()> for Client {
    fn event(
        client: &mut Self,
        _: &ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => report(format_args!("locked")),
            ext_session_lock_v1::Event::Finished => {
                report(format_args!("finished"));
                client.finished = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, WlSurface> for Client {
    fn event(
        client: &mut Self,
        role: &ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        surface: &WlSurface,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        else {
            return;
        };
        report(format_args!("configure {width}x{height}"));
        role.ack_configure(serial);
        if let Err(error) = client.draw(surface, width, height, qh) {
            report(format_args!("error {error:#}"));
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Client {
    fn event(
        client: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
        {
            report(format_args!("key {key}"));
            client.unlock |= key == KEY_ENTER;
        }
    }
}

delegate_noop!(Client: WlCompositor);
delegate_noop!(Client: ExtSessionLockManagerV1);
delegate_noop!(Client: WlShmPool);
delegate_noop!(Client: ignore WlShm);
delegate_noop!(Client: ignore WlSeat);
delegate_noop!(Client: ignore WlOutput);
delegate_noop!(Client: ignore WlBuffer);
delegate_noop!(Client: ignore WlSurface);

fn main() -> Result<()> {
    report(format_args!("pid {}", std::process::id()));
    let connection = Connection::connect_to_env().context("connect to the compositor")?;
    let (globals, mut queue) = registry_queue_init::<Client>(&connection)?;
    let qh = queue.handle();
    let manager: ExtSessionLockManagerV1 = globals.bind(&qh, 1..=1, ())?;
    let seat: WlSeat = globals.bind(&qh, 1..=5, ())?;
    let mut client = Client {
        compositor: globals.bind(&qh, 4..=5, ())?,
        shm: globals.bind(&qh, 1..=1, ())?,
        lock: manager.lock(&qh, ()),
        surfaces: HashMap::new(),
        unlock: false,
        finished: false,
    };
    let _keyboard = seat.get_keyboard(&qh, ());
    for global in globals.contents().clone_list() {
        if global.interface == WlOutput::interface().name {
            client.cover(globals.registry(), global.name, &qh);
        }
    }
    while !client.unlock && !client.finished {
        queue.blocking_dispatch(&mut client)?;
    }
    if client.finished {
        std::process::exit(3);
    }
    client.lock.unlock_and_destroy();
    queue.roundtrip(&mut client)?;
    report(format_args!("unlocked"));
    Ok(())
}
