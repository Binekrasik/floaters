//! The exit shortcut asks before it logs out, and logging out waits for apps to close.
use crate::overlays::prompt::PromptKind;
use crate::state::tests::*;
use smithay::backend::input::{KeyState, TouchSlot};

const CTRL: u32 = 29;
const ALT: u32 = 56;
const DELETE: u32 = 111;
const ESCAPE: u32 = 1;
const ENTER: u32 = 28;
const KEY_A: u32 = 30;
const TAB: u32 = 15;
/// The `xdg_toplevel` of a [`window_client`].
const TOPLEVEL: u32 = 10;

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

fn open_prompt(state: &State) -> Option<PromptKind> {
    state.recovery_prompt.as_ref().map(|prompt| prompt.kind)
}
/// Whether the client was asked to close its window since the last call.
fn asked_to_close(display: &mut Display<State>, wire: &mut UnixStream) -> anyhow::Result<bool> {
    display.flush_clients()?;
    Ok(events(&drain(wire)?)?
        .iter()
        .any(|(object, opcode, _)| (*object, *opcode) == (TOPLEVEL, 1)))
}

/// A compositor whose only client has one window.
struct Desktop {
    state: State,
    display: Display<State>,
    wire: UnixStream,
    _event_loop: EventLoop<'static, State>,
}

impl Desktop {
    fn new() -> anyhow::Result<Self> {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, _, _) = window_client(&mut display, &mut state, true)?;
        asked_to_close(&mut display, &mut wire)?;
        Ok(Self {
            state,
            display,
            wire,
            _event_loop: event_loop,
        })
    }

    /// A desktop that is logging out, with the client's window still open.
    fn logging_out() -> anyhow::Result<Self> {
        let mut desktop = Self::new()?;
        exit_shortcut(&mut desktop.state, DELETE);
        tap(&mut desktop.state, ENTER);
        assert_eq!(open_prompt(&desktop.state), Some(PromptKind::Logout));
        Ok(desktop)
    }

    fn asked_to_close(&mut self) -> anyhow::Result<bool> {
        asked_to_close(&mut self.display, &mut self.wire)
    }
}

#[test]
fn escape_stays_in_the_session_and_enter_logs_out() -> anyhow::Result<()> {
    let mut desktop = Desktop::new()?;
    let state = &mut desktop.state;
    assert!(keyboard_focused(state));
    for code in [DELETE, ESCAPE] {
        exit_shortcut(state, code);
        assert_eq!(open_prompt(state), Some(PromptKind::Exit));
        assert!(!keyboard_focused(state));
        tap(state, KEY_A);
        assert!(open_prompt(state).is_some(), "other keys don't answer");
        tap(state, ESCAPE);
        assert_eq!(open_prompt(state), None);
        assert!(keyboard_focused(state));
        assert!(state.running);
    }
    assert!(!desktop.asked_to_close()?);
    exit_shortcut(&mut desktop.state, DELETE);
    tap(&mut desktop.state, ENTER);
    assert_eq!(open_prompt(&desktop.state), Some(PromptKind::Logout));
    assert!(desktop.state.running, "the app is still open");
    assert!(desktop.asked_to_close()?);
    Ok(())
}

#[test]
fn the_fifth_quick_press_ends_the_session() -> anyhow::Result<()> {
    let mut desktop = Desktop::new()?;
    let state = &mut desktop.state;
    key(state, CTRL, true);
    key(state, ALT, true);
    for press in 1..=5 {
        assert!(state.running, "press {press}");
        tap(state, DELETE);
    }
    assert!(!state.running);
    assert_eq!(open_prompt(state), None);
    Ok(())
}

#[test]
fn the_buttons_cancel_and_log_out() -> anyhow::Result<()> {
    let mut desktop = Desktop::new()?;
    let state = &mut desktop.state;
    for (label, next) in [("Cancel", None), ("Log out", Some(PromptKind::Logout))] {
        exit_shortcut(state, DELETE);
        click_prompt(state, label);
        assert_eq!(open_prompt(state), next);
        assert!(state.running);
    }
    Ok(())
}

#[test]
fn tab_picks_the_button_that_enter_presses() -> anyhow::Result<()> {
    let mut desktop = Desktop::new()?;
    let state = &mut desktop.state;
    exit_shortcut(state, DELETE);
    tap(state, TAB);
    tap(state, ENTER);
    assert_eq!(open_prompt(state), None, "Cancel comes first");
    assert!(state.logout.is_none());
    Ok(())
}

#[test]
fn a_finger_presses_buttons() -> anyhow::Result<()> {
    let mut desktop = Desktop::new()?;
    let state = &mut desktop.state;
    // Fingers outside every output are ignored.
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    exit_shortcut(state, DELETE);
    let (finger, button) = (TouchSlot::from(Some(0)), prompt_button(state, "Cancel"));
    state.touch_down(finger, button, 1);
    assert_eq!(open_prompt(state), Some(PromptKind::Exit));
    state.touch_up(finger, 2);
    assert_eq!(open_prompt(state), None);
    Ok(())
}

#[test]
fn logging_out_without_apps_ends_the_session_at_once() -> anyhow::Result<()> {
    let mut desktop = Desktop::new()?;
    desktop.wire.write_all(&words(&[TOPLEVEL, 8 << 16]))?;
    desktop.display.dispatch_clients(&mut desktop.state)?;
    exit_shortcut(&mut desktop.state, DELETE);
    tap(&mut desktop.state, ENTER);
    assert!(!desktop.state.running);
    Ok(())
}

#[test]
fn the_session_ends_once_the_last_app_closed() -> anyhow::Result<()> {
    let mut desktop = Desktop::logging_out()?;
    let apps = |state: &State| state.logout.as_ref().map(|logout| logout.apps().len());
    assert_eq!(apps(&desktop.state), Some(1));
    desktop.state.check_responsiveness(Instant::now());
    assert!(desktop.state.running);
    desktop.wire.write_all(&words(&[TOPLEVEL, 8 << 16]))?;
    crate::runtime::dispatch_clients(&mut desktop.display, &mut desktop.state)?;
    assert!(!desktop.state.running);
    Ok(())
}

#[test]
fn cancelling_a_logout_keeps_what_is_still_open() -> anyhow::Result<()> {
    for by_key in [true, false] {
        let mut desktop = Desktop::logging_out()?;
        let state = &mut desktop.state;
        if by_key {
            tap(state, ESCAPE);
        } else {
            click_prompt(state, "Cancel");
        }
        assert_eq!(open_prompt(state), None);
        assert!(state.logout.is_none());
        assert!(state.running);
        assert_eq!(state.windows.len(), 1);
        assert!(keyboard_focused(state));
        // Logging out again asks again.
        assert!(desktop.asked_to_close()?);
        exit_shortcut(&mut desktop.state, DELETE);
        tap(&mut desktop.state, ENTER);
        assert!(desktop.asked_to_close()?);
    }
    Ok(())
}

#[test]
fn exit_anyway_disconnects_apps_and_ends_the_session() -> anyhow::Result<()> {
    let mut desktop = Desktop::logging_out()?;
    let state = &mut desktop.state;
    tap(state, ENTER);
    assert!(state.running, "a second Enter doesn't lose unsaved work");
    click_prompt(state, "Exit anyway");
    assert!(
        state.running,
        "neither does the second half of a double click"
    );
    state.logout.as_mut().expect("logging out").arm();
    click_prompt(state, "Exit anyway");
    assert!(!state.running);
    let surface = state
        .windows
        .values()
        .next()
        .map(|window| window.surface.wl_surface().clone());
    crate::runtime::dispatch_clients(&mut desktop.display, state)?;
    assert!(
        surface.is_some_and(|surface| !smithay::utils::IsAlive::alive(&surface)),
        "the app lost its connection"
    );
    Ok(())
}
