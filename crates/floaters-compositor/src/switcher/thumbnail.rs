//! Rounded thumbnail clipping through disjoint scissors and antialiased corner coverage.
use crate::{
    animations::MotionElement,
    protocol::ManagedWindow,
    scene::{SceneElement, SurfaceBuffer},
};
use floaters_core::{Rect, WindowId, WindowManager};
use floaters_vulkan::{Error, VulkanRenderer};
use resvg::tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Transform as RasterTransform};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, utils::CropRenderElement},
        utils::{CommitCounter, DamageSet},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer, Physical, Rectangle, Scale, Transform},
};
use std::collections::{BTreeMap, HashMap};

type Coverage = BTreeMap<u8, Vec<Rectangle<i32, Physical>>>;

/// Element IDs of a live thumbnail set, kept across frames so damage tracking follows them.
pub(crate) type ThumbnailIds = HashMap<(WindowId, Id), Id>;

/// Draws `id`'s live image, aspect-preserved inside `slot`, in output-global coordinates.
///
/// Moves the element IDs it reuses from `previous` to `next`, and does nothing for an unknown
/// window. Elements append in front-to-back order with `surfaces` and `buffers` kept in step.
#[expect(
    clippy::too_many_arguments,
    reason = "appends to the three parallel scene lists built by the caller"
)]
pub(crate) fn push_live_thumbnail(
    renderer: &mut VulkanRenderer,
    policy: &WindowManager,
    windows: &mut HashMap<WindowId, ManagedWindow>,
    id: WindowId,
    slot: Rect,
    origin: (i32, i32),
    opacity: f32,
    previous: &mut ThumbnailIds,
    next: &mut ThumbnailIds,
    elements: &mut Vec<SceneElement>,
    surfaces: &mut Vec<WlSurface>,
    buffers: &mut Vec<SurfaceBuffer>,
) {
    let Some(window) = policy.window(id) else {
        return;
    };
    let Some(managed) = windows.get_mut(&id) else {
        return;
    };
    let generated;
    let snapshot = if managed.snapshot.rect.is_some() && policy.is_visible(id) {
        &managed.snapshot
    } else {
        generated =
            crate::scene::window_snapshot(renderer, managed, window, None, false, None, true);
        &generated
    };
    let source = snapshot.rect.expect("live snapshot bounds");
    let target = super::visuals::fit(source, slot)
        .rounded_rect()
        .expect("preview fits inside the panel");
    let crop = Rectangle::new(
        (target.x() - origin.0, target.y() - origin.1).into(),
        (
            i32::try_from(target.width()).expect("bounded preview width"),
            i32::try_from(target.height()).expect("bounded preview height"),
        )
            .into(),
    );
    for element in &snapshot.elements {
        let key = (id, element.id().clone());
        let reused = previous.remove(&key).unwrap_or_else(Id::new);
        next.insert(key, reused.clone());
        let element =
            MotionElement::new(std::rc::Rc::clone(element), source, target.into(), origin)
                .with_id(reused);
        if let Some(element) = RoundedPreview::new(element, crop) {
            elements.push(element.with_opacity(opacity).into());
        }
    }
    buffers.extend(snapshot.buffers.iter().cloned());
    surfaces.push(managed.surface.wl_surface().clone());
}

#[derive(Debug)]
pub(crate) struct RoundedPreview {
    inner: CropRenderElement<MotionElement>,
    coverage: Coverage,
    opacity: f32,
}

impl RoundedPreview {
    pub(crate) fn new(inner: MotionElement, bounds: Rectangle<i32, Physical>) -> Option<Self> {
        let inner = CropRenderElement::from_element(inner, 1.0, bounds)?;
        let offset = inner.geometry(1.0.into()).loc;
        Some(Self {
            inner,
            coverage: rounded_regions(Rectangle::new(bounds.loc - offset, bounds.size)),
            opacity: 1.0,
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

impl RoundedPreview {
    /// Draws the thumbnail at `opacity`, in 0 to 1, for a surface in transition.
    pub(crate) fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }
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
        self.inner.alpha() * self.opacity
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
                frame.draw_with_opacity(f32::from(*alpha) / 255.0 * self.opacity, |frame| {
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
