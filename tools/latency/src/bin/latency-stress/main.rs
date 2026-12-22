//! Sustained all-rounded CPU, 3D Vulkan rasterization, and async compute stress workload
//! alongside an animated Vulkan Wayland window.
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::renderer::{Bind, Frame, Renderer, Texture},
    utils::{Rectangle, Transform},
};
use std::{
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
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

/// Bounded configuration parsed from command-line arguments.
struct Config {
    stress: bool,
    title: String,
    width: u32,
    height: u32,
    raster_draws: u32,
    raster_instances: u32,
    compute_groups: u32,
    compute_passes: u32,
    cpu_threads: usize,
}

impl Config {
    fn parse() -> Result<Self> {
        let mut stress = true;
        let mut title = String::from("Floaters stress workload");
        let mut width = 1920u32;
        let mut height = 1080u32;
        let mut raster_draws = 8u32;
        let mut raster_instances = 16u32;
        let mut compute_groups = 4096u32;
        let mut compute_passes = 6u32;
        let mut cpu_threads: Option<usize> = None;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--mode" => match args.next().as_deref() {
                    Some("light") => stress = false,
                    Some("stress") => stress = true,
                    _ => return Err("--mode requires light or stress".into()),
                },
                "--title" => {
                    title = args.next().ok_or("--title requires a string")?;
                }
                "--width" => {
                    width = args.next().ok_or("--width requires a number")?.parse()?;
                }
                "--height" => {
                    height = args.next().ok_or("--height requires a number")?.parse()?;
                }
                "--raster-draws" => {
                    raster_draws = args
                        .next()
                        .ok_or("--raster-draws requires a number")?
                        .parse()?;
                }
                "--raster-instances" => {
                    raster_instances = args
                        .next()
                        .ok_or("--raster-instances requires a number")?
                        .parse()?;
                }
                "--compute-groups" => {
                    compute_groups = args
                        .next()
                        .ok_or("--compute-groups requires a number")?
                        .parse()?;
                }
                "--compute-passes" => {
                    compute_passes = args
                        .next()
                        .ok_or("--compute-passes requires a number")?
                        .parse()?;
                }
                "--cpu-threads" => {
                    cpu_threads = Some(
                        args.next()
                            .ok_or("--cpu-threads requires a number")?
                            .parse()?,
                    );
                }
                other => return Err(format!("unknown argument {other:?}").into()),
            }
        }
        if !(64..=7680).contains(&width) || !(64..=4320).contains(&height) {
            return Err("window dimensions must be 64..=7680 x 64..=4320".into());
        }
        if !(1..=256).contains(&raster_draws) || !(1..=128).contains(&raster_instances) {
            return Err("raster-draws must be 1..=256 and raster-instances 1..=128".into());
        }
        if !(64..=32_768).contains(&compute_groups) || !(1..=64).contains(&compute_passes) {
            return Err("compute-groups must be 64..=32768 and compute-passes 1..=64".into());
        }
        let default_cpus = if stress {
            std::thread::available_parallelism().map_or(8, std::num::NonZeroUsize::get)
        } else {
            0
        };
        let cpu_threads = cpu_threads.unwrap_or(default_cpus);
        if cpu_threads > 256 {
            return Err("cpu-threads must be <= 256".into());
        }
        Ok(Self {
            stress,
            title,
            width,
            height,
            raster_draws,
            raster_instances,
            compute_groups,
            compute_passes,
            cpu_threads,
        })
    }
}

/// Multi-threaded all-rounded CPU stress (FP math, L3/DRAM cache streaming, and scheduler churn).
struct CpuStress {
    stop: Arc<AtomicBool>,
    ops: Arc<AtomicU64>,
    handles: Vec<JoinHandle<()>>,
}

impl CpuStress {
    fn start(threads: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ops = Arc::new(AtomicU64::new(0));
        let shared_lock = Arc::new(Mutex::new(0u64));
        let mut handles = Vec::with_capacity(threads);
        for worker in 0..threads {
            let stop = Arc::clone(&stop);
            let ops = Arc::clone(&ops);
            let lock = Arc::clone(&shared_lock);
            let handle = std::thread::Builder::new()
                .name(format!("cpu-stress-{worker}"))
                .spawn(move || cpu_worker(worker, &stop, &ops, &lock))
                .expect("spawn CPU stress worker");
            handles.push(handle);
        }
        Self { stop, ops, handles }
    }

    fn ops(&self) -> u64 {
        self.ops.load(Ordering::Relaxed)
    }
}

impl Drop for CpuStress {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn cpu_worker(worker: usize, stop: &AtomicBool, ops: &AtomicU64, shared_lock: &Mutex<u64>) {
    // 16 MiB per worker exceeds L2 and forces L3/DRAM traffic across all threads.
    const LEN: usize = 4 * 1024 * 1024;
    const MASK: usize = LEN - 1;
    let mut mem = vec![0.25f32; LEN];
    let mut state = (worker as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut acc = [1.0f32, 0.5, -0.25, 0.75];
    let mut iter = 0u64;

    while !stop.load(Ordering::Relaxed) {
        // 1. Floating-point 4x4 matrix / physics transform kernel.
        let mut mat = [
            [0.98f32, 0.12, -0.08, 0.04],
            [-0.11, 0.97, 0.15, -0.03],
            [0.07, -0.14, 0.99, 0.02],
            [-0.02, 0.05, -0.04, 1.0],
        ];
        for _ in 0..512 {
            let mut next = [0.0f32; 4];
            for (row_idx, row) in mat.iter().enumerate() {
                let v = row[0] * acc[0] + row[1] * acc[1] + row[2] * acc[2] + row[3] * acc[3];
                next[row_idx] = v.mul_add(0.999_5, (v * 0.13).sin() * 0.001);
            }
            acc = next;
            mat[0][1] = (mat[0][1] + 0.0001).fract();
        }
        std::hint::black_box(acc);

        // 2. Strided + pseudo-random L3/DRAM read-modify-write pass.
        let mut sum = acc[0];
        for _ in 0..8192 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let idx = usize::try_from((state >> 20) & (MASK as u64)).expect("masked index fits");
            let val = mem[idx];
            sum = sum.mul_add(0.999, val);
            mem[idx] = val.mul_add(0.99, acc[idx & 3]);
        }
        acc[0] = std::hint::black_box(sum).clamp(-4.0, 4.0);

        iter = iter.wrapping_add(1);
        ops.fetch_add(1, Ordering::Relaxed);

        // 3. Light mutex/scheduler activity every 16 iterations.
        if iter.is_multiple_of(16) {
            if let Ok(mut guard) = shared_lock.lock() {
                *guard = guard.wrapping_add(1);
            }
            std::thread::yield_now();
        }
    }
}

#[allow(
    unsafe_code,
    reason = "Vulkan stress pipelines are isolated in this module behind an owned Drop guard"
)]
mod gpu;

struct App {
    config: Config,
    window: Option<Rc<Window>>,
    renderer: Option<VulkanRenderer>,
    gpu_stress: Option<gpu::GpuStress>,
    cpu_stress: Option<CpuStress>,
    frames: u64,
    reported: Instant,
    failure: Option<Box<dyn std::error::Error>>,
}

impl App {
    fn draw(&mut self) -> Result<()> {
        if let Some(gpu_stress) = &mut self.gpu_stress {
            gpu_stress.tick()?;
        }
        let renderer = self
            .renderer
            .as_mut()
            .ok_or("window renderer unavailable")?;
        renderer.reap()?;
        if renderer.has_submission_capacity()
            && let Some(mut target) = renderer.acquire_window()?
        {
            let mut framebuffer = renderer.bind(&mut target)?;
            let width = i32::try_from(framebuffer.width())?;
            let height = i32::try_from(framebuffer.height())?;
            let size = (width, height).into();
            let full = Rectangle::from_size(size);
            let mut frame = renderer.render(&mut framebuffer, size, Transform::Normal)?;
            let bg = if self.config.stress {
                [0.08, 0.11, 0.17, 1.0]
            } else {
                [0.06, 0.14, 0.12, 1.0]
            };
            frame.clear(bg.into(), &[full])?;
            // Draw moving bars every frame so the client emits genuine visual damage at 165Hz.
            let bar_w = (width / 12).max(16);
            let span = (width - bar_w).max(1);
            let x = i32::try_from((self.frames.wrapping_mul(11)) % u64::try_from(span)?)?;
            let bar = Rectangle::new((x, height / 4).into(), (bar_w, height / 2).into());
            let accent = if self.frames.is_multiple_of(2) {
                [0.24, 0.62, 0.92, 1.0]
            } else {
                [0.92, 0.44, 0.24, 1.0]
            };
            frame.draw_solid(bar, &[full], accent.into())?;
            let _completion = frame.finish()?;
            self.frames += 1;
        }
        if self.reported.elapsed() >= Duration::from_millis(100) {
            let (gfx_sub, gfx_done, comp_sub, comp_done) =
                self.gpu_stress.as_ref().map_or((0, 0, 0, 0), |gpu| {
                    (
                        gpu.gfx_submitted,
                        gpu.gfx_completed,
                        gpu.compute_submitted,
                        gpu.compute_completed,
                    )
                });
            let cpu_ops = self.cpu_stress.as_ref().map_or(0, CpuStress::ops);
            println!(
                "stress_progress gfx_submitted={gfx_sub} gfx_completed={gfx_done} compute_submitted={comp_sub} compute_completed={comp_done} window_frames={} cpu_ops={cpu_ops}",
                self.frames
            );
            self.reported = Instant::now();
        }
        Ok(())
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let result = (|| -> Result<()> {
            let window = Rc::new(
                event_loop.create_window(
                    Window::default_attributes()
                        .with_title(self.config.title.clone())
                        .with_inner_size(winit::dpi::LogicalSize::new(
                            self.config.width,
                            self.config.height,
                        )),
                )?,
            );
            let renderer = VulkanRenderer::new_window(Rc::clone(&window))?;
            let device = renderer.device_name().to_owned();
            if self.config.stress {
                let gpu_stress = gpu::GpuStress::new(
                    &device,
                    self.config.raster_draws,
                    self.config.raster_instances,
                    self.config.compute_groups,
                    self.config.compute_passes,
                )?;
                let cpu_stress = if self.config.cpu_threads > 0 {
                    Some(CpuStress::start(self.config.cpu_threads))
                } else {
                    None
                };
                println!(
                    "stress_ready mode=stress device={:?} gfx_family={} compute_family={} cpu_threads={}",
                    gpu_stress.device_name,
                    gpu_stress.gfx_family,
                    gpu_stress.compute_family,
                    self.config.cpu_threads
                );
                self.gpu_stress = Some(gpu_stress);
                self.cpu_stress = cpu_stress;
            } else {
                println!(
                    "stress_ready mode=light device={device:?} cpu_threads={}",
                    self.config.cpu_threads
                );
            }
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
        if let Some(gpu_stress) = &mut self.gpu_stress
            && let Err(error) = gpu_stress.tick()
        {
            self.failure = Some(error);
            event_loop.exit();
            return;
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(1),
        ));
    }
}

fn main() -> Result<()> {
    let config = Config::parse()?;
    let mut app = App {
        config,
        window: None,
        renderer: None,
        gpu_stress: None,
        cpu_stress: None,
        frames: 0,
        reported: Instant::now(),
        failure: None,
    };
    EventLoop::builder()
        .with_wayland()
        .build()?
        .run_app(&mut app)?;
    app.failure.map_or(Ok(()), Err)
}
