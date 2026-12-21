//! Material Symbols rasterized onto the physical pixel grid, for the taskbar's status area.
//!
//! The symbols are filled SVGs whose units are logical pixels. Drawn as they are at a fractional
//! scale such as 1.2, their strokes are 1.8 pixels wide and every edge falls between pixels, so
//! they look blurred next to text. [`Fit`] moves the straight edges and round extremes of a symbol
//! to whole pixels instead, as a font's hinting does, and the mask is drawn one mask pixel per
//! screen pixel.
use crate::icons;
use std::{cell::RefCell, collections::HashMap, sync::Arc};
use thornyui::{Icon, Image, geometry::coordinate};
use tiny_skia::{FillRule, Mask, Path, PathBuilder, PathSegment, Point, Transform};

/// The battery symbols' natural size in logical pixels.
pub(crate) const BATTERY: (f32, f32) = (17.8, 9.0);

/// The shortest straight run, in logical pixels, that counts as an edge to put on the grid.
const SHORTEST_EDGE: f32 = 0.35;

/// The corner radius of a partly filled battery's level, in logical pixels.
const LEVEL_RADIUS: f32 = 0.75;

/// Masks each cache holds before it starts over.
const CACHED: usize = 256;

/// A battery symbol's name, percentage, logical height, scale and direction.
type BatteryKey = (&'static str, u8, u32, u32, bool);

/// Masks by what they show; `None` for symbols that can't be drawn.
type Cache<K> = RefCell<HashMap<K, Option<Arc<Image>>>>;

/// Edge positions along one axis, each with the edge's length.
type Edges = Vec<(f32, f32)>;

thread_local! {
    /// Masks by icon and side.
    static ICONS: Cache<(&'static str, u32)> = RefCell::new(HashMap::new());
    static BATTERIES: Cache<BatteryKey> = RefCell::new(HashMap::new());
}

/// `icon`'s mask, `side` physical pixels square, or `None` when it isn't one of the shell's icons
/// or its SVG does not parse.
pub(crate) fn icon(icon: Icon, side: u32) -> Option<Arc<Image>> {
    cached(&ICONS, (icon.name(), side), || {
        let shapes = shapes(icons::svg(icon)?)?;
        let scale = coordinate(side) / 16.0;
        let fit = Fit::centred(shapes.iter().map(|shape| &shape.path), scale);
        let mut mask = Mask::new(side, side)?;
        for shape in &shapes {
            mask.fill_path(
                &fit.apply(&shape.path)?,
                shape.rule,
                true,
                Transform::identity(),
            );
        }
        white(&mask, false)
    })
}

/// The battery symbol `icon` filled to `percent`, `height` logical pixels tall at `scale`. The
/// body's outline starts at the mask's top left corner and reaches its last row; right to left it
/// is the mirror image, so the body starts at the right edge.
pub(crate) fn battery(
    icon: Icon,
    percent: u8,
    height: f32,
    scale: f32,
    rtl: bool,
) -> Option<Arc<Image>> {
    let percent = percent.min(100);
    cached(
        &BATTERIES,
        (icon.name(), percent, height.to_bits(), scale.to_bits(), rtl),
        || {
            let mask = battery_mask(&shapes(icons::svg(icon)?)?, percent, height, scale)?;
            white(&mask, rtl)
        },
    )
}

fn cached<K: std::hash::Hash + Eq>(
    cache: &'static std::thread::LocalKey<Cache<K>>,
    key: K,
    draw: impl FnOnce() -> Option<Image>,
) -> Option<Arc<Image>> {
    cache.with_borrow_mut(|cache| {
        if cache.len() >= CACHED && !cache.contains_key(&key) {
            cache.clear();
        }
        cache
            .entry(key)
            .or_insert_with(|| draw().map(Arc::new))
            .clone()
    })
}

fn battery_mask(shapes: &[Shape], percent: u8, target_height: f32, scale: f32) -> Option<Mask> {
    let unit_scale = scale * (target_height / BATTERY.1);
    // The badge has its own fit, so the body has the same size with and without one.
    let body = shapes.iter().filter(|shape| shape.part != Part::Badge);
    let fit = Fit::from_corner(body.map(|shape| &shape.path), unit_scale);
    let height = fit.y.at(BATTERY.1);
    let badge = Fit::centred(
        shapes
            .iter()
            .filter(|shape| shape.part == Part::Badge)
            .map(|shape| &shape.path),
        unit_scale,
    )
    .shifted(
        fit.x.at(BATTERY.0) - BATTERY.0 * unit_scale,
        (height - BATTERY.1 * unit_scale) / 2.0,
    );
    let paths = shapes
        .iter()
        .map(|shape| match shape.part {
            Part::Badge => badge.apply(&shape.path),
            Part::Body | Part::Level => fit.apply(&shape.path),
        })
        .collect::<Option<Vec<Path>>>()?;
    let width = paths
        .iter()
        .map(|path| path.bounds().right())
        .fold(1.0, f32::max);
    let mut mask = Mask::new(whole(width.ceil()), whole(height))?;
    for (shape, path) in shapes.iter().zip(&paths) {
        if shape.part == Part::Level {
            fill_level(&mut mask, path, shape.rule, percent, unit_scale)?;
        } else {
            mask.fill_path(path, shape.rule, true, Transform::identity());
        }
    }
    Some(mask)
}

/// Adds the first `percent` of `path`'s width to `mask`, ending on a whole pixel.
fn fill_level(mask: &mut Mask, path: &Path, rule: FillRule, percent: u8, scale: f32) -> Option<()> {
    let bounds = path.bounds();
    let mut level = Mask::new(mask.width(), mask.height())?;
    level.fill_path(path, rule, true, Transform::identity());
    if percent < 100 {
        let length = (bounds.width() * f32::from(percent) / 100.0).round();
        if length < 1.0 {
            return Some(());
        }
        let filled = rounded(
            bounds.left(),
            bounds.top(),
            length,
            bounds.height(),
            LEVEL_RADIUS * scale,
        )?;
        level.intersect_path(&filled, FillRule::Winding, true, Transform::identity());
    }
    for (drawn, &level) in mask.data_mut().iter_mut().zip(level.data()) {
        *drawn = (*drawn).max(level);
    }
    Some(())
}

/// `length` in pixels as a mask's side.
fn whole(length: f32) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to a small positive range"
    )]
    let pixels = length.round().clamp(1.0, 512.0) as u32;
    pixels
}

/// `mask` as a white image, mirrored when `mirrored`.
fn white(mask: &Mask, mirrored: bool) -> Option<Image> {
    let row_length = usize::try_from(mask.width()).ok()?;
    let mut pixels = Vec::with_capacity(mask.data().len() * 4);
    for row in mask.data().chunks_exact(row_length) {
        let mut push = |&alpha: &u8| pixels.extend_from_slice(&[255, 255, 255, alpha]);
        if mirrored {
            row.iter().rev().for_each(&mut push);
        } else {
            row.iter().for_each(&mut push);
        }
    }
    Image::from_rgba(mask.width(), mask.height(), pixels)
}

/// A rectangle with corners rounded by up to `radius`.
fn rounded(x: f32, y: f32, width: f32, height: f32, radius: f32) -> Option<Path> {
    let radius = radius.min(width / 2.0).min(height / 2.0);
    let (right, bottom) = (x + width, y + height);
    let mut path = PathBuilder::new();
    path.move_to(x + radius, y);
    path.line_to(right - radius, y);
    path.quad_to(right, y, right, y + radius);
    path.line_to(right, bottom - radius);
    path.quad_to(right, bottom, right - radius, bottom);
    path.line_to(x + radius, bottom);
    path.quad_to(x, bottom, x, bottom - radius);
    path.line_to(x, y + radius);
    path.quad_to(x, y, x + radius, y);
    path.close();
    path.finish()
}

/// What a path of a symbol stands for, by its SVG id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    /// No id: always drawn as it is.
    Body,
    /// `level`: a battery's charge when full, drawn up to the percentage.
    Level,
    /// `badge`: the sign beside a battery that names its state.
    Badge,
}

/// A filled path in logical pixels.
struct Shape {
    path: Path,
    rule: FillRule,
    part: Part,
}

/// The filled paths of an SVG, or `None` when it does not parse.
fn shapes(svg: &[u8]) -> Option<Vec<Shape>> {
    let tree = usvg::Tree::from_data(svg, &usvg::Options::default()).ok()?;
    let mut shapes = Vec::new();
    collect(tree.root(), &mut shapes)?;
    Some(shapes)
}

fn collect(group: &usvg::Group, shapes: &mut Vec<Shape>) -> Option<()> {
    for node in group.children() {
        match node {
            usvg::Node::Group(group) => collect(group, shapes)?,
            usvg::Node::Path(path) => {
                let Some(fill) = path.fill() else {
                    continue;
                };
                shapes.push(Shape {
                    path: path.data().clone().transform(path.abs_transform())?,
                    rule: match fill.rule() {
                        usvg::FillRule::NonZero => FillRule::Winding,
                        usvg::FillRule::EvenOdd => FillRule::EvenOdd,
                    },
                    part: match path.id() {
                        "level" => Part::Level,
                        "badge" => Part::Badge,
                        _ => Part::Body,
                    },
                });
            }
            _ => {}
        }
    }
    Some(())
}

/// Where a symbol's coordinates go on the pixel grid.
struct Fit {
    x: Axis,
    y: Axis,
}

impl Fit {
    /// Keeps the middle of the outermost edges where it is, to the nearest pixel.
    fn centred<'a>(paths: impl Iterator<Item = &'a Path>, scale: f32) -> Self {
        let (x, y) = edges(paths);
        Self {
            x: Axis::new(x, scale),
            y: Axis::new(y, scale),
        }
    }

    /// Puts the first edge of either axis at zero.
    fn from_corner<'a>(paths: impl Iterator<Item = &'a Path>, scale: f32) -> Self {
        let fit = Self::centred(paths, scale);
        let (x, y) = (fit.x.start(), fit.y.start());
        fit.shifted(-x, -y)
    }

    /// Moves everything by the whole pixels nearest to `x` and `y`.
    fn shifted(mut self, x: f32, y: f32) -> Self {
        self.x.shift(x.round());
        self.y.shift(y.round());
        self
    }

    fn apply(&self, path: &Path) -> Option<Path> {
        let map = |point: Point| (self.x.at(point.x), self.y.at(point.y));
        let mut fitted = PathBuilder::new();
        for segment in path.segments() {
            match segment {
                PathSegment::MoveTo(to) => {
                    let (x, y) = map(to);
                    fitted.move_to(x, y);
                }
                PathSegment::LineTo(to) => {
                    let (x, y) = map(to);
                    fitted.line_to(x, y);
                }
                PathSegment::QuadTo(control, to) => {
                    let ((cx, cy), (x, y)) = (map(control), map(to));
                    fitted.quad_to(cx, cy, x, y);
                }
                PathSegment::CubicTo(first, second, to) => {
                    let ((ax, ay), (bx, by), (x, y)) = (map(first), map(second), map(to));
                    fitted.cubic_to(ax, ay, bx, by, x, y);
                }
                PathSegment::Close => fitted.close(),
            }
        }
        fitted.finish()
    }
}

/// One axis of a [`Fit`]: edges in logical pixels with the whole pixel each goes to, both
/// ascending. Coordinates between two edges keep their relative place, and those outside move
/// with the outermost edge.
struct Axis {
    scale: f32,
    edges: Vec<(f32, f32)>,
}

impl Axis {
    /// Fits `found` edges, given as positions and lengths. Distances between neighbours round to
    /// whole pixels one by one, so equal strokes and gaps stay equal.
    fn new(mut found: Edges, scale: f32) -> Self {
        found.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut kept: Vec<f32> = Vec::new();
        for (position, _) in found {
            // Edges closer than this belong to one line of pixels; the longest stands for them.
            if kept
                .iter()
                .all(|other| (other - position).abs() * scale >= 0.75)
            {
                kept.push(position);
            }
        }
        kept.sort_by(f32::total_cmp);
        let mut edges: Vec<(f32, f32)> = Vec::with_capacity(kept.len());
        for position in kept {
            let pixel = edges.last().map_or(0.0, |&(before, pixel)| {
                // The bias rounds halves up although the coordinates are inexact.
                pixel + ((position - before) * scale + 0.01).round().max(1.0)
            });
            edges.push((position, pixel));
        }
        let mut axis = Self { scale, edges };
        if let (Some(&(first, _)), Some(&(last, length))) = (axis.edges.first(), axis.edges.last())
        {
            axis.shift(((first + last) * scale / 2.0 - length / 2.0).round());
        }
        axis
    }

    fn shift(&mut self, pixels: f32) {
        for (_, pixel) in &mut self.edges {
            *pixel += pixels;
        }
    }

    /// The first edge's pixel.
    fn start(&self) -> f32 {
        self.edges.first().map_or(0.0, |&(_, pixel)| pixel)
    }

    fn at(&self, value: f32) -> f32 {
        let after = self.edges.partition_point(|&(edge, _)| edge <= value);
        let before = after.checked_sub(1).and_then(|index| self.edges.get(index));
        match (before, self.edges.get(after)) {
            (Some(&(low, from)), Some(&(high, to))) => {
                from + (value - low) / (high - low) * (to - from)
            }
            (Some(&(edge, pixel)), None) | (None, Some(&(edge, pixel))) => {
                pixel + (value - edge) * self.scale
            }
            (None, None) => value * self.scale,
        }
    }
}

/// The vertical and horizontal edges of `paths` as (x, length) and (y, length): straight lines
/// along an axis, and the ends of curves that run along one there, as round strokes do at their
/// extremes.
fn edges<'a>(paths: impl Iterator<Item = &'a Path>) -> (Edges, Edges) {
    let (mut vertical, mut horizontal) = (Vec::new(), Vec::new());
    let mut run = |from: Point, to: Point, at: Point| {
        let (dx, dy) = ((to.x - from.x).abs(), (to.y - from.y).abs());
        if dy >= SHORTEST_EDGE && dx <= dy * 0.02 {
            vertical.push((at.x, dy));
        } else if dx >= SHORTEST_EDGE && dy <= dx * 0.02 {
            horizontal.push((at.y, dx));
        }
    };
    for path in paths {
        let (mut start, mut last) = (Point::zero(), Point::zero());
        for segment in path.segments() {
            match segment {
                PathSegment::MoveTo(to) => {
                    start = to;
                    last = to;
                }
                PathSegment::LineTo(to) => {
                    run(last, to, to);
                    last = to;
                }
                PathSegment::QuadTo(control, to) => {
                    run(last, control, last);
                    run(control, to, to);
                    last = to;
                }
                PathSegment::CubicTo(first, second, to) => {
                    run(last, first, last);
                    run(second, to, to);
                    last = to;
                }
                PathSegment::Close => {
                    run(last, start, start);
                    last = start;
                }
            }
        }
    }
    (vertical, horizontal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(mask: &Image, x: u32, y: u32) -> u8 {
        mask.pixel(x, y).expect("in the mask")[3]
    }

    const BATTERIES: [Icon; 4] = [
        icons::BATTERY,
        icons::BATTERY_CHARGING,
        icons::BATTERY_SAVER,
        icons::BATTERY_PERFORMANCE,
    ];

    fn column(mask: &Image, x: u32) -> Vec<u8> {
        (0..mask.height()).map(|y| alpha(mask, x, y)).collect()
    }

    #[test]
    fn straight_edges_cover_whole_pixels_at_fractional_scales() {
        for scale in [1.0, 1.2, 1.25, 1.5, 1.75, 2.0] {
            let mask =
                battery(icons::BATTERY, 0, BATTERY.1, scale, false).expect("a bundled symbol");
            // Down an empty battery: the outline's top, nothing, and its bottom.
            let drawn = column(&mask, mask.width() / 2);
            assert!(
                drawn.iter().all(|&a| a == 0 || a == 255),
                "{scale}: {drawn:?}"
            );
            assert_eq!((drawn[0], drawn.last().copied()), (255, Some(255)));
        }
        // Across the microphone's capsule on the 18-pixel grid of scale 1.2: two equal strokes.
        let microphone = icon(icons::MICROPHONE, 18).expect("a bundled symbol");
        let row: Vec<u8> = (0..18).map(|x| alpha(&microphone, x, 6)).collect();
        let strokes: Vec<&[u8]> = row
            .split(|&alpha| alpha == 0)
            .filter(|run| !run.is_empty())
            .collect();
        assert_eq!(strokes, [[255], [255]], "{row:?}");
    }

    #[test]
    fn the_body_keeps_its_height_with_every_badge() {
        for scale in [1.0, 1.2, 1.25, 1.5, 1.75, 2.0] {
            let heights = BATTERIES
                .map(|icon| battery(icon, 50, BATTERY.1, scale, false).map(|mask| mask.height()));
            assert!(heights[0].is_some());
            assert!(heights.iter().all(|&height| height == heights[0]));
        }
    }

    #[test]
    fn the_level_grows_with_the_charge_and_mirrors_right_to_left() {
        let ink = |mask: &Image| -> u32 {
            (0..mask.height())
                .flat_map(|y| (0..mask.width()).map(move |x| (x, y)))
                .map(|(x, y)| u32::from(alpha(mask, x, y)))
                .sum()
        };
        for icon in BATTERIES {
            let level =
                |percent| battery(icon, percent, BATTERY.1, 1.2, false).expect("a bundled symbol");
            let steps = [0, 25, 50, 75, 100].map(|percent| ink(&level(percent)));
            assert!(
                steps.is_sorted_by(|a, b| a < b),
                "{}: {steps:?}",
                icon.name()
            );
            assert_eq!(ink(&level(100)), ink(&level(200)));
            let mirrored = battery(icon, 50, BATTERY.1, 1.2, true).expect("a bundled symbol");
            let mask = level(50);
            for x in 0..mask.width() {
                assert_eq!(
                    column(&mask, x),
                    column(&mirrored, mask.width() - 1 - x),
                    "{}",
                    icon.name()
                );
            }
        }
    }
}
