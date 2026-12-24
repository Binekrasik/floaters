//! Pointer grabs while the surface under the pointer moves.
use crate::state::tests::*;
use smithay::{reexports::wayland_server::Resource, utils::SERIAL_COUNTER};

#[test]
fn implicit_pointer_grab_tracks_a_moving_origin_without_changing_target() -> anyhow::Result<()> {
    use smithay::{
        backend::input::ButtonState,
        input::pointer::{ButtonEvent, MotionEvent},
    };

    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, globals) = client_surface(&mut display, &mut state)?;
    let (_other_wire, other, _) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wl_seat", 5, 6)?;
    wire.write_all(&words(&[6, 12 << 16, 7]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    drain(&mut wire)?;

    let pointer = state.seat.get_pointer().expect("test pointer");
    pointer.motion(
        &mut state,
        Some((surface.clone(), (100.0, 100.0).into())),
        &MotionEvent {
            location: (120.0, 130.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: 1,
        },
    );
    pointer.button(
        &mut state,
        &ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time: 1,
            button: 0x110,
            state: ButtonState::Pressed,
        },
    );
    let motions = [
        (
            Some((surface.clone(), (150.0, 130.0).into())),
            (170.0, 160.0),
            (20, 30),
        ),
        (None, (180.0, 170.0), (30, 40)),
        (
            Some((other, (800.0, 500.0).into())),
            (900.0, 600.0),
            (750, 470),
        ),
    ];
    for (focus, location, (local_x, local_y)) in motions {
        pointer.motion(
            &mut state,
            focus,
            &MotionEvent {
                location: location.into(),
                serial: SERIAL_COUNTER.next_serial(),
                time: 2,
            },
        );
        pointer.frame(&mut state);
        display.flush_clients()?;
        let events = drain(&mut wire)?;
        assert!(
            events.windows(20).any(|event| {
                event == words(&[7, (20 << 16) | 2, 2, local_x * 256, local_y * 256])
            }),
            "motion must use the grabbed window's current origin"
        );
        assert_eq!(pointer.current_focus(), Some(surface.clone()));
        assert_eq!(pointer.current_location(), location.into());
        assert_eq!(
            pointer.grab_start_data().expect("button is held").focus,
            Some((surface.clone(), (100.0, 100.0).into())),
            "the original press data must remain intact"
        );
    }
    Ok(())
}

#[test]
fn a_titlebar_subsurface_can_move_its_toplevel_only_with_the_active_press_serial()
-> anyhow::Result<()> {
    use smithay::{backend::input::ButtonState, input::pointer::MotionEvent};

    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, root, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "xdg_wm_base", 1, 6)?;
    bind_global(&mut wire, &globals, "wl_subcompositor", 1, 7)?;
    wire.write_all(&words(&[
        6,
        (16 << 16) | 2,
        8,
        4,
        8,
        (12 << 16) | 1,
        9,
        3,
        12 << 16,
        10,
        7,
        (20 << 16) | 1,
        11,
        10,
        4,
    ]))?;
    display.dispatch_clients(&mut state)?;
    let child = root
        .client()
        .expect("connected client")
        .object_from_protocol_id::<WlSurface>(&display.handle(), 10)?;
    let output = floaters_core::OutputId(0);
    state
        .policy
        .add_output(output, Rect::new(0, 0, 1280, 800)?)?;
    let geometry = Rect::new(100, 100, 400, 300)?;
    let id = state
        .policy
        .create_window(output, state.policy.workspace(), geometry)?;
    let toplevel = state.pending_windows.pop().expect("created toplevel");
    state.windows.insert(
        id,
        ManagedWindow {
            id,
            external_id: 1,
            surface: WindowSurface::Wayland(toplevel),
            last_frame_size: None,
            decoration: Decoration::new(),
            snapshot: crate::animation::Snapshot::default(),
            settled_behind: false,
            probe: crate::window::responsiveness::Probe::default(),
            foreign_toplevel: None,
        },
    );
    let pointer = state.seat.get_pointer().expect("test pointer");
    state.pointer_location = (120.0, 120.0).into();
    pointer.motion(
        &mut state,
        Some((child.clone(), (100.0, 100.0).into())),
        &MotionEvent {
            location: (120.0, 120.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: 1,
        },
    );
    state.button(0x110, ButtonState::Pressed, 1);
    let serial = pointer
        .with_grab(|serial, _| serial)
        .expect("client press grab");
    state.start_client_interaction(&root, SERIAL_COUNTER.next_serial(), None);
    assert!(
        state.interaction.is_none(),
        "reject a serial that did not start the grab"
    );
    state.start_client_interaction(&root, serial, None);
    assert!(
        state.interaction.is_some(),
        "accept a press on the toplevel's own subsurface"
    );
    state.button(0x110, ButtonState::Released, 2);
    assert!(state.interaction.is_none());
    assert!(!pointer.is_grabbed());
    state.start_client_interaction(&root, serial, None);
    assert!(
        state.interaction.is_none(),
        "reject a serial after its button was released"
    );
    Ok(())
}
