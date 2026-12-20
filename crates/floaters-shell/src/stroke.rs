//! Outline icons rasterized onto the physical pixel grid, for the taskbar's status area and tray.
//!
//! The icons are 16-unit SVGs of round-capped outlines. Drawn as SVGs at a fractional scale such
//! as 1.2, a one-unit stroke is 1.2 pixels wide and every edge falls between pixels, so the icon
//! looks blurred next to text. Here the stroke is a whole number of physical pixels as heavy as
//! the text's stems, every point that starts or ends a segment moves to the nearest pixel centre
//! (odd widths) or pixel corner (even widths), and the mask is drawn one mask pixel per screen
//! pixel.
use std::{cell::RefCell, collections::HashMap, sync::Arc};
use thornyui::{Bounds, Icon, Image, Scene};

/// How heavy a stroke is next to text of a given size: the stems of the shell's medium weight
/// are about a tenth of the text size.
const STEM_PER_EM: f32 = 0.1;

/// Line segments a curve is flattened into, per curve.
const CURVE_STEPS: u16 = 12;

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

/// A point of an outline in 16-unit icon coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Point {
    pub(crate) x: f32,
    pub(crate) y: f32,
    /// Whether a segment of the source path starts or ends here. Only these snap to the pixel
    /// grid; the points a curve is flattened into between them follow their ends.
    pub(crate) end: bool,
}

impl Point {
    pub(crate) const fn end(x: f32, y: f32) -> Self {
        Self { x, y, end: true }
    }
}

/// An open or closed polyline.
#[derive(Clone, Debug, Default)]
pub(crate) struct Outline {
    pub(crate) points: Vec<Point>,
    /// Whether the outline clears a gap around itself in the outlines it crosses, like the slash
    /// of a muted microphone. An SVG marks it with `id="knockout"`.
    pub(crate) knockout: bool,
}

pub(crate) type Outlines = Vec<Outline>;

/// An icon's name, side and stroke width.
type Key = (&'static str, u32, u32);

thread_local! {
    /// Masks by icon, side and stroke width.
    static ICONS: RefCell<HashMap<Key, Option<Arc<Image>>>> = RefCell::new(HashMap::new());
}

/// `icon`'s mask, `side` physical pixels square with strokes `width` pixels wide, or `None` when
/// it isn't one of the shell's icons or its SVG does not parse.
pub(crate) fn icon(icon: Icon, side: u32, width: u32) -> Option<Arc<Image>> {
    let key = (icon.name(), side, width);
    if let Some(mask) = ICONS.with(|cache| cache.borrow().get(&key).cloned()) {
        return mask;
    }
    let mask = crate::icons::svg(icon)
        .and_then(outlines)
        .map(|outlines| Arc::new(rasterize(&outlines, side, width)));
    ICONS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 256 {
            cache.clear();
        }
        cache.insert(key, mask.clone());
    });
    mask
}

/// The stroked paths of an SVG, flattened, in its user units.
fn outlines(svg: &[u8]) -> Option<Outlines> {
    let tree = usvg::Tree::from_data(svg, &usvg::Options::default()).ok()?;
    let mut lines = Vec::new();
    collect(tree.root(), &mut lines);
    Some(lines)
}

fn collect(group: &usvg::Group, lines: &mut Outlines) {
    use usvg::tiny_skia_path::PathSegment;
    for node in group.children() {
        match node {
            usvg::Node::Group(group) => collect(group, lines),
            usvg::Node::Path(path) if path.stroke().is_some() => {
                let transform = path.abs_transform();
                let map = |mut point: usvg::tiny_skia_path::Point| {
                    transform.map_point(&mut point);
                    Point::end(point.x, point.y)
                };
                let knockout = path.id() == "knockout";
                let mut line: Vec<Point> = Vec::new();
                let mut start = Point::end(0.0, 0.0);
                for segment in path.data().segments() {
                    match segment {
                        PathSegment::MoveTo(point) => {
                            if line.len() > 1 {
                                lines.push(Outline {
                                    points: std::mem::take(&mut line),
                                    knockout,
                                });
                            }
                            line.clear();
                            start = map(point);
                            line.push(start);
                        }
                        PathSegment::LineTo(point) => line.push(map(point)),
                        PathSegment::QuadTo(control, point) => {
                            let from = line.last().copied().unwrap_or(start);
                            let (control, to) = (map(control), map(point));
                            // The cubic with the same shape.
                            let first = lerp(from, control, 2.0 / 3.0);
                            let second = lerp(to, control, 2.0 / 3.0);
                            curve(&mut line, from, first, second, to);
                        }
                        PathSegment::CubicTo(first, second, point) => {
                            let from = line.last().copied().unwrap_or(start);
                            curve(&mut line, from, map(first), map(second), map(point));
                        }
                        PathSegment::Close => line.push(start),
                    }
                }
                if line.len() > 1 {
                    lines.push(Outline {
                        points: line,
                        knockout,
                    });
                }
            }
            _ => {}
        }
    }
}

fn lerp(a: Point, b: Point, t: f32) -> Point {
    Point::end(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}

/// Appends a cubic curve's points after `from` to `line`.
fn curve(line: &mut Vec<Point>, from: Point, first: Point, second: Point, to: Point) {
    for step in 1..CURVE_STEPS {
        let t = f32::from(step) / f32::from(CURVE_STEPS);
        let u = 1.0 - t;
        let blend = |a: f32, b: f32, c: f32, d: f32| {
            u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d
        };
        line.push(Point {
            x: blend(from.x, first.x, second.x, to.x),
            y: blend(from.y, first.y, second.y, to.y),
            end: false,
        });
    }
    line.push(to);
}

/// `lines` in pixels of a `side` pixel grid, for strokes `width` pixels wide: segment ends go to
/// the nearest pixel centre for odd widths and pixel corner for even ones, so straight strokes
/// cover whole pixels, and the points between them shift by the blend of their ends' moves.
fn hint(lines: &Outlines, side: u32, width: u32) -> Vec<(Vec<(f32, f32)>, bool)> {
    let unit = thornyui::geometry::coordinate(side) / 16.0;
    let offset = if width % 2 == 1 { 0.5 } else { 0.0 };
    let snap = |value: f32| (value * unit - offset).round() + offset;
    lines
        .iter()
        .map(|outline| {
            let line = &outline.points;
            let shift = |point: Point| {
                (
                    snap(point.x) - point.x * unit,
                    snap(point.y) - point.y * unit,
                )
            };
            let points = line
                .iter()
                .enumerate()
                .map(|(index, &point)| {
                    let before = line[..=index].iter().rposition(|point| point.end);
                    let after = line[index..]
                        .iter()
                        .position(|point| point.end)
                        .map(|offset| index + offset);
                    let (dx, dy) = match (before, after) {
                        (Some(before), Some(after)) if before != after => {
                            #[expect(clippy::cast_precision_loss, reason = "short lines")]
                            let t = (index - before) as f32 / (after - before) as f32;
                            let (bx, by) = shift(line[before]);
                            let (ax, ay) = shift(line[after]);
                            (bx + (ax - bx) * t, by + (ay - by) * t)
                        }
                        (Some(nearest), _) | (None, Some(nearest)) => shift(line[nearest]),
                        (None, None) => (0.0, 0.0),
                    };
                    (point.x * unit + dx, point.y * unit + dy)
                })
                .collect();
            (points, outline.knockout)
        })
        .collect()
}

/// Strokes `lines`, given in 16 units, with round caps and joins into a white coverage mask
/// `side` pixels square. Knockout outlines first clear a gap of about half the stroke around
/// themselves.
pub(crate) fn rasterize(lines: &Outlines, side: u32, width: u32) -> Image {
    let lines = hint(lines, side, width);
    let half = thornyui::geometry::coordinate(width) / 2.0;
    let gap = thornyui::geometry::coordinate(width.div_ceil(2));
    let nearest = |point: (f32, f32), knockout: bool| {
        lines
            .iter()
            .filter(|(_, cuts)| *cuts == knockout)
            .flat_map(|(line, _)| line.windows(2))
            .map(|pair| segment_distance(point, pair[0], pair[1]))
            .fold(f32::INFINITY, f32::min)
    };
    let coverage = |distance: f32, half: f32| (half - distance + 0.5).clamp(0.0, 1.0);
    let mut pixels = Vec::with_capacity(usize::try_from(side * side * 4).unwrap_or(0));
    for y in 0..side {
        for x in 0..side {
            let point = (
                thornyui::geometry::coordinate(x) + 0.5,
                thornyui::geometry::coordinate(y) + 0.5,
            );
            let cut = nearest(point, true);
            let drawn = coverage(nearest(point, false), half) * (1.0 - coverage(cut, half + gap));
            let covered = drawn.max(coverage(cut, half));
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "coverage is between 0 and 1"
            )]
            let alpha = (covered * 255.0).round() as u8;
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

    fn alpha(mask: &Image, x: u32, y: u32) -> u8 {
        mask.pixel(x, y).expect("in the mask")[3]
    }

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
        // The microphone on the 19-pixel grid of scale 1.2: down its middle, the pill's lower end,
        // a two-pixel gap, then the cradle, the stand and the base without a seam.
        let mask = icon(crate::icons::MICROPHONE, 19, 2).expect("a bundled icon");
        let column: Vec<u8> = (0..19).map(|y| alpha(&mask, 9, y)).collect();
        assert!(column[10] > 240 && column[11] > 240, "{column:?}");
        assert!(column[12] < 8 && column[13] < 8, "{column:?}");
        assert!(column[14..].iter().all(|&a| a == 255), "{column:?}");
        // The base is a horizontal line two whole rows tall.
        for x in 7..=11 {
            assert_eq!((alpha(&mask, x, 17), alpha(&mask, x, 18)), (255, 255));
        }
    }

    #[test]
    fn a_knockout_clears_a_gap_around_itself() {
        let crossing = vec![
            Outline {
                points: vec![Point::end(8.0, 2.0), Point::end(8.0, 14.0)],
                knockout: false,
            },
            Outline {
                points: vec![Point::end(2.0, 8.0), Point::end(14.0, 8.0)],
                knockout: true,
            },
        ];
        let mask = rasterize(&crossing, 16, 2);
        // The knockout's own rows stay drawn, the rows next to them are cleared, and the
        // vertical line resumes past the gap.
        assert_eq!((alpha(&mask, 8, 7), alpha(&mask, 8, 8)), (255, 255));
        assert_eq!((alpha(&mask, 8, 6), alpha(&mask, 8, 9)), (0, 0));
        assert_eq!((alpha(&mask, 8, 4), alpha(&mask, 8, 11)), (255, 255));
    }

    #[test]
    fn every_icon_strokes_at_fractional_scales() {
        for &(icon, _) in crate::icons::ALL {
            let mask = super::icon(icon, 19, 2).expect("a bundled icon parses");
            let covered = (0..19)
                .flat_map(|y| (0..19).map(move |x| (x, y)))
                .filter(|&(x, y)| alpha(&mask, x, y) > 0)
                .count();
            assert!(covered > 8, "{} draws something", icon.name());
        }
    }
}
