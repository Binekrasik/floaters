//! Opening and closing transitions of the shell's popup surfaces.
//!
//! Opacity, the upward lift and the backdrop strength all follow one eased progress, so the blur
//! cannot appear as a bare rectangle before the tint. A [`Glide`] moves a shown surface from where
//! it was drawn to a new place. Nothing runs while no transition is active: the timer starts when
//! one begins and drops itself once none remain.
use crate::{animations, config::schema::Animations};
use std::time::{Duration, Instant};

const START_OPEN: Duration = Duration::from_millis(120);
const START_CLOSE: Duration = Duration::from_millis(90);
const MENU_OPEN: Duration = Duration::from_millis(140);
const MENU_CLOSE: Duration = Duration::from_millis(90);
const TOOLTIP_OPEN: Duration = Duration::from_millis(110);
const TOOLTIP_CLOSE: Duration = Duration::from_millis(70);
const PREVIEW_OPEN: Duration = Duration::from_millis(160);
const PREVIEW_CLOSE: Duration = Duration::from_millis(110);
const GLIDE: Duration = Duration::from_millis(180);

/// How a namespace moves on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Style {
    /// Opacity plus an 8 px upward movement, for Start.
    Lift,
    /// Opacity plus a 6 px upward movement, for menus, which rise out of what opened them.
    Rise,
    /// Opacity plus a 3 px upward movement, for taskbar tooltips.
    Float,
    /// Opacity plus a 12 px upward movement out of the taskbar, for window previews, which
    /// also glide from button to button.
    Slide,
}

impl Style {
    /// The namespace's transition; other surfaces appear and disappear immediately.
    pub(crate) fn of(namespace: &str) -> Option<Self> {
        match namespace {
            "floaters-launcher" => Some(Self::Lift),
            "floaters-menu" => Some(Self::Rise),
            "floaters-tooltip" => Some(Self::Float),
            "floaters-picker" => Some(Self::Slide),
            _ => None,
        }
    }

    fn duration(self, phase: Phase) -> Duration {
        match (self, phase) {
            (Self::Lift, Phase::Opening) => START_OPEN,
            (Self::Lift, Phase::Closing) => START_CLOSE,
            (Self::Rise, Phase::Opening) => MENU_OPEN,
            (Self::Rise, Phase::Closing) => MENU_CLOSE,
            (Self::Float, Phase::Opening) => TOOLTIP_OPEN,
            (Self::Float, Phase::Closing) => TOOLTIP_CLOSE,
            (Self::Slide, Phase::Opening) => PREVIEW_OPEN,
            (Self::Slide, Phase::Closing) => PREVIEW_CLOSE,
        }
    }

    /// How far below its place the surface starts, in logical pixels.
    const fn lift(self) -> f32 {
        match self {
            Self::Lift => 8.0,
            Self::Rise => 6.0,
            Self::Float => 3.0,
            Self::Slide => 12.0,
        }
    }

    /// Whether the surface glides to a new place instead of jumping there.
    pub(crate) const fn glides(self) -> bool {
        matches!(self, Self::Slide)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Opening,
    Closing,
}

/// A transition in progress on one layer surface.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Transition {
    style: Style,
    phase: Phase,
    started: Instant,
    duration: Duration,
    /// Visible fraction at `started`: zero or one, or what a reversed opening had reached.
    from_visible: f32,
}

/// What a surface looks like at one instant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Visual {
    /// Surface and preview opacity, 0 to 1.
    pub(crate) alpha: f32,
    /// Rightward offset in logical pixels.
    pub(crate) x_offset: i32,
    /// Downward offset in logical pixels.
    pub(crate) y_offset: i32,
    /// Strength of the backdrop filter, 0 to 1.
    pub(crate) blur: f32,
}

/// A surface at rest.
pub(crate) const AT_REST: Visual = Visual {
    alpha: 1.0,
    x_offset: 0,
    y_offset: 0,
    blur: 1.0,
};

impl Transition {
    /// Starts `phase`, or `None` when the configuration turns transitions off.
    pub(crate) fn start(
        style: Style,
        phase: Phase,
        settings: &Animations,
        now: Instant,
    ) -> Option<Self> {
        if !settings.enabled || settings.duration_scale <= 0.0 {
            return None;
        }
        Some(Self {
            style,
            phase,
            started: now,
            duration: style.duration(phase).mul_f64(settings.duration_scale),
            from_visible: match phase {
                Phase::Opening => 0.0,
                Phase::Closing => 1.0,
            },
        })
    }

    /// Closes from the visible fraction this surface has reached, so no frame jumps.
    ///
    /// A partly opened surface closes over the matching share of the closing time. `None` means
    /// transitions are off or nothing is left to fade, and the surface can close at once.
    pub(crate) fn close_from(
        style: Style,
        visible: f32,
        settings: &Animations,
        now: Instant,
    ) -> Option<Self> {
        let visible = visible.clamp(0.0, 1.0);
        if visible <= 0.0 {
            return None;
        }
        let closing = Self::start(style, Phase::Closing, settings, now)?;
        Some(Self {
            from_visible: visible,
            duration: closing.duration.mul_f32(visible),
            ..closing
        })
    }

    pub(crate) fn phase(&self) -> Phase {
        self.phase
    }

    pub(crate) fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.duration
    }

    /// The surface's appearance at `now`, using the configured easing.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the eased progress stays in 0..=1 and the offset within the style's lift"
    )]
    pub(crate) fn sample(&self, settings: &Animations, now: Instant) -> Visual {
        let elapsed = now.saturating_duration_since(self.started).as_secs_f64();
        let time = if self.duration.is_zero() {
            1.0
        } else {
            (elapsed / self.duration.as_secs_f64()).clamp(0.0, 1.0)
        };
        let eased = animations::ease(time, settings.curve) as f32;
        let visible = match self.phase {
            Phase::Opening => eased,
            Phase::Closing => self.from_visible * (1.0 - eased),
        };
        Visual {
            alpha: visible,
            x_offset: 0,
            y_offset: ((1.0 - visible) * self.style.lift()).round() as i32,
            blur: visible,
        }
    }
}

/// A shown surface moving from where it was drawn to its new place.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Glide {
    /// Offset from the new place at `started`, in logical pixels.
    from: (f64, f64),
    started: Instant,
    duration: Duration,
}

impl Glide {
    /// Starts a glide from `offset` away from the surface's new place, or `None` when the
    /// configuration turns transitions off.
    pub(crate) fn start(offset: (i32, i32), settings: &Animations, now: Instant) -> Option<Self> {
        if !settings.enabled || settings.duration_scale <= 0.0 || offset == (0, 0) {
            return None;
        }
        Some(Self {
            from: (f64::from(offset.0), f64::from(offset.1)),
            started: now,
            duration: GLIDE.mul_f64(settings.duration_scale),
        })
    }

    pub(crate) fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.duration
    }

    /// The offset from the new place at `now`, using the configured easing.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the offset shrinks from its start, which fits i32"
    )]
    pub(crate) fn offset(&self, settings: &Animations, now: Instant) -> (i32, i32) {
        let elapsed = now.saturating_duration_since(self.started).as_secs_f64();
        let time = if self.duration.is_zero() {
            1.0
        } else {
            (elapsed / self.duration.as_secs_f64()).clamp(0.0, 1.0)
        };
        let remaining = 1.0 - animations::ease(time, settings.curve);
        (
            (self.from.0 * remaining).round() as i32,
            (self.from.1 * remaining).round() as i32,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Animations {
        Animations {
            enabled: true,
            duration_scale: 1.0,
            curve: [0.0, 0.0, 1.0, 1.0],
        }
    }

    #[test]
    fn popup_namespaces_select_their_transition_and_others_have_none() {
        assert_eq!(Style::of("floaters-launcher"), Some(Style::Lift));
        assert_eq!(Style::of("floaters-menu"), Some(Style::Rise));
        assert_eq!(Style::of("floaters-tooltip"), Some(Style::Float));
        assert_eq!(Style::of("floaters-picker"), Some(Style::Slide));
        assert_eq!(Style::of("floaters-taskbar"), None);
        assert_eq!(Style::of("floaters-switcher"), None);
    }

    #[test]
    fn opening_rises_and_closing_falls_over_the_scaled_duration() {
        let start = Instant::now();
        let transition =
            Transition::start(Style::Lift, Phase::Opening, &settings(), start).unwrap();
        let begin = transition.sample(&settings(), start);
        assert_eq!(begin.alpha, 0.0);
        assert_eq!(begin.y_offset, 8);
        let middle = transition.sample(&settings(), start + Duration::from_millis(60));
        assert!((middle.alpha - 0.5).abs() < 0.01);
        assert_eq!(middle.y_offset, 4);
        let end = start + Duration::from_millis(120);
        assert!(transition.finished(end));
        assert_eq!(transition.sample(&settings(), end).y_offset, 0);

        let close = Transition::start(Style::Lift, Phase::Closing, &settings(), start).unwrap();
        assert_eq!(close.sample(&settings(), start).alpha, 1.0);
        assert!(close.finished(start + Duration::from_millis(90)));
        assert_eq!(
            close
                .sample(&settings(), start + Duration::from_millis(90))
                .y_offset,
            8
        );
    }

    #[test]
    fn closing_an_opening_surface_reverses_from_what_is_showing() {
        let settings = settings();
        let start = Instant::now();
        let opening = Transition::start(Style::Lift, Phase::Opening, &settings, start).unwrap();
        let midway = start + Duration::from_millis(60);
        let shown = opening.sample(&settings, midway);
        assert!((shown.alpha - 0.5).abs() < 0.01, "{shown:?}");

        let closing = Transition::close_from(Style::Lift, shown.alpha, &settings, midway).unwrap();
        assert_eq!(closing.phase(), Phase::Closing);
        let first = closing.sample(&settings, midway);
        assert!((first.alpha - shown.alpha).abs() < 0.001, "{first:?}");
        assert_eq!(first.y_offset, shown.y_offset);

        // Half of the 90 ms close remains, and the fade only ever falls.
        let end = midway + Duration::from_millis(45);
        assert!(!closing.finished(midway + Duration::from_millis(44)));
        assert!(closing.finished(end));
        let mut last = first.alpha;
        for millis in (5..=45).step_by(5) {
            let alpha = closing
                .sample(&settings, midway + Duration::from_millis(millis))
                .alpha;
            assert!(alpha < last, "{millis} ms: {alpha} after {last}");
            last = alpha;
        }
        assert!(last.abs() < 0.001);
        assert_eq!(closing.sample(&settings, end).y_offset, 8);
    }

    #[test]
    fn a_glide_eases_from_the_old_place_to_the_new_one() {
        let start = Instant::now();
        let glide = Glide::start((-120, 8), &settings(), start).unwrap();
        assert_eq!(glide.offset(&settings(), start), (-120, 8));
        assert_eq!(
            glide.offset(&settings(), start + Duration::from_millis(90)),
            (-60, 4)
        );
        let end = start + Duration::from_millis(180);
        assert!(!glide.finished(start + Duration::from_millis(179)));
        assert!(glide.finished(end));
        assert_eq!(glide.offset(&settings(), end), (0, 0));
        assert!(Glide::start((0, 0), &settings(), start).is_none());
    }

    #[test]
    fn closing_a_surface_that_has_not_appeared_needs_no_transition() {
        assert!(Transition::close_from(Style::Slide, 0.0, &settings(), Instant::now()).is_none());
    }

    #[test]
    fn disabled_animations_give_no_transition() {
        let mut off = settings();
        off.enabled = false;
        assert!(Transition::start(Style::Slide, Phase::Opening, &off, Instant::now()).is_none());
        assert!(Glide::start((40, 0), &off, Instant::now()).is_none());
        let mut still = settings();
        still.duration_scale = 0.0;
        assert!(Transition::start(Style::Slide, Phase::Opening, &still, Instant::now()).is_none());
    }
}
