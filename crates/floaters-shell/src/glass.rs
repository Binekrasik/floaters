//! The shell's acrylic: a dense tint over the compositor's blurred backdrop with a fine grain,
//! edged by a hairline outline and a rim that catches light from above.
//!
//! [`material`] sets the tint of translucent panels, [`panel`] paints a floating panel in that
//! material and [`docked`] the taskbar. [`popup`] paints the denser material of menus, tooltips
//! and the layout switcher, which sit above everything else. The controls on the acrylic keep
//! `ThornyUI`'s flat look.
use std::sync::{Arc, LazyLock};
use thornyui::{
    Bounds, Image, LinearGradient, Quad, Rgba, Scene, Shadow, Theme,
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
/// How far a popup's shadow spreads, and how far below the popup it falls.
const POPUP_SHADOW_BLUR: f32 = 20.0;
const POPUP_SHADOW_DROP: f32 = 3.0;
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

/// Mean gray of the grain tile, from 0 to 1.
static GRAIN_GRAY: LazyLock<f32> = LazyLock::new(|| {
    let total: f32 = GRAIN
        .pixels()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| f32::from(pixel[0]))
        .sum();
    total / coordinate(GRAIN_SIZE * GRAIN_SIZE) / 255.0
});

/// The fill that averages to `fill` once [`grain`] is drawn over it.
///
/// The grain's own opacity and gray come out of the fill, so a grained surface keeps the
/// opacity and mean color it had without grain.
pub(crate) fn under_grain(fill: Rgba) -> Rgba {
    let grain_alpha = f32::from(GRAIN_ALPHA) / 255.0;
    let alpha = (fill.alpha - grain_alpha) / (1.0 - grain_alpha);
    if alpha <= 0.0 {
        return rgba(0);
    }
    let channel = |value: f32| {
        let premultiplied = (value * fill.alpha - *GRAIN_GRAY * grain_alpha) / (1.0 - grain_alpha);
        (premultiplied / alpha).clamp(0.0, 1.0)
    };
    Rgba {
        red: channel(fill.red),
        green: channel(fill.green),
        blue: channel(fill.blue),
        alpha,
    }
}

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

/// A popup at `bounds` filled with `fill`: menus, tooltips and the layout switcher.
///
/// The edge is the same all the way round, whatever lies behind: a dark hairline that holds
/// the shape against any backdrop and, inside it, a faint light one that keeps it from looking
/// cut out. High contrast draws `ThornyUI`'s plain panel instead.
pub(crate) fn popup(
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
    let (edge, light) = match theme.scheme {
        ColorScheme::Dark => (rgba(0x0000_00a6), rgba(0xffff_ff1f)),
        ColorScheme::Light => (rgba(0x0000_002e), rgba(0xffff_ffb3)),
    };
    let radius = coordinate(radius);
    let inner = bounds.inset(1.0, 1.0);
    let inner_radius = (radius - 1.0).max(0.0);
    scene.quad(Quad::filled(inner, fill).rounded(inner_radius));
    if grained(theme) {
        grain(scene, inner, inner_radius);
    }
    scene.quad(
        Quad::filled(inner, rgba(0))
            .border(1.0, light)
            .rounded(inner_radius),
    );
    scene.quad(
        Quad::filled(bounds, rgba(0))
            .border(1.0, edge)
            .rounded(radius),
    );
}

/// The shadow under a popup at `bounds`: soft, and falling a little below it as if lit from
/// above. It needs [`SHADOW_MARGIN`](crate::layout::SHADOW_MARGIN) around the popup.
pub(crate) fn popup_shadow(scene: &mut Scene, bounds: impl Into<Bounds>, radius: u32) {
    let bounds = bounds.into();
    scene.shadow(Shadow {
        bounds: Bounds::new(
            bounds.x,
            bounds.y + POPUP_SHADOW_DROP,
            bounds.width,
            bounds.height,
        ),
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
        coordinate(crate::layout::SHADOW_MARGIN),
    );
}

/// Whether `theme`'s panels are acrylic and take the grain. Opaque panels and high contrast stay
/// flat.
fn grained(theme: &Theme) -> bool {
    theme.transparency != Transparency::Opaque && !theme.high_contrast
}

/// Tiles the grain over `bounds`, clipped to its corners rounded to `radius`.
///
/// The grain draws one tile pixel per physical pixel, anchored at the panel's corner.
pub(crate) fn grain(scene: &mut Scene, bounds: Bounds, radius: f32) {
    if bounds.is_empty() {
        return;
    }
    let side = coordinate(GRAIN_SIZE) / scene.scale().max(0.1);
    scene.push_rounded_clip(bounds, radius.max(0.0));
    let mut y = bounds.y;
    while y < bounds.bottom() {
        let mut x = bounds.x;
        while x < bounds.right() {
            scene.image(Bounds::new(x, y, side, side), &GRAIN, 1.0);
            x += side;
        }
        y += side;
    }
    scene.pop_clip();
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

    #[test]
    fn grain_reaches_into_rounded_corners_and_stops_at_their_curve() {
        let mut scene = Scene::new(1.0);
        let bounds = Bounds::new(0.0, 0.0, 64.0, 64.0);
        scene.quad(Quad::filled(bounds, rgba(0x2020_20ff)).rounded(16.0));
        grain(&mut scene, bounds, 16.0);
        let image = thornyui::software::render(&scene, 64, 64, rgba(0)).expect("rendered");
        // Inside the top-left corner square, past the curve and well clear of its edge.
        let corner: Vec<u8> = [(6, 8), (7, 7), (8, 6), (9, 9), (10, 7), (7, 10)]
            .iter()
            .map(|&(x, y)| image.pixel(x, y).expect("in image")[0])
            .collect();
        assert!(
            corner.iter().any(|&value| value != corner[0]),
            "no grain in the corner: {corner:?}"
        );
        assert_eq!(
            image.pixel(1, 1).expect("in image")[3],
            0,
            "grain outside the curve"
        );
    }

    #[test]
    fn grain_over_its_compensated_fill_averages_to_the_fill() {
        let grain_alpha = f32::from(GRAIN_ALPHA) / 255.0;
        for fill in [rgba(0x2020_2040), rgba(0xf3f3_f3d9), rgba(0x8040_c0ff)] {
            let under = under_grain(fill);
            let alpha = grain_alpha + under.alpha * (1.0 - grain_alpha);
            assert!(
                (alpha - fill.alpha).abs() < 1.0e-4,
                "{fill:?}: alpha {alpha}"
            );
            for (value, under_value) in [
                (fill.red, under.red),
                (fill.green, under.green),
                (fill.blue, under.blue),
            ] {
                let mean =
                    *GRAIN_GRAY * grain_alpha + under_value * under.alpha * (1.0 - grain_alpha);
                assert!(
                    (mean - value * fill.alpha).abs() < 1.0e-4,
                    "{fill:?}: {mean}"
                );
            }
        }
    }
}
