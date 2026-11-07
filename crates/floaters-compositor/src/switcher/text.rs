//! Embedded Instrument Sans Medium titles with kerning and width-bounded ellipsis.
use ab_glyph::{Font, FontRef, GlyphId, PxScaleFont, ScaleFont, VariableFont, point};
use std::sync::OnceLock;

fn font() -> &'static FontRef<'static> {
    static FONT: OnceLock<FontRef<'static>> = OnceLock::new();
    FONT.get_or_init(|| {
        let mut font =
            FontRef::try_from_slice(include_bytes!("../../assets/switcher/InstrumentSans.ttf"))
                .expect("bundled Instrument Sans font");
        assert!(font.set_variation(b"wght", 500.0));
        font
    })
}

fn title_glyphs(font: &PxScaleFont<&FontRef<'_>>, text: &str, width: f32) -> Vec<(GlyphId, f32)> {
    let mut glyphs = Vec::new();
    let mut position = 0.0;
    let mut previous = None;
    for character in text.chars().take(1024).filter(|c| !c.is_control()) {
        let id = font.glyph_id(character);
        if let Some(previous) = previous {
            position += font.kern(previous, id);
        }
        let advance = font.h_advance(id);
        if position + advance > width {
            let ellipsis = font.glyph_id('…');
            while let Some((last, x)) = glyphs.last().copied() {
                position = x + font.h_advance(last) + font.kern(last, ellipsis);
                if position + font.h_advance(ellipsis) <= width {
                    break;
                }
                glyphs.pop();
            }
            if glyphs.is_empty() {
                position = 0.0;
            }
            if position + font.h_advance(ellipsis) <= width {
                glyphs.push((ellipsis, position));
            }
            return glyphs;
        }
        glyphs.push((id, position));
        previous = Some(id);
        position += advance;
    }
    glyphs
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Glyph positions are clipped to the bounded raster and coverage is in 0..=1"
)]
pub(super) fn pixels(text: &str, width: u32) -> Vec<u8> {
    let mut pixels = vec![0; usize::try_from(width * 32 * 4).expect("bounded title raster")];
    let font = font();
    let scale = font
        .pt_to_px_scale(13.0 * 72.0 / 96.0)
        .expect("font units per em");
    let scaled = font.as_scaled(scale);
    let cap_height = font
        .outline_glyph(scaled.scaled_glyph('H'))
        .expect("font has capital H")
        .px_bounds()
        .height();
    let baseline = f32::midpoint(32.0, cap_height);
    for (id, x) in title_glyphs(
        &scaled,
        text,
        f32::from(u16::try_from(width).expect("bounded title width")),
    ) {
        if let Some(outline) =
            font.outline_glyph(id.with_scale_and_position(scale, point(x, baseline)))
        {
            let bounds = outline.px_bounds();
            outline.draw(|x, y, coverage| {
                let px = i64::from(x) + bounds.min.x as i64;
                let py = i64::from(y) + bounds.min.y as i64;
                if let (Ok(px), Ok(py)) = (u32::try_from(px), u32::try_from(py))
                    && px < width
                    && py < 32
                {
                    let offset =
                        usize::try_from((py * width + px) * 4).expect("bounded raster offset");
                    let alpha = (coverage * 255.0).round() as u8;
                    pixels[offset..offset + 4].fill(alpha);
                }
            });
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switcher_titles_only_ellipsize_when_the_text_exceeds_its_slot() {
        let font = font();
        let scaled = font.as_scaled(font.pt_to_px_scale(13.0 * 72.0 / 96.0).unwrap());
        let full = title_glyphs(&scaled, "A short title", 195.0);
        let (last, x) = full.last().copied().unwrap();
        let exact_width = x + scaled.h_advance(last);
        assert_eq!(title_glyphs(&scaled, "A short title", exact_width), full);
        let truncated = title_glyphs(&scaled, "A short title", 40.0);
        let (last, x) = truncated.last().copied().unwrap();
        assert_eq!(last, font.glyph_id('…'));
        assert!(x + scaled.h_advance(last) <= 40.0);
        assert_eq!(title_glyphs(&scaled, "é🙂\n\0", 1.0), []);
        assert_eq!(pixels("", 0), Vec::<u8>::new());
    }
}
