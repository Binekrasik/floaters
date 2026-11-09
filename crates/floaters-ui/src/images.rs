//! Bounded decoding of application icons and SVG data into GPUI images.
//!
//! These functions block on file I/O and rasterization, so callers run them on a background
//! executor. Files are limited to [`FILE_LIMIT`] bytes and SVG references to other files are
//! ignored.
use gpui::RenderImage;
use std::{io::Read, path::Path, sync::Arc};

/// Largest icon file read from disk, in bytes.
pub const FILE_LIMIT: u64 = 1_048_576;
/// Largest decoded icon side, in physical pixels.
pub const MAX_ICON_SIZE: u32 = 512;

/// Reads at most `limit` bytes of a regular file, or nothing when it is larger.
pub fn read_bounded(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit.checked_add(1)?)
        .read_to_end(&mut bytes)
        .ok()?;
    (u64::try_from(bytes.len()).ok()? <= limit).then_some(bytes)
}

/// Decodes an SVG or PNG icon file into a square image of 1 to [`MAX_ICON_SIZE`] physical pixels.
pub fn load_icon(path: &Path, physical_size: u32) -> Option<RenderImage> {
    if !(1..=MAX_ICON_SIZE).contains(&physical_size) {
        return None;
    }
    let bytes = read_bounded(path, FILE_LIMIT)?;
    if path.extension().is_some_and(|extension| extension == "svg") {
        svg_image(&bytes, physical_size)
    } else {
        png_pixels(&bytes, physical_size)
            .map(|pixels| bgra_image(pixels, physical_size, physical_size))
    }
}

/// Rasterizes SVG bytes into a square of 1 to [`MAX_ICON_SIZE`] pixels, ignoring external references.
pub fn svg_image(bytes: &[u8], physical_size: u32) -> Option<RenderImage> {
    if !(1..=MAX_ICON_SIZE).contains(&physical_size)
        || u64::try_from(bytes.len()).ok()? > FILE_LIMIT
    {
        return None;
    }
    let options = resvg::usvg::Options {
        image_href_resolver: resvg::usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_data(bytes, &options).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(physical_size, physical_size)?;
    let size = f32::from(u16::try_from(physical_size).ok()?);
    let scale = (size / tree.size().width()).min(size / tree.size().height());
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale).post_translate(
        (size - tree.size().width() * scale) / 2.0,
        (size - tree.size().height() * scale) / 2.0,
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(premultiplied_rgba_image(
        pixmap.take(),
        physical_size,
        physical_size,
    ))
}

/// Decodes PNG bytes into straight-alpha BGRA fitted into a `physical_size` square.
fn png_pixels(bytes: &[u8], physical_size: u32) -> Option<Vec<u8>> {
    if !(1..=MAX_ICON_SIZE).contains(&physical_size) {
        return None;
    }
    let mut decoder = png::Decoder::new_with_limits(
        std::io::Cursor::new(bytes),
        png::Limits {
            bytes: 8 * 1024 * 1024,
        },
    );
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width, reader.info().height);
    if width == 0 || height == 0 || width > 1024 || height > 1024 {
        return None;
    }
    let mut raster = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut raster).ok()?;
    let channels = info.color_type.samples();
    let size = physical_size;
    let mut pixels = vec![0; usize::try_from(size * size * 4).ok()?];
    let target_w = (size * width / width.max(height)).max(1);
    let target_h = (size * height / width.max(height)).max(1);
    for y in 0..target_h {
        for x in 0..target_w {
            let source = usize::try_from((y * height / target_h) * width + x * width / target_w)
                .ok()?
                * channels;
            let color = raster.get(source..source + channels)?;
            let rgba = match info.color_type {
                png::ColorType::Rgba => [color[0], color[1], color[2], color[3]],
                png::ColorType::Rgb => [color[0], color[1], color[2], 255],
                png::ColorType::GrayscaleAlpha => [color[0], color[0], color[0], color[1]],
                png::ColorType::Grayscale => [color[0], color[0], color[0], 255],
                png::ColorType::Indexed => return None,
            };
            let target = usize::try_from(
                ((y + (size - target_h) / 2) * size + x + (size - target_w) / 2) * 4,
            )
            .ok()?;
            pixels[target..target + 4].copy_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
        }
    }
    Some(pixels)
}

/// Converts premultiplied RGBA, which `resvg` produces, into a GPUI image.
pub fn premultiplied_rgba_image(mut pixels: Vec<u8>, width: u32, height: u32) -> RenderImage {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        gpui::swap_rgba_pa_to_bgra(pixel);
    }
    bgra_image(pixels, width, height)
}

/// Wraps `width` × `height` straight-alpha BGRA bytes in a one-frame GPUI image.
///
/// # Panics
/// Panics if `pixels` does not hold exactly `width * height * 4` bytes, a caller bug.
pub fn bgra_image(pixels: Vec<u8>, width: u32, height: u32) -> RenderImage {
    let buffer = image::RgbaImage::from_raw(width, height, pixels)
        .expect("pixel count matches the image size");
    RenderImage::new(vec![image::Frame::new(buffer)])
}

/// The generic window icon, drawn until an application icon is available.
pub fn fallback_icon() -> Arc<RenderImage> {
    const SIZE: usize = 26;
    let mut pixels = vec![0; SIZE * SIZE * 4];
    for y in 3..21 {
        for x in 2..22 {
            let rgba = if y < 8 {
                [45, 140, 215, 255]
            } else {
                [230, 230, 230, 255]
            };
            pixels[(y * SIZE + x) * 4..(y * SIZE + x + 1) * 4]
                .copy_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
        }
    }
    Arc::new(bgra_image(pixels, 26, 26))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_icons_preserve_aspect_and_stay_straight_alpha_bgra() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&[200, 100, 50, 128, 0, 0, 255, 255])
                .expect("png data");
        }
        let pixels = png_pixels(&bytes, 26).expect("decoded png");
        assert_eq!(&pixels[..4], &[0; 4]);
        assert_eq!(&pixels[6 * 26 * 4..6 * 26 * 4 + 4], &[50, 100, 200, 128]);
        assert_eq!(
            &pixels[(6 * 26 + 25) * 4..(6 * 26 + 26) * 4],
            &[255, 0, 0, 255]
        );
        assert!(png_pixels(b"invalid image", 26).is_none());
    }

    #[test]
    fn invalid_svg_and_excess_size_are_rejected() {
        assert!(svg_image(b"<not svg", 24).is_none());
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#;
        for size in [0, MAX_ICON_SIZE + 1, u32::MAX] {
            assert!(svg_image(svg, size).is_none());
            assert!(png_pixels(b"", size).is_none());
        }
        let root = std::env::temp_dir().join(format!("floaters-ui-read-{}", std::process::id()));
        std::fs::write(&root, [0_u8; 32]).expect("write test file");
        assert!(read_bounded(&root, 31).is_none());
        assert_eq!(
            read_bounded(&root, 32).expect("file at the limit").len(),
            32
        );
        std::fs::remove_file(root).expect("remove test file");
    }

    #[test]
    fn the_fallback_icon_is_the_expected_size() {
        let image = fallback_icon();
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (26, 26));
    }
}
