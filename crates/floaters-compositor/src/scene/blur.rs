//! Backdrop elements retain all scene inputs and force full damage on admitted frames.
//! Wrapper IDs preserve client presentation bookkeeping; only cursors expose scanout storage.
use super::SceneElement;
use floaters_vulkan::{BlurSettings, Error, VulkanRenderer};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::CommitCounter,
    },
    utils::{Buffer, Physical, Rectangle, Scale},
};
use std::rc::Rc;

#[derive(Debug)]
pub(crate) struct BackdropElement {
    id: Id,
    region: Rectangle<i32, Physical>,
    /// Corner radius in physical pixels; zero blurs the whole rectangle.
    radius: f32,
    settings: BlurSettings,
}
impl BackdropElement {
    pub(crate) fn new(region: Rectangle<i32, Physical>, settings: BlurSettings) -> Self {
        Self::rounded(region, 0.0, settings)
    }
    /// Blurs `region` with circular corners of `radius` physical pixels.
    pub(crate) fn rounded(
        region: Rectangle<i32, Physical>,
        radius: f32,
        settings: BlurSettings,
    ) -> Self {
        Self {
            id: Id::new(),
            region,
            radius,
            settings,
        }
    }
}
impl Element for BackdropElement {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        CommitCounter::default()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size((f64::from(self.region.size.w), f64::from(self.region.size.h)).into())
    }
    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.region
    }
}
impl RenderElement<VulkanRenderer> for BackdropElement {
    fn draw(
        &self,
        frame: &mut floaters_vulkan::VulkanFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        _opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        if self.radius > 0.0 {
            frame.blur_rounded_backdrop(dst, self.radius, self.settings)
        } else {
            frame.blur_backdrop(dst, self.settings)
        }
    }
}

#[derive(Debug)]
pub(super) struct UnoccludedElement(pub(super) Rc<SceneElement>);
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
    fn transform(&self) -> smithay::utils::Transform {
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
    ) -> smithay::backend::renderer::utils::DamageSet<i32, Physical> {
        smithay::backend::renderer::utils::DamageSet::from_slice(&[Rectangle::from_size(
            self.geometry(scale).size,
        )])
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
        frame: &mut floaters_vulkan::VulkanFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        self.0.draw(frame, src, dst, damage, &[])
    }
}

pub(super) fn preserve_backdrop(
    elements: Vec<SceneElement>,
    bounds: floaters_core::Rect,
) -> Vec<SceneElement> {
    use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
    let size = (
        i32::try_from(bounds.width()).expect("bounded output width"),
        i32::try_from(bounds.height()).expect("bounded output height"),
    );
    let background = SolidColorBuffer::new(size, [0.0; 4]);
    let full_damage: SceneElement = SolidColorRenderElement::from_buffer(
        &background,
        (0, 0),
        1.0,
        1.0,
        smithay::backend::renderer::element::Kind::Unspecified,
    )
    .into();
    elements
        .into_iter()
        .chain([full_damage])
        .map(|element| UnoccludedElement(Rc::new(element)).into())
        .collect()
}
