//! Opens many small windows for `tests/smoke/windows/many_windows.py`, over one or more connections.
//!
//! `window-crowd WINDOWS [CONNECTIONS] [WIDTHxHEIGHT] [--animate] [--dmabuf]` maps the windows,
//! spread evenly over the connections, one after another on each, and asks for server decorations.
//! Their sizes vary between half of `WIDTHxHEIGHT` and all of it, and every second one is opaque. With `--animate` every window
//! draws a new frame each time its last one was shown, and with `--dmabuf` the windows live in GPU
//! buffers instead of shared memory. Writes `mapped N` to standard output whenever another hundred
//! windows are mapped and after the last one. Closes the windows it is asked to close, and exits
//! once none is left.
use anyhow::{Context as _, Result, bail, ensure};
use smithay::backend::allocator::{
    Allocator as _, Buffer as _, Fourcc, Modifier,
    dmabuf::AsDmabuf as _,
    gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
};
use std::{
    fs::File,
    io::Write as _,
    os::fd::AsFd as _,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_pointer::WlPointer,
        wl_region::WlRegion,
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols::xdg::{
    decoration::zv1::client::{
        zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
        zxdg_toplevel_decoration_v1::{self, ZxdgToplevelDecorationV1},
    },
    shell::client::{
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    },
};

const USAGE: &str =
    "usage: window-crowd WINDOWS [CONNECTIONS] [WIDTHxHEIGHT] [--animate] [--dmabuf]";
/// How many different apps the windows claim to belong to.
const APPS: usize = 40;
const REPORT_EVERY: usize = 100;

/// The index of a window in [`Client::windows`].
#[derive(Clone, Copy)]
struct WindowIndex(usize);

/// One of a window's two buffers.
#[derive(Clone, Copy)]
struct BufferIndex {
    window: WindowIndex,
    buffer: usize,
}

struct Window {
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    decoration: ZxdgToplevelDecorationV1,
    buffers: [WlBuffer; 2],
    /// Whether the compositor still reads each buffer.
    busy: [bool; 2],
    mapped: bool,
    /// The last frame was shown while both buffers were busy.
    frame_due: bool,
}

/// Where the pixels of the windows live.
enum Memory {
    Shared(WlShm),
    /// DMA-BUFs, as GPU clients use.
    Gpu(ZwpLinuxDmabufV1, GbmAllocator<File>),
}

struct Client {
    compositor: WlCompositor,
    memory: Memory,
    shell: XdgWmBase,
    decorations: ZxdgDecorationManagerV1,
    animate: bool,
    /// Width and height of the largest window.
    size: (i32, i32),
    /// Windows by [`WindowIndex`], `None` once closed.
    windows: Vec<Option<Window>>,
    mapped: Arc<AtomicUsize>,
    total: usize,
}

impl Client {
    fn open(&mut self, number: usize, qh: &QueueHandle<Self>) -> Result<()> {
        let index = WindowIndex(self.windows.len());
        let surface = self.compositor.create_surface(qh, ());
        let xdg_surface = self.shell.get_xdg_surface(&surface, qh, index);
        let toplevel = xdg_surface.get_toplevel(qh, index);
        toplevel.set_title(format!("Crowd window {number}"));
        toplevel.set_app_id(format!("window-crowd-{}", number % APPS));
        let decoration = self.decorations.get_toplevel_decoration(&toplevel, qh, ());
        decoration.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        let buffers = self.buffers(index, number, qh)?;
        // Every second window is opaque and says so, as most programs do.
        if number.is_multiple_of(2) {
            let region = self.compositor.create_region(qh, ());
            region.add(0, 0, i32::MAX, i32::MAX);
            surface.set_opaque_region(Some(&region));
            region.destroy();
        }
        surface.commit();
        self.windows.push(Some(Window {
            surface,
            xdg_surface,
            toplevel,
            decoration,
            buffers,
            busy: [false; 2],
            mapped: false,
            frame_due: false,
        }));
        Ok(())
    }

    /// Two buffers in slightly different shades of a colour that depends on `number`.
    fn buffers(
        &mut self,
        window: WindowIndex,
        number: usize,
        qh: &QueueHandle<Self>,
    ) -> Result<[WlBuffer; 2]> {
        let shade = |step: usize| u8::try_from(number * step % 200).expect("below 200");
        let pixel = |buffer: u8| [shade(37) + buffer * 40, shade(59), shade(83), 255];
        let indices = [0, 1].map(|buffer| BufferIndex { window, buffer });
        let pixels = [pixel(0), pixel(1)];
        let size = varied(self.size, number);
        match &mut self.memory {
            Memory::Shared(shm) => shared_buffers(shm, size, pixels, indices, qh),
            Memory::Gpu(dmabuf, allocator) => Ok([
                gpu_buffer(dmabuf, allocator, size, pixels[0], indices[0], qh)?,
                gpu_buffer(dmabuf, allocator, size, pixels[1], indices[1], qh)?,
            ]),
        }
    }

    fn window(&mut self, index: WindowIndex) -> Option<&mut Window> {
        self.windows.get_mut(index.0)?.as_mut()
    }

    fn draw(&mut self, index: WindowIndex, qh: &QueueHandle<Self>) {
        let animate = self.animate;
        let Some(window) = self.window(index) else {
            return;
        };
        let Some(buffer) = window.busy.iter().position(|busy| !busy) else {
            window.frame_due = true;
            return;
        };
        window.frame_due = false;
        window.busy[buffer] = true;
        if animate {
            window.surface.frame(qh, index);
        }
        window.surface.attach(Some(&window.buffers[buffer]), 0, 0);
        window.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        window.surface.commit();
        if !window.mapped {
            window.mapped = true;
            let mapped = self.mapped.fetch_add(1, Ordering::Relaxed) + 1;
            if mapped.is_multiple_of(REPORT_EVERY) || mapped == self.total {
                let mut out = std::io::stdout().lock();
                // The test that reads this may be gone already.
                let _ = writeln!(out, "mapped {mapped}").and_then(|()| out.flush());
            }
        }
    }

    fn close(&mut self, index: WindowIndex) {
        if let Some(window) = self.windows.get_mut(index.0).and_then(Option::take) {
            window.decoration.destroy();
            window.toplevel.destroy();
            window.xdg_surface.destroy();
            window.surface.destroy();
            for buffer in window.buffers {
                buffer.destroy();
            }
        }
    }
}

/// The size of window `number`, between half of `largest` and all of it. Windows of one size would
/// open on the same few spots and hide each other exactly, which no real desktop does.
fn varied((width, height): (i32, i32), number: usize) -> (i32, i32) {
    let shrunk = |length: i32, step: usize| {
        let spread = usize::try_from(length / 2)
            .expect("a positive length")
            .max(1);
        length - i32::try_from(number * step % spread).expect("below the length")
    };
    (shrunk(width, 37), shrunk(height, 23))
}

fn shared_buffers(
    shm: &WlShm,
    (width, height): (i32, i32),
    pixels: [[u8; 4]; 2],
    indices: [BufferIndex; 2],
    qh: &QueueHandle<Client>,
) -> Result<[WlBuffer; 2]> {
    let mut file = File::from(rustix::fs::memfd_create(
        c"window-crowd",
        rustix::fs::MemfdFlags::CLOEXEC,
    )?);
    for pixel in pixels {
        file.write_all(&pixel.repeat(usize::try_from(width * height)?))?;
    }
    let length = width * height * 4;
    let pool = shm.create_pool(file.as_fd(), length * 2, qh, ());
    let buffers = [(0, indices[0]), (length, indices[1])].map(|(offset, index)| {
        let format = wl_shm::Format::Xrgb8888;
        pool.create_buffer(offset, width, height, width * 4, format, qh, index)
    });
    pool.destroy();
    Ok(buffers)
}

fn gpu_buffer(
    dmabuf: &ZwpLinuxDmabufV1,
    allocator: &mut GbmAllocator<File>,
    (width, height): (i32, i32),
    pixel: [u8; 4],
    index: BufferIndex,
    qh: &QueueHandle<Client>,
) -> Result<WlBuffer> {
    let (w, h) = (u32::try_from(width)?, u32::try_from(height)?);
    let mut buffer = allocator
        .create_buffer(w, h, Fourcc::Xrgb8888, &[Modifier::Linear])
        .context("allocate a GPU buffer")?;
    buffer.map_mut(0, 0, w, h, |mapping| {
        for bytes in mapping.buffer_mut().as_chunks_mut::<4>().0 {
            *bytes = pixel;
        }
    })?;
    let exported = buffer.export()?;
    let params = dmabuf.create_params(qh, ());
    let plane = exported.handles().next().context("no plane")?;
    let stride = exported.strides().next().context("no stride")?;
    let modifier = u64::from(exported.format().modifier);
    let [high, low] = [modifier >> 32, modifier & 0xffff_ffff]
        .map(|half| u32::try_from(half).expect("half of 64 bits"));
    params.add(plane, 0, 0, stride, high, low);
    let flags = zwp_linux_buffer_params_v1::Flags::empty();
    let format = Fourcc::Xrgb8888 as u32;
    let buffer = params.create_immed(width, height, format, flags, qh, index);
    params.destroy();
    Ok(buffer)
}

/// The first render node, which the headless compositor uses too.
fn render_node() -> Result<File> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.to_string_lossy().contains("renderD"))
        .collect();
    nodes.sort();
    let node = nodes.first().context("no render node")?;
    Ok(File::options().read(true).write(true).open(node)?)
}

impl Dispatch<XdgWmBase, ()> for Client {
    fn event(
        _: &mut Self,
        shell: &XdgWmBase,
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

impl Dispatch<XdgSurface, WindowIndex> for Client {
    fn event(
        client: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        index: &WindowIndex,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            if client.window(*index).is_some_and(|window| !window.mapped) {
                client.draw(*index, qh);
            }
        }
    }
}

impl Dispatch<XdgToplevel, WindowIndex> for Client {
    fn event(
        client: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        index: &WindowIndex,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, xdg_toplevel::Event::Close) {
            client.close(*index);
        }
    }
}

impl Dispatch<WlCallback, WindowIndex> for Client {
    fn event(
        client: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        index: &WindowIndex,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            client.draw(*index, qh);
        }
    }
}

impl Dispatch<WlBuffer, BufferIndex> for Client {
    fn event(
        client: &mut Self,
        _: &WlBuffer,
        event: wl_buffer::Event,
        index: &BufferIndex,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release)
            && let Some(window) = client.window(index.window)
        {
            window.busy[index.buffer] = false;
            if window.frame_due {
                client.draw(index.window, qh);
            }
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Client {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Client: WlCompositor);
delegate_noop!(Client: WlShmPool);
delegate_noop!(Client: WlRegion);
delegate_noop!(Client: ZxdgDecorationManagerV1);
delegate_noop!(Client: ignore ZxdgToplevelDecorationV1);
delegate_noop!(Client: ignore WlShm);
delegate_noop!(Client: ignore ZwpLinuxDmabufV1);
delegate_noop!(Client: ZwpLinuxBufferParamsV1);
delegate_noop!(Client: ignore WlSurface);
delegate_noop!(Client: ignore WlSeat);
delegate_noop!(Client: ignore WlPointer);

/// Opens the windows with these `numbers` on a connection of their own and serves them until all
/// are closed.
fn run(
    numbers: impl Iterator<Item = usize>,
    options: Options,
    mapped: Arc<AtomicUsize>,
) -> Result<()> {
    let connection = Connection::connect_to_env().context("connect to the compositor")?;
    let (globals, mut queue) = registry_queue_init::<Client>(&connection)?;
    let qh = queue.handle();
    // Only so that events arrive like they do for an ordinary program.
    globals
        .bind::<WlSeat, _, _>(&qh, 1..=1, ())?
        .get_pointer(&qh, ());
    let mut client = Client {
        compositor: globals.bind(&qh, 4..=5, ())?,
        memory: if options.dmabuf {
            let device = GbmDevice::new(render_node()?).context("open the GPU")?;
            let allocator = GbmAllocator::new(device, GbmBufferFlags::RENDERING);
            Memory::Gpu(globals.bind(&qh, 3..=3, ())?, allocator)
        } else {
            Memory::Shared(globals.bind(&qh, 1..=1, ())?)
        },
        shell: globals.bind(&qh, 1..=1, ())?,
        decorations: globals.bind(&qh, 1..=1, ())?,
        animate: options.animate,
        size: options.size,
        windows: Vec::new(),
        mapped,
        total: options.windows,
    };
    for number in numbers {
        client.open(number, &qh)?;
        queue.roundtrip(&mut client)?;
    }
    while client.windows.iter().any(Option::is_some) {
        queue.blocking_dispatch(&mut client)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Options {
    windows: usize,
    connections: usize,
    size: (i32, i32),
    animate: bool,
    dmabuf: bool,
}

impl Options {
    fn parse(arguments: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Self {
            windows: 0,
            connections: 1,
            size: (320, 200),
            animate: false,
            dmabuf: false,
        };
        let mut counts = Vec::new();
        for argument in arguments {
            if argument == "--animate" {
                options.animate = true;
            } else if argument == "--dmabuf" {
                options.dmabuf = true;
            } else if let Some((width, height)) = argument.split_once('x') {
                options.size = (width.parse()?, height.parse()?);
            } else {
                counts.push(argument.parse::<usize>().context("parse a count")?);
            }
        }
        match counts[..] {
            [windows] => options.windows = windows,
            [windows, connections] => {
                (options.windows, options.connections) = (windows, connections);
            }
            _ => bail!("{USAGE}"),
        }
        let sizes = 1..=4096;
        ensure!(
            options.windows > 0
                && options.connections > 0
                && sizes.contains(&options.size.0)
                && sizes.contains(&options.size.1),
            "{USAGE}"
        );
        Ok(options)
    }
}

fn main() -> Result<()> {
    let options = Options::parse(std::env::args().skip(1))?;
    let mapped = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = (0..options.connections)
        .map(|first| {
            let mapped = Arc::clone(&mapped);
            let numbers = (first..options.windows).step_by(options.connections);
            std::thread::spawn(move || run(numbers, options, mapped))
        })
        .collect();
    for thread in threads {
        thread
            .join()
            .map_err(|_| anyhow::anyhow!("a connection's thread panicked"))??;
    }
    Ok(())
}
