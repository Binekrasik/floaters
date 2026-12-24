use super::*;
use crate::animation::transition::{FADE_IN_DURATION, WINDOW_EASING, cubic_bezier};
use smithay::{
    backend::renderer::element::{Element, Kind},
    utils::{Rectangle, Transform},
};

const SETTLE_TIME: Duration = Duration::from_millis(300);

struct Desktop {
    policy: WindowManager,
    animations: Animations,
    id: WindowId,
    snapshot: Snapshot,
    pill: VisualRect,
}
impl Desktop {
    fn new(now: Instant) -> Self {
        let mut policy = WindowManager::new(4);
        policy
            .add_output(OutputId(1), Rect::new(0, 0, 1280, 800).unwrap())
            .unwrap();
        let rect = Rect::new(100, 100, 400, 300).unwrap();
        let id = policy
            .create_window(OutputId(1), WorkspaceId(0), rect)
            .unwrap();
        let mut desktop = Self {
            policy,
            animations: Animations::default(),
            id,
            snapshot: Snapshot {
                rect: Some(rect),
                ..Snapshot::default()
            },
            pill: VisualRect::from(Rect::new(260, 756, 180, 44).unwrap()).faded(),
        };
        desktop.sync(now, false);
        desktop
    }
    fn sync(&mut self, now: Instant, interactive: bool) {
        self.animations.sync_window(
            self.id,
            Tracked::new(
                self.policy.window(self.id).unwrap(),
                self.policy.is_visible(self.id),
            ),
            &mut self.snapshot,
            MinimizeTarget {
                rect: self.pill,
                edge: Edge::Bottom,
            },
            now,
            interactive,
        );
    }
    fn visual(&self, now: Instant) -> VisualRect {
        self.animations
            .departing
            .iter()
            .find(|outgoing| outgoing.id == self.id)
            .map_or_else(
                || {
                    self.animations.rect(
                        self.id,
                        self.policy.window(self.id).unwrap().geometry(),
                        now,
                    )
                },
                |outgoing| outgoing.transition.sample(now),
            )
    }
}

#[test]
fn window_transitions_use_a_monotonic_bezier_for_geometry_and_opacity() {
    assert!((cubic_bezier(0.125, [0.0, 0.0, 0.0, 1.0]) - 0.5).abs() < 0.000_001);
    assert_eq!(cubic_bezier(0.0, WINDOW_EASING), 0.0);
    assert_eq!(cubic_bezier(1.0, WINDOW_EASING), 1.0);
    let mut previous = 0.0;
    for step in 1..=100 {
        let value = cubic_bezier(f64::from(step) / 100.0, WINDOW_EASING);
        assert!((previous..=1.0).contains(&value));
        previous = value;
    }
    let now = Instant::now();
    for kind in [
        TransitionKind::Open,
        TransitionKind::Close,
        TransitionKind::Minimize(Edge::Bottom),
        TransitionKind::Restore,
        TransitionKind::Maximize,
        TransitionKind::MaximizedResizeRetarget,
        TransitionKind::RestoreMaximized,
        TransitionKind::Placement,
    ] {
        let motion = Transition {
            settings: crate::config::schema::Animations::default(),
            from: VisualRect::from(Rect::new(100, 100, 400, 300).unwrap()).faded(),
            to: Rect::new(500, 600, 200, 100).unwrap().into(),
            started: now,
            kind,
        };
        assert_eq!(motion.sample(now), motion.from);
        let end = motion.sample(now + kind.duration());
        for (quarter, expected) in [(1, 0.684_427_385), (2, 0.902_234_471), (3, 0.981_301_256)] {
            let visual = motion.sample(now + kind.duration() / 4 * quarter);
            let progress = (visual.x - motion.from.x) / (end.x - motion.from.x);
            assert!((progress - expected).abs() < 0.000_001);
        }
        let fading = motion.sample(now + kind.fade_duration() / 2);
        assert!((fading.opacity - 0.902_234_5).abs() < 0.000_001);
    }
}

#[test]
fn opening_finishes_fading_before_geometry_settles() {
    let now = Instant::now();
    let rect = VisualRect::from(Rect::new(100, 100, 400, 300).unwrap());
    let kind = TransitionKind::Open;
    let motion = Transition {
        settings: crate::config::schema::Animations::default(),
        from: rect.inset(0.8).faded(),
        to: rect,
        started: now,
        kind,
    };
    assert_eq!(
        motion.sample(now.checked_sub(Duration::from_millis(1)).unwrap()),
        motion.from
    );
    let fading = motion.sample(now + FADE_IN_DURATION / 2);
    assert!(fading.opacity > 0.0 && fading.opacity < 1.0);
    let opaque = motion.sample(now + FADE_IN_DURATION);
    assert_eq!(opaque.opacity, 1.0);
    assert!(opaque.w < rect.w);
    let before_end = now
        + kind
            .duration()
            .checked_sub(Duration::from_nanos(1))
            .unwrap();
    assert!(!motion.finished(before_end));
    assert_eq!(motion.sample(now + kind.duration()), rect);
    assert!(motion.finished(now + kind.duration()));
}

#[test]
fn minimize_reaches_taskbar_at_the_same_scale_and_releases_its_snapshot_immediately() {
    let now = Instant::now();
    let mut desktop = Desktop::new(now);
    let now = now + SETTLE_TIME;
    desktop.policy.minimize(desktop.id).unwrap();
    desktop.sync(now, false);
    let duration = TransitionKind::Minimize(Edge::Bottom).duration();
    assert_eq!(duration, Duration::from_millis(167));
    let midway = desktop.visual(now + duration / 2);
    assert!(midway.opacity > 0.0 && midway.opacity < 1.0);
    let centre = |visual: VisualRect| visual.x + visual.w / 2.0;
    assert!(centre(midway) > 300.0 && centre(midway) < centre(desktop.pill));
    for milliseconds in 0..=167 {
        let visual = desktop.visual(now + Duration::from_millis(milliseconds));
        assert!(visual.y + visual.h <= desktop.pill.y + 0.000_001);
    }
    let hidden = desktop.visual(now + duration);
    assert_eq!(hidden.opacity, 0.0);
    assert!((centre(hidden) - centre(desktop.pill)).abs() < 0.000_001);
    assert!((hidden.y + hidden.h - desktop.pill.y).abs() < 0.000_001);
    for (actual, expected) in [hidden.w, hidden.h].into_iter().zip([294.4, 174.56]) {
        assert!((actual - expected).abs() < 0.000_001);
    }
    let before_end = now + duration.checked_sub(Duration::from_nanos(1)).unwrap();
    assert!(desktop.animations.tick(before_end));
    assert!(!desktop.animations.tick(now + duration));
    assert!(desktop.animations.departing.is_empty());
}

#[test]
fn maximize_and_restore_maximized_stay_opaque_with_their_own_durations() {
    let mut now = Instant::now();
    let mut desktop = Desktop::new(now);
    now += SETTLE_TIME;
    desktop.animations.tick(now);
    for maximize in [true, false] {
        let from = desktop.visual(now);
        if maximize {
            desktop.policy.maximize(desktop.id).unwrap();
        } else {
            desktop.policy.restore(desktop.id).unwrap();
        }
        let to = VisualRect::from(desktop.policy.window(desktop.id).unwrap().geometry());
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), from);
        let duration = desktop.animations.tracked[&desktop.id]
            .transition
            .as_ref()
            .unwrap()
            .kind
            .duration();
        assert_eq!(duration.as_millis(), if maximize { 300 } else { 250 });
        let midway = desktop.visual(now + duration / 2);
        let width_progress = (midway.w - from.w) / (to.w - from.w);
        assert!((0.90..0.91).contains(&width_progress));
        for step in 0..=100 {
            let visual = desktop.visual(now + duration / 100 * step);
            assert_eq!(visual.opacity, 1.0);
            assert!(visual.w >= from.w.min(to.w) && visual.w <= from.w.max(to.w));
            assert!(visual.h >= from.h.min(to.h) && visual.h <= from.h.max(to.h));
        }
        now += duration;
        assert_eq!(desktop.visual(now), to);
        assert!(!desktop.animations.tick(now));
    }
}

#[test]
fn maximize_and_restore_animate_viewports_without_changing_the_final_policy_size() {
    let mut now = Instant::now();
    let mut desktop = Desktop::new(now);
    now += SETTLE_TIME;
    desktop.animations.tick(now);
    let floating = desktop.policy.window(desktop.id).unwrap().geometry();
    let maximized = Rect::new(0, 0, 1280, 800).unwrap();
    for (from, to) in [(floating, maximized), (maximized, floating)] {
        if to == maximized {
            desktop.policy.maximize(desktop.id).unwrap();
        } else {
            desktop.policy.restore(desktop.id).unwrap();
        }
        desktop.sync(now, false);
        assert_eq!(
            desktop.animations.content_viewport(desktop.id, now),
            Some(from)
        );
        let midway = now + Duration::from_millis(33);
        let viewport = desktop
            .animations
            .content_viewport(desktop.id, midway)
            .unwrap();
        assert!(viewport.width() > floating.width() && viewport.width() < maximized.width());
        assert_eq!(desktop.policy.window(desktop.id).unwrap().geometry(), to);
        let point = (200.0, 160.0).into();
        assert_eq!(
            desktop
                .animations
                .input_coordinates(desktop.id, to, point, midway),
            (viewport, point)
        );
        now += SETTLE_TIME;
        assert!(
            desktop
                .animations
                .content_viewport(desktop.id, now)
                .is_none()
        );
        desktop.animations.tick(now);
    }
}

#[test]
fn retargeting_restore_maximized_keeps_its_native_content_viewport() {
    let mut now = Instant::now();
    let mut desktop = Desktop::new(now);
    now += SETTLE_TIME;
    desktop.animations.tick(now);
    desktop.policy.maximize(desktop.id).unwrap();
    desktop.sync(now, false);
    now += SETTLE_TIME;
    desktop.animations.tick(now);
    desktop.policy.restore(desktop.id).unwrap();
    desktop.sync(now, false);
    for x in [150, 200] {
        now += Duration::from_millis(16);
        let before = desktop.visual(now);
        let rect = Rect::new(x, 200, 500, 350).unwrap();
        desktop
            .policy
            .move_resize(desktop.id, OutputId(1), rect)
            .unwrap();
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), before);
        let viewport = desktop
            .animations
            .content_viewport(desktop.id, now)
            .unwrap();
        let point = (250.0, 260.0).into();
        assert_eq!(
            desktop
                .animations
                .input_coordinates(desktop.id, rect, point, now),
            (viewport, point)
        );
        let finished = now + Duration::from_millis(200);
        assert_eq!(desktop.visual(finished), rect.into());
        assert!(
            desktop
                .animations
                .content_viewport(desktop.id, finished)
                .is_none()
        );
    }
}

#[test]
fn dragging_during_both_maximize_transitions_takes_over_geometry_without_fading_out() {
    for maximize in [true, false] {
        for delay in [Duration::from_millis(30), Duration::from_millis(100)] {
            let now = Instant::now();
            let mut desktop = Desktop::new(now);
            let mut now = now + SETTLE_TIME;
            desktop.animations.tick(now);
            if !maximize {
                desktop.policy.maximize(desktop.id).unwrap();
                desktop.sync(now, false);
                now += SETTLE_TIME;
                desktop.animations.tick(now);
            }
            if maximize {
                desktop.policy.maximize(desktop.id).unwrap();
            } else {
                desktop.policy.restore(desktop.id).unwrap();
            }
            desktop.sync(now, false);
            let now = now + delay;
            desktop.policy.restore(desktop.id).unwrap();
            for step in 0..=3 {
                let time = now + FADE_IN_DURATION / 4 * step;
                let rect =
                    Rect::new(200 + i32::try_from(step).unwrap() * 10, 150, 400, 300).unwrap();
                desktop
                    .policy
                    .move_resize(desktop.id, OutputId(1), rect)
                    .unwrap();
                desktop.sync(time, true);
                assert_eq!(desktop.visual(time), rect.into());
                assert!(
                    desktop
                        .animations
                        .content_viewport(desktop.id, time)
                        .is_none()
                );
                assert!(!desktop.animations.keeps_native_content(desktop.id));
            }
        }
    }
}

#[test]
fn work_area_changes_keep_maximize_content_and_input_at_native_scale() {
    let now = Instant::now();
    let mut desktop = Desktop::new(now);
    let now = now + SETTLE_TIME;
    desktop.animations.tick(now);
    desktop.policy.maximize(desktop.id).unwrap();
    desktop.sync(now, false);
    let mut now = now + Duration::from_millis(16);
    for height in [756, 800] {
        let before = desktop.visual(now);
        desktop
            .policy
            .add_output_with_work_area(
                OutputId(1),
                Rect::new(0, 0, 1280, 800).unwrap(),
                Rect::new(0, 0, 1280, height).unwrap(),
            )
            .unwrap();
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), before);
        let viewport = desktop
            .animations
            .content_viewport(desktop.id, now)
            .expect("work-area retarget retains native-size maximize content");
        let rect = desktop.policy.window(desktop.id).unwrap().geometry();
        let point = (200.0, 160.0).into();
        assert_eq!(
            desktop
                .animations
                .input_coordinates(desktop.id, rect, point, now),
            (viewport, point)
        );
        now += Duration::from_millis(16);
    }
    assert!(
        desktop
            .animations
            .content_viewport(desktop.id, now + Duration::from_millis(200))
            .is_none()
    );
}

#[test]
fn restore_eases_fade_and_geometry_together() {
    let now = Instant::now();
    let mut desktop = Desktop::new(now);
    desktop.policy.minimize(desktop.id).unwrap();
    desktop.sync(now + SETTLE_TIME, false);
    desktop.animations.tick(now + SETTLE_TIME * 2);
    desktop.policy.focus(desktop.id).unwrap();
    let now = now + SETTLE_TIME * 3;
    desktop.sync(now, false);
    let from = desktop.visual(now);
    let to = VisualRect::from(desktop.policy.window(desktop.id).unwrap().geometry());
    assert!((from.y + from.h - desktop.pill.y).abs() < 0.000_001);
    assert!((from.w - 351.6).abs() < 0.000_001);
    assert!((from.h - 246.24).abs() < 0.000_001);
    for elapsed_ms in [0, 16, 33, 50, 83, 125, 166, 215, 249, 250] {
        let visual = desktop.visual(now + Duration::from_millis(elapsed_ms));
        assert!(visual.y + visual.h <= desktop.pill.y + 0.000_001);
        let width_progress = (visual.w - from.w) / (to.w - from.w);
        assert!((width_progress - f64::from(visual.opacity)).abs() < 0.000_001);
        if elapsed_ms < 250 {
            assert!(visual.opacity < 1.0);
            assert_ne!(visual, to);
        } else {
            assert_eq!(visual, to);
        }
    }
}

#[test]
fn moved_windows_restore_from_the_current_taskbar_entry() {
    let mut now = Instant::now();
    let mut desktop = Desktop::new(now);
    for (x, y, w, h) in [(600, 150, 500, 350), (50, 200, 300, 250)] {
        now += SETTLE_TIME;
        desktop.animations.tick(now);
        let rect = Rect::new(x, y, w, h).unwrap();
        desktop
            .policy
            .move_resize(desktop.id, OutputId(1), rect)
            .unwrap();
        desktop.sync(now, true);
        desktop.snapshot.rect = Some(rect);
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now, false);
        now += SETTLE_TIME;
        desktop.animations.tick(now);
        desktop.pill.x += 40.0;
        desktop.policy.focus(desktop.id).unwrap();
        desktop.sync(now, false);
        let from = desktop.visual(now);
        assert!((from.x + from.w / 2.0 - desktop.pill.x - desktop.pill.w / 2.0).abs() < 0.000_001);
        assert!((from.y + from.h - desktop.pill.y).abs() < 0.000_001);
        assert!(from.w < f64::from(w) && from.h < f64::from(h));
        assert_eq!(from.opacity, 0.0);
        assert_eq!(desktop.visual(now + SETTLE_TIME), rect.into());
    }
}

#[test]
fn snapping_and_fullscreen_stay_opaque_and_reach_the_full_bounds() {
    use floaters_core::Snap;
    let mut now = Instant::now();
    let mut desktop = Desktop::new(now);
    now += SETTLE_TIME;
    desktop.animations.tick(now);
    for placement in [
        Placement::Snapped(Snap::Left),
        Placement::Fullscreen,
        Placement::Floating,
    ] {
        match placement {
            Placement::Floating => desktop.policy.restore(desktop.id).unwrap(),
            Placement::Maximized => desktop.policy.maximize(desktop.id).unwrap(),
            Placement::Snapped(snap) => desktop.policy.snap(desktop.id, snap).unwrap(),
            Placement::Fullscreen => desktop.policy.set_fullscreen(desktop.id, true).unwrap(),
        }
        desktop.sync(now, false);
        for step in 0..=4 {
            assert_eq!(desktop.visual(now + SETTLE_TIME / 4 * step).opacity, 1.0);
        }
        now += SETTLE_TIME;
        assert_eq!(
            desktop.visual(now),
            desktop.policy.window(desktop.id).unwrap().geometry().into()
        );
        assert!(!desktop.animations.tick(now));
    }
}

#[test]
fn opening_placement_and_close_transitions_share_current_geometry_and_opacity() {
    use floaters_core::Snap;
    let mut now = Instant::now();
    let mut desktop = Desktop::new(now);
    for placement in [
        Placement::Maximized,
        Placement::Snapped(Snap::Left),
        Placement::Snapped(Snap::BottomRight),
        Placement::Fullscreen,
        Placement::Floating,
        Placement::Fullscreen,
        Placement::Maximized,
    ] {
        now += SETTLE_TIME / 6;
        let before = desktop.visual(now);
        match placement {
            Placement::Floating => desktop.policy.restore(desktop.id).unwrap(),
            Placement::Maximized => desktop.policy.maximize(desktop.id).unwrap(),
            Placement::Snapped(snap) => desktop.policy.snap(desktop.id, snap).unwrap(),
            Placement::Fullscreen => desktop.policy.set_fullscreen(desktop.id, true).unwrap(),
        }
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), before, "retargeting to {placement:?}");
    }
    now += SETTLE_TIME / 6;
    let before = desktop.visual(now);
    desktop.animations.remove(desktop.id, desktop.snapshot, now);
    let closing = desktop.animations.departing.first().unwrap();
    assert_eq!(closing.transition.sample(now), before);
    assert_eq!(closing.transition.sample(now + SETTLE_TIME).opacity, 0.0);
    assert!(!desktop.animations.tick(now + SETTLE_TIME));
}

#[test]
fn rapid_minimize_restore_keeps_the_snapshot_without_a_render_between_actions() {
    let mut now = Instant::now();
    let mut desktop = Desktop::new(now);
    for _ in 0..20 {
        now += SETTLE_TIME / 12;
        let before = desktop.visual(now);
        desktop.policy.minimize(desktop.id).unwrap();
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), before);
        assert_eq!(desktop.animations.departing.len(), 1);
        assert_eq!(desktop.animations.departing[0].transition.to, desktop.pill);

        now += SETTLE_TIME / 12;
        let before = desktop.visual(now);
        desktop.policy.focus(desktop.id).unwrap();
        desktop.sync(now, false);
        assert_eq!(desktop.visual(now), before);
        assert!(desktop.animations.departing.is_empty());
        assert!(desktop.snapshot.rect.is_some());
    }
}

#[test]
fn completed_minimize_and_restore_use_their_own_paths_and_close_interrupts_minimize() {
    let now = Instant::now();
    let mut desktop = Desktop::new(now);
    desktop.policy.minimize(desktop.id).unwrap();
    desktop.sync(now + SETTLE_TIME, false);
    let rect = VisualRect::from(desktop.policy.window(desktop.id).unwrap().geometry());
    let minimized = desktop.visual(now + SETTLE_TIME * 2);
    assert_eq!(minimized.opacity, 0.0);
    desktop.animations.tick(now + SETTLE_TIME * 2);
    desktop.pill.x += 100.0;
    desktop.policy.focus(desktop.id).unwrap();
    desktop.sync(now + SETTLE_TIME * 3, false);
    assert_eq!(
        desktop.visual(now + SETTLE_TIME * 3),
        rect.geometry_toward(desktop.pill, RESTORE_START)
            .docked(Edge::Bottom, desktop.pill)
            .faded()
    );

    assert!(desktop.visual(now + SETTLE_TIME * 3).w > minimized.w);

    // The next scene supplies the restored window's rendered content after the previous exit retired.
    desktop.snapshot.rect = Some(desktop.policy.window(desktop.id).unwrap().geometry());
    desktop.policy.minimize(desktop.id).unwrap();
    desktop.sync(now + SETTLE_TIME * 3 + SETTLE_TIME / 4, false);
    let close_time = now + SETTLE_TIME * 3 + SETTLE_TIME / 2;
    let before = desktop.visual(close_time);
    desktop
        .animations
        .remove(desktop.id, desktop.snapshot, close_time);
    assert_eq!(desktop.animations.departing.len(), 1);
    assert_eq!(
        desktop.animations.departing[0]
            .transition
            .sample(close_time),
        before
    );
    assert_eq!(
        desktop.animations.departing[0].transition.to,
        before.inset(CLOSE_SCALE).faded()
    );
}

#[test]
fn minimizing_meets_the_target_at_the_middle_of_the_side_facing_its_edge() {
    let area = Rect::new(0, 0, 1280, 800).unwrap();
    let window = VisualRect::from(Rect::new(400, 200, 400, 300).unwrap());
    for (target, edge, meeting) in [
        (
            Rect::new(600, 760, 40, 40).unwrap(),
            Edge::Bottom,
            (620.0, 760.0),
        ),
        (Rect::new(600, 0, 40, 40).unwrap(), Edge::Top, (620.0, 40.0)),
        (
            Rect::new(0, 500, 40, 40).unwrap(),
            Edge::Left,
            (40.0, 520.0),
        ),
        (
            Rect::new(1240, 500, 40, 40).unwrap(),
            Edge::Right,
            (1240.0, 520.0),
        ),
    ] {
        let target = VisualRect::from(target);
        assert_eq!(Edge::nearest(area, target), edge);
        let docked = window.docked(edge, target);
        let middle = match edge {
            Edge::Bottom => (docked.x + docked.w / 2.0, docked.y + docked.h),
            Edge::Top => (docked.x + docked.w / 2.0, docked.y),
            Edge::Left => (docked.x, docked.y + docked.h / 2.0),
            Edge::Right => (docked.x + docked.w, docked.y + docked.h / 2.0),
        };
        assert_eq!(middle, meeting);
        assert_eq!((docked.w, docked.h), (window.w, window.h));
    }
}

#[test]
fn moving_a_pill_retargets_an_active_minimize_without_jumping() {
    let now = Instant::now();
    let mut desktop = Desktop::new(now);
    desktop.policy.minimize(desktop.id).unwrap();
    desktop.sync(now, false);
    let now = now + SETTLE_TIME / 2;
    let before = desktop.visual(now);
    desktop.pill.x += 180.0;
    desktop.sync(now, false);
    assert_eq!(desktop.visual(now), before);
    let hidden = desktop.visual(now + SETTLE_TIME);
    assert!((hidden.x + hidden.w / 2.0 - desktop.pill.x - desktop.pill.w / 2.0).abs() < 0.000_001);
    assert!((hidden.y + hidden.h - desktop.pill.y).abs() < 0.000_001);
    assert!(hidden.w < before.w && hidden.h < before.h);
    assert_eq!(hidden.opacity, 0.0);
}

#[test]
fn geometry_updates_preserve_motion_and_interactive_takeover_preserves_opacity() {
    let now = Instant::now();
    let mut desktop = Desktop::new(now);
    let now = now + SETTLE_TIME / 4;
    let before = desktop.visual(now);
    let rect = Rect::new(200, 150, 500, 350).unwrap();
    desktop
        .policy
        .move_resize(desktop.id, OutputId(1), rect)
        .unwrap();
    desktop.sync(now, false);
    assert_eq!(desktop.visual(now), before);

    for step in 1..=3 {
        let now = now + SETTLE_TIME / 8 * step;
        let opacity = desktop.visual(now).opacity;
        let rect = Rect::new(300 + i32::try_from(step).unwrap(), 200, 300, 250).unwrap();
        desktop
            .policy
            .move_resize(desktop.id, OutputId(1), rect)
            .unwrap();
        desktop.sync(now, true);
        assert_eq!(
            desktop.visual(now),
            VisualRect {
                opacity,
                ..rect.into()
            }
        );
    }
}

#[test]
fn pointer_coordinates_follow_the_animated_window() {
    let rect = Rect::new(100, 200, 400, 300).unwrap();
    let visual = VisualRect {
        x: 300.0,
        y: 100.0,
        w: 200.0,
        h: 75.0,
        opacity: 0.5,
    };
    assert_eq!(
        visual.untransform(rect, (350.0, 105.0).into()),
        (200.0, 220.0).into()
    );
    assert_eq!(
        visual.untransform(rect, (500.0, 175.0).into()),
        (500.0, 500.0).into()
    );
}

#[test]
fn pointer_presses_preserve_all_live_transitions() -> anyhow::Result<()> {
    use smithay::{
        backend::input::ButtonState,
        reexports::{calloop::EventLoop, wayland_server::Display},
    };
    let event_loop = EventLoop::<State>::try_new()?;
    let display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let now = Instant::now();
    state
        .policy
        .add_output(OutputId(1), Rect::new(0, 0, 1280, 800)?)?;
    let mut windows = Vec::new();
    for x in [100, 600] {
        let rect = Rect::new(x, 100, 400, 300)?;
        let id = state
            .policy
            .create_window(OutputId(1), WorkspaceId(0), rect)?;
        let from = VisualRect::from(rect).inset(OPEN_SCALE).faded();
        let mut tracked = Tracked::new(state.policy.window(id).unwrap(), true);
        tracked.transition = Some(Transition {
            settings: crate::config::schema::Animations::default(),
            from,
            to: rect.into(),
            started: now,
            kind: TransitionKind::Open,
        });
        state.animations.tracked.insert(id, tracked);
        windows.push((id, rect, from));
    }
    state.button(0x110, ButtonState::Pressed, 1);
    state.button(0x110, ButtonState::Released, 2);
    for (id, rect, from) in windows {
        assert_eq!(state.animations.rect(id, rect, now), from);
    }
    Ok(())
}

#[test]
fn interrupted_transition_starts_at_current_visual_geometry() {
    let now = Instant::now();
    let first = VisualRect::from(Rect::new(100, 100, 400, 300).unwrap());
    let last = VisualRect::from(Rect::new(0, 0, 1000, 800).unwrap());
    let motion = Transition {
        settings: crate::config::schema::Animations::default(),
        from: first,
        to: last,
        started: now,
        kind: TransitionKind::Placement,
    };
    assert_eq!(motion.sample(now), first);
    assert_eq!(motion.sample(now + SETTLE_TIME), last);
    let midway = motion.sample(now + motion.kind.duration() / 2);
    assert!(midway.w > first.w && midway.w < last.w);
    let reverse = Transition {
        settings: crate::config::schema::Animations::default(),
        from: midway,
        to: first,
        started: now + SETTLE_TIME / 2,
        kind: TransitionKind::Placement,
    };
    assert_eq!(reverse.sample(now + SETTLE_TIME / 2), midway);
    assert_eq!(reverse.sample(now + SETTLE_TIME * 2), first);
}
#[test]
fn transformed_elements_keep_geometry_and_idle_occlusion_correct() {
    use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
    let source = Rect::new(100, 200, 400, 300).unwrap();
    let buffer = SolidColorBuffer::new((400, 300), [1.0; 4]);
    let element = Rc::new(SceneElement::from(SolidColorRenderElement::from_buffer(
        &buffer,
        (100, 200),
        1.0,
        1.0,
        Kind::Unspecified,
    )));
    let mut target = VisualRect::from(source);
    let idle = MotionElement::new(Rc::clone(&element), source, target, (80, 100));
    assert_eq!(
        idle.geometry(2.0.into()),
        Rectangle::new((40, 200).into(), (800, 600).into())
    );
    assert!(!idle.opaque_regions(1.0.into()).is_empty());
    target.x = 300.0;
    target.w = 200.0;
    target.opacity = 0.5;
    let moving = MotionElement::new(element, source, target, (80, 100));
    assert_eq!(
        moving.geometry(1.0.into()),
        Rectangle::new((220, 100).into(), (200, 300).into())
    );
    assert_eq!(moving.alpha(), 0.5);
    assert!(moving.opaque_regions(1.0.into()).is_empty());
}

#[test]
fn opaque_motion_keeps_covered_clients_out_of_composition() {
    use smithay::backend::renderer::{
        damage::OutputDamageTracker,
        element::solid::{SolidColorBuffer, SolidColorRenderElement},
    };
    let bounds = Rect::new(0, 0, 1200, 800).unwrap();
    let foreground = SolidColorBuffer::new((1200, 800), [1.0; 4]);
    let background = SolidColorBuffer::new((1200, 800), [0.5; 4]);
    let foreground = Rc::new(SceneElement::from(SolidColorRenderElement::from_buffer(
        &foreground,
        (0, 0),
        1.0,
        1.0,
        Kind::Unspecified,
    )));
    let background = Rc::new(SceneElement::from(SolidColorRenderElement::from_buffer(
        &background,
        (0, 0),
        1.0,
        1.0,
        Kind::Unspecified,
    )));
    let target = Rect::new(80, 60, 600, 400).unwrap();
    let elements = [
        MotionElement::new(foreground, bounds, target.into(), (0, 0)),
        MotionElement::new(background, bounds, bounds.into(), (0, 0)),
    ];
    let mut tracker = OutputDamageTracker::new((1200, 800), 1.0, Transform::Normal);
    let (_, states) = tracker.damage_output(0, &elements).unwrap();
    let background_pixels = states
        .element_render_state(elements[1].id().clone())
        .unwrap()
        .visible_area;
    assert_eq!(background_pixels, 1200 * 800 - 600 * 400);
    assert_eq!(
        elements[0].opaque_regions(1.0.into()).as_ref(),
        &[Rectangle::from_size((600, 400).into())]
    );
}
#[test]
fn completed_transitions_release_snapshots_and_stop_ticks() {
    let now = Instant::now();
    let rect = Rect::new(0, 0, 200, 100).unwrap();
    let mut animations = Animations::default();
    let mut policy = WindowManager::new(1);
    policy.add_output(OutputId(1), rect).unwrap();
    let id = policy
        .create_window(OutputId(1), floaters_core::WorkspaceId(0), rect)
        .unwrap();
    animations.tracked.insert(
        id,
        Tracked {
            rect,
            placement: Placement::Floating,
            visible: true,
            minimized: false,
            workspace: WorkspaceId(0),
            output: OutputId(1),
            native_content: false,
            dragged: None,
            transition: Some(Transition {
                settings: crate::config::schema::Animations::default(),
                from: VisualRect::from(rect).inset(OPEN_SCALE).faded(),
                to: rect.into(),
                started: now,
                kind: TransitionKind::Open,
            }),
        },
    );
    assert!(animations.tick(now));
    assert!(!animations.tick(now + SETTLE_TIME));
}
#[test]
fn departing_window_keeps_its_place_below_overlapping_live_windows() {
    let now = Instant::now();
    let rect = Rect::new(0, 0, 400, 300).unwrap();
    let mut policy = WindowManager::new(3);
    policy.add_output(OutputId(1), rect).unwrap();
    let below = policy
        .create_window(OutputId(1), WorkspaceId(0), rect)
        .unwrap();
    let above = policy
        .create_window(OutputId(1), WorkspaceId(0), rect)
        .unwrap();
    let mut animations = Animations {
        stack: vec![below, above],
        ..Animations::default()
    };
    policy.remove_window(below).unwrap();
    animations.departing.push(Departing {
        workspace: WorkspaceId(0),
        id: below,
        placement: floaters_core::Placement::Floating,
        snapshot: Snapshot::default(),
        transition: Transition {
            settings: crate::config::schema::Animations::default(),
            from: rect.into(),
            to: VisualRect::from(rect).faded(),
            started: now,
            kind: TransitionKind::Close,
        },
        output: OutputId(1),
    });
    animations.sync_stack(&policy);
    assert_eq!(animations.stack().collect::<Vec<_>>(), vec![below, above]);
}
