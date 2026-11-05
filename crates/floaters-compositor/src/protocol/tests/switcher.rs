//! Real seat input keeps Alt+Tab modal, restores instantly and cancels on focus interruption.
use super::{resizing::window_client, *};
use smithay::backend::input::KeyState;

fn key(state: &mut State, code: u32, pressed: bool) {
    state.keyboard_input(
        (code + 8).into(),
        if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        },
        1,
    );
}

fn tab(state: &mut State) {
    key(state, 15, true);
    key(state, 15, false);
}

#[test]
fn switcher_cycles_without_focusing_and_accepts_on_alt_release() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, false)?;
    let (_c, _, third) = window_client(&mut display, &mut state, true)?;
    key(&mut state, 56, true);
    tab(&mut state);
    assert!(state.switcher.is_open());
    assert_eq!(state.policy.focused(), Some(third));
    assert!(state.seat.get_keyboard().unwrap().current_focus().is_none());
    tab(&mut state);
    assert_eq!(state.policy.focused(), Some(third));
    key(&mut state, 56, false);
    assert!(!state.switcher.is_open());
    assert_eq!(state.policy.focused(), Some(first));
    assert!(state.seat.get_keyboard().unwrap().current_focus().is_some());

    state.focus(third);
    key(&mut state, 56, true);
    key(&mut state, 42, true);
    tab(&mut state);
    key(&mut state, 42, false);
    key(&mut state, 56, false);
    assert_eq!(state.policy.focused(), Some(second));
    Ok(())
}

#[test]
fn switcher_includes_minimized_windows_and_restores_without_a_transition() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, true)?;
    state.policy.minimize(first)?;
    state.configure_windows();
    state.animations.finish();
    key(&mut state, 56, true);
    tab(&mut state);
    assert!(state.policy.window(first).unwrap().minimized());
    assert_eq!(state.policy.focused(), Some(second));
    key(&mut state, 56, false);
    assert_eq!(state.policy.focused(), Some(first));
    assert!(!state.policy.window(first).unwrap().minimized());
    let rect = state.policy.window(first).unwrap().geometry();
    assert_eq!(
        state.animations.rect(first, rect, Instant::now()),
        rect.into()
    );
    assert!(!state.animations.tick(Instant::now()));
    assert!(state.animation_timer.is_none());
    Ok(())
}

#[test]
fn switcher_escape_and_keyboard_focus_loss_cancel_selection() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, _) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, true)?;
    for interrupted in [false, true] {
        key(&mut state, 56, true);
        tab(&mut state);
        if interrupted {
            state.release_keyboard_input();
        } else {
            key(&mut state, 1, true);
            key(&mut state, 1, false);
            key(&mut state, 56, false);
        }
        assert!(!state.switcher.is_open());
        assert_eq!(state.policy.focused(), Some(second));
    }
    Ok(())
}
