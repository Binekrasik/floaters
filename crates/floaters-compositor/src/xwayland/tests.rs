//! Real Xwayland startup checks event-loop ownership without acquiring a native seat or GPU.
use super::*;
use smithay::reexports::{calloop::EventLoop, wayland_server::Display};
use std::{
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

fn check_shutdown(pending_clipboard: bool) -> Result<()> {
    let mut event_loop = EventLoop::<State>::try_new()?;
    let weak = event_loop.handle().downgrade();
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    state
        .start_xwayland(true)?
        .context("Xwayland must be installed")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.xwayland.wm.is_none() {
        anyhow::ensure!(Instant::now() < deadline, "Xwayland startup timed out");
        event_loop.dispatch(Some(Duration::from_millis(5)), &mut state)?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
    }
    let (_reader, writer) = UnixStream::pair()?;
    if pending_clipboard {
        state
            .xwayland
            .wm
            .as_mut()
            .expect("XWM ready")
            .send_selection(
                smithay::wayland::selection::SelectionTarget::Clipboard,
                "text/plain;charset=utf-8".into(),
                writer.into(),
                event_loop.handle(),
            )?;
    }
    drop(state);
    drop(display);
    drop(event_loop);
    anyhow::ensure!(
        weak.expired(),
        "XWM sources must release the event loop and its seat on shutdown"
    );
    Ok(())
}

#[test]
#[ignore = "requires the Xwayland executable and local Unix sockets"]
fn xwm_shutdown_releases_event_loop() -> Result<()> {
    check_shutdown(false)
}

#[test]
#[ignore = "requires the Xwayland executable and local Unix sockets"]
fn xwm_shutdown_with_pending_clipboard_releases_event_loop() -> Result<()> {
    check_shutdown(true)
}
