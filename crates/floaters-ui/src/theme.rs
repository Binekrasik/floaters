//! Visual tokens: palette, materials, spacing and type scale.
//!
//! [`Theme::new`] turns the user's appearance preferences into concrete values. It performs no
//! I/O, and comparing two themes compares what they draw.
use crate::text::Direction;
use gpui::{Rgba, rgba};

/// How strongly panels tint the blurred backdrop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transparency {
    /// The lightest tint that keeps labels readable.
    #[default]
    Translucent,
    /// A heavier tint for busy backgrounds.
    Strong,
    /// Fully opaque panels with no backdrop filtering.
    Opaque,
}

/// A user accent color as `0xRRGGBB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accent(pub u32);

impl Default for Accent {
    fn default() -> Self {
        Self(0xe1_a042)
    }
}

/// Appearance preferences that select a [`Theme`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThemeOptions {
    /// Panel tint strength. High contrast forces opaque panels.
    pub transparency: Transparency,
    /// Opaque fills with clear outlines and maximum foreground contrast.
    pub high_contrast: bool,
    /// Accent for active indicators and selected emphasis.
    pub accent: Accent,
    /// Taller rows and controls for touch.
    pub large_targets: bool,
    /// Text size in percent, 100 to 200; other values are clamped.
    pub text_percent: u16,
    /// Inline direction of the shell's language.
    pub direction: Direction,
}

/// Concrete design tokens. Colors are straight-alpha sRGB.
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    /// The panels' tint strength after high contrast applies.
    pub transparency: Transparency,
    /// Whether high contrast is on.
    pub high_contrast: bool,
    /// Accent for the focused group underline and selected emphasis.
    pub accent: Rgba,
    /// Taskbar background.
    pub strip_fill: Rgba,
    /// Start and preview panel background.
    pub panel_fill: Rgba,
    /// Context menu background, heavier than panels for dense labels.
    pub menu_fill: Rgba,
    /// The fine outline around detached panels.
    pub outline: Rgba,
    /// Primary text and icons.
    pub text_primary: Rgba,
    /// Secondary labels.
    pub text_secondary: Rgba,
    /// Flat overlay for hover.
    pub hover: Rgba,
    /// Flat overlay for selection, distinct from hover.
    pub selected: Rgba,
    /// Keyboard focus outline.
    pub focus: Rgba,
    /// Destructive hover fill, reserved for close actions.
    pub destructive: Rgba,
    /// Neutral running-window underline.
    pub running_mark: Rgba,
    /// Static tile fill.
    pub tile_fill: Rgba,
    /// Inline direction of the shell's language.
    pub direction: Direction,
    text_percent: u16,
    large_targets: bool,
}

const fn with_alpha(rgb: u32, alpha: u8) -> u32 {
    (rgb << 8) | alpha as u32
}

/// Alpha of a material tint, reaching the 4.5:1 text contrast over a white backdrop.
const TRANSLUCENT_PANEL_ALPHA: u8 = 0xb6;
const STRONG_PANEL_ALPHA: u8 = 0xe0;
const MENU_ALPHA: u8 = 0xcc;
const NEUTRAL_TINT: u32 = 0x1c_1c1c;

impl Theme {
    /// Builds the tokens for `options`.
    pub fn new(options: ThemeOptions) -> Self {
        let transparency = if options.high_contrast {
            Transparency::Opaque
        } else {
            options.transparency
        };
        let (panel_alpha, menu_alpha) = match transparency {
            Transparency::Translucent => (TRANSLUCENT_PANEL_ALPHA, MENU_ALPHA),
            Transparency::Strong => (STRONG_PANEL_ALPHA, STRONG_PANEL_ALPHA),
            Transparency::Opaque => (0xff, 0xff),
        };
        let panel_fill = rgba(with_alpha(NEUTRAL_TINT, panel_alpha));
        let menu_fill = rgba(with_alpha(NEUTRAL_TINT, menu_alpha));
        let (text_primary, text_secondary, outline) = if options.high_contrast {
            (rgba(0xffff_ffff), rgba(0xffff_ffff), rgba(0xffff_ffff))
        } else {
            (rgba(0xf8f8_f8ff), rgba(0xe6e6_e6ff), rgba(0xffff_ff2e))
        };
        let accent_rgb = options.accent.0 & 0x00ff_ffff;
        Self {
            transparency,
            high_contrast: options.high_contrast,
            accent: rgba(with_alpha(accent_rgb, 0xff)),
            strip_fill: panel_fill,
            panel_fill,
            menu_fill,
            outline,
            text_primary,
            text_secondary,
            hover: rgba(0xffff_ff1f),
            selected: rgba(0xffff_ff33),
            focus: rgba(0xffff_ffff),
            destructive: rgba(0xc42b_1cff),
            running_mark: rgba(0xffff_ff7a),
            tile_fill: rgba(0xffff_ff1a),
            direction: options.direction,
            text_percent: options.text_percent.clamp(100, 200),
            large_targets: options.large_targets,
        }
    }

    /// Scales a type-scale size by the text size preference.
    pub fn text(&self, size: f32) -> f32 {
        size * f32::from(self.text_percent) / 100.0
    }

    /// Keeps the selected material when blur is available, otherwise uses opaque panel fills.
    #[must_use]
    pub fn with_blur_available(&self, available: bool) -> Self {
        let mut theme = self.clone();
        if !available {
            theme.transparency = Transparency::Opaque;
            theme.strip_fill.alpha = 1.0;
            theme.panel_fill.alpha = 1.0;
            theme.menu_fill.alpha = 1.0;
        }
        theme
    }

    /// Whole logical pixels a line of `size` text occupies at the current text scale.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "scaled type sizes are small and positive"
    )]
    pub fn line_height(&self, size: f32) -> u32 {
        (self.text(size) * LINE_HEIGHT).ceil() as u32
    }

    /// `base`, or a line of `size` text plus `padding` when that needs more room.
    fn fitted(&self, base: u32, size: f32, padding: u32) -> u32 {
        base.max(self.line_height(size) + padding)
    }

    /// Height of a common control or menu row, growing with the text size.
    pub fn control_height(&self) -> u32 {
        let base = if self.large_targets { 44 } else { 32 };
        self.fitted(base, TEXT_CONTROL, 8)
    }

    /// Height of a Start application row, growing with the text size.
    pub fn app_row_height(&self) -> u32 {
        let base = if self.large_targets { 48 } else { 40 };
        self.fitted(base, TEXT_CONTROL, 16)
    }

    /// Height of a section or list heading row.
    pub fn heading_height(&self) -> u32 {
        self.control_height().max(self.line_height(TEXT_GROUP) + 8)
    }

    /// Height of the Start search field.
    pub fn search_height(&self) -> u32 {
        self.fitted(40, TEXT_CONTROL, 16)
    }

    /// Height of the narrow Start layout's tabs.
    pub fn tab_height(&self) -> u32 {
        self.fitted(36, TEXT_CONTROL, 12)
    }

    /// Height of a tile group's title row.
    pub fn group_title_height(&self) -> u32 {
        self.fitted(28, TEXT_GROUP, 4)
    }

    /// Height of a window picker card's title row.
    pub fn picker_title_height(&self) -> u32 {
        self.fitted(28, TEXT_CAPTION, 4)
    }

    /// Height of a taskbar tooltip.
    pub fn tooltip_height(&self) -> u32 {
        self.fitted(26, TEXT_CAPTION, 8)
    }

    /// Height of an inline status or tile notice.
    pub fn notice_height(&self) -> u32 {
        self.fitted(20, TEXT_CAPTION, 4)
    }

    /// `base` widened in proportion to the text size, for menus whose labels grow with it.
    pub fn scaled_width(&self, base: u32) -> u32 {
        base.saturating_mul(u32::from(self.text_percent)) / 100
    }

    /// Whether the time and the date fit one above the other in a bar `bar_height` tall.
    ///
    /// At large text sizes the date moves to the clock's tooltip and accessible name.
    pub fn clock_fits_two_lines(&self, bar_height: u32) -> bool {
        self.line_height(TEXT_CONTROL) + self.line_height(TEXT_CAPTION) <= bar_height
    }

    /// Whether the shell's language runs right to left.
    pub const fn is_rtl(&self) -> bool {
        self.direction.is_rtl()
    }
}

/// Spacing base unit.
pub const SPACE_UNIT: u32 = 4;
/// Standard gap between related controls.
pub const GAP: u32 = 8;
/// Panel padding when compact.
pub const PADDING_COMPACT: u32 = 12;
/// Panel padding.
pub const PADDING: u32 = 16;
/// Caption text size.
pub const TEXT_CAPTION: f32 = 13.0;
/// Control label text size.
pub const TEXT_CONTROL: f32 = 14.0;
/// Group heading text size.
pub const TEXT_GROUP: f32 = 16.0;
/// Major heading text size.
pub const TEXT_MAJOR: f32 = 20.0;
/// Outer corner radius of Start and preview panels.
pub const PANEL_RADIUS: u32 = 10;
/// Line height of shell labels as a multiple of their text size.
pub const LINE_HEIGHT: f32 = 1.3;
/// Keyboard focus outline width.
pub const FOCUS_WIDTH: u32 = 2;

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance([red, green, blue]: [f32; 3]) -> f32 {
        let linear = |c: f32| {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue)
    }

    fn opaque(color: Rgba) -> [f32; 3] {
        [color.red, color.green, color.blue]
    }

    fn over_white(tint: Rgba) -> [f32; 3] {
        let blend = |c: f32| c * tint.alpha + (1.0 - tint.alpha);
        [blend(tint.red), blend(tint.green), blend(tint.blue)]
    }

    fn contrast(a: [f32; 3], b: [f32; 3]) -> f32 {
        let (light, dark) = (
            luminance(a).max(luminance(b)),
            luminance(a).min(luminance(b)),
        );
        (light + 0.05) / (dark + 0.05)
    }

    #[test]
    fn every_material_meets_text_contrast_over_a_white_backdrop() {
        for transparency in [
            Transparency::Translucent,
            Transparency::Strong,
            Transparency::Opaque,
        ] {
            let theme = Theme::new(ThemeOptions {
                transparency,
                ..ThemeOptions::default()
            });
            for fill in [theme.strip_fill, theme.panel_fill, theme.menu_fill] {
                let composite = over_white(fill);
                assert!(
                    contrast(opaque(theme.text_primary), composite) >= 4.5,
                    "{transparency:?}"
                );
                assert!(
                    contrast(opaque(theme.text_secondary), composite) >= 4.5,
                    "{transparency:?}"
                );
            }
        }
    }

    #[test]
    fn unavailable_blur_changes_only_the_panel_material() {
        let theme = Theme::new(ThemeOptions::default());
        let fallback = theme.with_blur_available(false);
        assert_eq!(fallback.transparency, Transparency::Opaque);
        for fill in [fallback.strip_fill, fallback.panel_fill, fallback.menu_fill] {
            assert!((fill.alpha - 1.0).abs() < f32::EPSILON);
        }
        assert_eq!(theme.with_blur_available(true), theme);
        assert_eq!(fallback.text_primary, theme.text_primary);
        assert_eq!(fallback.control_height(), theme.control_height());
    }

    #[test]
    fn high_contrast_forces_opaque_panels() {
        let theme = Theme::new(ThemeOptions {
            transparency: Transparency::Translucent,
            high_contrast: true,
            ..ThemeOptions::default()
        });
        assert_eq!(theme.transparency, Transparency::Opaque);
        assert!((theme.panel_fill.alpha - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn text_scale_is_clamped_and_applied() {
        let theme = Theme::new(ThemeOptions {
            text_percent: 150,
            ..ThemeOptions::default()
        });
        assert!((theme.text(TEXT_CONTROL) - 21.0).abs() < f32::EPSILON);
        let small = Theme::new(ThemeOptions {
            text_percent: 10,
            ..ThemeOptions::default()
        });
        assert!((small.text(TEXT_CONTROL) - TEXT_CONTROL).abs() < f32::EPSILON);
    }

    #[test]
    fn controls_grow_so_scaled_text_fits_and_stay_put_at_the_default_size() {
        let default = Theme::new(ThemeOptions::default());
        assert_eq!(default.control_height(), 32);
        assert_eq!(default.app_row_height(), 40);
        assert_eq!(default.search_height(), 40);
        let large = Theme::new(ThemeOptions {
            text_percent: 200,
            ..ThemeOptions::default()
        });
        let line = large.line_height(TEXT_CONTROL);
        assert!(
            line >= 37,
            "28 px text needs a taller line than 32 px rows offer"
        );
        assert!(large.control_height() >= line);
        assert!(large.app_row_height() >= line);
        assert!(large.search_height() >= line);
        assert!(large.tab_height() >= line);
        assert!(large.picker_title_height() >= large.line_height(TEXT_CAPTION));
        assert!(large.group_title_height() >= large.line_height(TEXT_GROUP));
        assert!(large.tooltip_height() >= large.line_height(TEXT_CAPTION));
        assert_eq!(large.scaled_width(248), 496);
    }

    #[test]
    fn the_clock_keeps_two_lines_until_they_would_clip() {
        let fits = |percent| {
            Theme::new(ThemeOptions {
                text_percent: percent,
                ..ThemeOptions::default()
            })
            .clock_fits_two_lines(44)
        };
        assert!(fits(100));
        assert!(fits(110));
        assert!(!fits(200));
    }

    #[test]
    fn large_targets_change_row_heights() {
        let compact = Theme::new(ThemeOptions::default());
        assert_eq!(compact.control_height(), 32);
        let large = Theme::new(ThemeOptions {
            large_targets: true,
            ..ThemeOptions::default()
        });
        assert_eq!(large.control_height(), 44);
    }
}
