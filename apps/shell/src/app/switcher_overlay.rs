//! The Alt+Tab overlay of each output.

use super::{Shell, SurfaceRole};
use crate::{
    runtime::{
        DisplayId, LayerAnchor, LayerKeyboard, LayerSpec, ShellContext, ShellLayer, SurfaceId,
        TimerAction,
    },
    switcher,
    switcher::{Forecasts, OverlaySlot},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use thornyui::Image;

/// Shortest time between redraws of the overlay for the next Alt+Tab session.
const PRERENDER_INTERVAL: Duration = Duration::from_millis(50);

pub(crate) struct SwitcherSurface {
    pub(crate) surface: SurfaceId,
    pub(crate) scale: f32,
    pub(crate) model: Option<switcher::Model>,
    /// The press shrinking a card, while one does.
    pub(crate) press: Option<switcher::CardPress>,
}

impl Shell {
    /// Refreshes the drawn next-session contents, at most once per [`PRERENDER_INTERVAL`].
    pub(super) fn schedule_prerender(&mut self, cx: &mut ShellContext<'_>) {
        if self.prerender_timer.is_some() {
            return;
        }
        let delay = self.last_prerender.map_or(Duration::ZERO, |last| {
            PRERENDER_INTERVAL.saturating_sub(last.elapsed())
        });
        self.prerender_timer = Some(cx.schedule_after(delay, TimerAction::Prerender));
    }

    pub(super) fn refresh_prerender(&mut self, cx: &mut ShellContext<'_>) {
        self.last_prerender = Some(Instant::now());
        // Without a forecast, such as during animations, the last drawn sessions stay usable.
        let Some(forward) = &self.snapshot.next_switcher else {
            return;
        };
        let forecasts = Forecasts::new(
            switcher::model(&self.snapshot, forward),
            self.snapshot
                .next_switcher_reverse
                .as_ref()
                .map(|reverse| switcher::model(&self.snapshot, reverse)),
        );
        if forecasts != self.forecasts {
            self.forecasts = forecasts;
            self.refresh_switcher_overlays(cx);
        }
    }

    /// The contents of the display's `slot` overlay surface.
    pub(crate) fn switcher_model(
        &self,
        display: DisplayId,
        slot: OverlaySlot,
        cx: &ShellContext<'_>,
    ) -> Option<switcher::Model> {
        let output = Self::find_display_output(&self.snapshot, display, cx)?;
        let mut model =
            switcher::overlay_contents(&self.snapshot, &self.forecasts, output.id, slot)?;
        model.icon_generation = self.icon_generation;
        Some(model)
    }

    /// Whether the compositor currently has an Alt+Tab session open.
    pub(crate) fn session_open(&self) -> bool {
        self.snapshot.switcher.is_some()
    }

    /// Updates cached switcher models and marks only overlays whose contents changed dirty.
    pub(super) fn refresh_switcher_overlays(&mut self, cx: &mut ShellContext<'_>) {
        let open = self.session_open();
        let keys: Vec<(DisplayId, OverlaySlot)> = self.switcher_overlays.keys().copied().collect();
        for (display, slot) in keys {
            // The compositor can still pick this forecast until the primary surface shows the session.
            if slot == OverlaySlot::ReverseForecast && open {
                continue;
            }
            let next = self.switcher_model(display, slot, cx);
            if let Some(overlay) = self.switcher_overlays.get_mut(&(display, slot))
                && overlay.model != next
            {
                overlay.model = next;
                if !open {
                    // Clicking a card closes the session mid-press; the next one starts at rest.
                    overlay.press = None;
                }
                cx.mark_dirty(overlay.surface);
            }
        }
    }

    /// The switcher card icon for `app_id` at `scale`, or the fallback until it has loaded.
    pub(crate) fn switcher_icon(&self, app_id: &str, scale: f32) -> Arc<Image> {
        self.app_icon(app_id, switcher::ICON_SIZE, scale)
    }

    pub(crate) fn switcher_close_button(&self, hovered: bool, scale: f32) -> Arc<Image> {
        self.close_buttons.image(hovered, scale)
    }

    pub(super) fn open_switcher_overlay(
        &mut self,
        display: DisplayId,
        slot: OverlaySlot,
        cx: &mut ShellContext<'_>,
    ) {
        let surface = cx.open_layer(LayerSpec {
            display,
            namespace: switcher::NAMESPACE.to_owned(),
            layer: ShellLayer::Overlay,
            anchor: LayerAnchor::TOP | LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
            size: (0, 0),
            exclusive_zone: -1,
            margin: (0, 0, 0, 0),
            keyboard: LayerKeyboard::None,
            input_region: Some(Vec::new()),
            title: self.strings().a11y_switcher.clone(),
            a11y: false,
            has_effects: false,
            has_session_name: true,
        });
        let model = self.switcher_model(display, slot, cx);
        self.surface_roles
            .insert(surface, SurfaceRole::Switcher(display, slot));
        self.switcher_overlays.insert(
            (display, slot),
            SwitcherSurface {
                surface,
                scale: 1.0,
                model,
                press: None,
            },
        );
    }
}
