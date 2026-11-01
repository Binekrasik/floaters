//! Layer surfaces stay outside window policy. Mapped exclusive zones reserve normal work areas.
//! The event-loop thread owns layout and focus; rendering retains each surface's buffer guards.
use crate::protocol::State;
use floaters_core::{OutputId, Placement, Rect};
use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    desktop::{LayerSurface, WindowSurfaceType, layer_map_for_output},
    output::Output,
    reexports::wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    utils::{Logical, Point},
    wayland::{
        compositor::{get_parent, with_states},
        shell::wlr_layer::{
            ExclusiveZone, KeyboardInteractivity, Layer as LayerKind, LayerSurfaceCachedState,
            WlrLayerShellHandler, WlrLayerShellState,
        },
    },
};

pub(crate) struct Layer {
    pub(crate) surface: LayerSurface,
    pub(crate) output: OutputId,
    pub(crate) location: Point<i32, Logical>,
    pub(crate) mapped: bool,
    configured: bool,
    closing: bool,
}

impl State {
    fn layer_outputs(&self) -> Vec<(OutputId, Rect, Output)> {
        self.output_areas()
            .into_iter()
            .filter_map(|(id, area)| {
                let output = self
                    .backend
                    .as_ref()
                    .and_then(|backend| {
                        backend
                            .outputs
                            .iter()
                            .find(|output| output.id == id)
                            .map(|output| output.output.clone())
                    })
                    .or_else(|| {
                        self.nested
                            .as_ref()
                            .filter(|nested| nested.id == id)
                            .map(|nested| nested.output.clone())
                    })?;
                Some((id, area, output))
            })
            .collect()
    }

    pub(crate) fn arrange_layers(&mut self) -> anyhow::Result<()> {
        let mut changed = false;
        for (id, bounds, output) in self.layer_outputs() {
            let zone = {
                let mut map = layer_map_for_output(&output);
                map.arrange();
                for entry in self.layers.iter_mut().filter(|entry| entry.output == id) {
                    if let Some(geometry) = map.layer_geometry(&entry.surface) {
                        entry.location = geometry.loc - entry.surface.bbox().loc
                            + Point::from((bounds.x(), bounds.y()));
                    }
                }
                map.non_exclusive_zone()
            };
            let area = Rect::new(
                bounds.x().saturating_add(zone.loc.x),
                bounds.y().saturating_add(zone.loc.y),
                u32::try_from(zone.size.w.max(1))?,
                u32::try_from(zone.size.h.max(1))?,
            )?
            .constrained_to(bounds);
            if self.policy.work_area(id) != Some(area)
                || self.policy.output_bounds(id) != Some(bounds)
            {
                self.policy.add_output_with_work_area(id, bounds, area)?;
                changed = true;
            }
        }
        if changed {
            self.configure_windows();
        }
        self.reconcile_focus();
        Ok(())
    }

    pub(crate) fn commit_layer(&mut self, surface: &WlSurface) -> bool {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        let Some(index) = self
            .layers
            .iter()
            .position(|entry| entry.surface.wl_surface() == &root)
        else {
            return false;
        };
        let Some((_, bounds, output)) = self
            .layer_outputs()
            .into_iter()
            .find(|(id, _, _)| *id == self.layers[index].output)
        else {
            self.layers[index].surface.layer_surface().send_close();
            return true;
        };
        let entry = &mut self.layers[index];
        if entry.closing {
            return true;
        }
        if !layout_is_bounded(entry.surface.cached_state(), bounds) {
            entry.surface.layer_surface().send_close();
            entry.closing = true;
            entry.mapped = false;
            layer_map_for_output(&output).unmap_layer(&entry.surface);
            let id = entry.output;
            if let Err(error) = self.arrange_layers() {
                tracing::warn!(?error, "release invalid layer layout");
            }
            self.request_output_redraw(id);
            return true;
        }
        let buffered = has_buffer(&root);
        if buffered && !entry.surface.layer_surface().ensure_configured() {
            return true;
        }
        if entry.mapped && !buffered {
            entry.configured = false;
        }
        {
            let mut map = layer_map_for_output(&output);
            if buffered || !entry.configured {
                if let Err(error) = map.map_layer(&entry.surface) {
                    tracing::warn!(?error, "map layer surface");
                    return true;
                }
                map.arrange();
                if !entry.configured {
                    entry.surface.layer_surface().send_configure();
                    entry.configured = true;
                }
            }
            if !buffered {
                map.unmap_layer(&entry.surface);
            }
        }
        entry.mapped = buffered;
        let id = entry.output;
        if let Err(error) = self.arrange_layers() {
            tracing::warn!(?error, "arrange layer work areas");
        }
        self.request_output_redraw(id);
        true
    }

    pub(crate) fn exclusive_layer_focus(&self) -> Option<WlSurface> {
        for kind in layer_kinds(true) {
            if let Some(entry) = self.layers.iter().rev().find(|entry| {
                layer_visible(entry, &self.policy)
                    && entry.surface.layer() == kind
                    && entry.surface.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::Exclusive
            }) {
                return Some(entry.surface.wl_surface().clone());
            }
        }
        None
    }

    pub(crate) fn layer_pointer_focus(
        &self,
        foreground: bool,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        for kind in layer_kinds(foreground) {
            for entry in
                self.layers.iter().rev().filter(|entry| {
                    entry.surface.layer() == kind && layer_visible(entry, &self.policy)
                })
            {
                if let Some((surface, origin)) = entry.surface.surface_under(
                    self.pointer_location - entry.location.to_f64(),
                    WindowSurfaceType::ALL,
                ) {
                    return Some((surface, (entry.location + origin).to_f64()));
                }
            }
        }
        None
    }

    pub(crate) fn dismiss_launcher_outside(&mut self) {
        if self.layers.iter().any(|entry| {
            entry.mapped
                && !entry.closing
                && entry.surface.namespace() == "floaters-taskbar"
                && entry
                    .surface
                    .surface_under(
                        self.pointer_location - entry.location.to_f64(),
                        WindowSurfaceType::ALL,
                    )
                    .is_some()
        }) {
            return;
        }
        let mut dismissed = false;
        for entry in &mut self.layers {
            if !entry.mapped || entry.closing || entry.surface.namespace() != "floaters-launcher" {
                continue;
            }
            if entry
                .surface
                .surface_under(
                    self.pointer_location - entry.location.to_f64(),
                    WindowSurfaceType::ALL,
                )
                .is_some()
            {
                continue;
            }
            entry.closing = true;
            entry.surface.layer_surface().send_close();
            dismissed = true;
        }
        if dismissed {
            self.reconcile_focus();
            self.request_redraw();
        }
    }

    pub(crate) fn refresh_layers(&mut self) -> anyhow::Result<()> {
        let outputs = self.layer_outputs();
        for entry in &mut self.layers {
            if !outputs.iter().any(|(id, _, _)| *id == entry.output) && !entry.closing {
                entry.closing = true;
                entry.surface.layer_surface().send_close();
            }
        }
        self.arrange_layers()
    }
}

fn layout_is_bounded(state: LayerSurfaceCachedState, bounds: Rect) -> bool {
    let margins = [
        state.margin.left,
        state.margin.right,
        state.margin.top,
        state.margin.bottom,
    ];
    margins.iter().all(|margin| (0..=16_384).contains(margin))
        && (0..=16_384).contains(&state.size.w)
        && (0..=16_384).contains(&state.size.h)
        && !matches!(state.exclusive_zone, ExclusiveZone::Exclusive(amount) if amount > 16_384)
        && i64::from(state.margin.left) + i64::from(state.margin.right) < i64::from(bounds.width())
        && i64::from(state.margin.top) + i64::from(state.margin.bottom) < i64::from(bounds.height())
}

pub(crate) fn layer_kinds(foreground: bool) -> [LayerKind; 2] {
    if foreground {
        [LayerKind::Overlay, LayerKind::Top]
    } else {
        [LayerKind::Bottom, LayerKind::Background]
    }
}

pub(crate) fn layer_visible(entry: &Layer, policy: &floaters_core::WindowManager) -> bool {
    entry.mapped
        && !entry.closing
        && (entry.surface.layer() != LayerKind::Top
            || !fullscreen_covers_output(policy, entry.output))
}

fn fullscreen_covers_output(policy: &floaters_core::WindowManager, output: OutputId) -> bool {
    policy
        .windows()
        .rev()
        .find(|window| window.output() == output && policy.is_visible(window.id()))
        .is_some_and(|window| window.placement() == Placement::Fullscreen)
}

fn has_buffer(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .is_some_and(|state| state.lock().is_ok_and(|state| state.buffer().is_some()))
    })
}

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell
    }

    fn new_layer_surface(
        &mut self,
        surface: smithay::wayland::shell::wlr_layer::LayerSurface,
        requested: Option<WlOutput>,
        _: LayerKind,
        namespace: String,
    ) {
        let outputs = self.layer_outputs();
        let output = requested.as_ref().and_then(Output::from_resource);
        let selected = outputs
            .iter()
            .find(|(_, _, candidate)| output.as_ref().is_none_or(|output| output == candidate));
        let Some((id, _, _)) = selected else {
            surface.send_close();
            return;
        };
        if self.layers.len() >= 64 {
            surface.send_close();
            return;
        }
        self.layers.push(Layer {
            surface: LayerSurface::new(surface, namespace.chars().take(128).collect()),
            output: *id,
            location: (0, 0).into(),
            mapped: false,
            configured: false,
            closing: false,
        });
    }

    fn layer_destroyed(&mut self, surface: smithay::wayland::shell::wlr_layer::LayerSurface) {
        let Some(index) = self
            .layers
            .iter()
            .position(|entry| entry.surface.wl_surface() == surface.wl_surface())
        else {
            return;
        };
        let entry = self.layers.remove(index);
        if let Some((_, _, output)) = self
            .layer_outputs()
            .into_iter()
            .find(|(id, _, _)| *id == entry.output)
        {
            layer_map_for_output(&output).unmap_layer(&entry.surface);
        }
        if let Err(error) = self.arrange_layers() {
            tracing::warn!(?error, "release layer work area");
        }
        self.request_redraw();
    }
}

smithay::delegate_layer_shell!(State);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switching_from_fullscreen_to_a_normal_window_reveals_the_taskbar() {
        let mut policy = floaters_core::WindowManager::new(4);
        let output = OutputId(1);
        let bounds = Rect::new(0, 0, 1280, 720).unwrap();
        policy.add_output(output, bounds).unwrap();
        let fullscreen = policy
            .create_window(output, policy.workspace(), bounds)
            .unwrap();
        policy.set_fullscreen(fullscreen, true).unwrap();
        assert!(fullscreen_covers_output(&policy, output));
        policy
            .create_window(output, policy.workspace(), bounds)
            .unwrap();
        assert!(!fullscreen_covers_output(&policy, output));
        policy.focus(fullscreen).unwrap();
        assert!(fullscreen_covers_output(&policy, output));
        policy.minimize(fullscreen).unwrap();
        assert!(!fullscreen_covers_output(&policy, output));
    }

    #[test]
    fn panel_layout_accepts_stretched_width_and_rejects_overflowing_client_values() {
        let bounds = Rect::new(0, 0, 1280, 720).unwrap();
        let mut state = LayerSurfaceCachedState {
            size: (0, 44).into(),
            exclusive_zone: ExclusiveZone::Exclusive(44),
            ..Default::default()
        };
        assert!(layout_is_bounded(state, bounds));
        state.exclusive_zone = ExclusiveZone::Exclusive(i32::MAX.unsigned_abs());
        assert!(!layout_is_bounded(state, bounds));
        state.exclusive_zone = ExclusiveZone::Neutral;
        state.margin.bottom = i32::MAX;
        assert!(!layout_is_bounded(state, bounds));
        state.margin.bottom = 720;
        assert!(!layout_is_bounded(state, bounds));
        state.margin.bottom = 0;
        state.size.w = -1;
        assert!(!layout_is_bounded(state, bounds));
    }
}
