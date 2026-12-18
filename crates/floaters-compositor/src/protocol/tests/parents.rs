//! Dialogs stay above the window their client says they belong to.
use super::{resizing::window_client, *};

#[test]
fn a_dialog_stacks_above_the_window_its_client_parents_it_to() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, main) = window_client(&mut display, &mut state, false)?;
    // create_surface(14), get_xdg_surface(15, 14), get_toplevel(16), set_parent(toplevel 10)
    wire.write_all(&words(&[3, 12 << 16, 14]))?;
    wire.write_all(&words(&[8, (16 << 16) | 2, 15, 14]))?;
    wire.write_all(&words(&[15, (12 << 16) | 1, 16]))?;
    wire.write_all(&words(&[16, (12 << 16) | 1, 10]))?;
    wire.write_all(&words(&[14, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    let toplevel = state.pending_windows.last().expect("test dialog").clone();
    let serial = toplevel.send_configure();
    // ack_configure, attach(buffer 13), commit
    wire.write_all(&words(&[15, (12 << 16) | 4, serial.into()]))?;
    wire.write_all(&words(&[14, (20 << 16) | 1, 13, 0, 0]))?;
    wire.write_all(&words(&[14, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    let dialog = state.window_id(toplevel.wl_surface()).expect("mapped");
    let stack = |state: &State| -> Vec<_> {
        state
            .policy
            .windows()
            .map(floaters_core::Window::id)
            .collect()
    };
    assert_eq!(state.policy.focused(), Some(dialog));
    state.focus(main);
    assert_eq!(stack(&state), [main, dialog]);
    // set_parent(null)
    wire.write_all(&words(&[16, (12 << 16) | 1, 0]))?;
    display.dispatch_clients(&mut state)?;
    state.focus(main);
    assert_eq!(stack(&state), [dialog, main]);
    wire.write_all(&words(&[16, (12 << 16) | 1, 10]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(stack(&state), [main, dialog]);
    Ok(())
}
