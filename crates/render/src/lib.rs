//! Bounded frame admission, without GPU resources.

/// A frame token prevents an old completion from releasing a newer submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameToken(u64);
/// One output's admission state, retaining only the latest scene revision.
///
/// A submission is admitted only when no frame is pending. Damage received during
/// a pending frame survives its completion and is rendered by the next admission.
#[derive(Debug, Default)]
pub struct FrameScheduler {
    revision: u64,
    submitted_revision: u64,
    pending: Option<FrameToken>,
    next_token: u64,
    dirty: bool,
    animating: bool,
}
impl FrameScheduler {
    /// Marks latest scene state dirty without queuing a snapshot.
    pub fn damage(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.dirty = true;
    }
    /// Enables or disables continuous sampling while an effect is running.
    pub fn set_animating(&mut self, animating: bool) {
        self.animating = animating;
    }
    /// Whether the output needs a fresh frame once submission becomes possible.
    pub fn needs_frame(&self) -> bool {
        self.dirty || self.animating
    }
    /// Whether a GPU or presentation completion is outstanding.
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }
    /// Reserves one submission for the latest state. Call only when its deadline is due.
    pub fn begin_frame(&mut self) -> Option<FrameToken> {
        if self.pending.is_some() || !self.needs_frame() {
            return None;
        }
        let token = FrameToken(self.next_token);
        self.next_token = self.next_token.wrapping_add(1);
        self.pending = Some(token);
        self.submitted_revision = self.revision;
        self.dirty = false;
        Some(token)
    }
    /// Completes only the matching pending submission; stale completions are ignored.
    pub fn complete(&mut self, token: FrameToken) -> bool {
        if self.pending != Some(token) {
            return false;
        }
        self.pending = None;
        true
    }
    /// Cancels a failed submission and requests a retry from current scene state.
    pub fn failed(&mut self, token: FrameToken) -> bool {
        if !self.complete(token) {
            return false;
        }
        self.dirty = true;
        true
    }
    /// Latest scene revision observed by the last admitted frame.
    pub fn submitted_revision(&self) -> u64 {
        self.submitted_revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn damage_during_pending_frame_survives_and_no_fifo_accumulates() {
        let mut scheduler = FrameScheduler::default();
        scheduler.damage();
        let first = scheduler.begin_frame().unwrap();
        for _ in 0..1000 {
            scheduler.damage();
            assert!(scheduler.begin_frame().is_none());
        }
        assert!(scheduler.complete(first));
        let latest = scheduler.begin_frame().unwrap();
        assert_eq!(scheduler.submitted_revision(), 1001);
        assert!(!scheduler.complete(first));
        assert!(scheduler.pending());
        assert!(scheduler.complete(latest));
        assert!(!scheduler.needs_frame());
    }
    #[test]
    fn output_admission_and_failure_are_independent() {
        let mut first = FrameScheduler::default();
        let mut second = FrameScheduler::default();
        first.damage();
        second.damage();
        let pending = first.begin_frame().unwrap();
        let other = second.begin_frame().unwrap();
        assert!(first.failed(pending));
        assert!(first.begin_frame().is_some());
        assert!(!first.failed(pending));
        assert!(second.pending());
        assert!(second.complete(other));
        assert!(!second.needs_frame());
    }
    #[test]
    fn failed_submission_keeps_output_dirty() {
        let mut s = FrameScheduler::default();
        s.damage();
        let token = s.begin_frame().unwrap();
        assert!(s.failed(token));
        assert!(s.begin_frame().is_some());
    }
}
