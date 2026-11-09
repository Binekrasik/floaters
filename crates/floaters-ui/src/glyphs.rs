//! Monochrome shell glyphs, rasterized per size and color and cached for the App.
//!
//! Application icons keep their own colors and come from [`images`](crate::images); these glyphs
//! are drawn in one foreground color, and share one bounded cache.
use crate::images::bgra_image;
use gpui::{App, Global, RenderImage, Rgba};
use std::{collections::VecDeque, sync::Arc};

const MAX_ENTRIES: usize = 256;

/// A bundled monochrome control glyph.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Glyph {
    /// The Start button mark.
    Start,
    /// Magnifying glass for the search control.
    Search,
    /// Ellipsis for the overflow button.
    More,
    /// Window close.
    Close,
    /// Window minimize.
    Minimize,
    /// Window maximize.
    Maximize,
    /// Window restore.
    Restore,
    /// Add a pin.
    Pin,
    /// Remove a pin.
    Unpin,
    /// Submenu indicator in left-to-right languages.
    ChevronRight,
    /// Submenu indicator in right-to-left languages.
    ChevronLeft,
    /// Add an item.
    Plus,
    /// Rearrange an item.
    Move,
    /// Rename a label.
    Rename,
    /// Remove an item.
    Trash,
}

impl Glyph {
    fn svg(self) -> &'static [u8] {
        match self {
            Self::Start => include_bytes!("../assets/glyphs/start.svg"),
            Self::Search => include_bytes!("../assets/glyphs/search.svg"),
            Self::More => include_bytes!("../assets/glyphs/more.svg"),
            Self::Close => include_bytes!("../assets/glyphs/close.svg"),
            Self::Minimize => include_bytes!("../assets/glyphs/minimize.svg"),
            Self::Maximize => include_bytes!("../assets/glyphs/maximize.svg"),
            Self::Restore => include_bytes!("../assets/glyphs/restore.svg"),
            Self::Pin => include_bytes!("../assets/glyphs/pin.svg"),
            Self::Unpin => include_bytes!("../assets/glyphs/unpin.svg"),
            Self::ChevronRight => include_bytes!("../assets/glyphs/chevron-right.svg"),
            Self::ChevronLeft => include_bytes!("../assets/glyphs/chevron-left.svg"),
            Self::Plus => include_bytes!("../assets/glyphs/plus.svg"),
            Self::Move => include_bytes!("../assets/glyphs/move.svg"),
            Self::Rename => include_bytes!("../assets/glyphs/rename.svg"),
            Self::Trash => include_bytes!("../assets/glyphs/trash.svg"),
        }
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct Key {
    glyph: Glyph,
    physical_size: u32,
    color: [u8; 4],
}

/// App-global glyph cache; the oldest entries are dropped at capacity.
#[derive(Default)]
struct GlyphCache {
    entries: VecDeque<(Key, Arc<RenderImage>)>,
}

impl Global for GlyphCache {}

/// The image of `glyph` at `physical_size` pixels in `color`, rasterizing on first use.
///
/// # Panics
/// Panics if a bundled glyph is malformed, which a unit test rules out.
pub fn glyph_image(
    glyph: Glyph,
    physical_size: u32,
    color: Rgba,
    cx: &mut App,
) -> Arc<RenderImage> {
    let key = Key {
        glyph,
        physical_size: physical_size.clamp(1, 512),
        color: color_bytes(color),
    };
    let mut evicted = None;
    let image = {
        let cache = cx.default_global::<GlyphCache>();
        if let Some((_, image)) = cache.entries.iter().find(|(entry, _)| *entry == key) {
            return Arc::clone(image);
        }
        let image = Arc::new(rasterize(key));
        if cache.entries.len() >= MAX_ENTRIES {
            evicted = cache.entries.pop_front();
        }
        cache.entries.push_back((key, Arc::clone(&image)));
        image
    };
    if let Some((_, old)) = evicted {
        cx.drop_image(old, None);
    }
    image
}

/// Converts a straight-alpha color to 8-bit channels.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "channels are clamped to 0..=1 before scaling"
)]
fn color_bytes(color: Rgba) -> [u8; 4] {
    let byte = |channel: f32| (channel.clamp(0.0, 1.0) * 255.0).round() as u8;
    [
        byte(color.red),
        byte(color.green),
        byte(color.blue),
        byte(color.alpha),
    ]
}

fn rasterize(key: Key) -> RenderImage {
    let image =
        crate::images::svg_image(key.glyph.svg(), key.physical_size).expect("bundled glyph parses");
    let mut pixels = image
        .as_bytes(0)
        .expect("single-frame glyph image")
        .to_vec();
    let [red, green, blue, alpha] = key.color;
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let coverage = u32::from(pixel[3]);
        *pixel = [
            blue,
            green,
            red,
            u8::try_from(coverage * u32::from(alpha) / 255).unwrap_or(255),
        ];
    }
    bgra_image(pixels, key.physical_size, key.physical_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_glyph_rasterizes_with_visible_coverage() {
        for glyph in [
            Glyph::Start,
            Glyph::Search,
            Glyph::More,
            Glyph::Close,
            Glyph::Minimize,
            Glyph::Maximize,
            Glyph::Restore,
            Glyph::Pin,
            Glyph::Unpin,
            Glyph::ChevronRight,
            Glyph::ChevronLeft,
            Glyph::Plus,
            Glyph::Move,
            Glyph::Rename,
            Glyph::Trash,
        ] {
            let image = rasterize(Key {
                glyph,
                physical_size: 24,
                color: [255, 0, 0, 255],
            });
            let bytes = image.as_bytes(0).expect("frame");
            assert!(
                bytes.as_chunks::<4>().0.iter().any(|p| p[3] > 0),
                "{glyph:?}"
            );
            assert!(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[0] == 0 && p[1] == 0),
                "{glyph:?} keeps the requested color"
            );
        }
    }
}
