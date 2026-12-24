//! The push of a card under a press, the same in the Alt+Tab switcher and the workspace overview.
use std::time::{Duration, Instant};
use thornyui::anim::{Animated, Curve, Easing, Spring, Transition};

/// How much a fully pressed card shrinks.
const SHRINK: f32 = 0.04;
const DOWN: Transition = Transition::timed(Duration::from_millis(110), Easing::Out(Curve::Cubic));
const UP: Transition = Transition::spring(Spring::from_response(0.34, 0.82));

/// A card sinking under a press, or coming back after one.
#[derive(Debug)]
pub struct Press<T> {
    target: T,
    /// 0 at rest, 1 fully pressed.
    level: Animated<f32>,
}

impl<T: Copy + PartialEq> Press<T> {
    /// Moves `press` toward what `pressed` asks for, and drops it once its card is at rest.
    /// `reduced_motion` jumps there.
    pub fn track(press: &mut Option<Self>, pressed: Option<T>, reduced_motion: bool, now: Instant) {
        if let Some(target) = pressed
            && press.as_ref().is_none_or(|press| press.target != target)
        {
            *press = Some(Self {
                target,
                level: Animated::new(0.0),
            });
        }
        let Some(active) = press else {
            return;
        };
        let (level, transition) = match (pressed, reduced_motion) {
            (Some(_), false) => (1.0, &DOWN),
            (None, false) => (0.0, &UP),
            (Some(_), true) => (1.0, &Transition::Instant),
            (None, true) => (0.0, &Transition::Instant),
        };
        active.level.animate_to(level, transition, now);
        if !active.level.settle(now) && pressed.is_none() {
            *press = None;
        }
    }

    /// The card being pushed.
    pub fn target(&self) -> T {
        self.target
    }

    /// The card's size relative to its layout. The release spring overshoots, but a card never
    /// exceeds its layout, where it would cover its neighbours' outline.
    pub fn scale(&self, now: Instant) -> f32 {
        1.0 - SHRINK * self.level.value(now).clamp(0.0, 1.0)
    }

    /// Whether the size still changes on its own.
    pub fn is_animating(&self, now: Instant) -> bool {
        self.level.is_animating(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_shrinks_its_card_and_a_cancelled_one_returns_to_rest() {
        let start = Instant::now();
        let later = |ms| start + Duration::from_millis(ms);
        let is = |press: &Option<Press<u64>>, now, scale: f32| {
            press
                .as_ref()
                .is_some_and(|press| (press.scale(now) - scale).abs() < 1.0e-4)
        };
        let mut press = None;
        Press::track(&mut press, Some(1), false, start);
        assert!(is(&press, start, 1.0));
        Press::track(&mut press, Some(1), false, later(500));
        assert!(is(&press, later(500), 0.96), "4% smaller");
        assert!(
            press
                .as_ref()
                .is_some_and(|press| !press.is_animating(later(500)))
        );

        Press::track(&mut press, None, false, later(500));
        assert!(press.is_some(), "the card springs back");
        for ms in (500..3000).step_by(8) {
            assert!(
                press
                    .as_ref()
                    .is_none_or(|press| press.scale(later(ms)) <= 1.0)
            );
            Press::track(&mut press, None, false, later(ms));
        }
        assert!(press.is_none());

        Press::track(&mut press, Some(1), true, start);
        assert!(is(&press, start, 0.96), "reduced motion jumps");
        Press::track(&mut press, None, true, start);
        assert!(press.is_none());
    }
}
