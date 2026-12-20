//! `wlr-screencopy-unstable-v1` verification client for Floaters.
//!
//! Captures the output named by `--output` into SHM buffers and prints one JSON line per frame.
//! `--region X,Y,W,H` captures part of it, `--damage` waits for changes between frames,
//! `--cursor` paints the pointer, `--frames N` repeats, `--duration SECONDS` stops repeating and
//! `--save PATH` writes the last of N frames as a PPM image in buffer orientation.
use anyhow::{Context as _, Result, bail, ensure};
use std::{
    io::Write as _,
    os::{fd::AsFd as _, unix::fs::FileExt as _},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::{self, WlOutput},
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self as frame, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

#[derive(Default)]
struct State {
    outputs: Vec<(WlOutput, String)>,
    /// Format, width, height and stride.
    buffer: Option<(wl_shm::Format, u32, u32, u32)>,
    dmabuf: Option<(u32, u32, u32)>,
    announced: bool,
    damage: Vec<[u32; 4]>,
    flags: bool,
    ready: Option<u64>,
    failed: bool,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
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

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.outputs.push((output.clone(), name));
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: frame::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                state.buffer = format
                    .into_result()
                    .ok()
                    .map(|format| (format, width, height, stride));
            }
            frame::Event::LinuxDmabuf {
                format,
                width,
                height,
            } => state.dmabuf = Some((format, width, height)),
            frame::Event::BufferDone => state.announced = true,
            frame::Event::Flags { .. } => state.flags = true,
            frame::Event::Damage {
                x,
                y,
                width,
                height,
            } => state.damage.push([x, y, width, height]),
            frame::Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                state.ready = Some(seconds * 1_000_000_000 + u64::from(tv_nsec));
            }
            frame::Event::Failed => state.failed = true,
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ZwlrScreencopyManagerV1);

struct Options {
    output: Option<String>,
    region: Option<[i32; 4]>,
    damage: bool,
    cursor: bool,
    frames: u32,
    duration: Option<f64>,
    save: Option<String>,
}

fn options() -> Result<Options> {
    let mut options = Options {
        output: None,
        region: None,
        damage: false,
        cursor: false,
        frames: 1,
        duration: None,
        save: None,
    };
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let mut value = || {
            arguments
                .next()
                .with_context(|| format!("{argument} needs a value"))
        };
        match argument.as_str() {
            "--output" => options.output = Some(value()?),
            "--region" => {
                let numbers = value()?
                    .split(',')
                    .map(str::parse)
                    .collect::<Result<Vec<i32>, _>>()?;
                options.region = Some(
                    numbers
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("--region needs X,Y,W,H"))?,
                );
            }
            "--damage" => options.damage = true,
            "--cursor" => options.cursor = true,
            "--frames" => options.frames = value()?.parse()?,
            "--duration" => options.duration = Some(value()?.parse()?),
            "--save" => options.save = Some(value()?),
            _ => bail!("unknown argument {argument:?}"),
        }
    }
    Ok(options)
}

#[expect(
    clippy::too_many_lines,
    reason = "self-contained CLI verification example"
)]
fn main() -> Result<()> {
    let options = options()?;
    let connection = Connection::connect_to_env().context("connect to WAYLAND_DISPLAY")?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
    let handle = queue.handle();
    let shm: WlShm = globals.bind(&handle, 1..=1, ())?;
    let manager: ZwlrScreencopyManagerV1 = globals.bind(&handle, 3..=3, ())?;
    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            globals
                .registry()
                .bind::<WlOutput, _, _>(global.name, 4, &handle, ());
        }
    }
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    let output = state
        .outputs
        .iter()
        .find(|(_, name)| options.output.as_ref().is_none_or(|wanted| wanted == name))
        .context("no such output")?
        .0
        .clone();

    let mut target: Option<(std::fs::File, WlBuffer)> = None;
    let started = std::time::Instant::now();
    for index in 0..options.frames {
        if options
            .duration
            .is_some_and(|limit| started.elapsed().as_secs_f64() > limit)
        {
            break;
        }
        (state.announced, state.flags, state.ready) = (false, false, None);
        state.damage.clear();
        let cursor = i32::from(options.cursor);
        let frame = match options.region {
            None => manager.capture_output(cursor, &output, &handle, ()),
            Some([x, y, width, height]) => {
                manager.capture_output_region(cursor, &output, x, y, width, height, &handle, ())
            }
        };
        while !state.announced && !state.failed {
            queue.blocking_dispatch(&mut state)?;
        }
        ensure!(!state.failed, "the frame failed before its copy");
        let (format, width, height, stride) = state.buffer.context("no SHM buffer announced")?;
        if target.is_none() {
            let size = stride * height;
            let file = std::fs::File::from(rustix::fs::memfd_create(
                c"wlr-screencopy",
                rustix::fs::MemfdFlags::CLOEXEC,
            )?);
            file.set_len(u64::from(size))?;
            let pool = shm.create_pool(file.as_fd(), i32::try_from(size)?, &handle, ());
            let buffer = pool.create_buffer(
                0,
                i32::try_from(width)?,
                i32::try_from(height)?,
                i32::try_from(stride)?,
                format,
                &handle,
                (),
            );
            target = Some((file, buffer));
        }
        let (file, buffer) = target.as_ref().context("created above")?;
        if options.damage {
            frame.copy_with_damage(buffer);
        } else {
            frame.copy(buffer);
        }
        while state.ready.is_none() && !state.failed {
            queue.blocking_dispatch(&mut state)?;
        }
        ensure!(!state.failed, "the copy failed");
        ensure!(state.flags, "no flags before ready");
        ensure!(
            state.damage.is_empty() != options.damage,
            "damage {:?}",
            state.damage
        );
        frame.destroy();
        let mut pixels = vec![0; usize::try_from(stride * height)?];
        file.read_exact_at(&mut pixels, 0)?;
        let magenta = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[..3] == [255, 0, 255])
            .count();
        println!(
            "{}",
            serde_json::json!({
                "frame": index, "width": width, "height": height, "time_ns": state.ready,
                "dmabuf": state.dmabuf, "damage": state.damage, "magenta": magenta,
            })
        );
        std::io::stdout().flush()?;
        if index + 1 == options.frames
            && let Some(path) = &options.save
        {
            let mut image = format!("P6\n{width} {height}\n255\n").into_bytes();
            for pixel in pixels.as_chunks::<4>().0 {
                image.extend([pixel[2], pixel[1], pixel[0]]);
            }
            std::fs::write(path, image)?;
        }
    }
    Ok(())
}
