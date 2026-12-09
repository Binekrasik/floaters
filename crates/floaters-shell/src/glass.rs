//! The shell's frosted glass: a light tint over the compositor's blurred backdrop, edged by a
//! hairline outline and a rim that catches light from above.
//!
//! [`material`] lightens `ThornyUI`'s panel fills while panels are translucent, so more of the
//! blurred backdrop shows through, and [`panel`] paints a floating panel in that material. The
//! controls on the glass keep `ThornyUI`'s flat look.
use thornyui::{
    Bounds, LinearGradient, Quad, Rgba, Scene, Theme,
    controls::{drop_shadow, panel_surface},
    geometry::coordinate,
    rgba,
    theme::{ColorScheme, Transparency},
};

/// Corner radius of menus and tooltips, the menu's row radius plus [`MENU_INSET`] so the rows'
/// corners run parallel to the panel's.
pub(crate) const MENU_RADIUS: u32 = 10;
/// Horizontal inset of a menu's rows from its edge.
pub(crate) const MENU_INSET: u32 = 5;
/// Corner radius of tooltips.
pub(crate) const TOOLTIP_RADIUS: u32 = 6;

/// Tint alphas of translucent panels in the dark scheme: taskbar, panels and menus.
const DARK_ALPHAS: (f32, f32, f32) = (0.66, 0.72, 0.8);
/// The light scheme needs a little more tint to keep dark text readable over bright backdrops.
const LIGHT_ALPHAS: (f32, f32, f32) = (0.7, 0.76, 0.84);

/// `theme` with the shell's glass fills while its panels are translucent.
///
/// Strong and opaque materials, high contrast and surfaces without blur keep `ThornyUI`'s fills.
pub(crate) fn material(theme: &Theme) -> Theme {
    let mut theme = theme.clone();
    if theme.transparency == Transparency::Translucent && !theme.high_contrast {
        let (strip, panel, menu) = match theme.scheme {
            ColorScheme::Dark => DARK_ALPHAS,
            ColorScheme::Light => LIGHT_ALPHAS,
        };
        theme.strip_fill.alpha = strip;
        theme.panel_fill.alpha = panel;
        theme.menu_fill.alpha = menu;
    }
    theme
}

/// The light edge just inside a panel's outline, at its top and fading toward its bottom.
fn rim(theme: &Theme) -> (Rgba, Rgba) {
    match theme.scheme {
        ColorScheme::Dark => (rgba(0xffff_ff3d), rgba(0xffff_ff0d)),
        ColorScheme::Light => (rgba(0xffff_ffcc), rgba(0xffff_ff40)),
    }
}

/// A floating glass panel at `bounds` filled with `fill`, its corners rounded to `radius`.
///
/// From the outside in: `ThornyUI`'s hairline outline, a one-pixel rim lit from above, and the
/// tint. The rim's light also shows faintly through the tint as a sheen. High contrast draws
/// `ThornyUI`'s plain panel instead.
pub(crate) fn panel(
    scene: &mut Scene,
    bounds: impl Into<Bounds>,
    theme: &Theme,
    fill: Rgba,
    radius: u32,
) {
    let bounds = bounds.into();
    if theme.high_contrast {
        panel_surface(scene, bounds, theme, fill, radius);
        return;
    }
    let radius = coordinate(radius);
    let (top, bottom) = rim(theme);
    let rim_bounds = bounds.inset(1.0, 1.0);
    scene.quad(Quad {
        gradient: Some(LinearGradient {
            end: bottom,
            angle: 90.0,
        }),
        ..Quad::filled(rim_bounds, top).rounded((radius - 1.0).max(0.0))
    });
    scene.quad(Quad::filled(rim_bounds.inset(1.0, 1.0), fill).rounded((radius - 2.0).max(0.0)));
    scene.quad(
        Quad::filled(bounds, rgba(0))
            .border(1.0, theme.outline)
            .rounded(radius),
    );
}

/// The soft shadow under a floating panel, filling the surface's shadow margin.
pub(crate) fn shadow(scene: &mut Scene, bounds: impl Into<Bounds>, radius: u32) {
    drop_shadow(
        scene,
        bounds,
        coordinate(radius),
        coordinate(crate::layout::SHADOW_MARGIN),
    );
}

/// The top edge of a panel docked to the bottom of the screen: a lit line over the outline.
pub(crate) fn docked_edge(scene: &mut Scene, bounds: impl Into<Bounds>, theme: &Theme) {
    let bounds = bounds.into();
    if theme.high_contrast {
        scene.fill(
            Bounds::new(bounds.x, bounds.y, bounds.width, 1.0),
            theme.outline,
        );
        return;
    }
    let (top, _) = rim(theme);
    scene.fill(
        Bounds::new(bounds.x, bounds.y, bounds.width, 1.0),
        theme.outline,
    );
    scene.fill(
        Bounds::new(bounds.x, bounds.y + 1.0, bounds.width, 1.0),
        top,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use thornyui::theme::ThemeOptions;

    #[test]
    fn only_translucent_panels_lighten() {
        let translucent = Theme::new(ThemeOptions::default());
        let glass = material(&translucent);
        assert!(glass.panel_fill.alpha < translucent.panel_fill.alpha);
        assert!(glass.strip_fill.alpha < glass.panel_fill.alpha);
        assert!(glass.panel_fill.alpha < glass.menu_fill.alpha);

        for options in [
            ThemeOptions {
                transparency: Transparency::Strong,
                ..ThemeOptions::default()
            },
            ThemeOptions {
                high_contrast: true,
                ..ThemeOptions::default()
            },
        ] {
            let theme = Theme::new(options);
            assert_eq!(material(&theme), theme);
        }
        let without_blur = translucent.with_blur_available(false);
        assert_eq!(material(&without_blur), without_blur);
    }
}
