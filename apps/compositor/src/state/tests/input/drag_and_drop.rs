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

const DATA_DEVICE: u32 = 15;
const DATA_SOURCE: u32 = 16;
/// `wl_data_device.enter` and `wl_data_device.leave`.
const DRAG_ENTER: (u32, u16) = (DATA_DEVICE, 1);
const DRAG_LEAVE: (u32, u16) = (DATA_DEVICE, 2);
/// `wl_data_source.cancelled`.
const CANCELLED: (u32, u16) = (DATA_SOURCE, 2);

/// Two windows in the same place: the one an item is dragged from, and another to switch to.
struct SwitchedDrag {
    state: State,
    display: Display<State>,
    _event_loop: EventLoop<'static, State>,
    source: UnixStream,
    origin: WindowId,
    target: UnixStream,
    other: WindowId,
}

impl SwitchedDrag {
    /// Starts dragging an item from the window on top.
    fn start() -> anyhow::Result<Self> {
        use smithay::backend::input::ButtonState;

        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
        let (_registry_wire, _, globals) = client_surface(&mut display, &mut state)?;
        let mut data_client = || -> anyhow::Result<(UnixStream, WindowId)> {
            let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
            bind_global(&mut wire, &globals, "wl_data_device_manager", 3, 14)?;
            wire.write_all(&words(&[14, (16 << 16) | 1, DATA_DEVICE, 6]))?;
            display.dispatch_clients(&mut state)?;
            Ok((wire, id))
        };
        let (target, other) = data_client()?;
        let (mut source, origin) = data_client()?;
        source.write_all(&words(&[14, 12 << 16, DATA_SOURCE]))?;
        display.dispatch_clients(&mut state)?;
        state.motion((180.0, 180.0).into(), 1);
        state.button(0x110, ButtonState::Pressed, 2);
        let serial = state
            .seat
            .get_pointer()
            .unwrap()
            .with_grab(|serial, _| serial)
            .unwrap();
        source.write_all(&words(&[
            DATA_DEVICE,
            24 << 16,
            DATA_SOURCE,
            4,
            0,
            serial.into(),
        ]))?;
        display.dispatch_clients(&mut state)?;
        assert_eq!(state.dnd_cursor, DndCursor::Grabbing);
        state.motion((190.0, 190.0).into(), 3);
        let mut drag = Self {
            state,
            display,
            _event_loop: event_loop,
            source,
            origin,
            target,
            other,
        };
        drag.source_events()?;
        drag.target_events()?;
        Ok(drag)
    }

    fn is_held(&self) -> bool {
        self.state.dnd_cursor == DndCursor::Grabbing
            && self.state.cursor == CursorImageStatus::Named(CursorIcon::Grabbing)
            && self.state.seat.get_pointer().unwrap().is_grabbed()
    }

    fn source_events(&mut self) -> anyhow::Result<Vec<(u32, u16)>> {
        self.display.flush_clients()?;
        received(&mut self.source)
    }

    fn target_events(&mut self) -> anyhow::Result<Vec<(u32, u16)>> {
        self.display.flush_clients()?;
        received(&mut self.target)
    }

    fn key(&mut self, code: u32, state: smithay::backend::input::KeyState) {
        self.state.keyboard_input((code + 8).into(), state, 4);
    }

    /// Presses Alt and Tab and keeps Alt held.
    fn alt_tab(&mut self) {
        use smithay::backend::input::KeyState::{Pressed, Released};
        self.key(56, Pressed);
        self.key(15, Pressed);
        self.key(15, Released);
        assert!(self.state.switcher.is_open());
    }
}

fn received(wire: &mut UnixStream) -> anyhow::Result<Vec<(u32, u16)>> {
    Ok(events(&drain(wire)?)?
        .into_iter()
        .map(|(object, opcode, _)| (object, opcode))
        .collect())
}

#[test]
fn a_dragged_item_stays_on_the_cursor_through_alt_tab() -> anyhow::Result<()> {
    let mut drag = SwitchedDrag::start()?;
    drag.alt_tab();
    assert!(drag.is_held());
    let events = drag.source_events()?;
    assert!(
        events.contains(&DRAG_LEAVE),
        "nothing takes a drop under the panel"
    );
    assert!(!events.contains(&CANCELLED));
    drag.state.motion((200.0, 200.0).into(), 5);
    assert!(
        drag.target_events()?.is_empty(),
        "the panel covers the window"
    );

    drag.key(56, smithay::backend::input::KeyState::Released);
    assert_eq!(drag.state.policy.focused(), Some(drag.other));
    assert!(drag.is_held());
    assert!(
        drag.target_events()?.contains(&DRAG_ENTER),
        "the window switched to is offered the item without another motion"
    );
    Ok(())
}

#[test]
fn letting_go_of_an_item_over_the_alt_tab_panel_cancels_its_drag() -> anyhow::Result<()> {
    let mut drag = SwitchedDrag::start()?;
    drag.alt_tab();
    drag.state
        .button(0x110, smithay::backend::input::ButtonState::Released, 5);
    assert_eq!(drag.state.dnd_cursor, DndCursor::Inactive);
    assert!(!drag.state.seat.get_pointer().unwrap().is_grabbed());
    assert!(drag.source_events()?.contains(&CANCELLED));
    assert!(drag.state.switcher.is_open(), "Alt is still held");
    Ok(())
}

#[test]
fn a_dragged_item_stays_on_the_cursor_through_the_overview() -> anyhow::Result<()> {
    let mut drag = SwitchedDrag::start()?;
    drag.state.open_overview();
    assert!(drag.state.overview.is_open());
    assert!(drag.is_held());
    drag.state.close_overview();
    assert!(drag.is_held());
    assert!(!drag.source_events()?.contains(&CANCELLED));
    Ok(())
}

#[test]
fn a_dragged_item_outlasts_the_window_it_came_from_going_out_of_sight() -> anyhow::Result<()> {
    let mut drag = SwitchedDrag::start()?;
    drag.state.policy.minimize(drag.origin)?;
    drag.state.configure_windows();
    drag.state.animations.finish();
    drag.state.refresh_hover();
    assert!(drag.is_held());
    assert!(
        drag.target_events()?.contains(&DRAG_ENTER),
        "the window that shows under the resting pointer is offered the item"
    );
    drag.state.refresh_hover();
    assert!(
        drag.target_events()?.is_empty(),
        "an unchanged scene sends nothing"
    );

    assert!(drag.state.policy.step_workspace(1));
    drag.state.configure_windows();
    drag.state.animations.finish();
    drag.state.refresh_hover();
    assert!(drag.is_held());
    assert!(drag.target_events()?.contains(&DRAG_LEAVE));
    assert!(!drag.source_events()?.contains(&CANCELLED));
    Ok(())
}
