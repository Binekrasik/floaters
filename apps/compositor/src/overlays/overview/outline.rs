//! The outline of the current workspace in the strips, and the order in which it and workspaces
//! that come or go move.
//!
//! The outline goes along with the view over the workspaces. It waits for a new workspace to
//! settle in the strip before it moves there, though, and then catches up with the view. The other
//! way around, a workspace that is gone keeps its place until the outline has left it.
use super::Overview;
use crate::{
    animation::{Glide, WORKSPACE_SWITCH_DURATION},
    config::schema::Animations,
};
use floaters_core::{WindowManager, WorkspaceId};
use std::time::Instant;

/// Where the outline is, in workspaces to the right of the one it belongs to. The view's own
/// offset from there is passed in as `view`.
#[derive(Default)]
pub(super) struct Outline {
    /// The workspace it is on, or moves to.
    workspace: WorkspaceId,
    /// Where it waits for that workspace to settle.
    waits_at: Option<f64>,
    /// How far it is from where the view is.
    lag: Glide,
}
impl Outline {
    /// An outline at rest around `workspace`.
    pub(super) fn around(workspace: WorkspaceId) -> Self {
        Self {
            workspace,
            ..Self::default()
        }
    }
    pub(super) fn offset(&self, view: f64, now: Instant) -> f64 {
        self.waits_at.unwrap_or_else(|| view + self.lag.sample(now))
    }
    pub(super) fn is_gliding(&self, now: Instant) -> bool {
        self.lag.is_gliding(now)
    }
    fn catch_up_from(&mut self, offset: f64, view: f64, settings: &Animations, now: Instant) {
        self.waits_at = None;
        self.lag.set(offset - view);
        self.lag
            .glide(0.0, WORKSPACE_SWITCH_DURATION, settings, now);
    }
}

impl Overview {
    /// Sends the outline to the current workspace of `policy` when that changed, after the strips
    /// and the view, which is now `view` workspaces from there, have followed it.
    pub(super) fn sync_outline(
        &mut self,
        policy: &WindowManager,
        view: f64,
        settings: &Animations,
        now: Instant,
    ) {
        let current = policy.workspace();
        let old = std::mem::replace(&mut self.outline.workspace, current);
        if old == current {
            return;
        }
        let waited_at = self.outline.waits_at.and_then(|offset| {
            Some(self.place_in_row(old)? + offset - self.place_in_row(current)?)
        });
        let offset = waited_at.unwrap_or_else(|| view + self.outline.lag.sample(now));
        if self.is_settling(current, now) {
            self.outline.waits_at = Some(offset);
        } else if self.outline.waits_at.is_some() {
            self.outline.catch_up_from(offset, view, settings, now);
        }
    }

    /// Takes the next step once the last one is done: moves a waiting outline to a workspace that
    /// has settled, and lets workspaces that are gone leave when the outline rests.
    pub(super) fn sequence_outline(
        &mut self,
        policy: &WindowManager,
        view: f64,
        settings: &Animations,
        now: Instant,
    ) {
        if let Some(offset) = self.outline.waits_at
            && !self.is_settling(self.outline.workspace, now)
        {
            self.outline.catch_up_from(offset, view, settings, now);
        }
        let rests = self.outline.waits_at.is_none()
            && !self.outline.is_gliding(now)
            && view.abs() < f64::EPSILON;
        if rests {
            self.let_gone_workspaces_leave(policy, settings, now);
        }
    }
}
