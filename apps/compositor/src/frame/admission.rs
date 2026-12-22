//! Bounded frame admission, without GPU resources.

/// A frame token prevents an old completion from releasing a newer submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameToken(u64);

/// One output's admission state, retaining only whether the scene changed.
///
/// A submission is admitted only when no frame is pending. Damage received during
/// a pending frame survives its completion and is rendered by the next admission.
#[derive(Debug, Default)]
pub(crate) struct FrameScheduler {
    pending: Option<FrameToken>,
    next_token: u64,
    dirty: bool,
}
impl FrameScheduler {
    /// Marks latest scene state dirty without queuing a snapshot.
    pub(crate) fn damage(&mut self) {
        self.dirty = true;
    }
    /// Whether the output needs a fresh frame once submission becomes possible.
    pub(crate) fn needs_frame(&self) -> bool {
        self.dirty
    }
    /// Reserves one submission for the latest state. Call only when its deadline is due.
    pub(crate) fn begin_frame(&mut self) -> Option<FrameToken> {
        if self.pending.is_some() || !self.needs_frame() {
            return None;
        }
        let token = FrameToken(self.next_token);
        self.next_token = self.next_token.wrapping_add(1);
        self.pending = Some(token);
        self.dirty = false;
        Some(token)
    }
    /// Completes only the matching pending submission; stale completions are ignored.
    pub(crate) fn complete(&mut self, token: FrameToken) -> bool {
        if self.pending != Some(token) {
            return false;
        }
        self.pending = None;
        true
    }
    /// Cancels a failed submission and requests a retry from current scene state.
    pub(crate) fn failed(&mut self, token: FrameToken) -> bool {
        if !self.complete(token) {
            return false;
        }
        self.dirty = true;
        true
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
        assert!(!scheduler.complete(first));
        assert!(scheduler.begin_frame().is_none());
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
        assert!(second.begin_frame().is_none());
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
