//! Test input read from a Unix socket.
use super::{MAX_INPUT_BATCH, MAX_INPUT_CLIENTS, MAX_INPUT_LINE};
use crate::{frame::latency::Metric, state::State};
use anyhow::{Context, Result};
use floaters_core::{OutputId, Rect};
use serde::Deserialize;
use smithay::{
    backend::input::{ButtonState, KeyState},
    input::pointer::RelativeMotionEvent,
    reexports::calloop::{Interest, LoopHandle, Mode, PostAction, generic::Generic},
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
    },
    Key {
        code: u32,
        pressed: bool,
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
            state.relative_motion(&RelativeMotionEvent {
                delta,
                delta_unaccel: delta,
                utime: now_us,
            });
            state.motion(state.pointer_location + delta, time);
        }
        InputMessage::Button { code, pressed } if (0x110..=0x117).contains(&code) => {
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
        InputMessage::Key { code, pressed } if code <= 767 => {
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
                        .is_some_and(|headless| headless.input_clients < MAX_INPUT_CLIENTS);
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
                    let client_id = if let Some(headless) = &mut state.headless {
                        headless.input_clients = headless.input_clients.saturating_add(1);
                        let id = headless.next_input_id;
                        headless.next_input_id = headless.next_input_id.wrapping_add(1);
                        id
                    } else {
                        continue;
                    };
                    let mut pending = Vec::new();
                    match loop_handle.insert_source(
                        Generic::new(stream, Interest::READ, Mode::Level),
                        move |_, stream, state| {
                            let action = drain_input_client(stream, &mut pending, state);
                            if matches!(action, PostAction::Remove)
                                && let Some(headless) = &mut state.headless
                            {
                                headless.input_clients = headless.input_clients.saturating_sub(1);
                                headless.input_tokens.retain(|(id, _)| *id != client_id);
                            }
                            Ok(action)
                        },
                    ) {
                        Ok(token) => {
                            if let Some(headless) = &mut state.headless {
                                headless.input_tokens.push((client_id, token));
                            }
                        }
                        Err(error) => {
                            tracing::warn!(error = ?error.error, "register headless input client");
                            if let Some(headless) = &mut state.headless {
                                headless.input_clients = headless.input_clients.saturating_sub(1);
                            }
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

#[expect(
    clippy::too_many_lines,
    reason = "input framing, drag motion coalescing and batch flush stay together"
)]
fn drain_input_client(
    mut stream: &UnixStream,
    pending: &mut Vec<u8>,
    state: &mut State,
) -> PostAction {
    let mut scratch = [0u8; 16384];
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
                    return PostAction::Remove;
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => {
                tracing::debug!(?error, "read headless input client");
                return PostAction::Remove;
            }
        }
    }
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
    if disconnect {
        return PostAction::Remove;
    }
    state.input_pending = pending.contains(&b'\n');
    if saw_non_drag {
        state.non_drag_event = true;
        state.drag_motion_only = false;
    } else if saw_drag_motion && !state.non_drag_event {
        state.drag_motion_only = true;
    }
    if eof && pending.is_empty() {
        PostAction::Remove
    } else {
        PostAction::Continue
    }
}
