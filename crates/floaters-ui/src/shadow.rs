//! Soft drop shadows with a clear interior, so translucent panels and previews are not darkened.
//!
//! GPUI's own shadow fills the interior of the box it blurs, which would tint the content above it.
//! These images are rasterized with the same Gaussian as the panel filter and cached per size.
//! The cache is per window, because GPUI's sprite atlas is per window.
use crate::images::premultiplied_rgba_image;
use gpui::{App, RenderImage, Window};
use resvg::tiny_skia::{self, BlendMode, FillRule, Paint, PathBuilder, Pixmap, Transform};
use std::{collections::VecDeque, sync::Arc};

/// Cached shadow bytes per window, enough for the panel and previews of several layouts.
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Shape {
    width: u32,
    height: u32,
    blur: u16,
    corners: u16,
}

impl Shape {
    fn bytes(self) -> usize {
        let margin = u32::from(self.blur) * 2;
        (u64::from(self.width) + u64::from(margin))
            .checked_mul(u64::from(self.height) + u64::from(margin))
            .and_then(|pixels| pixels.checked_mul(4))
            .and_then(|bytes| usize::try_from(bytes).ok())
            .unwrap_or(usize::MAX)
    }
}

/// A size-keyed cache of shadow images for one window.
#[derive(Default)]
pub struct Shadows {
    entries: VecDeque<(Shape, Arc<RenderImage>)>,
    bytes: usize,
}

impl Shadows {
    /// Returns the shadow image for a box of the given size, rasterizing it on a cache miss.
    ///
    /// The result is `width + 2 × blur` pixels wide and `height + 2 × blur` tall. Empty boxes,
    /// sides above 65,535 pixels, or images above 16 MiB yield a transparent 1 × 1 image.
    pub fn get(
        &mut self,
        width: u32,
        height: u32,
        blur: u16,
        corners: u16,
        window: &mut Window,
        cx: &mut App,
    ) -> Arc<RenderImage> {
        let shape = Shape {
            width,
            height,
            blur,
            corners,
        };
        if let Some((_, image)) = self.entries.iter().find(|(key, _)| *key == shape) {
            return Arc::clone(image);
        }
        let bytes = shape.bytes();
        if width == 0
            || height == 0
            || width > u32::from(u16::MAX)
            || height > u32::from(u16::MAX)
            || bytes > MAX_BYTES
        {
            return Arc::new(premultiplied_rgba_image(vec![0; 4], 1, 1));
        }
        while self.entries.len() >= MAX_ENTRIES || self.bytes + bytes > MAX_BYTES {
            let Some((old, image)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= old.bytes();
            cx.drop_image(image, Some(window));
        }
        let image = rasterize(shape);
        self.bytes += bytes;
        self.entries.push_back((shape, Arc::clone(&image)));
        image
    }
}

fn rasterize(shape: Shape) -> Arc<RenderImage> {
    let margin = u32::from(shape.blur);
    let width = shape.width + margin * 2;
    let height = shape.height + margin * 2;
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}">
        <defs><filter id="shadow" x="0" y="0" width="{width}" height="{height}" filterUnits="userSpaceOnUse" color-interpolation-filters="sRGB">
        <feGaussianBlur stdDeviation="{}"/></filter></defs>
        <rect x="{margin}" y="{margin}" width="{}" height="{}" rx="{}" fill="black" fill-opacity="0.25" filter="url(#shadow)"/></svg>"#,
        f32::from(shape.blur) / 2.0,
        shape.width,
        shape.height,
        shape.corners,
    );
    let tree = resvg::usvg::Tree::from_data(svg.as_bytes(), &resvg::usvg::Options::default())
        .expect("generated bounded shadow SVG");
    let mut pixmap = Pixmap::new(width, height).expect("bounded positive shadow dimensions");
    resvg::render(&tree, Transform::identity(), &mut pixmap.as_mut());
    clear_interior(&mut pixmap, shape);
    Arc::new(premultiplied_rgba_image(pixmap.take(), width, height))
}

/// Cuts the shadow caster out of the shadow so the interior stays fully transparent.
fn clear_interior(pixmap: &mut Pixmap, shape: Shape) {
    let paint = Paint {
        blend_mode: BlendMode::Clear,
        ..Paint::default()
    };
    let path = rounded_rect(
        f32::from(shape.blur),
        f32::from(shape.blur),
        f32::from(u16::try_from(shape.width).unwrap_or(u16::MAX)),
        f32::from(u16::try_from(shape.height).unwrap_or(u16::MAX)),
        f32::from(shape.corners),
    );
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

fn rounded_rect(x: f32, y: f32, width: f32, height: f32, radius: f32) -> tiny_skia::Path {
    let radius = radius.min(width / 2.0).min(height / 2.0);
    let control = radius * 0.552_284_8;
    let (right, bottom) = (x + width, y + height);
    let mut path = PathBuilder::new();
    path.move_to(x + radius, y);
    path.line_to(right - radius, y);
    path.cubic_to(
        right - radius + control,
        y,
        right,
        y + radius - control,
        right,
        y + radius,
    );
    path.line_to(right, bottom - radius);
    path.cubic_to(
        right,
        bottom - radius + control,
        right - radius + control,
        bottom,
        right - radius,
        bottom,
    );
    path.line_to(x + radius, bottom);
    path.cubic_to(
        x + radius - control,
        bottom,
        x,
        bottom - radius + control,
        x,
        bottom - radius,
    );
    path.line_to(x, y + radius);
    path.cubic_to(
        x,
        y + radius - control,
        x + radius - control,
        y,
        x + radius,
        y,
    );
    path.close();
    path.finish().expect("rounded rectangle path")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadows_are_translucent_outside_the_shape_and_clear_inside_it() {
        for (blur, corners) in [(40, 10), (5, 4)] {
            let shape = Shape {
                width: 120,
                height: 80,
                blur,
                corners,
            };
            let image = rasterize(shape);
            let bytes = image.as_bytes(0).expect("shadow frame");
            let size = image.size(0);
            let (width, height) = (
                usize::try_from(size.width.0).expect("positive width"),
                usize::try_from(size.height.0).expect("positive height"),
            );
            let alpha = |x: usize, y: usize| bytes[(y * width + x) * 4 + 3];
            let margin = usize::from(blur);
            assert_eq!(height, 80 + margin * 2);
            assert_eq!(alpha(margin + 60, margin + 40), 0);
            assert!(alpha(margin + 60, margin - 1) > 0);
            assert!(bytes.as_chunks::<4>().0.iter().all(|pixel| pixel[3] <= 64));
            assert!(alpha(0, 0) < alpha(margin + 60, margin - 1));
        }
    }

    #[test]
    fn eviction_tracks_cached_bytes() {
        let shape = Shape {
            width: 100,
            height: 50,
            blur: 5,
            corners: 4,
        };
        assert_eq!(shape.bytes(), 110 * 60 * 4);
    }
}
