//! The look the shell's `shell.toml` asks for, so other windows match the taskbar and Start.
//!
//! Only `[appearance]` is read, without its `language`.
//! The file belongs to the shell, which validates the rest; anything missing or malformed here
//! falls back to the shell's defaults, and a broken file never stops a program.
use crate::acrylic;
use floaters_desktop::dirs;
use serde::Deserialize;
use std::{io::Read, path::Path};
use thornyui::{Accent, Theme, ThemeOptions, Transparency};

/// The shell's accent when `shell.toml` sets none.
pub const DEFAULT_ACCENT: u32 = 0xe1_a042;
/// Largest accepted `shell.toml`, in bytes.
pub const MAX_FILE_BYTES: usize = 256 * 1024;

/// The appearance preferences every Floaters window follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Appearance {
    /// Accent as `0xRRGGBB`.
    pub accent: u32,
    /// Opaque fills with clear outlines.
    pub high_contrast: bool,
    /// Taller controls for touch.
    pub large_targets: bool,
    /// Text size in percent, 100 to 200.
    pub text_percent: u16,
    /// How strongly panels tint the blurred desktop behind them.
    pub transparency: Transparency,
    /// Whether controls change at once instead of fading.
    pub reduced_motion: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            accent: DEFAULT_ACCENT,
            high_contrast: false,
            large_targets: false,
            text_percent: 100,
            transparency: Transparency::Translucent,
            reduced_motion: false,
        }
    }
}

#[derive(Deserialize, Default)]
struct Document {
    #[serde(default)]
    appearance: Section,
}

#[derive(Deserialize, Default)]
struct Section {
    accent: Option<String>,
    high_contrast: Option<bool>,
    large_targets: Option<bool>,
    text_percent: Option<u16>,
    transparency: Option<String>,
    reduced_motion: Option<bool>,
}

impl Appearance {
    /// Reads `$XDG_CONFIG_HOME/floaters/shell.toml`, else `~/.config/floaters/shell.toml`.
    /// Blocks on one bounded file read.
    pub fn load() -> Self {
        dirs::shell_settings().map_or_else(Self::default, |path| Self::read(&path))
    }

    fn read(path: &Path) -> Self {
        let mut text = String::new();
        let read = std::fs::File::open(path).and_then(|file| {
            file.take(MAX_FILE_BYTES as u64 + 1)
                .read_to_string(&mut text)
        });
        match read {
            Ok(_) if text.len() <= MAX_FILE_BYTES => Self::parse(&text),
            Ok(_) => {
                tracing::warn!(path = %path.display(), "shell.toml is too large; using the default look");
                Self::default()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "can't read shell.toml; using the default look");
                Self::default()
            }
        }
    }

    /// The preferences in `text`; malformed values fall back one by one.
    pub fn parse(text: &str) -> Self {
        let section = match toml_edit::de::from_str::<Document>(text) {
            Ok(document) => document.appearance,
            Err(error) => {
                tracing::warn!(%error, "can't parse shell.toml; using the default look");
                Section::default()
            }
        };
        let defaults = Self::default();
        Self {
            accent: section
                .accent
                .as_deref()
                .and_then(parse_color)
                .unwrap_or(defaults.accent),
            high_contrast: section.high_contrast.unwrap_or(defaults.high_contrast),
            large_targets: section.large_targets.unwrap_or(defaults.large_targets),
            text_percent: section
                .text_percent
                .filter(|percent| (100..=200).contains(percent))
                .unwrap_or(defaults.text_percent),
            transparency: match section.transparency.as_deref() {
                Some("strong") => Transparency::Strong,
                Some("opaque") => Transparency::Opaque,
                _ => defaults.transparency,
            },
            reduced_motion: section.reduced_motion.unwrap_or(defaults.reduced_motion),
        }
    }

    /// The window theme: dark, opaque, in these preferences.
    pub fn theme(&self) -> Theme {
        self.with_transparency(Transparency::Opaque)
    }

    /// The dark acrylic of the taskbar in these preferences. Surfaces without a blurred backdrop
    /// (`blurred` is false) are opaque, as the shell's panels are without one.
    pub fn glass(&self, blurred: bool) -> Theme {
        acrylic::material(
            &self
                .with_transparency(self.transparency)
                .with_blur_available(blurred),
        )
    }

    fn with_transparency(&self, transparency: Transparency) -> Theme {
        Theme::new(ThemeOptions {
            transparency,
            high_contrast: self.high_contrast,
            accent: Accent(self.accent),
            large_targets: self.large_targets,
            text_percent: self.text_percent,
            ..ThemeOptions::default()
        })
    }
}

/// Parses `#RRGGBB`.
pub fn parse_color(text: &str) -> Option<u32> {
    let hex = text.strip_prefix('#')?;
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_appearance_section() {
        let parsed = Appearance::parse(
            "schema_version = 1\n[taskbar]\npins = []\n[appearance]\naccent = \"#102030\"\nhigh_contrast = true\ntext_percent = 150\ntransparency = \"strong\"\nreduced_motion = true\nlanguage = \"cs\"\n",
        );
        assert_eq!(
            parsed,
            Appearance {
                accent: 0x10_2030,
                high_contrast: true,
                large_targets: false,
                text_percent: 150,
                transparency: Transparency::Strong,
                reduced_motion: true,
            }
        );
    }

    #[test]
    fn falls_back_field_by_field() {
        let parsed = Appearance::parse("[appearance]\naccent = \"red\"\ntext_percent = 900\n");
        assert_eq!(parsed, Appearance::default());
        assert_eq!(Appearance::parse("not toml ["), Appearance::default());
        assert_eq!(Appearance::parse(""), Appearance::default());
    }

    #[test]
    fn only_a_blurred_surface_is_translucent() {
        let look = Appearance::default();
        assert!(look.glass(true).panel_fill.alpha < 0.9);
        assert!((look.glass(false).panel_fill.alpha - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn a_missing_file_is_the_default() {
        assert_eq!(
            Appearance::read(Path::new("/nonexistent/floaters/shell.toml")),
            Appearance::default()
        );
    }
}
