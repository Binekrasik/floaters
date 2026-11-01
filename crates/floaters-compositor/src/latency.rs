//! Fixed-size latency samples. Optional reports sort at most 256 values per metric every five seconds.
use std::time::Duration;

#[derive(Clone, Copy)]
pub(crate) enum Metric {
    InputDispatch,
    ClientDispatch,
    SceneCpu,
    SubmitCpu,
    PointerAge,
    GpuExecution,
    FenceReady,
    Presentation,
}
impl Metric {
    const ALL: [Self; 8] = [
        Self::InputDispatch,
        Self::ClientDispatch,
        Self::SceneCpu,
        Self::SubmitCpu,
        Self::PointerAge,
        Self::GpuExecution,
        Self::FenceReady,
        Self::Presentation,
    ];
    fn name(self) -> &'static str {
        match self {
            Self::InputDispatch => "input_dispatch",
            Self::ClientDispatch => "client_dispatch",
            Self::SceneCpu => "scene_cpu",
            Self::SubmitCpu => "submit_cpu",
            Self::PointerAge => "pointer_age",
            Self::GpuExecution => "gpu_execution",
            Self::FenceReady => "fence_ready",
            Self::Presentation => "presentation",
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
    samples: [Samples; 8],
    last_report: Duration,
    hardware: u64,
    fallback: u64,
    missed: u64,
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
pub(crate) struct FrameTiming {
    pub(crate) started: std::time::Instant,
    pub(crate) sampled: Duration,
    pub(crate) target: Option<Duration>,
    pub(crate) submitted: std::time::Instant,
    pub(crate) sync: Option<smithay::backend::renderer::sync::SyncPoint>,
    pub(crate) submission_id: u64,
}
impl FrameTiming {
    pub(crate) fn ready(&mut self) -> Option<Duration> {
        if !self
            .sync
            .as_ref()
            .is_some_and(smithay::backend::renderer::sync::SyncPoint::is_reached)
        {
            return None;
        }
        self.sync = None;
        Some(self.started.elapsed())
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
}
