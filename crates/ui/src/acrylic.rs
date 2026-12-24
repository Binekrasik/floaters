//! The grain of Floaters' acrylic, and the dark material of what covers the desktop: the Alt+Tab
//! switcher and the workspace overview.
//!
//! The compositor blurs what is behind an acrylic surface. This paints what goes over the blur.
use std::sync::{Arc, LazyLock};
use thornyui::{Bounds, Image, Quad, Rgba, Scene, geometry::coordinate, rgba};

/// The tint of [`overlay`] over the blurred desktop, as `0xRRGGBBAA`. It is dark in every scheme.
const OVERLAY_FILL: u32 = 0x2020_2040;
/// The one-pixel edge of dark acrylic, as `0xRRGGBBAA`.
pub const DARK_EDGE: u32 = 0x6060_6080;
/// Side of the grain tile in physical pixels. The grain repeats after it.
pub const GRAIN_SIZE: u32 = 128;
/// Opacity of each grain pixel, about 3 %.
const GRAIN_ALPHA: u8 = 8;

/// A tile of grey noise, the same in every run.
static GRAIN: LazyLock<Arc<Image>> = LazyLock::new(|| {
    let mut state: u32 = 0x9e37_79b9;
    let side = usize::try_from(GRAIN_SIZE).expect("grain tile is small");
    let mut pixels = Vec::with_capacity(side * side * 4);
    for _ in 0..side * side {
        // Xorshift: cheap, and good enough for grain nobody should see as a pattern.
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let value = state.to_be_bytes()[0];
        pixels.extend_from_slice(&[value, value, value, GRAIN_ALPHA]);
    }
    Arc::new(Image::from_rgba(GRAIN_SIZE, GRAIN_SIZE, pixels).expect("grain tile size matches"))
});

/// Mean gray of the grain tile, from 0 to 1.
static GRAIN_GRAY: LazyLock<f32> = LazyLock::new(|| {
    let total: f32 = GRAIN
        .pixels()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| f32::from(pixel[0]))
        .sum();
    total / coordinate(GRAIN_SIZE * GRAIN_SIZE) / 255.0
});

/// The fill that averages to `fill` once [`grain`] is drawn over it.
///
/// The grain's own opacity and gray come out of the fill, so a grained surface keeps the
/// opacity and mean color it had without grain.
fn under_grain(fill: Rgba) -> Rgba {
    let grain_alpha = f32::from(GRAIN_ALPHA) / 255.0;
    let alpha = (fill.alpha - grain_alpha) / (1.0 - grain_alpha);
    if alpha <= 0.0 {
        return rgba(0);
    }
    let channel = |value: f32| {
        let premultiplied = (value * fill.alpha - *GRAIN_GRAY * grain_alpha) / (1.0 - grain_alpha);
        (premultiplied / alpha).clamp(0.0, 1.0)
    };
    Rgba {
        red: channel(fill.red),
        green: channel(fill.green),
        blue: channel(fill.blue),
        alpha,
    }
}

/// Fills `bounds`, its corners rounded to `radius`, with the material of the Alt+Tab switcher.
pub fn overlay(scene: &mut Scene, bounds: Bounds, radius: f32) {
    scene.quad(Quad::filled(bounds, under_grain(rgba(OVERLAY_FILL))).rounded(radius));
    grain(scene, bounds, radius);
}

/// Tiles the grain over `bounds`, clipped to its corners rounded to `radius`.
///
/// The grain draws one tile pixel per physical pixel, anchored at the panel's corner.
pub fn grain(scene: &mut Scene, bounds: Bounds, radius: f32) {
    if bounds.is_empty() {
        return;
    }
    let side = coordinate(GRAIN_SIZE) / scene.scale().max(0.1);
    scene.push_rounded_clip(bounds, radius.max(0.0));
    let mut y = bounds.y;
    while y < bounds.bottom() {
        let mut x = bounds.x;
        while x < bounds.right() {
            scene.image(Bounds::new(x, y, side, side), &GRAIN, 1.0);
            x += side;
        }
        y += side;
    }
    scene.pop_clip();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grain_reaches_into_rounded_corners_and_stops_at_their_curve() {
        let mut scene = Scene::new(1.0);
        let bounds = Bounds::new(0.0, 0.0, 64.0, 64.0);
        scene.quad(Quad::filled(bounds, rgba(0x2020_20ff)).rounded(16.0));
        grain(&mut scene, bounds, 16.0);
        let image = thornyui::software::render(&scene, 64, 64, rgba(0)).expect("rendered");
        // Inside the top-left corner square, past the curve and well clear of its edge.
        let corner: Vec<u8> = [(6, 8), (7, 7), (8, 6), (9, 9), (10, 7), (7, 10)]
            .iter()
            .map(|&(x, y)| image.pixel(x, y).expect("in image")[0])
            .collect();
        assert!(
            corner.iter().any(|&value| value != corner[0]),
            "no grain in the corner: {corner:?}"
        );
        assert_eq!(
            image.pixel(1, 1).expect("in image")[3],
            0,
            "grain outside the curve"
        );
    }

    #[test]
    fn grain_over_its_compensated_fill_averages_to_the_fill() {
        let grain_alpha = f32::from(GRAIN_ALPHA) / 255.0;
        for fill in [rgba(0x2020_2040), rgba(0xf3f3_f3d9), rgba(0x8040_c0ff)] {
            let under = under_grain(fill);
            let alpha = grain_alpha + under.alpha * (1.0 - grain_alpha);
            assert!(
                (alpha - fill.alpha).abs() < 1.0e-4,
                "{fill:?}: alpha {alpha}"
            );
            for (value, under_value) in [
                (fill.red, under.red),
                (fill.green, under.green),
                (fill.blue, under.blue),
            ] {
                let mean =
                    *GRAIN_GRAY * grain_alpha + under_value * under.alpha * (1.0 - grain_alpha);
                assert!(
                    (mean - value * fill.alpha).abs() < 1.0e-4,
                    "{fill:?}: {mean}"
                );
            }
        }
    }
}
