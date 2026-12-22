//! Render elements that draw a backdrop or limit what one samples.
use super::{
    super::SceneElement,
    cache::{BackdropKey, Plan},
    covers, scale,
};
use floaters_vulkan::{BlurSettings, Error, VulkanFrame, VulkanRenderer};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer, Physical, Rectangle, Scale, Transform},
};
use std::rc::Rc;

/// Blurs the pixels already drawn beneath its region, or draws captures of them.
///
/// Its geometry is the sample area in scoped mode and the region otherwise. Only
/// [`Backdrops::element`](crate::scene::blur::Backdrops::element) creates one.
#[derive(Debug)]
pub(crate) struct BackdropElement {
    pub(super) key: BackdropKey,
    pub(super) id: Id,
    pub(super) commit: CommitCounter,
    pub(super) region: Rectangle<i32, Physical>,
    /// Corner radius in physical pixels; zero blurs the whole rectangle.
    pub(super) radius: f32,
    /// The settings at the backdrop's strength.
    pub(super) settings: BlurSettings,
    pub(super) appearance: u64,
    pub(super) plan: Plan,
    pub(super) geometry: Rectangle<i32, Physical>,
    /// Scoped mode: reject draws whose damage misses part of the sample area.
    pub(super) scoped: bool,
}
impl BackdropElement {
    /// The region expanded by the filter's reach and clipped to `output`; `None` off the output.
    pub(super) fn sample_area(
        &self,
        output: Rectangle<i32, Physical>,
    ) -> Option<Rectangle<i32, Physical>> {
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

/// An element that intersects a sample area in scoped mode.
///
/// It does not occlude the sample areas of backdrops behind it, and only a cursor keeps its
/// underlying storage, because the blur reads elements beneath it from the composited buffer
/// and a plane change of an element in front damages part of the sample area.
#[derive(Debug)]
pub(crate) struct ScopedElement {
    pub(super) inner: Box<SceneElement>,
    /// Sample areas of the frame's backdrops, front to back.
    pub(super) samples: Rc<[Option<Rectangle<i32, Physical>>]>,
    /// Bit `i` set: this element is in front of the backdrop owning `samples[i]`.
    pub(super) uncover: u64,
    pub(super) scanout: bool,
}
impl ScopedElement {
    #[cfg(test)]
    pub(crate) fn keeps_scanout(&self) -> bool {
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
pub(super) fn region_is_covered(region: Rectangle<i32, Physical>, front: &[SceneElement]) -> bool {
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
pub(super) fn preserve_backdrop(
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
