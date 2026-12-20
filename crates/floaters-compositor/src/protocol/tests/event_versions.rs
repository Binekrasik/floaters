//! Clients only get events that the version they bound has; libwayland aborts them on any other.
use super::{xdg_output::events, *};
use smithay::{backend::input::ButtonState, reexports::wayland_server::protocol::wl_seat::WlSeat};

const DATA_OFFER: u16 = 0;
const ENTER: u16 = 1;
const OFFER: u16 = 0;
const SOURCE_ACTIONS: u16 = 1;

/// Drags from a version 3 client over a window whose client bound `version` of the data device
/// manager, and returns the events that window's client got.
fn drag_over_client(version: u32) -> anyhow::Result<Vec<(u32, u16, Vec<u8>)>> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_registry_wire, _, globals) = client_surface(&mut display, &mut state)?;
    let (mut target_wire, target, target_id) =
        resizing::window_client(&mut display, &mut state, false)?;
    bind_global(
        &mut target_wire,
        &globals,
        "wl_data_device_manager",
        version,
        14,
    )?;
    target_wire.write_all(&words(&[14, (16 << 16) | 1, 15, 6]))?;
    state.policy.move_resize(
        target_id,
        floaters_core::OutputId(1),
        Rect::new(600, 100, 200, 200)?,
    )?;

    let (mut wire, _, _) = resizing::window_client(&mut display, &mut state, false)?;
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
        24 << 16,
        11,
        u32::from_ne_bytes(*b"text"),
        u32::from_ne_bytes(*b"/pla"),
        u32::from_ne_bytes(*b"in\0\0"), // offer("text/plain")
        16,
        (12 << 16) | 2,
        1, // set_actions(copy)
    ]))?;
    display.dispatch_clients(&mut state)?;

    resizing::hover(&mut state, 180.0, 180.0);
    state.button(0x110, ButtonState::Pressed, 2);
    let serial = state
        .seat
        .get_pointer()
        .unwrap()
        .with_grab(|serial, _| serial)
        .unwrap();
    wire.write_all(&words(&[15, 24 << 16, 16, 4, 0, serial.into()]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    drain(&mut target_wire)?;

    resizing::hover(&mut state, 700.0, 200.0);
    assert_eq!(
        state.pointer_motion_focus().map(|(surface, _)| surface),
        Some(target)
    );
    display.flush_clients()?;
    let received = events(&drain(&mut target_wire)?)?;
    state.button(0x110, ButtonState::Released, 3);
    display.dispatch_clients(&mut state)?;
    Ok(received)
}

#[test]
fn a_drag_sends_source_actions_only_to_clients_that_know_them() -> anyhow::Result<()> {
    for version in 1..=3 {
        let received = drag_over_client(version)?;
        let opcodes = |object| {
            received
                .iter()
                .filter(move |event| event.0 == object)
                .map(|event| event.1)
                .collect::<Vec<_>>()
        };
        assert_eq!(opcodes(15), [DATA_OFFER, ENTER], "version {version}");
        let (_, _, offer) = received
            .iter()
            .find(|event| (event.0, event.1) == (15, DATA_OFFER))
            .expect("data offer");
        let offer = u32::from_ne_bytes(offer[..4].try_into()?);
        let expected: &[u16] = if version < 3 {
            &[OFFER]
        } else {
            &[OFFER, SOURCE_ACTIONS]
        };
        assert_eq!(opcodes(offer), expected, "version {version}");
    }
    Ok(())
}

#[test]
fn the_backend_withholds_events_newer_than_the_bound_version() -> anyhow::Result<()> {
    const NAME: u16 = 1;
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    for version in 1..=2 {
        let (mut wire, surface, globals) = client_surface(&mut display, &mut state)?;
        bind_global(&mut wire, &globals, "wl_seat", version, 6)?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        drain(&mut wire)?;

        let client = surface.client().expect("test client is connected");
        let seat = client.object_from_protocol_id::<WlSeat>(&display.handle(), 6)?;
        seat.name("unguarded".into());
        display.flush_clients()?;
        let names = events(&drain(&mut wire)?)?
            .iter()
            .filter(|event| (event.0, event.1) == (6, NAME))
            .count();
        assert_eq!(names, usize::from(version >= 2), "version {version}");
        assert!(client.get_credentials(&display.handle()).is_ok());
    }
    Ok(())
}
