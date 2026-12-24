use super::*;
fn desktop() -> WindowManager {
    let mut m = WindowManager::new(4);
    m.add_output(OutputId(1), Rect::new(0, 0, 1920, 1040).unwrap())
        .unwrap();
    m
}
fn create(m: &mut WindowManager) -> WindowId {
    m.create_window(
        OutputId(1),
        WorkspaceId(0),
        Rect::new(10, 20, 800, 600).unwrap(),
    )
    .unwrap()
}
fn stack(m: &WindowManager) -> Vec<WindowId> {
    m.windows().map(Window::id).collect()
}
#[test]
fn a_dialog_stays_above_its_parent_and_hands_it_the_focus() {
    let mut m = desktop();
    let [main, other, dialog] = [(); 3].map(|()| create(&mut m));
    m.set_parent(dialog, Some(main)).unwrap();
    assert_eq!(stack(&m), [main, other, dialog]);
    m.focus(main).unwrap();
    assert_eq!(stack(&m), [other, main, dialog]);
    assert_eq!(m.focused(), Some(main));
    m.focus(other).unwrap();
    m.focus(dialog).unwrap();
    assert_eq!(stack(&m), [other, main, dialog]);
    // Another window on top doesn't take the focus the dialog leaves behind.
    m.set_always_on_top(other, true).unwrap();
    assert_eq!(stack(&m), [main, dialog, other]);
    m.remove_window(dialog).unwrap();
    assert_eq!(m.focused(), Some(main));
}
#[test]
fn a_dialog_minimizes_and_returns_with_its_parent() {
    let mut m = desktop();
    let [main, dialog, nested] = [(); 3].map(|()| create(&mut m));
    m.set_parent(dialog, Some(main)).unwrap();
    m.set_parent(nested, Some(dialog)).unwrap();
    let visible = |m: &WindowManager| [main, dialog, nested].map(|id| m.is_visible(id));
    m.minimize(main).unwrap();
    assert_eq!(visible(&m), [false; 3]);
    m.restore(nested).unwrap();
    assert_eq!(visible(&m), [true; 3]);
    // A dialog minimized on its own still blocks its parent, so using the parent brings it back.
    m.minimize(dialog).unwrap();
    assert_eq!(visible(&m), [true, false, false]);
    assert_eq!(m.focused(), Some(main));
    m.focus(main).unwrap();
    assert_eq!(visible(&m), [true; 3]);
}
#[test]
fn parents_share_their_band_and_never_form_a_cycle() {
    let mut m = desktop();
    let [dialog, main, other, nested] = [(); 4].map(|()| create(&mut m));
    // Adopting a window that sits below its new parent moves only that window.
    m.set_parent(dialog, Some(main)).unwrap();
    assert_eq!(stack(&m), [main, dialog, other, nested]);
    m.set_parent(nested, Some(dialog)).unwrap();
    m.set_always_on_top(main, true).unwrap();
    assert_eq!(stack(&m), [other, main, dialog, nested]);
    m.focus(other).unwrap();
    assert_eq!(stack(&m), [other, main, dialog, nested]);
    for parent in [main, nested] {
        assert_eq!(
            m.set_parent(main, Some(parent)),
            Err(PolicyError::ParentCycle)
        );
    }
    m.remove_window(dialog).unwrap();
    assert_eq!(m.window(nested).unwrap().parent(), Some(main));
    m.remove_window(main).unwrap();
    assert_eq!(m.window(nested).unwrap().parent(), None);
    assert_eq!(
        m.set_parent(nested, Some(main)),
        Err(PolicyError::UnknownWindow)
    );
}
#[test]
fn resize_constraints_keep_opposite_edges_and_fit_small_outputs() {
    let mut m = desktop();
    let id = create(&mut m);
    let constraints = SizeConstraints::new(200, 100, Some(500), Some(400)).unwrap();
    m.set_size_constraints(id, constraints).unwrap();
    m.resize(
        id,
        Rect::new(100, 200, 50, 50).unwrap(),
        ResizeEdge::TopLeft,
    )
    .unwrap();
    assert_eq!(
        m.window(id).unwrap().geometry(),
        Rect::new(-50, 150, 200, 100).unwrap()
    );
    m.resize(
        id,
        Rect::new(400, 200, 50, 50).unwrap(),
        ResizeEdge::TopLeft,
    )
    .unwrap();
    assert_eq!(
        m.window(id).unwrap().geometry(),
        Rect::new(250, 150, 200, 100).unwrap()
    );
    m.resize(
        id,
        Rect::new(400, 200, 1000, 600).unwrap(),
        ResizeEdge::BottomRight,
    )
    .unwrap();
    assert_eq!(
        m.window(id).unwrap().geometry(),
        Rect::new(400, 200, 500, 400).unwrap()
    );
    m.add_output(OutputId(1), Rect::new(-100, -100, 50, 40).unwrap())
        .unwrap();
    assert_eq!(
        m.window(id).unwrap().geometry(),
        Rect::new(-100, -100, 50, 40).unwrap()
    );
    assert!(SizeConstraints::new(200, 1, Some(100), None).is_err());
    assert!(SizeConstraints::new(0, 0, Some(0), None).is_err());
    assert!(SizeConstraints::new(u32::MAX, 1, None, None).is_err());
}

#[test]
fn moving_an_output_carries_its_windows_along() {
    let mut m = desktop();
    let id = create(&mut m);
    let maximized = create(&mut m);
    m.maximize(maximized).unwrap();
    let moved = Rect::new(-1920, 200, 1920, 1040).unwrap();
    m.move_output(OutputId(1), moved, moved).unwrap();
    assert_eq!(
        m.window(id).unwrap().geometry(),
        Rect::new(-1910, 220, 800, 600).unwrap()
    );
    assert_eq!(m.window(maximized).unwrap().geometry(), moved);
    assert_eq!(
        m.move_output(OutputId(2), moved, moved),
        Err(PolicyError::UnknownOutput)
    );
}

#[test]
fn resizing_past_the_taskbar_keeps_the_top_edge() {
    let mut m = desktop();
    m.add_output_with_work_area(
        OutputId(1),
        Rect::new(0, 0, 1280, 800).unwrap(),
        Rect::new(0, 0, 1280, 756).unwrap(),
    )
    .unwrap();
    let id = m
        .create_window(
            OutputId(1),
            WorkspaceId(0),
            Rect::new(100, 100, 500, 400).unwrap(),
        )
        .unwrap();
    for height in [656, 675, 700, 850, 700, 675, 656, 640] {
        m.resize(
            id,
            Rect::new(100, 100, 500, height).unwrap(),
            ResizeEdge::Bottom,
        )
        .unwrap();
        assert_eq!(
            m.window(id).unwrap().geometry(),
            Rect::new(100, 100, 500, height).unwrap(),
            "requested height {height}",
        );
    }
}

#[test]
fn resize_edges_and_corners_can_extend_beyond_output_bounds() {
    use ResizeEdge::{Bottom, BottomLeft, BottomRight, Left, Right, Top, TopLeft, TopRight};
    let mut m = desktop();
    m.add_output_with_work_area(
        OutputId(1),
        Rect::new(-640, -340, 1080, 780).unwrap(),
        Rect::new(-600, -300, 1000, 700).unwrap(),
    )
    .unwrap();
    let id = m
        .create_window(
            OutputId(1),
            WorkspaceId(0),
            Rect::new(-400, -100, 300, 200).unwrap(),
        )
        .unwrap();
    for (edge, requested) in [
        (Left, [-900, -100, 800, 200]),
        (Right, [-400, -100, 1200, 200]),
        (Top, [-400, -600, 300, 700]),
        (Bottom, [-400, -100, 300, 900]),
        (TopLeft, [-900, -600, 800, 700]),
        (TopRight, [-400, -600, 1200, 700]),
        (BottomLeft, [-900, -100, 800, 900]),
        (BottomRight, [-400, -100, 1200, 900]),
    ] {
        let [x, y, width, height] = requested;
        let requested = Rect::new(
            x,
            y,
            u32::try_from(width).unwrap(),
            u32::try_from(height).unwrap(),
        )
        .unwrap();
        m.resize(id, requested, edge).unwrap();
        assert_eq!(m.window(id).unwrap().geometry(), requested, "{edge:?}");
    }
}

#[test]
fn floating_geometry_survives_constraints_and_placement_restoration_offscreen() {
    let mut m = desktop();
    let id = create(&mut m);
    let other = create(&mut m);
    let other_geometry = m.window(other).unwrap().geometry();
    for geometry in [
        Rect::new(-300, -20, 800, 600).unwrap(),
        Rect::new(1800, 1000, 800, 600).unwrap(),
        Rect::new(-300, -200, 2400, 1600).unwrap(),
    ] {
        m.move_resize(id, OutputId(1), geometry).unwrap();
        m.set_size_constraints(id, SizeConstraints::default())
            .unwrap();
        assert_eq!(m.window(id).unwrap().geometry(), geometry);
        assert_eq!(m.focused(), Some(other));
        m.maximize(id).unwrap();
        m.restore(id).unwrap();
        assert_eq!(m.window(id).unwrap().geometry(), geometry);
        m.snap(id, Snap::Left).unwrap();
        m.restore(id).unwrap();
        assert_eq!(m.window(id).unwrap().geometry(), geometry);
        m.set_fullscreen(id, true).unwrap();
        m.set_size_constraints(id, SizeConstraints::default())
            .unwrap();
        m.set_fullscreen(id, false).unwrap();
        assert_eq!(m.window(id).unwrap().geometry(), geometry);
        m.minimize(id).unwrap();
        m.restore(id).unwrap();
        assert_eq!(m.window(id).unwrap().geometry(), geometry);
        assert_eq!(m.window(other).unwrap().geometry(), other_geometry);
        m.focus(other).unwrap();
    }
}
#[test]
fn fullscreen_retains_placement_focus_and_minimization() {
    let mut m = desktop();
    let full = Rect::new(0, 0, 1920, 1080).unwrap();
    m.add_output_with_work_area(OutputId(1), full, Rect::new(0, 0, 1920, 1040).unwrap())
        .unwrap();
    let id = create(&mut m);
    let other = create(&mut m);
    let original = m.window(id).unwrap().geometry();
    for placement in [
        Placement::Floating,
        Placement::Maximized,
        Placement::Snapped(Snap::TopRight),
    ] {
        match placement {
            Placement::Floating => m.move_resize(id, OutputId(1), original).unwrap(),
            Placement::Maximized => m.maximize(id).unwrap(),
            Placement::Snapped(snap) => m.snap(id, snap).unwrap(),
            Placement::Fullscreen => unreachable!(),
        }
        let prior = m.window(id).unwrap().geometry();
        m.focus(other).unwrap();
        m.minimize(id).unwrap();
        m.set_fullscreen(id, true).unwrap();
        m.set_fullscreen(id, true).unwrap();
        assert_eq!(m.window(id).unwrap().geometry(), full);
        assert_eq!(m.window(id).unwrap().placement(), Placement::Fullscreen);
        assert_eq!(m.focused(), Some(other));
        assert!(m.window(id).unwrap().minimized());
        m.restore(id).unwrap();
        assert_eq!(m.window(id).unwrap().placement(), Placement::Fullscreen);
        m.restore(id).unwrap();
        assert_eq!(m.window(id).unwrap().placement(), placement);
        assert_eq!(m.window(id).unwrap().geometry(), prior);
    }
}
#[test]
fn fullscreen_on_another_output_moves_the_window_there() {
    let mut m = desktop();
    let full = Rect::new(0, 0, 1920, 1080).unwrap();
    let side = Rect::new(1920, -509, 1080, 1920).unwrap();
    m.add_output(OutputId(1), full).unwrap();
    m.add_output(OutputId(2), side).unwrap();
    let id = create(&mut m);
    m.move_resize(id, OutputId(1), Rect::new(100, 200, 800, 600).unwrap())
        .unwrap();
    m.fullscreen_on(id, OutputId(2)).unwrap();
    assert_eq!(m.window(id).unwrap().output(), OutputId(2));
    assert_eq!(m.window(id).unwrap().geometry(), side);
    // A request for the other output moves a window that is already fullscreen.
    m.fullscreen_on(id, OutputId(1)).unwrap();
    assert_eq!(m.window(id).unwrap().geometry(), full);
    m.fullscreen_on(id, OutputId(2)).unwrap();
    m.set_fullscreen(id, false).unwrap();
    let window = m.window(id).unwrap();
    assert_eq!(window.placement(), Placement::Floating);
    assert_eq!(window.geometry(), Rect::new(2020, -309, 800, 600).unwrap());
    assert_eq!(
        m.fullscreen_on(id, OutputId(9)),
        Err(PolicyError::UnknownOutput)
    );
}
#[test]
fn headless_windows_retain_quota_workspace_and_constraints() {
    let mut m = desktop();
    let id = create(&mut m);
    m.remove_output(OutputId(1)).unwrap();
    m.switch_workspace(WorkspaceId(1));
    let before = m.window(id).unwrap().geometry();
    assert_eq!(m.restore(id), Err(PolicyError::UnknownOutput));
    assert_eq!(m.window(id).unwrap().geometry(), before);
    assert_eq!(m.workspace(), WorkspaceId(1));
    assert_eq!(m.cycle_candidate(Some(id), false), None);
    m.set_size_constraints(
        id,
        SizeConstraints::new(50, 50, Some(100), Some(100)).unwrap(),
    )
    .unwrap();
    m.add_output(OutputId(2), Rect::new(0, 0, 1024, 768).unwrap())
        .unwrap();
    assert_eq!(m.focused(), None);
    m.switch_workspace(WorkspaceId(0));
    assert_eq!(m.focused(), Some(id));
    assert_eq!(m.window(id).unwrap().geometry().width(), 100);
    for _ in 0..3 {
        m.create_window(OutputId(2), WorkspaceId(0), before)
            .unwrap();
    }
    m.remove_output(OutputId(2)).unwrap();
    m.add_output(OutputId(1), Rect::new(0, 0, 1920, 1040).unwrap())
        .unwrap();
    assert_eq!(
        m.create_window(OutputId(1), WorkspaceId(0), before),
        Err(PolicyError::Capacity)
    );
}
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The trace checks invariants across dependent desktop operations"
)]
fn desktop_trace_preserves_focus_geometry_capacity_and_rejected_operations() {
    #[derive(Debug, PartialEq, Eq)]
    struct WindowState {
        id: WindowId,
        output: OutputId,
        workspace: WorkspaceId,
        geometry: Rect,
        placement: Placement,
        minimized: bool,
        constraints: SizeConstraints,
    }
    #[derive(Debug, PartialEq, Eq)]
    struct Snapshot {
        windows: Vec<WindowState>,
        focused: Option<WindowId>,
        workspace: WorkspaceId,
        outputs: Vec<(OutputId, Option<Rect>, Option<Rect>)>,
    }
    fn snapshot(desktop: &WindowManager) -> Snapshot {
        Snapshot {
            windows: desktop
                .windows()
                .map(|window| WindowState {
                    id: window.id(),
                    output: window.output(),
                    workspace: window.workspace(),
                    geometry: window.geometry(),
                    placement: window.placement(),
                    minimized: window.minimized(),
                    constraints: window.size_constraints(),
                })
                .collect(),
            focused: desktop.focused(),
            workspace: desktop.workspace(),
            outputs: (0..4)
                .map(|value| {
                    let id = OutputId(value);
                    (id, desktop.work_area(id), desktop.output_bounds(id))
                })
                .collect(),
        }
    }
    let mut desktop = WindowManager::new(16);
    let mut random = 0x9e37_79b9_7f4a_7c15_u64;
    let mut stale = None;
    let mut successful_actions = [0; 13];
    for _ in 0..8000 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let output = OutputId(u32::try_from(random % 4).unwrap());
        let workspace = WorkspaceId(u32::try_from((random >> 8) % 4).unwrap());
        let windows: Vec<_> = desktop.windows().map(Window::id).collect();
        let current = usize::try_from((random >> 16) % 16).unwrap();
        let id = windows.get(current).copied().or(stale);
        let action = usize::try_from((random >> 32) % 13).unwrap();
        let x = i32::try_from((random >> 40) % 2000).unwrap() - 1000;
        let geometry = Rect::new(x, -100, 600, 400).unwrap();
        let before = snapshot(&desktop);
        let outcome = match action {
            0 => desktop.add_output_with_work_area(
                output,
                Rect::new(x, -100, 1000, 800).unwrap(),
                Rect::new(x, -100, 1000, 760).unwrap(),
            ),
            1 => desktop.remove_output(output),
            2 => desktop
                .create_window(output, workspace, geometry)
                .map(|_| ()),
            3 => id.map_or(Ok(()), |id| {
                desktop.remove_window(id)?;
                stale = Some(id);
                Ok(())
            }),
            4 => id.map_or(Ok(()), |id| desktop.focus(id)),
            5 => id.map_or(Ok(()), |id| desktop.minimize(id)),
            6 => id.map_or(Ok(()), |id| desktop.restore(id)),
            7 => id.map_or(Ok(()), |id| desktop.maximize(id)),
            8 => id.map_or(Ok(()), |id| desktop.snap(id, Snap::BottomRight)),
            9 => id.map_or(Ok(()), |id| desktop.set_fullscreen(id, random & 1 == 0)),
            10 => {
                desktop.switch_workspace(workspace);
                Ok(())
            }
            11 => id.map_or(Ok(()), |id| desktop.move_resize(id, output, geometry)),
            12 => id.map_or(Ok(()), |id| {
                desktop.resize(id, geometry, ResizeEdge::TopLeft)
            }),
            _ => unreachable!(),
        };
        if outcome.is_err() {
            assert_eq!(
                snapshot(&desktop),
                before,
                "rejected action {action} changed state"
            );
        } else {
            successful_actions[action] += 1;
        }
        assert!(desktop.windows().count() <= 16);
        assert!(desktop.focused().is_none_or(|id| desktop.is_visible(id)));
        let mut identities = std::collections::HashSet::new();
        for window in desktop.windows() {
            assert!(identities.insert(window.id()));
            let geometry = window.geometry();
            assert!(
                Rect::new(
                    geometry.x(),
                    geometry.y(),
                    geometry.width(),
                    geometry.height()
                )
                .is_ok()
            );
            if let Some(area) = desktop.work_area(window.output()) {
                let expected = match window.placement() {
                    Placement::Floating => continue,
                    Placement::Fullscreen => desktop.output_bounds(window.output()).unwrap(),
                    Placement::Maximized => area,
                    Placement::Snapped(snap) => snap.geometry(area),
                };
                assert_eq!(geometry, expected);
            } else {
                assert!(!desktop.is_visible(window.id()));
            }
        }
        if let Some(stale) = stale {
            assert!(desktop.window(stale).is_none());
        }
        for backwards in [false, true] {
            if let Some(candidate) = desktop.cycle_candidate(desktop.focused(), backwards) {
                let window = desktop.window(candidate).unwrap();
                assert_eq!(window.workspace(), desktop.workspace());
                assert!(desktop.work_area(window.output()).is_some());
            }
        }
    }
    assert!(successful_actions.into_iter().all(|count| count > 0));
}
#[test]
fn portrait_halves_split_top_and_bottom() {
    let area = Rect::new(1920, 0, 1080, 1872).unwrap();
    assert_eq!(
        Snap::Left.geometry(area),
        Rect::new(1920, 0, 1080, 936).unwrap()
    );
    assert_eq!(
        Snap::Right.geometry(area),
        Rect::new(1920, 936, 1080, 936).unwrap()
    );
    assert_eq!(
        Snap::BottomRight.geometry(area),
        Rect::new(2460, 936, 540, 936).unwrap()
    );
}
#[test]
fn odd_sized_snaps_cover_work_area_without_a_gap() {
    for width in 1..100 {
        for height in 1..100 {
            let area = Rect::new(-50, -50, width, height).unwrap();
            let left = Snap::Left.geometry(area);
            let right = Snap::Right.geometry(area);
            if height > width {
                assert!(i64::from(left.y()) + i64::from(left.height()) >= i64::from(right.y()));
                assert_eq!(
                    i64::from(right.y()) + i64::from(right.height()),
                    i64::from(area.y()) + i64::from(height)
                );
                assert_eq!((left.width(), right.width()), (width, width));
            } else {
                assert!(i64::from(left.x()) + i64::from(left.width()) >= i64::from(right.x()));
                assert_eq!(
                    i64::from(right.x()) + i64::from(right.width()),
                    i64::from(area.x()) + i64::from(width)
                );
                assert_eq!((left.height(), right.height()), (height, height));
            }
            for snap in [
                Snap::TopLeft,
                Snap::TopRight,
                Snap::BottomLeft,
                Snap::BottomRight,
            ] {
                let rect = snap.geometry(area);
                assert_eq!(rect.constrained_to(area), rect);
            }
        }
    }
}
#[test]
fn always_on_top_windows_stay_above_raised_and_new_windows() {
    let mut m = desktop();
    let pinned = create(&mut m);
    let below = create(&mut m);
    let order = |m: &WindowManager| m.windows().map(Window::id).collect::<Vec<_>>();
    assert_eq!(order(&m), [pinned, below]);
    m.set_always_on_top(pinned, true).unwrap();
    assert!(m.window(pinned).unwrap().always_on_top());
    assert_eq!(order(&m), [below, pinned]);
    m.focus(below).unwrap();
    assert_eq!(order(&m), [below, pinned], "raising stays under the band");
    assert_eq!(m.focused(), Some(below));
    let newer = create(&mut m);
    assert_eq!(
        order(&m),
        [below, newer, pinned],
        "new windows open under the band"
    );
    let second = create(&mut m);
    m.set_always_on_top(second, true).unwrap();
    assert_eq!(order(&m), [below, newer, pinned, second]);
    m.focus(pinned).unwrap();
    assert_eq!(
        order(&m),
        [below, newer, second, pinned],
        "the band raises within itself"
    );
    m.set_always_on_top(pinned, false).unwrap();
    assert_eq!(order(&m), [below, newer, pinned, second]);
    assert!(
        m.set_always_on_top(
            WindowId {
                slot: 99,
                generation: 0
            },
            true
        )
        .is_err()
    );
}

#[test]
fn stale_handles_never_reach_reused_slot() {
    let mut m = desktop();
    let old = create(&mut m);
    m.remove_window(old).unwrap();
    let new = create(&mut m);
    assert_ne!(old, new);
    assert!(m.window(old).is_none());
    assert_eq!(m.focus(old), Err(PolicyError::UnknownWindow));
}
#[test]
fn minimize_keeps_maximized_placement_and_restore_geometry() {
    let mut m = desktop();
    let id = create(&mut m);
    let original = m.window(id).unwrap().geometry();
    m.maximize(id).unwrap();
    m.minimize(id).unwrap();
    assert_eq!(m.focused(), None);
    m.restore(id).unwrap();
    assert_eq!(m.window(id).unwrap().placement(), Placement::Maximized);
    m.restore(id).unwrap();
    assert_eq!(m.window(id).unwrap().geometry(), original);
}
#[test]
fn focus_workspace_and_cycle_are_immediate() {
    let mut m = desktop();
    let a = create(&mut m);
    let b = create(&mut m);
    assert_eq!(m.cycle_candidate(Some(b), false), Some(a));
    assert_eq!(m.focused(), Some(b));
    m.minimize(b).unwrap();
    assert_eq!(m.focused(), Some(a));
    m.switch_workspace(WorkspaceId(1));
    assert_eq!(m.focused(), None);
    m.focus(b).unwrap();
    assert_eq!(m.workspace(), WorkspaceId(0));
    assert!(m.is_visible(b));
}
#[test]
fn geometry_boundaries_are_rejected_or_constrained() {
    assert!(Rect::new(i32::MAX, 0, 1, 1).is_err());
    assert!(Rect::new(0, 0, u32::MAX, 1).is_err());
    assert!(Rect::new(0, 0, 0, 1).is_err());
    for x in [i32::MIN, -100, 0, 100, i32::MAX - 1] {
        let rect = Rect::new(x, 0, 1, 1).unwrap();
        let area = Rect::new(-40, -30, 80, 60).unwrap();
        let fit = rect.constrained_to(area);
        assert!(area.contains(f64::from(fit.x()), f64::from(fit.y())));
    }
}
#[test]
fn output_removal_migrates_and_reapplies_snap() {
    let mut m = desktop();
    let id = create(&mut m);
    m.add_output(OutputId(2), Rect::new(-1000, 0, 1000, 800).unwrap())
        .unwrap();
    m.snap(id, Snap::BottomRight).unwrap();
    m.remove_output(OutputId(1)).unwrap();
    let w = m.window(id).unwrap();
    assert_eq!(w.output(), OutputId(2));
    assert_eq!(w.geometry(), Rect::new(-500, 400, 500, 400).unwrap());
    m.remove_output(OutputId(2)).unwrap();
    assert!(!m.is_visible(id));
    assert_eq!(m.focused(), None);
    assert_eq!(m.focus(id), Err(PolicyError::UnknownOutput));
    let area = Rect::new(0, 0, 800, 600).unwrap();
    m.add_output(OutputId(3), area).unwrap();
    assert_eq!(m.window(id).unwrap().output(), OutputId(3));
    assert_eq!(
        m.window(id).unwrap().geometry(),
        Snap::BottomRight.geometry(area)
    );
    assert_eq!(m.focused(), Some(id));
}
#[test]
fn bounded_policy_survives_action_sequences() {
    let mut m = desktop();
    let ids: Vec<_> = (0..4).map(|_| create(&mut m)).collect();
    assert_eq!(
        m.create_window(OutputId(1), WorkspaceId(0), Rect::new(0, 0, 1, 1).unwrap()),
        Err(PolicyError::Capacity)
    );
    for step in 0..2000 {
        let id = ids[step % ids.len()];
        match step % 6 {
            0 => m.minimize(id).unwrap(),
            1 => m.maximize(id).unwrap(),
            2 => m.snap(id, Snap::TopLeft).unwrap(),
            3 => m.restore(id).unwrap(),
            4 => m.switch_workspace(WorkspaceId(1)),
            _ => m.focus(id).unwrap(),
        }
        assert!(m.focused().is_none_or(|focus| m.is_visible(focus)));
        assert!(m.windows().count() <= 4);
    }
}
fn open(m: &mut WindowManager, width: u32, height: u32) -> WindowId {
    let (output, geometry) = m.new_window_geometry(width, height).unwrap();
    m.create_window(output, WorkspaceId(0), geometry).unwrap()
}
#[test]
fn new_windows_open_centred_on_the_primary_output() {
    let mut m = WindowManager::new(8);
    m.add_output(OutputId(1), Rect::new(-1024, 0, 1024, 1280).unwrap())
        .unwrap();
    m.add_output_with_work_area(
        OutputId(2),
        Rect::new(0, 0, 1920, 1080).unwrap(),
        Rect::new(0, 0, 1920, 1040).unwrap(),
    )
    .unwrap();
    assert_eq!(m.primary_output(), Some(OutputId(2)));
    assert_eq!(
        m.new_window_geometry(800, 600),
        Some((OutputId(2), Rect::new(560, 220, 800, 600).unwrap()))
    );
    assert_eq!(
        m.new_window_geometry(4000, 4000),
        Some((OutputId(2), Rect::new(0, 0, 1920, 1040).unwrap())),
        "oversized windows shrink to the work area"
    );
    m.remove_output(OutputId(2)).unwrap();
    assert_eq!(
        m.new_window_geometry(800, 600).map(|(output, _)| output),
        Some(OutputId(1)),
        "the first output stands in for a missing primary"
    );
    assert_eq!(m.primary_output(), Some(OutputId(1)));
    assert_eq!(WindowManager::new(1).new_window_geometry(800, 600), None);
}
#[test]
fn new_windows_cascade_past_windows_on_their_spot() {
    let mut m = WindowManager::new(64);
    m.add_output(OutputId(1), Rect::new(0, 0, 1920, 1080).unwrap())
        .unwrap();
    let step = i32::try_from(CASCADE_STEP).unwrap();
    let first = open(&mut m, 800, 600);
    let second = open(&mut m, 800, 600);
    let third = open(&mut m, 400, 300);
    let at = |m: &WindowManager, id| m.window(id).unwrap().geometry();
    assert_eq!(at(&m, first), Rect::new(560, 240, 800, 600).unwrap());
    assert_eq!(
        at(&m, second),
        Rect::new(560 + step, 240 + step, 800, 600).unwrap()
    );
    assert_eq!(
        at(&m, third),
        Rect::new(760 + 2 * step, 390 + 2 * step, 400, 300).unwrap(),
        "a smaller window centred on a bigger one would hide inside it"
    );
    m.remove_window(first).unwrap();
    let reused = open(&mut m, 800, 600);
    assert_eq!(
        at(&m, reused),
        Rect::new(560, 240, 800, 600).unwrap(),
        "a freed spot is reused"
    );
    m.maximize(second).unwrap();
    let fourth = open(&mut m, 800, 600);
    assert_eq!(
        at(&m, fourth),
        Rect::new(560 + step, 240 + step, 800, 600).unwrap(),
        "maximized windows don't hold a spot"
    );
}
#[test]
fn a_window_that_resized_after_opening_still_holds_its_spot() {
    let mut m = WindowManager::new(64);
    m.add_output(OutputId(1), Rect::new(0, 0, 1920, 1080).unwrap())
        .unwrap();
    let step = i32::try_from(CASCADE_STEP).unwrap();
    let first = open(&mut m, 800, 600);
    m.move_resize(first, OutputId(1), Rect::new(560, 240, 1000, 700).unwrap())
        .unwrap();
    let second = open(&mut m, 800, 600);
    assert_eq!(
        m.window(second).unwrap().geometry(),
        Rect::new(560 + step, 240 + step, 800, 600).unwrap()
    );
}
#[test]
fn a_full_cascade_wraps_inside_the_work_area() {
    let mut m = WindowManager::new(64);
    let area = Rect::new(0, 0, 1000, 800).unwrap();
    m.add_output(OutputId(1), area).unwrap();
    // 200 spare pixels a side fit six steps of 32 past the centre.
    let spots: Vec<_> = (0..10)
        .map(|_| {
            let id = open(&mut m, 600, 400);
            let geometry = m.window(id).unwrap().geometry();
            assert_eq!(geometry.constrained_to(area), geometry);
            geometry.x()
        })
        .collect();
    assert_eq!(spots, [200, 232, 264, 296, 328, 360, 392, 200, 232, 264]);
}
#[test]
fn unsized_restore_survives_moves_and_work_area_changes_until_resized_or_confirmed() {
    let mut m = WindowManager::new(8);
    let output = OutputId(1);
    m.add_output(output, Rect::new(0, 0, 1920, 1080).unwrap())
        .unwrap();
    let id = m
        .create_window(output, WorkspaceId(0), Rect::new(0, 0, 1920, 1080).unwrap())
        .unwrap();
    m.maximize(id).unwrap();
    m.mark_restore_unsized(id).unwrap();
    assert!(m.window(id).unwrap().unsized_restore());

    // Taskbar reservation and output movement keep the placeholder unsized.
    m.add_output_with_work_area(
        output,
        Rect::new(0, 0, 1920, 1080).unwrap(),
        Rect::new(0, 0, 1920, 1036).unwrap(),
    )
    .unwrap();
    assert!(m.window(id).unwrap().unsized_restore());
    m.move_output(
        output,
        Rect::new(100, 0, 1920, 1080).unwrap(),
        Rect::new(100, 0, 1920, 1036).unwrap(),
    )
    .unwrap();
    assert!(m.window(id).unwrap().unsized_restore());

    // Restoring and pure-moving keeps it unsized; changing size or confirming clears it.
    m.restore(id).unwrap();
    m.move_resize(id, output, Rect::new(220, 0, 1920, 1036).unwrap())
        .unwrap();
    assert!(m.window(id).unwrap().unsized_restore());
    m.move_resize(id, output, Rect::new(220, 0, 800, 600).unwrap())
        .unwrap();
    assert!(!m.window(id).unwrap().unsized_restore());

    m.mark_restore_unsized(id).unwrap();
    m.resize(
        id,
        Rect::new(220, 0, 700, 500).unwrap(),
        ResizeEdge::BottomRight,
    )
    .unwrap();
    assert!(!m.window(id).unwrap().unsized_restore());

    m.mark_restore_unsized(id).unwrap();
    m.confirm_floating_size(id).unwrap();
    assert!(!m.window(id).unwrap().unsized_restore());
}
