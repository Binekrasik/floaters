//! The grained tint of the Alt+Tab switcher, over areas as large as a whole output.
//!
//! Drawing a picture as large as the output would delay the overview's first frame. One period of
//! the grain fills a square texture instead, and the texture repeats over the area.
use crate::{
    animation::MotionElement,
    config::schema::Scale,
    outputs::layout::ScenePlacement,
    overlays::switcher::thumbnail::{RoundedClip, RoundedPreview},
    scene::SceneElement,
    window::title_bar,
};
use floaters_core::{Rect, WindowId};
use floaters_ui::acrylic;
use floaters_vulkan::{VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportMem,
            element::{
                Kind,
                texture::{TextureBuffer, TextureRenderElement},
            },
        },
    },
    utils::{Physical, Rectangle, Transform},
};
use std::{collections::HashMap, rc::Rc};
use thornyui::{Bounds, geometry::coordinate};

/// The largest texture side in physical pixels.
const MAX_SIDE: u32 = 512;
/// Scales are multiples of 1/120, so this many logical pixels are whole physical ones at each.
const SIDE_STEP: u16 = 120;

/// What a tile belongs to. Its element keeps one ID while it stays in the same place of that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Area {
    Card(WindowId),
    Strip,
}

/// The material at one output's scale.
pub(super) struct Material {
    scale: Scale,
    /// Side of the texture in logical pixels.
    side: u16,
    texture: VulkanTexture,
    /// The texture again for every tile, by its column and row, since each is its own element.
    tiles: HashMap<(Area, u16, u16), TextureBuffer<VulkanTexture>>,
}

/// The longest texture side for `scale`, in logical pixels.
fn side(scale: Scale) -> u16 {
    let steps = MAX_SIDE / u32::from(scale.units());
    u16::try_from(steps.max(1)).unwrap_or(1) * SIDE_STEP
}

/// One period of the material in premultiplied BGRA. Its grain has one value per physical pixel,
/// so it is the same at every scale.
fn grain_tile() -> Vec<u8> {
    let side = coordinate(acrylic::GRAIN_SIZE);
    title_bar::paint(acrylic::GRAIN_SIZE, acrylic::GRAIN_SIZE, 1.0, |_, scene| {
        acrylic::overlay(scene, Bounds::new(0.0, 0.0, side, side), 0.0);
    })
}

/// The square `tile` of [`acrylic::GRAIN_SIZE`] repeated over a square of `side` pixels.
fn repeated(tile: &[u8], side: u32) -> Vec<u8> {
    const PIXEL: usize = 4;
    let side = side as usize;
    let (rows, _) = tile.as_chunks::<{ acrylic::GRAIN_SIZE as usize * PIXEL }>();
    let mut data = Vec::with_capacity(side * side * PIXEL);
    for row in rows.iter().cycle().take(side) {
        data.extend(row.iter().cycle().take(side * PIXEL));
    }
    data
}

impl Material {
    /// Makes the texture for `scale`, or returns `None` and logs when it can't be uploaded.
    fn new(renderer: &mut VulkanRenderer, scale: Scale) -> Option<Self> {
        let side = side(scale);
        let length = u32::from(side) * u32::from(scale.units()) / u32::from(SIDE_STEP);
        let data = repeated(&grain_tile(), length);
        let length = i32::try_from(length).ok()?;
        let texture = renderer
            .import_memory(&data, Fourcc::Argb8888, (length, length).into(), false)
            .inspect_err(|error| tracing::warn!(?error, "upload the overview's material"))
            .ok()?;
        Some(Self {
            scale,
            side,
            texture,
            tiles: HashMap::new(),
        })
    }

    /// `material` for `scale`, drawn again when it was for another.
    pub(super) fn at_scale<'a>(
        material: &'a mut Option<Self>,
        renderer: &mut VulkanRenderer,
        scale: Scale,
    ) -> Option<&'a mut Self> {
        if material.as_ref().is_none_or(|drawn| drawn.scale != scale) {
            *material = Self::new(renderer, scale);
        }
        material.as_mut()
    }

    /// Covers `region`, in logical pixels of the output that `placement` maps to its physical
    /// ones, at `opacity` and with corners of `radius`.
    #[expect(
        clippy::too_many_arguments,
        reason = "one area's place and look, and the list it is added to"
    )]
    pub(super) fn cover(
        &mut self,
        renderer: &VulkanRenderer,
        placement: ScenePlacement,
        area: Area,
        region: Rectangle<i32, Physical>,
        radius: f32,
        opacity: f32,
        elements: &mut Vec<SceneElement>,
    ) {
        let side = i32::from(self.side);
        let factor = self.scale.factor();
        let clip = RoundedClip {
            region: placement.rect(region),
            radius: placement.length(radius),
        };
        let starts = |length: i32| (0u16..).zip((0..length).step_by(usize::from(self.side)));
        for (row, y) in starts(region.size.h) {
            for (column, x) in starts(region.size.w) {
                let (w, h) = (side.min(region.size.w - x), side.min(region.size.h - y));
                let tile = self.tiles.entry((area, column, row)).or_insert_with(|| {
                    TextureBuffer::from_texture(
                        renderer,
                        self.texture.clone(),
                        1,
                        Transform::Normal,
                        None,
                    )
                });
                let (x, y) = (region.loc.x + x, region.loc.y + y);
                let element: SceneElement = TextureRenderElement::from_texture_buffer(
                    (f64::from(x), f64::from(y)),
                    tile,
                    Some(opacity),
                    Some(Rectangle::from_size(
                        (f64::from(w) * factor, f64::from(h) * factor).into(),
                    )),
                    Some((w, h).into()),
                    Kind::Unspecified,
                )
                .into();
                if radius <= 0.0 {
                    elements.push(element);
                    continue;
                }
                let (Ok(width), Ok(height)) = (u32::try_from(w), u32::try_from(h)) else {
                    continue;
                };
                if let Ok(place) = Rect::new(x, y, width, height)
                    && let Some(rounded) = RoundedPreview::new(
                        MotionElement::new(Rc::new(element), place, place.into(), (0, 0)),
                        region,
                    )
                {
                    elements.push(rounded.clipped_to(clip).into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grain_repeats_over_the_texture() {
        let tile = grain_tile();
        let period = acrylic::GRAIN_SIZE as usize;
        let side = period * 2 + 5;
        let data = repeated(&tile, u32::try_from(side).unwrap());
        assert_eq!(data.len(), side * side * 4);
        let pixel =
            |data: &[u8], side: usize, x: usize, y: usize| data[(y * side + x) * 4..][..4].to_vec();
        for (x, y) in [(0, 0), (3, 130), (257, 127), (260, 260)] {
            let expected = pixel(&tile, period, x % period, y % period);
            assert_eq!(pixel(&data, side, x, y), expected, "{x}, {y}");
        }
    }

    #[test]
    fn a_tile_is_whole_physical_pixels_at_every_scale() {
        for units in 120..=360 {
            let scale = Scale::from_units(units).unwrap();
            let physical = u32::from(side(scale)) * u32::from(units);
            assert_eq!(physical % 120, 0);
            assert!((1..=MAX_SIDE).contains(&(physical / 120)), "{units}");
        }
    }
}
