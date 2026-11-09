//! Rounded thumbnail clipping through disjoint scissors and antialiased corner coverage.
use crate::animations::MotionElement;
use floaters_vulkan::{Error, VulkanRenderer};
use resvg::tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Transform as RasterTransform};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, utils::CropRenderElement},
        utils::{CommitCounter, DamageSet},
    },
    utils::{Buffer, Physical, Rectangle, Scale, Transform},
};
use std::collections::BTreeMap;

type Coverage = BTreeMap<u8, Vec<Rectangle<i32, Physical>>>;

#[derive(Debug)]
pub(crate) struct RoundedPreview {
    inner: CropRenderElement<MotionElement>,
    coverage: Coverage,
}

impl RoundedPreview {
    pub(super) fn new(inner: MotionElement, bounds: Rectangle<i32, Physical>) -> Option<Self> {
        let inner = CropRenderElement::from_element(inner, 1.0, bounds)?;
        let offset = inner.geometry(1.0.into()).loc;
        Some(Self {
            inner,
            coverage: rounded_regions(Rectangle::new(bounds.loc - offset, bounds.size)),
        })
    }
}

fn rounded_regions(bounds: Rectangle<i32, Physical>) -> Coverage {
    let mut regions = Coverage::new();
    let radius = 4.min(bounds.size.w / 2).min(bounds.size.h / 2);
    if radius == 0 {
        regions.insert(255, vec![bounds]);
        return regions;
    }
    let (x, y) = (bounds.loc.x, bounds.loc.y);
    let (w, h) = (bounds.size.w, bounds.size.h);
    for rect in [
        Rectangle::new((x + radius, y).into(), (w - radius * 2, h).into()),
        Rectangle::new((x, y + radius).into(), (radius, h - radius * 2).into()),
        Rectangle::new(
            (x + w - radius, y + radius).into(),
            (radius, h - radius * 2).into(),
        ),
    ] {
        if !rect.is_empty() {
            regions.entry(255).or_default().push(rect);
        }
    }
    let pixels = corner_coverage(radius);
    for dy in 0..radius {
        for dx in 0..radius {
            let index =
                usize::try_from((dy * radius * 2 + dx) * 4 + 3).expect("small corner index");
            let alpha = pixels[index];
            if alpha == 0 {
                continue;
            }
            for (px, py) in [
                (x + dx, y + dy),
                (x + w - 1 - dx, y + dy),
                (x + dx, y + h - 1 - dy),
                (x + w - 1 - dx, y + h - 1 - dy),
            ] {
                regions
                    .entry(alpha)
                    .or_default()
                    .push(Rectangle::new((px, py).into(), (1, 1).into()));
            }
        }
    }
    regions
}

/// Premultiplied white circle pixels of `radius`, which the corner coverage is read from.
fn corner_coverage(radius: i32) -> Vec<u8> {
    let diameter = u32::try_from(radius * 2).expect("corner diameter in 2..=8");
    let mut pixmap = Pixmap::new(diameter, diameter).expect("positive corner dimensions");
    let mut paint = Paint::default();
    paint.set_color_rgba8(255, 255, 255, 255);
    let radius = f32::from(i16::try_from(radius).expect("radius at most 4"));
    let size = radius * 2.0;
    let control = radius * 0.552_284_8;
    let mut path = PathBuilder::new();
    path.move_to(radius, 0.0);
    path.cubic_to(radius + control, 0.0, size, radius - control, size, radius);
    path.cubic_to(size, radius + control, radius + control, size, radius, size);
    path.cubic_to(radius - control, size, 0.0, radius + control, 0.0, radius);
    path.cubic_to(0.0, radius - control, radius - control, 0.0, radius, 0.0);
    path.close();
    pixmap.fill_path(
        &path.finish().expect("circle path"),
        &paint,
        FillRule::Winding,
        RasterTransform::identity(),
        None,
    );
    pixmap.take()
}

impl Element for RoundedPreview {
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
    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<VulkanRenderer> for RoundedPreview {
    fn draw(
        &self,
        frame: &mut <VulkanRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        // Preview geometry is in output pixels; each coverage group clips the same source mapping.
        for (alpha, regions) in &self.coverage {
            let clipped: Vec<_> = regions
                .iter()
                .flat_map(|region| {
                    damage
                        .iter()
                        .filter_map(|damage| region.intersection(*damage))
                })
                .collect();
            if !clipped.is_empty() {
                frame.draw_with_opacity(f32::from(*alpha) / 255.0, |frame| {
                    self.inner.draw(frame, src, dst, &clipped, &[])
                })?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_clipping_covers_each_pixel_once_and_preserves_transparent_corners() {
        for (w, h) in [(1, 1), (3, 7), (8, 8), (177, 150), (274, 150)] {
            let bounds = Rectangle::new((-3, 9).into(), (w, h).into());
            let regions = rounded_regions(bounds);
            let mut seen = std::collections::HashSet::new();
            for rect in regions.values().flatten() {
                assert!(bounds.contains_rect(*rect));
                for y in rect.loc.y..rect.loc.y + rect.size.h {
                    for x in rect.loc.x..rect.loc.x + rect.size.w {
                        assert!(seen.insert((x, y)), "coverage regions must not overlap");
                    }
                }
            }
            assert!(seen.contains(&(bounds.loc.x + w / 2, bounds.loc.y + h / 2)));
            if w >= 8 && h >= 8 {
                assert!(!seen.contains(&(bounds.loc.x, bounds.loc.y)));
                assert!(regions.keys().any(|alpha| *alpha > 0 && *alpha < 255));
            }
        }
    }
}
