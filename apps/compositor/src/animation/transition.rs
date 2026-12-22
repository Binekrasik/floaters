//! How a window moves between two rectangles over time.
use floaters_core::{Placement, Rect};
use smithay::utils::{Logical, Point, Rectangle};
use std::time::{Duration, Instant};

#[cfg(test)]
pub(super) const WINDOW_EASING: [f64; 4] = [0.143, 0.737, 0.397, 1.0];
const MINIMIZE_END: [f64; 4] = [1.0, 1.0, 0.48, 0.49];
pub(super) const RESTORE_START: [f64; 4] = [1.0, 1.0, 0.22, 0.21];
pub(super) const OPEN_SCALE: f64 = 0.9;
pub(super) const CLOSE_SCALE: f64 = 0.9;
pub(super) const FADE_IN_DURATION: Duration = Duration::from_millis(83);

/// The output edge a minimize target sits against, such as the edge a taskbar is docked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}
impl Edge {
    /// The edge of `area` nearest `target`'s centre.
    pub(super) fn nearest(area: Rect, target: VisualRect) -> Self {
        let (x, y) = (target.x + target.w / 2.0, target.y + target.h / 2.0);
        [
            (Self::Top, y - f64::from(area.y())),
            (
                Self::Bottom,
                f64::from(area.y()) + f64::from(area.height()) - y,
            ),
            (Self::Left, x - f64::from(area.x())),
            (
                Self::Right,
                f64::from(area.x()) + f64::from(area.width()) - x,
            ),
        ]
        .into_iter()
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map_or(Self::Bottom, |(edge, _)| edge)
    }
}

/// Where a window minimizes to: a taskbar entry and the output edge it sits against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MinimizeTarget {
    pub(super) rect: VisualRect,
    pub(super) edge: Edge,
}

#[derive(Clone, Copy)]
pub(super) enum TransitionKind {
    Open,
    Close,
    Minimize(Edge),
    Restore,
    Maximize,
    MaximizedResizeRetarget,
    RestoreMaximized,
    Placement,
}
impl TransitionKind {
    pub(super) fn placement(from: Placement, to: Placement, ongoing: Option<Self>) -> Self {
        if from != to && to == Placement::Maximized {
            Self::Maximize
        } else if from != to && from == Placement::Maximized {
            Self::RestoreMaximized
        } else if from == to && ongoing.is_some_and(Self::resizes_maximized) {
            Self::MaximizedResizeRetarget
        } else {
            Self::Placement
        }
    }
    pub(super) fn duration(self) -> Duration {
        match self {
            Self::Open | Self::Minimize(_) => Duration::from_millis(167),
            Self::Close => Duration::from_millis(120),
            Self::Placement | Self::MaximizedResizeRetarget => Duration::from_millis(200),
            Self::Restore | Self::RestoreMaximized => Duration::from_millis(250),
            Self::Maximize => Duration::from_millis(300),
        }
    }
    pub(super) fn fade_duration(self) -> Duration {
        match self {
            Self::Open | Self::Placement | Self::MaximizedResizeRetarget => FADE_IN_DURATION,
            Self::Close
            | Self::Minimize(_)
            | Self::Restore
            | Self::Maximize
            | Self::RestoreMaximized => self.duration(),
        }
    }
    pub(super) fn resizes_maximized(self) -> bool {
        matches!(
            self,
            Self::Maximize | Self::MaximizedResizeRetarget | Self::RestoreMaximized
        )
    }
}

/// The configured easing at `time` in 0..=1.
pub(crate) fn ease(time: f64, curve: [f64; 4]) -> f64 {
    cubic_bezier(time, curve)
}

pub(super) fn cubic_bezier(time: f64, [x1, y1, x2, y2]: [f64; 4]) -> f64 {
    if time <= 0.0 || time >= 1.0 {
        return time.clamp(0.0, 1.0);
    }
    let coordinate = |t: f64, p1, p2| {
        3.0 * (1.0 - t).powi(2) * t * p1 + 3.0 * (1.0 - t) * t * t * p2 + t.powi(3)
    };
    let (mut low, mut high) = (0.0, 1.0);
    // Time is the curve's x coordinate; using time directly as its parameter changes the easing.
    for _ in 0..24 {
        let mid = f64::midpoint(low, high);
        if coordinate(mid, x1, x2) < time {
            low = mid;
        } else {
            high = mid;
        }
    }
    coordinate(f64::midpoint(low, high), y1, y2)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct VisualRect {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) w: f64,
    pub(crate) h: f64,
    pub(crate) opacity: f32,
}
impl From<Rect> for VisualRect {
    fn from(rect: Rect) -> Self {
        Self {
            x: f64::from(rect.x()),
            y: f64::from(rect.y()),
            w: f64::from(rect.width()),
            h: f64::from(rect.height()),
            opacity: 1.0,
        }
    }
}
impl VisualRect {
    pub(crate) fn rounded_rect(self) -> Option<Rect> {
        let coordinates = [self.x, self.y, self.w.max(1.0), self.h.max(1.0)];
        if coordinates.iter().any(|value| {
            !value.is_finite()
                || value.round() < f64::from(i32::MIN)
                || value.round() > f64::from(i32::MAX)
        }) {
            return None;
        }
        let rect = Rectangle::<f64, Logical>::new(
            (self.x, self.y).into(),
            (self.w.max(1.0), self.h.max(1.0)).into(),
        )
        .to_i32_round::<i32>();
        Rect::new(
            rect.loc.x,
            rect.loc.y,
            u32::try_from(rect.size.w).ok()?,
            u32::try_from(rect.size.h).ok()?,
        )
        .ok()
    }
    pub(crate) fn untransform(self, rect: Rect, point: Point<f64, Logical>) -> Point<f64, Logical> {
        (
            f64::from(rect.x()) + (point.x - self.x) * f64::from(rect.width()) / self.w,
            f64::from(rect.y()) + (point.y - self.y) * f64::from(rect.height()) / self.h,
        )
            .into()
    }
    pub(super) fn inset(self, factor: f64) -> Self {
        Self {
            x: self.x + self.w * (1.0 - factor) / 2.0,
            y: self.y + self.h * (1.0 - factor) / 2.0,
            w: self.w * factor,
            h: self.h * factor,
            opacity: self.opacity,
        }
    }
    pub(super) fn faded(mut self) -> Self {
        self.opacity = 0.0;
        self
    }
    /// This rect moved so the middle of its side facing `edge` meets the middle of the side of
    /// `target` facing away from it, as a window shrinks into its taskbar entry.
    pub(super) fn docked(self, edge: Edge, target: Self) -> Self {
        let (x, y) = (target.x + target.w / 2.0, target.y + target.h / 2.0);
        let (x, y) = match edge {
            Edge::Bottom => (x - self.w / 2.0, target.y - self.h),
            Edge::Top => (x - self.w / 2.0, target.y + target.h),
            Edge::Left => (target.x + target.w, y - self.h / 2.0),
            Edge::Right => (target.x - self.w, y - self.h / 2.0),
        };
        Self { x, y, ..self }
    }
    pub(super) fn geometry_toward(self, target: Self, [x, y, w, h]: [f64; 4]) -> Self {
        if x >= 1.0 && y >= 1.0 && w >= 1.0 && h >= 1.0 {
            return Self {
                opacity: self.opacity,
                ..target
            };
        }
        let mix = |from, to, progress| from + (to - from) * progress;
        Self {
            x: mix(self.x, target.x, x),
            y: mix(self.y, target.y, y),
            w: mix(self.w, target.w, w),
            h: mix(self.h, target.h, h),
            opacity: self.opacity,
        }
    }
    pub(super) fn minimized(self, area: Rect) -> Self {
        Self {
            x: self.x + self.w * 0.4,
            y: f64::from(area.y()) + f64::from(area.height()) - 8.0,
            w: self.w * 0.2,
            h: self.h * 0.2,
            opacity: 0.0,
        }
    }
}
pub(super) struct Transition {
    pub(super) settings: crate::config::schema::Animations,
    pub(super) from: VisualRect,
    pub(super) to: VisualRect,
    pub(super) started: Instant,
    pub(super) kind: TransitionKind,
}
impl Transition {
    pub(super) fn sample(&self, now: Instant) -> VisualRect {
        let elapsed = now.saturating_duration_since(self.started);
        if self.settings.duration_scale == 0.0 {
            return self.to;
        }
        let time = (elapsed.as_secs_f64()
            / (self.kind.duration().as_secs_f64() * self.settings.duration_scale))
            .clamp(0.0, 1.0);
        let progress = cubic_bezier(time, self.settings.curve);
        let fade_time = elapsed.as_secs_f64()
            / (self.kind.fade_duration().as_secs_f64() * self.settings.duration_scale);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Opacity uses f32 precision for progress bounded to 0..=1."
        )]
        let fade = cubic_bezier(fade_time, self.settings.curve) as f32;
        let target = if let TransitionKind::Minimize(edge) = self.kind {
            self.from
                .geometry_toward(self.to, MINIMIZE_END)
                .docked(edge, self.to)
        } else {
            self.to
        };
        let opacity = if fade >= 1.0 {
            self.to.opacity
        } else {
            self.from.opacity + (self.to.opacity - self.from.opacity) * fade
        };
        VisualRect {
            opacity,
            ..self.from.geometry_toward(target, [progress; 4])
        }
    }
    pub(super) fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started)
            >= self.kind.duration().mul_f64(self.settings.duration_scale)
    }
}
