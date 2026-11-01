//! Title glyphs are rasterized only when their text or available width changes.
use ab_glyph::{Font, FontArc, PxScale, ScaleFont, point};

pub(crate) fn load_font() -> Option<FontArc> {
    for path in [
        "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = FontArc::try_from_vec(bytes)
        {
            return Some(font);
        }
    }
    tracing::warn!("no supported title font found");
    None
}
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Glyph positions round to raster pixels; coverage from ab_glyph is in 0..=1"
)]
pub(crate) fn title_pixels(
    font: Option<&FontArc>,
    text: &str,
    width: usize,
    focused: bool,
) -> Vec<u8> {
    let mut pixels = vec![0; width * 32 * 4];
    if let Some(font) = font {
        let scale = PxScale::from(14.0);
        let scaled = font.as_scaled(scale);
        let mut position = 12.0;
        for character in text
            .chars()
            .filter(|character| !character.is_control())
            .take(128)
        {
            let id = font.glyph_id(character);
            if position + scaled.h_advance(id)
                > f32::from(
                    u16::try_from(width.saturating_sub(132))
                        .expect("title textures are bounded to 4096 pixels"),
                )
            {
                break;
            }
            let glyph = id.with_scale_and_position(scale, point(position, 21.0));
            if let Some(outline) = font.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                outline.draw(|x, y, coverage| {
                    let px = i64::from(x) + bounds.min.x as i64;
                    let py = i64::from(y) + bounds.min.y as i64;
                    if let (Ok(px), Ok(py)) = (usize::try_from(px), usize::try_from(py))
                        && px < width
                        && py < 32
                    {
                        let offset = (py * width + px) * 4;
                        let alpha = (coverage * 255.0).round() as u8;
                        let shade: u8 = if focused { 24 } else { 110 };
                        pixels[offset..offset + 4].copy_from_slice(
                            &[u8::try_from(u16::from(shade) * u16::from(alpha) / 255)
                                .expect("premultiplied channel fits u8");
                                4],
                        );
                        pixels[offset + 3] = alpha;
                    }
                });
            }
            position += scaled.h_advance(id);
        }
    }
    let ink = if focused {
        [24, 24, 24, 255]
    } else {
        [110, 110, 110, 255]
    };
    let mut plot = |x: usize, y: usize| {
        if x < width && y < 32 {
            let offset = (y * width + x) * 4;
            pixels[offset..offset + 4].copy_from_slice(&ink);
        }
    };
    if width >= 120 {
        let start = width - 120;
        for x in start + 15..start + 25 {
            plot(x, 18);
        }
        for d in 0..10 {
            plot(start + 55 + d, 11);
            plot(start + 55 + d, 20);
            plot(start + 55, 11 + d);
            plot(start + 64, 11 + d);
            plot(start + 95 + d, 11 + d);
            plot(start + 104 - d, 11 + d);
        }
    }
    pixels
}
