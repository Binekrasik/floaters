//! Tooltips of the taskbar and the sound panel. One shows at a time.
use super::popup_layer_spec;
use crate::{
    app::{Shell, SurfaceRole},
    runtime::{DisplayId, LayerKeyboard, ShellContext, SurfaceId},
    ui::layout,
};
use thornyui::Rect;

const TOOLTIP_NAMESPACE: &str = "floaters-tooltip";
const TOOLTIP_PADDING: u32 = 8;
/// Delay before a taskbar control shows its tooltip.
pub(crate) const TOOLTIP_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// The tooltip shown above a taskbar control.
pub(crate) struct BarTooltip {
    pub(crate) generation: u64,
    pub(crate) text: String,
    pub(crate) surface: SurfaceId,
}

impl Shell {
    /// Shows `text` above the taskbar control at `anchor`, unless another popup is active. An open
    /// tooltip changes in place.
    pub(crate) fn show_bar_tooltip(
        &mut self,
        display: DisplayId,
        text: String,
        anchor: Rect,
        cx: &mut ShellContext<'_>,
    ) {
        if self.picker.is_some() || !self.menus.is_empty() || self.sound.is_open() {
            self.hide_bar_tooltip(cx);
            return;
        }
        let Some(work_area) = self.work_area(display, cx) else {
            return;
        };
        let (width, height) = self.tooltip_size(&text, cx);
        let centered = (anchor.x + anchor.width / 2).saturating_sub(width / 2);
        let rect = layout::menu_above(work_area, centered, width, height);
        self.place_tooltip(display, text, rect, cx);
    }

    /// Shows `text` right above `anchor`, an output-local part of an open popup.
    pub(crate) fn show_tooltip_above(
        &mut self,
        display: DisplayId,
        text: String,
        anchor: Rect,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(work_area) = self.work_area(display, cx) else {
            return;
        };
        let (width, height) = self.tooltip_size(&text, cx);
        let centered = (anchor.x + anchor.width / 2).saturating_sub(width / 2);
        let rect = layout::menu_above_y(work_area, centered, anchor.y, width, height);
        self.place_tooltip(display, text, rect, cx);
    }

    fn tooltip_size(&self, text: &str, cx: &mut ShellContext<'_>) -> (u32, u32) {
        let size = self.theme.text(thornyui::theme::TEXT_CAPTION);
        let text_width = cx
            .text_mut()
            .measure(text, size, thornyui::FontWeight::NORMAL);
        let width = layout::whole_pixels(text_width).saturating_add(1 + TOOLTIP_PADDING * 2);
        (width, self.theme.tooltip_height())
    }

    /// Opens a tooltip at `rect` on `display`, or changes the open one.
    fn place_tooltip(
        &mut self,
        display: DisplayId,
        text: String,
        rect: Rect,
        cx: &mut ShellContext<'_>,
    ) {
        if let Some(tooltip) = &mut self.bar_tooltip {
            tooltip.text = text;
            cx.place_layer(tooltip.surface, rect);
            return;
        }
        self.next_tooltip = self.next_tooltip.saturating_add(1);
        let generation = self.next_tooltip;
        let surface = cx.open_layer(popup_layer_spec(
            display,
            TOOLTIP_NAMESPACE,
            rect,
            LayerKeyboard::None,
            Some(Vec::new()),
            String::new(),
            false,
            true,
        ));
        self.surface_roles
            .insert(surface, SurfaceRole::BarTooltip(generation));
        self.bar_tooltip = Some(BarTooltip {
            generation,
            text,
            surface,
        });
    }

    /// Fades the taskbar tooltip out; the compositor runs the transition on its last frame.
    pub(crate) fn hide_bar_tooltip(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(tooltip) = self.bar_tooltip.take() {
            self.dismiss_surface(tooltip.surface, cx);
        }
    }
}
