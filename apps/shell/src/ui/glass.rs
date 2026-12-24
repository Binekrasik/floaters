//! The shell's acrylic: a dense tint over the compositor's blurred backdrop with a fine grain,
//! edged by one solid pixel, the same edge the Alt+Tab switcher has.
//!
//! [`material`] sets the tint of translucent panels, [`panel`] paints a floating panel, menu or
//! tooltip in that material and [`docked`] the taskbar. The controls on the acrylic keep
//! `ThornyUI`'s flat look.
use floaters_ui::acrylic::{DARK_EDGE, grain};
use thornyui::{
    Bounds, Quad, Rgba, Scene, Shadow, Theme,
    controls::{drop_shadow, panel_surface},
    geometry::coordinate,
    rgba,
    theme::{ColorScheme, Transparency},
};

/// Corner radius of tooltips.
pub(crate) const TOOLTIP_RADIUS: u32 = 6;

/// Tint alphas of translucent panels in the dark scheme: taskbar, panels and menus. Menus are
/// nearly solid, so a colorful window under one barely tints it.
const DARK_ALPHAS: (f32, f32, f32) = (0.8, 0.84, 0.94);
/// The light scheme needs a little more tint to keep dark text readable over bright backdrops.
const LIGHT_ALPHAS: (f32, f32, f32) = (0.82, 0.86, 0.95);
/// How far a popup's shadow spreads.
const POPUP_SHADOW_BLUR: f32 = 20.0;

/// `theme` with the shell's acrylic tint while its panels are translucent.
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

/// The light scheme's edge: as visible on a light tint as [`DARK_EDGE`] is on a dark one.
const LIGHT_EDGE: u32 = 0x0000_0033;

/// The one-pixel edge around panels, popups and along the top of the taskbar.
fn edge(theme: &Theme) -> Rgba {
    match theme.scheme {
        ColorScheme::Dark => rgba(DARK_EDGE),
        ColorScheme::Light => rgba(LIGHT_EDGE),
    }
}

/// A floating glass panel, menu or tooltip at `bounds` filled with `fill`, its corners rounded
/// to `radius`: the tint with its grain inside a solid one-pixel edge. High contrast draws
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
    let inner = bounds.inset(1.0, 1.0);
    let inner_radius = (radius - 1.0).max(0.0);
    scene.quad(Quad::filled(inner, fill).rounded(inner_radius));
    if grained(theme) {
        grain(scene, inner, inner_radius);
    }
    scene.quad(
        Quad::filled(bounds, rgba(0))
            .border(1.0, edge(theme))
            .rounded(radius),
    );
}

/// The soft shadow around a popup at `bounds`. It needs
/// [`SHADOW_MARGIN`](crate::ui::layout::SHADOW_MARGIN) around the popup.
///
/// The shadow is hollow so it doesn't darken a translucent popup. Its box must be the popup's
/// own: moving it leaves an unshaded strip along the edge it moves away from.
pub(crate) fn popup_shadow(scene: &mut Scene, bounds: impl Into<Bounds>, radius: u32) {
    scene.shadow(Shadow {
        bounds: bounds.into(),
        corner_radius: coordinate(radius),
        blur: POPUP_SHADOW_BLUR,
        color: rgba(0x0000_0059),
        hollow: true,
    });
}

/// The soft shadow under a floating panel, filling the surface's shadow margin.
pub(crate) fn shadow(scene: &mut Scene, bounds: impl Into<Bounds>, radius: u32) {
    drop_shadow(
        scene,
        bounds,
        coordinate(radius),
        coordinate(crate::ui::layout::SHADOW_MARGIN),
    );
}

/// Whether `theme`'s panels are acrylic and take the grain. Opaque panels and high contrast stay
/// flat.
fn grained(theme: &Theme) -> bool {
    theme.transparency != Transparency::Opaque && !theme.high_contrast
}

/// A panel docked to the bottom of the screen: the strip tint with its grain under a solid
/// one-pixel edge along the top row. High contrast draws its outline there.
pub(crate) fn docked(scene: &mut Scene, bounds: impl Into<Bounds>, theme: &Theme) {
    let bounds = bounds.into();
    scene.fill(bounds, theme.strip_fill);
    if grained(theme) {
        grain(scene, bounds, 0.0);
    }
    let top = Bounds::new(bounds.x, bounds.y, bounds.width, 1.0);
    let color = if theme.high_contrast {
        theme.outline
    } else {
        edge(theme)
    };
    scene.fill(top, color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use thornyui::theme::ThemeOptions;

    #[test]
    fn only_translucent_panels_take_the_acrylic_tint() {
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

    #[test]
    fn popup_shadows_meet_every_edge_of_the_popup() {
        let mut scene = Scene::new(1.0);
        popup_shadow(&mut scene, Bounds::new(30.0, 30.0, 60.0, 60.0), 8);
        let image = thornyui::software::render(&scene, 120, 120, rgba(0)).expect("rendered");
        let alpha = |x, y| image.pixel(x, y).expect("in image")[3];
        for distance in 1..20 {
            let top = alpha(60, 30 - distance);
            for (side, value) in [
                ("bottom", alpha(60, 89 + distance)),
                ("left", alpha(30 - distance, 60)),
                ("right", alpha(89 + distance, 60)),
            ] {
                assert!(
                    top.abs_diff(value) <= 1,
                    "{side} at {distance}: {value}, top {top}"
                );
            }
        }
        assert!(alpha(60, 90) > 20, "no shadow right below the popup");
        assert_eq!(alpha(60, 60), 0, "the popup's interior is shaded");
    }
}
