//! Context menus and the taskbar window picker.
//!
//! The shell holds at most one menu chain or one picker. Actions resolve against the current
//! snapshot when they run, so a stale row can only reach a window that still exists.
mod menus;
mod picker;
#[cfg(test)]
mod tests;
mod tooltip;
mod view;

pub(crate) use menus::{MenuAction, MenuAnchor, MenuEntry, MenuState, RowIcon, grouped};
pub(crate) use picker::{HOVER_OPEN, PICKER_SWITCH, PickerState};
pub(crate) use tooltip::{BarTooltip, TOOLTIP_DELAY};

pub(crate) use view::rounded_rect_region;

use crate::{
    app::Shell,
    runtime::{
        DisplayId, LayerAnchor, LayerKeyboard, LayerSpec, ShellContext, ShellLayer, SurfaceId,
    },
    ui::layout,
};
use thornyui::Rect;

impl Shell {
    /// The display of any open popup, for reconciling removed outputs.
    pub(crate) fn popup_display(&self) -> Option<DisplayId> {
        self.menus
            .first()
            .map(|menu| menu.display)
            .or_else(|| self.picker.as_ref().map(|picker| picker.display))
            .or_else(|| self.tray.drawer.as_ref().map(|drawer| drawer.display))
            .or_else(|| self.sound.panel_display())
    }

    /// Closes every menu, picker, panel and tooltip; the compositor runs each close transition.
    pub(crate) fn dismiss_all_popups(&mut self, cx: &mut ShellContext<'_>) {
        self.hide_bar_tooltip(cx);
        self.close_all_menus(cx);
        self.close_picker(cx);
        self.close_tray_drawer(cx);
        self.close_sound_panel(cx);
    }

    /// Drops state for popup windows the compositor closed.
    pub(crate) fn popup_window_closed(&mut self, surface: SurfaceId, cx: &mut ShellContext<'_>) {
        if self.menus.iter().any(|menu| menu.surface == surface) {
            self.close_all_menus(cx);
        }
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.surface == surface)
        {
            self.picker = None;
        }
        if self
            .bar_tooltip
            .as_ref()
            .is_some_and(|tooltip| tooltip.surface == surface)
        {
            self.bar_tooltip = None;
        }
        self.sound_window_closed(surface, cx);
        if self
            .tray
            .drawer
            .take_if(|drawer| drawer.surface == surface)
            .is_some()
        {
            for panel in self.panels.values() {
                cx.mark_dirty(panel.surface);
            }
        }
    }
}

/// Layer-shell options for a popup anchored at an output-local rectangle.
#[expect(
    clippy::too_many_arguments,
    reason = "all fields of a popup layer specification"
)]
pub(crate) fn popup_layer_spec(
    display: DisplayId,
    namespace: &str,
    surface: Rect,
    keyboard: LayerKeyboard,
    input_region: Option<Vec<Rect>>,
    title: String,
    a11y: bool,
    has_effects: bool,
) -> LayerSpec {
    LayerSpec {
        display,
        namespace: namespace.to_owned(),
        layer: ShellLayer::Overlay,
        anchor: LayerAnchor::TOP | LayerAnchor::LEFT,
        size: (surface.width, surface.height),
        exclusive_zone: 0,
        margin: (
            i32::try_from(surface.y).unwrap_or(0),
            0,
            0,
            i32::try_from(surface.x).unwrap_or(0),
        ),
        keyboard,
        input_region,
        title,
        a11y,
        has_effects,
        has_session_name: false,
    }
}
