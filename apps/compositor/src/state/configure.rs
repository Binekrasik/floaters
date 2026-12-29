//! Sizes sent to clients and the acknowledgements that come back.
use super::{PolicyScene, State};
use crate::window::WindowSurface;
use floaters_core::WindowId;
use smithay::{
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Serial, Size},
    wayland::{compositor, shell::xdg::XdgToplevelSurfaceData},
};
use std::{collections::VecDeque, time::Instant};

/// The configure serial a toplevel had acknowledged when each of its not yet applied commits
/// arrived, oldest first. Smithay hands an applied commit the latest acknowledged state, so a
/// commit held by a blocker would otherwise look like it answers a later configure.
#[derive(Default)]
struct CommitAckSerials(std::cell::RefCell<VecDeque<Option<Serial>>>);

/// Client sizes a toplevel was configured with, to recognize frames drawn for a superseded size.
#[derive(Default)]
pub(super) struct SentSizes {
    /// The newest size-changing configure.
    latest: std::cell::Cell<Option<ClientSize>>,
    /// Whether the client has committed `latest`.
    fulfilled: std::cell::Cell<bool>,
    /// The configure `latest` replaced before the client committed it: a frame for it may still
    /// be in flight. Clears once the client commits `latest`.
    superseded: std::cell::Cell<Option<ClientSize>>,
}
type ClientSize = Size<i32, Logical>;
impl SentSizes {
    fn sent(&self, size: Option<ClientSize>, committed: ClientSize) {
        if self.latest.get() == size {
            return;
        }
        let unfulfilled = (!self.fulfilled.get()).then(|| self.latest.get()).flatten();
        self.superseded.set(unfulfilled);
        self.latest.set(size);
        self.fulfilled.set(size == Some(committed));
    }
    /// Records a commit of `size` and returns whether it is a frame for a superseded configure.
    pub(super) fn is_stale(&self, size: ClientSize) -> bool {
        if self.latest.get() == Some(size) {
            self.fulfilled.set(true);
            self.superseded.set(None);
            return false;
        }
        self.superseded.get() == Some(size)
    }
}

/// Commits a toplevel may queue behind blockers; older records are dropped past this.
const MAX_QUEUED_COMMITS: usize = 32;

/// Records the acknowledged configure serial for a commit as the client sends it.
pub(super) fn record_commit_ack_serial(surface: &WlSurface) {
    compositor::with_states(surface, |states| {
        let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() else {
            return;
        };
        let serial = data
            .lock()
            .ok()
            .and_then(|attributes| attributes.configure_serial);
        states.data_map.insert_if_missing(CommitAckSerials::default);
        if let Some(queue) = states.data_map.get::<CommitAckSerials>() {
            let mut queue = queue.0.borrow_mut();
            if queue.len() == MAX_QUEUED_COMMITS {
                queue.pop_front();
            }
            queue.push_back(serial);
        }
    });
}

/// Takes the serial [`record_commit_ack_serial`] recorded for the commit being applied.
#[expect(
    clippy::option_option,
    reason = "None means no record; Some(None) means the commit preceded every acknowledgement"
)]
pub(super) fn take_commit_ack_serial(surface: &WlSurface) -> Option<Option<Serial>> {
    compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<CommitAckSerials>()
            .and_then(|queue| queue.0.borrow_mut().pop_front())
    })
}

impl State {
    /// Has the remaining windows arranged after one was removed, at the latest at the end of this
    /// turn of the event loop. A program that ends takes all its windows along at once, and
    /// arranging the others after each one would block the loop for a second with a thousand.
    pub(crate) fn outdate_layout(&mut self) {
        if !std::mem::replace(&mut self.layout_outdated, true) {
            self.handle.insert_idle(Self::settle_layout);
        }
    }
    /// Arranges the windows if any were removed since the last time.
    pub(crate) fn settle_layout(&mut self) {
        if self.layout_outdated {
            self.configure_windows();
        }
    }
    pub(crate) fn configure_windows(&mut self) {
        self.layout_outdated = false;
        self.scene_changed();
        self.show_desktop.sync(&self.policy);
        if self.popup_workspace != self.policy.workspace() {
            self.popup_workspace = self.policy.workspace();
            self.close_shell_popups();
        }
        self.refresh_switcher();
        self.sync_x11_layout();
        self.publish_x11_work_areas();
        if let Some(config) = &self.config {
            for managed in self.windows.values_mut() {
                managed
                    .decoration
                    .configure(config.active().decorations.clone());
            }
        }
        self.sync_animations();
        self.sync_overview();
        self.schedule_vacated_workspace();
        self.refresh_recovery_prompt(Instant::now());
        self.reconcile_focus();
        for id in self.windows.keys() {
            self.configure_window(*id);
        }
        let scenes: Vec<_> = self
            .output_areas()
            .into_iter()
            .map(|(output, area)| PolicyScene::new(&self.policy, output, area))
            .collect();
        for scene in &scenes {
            if !self.output_scenes.contains(scene) {
                self.request_output_frame(scene.output, true);
            }
        }
        self.output_scenes = scenes;
        self.sync_x11_stacking();
        self.sync_pointer_constraint();
        self.update_pointer_cursor();
        self.mark_ipc_dirty();
    }
    pub(crate) fn configure_window(&self, id: WindowId) {
        let Some(managed) = self.windows.get(&id) else {
            return;
        };
        let Some(window) = self.policy.window(managed.id) else {
            return;
        };
        let geometry = window.geometry();
        let title_height = crate::scene::title_height(&managed.surface, window.placement());
        let WindowSurface::Wayland(surface) = &managed.surface else {
            self.configure_x11_window(id);
            return;
        };
        let client_sized = crate::window::initial_state::client_sizes_window(window);
        surface.with_pending_state(|pending| {
            if matches!(window.placement(), floaters_core::Placement::Fullscreen) {
                pending.states.set(xdg_toplevel::State::Fullscreen);
            } else {
                pending.states.unset(xdg_toplevel::State::Fullscreen);
            }
            let size = (
                i32::try_from(geometry.width()).expect("validated policy width"),
                i32::try_from(geometry.height())
                    .expect("validated policy height")
                    .saturating_sub(title_height)
                    .max(1),
            );
            pending.size = (!client_sized).then_some(size.into());
            if self.policy.focused() == Some(managed.id) {
                pending.states.set(xdg_toplevel::State::Activated);
            } else {
                pending.states.unset(xdg_toplevel::State::Activated);
            }
            if matches!(window.placement(), floaters_core::Placement::Maximized) {
                pending.states.set(xdg_toplevel::State::Maximized);
            } else {
                pending.states.unset(xdg_toplevel::State::Maximized);
            }
            // Every edge of a half or quarter meets the work area's border or the next tile, so
            // clients square off all corners and drop their shadows. Smithay strips these
            // states for clients older than xdg_wm_base version 2.
            let snapped = matches!(window.placement(), floaters_core::Placement::Snapped(_));
            for edge in [
                xdg_toplevel::State::TiledLeft,
                xdg_toplevel::State::TiledRight,
                xdg_toplevel::State::TiledTop,
                xdg_toplevel::State::TiledBottom,
            ] {
                if snapped {
                    pending.states.set(edge);
                } else {
                    pending.states.unset(edge);
                }
            }
        });
        if surface.send_pending_configure().is_some() {
            let size = surface.with_pending_state(|pending| pending.size);
            let committed = crate::scene::surface_geometry(surface.wl_surface()).size;
            compositor::with_states(surface.wl_surface(), |states| {
                states.data_map.insert_if_missing(SentSizes::default);
                if let Some(sizes) = states.data_map.get::<SentSizes>() {
                    sizes.sent(size, committed);
                }
            });
        }
    }
    pub(crate) fn configure_interaction(
        &mut self,
        id: WindowId,
        old_output: floaters_core::OutputId,
    ) {
        self.configure_interaction_with(id, old_output, None);
    }
    /// Applies an interactive geometry change. `moved_from` is the window's previous geometry
    /// when only its position changed; `None` means its size or state changed too.
    pub(crate) fn configure_interaction_with(
        &mut self,
        id: WindowId,
        old_output: floaters_core::OutputId,
        moved_from: Option<floaters_core::Rect>,
    ) {
        self.scene_changed();
        let window = self.policy.window(id);
        let new_output = window.map(floaters_core::Window::output);
        let new_geometry = window.map(floaters_core::Window::geometry);
        let output_changed = new_output != Some(old_output);
        let fast = moved_from.is_some() && !output_changed;
        if fast {
            self.sync_interactive_animation(id);
        } else {
            self.sync_animations();
        }
        let needs_configure = !fast
            || self
                .windows
                .get(&id)
                .is_some_and(|w| matches!(w.surface, WindowSurface::X11 { .. }));
        if needs_configure {
            self.configure_window(id);
        }
        // A window spanning outputs shows on outputs besides its own; repaint each one that its
        // old or new geometry reaches so none keeps a stale copy.
        let schedule = |output: floaters_core::OutputId, area: Option<floaters_core::Rect>| {
            output == old_output
                || Some(output) == new_output
                || area.is_some_and(|area| {
                    [moved_from, new_geometry]
                        .into_iter()
                        .flatten()
                        .any(|rect| crate::scene::reaches(rect, area))
                })
        };
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                if schedule(output.id, output.mapping().map(|mapping| mapping.area)) {
                    output.schedule.request();
                }
            }
        }
        if let Some(headless) = &mut self.headless {
            for output in &mut headless.outputs {
                if schedule(output.id, output.area()) {
                    output.schedule.request();
                }
            }
        }
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
        if output_changed {
            self.mark_ipc_dirty();
        }
    }
}
