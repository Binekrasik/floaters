//! Logical output sizes and the arrangement rules every enabled layout must meet.
use super::Planned;
use crate::config::schema::{Scale, Transform, error};
use floaters_core::Rect;
use floaters_ipc::config::Diagnostic;

/// Shared edge, in logical pixels, that two neighbouring outputs need so the pointer can cross.
pub(crate) const MIN_SHARED_EDGE: i64 = 64;
/// Most outputs enabled at once.
pub(crate) const MAX_ENABLED: usize = 16;
/// Largest logical coordinate of any output edge.
const COORDINATE_LIMIT: i64 = 32_767;

/// Pixels the overscan inset removes from each edge of a `size`-pixel side.
pub(crate) fn inset(size: u32, overscan: u8) -> u32 {
    floaters_ipc::outputs::overscan_inset(size, overscan)
}

/// The size of a mode after overscan and rotation, in physical pixels. `None` when nothing
/// would remain to draw.
pub(crate) fn drawn_size(
    mode: (u32, u32),
    overscan: u8,
    transform: Transform,
) -> Option<(u32, u32)> {
    let width = mode
        .0
        .checked_sub(inset(mode.0, overscan).checked_mul(2)?)?;
    let height = mode
        .1
        .checked_sub(inset(mode.1, overscan).checked_mul(2)?)?;
    Some(match transform {
        Transform::Normal | Transform::Rotate180 => (width, height),
        Transform::Rotate90 | Transform::Rotate270 => (height, width),
    })
}

/// The logical size of a mode after overscan, rotation and scale.
///
/// Overscan shrinks the drawn area by `overscan` percent of the mode on every edge; the desktop
/// is drawn inside it at `scale`. A fractional result rounds to the nearest pixel, though
/// [`super::resolve`] accepts only scales that leave whole pixels. `None` when nothing would
/// remain to draw.
pub(crate) fn logical_size(
    mode: (u32, u32),
    overscan: u8,
    transform: Transform,
    scale: Scale,
) -> Option<(u32, u32)> {
    let (width, height) = drawn_size(mode, overscan, transform)?;
    let units = u64::from(scale.units());
    let scaled = |side: u32| {
        u32::try_from((u64::from(side) * 120 + units / 2) / units)
            .ok()
            .filter(|side| *side > 0)
    };
    Some((scaled(width)?, scaled(height)?))
}

/// Where an output's desktop area sits in its mode.
///
/// The backend's transform maps the output's rotated space onto the mode. Overscan insets the
/// desktop inside that space, and the inset itself shows the clear colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mapping {
    /// The logical desktop rectangle the output shows.
    pub(crate) area: Rect,
    /// Desktop point drawn at the top-left corner of the rotated mode at scale 1.
    pub(crate) render_origin: (i32, i32),
    /// Physical pixels per logical pixel.
    pub(crate) scale: Scale,
    /// Physical position of the desktop area's top-left corner in the rotated mode.
    pub(crate) inset: (i32, i32),
}

/// The mapping of an output at `origin` showing `mode` with `overscan`, `transform` and
/// `scale`. `None` when nothing would remain to draw.
pub(crate) fn mapping(
    origin: (i32, i32),
    mode: (u32, u32),
    overscan: u8,
    transform: Transform,
    scale: Scale,
) -> Option<Mapping> {
    let (width, height) = logical_size(mode, overscan, transform, scale)?;
    let (inset_x, inset_y) = (inset(mode.0, overscan), inset(mode.1, overscan));
    let (inset_x, inset_y) = match transform {
        Transform::Normal | Transform::Rotate180 => (inset_x, inset_y),
        Transform::Rotate90 | Transform::Rotate270 => (inset_y, inset_x),
    };
    let inset = (i32::try_from(inset_x).ok()?, i32::try_from(inset_y).ok()?);
    Some(Mapping {
        area: Rect::new(origin.0, origin.1, width, height).ok()?,
        render_origin: (
            origin.0.checked_sub(inset.0)?,
            origin.1.checked_sub(inset.1)?,
        ),
        scale,
        inset,
    })
}

impl Mapping {
    /// The desktop area as a Smithay rectangle.
    pub(crate) fn logical(&self) -> smithay::utils::Rectangle<i32, smithay::utils::Logical> {
        smithay::utils::Rectangle::new(
            (self.area.x(), self.area.y()).into(),
            (
                i32::try_from(self.area.width()).unwrap_or(i32::MAX),
                i32::try_from(self.area.height()).unwrap_or(i32::MAX),
            )
                .into(),
        )
    }

    /// How the scene of this output maps onto its rotated physical pixels.
    pub(crate) fn placement(&self) -> ScenePlacement {
        if self.scale == Scale::ONE {
            ScenePlacement::unscaled(self.render_origin)
        } else {
            ScenePlacement {
                origin: (self.area.x(), self.area.y()),
                scale: self.scale,
                offset: self.inset,
            }
        }
    }
}

/// How scene-local coordinates map to an output's rotated physical pixels.
///
/// The scene builds elements in logical pixels relative to `origin`; a scaled output's frame
/// then multiplies them by `scale` and moves them by `offset`. An edge at logical `x` always
/// lands on the physical column `round(x * scale) + offset.0`, so neighbouring elements meet
/// without gaps or overlaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScenePlacement {
    /// Desktop point that scene-local coordinates count from.
    pub(crate) origin: (i32, i32),
    /// Physical pixels per logical pixel.
    pub(crate) scale: Scale,
    /// Physical position of `origin`.
    pub(crate) offset: (i32, i32),
}

impl ScenePlacement {
    /// Scene-local coordinates are physical pixels.
    pub(crate) fn unscaled(origin: (i32, i32)) -> Self {
        Self {
            origin,
            scale: Scale::ONE,
            offset: (0, 0),
        }
    }

    /// Whether scene-local coordinates are already physical pixels.
    pub(crate) fn is_identity(&self) -> bool {
        self.scale == Scale::ONE && self.offset == (0, 0)
    }

    /// `value` logical pixels in physical pixels, rounded by `round` from an exact fraction
    /// with denominator 240.
    fn convert(&self, value: i32, round: Round) -> i32 {
        let numerator = i64::from(value) * i64::from(self.scale.units()) * 2;
        let physical = match round {
            Round::Nearest => (numerator + 120).div_euclid(240),
            Round::Down => numerator.div_euclid(240),
            Round::Up => (numerator + 239).div_euclid(240),
        };
        i32::try_from(physical).unwrap_or(if physical < 0 { i32::MIN } else { i32::MAX })
    }

    /// A scene-local rectangle in physical pixels, its edges rounded to the nearest pixel.
    pub(crate) fn rect<K>(
        &self,
        rect: smithay::utils::Rectangle<i32, K>,
    ) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
        self.rect_rounded(rect, Round::Nearest, Round::Nearest)
    }

    /// The physical pixels a scene-local rectangle touches, for damage.
    pub(crate) fn rect_out<K>(
        &self,
        rect: smithay::utils::Rectangle<i32, K>,
    ) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
        self.rect_rounded(rect, Round::Down, Round::Up)
    }

    /// The physical pixels a scene-local rectangle covers completely, for opaque regions.
    pub(crate) fn rect_in<K>(
        &self,
        rect: smithay::utils::Rectangle<i32, K>,
    ) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
        self.rect_rounded(rect, Round::Up, Round::Down)
    }

    fn rect_rounded<K>(
        &self,
        rect: smithay::utils::Rectangle<i32, K>,
        start: Round,
        end: Round,
    ) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
        let left = self.convert(rect.loc.x, start);
        let top = self.convert(rect.loc.y, start);
        let right = self.convert(rect.loc.x.saturating_add(rect.size.w), end);
        let bottom = self.convert(rect.loc.y.saturating_add(rect.size.h), end);
        smithay::utils::Rectangle::new(
            (
                left.saturating_add(self.offset.0),
                top.saturating_add(self.offset.1),
            )
                .into(),
            (
                right.saturating_sub(left).max(0),
                bottom.saturating_sub(top).max(0),
            )
                .into(),
        )
    }

    /// A length such as a corner radius, in physical pixels.
    pub(crate) fn length(&self, length: f32) -> f32 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "scales are at most 3, so the product stays in f32 range"
        )]
        let factor = self.scale.factor() as f32;
        length * factor
    }
}

#[derive(Clone, Copy)]
enum Round {
    Nearest,
    Down,
    Up,
}

/// Smithay's output scale for a configured scale: whole numbers stay integers, so
/// `wl_output.scale` reports them exactly.
pub(crate) fn smithay_scale(scale: Scale) -> smithay::output::Scale {
    let units = scale.units();
    if units.is_multiple_of(120) {
        smithay::output::Scale::Integer(i32::from(units / 120))
    } else {
        smithay::output::Scale::Fractional(scale.factor())
    }
}

/// Smithay's transform for a configured rotation.
pub(crate) const fn smithay_transform(transform: Transform) -> smithay::utils::Transform {
    match transform {
        Transform::Normal => smithay::utils::Transform::Normal,
        Transform::Rotate90 => smithay::utils::Transform::_90,
        Transform::Rotate180 => smithay::utils::Transform::_180,
        Transform::Rotate270 => smithay::utils::Transform::_270,
    }
}

fn edges(rect: Rect) -> (i64, i64, i64, i64) {
    let x = i64::from(rect.x());
    let y = i64::from(rect.y());
    (
        x,
        y,
        x + i64::from(rect.width()),
        y + i64::from(rect.height()),
    )
}

/// Length of the edge two rectangles share, or zero when they don't touch.
pub(crate) fn shared_edge(a: Rect, b: Rect) -> i64 {
    let (al, at, ar, ab) = edges(a);
    let (bl, bt, br, bb) = edges(b);
    let overlap = |a0: i64, a1: i64, b0: i64, b1: i64| (a1.min(b1) - a0.max(b0)).max(0);
    if ar == bl || br == al {
        overlap(at, ab, bt, bb)
    } else if ab == bt || bb == at {
        overlap(al, ar, bl, br)
    } else {
        0
    }
}

fn overlaps(a: Rect, b: Rect) -> bool {
    let (al, at, ar, ab) = edges(a);
    let (bl, bt, br, bb) = edges(b);
    al < br && bl < ar && at < bb && bt < ab
}

/// Checks the arrangement of enabled outputs.
///
/// # Errors
/// `invalid_layout` when nothing is enabled, outputs overlap, an output can't be reached
/// through shared edges of at least [`MIN_SHARED_EDGE`] pixels, or an edge leaves the
/// coordinate range; `resource_limit` past [`MAX_ENABLED`] outputs.
pub(crate) fn validate(outputs: &[Planned]) -> Result<(), Diagnostic> {
    if outputs.is_empty() {
        return Ok(());
    }
    let rects: Vec<Rect> = outputs.iter().filter_map(Planned::logical).collect();
    if rects.is_empty() {
        return Err(error(
            "invalid_layout",
            "outputs.rules.enabled",
            "At least one display must stay enabled",
        ));
    }
    if rects.len() > MAX_ENABLED {
        return Err(error(
            "resource_limit",
            "outputs.rules",
            "At most 16 displays can be enabled",
        ));
    }
    for rect in &rects {
        let (left, top, right, bottom) = edges(*rect);
        if [left, top, right, bottom]
            .into_iter()
            .any(|edge| !(-COORDINATE_LIMIT - 1..=COORDINATE_LIMIT).contains(&edge))
        {
            return Err(error(
                "invalid_layout",
                "outputs.rules.position",
                "Displays must lie within -32768 through 32767",
            ));
        }
    }
    for (index, a) in rects.iter().enumerate() {
        for b in rects.iter().skip(index + 1) {
            if overlaps(*a, *b) {
                return Err(error(
                    "invalid_layout",
                    "outputs.rules.position",
                    "Displays can't overlap",
                ));
            }
        }
    }
    let mut reached = vec![false; rects.len()];
    let mut stack = vec![0usize];
    if let Some(first) = reached.first_mut() {
        *first = true;
    }
    while let Some(current) = stack.pop() {
        let Some(rect) = rects.get(current).copied() else {
            continue;
        };
        for (other, flag) in reached.iter_mut().enumerate() {
            if !*flag
                && rects
                    .get(other)
                    .is_some_and(|candidate| shared_edge(rect, *candidate) >= MIN_SHARED_EDGE)
            {
                *flag = true;
                stack.push(other);
            }
        }
    }
    if reached.iter().all(|flag| *flag) {
        Ok(())
    } else {
        Err(error(
            "invalid_layout",
            "outputs.rules.position",
            "Every display must touch another along at least 64 pixels of edge",
        ))
    }
}
