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
use super::SceneElement;
use floaters_vulkan::{BlurSettings, Error, VulkanFrame, VulkanRenderer};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    reexports::wayland_server::backend::ObjectId,
    utils::{Buffer, Physical, Rectangle, Scale, Size, Transform},
};
use std::rc::Rc;

/// Scoped mode tracks at most this many backdrops per frame, one bit each in a
/// [`ScopedElement`]'s mask; a frame with more uses full damage.
const MAX_SCOPED_BACKDROPS: usize = 64;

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
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    region: Rectangle<i32, Physical>,
    radius: f32,
    settings: BlurSettings,
    sample: Rectangle<i32, Physical>,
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
    /// A backdrop that blurs `region` with corners of `radius` physical pixels (zero for a
    /// rectangle), with the stable [`Id`] of `key`.
    ///
    /// Returns `None`, and logs, when `key` was already requested in this frame.
    pub(crate) fn element(
        &mut self,
        key: BackdropKey,
        region: Rectangle<i32, Physical>,
        radius: f32,
        settings: BlurSettings,
    ) -> Option<BackdropElement> {
        let frame = self.frame;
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
        Some(BackdropElement {
            key,
            id: entry.id.clone(),
            commit: entry.commit,
            region,
            radius,
            settings,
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
        let covered: Vec<usize> = elements
            .iter()
            .enumerate()
            .filter(|(index, element)| {
                matches!(element, SceneElement::Backdrop(backdrop)
                    if region_is_covered(backdrop.region, &elements[..*index]))
            })
            .map(|(index, _)| index)
            .collect();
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

    /// Increments the commit of every backdrop whose region, radius, settings or inputs
    /// changed since its previous frame, and of every backdrop whose sample area overlaps one
    /// of those.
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
            for (other, (element, placement)) in elements.iter().zip(&self.layout).enumerate() {
                let Some(z) = placement.z else {
                    continue;
                };
                if other == index || !placement.geometry.overlaps(sample) {
                    continue;
                }
                let commit = element.current_commit();
                // Elements such as resizing motion snapshots report damage without a commit.
                self_damaged |= !element.damage_since(scale(), Some(commit)).is_empty();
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
            });
            if self_damaged || entry.shape != shape || entry.inputs != self.inputs {
                self.dirty[slot] = true;
                entry.shape = shape;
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
        let mut opaque: Vec<Rectangle<i32, Physical>> = Vec::new();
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
                let visible =
                    !Rectangle::subtract_rects_many([clipped], opaque.iter().copied()).is_empty();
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
                        opaque.extend(shifted);
                    } else {
                        let uncovered = samples
                            .iter()
                            .enumerate()
                            .filter(|(slot, _)| uncover & (1 << slot) != 0)
                            .filter_map(|(_, sample)| *sample);
                        opaque.extend(Rectangle::subtract_rects_many(shifted, uncovered));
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
        let samples: Rc<[Option<Rectangle<i32, Physical>>]> = samples.into();
        let layout = &self.layout;
        elements
            .into_iter()
            .enumerate()
            .map(|(index, element)| {
                let placement = layout[index];
                if !placement.touches {
                    return element;
                }
                // Cursors stay on their plane; a plane change that damages part of a sample area
                // aborts before submission via Error::PartialBackdrop and retries in full.
                let scanout = element.kind() == Kind::Cursor;
                ScopedElement {
                    inner: Box::new(element),
                    samples: Rc::clone(&samples),
                    uncover: placement.uncover,
                    scanout,
                }
                .into()
            })
            .collect()
    }
}

/// Blurs the pixels already drawn beneath its region.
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
    settings: BlurSettings,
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
        if self.scoped && !covers(dst.size, damage) {
            // Pixels outside the damage already hold this backdrop's previous output and the
            // elements in front of it, so blurring them would smear both into the result.
            // Abort before submission so the caller retries cleanly with full damage.
            return Err(Error::PartialBackdrop);
        }
        if self.radius > 0.0 {
            frame.blur_rounded_backdrop(self.region, self.radius, self.settings)
        } else {
            frame.blur_backdrop(self.region, self.settings)
        }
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
