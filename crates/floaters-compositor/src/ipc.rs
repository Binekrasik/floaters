//! Nonblocking private IPC. Connections have bounded buffers, a two-second lifetime and one request.
use crate::{actions::Action, protocol::State};
use anyhow::{Context, Result};
use floaters_core::{Placement, Snap, WorkspaceId};
use floaters_ipc::{Command, Request, Response, Snapshot, TestInput, VERSION, WindowAction};
use smithay::{
    reexports::calloop::{
        Interest, LoopHandle, Mode, PostAction,
        generic::Generic,
        timer::{TimeoutAction, Timer},
    },
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};
use std::os::unix::fs::FileTypeExt;
use std::{
    cell::Cell,
    ffi::OsStr,
    io::{ErrorKind, Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

pub(crate) struct Socket {
    path: PathBuf,
}
impl Drop for Socket {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(?error, "remove IPC socket");
        }
    }
}
pub(crate) fn listen(handle: &LoopHandle<'static, State>, name: &OsStr) -> Result<Socket> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is required")?;
    let mut filename = name.to_os_string();
    filename.push(".floaters-ipc");
    let path = PathBuf::from(runtime).join(filename);
    listen_at(handle, path)
}
#[expect(
    clippy::too_many_lines,
    reason = "Connection sources, limits and timeout sources are installed with shared lifecycle ownership"
)]
fn listen_at(handle: &LoopHandle<'static, State>, path: PathBuf) -> Result<Socket> {
    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_socket())
        && std::os::unix::net::UnixStream::connect(&path)
            .is_err_and(|error| error.kind() == ErrorKind::ConnectionRefused)
    {
        std::fs::remove_file(&path).context("remove inactive IPC socket")?;
    }
    let listener = UnixListener::bind(&path).context("bind private compositor IPC socket")?;
    let socket = Socket { path };
    std::fs::set_permissions(&socket.path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    // Sources use the state's handle so they cannot keep their own event loop and seat alive.
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            move |_, listener, state| {
                for _ in 0..16 {
                    let (stream, _) = match listener.accept() {
                        Ok(client) => client,
                        Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                        Err(error) => {
                            tracing::warn!(?error, "accept IPC client");
                            break;
                        }
                    };
                    if state.ipc_clients >= 32 {
                        continue;
                    }
                    stream.set_nonblocking(true)?;
                    let mut received = Vec::new();
                    let mut outgoing = Vec::new();
                    let mut written = 0;
                    let done = Rc::new(Cell::new(false));
                    let connection_done = Rc::clone(&done);
                    let registration = state.handle.insert_source(
                        Generic::new(stream, Interest::BOTH, Mode::Edge),
                        move |ready, stream, state| {
                            let mut io = &**stream;
                            if outgoing.is_empty() && ready.readable {
                                let mut buffer = [0; floaters_ipc::MAX_REQUEST];
                                loop {
                                    match io.read(&mut buffer) {
                                        Ok(0) => {
                                            if !connection_done.replace(true) {
                                                state.ipc_clients =
                                                    state.ipc_clients.saturating_sub(1);
                                            }
                                            return Ok(PostAction::Remove);
                                        }
                                        Ok(count) => {
                                            received.extend_from_slice(&buffer[..count]);
                                            if received.len() > floaters_ipc::MAX_REQUEST {
                                                outgoing =
                                                    error_response("request exceeds maximum size");
                                                break;
                                            }
                                            if received.contains(&b'\n') {
                                                outgoing = process_request(state, &received);
                                                break;
                                            }
                                        }
                                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                                            break;
                                        }
                                        Err(error) => {
                                            tracing::debug!(?error, "read IPC client");
                                            connection_done.set(true);
                                            state.ipc_clients = state.ipc_clients.saturating_sub(1);
                                            return Ok(PostAction::Remove);
                                        }
                                    }
                                }
                            }
                            while written < outgoing.len() {
                                match io.write(&outgoing[written..]) {
                                    Ok(0) => break,
                                    Ok(count) => written += count,
                                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                                        return Ok(PostAction::Continue);
                                    }
                                    Err(error) => {
                                        tracing::debug!(?error, "write IPC client");
                                        break;
                                    }
                                }
                            }
                            if outgoing.is_empty() {
                                Ok(PostAction::Continue)
                            } else {
                                connection_done.set(true);
                                state.ipc_clients = state.ipc_clients.saturating_sub(1);
                                Ok(PostAction::Remove)
                            }
                        },
                    );
                    let token = match registration {
                        Ok(token) => token,
                        Err(error) => {
                            tracing::warn!(?error, "register IPC client");
                            continue;
                        }
                    };
                    state.ipc_clients += 1;
                    if let Err(error) = state.handle.insert_source(
                        Timer::from_duration(Duration::from_secs(2)),
                        move |_, (), state| {
                            if !done.replace(true) {
                                state.handle.remove(token);
                                state.ipc_clients = state.ipc_clients.saturating_sub(1);
                            }
                            TimeoutAction::Drop
                        },
                    ) {
                        state.handle.remove(token);
                        state.ipc_clients = state.ipc_clients.saturating_sub(1);
                        tracing::warn!(?error, "register IPC timeout");
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| error.error)
        .context("register IPC listener")?;
    tracing::info!(path = %socket.path.display(), "private compositor IPC listening");
    Ok(socket)
}
fn error_response(error: &str) -> Vec<u8> {
    serde_json::to_vec(&Response {
        version: VERSION,
        error: Some(error.into()),
        snapshot: None,
    })
    .expect("fixed-size response serializes")
}
fn process_request(state: &mut State, bytes: &[u8]) -> Vec<u8> {
    let request: Request = match serde_json::from_slice(bytes) {
        Ok(request) => request,
        Err(_) => return error_response("invalid request JSON"),
    };
    if request.version != VERSION {
        return error_response("unsupported IPC version");
    }
    let mut response = Response {
        version: VERSION,
        error: None,
        snapshot: None,
    };
    match request.command {
        Command::Snapshot => response.snapshot = Some(snapshot(state)),
        Command::Exit => state.running = false,
        Command::Workspace { index } => {
            state.policy.switch_workspace(WorkspaceId(index));
            state.configure_windows();
        }
        Command::Action { action, window } => {
            let target = window.and_then(|id| {
                state
                    .windows
                    .values()
                    .find(|window| window.external_id == id)
                    .map(|window| window.id)
            });
            if window.is_some() && target.is_none() {
                return error_response("unknown window ID");
            }
            let action = match action {
                WindowAction::Activate => {
                    if let Some(id) = target.or(state.policy.focused()) {
                        state.focus(id);
                    }
                    return serde_json::to_vec(&response).expect("fixed-size response serializes");
                }
                WindowAction::Close => Action::Close,
                WindowAction::Minimize => Action::Minimize,
                WindowAction::Maximize => Action::Maximize,
                WindowAction::Restore => {
                    if let Some(id) = target.or(state.policy.focused()) {
                        if let Err(error) = state.policy.restore(id) {
                            return error_response(&error.to_string());
                        }
                        state.configure_windows();
                    }
                    return serde_json::to_vec(&response).expect("fixed-size response serializes");
                }
                WindowAction::Fullscreen => Action::Fullscreen,
                WindowAction::SnapLeft => Action::Snap(Snap::Left),
                WindowAction::SnapRight => Action::Snap(Snap::Right),
                WindowAction::ShowDesktop => Action::ShowDesktop,
                WindowAction::Cycle => Action::Cycle(false),
            };
            state.apply_action(action, target);
        }
        Command::TestInput { event } => {
            if !state.test_input || state.nested.is_none() {
                return error_response("test input requires nested --test-input mode");
            }
            let time = state.clock.now().as_millis();
            match event {
                TestInput::Motion { x, y } => state.motion((x, y).into(), time),
                TestInput::Button { code, pressed } if (0x110..=0x117).contains(&code) => state
                    .button(
                        code,
                        if pressed {
                            smithay::backend::input::ButtonState::Pressed
                        } else {
                            smithay::backend::input::ButtonState::Released
                        },
                        time,
                    ),
                TestInput::Key { code, pressed } if code <= 767 => state.keyboard_input(
                    (code + 8).into(),
                    if pressed {
                        smithay::backend::input::KeyState::Pressed
                    } else {
                        smithay::backend::input::KeyState::Released
                    },
                    time,
                ),
                _ => return error_response("invalid test input code"),
            }
        }
    }
    match serde_json::to_vec(&response) {
        Ok(bytes) if bytes.len() <= floaters_ipc::MAX_RESPONSE => bytes,
        _ => error_response("snapshot exceeds maximum size"),
    }
}
fn snapshot(state: &State) -> Snapshot {
    let focused = state
        .policy
        .focused()
        .and_then(|id| state.windows.get(&id))
        .map(|window| window.external_id);
    let windows = state
        .policy
        .windows()
        .filter_map(|window| {
            let managed = state.windows.get(&window.id())?;
            let (title, app_id) = with_states(managed.surface.wl_surface(), |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .and_then(|data| data.lock().ok())
                    .map(|data| {
                        (
                            data.title
                                .as_deref()
                                .unwrap_or("")
                                .chars()
                                .take(128)
                                .collect(),
                            data.app_id
                                .as_deref()
                                .unwrap_or("")
                                .chars()
                                .take(128)
                                .collect(),
                        )
                    })
                    .unwrap_or_default()
            });
            let rect = window.geometry();
            Some(floaters_ipc::Window {
                id: managed.external_id,
                title,
                app_id,
                workspace: window.workspace().0,
                output: window.output().0,
                geometry: [
                    i64::from(rect.x()),
                    i64::from(rect.y()),
                    i64::from(rect.width()),
                    i64::from(rect.height()),
                ],
                minimized: window.minimized(),
                placement: match window.placement() {
                    Placement::Floating => "floating",
                    Placement::Maximized => "maximized",
                    Placement::Fullscreen => "fullscreen",
                    Placement::Snapped(_) => "snapped",
                }
                .into(),
            })
        })
        .collect();
    let outputs = state
        .output_areas()
        .into_iter()
        .map(|(id, rect)| floaters_ipc::Output {
            id: id.0,
            geometry: [
                i64::from(rect.x()),
                i64::from(rect.y()),
                i64::from(rect.width()),
                i64::from(rect.height()),
            ],
            work_area: {
                let area = state.policy.work_area(id).unwrap_or(rect);
                [
                    i64::from(area.x()),
                    i64::from(area.y()),
                    i64::from(area.width()),
                    i64::from(area.height()),
                ]
            },
        })
        .collect();
    Snapshot {
        workspace: state.policy.workspace().0,
        focused,
        windows,
        outputs,
        layers: layer_snapshot(state),
    }
}

fn layer_snapshot(state: &State) -> Vec<floaters_ipc::Layer> {
    state
        .layers
        .iter()
        .filter(|entry| entry.mapped && crate::layers::layer_visible(entry, &state.policy))
        .map(|entry| {
            let size = entry.surface.bbox().size;
            floaters_ipc::Layer {
                namespace: entry.surface.namespace().into(),
                output: entry.output.0,
                geometry: [
                    i64::from(entry.location.x),
                    i64::from(entry.location.y),
                    i64::from(size.w),
                    i64::from(size.h),
                ],
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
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
}
