//! Show desktop forgets the windows it minimized once the user restores one.
use super::{resizing::window_client, *};
use crate::actions::Action;

#[test]
fn restoring_a_window_resets_show_desktop() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _surface, id) = window_client(&mut display, &mut state, false)?;
    let minimized = |state: &State| state.policy.window(id).expect("test window").minimized();
    state.apply_action(Action::ShowDesktop, None);
    assert!(minimized(&state));
    state.apply_action(Action::ShowDesktop, None);
    assert!(!minimized(&state));
    state.apply_action(Action::ShowDesktop, None);
    state.focus(id);
    state.apply_action(Action::Minimize, Some(id));
    state.apply_action(Action::ShowDesktop, None);
    assert!(minimized(&state));
    Ok(())
}
