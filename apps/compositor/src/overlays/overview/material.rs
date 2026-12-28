//! The grained tint of the Alt+Tab switcher, over areas as large as a whole output.
//!
//! Drawing a picture as large as the output would delay the overview's first frame. One period of
//! the grain fills a square texture instead, and the texture repeats over the area.
use crate::{
    animation::MotionElement,
    overlays::switcher::thumbnail::{RoundedClip, RoundedPreview},
    scene::{SceneElement, scaled::in_pixels},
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

/// Periods of the grain along each side of the texture.
const PERIODS: u32 = 4;

/// What a tile belongs to. Its element keeps one ID while it stays in the same place of that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Area {
    Card(WindowId),
    Strip,
}

/// The material, which is the same at every scale.
pub(super) struct Material {
    texture: VulkanTexture,
    /// The texture again for every tile, by its column and row, since each is its own element.
    tiles: HashMap<(Area, u16, u16), TextureBuffer<VulkanTexture>>,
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
    /// Makes the texture, or returns `None` and logs when it can't be uploaded.
    fn new(renderer: &mut VulkanRenderer) -> Option<Self> {
        let side = acrylic::GRAIN_SIZE * PERIODS;
        let data = repeated(&grain_tile(), side);
        let side = i32::try_from(side).ok()?;
        let texture = renderer
            .import_memory(&data, Fourcc::Argb8888, (side, side).into(), false)
            .inspect_err(|error| tracing::warn!(?error, "upload the overview's material"))
            .ok()?;
        Some(Self {
            texture,
            tiles: HashMap::new(),
        })
    }

    /// `material`, made when there is none yet.
    pub(super) fn ready<'a>(
        material: &'a mut Option<Self>,
        renderer: &mut VulkanRenderer,
    ) -> Option<&'a mut Self> {
        if material.is_none() {
            *material = Self::new(renderer);
        }
        material.as_mut()
    }

    /// Covers `region` at `opacity` and with corners of `radius`, in the output's physical
    /// pixels.
    pub(super) fn cover(
        &mut self,
        renderer: &VulkanRenderer,
        area: Area,
        region: Rectangle<i32, Physical>,
        radius: f32,
        opacity: f32,
        elements: &mut Vec<SceneElement>,
    ) {
        let step = acrylic::GRAIN_SIZE * PERIODS;
        let starts = |length: i32| {
            let length = u32::try_from(length).unwrap_or(0);
            (0u16..).zip((0..length).step_by(step as usize))
        };
        let (width, height) = (region.size.w, region.size.h);
        for (row, y) in starts(height) {
            for (column, x) in starts(width) {
                let tile = self.tiles.entry((area, column, row)).or_insert_with(|| {
                    TextureBuffer::from_texture(
                        renderer,
                        self.texture.clone(),
                        1,
                        Transform::Normal,
                        None,
                    )
                });
                let left = |length: i32, start: u32| {
                    u32::try_from(length)
                        .unwrap_or(0)
                        .saturating_sub(start)
                        .min(step)
                };
                let (w, h) = (left(width, x), left(height, y));
                let (Ok(x), Ok(y), Ok(shown_w), Ok(shown_h)) = (
                    i32::try_from(x),
                    i32::try_from(y),
                    i32::try_from(w),
                    i32::try_from(h),
                ) else {
                    continue;
                };
                let (x, y) = (region.loc.x + x, region.loc.y + y);
                let element: SceneElement = TextureRenderElement::from_texture_buffer(
                    (f64::from(x), f64::from(y)),
                    tile,
                    Some(opacity),
                    Some(Rectangle::from_size((f64::from(w), f64::from(h)).into())),
                    Some((shown_w, shown_h).into()),
                    Kind::Unspecified,
                )
                .into();
                if radius <= 0.0 {
                    elements.push(in_pixels(element));
                    continue;
                }
                if let Ok(place) = Rect::new(x, y, w, h)
                    && let Some(rounded) = RoundedPreview::new(
                        MotionElement::new(Rc::new(element), place, place.into(), (0, 0)),
                        region,
                    )
                {
                    let rounded = rounded.clipped_to(RoundedClip { region, radius });
                    elements.push(in_pixels(rounded.into()));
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
}
