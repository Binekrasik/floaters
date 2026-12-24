//! Decides which backdrops can keep their last capture.
use super::{Fade, REFRESH};
use floaters_vulkan::{BackdropCache, BlurSettings};
use smithay::{
    backend::renderer::{element::Id, utils::CommitCounter},
    reexports::wayland_server::backend::ObjectId,
    utils::{Buffer, Physical, Rectangle, Transform},
};
use std::time::Instant;

/// What a backdrop belongs to; one key yields the same element [`Id`] on every frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackdropKey {
    /// A layer surface's background, keyed by its `wl_surface`.
    Layer(ObjectId),
    /// The window tiling preview shown during a drag.
    TilingPreview,
    /// The Alt+Tab switcher's translucent panel.
    Switcher,
    /// A window's card in the workspace overview.
    OverviewCard(floaters_core::WindowId),
    /// The overview's workspace strip.
    OverviewStrip,
    /// The desktop snapshot behind a secure prompt, blurred once when secure mode starts.
    SecureSnapshot,
    /// The card of a compositor prompt.
    Prompt,
    /// The display confirmation card.
    ConfirmCard,
    /// The whole output behind the logging out screen.
    LogoutScreen,
}
impl BackdropKey {
    /// Whether the backdrop shows captures even while live blur is on. The overview's cards cover
    /// much of the output, only the wallpaper is behind them, and they have to keep up with a swipe.
    /// The logging out screen covers all of it for as long as apps take to close.
    pub(super) fn is_captured(&self) -> bool {
        matches!(self, Self::OverviewCard(_) | Self::LogoutScreen)
    }
}

#[derive(Debug)]
pub(super) struct Entry {
    pub(super) key: BackdropKey,
    pub(super) id: Id,
    pub(super) commit: CommitCounter,
    /// The frame that last requested this key.
    pub(super) frame: Option<u64>,
    pub(super) shape: Option<Shape>,
    /// Elements intersecting the sample area in the previous signed frame, front to back.
    pub(super) inputs: Vec<Input>,
    /// How many of `inputs` lie in front of the backdrop.
    pub(super) front: usize,
    pub(super) cache: Cache,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Shape {
    pub(super) region: Rectangle<i32, Physical>,
    pub(super) radius: f32,
    pub(super) settings: BlurSettings,
    pub(super) sample: Rectangle<i32, Physical>,
    pub(super) appearance: u64,
}

/// Captures of one backdrop, used while live blur is suspended.
#[derive(Debug, Default)]
pub(super) struct Cache {
    /// Captures alternate between both images; `front` indexes the one shown.
    images: [BackdropCache; 2],
    front: usize,
    /// Region, radius and full-strength settings of the front capture.
    pub(super) shown: Option<(Rectangle<i32, Physical>, f32, BlurSettings)>,
    captured_at: Option<Instant>,
    /// Whether elements behind the backdrop changed since the last capture.
    pub(super) stale: bool,
    pub(super) fade: Option<Fade>,
    /// Changes whenever what the backdrop draws changes while its shape stays.
    pub(super) appearance: u64,
}

/// What a backdrop element draws, in order.
#[derive(Debug, Default)]
pub(super) struct Plan {
    /// Blur the region in place with the element's settings.
    pub(super) live: bool,
    /// Capture the region with these settings into the cache.
    pub(super) capture: Option<(BackdropCache, BlurSettings)>,
    /// Caches drawn over the region with their alpha.
    pub(super) layers: Vec<(BackdropCache, f32)>,
}

impl Cache {
    /// Decides what a backdrop of `region` draws at `now` and advances fades and captures.
    /// `settings` are at full strength; `strength` scales the cached blur's alpha. `filled`
    /// tells whether a submitted frame captured into a cache.
    #[expect(
        clippy::too_many_arguments,
        reason = "the backdrop's request, the output's state and the capture check"
    )]
    pub(super) fn plan(
        &mut self,
        suspended: bool,
        now: Instant,
        region: Rectangle<i32, Physical>,
        radius: f32,
        settings: BlurSettings,
        strength: f32,
        filled: &dyn Fn(&BackdropCache) -> bool,
    ) -> Plan {
        let front = self.front;
        let back = 1 - front;
        if !suspended {
            if let Some(Fade::Out(start)) = self.fade
                && filled(&self.images[front])
            {
                let progress = Fade::progress(start, now);
                if progress < 1.0 {
                    self.appearance = self.appearance.wrapping_add(1);
                    let image = self.images[front].clone();
                    return Plan {
                        live: true,
                        capture: None,
                        layers: vec![(image, strength * (1.0 - progress))],
                    };
                }
            }
            if self.shown.is_some() || self.fade.is_some() {
                *self = Self {
                    appearance: self.appearance.wrapping_add(1),
                    stale: self.stale,
                    ..Self::default()
                };
            }
            return Plan {
                live: true,
                ..Plan::default()
            };
        }
        match self.fade {
            Some(Fade::In(start)) if Fade::progress(start, now) >= 1.0 => {
                self.front = back;
                self.fade = None;
                self.appearance = self.appearance.wrapping_add(1);
            }
            Some(Fade::Out(_)) => self.fade = None,
            _ => {}
        }
        let (front, back) = (self.front, 1 - self.front);
        let shown = Some((region, radius, settings));
        if !filled(&self.images[front]) || self.shown != shown {
            // Nothing to show yet, or a capture of another region: show a new one at once.
            self.front = back;
            self.fade = None;
            self.shown = shown;
            self.captured_at = Some(now);
            self.stale = false;
            self.appearance = self.appearance.wrapping_add(1);
            let image = self.images[back].clone();
            return Plan {
                live: false,
                capture: Some((image.clone(), settings)),
                layers: vec![(image, strength)],
            };
        }
        let shown = (self.images[front].clone(), strength);
        if self.fade.is_none() && self.refresh_due(now) {
            self.fade = Some(Fade::In(now));
            self.captured_at = Some(now);
            self.stale = false;
            self.appearance = self.appearance.wrapping_add(1);
            return Plan {
                live: false,
                capture: Some((self.images[back].clone(), settings)),
                layers: vec![shown],
            };
        }
        let mut layers = vec![shown];
        if let Some(Fade::In(start)) = self.fade {
            self.appearance = self.appearance.wrapping_add(1);
            let progress = Fade::progress(start, now);
            layers.push((self.images[back].clone(), strength * progress));
        }
        Plan {
            live: false,
            capture: None,
            layers,
        }
    }

    /// Whether a suspended backdrop should capture again at `now`.
    fn refresh_due(&self, now: Instant) -> bool {
        self.stale
            && self
                .captured_at
                .is_none_or(|at| now.saturating_duration_since(at) >= REFRESH)
    }

    /// When the backdrop needs another frame for a fade or a capture, if it does.
    pub(super) fn next_frame(&self, suspended: bool, now: Instant) -> Option<Instant> {
        if self.fade.is_some() {
            return Some(now);
        }
        (suspended && self.stale && self.shown.is_some())
            .then(|| self.captured_at.map_or(now, |at| at + REFRESH))
    }
}

/// Everything about an element that smithay's damage tracker compares between frames, except
/// its opaque regions, which change only together with its commit or alpha.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Input {
    pub(super) id: Id,
    pub(super) commit: CommitCounter,
    pub(super) geometry: Rectangle<i32, Physical>,
    pub(super) src: Rectangle<f64, Buffer>,
    pub(super) transform: Transform,
    pub(super) alpha: f32,
    /// Position among the elements that intersect the output, which approximates the tracker's
    /// z-index; the tracker also skips fully occluded elements, which the partial-damage check
    /// covers.
    pub(super) z: usize,
}

/// Whether two input lists show the same elements, ignoring z-indices, which shift whenever
/// an element anywhere in front appears or goes.
pub(super) fn same_content(a: &[Input], b: &[Input]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.id == b.id
                && a.commit == b.commit
                && a.geometry == b.geometry
                && a.src == b.src
                && a.transform == b.transform
                && a.alpha.to_bits() == b.alpha.to_bits()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::blur::FADE;

    fn settings() -> BlurSettings {
        BlurSettings::new(4.0, 2, 1.0, 1.0, [0.0; 3]).unwrap()
    }

    fn region(x: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, 10).into(), (40, 20).into())
    }

    /// Plans a frame at `now` and marks its capture filled, as a submitted frame would.
    fn frame(
        cache: &mut Cache,
        filled: &mut Vec<BackdropCache>,
        suspended: bool,
        now: Instant,
        x: i32,
    ) -> Plan {
        let check = filled.clone();
        let plan = cache.plan(suspended, now, region(x), 4.0, settings(), 1.0, &|image| {
            check.iter().any(|other| other.ptr_eq(image))
        });
        if let Some((image, _)) = &plan.capture {
            filled.push(image.clone());
        }
        plan
    }

    fn alphas(plan: &Plan) -> Vec<f32> {
        plan.layers.iter().map(|(_, alpha)| *alpha).collect()
    }

    #[test]
    fn suspended_backdrops_capture_once_and_refresh_with_a_blend() {
        let (mut cache, mut filled) = (Cache::default(), Vec::new());
        let start = Instant::now();
        let live = frame(&mut cache, &mut filled, false, start, 0);
        assert!(live.live && live.capture.is_none() && live.layers.is_empty());

        // The first suspended frame captures and shows the capture at once.
        let first = frame(&mut cache, &mut filled, true, start, 0);
        assert!(!first.live);
        let (captured, _) = first.capture.as_ref().unwrap();
        assert!(first.layers[0].0.ptr_eq(captured));
        // Later frames show it without filtering.
        let steady = frame(&mut cache, &mut filled, true, start + FADE, 0);
        assert!(steady.capture.is_none());
        assert_eq!(alphas(&steady), [1.0]);
        assert_eq!(cache.next_frame(true, start + FADE), None);

        // Content behind changed: wait out the refresh interval, then blend a capture in.
        cache.stale = true;
        let early = start + REFRESH / 2;
        assert!(
            frame(&mut cache, &mut filled, true, early, 0)
                .capture
                .is_none()
        );
        assert_eq!(cache.next_frame(true, early), Some(start + REFRESH));
        let refresh = start + REFRESH;
        let refreshed = frame(&mut cache, &mut filled, true, refresh, 0);
        let (back, _) = refreshed.capture.as_ref().unwrap();
        assert!(
            !back.ptr_eq(captured),
            "captures alternate between both images"
        );
        assert_eq!(
            alphas(&refreshed),
            [1.0],
            "the old capture stays until the blend"
        );
        assert_eq!(cache.next_frame(true, refresh), Some(refresh));
        let blending = frame(&mut cache, &mut filled, true, refresh + FADE / 2, 0);
        assert!(blending.capture.is_none());
        assert!(blending.layers[1].0.ptr_eq(back));
        assert!((blending.layers[1].1 - 0.5).abs() < 0.01);
        let done = frame(&mut cache, &mut filled, true, refresh + FADE, 0);
        assert_eq!(done.layers.len(), 1);
        assert!(done.layers[0].0.ptr_eq(back));
        assert_eq!(cache.next_frame(true, refresh + FADE), None);
    }

    #[test]
    fn moved_backdrops_capture_at_once() {
        let (mut cache, mut filled) = (Cache::default(), Vec::new());
        let start = Instant::now();
        let _ = frame(&mut cache, &mut filled, true, start, 0);
        let moved = frame(&mut cache, &mut filled, true, start, 5);
        let (image, _) = moved.capture.as_ref().unwrap();
        assert_eq!(moved.layers.len(), 1);
        assert!(moved.layers[0].0.ptr_eq(image));
    }

    #[test]
    fn returning_live_blur_fades_the_last_capture_out() {
        let (mut cache, mut filled) = (Cache::default(), Vec::new());
        let start = Instant::now();
        let _ = frame(&mut cache, &mut filled, true, start, 0);
        cache.fade = Some(Fade::Out(start));
        let fading = frame(&mut cache, &mut filled, false, start + FADE / 2, 0);
        assert!(fading.live && fading.capture.is_none());
        assert!((alphas(&fading)[0] - 0.5).abs() < 0.01);
        let live = frame(&mut cache, &mut filled, false, start + FADE, 0);
        assert!(live.live && live.layers.is_empty());
        assert!(cache.shown.is_none(), "live blur drops the captures");
    }
}
