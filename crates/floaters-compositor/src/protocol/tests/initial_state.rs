//! Fullscreen and maximized requests before and after a toplevel maps, and the outputs a window
//! is told it is on.
use super::{resizing::window_client, *};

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
