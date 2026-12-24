//! Bounded compute and graphics workloads alongside a visible animated Vulkan window.
//!
//! The window paces the workloads, so they stall once another window covers it. With
//! `--no-window` they run on their own, for measurements under a fullscreen client.
use floaters_vulkan::{Composition, OffscreenBuffer, VulkanRenderer};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{Bind, Frame, Offscreen, Renderer, Texture},
    },
    utils::{Rectangle, Transform},
};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::wayland::EventLoopBuilderExtWayland,
    window::{Window, WindowId},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Workload {
    renderer: VulkanRenderer,
    target: OffscreenBuffer,
    completed: u64,
    submitted: u64,
}

impl Workload {
    fn new(composition: Composition, size: i32, device: &str) -> Result<Self> {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition)?;
        if renderer.composition() != composition {
            return Err(format!(
                "requested {composition:?} workload fell back to {:?}",
                renderer.composition()
            )
            .into());
        }
        if renderer.device_name() != device {
            return Err("load and window selected different GPUs".into());
        }
        let target = renderer.create_buffer(Fourcc::Argb8888, (size, size).into())?;
        println!(
            "workload_ready queue={:?} device={:?}",
            renderer.composition(),
            renderer.device_name()
        );
        Ok(Self {
            renderer,
            target,
            completed: 0,
            submitted: 0,
        })
    }

    fn tick(&mut self, layers: u32, size: i32) -> Result<()> {
        self.renderer.reap()?;
        self.completed += u64::try_from(self.renderer.take_timings().count())?;
        if !self.renderer.has_submission_capacity() {
            return Ok(());
        }
        let mut framebuffer = self.renderer.bind(&mut self.target)?;
        let size = (size, size).into();
        let rect = Rectangle::from_size(size);
        let mut frame = self
            .renderer
            .render(&mut framebuffer, size, Transform::Normal)?;
        frame.clear([0.02, 0.04, 0.08, 1.0].into(), &[rect])?;
        for index in 0..layers {
            let color = if index % 2 == 0 {
                [0.15, 0.02, 0.04, 0.2]
            } else {
                [0.02, 0.12, 0.16, 0.2]
            };
            frame.draw_solid(rect, &[rect], color.into())?;
        }
        let _completion = frame.finish()?;
        self.submitted += 1;
        Ok(())
    }
}

struct Load {
    window: Option<Rc<Window>>,
    renderer: Option<VulkanRenderer>,
    workloads: Vec<Workload>,
    mode: String,
    layers: u32,
    size: i32,
    frames: u64,
    reported: Instant,
    failure: Option<Box<dyn std::error::Error>>,
}

impl Load {
    fn draw(&mut self) -> Result<()> {
        for workload in &mut self.workloads {
            workload.tick(self.layers, self.size)?;
        }
        let renderer = self.renderer.as_mut().ok_or("load renderer unavailable")?;
        renderer.reap()?;
        if renderer.has_submission_capacity()
            && let Some(mut target) = renderer.acquire_window()?
        {
            let mut framebuffer = renderer.bind(&mut target)?;
            let size = (
                i32::try_from(framebuffer.width())?,
                i32::try_from(framebuffer.height())?,
            )
                .into();
            let mut frame = renderer.render(&mut framebuffer, size, Transform::Normal)?;
            let color = if self.frames.is_multiple_of(2) {
                [0.12, 0.24, 0.42, 1.0]
            } else {
                [0.2, 0.32, 0.18, 1.0]
            };
            frame.clear(color.into(), &[Rectangle::from_size(size)])?;
            let _completion = frame.finish()?;
            self.frames += 1;
        }
        report(&self.workloads, self.frames, &mut self.reported);
        Ok(())
    }
}

/// Opens one workload per queue of `mode`, all on `device`.
fn workloads(mode: &str, size: i32, device: &str) -> Result<Vec<Workload>> {
    let queues: &[_] = match mode {
        "graphics" => &[Composition::Graphics],
        "compute" => &[Composition::Compute],
        "both" => &[Composition::Graphics, Composition::Compute],
        _ => return Err("invalid load mode".into()),
    };
    queues
        .iter()
        .map(|queue| Workload::new(*queue, size, device))
        .collect()
}

/// Prints each workload's progress, at most every 100 ms.
fn report(workloads: &[Workload], window_frames: u64, reported: &mut Instant) {
    if reported.elapsed() < Duration::from_millis(100) {
        return;
    }
    for workload in workloads {
        println!(
            "load_progress queue={:?} submitted={} completed={} window_frames={window_frames}",
            workload.renderer.composition(),
            workload.submitted,
            workload.completed,
        );
    }
    *reported = Instant::now();
}

/// Keeps the workloads of `mode` busy until the process is stopped.
fn run_without_window(mode: &str, layers: u32, size: i32) -> Result<()> {
    let device = VulkanRenderer::new_offscreen()?.device_name().to_owned();
    let mut workloads = workloads(mode, size, &device)?;
    let mut reported = Instant::now();
    loop {
        for workload in &mut workloads {
            workload.tick(layers, size)?;
        }
        report(&workloads, 0, &mut reported);
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl ApplicationHandler for Load {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let result = (|| -> Result<()> {
            let window = Rc::new(
                event_loop.create_window(
                    Window::default_attributes()
                        .with_title("Floaters latency GPU load")
                        .with_inner_size(winit::dpi::LogicalSize::new(640, 480)),
                )?,
            );
            let renderer = VulkanRenderer::new_window(Rc::clone(&window))?;
            self.workloads = workloads(&self.mode, self.size, renderer.device_name())?;
            self.renderer = Some(renderer);
            self.window = Some(window);
            Ok(())
        })();
        if let Err(error) = result {
            self.failure = Some(error);
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                if let Err(error) = self.draw() {
                    self.failure = Some(error);
                    event_loop.exit();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(1),
        ));
    }
}

fn main() -> Result<()> {
    let mut arguments: Vec<_> = std::env::args().skip(1).collect();
    let windowless = arguments
        .pop_if(|argument| argument == "--no-window")
        .is_some();
    let mut arguments = arguments.into_iter();
    let mode = arguments.next().unwrap_or_else(|| "graphics".into());
    let layers = arguments
        .next()
        .map_or(Ok(32), |value| value.parse::<u32>())?;
    let size = arguments
        .next()
        .map_or(Ok(4096), |value| value.parse::<i32>())?;
    if !["graphics", "compute", "both"].contains(&mode.as_str())
        || !(1..=1024).contains(&layers)
        || !(64..=8192).contains(&size)
        || arguments.next().is_some()
    {
        return Err(
            "usage: latency-load [graphics|compute|both] [LAYERS 1..1024] [SIZE 64..8192] [--no-window]"
                .into(),
        );
    }
    if windowless {
        return run_without_window(&mode, layers, size);
    }
    let mut application = Load {
        window: None,
        renderer: None,
        workloads: Vec::new(),
        mode,
        layers,
        size,
        frames: 0,
        reported: Instant::now(),
        failure: None,
    };
    EventLoop::builder()
        .with_wayland()
        .build()?
        .run_app(&mut application)?;
    application.failure.map_or(Ok(()), Err)
}
