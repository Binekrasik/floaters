//! Drag icons and the cursor shown during a drag.
use crate::state::tests::*;
use smithay::{
    input::SeatHandler,
    wayland::{compositor, selection::data_device::ClientDndGrabHandler},
};

#[test]
fn drag_icon_offsets_commit_once_and_drop_or_destruction_clears_the_icon() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, _) = client_surface(&mut display, &mut state)?;
    compositor::give_role(
        &surface,
        smithay::wayland::selection::data_device::DND_ICON_ROLE,
    )
    .unwrap();
    let seat = state.seat.clone();
    ClientDndGrabHandler::started(&mut state, None, Some(surface.clone()), seat.clone());
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));
    state.update_pointer_cursor();
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));
    wire.write_all(&words(&[
        4,
        (16 << 16) | 0x000a,
        (-12i32).cast_unsigned(),
        (-18i32).cast_unsigned(),
        4,
        (8 << 16) | 6,
    ]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.drag_icon.as_ref().unwrap().offset, (-12, -18).into());
    assert_eq!(
        state
            .drag_icon
            .as_ref()
            .unwrap()
            .location((100.0, 100.0).into(), (40, 20)),
        Some((48, 62).into())
    );
    wire.write_all(&words(&[4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.drag_icon.as_ref().unwrap().offset, (-12, -18).into());
    ClientDndGrabHandler::dropped(&mut state, None, true, seat.clone());
    assert!(state.drag_icon.is_none());
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Default));
    ClientDndGrabHandler::started(&mut state, None, Some(surface.clone()), seat.clone());
    ClientDndGrabHandler::dropped(&mut state, None, false, seat.clone());
    assert!(state.drag_icon.is_none());
    ClientDndGrabHandler::started(&mut state, None, Some(surface), seat);
    wire.write_all(&words(&[4, 8 << 16]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.drag_icon.is_none());
    Ok(())
}

#[test]
fn dnd_shows_grabbing_cursor_unless_explicitly_hidden_during_the_drag() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, surface, _) = client_surface(&mut display, &mut state)?;
    let seat = state.seat.clone();

    // A pre-drag hidden cursor does not suppress the grabbing cursor when DnD begins.
    SeatHandler::cursor_image(&mut state, &seat, CursorImageStatus::Hidden);
    ClientDndGrabHandler::started(&mut state, None, None, seat.clone());
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    // Client cursor updates to visible shapes or surfaces during DnD keep the grabbing cursor.
    SeatHandler::cursor_image(
        &mut state,
        &seat,
        CursorImageStatus::Named(CursorIcon::Move),
    );
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));
    SeatHandler::cursor_image(&mut state, &seat, CursorImageStatus::Surface(surface));
    state.update_pointer_cursor();
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    // Explicitly hiding the cursor during DnD hides it until the client restores one or drops.
    SeatHandler::cursor_image(&mut state, &seat, CursorImageStatus::Hidden);
    assert_eq!(state.cursor, CursorImageStatus::Hidden);
    state.update_pointer_cursor();
    assert_eq!(state.cursor, CursorImageStatus::Hidden);

    // Restoring a visible cursor mid-drag brings the grabbing cursor back.
    SeatHandler::cursor_image(
        &mut state,
        &seat,
        CursorImageStatus::Named(CursorIcon::Default),
    );
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    ClientDndGrabHandler::dropped(&mut state, None, false, seat);
    assert_eq!(state.dnd_cursor, DndCursor::Inactive);
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Default));
    Ok(())
}

#[test]
fn wire_dnd_shows_grabbing_cursor_and_honors_explicit_set_cursor_hide() -> anyhow::Result<()> {
    use smithay::backend::input::ButtonState;

    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_registry_wire, _, globals) = client_surface(&mut display, &mut state)?;
    let (mut wire, _, _) = window_client(&mut display, &mut state, false)?;
    bind_global(&mut wire, &globals, "wl_data_device_manager", 3, 14)?;
    wire.write_all(&words(&[
        14,
        (16 << 16) | 1,
        15,
        6, // wl_data_device for seat 6
        14,
        12 << 16,
        16, // wl_data_source
        16,
        (12 << 16) | 2,
        2, // set_actions(move)
        3,
        12 << 16,
        17, // wl_compositor.create_surface -> drag icon surface
    ]))?;
    display.dispatch_clients(&mut state)?;

    hover(&mut state, 180.0, 180.0);
    state.button(0x110, ButtonState::Pressed, 2);
    let serial = state
        .seat
        .get_pointer()
        .unwrap()
        .with_grab(|serial, _| serial)
        .unwrap();
    // wl_data_device#15.start_drag(source=16, origin=4, icon=17, serial)
    wire.write_all(&words(&[15, 24 << 16, 16, 4, 17, serial.into()]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.drag_icon.is_some());
    assert_eq!(state.dnd_cursor, DndCursor::Grabbing);
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    state.motion((200.0, 200.0).into(), 3);
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    // Drag source explicitly hides the cursor during the grab: wl_pointer#7.set_cursor(serial, nil, 0, 0).
    wire.write_all(&words(&[7, 24 << 16, serial.into(), 0, 0, 0]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.dnd_cursor, DndCursor::Hidden);
    assert_eq!(state.cursor, CursorImageStatus::Hidden);

    state.motion((220.0, 210.0).into(), 4);
    assert_eq!(state.cursor, CursorImageStatus::Hidden);

    state.button(0x110, ButtonState::Released, 5);
    assert_eq!(state.dnd_cursor, DndCursor::Inactive);
    assert!(state.drag_icon.is_none());
    Ok(())
}
