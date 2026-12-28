//! Logical output sizes and the arrangement rules every enabled layout must meet.
use super::Planned;
use crate::config::schema::{Scale, Transform, error};
use floaters_core::Rect;
use floaters_ipc::{
    arrangement::{self, Area},
    config::Diagnostic,
};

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

    /// The physical pixels of a `radius`-cornered box at `area` on a picture whose top-left corner
    /// is at scene-local `picture`, when `ThornyUI` drew the picture at the output's scale.
    ///
    /// The picture starts on a whole pixel and its boxes are aligned from there, so rounding the
    /// box's scene-local edges could miss it by a pixel.
    pub(crate) fn rect_drawn_in<K>(
        &self,
        picture: smithay::utils::Point<i32, K>,
        area: smithay::utils::Rectangle<i32, K>,
        radius: f32,
    ) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "positions within an output are far below 2^24"
        )]
        let physical = {
            let scale = self.scale.factor() as f32;
            let bounds = thornyui::Bounds::new(
                area.loc.x as f32,
                area.loc.y as f32,
                area.size.w as f32,
                area.size.h as f32,
            );
            let drawn = thornyui::shape::aligned(bounds, radius, scale);
            [drawn.x, drawn.y, drawn.width, drawn.height]
                .map(|length| (length * scale).round() as i32)
        };
        let [x, y, width, height] = physical;
        smithay::utils::Rectangle::new(
            (
                self.convert(picture.x, Round::Nearest)
                    .saturating_add(self.offset.0)
                    .saturating_add(x),
                self.convert(picture.y, Round::Nearest)
                    .saturating_add(self.offset.1)
                    .saturating_add(y),
            )
                .into(),
            (width.max(0), height.max(0)).into(),
        )
    }

    /// The physical pixels of a line `width` logical pixels wide.
    pub(crate) fn line(&self, width: f32) -> i32 {
        line_width(width, self.scale.factor())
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

/// The physical pixels of a line `width` logical pixels wide at `factor`, as many as `ThornyUI`
/// draws it with.
#[expect(
    clippy::cast_possible_truncation,
    reason = "lines are a few pixels wide and scales at most 3"
)]
pub(crate) fn line_width(width: f32, factor: f64) -> i32 {
    let factor = factor as f32;
    (thornyui::geometry::whole_pixels(width, factor) * factor).round() as i32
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

pub(super) fn area(rect: Rect) -> Area {
    Area::new(rect.x(), rect.y(), rect.width(), rect.height())
}

/// Checks the arrangement of enabled outputs.
///
/// # Errors
/// `invalid_layout` when nothing is enabled, outputs overlap, an output can't be reached
/// through shared edges of at least [`MIN_SHARED_EDGE`](arrangement::MIN_SHARED_EDGE)
/// pixels, or an edge leaves the coordinate range; `resource_limit` past [`MAX_ENABLED`] outputs.
pub(crate) fn validate(outputs: &[Planned]) -> Result<(), Diagnostic> {
    if outputs.is_empty() {
        return Ok(());
    }
    let areas: Vec<Area> = outputs
        .iter()
        .filter_map(Planned::logical)
        .map(area)
        .collect();
    if areas.is_empty() {
        return Err(error(
            "invalid_layout",
            "outputs.rules.enabled",
            "At least one display must stay enabled",
        ));
    }
    if areas.len() > MAX_ENABLED {
        return Err(error(
            "resource_limit",
            "outputs.rules",
            "At most 16 displays can be enabled",
        ));
    }
    for area in &areas {
        if [area.left, area.top, area.right, area.bottom]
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
    if arrangement::any_overlap(&areas) {
        return Err(error(
            "invalid_layout",
            "outputs.rules.position",
            "Displays can't overlap",
        ));
    }
    if arrangement::is_connected(&areas) {
        Ok(())
    } else {
        Err(error(
            "invalid_layout",
            "outputs.rules.position",
            "Every display must touch another along at least 64 pixels of edge",
        ))
    }
}
