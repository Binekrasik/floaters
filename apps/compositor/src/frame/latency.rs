//! Fixed-size latency samples and an optional per-frame trace.
//!
//! Reports sort at most 256 values per metric every five seconds. The frame trace logs one
//! line per completed native flip with offsets from the frame's scene sample, so frame
//! cadence and each pipeline stage can be read without rolling aggregation.
use std::time::Duration;

/// Cursor movement gaps at or above this end a motion run instead of counting as an interval.
const CURSOR_RUN_GAP: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
pub(crate) enum Metric {
    InputDispatch,
    InputToFlush,
    ClientDispatch,
    SceneCpu,
    SubmitCpu,
    CaptureCpu,
    PointerAge,
    GpuExecution,
    FenceReady,
    Presentation,
    CursorInterval,
}
impl Metric {
    const ALL: [Self; 11] = [
        Self::InputDispatch,
        Self::InputToFlush,
        Self::ClientDispatch,
        Self::SceneCpu,
        Self::SubmitCpu,
        Self::CaptureCpu,
        Self::PointerAge,
        Self::GpuExecution,
        Self::FenceReady,
        Self::Presentation,
        Self::CursorInterval,
    ];
    fn name(self) -> &'static str {
        match self {
            Self::InputDispatch => "input_dispatch",
            Self::InputToFlush => "input_to_flush",
            Self::ClientDispatch => "client_dispatch",
            Self::SceneCpu => "scene_cpu",
            Self::SubmitCpu => "submit_cpu",
            Self::CaptureCpu => "capture_cpu",
            Self::PointerAge => "pointer_age",
            Self::GpuExecution => "gpu_execution",
            Self::FenceReady => "fence_ready",
            Self::Presentation => "presentation",
            Self::CursorInterval => "cursor_interval",
        }
    }
}
struct Samples {
    values: [u64; 256],
    count: usize,
    next: usize,
}
impl Default for Samples {
    fn default() -> Self {
        Self {
            values: [0; 256],
            count: 0,
            next: 0,
        }
    }
}
impl Samples {
    fn record(&mut self, value: Duration) {
        self.values[self.next] = u64::try_from(value.as_micros()).unwrap_or(u64::MAX);
        self.next = (self.next + 1) % self.values.len();
        self.count = (self.count + 1).min(self.values.len());
    }
    fn percentiles(&self) -> Option<[u64; 4]> {
        if self.count == 0 {
            return None;
        }
        let mut sorted = self.values;
        let values = &mut sorted[..self.count];
        values.sort_unstable();
        Some(
            [50, 95, 99, 100].map(|percentile| values[(self.count * percentile).div_ceil(100) - 1]),
        )
    }
}
#[derive(Default)]
pub(crate) struct Diagnostics {
    pub(crate) enabled: bool,
    /// Log every completed flip; independent of the rolling reports.
    pub(crate) frames: bool,
    samples: [Samples; 11],
    last_report: Duration,
    hardware: u64,
    fallback: u64,
    missed: u64,
    /// Cursor position and flip time of the last presentation that moved the cursor.
    last_cursor: Option<((f64, f64), Duration)>,
}
impl Diagnostics {
    pub(crate) fn record(&mut self, metric: Metric, value: Duration) {
        if self.enabled {
            self.samples[metric as usize].record(value);
        }
    }
    pub(crate) fn cursor(&mut self, hardware: bool) {
        if hardware {
            self.hardware = self.hardware.saturating_add(1);
        } else {
            self.fallback = self.fallback.saturating_add(1);
        }
    }
    pub(crate) fn missed(&mut self) {
        self.missed = self.missed.saturating_add(1);
    }
    /// Records a completed flip at `flip` (monotonic) and logs it when the frame trace is on.
    ///
    /// A flip moves the cursor when its committed position differs from the last presented
    /// one. The interval to the previous moving flip counts only when it is under 100 ms;
    /// longer gaps are treated as the pointer having stopped.
    pub(crate) fn frame(
        &mut self,
        output: &str,
        timing: &FrameTiming,
        flip: Duration,
        missed: bool,
    ) {
        let moved = timing
            .cursor
            .filter(|position| self.last_cursor.is_none_or(|(last, _)| last != *position));
        let interval = moved.and_then(|_| {
            let (_, previous) = self.last_cursor?;
            let gap = flip.saturating_sub(previous);
            (gap < CURSOR_RUN_GAP).then_some(gap)
        });
        if let Some(position) = moved {
            self.last_cursor = Some((position, flip));
        }
        if let Some(interval) = interval {
            self.record(Metric::CursorInterval, interval);
        }
        if !self.frames {
            return;
        }
        let micros = |value: Duration| u64::try_from(value.as_micros()).unwrap_or(u64::MAX);
        let offset = |value: Option<Duration>| value.map(micros);
        tracing::info!(
            output,
            kind = if timing.cursor_only {
                "cursor"
            } else {
                "desktop"
            },
            sample_at_us = micros(timing.sampled),
            render_us = micros(timing.rendered),
            gpu_us = offset(timing.gpu),
            ready_us = offset(
                timing
                    .gpu_wait()
                    .map(|wait| timing.rendered.saturating_add(wait))
            ),
            commit_us = offset(timing.committed.map(|at| at.saturating_sub(timing.sampled))),
            commit_cpu_us = offset(timing.commit_cpu),
            flip_us = micros(flip.saturating_sub(timing.sampled)),
            target_us = offset(timing.target.map(|at| at.saturating_sub(timing.sampled))),
            missed,
            fenced = timing.fenced,
            overlap = timing.overlap,
            scanout = timing.scanout.map(crate::scene::scanout::Scanout::name),
            cursor_x = timing.cursor.map(|(x, _)| x),
            cursor_y = timing.cursor.map(|(_, y)| y),
            cursor_moved = moved.is_some(),
            cursor_interval_us = offset(interval),
            "frame"
        );
    }
    pub(crate) fn report(&mut self, now: Duration, output: &str) {
        if !self.enabled || now.saturating_sub(self.last_report) < Duration::from_secs(5) {
            return;
        }
        self.last_report = now;
        for metric in Metric::ALL {
            if let Some([median, p95, p99, worst]) = self.samples[metric as usize].percentiles() {
                tracing::info!(
                    output,
                    metric = metric.name(),
                    median_us = median,
                    p95_us = p95,
                    p99_us = p99,
                    worst_us = worst,
                    "latency samples"
                );
            }
        }
        tracing::info!(
            output,
            hardware_cursor = self.hardware,
            cursor_fallback = self.fallback,
            deadline_misses = self.missed,
            "presentation counters"
        );
    }
}
/// One frame's progress from its scene sample to KMS completion.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Each flag records an independent fact about one frame"
)]
pub(crate) struct FrameTiming {
    /// Monotonic time the scene or cursor position was sampled.
    pub(crate) sampled: Duration,
    pub(crate) target: Option<Duration>,
    pub(crate) submitted: std::time::Instant,
    pub(crate) sync: Option<smithay::backend::renderer::sync::SyncPoint>,
    pub(crate) submission_id: u64,
    pub(crate) cursor_only: bool,
    /// Offset from `sampled` to the return of the render call, which ends with the Vulkan
    /// submission.
    pub(crate) rendered: Duration,
    /// Submission-to-observed fence readiness, once observed.
    pub(crate) readiness: Option<Duration>,
    /// Monotonic time of the KMS commit.
    pub(crate) committed: Option<Duration>,
    /// CPU time of the KMS commit call that started at `committed`.
    pub(crate) commit_cpu: Option<Duration>,
    /// Whether the commit carried a render fence that had not signaled yet.
    pub(crate) fenced: bool,
    /// Whether the frame was rendered while the previous flip was still pending.
    pub(crate) overlap: bool,
    /// Direct scanout outcome of a desktop frame.
    pub(crate) scanout: Option<crate::scene::scanout::Scanout>,
    /// GPU timestamp execution time of the submission.
    pub(crate) gpu: Option<Duration>,
    /// Submission to GPU completion on the GPU clock, once known.
    pub(crate) completion: Option<Duration>,
    /// Logical cursor position the commit shows, when it shows a cursor.
    pub(crate) cursor: Option<(f64, f64)>,
    /// Whether the frame shows the display confirmation card.
    pub(crate) trial_card: bool,
    /// Whether the frame shows the locked session instead of the desktop.
    pub(crate) locked: bool,
    /// Whether `watch_sync` was registered to observe early fence readiness for this frame.
    pub(crate) watched_sync: bool,
}
impl FrameTiming {
    /// Starts timing a frame sampled at `sampled` and submitted at `submitted`.
    pub(crate) fn new(
        sampled: Duration,
        target: Option<Duration>,
        submitted: std::time::Instant,
        sync: Option<smithay::backend::renderer::sync::SyncPoint>,
        submission_id: u64,
    ) -> Self {
        Self {
            sampled,
            target,
            submitted,
            sync,
            submission_id,
            cursor_only: false,
            rendered: Duration::ZERO,
            readiness: None,
            committed: None,
            commit_cpu: None,
            fenced: false,
            overlap: false,
            scanout: None,
            gpu: None,
            completion: None,
            cursor: None,
            trial_card: false,
            locked: false,
            watched_sync: false,
        }
    }
    /// Submission to GPU completion, once the fence was seen signaled. A frame whose fence
    /// nothing watched may have finished long before that, so the GPU's own clock comes first.
    /// Counting the time until the event loop looked would make a latched frame's cost cover
    /// its whole lead, and lengthen the next one's.
    pub(crate) fn gpu_wait(&self) -> Option<Duration> {
        let observed = self.readiness?;
        Some(self.completion.unwrap_or(if self.watched_sync {
            observed
        } else {
            self.gpu.unwrap_or(observed)
        }))
    }
    /// Returns submission-to-observation time once, the first time the fence is seen signaled.
    pub(crate) fn ready(&mut self) -> Option<Duration> {
        if !self
            .sync
            .as_ref()
            .is_some_and(smithay::backend::renderer::sync::SyncPoint::is_reached)
        {
            return None;
        }
        self.sync = None;
        let readiness = self.submitted.elapsed();
        self.readiness = Some(readiness);
        Some(readiness)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn samples_are_bounded_and_percentiles_include_the_worst() {
        let mut samples = Samples::default();
        assert_eq!(samples.percentiles(), None);
        for value in 0..512 {
            samples.record(Duration::from_micros(value));
        }
        assert_eq!(samples.count, 256);
        assert_eq!(samples.percentiles(), Some([383, 499, 509, 511]));
    }

    #[test]
    fn cursor_intervals_count_within_motion_runs_only() {
        let ms = Duration::from_millis;
        let mut diagnostics = Diagnostics {
            enabled: true,
            ..Diagnostics::default()
        };
        let mut flip = |at: Duration, cursor: Option<(f64, f64)>| {
            let mut timing = FrameTiming::new(at, None, std::time::Instant::now(), None, 0);
            timing.cursor = cursor;
            diagnostics.frame("test", &timing, at, false);
        };
        flip(ms(0), Some((0.0, 0.0)));
        flip(ms(6), Some((1.0, 0.0)));
        flip(ms(12), Some((1.0, 0.0)));
        flip(ms(18), Some((2.0, 0.0)));
        flip(ms(500), Some((3.0, 0.0)));
        flip(ms(506), None);
        flip(ms(512), Some((4.0, 0.0)));
        let samples = &diagnostics.samples[Metric::CursorInterval as usize];
        assert_eq!(samples.count, 3, "the 482 ms pause starts a new run");
        assert_eq!(&samples.values[..3], &[6_000, 12_000, 12_000]);
    }
}
