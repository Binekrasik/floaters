//! Where one output draws the windows of the workspaces in view.
use super::geometry::{overlaps, shows_on};
use crate::{
    animation::{VisualRect, WorkspaceSlide},
    overlays::overview::Overview,
};
use floaters_core::{OutputId, Placement, Rect, Window, WindowManager, WorkspaceId};
use std::time::Instant;

/// One output's view of the row of workspaces, on the desktop or in the overview.
///
/// Each output slides on its own: a workspace moves by the output's width, and a window that
/// reaches onto a neighbouring output slides there with what that output shows.
pub(crate) struct Stage<'a> {
    policy: &'a WindowManager,
    slide: &'a WorkspaceSlide,
    overview: &'a Overview,
    output: OutputId,
    /// Width of the output in logical pixels.
    width: f64,
    /// How far the overview is open, from 0 to 1.
    pub(super) progress: f64,
    pub(crate) now: Instant,
}
impl<'a> Stage<'a> {
    pub(crate) fn new(
        policy: &'a WindowManager,
        slide: &'a WorkspaceSlide,
        overview: &'a Overview,
        output: OutputId,
        now: Instant,
    ) -> Self {
        Self {
            policy,
            slide,
            overview,
            output,
            width: policy
                .output_bounds(output)
                .map_or(0.0, |bounds| f64::from(bounds.width())),
            progress: overview.progress(now),
            now,
        }
    }
    /// How far to the right of their place the windows of `workspace` are, in whole logical
    /// pixels, or `None` while the workspace is out of view.
    pub(crate) fn shift(&self, workspace: WorkspaceId) -> Option<f64> {
        Some((self.slide.displacement(workspace, self.now)? * self.width).round())
    }
    /// Where to draw something of `workspace` with `placement` that the desktop shows at `visual`
    /// on the output `assigned`, or `None` when this output doesn't show it.
    pub(crate) fn place(
        &self,
        workspace: WorkspaceId,
        assigned: OutputId,
        placement: Placement,
        visual: VisualRect,
    ) -> Option<VisualRect> {
        let shift = self.shift(workspace)?;
        shows_on(self.policy, assigned, placement, visual, self.output).then_some(VisualRect {
            x: visual.x + shift,
            ..visual
        })
    }
    /// Where to draw `window`, whose place on the desktop is `rest` and which its transitions
    /// draw at `visual`, or `None` when this output doesn't show it.
    pub(crate) fn place_window(
        &self,
        window: &Window,
        rest: Rect,
        visual: VisualRect,
    ) -> Option<VisualRect> {
        self.policy.output_bounds(window.output())?;
        let visual = if self.progress > 0.0 {
            return self.place_in_overview(window, rest, visual);
        } else if window.minimized() {
            return None;
        } else {
            visual
        };
        self.place(
            window.workspace(),
            window.output(),
            window.placement(),
            visual,
        )
    }
    /// Like [`Self::place_window`], in the overview. A window's card only shows on its own output,
    /// however far the view over the cards moved it, and one out of view isn't drawn at all. The one
    /// that is carried shows on all outputs.
    fn place_in_overview(
        &self,
        window: &Window,
        rest: Rect,
        visual: VisualRect,
    ) -> Option<VisualRect> {
        let own = window.output() == self.output;
        if self.overview.in_hand() != Some(window.id()) {
            if !own && self.progress >= 1.0 {
                return None;
            }
            // On its way to the card it leaves an output that it reached onto from another one.
            self.place(
                window.workspace(),
                window.output(),
                window.placement(),
                visual,
            )?;
        }
        let shift = self.shift(window.workspace())?;
        let placed = self
            .overview
            .place(window, rest, visual, self.progress, self.now);
        let placed = VisualRect {
            x: placed.x + shift,
            ..placed
        };
        let bounds = VisualRect::from(self.policy.output_bounds(self.output)?);
        overlaps(placed, bounds, window.placement()).then_some(placed)
    }
}
