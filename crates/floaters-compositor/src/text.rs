//! Cached decoration glyphs and compositor recovery-dialog text.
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
/// Rows of a [`title_pixels`] raster at `scale`.
pub(crate) fn title_rows(scale: f32) -> usize {
    scaled(32.0, scale).max(1)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "scaled layout lengths are small and non-negative"
)]
fn scaled(length: f32, scale: f32) -> usize {
    (length * scale).round().max(0.0) as usize
}

/// Premultiplied title glyphs and caption icons, `width` pixels wide and [`title_rows`] high,
/// laid out for a 32-pixel title bar drawn at `scale` physical pixels per logical one.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "Glyph positions round to raster pixels; coverage from ab_glyph is in 0..=1"
)]
pub(crate) fn title_pixels(
    font: Option<&FontArc>,
    text: &str,
    width: usize,
    focused: bool,
    scale: f32,
) -> Vec<u8> {
    let rows = title_rows(scale);
    let mut pixels = vec![0; width * rows * 4];
    if let Some(font) = font {
        let px = PxScale::from(14.0 * scale);
        let scaled_font = font.as_scaled(px);
        let mut position = 12.0 * scale;
        let limit = width.saturating_sub(scaled(132.0, scale)).min(4096) as f32;
        for character in text
            .chars()
            .filter(|character| !character.is_control())
            .take(128)
        {
            let id = font.glyph_id(character);
            if position + scaled_font.h_advance(id) > limit {
                break;
            }
            let glyph = id.with_scale_and_position(px, point(position, (21.0 * scale).round()));
            if let Some(outline) = font.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                outline.draw(|x, y, coverage| {
                    let px = i64::from(x) + bounds.min.x as i64;
                    let py = i64::from(y) + bounds.min.y as i64;
                    if let (Ok(px), Ok(py)) = (usize::try_from(px), usize::try_from(py))
                        && px < width
                        && py < rows
                    {
                        let offset = (py * width + px) * 4;
                        let alpha = (coverage * 255.0).round() as u8;
                        let shade: u8 = if focused { 242 } else { 158 };
                        pixels[offset..offset + 4].copy_from_slice(
                            &[u8::try_from(u16::from(shade) * u16::from(alpha) / 255)
                                .expect("premultiplied channel fits u8");
                                4],
                        );
                        pixels[offset + 3] = alpha;
                    }
                });
            }
            position += scaled_font.h_advance(id);
        }
    }
    let ink = if focused {
        [242, 242, 242, 255]
    } else {
        [158, 158, 158, 255]
    };
    // Icon strokes are one logical pixel thick.
    let thickness = scaled(1.0, scale).max(1);
    let mut plot = |x: usize, y: usize| {
        for dy in 0..thickness {
            for dx in 0..thickness {
                let (x, y) = (x + dx, y + dy);
                if x < width && y < rows {
                    let offset = (y * width + x) * 4;
                    pixels[offset..offset + 4].copy_from_slice(&ink);
                }
            }
        }
    };
    let controls = scaled(120.0, scale);
    if width >= controls {
        let start = width - controls;
        let at = |length: f32| scaled(length, scale);
        // Logical icon strokes, sampled once per physical pixel along their length.
        let steps = scaled(10.0, scale).max(1);
        for step in 0..steps {
            let t = step as f32 / scale;
            plot(start + at(15.0 + t), at(18.0));
            plot(start + at(55.0 + t), at(11.0));
            plot(start + at(55.0 + t), at(20.0));
            plot(start + at(55.0), at(11.0 + t));
            plot(start + at(64.0), at(11.0 + t));
            plot(start + at(95.0 + t), at(11.0 + t));
            plot(start + at(104.0 - t), at(11.0 + t));
        }
    }
    pixels
}

/// Opaque BGRA pixels for a server-side title bar: background color, optional hovered button
/// fill, title glyphs, and minimize/maximize/close icons, `width` by `height` physical pixels of
/// a bar drawn at `scale`.
#[expect(
    clippy::too_many_arguments,
    reason = "everything a title bar shows, and the scale it is drawn at"
)]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped normalized RGBA channels map directly to 0..=255 bytes"
)]
pub(crate) fn title_bar_pixels(
    font: Option<&FontArc>,
    text: &str,
    width: usize,
    height: usize,
    focused: bool,
    background: [f32; 4],
    hover: Option<crate::actions::Action>,
    scale: f32,
) -> Vec<u8> {
    let to_bgra = |c: [f32; 4]| -> [u8; 4] {
        [
            (c[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            255,
        ]
    };
    let bg = to_bgra(background);
    let mut pixels = vec![0u8; width * height * 4];
    for pixel in pixels.as_chunks_mut::<4>().0 {
        *pixel = bg;
    }
    if let Some(hover_action) = hover {
        let index = match hover_action {
            crate::actions::Action::Minimize => Some(0usize),
            crate::actions::Action::Maximize => Some(1),
            crate::actions::Action::Close => Some(2),
            _ => None,
        };
        if let Some(index) = index {
            let color = to_bgra(if hover_action == crate::actions::Action::Close {
                [0.72, 0.15, 0.19, 1.0]
            } else {
                [0.29, 0.35, 0.45, 1.0]
            });
            let bx0 = width
                .saturating_sub(scaled(120.0, scale))
                .saturating_add(scaled(40.0, scale) * index);
            let bx1 = bx0.saturating_add(scaled(40.0, scale)).min(width);
            for y in 0..height {
                let row = y * width;
                for x in bx0..bx1 {
                    let offset = (row + x) * 4;
                    pixels[offset..offset + 4].copy_from_slice(&color);
                }
            }
        }
    }
    let overlay = title_pixels(font, text, width, focused, scale);
    let rows = height.min(title_rows(scale));
    for y in 0..rows {
        let row = y * width;
        for x in 0..width {
            let offset = (row + x) * 4;
            let alpha = u16::from(overlay[offset + 3]);
            if alpha == 0 {
                continue;
            }
            if alpha == 255 {
                pixels[offset..offset + 4].copy_from_slice(&overlay[offset..offset + 4]);
            } else {
                let inv = 255 - alpha;
                for channel in 0..3 {
                    pixels[offset + channel] = u8::try_from(
                        u16::from(overlay[offset + channel])
                            + u16::from(pixels[offset + channel]) * inv / 255,
                    )
                    .unwrap_or(255);
                }
                pixels[offset + 3] = 255;
            }
        }
    }
    pixels
}

/// A button of a compositor dialog: its label and its left and right edges.
pub(crate) struct DialogButton<'a> {
    pub(crate) label: &'a str,
    pub(crate) left: usize,
    pub(crate) right: usize,
    /// A button that ends something for good, drawn in red.
    pub(crate) destructive: bool,
}

/// Opaque 440 by 156 compositor dialog pixels in premultiplied BGRA order: a title, a headline,
/// one line of detail and buttons in the row from y 100 to 140.
pub(crate) fn dialog_pixels(
    font: Option<&FontArc>,
    title: &str,
    headline: &str,
    detail: &str,
    buttons: &[DialogButton<'_>],
) -> Vec<u8> {
    let mut pixels = [35, 29, 24, 255].repeat(440 * 156);
    for button in buttons {
        let color = if button.destructive {
            [48, 42, 160, 255]
        } else {
            [95, 75, 55, 255]
        };
        for y in 100..140 {
            for x in button.left..button.right.min(440) {
                pixels[(y * 440 + x) * 4..(y * 440 + x + 1) * 4].copy_from_slice(&color);
            }
        }
    }
    let lines = [
        (title, 16, 8, 424),
        (headline, 16, 36, 424),
        (detail, 16, 64, 424),
    ];
    let labels = buttons.iter().map(|button| {
        (
            button.label,
            button.left + 12,
            104,
            button.right - button.left - 12,
        )
    });
    for (text, x, y, width) in lines.into_iter().chain(labels) {
        // The title raster reserves 132 pixels for caption controls; the extra width leaves this line untruncated.
        let line = title_pixels(font, text, width + 132, true, 1.0);
        for row in 0..32 {
            for column in 0..width.min(440 - x) {
                let source = (row * (width + 132) + column) * 4;
                let target = ((row + y) * 440 + column + x) * 4;
                let alpha = u16::from(line[source + 3]);
                for channel in 0..3 {
                    pixels[target + channel] = u8::try_from(
                        u16::from(line[source + channel])
                            + u16::from(pixels[target + channel]) * (255 - alpha) / 255,
                    )
                    .expect("premultiplied composition fits");
                }
            }
        }
    }
    pixels
}

/// Pixels of the display confirmation card, premultiplied BGRA, sized
/// [`crate::confirm::WIDTH`] by [`crate::confirm::HEIGHT`].
pub(crate) fn confirm_pixels(font: Option<&FontArc>, seconds: u64) -> Vec<u8> {
    const W: usize = crate::confirm::WIDTH as usize;
    const H: usize = crate::confirm::HEIGHT as usize;
    let mut pixels = [35, 29, 24, 255].repeat(W * H);
    // A one-pixel light border keeps the card distinct on any background.
    for y in 0..H {
        for x in 0..W {
            if x == 0 || y == 0 || x == W - 1 || y == H - 1 {
                pixels[(y * W + x) * 4..(y * W + x + 1) * 4].copy_from_slice(&[120, 110, 100, 255]);
            }
        }
    }
    for (left, right, color) in [
        (232, 344, [95, 75, 55, 255]),
        (352, 468, [217, 90, 65, 255]),
    ] {
        for y in 100..140 {
            for x in left..right {
                pixels[(y * W + x) * 4..(y * W + x + 1) * 4].copy_from_slice(&color);
            }
        }
    }
    let countdown = if seconds == 1 {
        "Reverting in 1 second.".to_owned()
    } else {
        format!("Reverting in {seconds} seconds.")
    };
    for (text, x, y, width) in [
        ("Keep these display settings?", 16, 12, 448),
        (countdown.as_str(), 16, 44, 448),
        ("Revert", 264, 104, 76),
        ("Keep changes", 366, 104, 100),
    ] {
        let line = title_pixels(font, text, width + 132, true, 1.0);
        for row in 0..32 {
            for column in 0..width.min(W - x) {
                let source = (row * (width + 132) + column) * 4;
                let target = ((row + y) * W + column + x) * 4;
                let alpha = u16::from(line[source + 3]);
                for channel in 0..3 {
                    pixels[target + channel] = u8::try_from(
                        u16::from(line[source + channel])
                            + u16::from(pixels[target + channel]) * (255 - alpha) / 255,
                    )
                    .expect("premultiplied composition fits");
                }
            }
        }
    }
    pixels
}
