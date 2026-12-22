//! Performance overlay (`--perf-overlay`) in the top-left corner of the primary output.
//!
//! It shows the output's presented desktop frames per second, frame times as text and as a
//! bar graph, the compositor's own cost per frame, and the share of time the GPU's graphics
//! and compute engines were busy across all processes.
//!
//! A frame's time runs from the later of the previous desktop presentation and the first
//! damage after it to the frame's own presentation. During continuous animation that is the
//! presentation interval, so a stall shows as a spike; after an idle period it is the
//! reaction time rather than the idle gap. Frames whose only damage was the overlay itself
//! are left out of every statistic. The overlay redraws at most every [`REDRAW`] while other
//! frames are presented, and every [`IDLE_REDRAW`] otherwise to refresh the GPU figures.
//!
//! GPU engine use comes from the amdgpu DRM fdinfo counters (`drm-engine-gfx` and
//! `drm-engine-compute`) of every client on the compositor's GPU that `/proc` lets this
//! process read, sampled by a background thread every [`GPU_SAMPLE`]. Clients of other
//! users are missing from the sum. `gpu_busy_percent` in sysfs gives the whole GPU.
use ab_glyph::{Font, FontArc, PxScale, ScaleFont, point};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::element::{
            Kind,
            texture::{TextureRenderBuffer, TextureRenderElement},
        },
    },
    utils::{Rectangle, Transform},
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Overlay size in output pixels.
const WIDTH: usize = 216;
const HEIGHT: usize = 112;
/// Distance from the output's top-left corner.
const MARGIN: i32 = 8;
/// Graph position and size inside the overlay.
const GRAPH_X: usize = 8;
const GRAPH_Y: usize = 24;
const GRAPH_WIDTH: usize = 200;
const GRAPH_HEIGHT: usize = 44;
/// Frames graphed, one pixel column each.
const GRAPH_FRAMES: usize = GRAPH_WIDTH / 2;
/// Frames older than this leave the graph and the maximum.
const GRAPH_SPAN: Duration = Duration::from_secs(2);
/// The graph's top is this many refresh intervals.
const GRAPH_INTERVALS: u32 = 4;
/// Window of the frame rate.
const RATE_SPAN: Duration = Duration::from_secs(1);
/// Window of the averaged frame time and costs.
const AVERAGE_SPAN: Duration = Duration::from_millis(500);
/// Minimum time between redraws while other frames are presented.
const REDRAW: Duration = Duration::from_millis(50);
/// Time between redraws while only the overlay changes.
pub(crate) const IDLE_REDRAW: Duration = Duration::from_millis(500);
/// Interval of the GPU engine sampler.
const GPU_SAMPLE: Duration = Duration::from_millis(500);
/// Frames each output remembers.
const HISTORY: usize = 512;

/// One presented desktop frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Frame {
    pub(crate) presented: Duration,
    pub(crate) time: Duration,
    /// CPU render time plus submission-to-fence readiness.
    pub(crate) cost: Duration,
    /// GPU timestamp execution time.
    pub(crate) gpu: Option<Duration>,
    /// The frame repainted nothing but the overlay.
    pub(crate) overlay_only: bool,
}

/// Recent presented desktop frames of one output.
#[derive(Debug, Default)]
pub(crate) struct History {
    frames: VecDeque<Frame>,
}

impl History {
    /// Records a desktop frame presented at `presented`, from the frame time and damage
    /// origin [`crate::frame::scheduling::Schedule::completed`] returned and the frame's timing.
    pub(crate) fn presented(
        &mut self,
        presented: Duration,
        (frame_time, damaged): (Duration, bool),
        timing: &crate::frame::latency::FrameTiming,
    ) {
        self.record(Frame {
            presented,
            time: frame_time,
            cost: timing
                .rendered
                .saturating_add(timing.readiness.unwrap_or_default()),
            gpu: timing.gpu,
            overlay_only: !damaged,
        });
    }
    pub(crate) fn record(&mut self, frame: Frame) {
        if self.frames.len() == HISTORY {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
    }
    /// Frames that count, oldest first.
    fn counted(&self) -> impl DoubleEndedIterator<Item = &Frame> + '_ {
        self.frames.iter().filter(|frame| !frame.overlay_only)
    }
    /// Presentation time of the newest frame that counts.
    fn newest(&self) -> Option<Duration> {
        self.counted().next_back().map(|frame| frame.presented)
    }
}

/// GPU engine use in percent over the latest sample interval.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GpuUsage {
    pub(crate) graphics: Option<f64>,
    pub(crate) compute: Option<f64>,
    pub(crate) busy: Option<f64>,
}

/// What one overlay image shows.
#[derive(Debug, PartialEq)]
pub(crate) struct Stats {
    pub(crate) fps: usize,
    pub(crate) average: Option<Duration>,
    pub(crate) maximum: Option<Duration>,
    pub(crate) cost: Option<Duration>,
    pub(crate) gpu: Option<Duration>,
    /// Graphed frame times, oldest first.
    pub(crate) graph: Vec<Duration>,
    pub(crate) interval: Duration,
}

fn mean(values: impl Iterator<Item = Duration>) -> Option<Duration> {
    let (sum, count) = values.fold((Duration::ZERO, 0u32), |(sum, count), value| {
        (sum.saturating_add(value), count.saturating_add(1))
    });
    sum.checked_div(count)
}

impl Stats {
    pub(crate) fn new(history: &History, now: Duration, interval: Duration) -> Self {
        let within = |span: Duration| {
            history
                .counted()
                .filter(move |frame| now.saturating_sub(frame.presented) < span)
        };
        let mut graph: Vec<_> = within(GRAPH_SPAN)
            .rev()
            .take(GRAPH_FRAMES)
            .map(|frame| frame.time)
            .collect();
        graph.reverse();
        Self {
            fps: within(RATE_SPAN).count(),
            average: mean(within(AVERAGE_SPAN).map(|frame| frame.time)),
            maximum: graph.iter().max().copied(),
            cost: mean(within(AVERAGE_SPAN).map(|frame| frame.cost)),
            gpu: mean(within(AVERAGE_SPAN).filter_map(|frame| frame.gpu)),
            graph,
            interval,
        }
    }
}

/// Premultiplied BGRA pixels of the overlay.
struct Canvas<'a> {
    pixels: &'a mut [u8],
}

impl<'a> Canvas<'a> {
    fn clear(pixels: &'a mut Vec<u8>) -> Self {
        let len = WIDTH * HEIGHT * 4;
        pixels.resize(len, 0);
        // Dark translucent panel: premultiplied (16, 18, 24) at 80% opacity.
        for pixel in pixels.as_chunks_mut::<4>().0 {
            *pixel = [19, 14, 13, 204];
        }
        Self { pixels }
    }
    /// Blends premultiplied `color` (BGRA, alpha last) scaled by `coverage` over one pixel.
    fn blend(&mut self, x: usize, y: usize, color: [u8; 4], coverage: f32) {
        if x >= WIDTH || y >= HEIGHT {
            return;
        }
        let offset = (y * WIDTH + x) * 4;
        let Some(target) = self.pixels.get_mut(offset..offset + 4) else {
            return;
        };
        let coverage = coverage.clamp(0.0, 1.0);
        let alpha = f32::from(color[3]) / 255.0 * coverage;
        for (channel, source) in target.iter_mut().zip(color) {
            let value = f32::from(source) * coverage + f32::from(*channel) * (1.0 - alpha);
            *channel = to_u8(value);
        }
    }
    fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, color: [u8; 4]) {
        for row in y..y + height {
            for column in x..x + width {
                self.blend(column, row, color, 1.0);
            }
        }
    }
    /// Draws `text` with its baseline at `baseline`, starting at `x`.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "glyph bounds round to raster pixels"
    )]
    fn text(&mut self, font: &FontArc, x: f32, baseline: f32, text: &str, color: [u8; 4]) {
        let scale = PxScale::from(12.5);
        let scaled = font.as_scaled(scale);
        let mut position = x;
        for character in text.chars() {
            let id = font.glyph_id(character);
            let glyph = id.with_scale_and_position(scale, point(position, baseline));
            if let Some(outline) = font.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                let (left, top) = (bounds.min.x as i64, bounds.min.y as i64);
                outline.draw(|gx, gy, coverage| {
                    if let (Ok(px), Ok(py)) = (
                        usize::try_from(left + i64::from(gx)),
                        usize::try_from(top + i64::from(gy)),
                    ) {
                        self.blend(px, py, color, coverage);
                    }
                });
            }
            position += scaled.h_advance(id);
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to the u8 range first"
)]
fn to_u8(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

const WHITE: [u8; 4] = [235, 235, 235, 255];
const DIM: [u8; 4] = [165, 160, 150, 255];
const GREEN: [u8; 4] = [90, 200, 110, 255];
const YELLOW: [u8; 4] = [60, 200, 230, 255];
const RED: [u8; 4] = [70, 70, 235, 255];
const GRID: [u8; 4] = [70, 70, 70, 120];

/// Bar color for a frame time against the refresh interval.
fn severity(frame_time: Duration, interval: Duration) -> [u8; 4] {
    if frame_time <= interval.saturating_add(interval / 4) {
        GREEN
    } else if frame_time <= interval.saturating_mul(5) / 2 {
        YELLOW
    } else {
        RED
    }
}

/// Bar height in pixels for `frame_time` on a graph whose top is `top`; at least one pixel.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the graph height is small and the ratio is clamped to it"
)]
fn bar_height(frame_time: Duration, top: Duration) -> usize {
    if top.is_zero() {
        return GRAPH_HEIGHT;
    }
    let ratio = frame_time.as_secs_f64() / top.as_secs_f64();
    ((ratio * GRAPH_HEIGHT as f64).round() as usize).clamp(1, GRAPH_HEIGHT)
}

fn milliseconds(value: Option<Duration>) -> String {
    value.map_or_else(
        || "-".into(),
        |value| format!("{:.2}", value.as_secs_f64() * 1e3),
    )
}

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "-".into(), |value| format!("{value:.0}%"))
}

/// Renders the overlay image into `pixels`, resizing it once on first use.
fn draw_into(
    pixels: &mut Vec<u8>,
    stats: &Stats,
    usage: GpuUsage,
    lane: &str,
    font: Option<&FontArc>,
) {
    let mut canvas = Canvas::clear(pixels);
    let top = stats.interval.saturating_mul(GRAPH_INTERVALS);
    canvas.fill(GRAPH_X, GRAPH_Y, GRAPH_WIDTH, GRAPH_HEIGHT, [0, 0, 0, 90]);
    // A line per refresh interval; the lowest marks a frame on time.
    for multiple in 1..GRAPH_INTERVALS {
        let height = bar_height(stats.interval.saturating_mul(multiple), top);
        canvas.fill(
            GRAPH_X,
            GRAPH_Y + GRAPH_HEIGHT - height,
            GRAPH_WIDTH,
            1,
            GRID,
        );
    }
    let start = GRAPH_X + GRAPH_WIDTH - stats.graph.len() * 2;
    for (index, frame_time) in stats.graph.iter().enumerate() {
        let height = bar_height(*frame_time, top);
        let color = severity(*frame_time, stats.interval);
        canvas.fill(
            start + index * 2,
            GRAPH_Y + GRAPH_HEIGHT - height,
            2,
            height,
            color,
        );
        if *frame_time > top {
            // A clipped spike gets a bright cap.
            canvas.fill(start + index * 2, GRAPH_Y, 2, 2, WHITE);
        }
    }
    if let Some(font) = font {
        canvas.text(font, 8.0, 17.0, &format!("{} FPS", stats.fps), WHITE);
        canvas.text(
            font,
            70.0,
            17.0,
            &format!(
                "{} ms  max {}",
                milliseconds(stats.average),
                milliseconds(stats.maximum)
            ),
            DIM,
        );
        canvas.text(
            font,
            8.0,
            84.0,
            &format!(
                "cost {}  gpu {} ms  {lane}",
                milliseconds(stats.cost),
                milliseconds(stats.gpu)
            ),
            DIM,
        );
        canvas.text(
            font,
            8.0,
            102.0,
            &format!(
                "GFX {}  CMP {}  GPU {}",
                percent(usage.graphics),
                percent(usage.compute),
                percent(usage.busy)
            ),
            DIM,
        );
    }
}

#[cfg(test)]
fn draw(stats: &Stats, usage: GpuUsage, lane: &str, font: Option<&FontArc>) -> Vec<u8> {
    let mut pixels = Vec::new();
    draw_into(&mut pixels, stats, usage, lane, font);
    pixels
}

/// Index of the primary output: the one at the desktop origin, else the first.
pub(crate) fn primary(origins: impl Iterator<Item = (i32, i32)>) -> usize {
    origins
        .enumerate()
        .find(|(_, origin)| *origin == (0, 0))
        .map_or(0, |(index, _)| index)
}

/// Overlay image state and the GPU sampler.
pub(crate) struct Overlay {
    texture: Option<TextureRenderBuffer<floaters_vulkan::VulkanTexture>>,
    pixels: Vec<u8>,
    drawn_at: Option<Duration>,
    /// Newest counted frame the current image includes.
    drawn_through: Option<Duration>,
    usage: Arc<Mutex<GpuUsage>>,
    stop: Arc<AtomicBool>,
}

impl std::fmt::Debug for Overlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Overlay")
            .field("drawn_at", &self.drawn_at)
            .finish_non_exhaustive()
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Overlay {
    /// Starts sampling the GPU behind the render node `render_device`, when known.
    pub(crate) fn new(render_device: Option<u64>) -> Self {
        let usage = Arc::new(Mutex::new(GpuUsage::default()));
        let stop = Arc::new(AtomicBool::new(false));
        if let Some(device) = render_device {
            let (usage, stop) = (Arc::clone(&usage), Arc::clone(&stop));
            let spawned = std::thread::Builder::new()
                .name("floaters-gpu-usage".into())
                .spawn(move || sample_gpu(device, &usage, &stop));
            if let Err(error) = spawned {
                tracing::warn!(?error, "start GPU usage sampler");
            }
        }
        Self {
            texture: None,
            pixels: Vec::new(),
            drawn_at: None,
            drawn_through: None,
            usage,
            stop,
        }
    }
    /// Whether the image should be redrawn at `now` for `history`.
    pub(crate) fn redraw_due(&self, history: &History, now: Duration) -> bool {
        let Some(drawn_at) = self.drawn_at else {
            return true;
        };
        let elapsed = now.saturating_sub(drawn_at);
        (elapsed >= REDRAW && history.newest() > self.drawn_through) || elapsed >= IDLE_REDRAW
    }
    /// The overlay element for the primary output, redrawn when due.
    pub(crate) fn element(
        &mut self,
        renderer: &mut floaters_vulkan::VulkanRenderer,
        font: Option<&FontArc>,
        history: &History,
        interval: Duration,
        now: Duration,
    ) -> Option<crate::scene::SceneElement> {
        if self.redraw_due(history, now) {
            let usage = self.usage.lock().map(|usage| *usage).unwrap_or_default();
            let lane = match (renderer.composition(), renderer.active_composition()) {
                (floaters_vulkan::Composition::Adaptive, floaters_vulkan::Composition::Compute) => {
                    "auto/cmp"
                }
                (floaters_vulkan::Composition::Adaptive, _) => "auto/gfx",
                (_, floaters_vulkan::Composition::Compute) => "cmp",
                _ => "gfx",
            };
            draw_into(
                &mut self.pixels,
                &Stats::new(history, now, interval),
                usage,
                lane,
                font,
            );
            let size = (
                i32::try_from(WIDTH).expect("overlay width fits i32"),
                i32::try_from(HEIGHT).expect("overlay height fits i32"),
            );
            let upload = match &mut self.texture {
                Some(texture) => texture.update_from_memory(
                    renderer,
                    &self.pixels,
                    Rectangle::from_size(size.into()),
                    None,
                ),
                None => TextureRenderBuffer::from_memory(
                    renderer,
                    &self.pixels,
                    Fourcc::Argb8888,
                    size,
                    false,
                    1,
                    Transform::Normal,
                    None,
                )
                .map(|texture| {
                    self.texture = Some(texture);
                }),
            };
            if let Err(error) = upload {
                tracing::warn!(?error, "upload performance overlay");
            }
            self.drawn_at = Some(now);
            self.drawn_through = history.newest();
        }
        self.texture.as_ref().map(|texture| {
            TextureRenderElement::from_texture_render_buffer(
                (f64::from(MARGIN), f64::from(MARGIN)),
                texture,
                None,
                None,
                None,
                Kind::Unspecified,
            )
            .into()
        })
    }
}

/// How often the event loop checks whether an idle overlay needs a redraw.
const IDLE_CHECK: Duration = Duration::from_millis(250);

/// Shows the overlay on the primary output of the native or headless backend.
/// Does nothing unless `enabled`; call after the backend is in `state`.
pub(crate) fn enable(
    state: &mut crate::state::State,
    handle: &smithay::reexports::calloop::LoopHandle<'static, crate::state::State>,
    enabled: bool,
) -> anyhow::Result<()> {
    use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
    if !enabled {
        return Ok(());
    }
    let render_device = state
        .backend
        .as_ref()
        .map(|backend| &backend.renderer)
        .or(state.headless.as_ref().map(|backend| &backend.renderer))
        .and_then(floaters_vulkan::VulkanRenderer::render_device);
    state.overlay = Some(Overlay::new(render_device));
    handle
        .insert_source(Timer::from_duration(IDLE_CHECK), |_, (), state| {
            state.request_idle_overlay();
            TimeoutAction::ToDuration(IDLE_CHECK)
        })
        .map_err(|error| anyhow::anyhow!("register performance overlay timer: {error}"))?;
    tracing::info!("performance overlay enabled");
    Ok(())
}

impl crate::state::State {
    /// Asks the primary output for a frame when the overlay is due for a redraw that no
    /// other frame is going to bring.
    fn request_idle_overlay(&mut self) {
        let Some(overlay) = &self.overlay else {
            return;
        };
        let now = Duration::from_micros(self.clock.now().as_micros());
        if let Some(backend) = &mut self.backend {
            let index = primary(backend.outputs.iter().map(|output| output.origin));
            if let Some(output) = backend.outputs.get_mut(index)
                && overlay.redraw_due(&output.perf, now)
            {
                output.schedule.request_overlay();
            }
        }
        if let Some(backend) = &mut self.headless {
            let index = primary(backend.outputs.iter().map(|output| output.origin));
            if let Some(output) = backend.outputs.get_mut(index)
                && overlay.redraw_due(&output.perf, now)
            {
                output.schedule.request_overlay();
            }
        }
    }
}

/// Engine nanoseconds of one DRM client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Engines {
    graphics: u64,
    compute: u64,
}

/// Parses an amdgpu fdinfo file: its client id and engine times when it belongs to `pdev`.
fn parse_fdinfo(contents: &str, pdev: &str) -> Option<(u64, Engines)> {
    let mut client = None;
    let mut device = None;
    let mut engines = Engines::default();
    for line in contents.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let nanoseconds = || {
            value
                .strip_suffix(" ns")
                .and_then(|ns| ns.trim().parse().ok())
        };
        match key {
            "drm-client-id" => client = value.parse().ok(),
            "drm-pdev" => device = Some(value),
            "drm-engine-gfx" => engines.graphics = nanoseconds().unwrap_or(0),
            "drm-engine-compute" => engines.compute = nanoseconds().unwrap_or(0),
            _ => {}
        }
    }
    (device == Some(pdev)).then_some(())?;
    client.map(|client| (client, engines))
}

/// Engine times of every readable DRM client on `pdev`, by client id.
fn read_clients(pdev: &str) -> HashMap<u64, Engines> {
    let mut clients = HashMap::new();
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return clients;
    };
    for process in processes.flatten() {
        let name = process.file_name();
        if !name
            .to_str()
            .is_some_and(|name| name.bytes().all(|byte| byte.is_ascii_digit()))
        {
            continue;
        }
        let Ok(descriptors) = std::fs::read_dir(process.path().join("fd")) else {
            continue;
        };
        for descriptor in descriptors.flatten() {
            let is_drm = std::fs::read_link(descriptor.path())
                .is_ok_and(|target| target.starts_with("/dev/dri"));
            if !is_drm {
                continue;
            }
            let info = process.path().join("fdinfo").join(descriptor.file_name());
            if let Ok(contents) = std::fs::read_to_string(info)
                && let Some((client, engines)) = parse_fdinfo(&contents, pdev)
            {
                clients.insert(client, engines);
            }
        }
    }
    clients
}

/// Percent of `elapsed` the engines of clients present in both samples were busy, capped
/// at 100: one client can run several rings of an engine at once.
#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond totals convert to percentages"
)]
fn engine_usage(
    previous: &HashMap<u64, Engines>,
    current: &HashMap<u64, Engines>,
    elapsed: Duration,
) -> (f64, f64) {
    let (mut graphics, mut compute) = (0u64, 0u64);
    for (client, now) in current {
        if let Some(before) = previous.get(client) {
            graphics = graphics.saturating_add(now.graphics.saturating_sub(before.graphics));
            compute = compute.saturating_add(now.compute.saturating_sub(before.compute));
        }
    }
    let total = elapsed.as_nanos() as f64;
    if total <= 0.0 {
        return (0.0, 0.0);
    }
    let share = |busy: u64| (busy as f64 / total * 100.0).min(100.0);
    (share(graphics), share(compute))
}

/// Samples GPU engine use for the render node `device` until `stop` is set.
fn sample_gpu(device: u64, usage: &Mutex<GpuUsage>, stop: &AtomicBool) {
    // The event loop raised the process's CPU priority; this sampler needs none.
    if let Err(error) = rustix::process::setpriority_process(None, 10) {
        tracing::debug!(?error, "lower GPU usage sampler priority");
    }
    let node = std::path::PathBuf::from(format!(
        "/sys/dev/char/{}:{}/device",
        rustix::fs::major(device),
        rustix::fs::minor(device)
    ));
    let Some(pdev) = std::fs::read_link(&node).ok().and_then(|target| {
        target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }) else {
        tracing::warn!(?node, "GPU usage sampler found no PCI device");
        return;
    };
    let busy_path = node.join("gpu_busy_percent");
    let mut previous = read_clients(&pdev);
    let mut sampled = std::time::Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(GPU_SAMPLE);
        let current = read_clients(&pdev);
        let now = std::time::Instant::now();
        let (graphics, compute) = engine_usage(&previous, &current, now - sampled);
        let busy = std::fs::read_to_string(&busy_path)
            .ok()
            .and_then(|value| value.trim().parse::<f64>().ok());
        if let Ok(mut usage) = usage.lock() {
            *usage = GpuUsage {
                graphics: Some(graphics),
                compute: Some(compute),
                busy,
            };
        }
        previous = current;
        sampled = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_nanos(6_060_606);

    fn history(frame_times: &[Duration], end: Duration) -> History {
        let mut history = History::default();
        let mut presented = end;
        let mut frames = Vec::new();
        for frame_time in frame_times.iter().rev() {
            frames.push(Frame {
                presented,
                time: *frame_time,
                cost: Duration::from_micros(500),
                gpu: Some(Duration::from_micros(150)),
                overlay_only: false,
            });
            presented = presented.saturating_sub(*frame_time);
        }
        for frame in frames.into_iter().rev() {
            history.record(frame);
        }
        history
    }

    #[test]
    fn stats_count_one_second_of_frames_and_keep_spikes_in_the_graph() {
        let now = Duration::from_secs(10);
        let mut times = vec![INTERVAL; 300];
        times[290] = INTERVAL * 5;
        let stats = Stats::new(&history(&times, now), now, INTERVAL);
        // The spike covers five intervals of the last second.
        assert!((158..=163).contains(&stats.fps), "{}", stats.fps);
        assert_eq!(stats.maximum, Some(INTERVAL * 5));
        assert_eq!(stats.graph.len(), GRAPH_FRAMES);
        assert_eq!(stats.graph[GRAPH_FRAMES - 10], INTERVAL * 5);
        assert_eq!(stats.cost, Some(Duration::from_micros(500)));
    }

    #[test]
    fn overlay_only_and_old_frames_are_left_out() {
        let now = Duration::from_secs(10);
        let mut history = history(&[INTERVAL; 20], now.saturating_sub(Duration::from_secs(3)));
        history.record(Frame {
            presented: now,
            time: Duration::from_millis(400),
            cost: Duration::ZERO,
            gpu: None,
            overlay_only: true,
        });
        let stats = Stats::new(&history, now, INTERVAL);
        assert_eq!(stats.fps, 0);
        assert_eq!(stats.graph, Vec::<Duration>::new());
        assert_eq!(stats.maximum, None);
    }

    #[test]
    fn redraws_follow_counted_frames_and_otherwise_wait_for_the_idle_period() {
        let now = Duration::from_secs(10);
        let mut overlay = Overlay::new(None);
        let mut history = history(&[INTERVAL; 4], now);
        assert!(overlay.redraw_due(&history, now));
        overlay.drawn_at = Some(now);
        overlay.drawn_through = history.newest();
        let soon = now + REDRAW;
        assert!(!overlay.redraw_due(&history, soon), "nothing new");
        history.record(Frame {
            presented: soon,
            time: INTERVAL,
            cost: Duration::ZERO,
            gpu: None,
            overlay_only: true,
        });
        assert!(
            !overlay.redraw_due(&history, soon),
            "the overlay's own frame"
        );
        history.record(Frame {
            presented: soon,
            time: INTERVAL,
            cost: Duration::ZERO,
            gpu: None,
            overlay_only: false,
        });
        assert!(overlay.redraw_due(&history, soon));
        overlay.drawn_through = history.newest();
        assert!(overlay.redraw_due(&history, now + IDLE_REDRAW));
    }

    #[test]
    fn graph_bars_scale_to_four_intervals_and_color_by_lateness() {
        let top = INTERVAL * GRAPH_INTERVALS;
        assert_eq!(bar_height(INTERVAL, top), GRAPH_HEIGHT / 4);
        assert_eq!(bar_height(INTERVAL * 9, top), GRAPH_HEIGHT);
        assert_eq!(bar_height(Duration::ZERO, top), 1);
        assert_eq!(severity(INTERVAL, INTERVAL), GREEN);
        assert_eq!(severity(INTERVAL * 2, INTERVAL), YELLOW);
        assert_eq!(severity(INTERVAL * 3, INTERVAL), RED);
        let stats = Stats::new(
            &history(&[INTERVAL * 9; 3], Duration::from_secs(1)),
            Duration::from_secs(1),
            INTERVAL,
        );
        let pixels = draw(&stats, GpuUsage::default(), "graphics", None);
        assert_eq!(pixels.len(), WIDTH * HEIGHT * 4);
        let cap = (GRAPH_Y * WIDTH + GRAPH_X + GRAPH_WIDTH - 1) * 4;
        assert_eq!(&pixels[cap..cap + 4], &WHITE, "a clipped spike is capped");
    }

    #[test]
    fn fdinfo_engine_times_sum_once_per_client_and_cap_at_full_use() {
        let info = "drm-driver:\tamdgpu\ndrm-client-id:\t2720\ndrm-pdev:\t0000:2d:00.0\n\
                    drm-engine-gfx:\t7854454461 ns\ndrm-engine-compute:\t237098356 ns\n";
        let (client, engines) = parse_fdinfo(info, "0000:2d:00.0").expect("amdgpu client");
        assert_eq!(client, 2720);
        assert_eq!(
            engines,
            Engines {
                graphics: 7_854_454_461,
                compute: 237_098_356
            }
        );
        assert_eq!(parse_fdinfo(info, "0000:03:00.0"), None);
        let previous = HashMap::from([(
            1,
            Engines {
                graphics: 0,
                compute: 0,
            },
        )]);
        let current = HashMap::from([
            (
                1,
                Engines {
                    graphics: 250_000_000,
                    compute: 900_000_000,
                },
            ),
            // A new client's lifetime total says nothing about the interval.
            (
                2,
                Engines {
                    graphics: 9_000_000_000,
                    compute: 0,
                },
            ),
        ]);
        let (graphics, compute) = engine_usage(&previous, &current, Duration::from_millis(500));
        assert!((graphics - 50.0).abs() < 1e-9);
        assert!((compute - 100.0).abs() < 1e-9);
    }
}

#[cfg(test)]
mod gpu_tests {
    use super::*;
    use smithay::backend::renderer::element::Element;

    #[test]
    #[ignore = "requires a Vulkan device with exportable synchronization"]
    fn overlay_reuses_its_texture_and_advances_commit_on_redraw()
    -> Result<(), floaters_vulkan::Error> {
        let mut renderer = floaters_vulkan::VulkanRenderer::new_offscreen()?;
        let mut overlay = Overlay::new(None);
        let interval = Duration::from_nanos(6_060_606);
        let mut history = History::default();
        let t0 = Duration::from_secs(1);
        history.record(Frame {
            presented: t0,
            time: interval,
            cost: Duration::from_micros(400),
            gpu: Some(Duration::from_micros(50)),
            overlay_only: false,
        });
        let first = overlay
            .element(&mut renderer, None, &history, interval, t0)
            .expect("initial overlay element");
        let id = first.id().clone();
        let commit0 = first.current_commit();
        // Before REDRAW, the element stays identical.
        let cached = overlay
            .element(
                &mut renderer,
                None,
                &history,
                interval,
                t0 + Duration::from_millis(10),
            )
            .expect("cached overlay element");
        assert_eq!(cached.id(), &id);
        assert_eq!(cached.current_commit(), commit0);
        // After REDRAW with a new frame, the existing texture updates in place.
        let t1 = t0 + REDRAW;
        history.record(Frame {
            presented: t1,
            time: interval,
            cost: Duration::from_micros(400),
            gpu: Some(Duration::from_micros(50)),
            overlay_only: false,
        });
        let updated = overlay
            .element(&mut renderer, None, &history, interval, t1)
            .expect("updated overlay element");
        assert_eq!(updated.id(), &id, "overlay texture id stays stable");
        assert_ne!(
            updated.current_commit(),
            commit0,
            "in-place update advances damage commit"
        );
        Ok(())
    }
}
