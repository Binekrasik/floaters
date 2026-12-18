//! Tells the window policy which windows are dialogs of others, from `xdg_toplevel.set_parent` and
//! `WM_TRANSIENT_FOR`.

use crate::{protocol::State, window::WindowSurface};
use floaters_core::WindowId;

impl State {
    /// Applies the parents that concern a window that has just mapped: its own, and its place as
    /// the parent of windows that mapped before it.
    pub(crate) fn adopt_window(&mut self, id: WindowId) {
        self.sync_parent(id);
        let children: Vec<_> = self
            .windows
            .keys()
            .copied()
            .filter(|child| self.client_parent(*child) == Some(id))
            .collect();
        for child in children {
            self.sync_parent(child);
        }
    }

    /// Brings the parent of `id` in line with the one its client set. An unmapped parent counts as
    /// none.
    pub(crate) fn sync_parent(&mut self, id: WindowId) {
        let parent = self.client_parent(id);
        if let Err(error) = self.policy.set_parent(id, parent) {
            tracing::debug!(?error, "ignore the parent a client set");
        }
    }

    fn client_parent(&self, id: WindowId) -> Option<WindowId> {
        match &self.windows.get(&id)?.surface {
            WindowSurface::Wayland(toplevel) => self.window_id(&toplevel.parent()?),
            WindowSurface::X11 { window, .. } => {
                let parent = window.is_transient_for()?;
                self.windows
                    .values()
                    .find(|managed| {
                        matches!(&managed.surface, WindowSurface::X11 { window, .. } if window.window_id() == parent)
                    })
                    .map(|managed| managed.id)
            }
        }
    }
}
