//! The bundled shell font.
use gpui::App;
use std::borrow::Cow;

/// Family name of the bundled typeface.
pub const FONT_FAMILY: &str = "Instrument Sans";
/// System fonts tried for glyphs the bundled typeface lacks.
pub const FONT_FALLBACKS: [&str; 4] = [
    "Noto Sans",
    "Noto Sans Arabic",
    "Noto Sans Hebrew",
    "DejaVu Sans",
];

static INSTRUMENT_SANS: &[u8] = include_bytes!("../assets/fonts/InstrumentSans.ttf");

/// Registers the bundled typeface with GPUI's text system.
///
/// # Errors
/// Forwards the text system's error when GPUI rejects the font data.
pub fn register(cx: &App) -> gpui::Result<()> {
    cx.text_system()
        .add_fonts(vec![Cow::Borrowed(INSTRUMENT_SANS)])
}
