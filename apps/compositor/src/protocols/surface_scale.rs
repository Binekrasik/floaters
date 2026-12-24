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
//! A commit updates its own tree, which covers new subsurfaces and popups. After each frame,
//! [`State::sync_surface_outputs`] compares every window, layer, cursor and drag icon with what
//! it last received and walks only trees whose outputs or scale changed, so a window dragged to
//! another output or an output whose scale changed is told without waiting for a commit. It does
//! so only after [`State::scene_changed`] or a moved client pointer image, which is what every
//! change to the set of surfaces, to where they are and to the outputs ends in.
//!
//! A surface leaves and enters an output again when that output's scale changes. The `JetBrains`
//! Runtime picks the size of a window's buffers only when the window enters an output, so without
//! the new `enter` it keeps the old buffers and draws at the new scale into a corner of them.
use crate::{config::schema::Scale, state::State};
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
        let root = root_of(&surface);
        if let Some(target) = self.surface_target(&root) {
            self.tell_tree(&root, target);
        }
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
            return Some(self.window_target(window, self.is_x11_surface(root)));
        } else if self.is_pointer_surface(root) {
            let output = self.pointer_output()?;
            (vec![output], output)
        } else {
            return None;
        };
        Some(self.target_on(shown, own))
    }

    /// A tree that belongs to output `own` and shows on `shown`.
    fn target_on(&self, shown: Vec<OutputId>, own: OutputId) -> Target {
        Target {
            shown: shown
                .into_iter()
                .map(|id| (id, self.output_scale(id)))
                .collect(),
            scale: self.output_scale(own),
        }
    }

    fn window_target(&self, window: &floaters_core::Window, x11: bool) -> Target {
        let shown = self.entered_outputs(window);
        if x11 {
            // Xwayland draws at the X11 scale, which the client scale already accounts for.
            return Target {
                shown: shown.into_iter().map(|id| (id, Scale::ONE)).collect(),
                scale: Scale::ONE,
            };
        }
        self.target_on(shown, window.output())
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

    /// Tells the tree of a committed `surface` its outputs and scale, unless it is a root whose
    /// tree was told already. New subsurfaces commit themselves, so their commit tells them.
    /// `root` is the root of the tree and `window` the window it is the content of, if any.
    pub(crate) fn sync_committed_surface(
        &mut self,
        surface: &WlSurface,
        root: &WlSurface,
        window: Option<floaters_core::WindowId>,
    ) {
        let target = match window.and_then(|id| Some((self.policy.window(id)?, &self.windows[&id])))
        {
            Some((window, managed)) => Some(self.window_target(window, managed.is_x11())),
            None => self.surface_target(root),
        };
        let Some(target) = target else {
            return;
        };
        if root == surface && self.surface_outputs.sent.get(&root.id()) == Some(&target) {
            return;
        }
        self.tell_tree(root, target);
    }

    fn tell_tree(&mut self, root: &WlSurface, target: Target) {
        let outputs = self.layer_outputs();
        let previous = self.surface_outputs.sent.get(&root.id());
        send(root, previous, &target, &outputs);
        self.surface_outputs.sent.insert(root.id(), target);
    }

    /// Makes window decorations draw at the scale of the output their window belongs to.
    pub(crate) fn sync_decoration_scales(&mut self) {
        let mut windows = std::mem::take(&mut self.windows);
        for (id, managed) in &mut windows {
            if let Some(window) = self.policy.window(*id) {
                managed
                    .decoration
                    .set_scale(self.output_scale(window.output()));
            }
        }
        self.windows = windows;
    }

    /// The outputs and scale of every window, layer, lock surface, cursor and drag icon.
    fn surface_targets(&self) -> Vec<(WlSurface, Target)> {
        // Windows and layers are most of the roots, and need no search for who owns the surface.
        let mut targets = Vec::with_capacity(self.windows.len() + self.layers.len());
        for managed in self.windows.values() {
            let Some(window) = self.policy.window(managed.id) else {
                continue;
            };
            targets.push((
                managed.surface.wl_surface().clone(),
                self.window_target(window, managed.is_x11()),
            ));
        }
        for layer in &self.layers {
            targets.push((
                layer.surface.wl_surface().clone(),
                self.target_on(vec![layer.output], layer.output),
            ));
        }
        let mut others: Vec<WlSurface> = self
            .session_lock
            .surfaces()
            .map(|(_, surface)| surface.clone())
            .collect();
        if let smithay::input::pointer::CursorImageStatus::Surface(cursor) = &self.cursor {
            others.push(cursor.clone());
        }
        if let Some(icon) = &self.drag_icon {
            others.push(icon.surface.clone());
        }
        for root in others {
            if let Some(target) = self.surface_target(&root) {
                targets.push((root, target));
            }
        }
        targets
    }

    /// Tells every window, layer, cursor and drag icon whose outputs or scale changed since
    /// they were last told; see the module documentation.
    pub(crate) fn sync_surface_outputs(&mut self) {
        if !std::mem::take(&mut self.surface_outputs_dirty) {
            debug_assert!(
                self.surface_targets().iter().all(|(root, target)| self
                    .surface_outputs
                    .sent
                    .get(&root.id())
                    == Some(target)),
                "a change to the surfaces' outputs must mark them dirty"
            );
            return;
        }
        let targets = self.surface_targets();
        let mut outputs = None;
        let mut live = Vec::with_capacity(targets.len());
        for (root, target) in targets {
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
