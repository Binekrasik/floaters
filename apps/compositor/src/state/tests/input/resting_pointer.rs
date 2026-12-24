//! Pointer focus while the scene changes beneath a pointer that doesn't move.
use crate::{input::batch::Reach, state::tests::*};
use smithay::{backend::input::ButtonState, input::pointer::RelativeMotionEvent};

const POINTER: u32 = 7;
const ENTER: u16 = 0;
const LEAVE: u16 = 1;
const MOTION: u16 = 2;

/// The `wl_pointer` events the client got since the last call, without `frame`.
fn pointer_events(display: &mut Display<State>, wire: &mut UnixStream) -> anyhow::Result<Vec<u16>> {
    display.flush_clients()?;
    Ok(events(&drain(wire)?)?
        .into_iter()
        .filter(|(object, opcode, _)| *object == POINTER && *opcode <= MOTION)
        .map(|(_, opcode, _)| opcode)
        .collect())
}

#[test]
fn a_window_gets_enter_and_leave_as_it_appears_and_goes_under_a_resting_pointer()
-> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let pointer = state.seat.get_pointer().expect("test pointer");
    state.pointer_location = (180.0, 180.0).into();

    state.refresh_hover();
    assert_eq!(pointer.current_focus(), Some(surface));
    assert_eq!(pointer_events(&mut display, &mut wire)?, [ENTER]);
    state.refresh_hover();
    assert!(
        pointer_events(&mut display, &mut wire)?.is_empty(),
        "an unchanged scene sends nothing"
    );

    state.policy.minimize(id)?;
    state.configure_windows();
    state.animations.finish();
    state.refresh_hover();
    assert_eq!(pointer.current_focus(), None);
    assert_eq!(pointer_events(&mut display, &mut wire)?, [LEAVE]);
    Ok(())
}

#[test]
fn a_held_button_keeps_its_window_until_released() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let pointer = state.seat.get_pointer().expect("test pointer");
    state.motion((180.0, 180.0).into(), 1);
    state.button(0x110, ButtonState::Pressed, 2);
    pointer_events(&mut display, &mut wire)?;

    let output = state.policy.window(id).expect("test window").output();
    state
        .policy
        .move_resize(id, output, Rect::new(600, 400, 200, 200)?)?;
    state.animations.finish();
    state.refresh_hover();
    assert_eq!(pointer.current_focus(), Some(surface));
    assert!(
        pointer_events(&mut display, &mut wire)?.is_empty(),
        "a held button keeps its window"
    );

    state.button(0x110, ButtonState::Released, 3);
    state.refresh_hover();
    assert_eq!(pointer.current_focus(), None);
    assert_eq!(
        pointer_events(&mut display, &mut wire)?.last(),
        Some(&LEAVE)
    );
    Ok(())
}

#[test]
fn a_click_moves_the_pointer_first_only_when_its_window_moved() -> anyhow::Result<()> {
    const BUTTON: u16 = 3;
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let mut click = |state: &mut State, time| -> anyhow::Result<Vec<u16>> {
        state.button(0x110, ButtonState::Pressed, time);
        state.button(0x110, ButtonState::Released, time + 1);
        display.flush_clients()?;
        Ok(events(&drain(&mut wire)?)?
            .into_iter()
            .filter(|(object, opcode, _)| *object == POINTER && *opcode <= BUTTON)
            .map(|(_, opcode, _)| opcode)
            .collect())
    };
    state.motion((180.0, 180.0).into(), 1);
    assert_eq!(click(&mut state, 2)?, [ENTER, BUTTON, BUTTON]);
    assert_eq!(click(&mut state, 4)?, [BUTTON, BUTTON]);

    // The same surface is still under the pointer, but at another place of it.
    let window = state.policy.window(id).expect("test window");
    let (output, geometry) = (window.output(), window.geometry());
    state.policy.move_resize(
        id,
        output,
        Rect::new(
            geometry.x() - 10,
            geometry.y(),
            geometry.width(),
            geometry.height(),
        )?,
    )?;
    state.animations.finish();
    assert_eq!(click(&mut state, 6)?, [MOTION, BUTTON, BUTTON]);
    Ok(())
}

#[test]
fn a_batch_reaches_its_client_before_the_pointer_image_moves() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, _id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    display.flush_clients()?;
    drain(&mut wire)?;
    let image = |state: &State| {
        crate::cursor::bounds(&state.cursor, &state.cursor_theme, state.pointer_location)
    };
    let shown = state.cursor_bounds;

    state.begin_input_batch();
    for (delta, time) in [(170.0, 1), (10.0, 2)] {
        state.device_motion(
            &RelativeMotionEvent {
                delta: (delta, delta).into(),
                delta_unaccel: (delta, delta).into(),
                utime: 1,
            },
            time,
        );
        state.note_input_recipients(Reach::Focus);
    }
    assert_eq!(state.pointer_location, (180.0, 180.0).into());
    assert_eq!(state.cursor_bounds, shown, "the image waits for the batch");
    assert!(drain(&mut wire)?.is_empty(), "one write carries the batch");
    state.finish_input_batch(None, true);
    // No `flush_clients` here: ending the batch sent the events.
    let received: Vec<_> = events(&drain(&mut wire)?)?
        .into_iter()
        .filter(|(object, opcode, _)| *object == POINTER && *opcode <= MOTION)
        .map(|(_, opcode, _)| opcode)
        .collect();
    assert_eq!(received, [ENTER, MOTION]);
    assert_eq!(state.cursor_bounds, image(&state));
    assert_ne!(state.cursor_bounds, shown);
    Ok(())
}
