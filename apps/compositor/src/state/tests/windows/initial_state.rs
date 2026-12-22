//! Fullscreen and maximized requests before and after a toplevel maps, and the outputs a window
//! is told it is on.
use crate::state::tests::*;
use smithay::{
    backend::input::ButtonState, reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    wayland::shell::xdg::XdgShellHandler,
};

/// A toplevel that has had its initial configure and no buffer yet.
fn unmapped_toplevel(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<(UnixStream, ToplevelSurface)> {
    let (mut wire, _surface, globals) = client_surface(display, state)?;
    bind_global(&mut wire, &globals, "xdg_wm_base", 1, 6)?;
    // get_xdg_surface(7, wl_surface 4), get_toplevel(8), wl_surface.commit
    wire.write_all(&words(&[6, (16 << 16) | 2, 7, 4, 7, (12 << 16) | 1, 8]))?;
    wire.write_all(&words(&[4, (8 << 16) | 6]))?;
    display.dispatch_clients(state)?;
    let toplevel = state.pending_windows.last().expect("test toplevel").clone();
    assert!(toplevel.is_initial_configure_sent());
    Ok((wire, toplevel))
}

fn pending(toplevel: &ToplevelSurface) -> (Option<(i32, i32)>, bool, bool) {
    toplevel.with_pending_state(|pending| {
        (
            pending.size.map(|size| (size.w, size.h)),
            pending.states.contains(xdg_toplevel::State::Fullscreen),
            pending.states.contains(xdg_toplevel::State::Maximized),
        )
    })
}

#[test]
fn a_toplevel_is_configured_for_the_state_it_asks_for_before_it_maps() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    state.policy.add_output_with_work_area(
        floaters_core::OutputId(1),
        Rect::new(0, 0, 1280, 800)?,
        Rect::new(0, 0, 1280, 752)?,
    )?;
    let (mut wire, toplevel) = unmapped_toplevel(&mut display, &mut state)?;
    assert_eq!(
        pending(&toplevel),
        (None, false, false),
        "the client chooses its size"
    );
    // xdg_toplevel.set_maximized
    wire.write_all(&words(&[8, (8 << 16) | 9]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(pending(&toplevel), (Some((1280, 752)), false, true));
    // xdg_toplevel.set_fullscreen(null)
    wire.write_all(&words(&[8, (12 << 16) | 0xb, 0]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(pending(&toplevel), (Some((1280, 800)), true, false));
    // unset_fullscreen goes back to the maximized request.
    wire.write_all(&words(&[8, (8 << 16) | 0xc]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(pending(&toplevel), (Some((1280, 752)), false, true));
    Ok(())
}

#[test]
fn a_window_that_opens_fullscreen_chooses_its_floating_size() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, surface, id) = window_client(&mut display, &mut state, false)?;
    let WindowSurface::Wayland(toplevel) = &state.windows[&id].surface else {
        unreachable!("xdg toplevel");
    };
    let toplevel = toplevel.clone();
    state.request_initial_state(&toplevel, |requested| requested.fullscreen = true);
    state.apply_initial_state(id, &surface);
    state.configure_window(id);
    assert_eq!(pending(&toplevel), (Some((1280, 800)), true, false));
    state.unfullscreen_request(toplevel.clone());
    assert_eq!(pending(&toplevel), (None, false, false));
    // Any other geometry is the policy's to dictate.
    state
        .policy
        .move_resize(id, floaters_core::OutputId(1), Rect::new(50, 60, 500, 400)?)?;
    state.configure_window(id);
    assert_eq!(pending(&toplevel), (Some((500, 400)), false, false));
    Ok(())
}

#[test]
fn a_hidden_window_chooses_its_size_again() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, id) = window_client(&mut display, &mut state, false)?;
    let WindowSurface::Wayland(toplevel) = &state.windows[&id].surface else {
        unreachable!("xdg toplevel");
    };
    let toplevel = toplevel.clone();
    state.fullscreen_window(id, None);
    state.configure_window(id);
    assert_eq!(pending(&toplevel), (Some((1280, 800)), true, false));
    // wl_surface.attach(null), wl_surface.commit
    wire.write_all(&words(&[4, (20 << 16) | 1, 0, 0, 0, 4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    assert!(!state.windows.contains_key(&id));
    assert_eq!(pending(&toplevel), (None, false, false));
    Ok(())
}

#[test]
fn a_window_enters_only_the_outputs_its_content_overlaps() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _surface, id) = window_client(&mut display, &mut state, false)?;
    let (own, side) = (floaters_core::OutputId(1), floaters_core::OutputId(2));
    state
        .policy
        .add_output(side, Rect::new(1280, -300, 800, 1280)?)?;
    let entered = |state: &State| state.entered_outputs(state.policy.window(id).expect("window"));
    // The shadow of a fullscreen window reaches the neighbour; its content doesn't.
    state.fullscreen_window(id, None);
    assert_eq!(entered(&state), [own]);
    state
        .policy
        .move_resize(id, own, Rect::new(0, 0, 1288, 800)?)?;
    assert_eq!(
        entered(&state),
        [own],
        "a window border's worth is too little"
    );
    state
        .policy
        .move_resize(id, own, Rect::new(1080, 100, 300, 200)?)?;
    assert_eq!(entered(&state), [own, side]);
    state.fullscreen_window(id, Some(side));
    assert_eq!(entered(&state), [side]);
    Ok(())
}

#[test]
fn dragging_an_initially_maximized_window_lets_the_client_size_and_reanchors() -> anyhow::Result<()>
{
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let WindowSurface::Wayland(toplevel) = &state.windows[&id].surface else {
        unreachable!("xdg toplevel");
    };
    let toplevel = toplevel.clone();
    state.request_initial_state(&toplevel, |requested| requested.maximized = true);
    state.apply_initial_state(id, &surface);
    state.configure_windows();
    state.animations.finish();
    let max_serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        max_serial,
        [0, 0, 1280, 800],
    )?;

    // Drag the maximized window horizontally past the restore threshold while holding the button.
    hover(&mut state, 100.0, 20.0);
    state.button(0x110, ButtonState::Pressed, 2);
    request_client_move(&mut display, &mut state, &mut wire)?;
    assert!(state.interaction.is_some());
    state.motion((220.0, 20.0).into(), 3);
    assert_eq!(
        pending(&toplevel),
        (None, false, false),
        "dragging an initially maximized window still leaves its floating size to the client"
    );

    // Client picks its floating size mid-drag; policy adopts it and anchors under the pointer.
    let restore_serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        restore_serial,
        [26, 23, 500, 400],
    )?;
    let anchored = state.policy.window(id).expect("test window").geometry();
    assert_eq!((anchored.width(), anchored.height()), (500, 400));
    assert!(
        anchored.x() <= 220 && 220 <= anchored.x() + i32::try_from(anchored.width())?,
        "restored window stays anchored under the pointer"
    );
    assert_eq!(pending(&toplevel), (Some((500, 400)), false, false));

    // Continuing the drag moves the adopted 500x400 window rather than snapping back to 1280x800.
    state.motion((260.0, 50.0).into(), 4);
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(anchored.x() + 40, anchored.y() + 30, 500, 400)?
    );
    state.button(0x110, ButtonState::Released, 5);
    assert!(state.interaction.is_none());
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(anchored.x() + 40, anchored.y() + 30, 500, 400)?
    );
    Ok(())
}

#[test]
fn work_area_change_before_restore_still_lets_initially_maximized_window_choose_size()
-> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, id) = window_client(&mut display, &mut state, false)?;
    let WindowSurface::Wayland(toplevel) = &state.windows[&id].surface else {
        unreachable!("xdg toplevel");
    };
    let toplevel = toplevel.clone();
    state.request_initial_state(&toplevel, |requested| requested.maximized = true);
    state.apply_initial_state(id, &surface);
    state.configure_windows();
    let max_serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        max_serial,
        [0, 0, 1280, 800],
    )?;

    // Taskbar reserves space while the browser is still maximized.
    state.policy.add_output_with_work_area(
        floaters_core::OutputId(1),
        Rect::new(0, 0, 1280, 800)?,
        Rect::new(0, 0, 1280, 756)?,
    )?;
    state.configure_windows();
    let resized_max = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        resized_max,
        [0, 0, 1280, 756],
    )?;

    state.unmaximize_request(toplevel.clone());
    assert_eq!(pending(&toplevel), (None, false, false));
    let restore_serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        restore_serial,
        [20, 20, 500, 400],
    )?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(390, 178, 500, 400)?
    );
    Ok(())
}

#[test]
fn touch_dragging_an_initially_maximized_window_adopts_the_client_size() -> anyhow::Result<()> {
    use smithay::backend::input::TouchSlot;
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, id) = window_client(&mut display, &mut state, true)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let WindowSurface::Wayland(toplevel) = &state.windows[&id].surface else {
        unreachable!("xdg toplevel");
    };
    let toplevel = toplevel.clone();
    state.request_initial_state(&toplevel, |requested| requested.maximized = true);
    state.apply_initial_state(id, &surface);
    state.configure_windows();
    state.animations.finish();
    let title = crate::scene::title_height(
        &state.windows[&id].surface,
        floaters_core::Placement::Maximized,
    );
    let max_serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        max_serial,
        [0, 0, 1280, u32::try_from(800 - title)?],
    )?;

    let slot = TouchSlot::from(Some(1));
    state.touch_down(slot, (640.0, 16.0).into(), 1);
    state.touch_motion(slot, (760.0, 16.0).into(), 2);
    assert_eq!(pending(&toplevel), (None, false, false));
    let restore_serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        restore_serial,
        [0, 0, 500, 400],
    )?;
    let expected_height = u32::try_from(400 + title)?;
    let anchored = state.policy.window(id).expect("test window").geometry();
    assert_eq!(
        (anchored.width(), anchored.height()),
        (500, expected_height)
    );
    state.touch_motion(slot, (800.0, 46.0).into(), 3);
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(anchored.x() + 40, anchored.y() + 30, 500, expected_height)?
    );
    state.touch_up(slot, 4);
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(anchored.x() + 40, anchored.y() + 30, 500, expected_height)?
    );
    Ok(())
}
