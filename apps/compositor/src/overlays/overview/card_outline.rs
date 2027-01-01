//! The outlines of the overview's cards, and the highlight of the one pointed at.
//!
//! A card can be as large as the output, and painting its outline at that size for every frame of a
//! zoom would take longer than a frame lasts. Only the corners are painted instead, once for all cards
//! that look the same, and the straight parts between them are stretched as they are drawn.
use super::visuals::OUTLINE;
use crate::{
    scene::{FrameElement, SceneElement, corner_reach, scaled::in_pixels},
    window::title_bar,
};
use floaters_core::WindowId;
use floaters_ui::acrylic::DARK_EDGE;
use floaters_vulkan::{VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{ImportMem as _, element::Id},
    },
    utils::{Physical, Rectangle},
};
use std::collections::HashMap;
use thornyui::{Bounds, Quad, Rgba, geometry::coordinate, rgba};

/// Corner radius of a card, in logical pixels.
pub(super) const CARD_RADIUS: f32 = 10.0;

/// What an outline shows; a change paints it again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Look {
    /// The color of the outline of the selected card.
    pub(super) selected: Option<Rgba>,
    pub(super) pointed: bool,
    /// Physical pixels to each logical one of the card, with its magnification.
    pub(super) scale: f64,
}

/// The outline around a single pixel.
struct Tile {
    look: Look,
    texture: VulkanTexture,
    corner: i32,
}

#[derive(Default)]
pub(super) struct CardOutlines {
    tiles: Vec<Tile>,
    /// The cards of the last frame that this one hasn't drawn yet. An outline keeps its ID for as long
    /// as it looks the same.
    previous: HashMap<WindowId, (Id, Look)>,
    drawn: HashMap<WindowId, (Id, Look)>,
}

/// Paints the first `shown` pixels of each of the first `shown` rows of a card of `side` pixels square,
/// in premultiplied BGRA.
fn paint(look: Look, side: u32, shown: u32) -> Vec<u8> {
    title_bar::paint_pixels((shown, shown), look.scale, |painter, scene| {
        let fill = if look.pointed {
            painter.theme().hover
        } else {
            Rgba::TRANSPARENT
        };
        let (width, color) = look
            .selected
            .map_or((1.0, rgba(DARK_EDGE)), |color| (OUTLINE, color));
        let side = coordinate(side) / scene.scale();
        scene.quad(
            Quad::filled(Bounds::new(0.0, 0.0, side, side), fill)
                .rounded(CARD_RADIUS)
                .border(width, color),
        );
    })
}

/// The pixels of a card whose corners are `corner` pixels large, with a single one between them. Only
/// one corner is painted, and the others are its mirror images.
fn tile(look: Look, corner: u32) -> Vec<u8> {
    const PIXEL: usize = 4;
    let shown = corner + 1;
    let quarter = paint(look, 2 * corner + 1, shown);
    let rows: Vec<Vec<[u8; PIXEL]>> = quarter
        .as_chunks::<PIXEL>()
        .0
        .chunks_exact(shown as usize)
        .map(|row| {
            row.iter()
                .chain(row.iter().rev().skip(1))
                .copied()
                .collect()
        })
        .collect();
    let mirrored = rows.iter().chain(rows.iter().rev().skip(1));
    mirrored.flatten().flatten().copied().collect()
}

/// How many pixels a corner of a card with this look reaches along its edges.
fn corner(look: Look) -> i32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the scale of a magnified card is far inside f32"
    )]
    let scale = look.scale as f32;
    corner_reach(CARD_RADIUS * scale).max(1)
}

impl Tile {
    /// Paints the tile, or returns `None` and logs when it can't be uploaded.
    fn new(renderer: &mut VulkanRenderer, look: Look) -> Option<Self> {
        let corner = corner(look);
        let side = 2 * corner + 1;
        let pixels = tile(look, u32::try_from(corner).ok()?);
        let texture = renderer
            .import_memory(&pixels, Fourcc::Argb8888, (side, side).into(), false)
            .inspect_err(|error| tracing::warn!(?error, "upload the outline of a card"))
            .ok()?;
        Some(Self {
            look,
            texture,
            corner,
        })
    }
}

impl CardOutlines {
    /// The outline of the card of `window`, which takes the physical pixels `rect`.
    pub(super) fn element(
        &mut self,
        renderer: &mut VulkanRenderer,
        window: WindowId,
        look: Look,
        rect: Rectangle<i32, Physical>,
        opacity: f32,
    ) -> Option<SceneElement> {
        let known = self.tiles.iter().position(|tile| tile.look == look);
        let index = if let Some(index) = known {
            index
        } else {
            self.tiles.push(Tile::new(renderer, look)?);
            self.tiles.len() - 1
        };
        let tile = self.tiles.get(index)?;
        let id = self
            .previous
            .remove(&window)
            .filter(|(_, before)| *before == look)
            .map_or_else(Id::new, |(id, _)| id);
        self.drawn.insert(window, (id.clone(), look));
        let element = FrameElement {
            id,
            rect,
            texture: tile.texture.clone(),
            corner: tile.corner,
            filled: look.pointed,
            opacity: opacity.clamp(0.0, 1.0),
        };
        Some(in_pixels(element.into()))
    }

    /// Ends a frame, and drops what it didn't draw.
    pub(super) fn end_frame(&mut self) {
        self.previous = std::mem::take(&mut self.drawn);
        self.tiles
            .retain(|tile| self.previous.values().any(|(_, look)| *look == tile.look));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `width` × `height` pixels from (`x`, `y`) of a square picture with rows of `row` pixels.
    fn part(
        pixels: &[u8],
        row: usize,
        (x, y): (usize, usize),
        (width, height): (usize, usize),
    ) -> Vec<u8> {
        pixels
            .chunks_exact(row * 4)
            .skip(y)
            .take(height)
            .flat_map(|row| &row[x * 4..(x + width) * 4])
            .copied()
            .collect()
    }

    #[test]
    fn a_tile_holds_every_pixel_of_a_large_card() {
        let selected = Some(rgba(0xff8a_6cff));
        for scale in [0.07, 0.5, 1.0, 1.37, 2.0, 4.1] {
            for (selected, pointed) in [(None, false), (selected, false), (selected, true)] {
                let look = Look {
                    selected,
                    pointed,
                    scale,
                };
                let reach = usize::try_from(corner(look)).unwrap();
                let (side, large) = (2 * reach + 1, 2 * reach + 90);
                let tile = tile(look, u32::try_from(reach).unwrap());
                let card = paint(
                    look,
                    u32::try_from(large).unwrap(),
                    u32::try_from(large).unwrap(),
                );
                let far = large - reach;
                // What is painted there, and where the tile has it. The parts between the corners
                // are the same all along.
                for (on_card, on_tile, size) in [
                    ((0, 0), (0, 0), (reach, reach)),
                    ((far, far), (reach + 1, reach + 1), (reach, reach)),
                    ((reach, 0), (reach, 0), (1, reach)),
                    ((far - 1, 0), (reach, 0), (1, reach)),
                    ((0, large / 2), (0, reach), (reach, 1)),
                    ((far, large / 2), (reach + 1, reach), (reach, 1)),
                    ((reach, far), (reach, reach + 1), (1, reach)),
                    ((large / 2, large / 2), (reach, reach), (1, 1)),
                ] {
                    assert_eq!(
                        part(&card, large, on_card, size),
                        part(&tile, side, on_tile, size),
                        "{look:?} at {on_card:?}"
                    );
                }
            }
        }
    }
}
