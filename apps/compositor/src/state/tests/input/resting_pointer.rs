//! Pointer focus while the scene changes beneath a pointer that doesn't move.
use crate::state::tests::*;
use smithay::backend::input::ButtonState;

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
