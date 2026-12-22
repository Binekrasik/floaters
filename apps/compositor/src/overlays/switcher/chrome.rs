//! Decides, per frame, whether the shell's Alt+Tab overlay matches the session being drawn.
//!
//! The shell draws the panel, cards and titles from state it received over IPC, so its buffer can
//! show a different layout than the compositor's live previews would. The buffer's metadata arrives
//! with the buffer through [`content`](super::content), and [`ChromeSync::frame`] compares it with
//! the session: the frame shows the overlay when it is current, draws the layout the buffer shows
//! while the shell catches up, and drops the overlay for a plain selection tint once the shell has
//! not committed a buffer for [`STALL_LIMIT`].
//!
//! Selection changes never wait: the frame keeps the current layout and only the highlight trails.
use std::time::{Duration, Instant};

/// How long a mapped overlay can stay behind before the frame is drawn without it. Long enough for
/// a busy shell to present, short enough that a stopped shell does not freeze the highlight.
const STALL_LIMIT: Duration = Duration::from_millis(150);

/// What the overlay's current buffer shows, as named by the shell with that buffer's commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommittedContent {
    /// [`floaters_ipc::Switcher::chrome`] of the buffer's session; `None` for an empty overlay.
    pub(crate) chrome: Option<u64>,
    /// [`floaters_ipc::Switcher::selected`] of the buffer's session.
    pub(crate) selected: Option<u64>,
    /// The card the buffer draws shrunken under a press.
    pub(crate) shrunk: Option<ShrunkCard>,
    /// When the buffer's commit was applied.
    pub(crate) at: Instant,
}

/// A card drawn smaller than its layout, around its centre.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShrunkCard {
    /// [`floaters_ipc::SwitcherCard::window`] of the card.
    pub(crate) window: u64,
    /// Size relative to the layout, in 65536ths.
    pub(crate) scale: u32,
}

/// How to draw the session on this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The overlay shows this session's layout: draw it and the current previews.
    Shown,
    /// The overlay still shows an earlier layout of this session: draw that layout with it.
    Held,
    /// No usable overlay: draw the current previews with a plain selection tint.
    Bare,
}

/// Per-session state of the wait for the shell; reset when the session ends.
#[derive(Default)]
pub(super) struct ChromeSync {
    waiting_since: Option<Instant>,
}

impl ChromeSync {
    /// Decides how to draw a frame whose session has `chrome` and `selected`, given what the
    /// overlay's buffer shows. Starts the wait when the overlay is behind and ends it when it has
    /// caught up.
    pub(super) fn frame(
        &mut self,
        content: Option<&CommittedContent>,
        chrome: u64,
        selected: u64,
        now: Instant,
    ) -> Decision {
        let chrome_current = content.is_some_and(|content| content.chrome == Some(chrome));
        let selection_current = content.is_some_and(|content| content.selected == Some(selected));
        if chrome_current && selection_current {
            self.waiting_since = None;
            return Decision::Shown;
        }
        let waiting_since = *self.waiting_since.get_or_insert(now);
        let last_progress = content.map_or(waiting_since, |content| content.at.max(waiting_since));
        if now.saturating_duration_since(last_progress) >= STALL_LIMIT {
            Decision::Bare
        } else if chrome_current {
            Decision::Shown
        } else {
            Decision::Held
        }
    }

    pub(super) fn reset(&mut self) {
        self.waiting_since = None;
    }

    /// Whether a frame must be drawn again soon to notice that the buffer caught up or stalled.
    pub(super) fn waiting(&self) -> bool {
        self.waiting_since.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presented(chrome: u64, selected: u64, at: Instant) -> CommittedContent {
        CommittedContent {
            chrome: Some(chrome),
            selected: Some(selected),
            shrunk: None,
            at,
        }
    }

    #[test]
    fn a_current_overlay_is_shown_and_needs_no_wait() {
        let mut sync = ChromeSync::default();
        let now = Instant::now();
        let report = presented(7, 1, now);
        assert_eq!(sync.frame(Some(&report), 7, 1, now), Decision::Shown);
        assert!(!sync.waiting());
    }

    #[test]
    fn a_selection_change_keeps_the_layout_and_never_holds() {
        let mut sync = ChromeSync::default();
        let now = Instant::now();
        let report = presented(7, 1, now);
        assert_eq!(sync.frame(Some(&report), 7, 2, now), Decision::Shown);
        assert!(sync.waiting());
    }

    #[test]
    fn a_layout_change_holds_until_the_shell_presents_it() {
        let mut sync = ChromeSync::default();
        let start = Instant::now();
        let old = presented(7, 1, start);
        assert_eq!(sync.frame(Some(&old), 8, 1, start), Decision::Held);
        let later = start + Duration::from_millis(40);
        let new = presented(8, 1, later);
        assert_eq!(sync.frame(Some(&new), 8, 1, later), Decision::Shown);
        assert!(!sync.waiting());
    }

    #[test]
    fn a_session_with_no_presented_chrome_holds_then_falls_back() {
        let mut sync = ChromeSync::default();
        let start = Instant::now();
        assert_eq!(sync.frame(None, 7, 1, start), Decision::Held);
        assert_eq!(
            sync.frame(
                None,
                7,
                1,
                start + STALL_LIMIT.saturating_sub(Duration::from_millis(1))
            ),
            Decision::Held
        );
        assert_eq!(sync.frame(None, 7, 1, start + STALL_LIMIT), Decision::Bare);
    }

    #[test]
    fn a_stalled_shell_stops_being_shown_and_resumes_when_it_catches_up() {
        let mut sync = ChromeSync::default();
        let start = Instant::now();
        let old = presented(7, 1, start);
        assert_eq!(sync.frame(Some(&old), 7, 2, start), Decision::Shown);
        let stalled = start + STALL_LIMIT;
        assert_eq!(sync.frame(Some(&old), 7, 2, stalled), Decision::Bare);
        let resumed = stalled + Duration::from_millis(20);
        let report = presented(7, 2, resumed);
        assert_eq!(sync.frame(Some(&report), 7, 2, resumed), Decision::Shown);
        assert!(!sync.waiting());
    }

    #[test]
    fn a_buffer_of_other_chrome_during_the_wait_extends_it() {
        let mut sync = ChromeSync::default();
        let start = Instant::now();
        let first = presented(5, 1, start);
        assert_eq!(sync.frame(Some(&first), 7, 1, start), Decision::Held);
        let at = start + STALL_LIMIT;
        let second = presented(
            6,
            1,
            start + STALL_LIMIT.saturating_sub(Duration::from_millis(1)),
        );
        assert_eq!(sync.frame(Some(&second), 7, 1, at), Decision::Held);
    }
}
