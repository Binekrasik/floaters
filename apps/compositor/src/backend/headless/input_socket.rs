//! Test input read from a Unix socket.
//!
//! The backend owns the clients' streams, so that the event loop can also read them between the
//! steps of a turn. calloop only watches a duplicate of each stream for readiness.
use super::{MAX_INPUT_BATCH, MAX_INPUT_CLIENTS, MAX_INPUT_LINE};
use crate::{frame::latency::Metric, input::batch::Reach, state::State};
use anyhow::{Context, Result};
use floaters_core::{OutputId, Rect};
use serde::Deserialize;
use smithay::{
    backend::input::{ButtonState, KeyState},
    input::pointer::RelativeMotionEvent,
    reexports::calloop::{
        Interest, LoopHandle, Mode, PostAction, RegistrationToken, generic::Generic,
    },
};
use std::{
    io::{ErrorKind, Read},
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    time::Duration,
};

/// Removes the private input socket when the headless compositor exits.
pub(super) struct InputSocketGuard {
    path: PathBuf,
}

impl Drop for InputSocketGuard {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(?error, "remove headless input socket");
        }
    }
}

/// A connected sender of test input.
pub(super) struct InputClient {
    id: u64,
    stream: UnixStream,
    /// Bytes read but not applied yet.
    pending: Vec<u8>,
    /// The readiness source of the stream's duplicate.
    pub(super) token: RegistrationToken,
}

impl InputClient {
    /// Whether a complete message is buffered, which the socket's readiness doesn't show.
    fn has_message(&self) -> bool {
        self.pending.contains(&b'\n')
    }

    fn is_readable(&self) -> bool {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds = [PollFd::new(&self.stream, PollFlags::IN)];
        poll(&mut fds, Some(&Timespec::default())).is_ok_and(|ready| ready > 0)
    }
}

impl State {
    /// Applies test input that arrived since the event loop last waited, and flushes it to its
    /// clients. Must not run inside a readiness callback of an input socket.
    pub(crate) fn poll_headless_input(&mut self) {
        let ready: Vec<u64> = self
            .headless
            .iter()
            .flat_map(|headless| &headless.input_clients)
            .filter(|client| client.has_message() || client.is_readable())
            .map(|client| client.id)
            .collect();
        for id in ready {
            if let Some(token) = self.drain_input_client(id) {
                self.handle.remove(token);
            }
        }
    }

    /// Applies one batch of a client's messages. Returns the readiness source of a client that
    /// is done, for the caller to remove.
    fn drain_input_client(&mut self, id: u64) -> Option<RegistrationToken> {
        let headless = self.headless.as_mut()?;
        let index = headless
            .input_clients
            .iter()
            .position(|client| client.id == id)?;
        let mut client = headless.input_clients.remove(index);
        let open = drain_messages(&client.stream, &mut client.pending, self);
        let headless = self.headless.as_mut()?;
        let done = if open {
            headless.input_clients.insert(index, client);
            None
        } else {
            Some(client.token)
        };
        self.input_pending = headless.input_clients.iter().any(InputClient::has_message);
        done
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum InputMessage {
    Motion {
        x: f64,
        y: f64,
        #[serde(default)]
        sent_ns: Option<u64>,
    },
    RelativeMotion {
        dx: f64,
        dy: f64,
        #[serde(default)]
        sent_ns: Option<u64>,
    },
    Button {
        code: u32,
        pressed: bool,
        #[serde(default)]
        sent_ns: Option<u64>,
    },
    Key {
        code: u32,
        pressed: bool,
        #[serde(default)]
        sent_ns: Option<u64>,
    },
    PixelProbe {
        output: String,
        x: u32,
        y: u32,
    },
    PixelProbeClear,
    PlaceWindow {
        window: u64,
        output: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

/// Records how long an event sent at `sent_ns` took to get here.
fn trace_dispatch(state: &mut State, now: Duration, sent_ns: Option<u64>) {
    if let Some(sent_ns) = sent_ns {
        state.latency.record(
            Metric::InputDispatch,
            now.saturating_sub(Duration::from_nanos(sent_ns)),
        );
    }
}

fn apply_input_message(state: &mut State, message: InputMessage) {
    let now_us = state.clock.now().as_micros();
    let now = Duration::from_micros(now_us);
    let time = state.clock.now().as_millis();
    match message {
        InputMessage::Motion { x, y, sent_ns } if x.is_finite() && y.is_finite() => {
            let sample = sent_ns.map_or(now, Duration::from_nanos);
            state.pointer_sample = Some(sample);
            state
                .latency
                .record(Metric::InputDispatch, now.saturating_sub(sample));
            state.motion((x, y).into(), time);
        }
        InputMessage::RelativeMotion { dx, dy, sent_ns } if dx.is_finite() && dy.is_finite() => {
            let sample = sent_ns.map_or(now, Duration::from_nanos);
            state.pointer_sample = Some(sample);
            state
                .latency
                .record(Metric::InputDispatch, now.saturating_sub(sample));
            let delta = (dx, dy).into();
            state.device_motion(
                &RelativeMotionEvent {
                    delta,
                    delta_unaccel: delta,
                    utime: now_us,
                },
                time,
            );
        }
        InputMessage::Button {
            code,
            pressed,
            sent_ns,
        } if (0x110..=0x117).contains(&code) => {
            trace_dispatch(state, now, sent_ns);
            state.button(
                code,
                if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
                time,
            );
        }
        InputMessage::Key {
            code,
            pressed,
            sent_ns,
        } if code <= 767 => {
            trace_dispatch(state, now, sent_ns);
            state.keyboard_input(
                (code + 8).into(),
                if pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
                time,
            );
        }
        InputMessage::PixelProbe { output, x, y } => {
            if let Some(headless) = &mut state.headless {
                headless.set_pixel_probe(&output, x, y);
            }
        }
        InputMessage::PixelProbeClear => {
            if let Some(headless) = &mut state.headless {
                headless.clear_pixel_probe();
            }
        }
        InputMessage::PlaceWindow {
            window,
            output,
            x,
            y,
            width,
            height,
        } => {
            let target = state
                .windows
                .values()
                .find(|entry| entry.external_id == window)
                .map(|entry| entry.id);
            if let (Some(id), Ok(geometry)) = (target, Rect::new(x, y, width, height)) {
                let old_output = state
                    .policy
                    .window(id)
                    .map_or(OutputId(output), floaters_core::Window::output);
                if state
                    .policy
                    .move_resize(id, OutputId(output), geometry)
                    .is_ok()
                {
                    state.configure_interaction(id, old_output);
                    state.request_redraw();
                }
            }
        }
        _ => tracing::warn!("ignoring invalid headless input message"),
    }
}

pub(super) fn listen_input_socket(
    handle: &LoopHandle<'static, State>,
    path: PathBuf,
) -> Result<InputSocketGuard> {
    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_socket())
        && UnixStream::connect(&path)
            .is_err_and(|error| error.kind() == ErrorKind::ConnectionRefused)
    {
        std::fs::remove_file(&path).context("remove inactive headless input socket")?;
    }
    let listener = UnixListener::bind(&path).context("bind headless input socket")?;
    let guard = InputSocketGuard { path };
    std::fs::set_permissions(&guard.path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let loop_handle = handle.clone();
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            move |_, listener, state| {
                for _ in 0..MAX_INPUT_CLIENTS {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                        Err(error) => {
                            tracing::warn!(?error, "accept headless input client");
                            break;
                        }
                    };
                    let under_limit = state
                        .headless
                        .as_ref()
                        .is_some_and(|headless| headless.input_clients.len() < MAX_INPUT_CLIENTS);
                    if !under_limit {
                        continue;
                    }
                    if !rustix::net::sockopt::socket_peercred(&stream)
                        .is_ok_and(|cred| cred.uid == rustix::process::getuid())
                    {
                        continue;
                    }
                    if let Err(error) = stream.set_nonblocking(true) {
                        tracing::warn!(?error, "configure headless input client");
                        continue;
                    }
                    let watched = match stream.try_clone() {
                        Ok(watched) => watched,
                        Err(error) => {
                            tracing::warn!(?error, "duplicate headless input client");
                            continue;
                        }
                    };
                    let Some(headless) = &mut state.headless else {
                        continue;
                    };
                    let id = headless.next_input_id;
                    headless.next_input_id = headless.next_input_id.wrapping_add(1);
                    match loop_handle.insert_source(
                        Generic::new(watched, Interest::READ, Mode::Level),
                        move |_, _, state| {
                            Ok(match state.drain_input_client(id) {
                                Some(_) => PostAction::Remove,
                                None => PostAction::Continue,
                            })
                        },
                    ) {
                        Ok(token) => headless.input_clients.push(InputClient {
                            id,
                            stream,
                            pending: Vec::new(),
                            token,
                        }),
                        Err(error) => {
                            tracing::warn!(error = ?error.error, "register headless input client");
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| error.error)
        .context("register headless input listener")?;
    tracing::info!(path = %guard.path.display(), "event-driven headless input socket listening");
    Ok(guard)
}

/// Reads `stream` and applies up to a batch of its messages. Returns whether more can follow.
#[expect(
    clippy::too_many_lines,
    reason = "input framing, drag motion coalescing and batch flush stay together"
)]
fn drain_messages(mut stream: &UnixStream, pending: &mut Vec<u8>, state: &mut State) -> bool {
    let mut scratch = [0u8; 1024];
    let mut eof = false;
    loop {
        match stream.read(&mut scratch) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(count) => {
                pending.extend_from_slice(&scratch[..count]);
                if pending.len() > MAX_INPUT_LINE * 32 {
                    tracing::warn!("headless input client exceeded buffer bound; disconnecting");
                    return false;
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => {
                tracing::debug!(?error, "read headless input client");
                return false;
            }
        }
    }
    let batch_started = state.latency.enabled.then(std::time::Instant::now);
    state.begin_input_batch();
    let mut processed = 0usize;
    let mut offset = 0usize;
    let mut disconnect = false;
    let mut saw_drag_motion = false;
    let mut saw_non_drag = false;
    let mut pending_abs_motion: Option<(f64, f64, Option<u64>)> = None;
    let mut pending_rel_motion: Option<(f64, f64, Option<u64>)> = None;
    let flush_motion = |state: &mut State,
                        abs: &mut Option<(f64, f64, Option<u64>)>,
                        rel: &mut Option<(f64, f64, Option<u64>)>| {
        if let Some((x, y, sent_ns)) = abs.take() {
            apply_input_message(state, InputMessage::Motion { x, y, sent_ns });
        }
        if let Some((dx, dy, sent_ns)) = rel.take() {
            apply_input_message(state, InputMessage::RelativeMotion { dx, dy, sent_ns });
        }
    };
    while processed < MAX_INPUT_BATCH {
        let Some(rel_newline) = pending[offset..].iter().position(|&byte| byte == b'\n') else {
            break;
        };
        let line_end = offset + rel_newline;
        let line_len = rel_newline + 1;
        if line_len > MAX_INPUT_LINE {
            tracing::warn!("headless input line exceeds bound; disconnecting");
            disconnect = true;
            break;
        }
        let trimmed = &pending[offset..line_end];
        offset = line_end + 1;
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_slice::<InputMessage>(trimmed) {
            Ok(message) => {
                if state.is_window_operation_active() {
                    match message {
                        InputMessage::Motion { x, y, sent_ns }
                            if x.is_finite() && y.is_finite() =>
                        {
                            if pending_rel_motion.is_some() {
                                flush_motion(
                                    state,
                                    &mut pending_abs_motion,
                                    &mut pending_rel_motion,
                                );
                            }
                            pending_abs_motion = Some((x, y, sent_ns));
                            saw_drag_motion = true;
                            processed += 1;
                            continue;
                        }
                        InputMessage::RelativeMotion { dx, dy, sent_ns }
                            if dx.is_finite() && dy.is_finite() =>
                        {
                            if pending_abs_motion.is_some() {
                                flush_motion(
                                    state,
                                    &mut pending_abs_motion,
                                    &mut pending_rel_motion,
                                );
                            }
                            if let Some((adx, ady, last_ns)) = &mut pending_rel_motion {
                                *adx += dx;
                                *ady += dy;
                                *last_ns = sent_ns;
                            } else {
                                pending_rel_motion = Some((dx, dy, sent_ns));
                            }
                            saw_drag_motion = true;
                            processed += 1;
                            continue;
                        }
                        _ => {}
                    }
                }
                flush_motion(state, &mut pending_abs_motion, &mut pending_rel_motion);
                apply_input_message(state, message);
                state.note_input_recipients(Reach::Focus);
                saw_non_drag = true;
                processed += 1;
            }
            Err(error) => {
                tracing::warn!(?error, "invalid headless input JSON");
            }
        }
    }
    flush_motion(state, &mut pending_abs_motion, &mut pending_rel_motion);
    if offset > 0 {
        pending.drain(..offset);
    }
    state.finish_input_batch(batch_started, saw_non_drag);
    if saw_non_drag {
        state.non_drag_event = true;
        state.drag_motion_only = false;
    } else if saw_drag_motion && !state.non_drag_event {
        state.drag_motion_only = true;
    }
    // Nothing completes a message left unfinished at the end of the stream.
    let done = eof && !pending.contains(&b'\n');
    !disconnect && !done
}
