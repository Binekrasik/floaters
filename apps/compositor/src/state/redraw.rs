//! Which outputs a change touches, and asking them for a frame.
use super::State;
use crate::backend::{drm::NativeBackend, headless::HeadlessBackend};
use floaters_core::Rect;
use smithay::{
    desktop::find_popup_root_surface,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point},
    wayland::compositor,
};
use std::time::Instant;

/// How far a window must reach onto an output to be told it is there, in logical pixels. Wine and
/// SDL go fullscreen on the output entered last, and a windowed game as large as its monitor is a
/// few pixels of border wider than it.
const ENTER_OVERLAP: u32 = 16;

impl State {
    pub(crate) fn has_pending_flip(&self) -> bool {
        self.backend.as_ref().is_some_and(|backend| {
            backend.active
                && backend
                    .outputs
                    .iter()
                    .any(|output| output.schedule.pending())
        }) || self.headless.as_ref().is_some_and(|backend| {
            backend
                .outputs
                .iter()
                .any(|output| output.enabled() && output.schedule.pending())
        })
    }
    /// Whether client buffers that aren't ready yet can be looked at again once the pending
    /// flip completes, which saves an event source for each. Not while the GPU is behind:
    /// frames then overlap the pending flip and need new client content before it completes.
    pub(crate) fn defers_acquires(&self) -> bool {
        let overlapping = |schedule: &crate::frame::scheduling::Schedule| schedule.overlapping();
        self.has_pending_flip()
            && !self
                .backend
                .iter()
                .flat_map(|backend| &backend.outputs)
                .any(|output| overlapping(&output.schedule))
            && !self
                .headless
                .iter()
                .flat_map(|backend| &backend.outputs)
                .any(|output| overlapping(&output.schedule))
    }
    pub(crate) fn output_areas(&self) -> Vec<(floaters_core::OutputId, Rect)> {
        self.each_output_area().collect()
    }
    /// The desktop area of every output, without allocating.
    pub(crate) fn each_output_area(
        &self,
    ) -> impl Iterator<Item = (floaters_core::OutputId, Rect)> + '_ {
        #[cfg(test)]
        let fixed = self.test_output_area;
        #[cfg(not(test))]
        let fixed: Option<(floaters_core::OutputId, Rect)> = None;
        // A session runs on one backend.
        let native = self.backend.iter().flat_map(NativeBackend::areas);
        let headless = self.headless.iter().flat_map(HeadlessBackend::areas);
        let nested = self.nested.iter().map(|nested| (nested.id, nested.area()));
        fixed.into_iter().chain(
            native
                .chain(headless)
                .chain(nested)
                .filter(move |_| fixed.is_none()),
        )
    }
    /// The output containing `position` and its area.
    pub(crate) fn output_at(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(floaters_core::OutputId, Rect)> {
        self.each_output_area()
            .find(|(_, area)| area.contains(position.x, position.y))
    }
    /// Notes that what is on the outputs changed: which outputs show a surface and what is under
    /// the pointer may differ now.
    pub(crate) fn scene_changed(&mut self) {
        self.surface_outputs_dirty = true;
        self.unverify_pointer_constraint();
    }
    pub(crate) fn request_redraw(&mut self) {
        self.scene_changed();
        self.capture.mark_all_dirty();
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                output.schedule.request_damage();
            }
        }
        if let Some(headless) = &mut self.headless {
            for output in &mut headless.outputs {
                output.schedule.request_damage();
            }
        }
    }
    pub(crate) fn request_output_redraw(&mut self, id: floaters_core::OutputId) {
        self.request_output_frame(id, false);
    }
    pub(super) fn request_output_frame(&mut self, id: floaters_core::OutputId, damage_known: bool) {
        // A commit can move the surface under the pointer. It doesn't move the window to other
        // outputs, and every commit of a fullscreen client comes through here.
        self.unverify_pointer_constraint();
        if damage_known {
            self.capture.mark_output_dirty(id);
        }
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                if output.id == id {
                    if damage_known {
                        output.schedule.request_damage();
                    } else {
                        output.schedule.request();
                    }
                }
            }
        }
        if let Some(headless) = &mut self.headless {
            for output in &mut headless.outputs {
                if output.id == id {
                    if damage_known {
                        output.schedule.request_damage();
                    } else {
                        output.schedule.request();
                    }
                }
            }
        }
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
    }
    /// The outputs showing the window that owns `surface`: its own and any it overlaps.
    pub(crate) fn committed_outputs(&self, surface: &WlSurface) -> Vec<floaters_core::OutputId> {
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        if let Some(popup) = self.popups.find_popup(&root)
            && let Ok(parent) = find_popup_root_surface(&popup)
        {
            root = parent;
        }
        let Some(window) = self.window_id(&root).and_then(|id| self.policy.window(id)) else {
            return Vec::new();
        };
        self.window_outputs(window)
    }
    /// The outputs that show `window` where it is drawn now, animations included.
    pub(super) fn window_outputs(
        &self,
        window: &floaters_core::Window,
    ) -> Vec<floaters_core::OutputId> {
        let visual = self
            .animations
            .rect(window.id(), window.geometry(), Instant::now());
        self.policy
            .outputs()
            .filter(|output| {
                crate::scene::shows_on(
                    &self.policy,
                    window.output(),
                    window.placement(),
                    visual,
                    *output,
                )
            })
            .collect()
    }
    /// The outputs a client is told its window is on: the window's own and any that its final
    /// geometry overlaps by [`ENTER_OVERLAP`]. Shadows and animations don't count; clients pick a
    /// display mode, a scale and a fullscreen output from this.
    pub(crate) fn entered_outputs(
        &self,
        window: &floaters_core::Window,
    ) -> Vec<floaters_core::OutputId> {
        self.policy
            .outputs()
            .filter(|output| {
                *output == window.output()
                    || self
                        .policy
                        .output_bounds(*output)
                        .is_some_and(|bounds| window.geometry().overlaps_by(bounds, ENTER_OVERLAP))
            })
            .collect()
    }
    /// Outputs that show `surface`, covering toplevels, popups, subsurfaces and layers.
    pub(super) fn surface_outputs(&self, surface: &WlSurface) -> Vec<floaters_core::OutputId> {
        let outputs = self.committed_outputs(surface);
        if !outputs.is_empty() {
            return outputs;
        }
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        self.layers
            .iter()
            .filter(|layer| layer.surface.wl_surface() == &root)
            .map(|layer| layer.output)
            .chain(self.session_lock.output_of(&root))
            .collect()
    }
}
