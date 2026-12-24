use super::*;
use smithay::reexports::{calloop::EventLoop, wayland_server::Display};
use std::os::unix::net::UnixStream;

#[test]
fn listener_does_not_keep_event_loop_alive() -> Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let weak = event_loop.handle().downgrade();
    let directory =
        std::env::temp_dir().join(format!("floaters-ipc-listener-{}", std::process::id()));
    std::fs::create_dir(&directory)?;
    let socket = listen_at(&event_loop.handle(), directory.join("ipc"))?;

    drop(event_loop);
    let released = weak.expired();
    drop(socket);
    std::fs::remove_dir(directory)?;
    assert!(
        released,
        "IPC listener must release seat and device sources"
    );
    Ok(())
}

#[test]
fn pending_connection_timeout_does_not_keep_event_loop_alive() -> Result<()> {
    let mut event_loop = EventLoop::<State>::try_new()?;
    let weak = event_loop.handle().downgrade();
    let display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let directory =
        std::env::temp_dir().join(format!("floaters-ipc-timeout-{}", std::process::id()));
    std::fs::create_dir(&directory)?;
    let socket = listen_at(&event_loop.handle(), directory.join("ipc"))?;
    let _client = UnixStream::connect(&socket.path)?;
    event_loop.dispatch(Some(Duration::ZERO), &mut state)?;
    assert_eq!(state.ipc_clients, 1);

    drop(event_loop);
    drop(state);
    let released = weak.expired();
    drop(socket);
    std::fs::remove_dir(directory)?;
    assert!(released, "IPC timeout must release seat and device sources");
    Ok(())
}
/// Dispatches `event_loop` until `client` yields a complete line or two seconds pass.
fn next_line(
    event_loop: &mut EventLoop<'_, State>,
    state: &mut State,
    mut client: &UnixStream,
    received: &mut Vec<u8>,
    wait: Duration,
) -> Result<Option<Snapshot>> {
    let started = Instant::now();
    loop {
        if let Some(end) = received.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = received.drain(..=end).collect();
            let response: Response = serde_json::from_slice(&line)?;
            assert_eq!(response.error, None);
            return Ok(response.snapshot);
        }
        if started.elapsed() >= wait {
            return Ok(None);
        }
        event_loop.dispatch(Some(Duration::from_millis(2)), state)?;
        let mut buffer = [0; 16_384];
        match client.read(&mut buffer) {
            Ok(0) => anyhow::bail!("watch closed"),
            Ok(count) => received.extend_from_slice(&buffer[..count]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
    }
}

#[test]
fn snapshot_watch_sends_the_current_snapshot_and_then_only_changes() -> Result<()> {
    let mut event_loop = EventLoop::<State>::try_new()?;
    let display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let directory = std::env::temp_dir().join(format!("floaters-ipc-watch-{}", std::process::id()));
    std::fs::create_dir(&directory)?;
    let socket = listen_at(&event_loop.handle(), directory.join("ipc"))?;
    let result = (|| -> Result<()> {
        let mut client = UnixStream::connect(&socket.path)?;
        client.write_all(b"{\"version\":1,\"command\":{\"type\":\"watch\"}}\n")?;
        client.set_nonblocking(true)?;
        let mut received = Vec::new();
        let wait = Duration::from_secs(2);
        let first = next_line(&mut event_loop, &mut state, &client, &mut received, wait)?
            .expect("initial snapshot");
        assert_eq!(first.workspace, 0);
        let quiet = Duration::from_millis(30);
        assert!(
            next_line(&mut event_loop, &mut state, &client, &mut received, quiet)?.is_none(),
            "an unchanged desktop sends nothing"
        );
        state.policy.switch_workspace(floaters_core::WorkspaceId(3));
        state.configure_windows();
        let changed = next_line(&mut event_loop, &mut state, &client, &mut received, wait)?
            .expect("changed snapshot");
        assert_eq!(changed.workspace, 3);
        assert!(next_line(&mut event_loop, &mut state, &client, &mut received, quiet)?.is_none());
        Ok(())
    })();
    drop(socket);
    std::fs::remove_dir(directory)?;
    result
}
