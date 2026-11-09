//! Reusable GPUI building blocks for the Floaters shell.
//!
//! The crate depends on GPUI and raster libraries only. It knows nothing about the compositor,
//! Wayland surfaces, window policy or shell state: those stay in `floaters-shell`, which composes
//! these parts into its views. Dependencies point one way, from shell to library.
//!
//! Units: all geometry in the public API is in logical pixels unless a parameter name says
//! `physical`. Colors are straight-alpha sRGB. Threading: every function here runs on the GPUI
//! main thread unless its docs say otherwise; the decoders in [`images`] block on file I/O and
//! belong on a background executor.
pub mod controls;
pub mod fonts;
pub mod geometry;
pub mod glyphs;
pub mod images;
pub mod shadow;
pub mod text;
pub mod theme;

pub use fonts::FONT_FAMILY;
pub use geometry::Rect;
pub use glyphs::Glyph;
pub use text::Direction;
pub use theme::{Accent, Theme, ThemeOptions, Transparency};
