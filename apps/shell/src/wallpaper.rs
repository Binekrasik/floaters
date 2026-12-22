//! Static wallpaper: a solid color or a decoded image on a background layer surface per output.
use crate::model::preferences::{self, WallpaperFit, WallpaperSpec};
use image::imageops::FilterType;
use std::{path::Path, sync::Arc};
use thornyui::{Bounds, Image, Rgba, Scene, geometry::coordinate, rgba};

/// Largest wallpaper file read, in bytes.
const FILE_LIMIT: u64 = 64 * 1024 * 1024;
/// Largest source dimension accepted, in pixels.
const MAX_DIMENSION: u32 = 16_384;

/// A decoded wallpaper and how to draw it.
pub(crate) struct WallpaperImage {
    pub(crate) image: Arc<Image>,
    pub(crate) fit: WallpaperFit,
}

/// Decodes `path` scaled to `size`, or `None` on any failure so the solid color shows.
///
/// Blocks on file I/O and image decoding; call from a background worker. The result is scaled no
/// larger than the display, so the GPU never holds a full-resolution source image.
pub(crate) fn decode(
    path: &Path,
    fit: WallpaperFit,
    size: Option<(u32, u32)>,
) -> Option<WallpaperImage> {
    let bytes = thornyui::images::read_bounded(path, FILE_LIMIT)?;
    let decoded = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    let (width, height) = decoded.into_dimensions().ok()?;
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return None;
    }
    let image = image::load_from_memory(&bytes).ok()?;
    let target = size.unwrap_or((1920, 1080));
    let scaled = match fit {
        WallpaperFit::Fill => {
            image.resize_to_fill(target.0.max(1), target.1.max(1), FilterType::Triangle)
        }
        WallpaperFit::Fit => image.resize(target.0.max(1), target.1.max(1), FilterType::Triangle),
    };
    let rgba_img = scaled.to_rgba8();
    let (width, height) = rgba_img.dimensions();
    let decoded_image = Image::from_rgba(width, height, rgba_img.into_raw())?;
    Some(WallpaperImage {
        image: Arc::new(decoded_image),
        fit,
    })
}

/// Paints the wallpaper for a surface of `logical_size` into `scene` and returns its clear color.
pub(crate) fn paint(
    scene: &mut Scene,
    spec: &WallpaperSpec,
    wallpaper: Option<&WallpaperImage>,
    logical_size: (u32, u32),
) -> Rgba {
    let rgb = preferences::parse_color(&spec.color).unwrap_or(0x10_1828);
    let clear = rgba((rgb << 8) | 0xff);
    let Some(wallpaper) = wallpaper else {
        return clear;
    };
    let (w, h) = (coordinate(logical_size.0), coordinate(logical_size.1));
    let (iw, ih) = (
        coordinate(wallpaper.image.width()),
        coordinate(wallpaper.image.height()),
    );
    if w <= 0.0 || h <= 0.0 || iw <= 0.0 || ih <= 0.0 {
        return clear;
    }
    let scale = match wallpaper.fit {
        WallpaperFit::Fill => (w / iw).max(h / ih),
        WallpaperFit::Fit => (w / iw).min(h / ih),
    };
    let draw_w = iw * scale;
    let draw_h = ih * scale;
    let x = (w - draw_w) / 2.0;
    let y = (h - draw_h) / 2.0;
    scene.push_clip(Bounds::new(0.0, 0.0, w, h));
    scene.image(Bounds::new(x, y, draw_w, draw_h), &wallpaper.image, 1.0);
    scene.pop_clip();
    clear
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
        let wallpaper = decode(&path, WallpaperFit::Fill, Some((20, 20))).expect("decodes");
        assert_eq!(
            (wallpaper.image.width(), wallpaper.image.height()),
            (20, 20)
        );
        std::fs::remove_dir_all(directory).expect("cleanup");
    }
}
