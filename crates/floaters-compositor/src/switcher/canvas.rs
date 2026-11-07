//! Antialiased switcher chrome, embedded close-button assets and premultiplied composition.
use super::layout::CLOSE_SIZE;
use floaters_core::Rect;
use resvg::tiny_skia::{self, BlendMode, FillRule, Paint, PathBuilder, Pixmap, Transform};
use std::collections::VecDeque;
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Shadow {
    width: u32,
    height: u32,
    blur: u16,
    corners: u16,
}

#[derive(Default)]
pub(super) struct Shadows {
    entries: VecDeque<(Shadow, Pixmap)>,
    bytes: usize,
}

impl Shadows {
    fn get(&mut self, shape: Shadow) -> &Pixmap {
        let index = if let Some(index) = self.entries.iter().position(|(key, _)| *key == shape) {
            index
        } else {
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
            let tree =
                resvg::usvg::Tree::from_data(svg.as_bytes(), &resvg::usvg::Options::default())
                    .expect("generated bounded shadow SVG");
            let mut pixels = Canvas::new(width, height);
            resvg::render(&tree, Transform::identity(), &mut pixels.0.as_mut());
            pixels.rounded_rect(
                Rect::new(
                    i32::from(shape.blur),
                    i32::from(shape.blur),
                    shape.width,
                    shape.height,
                )
                .expect("shadow interior fits its raster"),
                f32::from(shape.corners),
                None,
            );
            let bytes = pixels.0.data().len();
            while self.entries.len() >= 32 || self.bytes + bytes > 16 * 1024 * 1024 {
                let Some((_, old)) = self.entries.pop_front() else {
                    break;
                };
                self.bytes -= old.data().len();
            }
            self.bytes += bytes;
            self.entries.push_back((shape, pixels.0));
            self.entries.len() - 1
        };
        &self.entries[index].1
    }
}

pub(super) struct Canvas(Pixmap);

impl Canvas {
    pub(super) fn new(width: u32, height: u32) -> Self {
        Self(Pixmap::new(width, height).expect("bounded positive panel dimensions"))
    }

    pub(super) fn shadow(&mut self, rect: Rect, blur: u16, corners: u16, cache: &mut Shadows) {
        let pixels = cache.get(Shadow {
            width: rect.width(),
            height: rect.height(),
            blur,
            corners,
        });
        self.blit(
            rect.x() - i32::from(blur),
            rect.y() - i32::from(blur),
            pixels.width(),
            pixels.height(),
            pixels.data(),
        );
    }

    pub(super) fn rounded_rect(&mut self, rect: Rect, radius: f32, color: Option<[u8; 4]>) {
        let mut paint = Paint::default();
        if let Some([r, g, b, a]) = color {
            paint.set_color_rgba8(r, g, b, a);
        } else {
            paint.blend_mode = BlendMode::Clear;
        }
        let x = f32::from(i16::try_from(rect.x()).expect("panel-local coordinate"));
        let y = f32::from(i16::try_from(rect.y()).expect("panel-local coordinate"));
        let width = f32::from(u16::try_from(rect.width()).expect("bounded panel width"));
        let height = f32::from(u16::try_from(rect.height()).expect("bounded panel height"));
        let radius = radius.min(width / 2.0).min(height / 2.0);
        let control = radius * 0.552_284_8;
        let right = x + width;
        let bottom = y + height;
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
        self.0.fill_path(
            &path.finish().expect("rounded rectangle path"),
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    pub(super) fn blit(&mut self, x: i32, y: i32, width: u32, height: u32, pixels: &[u8]) {
        let source = tiny_skia::PixmapRef::from_bytes(pixels, width, height)
            .expect("raster dimensions match its pixels");
        self.0.draw_pixmap(
            x,
            y,
            source,
            &tiny_skia::PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }

    pub(super) fn overlay(&mut self, layer: &Self) {
        self.0.draw_pixmap(
            0,
            0,
            layer.0.as_ref(),
            &tiny_skia::PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }

    pub(super) fn close_button(&mut self, x: i32, y: i32, hovered: bool) {
        static BUTTONS: OnceLock<[Pixmap; 2]> = OnceLock::new();
        let buttons = BUTTONS.get_or_init(|| {
            [
                include_bytes!("../../assets/switcher/close.svg").as_slice(),
                include_bytes!("../../assets/switcher/close-hovered.svg").as_slice(),
            ]
            .map(|bytes| {
                let tree = resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default())
                    .expect("bundled close-button SVG");
                assert_eq!(tree.size().to_int_size().width(), CLOSE_SIZE);
                assert_eq!(tree.size().to_int_size().height(), CLOSE_SIZE);
                let mut pixmap = Pixmap::new(CLOSE_SIZE, CLOSE_SIZE).expect("fixed button size");
                resvg::render(&tree, Transform::identity(), &mut pixmap.as_mut());
                pixmap
            })
        });
        self.blit(
            x,
            y,
            CLOSE_SIZE,
            CLOSE_SIZE,
            buttons[usize::from(hovered)].data(),
        );
    }

    pub(super) fn text(&mut self, text: &str, x: i32, y: i32, width: u32) {
        if width > 0 {
            self.blit(x, y, width, 32, &super::text::pixels(text, width));
        }
    }

    pub(super) fn into_bgra(self) -> Vec<u8> {
        let mut pixels = self.0.take();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        pixels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switcher_shadows_are_translucent_outside_the_shape_and_clear_inside_it() {
        let mut cache = Shadows::default();
        for (blur, corners) in [(40, 10), (5, 4)] {
            let shadow = Shadow {
                width: 120,
                height: 80,
                blur,
                corners,
            };
            let pixels = cache.get(shadow);
            let alpha = |x: u32, y: u32| pixels.pixel(x, y).unwrap().alpha();
            let margin = u32::from(blur);
            assert_eq!(alpha(margin + 60, margin + 40), 0);
            assert!(alpha(margin + 60, margin - 1) > 0);
            assert!(pixels.pixels().iter().all(|pixel| pixel.alpha() <= 64));
            assert!(alpha(0, 0) < alpha(margin + 60, margin - 1));
            let bytes = cache.bytes;
            cache.get(shadow);
            assert_eq!(cache.bytes, bytes);
        }
    }
}
