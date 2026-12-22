//! Presentation admission and deadlines are independent per output; idle outputs have no deadline.
use crate::frame::admission::{FrameScheduler, FrameToken};
use std::time::Duration;

/// Oldest admission wins shared GPU capacity; deadlines break ties without queuing scene snapshots.
pub(crate) fn admission_order(
    outputs: impl Iterator<Item = (usize, Duration, Option<Duration>)>,
) -> Vec<usize> {
    let mut candidates: Vec<_> = outputs.collect();
    candidates.sort_by_key(|(index, admitted, deadline)| (*admitted, *deadline, *index));
    candidates.into_iter().map(|(index, _, _)| index).collect()
}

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

#[derive(Clone, Copy, Debug)]
struct DesktopFrame {
    /// First scene damage included in this frame; absent when only the overlay asked for it.
    damaged_at: Option<Duration>,
    /// Target refresh when the frame started without a pending flip.
    aim: Option<Duration>,
    /// Whether the schedule rather than readiness timed this frame: late latching delayed
    /// its start, or it finished rendering early and waited for [`Schedule::commit_at`].
    latched: bool,
}

#[derive(Clone, Copy, Debug)]
struct Prepared {
    token: FrameToken,
    frame: DesktopFrame,
}

enum Presentation {
    Desktop(DesktopFrame),
    Cursor,
}

/// Consecutive render waits that must all reach half the refresh interval before a
/// preparation may overlap a pending flip, so one slow frame does not enable overlap.
const SLOW_WAITS: usize = 3;
/// Recent frame costs (CPU render, submission-to-fence readiness and KMS commit CPU) the
/// latch lead covers.
const LATCH_COSTS: usize = 16;
/// Time the latch lead keeps beyond the slowest recent frame cost, for the commit and
/// wakeup jitter.
const LATCH_MARGIN: Duration = Duration::from_micros(1500);
/// How long before its target refresh a commit goes to KMS when the schedule picks the
/// moment: cursor-only flips, finished desktop frames that carry the hardware cursor, and
/// frames still rendering, which go with their fence. Every refresh then samples the
/// cursor position at the same phase, so its motion stays even whichever kind of commit
/// shows it.
const COMMIT_LEAD: Duration = Duration::from_micros(1500);
/// How long the latest presentation predicts later refreshes. Display and CPU clocks drift
/// apart by tens of parts per million, so the extrapolated phase stays well within the
/// commit lead for this long; an older one could put a commit point after the real refresh.
const PHASE_HORIZON: Duration = Duration::from_secs(1);
/// Consecutive on-time desktop frames required before `latch_penalty` decays one step.
const LATCH_DECAY_HITS: u32 = 60;
/// Minimum step by which `latch_penalty` decays once [`LATCH_DECAY_HITS`] frames land on time.
const LATCH_DECAY_MIN: Duration = Duration::from_micros(100);

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-output frame scheduling flags"
)]
pub(crate) struct Schedule {
    scheduler: FrameScheduler,
    pending: Option<Presentation>,
    rendering: Option<Prepared>,
    pending_since: Option<Duration>,
    /// Most recent render waits, newest first.
    render_waits: [Duration; SLOW_WAITS],
    /// Most recent frame costs, in a ring starting anywhere.
    costs: [Duration; LATCH_COSTS],
    next_cost: usize,
    /// Frame costs recorded so far, up to [`LATCH_COSTS`].
    cost_samples: usize,
    /// Extra lead after frames that missed the refresh they were latched for; decays after
    /// sustained runs of on-time frames.
    latch_penalty: Duration,
    /// Consecutive on-time desktop frames since the last miss or penalty decay step.
    latch_hits: u32,
    /// When damage first arrived since the latest desktop frame started. Requests of the
    /// performance overlay set nothing.
    damaged_at: Option<Duration>,
    cursor_dirty: bool,
    hardware_cursor: bool,
    presentation: Option<Duration>,
    desktop_presentation: Option<Duration>,
    interval: Duration,
    retry: Duration,
    capacity_blocked: bool,
    tearing: bool,
}
impl Default for Schedule {
    fn default() -> Self {
        Self {
            scheduler: FrameScheduler::default(),
            pending: None,
            rendering: None,
            pending_since: None,
            render_waits: [Duration::ZERO; SLOW_WAITS],
            costs: [Duration::ZERO; LATCH_COSTS],
            next_cost: 0,
            cost_samples: 0,
            latch_penalty: Duration::ZERO,
            latch_hits: 0,
            damaged_at: None,
            cursor_dirty: false,
            hardware_cursor: false,
            presentation: None,
            desktop_presentation: None,
            interval: Duration::from_nanos(16_666_667),
            retry: Duration::ZERO,
            capacity_blocked: false,
            tearing: false,
        }
    }
}
impl Schedule {
    /// The next refresh after `now`, extrapolated from the latest presentation. Absent
    /// without one or once it is [`PHASE_HORIZON`] old.
    pub(crate) fn target(&self, now: Duration) -> Option<Duration> {
        let previous = self.presentation?;
        let elapsed = now.saturating_sub(previous);
        if elapsed >= PHASE_HORIZON {
            return None;
        }
        let intervals =
            u32::try_from(elapsed.as_nanos() / self.interval.as_nanos()).unwrap_or(u32::MAX);
        Some(previous.saturating_add(self.interval.saturating_mul(intervals.saturating_add(1))))
    }
    /// The output's refresh interval, from its latest completion or a 60 Hz default.
    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }
    pub(crate) fn request(&mut self) {
        if self.damaged_at.is_none() {
            let now = smithay::utils::Clock::<smithay::utils::Monotonic>::new().now();
            self.damaged_at = Some(Duration::from(now));
        }
        self.scheduler.damage();
    }
    /// Asks for a frame that redraws the performance overlay, which is not scene damage:
    /// frames that only it asked for are not counted as presented desktop frames.
    pub(crate) fn request_overlay(&mut self) {
        self.scheduler.damage();
    }
    /// Known scene changes cancel no-op retry pacing, while flip and GPU capacity limits still apply.
    pub(crate) fn request_damage(&mut self) {
        self.retry = Duration::ZERO;
        self.request();
    }
    pub(crate) fn request_cursor(&mut self) {
        self.cursor_dirty = true;
        if !self.hardware_cursor {
            self.request();
        }
    }
    pub(crate) fn request_cursor_damage(&mut self) {
        self.retry = Duration::ZERO;
        self.request_cursor();
    }
    pub(crate) fn set_cursor_plane(&mut self, assigned: bool) {
        self.hardware_cursor = assigned;
    }
    /// Enables immediate (unlatched) rendering while a fullscreen tearing client drives this output.
    pub(crate) fn set_tearing(&mut self, tearing: bool) {
        self.tearing = tearing;
    }
    /// Whether a frame still rendering should wait for its fence in userspace instead of
    /// going to KMS with it: the output shows a hardware cursor and each of the recent
    /// render waits exceeded the refresh interval. A fenced commit would then keep the flip
    /// pending, and cursor-only commits blocked, for more than a refresh.
    pub(crate) fn hold_fenced_commit(&self) -> bool {
        self.hardware_cursor && self.render_waits.iter().all(|wait| *wait > self.interval)
    }
    pub(crate) fn cursor_dirty(&self) -> bool {
        self.cursor_dirty
    }
    pub(crate) fn cursor_updated(&mut self) {
        self.cursor_dirty = false;
    }
    pub(crate) fn cursor_submitted(&mut self) {
        self.cursor_dirty = false;
        self.pending = Some(Presentation::Cursor);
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
    fn overlap_deadline(&self) -> Option<Duration> {
        self.pending_since.map(|since| {
            if self
                .render_waits
                .iter()
                .all(|wait| *wait >= self.interval / 2)
            {
                since
            } else {
                since.saturating_add(self.interval)
            }
        })
    }
    fn desktop_deadline(&self, now: Duration) -> Option<Duration> {
        if self.capacity_blocked || self.rendering.is_some() || !self.scheduler.needs_frame() {
            return None;
        }
        if self.pending() {
            self.overlap_deadline()
        } else {
            Some(self.latch_deadline(now).unwrap_or(now).max(now))
        }
    }
    /// How long before a refresh a latched frame starts rendering: the slowest recent
    /// frame cost with a quarter on top, [`LATCH_MARGIN`] and any miss penalty.
    pub(crate) fn latch_lead(&self) -> Duration {
        let slowest = self.costs.iter().max().copied().unwrap_or_default();
        slowest
            .saturating_add(slowest / 4)
            .saturating_add(LATCH_MARGIN)
            .saturating_add(self.latch_penalty)
    }
    /// While the output presents every refresh, a desktop frame starts [`Self::latch_lead`]
    /// before the next refresh instead of right after the previous one, so it samples input
    /// and client content as late as it can still make that refresh. Absent when the
    /// output was idle, fewer than [`LATCH_COSTS`] frame costs are known, or the lead
    /// covers the whole interval, which renders at once.
    fn latch_deadline(&self, now: Duration) -> Option<Duration> {
        if self.tearing || self.cost_samples < LATCH_COSTS {
            return None;
        }
        let active = self
            .desktop_presentation
            .is_some_and(|previous| now.saturating_sub(previous) < self.interval.saturating_mul(2));
        let lead = self.latch_lead();
        if !active || lead >= self.interval {
            return None;
        }
        self.target(now).map(|target| target.saturating_sub(lead))
    }
    /// How long before its target refresh a scheduled commit goes to KMS: [`COMMIT_LEAD`] up
    /// to a quarter refresh, plus any miss penalty, up to half a refresh in all.
    pub(crate) fn commit_lead(&self) -> Duration {
        COMMIT_LEAD
            .min(self.interval / 4)
            .saturating_add(self.latch_penalty)
            .min(self.interval / 2)
    }
    /// When a commit for `target` goes to KMS: [`Self::commit_lead`] before it, or at `now`
    /// without a target. A time before `now` means at once.
    pub(crate) fn commit_at(&self, target: Option<Duration>, now: Duration) -> Duration {
        target.map_or(now, |target| target.saturating_sub(self.commit_lead()))
    }
    /// Marks the prepared desktop frame as waiting for [`Self::commit_at`] after its rendering
    /// finished, so missing its refresh counts like a latched miss.
    pub(crate) fn held(&mut self) {
        if let Some(prepared) = &mut self.rendering {
            prepared.frame.latched = true;
        }
    }
    /// Wakeup time for a `wp_commit_timer_v1` target on this fixed-refresh output.
    ///
    /// When the output has a known refresh phase, returns `refresh - latch_lead` for the
    /// earliest refresh at or after `target_presentation`, so the commit unblocks in time to
    /// latch for that refresh without presenting early. Returns `target_presentation` without a
    /// known phase.
    pub(crate) fn commit_timing_wakeup(
        &self,
        target_presentation: Duration,
        now: Duration,
    ) -> Duration {
        let Some(first_refresh) = self.target(now) else {
            return target_presentation;
        };
        let lead = self.latch_lead().min(self.interval);
        let refresh = if target_presentation <= first_refresh {
            first_refresh
        } else {
            let delta = target_presentation.saturating_sub(first_refresh);
            let interval_ns = self.interval.as_nanos().max(1);
            let steps = u32::try_from(delta.as_nanos().div_ceil(interval_ns)).unwrap_or(u32::MAX);
            first_refresh.saturating_add(self.interval.saturating_mul(steps))
        };
        refresh.saturating_sub(lead)
    }
    /// Records one desktop frame's CPU render, submission-to-fence readiness and KMS commit time.
    pub(crate) fn observe_frame_cost(&mut self, cost: Duration) {
        if let Some(slot) = self.costs.get_mut(self.next_cost) {
            *slot = cost;
        }
        self.next_cost = (self.next_cost + 1) % LATCH_COSTS;
        self.cost_samples = (self.cost_samples + 1).min(LATCH_COSTS);
    }
    fn cursor_deadline(&self, now: Duration) -> Option<Duration> {
        if !self.hardware_cursor || !self.cursor_dirty || self.pending() {
            return None;
        }
        // A desktop frame already waiting to latch or rendering for this refresh carries the
        // cursor with it; only multi-refresh stalls or capacity limits admit cursor-only flips.
        if !self.capacity_blocked {
            if let Some(prepared) = &self.rendering {
                if !self.hold_fenced_commit() && prepared.frame.aim.is_none_or(|aim| now < aim) {
                    return None;
                }
            } else if self.scheduler.needs_frame() {
                return None;
            }
        }
        // The same phase whether or not the desktop has been presenting: switching between
        // committing right after a refresh and shortly before the next one would show one
        // refresh with most of a refresh less or more cursor motion than its neighbours.
        Some(self.commit_at(self.target(now), now))
    }
    fn requested_deadline(&self, now: Duration) -> Option<Duration> {
        self.desktop_deadline(now)
            .into_iter()
            .chain(self.cursor_deadline(now))
            .min()
    }
    pub(crate) fn cursor_due(&self, now: Duration) -> bool {
        self.cursor_deadline(now)
            .is_some_and(|deadline| deadline.max(self.retry) <= now)
    }
    pub(crate) fn desktop_due(&self, now: Duration) -> bool {
        self.desktop_deadline(now)
            .is_some_and(|deadline| deadline.max(self.retry) <= now)
    }
    pub(crate) fn can_render(&self, now: Duration) -> bool {
        self.deadline(now).is_some_and(|deadline| deadline <= now)
    }
    pub(crate) fn submitted(&mut self) {
        let prepared = self.rendering.take().or_else(|| {
            let token = self.scheduler.begin_frame()?;
            Some(Prepared {
                token,
                frame: DesktopFrame {
                    damaged_at: self.damaged_at.take(),
                    aim: None,
                    latched: false,
                },
            })
        });
        if let Some(prepared) = prepared {
            self.scheduler.complete(prepared.token);
            self.pending = Some(Presentation::Desktop(prepared.frame));
        }
        self.cursor_dirty = false;
    }
    /// Starts a desktop frame at `now`. A frame rendered while no flip is pending aims for
    /// the next refresh, and missing a latched refresh lengthens the latch lead.
    pub(crate) fn render_started(&mut self, now: Duration) {
        assert!(self.rendering.is_none(), "one prepared desktop per output");
        let damaged_at = self.damaged_at.take();
        let latched = !self.pending() && self.latch_deadline(now).is_some();
        let aim = (!self.pending()).then(|| self.target(now)).flatten();
        if let Some(token) = self.scheduler.begin_frame() {
            self.rendering = Some(Prepared {
                token,
                frame: DesktopFrame {
                    damaged_at,
                    aim,
                    latched,
                },
            });
        }
    }
    pub(crate) fn observe_render_wait(&mut self, wait: Duration) {
        self.render_waits.rotate_right(1);
        self.render_waits[0] = wait;
    }
    pub(crate) fn flip_started(&mut self, now: Duration) {
        self.pending_since = Some(now);
    }
    pub(crate) fn cancel_render(&mut self) {
        if let Some(prepared) = self.rendering.take() {
            self.scheduler.failed(prepared.token);
            if self.damaged_at.is_none() {
                self.damaged_at = prepared.frame.damaged_at;
            }
        }
        self.request_damage();
    }
    pub(crate) fn empty(&mut self, now: Duration) {
        self.cursor_dirty = false;
        if let Some(token) = self.scheduler.begin_frame() {
            self.scheduler.complete(token);
        }
        self.retry = now.saturating_add(self.interval);
    }
    pub(crate) fn retry(&mut self, now: Duration) {
        self.request();
        self.retry = now.saturating_add(self.interval);
    }
    pub(crate) fn pending(&self) -> bool {
        self.pending.is_some()
    }
    /// Records the completion of the pending flip. Returns the frame time of a presented
    /// desktop frame, from the later of the previous desktop presentation and the frame's
    /// first damage to `presentation`, and whether scene damage asked for the frame.
    pub(crate) fn completed(
        &mut self,
        presentation: Option<Duration>,
        refresh: Option<Duration>,
    ) -> Option<(Duration, bool)> {
        self.pending_since = None;
        let desktop = match self.pending.take() {
            Some(Presentation::Desktop(frame)) => Some(frame),
            Some(Presentation::Cursor) | None => None,
        };
        let previous = self.desktop_presentation;
        let mut frame_time = None;
        if let Some(presentation) = presentation.filter(|timestamp| {
            !timestamp.is_zero()
                && self
                    .presentation
                    .is_none_or(|previous| *timestamp >= previous)
        }) {
            self.presentation = Some(presentation);
            if let Some(frame) = desktop {
                self.desktop_presentation = Some(presentation);
                frame_time = previous
                    .into_iter()
                    .chain(frame.damaged_at)
                    .max()
                    .map(|start| {
                        (
                            presentation.saturating_sub(start),
                            frame.damaged_at.is_some(),
                        )
                    });
                if let Some(aim) = frame.aim {
                    if presentation > aim.saturating_add(Duration::from_millis(1)) {
                        self.latch_hits = 0;
                        if frame.latched {
                            self.latch_penalty = self
                                .latch_penalty
                                .saturating_add(self.interval / 4)
                                .min(self.interval);
                        }
                    } else if !self.latch_penalty.is_zero() {
                        self.latch_hits = self.latch_hits.saturating_add(1);
                        if self.latch_hits >= LATCH_DECAY_HITS {
                            self.latch_hits = 0;
                            let step = (self.latch_penalty / 4).max(LATCH_DECAY_MIN);
                            self.latch_penalty = self.latch_penalty.saturating_sub(step);
                        }
                    }
                }
            }
        }
        if let Some(refresh) = refresh.filter(|refresh| !refresh.is_zero()) {
            self.interval = refresh;
        }
        frame_time
    }
    pub(crate) fn reset(&mut self) {
        self.latch_penalty = Duration::ZERO;
        self.latch_hits = 0;
        self.cost_samples = 0;
        self.hardware_cursor = false;
        self.cursor_dirty = true;
        self.pending = None;
        self.cancel_render();
        self.damaged_at = None;
        self.render_waits = [Duration::ZERO; SLOW_WAITS];
        self.presentation = None;
        self.desktop_presentation = None;
        self.retry = Duration::ZERO;
        self.capacity_blocked = false;
        self.request();
    }
    pub(crate) fn resume(&mut self) {
        // An outstanding KMS flip still owns its completion event across session activation.
        self.latch_hits = 0;
        self.render_waits = [Duration::ZERO; SLOW_WAITS];
        self.presentation = None;
        self.desktop_presentation = None;
        self.retry = Duration::ZERO;
        self.capacity_blocked = false;
        self.cursor_dirty = true;
        self.request();
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// A schedule presenting every refresh of a 165 Hz output with `cost` per frame.
    fn latched(cost: Duration) -> (Schedule, Duration) {
        let mut schedule = Schedule::default();
        let interval = Duration::from_nanos(6_060_606);
        let mut vblank = Duration::from_secs(1);
        schedule.completed(Some(vblank), Some(interval));
        for _ in 0..LATCH_COSTS {
            schedule.observe_frame_cost(cost);
            schedule.request();
            schedule.render_started(vblank);
            schedule.submitted();
            vblank += interval;
            schedule.completed(Some(vblank), Some(interval));
        }
        (schedule, vblank)
    }

    #[test]
    fn slow_gpu_frames_wait_for_their_fence_while_a_hardware_cursor_moves() {
        let mut schedule = Schedule::default();
        schedule.set_cursor_plane(true);
        let slow = schedule.interval() + Duration::from_millis(1);
        for _ in 0..SLOW_WAITS - 1 {
            schedule.observe_render_wait(slow);
        }
        assert!(
            !schedule.hold_fenced_commit(),
            "one fast wait keeps fenced commits"
        );
        schedule.observe_render_wait(slow);
        assert!(schedule.hold_fenced_commit());
        schedule.set_cursor_plane(false);
        assert!(
            !schedule.hold_fenced_commit(),
            "a software cursor waits for the frame anyway"
        );
        schedule.set_cursor_plane(true);
        schedule.observe_render_wait(schedule.interval() / 2);
        assert!(!schedule.hold_fenced_commit());
    }

    #[test]
    fn frame_times_follow_presentations_and_start_at_damage_after_idle() {
        let mut schedule = Schedule::default();
        let interval = Duration::from_nanos(6_060_606);
        schedule.request();
        schedule.render_started(Duration::ZERO);
        schedule.submitted();
        let Some(Presentation::Desktop(frame)) = schedule.pending else {
            panic!("submitted desktop frame");
        };
        let damage = frame.damaged_at.expect("damage time");
        let first = damage + Duration::from_millis(4);
        assert_eq!(
            schedule.completed(Some(first), Some(interval)),
            Some((Duration::from_millis(4), true))
        );
        // Damage that arrived before the previous presentation counts from that presentation.
        schedule.damaged_at = Some(first.saturating_sub(Duration::from_millis(1)));
        schedule.request();
        schedule.render_started(first);
        schedule.submitted();
        let late = first + interval * 3;
        assert_eq!(
            schedule.completed(Some(late), None),
            Some((interval * 3, true))
        );
        schedule.cursor_submitted();
        assert_eq!(
            schedule.completed(Some(late + interval), None),
            None,
            "cursor-only flip"
        );
        schedule.request_overlay();
        schedule.render_started(late + interval);
        schedule.submitted();
        let shown = late + interval * 2;
        assert_eq!(
            schedule.completed(Some(shown), None),
            Some((interval * 2, false)),
            "a frame only the overlay asked for"
        );
    }

    #[test]
    fn active_outputs_latch_frames_shortly_before_the_next_refresh() {
        let cost = Duration::from_micros(600);
        let (mut schedule, vblank) = latched(cost);
        let lead = schedule.latch_lead();
        assert_eq!(lead, cost + cost / 4 + LATCH_MARGIN);
        schedule.request_damage();
        let after = vblank + Duration::from_micros(100);
        assert!(
            !schedule.desktop_due(after),
            "damage right after a refresh waits"
        );
        let latch = (vblank + schedule.interval()).saturating_sub(lead);
        assert_eq!(schedule.deadline(after), Some(latch));
        assert!(schedule.desktop_due(latch));
    }

    #[test]
    fn missed_latches_lengthen_the_lead_until_frames_render_at_once() {
        let (mut schedule, mut vblank) = latched(Duration::from_micros(600));
        let initial = schedule.latch_lead();
        for _ in 0..8 {
            schedule.request_damage();
            schedule.render_started(vblank + Duration::from_micros(10));
            schedule.submitted();
            // Each frame shows a refresh late.
            vblank += schedule.interval() * 2;
            schedule.completed(Some(vblank), None);
        }
        assert!(schedule.latch_lead() > initial);
        schedule.request_damage();
        assert!(
            schedule.desktop_due(vblank),
            "a lead covering the interval renders at once"
        );
        schedule.reset();
        assert!(schedule.desktop_due(vblank));
    }

    #[test]
    fn latched_drag_with_hardware_cursor_preserves_every_165_hz_refresh() {
        for cost in [Duration::from_micros(600), Duration::from_micros(1200)] {
            let (mut schedule, mut vblank) = latched(cost);
            schedule.set_cursor_plane(true);
            let interval = schedule.interval();
            let step = Duration::from_micros(100);
            let mut prepared_ready_at: Option<Duration> = None;
            let mut cursor_flips = 0u32;
            let mut desktop_flips = 0u32;
            let mut max_frame_time = Duration::ZERO;
            for _ in 0..80 {
                let target = vblank + interval;
                let mut offset = Duration::ZERO;
                while offset < interval {
                    let now = vblank + offset;
                    // Continuous 1000 Hz window drag damages both desktop and cursor.
                    if offset.as_micros().is_multiple_of(1000) {
                        schedule.damaged_at.get_or_insert(now);
                        schedule.request_damage();
                        schedule.request_cursor_damage();
                    }
                    if let Some(ready) = prepared_ready_at
                        && !schedule.pending()
                        && now >= ready
                    {
                        schedule.submitted();
                        schedule.flip_started(now);
                        prepared_ready_at = None;
                    }
                    if schedule.can_render(now) {
                        if schedule.cursor_due(now)
                            && (!schedule.desktop_due(now) || prepared_ready_at.is_some())
                        {
                            schedule.cursor_submitted();
                            schedule.flip_started(now);
                            cursor_flips += 1;
                        } else if schedule.desktop_due(now) {
                            schedule.render_started(now);
                            prepared_ready_at = Some(now + cost);
                        }
                    }
                    offset += step;
                }
                vblank = target;
                if schedule.pending()
                    && let Some((frame_time, true)) = schedule.completed(Some(vblank), None)
                {
                    schedule.observe_frame_cost(cost);
                    desktop_flips += 1;
                    max_frame_time = max_frame_time.max(frame_time);
                }
            }
            assert_eq!(
                cursor_flips, 0,
                "cursor must not steal refreshes at {cost:?}"
            );
            assert_eq!(
                desktop_flips, 80,
                "every 165 Hz refresh presents at {cost:?}"
            );
            assert_eq!(max_frame_time, interval, "no 12.12 ms spikes at {cost:?}");
            assert_eq!(schedule.latch_penalty, Duration::ZERO);
        }
    }

    #[test]
    fn scheduled_commits_go_shortly_before_their_target() {
        let mut schedule = Schedule::default();
        let now = Duration::from_millis(100);
        let target = Duration::from_millis(105);
        schedule.interval = Duration::from_nanos(1_000_000_000 / 165);
        assert_eq!(
            schedule.commit_at(Some(target), now),
            target.saturating_sub(COMMIT_LEAD)
        );
        // At 240 Hz the lead shrinks to a quarter refresh, leaving most of the refresh to finish.
        let hz240 = Duration::from_nanos(1_000_000_000 / 240);
        schedule.interval = hz240;
        assert_eq!(
            schedule.commit_at(Some(target), now),
            target.saturating_sub(hz240 / 4)
        );
        // A miss penalty moves the commit earlier, by at most half a refresh in all.
        schedule.latch_penalty = Duration::from_micros(500);
        assert_eq!(
            schedule.commit_at(Some(target), now),
            target.saturating_sub(hz240 / 4 + Duration::from_micros(500))
        );
        schedule.latch_penalty = hz240;
        assert_eq!(
            schedule.commit_at(Some(target), now),
            target.saturating_sub(hz240 / 2)
        );
        // A commit without a target, or one already past it, goes at once.
        assert_eq!(schedule.commit_at(None, now), now);
        assert!(schedule.commit_at(Some(now), now) <= now);
    }

    /// Simulates a 165 Hz output with a hardware cursor moved by a 1000 Hz mouse while
    /// sporadic desktop damage arrives every `damage_every`, and returns how long before
    /// its refresh each presented cursor position was committed.
    fn cursor_commit_leads(cost: Duration, damage_every: Duration) -> Vec<Duration> {
        let (mut schedule, start) = latched(cost);
        schedule.set_cursor_plane(true);
        let interval = schedule.interval();
        let step = Duration::from_micros(50);
        let mouse = Duration::from_millis(1);
        let mut leads = Vec::new();
        // The pending commit's time and the refresh it lands on.
        let mut pending: Option<(Duration, Duration)> = None;
        // The prepared desktop frame's readiness and target.
        let mut prepared: Option<(Duration, Option<Duration>)> = None;
        let refresh_after = |at: Duration| {
            let elapsed = at.saturating_sub(start).as_nanos() / interval.as_nanos();
            start + interval * (u32::try_from(elapsed).unwrap() + 1)
        };
        let mut offset = Duration::ZERO;
        while offset < Duration::from_millis(500) {
            let now = start + offset;
            if let Some((committed, vblank)) = pending
                && now >= vblank
            {
                pending = None;
                leads.push(vblank.saturating_sub(committed));
                if schedule.completed(Some(vblank), None).is_some() {
                    schedule.observe_frame_cost(cost);
                }
            }
            if offset.as_nanos().is_multiple_of(mouse.as_nanos()) {
                schedule.request_cursor();
            }
            if offset.as_nanos().is_multiple_of(damage_every.as_nanos()) {
                schedule.request_damage();
            }
            if let Some((ready, target)) = prepared
                && pending.is_none()
                && now >= ready
                && now >= schedule.commit_at(target, now)
            {
                prepared = None;
                schedule.submitted();
                pending = Some((now, refresh_after(now)));
            }
            if pending.is_none() && schedule.can_render(now) {
                if schedule.cursor_due(now) && (!schedule.desktop_due(now) || prepared.is_some()) {
                    schedule.cursor_submitted();
                    pending = Some((now, refresh_after(now)));
                } else if prepared.is_none() && schedule.desktop_due(now) {
                    let target = schedule.target(now);
                    schedule.render_started(now);
                    prepared = Some((now + cost, target));
                }
            }
            offset += step;
        }
        leads
    }

    #[test]
    fn cursor_commits_keep_one_phase_with_sporadic_desktop_damage() {
        for cost in [Duration::from_micros(300), Duration::from_micros(900)] {
            for damage_every in [Duration::from_millis(50), Duration::from_millis(13)] {
                let leads = cursor_commit_leads(cost, damage_every);
                assert!(leads.len() > 70, "cursor shown on most refreshes");
                let earliest = leads.iter().max().unwrap();
                let latest = leads.iter().min().unwrap();
                // Damage arriving just before the commit point renders at once and commits
                // when ready, up to one frame cost later; everything else shares the phase
                // within the simulation step.
                assert!(
                    earliest.saturating_sub(*latest) <= cost + Duration::from_micros(100),
                    "cursor commit leads {latest:?}..{earliest:?} at {cost:?}, damage every {damage_every:?}"
                );
                assert!(*earliest <= COMMIT_LEAD);
            }
        }
    }

    #[test]
    fn prepared_desktop_frame_yields_to_cursor_only_when_stalled() {
        let (mut schedule, vblank) = latched(Duration::from_micros(600));
        schedule.set_cursor_plane(true);
        let interval = schedule.interval();
        schedule.request_damage();
        let latch = schedule.deadline(vblank).expect("latched desktop");
        schedule.render_started(latch);
        schedule.request_cursor_damage();
        assert!(
            !schedule.cursor_due(latch + Duration::from_micros(100)),
            "fast prepared desktop frame owns this refresh"
        );
        // Once the target refresh passes without committing, cursor-only flips resume at the
        // next refresh's commit point.
        let resume = schedule
            .deadline(vblank + interval)
            .expect("cursor deadline after the missed target");
        assert_eq!(
            resume,
            (vblank + interval * 2).saturating_sub(schedule.commit_lead())
        );
        assert!(schedule.cursor_due(resume));

        // Sustained slow render waits also let cursor-only flips proceed while prepared.
        let (mut stalled, vblank) = latched(Duration::from_micros(600));
        stalled.set_cursor_plane(true);
        for _ in 0..SLOW_WAITS {
            stalled.observe_render_wait(interval + Duration::from_millis(1));
        }
        assert!(stalled.hold_fenced_commit());
        stalled.request_damage();
        let start = vblank + Duration::from_millis(1);
        stalled.render_started(start);
        stalled.request_cursor_damage();
        let cursor_at = stalled
            .deadline(start)
            .expect("cursor deadline while desktop is held");
        assert!(cursor_at < vblank + interval);
        assert!(stalled.cursor_due(cursor_at));
    }

    #[test]
    fn latch_penalty_holds_for_sustained_hits_and_ignores_unlatched_misses() {
        let (mut schedule, mut vblank) = latched(Duration::from_micros(600));
        let interval = schedule.interval();
        // One latched miss adds penalty.
        schedule.request_damage();
        schedule.render_started(vblank + Duration::from_micros(10));
        schedule.submitted();
        vblank += interval * 2;
        schedule.completed(Some(vblank), None);
        let penalty = schedule.latch_penalty;
        assert!(penalty > Duration::ZERO);

        // Hits shorter than LATCH_DECAY_HITS keep the penalty steady (no 8-frame sawtooth).
        for _ in 0..LATCH_DECAY_HITS - 1 {
            schedule.request_damage();
            schedule.render_started(vblank + Duration::from_micros(10));
            schedule.submitted();
            vblank += interval;
            schedule.completed(Some(vblank), None);
        }
        assert_eq!(schedule.latch_penalty, penalty);

        // The LATCH_DECAY_HITS-th consecutive hit steps the penalty down.
        schedule.request_damage();
        schedule.render_started(vblank + Duration::from_micros(10));
        schedule.submitted();
        vblank += interval;
        schedule.completed(Some(vblank), None);
        assert!(schedule.latch_penalty < penalty);

        // Misses while slow costs already disabled latching do not grow latch_penalty.
        let (mut slow, mut vblank) = latched(Duration::from_millis(5));
        assert!(slow.latch_lead() >= interval);
        slow.request_damage();
        slow.render_started(vblank + Duration::from_micros(10));
        slow.submitted();
        vblank += interval * 2;
        slow.completed(Some(vblank), None);
        assert_eq!(slow.latch_penalty, Duration::ZERO);
    }

    #[test]
    fn overlap_render_preserves_pending_frame_aim_and_damage_time() {
        let (mut schedule, vblank) = latched(Duration::from_micros(600));
        let interval = schedule.interval();
        schedule.damaged_at = Some(vblank);
        schedule.request();
        let latch = schedule.deadline(vblank).expect("latched deadline");
        schedule.render_started(latch);
        schedule.submitted();
        schedule.flip_started(latch);
        // Simulate an overlapping render starting before the missed first flip finishes.
        let overlap_at = latch + interval;
        schedule.damaged_at = Some(overlap_at);
        schedule.request();
        assert!(schedule.desktop_due(overlap_at));
        schedule.render_started(overlap_at);
        // First flip completes one refresh late: it must still report 2 * interval and grow penalty.
        let presented = vblank + interval * 2;
        assert_eq!(
            schedule.completed(Some(presented), None),
            Some((interval * 2, true))
        );
        assert!(
            schedule.latch_penalty > Duration::ZERO,
            "pending miss must survive overlap render_started"
        );
    }

    #[test]
    fn slow_frames_and_idle_outputs_render_at_once() {
        let (mut slow, vblank) = latched(Duration::from_millis(5));
        slow.request_damage();
        assert!(
            slow.desktop_due(vblank),
            "a lead beyond the interval cannot latch"
        );
        let (mut idle, vblank) = latched(Duration::from_micros(600));
        let later = vblank + idle.interval() * 3;
        idle.request_damage();
        assert!(
            idle.desktop_due(later),
            "the first frame after idling renders at once"
        );
    }

    #[test]
    fn empty_frames_keep_callbacks_refresh_paced_after_long_idle() {
        let mut schedule = Schedule::default();
        let now = Duration::from_secs(10);
        schedule.completed(Some(Duration::from_secs(1)), None);
        schedule.request();
        assert!(schedule.can_render(now));
        schedule.empty(now);
        for _ in 0..1000 {
            schedule.request();
            assert!(!schedule.can_render(now));
        }
        assert_eq!(schedule.presentation, Some(Duration::from_secs(1)));
        assert!(schedule.can_render(now + schedule.interval));
    }

    #[test]
    fn scene_changes_do_not_inherit_an_empty_frame_cooldown() {
        let mut schedule = Schedule::default();
        let now = Duration::from_secs(10);
        schedule.request();
        schedule.empty(now);
        let moved = now + Duration::from_millis(1);
        schedule.request_damage();
        assert!(schedule.desktop_due(moved));
    }

    #[test]
    fn cursor_motion_does_not_inherit_an_empty_frame_cooldown() {
        for hardware_cursor in [false, true] {
            let mut schedule = Schedule::default();
            schedule.set_cursor_plane(hardware_cursor);
            let now = Duration::from_secs(10);
            schedule.request();
            schedule.empty(now);
            let moved = now + Duration::from_millis(1);
            for _ in 0..1000 {
                schedule.request_cursor();
                assert!(!schedule.can_render(moved));
            }
            schedule.request_cursor_damage();
            assert!(schedule.can_render(moved));
            assert_eq!(schedule.desktop_due(moved), !hardware_cursor);
        }
    }

    #[test]
    fn fresh_damage_preserves_flip_and_submission_capacity_limits() {
        let mut schedule = Schedule::default();
        let now = Duration::from_secs(10);
        schedule.request();
        schedule.submitted();
        schedule.request_damage();
        schedule.request_cursor_damage();
        assert!(!schedule.can_render(now));
        schedule.completed(Some(now), None);
        schedule.wait_for_capacity();
        schedule.request_damage();
        schedule.request_cursor_damage();
        assert!(!schedule.can_render(now));
        schedule.capacity_available();
        assert!(schedule.desktop_due(now));
    }

    #[test]
    fn resume_preserves_flip_ownership_until_its_completion() {
        for completed_while_paused in [false, true] {
            let mut schedule = Schedule::default();
            schedule.request();
            schedule.submitted();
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
    fn denied_frame_retries_without_waiting_for_a_flip_that_was_never_queued() {
        let mut schedule = Schedule::default();
        let now = Duration::from_secs(10);
        schedule.request();
        schedule.retry(now);
        assert!(!schedule.pending());
        assert!(!schedule.can_render(now));
        let retry = schedule.deadline(now).unwrap();
        assert!(retry > now);
        assert!(schedule.desktop_due(retry));
        schedule.submitted();
        assert!(schedule.pending());
        schedule.completed(Some(retry), None);
        assert_eq!(schedule.deadline(retry), None);
    }

    #[test]
    fn session_resume_cancels_denied_frame_delay() {
        let mut schedule = Schedule::default();
        let now = Duration::from_secs(10);
        schedule.retry(now);
        schedule.resume();
        assert!(schedule.desktop_due(now));
    }

    #[test]
    fn mixed_refresh_outputs_keep_independent_deadlines_and_pending_frames() {
        let mut fast = Schedule::default();
        let mut slow = Schedule::default();
        let presentation = Duration::from_secs(1);
        for (schedule, refresh_millihertz) in [(&mut fast, 144_000), (&mut slow, 75_000)] {
            schedule.request();
            schedule.submitted();
            schedule.completed(
                Some(presentation),
                Some(Duration::from_nanos(1_000_000_000_000 / refresh_millihertz)),
            );
            schedule.set_cursor_plane(true);
            schedule.request_cursor();
        }

        let fast_deadline = fast.deadline(presentation).unwrap();
        let slow_deadline = slow.deadline(presentation).unwrap();
        assert!(fast_deadline < slow_deadline);
        assert!(fast.can_render(fast_deadline));
        assert!(!slow.can_render(fast_deadline));

        assert!(slow.can_render(slow_deadline));
        slow.request();
        assert!(slow.desktop_due(fast_deadline));
        slow.submitted();
        assert!(slow.pending());
        fast.request();
        assert!(fast.can_render(slow_deadline));
        fast.submitted();
        assert!(fast.pending());
        assert!(slow.pending());
    }

    #[test]
    fn cursor_damage_survives_a_completion_with_an_earlier_display_timestamp() {
        let mut schedule = Schedule::default();
        let submitted = Duration::from_secs(10);
        schedule.request();
        schedule.submitted();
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
        schedule.submitted();
        assert!(schedule.pending());
        schedule.completed(
            Some(Duration::from_millis(16)),
            Some(Duration::from_millis(16)),
        );
        assert!(!schedule.pending());
        assert_eq!(schedule.deadline(Duration::from_millis(17)), None);
        schedule.request();
        assert!(schedule.can_render(Duration::from_millis(17)));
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
            schedule.submitted();
            schedule.completed(Some(Duration::from_millis(16)), None);
            schedule.request();
            schedule.submitted();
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
        schedule.set_cursor_plane(true);
        let start = Duration::from_secs(1);
        let refresh = Duration::from_nanos(1_000_000_000 / 165);
        schedule.request();
        schedule.submitted();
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
                        schedule.submitted();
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
    fn cursor_updates_yield_to_desktop_damage_and_preserve_pending_damage() {
        let mut schedule = Schedule::default();
        schedule.request();
        schedule.submitted();
        let displayed = Duration::from_secs(1);
        schedule.completed(Some(displayed), Some(Duration::from_millis(16)));
        schedule.request();
        assert!(schedule.desktop_due(displayed));
        let deadline = schedule.deadline(displayed).unwrap();
        schedule.request_cursor();
        assert_eq!(schedule.deadline(displayed), Some(deadline));
        assert!(schedule.can_render(displayed));
        schedule.cursor_updated();
        assert_eq!(schedule.deadline(displayed), Some(deadline));
        assert!(schedule.desktop_due(deadline));
        schedule.submitted();
        schedule.request();
        for _ in 0..1000 {
            schedule.request_cursor();
        }
        assert_eq!(schedule.deadline(deadline), None);
        let next_displayed = displayed + Duration::from_millis(16);
        schedule.completed(Some(next_displayed), None);
        let next_deadline = schedule.deadline(next_displayed).unwrap();
        assert_eq!(next_deadline, next_displayed);
        assert!(schedule.desktop_due(next_deadline));
        assert!(schedule.cursor_dirty());
    }

    #[test]
    fn cursor_only_completions_advance_refresh_phase_and_preserve_new_damage() {
        let mut schedule = Schedule::default();
        schedule.set_cursor_plane(true);
        let displayed = Duration::from_secs(1);
        let refresh = Duration::from_millis(16);
        schedule.request();
        schedule.submitted();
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
        assert_eq!(next_deadline, next_displayed);
        assert!(schedule.desktop_due(next_deadline));
        assert_eq!(schedule.presentation, Some(next_displayed));
        assert!(schedule.cursor_dirty());
    }

    #[test]
    fn cursor_only_output_returns_to_idle_when_its_position_is_unchanged() {
        let mut schedule = Schedule::default();
        schedule.set_cursor_plane(true);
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
    fn software_cursor_damage_gets_the_full_remaining_refresh() {
        let mut schedule = Schedule::default();
        let displayed = Duration::from_secs(1);
        schedule.completed(Some(displayed), Some(Duration::from_millis(16)));
        schedule.request_cursor();
        assert!(schedule.desktop_due(displayed));
        schedule.submitted();
        schedule.completed(Some(displayed + Duration::from_millis(16)), None);
        schedule.set_cursor_plane(true);
        let now = displayed + Duration::from_millis(16);
        schedule.request_cursor();
        assert!(!schedule.can_render(now));
        schedule.reset();
        assert!(schedule.desktop_due(now));
    }
    #[test]
    fn submission_capacity_blocks_both_desktop_and_cursor_until_completion() {
        let mut schedule = Schedule::default();
        schedule.completed(
            Some(Duration::from_secs(1)),
            Some(Duration::from_millis(16)),
        );
        schedule.request();
        let now = Duration::from_secs(1);
        schedule.wait_for_capacity();
        schedule.request_cursor();
        assert!(!schedule.can_render(now));
        assert_eq!(schedule.deadline(now + Duration::from_secs(1)), None);
        schedule.capacity_available();
        assert!(schedule.can_render(now));
        schedule.submitted();
        schedule.reset();
        assert!(!schedule.pending());
        assert!(schedule.cursor_dirty());
    }
}

#[cfg(test)]
mod idle_cursor_tests {
    use super::*;

    fn presented_desktop() -> (Schedule, Duration, Duration) {
        let mut schedule = Schedule::default();
        let displayed = Duration::from_secs(1);
        let interval = Duration::from_millis(16);
        schedule.request();
        schedule.submitted();
        schedule.set_cursor_plane(true);
        schedule.completed(Some(displayed), Some(interval));
        (schedule, displayed, interval)
    }

    #[test]
    fn cursor_on_an_idle_desktop_is_due_without_a_repaint_timer() {
        let (mut schedule, displayed, interval) = presented_desktop();
        // Past the phase horizon the refresh phase is unknown, so the first motion goes at once.
        let now = displayed + Duration::from_secs(10);
        schedule.request_cursor();
        assert!(schedule.can_render(now));
        schedule.cursor_submitted();
        let next = now + interval;
        schedule.completed(Some(next), Some(interval));
        // Its completion restores the phase, and later motion waits for the commit point.
        schedule.request_cursor();
        let at = schedule.deadline(next).expect("cursor deadline");
        assert_eq!(at, (next + interval).saturating_sub(schedule.commit_lead()));
        assert!(schedule.can_render(at));
        schedule.cursor_updated();
        assert_eq!(schedule.deadline(at), None);
    }

    #[test]
    fn cursor_commits_keep_their_phase_however_long_the_desktop_idles() {
        let (mut schedule, displayed, interval) = presented_desktop();
        let lead = schedule.commit_lead();
        let mut vblank = displayed;
        for _ in 0..20 {
            schedule.request_cursor();
            let at = schedule.deadline(vblank).expect("cursor deadline");
            assert_eq!(at, (vblank + interval).saturating_sub(lead));
            schedule.cursor_submitted();
            vblank += interval;
            schedule.completed(Some(vblank), None);
        }
    }

    #[test]
    fn overdue_cursor_work_keeps_its_phase_at_the_next_refresh() {
        let (mut schedule, displayed, interval) = presented_desktop();
        schedule.request_cursor();
        let deadline = schedule.deadline(displayed).unwrap();
        // Woken within the lead of the refresh, the cursor goes at once.
        let late = deadline + Duration::from_micros(500);
        assert!(schedule.can_render(late));
        assert_eq!(schedule.deadline(late), Some(deadline));
        // Woken after the refresh, committing at once would show no sooner than waiting.
        let missed = displayed + interval + Duration::from_millis(1);
        assert!(!schedule.can_render(missed));
        assert_eq!(schedule.deadline(missed), Some(deadline + interval));
    }

    #[test]
    fn cursor_on_an_active_desktop_leaves_time_for_client_damage() {
        let (mut schedule, displayed, _) = presented_desktop();
        let now = displayed + Duration::from_millis(1);
        schedule.request_cursor();
        let deadline = schedule.deadline(now).unwrap();
        assert!(deadline > now);
        assert!(!schedule.can_render(now));
        schedule.request();
        assert!(schedule.desktop_due(now + Duration::from_millis(1)));
    }
}

#[cfg(test)]
mod contention_tests {
    use super::*;

    fn presented_frames(refresh_hz: u32, pointer_polling: bool) -> u32 {
        let mut schedule = Schedule::default();
        schedule.set_cursor_plane(true);
        let start = Duration::from_secs(1);
        let interval = Duration::from_nanos(1_000_000_000 / u64::from(refresh_hz));
        let turns = refresh_hz * 3;
        let step = Duration::from_micros(125);
        let client_delay = Duration::from_millis(1);
        let cpu = Duration::from_micros(200);
        let mut completion: Option<(Duration, bool)> = None;
        let mut submitted = 0;
        let mut presented = 0;
        schedule.request();
        schedule.submitted();
        schedule.completed(Some(start), Some(interval));

        for turn in 0..=turns {
            let vblank = start + interval * turn;
            if let Some((ready, desktop)) = completion
                && ready <= vblank
            {
                schedule.completed(Some(vblank), Some(interval));
                completion = None;
                presented += u32::from(desktop);
            }
            if turn == turns {
                break;
            }
            let mut committed = false;
            let mut offset = Duration::ZERO;
            while offset < interval {
                let now = vblank + offset;
                if !committed && offset >= client_delay {
                    schedule.request();
                    committed = true;
                }
                if pointer_polling {
                    schedule.request_cursor();
                }
                if schedule.can_render(now) {
                    if schedule.desktop_due(now) {
                        let duration = if turn < refresh_hz {
                            cpu
                        } else {
                            match submitted % 4 {
                                0 => interval * 3 / 4,
                                1 => interval / 12,
                                2 => interval / 2,
                                _ => interval / 8,
                            }
                        };
                        assert!(duration + client_delay + step < interval);
                        completion = Some((now + duration, true));
                        schedule.submitted();
                        submitted += 1;
                    } else {
                        schedule.cursor_submitted();
                        completion = Some((now, false));
                    }
                }
                offset += step;
            }
        }
        presented
    }

    #[test]
    fn variable_gpu_delays_that_fit_a_refresh_preserve_desktop_cadence() {
        let mut results = Vec::new();
        for refresh_hz in [60, 144, 165] {
            for pointer_polling in [false, true] {
                let presented = presented_frames(refresh_hz, pointer_polling);
                eprintln!(
                    "{refresh_hz} Hz, pointer={pointer_polling}: {presented}/{} presentations",
                    refresh_hz * 3
                );
                results.push((presented, refresh_hz * 3));
            }
        }
        assert!(
            results
                .iter()
                .all(|(presented, expected)| presented == expected)
        );
    }
}

#[cfg(test)]
mod long_stall_tests {
    use super::*;

    #[test]
    fn cursor_flips_progress_during_a_multi_refresh_render_without_completing_it() {
        let mut schedule = Schedule::default();
        schedule.set_cursor_plane(true);
        schedule.request();
        schedule.render_started(Duration::ZERO);
        schedule.wait_for_capacity();
        let token = schedule.rendering.map(|prepared| prepared.token);
        let mut clock = Duration::from_millis(17);
        for _ in 1..=8 {
            schedule.request_cursor_damage();
            let now = schedule.deadline(clock).expect("cursor deadline");
            assert!(now < clock + schedule.interval());
            assert!(schedule.cursor_due(now));
            schedule.cursor_submitted();
            schedule.flip_started(now);
            assert!(!schedule.cursor_due(now));
            clock = now + Duration::from_millis(1);
            schedule.completed(Some(clock), None);
            assert_eq!(schedule.rendering.map(|prepared| prepared.token), token);
            assert!(!schedule.desktop_due(clock));
        }
        schedule.submitted();
        assert!(schedule.pending());
        assert!(schedule.rendering.is_none());
        schedule.completed(Some(Duration::from_millis(160)), None);
        assert!(!schedule.pending());
    }

    #[test]
    fn overdue_flip_admits_one_latest_snapshot_and_retains_damage_under_backpressure() {
        let mut schedule = Schedule::default();
        let now = Duration::from_secs(1);
        schedule.request();
        schedule.submitted();
        schedule.flip_started(now);
        schedule.request_damage();
        assert!(!schedule.desktop_due(now));
        let overdue = now + schedule.interval * 3;
        assert!(schedule.desktop_due(overdue));
        schedule.render_started(Duration::ZERO);
        for _ in 0..1000 {
            schedule.request_damage();
            assert!(!schedule.desktop_due(overdue));
        }
        schedule.completed(Some(overdue), None);
        assert!(!schedule.pending());
        assert!(schedule.rendering.is_some());
        assert!(!schedule.desktop_due(overdue));
        schedule.submitted();
        schedule.flip_started(overdue);
        schedule.completed(Some(overdue + schedule.interval), None);
        assert!(schedule.desktop_due(overdue + schedule.interval));
        schedule.submitted();
        schedule.completed(None, None);
        assert_eq!(schedule.deadline(overdue), None);
    }

    #[test]
    fn sustained_render_waits_enable_overlap_and_quick_recovery_restores_shallow_admission() {
        let mut schedule = Schedule::default();
        let now = Duration::from_secs(1);
        let slow = schedule.interval / 2;
        schedule.request();
        schedule.submitted();
        schedule.flip_started(now);
        schedule.request_damage();
        assert!(!schedule.desktop_due(now));
        for _ in 1..SLOW_WAITS {
            schedule.observe_render_wait(schedule.interval * 4);
            assert!(
                !schedule.desktop_due(now),
                "isolated slow frames keep shallow admission"
            );
        }
        schedule.observe_render_wait(slow);
        assert!(schedule.desktop_due(now));
        schedule.render_started(Duration::ZERO);
        assert!(!schedule.desktop_due(now));
        schedule.observe_render_wait(Duration::from_micros(100));
        schedule.completed(Some(now), None);
        schedule.submitted();
        schedule.flip_started(now);
        schedule.request_damage();
        assert!(!schedule.desktop_due(now));
        schedule.observe_render_wait(slow);
        assert!(
            !schedule.desktop_due(now),
            "one quick frame in the window disables overlap"
        );
    }

    #[test]
    fn empty_overlap_does_not_release_an_earlier_flip() {
        let mut schedule = Schedule::default();
        schedule.request();
        schedule.submitted();
        schedule.flip_started(Duration::ZERO);
        schedule.request();
        schedule.empty(Duration::from_secs(1));
        assert!(schedule.pending());
        schedule.completed(None, None);
        assert!(!schedule.pending());
    }

    #[test]
    fn cancel_and_resume_preserve_pending_flip_and_retry_latest_damage() {
        for reset in [false, true] {
            let mut schedule = Schedule::default();
            schedule.request();
            schedule.submitted();
            schedule.flip_started(Duration::ZERO);
            schedule.request();
            schedule.render_started(Duration::ZERO);
            schedule.cancel_render();
            assert!(schedule.rendering.is_none());
            assert!(schedule.pending());
            if reset {
                schedule.reset();
                assert!(!schedule.pending());
            } else {
                schedule.resume();
                assert!(schedule.pending());
                schedule.completed(None, None);
            }
            assert!(schedule.desktop_due(Duration::from_secs(1)));
        }
    }

    #[test]
    fn shared_capacity_rotates_mixed_refresh_outputs_even_after_long_stalls() {
        let mut admitted = [Duration::ZERO; 2];
        let mut counts = [0; 2];
        for turn in 1..=200 {
            let now = Duration::from_millis(turn * 23);
            let order = admission_order(admitted.iter().enumerate().map(|(index, last)| {
                (
                    index,
                    *last,
                    Some(now + Duration::from_millis(if index == 0 { 6 } else { 14 })),
                )
            }));
            // Only one of the two shared slots became free on this turn.
            let selected = order[0];
            admitted[selected] = now;
            counts[selected] += 1;
            assert!(i32::abs(counts[0] - counts[1]) <= 1);
        }
        assert_eq!(counts, [100, 100]);
    }
}
