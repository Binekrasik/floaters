//! Backdrop blur elements, and the damage, occlusion and scanout rules that keep their filter
//! inputs in the composited buffer.
//!
//! A backdrop blurs its region from the pixels already drawn beneath it and reads
//! [`BlurSettings::reach`] physical pixels around the region. Its sample area is the region
//! expanded by that reach on all sides and clipped to the output. [`Backdrops::finish`] applies
//! one of two modes to a frame's front-to-back element list:
//!
//! - [`BackdropMode::Scoped`]: a backdrop's geometry is its sample area, and its commit counter
//!   changes whenever its region, radius, settings or any element intersecting the sample area
//!   changes, so the damage tracker redraws the whole sample area beneath it before the blur
//!   runs. Elements intersecting a sample area lose scanout eligibility (cursors keep it), and
//!   elements in front of a backdrop do not occlude its sample area. Everything else keeps its
//!   own damage, occlusion and scanout, so a frame whose damage misses every sample area renders
//!   exactly as it would without blur.
//! - [`BackdropMode::FullDamage`]: every frame with a backdrop repaints the whole output without
//!   occlusion, for a renderer whose blur needs the complete frame.
//!
//! Some damage cannot be predicted from the scene: smithay's damage shaping merges nearby
//! rectangles, and DRM plane reassignment damages the reassigned element. When such damage
//! reaches only part of a sample area, [`BackdropElement::draw`] aborts the frame with
//! [`Error::PartialBackdrop`] before submission, so the caller resets buffer ages and renders
//! the frame once with full damage without consuming a GPU flight or presenting a broken frame.
//!
//! A backdrop whose region opaque elements in front cover completely contributes nothing, so
//! [`Backdrops::finish`] leaves it out of the frame. Its filter cost and its hold on scanout end
//! with it, whatever covers it: a fullscreen window, a panel above, or the layer's own opaque fill.
//!
//! [`Backdrops`] is per output and outlives frames: each [`BackdropKey`] keeps one [`Id`], its
//! commit counter and the inputs it saw in the previous frame. Keys absent from a frame are
//! dropped when the frame finishes. Coordinates are output-local physical pixels at scale 1,
//! which both render paths use.
//!
//! While the output suspends live blur under load ([`Backdrops::begin`]), each backdrop shows
//! a capture of its blurred region instead of filtering every frame. The first frame captures
//! at once, and so does a frame whose region or settings changed. When elements behind the
//! backdrop change, it captures again at most every [`REFRESH`] and blends the new capture in
//! over [`FADE`]. When live blur returns, the last capture fades out over it.
use super::SceneElement;
use floaters_vulkan::{BackdropCache, BlurSettings, Error, VulkanFrame, VulkanRenderer};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    reexports::{
        calloop::{
            LoopHandle,
            timer::{TimeoutAction, Timer},
        },
        wayland_server::backend::ObjectId,
    },
    utils::{Buffer, Physical, Rectangle, Scale, Size, Transform},
};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};

/// Scoped mode tracks at most this many backdrops per frame, one bit each in a
/// [`ScopedElement`]'s mask; a frame with more uses full damage.
const MAX_SCOPED_BACKDROPS: usize = 64;
/// Shortest time between captures of a backdrop whose content behind changes while live
/// blur is suspended.
pub(crate) const REFRESH: Duration = Duration::from_millis(300);
/// How long a new capture takes to blend in, and the last one to fade out over live blur.
pub(crate) const FADE: Duration = Duration::from_millis(150);

fn scale() -> Scale<f64> {
    1.0.into()
}

/// How a frame with backdrops keeps the blur's inputs intact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackdropMode {
    /// Repaint only sample areas whose inputs changed.
    Scoped,
    /// Repaint the whole output without occlusion on every frame with a backdrop.
    FullDamage,
}
impl BackdropMode {
    pub(crate) fn of(renderer: &VulkanRenderer) -> Self {
        if renderer.backdrop_needs_full_damage() {
            Self::FullDamage
        } else {
            Self::Scoped
        }
    }
}

/// What a backdrop belongs to; one key yields the same element [`Id`] on every frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackdropKey {
    /// A layer surface's background, keyed by its `wl_surface`.
    Layer(ObjectId),
    /// The window tiling preview shown during a drag.
    TilingPreview,
    /// The Alt+Tab switcher's translucent panel.
    Switcher,
    /// The desktop snapshot behind a secure prompt, blurred once when secure mode starts.
    SecureSnapshot,
}

/// Per-output backdrop state that outlives frames.
///
/// Each frame calls [`Backdrops::element`] for every backdrop it draws, then
/// [`Backdrops::finish`] once on the complete element list. In scoped mode a steady-state
/// frame allocates its list of sample areas, shared by every wrapped element, and one box for
/// each element that intersects a sample area; scratch buffers are reused across frames.
#[derive(Debug, Default)]
pub(crate) struct Backdrops {
    entries: Vec<Entry>,
    /// Number of finished frames; entries requested in the current frame hold this value.
    frame: u64,
    /// Scratch: geometry and visible z-index of every element in the current frame.
    layout: Vec<Placement>,
    /// Scratch: element indices of the current frame's backdrops, front to back.
    indices: Vec<usize>,
    /// Scratch: the signature being built, swapped into an entry when it differs.
    inputs: Vec<Input>,
    /// Scratch: whether each backdrop in `indices` repaints its sample area this frame.
    dirty: Vec<bool>,
    /// Scratch: accumulated opaque rectangles in front of the current element during `scope`.
    opaque: Vec<Rectangle<i32, Physical>>,
    /// Whether the output suspends live blur; see [`Self::begin`].
    suspended: bool,
    /// When the current frame is drawn.
    now: Option<Instant>,
    /// When the pending refresh timer fires.
    timer: Option<Instant>,
    /// How the scene's logical regions map to the output's physical pixels; `None` is 1:1.
    placement: Option<crate::outputs::layout::ScenePlacement>,
}

#[derive(Debug)]
struct Entry {
    key: BackdropKey,
    id: Id,
    commit: CommitCounter,
    /// The frame that last requested this key.
    frame: Option<u64>,
    shape: Option<Shape>,
    /// Elements intersecting the sample area in the previous signed frame, front to back.
    inputs: Vec<Input>,
    /// How many of `inputs` lie in front of the backdrop.
    front: usize,
    cache: Cache,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    region: Rectangle<i32, Physical>,
    radius: f32,
    settings: BlurSettings,
    sample: Rectangle<i32, Physical>,
    appearance: u64,
}

/// Captures of one backdrop, used while live blur is suspended.
#[derive(Debug, Default)]
struct Cache {
    /// Captures alternate between both images; `front` indexes the one shown.
    images: [BackdropCache; 2],
    front: usize,
    /// Region, radius and full-strength settings of the front capture.
    shown: Option<(Rectangle<i32, Physical>, f32, BlurSettings)>,
    captured_at: Option<Instant>,
    /// Whether elements behind the backdrop changed since the last capture.
    stale: bool,
    fade: Option<Fade>,
    /// Changes whenever what the backdrop draws changes while its shape stays.
    appearance: u64,
}

#[derive(Clone, Copy, Debug)]
enum Fade {
    /// The back capture blends in over the front one.
    In(Instant),
    /// The front capture fades out over live blur.
    Out(Instant),
}

impl Fade {
    /// Progress from 0 to 1 at `now`.
    fn progress(start: Instant, now: Instant) -> f32 {
        (now.saturating_duration_since(start).as_secs_f32() / FADE.as_secs_f32()).min(1.0)
    }
}

/// What a backdrop element draws, in order.
#[derive(Debug, Default)]
struct Plan {
    /// Blur the region in place with the element's settings.
    live: bool,
    /// Capture the region with these settings into the cache.
    capture: Option<(BackdropCache, BlurSettings)>,
    /// Caches drawn over the region with their alpha.
    layers: Vec<(BackdropCache, f32)>,
}

impl Cache {
    /// Decides what a backdrop of `region` draws at `now` and advances fades and captures.
    /// `settings` are at full strength; `strength` scales the cached blur's alpha. `filled`
    /// tells whether a submitted frame captured into a cache.
    #[expect(
        clippy::too_many_arguments,
        reason = "the backdrop's request, the output's state and the capture check"
    )]
    fn plan(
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
    fn next_frame(&self, suspended: bool, now: Instant) -> Option<Instant> {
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
struct Input {
    id: Id,
    commit: CommitCounter,
    geometry: Rectangle<i32, Physical>,
    src: Rectangle<f64, Buffer>,
    transform: Transform,
    alpha: f32,
    /// Position among the elements that intersect the output, which approximates the tracker's
    /// z-index; the tracker also skips fully occluded elements, which the partial-damage check
    /// covers.
    z: usize,
}

/// Whether two input lists show the same elements, ignoring z-indices, which shift whenever
/// an element anywhere in front appears or goes.
fn same_content(a: &[Input], b: &[Input]) -> bool {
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

#[derive(Clone, Copy, Debug)]
struct Placement {
    geometry: Rectangle<i32, Physical>,
    /// Visible z-index matching `OutputDamageTracker`, or `None` when off-output or occluded.
    z: Option<usize>,
    /// Bit `i` set: this element is in front of the backdrop owning `samples[i]` and overlaps it.
    uncover: u64,
    /// Whether this non-backdrop element overlaps any backdrop's sample area.
    touches: bool,
}

impl Backdrops {
    /// Starts a frame drawn at `now` on an output that suspends live blur or not. Ending a
    /// suspension fades each backdrop's last capture out over its live blur.
    pub(crate) fn begin(&mut self, suspended: bool, now: Instant) {
        if self.suspended && !suspended {
            for entry in &mut self.entries {
                if entry.cache.shown.is_some() {
                    entry.cache.fade = Some(Fade::Out(now));
                }
            }
        }
        self.suspended = suspended;
        self.now = Some(now);
    }

    /// Maps regions requested from now on through `placement`, so backdrops of a scaled
    /// output blur its physical pixels.
    pub(crate) fn place(&mut self, placement: crate::outputs::layout::ScenePlacement) {
        self.placement = (!placement.is_identity()).then_some(placement);
    }

    /// When the output should draw again for a backdrop's fade or capture, if it should.
    pub(crate) fn next_frame(&self, now: Instant) -> Option<Instant> {
        self.entries
            .iter()
            .filter_map(|entry| entry.cache.next_frame(self.suspended, now))
            .min()
    }

    /// Asks for the frame [`Self::next_frame`] wants after a rendered frame: through `request`
    /// when it is due, or from a timer on `handle` that redraws every output.
    pub(crate) fn schedule(
        &mut self,
        handle: &LoopHandle<'static, crate::state::State>,
        request: impl FnOnce(),
    ) {
        let now = Instant::now();
        let Some(at) = self.next_frame(now) else {
            return;
        };
        if at <= now {
            request();
            return;
        }
        // A pending timer that fires no later already covers this frame.
        if self.timer.is_some_and(|timer| timer > now && timer <= at) {
            return;
        }
        let timer = Timer::from_deadline(at);
        match handle.insert_source(timer, |_, (), state| {
            state.request_redraw();
            TimeoutAction::Drop
        }) {
            Ok(_) => self.timer = Some(at),
            Err(error) => tracing::warn!(error = ?error.error, "register backdrop refresh timer"),
        }
    }

    /// A backdrop that blurs `region` with corners of `radius` scene pixels (zero for a
    /// rectangle) using `settings` at `strength` from 0 to 1, with the stable [`Id`] of `key`.
    /// [`Self::place`] decides how scene pixels map to physical ones.
    ///
    /// Returns `None`, and logs, when `key` was already requested in this frame.
    pub(crate) fn element(
        &mut self,
        key: BackdropKey,
        region: Rectangle<i32, Physical>,
        radius: f32,
        settings: BlurSettings,
        strength: f32,
    ) -> Option<BackdropElement> {
        let (region, radius) = match self.placement {
            Some(placement) => (placement.rect(region), placement.length(radius)),
            None => (region, radius),
        };
        let frame = self.frame;
        let (suspended, now) = (self.suspended, self.now.unwrap_or_else(Instant::now));
        let index = if let Some(index) = self.entries.iter().position(|entry| entry.key == key) {
            index
        } else {
            self.entries.push(Entry {
                key: key.clone(),
                id: Id::new(),
                commit: CommitCounter::default(),
                frame: None,
                shape: None,
                inputs: Vec::new(),
                front: 0,
                cache: Cache::default(),
            });
            self.entries.len() - 1
        };
        let entry = &mut self.entries[index];
        if entry.frame == Some(frame) {
            tracing::warn!(
                ?key,
                "backdrop requested twice in one frame; drawing it once"
            );
            return None;
        }
        entry.frame = Some(frame);
        let strength = strength.clamp(0.0, 1.0);
        let plan = entry.cache.plan(
            suspended,
            now,
            region,
            radius,
            settings,
            strength,
            &BackdropCache::is_filled,
        );
        Some(BackdropElement {
            key,
            id: entry.id.clone(),
            commit: entry.commit,
            region,
            radius,
            settings: settings.at_strength(strength),
            appearance: entry.cache.appearance,
            plan,
            geometry: region,
            scoped: false,
        })
    }

    /// Ends the frame: drops keys it did not request and applies `mode` to `elements`, which are
    /// front to back in `output`-local coordinates. Without `output` the elements stay as they are.
    pub(crate) fn finish(
        &mut self,
        elements: Vec<SceneElement>,
        mode: BackdropMode,
        output: Option<Rectangle<i32, Physical>>,
    ) -> Vec<SceneElement> {
        let frame = self.frame;
        self.frame = self.frame.wrapping_add(1);
        if self.entries.is_empty() {
            return elements;
        }
        let elements = self.drop_covered_backdrops(elements);
        self.entries.retain(|entry| entry.frame == Some(frame));
        self.indices.clear();
        self.indices.extend(
            elements
                .iter()
                .enumerate()
                .filter(|(_, element)| matches!(element, SceneElement::Backdrop(_)))
                .map(|(index, _)| index),
        );
        if self.indices.is_empty() {
            return elements;
        }
        let Some(output) = output else {
            return elements;
        };
        match mode {
            BackdropMode::FullDamage => preserve_backdrop(elements, output),
            BackdropMode::Scoped if self.indices.len() > MAX_SCOPED_BACKDROPS => {
                tracing::warn!(
                    backdrops = self.indices.len(),
                    "too many backdrops to scope; repainting the output"
                );
                preserve_backdrop(elements, output)
            }
            BackdropMode::Scoped => self.scope(elements, output),
        }
    }

    /// Removes every backdrop whose whole region is hidden behind opaque elements in front of it,
    /// and forgets its entry, so a backdrop uncovered later starts with a full sample area.
    fn drop_covered_backdrops(&mut self, elements: Vec<SceneElement>) -> Vec<SceneElement> {
        let mut covered: Vec<usize> = Vec::new();
        for (index, element) in elements.iter().enumerate() {
            if let SceneElement::Backdrop(backdrop) = element
                && region_is_covered(backdrop.region, &elements[..index])
            {
                covered.push(index);
            }
        }
        if covered.is_empty() {
            return elements;
        }
        for index in &covered {
            if let SceneElement::Backdrop(backdrop) = &elements[*index] {
                self.entries.retain(|entry| entry.key != backdrop.key);
            }
        }
        elements
            .into_iter()
            .enumerate()
            .filter(|(index, _)| !covered.contains(index))
            .map(|(_, element)| element)
            .collect()
    }

    #[cfg(test)]
    pub(super) fn tracked(&self) -> usize {
        self.entries.len()
    }

    /// Whether content behind `key` changed since the last call.
    #[cfg(test)]
    pub(super) fn take_stale(&mut self, key: &BackdropKey) -> bool {
        self.entries
            .iter_mut()
            .find(|entry| entry.key == *key)
            .is_some_and(|entry| std::mem::take(&mut entry.cache.stale))
    }

    /// Increments the commit of every backdrop whose region, radius, settings or inputs
    /// changed since its previous frame, and of every backdrop whose sample area overlaps one
    /// of those.
    #[expect(
        clippy::too_many_lines,
        reason = "backdrop signature comparison and overlap dirtiness propagation stay in one pass"
    )]
    fn sign(
        &mut self,
        elements: &mut [SceneElement],
        samples: &[Option<Rectangle<i32, Physical>>],
    ) {
        self.dirty.clear();
        self.dirty.resize(self.indices.len(), false);
        for (slot, &index) in self.indices.iter().enumerate() {
            let Some(sample) = samples[slot] else {
                continue;
            };
            self.inputs.clear();
            let mut self_damaged = false;
            let mut behind_damaged = false;
            let mut front = 0;
            for (other, (element, placement)) in elements.iter().zip(&self.layout).enumerate() {
                let Some(z) = placement.z else {
                    continue;
                };
                if other == index || !placement.geometry.overlaps(sample) {
                    continue;
                }
                let commit = element.current_commit();
                // Elements such as resizing motion snapshots report damage without a commit.
                let damaged = !element.damage_since(scale(), Some(commit)).is_empty();
                self_damaged |= damaged;
                if other < index {
                    front += 1;
                } else {
                    behind_damaged |= damaged;
                }
                self.inputs.push(Input {
                    id: element.id().clone(),
                    // Overlapping backdrops become dirty together below; signing each other's
                    // commits would let two of them dirty each other on every frame.
                    commit: if matches!(element, SceneElement::Backdrop(_)) {
                        CommitCounter::default()
                    } else {
                        commit
                    },
                    geometry: placement.geometry,
                    src: element.src(),
                    transform: element.transform(),
                    alpha: element.alpha(),
                    z,
                });
            }
            let SceneElement::Backdrop(backdrop) = &elements[index] else {
                unreachable!("indices lists backdrops");
            };
            let Some(entry) = self
                .entries
                .iter_mut()
                .find(|entry| entry.key == backdrop.key)
            else {
                continue;
            };
            let shape = Some(Shape {
                region: backdrop.region,
                radius: backdrop.radius,
                settings: backdrop.settings,
                sample,
                appearance: backdrop.appearance,
            });
            if self_damaged || entry.shape != shape || entry.inputs != self.inputs {
                let before = entry.inputs.get(entry.front..).unwrap_or(&[]);
                let after = self.inputs.get(front..).unwrap_or(&[]);
                // A capture in this frame already shows the new content behind.
                if backdrop.plan.capture.is_none()
                    && (behind_damaged || !same_content(before, after))
                {
                    entry.cache.stale = true;
                }
                self.dirty[slot] = true;
                entry.shape = shape;
                entry.front = front;
                std::mem::swap(&mut entry.inputs, &mut self.inputs);
            }
        }
        // A dirty backdrop damages its whole sample area. That damage reaches into every
        // overlapping sample area, and a backdrop in front reads the one beneath, so dirtiness
        // spreads to every backdrop connected through overlapping sample areas.
        let overlapping = |a: usize, b: usize| {
            samples[a].is_some_and(|a| samples[b].is_some_and(|b| a.overlaps(b)))
        };
        let mut spreading = true;
        while spreading {
            spreading = false;
            for a in 0..self.dirty.len() {
                for b in a + 1..self.dirty.len() {
                    if self.dirty[a] != self.dirty[b] && overlapping(a, b) {
                        self.dirty[a] = true;
                        self.dirty[b] = true;
                        spreading = true;
                    }
                }
            }
        }
        for (slot, &index) in self.indices.iter().enumerate() {
            let SceneElement::Backdrop(backdrop) = &mut elements[index] else {
                unreachable!("indices lists backdrops");
            };
            let Some(entry) = self
                .entries
                .iter_mut()
                .find(|entry| entry.key == backdrop.key)
            else {
                continue;
            };
            if self.dirty[slot] {
                entry.commit.increment();
            }
            backdrop.commit = entry.commit;
        }
    }

    fn scope(
        &mut self,
        mut elements: Vec<SceneElement>,
        output: Rectangle<i32, Physical>,
    ) -> Vec<SceneElement> {
        let mut samples = Vec::with_capacity(self.indices.len());
        for &index in &self.indices {
            let SceneElement::Backdrop(backdrop) = &mut elements[index] else {
                unreachable!("indices lists backdrops");
            };
            let sample = backdrop.sample_area(output);
            backdrop.geometry = sample.unwrap_or(backdrop.region);
            backdrop.scoped = true;
            samples.push(sample);
        }
        self.layout.clear();
        self.opaque.clear();
        let mut next_z = 0;
        for (index, element) in elements.iter().enumerate() {
            let geometry = element.geometry(scale());
            let mut touches = false;
            let mut uncover = 0_u64;
            if !matches!(element, SceneElement::Backdrop(_)) {
                for (slot, (&backdrop, sample)) in self.indices.iter().zip(&samples).enumerate() {
                    if sample.is_some_and(|sample| sample.overlaps(geometry)) {
                        touches = true;
                        if index < backdrop {
                            uncover |= 1 << slot;
                        }
                    }
                }
            }
            // Mirror OutputDamageTracker's occlusion skip so z-index shifts from uncovering an
            // occluded element elsewhere dirty affected backdrops instead of causing partial damage.
            let z = geometry.intersection(output).and_then(|clipped| {
                let visible = if self.opaque.is_empty() {
                    true
                } else if self.opaque.iter().any(|rect| rect.contains_rect(clipped)) {
                    false
                } else if !self.opaque.iter().any(|rect| rect.overlaps(clipped)) {
                    true
                } else {
                    !Rectangle::subtract_rects_many([clipped], self.opaque.iter().copied())
                        .is_empty()
                };
                if !visible {
                    return None;
                }
                let regions = element.opaque_regions(scale());
                if !regions.is_empty() {
                    let origin = geometry.loc;
                    let shifted = regions.iter().filter_map(|region| {
                        let mut region = *region;
                        region.loc += origin;
                        region.intersection(output)
                    });
                    if uncover == 0 {
                        self.opaque.extend(shifted);
                    } else {
                        let uncovered = samples
                            .iter()
                            .enumerate()
                            .filter(|(slot, _)| uncover & (1 << slot) != 0)
                            .filter_map(|(_, sample)| *sample);
                        self.opaque
                            .extend(Rectangle::subtract_rects_many(shifted, uncovered));
                    }
                }
                let assigned = next_z;
                next_z += 1;
                Some(assigned)
            });
            self.layout.push(Placement {
                geometry,
                z,
                uncover,
                touches,
            });
        }
        self.sign(&mut elements, &samples);
        if self.layout.iter().any(|placement| placement.touches) {
            let samples: Rc<[Option<Rectangle<i32, Physical>>]> = samples.into();
            for (element, placement) in elements.iter_mut().zip(&self.layout) {
                if !placement.touches {
                    continue;
                }
                // Cursors stay on their plane; a plane change that damages part of a sample area
                // aborts before submission via Error::PartialBackdrop and retries in full.
                let scanout = element.kind() == Kind::Cursor;
                let placeholder = SceneElement::Solid(
                    smithay::backend::renderer::element::solid::SolidColorRenderElement::new(
                        Id::new(),
                        Rectangle::default(),
                        0usize,
                        [0.0; 4],
                        Kind::Unspecified,
                    ),
                );
                let inner = std::mem::replace(element, placeholder);
                *element = ScopedElement {
                    inner: Box::new(inner),
                    samples: Rc::clone(&samples),
                    uncover: placement.uncover,
                    scanout,
                }
                .into();
            }
        }
        elements
    }
}

/// Blurs the pixels already drawn beneath its region, or draws captures of them.
///
/// Its geometry is the sample area in scoped mode and the region otherwise. Only
/// [`Backdrops::element`] creates one.
#[derive(Debug)]
pub(crate) struct BackdropElement {
    key: BackdropKey,
    id: Id,
    commit: CommitCounter,
    region: Rectangle<i32, Physical>,
    /// Corner radius in physical pixels; zero blurs the whole rectangle.
    radius: f32,
    /// The settings at the backdrop's strength.
    settings: BlurSettings,
    appearance: u64,
    plan: Plan,
    geometry: Rectangle<i32, Physical>,
    /// Scoped mode: reject draws whose damage misses part of the sample area.
    scoped: bool,
}
impl BackdropElement {
    /// The region expanded by the filter's reach and clipped to `output`; `None` off the output.
    fn sample_area(&self, output: Rectangle<i32, Physical>) -> Option<Rectangle<i32, Physical>> {
        let reach = i32::try_from(self.settings.reach()).unwrap_or(i32::MAX);
        let loc = (
            self.region.loc.x.saturating_sub(reach),
            self.region.loc.y.saturating_sub(reach),
        );
        let size = (
            self.region.size.w.saturating_add(reach.saturating_mul(2)),
            self.region.size.h.saturating_add(reach.saturating_mul(2)),
        );
        Rectangle::new(loc.into(), size.into()).intersection(output)
    }
}
impl Element for BackdropElement {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.commit
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(
            (
                f64::from(self.geometry.size.w),
                f64::from(self.geometry.size.h),
            )
                .into(),
        )
    }
    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }
}
impl RenderElement<VulkanRenderer> for BackdropElement {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        let filters = self.plan.live || self.plan.capture.is_some();
        if filters && self.scoped && !covers(dst.size, damage) {
            // Pixels outside the damage already hold this backdrop's previous output and the
            // elements in front of it, so blurring them would smear both into the result.
            // Abort before submission so the caller retries cleanly with full damage.
            return Err(Error::PartialBackdrop);
        }
        if self.plan.live {
            if self.radius > 0.0 {
                frame.blur_rounded_backdrop(self.region, self.radius, self.settings)?;
            } else {
                frame.blur_backdrop(self.region, self.settings)?;
            }
        }
        if let Some((cache, settings)) = &self.plan.capture {
            frame.capture_backdrop(self.region, self.radius, *settings, cache)?;
        }
        if !self.plan.layers.is_empty() {
            let damage: Vec<_> = damage
                .iter()
                .map(|rect| Rectangle::new(rect.loc + dst.loc, rect.size))
                .collect();
            for (cache, alpha) in &self.plan.layers {
                frame.draw_backdrop_cache(cache, self.region, *alpha, &damage)?;
            }
        }
        Ok(())
    }
}

/// Whether `damage`, relative to an element of `size`, covers the whole element.
pub(super) fn covers(size: Size<i32, Physical>, damage: &[Rectangle<i32, Physical>]) -> bool {
    let area = Rectangle::from_size(size);
    damage.iter().any(|rect| rect.contains_rect(area))
        || Rectangle::subtract_rects_many([area], damage.iter().copied()).is_empty()
}

/// An element that intersects a sample area in scoped mode.
///
/// It does not occlude the sample areas of backdrops behind it, and only a cursor keeps its
/// underlying storage, because the blur reads elements beneath it from the composited buffer
/// and a plane change of an element in front damages part of the sample area.
#[derive(Debug)]
pub(crate) struct ScopedElement {
    inner: Box<SceneElement>,
    /// Sample areas of the frame's backdrops, front to back.
    samples: Rc<[Option<Rectangle<i32, Physical>>]>,
    /// Bit `i` set: this element is in front of the backdrop owning `samples[i]`.
    uncover: u64,
    scanout: bool,
}
impl ScopedElement {
    #[cfg(test)]
    pub(super) fn keeps_scanout(&self) -> bool {
        self.scanout
    }
}
impl Element for ScopedElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let regions = self.inner.opaque_regions(scale);
        if self.uncover == 0 || regions.is_empty() {
            return regions;
        }
        let origin = self.geometry(scale).loc;
        let uncovered = self
            .samples
            .iter()
            .enumerate()
            .filter(|(slot, _)| self.uncover & (1 << slot) != 0)
            .filter_map(|(_, sample)| *sample)
            .map(|mut sample| {
                sample.loc -= origin;
                sample
            });
        Rectangle::subtract_rects_many(regions.iter().copied(), uncovered)
            .into_iter()
            .collect()
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}
impl RenderElement<VulkanRenderer> for ScopedElement {
    fn underlying_storage(&self, renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        if self.scanout {
            self.inner.underlying_storage(renderer)
        } else {
            None
        }
    }
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        self.inner.draw(frame, src, dst, damage, opaque)
    }
}

/// An element in a full-damage frame: damaged in full on every frame, never occluding, and
/// without underlying storage unless it is a cursor.
#[derive(Debug)]
pub(crate) struct UnoccludedElement(Rc<SceneElement>);
impl Element for UnoccludedElement {
    fn id(&self) -> &Id {
        self.0.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.0.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.0.src()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.0.geometry(scale)
    }
    fn transform(&self) -> Transform {
        self.0.transform()
    }
    fn alpha(&self) -> f32 {
        self.0.alpha()
    }
    fn kind(&self) -> Kind {
        self.0.kind()
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        _commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        DamageSet::from_slice(&[Rectangle::from_size(self.geometry(scale).size)])
    }
}
impl RenderElement<VulkanRenderer> for UnoccludedElement {
    fn underlying_storage(&self, renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        if self.kind() == Kind::Cursor {
            self.0.underlying_storage(renderer)
        } else {
            None
        }
    }

    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        self.0.draw(frame, src, dst, damage, &[])
    }
}

/// Whether the opaque regions of `front`, ignoring cursors that move away, hide all of `region`.
fn region_is_covered(region: Rectangle<i32, Physical>, front: &[SceneElement]) -> bool {
    let opaque = front
        .iter()
        .filter(|element| element.kind() != Kind::Cursor)
        .flat_map(|element| {
            let origin = element.geometry(scale()).loc;
            element
                .opaque_regions(scale())
                .iter()
                .map(move |rectangle| Rectangle::new(rectangle.loc + origin, rectangle.size))
                .collect::<Vec<_>>()
        });
    Rectangle::subtract_rects_many([region], opaque).is_empty()
}

/// Wraps every element in [`UnoccludedElement`] and appends a transparent element covering
/// `output` with a new [`Id`], so the frame repaints the whole output.
fn preserve_backdrop(
    elements: Vec<SceneElement>,
    output: Rectangle<i32, Physical>,
) -> Vec<SceneElement> {
    use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
    let background = SolidColorBuffer::new((output.size.w, output.size.h), [0.0; 4]);
    let full_damage: SceneElement = SolidColorRenderElement::from_buffer(
        &background,
        (output.loc.x, output.loc.y),
        1.0,
        1.0,
        Kind::Unspecified,
    )
    .into();
    elements
        .into_iter()
        .chain([full_damage])
        .map(|element| UnoccludedElement(Rc::new(element)).into())
        .collect()
}

#[cfg(test)]
mod cache_tests {
    use super::*;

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
