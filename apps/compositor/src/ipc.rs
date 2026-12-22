//! Nonblocking private IPC. Connections have bounded buffers, a two-second lifetime and one request.
//! Configuration subscriptions and snapshot watches stay open; a watch receives a snapshot line
//! whenever the desktop snapshot differs from the last one it was sent.
use crate::{input::actions::Action, state::State};
use anyhow::{Context, Result};
use floaters_core::{Placement, Snap, WorkspaceId};
use floaters_ipc::{Command, Request, Response, Snapshot, TestInput, VERSION, WindowAction};
use smithay::reexports::calloop::{
    Interest, LoopHandle, Mode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use std::{
    collections::HashMap,
    ffi::OsStr,
    io::{ErrorKind, Read, Write},
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::UnixListener,
    },
    path::PathBuf,
    time::{Duration, Instant},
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
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, state| {
                for _ in 0..16 {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                        Err(error) => {
                            tracing::warn!(?error, "accept IPC client");
                            break;
                        }
                    };
                    if state.ipc_clients >= 32 {
                        continue;
                    }
                    if !rustix::net::sockopt::socket_peercred(&stream)
                        .is_ok_and(|credentials| credentials.uid == rustix::process::getuid())
                    {
                        continue;
                    }
                    stream.set_nonblocking(true)?;
                    let Ok(watch_fd) = stream.try_clone() else {
                        continue;
                    };
                    let id = state.ipc_connections.next_id;
                    state.ipc_connections.next_id = state.ipc_connections.next_id.wrapping_add(1);
                    let token = match state.handle.insert_source(
                        Generic::new(watch_fd, Interest::READ, Mode::Level),
                        move |_, _, state| {
                            state.non_drag_event = true;
                            Ok(pump_ready_connection(state, id))
                        },
                    ) {
                        Ok(token) => token,
                        Err(error) => {
                            tracing::warn!(error = ?error.error, "register IPC client");
                            continue;
                        }
                    };
                    state.ipc_connections.entries.insert(
                        id,
                        Connection {
                            stream,
                            token: Some(token),
                            received: Vec::new(),
                            outgoing: Vec::new(),
                            written: 0,
                            owner: None,
                            watch: None,
                            event_sequence: 0,
                            expires: Instant::now() + Duration::from_secs(2),
                            responded: false,
                        },
                    );
                    state.ipc_clients += 1;
                    arm_expiry_timer(state);
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| error.error)
        .context("register IPC listener")?;
    tracing::info!(path = %socket.path.display(), "private compositor IPC listening");
    Ok(socket)
}

#[derive(Default)]
pub(crate) struct Connections {
    entries: HashMap<u64, Connection>,
    next_id: u64,
    flush_armed: bool,
    write_armed: bool,
    expiry_armed: bool,
}
impl Connections {
    fn has_subscribers(&self) -> bool {
        self.entries
            .values()
            .any(|connection| connection.watch.is_some() || connection.owner.is_some())
    }
    fn has_pending_writes(&self) -> bool {
        self.entries
            .values()
            .any(|connection| connection.written < connection.outgoing.len())
    }
    fn next_expiry(&self) -> Option<Instant> {
        self.entries
            .values()
            .filter(|connection| connection.watch.is_none())
            .map(|connection| connection.expires)
            .min()
    }
}
struct Connection {
    stream: std::os::unix::net::UnixStream,
    token: Option<RegistrationToken>,
    received: Vec<u8>,
    outgoing: Vec<u8>,
    written: usize,
    owner: Option<String>,
    /// The last snapshot sent to a snapshot watch.
    watch: Option<Snapshot>,
    event_sequence: u64,
    expires: Instant,
    responded: bool,
}
/// Snapshot watches accepted at once; each costs one snapshot comparison per IPC flush.
const MAX_WATCHES: usize = 8;

/// Schedules a coalesced 4 ms flush to open snapshot watches and config subscriptions.
/// Does nothing when no subscriber is connected or a flush is already pending.
pub(crate) fn mark_dirty(state: &mut State) {
    if state.ipc_connections.flush_armed || !state.ipc_connections.has_subscribers() {
        return;
    }
    if state
        .handle
        .insert_source(
            Timer::from_duration(Duration::from_millis(4)),
            |_, (), state| {
                state.ipc_connections.flush_armed = false;
                flush_subscribers(state);
                TimeoutAction::Drop
            },
        )
        .is_ok()
    {
        state.ipc_connections.flush_armed = true;
    }
}

fn arm_write_timer(state: &mut State) {
    if state.ipc_connections.write_armed || !state.ipc_connections.has_pending_writes() {
        return;
    }
    if state
        .handle
        .insert_source(
            Timer::from_duration(Duration::from_millis(4)),
            |_, (), state| {
                drain_pending_writes(state);
                if state.ipc_connections.has_pending_writes() {
                    TimeoutAction::ToDuration(Duration::from_millis(4))
                } else {
                    state.ipc_connections.write_armed = false;
                    TimeoutAction::Drop
                }
            },
        )
        .is_ok()
    {
        state.ipc_connections.write_armed = true;
    }
}

fn arm_expiry_timer(state: &mut State) {
    if state.ipc_connections.expiry_armed {
        return;
    }
    let Some(next) = state.ipc_connections.next_expiry() else {
        return;
    };
    if state
        .handle
        .insert_source(Timer::from_deadline(next), |_, (), state| {
            expire_connections(state);
            if let Some(next) = state.ipc_connections.next_expiry() {
                TimeoutAction::ToInstant(next)
            } else {
                state.ipc_connections.expiry_armed = false;
                TimeoutAction::Drop
            }
        })
        .is_ok()
    {
        state.ipc_connections.expiry_armed = true;
    }
}

fn drop_connection(state: &mut State, mut connection: Connection, remove_source: bool) {
    if remove_source && let Some(token) = connection.token.take() {
        state.handle.remove(token);
    }
    if let (Some(owner), Some(config)) = (&connection.owner, &mut state.config) {
        config.disconnected(owner, Instant::now());
        state.config_poll_due = true;
    }
    state.ipc_clients = state.ipc_clients.saturating_sub(1);
}

fn pump_ready_connection(state: &mut State, id: u64) -> PostAction {
    let Some(mut connection) = state.ipc_connections.entries.remove(&id) else {
        return PostAction::Remove;
    };
    let watches = state
        .ipc_connections
        .entries
        .values()
        .filter(|entry| entry.watch.is_some())
        .count();
    let mut current = None;
    let alive = connection.pump(state, &mut current, watches, true);
    if alive {
        let needs_write = connection.written < connection.outgoing.len();
        state.ipc_connections.entries.insert(id, connection);
        if needs_write {
            arm_write_timer(state);
        }
        PostAction::Continue
    } else {
        drop_connection(state, connection, false);
        PostAction::Remove
    }
}

fn flush_subscribers(state: &mut State) {
    let ids: Vec<u64> = state
        .ipc_connections
        .entries
        .iter()
        .filter(|(_, connection)| connection.watch.is_some() || connection.owner.is_some())
        .map(|(&id, _)| id)
        .collect();
    let mut current = None;
    let mut any_pending_write = false;
    for id in ids {
        let Some(mut connection) = state.ipc_connections.entries.remove(&id) else {
            continue;
        };
        let watches = state
            .ipc_connections
            .entries
            .values()
            .filter(|entry| entry.watch.is_some())
            .count();
        if connection.pump(state, &mut current, watches, false) {
            any_pending_write |= connection.written < connection.outgoing.len();
            state.ipc_connections.entries.insert(id, connection);
        } else {
            drop_connection(state, connection, true);
        }
    }
    if any_pending_write {
        arm_write_timer(state);
    }
}

fn drain_pending_writes(state: &mut State) {
    let ids: Vec<u64> = state
        .ipc_connections
        .entries
        .iter()
        .filter(|(_, connection)| connection.written < connection.outgoing.len())
        .map(|(&id, _)| id)
        .collect();
    for id in ids {
        let Some(mut connection) = state.ipc_connections.entries.remove(&id) else {
            continue;
        };
        if connection.flush_outgoing() {
            state.ipc_connections.entries.insert(id, connection);
        } else {
            drop_connection(state, connection, true);
        }
    }
}

fn expire_connections(state: &mut State) {
    let now = Instant::now();
    let expired: Vec<u64> = state
        .ipc_connections
        .entries
        .iter()
        .filter(|(_, connection)| connection.watch.is_none() && now >= connection.expires)
        .map(|(&id, _)| id)
        .collect();
    for id in expired {
        if let Some(connection) = state.ipc_connections.entries.remove(&id) {
            drop_connection(state, connection, true);
        }
    }
}

impl Connection {
    /// `current` caches this turn's snapshot for watches; `watches` counts the other open ones.
    fn pump(
        &mut self,
        state: &mut State,
        current: &mut Option<Snapshot>,
        watches: usize,
        read_socket: bool,
    ) -> bool {
        if Instant::now() >= self.expires {
            return false;
        }
        if read_socket && (!self.responded || self.owner.is_some() || self.watch.is_some()) {
            let mut buffer = [0u8; 4096];
            for _ in 0..17 {
                match self.stream.read(&mut buffer) {
                    Ok(0) => return false,
                    Ok(count) => {
                        if self.responded {
                            return false;
                        }
                        self.received.extend_from_slice(&buffer[..count]);
                        if self.received.len() > floaters_ipc::MAX_REQUEST {
                            self.outgoing = error_response("request exceeds maximum size");
                            self.responded = true;
                            break;
                        }
                        if self.received.contains(&b'\n') {
                            self.outgoing = self.execute(state, watches);
                            self.responded = true;
                            break;
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => {
                        tracing::debug!(?error, "read IPC client");
                        return false;
                    }
                }
            }
        }
        if let (Some(_), Some(config)) = (&self.owner, &state.config)
            && self.event_sequence != config.event_sequence()
        {
            let event = config.response(Ok(
                serde_json::json!({"event":"state_changed","snapshot":config.subscription_snapshot()}),
            ));
            let Ok(mut bytes) = serde_json::to_vec(&event) else {
                return false;
            };
            bytes.push(b'\n');
            if self.outgoing.len().saturating_sub(self.written) + bytes.len() > 65_536 {
                return false;
            }
            if self.written > 0 {
                self.outgoing.drain(..self.written);
                self.written = 0;
            }
            self.outgoing.extend(bytes);
            self.event_sequence = config.event_sequence();
        }
        if let Some(sent) = &self.watch {
            let snapshot = current.get_or_insert_with(|| snapshot(state));
            if sent != snapshot {
                let mut bytes = snapshot_line(snapshot.clone());
                if self.outgoing.len().saturating_sub(self.written) + bytes.len()
                    > floaters_ipc::MAX_RESPONSE
                {
                    return false;
                }
                if self.written > 0 {
                    self.outgoing.drain(..self.written);
                    self.written = 0;
                }
                self.outgoing.append(&mut bytes);
                self.watch = Some(snapshot.clone());
            }
        }
        self.flush_outgoing()
    }
    fn flush_outgoing(&mut self) -> bool {
        if Instant::now() >= self.expires {
            return false;
        }
        let limit = self.written.saturating_add(65_536).min(self.outgoing.len());
        while self.written < limit {
            match self.stream.write(&self.outgoing[self.written..limit]) {
                Ok(0) => return false,
                Ok(count) => self.written += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return true,
                Err(error) => {
                    tracing::debug!(?error, "write IPC client");
                    return false;
                }
            }
        }
        if self.written == self.outgoing.len() && self.responded {
            if self.owner.is_none() && self.watch.is_none() {
                return false;
            }
            self.outgoing.clear();
            self.written = 0;
        }
        true
    }
    fn execute(&mut self, state: &mut State, watches: usize) -> Vec<u8> {
        let configuration = serde_json::from_slice::<serde_json::Value>(&self.received)
            .is_ok_and(|value| value.get("version").and_then(serde_json::Value::as_u64) == Some(2));
        if !configuration {
            let watch = serde_json::from_slice::<Request>(&self.received).is_ok_and(|request| {
                request.version == VERSION && matches!(request.command, Command::Watch)
            });
            if !watch {
                return process_request(state, &self.received);
            }
            if watches >= MAX_WATCHES {
                return error_response("too many snapshot watches");
            }
            let snapshot = snapshot(state);
            self.watch = Some(snapshot.clone());
            // Watches end when either side closes the connection.
            let now = Instant::now();
            self.expires = now
                .checked_add(Duration::from_hours(10 * 365 * 24))
                .unwrap_or(self.expires);
            return snapshot_line(snapshot);
        }
        if state.config.is_none() {
            return error_response("configuration is unavailable");
        }
        // Ensure topology and color profiles are fresh before answering a v2 config query.
        state.config_topology_dirty = true;
        state.poll_configuration();
        let Some(config) = &mut state.config else {
            return error_response("configuration is unavailable");
        };
        let result = match serde_json::from_slice::<floaters_ipc::config::Request>(&self.received) {
            Ok(request) if request.version == floaters_ipc::config::VERSION => {
                if matches!(request.command, floaters_ipc::config::Command::Subscribe) {
                    match config.subscribe(Instant::now()) {
                        Ok((owner, result)) => {
                            self.owner = Some(owner);
                            self.expires = Instant::now() + Duration::from_secs(600);
                            self.event_sequence = config.event_sequence();
                            Ok(result)
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    config.request(&request.command, Instant::now())
                }
            }
            Ok(_) => Err(crate::config::schema::error(
                "unsupported_version",
                "",
                "Unsupported configuration version",
            )),
            Err(error) => Err(crate::config::schema::error(
                "invalid_request",
                "",
                error.to_string(),
            )),
        };
        let mut bytes = serde_json::to_vec(&config.response(result))
            .expect("bounded configuration response serializes");
        state.config_poll_due = true;
        let limit = if self.owner.is_some() {
            65_536
        } else {
            floaters_ipc::MAX_RESPONSE
        };
        if bytes.len() > limit {
            if let Some(owner) = self.owner.take() {
                config.disconnected(&owner, Instant::now());
            }
            bytes = serde_json::to_vec(&config.response(Err(crate::config::schema::error(
                "resync_required",
                "",
                "Response exceeds connection budget",
            ))))
            .expect("fixed response serializes");
        }
        bytes.push(b'\n');
        state.mark_ipc_dirty();
        bytes
    }
}
/// One newline-terminated snapshot response, the unit a snapshot watch receives.
fn snapshot_line(snapshot: Snapshot) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&Response {
        version: VERSION,
        error: None,
        snapshot: Some(snapshot),
    })
    .expect("bounded snapshot serializes");
    bytes.push(b'\n');
    bytes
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
    if state.is_locked()
        && matches!(
            request.command,
            Command::Exit | Command::Action { .. } | Command::Workspace { .. }
        )
    {
        return error_response("the session is locked");
    }
    match request.command {
        Command::Snapshot => response.snapshot = Some(snapshot(state)),
        Command::Watch => return error_response("snapshot watches need their own connection"),
        Command::Exit => state.running = false,
        Command::Workspace { index } => {
            state.policy.switch_workspace(WorkspaceId(index));
            state.configure_windows();
        }
        Command::Taskbar { output, layout } => {
            if let Err(error) = state.set_taskbar_layout(floaters_core::OutputId(output), layout) {
                return error_response(error);
            }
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
                WindowAction::AlwaysOnTop => Action::AlwaysOnTop,
            };
            state.apply_action(action, target);
        }
        Command::TestInput { event } => {
            if let Err(error) = inject_test_input(state, &event) {
                return error_response(error);
            }
        }
        Command::Capture { output, path } => {
            let Some(headless) = state.headless.as_mut().filter(|_| state.test_input) else {
                return error_response("capture requires headless --test-input mode");
            };
            if output.len() > 128 || path.len() > 4096 {
                return error_response("capture names are too long");
            }
            if let Err(error) = headless.capture(&output, std::path::Path::new(&path)) {
                return error_response(&format!("{error:#}"));
            }
        }
    }
    match serde_json::to_vec(&response) {
        Ok(bytes) if bytes.len() <= floaters_ipc::MAX_RESPONSE => bytes,
        _ => error_response("snapshot exceeds maximum size"),
    }
}
fn inject_test_input(state: &mut State, event: &TestInput) -> Result<(), &'static str> {
    if !state.test_input || (state.nested.is_none() && state.headless.is_none()) {
        return Err("test input requires nested or headless --test-input mode");
    }
    let time = state.clock.now().as_millis();
    if matches!(
        event,
        TestInput::Motion { .. }
            | TestInput::RelativeMotion { .. }
            | TestInput::Button { .. }
            | TestInput::Wheel { .. }
    ) {
        state.reveal_pointer();
    }
    match *event {
        TestInput::Motion { x, y } => state.motion((x, y).into(), time),
        TestInput::RelativeMotion {
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
        } if [dx, dy, dx_unaccel, dy_unaccel]
            .into_iter()
            .all(f64::is_finite) =>
        {
            let delta = (dx, dy).into();
            state.relative_motion(&smithay::input::pointer::RelativeMotionEvent {
                delta,
                delta_unaccel: (dx_unaccel, dy_unaccel).into(),
                utime: state.clock.now().as_micros(),
            });
            state.motion(state.pointer_location + delta, time);
        }
        TestInput::Button { code, pressed } if (0x110..=0x117).contains(&code) => state.button(
            code,
            if pressed {
                smithay::backend::input::ButtonState::Pressed
            } else {
                smithay::backend::input::ButtonState::Released
            },
            time,
        ),
        TestInput::Wheel { v120 } => {
            use smithay::backend::input::{Axis, AxisSource};
            let pointer = state.seat.get_pointer().ok_or("no pointer")?;
            // A notch is 15 logical pixels, as libinput reports it.
            let frame = smithay::input::pointer::AxisFrame::new(time)
                .source(AxisSource::Wheel)
                .value(Axis::Vertical, f64::from(v120) / 8.0)
                .v120(Axis::Vertical, v120);
            pointer.axis(state, frame);
            pointer.frame(state);
        }
        TestInput::Key { code, pressed } if code <= 767 => state.keyboard_input(
            (code + 8).into(),
            if pressed {
                smithay::backend::input::KeyState::Pressed
            } else {
                smithay::backend::input::KeyState::Released
            },
            time,
        ),
        TestInput::TouchDown { slot, x, y } if slot <= 64 && x.is_finite() && y.is_finite() => {
            state.touch_down(
                smithay::backend::input::TouchSlot::from(Some(slot)),
                (x, y).into(),
                time,
            );
        }
        TestInput::TouchMotion { slot, x, y } if slot <= 64 && x.is_finite() && y.is_finite() => {
            state.touch_motion(
                smithay::backend::input::TouchSlot::from(Some(slot)),
                (x, y).into(),
                time,
            );
        }
        TestInput::TouchUp { slot } if slot <= 64 => {
            state.touch_up(smithay::backend::input::TouchSlot::from(Some(slot)), time);
        }
        TestInput::TouchFrame => state.touch_frame(),
        TestInput::TouchCancel => state.touch_cancel(),
        TestInput::StylusProximity { .. }
        | TestInput::StylusMotion { .. }
        | TestInput::StylusTip { .. }
        | TestInput::StylusButton { .. } => inject_stylus_test_input(state, event, time)?,
        _ => return Err("invalid test input code"),
    }
    let _ = state.display.flush_clients();
    Ok(())
}

fn inject_stylus_test_input(
    state: &mut State,
    event: &TestInput,
    time: u32,
) -> Result<(), &'static str> {
    match *event {
        TestInput::StylusProximity { x, y, in_proximity } if x.is_finite() && y.is_finite() => {
            state.stylus_proximity(
                crate::input::stylus::synthetic_tablet(),
                crate::input::stylus::synthetic_tool(),
                (x, y).into(),
                in_proximity,
                crate::input::stylus::StylusAxes::default(),
                time,
            );
        }
        TestInput::StylusMotion {
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
            distance,
        } if x.is_finite()
            && y.is_finite()
            && pressure.is_none_or(f64::is_finite)
            && tilt_x.is_none_or(f64::is_finite)
            && tilt_y.is_none_or(f64::is_finite)
            && distance.is_none_or(f64::is_finite) =>
        {
            let tilt = match (tilt_x, tilt_y) {
                (Some(tx), Some(ty)) => Some((tx, ty)),
                (Some(tx), None) => Some((tx, 0.0)),
                (None, Some(ty)) => Some((0.0, ty)),
                (None, None) => None,
            };
            state.stylus_motion(
                crate::input::stylus::synthetic_tablet(),
                crate::input::stylus::synthetic_tool(),
                (x, y).into(),
                crate::input::stylus::StylusAxes {
                    pressure,
                    distance,
                    tilt,
                    ..crate::input::stylus::StylusAxes::default()
                },
                time,
            );
        }
        TestInput::StylusTip {
            x,
            y,
            down,
            pressure,
        } if x.is_finite() && y.is_finite() && pressure.is_none_or(f64::is_finite) => {
            state.stylus_tip(
                crate::input::stylus::synthetic_tablet(),
                crate::input::stylus::synthetic_tool(),
                (x, y).into(),
                down,
                crate::input::stylus::StylusAxes {
                    pressure,
                    ..crate::input::stylus::StylusAxes::default()
                },
                time,
            );
        }
        TestInput::StylusButton { code, pressed }
            if (0x140..=0x14f).contains(&code) || (0x110..=0x117).contains(&code) =>
        {
            state.stylus_button(
                crate::input::stylus::synthetic_tablet(),
                crate::input::stylus::synthetic_tool(),
                code,
                if pressed {
                    smithay::backend::input::ButtonState::Pressed
                } else {
                    smithay::backend::input::ButtonState::Released
                },
                time,
            );
        }
        _ => return Err("invalid test input code"),
    }
    Ok(())
}

pub(crate) fn snapshot(state: &State) -> Snapshot {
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
            let (title, app_id) = managed.surface.metadata();
            let icon = crate::protocols::toplevel_icon::window_icon(managed.surface.wl_surface());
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
                always_on_top: window.always_on_top(),
                icon_name: icon.name,
                icon_path: icon.path,
            })
        })
        .collect();
    let output_details = output_details(state);
    let outputs = state
        .output_areas()
        .into_iter()
        .map(|(id, rect)| {
            let name = output_details
                .iter()
                .find(|(output, _)| *output == id)
                .map_or_else(String::new, |(_, name)| name.clone());
            floaters_ipc::Output {
                name,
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
            }
        })
        .collect();
    let switcher_output = state.shortcut_output();
    Snapshot {
        workspace: state.policy.workspace().0,
        animating: state.animation_timer.is_some(),
        focused,
        windows,
        outputs,
        layers: layer_snapshot(state),
        switcher: state.switcher.snapshot(&state.policy, &state.windows),
        next_switcher: state.switcher.upcoming(
            &state.policy,
            &state.windows,
            state.animation_timer.is_some(),
            switcher_output,
        ),
        next_switcher_reverse: state.switcher.upcoming_reverse(
            &state.policy,
            &state.windows,
            state.animation_timer.is_some(),
            switcher_output,
        ),
        shell: shell_integration(state),
        keyboard: state.keyboard_layouts_snapshot(),
    }
}

/// The active layer blur, ignoring per-output suspension.
fn active_layer_blur(state: &State) -> &crate::config::schema::LayerBlur {
    state
        .config
        .as_ref()
        .map_or(&*crate::config::schema::DEFAULT_LAYER_BLUR, |config| {
            &config.active().layer_blur
        })
}

fn shell_integration(state: &State) -> floaters_ipc::ShellIntegration {
    let blur = active_layer_blur(state);
    floaters_ipc::ShellIntegration {
        contract: floaters_ipc::SHELL_CONTRACT,
        shaped_regions: true,
        blur_enabled: blur.enabled,
        blur_namespaces: blur.namespaces.clone(),
        shortcuts: state.shell_shortcuts.iter().cloned().collect(),
    }
}

/// Connector name and blur suspension of each output, for the snapshot.
fn output_details(state: &State) -> Vec<(floaters_core::OutputId, String)> {
    let mut details = Vec::new();
    if let Some(backend) = &state.backend {
        details.extend(
            backend
                .outputs
                .iter()
                .map(|output| (output.id, output.output.name())),
        );
    }
    if let Some(headless) = &state.headless {
        details.extend(
            headless
                .outputs
                .iter()
                .map(|output| (output.id, output.output.name())),
        );
    }
    if let Some(nested) = &state.nested {
        details.push((nested.id, nested.output.name()));
    }
    details
}

fn layer_snapshot(state: &State) -> Vec<floaters_ipc::Layer> {
    state
        .layers
        .iter()
        .filter(|entry| {
            entry.mapped
                && crate::protocols::layers::layer_visible(entry, &state.layers, &state.policy)
        })
        .map(|entry| {
            let size = entry.surface.bbox().size;
            // A prompt shows where the user moved it.
            let location = if crate::session::secure::is_prompt_surface(entry.surface.wl_surface())
            {
                crate::session::secure::prompt_location(entry, state.secure.offset(), &state.policy)
            } else {
                entry.location
            };
            let blur = active_layer_blur(state);
            let blurred = blur.enabled
                && blur
                    .namespaces
                    .iter()
                    .any(|namespace| namespace == entry.surface.namespace())
                && crate::protocols::shell_surface::effects(entry.surface.wl_surface()).blur
                    != crate::protocols::shell_surface::Blur::Disabled;
            floaters_ipc::Layer {
                namespace: entry.surface.namespace().into(),
                output: entry.output.0,
                geometry: [
                    i64::from(location.x),
                    i64::from(location.y),
                    i64::from(size.w),
                    i64::from(size.h),
                ],
                blurred,
                previews: crate::protocols::shell_surface::previews(entry.surface.wl_surface())
                    .iter()
                    .map(|slot| slot.window)
                    .collect(),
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
        let directory =
            std::env::temp_dir().join(format!("floaters-ipc-watch-{}", std::process::id()));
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
            state.policy.switch_workspace(WorkspaceId(3));
            state.configure_windows();
            let changed = next_line(&mut event_loop, &mut state, &client, &mut received, wait)?
                .expect("changed snapshot");
            assert_eq!(changed.workspace, 3);
            assert!(
                next_line(&mut event_loop, &mut state, &client, &mut received, quiet)?.is_none()
            );
            Ok(())
        })();
        drop(socket);
        std::fs::remove_dir(directory)?;
        result
    }
}
