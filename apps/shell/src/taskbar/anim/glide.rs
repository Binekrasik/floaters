//! Controls that glide to a new place when one beside them comes, goes or changes its width.
//!
//! Every control heads for its place in the layout from wherever it is. One that arrives fades in
//! at its place once its neighbours have made room, and one that leaves fades out where it is
//! while they close the gap. Controls that get their new places together move in step.
use std::time::{Duration, Instant};
use thornyui::{
    Rect,
    anim::{Animated, Curve, Easing, Transition},
    geometry::coordinate,
};

/// How the controls at the bar's end move aside and close gaps.
pub(super) const GLIDE: Transition = Transition::millis(250);
/// Starts late enough that the neighbours are most of the way out.
const FADE_IN: Transition = Transition::Timed {
    duration: Duration::from_millis(160),
    easing: Easing::Out(Curve::Cubic),
    delay: Duration::from_millis(90),
};
const FADE_OUT: Transition =
    Transition::timed(Duration::from_millis(100), Easing::Out(Curve::Cubic));

/// Where the layout puts a control, along the bar in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Span {
    pub(crate) x: f32,
    pub(crate) width: f32,
}

impl From<Rect> for Span {
    fn from(rect: Rect) -> Self {
        Self {
            x: coordinate(rect.x),
            width: coordinate(rect.width),
        }
    }
}

/// Where a control is drawn right now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Placement {
    pub(crate) span: Span,
    pub(crate) opacity: f32,
    /// Whether it is on its way along the bar, and so between pixels.
    pub(crate) moves: bool,
}

impl From<Rect> for Placement {
    /// At rest in `rect`.
    fn from(rect: Rect) -> Self {
        Self {
            span: rect.into(),
            opacity: 1.0,
            moves: false,
        }
    }
}

/// One control, with what is needed to keep drawing it after it is gone.
struct Glide<K, C> {
    key: K,
    content: C,
    x: Animated<f32>,
    width: Animated<f32>,
    opacity: Animated<f32>,
}

impl<K, C> Glide<K, C> {
    fn resting(key: K, content: C, span: Span, opacity: f32) -> Self {
        Self {
            key,
            content,
            x: Animated::new(span.x),
            width: Animated::new(span.width),
            opacity: Animated::new(opacity),
        }
    }

    fn head_for(&mut self, span: Span, motion: &Transition, now: Instant) {
        let unseen = self.opacity.value(now) <= 0.0;
        let motion = if unseen { &Transition::Instant } else { motion };
        self.x.animate_to(span.x, motion, now);
        self.width.animate_to(span.width, motion, now);
        self.opacity.animate_to(1.0, &FADE_IN, now);
    }

    fn placement(&self, now: Instant) -> Placement {
        Placement {
            span: Span {
                x: self.x.value(now),
                width: self.width.value(now).max(0.0),
            },
            opacity: self.opacity.value(now).clamp(0.0, 1.0),
            moves: self.x.is_animating(now) || self.width.is_animating(now),
        }
    }
}

/// A set of controls, told apart by `K` and drawn from `C`.
pub(super) struct Glides<K, C> {
    glides: Vec<Glide<K, C>>,
}

impl<K, C> Default for Glides<K, C> {
    fn default() -> Self {
        Self { glides: Vec::new() }
    }
}

impl<K: PartialEq, C> Glides<K, C> {
    /// Sends every control to its place in `wanted` with `motion`, or puts it there at once
    /// without one. Controls missing from `wanted` leave.
    pub(super) fn sync(
        &mut self,
        wanted: impl IntoIterator<Item = (K, C, Span)>,
        motion: Option<&Transition>,
        now: Instant,
    ) {
        let mut previous = std::mem::take(&mut self.glides);
        let Some(motion) = motion else {
            self.glides.extend(
                wanted
                    .into_iter()
                    .map(|(key, content, span)| Glide::resting(key, content, span, 1.0)),
            );
            return;
        };
        for (key, content, span) in wanted {
            let known = previous.iter().position(|glide| glide.key == key);
            let mut glide = match known {
                Some(index) => Glide {
                    content,
                    ..previous.swap_remove(index)
                },
                None => Glide::resting(key, content, span, 0.0),
            };
            glide.head_for(span, motion, now);
            self.glides.push(glide);
        }
        for mut leaving in previous {
            leaving.opacity.animate_to(0.0, &FADE_OUT, now);
            self.glides.push(leaving);
        }
    }

    /// Drops the controls that have faded out; returns whether anything still moves.
    pub(super) fn settle(&mut self, now: Instant) -> bool {
        let mut active = false;
        self.glides.retain_mut(|glide| {
            let fading = glide.opacity.settle(now);
            active |= fading;
            for value in [&mut glide.x, &mut glide.width] {
                active |= value.settle(now);
            }
            fading || glide.opacity.target() > 0.0
        });
        active
    }

    /// Puts every control in its place and drops the leaving ones.
    pub(super) fn snap(&mut self) {
        self.glides.retain_mut(|glide| {
            for value in [&mut glide.x, &mut glide.width, &mut glide.opacity] {
                value.snap(value.target());
            }
            glide.opacity.target() > 0.0
        });
    }

    /// The control `key` at `now`, also while it leaves.
    pub(super) fn placement(&self, key: &K, now: Instant) -> Option<Placement> {
        self.glides
            .iter()
            .find(|glide| glide.key == *key)
            .map(|glide| glide.placement(now))
    }

    /// Every control at `now`, the leaving ones included.
    pub(super) fn iter(&self, now: Instant) -> impl Iterator<Item = (&K, &C, Placement)> {
        self.glides
            .iter()
            .map(move |glide| (&glide.key, &glide.content, glide.placement(now)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: Span = Span {
        x: 100.0,
        width: 20.0,
    };

    fn at(x: f32) -> Span {
        Span { x, ..START }
    }

    fn after(now: Instant, millis: u64) -> Instant {
        now + Duration::from_millis(millis)
    }

    fn placed(glides: &Glides<&str, ()>, key: &'static str, now: Instant) -> Placement {
        glides.placement(&key, now).expect("the control is drawn")
    }

    #[test]
    fn a_control_glides_from_where_it_is_even_when_interrupted() {
        let now = Instant::now();
        let mut glides = Glides::default();
        glides.sync([("a", (), START)], None, now);
        glides.sync([("a", (), at(60.0))], Some(&GLIDE), now);
        assert_eq!(placed(&glides, "a", now).span, START, "no jump");
        let midway = after(now, 60);
        let before = placed(&glides, "a", midway).span.x;
        assert!(before > 60.0 && before < 100.0);
        glides.sync([("a", (), START)], Some(&GLIDE), midway);
        let turned = placed(&glides, "a", midway).span.x;
        assert!((turned - before).abs() < 0.01, "{turned} from {before}");
        let end = after(midway, 300);
        assert!(!glides.settle(end));
        assert_eq!(
            placed(&glides, "a", end),
            Placement {
                span: START,
                opacity: 1.0,
                moves: false
            }
        );
    }

    #[test]
    fn neighbours_that_are_pushed_twice_keep_their_distance() {
        let now = Instant::now();
        let mut glides = Glides::default();
        let row = |x: f32| [("a", (), at(x)), ("b", (), at(x + 20.0))];
        glides.sync(row(100.0), None, now);
        glides.sync(row(76.0), Some(&GLIDE), now);
        glides.sync(row(52.0), Some(&GLIDE), after(now, 80));
        for millis in (80..400).step_by(16) {
            let now = after(now, millis);
            let [a, b] = ["a", "b"].map(|key| placed(&glides, key, now).span.x);
            assert!((b - a - 20.0).abs() < 0.01, "{a} and {b} at {millis} ms");
        }
    }

    #[test]
    fn arriving_and_leaving_controls_fade_in_place() {
        let now = Instant::now();
        let mut glides = Glides::default();
        glides.sync([], Some(&GLIDE), now);
        glides.sync([("a", (), START)], Some(&GLIDE), now);
        assert_eq!(placed(&glides, "a", now).opacity, 0.0);
        assert_eq!(placed(&glides, "a", now).span, START);
        let shown = after(now, 300);
        assert!(!glides.settle(shown));
        assert_eq!(placed(&glides, "a", shown).opacity, 1.0);

        glides.sync([], Some(&GLIDE), shown);
        assert_eq!(placed(&glides, "a", shown).opacity, 1.0, "no jump");
        assert!(glides.settle(after(shown, 50)));
        let half = placed(&glides, "a", after(shown, 50));
        assert!(half.opacity > 0.0 && half.opacity < 1.0);
        assert_eq!(half.span, START);
        assert!(!glides.settle(after(shown, 150)));
        assert_eq!(glides.iter(shown).count(), 0);
    }

    #[test]
    fn a_control_that_comes_back_while_leaving_fades_in_from_where_it_was() {
        let now = Instant::now();
        let mut glides = Glides::default();
        glides.sync([("a", (), START)], None, now);
        glides.sync([], Some(&GLIDE), now);
        let back = after(now, 30);
        let before = placed(&glides, "a", back).opacity;
        glides.sync([("a", (), START)], Some(&GLIDE), back);
        assert!((placed(&glides, "a", back).opacity - before).abs() < 0.01);
        assert!(!glides.settle(after(back, 300)));
        assert_eq!(placed(&glides, "a", after(back, 300)).opacity, 1.0);
    }
}
