//! Layout shared by rendering, input and the published minimize targets.
//!
//! Every rectangle comes from one deterministic function, so what `ThornyUI` draws, what the
//! pointer hits and what the compositor animates toward cannot disagree. All values are logical
//! pixels and pure functions of the sizes passed in.
mod bar;
mod menu;
mod picker;
mod start;
#[cfg(test)]
mod tests;

pub(crate) use bar::{
    AppSlot, BAR_HEIGHT, BarDensity, BarLayout, BarOptions, MULTI_GAP, PILL_HEIGHT, TRAY_ICON,
    bar_layout, published_layout,
};
pub(crate) use menu::{
    PopupSurface, SHADOW_MARGIN, anchored_x, menu_above, menu_above_y, menu_at, popup_surface,
    submenu_beside,
};
pub(crate) use picker::{CardLayout, PICKER_ICON, picker_layout};
use start::inset_work_area;
pub(crate) use start::{
    StartLayout, StartMetrics, StartTab, TILE_GAP, TILE_UNIT, TilePlacement, flow_tiles, rows_used,
    start_layout, tile_columns,
};
use thornyui::Rect;

/// Whole logical pixels of a non-negative floating-point length.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "viewport lengths are non-negative and bounded by the output size; `as` saturates"
)]
pub(crate) fn whole_pixels(length: f32) -> u32 {
    length.max(0.0).round() as u32
}
const OUTPUT_MARGIN: u32 = 8;

/// A panel of `width` by `height` clamped into the inset work area, aiming for `(x, y)`.
fn clamped_panel(work_area: Rect, x: u32, y: u32, width: u32, height: u32) -> Rect {
    let bounds = inset_work_area(work_area);
    let width = width.min(bounds.width);
    let height = height.min(bounds.height);
    Rect::new(
        x.clamp(bounds.x, bounds.right() - width),
        y.clamp(bounds.y, bounds.bottom() - height),
        width,
        height,
    )
}
