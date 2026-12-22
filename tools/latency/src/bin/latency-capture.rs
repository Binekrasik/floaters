//! Observes one output pixel through wlroots screencopy, continuously or in requested color bursts.
use anyhow::{Context, Result, bail, ensure};
use floaters_latency::{emit, monotonic_ns, shared_file};
use serde_json::json;
use std::{fs::File, io::Read, os::fd::AsFd, os::unix::fs::FileExt};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1 as frame, zwlr_screencopy_manager_v1 as manager,
};

#[derive(Default)]
struct Capture {
    shm: Option<wl_shm::WlShm>,
    manager: Option<manager::ZwlrScreencopyManagerV1>,
    output: Option<wl_output::WlOutput>,
    file: Option<File>,
    buffer: Option<wl_buffer::WlBuffer>,
    layout: Option<(wl_shm::Format, u32, u32, u32)>,
    position: (i32, i32),
    failure: Option<anyhow::Error>,
    target_rgb: Option<u32>,
    matched: bool,
    run: u64,
}

impl Capture {
    fn next(&self, queue: &QueueHandle<Self>) -> Result<()> {
        self.manager
            .as_ref()
            .context("screencopy unavailable")?
            .capture_output_region(
                0,
                self.output.as_ref().context("capture output unavailable")?,
                self.position.0,
                self.position.1,
                1,
                1,
                queue,
                (),
            );
        Ok(())
    }

    fn copy(
        &mut self,
        frame: &frame::ZwlrScreencopyFrameV1,
        queue: &QueueHandle<Self>,
        format: WEnum<wl_shm::Format>,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<()> {
        let WEnum::Value(format) = format else {
            bail!("unknown capture format");
        };
        ensure!(
            matches!(
                format,
                wl_shm::Format::Argb8888
                    | wl_shm::Format::Xrgb8888
                    | wl_shm::Format::Abgr8888
                    | wl_shm::Format::Xbgr8888
            ),
            "capture requires 32-bit RGB"
        );
        ensure!(
            width > 0 && height > 0 && width <= 64 && height <= 64,
            "capture region must fit 64 by 64 pixels"
        );
        ensure!(
            stride >= width * 4 && stride <= 4096,
            "invalid capture stride"
        );
        let layout = (format, width, height, stride);
        if self.layout != Some(layout) {
            let bytes = stride
                .checked_mul(height)
                .context("capture size overflow")?;
            let file = shared_file(usize::try_from(bytes)?)?;
            let pool = self
                .shm
                .as_ref()
                .context("wl_shm unavailable")?
                .create_pool(file.as_fd(), i32::try_from(bytes)?, queue, ());
            let buffer = pool.create_buffer(
                0,
                i32::try_from(width)?,
                i32::try_from(height)?,
                i32::try_from(stride)?,
                format,
                queue,
                (),
            );
            pool.destroy();
            if let Some(previous) = self.buffer.replace(buffer) {
                previous.destroy();
            }
            self.file = Some(file);
            self.layout = Some(layout);
        }
        frame.copy(self.buffer.as_ref().context("capture buffer unavailable")?);
        Ok(())
    }

    fn observed(&mut self, seconds_hi: u32, seconds_lo: u32, nanos: u32) -> Result<()> {
        let file = self.file.as_mut().context("capture file unavailable")?;
        let mut pixel = [0; 4];
        file.read_exact_at(&mut pixel, 0)?;
        let observed_ns = monotonic_ns();
        let (format, _, _, _) = self.layout.context("capture layout unavailable")?;
        let packed = u32::from_ne_bytes(pixel);
        let rgb = match format {
            wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => {
                ((packed & 0xff) << 16) | (packed & 0xff00) | ((packed >> 16) & 0xff)
            }
            _ => packed & 0x00ff_ffff,
        };
        self.matched = self.target_rgb == Some(rgb);
        emit(
            &json!({"event":"pixel", "observed_ns":observed_ns, "rgb":rgb, "capture_run":self.run,
            "capture_seconds":(u64::from(seconds_hi) << 32) | u64::from(seconds_lo),
            "capture_nanoseconds":nanos}),
        )
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Capture {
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
                "wl_shm" => state.shm = Some(registry.bind(name, 1, queue, ())),
                "wl_output" if state.output.is_none() => {
                    state.output = Some(registry.bind(name, version.min(3), queue, ()));
                }
                "zwlr_screencopy_manager_v1" => {
                    state.manager = Some(registry.bind(name, 1, queue, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<frame::ZwlrScreencopyFrameV1, ()> for Capture {
    fn event(
        state: &mut Self,
        frame: &frame::ZwlrScreencopyFrameV1,
        event: frame::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let result = match event {
            frame::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => state.copy(frame, queue, format, width, height, stride),
            frame::Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let result = state.observed(tv_sec_hi, tv_sec_lo, tv_nsec);
                frame.destroy();
                result.and_then(|()| {
                    if state.matched {
                        Ok(())
                    } else {
                        state.next(queue)
                    }
                })
            }
            frame::Event::Failed => {
                frame.destroy();
                Err(anyhow::anyhow!("output capture failed"))
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            state.failure = Some(error);
        }
    }
}

delegate_noop!(Capture: ignore wl_shm::WlShm);
delegate_noop!(Capture: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Capture: ignore wl_buffer::WlBuffer);
delegate_noop!(Capture: ignore wl_output::WlOutput);
delegate_noop!(Capture: ignore manager::ZwlrScreencopyManagerV1);

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    let on_demand = args.peek().is_some_and(|arg| arg == "--on-demand");
    if on_demand {
        args.next();
    }
    let position = args
        .map(|value| value.parse::<i32>())
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(
        position.len() == 2,
        "usage: latency-capture [--on-demand] X Y"
    );
    let connection = Connection::connect_to_env()?;
    let mut events = connection.new_event_queue();
    let queue = events.handle();
    connection.display().get_registry(&queue, ());
    let mut state = Capture {
        position: (position[0], position[1]),
        ..Capture::default()
    };
    events.roundtrip(&mut state)?;
    let mut commands = std::io::stdin().lock();
    loop {
        if on_demand {
            let mut target = [0; 4];
            commands
                .read_exact(&mut target)
                .context("read target RGB command")?;
            let rgb = u32::from_le_bytes(target);
            ensure!(rgb <= 0x00ff_ffff, "target must be 24-bit RGB");
            state.target_rgb = Some(rgb);
            state.run = state.run.checked_add(1).context("capture run overflow")?;
        }
        state.matched = false;
        state.next(&queue)?;
        while !state.matched {
            events.blocking_dispatch(&mut state)?;
            if let Some(error) = state.failure.take() {
                return Err(error);
            }
        }
    }
}
