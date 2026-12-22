//! Native client pixels fill window bounds by extending the final row, column and corner.
//! Elements share their source buffers and stay on the compositor event-loop thread.
use super::{SceneElement, elements::crop_element};
use crate::animation::MotionElement;
use floaters_core::Rect;
use floaters_vulkan::{Error, VulkanRenderer};
use smithay::{
    backend::renderer::{
        TextureFilter,
        element::{Element, Id, RenderElement},
        utils::CommitCounter,
    },
    utils::{Buffer, Logical, Physical, Rectangle, Scale, Size, Transform},
};
use std::rc::Rc;

fn clipped_client_bounds(bounds: Rect, client: Size<i32, Logical>) -> Option<Rect> {
    Rect::new(
        bounds.x(),
        bounds.y(),
        u32::try_from(client.w).ok()?.min(bounds.width()),
        u32::try_from(client.h).ok()?.min(bounds.height()),
    )
    .ok()
}

fn edge_regions(bounds: Rect, client: Rect) -> Vec<(Rect, Rect)> {
    let (width, height) = (client.width(), client.height());
    let right = bounds.x() + i32::try_from(width).expect("width is bounded by the viewport");
    let bottom = bounds.y() + i32::try_from(height).expect("height is bounded by the viewport");
    let extra_width = bounds.width() - width;
    let extra_height = bounds.height() - height;
    [
        (
            (right - 1, bounds.y(), 1, height),
            (right, bounds.y(), extra_width, height),
        ),
        (
            (bounds.x(), bottom - 1, width, 1),
            (bounds.x(), bottom, width, extra_height),
        ),
        (
            (right - 1, bottom - 1, 1, 1),
            (right, bottom, extra_width, extra_height),
        ),
    ]
    .into_iter()
    .filter_map(|(source, target)| {
        Some((
            Rect::new(source.0, source.1, source.2, source.3).ok()?,
            Rect::new(target.0, target.1, target.2, target.3).ok()?,
        ))
    })
    .collect()
}

pub(super) fn native_content_elements(
    elements: Vec<SceneElement>,
    bounds: Rect,
    client: Size<i32, Logical>,
) -> Vec<SceneElement> {
    let Some(client) = clipped_client_bounds(bounds, client) else {
        return Vec::new();
    };
    let regions = edge_regions(bounds, client);
    let mut extended = Vec::new();
    for element in elements {
        let element = Rc::new(element);
        if let Some(content) = crop_element(Rc::clone(&element), client) {
            extended.push(content);
        }
        for (source, target) in &regions {
            if let Some(edge) = crop_element(Rc::clone(&element), *source) {
                extended.push(
                    EdgeStretchElement(MotionElement::new(
                        Rc::new(edge),
                        *source,
                        (*target).into(),
                        (0, 0),
                    ))
                    .into(),
                );
            }
        }
    }
    extended
}

#[derive(Debug)]
pub(super) struct EdgeStretchElement(MotionElement);

impl Element for EdgeStretchElement {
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
}

impl RenderElement<VulkanRenderer> for EdgeStretchElement {
    fn draw(
        &self,
        frame: &mut <VulkanRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        frame.draw_with_filter(TextureFilter::Nearest, |frame| {
            self.0.draw(frame, src, dst, damage, opaque)
        })
    }
}
