//! Static wallpaper: a solid color or a decoded image on a background layer surface per output.
use crate::{
    layout,
    preferences::{self, WallpaperFit},
    shell::Shell,
};
use floaters_ui::images::bgra_image;
use gpui::{
    Context, DisplayId, Entity, ObjectFit, Pixels, RenderImage, Size, StyledImage as _,
    Subscription, Window, div, img, prelude::*, rgb,
};
use image::imageops::FilterType;
use std::{path::Path, sync::Arc};

/// Largest wallpaper file read, in bytes.
const FILE_LIMIT: u64 = 64 * 1024 * 1024;
/// Largest source dimension accepted, in pixels.
const MAX_DIMENSION: u32 = 16_384;

/// A decoded wallpaper and how to draw it.
pub(crate) struct WallpaperImage {
    image: Arc<RenderImage>,
    fit: WallpaperFit,
}

impl WallpaperImage {
    pub(crate) fn into_image(self) -> Arc<RenderImage> {
        self.image
    }
}

/// Decodes `path` scaled to `size`, or `None` on any failure so the solid color shows.
///
/// Blocks on file I/O and image decoding; call from a background executor. The result is scaled
/// no larger than the display, so the GPU never holds a full-resolution source image.
pub(crate) fn decode(
    path: &Path,
    fit: WallpaperFit,
    size: Option<Size<Pixels>>,
) -> Option<WallpaperImage> {
    let bytes = floaters_ui::images::read_bounded(path, FILE_LIMIT)?;
    let decoded = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    let (width, height) = decoded.into_dimensions().ok()?;
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return None;
    }
    let image = image::load_from_memory(&bytes).ok()?;
    let target = size.map_or((1920, 1080), |size| {
        (
            layout::whole_pixels(size.width),
            layout::whole_pixels(size.height),
        )
    });
    let scaled = match fit {
        WallpaperFit::Fill => {
            image.resize_to_fill(target.0.max(1), target.1.max(1), FilterType::Triangle)
        }
        WallpaperFit::Fit => image.resize(target.0.max(1), target.1.max(1), FilterType::Triangle),
    };
    let rgba = scaled.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut pixels = rgba.into_raw();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(WallpaperImage {
        image: Arc::new(bgra_image(pixels, width, height)),
        fit,
    })
}

/// The wallpaper layer for one output.
pub(crate) struct WallpaperView {
    shell: Entity<Shell>,
    display: DisplayId,
    _shell_changes: Subscription,
}

impl WallpaperView {
    pub(crate) fn new(
        shell: Entity<Shell>,
        display: DisplayId,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let shell_changes = cx.observe(&shell, |_, _, cx| cx.notify());
        Self {
            shell,
            display,
            _shell_changes: shell_changes,
        }
    }
}

impl Render for WallpaperView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let shell = self.shell.read(cx);
        let spec = shell.wallpaper_spec(self.display, cx);
        let color = preferences::parse_color(&spec.color).unwrap_or(0x10_1828);
        let mut root = div().relative().size_full().bg(rgb(color));
        if let Some(wallpaper) = shell.wallpaper_images.get(&self.display) {
            let fit = match wallpaper.fit {
                WallpaperFit::Fill => ObjectFit::Cover,
                WallpaperFit::Fit => ObjectFit::Contain,
            };
            root = root.child(
                img(Arc::clone(&wallpaper.image))
                    .size_full()
                    .object_fit(fit),
            );
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_malformed_images_fall_back_to_the_color() {
        let directory =
            std::env::temp_dir().join(format!("floaters-wallpaper-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("directory");
        let path = directory.join("bad.png");
        std::fs::write(&path, b"not an image").expect("write");
        assert!(decode(&path, WallpaperFit::Fill, None).is_none());
        assert!(decode(&directory.join("missing.png"), WallpaperFit::Fill, None).is_none());
        std::fs::remove_dir_all(directory).expect("cleanup");
    }

    #[test]
    fn valid_images_scale_down_to_the_display() {
        let directory =
            std::env::temp_dir().join(format!("floaters-wallpaper2-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("directory");
        let path = directory.join("ok.png");
        let source = image::RgbaImage::from_pixel(100, 50, image::Rgba([10, 20, 30, 255]));
        source.save(&path).expect("save test image");
        let size = gpui::size(gpui::px(20.0), gpui::px(20.0));
        let wallpaper = decode(&path, WallpaperFit::Fill, Some(size)).expect("decodes");
        let frame = wallpaper.image.size(0);
        assert_eq!((frame.width.0, frame.height.0), (20, 20));
        std::fs::remove_dir_all(directory).expect("cleanup");
    }
}
