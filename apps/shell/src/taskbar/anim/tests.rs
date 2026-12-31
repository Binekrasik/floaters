use super::*;
use crate::{
    status::{ArrangedMark, Battery, Charge, Profile},
    taskbar::anim::{
        icon::Kick,
        motion::{flight, landing_give},
    },
    ui::layout::{BarOptions, bar_layout},
};
use floaters_ipc::{ShellIntegration, Window};
use thornyui::theme::ThemeOptions;

fn group(name: &str, windows: &[u64], focused: bool, pending: bool) -> TaskGroup {
    TaskGroup {
        key: GroupKey::AppId(name.to_owned()),
        desktop_id: Some(name.to_owned()),
        name: name.to_owned(),
        icon: name.to_owned(),
        windows: windows.to_vec(),
        pinned: false,
        focused,
        pending,
        missing_entry: false,
    }
}

fn snapshot(windows: &[(u64, &str, bool, &str)]) -> Snapshot {
    Snapshot {
        workspace: 0,
        workspaces: vec![0],
        overview: false,
        animating: false,
        focused: windows.first().map(|w| w.0),
        windows: windows
            .iter()
            .map(|(id, app_id, minimized, placement)| Window {
                id: *id,
                title: app_id.to_string(),
                app_id: (*app_id).to_owned(),
                workspace: 0,
                output: 1,
                geometry: [0, 0, 400, 300],
                minimized: *minimized,
                placement: (*placement).to_owned(),
                always_on_top: false,
                icon_name: None,
                icon_path: None,
                pid: None,
            })
            .collect(),
        outputs: Vec::new(),
        layers: Vec::new(),
        switcher: None,
        next_switcher: None,
        next_switcher_reverse: None,
        keyboard: floaters_ipc::KeyboardLayouts::default(),
        shell: ShellIntegration::default(),
    }
}

fn sync_frame(
    anim: &mut TaskbarAnim,
    groups: &[TaskGroup],
    snap: &Snapshot,
    density: BarDensity,
    reduced_motion: bool,
    now: Instant,
) -> BarLayout {
    let theme = Theme::new(ThemeOptions::default());
    let bar = bar_layout(
        1280,
        groups.len(),
        BarOptions {
            density,
            ..BarOptions::default()
        },
    );
    anim.sync(SyncInput {
        groups,
        bar: &bar,
        tray: &[],
        sound: &Arrangement::default(),
        system: &Arrangement::default(),
        snapshot: snap,
        theme: &theme,
        density,
        width: 1280,
        start_open: false,
        reduced_motion,
        now,
    });
    bar
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn secs(seconds: f32) -> Duration {
    Duration::from_secs_f32(seconds)
}

/// How long a timed transition takes, with its delay.
fn timed(transition: &Transition) -> Duration {
    match transition {
        Transition::Timed {
            duration, delay, ..
        } => *duration + *delay,
        other => panic!("{other:?} is not timed"),
    }
}

/// Steps from `from` a frame at a time while `moving` says something still moves, and
/// returns the first frame at rest.
fn until_still(from: Instant, mut moving: impl FnMut(Instant) -> bool) -> Instant {
    let mut now = from;
    while moving(now) {
        now += ms(5);
        assert!(now - from < Duration::from_secs(10), "still moving");
    }
    now
}

/// One group, then a second one arriving at `t0 + 20 ms`.
fn arrival(anim: &mut TaskbarAnim, t0: Instant) -> (Vec<TaskGroup>, BarLayout, BarLayout) {
    let g1 = vec![group("one", &[1], true, false)];
    let s1 = snapshot(&[(1, "one", false, "floating")]);
    let bar1 = sync_frame(anim, &g1, &s1, BarDensity::Regular, false, t0);
    let g2 = vec![
        group("one", &[1], false, false),
        group("two", &[2], true, false),
    ];
    let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
    let bar2 = sync_frame(anim, &g2, &s2, BarDensity::Regular, false, t0 + ms(20));
    (g2, bar1, bar2)
}

#[test]
fn an_arrival_rises_in_hangs_at_its_peak_lands_softly_and_then_lights_its_indicator() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let mut anim = TaskbarAnim::default();
    let (groups, _, bar) = arrival(&mut anim, t0);
    let t1 = t0 + ms(20);
    let x = bar.apps[1].rect.x;
    let depth = Depth::for_density(BarDensity::Regular);
    let visual = |anim: &TaskbarAnim, now: Instant| {
        anim.app_visual(&groups[1], x, &theme, BarDensity::Regular, false, now)
    };
    let at = |offset: Duration| visual(&anim, t1 + offset);
    let start = at(Duration::ZERO);
    assert!(
        (start.y_offset - depth.below).abs() < 0.01 && start.opacity <= 0.0,
        "waits below the bar: {start:?}"
    );
    let after = |seconds: f32| ENTRANCE_DELAY + secs(seconds);
    let peak = at(after(timing::RISE));
    assert!(
        (peak.y_offset + depth.peak).abs() < 0.01,
        "peaks above its place: {peak:?}"
    );
    let fall = flight(depth.peak);
    for hang in [timing::RISE * 0.75, timing::RISE + fall * 0.25] {
        let near = at(after(hang));
        assert!(
            near.y_offset < -depth.peak * 0.75,
            "hangs near the peak at {hang}: {near:?}"
        );
    }
    let land = timing::RISE + fall;
    let give = landing_give(depth.peak);
    let squash = at(after(land + timing::SQUASH));
    assert!(
        (squash.scale_y - (1.0 - give)).abs() < 1e-3
            && (squash.scale_x - (1.0 + give * 0.5)).abs() < 1e-3,
        "gives a little as it lands: {squash:?}"
    );
    assert!(
        at(after(land).saturating_sub(ms(10))).pill_width < 0.5,
        "no indicator before landing"
    );
    let mut lowest = f32::MIN;
    let rest_at = until_still(t1 + after(land), |now| {
        lowest = lowest.max(visual(&anim, now).y_offset);
        anim.settle(now, false)
    });
    assert!(lowest.abs() < 0.01, "lands without bouncing: {lowest}");
    let rest = visual(&anim, rest_at);
    assert!(
        rest.y_offset.abs() < 0.01 && (rest.scale_y - 1.0).abs() < 0.01,
        "{rest:?}"
    );
    assert!((rest.pill_width - coordinate(BarDensity::Regular.pill_active_width())).abs() < 0.1);
}

#[test]
fn neighbours_make_room_at_once_but_close_a_gap_only_after_the_drop() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let mut anim = TaskbarAnim::default();
    let (groups, bar1, bar2) = arrival(&mut anim, t0);
    let t1 = t0 + ms(20);
    let first_x = |anim: &TaskbarAnim, now: Instant| {
        anim.app_visual(&groups[0], 0, &theme, BarDensity::Regular, false, now)
            .x
    };
    let moving = first_x(&anim, t1 + ms(16));
    assert!(
        moving < coordinate(bar1.apps[0].rect.x) && moving > coordinate(bar2.apps[0].rect.x),
        "slides aside straight away: {moving}"
    );

    let t2 = until_still(t1, |now| anim.settle(now, false));
    let g1 = vec![group("one", &[1], true, false)];
    let s1 = snapshot(&[(1, "one", false, "floating")]);
    sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t2);
    let waiting = first_x(&anim, t2 + CLOSE_GAP_DELAY.saturating_sub(ms(10)));
    assert!(
        (waiting - coordinate(bar2.apps[0].rect.x)).abs() < 0.01,
        "holds its place while the other drops: {waiting}"
    );
    assert!(first_x(&anim, t2 + CLOSE_GAP_DELAY + ms(16)) > waiting);

    let leaving = |offset: Duration| {
        anim.exiting_slots(&theme, BarDensity::Regular, false, t2 + offset)[0].visual
    };
    let depth = Depth::for_density(BarDensity::Regular);
    let lift = flight(depth.peak * EXIT_LIFT);
    assert!(leaving(secs(lift)).y_offset < 0.0, "lifts first");
    let late = leaving(secs(lift + timing::DROP * 0.85));
    assert!(
        late.y_offset > depth.below * 0.5 && late.opacity < 0.5,
        "{late:?}"
    );
    let gone = until_still(t2, |now| anim.settle(now, false));
    assert!(
        anim.exiting_slots(&theme, BarDensity::Regular, false, gone)
            .is_empty()
    );
}

#[test]
fn revive_rises_a_departing_app_back_into_place() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let mut anim = TaskbarAnim::default();
    let g2 = vec![
        group("one", &[1], false, false),
        group("two", &[2], true, false),
    ];
    let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
    sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t0);

    let t1 = t0 + ms(20);
    let g1 = vec![group("one", &[1], true, false)];
    let s1 = snapshot(&[(1, "one", false, "floating")]);
    sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t1);
    assert_eq!(anim.exiting.len(), 1);

    // Halfway through the fall.
    let depth = Depth::for_density(BarDensity::Regular);
    let t2 = t1 + secs(flight(depth.peak * EXIT_LIFT) + timing::DROP * 0.5);
    sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t2);
    assert!(anim.exiting.is_empty());
    let resumed = anim.app_visual(&g2[1], 0, &theme, BarDensity::Regular, false, t2);
    assert!(resumed.y_offset > 0.0, "starts where the drop got to");
    let still = until_still(t2, |now| anim.settle(now, false));
    let back = anim.app_visual(&g2[1], 0, &theme, BarDensity::Regular, false, still);
    assert!((back.opacity - 1.0).abs() < 1e-3 && back.y_offset.abs() < 0.01);
}

#[test]
fn window_changes_play_gestures_in_their_direction_without_bouncing() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let mut anim = TaskbarAnim::default();
    let g = vec![group("one", &[1], true, false)];
    let floating = snapshot(&[(1, "one", false, "floating")]);
    sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t0);
    let visual = |anim: &TaskbarAnim, now: Instant| {
        anim.app_visual(&g[0], 0, &theme, BarDensity::Regular, false, now)
    };
    let depth = Depth::for_density(BarDensity::Regular);

    let t_min = t0 + ms(20);
    let minimized = snapshot(&[(1, "one", true, "floating")]);
    sync_frame(&mut anim, &g, &minimized, BarDensity::Regular, false, t_min);
    let nod = visual(&anim, t_min + secs(timing::NOD_DOWN));
    assert!(
        (nod.y_offset - depth.minimize_nod).abs() < 0.01,
        "minimize nods down: {nod:?}"
    );
    assert!(
        nod.scale_y < 1.0 && nod.scale_x > 1.0,
        "and squashes a little: {nod:?}"
    );

    let t_rest = until_still(t_min, |now| anim.settle(now, false));
    sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t_rest);
    let hop = visual(&anim, t_rest + secs(flight(depth.restore_hop)));
    assert!(
        (hop.y_offset + depth.restore_hop).abs() < 0.01,
        "restore hops up to its peak: {hop:?}"
    );
    let mut below = f32::MIN;
    let t_max = until_still(t_rest, |now| {
        below = below.max(visual(&anim, now).y_offset);
        anim.settle(now, false)
    });
    assert!(
        below.abs() < 0.01,
        "and never drops past its place: {below}"
    );

    let maximized = snapshot(&[(1, "one", false, "maximized")]);
    sync_frame(&mut anim, &g, &maximized, BarDensity::Regular, false, t_max);
    let swell = visual(&anim, t_max + secs(timing::SWELL_OUT));
    assert!(
        (swell.scale_x - (1.0 + MAXIMIZE_SWELL)).abs() < 1e-3
            && (swell.scale_y - (1.0 + MAXIMIZE_SWELL)).abs() < 1e-3,
        "maximize swells: {swell:?}"
    );

    let t_unmax = until_still(t_max, |now| anim.settle(now, false));
    sync_frame(
        &mut anim,
        &g,
        &floating,
        BarDensity::Regular,
        false,
        t_unmax,
    );
    let shrink = visual(&anim, t_unmax + secs(timing::SWELL_OUT));
    assert!(
        (shrink.scale_y - (1.0 - UNMAXIMIZE_SHRINK)).abs() < 1e-3,
        "unmaximize shrinks: {shrink:?}"
    );
    until_still(t_unmax, |now| anim.settle(now, false));
}

#[test]
fn a_reaction_during_the_entrance_waits_for_the_landing() {
    let t0 = Instant::now();
    let mut anim = TaskbarAnim::default();
    let (_, _, _) = arrival(&mut anim, t0);
    let key = GroupKey::AppId("two".into());
    let before = anim.apps[&key].gesture.clone().map(|gesture| gesture.kind);
    anim.apps
        .get_mut(&key)
        .unwrap()
        .kick(Kick::Hop(4.0), t0 + ms(21));
    assert_eq!(
        anim.apps[&key].gesture.as_ref().map(|gesture| gesture.kind),
        before
    );
}

#[test]
fn press_only_scales_releases_without_bouncing_and_reduced_motion_snaps() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let mut anim = TaskbarAnim::default();
    let g = vec![group("one", &[], false, true)];
    let snap = snapshot(&[]);
    sync_frame(&mut anim, &g, &snap, BarDensity::Compact, false, t0);

    let key = GroupKey::AppId("one".into());
    let hit = BarHit::App(key.clone());
    anim.set_pointer(Some(&hit), Some(&hit), false, t0);
    let visual = |anim: &TaskbarAnim, now: Instant| {
        anim.app_visual(&g[0], 0, &theme, BarDensity::Compact, false, now)
    };
    let t_down = t0 + timed(&PRESS_DOWN);
    let pressed = visual(&anim, t_down);
    assert!(pressed.press > 0.95);
    assert!(
        (pressed.press_scale - (1.0 - PRESS_SHRINK)).abs() < 0.01,
        "{pressed:?}"
    );
    assert!(
        pressed.pill_width > 0.0,
        "pending pulses at the bottom pill"
    );
    assert!(pressed.pill_color.alpha > 0.3);

    anim.set_pointer(Some(&hit), None, false, t_down);
    let mut largest = 0.0_f32;
    let t_up = until_still(t_down, |now| {
        largest = largest.max(visual(&anim, now).press_scale);
        anim.apps.get_mut(&key).expect("the button").settle(now)
    });
    assert!(
        largest <= 1.0,
        "the release comes back without springing past: {largest}"
    );
    assert!((visual(&anim, t_up).press_scale - 1.0).abs() < 0.002);

    // Pending stays active while waiting for a window; reduced motion stops the frames.
    assert!(anim.settle(t_up, false));
    assert!(!anim.settle(t_up, true));
    sync_frame(
        &mut anim,
        &g,
        &snap,
        BarDensity::Compact,
        true,
        t_up + ms(100),
    );
    assert!(!anim.settle(t_up + ms(100), true));
}

#[test]
fn a_press_leaves_every_gesture_where_it_was() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let density = BarDensity::Regular;
    let g = vec![group("one", &[1], true, false)];
    let state = |minimized, placement| snapshot(&[(1, "one", minimized, placement)]);
    let hit = BarHit::App(g[0].key.clone());
    let arrived = |anim: &mut TaskbarAnim| {
        sync_frame(anim, &[], &snapshot(&[]), density, false, t0);
        sync_frame(anim, &g, &state(false, "floating"), density, false, t0);
    };
    let play = |changed: Option<Snapshot>, pressed: bool| {
        let mut anim = TaskbarAnim::default();
        arrived(&mut anim);
        let mut start = t0;
        if let Some(changed) = changed {
            start = until_still(t0, |now| anim.settle(now, false));
            sync_frame(&mut anim, &g, &changed, density, false, start);
        }
        if pressed {
            anim.set_pointer(Some(&hit), Some(&hit), false, start);
            anim.set_pointer(Some(&hit), None, false, start + ms(150));
        }
        (0..80)
            .map(|frame| {
                let now = start + ms(frame * 8);
                let visual = anim.app_visual(&g[0], 0, &theme, density, false, now);
                (visual.y_offset, visual.scale_x, visual.scale_y)
            })
            .collect::<Vec<_>>()
    };
    // The entrance, a nod and a swell.
    for changed in [
        None,
        Some(state(true, "floating")),
        Some(state(false, "maximized")),
    ] {
        let alone = play(changed.clone(), false);
        assert!(alone.iter().any(|pose| *pose != (0.0, 1.0, 1.0)), "plays");
        assert_eq!(play(changed, true), alone);
    }
}

#[test]
fn opening_start_hops_its_mark_and_pressing_only_scales_it() {
    let t0 = Instant::now();
    let mut anim = TaskbarAnim::default();
    let g = vec![group("one", &[1], true, false)];
    let floating = snapshot(&[(1, "one", false, "floating")]);
    sync_frame(&mut anim, &g, &floating, BarDensity::Regular, false, t0);
    anim.set_pointer(Some(&BarHit::Start), Some(&BarHit::Start), false, t0);
    let t_down = t0 + timed(&PRESS_DOWN);
    let depth = Depth::for_density(BarDensity::Regular);
    let pressed = anim.start_visual(t_down);
    assert!(
        (pressed.press_scale - (1.0 - MARK_PRESS_SHRINK)).abs() < 0.01
            && pressed.mark_y.abs() < f32::EPSILON
            && (pressed.mark_scale - 1.0).abs() < f32::EPSILON,
        "pressing shrinks the mark in place: {pressed:?}"
    );
    anim.set_pointer(Some(&BarHit::Start), None, false, t_down);
    anim.set_start_open(true, false, t_down);
    let hop = depth.open_hop * START_HOP;
    let mut highest = f32::MAX;
    until_still(t_down, |now| {
        highest = highest.min(anim.start_visual(now).mark_y);
        anim.settle(now, false)
    });
    assert!(
        highest < -hop * 0.6,
        "the mark hops while the press lets go: {highest}"
    );
}

#[test]
fn exiting_before_entrance_finishes_retires_cleanly_without_ghosting() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let g1 = vec![group("one", &[1], true, false)];
    let s1 = snapshot(&[(1, "one", false, "floating")]);
    let g2 = vec![
        group("one", &[1], false, false),
        group("two", &[2], true, false),
    ];
    let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
    let depth = Depth::for_density(BarDensity::Regular);
    let exit_len = secs(flight(depth.peak * EXIT_LIFT) + timing::DROP);

    // Depart at several points during the entrance: before the delay expires, mid-rise,
    // near the peak, and right after landing while the pill spring is still running.
    for depart_ms in [30_u64, 110, 220, 440] {
        let mut anim = TaskbarAnim::default();
        sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t0);
        let t_enter = t0 + ms(20);
        sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t_enter);

        let t_depart = t_enter + ms(depart_ms);
        let pose_at_depart =
            anim.app_visual(&g2[1], 0, &theme, BarDensity::Regular, false, t_depart);
        sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t_depart);

        if ms(depart_ms) < ENTRANCE_DELAY {
            assert!(
                anim.exiting.is_empty(),
                "an icon still hidden below the bar needs no exit slot"
            );
            continue;
        }
        assert_eq!(anim.exiting.len(), 1, "depart at {depart_ms} ms");

        // While exiting from mid-rise, the icon only lifts by EXIT_LIFT from where it was,
        // never catapulting above its resting slot.
        if pose_at_depart.y_offset > depth.peak {
            let lift_at = t_depart + secs(flight(depth.peak * EXIT_LIFT));
            let lifted = anim.exiting_slots(&theme, BarDensity::Regular, false, lift_at)[0]
                .visual
                .y_offset;
            assert!(
                lifted > 0.0,
                "mid-rise exit should not jump above rest (depart {depart_ms} ms: {lifted})"
            );
        }

        // Sample every 10 ms well past the delayed pill spring (~1.3 s): opacity must never
        // jump back up, and the exiting slot must be dropped as soon as the exit gesture ends.
        let mut prev_opacity = pose_at_depart.opacity;
        for step in (10..=1500_u64).step_by(10) {
            let now = t_depart + ms(step);
            anim.settle(now, false);
            let slots = anim.exiting_slots(&theme, BarDensity::Regular, false, now);
            if now >= t_depart + exit_len {
                assert!(
                    slots.is_empty(),
                    "exiting slot leaked past exit end at +{step} ms (depart {depart_ms} ms)"
                );
            } else if let Some(slot) = slots.first() {
                assert!(
                    slot.visual.opacity <= prev_opacity + 1e-3,
                    "exiting opacity jumped at +{step} ms (depart {depart_ms} ms): {} after {prev_opacity}",
                    slot.visual.opacity
                );
                prev_opacity = slot.visual.opacity;
            }
        }
    }
}

#[test]
fn exiting_while_sliding_or_releasing_press_never_flashes_back() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let mut anim = TaskbarAnim::default();
    let g2 = vec![
        group("one", &[1], false, false),
        group("two", &[2], true, false),
    ];
    let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
    sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t0);

    // Start a slow SLIDE spring on "two" by adding "three", plus a PRESS_UP spring on "two".
    let g3 = vec![
        group("one", &[1], false, false),
        group("two", &[2], true, false),
        group("three", &[3], false, false),
    ];
    let s3 = snapshot(&[
        (1, "one", false, "floating"),
        (2, "two", false, "floating"),
        (3, "three", false, "floating"),
    ]);
    let hit_two = BarHit::App(GroupKey::AppId("two".into()));
    anim.set_pointer(Some(&hit_two), Some(&hit_two), false, t0 + ms(10));
    anim.set_pointer(Some(&hit_two), None, false, t0 + ms(60));
    sync_frame(&mut anim, &g3, &s3, BarDensity::Regular, false, t0 + ms(70));

    // Now remove "two" while both its SLIDE spring and PRESS_UP spring are still running.
    let g_no_two = vec![
        group("one", &[1], false, false),
        group("three", &[3], true, false),
    ];
    let s_no_two = snapshot(&[
        (1, "one", false, "floating"),
        (3, "three", false, "floating"),
    ]);
    let t_depart = t0 + ms(90);
    sync_frame(
        &mut anim,
        &g_no_two,
        &s_no_two,
        BarDensity::Regular,
        false,
        t_depart,
    );
    let depth = Depth::for_density(BarDensity::Regular);
    let exit_len = secs(flight(depth.peak * EXIT_LIFT) + timing::DROP);

    let after_exit = t_depart + exit_len + ms(10);
    anim.settle(after_exit, false);
    assert!(
        anim.exiting_slots(&theme, BarDensity::Regular, false, after_exit)
            .is_empty(),
        "departed icon must not outlive its exit gesture"
    );
}

#[test]
fn rapid_repeated_monitor_drags_leave_no_stuck_exiting_icons() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let mut anim = TaskbarAnim::default();
    let g_without = vec![group("one", &[1], true, false)];
    let s_without = snapshot(&[(1, "one", false, "floating")]);
    let g_with = vec![
        group("one", &[1], false, false),
        group("two", &[2], true, false),
    ];
    let s_with = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
    sync_frame(
        &mut anim,
        &g_without,
        &s_without,
        BarDensity::Regular,
        false,
        t0,
    );

    let mut now = t0;
    let mut present = false;
    for step_ms in [
        40_u64, 50, 90, 60, 120, 80, 150, 70, 30, 110, 200, 90, 50, 140,
    ] {
        now += ms(step_ms);
        anim.settle(now, false);
        present = !present;
        if present {
            sync_frame(&mut anim, &g_with, &s_with, BarDensity::Regular, false, now);
        } else {
            sync_frame(
                &mut anim,
                &g_without,
                &s_without,
                BarDensity::Regular,
                false,
                now,
            );
        }
        assert!(anim.exiting.len() <= 1, "no duplicate exiting slots");
    }
    // End with the window gone and verify it exits cleanly and settles completely.
    if present {
        now += ms(100);
        sync_frame(
            &mut anim,
            &g_without,
            &s_without,
            BarDensity::Regular,
            false,
            now,
        );
    }
    let depth = Depth::for_density(BarDensity::Regular);
    let exit_len = secs(flight(depth.peak * EXIT_LIFT) + timing::DROP);
    let after_exit = now + exit_len + ms(10);
    anim.settle(after_exit, false);
    assert!(
        anim.exiting_slots(&theme, BarDensity::Regular, false, after_exit)
            .is_empty(),
        "all exiting slots gone after exit duration"
    );
    let rest = until_still(after_exit, |t| anim.settle(t, false));
    assert!(
        anim.exiting_slots(&theme, BarDensity::Regular, false, rest)
            .is_empty()
    );
}

#[test]
fn returning_after_exit_finished_without_paint_starts_fresh_entrance() {
    let t0 = Instant::now();
    let theme = Theme::new(ThemeOptions::default());
    let mut anim = TaskbarAnim::default();
    let g2 = vec![
        group("one", &[1], false, false),
        group("two", &[2], true, false),
    ];
    let s2 = snapshot(&[(1, "one", false, "floating"), (2, "two", false, "floating")]);
    sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t0);

    let t_depart = t0 + ms(20);
    let g1 = vec![group("one", &[1], true, false)];
    let s1 = snapshot(&[(1, "one", false, "floating")]);
    sync_frame(&mut anim, &g1, &s1, BarDensity::Regular, false, t_depart);
    assert_eq!(anim.exiting.len(), 1);

    // No settle/paint runs before the exit finishes; the app returns after exit ended.
    let depth = Depth::for_density(BarDensity::Regular);
    let exit_len = secs(flight(depth.peak * EXIT_LIFT) + timing::DROP);
    let t_return = t_depart + exit_len + ms(50);
    sync_frame(&mut anim, &g2, &s2, BarDensity::Regular, false, t_return);
    assert!(anim.exiting.is_empty());
    // Fresh entrance waits ENTRANCE_DELAY below the bar before rising.
    let waiting = anim.app_visual(
        &g2[1],
        0,
        &theme,
        BarDensity::Regular,
        false,
        t_return + ms(10),
    );
    assert!(
        (waiting.y_offset - depth.below).abs() < 0.01 && waiting.opacity <= 0.0,
        "fresh entrance waits below the bar: {waiting:?}"
    );
}

/// Lays out a bar with a sound section, a system section of `marks`, one tray icon and a clock.
fn sync_end(
    anim: &mut TaskbarAnim,
    marks: &[MarkKey],
    direction: thornyui::Direction,
    now: Instant,
) -> BarLayout {
    let battery = Battery {
        percent: 50,
        charge: Charge::Discharging,
        profile: Profile::Balanced,
    };
    let arrangement = |keys: &[MarkKey]| Arrangement {
        width: 8 + 24 * u32::try_from(keys.len()).expect("a few marks"),
        marks: (0_u16..)
            .zip(keys)
            .map(|(index, key)| ArrangedMark {
                key: *key,
                mark: Mark::Battery(battery),
                start: 8.0 + 24.0 * f32::from(index),
                width: 16.0,
            })
            .collect(),
    };
    let sound = arrangement(&[MarkKey::Volume]);
    let system = arrangement(marks);
    let bar = bar_layout(
        1280,
        0,
        BarOptions {
            direction,
            tray_icons: 1,
            sound_width: sound.width,
            system_width: system.width,
            ..BarOptions::default()
        },
    );
    anim.sync(SyncInput {
        groups: &[],
        bar: &bar,
        tray: &[("tray".to_owned(), TrayIcon::None)],
        sound: &sound,
        system: &system,
        snapshot: &snapshot(&[]),
        theme: &Theme::new(ThemeOptions {
            direction,
            ..ThemeOptions::default()
        }),
        density: BarDensity::Regular,
        width: 1280,
        start_open: false,
        reduced_motion: false,
        now,
    });
    bar
}

/// Where the tray icon, the sound section, its icon and the system section are drawn.
fn end_positions(anim: &TaskbarAnim, now: Instant) -> [f32; 4] {
    let control = |section| {
        anim.control_placement(Control::Section(section), now)
            .expect("the section shows")
            .span
    };
    let (_, _, tray) = anim.tray_icons(now).next().expect("the tray icon shows");
    let (_, volume) = anim
        .section_marks(Section::Sound, now)
        .next()
        .expect("the volume shows");
    [
        tray.span.x,
        control(Section::Sound).x,
        volume.span.x,
        control(Section::System).x,
    ]
}

#[test]
fn an_arriving_status_icon_pushes_its_neighbours_in_step_without_a_jump() {
    use thornyui::Direction::{LeftToRight, RightToLeft};
    for direction in [LeftToRight, RightToLeft] {
        let now = Instant::now();
        let mut anim = TaskbarAnim::default();
        sync_end(&mut anim, &[MarkKey::Wireless], direction, now);
        let before = end_positions(&anim, now);
        assert!(!anim.settle(now, false), "the first layout is in place");

        let marks = [MarkKey::Bluetooth, MarkKey::Wireless];
        let bar = sync_end(&mut anim, &marks, direction, now);
        assert_eq!(end_positions(&anim, now), before, "nothing jumps");
        let mut previous = [0.0; 4];
        for millis in (0..=250).step_by(10) {
            let now = now + ms(millis);
            let moved: Vec<f32> = end_positions(&anim, now)
                .iter()
                .zip(before)
                .map(|(x, before)| (x - before).abs())
                .collect();
            // The system section grows away from the clock, so mirrored only its width changes.
            let pushed = if direction == LeftToRight { 4 } else { 3 };
            for (index, distance) in moved.iter().take(pushed).enumerate() {
                assert!(
                    (distance - moved[0]).abs() < 0.01,
                    "{moved:?} at {millis} ms"
                );
                assert!(*distance >= previous[index] - 0.01, "moves one way");
                previous[index] = *distance;
            }
        }
        let end = now + ms(300);
        assert!(!anim.settle(end, false));
        let sound = bar.sound.expect("the section fits");
        let system = bar.system.expect("the section fits");
        let [tray, sound_x, _, system_x] = end_positions(&anim, end);
        assert_eq!(tray, coordinate(bar.tray[0].x));
        assert_eq!(
            (sound_x, system_x),
            (coordinate(sound.x), coordinate(system.x))
        );
        assert_eq!((tray - before[0]).abs(), 24.0);
    }
}

#[test]
fn a_leaving_status_icon_fades_while_the_gap_closes() {
    let now = Instant::now();
    let mut anim = TaskbarAnim::default();
    let direction = thornyui::Direction::LeftToRight;
    let both = [MarkKey::Bluetooth, MarkKey::Wireless];
    sync_end(&mut anim, &both, direction, now);
    sync_end(&mut anim, &[MarkKey::Wireless], direction, now);
    let opacities = |anim: &TaskbarAnim, now| {
        anim.section_marks(Section::System, now)
            .map(|(_, place)| place.opacity)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        opacities(&anim, now),
        [1.0, 1.0],
        "nothing vanishes at once"
    );
    let gone = now + ms(120);
    assert!(anim.settle(gone, false), "the neighbours still move");
    assert_eq!(opacities(&anim, gone), [1.0]);
    assert!(!anim.settle(now + ms(300), false));
}

#[test]
fn the_overflow_button_fades_in_and_out() {
    let now = Instant::now();
    let mut anim = TaskbarAnim::default();
    let names: Vec<String> = (0..40).map(|index| format!("app{index}")).collect();
    let many: Vec<TaskGroup> = names
        .iter()
        .map(|name| group(name, &[], false, false))
        .collect();
    let snap = snapshot(&[]);
    sync_frame(
        &mut anim,
        &many[..2],
        &snap,
        BarDensity::Regular,
        false,
        now,
    );
    assert_eq!(anim.overflow_placement(now), None);
    sync_frame(&mut anim, &many, &snap, BarDensity::Regular, false, now);
    let opacity = |anim: &TaskbarAnim, now| anim.overflow_placement(now).map(|place| place.opacity);
    assert_eq!(opacity(&anim, now), Some(0.0));
    let shown = now + ms(400);
    assert_eq!(opacity(&anim, shown), Some(1.0));
    sync_frame(
        &mut anim,
        &many[..2],
        &snap,
        BarDensity::Regular,
        false,
        shown,
    );
    assert_eq!(opacity(&anim, shown), Some(1.0));
    anim.settle(shown + ms(150), false);
    assert_eq!(opacity(&anim, shown + ms(150)), None);
}
