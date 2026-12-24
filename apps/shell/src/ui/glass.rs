//! The shell's acrylic: a dense tint over the compositor's blurred backdrop with a fine grain,
//! edged by one solid pixel, the same edge the Alt+Tab switcher has.
//!
//! [`material`] sets the tint of translucent panels, [`panel`] paints a floating panel, menu or
//! tooltip in that material and [`docked`] the taskbar. The controls on the acrylic keep
//! `ThornyUI`'s flat look.
use floaters_ui::acrylic::{edge, grain, grained};
pub(crate) use floaters_ui::acrylic::{material, panel, popup_shadow};
use thornyui::{Bounds, Scene, Theme, controls::drop_shadow, geometry::coordinate};

/// Corner radius of tooltips.
pub(crate) const TOOLTIP_RADIUS: u32 = 6;

/// The soft shadow under a floating panel, filling the surface's shadow margin.
pub(crate) fn shadow(scene: &mut Scene, bounds: impl Into<Bounds>, radius: u32) {
    drop_shadow(
        scene,
        bounds,
        coordinate(radius),
        coordinate(crate::ui::layout::SHADOW_MARGIN),
    );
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
