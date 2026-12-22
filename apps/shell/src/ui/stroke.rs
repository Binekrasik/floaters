//! Outlines rasterized onto the physical pixel grid, for the taskbar's icons and the tray chevron.
//!
//! At a fractional scale such as 1.2, a one-unit stroke is 1.2 pixels wide and every edge falls
//! between pixels, so it looks blurred next to text. Here the stroke is a whole number of physical
//! pixels as heavy as the text's stems, every point moves to the nearest pixel centre (odd widths)
//! or pixel corner (even widths), and the mask is drawn one mask pixel per screen pixel.
use std::sync::Arc;
use thornyui::{Bounds, Image, Scene};

/// How heavy a stroke is next to text of a given size: the stems of the shell's medium weight
/// are about a tenth of the text size.
const STEM_PER_EM: f32 = 0.1;

/// The stroke width, in whole physical pixels, that matches `text_size` logical text at `scale`.
pub(crate) fn width(text_size: f32, scale: f32) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "text sizes and scale factors are small and positive"
    )]
    let width = (text_size * scale * STEM_PER_EM).round() as u32;
    width.clamp(1, 16)
}

/// The side, in physical pixels, of an icon `logical` pixels square at `scale`.
pub(crate) fn physical_side(logical: f32, scale: f32) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "icon sizes are small and scale factors positive"
    )]
    let side = (logical * scale).round() as u32;
    side.clamp(1, 512)
}

/// Where a mask `physical` pixels square goes so it is centred on (`centre_x`, `centre_y`) and
/// covers whole screen pixels at `scale`.
fn placed(centre_x: f32, centre_y: f32, physical: u32, scale: f32) -> Bounds {
    let side = thornyui::geometry::coordinate(physical);
    let origin = |centre: f32| ((centre * scale - side / 2.0).round()) / scale;
    Bounds::new(
        origin(centre_x),
        origin(centre_y),
        side / scale,
        side / scale,
    )
}

/// Draws `mask` centred on (`centre_x`, `centre_y`), one mask pixel per screen pixel.
pub(crate) fn draw(
    scene: &mut Scene,
    mask: &Arc<Image>,
    centre_x: f32,
    centre_y: f32,
    color: thornyui::Rgba,
) {
    let bounds = placed(centre_x, centre_y, mask.width(), scene.scale());
    scene.mask(bounds, mask, color);
}

/// `points` in pixels of a `side` pixel grid, for strokes `width` pixels wide: every point goes to
/// the nearest pixel centre for odd widths and pixel corner for even ones.
fn hint(points: &[(f32, f32)], side: u32, width: u32) -> Vec<(f32, f32)> {
    let unit = thornyui::geometry::coordinate(side) / 16.0;
    let offset = if width % 2 == 1 { 0.5 } else { 0.0 };
    let snap = |value: f32| (value * unit - offset).round() + offset;
    points.iter().map(|&(x, y)| (snap(x), snap(y))).collect()
}

/// Strokes the line through `points`, given in 16 units, with round caps and joins into a white
/// coverage mask `side` pixels square.
pub(crate) fn rasterize(points: &[(f32, f32)], side: u32, width: u32) -> Image {
    let points = hint(points, side, width);
    let half = thornyui::geometry::coordinate(width) / 2.0;
    let mut pixels = Vec::with_capacity(usize::try_from(side * side * 4).unwrap_or(0));
    for y in 0..side {
        for x in 0..side {
            let point = (
                thornyui::geometry::coordinate(x) + 0.5,
                thornyui::geometry::coordinate(y) + 0.5,
            );
            let distance = points
                .windows(2)
                .map(|pair| segment_distance(point, pair[0], pair[1]))
                .fold(f32::INFINITY, f32::min);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "coverage is between 0 and 1"
            )]
            let alpha = ((half - distance + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8;
            pixels.extend_from_slice(&[255, 255, 255, alpha]);
        }
    }
    Image::from_rgba(side, side, pixels).expect("pixels match the size")
}

fn segment_distance(point: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = dx * dx + dy * dy;
    let t = if length <= f32::EPSILON {
        0.0
    } else {
        (((point.0 - a.0) * dx + (point.1 - a.1) * dy) / length).clamp(0.0, 1.0)
    };
    let (nearest_x, nearest_y) = (a.0 + t * dx, a.1 + t * dy);
    ((point.0 - nearest_x).powi(2) + (point.1 - nearest_y).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strokes_are_as_heavy_as_medium_text() {
        assert_eq!(width(14.0, 1.0), 1);
        assert_eq!(width(14.0, 1.2), 2);
        assert_eq!(width(14.0, 1.5), 2);
        assert_eq!(width(14.0, 2.0), 3);
        assert_eq!(physical_side(16.0, 1.2), 19);
    }

    #[test]
    fn straight_strokes_cover_whole_pixels_at_fractional_scales() {
        let mask = rasterize(&[(3.0, 8.0), (13.0, 8.0)], 19, 2);
        let drawn: Vec<u8> = (0..19)
            .map(|y| mask.pixel(9, y).expect("in the mask")[3])
            .filter(|&alpha| alpha > 0)
            .collect();
        assert_eq!(drawn, [255, 255]);
    }
}
