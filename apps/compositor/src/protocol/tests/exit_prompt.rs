//! The exit shortcut asks before it ends the session.
use super::resizing::window_client;
use super::*;
use smithay::backend::input::{ButtonState, KeyState};

const CTRL: u32 = 29;
const ALT: u32 = 56;
const DELETE: u32 = 111;
const ESCAPE: u32 = 1;
const ENTER: u32 = 28;
const KEY_A: u32 = 30;

fn key(state: &mut State, code: u32, pressed: bool) {
    let pressed = if pressed {
        KeyState::Pressed
    } else {
        KeyState::Released
    };
    state.keyboard_input((code + 8).into(), pressed, 0);
}
fn tap(state: &mut State, code: u32) {
    key(state, code, true);
    key(state, code, false);
}
fn exit_shortcut(state: &mut State, code: u32) {
    key(state, CTRL, true);
    key(state, ALT, true);
    tap(state, code);
    key(state, ALT, false);
    key(state, CTRL, false);
}
fn keyboard_focused(state: &State) -> bool {
    let keyboard = state.seat.get_keyboard().expect("keyboard");
    keyboard.current_focus().is_some()
}

#[test]
fn escape_stays_in_the_session_and_enter_ends_it() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _, _) = window_client(&mut display, &mut state, true)?;
    assert!(keyboard_focused(&state));
    for code in [DELETE, ESCAPE] {
        exit_shortcut(&mut state, code);
        assert!(state.exit_prompt_open());
        assert!(!keyboard_focused(&state));
        tap(&mut state, KEY_A);
        assert!(state.exit_prompt_open(), "other keys don't answer");
        tap(&mut state, ESCAPE);
        assert!(!state.exit_prompt_open());
        assert!(keyboard_focused(&state));
        assert!(state.running);
    }
    exit_shortcut(&mut state, DELETE);
    tap(&mut state, ENTER);
    assert!(!state.running);
    Ok(())
}

#[test]
fn the_fifth_quick_press_ends_the_session() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _, _) = window_client(&mut display, &mut state, true)?;
    key(&mut state, CTRL, true);
    key(&mut state, ALT, true);
    for press in 1..=5 {
        assert!(state.running, "press {press}");
        tap(&mut state, DELETE);
    }
    assert!(!state.running);
    assert!(!state.exit_prompt_open());
    Ok(())
}

#[test]
fn the_buttons_cancel_and_exit() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _, _) = window_client(&mut display, &mut state, true)?;
    for (x, running) in [(200, true), (350, false)] {
        exit_shortcut(&mut state, DELETE);
        let rect = state.recovery_prompt.as_ref().expect("exit prompt").rect;
        state.pointer_location = (f64::from(rect.x() + x), f64::from(rect.y() + 120)).into();
        state.button(0x110, ButtonState::Pressed, 2);
        state.button(0x110, ButtonState::Released, 3);
        assert!(!state.exit_prompt_open());
        assert_eq!(state.running, running);
    }
    Ok(())
}
