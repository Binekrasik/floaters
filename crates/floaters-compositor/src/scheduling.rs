//! Presentation admission and deadlines are independent per output; idle outputs have no deadline.
use floaters_render::{FrameScheduler, FrameToken};
use std::time::Duration;

/// Restores the calling thread's nice level when its event loop exits.
pub(crate) struct CpuPriority {
    previous: i32,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Call after creating workers and the shell, so application children keep their ordinary CPU priority.
pub(crate) fn prioritize_event_loop() -> Option<CpuPriority> {
    use smithay::reexports::rustix::process::{getpriority_process, setpriority_process};

    let previous = match getpriority_process(None) {
        Ok(previous) => previous,
        Err(error) => {
            tracing::warn!(?error, "read compositor CPU priority");
            return None;
        }
    };
    let target = previous.min(-10);
    if let Err(error) = setpriority_process(None, target) {
        tracing::warn!(
            ?error,
            nice = previous,
            "compositor CPU priority unchanged; raising it requires RLIMIT_NICE or CAP_SYS_NICE"
        );
        return None;
    }
    tracing::info!(nice = target, "compositor event-loop CPU scheduling");
    Some(CpuPriority {
        previous,
        _thread: std::marker::PhantomData,
    })
}

impl Drop for CpuPriority {
    fn drop(&mut self) {
        if let Err(error) =
            smithay::reexports::rustix::process::setpriority_process(None, self.previous)
        {
            tracing::warn!(?error, "restore compositor CPU priority");
        }
    }
}

pub(crate) struct Schedule {
    scheduler: FrameScheduler,
    pending: Option<FrameToken>,
    cursor_pending: bool,
    cursor_dirty: bool,
    presentation: Option<Duration>,
    interval: Duration,
    render_budget: Duration,
    retry: Duration,
    capacity_blocked: bool,
}
impl Default for Schedule {
    fn default() -> Self {
        Self {
            scheduler: FrameScheduler::default(),
            pending: None,
            cursor_pending: false,
            cursor_dirty: false,
            presentation: None,
            interval: Duration::from_nanos(16_666_667),
            render_budget: Duration::from_millis(2),
            retry: Duration::ZERO,
            capacity_blocked: false,
        }
    }
}
impl Schedule {
    pub(crate) fn target(&self, now: Duration) -> Option<Duration> {
        let previous = self.presentation?;
        let elapsed = now.saturating_sub(previous);
        let intervals =
            u32::try_from(elapsed.as_nanos() / self.interval.as_nanos()).unwrap_or(u32::MAX);
        Some(previous.saturating_add(self.interval.saturating_mul(intervals.saturating_add(1))))
    }
    pub(crate) fn missed_refresh(&mut self) {
        self.ready(self.render_budget.saturating_add(self.interval / 4));
    }
    pub(crate) fn request(&mut self) {
        self.scheduler.damage();
    }
    pub(crate) fn request_cursor(&mut self) {
        self.cursor_dirty = true;
    }
    pub(crate) fn cursor_dirty(&self) -> bool {
        self.cursor_dirty
    }
    pub(crate) fn cursor_updated(&mut self) {
        self.cursor_dirty = false;
    }
    pub(crate) fn cursor_submitted(&mut self) {
        self.cursor_dirty = false;
        self.cursor_pending = true;
    }
    pub(crate) fn wait_for_capacity(&mut self) {
        self.capacity_blocked = true;
    }
    pub(crate) fn capacity_available(&mut self) {
        self.capacity_blocked = false;
    }
    pub(crate) fn deadline(&self, now: Duration) -> Option<Duration> {
        self.requested_deadline(now)
            .map(|deadline| deadline.max(self.retry))
    }
    fn requested_deadline(&self, now: Duration) -> Option<Duration> {
        if self.capacity_blocked
            || self.pending()
            || (!self.cursor_dirty && !self.scheduler.needs_frame())
        {
            return None;
        }
        // Cursor flips occupy the next vblank too; keep its slot available until the desktop render deadline.
        if self.cursor_dirty
            && !self.scheduler.needs_frame()
            && self
                .presentation
                .is_some_and(|previous| previous.saturating_add(self.interval) <= now)
        {
            let target = self.target(now).expect("known refresh phase");
            return Some(floaters_render::render_deadline(
                target.saturating_sub(self.interval),
                self.interval,
                self.render_budget
                    .saturating_add(Duration::from_micros(750)),
            ));
        }
        Some(self.refresh_deadline(now))
    }
    pub(crate) fn desktop_due(&self, now: Duration) -> bool {
        self.scheduler.needs_frame() && self.can_render(now)
    }
    fn refresh_deadline(&self, now: Duration) -> Duration {
        let Some(presentation) = self.presentation else {
            return now;
        };
        let next = presentation.saturating_add(self.interval);
        if next <= now {
            return now;
        }
        floaters_render::render_deadline(
            presentation,
            self.interval,
            self.render_budget
                .saturating_add(Duration::from_micros(750)),
        )
    }
    pub(crate) fn can_render(&self, now: Duration) -> bool {
        self.deadline(now).is_some_and(|deadline| deadline <= now)
    }
    pub(crate) fn submitted(&mut self, render_duration: Duration) {
        self.pending = self.scheduler.begin_frame();
        self.cursor_dirty = false;
        self.ready(render_duration);
    }
    pub(crate) fn empty(&mut self, now: Duration, render_duration: Duration) {
        self.submitted(render_duration);
        self.completed(None, None);
        self.retry = now.saturating_add(self.interval);
    }
    pub(crate) fn ready(&mut self, duration: Duration) {
        // Increase promptly on slow readiness; decay gradually so one cheap frame cannot hide contention.
        self.render_budget = if duration > self.render_budget {
            duration
        } else {
            self.render_budget
                .saturating_mul(7)
                .saturating_add(duration)
                / 8
        };
        self.render_budget = self
            .render_budget
            .clamp(Duration::from_micros(100), self.interval);
    }
    pub(crate) fn pending(&self) -> bool {
        self.pending.is_some() || self.cursor_pending
    }
    pub(crate) fn completed(&mut self, presentation: Option<Duration>, refresh: Option<Duration>) {
        self.cursor_pending = false;
        if let Some(token) = self.pending.take() {
            self.scheduler.complete(token);
        }
        if let Some(presentation) = presentation.filter(|timestamp| {
            !timestamp.is_zero()
                && self
                    .presentation
                    .is_none_or(|previous| *timestamp >= previous)
        }) {
            self.presentation = Some(presentation);
        }
        if let Some(refresh) = refresh.filter(|refresh| !refresh.is_zero()) {
            self.interval = refresh;
        }
    }
    pub(crate) fn reset(&mut self) {
        self.cursor_pending = false;
        self.cursor_dirty = true;
        if let Some(token) = self.pending.take() {
            self.scheduler.failed(token);
        }
        self.presentation = None;
        self.retry = Duration::ZERO;
        self.capacity_blocked = false;
        self.request();
    }
    pub(crate) fn resume(&mut self) {
        // An outstanding KMS flip still owns its completion event across session activation.
        self.presentation = None;
        self.retry = Duration::ZERO;
        self.capacity_blocked = false;
        self.cursor_dirty = true;
        self.request();
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_frames_keep_callbacks_refresh_paced_after_long_idle() {
        let mut schedule = Schedule::default();
        let now = Duration::from_secs(10);
        schedule.completed(Some(Duration::from_secs(1)), None);
        schedule.request();
        assert!(schedule.can_render(now));
        schedule.empty(now, Duration::from_micros(100));
        for _ in 0..1000 {
            schedule.request();
            assert!(!schedule.can_render(now));
        }
        assert_eq!(schedule.presentation, Some(Duration::from_secs(1)));
        assert!(schedule.can_render(now + schedule.interval));
    }

    #[test]
    fn resume_preserves_flip_ownership_until_its_completion() {
        for completed_while_paused in [false, true] {
            let mut schedule = Schedule::default();
            schedule.request();
            schedule.submitted(Duration::from_millis(1));
            if completed_while_paused {
                schedule.completed(Some(Duration::from_secs(1)), None);
            }
            schedule.resume();
            assert_eq!(schedule.pending(), !completed_while_paused);
            if !completed_while_paused {
                assert!(!schedule.can_render(Duration::from_secs(2)));
                schedule.completed(Some(Duration::from_secs(2)), None);
            }
            let deadline = schedule.deadline(Duration::from_secs(2)).unwrap();
            assert!(schedule.desktop_due(deadline));
        }
    }

    #[test]
    fn mixed_refresh_outputs_keep_independent_deadlines_and_pending_frames() {
        let mut fast = Schedule::default();
        let mut slow = Schedule::default();
        let presentation = Duration::from_secs(1);
        for (schedule, refresh_millihertz) in [(&mut fast, 144_000), (&mut slow, 75_000)] {
            schedule.request();
            schedule.submitted(Duration::from_millis(1));
            schedule.completed(
                Some(presentation),
                Some(Duration::from_nanos(1_000_000_000_000 / refresh_millihertz)),
            );
            schedule.request();
        }

        let fast_deadline = fast.deadline(presentation).unwrap();
        let slow_deadline = slow.deadline(presentation).unwrap();
        assert!(fast_deadline < slow_deadline);
        assert!(fast.can_render(fast_deadline));
        assert!(!slow.can_render(fast_deadline));

        assert!(slow.can_render(slow_deadline));
        slow.submitted(Duration::from_millis(1));
        assert!(slow.pending());
        assert!(fast.can_render(slow_deadline));
        fast.submitted(Duration::from_millis(1));
        assert!(fast.pending());
        assert!(slow.pending());
    }

    #[test]
    fn cursor_damage_survives_a_completion_with_an_earlier_display_timestamp() {
        let mut schedule = Schedule::default();
        let submitted = Duration::from_secs(10);
        schedule.request();
        schedule.submitted(Duration::from_millis(1));
        schedule.request();
        assert!(!schedule.can_render(submitted));

        let display_timestamp = Some(Duration::from_millis(9999));
        assert!(schedule.pending());
        schedule.completed(display_timestamp, None);
        assert!(!schedule.pending());
        let deadline = schedule
            .deadline(submitted)
            .expect("cursor damage still needs a frame");
        assert!(schedule.can_render(deadline));
    }

    #[test]
    fn deadlines_stop_when_idle_and_reset_cancels_pending_frames() {
        let mut schedule = Schedule::default();
        assert_eq!(schedule.deadline(Duration::ZERO), None);
        schedule.request();
        assert!(schedule.can_render(Duration::ZERO));
        schedule.submitted(Duration::from_millis(1));
        assert!(schedule.pending());
        schedule.completed(
            Some(Duration::from_millis(16)),
            Some(Duration::from_millis(16)),
        );
        assert!(!schedule.pending());
        assert_eq!(schedule.deadline(Duration::from_millis(17)), None);
        schedule.request();
        assert!(!schedule.can_render(Duration::from_millis(17)));
        assert!(schedule.can_render(Duration::from_millis(32)));
        schedule.reset();
        assert!(!schedule.pending());
        assert!(schedule.can_render(Duration::from_millis(17)));
    }

    #[test]
    fn missing_or_repeated_display_timestamps_do_not_block_completion() {
        for timestamp in [None, Some(Duration::ZERO), Some(Duration::from_millis(16))] {
            let mut schedule = Schedule::default();
            schedule.request();
            schedule.submitted(Duration::from_millis(1));
            schedule.completed(Some(Duration::from_millis(16)), None);
            schedule.request();
            schedule.submitted(Duration::from_millis(1));
            schedule.request();
            schedule.completed(timestamp, None);

            assert!(!schedule.pending());
            assert!(schedule.can_render(Duration::from_millis(40)));
            assert_eq!(schedule.presentation, Some(Duration::from_millis(16)));
        }
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::*;

    fn desktop_frames(poll_interval: Option<Duration>, client_delay: Duration) -> u32 {
        let mut schedule = Schedule::default();
        let start = Duration::from_secs(1);
        let refresh = Duration::from_nanos(1_000_000_000 / 165);
        schedule.request();
        schedule.submitted(Duration::from_millis(1));
        schedule.completed(Some(start), Some(refresh));
        let mut frames = 0;
        let step = poll_interval.unwrap_or(Duration::from_micros(125));
        for frame in 0..165 {
            let displayed = start + refresh * frame;
            if schedule.pending() {
                schedule.completed(Some(displayed), Some(refresh));
            }
            let mut client_committed = false;
            let mut offset = Duration::ZERO;
            while offset < refresh {
                let now = displayed + offset;
                if !client_committed && offset >= client_delay {
                    schedule.request();
                    client_committed = true;
                }
                if poll_interval.is_some() {
                    schedule.request_cursor();
                }
                if schedule.can_render(now) {
                    if schedule.desktop_due(now) {
                        schedule.submitted(Duration::from_millis(1));
                        frames += 1;
                    } else {
                        schedule.cursor_submitted();
                    }
                }
                offset += step;
            }
        }
        frames
    }

    #[test]
    fn high_polling_cursor_preserves_every_165_hz_desktop_refresh() {
        for client_delay in [Duration::ZERO, Duration::from_millis(1)] {
            let idle = desktop_frames(None, client_delay);
            assert_eq!(idle, 165);
            for polling_hz in [2000, 8000] {
                let moving = desktop_frames(
                    Some(Duration::from_nanos(1_000_000_000 / polling_hz)),
                    client_delay,
                );
                assert_eq!(
                    moving, idle,
                    "{polling_hz} Hz motion with {client_delay:?} client delay must preserve desktop cadence"
                );
            }
        }
    }

    #[test]
    fn cursor_updates_share_desktop_deadline_and_preserve_damage() {
        let mut schedule = Schedule::default();
        schedule.request();
        schedule.submitted(Duration::from_millis(1));
        let displayed = Duration::from_secs(1);
        schedule.completed(Some(displayed), Some(Duration::from_millis(16)));
        schedule.request();
        assert!(!schedule.desktop_due(displayed));
        let deadline = schedule.deadline(displayed).unwrap();
        schedule.request_cursor();
        assert_eq!(schedule.deadline(displayed), Some(deadline));
        assert!(!schedule.can_render(displayed));
        schedule.cursor_updated();
        assert_eq!(schedule.deadline(displayed), Some(deadline));
        assert!(schedule.desktop_due(deadline));
        schedule.submitted(Duration::from_millis(1));
        schedule.request();
        for _ in 0..1000 {
            schedule.request_cursor();
        }
        assert_eq!(schedule.deadline(deadline), None);
        let next_displayed = displayed + Duration::from_millis(16);
        schedule.completed(Some(next_displayed), None);
        let next_deadline = schedule.deadline(next_displayed).unwrap();
        assert!(next_deadline > next_displayed);
        assert!(schedule.desktop_due(next_deadline));
        assert!(schedule.cursor_dirty());
    }

    #[test]
    fn cursor_only_completions_advance_refresh_phase_and_preserve_new_damage() {
        let mut schedule = Schedule::default();
        let displayed = Duration::from_secs(1);
        let refresh = Duration::from_millis(16);
        schedule.completed(Some(displayed), Some(refresh));
        schedule.request_cursor();
        let deadline = schedule.deadline(displayed).unwrap();
        assert!(deadline > displayed);
        assert!(!schedule.desktop_due(deadline));
        schedule.cursor_submitted();
        for _ in 0..1000 {
            schedule.request_cursor();
        }
        schedule.request();
        assert_eq!(schedule.deadline(deadline), None);
        let next_displayed = displayed + refresh;
        schedule.completed(Some(next_displayed), None);
        let next_deadline = schedule.deadline(next_displayed).unwrap();
        assert!(next_deadline > next_displayed);
        assert!(schedule.desktop_due(next_deadline));
        assert_eq!(schedule.presentation, Some(next_displayed));
        assert!(schedule.cursor_dirty());
    }

    #[test]
    fn cursor_only_output_returns_to_idle_when_its_position_is_unchanged() {
        let mut schedule = Schedule::default();
        schedule.request_cursor();
        assert!(schedule.can_render(Duration::ZERO));
        schedule.cursor_submitted();
        schedule.completed(Some(Duration::from_secs(1)), None);
        assert_eq!(schedule.deadline(Duration::from_secs(1)), None);
        schedule.request_cursor();
        schedule.cursor_updated();
        assert_eq!(schedule.deadline(Duration::from_secs(1)), None);
    }
    #[test]
    fn readiness_and_missed_refreshes_increase_the_budget() {
        let mut schedule = Schedule::default();
        schedule.completed(
            Some(Duration::from_secs(1)),
            Some(Duration::from_millis(16)),
        );
        schedule.request();
        let before = schedule.deadline(Duration::from_secs(1)).unwrap();
        schedule.ready(Duration::from_millis(8));
        assert!(schedule.deadline(Duration::from_secs(1)).unwrap() < before);
        let ready_budget = schedule.render_budget;
        schedule.missed_refresh();
        assert!(schedule.render_budget > ready_budget);
        schedule.ready(Duration::from_secs(100));
        assert_eq!(schedule.render_budget, Duration::from_millis(16));
        let now = Duration::from_secs(1);
        schedule.wait_for_capacity();
        schedule.request_cursor();
        assert!(!schedule.can_render(now));
        assert_eq!(schedule.deadline(now + Duration::from_secs(1)), None);
        schedule.capacity_available();
        assert!(schedule.can_render(now));
        schedule.cursor_submitted();
        schedule.reset();
        assert!(!schedule.pending());
        assert!(schedule.cursor_dirty());
    }
}

#[cfg(test)]
mod idle_cursor_tests {
    use super::*;
    #[test]
    fn cursor_after_idle_leaves_time_for_input_driven_client_damage() {
        let mut schedule = Schedule::default();
        schedule.completed(
            Some(Duration::from_secs(1)),
            Some(Duration::from_millis(16)),
        );
        let now = Duration::from_secs(10);
        schedule.request_cursor();
        let deadline = schedule.deadline(now).unwrap();
        assert!(deadline > now);
        assert!(!schedule.can_render(now));
        schedule.request();
        assert!(schedule.desktop_due(now + Duration::from_millis(1)));
    }
}
