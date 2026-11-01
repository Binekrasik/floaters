//! Time-based visual policy and bounded frame admission, without GPU resources.
//! The event-loop owner samples effects independently from input and focus dispatch.

use floaters_core::Rect;
use std::time::Duration;

/// Visual window rectangle in logical pixels, allowing subpixel interpolation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisualRect {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}
impl From<Rect> for VisualRect {
    fn from(rect: Rect) -> Self {
        Self {
            x: f64::from(rect.x()),
            y: f64::from(rect.y()),
            width: f64::from(rect.width()),
            height: f64::from(rect.height()),
        }
    }
}
/// Interruptible rectangle animation. Geometry targets are validated by core policy.
#[derive(Debug, Clone, Copy)]
pub struct Animation {
    from: VisualRect,
    to: VisualRect,
    started: Duration,
    duration: Duration,
}
impl Animation {
    /// Starts from the supplied valid rectangle. A zero duration applies immediately.
    pub fn new(from: Rect, to: Rect, started: Duration, duration: Duration) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
            started,
            duration,
        }
    }
    /// Samples smoothstep easing at a monotonic event-loop timestamp.
    pub fn sample(self, now: Duration) -> VisualRect {
        let elapsed = now.saturating_sub(self.started);
        let progress = if self.duration.is_zero() {
            1.0
        } else {
            (elapsed.as_secs_f64() / self.duration.as_secs_f64()).clamp(0.0, 1.0)
        };
        let eased = progress * progress * (3.0 - 2.0 * progress);
        let interpolate = |a: f64, b: f64| (b - a).mul_add(eased, a);
        VisualRect {
            x: interpolate(self.from.x, self.to.x),
            y: interpolate(self.from.y, self.to.y),
            width: interpolate(self.from.width, self.to.width),
            height: interpolate(self.from.height, self.to.height),
        }
    }
    /// Retargets from the currently displayed rectangle, preserving positional continuity.
    pub fn retarget(&mut self, target: Rect, now: Duration, duration: Duration) {
        self.from = self.sample(now);
        self.to = target.into();
        self.started = now;
        self.duration = duration;
    }
    /// Returns true once sampling reaches the target.
    pub fn finished(self, now: Duration) -> bool {
        now.saturating_sub(self.started) >= self.duration
    }
}

/// Cache key for a reusable rounded shadow mask; independent of window position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShadowKey {
    /// Blur support radius in physical pixels, capped by the constructor.
    radius: u16,
    /// Corner radius in physical pixels.
    corner_radius: u16,
    /// Shadow opacity from transparent to opaque.
    opacity: u8,
}
impl ShadowKey {
    /// Produces bounded mask parameters. Nine-slice masks are at most 514 pixels square.
    pub fn new(radius: u16, corner_radius: u16, focused: bool) -> Self {
        Self {
            radius: radius.min(128),
            corner_radius: corner_radius.min(128),
            opacity: if focused { 100 } else { 65 },
        }
    }
    /// Blur support radius in physical pixels.
    pub fn radius(self) -> u16 {
        self.radius
    }
    /// Corner radius in physical pixels.
    pub fn corner_radius(self) -> u16 {
        self.corner_radius
    }
    /// Opacity from transparent to opaque.
    pub fn opacity(self) -> u8 {
        self.opacity
    }
    /// Side length of the cached nine-slice mask in physical pixels.
    pub fn mask_size(self) -> u32 {
        2 * (u32::from(self.radius) + u32::from(self.corner_radius)) + 2
    }
}

/// A frame token prevents an old completion from releasing a newer submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameToken(u64);
/// One output's admission state, retaining only the latest scene revision.
///
/// A submission is admitted only when no frame is pending. Damage received during
/// a pending frame survives its completion and is rendered by the next admission.
#[derive(Debug, Default)]
pub struct FrameScheduler {
    revision: u64,
    submitted_revision: u64,
    pending: Option<FrameToken>,
    next_token: u64,
    dirty: bool,
    animating: bool,
}
impl FrameScheduler {
    /// Marks latest scene state dirty without queuing a snapshot.
    pub fn damage(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.dirty = true;
    }
    /// Enables or disables continuous sampling while an effect is running.
    pub fn set_animating(&mut self, animating: bool) {
        self.animating = animating;
    }
    /// Whether the output needs a fresh frame once submission becomes possible.
    pub fn needs_frame(&self) -> bool {
        self.dirty || self.animating
    }
    /// Whether a GPU or presentation completion is outstanding.
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }
    /// Reserves one submission for the latest state. Call only when its deadline is due.
    pub fn begin_frame(&mut self) -> Option<FrameToken> {
        if self.pending.is_some() || !self.needs_frame() {
            return None;
        }
        let token = FrameToken(self.next_token);
        self.next_token = self.next_token.wrapping_add(1);
        self.pending = Some(token);
        self.submitted_revision = self.revision;
        self.dirty = false;
        Some(token)
    }
    /// Completes only the matching pending submission; stale completions are ignored.
    pub fn complete(&mut self, token: FrameToken) -> bool {
        if self.pending != Some(token) {
            return false;
        }
        self.pending = None;
        true
    }
    /// Cancels a failed submission and requests a retry from current scene state.
    pub fn failed(&mut self, token: FrameToken) -> bool {
        if !self.complete(token) {
            return false;
        }
        self.dirty = true;
        true
    }
    /// Latest scene revision observed by the last admitted frame.
    pub fn submitted_revision(&self) -> u64 {
        self.submitted_revision
    }
}

/// Predicts a render wakeup from presentation timing and measured render budget.
/// Saturating arithmetic makes late wakeups immediately due.
pub fn render_deadline(
    last_presentation: Duration,
    refresh_interval: Duration,
    render_budget: Duration,
) -> Duration {
    last_presentation
        .saturating_add(refresh_interval)
        .saturating_sub(render_budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn damage_during_pending_frame_survives_and_no_fifo_accumulates() {
        let mut scheduler = FrameScheduler::default();
        scheduler.damage();
        let first = scheduler.begin_frame().unwrap();
        for _ in 0..1000 {
            scheduler.damage();
            assert!(scheduler.begin_frame().is_none());
        }
        assert!(scheduler.complete(first));
        let latest = scheduler.begin_frame().unwrap();
        assert_eq!(scheduler.submitted_revision(), 1001);
        assert!(!scheduler.complete(first));
        assert!(scheduler.pending());
        assert!(scheduler.complete(latest));
        assert!(!scheduler.needs_frame());
    }
    #[test]
    fn interruption_preserves_current_position() {
        let a = Rect::new(0, 0, 100, 100).unwrap();
        let b = Rect::new(100, 100, 200, 200).unwrap();
        let mut animation = Animation::new(a, b, Duration::ZERO, Duration::from_millis(100));
        let now = Duration::from_millis(40);
        let displayed = animation.sample(now);
        animation.retarget(a, now, Duration::from_millis(80));
        assert_eq!(animation.sample(now), displayed);
        assert_eq!(
            animation.sample(Duration::from_secs(1)),
            VisualRect::from(a)
        );
    }
    #[test]
    fn animation_handles_immediate_future_and_extreme_timestamps() {
        let a = Rect::new(i32::MIN, i32::MIN, 1, 1).unwrap();
        let b = Rect::new(i32::MAX - 1, i32::MAX - 1, 1, 1).unwrap();
        let immediate = Animation::new(a, b, Duration::MAX, Duration::ZERO);
        assert_eq!(immediate.sample(Duration::ZERO), VisualRect::from(b));
        assert!(immediate.finished(Duration::ZERO));
        let future = Animation::new(a, b, Duration::MAX, Duration::from_secs(1));
        assert_eq!(future.sample(Duration::ZERO), VisualRect::from(a));
        assert!(!future.finished(Duration::ZERO));
        let long = Animation::new(a, b, Duration::ZERO, Duration::MAX);
        let visual = long.sample(Duration::MAX);
        assert_eq!(visual, VisualRect::from(b));
        assert!(visual.x.is_finite() && visual.y.is_finite());
    }
    #[test]
    fn output_admission_and_failure_are_independent() {
        let mut first = FrameScheduler::default();
        let mut second = FrameScheduler::default();
        first.damage();
        second.damage();
        let pending = first.begin_frame().unwrap();
        let other = second.begin_frame().unwrap();
        assert!(first.failed(pending));
        assert!(first.begin_frame().is_some());
        assert!(!first.failed(pending));
        assert!(second.pending());
        assert!(second.complete(other));
        assert!(!second.needs_frame());
        assert_eq!(
            render_deadline(
                Duration::from_millis(100),
                Duration::from_millis(10),
                Duration::from_millis(2)
            ),
            Duration::from_millis(108)
        );
        assert_eq!(
            render_deadline(
                Duration::ZERO,
                Duration::from_millis(10),
                Duration::from_millis(20)
            ),
            Duration::ZERO
        );
        assert_eq!(
            render_deadline(Duration::MAX, Duration::from_secs(1), Duration::ZERO),
            Duration::MAX
        );
    }
    #[test]
    fn failed_submission_keeps_output_dirty() {
        let mut s = FrameScheduler::default();
        s.damage();
        let token = s.begin_frame().unwrap();
        assert!(s.failed(token));
        assert!(s.begin_frame().is_some());
    }
}
