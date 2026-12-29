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
//! reaches only part of a sample area, `BackdropElement::draw` aborts the frame with
//! [`Error::PartialBackdrop`](floaters_vulkan::Error::PartialBackdrop) before submission, so the
//! caller resets buffer ages and renders the frame once with full damage without consuming a GPU
//! flight or presenting a broken frame.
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
//! over [`FADE`]. When live blur returns, the last capture fades out over it. The cards of
//! the workspace overview and the logging out screen work like that all the time.
mod cache;
mod elements;

use super::SceneElement;
pub(crate) use cache::BackdropKey;
use cache::{Cache, Entry, Input, Shape, same_content};
pub(crate) use elements::{BackdropElement, ScopedElement, UnoccludedElement};
use elements::{preserve_backdrop, region_is_covered};
use floaters_vulkan::{BackdropCache, BlurSettings, MAX_BACKDROPS, VulkanRenderer};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind},
        utils::CommitCounter,
    },
    reexports::calloop::{
        LoopHandle,
        timer::{TimeoutAction, Timer},
    },
    utils::{Physical, Point, Rectangle, Scale, Size},
};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};

// Scoped mode tracks each backdrop of a frame with one bit in a [`ScopedElement`]'s mask.
const _: () = assert!(MAX_BACKDROPS <= u64::BITS as usize);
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

#[derive(Clone, Copy, Debug)]
pub(super) struct Placement {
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
            .filter_map(|entry| {
                let captured = self.suspended || entry.key.is_captured();
                entry.cache.next_frame(captured, now)
            })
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
        self.element_in_pixels(key, region, radius, settings, strength)
    }

    /// Like [`Self::element`] for a panel that `ThornyUI` drew at `area` of a surface or texture
    /// whose top-left corner is at scene-local `picture`: the backdrop covers the panel's pixels
    /// exactly.
    pub(crate) fn element_drawn_in(
        &mut self,
        key: BackdropKey,
        picture: Point<i32, Physical>,
        area: Rectangle<i32, Physical>,
        radius: f32,
        settings: BlurSettings,
        strength: f32,
    ) -> Option<BackdropElement> {
        let (region, radius) = match self.placement {
            Some(placement) => (
                placement.rect_drawn_in(picture, area, radius),
                placement.length(radius),
            ),
            None => (Rectangle::new(picture + area.loc, area.size), radius),
        };
        self.element_in_pixels(key, region, radius, settings, strength)
    }

    /// Like [`Self::element`] for a `region` and `radius` in the output's physical pixels.
    pub(crate) fn element_in_pixels(
        &mut self,
        key: BackdropKey,
        region: Rectangle<i32, Physical>,
        radius: f32,
        settings: BlurSettings,
        strength: f32,
    ) -> Option<BackdropElement> {
        let frame = self.frame;
        let captured = self.suspended || key.is_captured();
        let now = self.now.unwrap_or_else(Instant::now);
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
            captured,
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
    ///
    /// Of more than [`MAX_BACKDROPS`] backdrops only the ones in front stay. The renderer would
    /// refuse the frame, and repainting it in full doesn't help against that.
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
        let elements = self.drop_excess_backdrops(elements);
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
        self.drop_backdrops(elements, &covered)
    }

    /// Removes the backdrops behind the first [`MAX_BACKDROPS`].
    fn drop_excess_backdrops(&mut self, elements: Vec<SceneElement>) -> Vec<SceneElement> {
        let excess: Vec<usize> = elements
            .iter()
            .enumerate()
            .filter(|(_, element)| matches!(element, SceneElement::Backdrop(_)))
            .map(|(index, _)| index)
            .skip(MAX_BACKDROPS)
            .collect();
        if !excess.is_empty() {
            tracing::debug!(
                dropped = excess.len(),
                "more backdrops than the renderer accepts"
            );
        }
        self.drop_backdrops(elements, &excess)
    }

    /// Removes the backdrops at `dropped`, in ascending order, and forgets their entries.
    fn drop_backdrops(
        &mut self,
        elements: Vec<SceneElement>,
        dropped: &[usize],
    ) -> Vec<SceneElement> {
        if dropped.is_empty() {
            return elements;
        }
        for index in dropped {
            if let SceneElement::Backdrop(backdrop) = &elements[*index] {
                self.entries.retain(|entry| entry.key != backdrop.key);
            }
        }
        elements
            .into_iter()
            .enumerate()
            .filter(|(index, _)| dropped.binary_search(index).is_err())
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

/// Whether `damage`, relative to an element of `size`, covers the whole element.
pub(super) fn covers(size: Size<i32, Physical>, damage: &[Rectangle<i32, Physical>]) -> bool {
    let area = Rectangle::from_size(size);
    damage.iter().any(|rect| rect.contains_rect(area))
        || Rectangle::subtract_rects_many([area], damage.iter().copied()).is_empty()
}
