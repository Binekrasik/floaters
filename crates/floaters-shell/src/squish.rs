//! Icons shrinking about their own centre while a pointer button holds them down.
//!
//! The renderer moves an image's edges to whole physical pixels, so shrinking an icon's bounds
//! would jump two pixels at a time, and sideways too where the icon starts between pixels. Here
//! the icon is redrawn smaller inside an image of the same size, which goes where the resting icon
//! would: the centre can't move, and whatever else animates the bounds is unaffected.
use std::{cell::RefCell, collections::HashMap, sync::Arc};
use thornyui::{Image, geometry::coordinate};

/// Steps between nothing and full size. The edge of a 48 pixel icon moves a tenth of a pixel in
/// one step.
const STEPS: f32 = 256.0;
/// Redrawn icons kept at once: a few complete presses.
const CACHED: usize = 256;

thread_local! {
    /// Redrawn icons by the source's identity and the step.
    static SQUISHED: RefCell<HashMap<(u64, u32), Arc<Image>>> = RefCell::new(HashMap::new());
}

/// `source` at `scale` of its size about its centre, in an image as large as `source`. A `scale`
/// of 1 or more returns `source` itself.
pub(crate) fn squished(source: &Arc<Image>, scale: f32) -> Arc<Image> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the step is between 1 and STEPS"
    )]
    let step = (scale * STEPS).round().clamp(1.0, STEPS) as u32;
    let scale = coordinate(step) / STEPS;
    if scale >= 1.0 {
        return Arc::clone(source);
    }
    SQUISHED.with_borrow_mut(|cache| {
        if cache.len() >= CACHED && !cache.contains_key(&(source.id(), step)) {
            cache.clear();
        }
        let image = cache
            .entry((source.id(), step))
            .or_insert_with(|| Arc::new(shrink(source, scale)));
        Arc::clone(image)
    })
}

/// `source` shrunk by averaging the area each pixel covers, which at sizes this close to the
/// original stays sharp and moves the edges by any fraction of a pixel.
fn shrink(source: &Image, scale: f32) -> Image {
    let (width, height) = (source.width(), source.height());
    let columns: Vec<_> = (0..width).map(|x| covered(x, width, scale)).collect();
    let mut pixels = Vec::with_capacity(source.pixels().len());
    for y in 0..height {
        let rows = covered(y, height, scale);
        for columns in &columns {
            // Premultiplied, so transparent neighbours don't tint the edges.
            let mut sum = [0.0; 4];
            for &(y, row_share) in &rows {
                for &(x, column_share) in columns {
                    let [red, green, blue, alpha] =
                        source.pixel(x, y).unwrap_or_default().map(f32::from);
                    let weight = row_share * column_share * alpha;
                    sum[0] += red * weight;
                    sum[1] += green * weight;
                    sum[2] += blue * weight;
                    sum[3] += weight;
                }
            }
            let [red, green, blue, alpha] = sum;
            pixels.extend(if alpha > 0.0 {
                [red / alpha, green / alpha, blue / alpha, alpha].map(byte)
            } else {
                [0; 4]
            });
        }
    }
    Image::from_rgba(width, height, pixels).expect("as many pixels as the source")
}

/// The source pixels that pixel `index` of `side` covers along one axis once the source is shrunk
/// to `scale` about its middle, each with its share of the pixel. The shares add up to less than 1
/// where the pixel reaches past the source.
fn covered(index: u32, side: u32, scale: f32) -> Vec<(u32, f32)> {
    let middle = coordinate(side) / 2.0;
    let source = |edge: u32| (coordinate(edge) - middle) / scale + middle;
    let (start, end) = (source(index), source(index + 1));
    (0..side)
        .filter_map(|pixel| {
            let overlap = end.min(coordinate(pixel + 1)) - start.max(coordinate(pixel));
            (overlap > 0.0).then_some((pixel, overlap * scale))
        })
        .collect()
}

fn byte(value: f32) -> u8 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to a byte"
    )]
    let byte = value.round().clamp(0.0, 255.0) as u8;
    byte
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32) -> Arc<Image> {
        let pixels = [200, 100, 50, 255].repeat(usize::try_from(width * height).expect("small"));
        Arc::new(Image::from_rgba(width, height, pixels).expect("sized"))
    }

    /// The coverage-weighted centre and the total coverage of `image`.
    fn mass(image: &Image) -> (f32, f32, f32) {
        let (mut x_sum, mut y_sum, mut total) = (0.0, 0.0, 0.0);
        for y in 0..image.height() {
            for x in 0..image.width() {
                let alpha = f32::from(image.pixel(x, y).expect("inside")[3]) / 255.0;
                x_sum += (coordinate(x) + 0.5) * alpha;
                y_sum += (coordinate(y) + 0.5) * alpha;
                total += alpha;
            }
        }
        (x_sum / total, y_sum / total, total)
    }

    #[test]
    fn every_step_of_a_press_keeps_the_centre_and_shrinks_smoothly() {
        for (width, height) in [(24, 24), (29, 29), (22, 11)] {
            let source = solid(width, height);
            let mut previous = coordinate(width * height);
            for percent in (80_u32..100).rev() {
                let scale = coordinate(percent) / 100.0;
                let image = squished(&source, scale);
                assert_eq!((image.width(), image.height()), (width, height));
                let (x, y, total) = mass(&image);
                assert!(
                    (x - coordinate(width) / 2.0).abs() < 0.01
                        && (y - coordinate(height) / 2.0).abs() < 0.01,
                    "{width}x{height} at {scale} is centred on ({x}, {y})"
                );
                assert!(total < previous, "{width}x{height} stalls at {scale}");
                previous = total;
            }
        }
    }

    #[test]
    fn edges_keep_the_icons_color() {
        let image = squished(&solid(24, 24), 0.9);
        let edge = image.pixel(1, 12).expect("inside");
        assert!((1..255).contains(&edge[3]), "{edge:?}");
        assert_eq!(edge[..3], [200, 100, 50]);
    }

    #[test]
    fn a_resting_icon_is_the_source_and_steps_are_drawn_once() {
        let source = solid(24, 24);
        assert!(Arc::ptr_eq(&squished(&source, 1.0), &source));
        assert!(Arc::ptr_eq(&squished(&source, 1.004), &source));
        assert!(Arc::ptr_eq(
            &squished(&source, 0.9),
            &squished(&source, 0.9)
        ));
    }
}
