//! Scene elements on scaled outputs.
//!
//! The scene builds every element in logical pixels relative to its output's origin. On an
//! output whose [`ScenePlacement`] is not the identity, [`wrap`] puts each element in a
//! [`ScaledElement`] that reports its geometry, damage and opaque regions in the output's
//! physical pixels and draws the inner element into that physical rectangle. Inner elements
//! are always queried at scale 1, whatever scale the damage tracker passes.
//!
//! An element's left and top edges round to the nearest physical pixel. Its size depends on
//! what it draws: a buffer whose pixel count is within one pixel of the scaled size (a client
//! buffer rendered at the output's scale, a title bar rasterized at it) keeps exactly that
//! pixel count wherever it sits, so it samples 1:1 and stays sharp. Anything else, such as solid
//! fills or stretched content, rounds its right and bottom edges too, so neighbours meet without
//! gaps.
//!
//! What has to line up to the pixel, such as an outline around a picture, is placed in physical
//! pixels from the start and goes through [`in_pixels`]. Backdrops are created in physical pixels
//! by [`super::blur::Backdrops`] and stay unwrapped, as do themed cursors, which [`crate::cursor::ThemedCursor::element`] places in physical
//! pixels so the theme's image lands 1:1.
use super::SceneElement;
use crate::outputs::layout::ScenePlacement;
use floaters_vulkan::{Error, VulkanFrame, VulkanRenderer};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer, Physical, Point, Rectangle, Scale, Transform},
};

fn unscaled() -> Scale<f64> {
    1.0.into()
}

/// `pixels` as a whole physical size when a buffer that many pixels wide is meant to cover
/// `scaled` physical pixels one to one.
fn native_pixels(pixels: f64, scaled: f64) -> Option<i32> {
    let whole = pixels.round();
    if (pixels - whole).abs() > 1e-6 || (whole - scaled).abs() >= 1.0 || whole < 1.0 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "within a pixel of an i32 physical size"
    )]
    Some(whole as i32)
}

/// Puts every element of a frame on an output with `placement` into physical pixels.
pub(crate) fn wrap(elements: Vec<SceneElement>, placement: ScenePlacement) -> Vec<SceneElement> {
    if placement.is_identity() {
        return elements;
    }
    elements
        .into_iter()
        .map(|element| match element {
            SceneElement::Backdrop(_) | SceneElement::Scaled(_) => element,
            SceneElement::Cursor(ref cursor) if cursor.is_physical() => element,
            inner => SceneElement::Scaled(ScaledElement {
                inner: Box::new(inner),
                placement,
            }),
        })
        .collect()
}

/// `element`, whose geometry already is in the output's physical pixels. [`wrap`] leaves it there.
pub(crate) fn in_pixels(element: SceneElement) -> SceneElement {
    SceneElement::Scaled(ScaledElement {
        inner: Box::new(element),
        placement: ScenePlacement::unscaled((0, 0)),
    })
}

/// A logical scene element drawn at its output's scale; see the module documentation.
#[derive(Debug)]
pub(crate) struct ScaledElement {
    inner: Box<SceneElement>,
    placement: ScenePlacement,
}

impl Element for ScaledElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }
    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        let logical = self.inner.geometry(unscaled());
        let mut physical = self.placement.rect(logical);
        let src = self.inner.transform().transform_size(self.inner.src().size);
        let (src_w, src_h) = (src.w, src.h);
        let factor = self.placement.scale.factor();
        if let Some(w) = native_pixels(src_w, f64::from(logical.size.w) * factor) {
            physical.size.w = w;
        }
        if let Some(h) = native_pixels(src_h, f64::from(logical.size.h) * factor) {
            physical.size.h = h;
        }
        physical
    }
    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.geometry(scale).loc
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        let inner = self.inner.geometry(unscaled());
        let outer = self.geometry(scale);
        let bounds = Rectangle::from_size(outer.size);
        self.inner
            .damage_since(unscaled(), commit)
            .iter()
            .filter_map(|rect| {
                let mut physical = self
                    .placement
                    .rect_out(Rectangle::new(rect.loc + inner.loc, rect.size));
                physical.loc -= outer.loc;
                // A buffer kept at its own size can end a pixel past its rounded edge.
                physical.size.w = physical.size.w.saturating_add(1);
                physical.size.h = physical.size.h.saturating_add(1);
                physical.intersection(bounds)
            })
            .collect()
    }
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let inner = self.inner.geometry(unscaled());
        let outer = self.geometry(scale);
        let bounds = Rectangle::from_size(outer.size);
        self.inner
            .opaque_regions(unscaled())
            .iter()
            .filter_map(|rect| {
                let mut physical = self
                    .placement
                    .rect_in(Rectangle::new(rect.loc + inner.loc, rect.size));
                physical.loc -= outer.loc;
                physical
                    .intersection(bounds)
                    .filter(|rect| !rect.is_empty())
            })
            .collect()
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }
    fn kind(&self) -> Kind {
        // The cursor plane copies a cursor's pixels 1:1, so a scaled cursor is composited; the
        // only other kind is `Unspecified`.
        Kind::Unspecified
    }
}

impl RenderElement<VulkanRenderer> for ScaledElement {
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
    fn underlying_storage(&self, renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        self.inner.underlying_storage(renderer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::Scale as OutputScale;
    use smithay::{
        backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement},
        utils::Transform,
    };

    fn placement(units: u16, offset: (i32, i32)) -> ScenePlacement {
        ScenePlacement {
            origin: (0, 0),
            scale: OutputScale::from_units(units).expect("valid scale"),
            offset,
        }
    }

    #[test]
    fn neighbouring_rectangles_share_their_physical_edge() {
        let placement = placement(150, (0, 0));
        let left = placement.rect(Rectangle::<i32, Physical>::new(
            (0, 0).into(),
            (3, 3).into(),
        ));
        let right = placement.rect(Rectangle::<i32, Physical>::new(
            (3, 0).into(),
            (3, 3).into(),
        ));
        assert_eq!(left.loc.x + left.size.w, right.loc.x);
        assert_eq!((left.size.w, right.size.w), (4, 4));
        let damage = placement.rect_out(Rectangle::<i32, Physical>::new(
            (1, 1).into(),
            (1, 1).into(),
        ));
        let opaque = placement.rect_in(Rectangle::<i32, Physical>::new(
            (1, 1).into(),
            (1, 1).into(),
        ));
        assert!(damage.contains_rect(opaque));
        assert_eq!(damage, Rectangle::new((1, 1).into(), (2, 2).into()));
    }

    #[test]
    fn wrapped_elements_report_physical_geometry_and_damage() {
        let buffer = SolidColorBuffer::new((10, 20), [1.0, 1.0, 1.0, 1.0]);
        let element: SceneElement =
            SolidColorRenderElement::from_buffer(&buffer, (4, 6), 1.0, 1.0, Kind::Unspecified)
                .into();
        let wrapped = wrap(vec![element], placement(240, (5, 7)));
        let [wrapped] = wrapped.as_slice() else {
            panic!("one element");
        };
        assert!(matches!(wrapped, SceneElement::Scaled(_)));
        // The tracker's own scale is ignored: the placement already scales.
        let geometry = wrapped.geometry(Scale::from(2.0));
        assert_eq!(geometry, Rectangle::new((13, 19).into(), (20, 40).into()));
        let damage = wrapped.damage_since(Scale::from(2.0), None);
        assert_eq!(&*damage, &[Rectangle::from_size((20, 40).into())]);
        let opaque = wrapped.opaque_regions(Scale::from(2.0));
        assert_eq!(&*opaque, &[Rectangle::from_size((20, 40).into())]);
    }

    #[test]
    fn only_whole_buffers_within_a_pixel_keep_their_size() {
        assert_eq!(native_pixels(151.0, 150.5), Some(151));
        assert_eq!(native_pixels(150.0, 150.5), Some(150));
        assert_eq!(native_pixels(100.0, 150.0), None);
        assert_eq!(native_pixels(150.5, 150.5), None);
        assert_eq!(native_pixels(0.0, 0.5), None);
    }

    #[test]
    #[ignore = "needs a Vulkan device"]
    fn a_scaled_buffer_keeps_its_pixel_size_at_every_position() -> Result<(), Error> {
        use smithay::backend::renderer::element::texture::TextureBuffer;
        let mut renderer = VulkanRenderer::new_offscreen()?;
        // 101x32 logical pixels are 151.5x48 physical at 1.5 and 121.2x38.4 at 1.2; the
        // buffers round to whole pixels.
        for (units, size) in [(180_u16, (152, 48)), (144, (121, 38))] {
            let pixels = vec![255_u8; 152 * 48 * 4];
            let buffer = TextureBuffer::from_memory(
                &mut renderer,
                &pixels[..usize::try_from(size.0 * size.1 * 4).expect("small buffer")],
                smithay::backend::allocator::Fourcc::Argb8888,
                size,
                false,
                1,
                Transform::Normal,
                None,
            )?;
            for x in 0..6 {
                let element: SceneElement = super::super::texture_in(
                    (f64::from(x), 0.0),
                    &buffer,
                    size,
                    (101, 32),
                    Kind::Unspecified,
                )
                .into();
                let wrapped = wrap(vec![element], placement(units, (0, 0)));
                let geometry = wrapped[0].geometry(Scale::from(1.0));
                assert_eq!(geometry.size, size.into(), "at x {x}, scale {units}");
                assert_eq!(
                    geometry.loc.x,
                    (x * i32::from(units) + 60) / 120,
                    "at x {x}, scale {units}"
                );
            }
        }
        Ok(())
    }

    /// The first and one past the last covered pixel of `alphas`.
    fn extent(alphas: impl Iterator<Item = u8>) -> (i32, i32) {
        let covered: Vec<_> = (0..)
            .zip(alphas)
            .filter_map(|(at, alpha)| (alpha > 0).then_some(at))
            .collect();
        (covered[0], covered[covered.len() - 1] + 1)
    }

    #[test]
    fn a_panels_backdrop_covers_exactly_what_the_client_drew() {
        // A popup, and an odd-sized square one.
        for size in [(90, 57), (51, 51)] {
            let area = Rectangle::<i32, Physical>::new((13, 21).into(), size.into());
            for units in (120..=360).step_by(6) {
                let placement = placement(units, (0, 0));
                let mut scene = thornyui::Scene::new(placement.length(1.0));
                let panel = thornyui::Rect::new(
                    area.loc.x.unsigned_abs(),
                    area.loc.y.unsigned_abs(),
                    area.size.w.unsigned_abs(),
                    area.size.h.unsigned_abs(),
                );
                scene.quad(thornyui::Quad::filled(panel, thornyui::rgba(0xffff_ffff)).rounded(8.0));
                let image = thornyui::software::render(&scene, 330, 330, thornyui::rgba(0))
                    .expect("a frame");
                let alpha = |x, y| image.pixel(x, y).expect("in the image")[3];
                for surface in [(0, 0), (7, 3), (641, 902)] {
                    let region = placement.rect_drawn_in(surface.into(), area, 8.0);
                    let corner: Point<i32, Physical> = placement
                        .rect(Rectangle::<i32, Physical>::new(
                            surface.into(),
                            (0, 0).into(),
                        ))
                        .loc;
                    let middle = region.loc - corner + region.size.to_point().downscale(2);
                    let (column, row) = (middle.x.unsigned_abs(), middle.y.unsigned_abs());
                    let (left, right) = extent((0..330).map(|x| alpha(x, row)));
                    let (top, bottom) = extent((0..330).map(|y| alpha(column, y)));
                    let drawn = Rectangle::from_extremities((left, top), (right, bottom));
                    assert_eq!(
                        Rectangle::new(region.loc - corner, region.size),
                        drawn,
                        "a surface at {surface:?} at {units}/120"
                    );
                }
            }
        }
    }

    #[test]
    fn elements_placed_in_pixels_stay_where_they_are() {
        let buffer = SolidColorBuffer::new((10, 20), [1.0, 1.0, 1.0, 1.0]);
        let element =
            SolidColorRenderElement::from_buffer(&buffer, (4, 6), 1.0, 1.0, Kind::Unspecified);
        let wrapped = wrap(vec![in_pixels(element.into())], placement(150, (5, 7)));
        assert_eq!(
            wrapped[0].geometry(Scale::from(1.0)),
            Rectangle::new((4, 6).into(), (10, 20).into())
        );
    }

    #[test]
    fn identity_placement_leaves_elements_alone() {
        let buffer = SolidColorBuffer::new((10, 20), [1.0, 1.0, 1.0, 1.0]);
        let element: SceneElement =
            SolidColorRenderElement::from_buffer(&buffer, (4, 6), 1.0, 1.0, Kind::Unspecified)
                .into();
        let wrapped = wrap(vec![element], ScenePlacement::unscaled((100, 100)));
        assert!(matches!(wrapped.as_slice(), [SceneElement::Solid(_)]));
    }
}
