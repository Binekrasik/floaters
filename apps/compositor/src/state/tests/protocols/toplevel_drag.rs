//! Window attachments preserve data-device negotiation and release without reentering the pointer lock.
use crate::state::tests::*;
use smithay::{backend::input::ButtonState, reexports::wayland_server::Resource};

fn drag_client(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<(UnixStream, WlSurface, WindowId)> {
    let (_registry_wire, _, globals) = client_surface(display, state)?;
    let (mut wire, surface, id) = window_client(display, state, false)?;
    bind_global(&mut wire, &globals, "xdg_toplevel_drag_manager_v1", 1, 14)?;
    bind_global(&mut wire, &globals, "wl_data_device_manager", 3, 15)?;
    wire.write_all(&words(&[
        15,
        (16 << 16) | 1,
        16,
        6, // data device for the window's seat
        15,
        12 << 16,
        17, // data source
        17,
        (12 << 16) | 2,
        2, // move action
        14,
        (16 << 16) | 1,
        18,
        17, // toplevel drag
    ]))?;
    display.dispatch_clients(state)?;
    Ok((wire, surface, id))
}

fn attach(wire: &mut UnixStream, x: u32, y: u32) -> anyhow::Result<()> {
    wire.write_all(&words(&[18, (20 << 16) | 1, 10, x, y]))?;
    Ok(())
}

fn start_drag(
    display: &mut Display<State>,
    state: &mut State,
    wire: &mut UnixStream,
) -> anyhow::Result<()> {
    hover(state, 180.0, 180.0);
    state.button(0x110, ButtonState::Pressed, 2);
    let serial = state
        .seat
        .get_pointer()
        .unwrap()
        .with_grab(|serial, _| serial)
        .unwrap();
    wire.write_all(&words(&[16, 24 << 16, 17, 4, 0, serial.into()]))?;
    display.dispatch_clients(state)?;
    assert!(state.toplevel_drags.is_active());
    Ok(())
}

#[test]
fn toplevel_drag_moves_an_existing_window_and_releases_the_pointer() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, id) = drag_client(&mut display, &mut state)?;
    attach(&mut wire, 80, 80)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        state.dragged_toplevel(),
        None,
        "attachment alone cannot start a move"
    );
    assert_eq!(
        state.policy.window(id).unwrap().geometry(),
        Rect::new(100, 100, 200, 200)?
    );
    start_drag(&mut display, &mut state, &mut wire)?;
    assert_eq!(state.dragged_toplevel(), Some(id));
    state.pointer_location = (400.0, 350.0).into();
    state.update_toplevel_drag();
    assert_eq!(
        state.policy.window(id).unwrap().geometry(),
        Rect::new(320, 270, 200, 200)?
    );
    assert!(
        state.pointer_motion_focus().is_none(),
        "the dragged window cannot receive its own drop"
    );
    state.button(0x110, ButtonState::Released, 3);
    assert!(!state.toplevel_drags.is_active());
    assert_eq!(state.dragged_toplevel(), None);
    assert!(!state.seat.get_pointer().unwrap().is_grabbed());
    hover(&mut state, 400.0, 350.0);
    assert_eq!(
        state.seat.get_pointer().unwrap().current_focus(),
        Some(surface)
    );
    wire.write_all(&words(&[18, 8 << 16]))?;
    display.dispatch_clients(&mut state)?;
    Ok(())
}

#[test]
fn toplevel_drag_survives_origin_unmap_and_allows_reattachment() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = drag_client(&mut display, &mut state)?;
    start_drag(&mut display, &mut state, &mut wire)?;
    attach(&mut wire, 80, 80)?;
    display.dispatch_clients(&mut state)?;
    wire.write_all(&words(&[4, (20 << 16) | 1, 0, 0, 0, 4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.policy.window(id).is_none());
    assert!(
        state.toplevel_drags.is_active(),
        "unmapping the origin must not cancel the drag"
    );
    assert!(state.seat.get_pointer().unwrap().is_grabbed());
    assert_eq!(state.dragged_toplevel(), None);
    // The same live toplevel can be attached again after its null-buffer commit.
    attach(&mut wire, 25, 20)?;
    display.dispatch_clients(&mut state)?;
    state.cancel_pointer_input();
    assert!(!state.toplevel_drags.is_active());
    assert!(!state.seat.get_pointer().unwrap().is_grabbed());
    Ok(())
}

#[test]
fn toplevel_drag_targets_the_window_under_the_attachment() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_target_wire, target, _) = window_client(&mut display, &mut state, false)?;
    let (mut wire, _, id) = drag_client(&mut display, &mut state)?;
    attach(&mut wire, 80, 80)?;
    display.dispatch_clients(&mut state)?;
    start_drag(&mut display, &mut state, &mut wire)?;
    assert_eq!(state.dragged_toplevel(), Some(id));
    assert_eq!(
        state.pointer_motion_focus().map(|(surface, _)| surface),
        Some(target)
    );
    state.button(0x110, ButtonState::Released, 3);
    assert!(!state.seat.get_pointer().unwrap().is_grabbed());
    Ok(())
}

#[test]
fn toplevel_drag_rejects_reused_sources_duplicate_attachments_and_early_destruction()
-> anyhow::Result<()> {
    for request in [
        words(&[14, (16 << 16) | 1, 19, 17]),
        words(&[18, (20 << 16) | 1, 10, 80, 80]),
        words(&[18, 8 << 16]),
        words(&[16, (16 << 16) | 1, 17, 0]),
    ] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, _, _) = drag_client(&mut display, &mut state)?;
        attach(&mut wire, 80, 80)?;
        display.dispatch_clients(&mut state)?;
        start_drag(&mut display, &mut state, &mut wire)?;
        let client = state
            .windows
            .values()
            .next()
            .unwrap()
            .surface
            .wl_surface()
            .client()
            .unwrap();
        wire.write_all(&request)?;
        display.dispatch_clients(&mut state)?;
        assert!(
            client.get_credentials(&display.handle()).is_err(),
            "invalid drag request must disconnect its client"
        );
    }
    Ok(())
}
