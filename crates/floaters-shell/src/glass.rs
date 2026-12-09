//! The shell's acrylic: a dense tint over the compositor's blurred backdrop with a fine grain,
//! edged by a hairline outline and a rim that catches light from above.
//!
//! [`material`] sets the tint of translucent panels, [`panel`] paints a floating panel in that
//! material and [`docked`] the taskbar. The controls on the acrylic keep `ThornyUI`'s flat look.
use std::sync::{Arc, LazyLock};
use thornyui::{
    Bounds, Image, LinearGradient, Quad, Rgba, Scene, Theme,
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
const DARK_ALPHAS: (f32, f32, f32) = (0.8, 0.84, 0.88);
/// The light scheme needs a little more tint to keep dark text readable over bright backdrops.
const LIGHT_ALPHAS: (f32, f32, f32) = (0.82, 0.86, 0.9);
/// Side of the grain tile in physical pixels.
const GRAIN_SIZE: u32 = 128;
/// Opacity of each grain pixel, about 3 %.
const GRAIN_ALPHA: u8 = 8;

/// A tile of grey noise, the same in every run.
static GRAIN: LazyLock<Arc<Image>> = LazyLock::new(|| {
    let mut state: u32 = 0x9e37_79b9;
    let side = usize::try_from(GRAIN_SIZE).expect("grain tile is small");
    let mut pixels = Vec::with_capacity(side * side * 4);
    for _ in 0..side * side {
        // Xorshift: cheap, and good enough for grain nobody should see as a pattern.
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let value = state.to_be_bytes()[0];
        pixels.extend_from_slice(&[value, value, value, GRAIN_ALPHA]);
    }
    Arc::new(Image::from_rgba(GRAIN_SIZE, GRAIN_SIZE, pixels).expect("grain tile size matches"))
});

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
/// tint with its grain. The rim's light also shows faintly through the tint as a sheen. High
/// contrast draws `ThornyUI`'s plain panel instead.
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
    let tint = rim_bounds.inset(1.0, 1.0);
    let tint_radius = (radius - 2.0).max(0.0);
    scene.quad(Quad::filled(tint, fill).rounded(tint_radius));
    if grained(theme) {
        grain(scene, tint, tint_radius);
    }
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

/// Whether `theme`'s panels are acrylic and take the grain. Opaque panels and high contrast stay
/// flat.
fn grained(theme: &Theme) -> bool {
    theme.transparency != Transparency::Opaque && !theme.high_contrast
}

/// Tiles the grain over `bounds`, leaving out the corner squares a `radius` rounds off.
///
/// The grain draws one tile pixel per physical pixel, anchored at the panel's corner.
fn grain(scene: &mut Scene, bounds: Bounds, radius: f32) {
    let radius = radius
        .min(bounds.width / 2.0)
        .min(bounds.height / 2.0)
        .max(0.0);
    let middle_height = bounds.height - radius * 2.0;
    let parts = [
        Bounds::new(
            bounds.x + radius,
            bounds.y,
            bounds.width - radius * 2.0,
            bounds.height,
        ),
        Bounds::new(bounds.x, bounds.y + radius, radius, middle_height),
        Bounds::new(
            bounds.right() - radius,
            bounds.y + radius,
            radius,
            middle_height,
        ),
    ];
    let side = coordinate(GRAIN_SIZE) / scene.scale().max(0.1);
    for part in parts {
        if part.is_empty() {
            continue;
        }
        scene.push_clip(part);
        let mut y = bounds.y + ((part.y - bounds.y) / side).floor() * side;
        while y < part.bottom() {
            let mut x = bounds.x + ((part.x - bounds.x) / side).floor() * side;
            while x < part.right() {
                scene.image(Bounds::new(x, y, side, side), &GRAIN, 1.0);
                x += side;
            }
            y += side;
        }
        scene.pop_clip();
    }
}

/// A panel docked to the bottom of the screen: the strip tint with its grain under a lit
/// hairline along the top row. High contrast draws only the outline there.
pub(crate) fn docked(scene: &mut Scene, bounds: impl Into<Bounds>, theme: &Theme) {
    let bounds = bounds.into();
    scene.fill(bounds, theme.strip_fill);
    if grained(theme) {
        grain(scene, bounds, 0.0);
    }
    let edge = Bounds::new(bounds.x, bounds.y, bounds.width, 1.0);
    scene.fill(edge, theme.outline);
    if !theme.high_contrast {
        scene.fill(edge, rim(theme).0);
    }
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
}
