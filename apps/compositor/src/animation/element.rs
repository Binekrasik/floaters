//! Render elements drawn at an animated position, size and opacity.
use super::transition::VisualRect;
use crate::scene::SceneElement;
use floaters_core::Rect;
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer, Physical, Rectangle, Scale, Transform},
};
use std::rc::Rc;

// The shared immutable elements keep a departing client's last committed textures and buffers alive.
#[derive(Debug)]
pub(crate) struct MotionElement {
    id: Id,
    inner: Rc<SceneElement>,
    source: VisualRect,
    target: VisualRect,
    origin: (i32, i32),
}
impl MotionElement {
    pub(crate) fn new(
        inner: Rc<SceneElement>,
        source: Rect,
        target: VisualRect,
        origin: (i32, i32),
    ) -> Self {
        Self {
            id: inner.id().clone(),
            inner,
            source: source.into(),
            target,
            origin,
        }
    }
    pub(crate) fn with_id(mut self, id: Id) -> Self {
        self.id = id;
        self
    }
}
impl Element for MotionElement {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }
    #[expect(
        clippy::float_cmp,
        reason = "exact identity check avoids floating-point transform on non-animating windows"
    )]
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        // Snapshot elements use global coordinates at scale 1, including fixed physical solid geometry.
        let mut rect = self.inner.geometry(1.0.into());
        if self.source == self.target && scale.x == 1.0 && scale.y == 1.0 {
            rect.loc.x -= self.origin.0;
            rect.loc.y -= self.origin.1;
            return rect;
        }
        let rect = rect.to_f64();
        Rectangle::new(
            (
                (self.target.x + (rect.loc.x - self.source.x) * self.target.w / self.source.w
                    - f64::from(self.origin.0))
                    * scale.x,
                (self.target.y + (rect.loc.y - self.source.y) * self.target.h / self.source.h
                    - f64::from(self.origin.1))
                    * scale.y,
            )
                .into(),
            (
                rect.size.w * self.target.w / self.source.w * scale.x,
                rect.size.h * self.target.h / self.source.h * scale.y,
            )
                .into(),
        )
        .to_i32_round()
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        if self.source == self.target && scale == Scale::from(1.0) {
            self.inner.damage_since(scale, commit)
        } else {
            std::iter::once(Rectangle::from_size(self.geometry(scale).size)).collect()
        }
    }
    #[expect(
        clippy::float_cmp,
        reason = "exact scale 1.0 fast path avoids allocating a copy of opaque regions"
    )]
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        if self.target.opacity < 1.0 {
            return OpaqueRegions::default();
        }
        let regions = self.inner.opaque_regions(1.0.into());
        if self.source == self.target {
            if scale.x == 1.0 && scale.y == 1.0 {
                return regions;
            }
            regions
                .into_iter()
                .map(|region| region.to_f64().upscale(scale).to_i32_round())
                .collect()
        } else if regions.iter().any(|region| {
            region.contains_rect(Rectangle::from_size(self.inner.geometry(1.0.into()).size))
        }) {
            // Full opacity survives resizing; partial regions need filtering-aware bounds.
            std::iter::once(Rectangle::from_size(self.geometry(scale).size)).collect()
        } else {
            OpaqueRegions::default()
        }
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha() * self.target.opacity
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}
impl RenderElement<floaters_vulkan::VulkanRenderer> for MotionElement {
    fn draw(
        &self,
        frame: &mut <floaters_vulkan::VulkanRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), floaters_vulkan::Error> {
        frame.draw_with_opacity(self.target.opacity, |frame| {
            self.inner.draw(frame, src, dst, damage, opaque)
        })
    }
    fn underlying_storage(
        &self,
        renderer: &mut floaters_vulkan::VulkanRenderer,
    ) -> Option<UnderlyingStorage<'_>> {
        if self.source == self.target {
            self.inner.underlying_storage(renderer)
        } else {
            None
        }
    }
}
