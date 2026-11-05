//! Antialiased switcher chrome, embedded close-button assets and premultiplied composition.
use super::layout::CLOSE_SIZE;
use floaters_core::Rect;
use resvg::tiny_skia::{self, BlendMode, FillRule, Paint, PathBuilder, Pixmap, Transform};
use std::sync::OnceLock;

pub(super) struct Canvas(Pixmap);

impl Canvas {
    pub(super) fn new(width: u32, height: u32) -> Self {
        Self(Pixmap::new(width, height).expect("bounded positive panel dimensions"))
    }

    pub(super) fn rounded_rect(&mut self, rect: Rect, radius: f32, color: Option<[u8; 4]>) {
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
        let mut paint = Paint::default();
        if let Some([r, g, b, a]) = color {
            paint.set_color_rgba8(r, g, b, a);
        } else {
            paint.blend_mode = BlendMode::Clear;
        }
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
