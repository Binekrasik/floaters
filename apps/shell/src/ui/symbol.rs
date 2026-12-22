//! Material Symbols rasterized onto the physical pixel grid, for the taskbar's status area.
//!
//! The symbols are filled SVGs whose units are logical pixels. Drawn as they are at a fractional
//! scale such as 1.2, every edge falls between pixels, so they look blurred next to text. [`Fit`]
//! moves the straight edges and round extremes of a symbol to whole pixels instead, as a font's
//! hinting does, and the mask is drawn one mask pixel per screen pixel. Strokes are the exception:
//! they are about 1.5 pixels wide at that scale, where one pixel is too thin and two too heavy, so
//! only the edge facing outwards is on a whole pixel and the inner one shades part of the next.
use crate::ui::icons;
use std::{cell::RefCell, collections::HashMap, sync::Arc};
use thornyui::{Icon, Image, geometry::coordinate};
use tiny_skia::{FillRule, Mask, Path, PathBuilder, PathSegment, Point, Transform};

/// The battery symbols' natural size in logical pixels.
pub(crate) const BATTERY: (f32, f32) = (17.6, 9.0);

/// The shortest straight run, in logical pixels, that counts as an edge to put on the grid.
const SHORTEST_EDGE: f32 = 0.35;

/// The widest ink, in logical pixels, that counts as a stroke and keeps its exact width.
const WIDEST_STROKE: f32 = 1.6;

/// How much of a pixel a stroke may shade when no clear pixel is left beside it.
const CROWDED_SPILL: f32 = 0.25;

/// The corner radius of a partly filled battery's level, in logical pixels.
const LEVEL_RADIUS: f32 = 0.75;

/// Masks each cache holds before it starts over.
const CACHED: usize = 256;

/// A battery symbol's name, percentage, logical height, scale and direction.
type BatteryKey = (&'static str, u8, u32, u32, bool);

/// Masks by what they show; `None` for symbols that can't be drawn.
type Cache<K> = RefCell<HashMap<K, Option<Arc<Image>>>>;

/// A straight edge of a symbol across one axis, in logical pixels.
#[derive(Clone, Copy)]
struct Edge {
    position: f32,
    length: f32,
    /// Whether the ink is on the side of higher coordinates.
    opens: bool,
}

type Edges = Vec<Edge>;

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
        let body = shapes.iter().filter(|shape| shape.part != Part::Badge);
        let body = Fit::centred(body.map(|shape| &shape.path), scale);
        let mut mask = Mask::new(side, side)?;
        for shape in &shapes {
            // Badges don't affect the body or each other, so what two icons share looks the same in
            // both. They follow the body's rows to stay level with it.
            let badge = (shape.part == Part::Badge).then(|| Fit {
                x: Fit::centred(std::iter::once(&shape.path), scale).x,
                y: body.y.clone(),
            });
            let fit = badge.as_ref().unwrap_or(&body);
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
    /// `badge` or `badge-outer`: a sign beside the body that names its state, such as a battery's
    /// bolt or a speaker's waves.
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
                        "badge" | "badge-outer" => Part::Badge,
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

/// One axis of a [`Fit`]: edges in logical pixels with the pixel each goes to, both ascending.
/// Coordinates between two edges keep their relative place, and those outside move with the
/// outermost edge.
#[derive(Clone)]
struct Axis {
    scale: f32,
    edges: Vec<(f32, f32)>,
}

impl Axis {
    /// Fits `found` edges. Distances between neighbours round to whole pixels one by one, so equal
    /// strokes and gaps stay equal. Strokes then get their exact width at the cost of the gap on
    /// their inner side, which is sized with that in mind.
    fn new(mut found: Edges, scale: f32) -> Self {
        found.sort_by(|a, b| b.length.total_cmp(&a.length));
        let mut kept: Edges = Vec::new();
        for edge in found {
            // Edges closer than this belong to one line of pixels; the longest stands for them.
            if kept
                .iter()
                .all(|other| (other.position - edge.position).abs() * scale >= 0.75)
            {
                kept.push(edge);
            }
        }
        kept.sort_by(|a, b| a.position.total_cmp(&b.position));
        let (Some(first), Some(last)) = (kept.first(), kept.last()) else {
            return Self {
                scale,
                edges: Vec::new(),
            };
        };
        let middle = f32::midpoint(first.position, last.position);
        // The bias rounds halves up although the coordinates are inexact.
        let whole = |length: f32| (length + 0.01).round().max(1.0);
        // How far each stroke spills over its whole pixels into the gaps before and after it.
        let spills: Vec<(f32, f32)> = kept
            .windows(2)
            .map(|pair| stroke_spill(pair[0], pair[1], middle, scale, whole))
            .collect();
        let spill = |index: Option<usize>| index.and_then(|index| spills.get(index));
        // Each distance with the spills into it.
        let mut spans: Vec<(f32, f32, f32)> = kept
            .windows(2)
            .enumerate()
            .map(|(index, pair)| {
                let before = spill(index.checked_sub(1)).map_or(0.0, |&(_, after)| after);
                let after = spill(index.checked_add(1)).map_or(0.0, |&(before, _)| before);
                let length = (pair[1].position - pair[0].position) * scale;
                (whole(length + before + after), before, after)
            })
            .collect();
        absorb_rounding(&mut spans, whole((last.position - first.position) * scale));
        let mut edges = vec![(first.position, 0.0)];
        let mut pixel = 0.0;
        for (&(length, before, after), edge) in spans.iter().zip(kept.iter().skip(1)) {
            // Without a clear pixel in between, two strokes would run together.
            let crowded = length < 1.0 + before.max(0.0).ceil() + after.max(0.0).ceil();
            let most = if crowded { CROWDED_SPILL } else { 1.0 };
            if let Some((_, start)) = edges.last_mut() {
                *start += before.min(most);
            }
            pixel += length;
            edges.push((edge.position, pixel - after.min(most)));
        }
        let mut axis = Self { scale, edges };
        axis.shift((middle * scale - pixel / 2.0).round());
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

/// How many pixels the ink between two neighbouring edges is wider than its whole pixels, before
/// and after it. Zero for anything but strokes. A stroke spills away from the symbol's outside;
/// one on the `middle` spills evenly, and only when it is too wide.
fn stroke_spill(
    low: Edge,
    high: Edge,
    middle: f32,
    scale: f32,
    whole: impl Fn(f32) -> f32,
) -> (f32, f32) {
    let width = high.position - low.position;
    if !low.opens || high.opens || width > WIDEST_STROKE {
        return (0.0, 0.0);
    }
    let spill = (width * scale).max(1.0) - whole(width * scale);
    let offset = (f32::midpoint(low.position, high.position) - middle) * scale;
    if offset < -0.5 {
        (0.0, spill)
    } else if offset > 0.5 {
        (spill, 0.0)
    } else {
        (spill.max(0.0) / 2.0, spill.max(0.0) / 2.0)
    }
}

/// Makes the lengths of `spans` add up to `total` by changing the longest one, unless another is
/// about as long: changing one of two equal halves would make a symbol lopsided.
fn absorb_rounding(spans: &mut [(f32, f32, f32)], total: f32) {
    let sum: f32 = spans.iter().map(|span| span.0).sum();
    let longest = spans.iter().map(|span| span.0).fold(0.0, f32::max);
    let mut long = spans.iter_mut().filter(|span| span.0 > longest - 1.5);
    if let (Some(span), None) = (long.next(), long.next()) {
        span.0 = (span.0 + total - sum).max(1.0);
    }
}

/// Twice the area `path` encloses, positive when its outlines run clockwise on screen. Holes run
/// the other way and are smaller, so the sign is the outer outlines' direction.
fn area(path: &Path) -> f32 {
    let (mut start, mut last, mut area) = (Point::zero(), Point::zero(), 0.0);
    for segment in path.segments() {
        let to = match segment {
            PathSegment::MoveTo(to) => {
                start = to;
                last = to;
                continue;
            }
            PathSegment::LineTo(to)
            | PathSegment::QuadTo(_, to)
            | PathSegment::CubicTo(_, _, to) => to,
            PathSegment::Close => start,
        };
        area += last.x * to.y - to.x * last.y;
        last = to;
    }
    area
}

/// The vertical and horizontal edges of `paths`: straight lines along an axis, and the ends of
/// curves that run along one there, as round strokes do at their extremes.
fn edges<'a>(paths: impl Iterator<Item = &'a Path>) -> (Edges, Edges) {
    let (mut vertical, mut horizontal) = (Vec::new(), Vec::new());
    for path in paths {
        // Along a clockwise outline the ink is on the right hand side.
        let clockwise = area(path) > 0.0;
        let mut run = |from: Point, to: Point, at: Point| {
            let (dx, dy) = ((to.x - from.x).abs(), (to.y - from.y).abs());
            if dy >= SHORTEST_EDGE && dx <= dy * 0.02 {
                vertical.push(Edge {
                    position: at.x,
                    length: dy,
                    opens: (to.y < from.y) == clockwise,
                });
            } else if dx >= SHORTEST_EDGE && dy <= dx * 0.02 {
                horizontal.push(Edge {
                    position: at.y,
                    length: dx,
                    opens: (to.x > from.x) == clockwise,
                });
            }
        };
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
            assert_eq!((drawn[0], drawn.last().copied()), (255, Some(255)));
            // Either stroke shades at most the pixel inside it, and as much at both ends.
            let shaded = drawn.iter().filter(|&&a| a != 0 && a != 255).count();
            assert!(shaded == 0 || shaded == 2, "{scale}: {drawn:?}");
            assert!(
                drawn
                    .iter()
                    .zip(drawn.iter().rev())
                    .all(|(a, b)| a.abs_diff(*b) <= 2),
                "{scale}: {drawn:?}"
            );
        }
        // Across the microphone's capsule on the 18-pixel grid of scale 1.2: two mirrored
        // strokes, heavier than one pixel and lighter than two, around a clear pixel.
        let microphone = icon(icons::MICROPHONE, 18).expect("a bundled symbol");
        let row: Vec<u8> = (0..18).map(|x| alpha(&microphone, x, 6)).collect();
        let strokes: Vec<&[u8]> = row
            .split(|&alpha| alpha == 0)
            .filter(|run| !run.is_empty())
            .collect();
        let [[255, left], [right, 255]] = strokes[..] else {
            panic!("{row:?}");
        };
        assert!(
            left.abs_diff(*right) <= 2 && (50..=200).contains(left),
            "{row:?}"
        );
    }

    #[test]
    fn strokes_grow_with_the_scale_and_never_jump_from_one_pixel_to_two() {
        let weight = |scale: f32| {
            let mask =
                battery(icons::BATTERY, 0, BATTERY.1, scale, false).expect("a bundled symbol");
            let drawn = column(&mask, mask.width() / 2);
            let ink: u32 = drawn.iter().map(|&alpha| u32::from(alpha)).sum();
            f64::from(ink) / 255.0 / 2.0
        };
        assert!((1.1..1.4).contains(&weight(1.0)), "{}", weight(1.0));
        assert!((1.4..1.7).contains(&weight(1.2)), "{}", weight(1.2));
        assert!((2.4..2.8).contains(&weight(2.0)), "{}", weight(2.0));
    }

    #[test]
    fn every_volume_has_the_same_cone_and_inner_wave() {
        for side in [15, 16, 18, 19, 20, 23, 24, 26, 28, 30, 32] {
            let mask = |of| icon(of, side).expect("a bundled symbol");
            let low = mask(icons::VOLUME_LOW);
            let medium = mask(icons::VOLUME_MEDIUM);
            let high = mask(icons::VOLUME_HIGH);
            let off = mask(icons::VOLUME_OFF);
            let inked = |mask: &Image, x| column(mask, x).iter().any(|&alpha| alpha > 0);
            let end = (0..side).rfind(|&x| inked(&low, x)).expect("a cone");
            for x in 0..=end {
                for other in [&medium, &high, &off] {
                    assert_eq!(column(&low, x), column(other, x), "{side}: {x}");
                }
            }
            let end = (0..side).rfind(|&x| inked(&medium, x)).expect("a wave");
            // The outer wave curls over the inner one, so compare the rows around the middle.
            let rows = |mask: &Image, x| {
                let column = column(mask, x);
                let middle = column.len() / 2;
                column[middle - 2..middle + 2].to_vec()
            };
            for x in 0..=end {
                assert_eq!(rows(&medium, x), rows(&high, x), "{side}: {x}");
            }
        }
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
