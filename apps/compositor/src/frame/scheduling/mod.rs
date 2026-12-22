//! Presentation admission and deadlines are independent per output; idle outputs have no deadline.
#[cfg(test)]
mod tests;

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
