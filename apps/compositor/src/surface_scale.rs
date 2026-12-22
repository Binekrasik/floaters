//! Which outputs show each client surface, and the scale it should draw at.
//!
//! Every surface tree learns the outputs that show it through `wl_surface.enter` and `leave`,
//! and the scale of the output it belongs to: the exact fraction through
//! `wp_fractional_scale_v1.preferred_scale`, and the scale rounded up through
//! `wl_surface.preferred_buffer_scale`. A window belongs to its policy output, a layer to the
//! output it was created for, a lock surface to the output it covers, a popup to its parent window, and cursor and drag icon surfaces to
//! the output under the pointer. Xwayland surfaces are told scale 1: Xwayland draws in X11
//! coordinates, which [`crate::xwayland`] already scales.
//!
//! A commit updates its own tree, which covers new subsurfaces and popups. Once per frame,
//! [`State::sync_surface_outputs`] compares every window, layer, cursor and drag icon with what
//! it last received and walks only trees whose outputs or scale changed, so a window dragged to
//! another output or an output whose scale changed is told without waiting for a commit.
//!
//! A surface leaves and enters an output again when that output's scale changes. The `JetBrains`
//! Runtime picks the size of a window's buffers only when the window enters an output, so without
//! the new `enter` it keeps the old buffers and draws at the new scale into a corner of them.
use crate::{config::schema::Scale, protocol::State};
use floaters_core::OutputId;
use smithay::{
    desktop::{find_popup_root_surface, utils::with_surfaces_surface_tree},
    output::Output,
    reexports::wayland_server::{
        Resource as _, backend::ObjectId, protocol::wl_surface::WlSurface,
    },
    utils::Transform,
    wayland::{compositor, fractional_scale::with_fractional_scale},
};
use std::collections::HashMap;

/// What each root surface was last told.
#[derive(Debug, Default)]
pub(crate) struct SurfaceOutputs {
    sent: HashMap<ObjectId, Target>,
}

/// The outputs that show a surface tree and the scale it should draw at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    /// Each output with the scale the client sees on it.
    pub(crate) shown: Vec<(OutputId, Scale)>,
    pub(crate) scale: Scale,
}

impl Target {
    fn scale_on(&self, output: OutputId) -> Option<Scale> {
        self.shown
            .iter()
            .find_map(|(id, scale)| (*id == output).then_some(*scale))
    }
}

/// The fractional scale protocol global.
pub(crate) fn init(display: &smithay::reexports::wayland_server::DisplayHandle) {
    smithay::wayland::fractional_scale::FractionalScaleManagerState::new::<State>(display);
}

impl smithay::wayland::fractional_scale::FractionalScaleHandler for State {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        // A client asks for the object once it has a surface; tell it the scale at once.
        self.sync_committed_surface(&surface);
    }
}
smithay::delegate_fractional_scale!(State);

fn root_of(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = compositor::get_parent(&root) {
        root = parent;
    }
    root
}

/// Sends `target` to every surface of the tree under `root`, which was last told `previous`.
pub(crate) fn send(
    root: &WlSurface,
    previous: Option<&Target>,
    target: &Target,
    outputs: &[(OutputId, floaters_core::Rect, Output)],
) {
    let fraction = target.scale.factor();
    let integer = i32::from(target.scale.units().div_ceil(120));
    // The tree walk holds each surface's data lock and passes the data in; nothing here may
    // call `with_states` again.
    with_surfaces_surface_tree(root, |surface, data| {
        for (id, _, output) in outputs {
            if let Some(scale) = target.scale_on(*id) {
                let told = previous.and_then(|previous| previous.scale_on(*id));
                if told.is_some_and(|told| told != scale) {
                    output.leave(surface);
                }
                output.enter(surface);
            } else {
                output.leave(surface);
            }
        }
        with_fractional_scale(data, |state| state.set_preferred_scale(fraction));
        compositor::send_surface_state(surface, data, integer, Transform::Normal);
    });
}

impl State {
    /// The outputs showing the tree under `root` and the scale it should draw at, or `None` for
    /// a surface the compositor doesn't show.
    fn surface_target(&self, root: &WlSurface) -> Option<Target> {
        let (shown, own) = if let Some(layer) = self
            .layers
            .iter()
            .find(|layer| layer.surface.wl_surface() == root)
        {
            (vec![layer.output], layer.output)
        } else if let Some(output) = self.session_lock.output_of(root) {
            (vec![output], output)
        } else if let Some(window) = self.window_of_root(root) {
            let shown = self.entered_outputs(window);
            if self.is_x11_surface(root) {
                // Xwayland draws at the X11 scale, which the client scale already accounts for.
                return Some(Target {
                    shown: shown.into_iter().map(|id| (id, Scale::ONE)).collect(),
                    scale: Scale::ONE,
                });
            }
            (shown, window.output())
        } else if self.is_pointer_surface(root) {
            let output = self.pointer_output()?;
            (vec![output], output)
        } else {
            return None;
        };
        Some(Target {
            shown: shown
                .into_iter()
                .map(|id| (id, self.output_scale(id)))
                .collect(),
            scale: self.output_scale(own),
        })
    }

    /// The window that owns `root`, a toplevel or popup surface.
    fn window_of_root(&self, root: &WlSurface) -> Option<&floaters_core::Window> {
        let mut owner = root.clone();
        if let Some(popup) = self.popups.find_popup(root)
            && let Ok(parent) = find_popup_root_surface(&popup)
        {
            owner = parent;
        }
        let id = self.window_id(&owner)?;
        self.policy.window(id)
    }

    /// Whether `root` is the pointer's cursor or the drag icon.
    fn is_pointer_surface(&self, root: &WlSurface) -> bool {
        matches!(&self.cursor, smithay::input::pointer::CursorImageStatus::Surface(cursor) if cursor == root)
            || self
                .drag_icon
                .as_ref()
                .is_some_and(|icon| &icon.surface == root)
    }

    /// Tells the tree of a committed `surface` its outputs and scale.
    pub(crate) fn sync_committed_surface(&mut self, surface: &WlSurface) {
        let root = root_of(surface);
        let Some(target) = self.surface_target(&root) else {
            return;
        };
        let outputs = self.layer_outputs();
        let previous = self.surface_outputs.sent.get(&root.id());
        send(&root, previous, &target, &outputs);
        self.surface_outputs.sent.insert(root.id(), target);
    }

    /// Tells every window, layer, cursor and drag icon whose outputs or scale changed since
    /// they were last told; see the module documentation.
    pub(crate) fn sync_surface_outputs(&mut self) {
        let mut roots: Vec<WlSurface> = self
            .windows
            .values()
            .map(|window| window.surface.wl_surface().clone())
            .chain(
                self.layers
                    .iter()
                    .map(|layer| layer.surface.wl_surface().clone()),
            )
            .chain(
                self.session_lock
                    .surfaces()
                    .map(|(_, surface)| surface.clone()),
            )
            .collect();
        if let smithay::input::pointer::CursorImageStatus::Surface(cursor) = &self.cursor {
            roots.push(cursor.clone());
        }
        if let Some(icon) = &self.drag_icon {
            roots.push(icon.surface.clone());
        }
        let scales: Vec<(floaters_core::WindowId, Scale)> = self
            .windows
            .keys()
            .filter_map(|id| Some((*id, self.output_scale(self.policy.window(*id)?.output()))))
            .collect();
        for (id, scale) in scales {
            if let Some(window) = self.windows.get_mut(&id) {
                window.decoration.set_scale(scale);
            }
        }
        let mut outputs = None;
        let mut live = Vec::with_capacity(roots.len());
        for root in roots {
            let Some(target) = self.surface_target(&root) else {
                continue;
            };
            live.push(root.id());
            let previous = self.surface_outputs.sent.get(&root.id());
            if previous == Some(&target) {
                continue;
            }
            let outputs = outputs.get_or_insert_with(|| self.layer_outputs());
            send(&root, previous, &target, outputs);
            self.surface_outputs.sent.insert(root.id(), target);
        }
        if self.surface_outputs.sent.len() > live.len() {
            self.surface_outputs.sent.retain(|id, _| live.contains(id));
        }
    }
}
