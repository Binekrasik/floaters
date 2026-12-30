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

fn monotonic_now() -> Duration {
    smithay::utils::Clock::<smithay::utils::Monotonic>::new()
        .now()
        .into()
}

#[derive(Clone, Copy, Debug)]
struct DesktopFrame {
    started: Duration,
    /// First scene damage included in this frame; absent when only the overlay asked for it.
    damaged_at: Option<Duration>,
    /// Target refresh when the frame started without a pending flip.
    aim: Option<Duration>,
    /// Whether late latching delayed its start. Never set for damage that came after the
    /// latch point.
    latched: bool,
}

#[derive(Clone, Copy, Debug)]
struct Prepared {
    token: FrameToken,
    frame: DesktopFrame,
}

/// What decides when a prepared desktop frame goes to KMS.
#[derive(Clone, Copy, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about the frame and its output"
)]
pub(crate) struct PreparedState {
    /// Whether the GPU finished it.
    pub(crate) ready: bool,
    /// Whether KMS accepts a commit with an unsignaled render fence.
    pub(crate) fencing: bool,
    pub(crate) hardware_cursor: bool,
    pub(crate) allow_tearing: bool,
}

enum Presentation {
    Desktop(DesktopFrame),
    /// Only a new cursor position or image, with when cursor dirtiness first arrived.
    Cursor {
        dirty_at: Option<Duration>,
    },
}

/// Extra lead after misses, which shrinks again after sustained runs of flips on time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Penalty {
    extra: Duration,
    /// Flips on time since the last miss or decay step.
    hits: u32,
}
impl Penalty {
    fn miss(&mut self, step: Duration, limit: Duration) {
        self.hits = 0;
        self.extra = self.extra.saturating_add(step).min(limit);
    }
    fn hit(&mut self) {
        if self.extra.is_zero() {
            return;
        }
        self.hits += 1;
        if self.hits >= PENALTY_DECAY_HITS {
            self.hits = 0;
            let step = (self.extra / 4).max(PENALTY_DECAY_MIN);
            self.extra = self.extra.saturating_sub(step);
        }
    }
}

/// How many recent render waits must reach half the refresh interval before a preparation may
/// overlap a pending flip, so one slow frame does not enable overlap.
const SLOW_WAITS: usize = 3;
/// Render waits that count as recent. A GPU that is behind still finishes a frame quickly now and
/// then, and without overlap the one after it would start too late.
const RECENT_WAITS: usize = 16;
/// Recent frame costs (CPU render, submission to GPU completion and KMS commit CPU) the latch
/// lead covers.
const LATCH_COSTS: usize = 16;
/// Least time the latch lead keeps beyond the slowest recent frame cost, for the commit and
/// wakeup jitter under ordinary scheduling.
const LATCH_MARGIN: Duration = Duration::from_micros(1500);
/// Least time the latch lead keeps under real-time scheduling, where wakeup jitter stays near
/// 0.1 ms instead of a full scheduler tick, leaving headroom above real KMS deadlines and brief
/// CPU render spikes.
const REALTIME_LATCH_MARGIN: Duration = Duration::from_micros(1250);
/// Most proportional headroom added on top of the slowest recent frame cost, so a high GPU
/// wait covered by the 16-frame peak does not add several extra milliseconds of lead.
const MAX_COST_HEADROOM: Duration = Duration::from_millis(1);
/// How long before its target refresh a commit goes to KMS when the schedule picks the
/// moment: cursor-only flips, finished desktop frames that carry the hardware cursor, and
/// frames still rendering, which go with their fence. Every refresh then samples the
/// cursor position at the same phase, so its motion stays even whichever kind of commit
/// shows it.
const COMMIT_LEAD: Duration = Duration::from_micros(1500);
/// The same lead while the event loop runs in real time.
const REALTIME_COMMIT_LEAD: Duration = Duration::from_micros(1250);
/// Largest single-miss step added to `latch_penalty`, keeping 60 Hz misses from jumping four
/// milliseconds at once while preserving the full quarter-interval step at 120 Hz and above.
const MAX_LATCH_PENALTY_STEP: Duration = Duration::from_millis(2);
/// Largest single-miss step added to `commit_penalty`.
const MAX_COMMIT_PENALTY_STEP: Duration = Duration::from_millis(1);
/// Refresh interval at or below which real-time event loops wake frequently enough to stay
/// out of deep CPU sleep states, allowing tighter commit and latch margins.
const FAST_REFRESH_INTERVAL: Duration = Duration::from_millis(10);
/// Wakeup tolerance for counting a non-fenced commit as having gone out on time for its
/// target refresh; commits sent closer to the refresh than `commit_lead - COMMIT_AIM_TOLERANCE`
/// were triggered by late-arriving damage and must not lengthen `commit_penalty`.
const COMMIT_AIM_TOLERANCE: Duration = Duration::from_micros(250);
/// How long before its refresh a frame must finish on the GPU for a fenced commit to make it.
const FENCE_MARGIN: Duration = Duration::from_micros(500);
/// How much the latch lead gives up per frame once slow frames are past, as a fraction of the
/// refresh. A sudden change would show as a jump of the windows that move with the pointer.
const LEAD_DECAY: u32 = 64;
/// The same fraction while frames overlap. How long the GPU takes then follows the phase between
/// a busy client's frames and the refresh, so the slowest frames return only after a while.
const OVERLAP_LEAD_DECAY: u32 = 512;
/// How long the latest presentation predicts later refreshes. Display and CPU clocks drift
/// apart by tens of parts per million, so the extrapolated phase stays well within the
/// commit lead for this long; an older one could put a commit point after the real refresh.
const PHASE_HORIZON: Duration = Duration::from_secs(1);
/// How much later than aimed for a flip may show before it counts as a miss.
const MISS_TOLERANCE: Duration = Duration::from_millis(1);
/// Consecutive on-time flips required before a [`Penalty`] decays one step.
const PENALTY_DECAY_HITS: u32 = 60;
/// Minimum step by which a [`Penalty`] decays.
const PENALTY_DECAY_MIN: Duration = Duration::from_micros(100);

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-output frame scheduling flags"
)]
pub(crate) struct Schedule {
    scheduler: FrameScheduler,
    pending: Option<Presentation>,
    rendering: Option<Prepared>,
    pending_since: Option<Duration>,
    /// The refresh the pending flip was committed for, unless it had to wait for the GPU or
    /// went out after the scheduled commit point.
    commit_aim: Option<Duration>,
    /// Target refresh and remaining time of a non-fenced commit that went out past the
    /// scheduled commit point, used to learn how close to a refresh this output still flips.
    late_commit: Option<(Duration, Duration)>,
    /// Largest late-commit margin observed to miss its target refresh on this output; commits
    /// strictly closer to a refresh than this wait for the following refresh instead of
    /// locking out fresher frames for two refreshes.
    missed_commit_lead: Duration,
    /// Most recent render waits, newest first.
    render_waits: [Duration; RECENT_WAITS],
    /// Most recent frame costs, in a ring starting anywhere.
    costs: [Duration; LATCH_COSTS],
    next_cost: usize,
    /// Frame costs recorded so far, up to [`LATCH_COSTS`].
    cost_samples: usize,
    /// The frame cost the latch lead covers: at least the slowest recent one.
    covered_cost: Duration,
    /// Extra latch lead after frames that weren't finished for the refresh they were latched for.
    latch_penalty: Penalty,
    /// Extra commit lead after commits that missed the next refresh with nothing left to render.
    commit_penalty: Penalty,
    /// When damage first arrived since the latest desktop frame started. Requests of the
    /// performance overlay set nothing.
    damaged_at: Option<Duration>,
    cursor_dirty: bool,
    /// When the current pending cursor update first arrived.
    cursor_dirty_at: Option<Duration>,
    hardware_cursor: bool,
    /// Whether the display refreshes when a flip arrives rather than at fixed times.
    variable_refresh: bool,
    /// Whether no frame starts before the pending flip completed.
    waits_for_flip: bool,
    /// Whether the output is currently scanning a client buffer out directly.
    direct_scanout: bool,
    /// Whether the event loop is currently running under real-time scheduling.
    realtime: bool,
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
            commit_aim: None,
            late_commit: None,
            missed_commit_lead: Duration::ZERO,
            render_waits: [Duration::ZERO; RECENT_WAITS],
            costs: [Duration::ZERO; LATCH_COSTS],
            next_cost: 0,
            cost_samples: 0,
            covered_cost: Duration::ZERO,
            latch_penalty: Penalty::default(),
            commit_penalty: Penalty::default(),
            damaged_at: None,
            cursor_dirty: false,
            cursor_dirty_at: None,
            hardware_cursor: false,
            variable_refresh: false,
            waits_for_flip: false,
            direct_scanout: false,
            realtime: false,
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
    /// without one or once it is [`PHASE_HORIZON`] old. A variable refresh display shows a flip
    /// at once after its shortest refresh, so no refresh is scheduled past that.
    pub(crate) fn target(&self, now: Duration) -> Option<Duration> {
        let previous = self.presentation?;
        if self.variable_refresh {
            return Some(previous.saturating_add(self.interval)).filter(|earliest| now < *earliest);
        }
        let elapsed = now.saturating_sub(previous);
        if elapsed >= PHASE_HORIZON {
            return None;
        }
        let intervals =
            u32::try_from(elapsed.as_nanos() / self.interval.as_nanos()).unwrap_or(u32::MAX);
        Some(previous.saturating_add(self.interval.saturating_mul(intervals.saturating_add(1))))
    }
    /// The latest refresh a flip committed at `now` should show on. A variable refresh display
    /// past its shortest refresh may first finish showing the previous frame once more.
    pub(crate) fn commit_target(&self, now: Duration) -> Option<Duration> {
        self.target(now).or_else(|| {
            (self.variable_refresh && self.presentation.is_some())
                .then(|| now.saturating_add(self.interval))
        })
    }
    /// The output's refresh interval, from its latest completion or a 60 Hz default.
    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }
    pub(crate) fn request(&mut self) {
        if self.damaged_at.is_none() {
            self.damaged_at = Some(monotonic_now());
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
        if !self.cursor_dirty && self.cursor_dirty_at.is_none() {
            self.cursor_dirty_at = Some(monotonic_now());
        }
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
    pub(crate) fn set_variable_refresh(&mut self, variable: bool) {
        self.variable_refresh = variable;
    }
    /// Keeps frames from starting while a flip is pending, however late it is. An early start only
    /// helps frames that take the GPU long. Any other would show content from before the flip,
    /// a refresh older than a frame latched after it.
    pub(crate) fn set_waits_for_flip(&mut self, waits: bool) {
        self.waits_for_flip = waits;
    }
    /// Notes whether the output scans a client buffer out directly. Entering direct scanout drops
    /// composited GPU cost history and penalties so latching tightens immediately.
    pub(crate) fn set_direct_scanout(&mut self, direct: bool) {
        if direct && !self.direct_scanout {
            self.costs = [Duration::ZERO; LATCH_COSTS];
            self.covered_cost = Duration::ZERO;
            self.latch_penalty = Penalty::default();
            self.render_waits = [Duration::ZERO; RECENT_WAITS];
        }
        self.direct_scanout = direct;
    }
    /// Drops composited GPU cost history and penalties when adaptive composition switches between
    /// the graphics and compute queues, so the new lane is measured cleanly instead of inheriting
    /// the old queue's peaks or misses.
    pub(crate) fn composition_lane_changed(&mut self) {
        if self.direct_scanout {
            return;
        }
        self.costs = [Duration::ZERO; LATCH_COSTS];
        self.next_cost = 0;
        self.cost_samples = 0;
        self.covered_cost = Duration::ZERO;
        self.latch_penalty = Penalty::default();
        self.render_waits = [Duration::ZERO; RECENT_WAITS];
    }
    /// Notes whether the event loop currently runs under real-time scheduling.
    pub(crate) fn set_realtime(&mut self, realtime: bool) {
        self.realtime = realtime;
    }
    fn base_commit_lead(&self) -> Duration {
        if self.realtime && self.interval <= FAST_REFRESH_INTERVAL {
            REALTIME_COMMIT_LEAD
        } else {
            COMMIT_LEAD
        }
    }
    fn base_latch_margin(&self) -> Duration {
        if self.realtime && self.interval <= FAST_REFRESH_INTERVAL {
            REALTIME_LATCH_MARGIN
        } else {
            LATCH_MARGIN
        }
    }
    /// Enables immediate (unlatched) rendering while a fullscreen tearing client drives this output.
    pub(crate) fn set_tearing(&mut self, tearing: bool) {
        self.tearing = tearing;
    }
    /// Whether a frame still rendering should wait for its fence in userspace instead of
    /// going to KMS with it: the output shows a hardware cursor and each of the latest
    /// render waits exceeded two refreshes. Desktop frames then can't show on every refresh
    /// anyway, and a fenced commit would block cursor-only commits for as long.
    pub(crate) fn hold_fenced_commit(&self) -> bool {
        self.hardware_cursor
            && self
                .render_waits
                .iter()
                .take(SLOW_WAITS)
                .all(|wait| *wait > self.interval.saturating_mul(2))
    }
    /// The most a frame may cost to start right after one refresh and still show on the next.
    fn longest_fitting_cost(&self) -> Duration {
        self.interval
            .saturating_sub(self.base_latch_margin().min(self.interval / 4))
    }
    /// Whether the GPU is so far behind that a desktop frame starts while the flip of the one
    /// before it is still pending. Its content is then a refresh older when it shows, so frames
    /// only overlap while some take too long to be rendered between two refreshes.
    pub(crate) fn overlapping(&self) -> bool {
        self.covered_cost > self.longest_fitting_cost()
            && self
                .render_waits
                .iter()
                .filter(|wait| **wait >= self.interval / 2)
                .count()
                >= SLOW_WAITS
    }
    pub(crate) fn cursor_dirty(&self) -> bool {
        self.cursor_dirty
    }
    pub(crate) fn cursor_updated(&mut self) {
        self.cursor_dirty = false;
        self.cursor_dirty_at = None;
    }
    pub(crate) fn cursor_submitted(&mut self) {
        self.cursor_dirty = false;
        let dirty_at = self.cursor_dirty_at.take();
        self.pending = Some(Presentation::Cursor { dirty_at });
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
        if self.waits_for_flip {
            return None;
        }
        let since = self.pending_since?;
        if !self.overlapping() {
            return Some(since.saturating_add(self.interval));
        }
        // The overlapping frame cannot show before the refresh after the pending flip's
        // target; latch it to start only as early as its lead requires. Requiring `SLOW_WAITS`
        // samples (rather than `LATCH_COSTS`) avoids back-to-back queue pileups right after a
        // composition lane switch while overlap is already active.
        let Some(next_refresh) = self
            .target(since)
            .filter(|_| {
                !self.tearing
                    && !self.variable_refresh
                    && self.cost_samples >= SLOW_WAITS
                    && self.presents_every_refresh(since)
            })
            .map(|pending_target| pending_target.saturating_add(self.interval))
        else {
            return Some(since);
        };
        let start = next_refresh.saturating_sub(self.latch_lead());
        Some(start.clamp(since, since.saturating_add(self.interval)))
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
    fn slowest_cost(&self) -> Duration {
        self.costs.iter().max().copied().unwrap_or_default()
    }
    fn fastest_cost(&self) -> Duration {
        self.costs.iter().min().copied().unwrap_or_default()
    }
    /// How long before a refresh a latched frame starts rendering: the covered frame cost with
    /// up to a quarter (capped at [`MAX_COST_HEADROOM`]) on top, the commit lead or latch margin
    /// if that is longer, and any miss penalty.
    pub(crate) fn latch_lead(&self) -> Duration {
        let headroom = (self.covered_cost / 4).min(MAX_COST_HEADROOM);
        self.covered_cost
            .saturating_add(headroom)
            .saturating_add(self.commit_lead().max(self.base_latch_margin()))
            .saturating_add(self.latch_penalty.extra)
    }
    fn presents_every_refresh(&self, now: Duration) -> bool {
        self.desktop_presentation
            .is_some_and(|previous| now.saturating_sub(previous) < self.interval.saturating_mul(2))
    }
    /// While the output presents every refresh, a desktop frame starts [`Self::latch_lead`]
    /// before the next refresh instead of right after the previous one, so it samples input
    /// and client content as late as it can still make that refresh. Absent when the
    /// output was idle, fewer than [`LATCH_COSTS`] frame costs are known, or the lead
    /// covers the whole interval, which renders at once.
    fn latch_deadline(&self, now: Duration) -> Option<Duration> {
        if self.tearing || self.cost_samples < LATCH_COSTS || !self.presents_every_refresh(now) {
            return None;
        }
        let target = self.target(now)?;
        let lead = self.latch_lead();
        if !self.variable_refresh
            && !self.missed_commit_lead.is_zero()
            && target.saturating_sub(now) < self.missed_commit_lead
        {
            let next = target.saturating_add(self.interval);
            return Some(if lead < self.interval {
                next.saturating_sub(lead)
            } else {
                target
            });
        }
        if lead >= self.interval {
            return None;
        }
        Some(target.saturating_sub(lead))
    }
    /// How long before its target refresh a scheduled commit goes to KMS: [`COMMIT_LEAD`]
    /// (or [`REALTIME_COMMIT_LEAD`] in real time) up to a quarter refresh, plus any miss
    /// penalty, up to half a refresh in all.
    pub(crate) fn commit_lead(&self) -> Duration {
        self.base_commit_lead()
            .min(self.interval / 4)
            .saturating_add(self.commit_penalty.extra)
            .min(self.interval / 2)
    }
    /// The least commit lead that lets overlapping frames keep up. Each one starts once the
    /// one before it is committed and has until the end of the next refresh, so when it
    /// takes longer than a refresh, the commit has to leave it that much more time.
    fn overlap_lead(&self, now: Duration) -> Duration {
        if !self.overlapping() || !self.presents_every_refresh(now) {
            return Duration::ZERO;
        }
        self.covered_cost
            .saturating_add(FENCE_MARGIN)
            .saturating_sub(self.interval)
            .min(self.interval)
    }
    /// When a commit that shows the cursor goes to KMS: [`Self::commit_lead`] before the next
    /// refresh, or at `now` when none is scheduled. A time before `now` means at once.
    ///
    /// Always the next refresh, also for a frame that missed the one it was rendered for:
    /// committing that right after a refresh would show it no sooner, with a cursor position
    /// most of a refresh older than its neighbours'.
    pub(crate) fn commit_at(&self, now: Duration) -> Duration {
        let lead = self.commit_lead().max(self.overlap_lead(now));
        self.target(now)
            .map_or(now, |refresh| refresh.saturating_sub(lead))
    }
    /// When the prepared frame goes to KMS, `None` while a flip is pending or the frame has to
    /// wait for the GPU first. A frame with the hardware cursor waits for
    /// [`Self::commit_at`], also once it is finished: going early would not show it sooner, and
    /// until then a cursor-only flip can still go instead.
    ///
    /// An unfinished frame goes with its render fence, so the kernel flips on the first refresh
    /// after the GPU is done and the next frame can start. A late one holds back the cursor,
    /// which costs that a refresh but never the windows. Two kinds stay in userspace while
    /// unfinished:
    /// - One that can't make this refresh, while no other frame waits for it to go. It shows
    ///   just as soon from the next commit point, and a new cursor position goes first.
    /// - Any frame once each takes over two refreshes. They go as soon as they are finished,
    ///   because the next one can't start before.
    pub(crate) fn prepared_commit_at(
        &self,
        frame: PreparedState,
        now: Duration,
    ) -> Option<Duration> {
        if self.pending() {
            return None;
        }
        let hold = self.hold_fenced_commit();
        if !frame.ready {
            let cursor_first = self.cursor_dirty
                && !self.overlapping()
                && self.rendering.as_ref().is_some_and(|prepared| {
                    !self.finishes_in_time(prepared.frame.started, self.fastest_cost(), now)
                });
            if !frame.fencing || hold || cursor_first {
                return None;
            }
        }
        Some(if frame.hardware_cursor && !frame.allow_tearing && !hold {
            self.commit_at(now)
        } else {
            now
        })
    }
    /// Whether a desktop frame started at `started` that takes `cost` can still carry the
    /// cursor to the refresh that a commit at `now` reaches. Without a scheduled refresh it may
    /// take half of one.
    fn finishes_in_time(&self, started: Duration, cost: Duration, now: Duration) -> bool {
        let latest = self
            .target(now)
            .map_or(started.saturating_add(self.interval / 2), |refresh| {
                refresh.saturating_sub(FENCE_MARGIN)
            });
        started.saturating_add(cost).max(now) <= latest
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
    /// Records the CPU render, submission to GPU completion and KMS commit time of the pending
    /// desktop frame, just before [`Self::completed`].
    pub(crate) fn observe_frame_cost(&mut self, cost: Duration) {
        if let Some(slot) = self.costs.get_mut(self.next_cost) {
            *slot = cost;
        }
        self.next_cost = (self.next_cost + 1) % LATCH_COSTS;
        self.cost_samples = (self.cost_samples + 1).min(LATCH_COSTS);
        let kept = if self.overlapping() {
            self.covered_cost
                .saturating_sub(self.interval / OVERLAP_LEAD_DECAY)
        } else {
            // Above this cost the lead covers the whole refresh and nothing is latched, so
            // giving that part up at once doesn't show.
            let available = self.interval.saturating_sub(self.base_latch_margin());
            let latchable = (available * 4 / 5).max(available.saturating_sub(MAX_COST_HEADROOM));
            self.covered_cost
                .min(latchable)
                .saturating_sub(self.interval / LEAD_DECAY)
        };
        self.covered_cost = kept.max(self.slowest_cost());
    }
    fn cursor_deadline(&self, now: Duration) -> Option<Duration> {
        if !self.hardware_cursor || !self.cursor_dirty || self.pending() {
            return None;
        }
        // A desktop frame that starts in time carries the cursor. A prepared one shares this
        // commit point, and the cursor goes alone if that frame isn't finished by then.
        if self.desktop_deadline(now).is_some_and(|start| {
            self.finishes_in_time(start.max(self.retry), self.slowest_cost(), now)
        }) {
            return None;
        }
        let commit = self.commit_at(now);
        if !self.variable_refresh
            && !self.missed_commit_lead.is_zero()
            && commit <= now
            && let Some(refresh) = self.target(now)
            && refresh.saturating_sub(now) < self.missed_commit_lead
            && self
                .cursor_dirty_at
                .is_some_and(|at| at > commit && at <= now)
        {
            let next = refresh.saturating_add(self.interval);
            let lead = self.commit_lead().max(self.overlap_lead(now));
            return Some(next.saturating_sub(lead));
        }
        Some(commit)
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
                    started: Duration::ZERO,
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
        self.cursor_dirty_at = None;
    }
    /// Starts a desktop frame at `now`. A frame rendered while no flip is pending aims for
    /// the next refresh, and an overlap-latched frame aims for the refresh after the pending
    /// flip; missing a latched refresh lengthens the latch lead.
    pub(crate) fn render_started(&mut self, now: Duration) {
        assert!(self.rendering.is_none(), "one prepared desktop per output");
        let damaged_at = self.damaged_at.take();
        let (aim, latched) = if self.pending() {
            let overlap = self.overlap_deadline();
            let delayed =
                overlap.is_some_and(|start| self.pending_since.is_some_and(|since| start > since));
            let aim = delayed
                .then(|| self.pending_since.and_then(|since| self.target(since)))
                .flatten()
                .map(|target| target.saturating_add(self.interval));
            let latched = delayed
                && overlap.is_some_and(|start| damaged_at.is_none_or(|damaged| damaged <= start));
            (aim, latched)
        } else {
            let latched = self
                .latch_deadline(now)
                .is_some_and(|latch| damaged_at.is_none_or(|damaged| damaged <= latch));
            (self.target(now), latched)
        };
        if let Some(token) = self.scheduler.begin_frame() {
            self.rendering = Some(Prepared {
                token,
                frame: DesktopFrame {
                    started: now,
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
    /// Records the KMS commit at `now` of the pending flip, which is `fenced` while the GPU
    /// still renders it.
    pub(crate) fn flip_started(&mut self, now: Duration, fenced: bool) {
        let refresh = self.target(now);
        self.pending_since = Some(now);
        self.commit_aim = None;
        self.late_commit = None;
        if !fenced && let Some(refresh) = refresh {
            let remaining = refresh.saturating_sub(now);
            let scheduled_at = refresh.saturating_sub(self.commit_lead());
            let scheduled_floor = self.commit_lead().saturating_sub(COMMIT_AIM_TOLERANCE);
            let scheduled_cursor = matches!(
                self.pending,
                Some(Presentation::Cursor { dirty_at: Some(at) }) if at <= scheduled_at
            );
            if remaining >= scheduled_floor || scheduled_cursor {
                self.commit_aim = Some(refresh);
            } else {
                self.late_commit = Some((refresh, remaining));
            }
        }
        if let Some(Presentation::Desktop(frame)) = &mut self.pending
            && frame.aim.is_some_and(|aim| now >= aim)
        {
            frame.latched = false;
        }
    }
    /// Keeps the current frame and flip from lengthening any lead when they miss their refresh.
    /// For after a KMS call that waited for another output: no earlier start or commit would
    /// have made up for that.
    pub(crate) fn excuse_misses(&mut self) {
        self.commit_aim = None;
        self.late_commit = None;
        if let Some(Presentation::Desktop(frame)) = &mut self.pending {
            frame.latched = false;
        }
        if let Some(prepared) = &mut self.rendering {
            prepared.frame.latched = false;
        }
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
        self.cursor_dirty_at = None;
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
        let commit_aim = self.commit_aim.take();
        let late_commit = self.late_commit.take();
        let desktop = match self.pending.take() {
            Some(Presentation::Desktop(frame)) => Some(frame),
            Some(Presentation::Cursor { .. }) | None => None,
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
                    if presentation <= aim.saturating_add(MISS_TOLERANCE) {
                        self.latch_penalty.hit();
                    } else if frame.latched && commit_aim.is_none_or(|committed| committed > aim) {
                        self.latch_penalty.miss(
                            (self.interval / 4).min(MAX_LATCH_PENALTY_STEP),
                            self.interval,
                        );
                    }
                }
            }
            if let Some(aim) = commit_aim {
                if presentation <= aim.saturating_add(MISS_TOLERANCE) {
                    self.commit_penalty.hit();
                } else {
                    self.commit_penalty.miss(
                        (self.interval / 8).min(MAX_COMMIT_PENALTY_STEP),
                        self.interval / 2,
                    );
                }
            }
            if let Some((refresh, margin)) = late_commit {
                if presentation > refresh.saturating_add(MISS_TOLERANCE) {
                    let cap = self.commit_lead().saturating_sub(COMMIT_AIM_TOLERANCE);
                    self.missed_commit_lead = self.missed_commit_lead.max(margin).min(cap);
                } else {
                    self.missed_commit_lead = self.missed_commit_lead.min(margin);
                }
            }
        }
        if let Some(refresh) = refresh.filter(|refresh| !refresh.is_zero()) {
            self.interval = refresh;
        }
        frame_time
    }
    pub(crate) fn reset(&mut self) {
        self.latch_penalty = Penalty::default();
        self.commit_penalty = Penalty::default();
        self.commit_aim = None;
        self.late_commit = None;
        self.missed_commit_lead = Duration::ZERO;
        self.cost_samples = 0;
        self.covered_cost = Duration::ZERO;
        self.direct_scanout = false;
        self.hardware_cursor = false;
        self.cursor_dirty = true;
        self.cursor_dirty_at = None;
        self.pending = None;
        self.cancel_render();
        self.damaged_at = None;
        self.render_waits = [Duration::ZERO; RECENT_WAITS];
        self.presentation = None;
        self.desktop_presentation = None;
        self.retry = Duration::ZERO;
        self.capacity_blocked = false;
        self.request();
    }
    pub(crate) fn resume(&mut self) {
        // An outstanding KMS flip still owns its completion event across session activation.
        self.late_commit = None;
        self.missed_commit_lead = Duration::ZERO;
        self.render_waits = [Duration::ZERO; RECENT_WAITS];
        self.presentation = None;
        self.desktop_presentation = None;
        self.retry = Duration::ZERO;
        self.capacity_blocked = false;
        self.cursor_dirty = true;
        self.cursor_dirty_at = None;
        self.request();
    }
}
